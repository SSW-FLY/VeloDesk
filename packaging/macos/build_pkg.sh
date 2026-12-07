#!/usr/bin/env bash
set -euo pipefail

# Builds a click-to-install macOS VeloDesk.pkg bundle containing:
#   - /Applications/VeloDesk.app (Tauri desktop UI + embedded host daemon binary)
#   - Automatic LaunchDaemon + LoginWindow/Aqua LaunchAgent registration via postinstall

VERSION="${1:-0.1.0}"
ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
DIST_DIR="${ROOT_DIR}/dist"
STAGE_DIR="${DIST_DIR}/pkgroot"
APP_BUNDLE="${STAGE_DIR}/Applications/VeloDesk.app"

echo "==> Building release binaries (velodesk-app & velodesk-host)"
cd "${ROOT_DIR}"
cargo build --release -p velodesk-app -p velodesk-host

rm -rf "${STAGE_DIR}"
mkdir -p "${APP_BUNDLE}/Contents/MacOS" "${APP_BUNDLE}/Contents/Resources"

cp target/release/velodesk-app "${APP_BUNDLE}/Contents/MacOS/velodesk-app"
cp target/release/velodesk-host "${APP_BUNDLE}/Contents/MacOS/velodesk-host"
cp apps/desktop-ui/icons/icon.png "${APP_BUNDLE}/Contents/Resources/icon.png"

cat > "${APP_BUNDLE}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>VeloDesk</string>
  <key>CFBundleDisplayName</key><string>VeloDesk</string>
  <key>CFBundleIdentifier</key><string>com.velodesk.app</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleExecutable</key><string>velodesk-app</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF

chmod +x "${ROOT_DIR}/packaging/macos/scripts/postinstall"

echo "==> Packaging VeloDesk-${VERSION}-macOS.pkg"
pkgbuild \
  --root "${STAGE_DIR}" \
  --scripts "${ROOT_DIR}/packaging/macos/scripts" \
  --identifier "com.velodesk.app" \
  --version "${VERSION}" \
  "${DIST_DIR}/VeloDesk-${VERSION}-macOS.pkg"

echo "==> Done: ${DIST_DIR}/VeloDesk-${VERSION}-macOS.pkg"
