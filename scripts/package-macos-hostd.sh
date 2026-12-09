#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: package-macos-hostd.sh [OUT_APP] [HOSTD_BIN]

Packages a minimal standalone `ScreenLinkHost.app` (`LSUIElement=true`,
`CFBundleIdentifier=com.screenlink.hostd`) for host-only macOS machines that do
not install the full `ScreenLink.app` GUI controller.

Arguments / Environment Variables:
  OUT_APP        Destination .app bundle path
                 (default: <repo>/target/release/bundle/macos/ScreenLinkHost.app)
  HOSTD_BIN      Path to screenlink-hostd release binary
                 (default: <repo>/target/release/screenlink-hostd)
  APP_VERSION    Bundle version string for Info.plist (default: 0.1.0)
  SIGN_IDENTITY  Optional macOS codesign identity (e.g. "Developer ID Application: ..."
                 or "-" for ad-hoc signing). When unset or empty, codesign is skipped.

Examples:
  ./scripts/package-macos-hostd.sh
  SIGN_IDENTITY="Developer ID Application: Example Corp (TEAMID)" \
    ./scripts/package-macos-hostd.sh /Applications/ScreenLinkHost.app
EOF
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  usage
  exit 0
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

OUT_APP="${1:-${OUT_APP:-${REPO_ROOT}/target/release/bundle/macos/ScreenLinkHost.app}}"
OUT_APP="${OUT_APP%/}"
HOSTD_BIN="${2:-${HOSTD_BIN:-${REPO_ROOT}/target/release/screenlink-hostd}}"
APP_VERSION="${APP_VERSION:-0.1.0}"
SIGN_IDENTITY="${SIGN_IDENTITY:-}"

if [[ "${OUT_APP}" != *.app || "$(basename "${OUT_APP}")" == ".app" ]]; then
  echo "error: OUT_APP must be a valid '*.app' bundle path (got: ${OUT_APP})" >&2
  exit 1
fi

if [[ ! -f "${HOSTD_BIN}" ]]; then
  echo "error: screenlink-hostd binary not found at: ${HOSTD_BIN}" >&2
  echo "hint: build the daemon first via 'cargo build --locked --release -p screenlink-hostd'." >&2
  exit 1
fi

rm -rf "${OUT_APP}"
mkdir -p "${OUT_APP}/Contents/MacOS" "${OUT_APP}/Contents/Resources"

TARGET_HOSTD="${OUT_APP}/Contents/MacOS/screenlink-hostd"
cp "${HOSTD_BIN}" "${TARGET_HOSTD}"
chmod +x "${TARGET_HOSTD}"

ICON_KEY_XML=""
ICON_SRC="${REPO_ROOT}/apps/desktop/src-tauri/icons/icon.icns"
if [[ -f "${ICON_SRC}" ]]; then
  cp "${ICON_SRC}" "${OUT_APP}/Contents/Resources/icon.icns"
  ICON_KEY_XML=$'    <key>CFBundleIconFile</key>\n    <string>icon.icns</string>\n'
fi

cat > "${OUT_APP}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>ScreenLinkHost</string>
    <key>CFBundleDisplayName</key>
    <string>ScreenLink Host</string>
    <key>CFBundleIdentifier</key>
    <string>com.screenlink.hostd</string>
    <key>CFBundleExecutable</key>
    <string>screenlink-hostd</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleVersion</key>
    <string>${APP_VERSION}</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
${ICON_KEY_XML}    <key>LSMinimumSystemVersion</key>
    <string>12.3</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF

printf 'APPL????' > "${OUT_APP}/Contents/PkgInfo"
echo "Packaged standalone host daemon app bundle at ${OUT_APP}"

if [[ -n "${SIGN_IDENTITY}" ]]; then
  echo "Signing standalone ScreenLinkHost.app with identifier com.screenlink.hostd..."
  codesign --force --sign "${SIGN_IDENTITY}" --identifier com.screenlink.hostd "${TARGET_HOSTD}"
  codesign --force --sign "${SIGN_IDENTITY}" --identifier com.screenlink.hostd "${OUT_APP}"
  codesign --verify --deep --strict "${OUT_APP}"
  echo "Verified macOS code signature for ${OUT_APP}"
else
  echo "SIGN_IDENTITY not set; skipping codesign (set SIGN_IDENTITY for stable macOS TCC permissions)."
fi
