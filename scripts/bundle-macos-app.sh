#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: bundle-macos-app.sh [APP_PATH] [HOSTD_BIN]

Copies the standalone `screenlink-hostd` binary into an existing macOS
`ScreenLink.app` bundle (`Contents/MacOS/screenlink-hostd`) and optionally
signs both binaries under the shared bundle identifier `com.screenlink.desktop`
so macOS Screen Recording and Accessibility (TCC) grants stay unified.

Arguments / Environment Variables:
  APP_PATH       Path to ScreenLink.app
                 (default: <repo>/target/release/bundle/macos/ScreenLink.app)
  HOSTD_BIN      Path to screenlink-hostd release binary
                 (default: <repo>/target/release/screenlink-hostd)
  SIGN_IDENTITY  Optional macOS codesign identity (e.g. "Developer ID Application: ..."
                 or "-" for ad-hoc signing). When unset or empty, codesign is skipped.

Examples:
  ./scripts/bundle-macos-app.sh
  SIGN_IDENTITY="Developer ID Application: Example Corp (TEAMID)" \
    ./scripts/bundle-macos-app.sh target/release/bundle/macos/ScreenLink.app
EOF
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  usage
  exit 0
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

APP_PATH="${1:-${APP_PATH:-${REPO_ROOT}/target/release/bundle/macos/ScreenLink.app}}"
APP_PATH="${APP_PATH%/}"
HOSTD_BIN="${2:-${HOSTD_BIN:-${REPO_ROOT}/target/release/screenlink-hostd}}"
SIGN_IDENTITY="${SIGN_IDENTITY:-}"

if [[ ! -d "${APP_PATH}/Contents/MacOS" ]]; then
  echo "error: ScreenLink.app bundle not found at: ${APP_PATH}" >&2
  echo "hint: build the desktop bundle first via 'pnpm --dir apps/desktop tauri build --bundles app'." >&2
  exit 1
fi

if [[ ! -f "${HOSTD_BIN}" ]]; then
  echo "error: screenlink-hostd binary not found at: ${HOSTD_BIN}" >&2
  echo "hint: build the daemon first via 'cargo build --locked --release -p screenlink-hostd'." >&2
  exit 1
fi

TARGET_HOSTD="${APP_PATH}/Contents/MacOS/screenlink-hostd"
rm -f "${TARGET_HOSTD}"
cp "${HOSTD_BIN}" "${TARGET_HOSTD}"
chmod +x "${TARGET_HOSTD}"
echo "Bundled screenlink-hostd into ${TARGET_HOSTD}"

if [[ -n "${SIGN_IDENTITY}" ]]; then
  echo "Signing bundled screenlink-hostd and app bundle with identifier com.screenlink.desktop..."
  codesign --force --sign "${SIGN_IDENTITY}" --identifier com.screenlink.desktop "${TARGET_HOSTD}"
  codesign --force --sign "${SIGN_IDENTITY}" --identifier com.screenlink.desktop "${APP_PATH}"
  codesign --verify --deep --strict "${APP_PATH}"
  echo "Verified macOS code signature for ${APP_PATH}"
else
  echo "SIGN_IDENTITY not set; skipping codesign (set SIGN_IDENTITY for stable macOS TCC permissions)."
fi
