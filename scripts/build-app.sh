#!/bin/bash
set -euo pipefail

# Builds a Release BitRufus.app from the current working copy.
#
#   scripts/build-app.sh             build only, print where the .app is
#   scripts/build-app.sh --install   build, then replace /Applications/BitRufus.app
#
# The build is signed the normal way (ad-hoc, "Sign to Run Locally"), so the app stays
# sandboxed and keeps using the existing torrent list. Do not pass CODE_SIGNING_ALLOWED=NO:
# an unsigned build runs outside the sandbox and starts with an empty session.

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DERIVED_DATA="${REPO_ROOT}/build/xcode"
BUILT_APP="${DERIVED_DATA}/Build/Products/Release/BitRufus.app"
INSTALLED_APP="/Applications/BitRufus.app"
BACKUP_APP="/Applications/BitRufus-old.app"
LOG_FILE="${REPO_ROOT}/build/xcodebuild.log"

install=0
case "${1:-}" in
  "") ;;
  --install) install=1 ;;
  *) echo "usage: $0 [--install]" >&2; exit 2 ;;
esac

mkdir -p "${REPO_ROOT}/build"
echo "Building Release (full log: ${LOG_FILE})…"
if ! xcodebuild \
    -project "${REPO_ROOT}/BitRufus.xcodeproj" \
    -scheme BitRufus \
    -configuration Release \
    -derivedDataPath "${DERIVED_DATA}" \
    build > "${LOG_FILE}" 2>&1; then
  echo "Build FAILED. Errors:" >&2
  grep -E " error: |error:" "${LOG_FILE}" | sort -u | head -20 >&2 || true
  exit 1
fi

version="$(defaults read "${BUILT_APP}/Contents/Info.plist" CFBundleShortVersionString)"
build_number="$(defaults read "${BUILT_APP}/Contents/Info.plist" CFBundleVersion)"
echo "Built BitRufus ${version} (${build_number}): ${BUILT_APP}"

if [ "${install}" -eq 0 ]; then
  echo "Run with --install to replace ${INSTALLED_APP}."
  exit 0
fi

# Ask a running copy to quit and wait for it, so its session is saved before the swap.
was_running=0
if pgrep -x BitRufus > /dev/null; then
  was_running=1
  echo "Quitting the running BitRufus…"
  osascript -e 'quit app "BitRufus"' > /dev/null 2>&1 || true
  for _ in $(seq 1 30); do
    pgrep -x BitRufus > /dev/null || break
    sleep 1
  done
  if pgrep -x BitRufus > /dev/null; then
    echo "BitRufus did not quit within 30 s — close it and run this again." >&2
    exit 1
  fi
fi

# Keep the previous version as BitRufus-old.app for an easy rollback.
if [ -d "${INSTALLED_APP}" ]; then
  rm -rf "${BACKUP_APP}"
  mv "${INSTALLED_APP}" "${BACKUP_APP}"
fi
cp -R "${BUILT_APP}" "${INSTALLED_APP}"
echo "Installed ${INSTALLED_APP} (previous version kept as ${BACKUP_APP})."

if [ "${was_running}" -eq 1 ]; then
  open "${INSTALLED_APP}"
  echo "Relaunched."
fi
