use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use directories::ProjectDirs;
use librqbit::{
    torrent_from_bytes, AddTorrent, AddTorrentOptions, AddTorrentResponse, ByteBufOwned, Magnet,
    ManagedTorrent, Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState,
};

use crate::storage::no_prealloc_factory;
use crate::tracker_proxy::TrackerProxy;
use crate::types::{EngineError, FileInfo, TorrentInfo, TorrentState, TorrentStats};

type TorrentHandle = Arc<ManagedTorrent>;

// Upper bound on how long a single add_magnet attempt waits for librqbit to resolve
// magnet metadata from peers/DHT/trackers before failing. This is per-attempt: the Swift
// layer auto-retries a failed resolve several times, because tracker DNS blocks are often
// intermittent and simply re-attempting catches a working window (how clients like Folx
// succeed). A shorter per-attempt bound therefore retries sooner instead of burning one
// long wait; long-but-live swarms still resolve within the window, and the UI shows
// elapsed time plus a "try the .torrent file" hint.
const MAGNET_RESOLVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

// How long spawn_stub_cleanup waits for a torrent's hash check before giving up on
// removing the stubs of unselected files (cosmetic cleanup only).
const RECHECK_CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3600);

// Session-wide fallback trackers, merged by librqbit into peer discovery for every
// non-private torrent (private torrents keep only their own tracker). Deliberately
// UDP-only: librqbit's HTTP announces are rejected by some trackers because its
// HTTP client sends no User-Agent (see crate::announce), while its UDP tracker
// client speaks the binary BEP 15 protocol where no such header exists.
const DEFAULT_UDP_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://explodie.org:6969/announce",
];

struct EngineInner {
    handles: HashMap<u64, TorrentHandle>,
    // Records when each torrent was added so delete_non_selected_files can verify that
    // stub files haven't been modified externally before removing them.
    add_times: HashMap<u64, std::time::SystemTime>,
    // librqbit session IDs currently being deleted. Held from the moment handles.remove()
    // is called until session.delete() returns, so concurrent add_magnet calls that get
    // AlreadyManaged for the same torrent can detect the in-flight deletion and bail out
    // rather than inserting a fresh engine ID that will immediately become a zombie.
    deleting: HashSet<usize>,
}

#[derive(uniffi::Object)]
pub struct Engine {
    session: Arc<Session>,
    download_dir: PathBuf,
    inner: Mutex<EngineInner>,
    // Local announce proxy (see crate::tracker_proxy). Held for its lifetime only —
    // dropping it stops the listener. None if it failed to start (degraded but usable).
    _tracker_proxy: Option<TrackerProxy>,
}

#[uniffi::export(async_runtime = "tokio")]
impl Engine {
    /// Creates an `Engine` whose session is fully restored before returning.
    ///
    /// **Restore guarantee:** `Session::new_with_opts` is `await`ed before `with_torrents`
    /// is called.  By the time `new` returns, `inner.handles` contains every torrent that
    /// librqbit loaded from the JSON persistence folder.  Callers may call `list_torrents()`
    /// immediately with no risk of racing against an in-progress restore.
    #[uniffi::constructor]
    pub async fn new(download_dir: String) -> Result<Arc<Self>, EngineError> {
        crate::logging::init();
        raise_open_file_limit();

        let persistence_folder = ProjectDirs::from("com", "BitRufus", "BitRufus")
            .ok_or_else(|| EngineError::Io {
                reason: "cannot determine application data directory".to_string(),
            })?
            .data_dir()
            .to_owned();

        // Start the announce proxy before the session: its URL must be in the session's
        // tracker list, and the session reference is wired back right after creation.
        let tracker_proxy = match TrackerProxy::start().await {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!(error = ?e, "tracker proxy failed to start; announces degraded");
                None
            }
        };

        let mut session_trackers: Vec<url::Url> = DEFAULT_UDP_TRACKERS
            .iter()
            .filter_map(|s| url::Url::parse(s).ok())
            .collect();

        if let Some(proxy) = &tracker_proxy {
            if let Ok(u) = url::Url::parse(&proxy.announce_url()) {
                session_trackers.push(u);
            }
        }

        let opts = SessionOptions {
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(persistence_folder),
            }),
            // Persist the have-pieces bitfield alongside the JSON session so restarts
            // spot-check a few pieces per torrent instead of re-hashing every file.
            // librqbit falls back to a full check if the stored bitfield is stale/corrupt.
            fastresume: true,
            // Open a TCP listener for inbound peer connections. Without listen_port_range
            // librqbit never binds a socket, announces port=0 to trackers/DHT, and can only
            // connect outbound — which yields few or zero peers on many swarms (peers behind
            // NAT, small swarms), leaving downloads stuck at 0 bytes. The sandbox already
            // grants com.apple.security.network.server for exactly this. UPnP forwarding
            // helps home-router peers reach us.
            listen_port_range: Some(6881..6890),
            enable_upnp_port_forwarding: true,
            // Skip upfront full-file preallocation so downloads to exFAT/FAT external drives
            // (no sparse-file support) don't freeze while zero-filling the whole file. See
            // crate::storage for the rationale.
            default_storage_factory: Some(no_prealloc_factory()),
            trackers: session_trackers.into_iter().collect(),
            ..Default::default()
        };

        let download_dir = PathBuf::from(download_dir);
        let session = Session::new_with_opts(download_dir.clone(), opts)
            .await
            .map_err(|e| EngineError::Backend {
                reason: format!("{e:#}"),
            })?;

        if let Some(proxy) = &tracker_proxy {
            proxy.set_session(&session);
        }

        // Restore previously-persisted torrents. Pin each engine ID to
        // librqbit's own session ID (+ 1 to stay 1-based) so IDs remain
        // stable across restarts even after a torrent has been removed.
        let mut restored: Vec<(usize, TorrentHandle)> =
            session.with_torrents(|iter| iter.map(|(sid, h)| (sid, h.clone())).collect());

        // Prune duplicate entries sharing an info_hash — a historical remove/persistence
        // race (crash between the session-db removal and the persistence removal) can
        // resurrect a removed torrent next to its re-added copy. Keep the entry the user
        // actually configured (has a file selection; newer session id on a tie), delete
        // the ghosts from the session without touching files. A ghost whose delete fails
        // stays visible so it remains manageable from the UI.
        let ghost_sids = duplicate_session_ids(
            &restored
                .iter()
                .map(|(sid, h)| (h.info_hash(), h.only_files().is_some(), *sid))
                .collect::<Vec<_>>(),
        );
        for &sid in &ghost_sids {
            tracing::warn!(sid, "removing duplicate session entry with same info_hash");
            match session.delete(librqbit::api::TorrentIdOrHash::Id(sid), false).await {
                Ok(()) => restored.retain(|(s, _)| *s != sid),
                Err(e) => {
                    tracing::warn!(sid, error = ?e, "failed to remove duplicate session entry")
                }
            }
        }

        Self::cleanup_restored_stubs(&session, &restored);

        let map: HashMap<u64, TorrentHandle> = restored
            .into_iter()
            .map(|(sid, h)| (sid as u64 + 1, h))
            .collect();

        Ok(Arc::new(Self {
            session,
            download_dir,
            inner: Mutex::new(EngineInner {
                handles: map,
                add_times: HashMap::new(),
                deleting: HashSet::new(),
            }),
            _tracker_proxy: tracker_proxy,
        }))
    }

    pub async fn add_magnet(&self, magnet: String) -> Result<TorrentInfo, EngineError> {
        let parsed = Magnet::parse(&magnet).map_err(|e| EngineError::InvalidMagnet {
            reason: e.to_string(),
        })?;

        // Reject BTv2-only magnet links before they reach the session.
        let id20 = parsed.as_id20().ok_or_else(|| EngineError::InvalidMagnet {
            reason: "magnet link missing BTv1 infohash".to_string(),
        })?;

        // Capture the display name from dn= before the add consumes parsed.
        let dn = parsed.name.clone();

        // Announce to the magnet's HTTP trackers ourselves and seed the add with the
        // returned peers (see crate::announce for why librqbit's own announce is not
        // enough). These peers both speed up metadata resolution and are reused by
        // librqbit on every subsequent unpause.
        let listen_port = self.session.tcp_listen_port().unwrap_or(6881);
        let initial_peers =
            crate::announce::gather_initial_peers(&parsed.trackers, id20.0, listen_port).await;

        // librqbit's add_torrent blocks until magnet metadata is resolved from
        // peers/DHT/trackers (paused does not skip this). A magnet with no reachable
        // peers (e.g. a private-tracker-only link) would otherwise hang forever, so
        // bound the resolve with a timeout and surface a clear error instead.
        let add_future = self.session.add_torrent(
            AddTorrent::from_url(&magnet),
            Some(AddTorrentOptions {
                paused: true,
                // Reuse/resume existing files on disk instead of failing when a file already
                // exists (librqbit's create_new default). Matches how librqbit restores
                // persisted torrents (into_add_torrent sets overwrite: true) and how other
                // clients resume; pieces are hash-checked, so existing data is not clobbered.
                overwrite: true,
                initial_peers: (!initial_peers.is_empty()).then_some(initial_peers),
                ..Default::default()
            }),
        );

        let response = tokio::time::timeout(MAGNET_RESOLVE_TIMEOUT, add_future)
            .await
            .map_err(|_| EngineError::Backend {
                reason: "Couldn't find any peers for this magnet. The tracker may be unreachable on your network, or there are no seeders — adding the .torrent file instead is more reliable.".to_string(),
            })?
            .map_err(|e| EngineError::Backend {
                reason: e.to_string(),
            })?;

        // For paused magnet-only adds, metadata (name, size) may not be resolved yet;
        // fall back to the dn= display name captured above.
        self.register_added_handle(response, dn)
    }

    pub async fn add_torrent_file(&self, bytes: Vec<u8>) -> Result<TorrentInfo, EngineError> {
        // Pre-validate so parse failures map to InvalidTorrent and session failures map to Backend.
        let parsed = torrent_from_bytes::<ByteBufOwned>(&bytes).map_err(|e| {
            EngineError::InvalidTorrent {
                reason: e.to_string(),
            }
        })?;

        // Same manual HTTP announce as add_magnet (see crate::announce): seed the add
        // with peers from the .torrent's announce list, reused on every unpause.
        let trackers: Vec<String> = parsed
            .iter_announce()
            .map(|t| String::from_utf8_lossy(&t.0).into_owned())
            .collect();
        let listen_port = self.session.tcp_listen_port().unwrap_or(6881);
        let initial_peers =
            crate::announce::gather_initial_peers(&trackers, parsed.info_hash.0, listen_port).await;

        let response = self
            .session
            .add_torrent(
                AddTorrent::from_bytes(bytes),
                Some(AddTorrentOptions {
                    paused: true,
                    // Reuse/resume existing files rather than failing when they already exist
                    // (e.g. re-adding a torrent whose data is already partly downloaded).
                    // Same setting librqbit uses when restoring persisted torrents.
                    overwrite: true,
                    initial_peers: (!initial_peers.is_empty()).then_some(initial_peers),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|e| EngineError::Backend {
                reason: e.to_string(),
            })?;
        // .torrent files embed the full info dict, so no fallback name is needed.
        self.register_added_handle(response, None)
    }

    pub async fn set_file_selection(
        &self,
        id: u64,
        selected_indexes: Vec<u32>,
    ) -> Result<(), EngineError> {
        if selected_indexes.is_empty() {
            return Ok(());
        }

        let (handle, add_time) = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            let h = inner
                .handles
                .get(&id)
                .cloned()
                .ok_or(EngineError::NotFound { id })?;
            let t = inner.add_times.get(&id).copied();
            (h, t)
        };

        let only_files: HashSet<usize> = selected_indexes.into_iter().map(|i| i as usize).collect();

        // A freshly-added torrent (even one added paused) transitions through
        // Initializing (file integrity check / allocation) before settling into Paused.
        // librqbit's update_only_files bails with "can't update initializing torrent"
        // during that window, so wait for the torrent to leave Initializing — which for a
        // paused add is monotonic (Initializing -> Paused, never back) — before applying
        // the selection. Without this, clicking Download right after add races the init
        // and silently leaves the torrent unselected and paused.
        self.wait_until_left_initializing(&handle).await;

        self.session
            .update_only_files(&handle, &only_files)
            .await
            .map_err(|e| EngineError::Backend {
                reason: e.to_string(),
            })?;

        // Remove files that are no longer selected so they don't linger on disk as
        // pre-allocated stubs created during librqbit's initialization phase.
        if let Some(folder) = Self::output_folder(&self.session, &handle) {
            Self::delete_non_selected_files(&folder, &handle, &only_files, add_time).await;
        }

        // Unpause unconditionally; if a concurrent set_file_selection call already
        // unpaused the torrent the "already live" error is benign — selection was applied.
        self.unpause_idempotent(&handle).await
    }

    // Changes the file selection of a torrent that has already been started — e.g. to
    // fetch another episode of a series later. Unlike set_file_selection (first selection
    // of a freshly added, paused torrent) this cannot call update_only_files in place:
    // delete_non_selected_files has unlinked the stubs of the previously unselected files
    // while librqbit still holds their descriptors open, so data for a newly selected file
    // would be written to an unlinked inode and vanish. Instead the torrent is dropped
    // from the session (downloaded data stays on disk) and re-added with the new
    // selection: librqbit reopens/recreates every file and re-hashes existing data, so
    // finished files are kept and only the missing pieces are fetched. The librqbit
    // session ID and the engine ID are both preserved, and the torrent starts right away.
    pub async fn reselect_files(
        &self,
        id: u64,
        selected_indexes: Vec<u32>,
    ) -> Result<(), EngineError> {
        if selected_indexes.is_empty() {
            return Ok(());
        }

        let handle = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            inner
                .handles
                .get(&id)
                .cloned()
                .ok_or(EngineError::NotFound { id })?
        };

        let only_files: HashSet<usize> = selected_indexes.into_iter().map(|i| i as usize).collect();
        if handle
            .only_files()
            .is_some_and(|cur| cur.into_iter().collect::<HashSet<_>>() == only_files)
        {
            return Ok(());
        }

        let (torrent_bytes, file_count) = handle
            .with_metadata(|meta| (meta.torrent_bytes.clone(), meta.file_infos.len()))
            .map_err(|e| EngineError::Backend {
                reason: e.to_string(),
            })?;
        if only_files.iter().any(|&i| i >= file_count) {
            return Err(EngineError::Backend {
                reason: "file selection contains an invalid file index".to_string(),
            });
        }
        // Re-add into the folder the torrent already lives in, not the current download
        // folder: the two differ when the download folder was changed after the add, and
        // the re-check must find the data that is already on disk.
        let output_folder =
            Self::output_folder(&self.session, &handle).ok_or(EngineError::NotFound { id })?;

        let session_id = handle.id();
        let name = handle.name();
        let trackers: Vec<String> = handle
            .shared()
            .trackers
            .iter()
            .map(|u| u.to_string())
            .collect();
        let listen_port = self.session.tcp_listen_port().unwrap_or(6881);
        let initial_peers =
            crate::announce::gather_initial_peers(&trackers, handle.info_hash().0, listen_port)
                .await;
        drop(handle);

        self.remove(id, false).await?;

        let mut only_files_sorted: Vec<usize> = only_files.iter().copied().collect();
        only_files_sorted.sort_unstable();
        let response = self
            .session
            .add_torrent(
                AddTorrent::from_bytes(torrent_bytes),
                Some(AddTorrentOptions {
                    overwrite: true,
                    output_folder: Some(output_folder.to_string_lossy().into_owned()),
                    only_files: Some(only_files_sorted),
                    // Keep the session ID, and with it the engine ID (session ID + 1).
                    preferred_id: Some(session_id),
                    trackers: Some(trackers),
                    initial_peers: (!initial_peers.is_empty()).then_some(initial_peers),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|e| EngineError::Backend {
                reason: format!("the torrent was removed but could not be re-added: {e:#}"),
            })?;
        self.register_added_handle(response, name)?;

        // The re-add recreated a 0-byte stub for every unselected file. Remove them once
        // the hash check has finished — only then is per-file progress known, which is
        // what keeps already-downloaded (now unselected) files from being touched.
        let (handle, add_time) = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            (
                inner.handles.get(&id).cloned(),
                inner.add_times.get(&id).copied(),
            )
        };
        if let Some(handle) = handle {
            Self::spawn_stub_cleanup(output_folder, handle, only_files, add_time);
        }
        Ok(())
    }

    pub fn all_stats(&self) -> Vec<TorrentStats> {
        // Snapshot handles and release the lock before calling handle.stats() so
        // concurrent add/remove callers are not blocked for the full iteration.
        let snapshot: Vec<(u64, TorrentHandle)> = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            inner
                .handles
                .iter()
                .map(|(&id, h)| (id, h.clone()))
                .collect()
        };
        snapshot
            .into_iter()
            .map(|(id, handle)| stats_from_handle(id, &handle))
            .collect()
    }

    pub async fn pause(&self, id: u64) -> Result<(), EngineError> {
        let handle = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            inner
                .handles
                .get(&id)
                .cloned()
                .ok_or(EngineError::NotFound { id })?
        };
        match self.session.pause(&handle).await {
            Ok(()) => Ok(()),
            // librqbit reports "already paused" as a plain (string-only) anyhow error.
            // Rather than match on that unstable message, confirm the desired end-state
            // via the actual torrent state. Deliberately NOT handle.is_paused(): that
            // reads the pause *intent* flag, which librqbit flips optimistically before
            // attempting the transition — after a failure it reports the wrong value and
            // would swallow real errors. Real failures (e.g. "can't pause initializing
            // torrent") leave the state unchanged and still propagate.
            Err(_) if matches!(handle.stats().state, TorrentStatsState::Paused) => Ok(()),
            Err(e) => Err(EngineError::Backend {
                reason: e.to_string(),
            }),
        }
    }

    pub async fn resume(&self, id: u64) -> Result<(), EngineError> {
        let handle = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            inner
                .handles
                .get(&id)
                .cloned()
                .ok_or(EngineError::NotFound { id })?
        };
        self.unpause_idempotent(&handle).await
    }

    pub async fn remove(&self, id: u64, delete_files: bool) -> Result<(), EngineError> {
        // Remove from the map and mark as deleting atomically under the same lock.
        // Inserting into `deleting` before releasing the lock ensures that a concurrent
        // add_magnet which gets AlreadyManaged from librqbit (because session.delete has
        // not yet run) will see the tombstone and return an error rather than inserting a
        // fresh engine ID that would become a zombie once the delete completes.
        let (librqbit_id, handle, add_time) = {
            let mut inner = self.inner.lock().expect("inner lock poisoned");
            let h = inner
                .handles
                .get(&id)
                .cloned()
                .ok_or(EngineError::NotFound { id })?;
            let librqbit_id = h.id();
            inner.handles.remove(&id);
            let t = inner.add_times.remove(&id);
            inner.deleting.insert(librqbit_id);
            (librqbit_id, h, t)
        };
        let result = self
            .session
            .delete(
                librqbit::api::TorrentIdOrHash::Id(librqbit_id),
                delete_files,
            )
            .await
            .map_err(|e| EngineError::Backend {
                reason: e.to_string(),
            });
        let mut inner = self.inner.lock().expect("inner lock poisoned");
        inner.deleting.remove(&librqbit_id);
        if result.is_err() {
            // Reinstate both the handle and its add_time so the torrent remains fully
            // reachable (including the mtime guard in delete_non_selected_files) if the
            // delete failed.
            inner.handles.insert(id, handle);
            if let Some(t) = add_time {
                inner.add_times.insert(id, t);
            }
        }
        result
    }

    // Discards a torrent that was added but never started (the user cancelled the file
    // selection). Unlike remove(id, true) this never deletes downloaded data: when a
    // torrent is re-added over files that are already on disk, only the empty stubs the
    // add itself created are removed, plus any folders that left empty.
    pub async fn remove_unstarted(&self, id: u64) -> Result<(), EngineError> {
        let (handle, add_time) = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            let h = inner
                .handles
                .get(&id)
                .cloned()
                .ok_or(EngineError::NotFound { id })?;
            (h, inner.add_times.get(&id).copied())
        };
        let output_folder = Self::output_folder(&self.session, &handle);
        // Per-file progress (what tells a stub from real data) is known only after the
        // initial hash check.
        self.wait_until_left_initializing(&handle).await;
        let candidates = match &output_folder {
            Some(folder) => Self::stub_candidates(folder, &handle, &HashSet::new()),
            None => Vec::new(),
        };
        drop(handle);

        self.remove(id, false).await?;

        let removed = Self::remove_stubs(candidates, add_time).await;
        if let Some(folder) = output_folder {
            let download_dir = self.download_dir.clone();
            tokio::task::spawn_blocking(move || {
                for path in removed {
                    // Walk up from each removed stub; remove_dir only succeeds on an
                    // empty directory. Never leave the torrent's folder, and never
                    // remove the download folder itself (a single-file torrent's folder).
                    let mut dir = path.parent();
                    while let Some(d) = dir {
                        if !d.starts_with(&folder) || d == download_dir {
                            break;
                        }
                        if std::fs::remove_dir(d).is_err() {
                            break;
                        }
                        dir = d.parent();
                    }
                }
            })
            .await
            .ok();
        }
        Ok(())
    }

    pub fn list_torrents(&self) -> Vec<TorrentInfo> {
        // Snapshot the handles and release the lock before calling handle.stats() so
        // concurrent add/remove callers are not blocked for the full iteration.
        let snapshot: Vec<(u64, TorrentHandle)> = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            inner
                .handles
                .iter()
                .map(|(&id, h)| (id, h.clone()))
                .collect()
        };
        let mut result: Vec<TorrentInfo> = snapshot
            .into_iter()
            .map(|(id, handle)| {
                let stats = handle.stats();
                TorrentInfo {
                    id,
                    name: handle.name().unwrap_or_default(),
                    total_bytes: stats.total_bytes,
                }
            })
            .collect();
        result.sort_by_key(|t| t.id);
        result
    }

    pub fn torrent_info(&self, id: u64) -> Result<TorrentInfo, EngineError> {
        let handle = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            inner
                .handles
                .get(&id)
                .cloned()
                .ok_or(EngineError::NotFound { id })?
        };
        Ok(TorrentInfo {
            id,
            name: handle.name().unwrap_or_default(),
            total_bytes: handle.stats().total_bytes,
        })
    }

    // The folder this torrent's files live in (see output_folder): may differ from the
    // current download folder for torrents added before the folder was changed.
    pub fn torrent_folder(&self, id: u64) -> Result<String, EngineError> {
        let handle = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            inner
                .handles
                .get(&id)
                .cloned()
                .ok_or(EngineError::NotFound { id })?
        };
        Self::output_folder(&self.session, &handle)
            .map(|p| p.to_string_lossy().into_owned())
            .ok_or(EngineError::NotFound { id })
    }

    // A magnet link for sharing: info hash and display name only. Tracker URLs are left
    // out on purpose — the ones from a .torrent file can carry the user's private passkey.
    pub fn magnet_link(&self, id: u64) -> Result<String, EngineError> {
        let handle = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            inner
                .handles
                .get(&id)
                .cloned()
                .ok_or(EngineError::NotFound { id })?
        };
        let mut link = format!("magnet:?xt=urn:btih:{}", handle.info_hash().as_string());
        if let Some(name) = handle.name().filter(|n| !n.is_empty()) {
            let encoded: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
            link.push_str("&dn=");
            link.push_str(&encoded);
        }
        Ok(link)
    }

    pub fn torrent_files(&self, id: u64) -> Result<Vec<FileInfo>, EngineError> {
        let handle = {
            let inner = self.inner.lock().expect("inner lock poisoned");
            inner.handles.get(&id).cloned().ok_or_else(|| {
                let known: Vec<u64> = inner.handles.keys().copied().collect();
                tracing::warn!(id, ?known, "torrent_files: id not found in handles");
                EngineError::NotFound { id }
            })?
        };

        let only_files = handle.only_files();
        let file_progress = handle.stats().file_progress;

        let result = handle
            .with_metadata(|metadata| {
                metadata
                    .file_infos
                    .iter()
                    .enumerate()
                    .filter(|(_, fi)| !fi.attrs.padding)
                    .map(|(idx, fi)| FileInfo {
                        index: idx as u32,
                        path: fi.relative_filename.to_string_lossy().into_owned(),
                        size_bytes: fi.len,
                        selected: only_files.as_ref().is_none_or(|sel| sel.contains(&idx)),
                        downloaded_bytes: file_progress.get(idx).copied().unwrap_or(0),
                    })
                    .collect::<Vec<_>>()
            })
            .map_err(|e| EngineError::Backend {
                reason: e.to_string(),
            });
        match &result {
            Ok(files) => tracing::debug!(id, count = files.len(), "torrent_files ok"),
            Err(e) => tracing::warn!(id, error = ?e, "torrent_files failed"),
        }
        result
    }
}

// librqbit keeps a descriptor open for every file of every torrent, and macOS starts GUI
// apps with a soft limit of 256 — one torrent with a few hundred files is enough to make
// session restore fail with "Too many open files". Raise the soft limit as far as the
// hard limit allows (macOS rejects anything above OPEN_MAX = 10240).
fn raise_open_file_limit() {
    const WANTED: libc::rlim_t = 10240;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain syscalls on a valid, initialized struct.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 || limit.rlim_cur >= WANTED {
            return;
        }
        let before = limit.rlim_cur;
        limit.rlim_cur = WANTED.min(limit.rlim_max);
        if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 {
            tracing::info!(before, now = limit.rlim_cur, "raised open-file limit");
        } else {
            tracing::warn!(before, "could not raise the open-file limit");
        }
    }
}

// Given (info_hash, has_file_selection, session_id) for every restored torrent, returns
// the session ids of duplicate entries to delete. Within each info_hash group the entry
// with a file selection wins (the one the user configured); ties go to the higher
// (newer) session id.
fn duplicate_session_ids(entries: &[(librqbit::dht::Id20, bool, usize)]) -> Vec<usize> {
    let mut best: HashMap<librqbit::dht::Id20, (bool, usize)> = HashMap::new();
    for &(hash, has_selection, sid) in entries {
        let score = (has_selection, sid);
        best.entry(hash)
            .and_modify(|cur| {
                if score > *cur {
                    *cur = score;
                }
            })
            .or_insert(score);
    }
    entries
        .iter()
        .filter(|&&(hash, has_selection, sid)| best[&hash] != (has_selection, sid))
        .map(|&(_, _, sid)| sid)
        .collect()
}

fn stats_from_handle(id: u64, handle: &TorrentHandle) -> TorrentStats {
    let rq = handle.stats();
    let state = map_torrent_state(rq.state, rq.finished);
    let (download_speed_bps, upload_speed_bps, peer_count) = rq
        .live
        .map(|live| {
            // Speed::mbps is MiB/s (SpeedEstimator::mbps = bps/1024/1024); multiply by
            // 2^20 to recover bytes/s.
            let dl = (live.download_speed.mbps * 1_048_576.0) as u64;
            let ul = (live.upload_speed.mbps * 1_048_576.0) as u64;
            let peers = live.snapshot.peer_stats.live as u32;
            (dl, ul, peers)
        })
        .unwrap_or((0, 0, 0));
    let only_files: Option<HashSet<usize>> =
        handle.only_files().map(|v| v.into_iter().collect());
    let (file_count, selected_file_count) = handle
        .with_metadata(|meta| {
            let real = meta
                .file_infos
                .iter()
                .enumerate()
                .filter(|(_, fi)| !fi.attrs.padding);
            let (mut total, mut selected) = (0u32, 0u32);
            for (idx, fi) in real {
                total += 1;
                // A file that is already complete on disk counts too, even when it was
                // later unticked: to the user it is one of the files they have.
                let complete = fi.len > 0 && rq.file_progress.get(idx) == Some(&fi.len);
                if complete || only_files.as_ref().is_none_or(|sel| sel.contains(&idx)) {
                    selected += 1;
                }
            }
            (total, selected)
        })
        .unwrap_or((0, 0));
    TorrentStats {
        id,
        state,
        file_count,
        selected_file_count,
        downloaded_bytes: rq.progress_bytes,
        total_bytes: rq.total_bytes,
        download_speed_bps,
        upload_speed_bps,
        peer_count,
        error_message: rq.error,
    }
}

fn map_torrent_state(state: TorrentStatsState, finished: bool) -> TorrentState {
    match (state, finished) {
        (TorrentStatsState::Initializing, _) => TorrentState::Initializing,
        (TorrentStatsState::Paused, _) => TorrentState::Paused,
        (TorrentStatsState::Live, false) => TorrentState::Downloading,
        (TorrentStatsState::Live, true) => TorrentState::Seeding,
        (TorrentStatsState::Error, _) => TorrentState::Error,
    }
}

impl Engine {
    // Resolves the handle from an AddTorrentResponse, applies the deleting-tombstone check
    // and ptr_eq dedup, allocates an engine ID (or returns the existing one), and builds
    // TorrentInfo. Shared by add_magnet and add_torrent_file so the concurrency-critical
    // block lives in exactly one place.
    fn register_added_handle(
        &self,
        response: AddTorrentResponse,
        fallback_name: Option<String>,
    ) -> Result<TorrentInfo, EngineError> {
        let h = match response {
            AddTorrentResponse::Added(_, h) | AddTorrentResponse::AlreadyManaged(_, h) => h,
            AddTorrentResponse::ListOnly(_) => {
                return Err(EngineError::Backend {
                    reason: "unexpected list_only response".to_string(),
                });
            }
        };
        // Hold the lock across the deleting check, the ptr_eq lookup, and the conditional
        // insert so concurrent adds and an in-flight remove cannot race:
        // - If remove() already pulled this handle's librqbit ID into the deleting set,
        //   session.delete() is still running; inserting a new engine ID here would create
        //   a zombie once the delete completes, so we return an error instead.
        // - The ptr_eq dedup prevents two concurrent adds from allocating separate IDs for
        //   the same handle (including the case where librqbit returns Added twice).
        let (id, handle) = {
            let mut inner = self.inner.lock().expect("inner lock poisoned");
            if inner.deleting.contains(&h.id()) {
                return Err(EngineError::Backend {
                    reason: "torrent is currently being deleted".to_string(),
                });
            }
            let existing = inner
                .handles
                .iter()
                .find_map(|(&id, eh)| Arc::ptr_eq(eh, &h).then_some(id));
            let id = if let Some(id) = existing {
                id
            } else {
                // Same mapping Engine::new uses for restored torrents (session ID + 1), so
                // an ID never changes across restarts. A separate counter would drift
                // from librqbit's own IDs, which reuse the ID of a removed newest torrent.
                let id = h.id() as u64 + 1;
                inner.handles.insert(id, h.clone());
                inner.add_times.insert(id, std::time::SystemTime::now());
                id
            };
            (id, h)
        };

        let stats = handle.stats();
        let name = handle.name().or(fallback_name).unwrap_or_default();

        Ok(TorrentInfo {
            id,
            name,
            total_bytes: stats.total_bytes,
        })
    }

    // Waits for a torrent to leave the Initializing state (librqbit's file-integrity-check
    // phase) before file selection is applied. For a paused add the transition is
    // monotonic (Initializing -> Paused, never back), so once the state is anything other
    // than Initializing it is safe to call update_only_files. Deliberately unbounded:
    // re-adding a large, partly downloaded torrent hash-checks for minutes, and a timeout
    // here failed the selection. The wait always ends — the check finishes, errors out
    // (state Error), or the torrent is removed (state no longer Initializing).
    async fn wait_until_left_initializing(&self, handle: &TorrentHandle) {
        while matches!(handle.stats().state, TorrentStatsState::Initializing) {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    // Calls session.unpause idempotently. librqbit returns a plain (string-only) anyhow
    // error ("torrent is already live") when unpause is called on a running torrent; rather
    // than match that unstable message, we confirm via the actual torrent state — if the
    // torrent is Live the call effectively succeeded. Deliberately NOT handle.is_paused():
    // that reads the pause *intent* flag, which librqbit's start() flips to false before
    // attempting the transition, so after a failed unpause it reports "not paused" and
    // would silently swallow the error. Real failures leave the state non-Live and
    // propagate.
    async fn unpause_idempotent(&self, handle: &TorrentHandle) -> Result<(), EngineError> {
        match self.session.unpause(handle).await {
            Ok(()) => Ok(()),
            Err(_) if matches!(handle.stats().state, TorrentStatsState::Live) => Ok(()),
            Err(e) => Err(EngineError::Backend {
                reason: e.to_string(),
            }),
        }
    }

    // The folder a torrent's files live in. librqbit fixes it when the torrent is added
    // (for a multi-file torrent it already includes the per-torrent subfolder) and
    // persists it per torrent, so it can differ from the current download_dir when the
    // user changed the download folder later. None if the torrent left the session.
    fn output_folder(session: &Arc<Session>, handle: &TorrentHandle) -> Option<PathBuf> {
        librqbit::api::Api::new(session.clone(), None)
            .api_torrent_details(librqbit::api::TorrentIdOrHash::Id(handle.id()))
            .ok()
            .map(|d| PathBuf::from(d.output_folder))
    }

    // Restoring a session makes librqbit recreate an empty stub for every file, including
    // the ones the user never selected; clear those again once each torrent's check
    // completes. Call right after the restore: the stubs were just created, so "now" is
    // the mtime bound is_deletable_stub checks against.
    fn cleanup_restored_stubs(session: &Arc<Session>, restored: &[(usize, TorrentHandle)]) {
        let restored_at = std::time::SystemTime::now();
        for (_, h) in restored {
            if let (Some(selected), Some(folder)) =
                (h.only_files(), Self::output_folder(session, h))
            {
                Self::spawn_stub_cleanup(
                    folder,
                    h.clone(),
                    selected.into_iter().collect(),
                    Some(restored_at),
                );
            }
        }
    }

    // Removes the stubs of non-selected files in the background once the torrent's hash
    // check has finished — only then is per-file progress known, which is what keeps
    // downloaded (but currently unselected) files from being touched. Used wherever
    // librqbit (re)creates a stub for every file while a selection is already in place:
    // after reselect_files' re-add and after a session restore.
    fn spawn_stub_cleanup(
        output_folder: PathBuf,
        handle: TorrentHandle,
        selected: HashSet<usize>,
        add_time: Option<std::time::SystemTime>,
    ) {
        tokio::spawn(async move {
            let deadline = std::time::Instant::now() + RECHECK_CLEANUP_TIMEOUT;
            while matches!(handle.stats().state, TorrentStatsState::Initializing) {
                if std::time::Instant::now() >= deadline {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            if matches!(
                handle.stats().state,
                TorrentStatsState::Live | TorrentStatsState::Paused
            ) {
                Self::delete_non_selected_files(&output_folder, &handle, &selected, add_time)
                    .await;
            }
        });
    }

    // Lists (path, declared length) of the non-selected files that have no verified data
    // — the candidates for stub removal. Call only once the torrent has left
    // Initializing: per-file progress is unknown before that, and a file with unknown
    // progress is never listed.
    fn stub_candidates(
        output_folder: &std::path::Path,
        handle: &TorrentHandle,
        selected: &HashSet<usize>,
    ) -> Vec<(PathBuf, u64)> {
        // file_progress[i] is the number of bytes verified for file i; 0 means the
        // file contains only pre-allocated space, not real torrent data.
        let file_progress = handle.stats().file_progress;
        handle
            .with_metadata(|meta| {
                meta.file_infos
                    .iter()
                    .enumerate()
                    .filter(|(i, fi)| {
                        !fi.attrs.padding
                            && !selected.contains(i)
                            // A missing entry means progress is unknown (torrent not
                            // Paused/Live), not zero — never treat that file as a stub.
                            && file_progress.get(*i).copied() == Some(0)
                    })
                    .filter_map(|(_, fi)| {
                        // Strip traversal components from the torrent-relative path so a
                        // crafted file entry cannot escape the output folder.
                        let safe_rel: PathBuf = fi
                            .relative_filename
                            .components()
                            .filter(|c| matches!(c, std::path::Component::Normal(_)))
                            .collect();
                        if safe_rel.as_os_str().is_empty() {
                            None
                        } else {
                            Some((output_folder.join(safe_rel), fi.len))
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    }

    // Deletes the candidates that really are stubs (see is_deletable_stub: on-disk size
    // and mtime guard against destroying real data) and returns the paths it removed.
    // Errors are never propagated — cleanup is best-effort.
    async fn remove_stubs(
        candidates: Vec<(PathBuf, u64)>,
        add_time: Option<std::time::SystemTime>,
    ) -> Vec<PathBuf> {
        tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .filter(|(path, expected_len)| {
                    std::fs::metadata(path)
                        .map(|m| is_deletable_stub(&m, *expected_len, add_time))
                        .unwrap_or(false)
                        && std::fs::remove_file(path).is_ok()
                })
                .map(|(path, _)| path)
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    // Removes the stubs librqbit created for non-selected files so they don't linger on
    // disk as empty files.
    async fn delete_non_selected_files(
        output_folder: &std::path::Path,
        handle: &TorrentHandle,
        selected: &HashSet<usize>,
        add_time: Option<std::time::SystemTime>,
    ) {
        let candidates = Self::stub_candidates(output_folder, handle, selected);
        Self::remove_stubs(candidates, add_time).await;
    }
}

// Decides whether an on-disk file is a stub created during librqbit's initialization
// and safe to delete. Only remove the file if:
// 1. declared size > 0 (avoids matching arbitrary empty files)
// 2. on-disk size is 0 (the no-prealloc backend creates files empty and grows them as
//    pieces arrive) or exactly the torrent-declared length (a legacy fully-preallocated
//    stub); a partial or differing size means real data we did not create
// 3. mtime is not newer than when the add was initiated, which would indicate the file
//    was written externally after librqbit created the stub
fn is_deletable_stub(
    meta: &std::fs::Metadata,
    expected_len: u64,
    add_time: Option<std::time::SystemTime>,
) -> bool {
    if expected_len == 0 {
        return false;
    }
    if meta.len() != 0 && meta.len() != expected_len {
        return false;
    }
    if let Some(add_t) = add_time {
        // Allow a 2-second buffer for filesystem clock resolution and any delay
        // between librqbit's file creation and when we captured add_time.
        let cutoff = add_t + std::time::Duration::from_secs(2);
        meta.modified().map(|mtime| mtime <= cutoff).unwrap_or(false)
    } else {
        // No add_time means this is a restored session torrent; skip speculative
        // deletion to avoid removing pre-existing files.
        false
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use librqbit::{Session, SessionOptions, SessionPersistenceConfig};
    use tempfile::TempDir;

    use super::*;

    async fn make_test_engine(dir: &Path) -> Arc<Engine> {
        let session = Session::new_with_opts(
            dir.to_owned(),
            SessionOptions {
                disable_dht: true,
                disable_dht_persistence: true,
                ..Default::default()
            },
        )
        .await
        .expect("session creation");
        Arc::new(Engine {
            session,
            download_dir: dir.to_owned(),
            inner: Mutex::new(EngineInner {
                handles: HashMap::new(),
                add_times: HashMap::new(),
                deleting: HashSet::new(),
            }),
            _tracker_proxy: None,
        })
    }

    #[tokio::test]
    async fn invalid_magnet_returns_invalid_magnet_error() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let err = engine
            .add_magnet("not-a-valid-magnet".to_string())
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::InvalidMagnet { .. }));
    }

    #[tokio::test]
    async fn handles_map_unchanged_on_parse_failure() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let result = engine.add_magnet("garbage://link".to_string()).await;
        assert!(
            result.is_err(),
            "expected error for invalid magnet, got {:?}",
            result
        );
        assert_eq!(
            engine.inner.lock().expect("lock").handles.len(),
            0,
            "handles map must be empty when magnet parse fails"
        );
    }

    #[tokio::test]
    async fn empty_selection_is_noop() {
        // The empty-vec guard fires before the id lookup, so Ok even for a nonexistent id.
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let result = engine.set_file_selection(999, vec![]).await;
        assert!(
            result.is_ok(),
            "empty selection must be a no-op regardless of id"
        );
    }

    #[tokio::test]
    async fn set_file_selection_not_found() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let err = engine.set_file_selection(99, vec![0]).await.unwrap_err();
        assert!(matches!(err, EngineError::NotFound { id: 99 }));
    }

    #[tokio::test]
    async fn list_torrents_empty() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        assert_eq!(engine.list_torrents().len(), 0);
    }

    #[tokio::test]
    async fn all_stats_empty_when_no_handles() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        assert_eq!(engine.all_stats().len(), 0);
    }

    #[tokio::test]
    async fn torrent_info_not_found() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let err = engine.torrent_info(42).unwrap_err();
        assert!(matches!(err, EngineError::NotFound { id: 42 }));
    }

    #[tokio::test]
    async fn torrent_files_not_found() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let err = engine.torrent_files(42).unwrap_err();
        assert!(matches!(err, EngineError::NotFound { id: 42 }));
    }

    #[tokio::test]
    async fn set_file_selection_non_empty_duplicate_not_treated_as_empty() {
        // Duplicate indexes must not cause the empty guard to fire; the id lookup must run.
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let err = engine
            .set_file_selection(77, vec![0, 0, 0])
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::NotFound { id: 77 }));
    }

    // Builds a minimal valid single-file .torrent as raw bencoded bytes.
    // Structure: d4:infod6:lengthi1024e4:name8:test.txt12:piece lengthi16384e6:pieces20:<20 bytes>ee
    // Keys are in lexicographic order as required by the bencode spec.
    // One piece (ceil(1024/16384) = 1) → pieces field is exactly 20 bytes.
    fn minimal_torrent_bytes() -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(
            b"d4:infod6:lengthi1024e4:name8:test.txt12:piece lengthi16384e6:pieces20:",
        );
        v.extend_from_slice(&[0u8; 20]);
        v.extend_from_slice(b"ee");
        v
    }

    #[tokio::test]
    async fn corrupt_torrent_bytes_returns_invalid_torrent() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let err = engine
            .add_torrent_file(b"not a torrent".to_vec())
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::InvalidTorrent { .. }));
    }

    #[tokio::test]
    async fn valid_torrent_file_returns_torrent_info() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let info = engine
            .add_torrent_file(minimal_torrent_bytes())
            .await
            .unwrap();
        assert_eq!(
            info.name, "test.txt",
            "name must match the info dict name field"
        );
        assert!(
            info.total_bytes > 0,
            "total_bytes must be populated immediately from .torrent"
        );
    }

    // Regression for the "storages other than FilesystemStorageFactory are not supported"
    // bail: adding a .torrent file with JSON session persistence enabled (as the real app
    // runs) plus the NoPrealloc storage factory must succeed. Metadata is embedded in the
    // .torrent, so persistence runs on add and hits librqbit's storage-type gate; the
    // factory claims the FilesystemStorageFactory type id so it passes. make_test_engine
    // has persistence disabled, which is why the other add_torrent_file tests miss this.

    #[tokio::test]
    async fn torrent_file_persists_with_no_prealloc_factory() {
        let dir = TempDir::new().unwrap();
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            SessionOptions {
                disable_dht: true,
                disable_dht_persistence: true,
                persistence: Some(SessionPersistenceConfig::Json {
                    folder: Some(dir.path().join("session")),
                }),
                default_storage_factory: Some(no_prealloc_factory()),
                ..Default::default()
            },
        )
        .await
        .expect("session creation");
        let engine = Arc::new(Engine {
            session,
            download_dir: dir.path().to_owned(),
            inner: Mutex::new(EngineInner {
                handles: HashMap::new(),
                add_times: HashMap::new(),
                deleting: HashSet::new(),
            }),
            _tracker_proxy: None,
        });

        let info = engine
            .add_torrent_file(minimal_torrent_bytes())
            .await
            .expect("add must succeed with persistence + no-prealloc factory");
        assert_eq!(info.name, "test.txt");
    }

    #[tokio::test]
    async fn duplicate_torrent_file_returns_same_id() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let info1 = engine
            .add_torrent_file(minimal_torrent_bytes())
            .await
            .unwrap();
        let info2 = engine
            .add_torrent_file(minimal_torrent_bytes())
            .await
            .unwrap();
        assert_eq!(
            info1.id, info2.id,
            "duplicate add must return the same engine id"
        );
        assert_eq!(
            engine.inner.lock().unwrap().handles.len(),
            1,
            "duplicate add must not create a second handle"
        );
    }

    // Verifies that the deleting-tombstone check in register_added_handle applies to
    // add_torrent_file (shared code path; also covers add_magnet via the same helper).
    #[tokio::test]
    async fn add_torrent_file_blocked_during_delete() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let info = engine
            .add_torrent_file(minimal_torrent_bytes())
            .await
            .unwrap();

        // Simulate an in-flight deletion by inserting the librqbit session ID into deleting.
        let librqbit_id = {
            let inner = engine.inner.lock().unwrap();
            inner.handles.get(&info.id).unwrap().id()
        };
        engine.inner.lock().unwrap().deleting.insert(librqbit_id);

        // A second add of the same bytes returns AlreadyManaged, which then hits the
        // deleting check and must return a Backend error rather than a zombie handle.
        let err = engine
            .add_torrent_file(minimal_torrent_bytes())
            .await
            .unwrap_err();
        assert!(
            matches!(err, EngineError::Backend { .. }),
            "expected Backend error for add-during-delete, got {err:?}"
        );

        // Clean up so the engine is left in a consistent state.
        engine.inner.lock().unwrap().deleting.remove(&librqbit_id);
    }

    // Verifies ids are strictly increasing across real torrent additions.
    // Run with: cargo test -- --ignored
    #[tokio::test]
    #[ignore]
    async fn id_allocation_is_monotonic_live() {
        let dir = TempDir::new().unwrap();
        // DHT must be enabled so librqbit can accept magnet-only links (no tracker).
        // Disable persistence to avoid writing DHT state between test runs.
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            SessionOptions {
                disable_dht_persistence: true,
                ..Default::default()
            },
        )
        .await
        .expect("session creation");
        let engine = Arc::new(Engine {
            session,
            download_dir: dir.path().to_owned(),
            inner: Mutex::new(EngineInner {
                handles: HashMap::new(),
                add_times: HashMap::new(),
                deleting: HashSet::new(),
            }),
            _tracker_proxy: None,
        });
        let magnet1 =
            "magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Big+Buck+Bunny";
        let magnet2 = "magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10&dn=Sintel";
        let info1 = engine.add_magnet(magnet1.to_string()).await.unwrap();
        let info2 = engine.add_magnet(magnet2.to_string()).await.unwrap();
        assert!(
            info2.id > info1.id,
            "second add must get a higher id than first (got {} then {})",
            info1.id,
            info2.id
        );
    }

    // Exercises the production map_torrent_state function for every (state, finished) pair
    // in the mapping table documented in types.rs.
    #[test]
    fn state_mapping_correctness() {
        let cases: &[(TorrentStatsState, bool, TorrentState)] = &[
            (
                TorrentStatsState::Initializing,
                false,
                TorrentState::Initializing,
            ),
            (
                TorrentStatsState::Initializing,
                true,
                TorrentState::Initializing,
            ),
            (TorrentStatsState::Paused, false, TorrentState::Paused),
            (TorrentStatsState::Paused, true, TorrentState::Paused),
            (TorrentStatsState::Live, false, TorrentState::Downloading),
            (TorrentStatsState::Live, true, TorrentState::Seeding),
            (TorrentStatsState::Error, false, TorrentState::Error),
            (TorrentStatsState::Error, true, TorrentState::Error),
        ];
        for (state, finished, expected) in cases {
            assert_eq!(
                map_torrent_state(*state, *finished),
                *expected,
                "state={state:?} finished={finished}"
            );
        }
    }

    #[test]
    fn is_deletable_stub_predicate() {
        use std::time::SystemTime;
        let dir = TempDir::new().unwrap();
        let write = |name: &str, len: usize| {
            let p = dir.path().join(name);
            std::fs::write(&p, vec![0u8; len]).unwrap();
            std::fs::metadata(&p).unwrap()
        };
        let now = SystemTime::now();
        let declared: u64 = 1024;

        // 0-byte file: the no-prealloc backend's stub — deletable.
        assert!(is_deletable_stub(&write("empty", 0), declared, Some(now)));
        // Fully-preallocated stub (legacy default backend) — deletable.
        assert!(is_deletable_stub(&write("full", 1024), declared, Some(now)));
        // Partial size: real data we did not create — never deleted.
        assert!(!is_deletable_stub(&write("partial", 512), declared, Some(now)));
        // Declared size 0 must never match, even a 0-byte file.
        assert!(!is_deletable_stub(&write("zero_decl", 0), 0, Some(now)));
        // File modified after the add (mtime beyond the 2 s buffer) — never deleted.
        let old_add = now - Duration::from_secs(60);
        assert!(!is_deletable_stub(&write("modified", 0), declared, Some(old_add)));
        // Restored torrent (no add_time) — never deleted.
        assert!(!is_deletable_stub(&write("restored", 0), declared, None));
    }

    #[test]
    fn duplicate_session_ids_keeps_configured_entry() {
        use librqbit::dht::Id20;
        let a = Id20::new([1u8; 20]);
        let b = Id20::new([2u8; 20]);
        // Real-world shape: sid 0 has a selection, sid 1 is the ghost without one.
        let ghosts = duplicate_session_ids(&[(a, true, 0), (a, false, 1), (b, true, 2)]);
        assert_eq!(ghosts, vec![1]);
        // Tie on selection → keep the newer (higher) sid.
        let ghosts = duplicate_session_ids(&[(a, false, 0), (a, false, 1)]);
        assert_eq!(ghosts, vec![0]);
        let ghosts = duplicate_session_ids(&[(a, true, 5), (a, true, 3)]);
        assert_eq!(ghosts, vec![3]);
        // No duplicates → nothing to delete.
        assert!(duplicate_session_ids(&[(a, true, 0), (b, false, 1)]).is_empty());
        assert!(duplicate_session_ids(&[]).is_empty());
    }

    #[tokio::test]
    async fn pause_not_found() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let err = engine.pause(99).await.unwrap_err();
        assert!(matches!(err, EngineError::NotFound { id: 99 }));
    }

    #[tokio::test]
    async fn resume_not_found() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let err = engine.resume(42).await.unwrap_err();
        assert!(matches!(err, EngineError::NotFound { id: 42 }));
    }

    #[tokio::test]
    async fn remove_not_found() {
        let dir = TempDir::new().unwrap();
        let engine = make_test_engine(dir.path()).await;
        let err = engine.remove(7, false).await.unwrap_err();
        assert!(matches!(err, EngineError::NotFound { id: 7 }));
    }

    // Verifies that after remove() the handle is erased from the id map.
    // Requires outbound network access (DHT/trackers) to add the torrent.
    // Run with: cargo test -- --ignored
    #[tokio::test]
    #[ignore]
    async fn remove_cleans_up_handle_map_live() {
        let dir = TempDir::new().unwrap();
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            SessionOptions {
                disable_dht_persistence: true,
                ..Default::default()
            },
        )
        .await
        .expect("session creation");
        let engine = Arc::new(Engine {
            session,
            download_dir: dir.path().to_owned(),
            inner: Mutex::new(EngineInner {
                handles: HashMap::new(),
                add_times: HashMap::new(),
                deleting: HashSet::new(),
            }),
            _tracker_proxy: None,
        });

        let magnet =
            "magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Big+Buck+Bunny";
        let info = engine
            .add_magnet(magnet.to_string())
            .await
            .expect("add_magnet");
        assert_eq!(engine.inner.lock().unwrap().handles.len(), 1);

        engine.remove(info.id, false).await.expect("remove");
        assert_eq!(
            engine.inner.lock().unwrap().handles.len(),
            0,
            "handle must be removed from the map after remove()"
        );
        // Confirm torrent_info now returns NotFound.
        assert!(matches!(
            engine.torrent_info(info.id),
            Err(EngineError::NotFound { .. })
        ));
    }

    // Verifies that session restore is fully complete before with_torrents is called —
    // the exact sequencing Engine::new relies on. Two back-to-back sessions share the
    // same persistence folder; the second session must enumerate the restored set without
    // a race, even though with_torrents is called synchronously right after the await.
    #[tokio::test]
    async fn session_restore_completes_before_with_torrents() {
        let dir = TempDir::new().unwrap();
        let session_dir = dir.path().join("session");

        // Phase 1: create and immediately drop a persistence-enabled session so the
        // folder is initialised (even though it contains no torrents).
        {
            let _session = Session::new_with_opts(
                dir.path().to_owned(),
                SessionOptions {
                    disable_dht: true,
                    disable_dht_persistence: true,
                    persistence: Some(SessionPersistenceConfig::Json {
                        folder: Some(session_dir.clone()),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("first session creation");
        }

        // Phase 2: restore. The invariant is that new_with_opts returns only after the
        // persistence state has been loaded, so with_torrents (called synchronously
        // afterwards, exactly as in Engine::new) sees the complete restored set.
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            SessionOptions {
                disable_dht: true,
                disable_dht_persistence: true,
                persistence: Some(SessionPersistenceConfig::Json {
                    folder: Some(session_dir),
                }),
                ..Default::default()
            },
        )
        .await
        .expect("restore session creation");

        let restored: Vec<usize> = session.with_torrents(|iter| iter.map(|(sid, _)| sid).collect());
        // Empty persistence → empty restore; the important thing is no panic and no race.
        assert_eq!(
            restored.len(),
            0,
            "fresh persistence dir must restore zero torrents"
        );
    }

    // After a restart librqbit recreates a stub for every file; the ones outside the
    // selection must be cleared again, without touching downloaded data.
    #[tokio::test]
    async fn restored_session_stubs_are_cleaned_up() {
        let (torrent, ep1_data) = show_torrent().await;
        let dir = TempDir::new().unwrap();
        let show = dir.path().join("show");
        std::fs::create_dir(&show).unwrap();
        std::fs::write(show.join("ep1.bin"), &ep1_data).unwrap();
        let opts = || SessionOptions {
            disable_dht: true,
            disable_dht_persistence: true,
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(dir.path().join("session")),
            }),
            ..Default::default()
        };

        // First launch: add with only ep1 selected, then shut down.
        {
            let session = Session::new_with_opts(dir.path().to_owned(), opts())
                .await
                .unwrap();
            let handle = session
                .add_torrent(
                    AddTorrent::from_bytes(torrent),
                    Some(AddTorrentOptions {
                        paused: true,
                        overwrite: true,
                        only_files_regex: Some("ep1".to_string()),
                        ..Default::default()
                    }),
                )
                .await
                .unwrap()
                .into_handle()
                .unwrap();
            handle.wait_until_initialized().await.unwrap();
            session.stop().await;
        }
        std::fs::remove_file(show.join("ep2.bin")).unwrap();

        // Second launch.
        let session = Session::new_with_opts(dir.path().to_owned(), opts())
            .await
            .unwrap();
        let restored: Vec<(usize, TorrentHandle)> =
            session.with_torrents(|iter| iter.map(|(sid, h)| (sid, h.clone())).collect());
        assert_eq!(restored.len(), 1);
        assert!(show.join("ep2.bin").exists(), "restore recreates the stub");

        Engine::cleanup_restored_stubs(&session, &restored);
        for _ in 0..100 {
            if !show.join("ep2.bin").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!show.join("ep2.bin").exists(), "unselected stub must be removed again");
        assert_eq!(std::fs::read(show.join("ep1.bin")).unwrap(), ep1_data);
    }

    // Polls until the torrent has left Initializing (hash check done), then returns its stats.
    async fn wait_checked(engine: &Engine, id: u64) -> TorrentStats {
        for _ in 0..100 {
            let stats = engine.all_stats().into_iter().find(|s| s.id == id);
            match stats {
                Some(s) if s.state != TorrentState::Initializing => return s,
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        panic!("torrent {id} did not finish initializing");
    }

    // The "download episode 1 now, episode 2 later" flow, offline: episode 1 is already
    // on disk, episode 2 has no data and no peers.
    #[tokio::test(flavor = "multi_thread")]
    async fn magnet_link_has_hash_and_name_but_no_trackers() {
        let (torrent_bytes, _) = show_torrent().await;
        let tmp = TempDir::new().unwrap();
        let engine = Engine::new(tmp.path().to_string_lossy().into_owned())
            .await
            .unwrap();
        let info = engine.add_torrent_file(torrent_bytes).await.unwrap();
        let link = engine.magnet_link(info.id).unwrap();
        assert!(link.starts_with("magnet:?xt=urn:btih:"), "{link}");
        assert!(link.contains("&dn="), "{link}");
        assert!(!link.contains("&tr="), "{link}");
        assert_eq!(
            librqbit::Magnet::parse(&link).unwrap().as_id20().unwrap(),
            engine.inner.lock().unwrap().handles[&info.id].info_hash()
        );
    }

    #[tokio::test]
    async fn reselect_files_keeps_id_and_downloaded_data() {
        const PIECE: usize = 16384;
        let src = TempDir::new().unwrap();
        let show = src.path().join("show");
        std::fs::create_dir(&show).unwrap();
        // Piece-aligned so ep1 is complete on its own (no piece shared with ep2).
        let ep1_data: Vec<u8> = (0..2 * PIECE).map(|i| (i % 251) as u8).collect();
        let ep2_data: Vec<u8> = (0..2 * PIECE).map(|i| (i % 241) as u8).collect();
        std::fs::write(show.join("ep1.bin"), &ep1_data).unwrap();
        std::fs::write(show.join("ep2.bin"), &ep2_data).unwrap();
        let torrent = librqbit::create_torrent(
            &show,
            librqbit::CreateTorrentOptions {
                name: Some("show"),
                piece_length: Some(PIECE as u32),
            },
        )
        .await
        .unwrap()
        .as_bytes()
        .unwrap()
        .to_vec();

        let dl = TempDir::new().unwrap();
        let ep1 = dl.path().join("show/ep1.bin");
        let ep2 = dl.path().join("show/ep2.bin");
        std::fs::create_dir(dl.path().join("show")).unwrap();
        std::fs::write(&ep1, &ep1_data).unwrap();

        let engine = make_test_engine(dl.path()).await;
        let info = engine.add_torrent_file(torrent).await.unwrap();
        let files = engine.torrent_files(info.id).unwrap();
        let idx = |name: &str| files.iter().find(|f| f.path.ends_with(name)).unwrap().index;
        let (i1, i2) = (idx("ep1.bin"), idx("ep2.bin"));

        // Initial selection: episode 1 only. Its data is already there; ep2's stub is removed.
        engine.set_file_selection(info.id, vec![i1]).await.unwrap();
        assert!(!ep2.exists(), "unselected stub must be removed");
        let session_id = engine.inner.lock().unwrap().handles[&info.id].id();

        // Later: add episode 2.
        engine.reselect_files(info.id, vec![i1, i2]).await.unwrap();
        let stats = wait_checked(&engine, info.id).await;
        assert_eq!(stats.state, TorrentState::Downloading, "ep2 is still missing");
        assert_eq!(
            stats.downloaded_bytes,
            ep1_data.len() as u64,
            "ep1 must survive the re-check"
        );
        assert_eq!(
            engine.inner.lock().unwrap().handles[&info.id].id(),
            session_id,
            "librqbit session id must be preserved"
        );
        let files = engine.torrent_files(info.id).unwrap();
        assert!(files.iter().all(|f| f.selected));
        let downloaded = |i: u32| files.iter().find(|f| f.index == i).unwrap().downloaded_bytes;
        assert_eq!(downloaded(i1), ep1_data.len() as u64, "ep1 reported as downloaded");
        assert_eq!(downloaded(i2), 0);
        assert_eq!((stats.file_count, stats.selected_file_count), (2, 2));
        assert_eq!(
            std::path::PathBuf::from(engine.torrent_folder(info.id).unwrap()),
            dl.path().join("show")
        );
        assert!(ep2.exists(), "ep2 must exist on disk again so its data has somewhere to land");

        // Then drop episode 1 from the selection: its downloaded file must not be deleted
        // by the stub cleanup.
        engine.reselect_files(info.id, vec![i2]).await.unwrap();
        wait_checked(&engine, info.id).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(std::fs::read(&ep1).unwrap(), ep1_data, "downloaded file must be kept");
        let selected: Vec<u32> = engine
            .torrent_files(info.id)
            .unwrap()
            .into_iter()
            .filter(|f| f.selected)
            .map(|f| f.index)
            .collect();
        assert_eq!(selected, vec![i2]);

        // And back to episode 1 only: ep2 has no data, so its stub is cleaned up again.
        engine.reselect_files(info.id, vec![i1]).await.unwrap();
        let stats = wait_checked(&engine, info.id).await;
        assert_eq!(stats.state, TorrentState::Seeding);
        for _ in 0..40 {
            if !ep2.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!ep2.exists(), "stub of the unselected file must be removed after the re-check");
        assert_eq!(std::fs::read(&ep1).unwrap(), ep1_data);
    }

    // Builds a two-episode "show" torrent with piece-aligned files (no shared piece).
    async fn show_torrent() -> (Vec<u8>, Vec<u8>) {
        const PIECE: usize = 16384;
        let src = TempDir::new().unwrap();
        let show = src.path().join("show");
        std::fs::create_dir(&show).unwrap();
        let ep1: Vec<u8> = (0..2 * PIECE).map(|i| (i % 251) as u8).collect();
        let ep2: Vec<u8> = (0..2 * PIECE).map(|i| (i % 241) as u8).collect();
        std::fs::write(show.join("ep1.bin"), &ep1).unwrap();
        std::fs::write(show.join("ep2.bin"), &ep2).unwrap();
        let torrent = librqbit::create_torrent(
            &show,
            librqbit::CreateTorrentOptions {
                name: Some("show"),
                piece_length: Some(PIECE as u32),
            },
        )
        .await
        .unwrap()
        .as_bytes()
        .unwrap()
        .to_vec();
        (torrent, ep1)
    }

    // A torrent added before the download folder was changed keeps living in its old
    // folder; changing its selection must not move it to the current download folder.
    #[tokio::test]
    async fn reselect_files_stays_in_the_torrents_own_folder() {
        let (torrent, ep1_data) = show_torrent().await;
        let current = TempDir::new().unwrap();
        let old = TempDir::new().unwrap();
        let old_show = old.path().join("show");
        std::fs::create_dir(&old_show).unwrap();
        std::fs::write(old_show.join("ep1.bin"), &ep1_data).unwrap();

        let engine = make_test_engine(current.path()).await;
        let response = engine
            .session
            .add_torrent(
                AddTorrent::from_bytes(torrent),
                Some(AddTorrentOptions {
                    paused: true,
                    overwrite: true,
                    output_folder: Some(old_show.to_string_lossy().into_owned()),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let info = engine.register_added_handle(response, None).unwrap();
        let files = engine.torrent_files(info.id).unwrap();
        let idx = |name: &str| files.iter().find(|f| f.path.ends_with(name)).unwrap().index;
        let (i1, i2) = (idx("ep1.bin"), idx("ep2.bin"));

        engine.set_file_selection(info.id, vec![i1]).await.unwrap();
        assert!(!old_show.join("ep2.bin").exists(), "stub removed from the torrent's folder");

        engine.reselect_files(info.id, vec![i1, i2]).await.unwrap();
        let stats = wait_checked(&engine, info.id).await;
        assert_eq!(stats.downloaded_bytes, ep1_data.len() as u64, "existing data found");
        assert!(old_show.join("ep2.bin").exists());
        assert!(
            !current.path().join("show").exists(),
            "nothing may be created in the current download folder"
        );
    }

    // Cancelling the file selection of a torrent re-added over existing data must keep
    // that data and remove only the stubs the add created.
    #[tokio::test]
    async fn remove_unstarted_keeps_downloaded_data() {
        let (torrent, ep1_data) = show_torrent().await;
        let dl = TempDir::new().unwrap();
        let show = dl.path().join("show");
        std::fs::create_dir(&show).unwrap();
        std::fs::write(show.join("ep1.bin"), &ep1_data).unwrap();

        let engine = make_test_engine(dl.path()).await;
        let info = engine.add_torrent_file(torrent).await.unwrap();
        engine.remove_unstarted(info.id).await.unwrap();

        assert!(matches!(
            engine.torrent_info(info.id),
            Err(EngineError::NotFound { .. })
        ));
        assert_eq!(std::fs::read(show.join("ep1.bin")).unwrap(), ep1_data);
        assert!(!show.join("ep2.bin").exists(), "stub created by the add must be removed");
    }

    // With nothing on disk, cancelling leaves no trace — but never removes the download
    // folder itself.
    #[tokio::test]
    async fn remove_unstarted_cleans_up_a_fresh_add() {
        let (torrent, _) = show_torrent().await;
        let dl = TempDir::new().unwrap();
        let engine = make_test_engine(dl.path()).await;
        let info = engine.add_torrent_file(torrent).await.unwrap();
        assert!(dl.path().join("show").exists());

        engine.remove_unstarted(info.id).await.unwrap();
        assert!(!dl.path().join("show").exists(), "empty torrent folder must be removed");
        assert!(dl.path().exists());

        // Single-file torrent: its folder is the download folder, which must survive.
        let info = engine.add_torrent_file(minimal_torrent_bytes()).await.unwrap();
        engine.remove_unstarted(info.id).await.unwrap();
        assert!(!dl.path().join("test.txt").exists());
        assert!(dl.path().exists());
    }

    // Exercises the full file-listing and selection path against a live session.
    // Requires outbound network access (DHT/trackers).
    // Run with: cargo test -- --ignored
    #[tokio::test]
    #[ignore]
    async fn file_selection_live() {
        let dir = TempDir::new().unwrap();
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            SessionOptions {
                disable_dht_persistence: true,
                ..Default::default()
            },
        )
        .await
        .expect("session creation");
        let engine = Arc::new(Engine {
            session,
            download_dir: dir.path().to_owned(),
            inner: Mutex::new(EngineInner {
                handles: HashMap::new(),
                add_times: HashMap::new(),
                deleting: HashSet::new(),
            }),
            _tracker_proxy: None,
        });

        // Big Buck Bunny — a well-known multi-file torrent used for live tests.
        let magnet =
            "magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Big+Buck+Bunny";
        let info = engine
            .add_magnet(magnet.to_string())
            .await
            .expect("add_magnet");

        // Wait up to 30 s for metadata resolution (DHT peer discovery can be slow).
        let files = {
            let mut resolved = vec![];
            for _ in 0..60 {
                match engine.torrent_files(info.id) {
                    Ok(f) if !f.is_empty() => {
                        resolved = f;
                        break;
                    }
                    _ => tokio::time::sleep(Duration::from_millis(500)).await,
                }
            }
            resolved
        };
        assert!(
            !files.is_empty(),
            "metadata must resolve within 30 s on a live network"
        );

        // Before any selection filter, all files report selected=true.
        assert!(
            files.iter().all(|f| f.selected),
            "all files selected before any filter"
        );

        // Select only the first file.
        engine
            .set_file_selection(info.id, vec![0])
            .await
            .expect("set_file_selection");

        // The listing must reflect the new selection state.
        let files_after = engine
            .torrent_files(info.id)
            .expect("torrent_files after selection");
        assert!(
            files_after.len() > 1,
            "Big Buck Bunny must have >1 file for selection test to be meaningful"
        );
        assert!(files_after[0].selected, "first file must be selected");
        assert!(
            files_after[1..].iter().all(|f| !f.selected),
            "non-selected files must have selected=false after filter is applied"
        );
        // Disk verification (only selected file appears under the download dir) requires
        // waiting for actual piece data to be written, which is out of scope for CI.
    }

    // Regression test for NoPreallocStorageFactory: it must skip librqbit's upfront
    // set_len(full_size). After a paused add, the default backend reserves the torrent's full
    // declared length (1024 bytes here), while the no-prealloc backend leaves the file at 0 —
    // it grows only as pieces are written. On exFAT/FAT that reserved length is physically
    // zero-filled, which is the freeze this backend avoids.
    async fn file_size_after_paused_add(use_factory: bool) -> u64 {
        let dir = TempDir::new().unwrap();
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            SessionOptions {
                disable_dht: true,
                disable_dht_persistence: true,
                default_storage_factory: use_factory.then(no_prealloc_factory),
                ..Default::default()
            },
        )
        .await
        .expect("session");
        let engine = Arc::new(Engine {
            session,
            download_dir: dir.path().to_owned(),
            inner: Mutex::new(EngineInner {
                handles: HashMap::new(),
                add_times: HashMap::new(),
                deleting: HashSet::new(),
            }),
            _tracker_proxy: None,
        });
        let info = engine
            .add_torrent_file(minimal_torrent_bytes())
            .await
            .expect("add");
        let handle = engine
            .inner
            .lock()
            .unwrap()
            .handles
            .get(&info.id)
            .unwrap()
            .clone();
        engine.wait_until_left_initializing(&handle).await;
        // minimal_torrent_bytes names the single file "test.txt" with length 1024.
        std::fs::metadata(dir.path().join("test.txt"))
            .map(|m| m.len())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn default_backend_preallocates_full_length() {
        assert_eq!(file_size_after_paused_add(false).await, 1024);
    }

    #[tokio::test]
    async fn no_prealloc_backend_skips_preallocation() {
        assert_eq!(file_size_after_paused_add(true).await, 0);
    }
}
