#[derive(uniffi::Record, Clone, Debug)]
pub struct FileInfo {
    pub index: u32,
    pub path: String,
    pub size_bytes: u64,
    pub selected: bool,
    // Verified bytes of this file already on disk; 0 while the torrent is still being
    // hash-checked (per-file progress is unknown until the check completes).
    pub downloaded_bytes: u64,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct TorrentInfo {
    pub id: u64,
    pub name: String,
    pub total_bytes: u64,
}

// Maps from librqbit's TorrentStatsState (exposed via ManagedTorrent::stats()):
//
//   librqbit TorrentStatsState   │  TorrentState
//   ─────────────────────────────┼──────────────
//   Initializing                 │  Initializing
//   Paused                       │  Paused
//   Live  (stats.finished=false) │  Downloading
//   Live  (stats.finished=true)  │  Seeding
//   Error                        │  Error
//
// The exhaustive `match` in map_torrent_state (engine.rs) has no wildcard arm, so
// adding a new TorrentStatsState variant in a future librqbit upgrade causes a compile
// error caught by `cargo build` / `cargo test`.
#[derive(uniffi::Enum, Clone, Debug, PartialEq)]
pub enum TorrentState {
    Paused,
    Initializing,
    Downloading,
    Seeding,
    Error,
}

#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct TorrentStats {
    pub id: u64,
    pub state: TorrentState,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub download_speed_bps: u64,
    pub upload_speed_bps: u64,
    pub peer_count: u32,
    // Number of real (non-padding) files in the torrent and how many of them are
    // selected for download or already complete on disk; both 0 until metadata resolves.
    pub file_count: u32,
    pub selected_file_count: u32,
    // librqbit's error string when state == Error (e.g. a storage failure); None otherwise.
    // Surfaced in the torrent row so an errored torrent explains itself instead of
    // silently sitting at 0 B/s.
    pub error_message: Option<String>,
}

#[derive(uniffi::Error, thiserror::Error, Debug)]
pub enum EngineError {
    #[error("invalid magnet link: {reason}")]
    InvalidMagnet { reason: String },
    #[error("invalid torrent file: {reason}")]
    InvalidTorrent { reason: String },
    #[error("torrent not found: {id}")]
    NotFound { id: u64 },
    #[error("io error: {reason}")]
    Io { reason: String },
    #[error("backend error: {reason}")]
    Backend { reason: String },
}
