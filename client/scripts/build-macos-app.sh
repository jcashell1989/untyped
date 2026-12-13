#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CLIENT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
APP_DIR="${APP_DIR:-/Applications/Untyped.app}"
BUNDLE_ID="${BUNDLE_ID:-dev.untyped.client}"
SIGN_IDENTITY="${SIGN_IDENTITY:--}"
INSTALL_LAUNCH_AGENT="false"

for arg in "$@"; do
  case "${arg}" in
    --install-launch-agent)
      INSTALL_LAUNCH_AGENT="true"
      ;;
    --app-dir=*)
      APP_DIR="${arg#*=}"
      ;;
    --bundle-id=*)
      BUNDLE_ID="${arg#*=}"
      ;;
    --sign-identity=*)
      SIGN_IDENTITY="${arg#*=}"
      ;;
    *)
      echo "usage: $0 [--app-dir=/Applications/Untyped.app] [--bundle-id=dev.untyped.client] [--sign-identity=-] [--install-launch-agent]" >&2
      exit 2
      ;;
  esac
done

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "error: build-macos-app.sh must run on macOS" >&2
  exit 1
fi

if [[ ! "${BUNDLE_ID}" =~ ^[A-Za-z0-9.-]+$ ]]; then
  echo "error: invalid --bundle-id '${BUNDLE_ID}' (expected [A-Za-z0-9.-]+)" >&2
  exit 2
fi

if [[ "${APP_DIR}" == *"&"* || "${APP_DIR}" == *"<"* || "${APP_DIR}" == *">"* ]]; then
  echo "error: --app-dir must not contain XML special characters (<, >, &)" >&2
  exit 2
fi

if [[ -L "${APP_DIR}" ]]; then
  echo "error: refusing to install over symlinked app path ${APP_DIR}" >&2
  exit 1
fi

echo "Building release binary..."
(cd "${CLIENT_DIR}" && cargo build --release)

BIN_SRC="${CLIENT_DIR}/target/release/untyped"
CONTENTS_DIR="${APP_DIR}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"

mkdir -p "${MACOS_DIR}"
install -m 0755 "${BIN_SRC}" "${MACOS_DIR}/untyped"

cat > "${CONTENTS_DIR}/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>Untyped</string>
  <key>CFBundleDisplayName</key>
  <string>Untyped</string>
  <key>CFBundleIdentifier</key>
  <string>${BUNDLE_ID}</string>
  <key>CFBundleVersion</key>
  <string>0.2.0</string>
  <key>CFBundleShortVersionString</key>
  <string>0.2.0</string>
  <key>CFBundleExecutable</key>
  <string>untyped</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSMicrophoneUsageDescription</key>
  <string>Untyped captures push-to-talk audio for local dictation.</string>
</dict>
</plist>
PLIST

plutil -lint "${CONTENTS_DIR}/Info.plist" >/dev/null
if [[ "${SIGN_IDENTITY}" == "-" ]]; then
  codesign --force --deep --sign - "${APP_DIR}"
elif security find-identity -v -p codesigning /Library/Keychains/System.keychain 2>/dev/null | grep -Fq "${SIGN_IDENTITY}"; then
  codesign --force --deep --keychain /Library/Keychains/System.keychain --sign "${SIGN_IDENTITY}" "${APP_DIR}"
else
  codesign --force --deep --sign "${SIGN_IDENTITY}" "${APP_DIR}"
fi
echo "Installed signed app bundle at ${APP_DIR} (identity: ${SIGN_IDENTITY})"

if [[ "${INSTALL_LAUNCH_AGENT}" == "true" ]]; then
  PLIST_PATH="${HOME}/Library/LaunchAgents/${BUNDLE_ID}.plist"
  if [[ -L "${PLIST_PATH}" ]]; then
    echo "error: refusing to overwrite symlinked LaunchAgent ${PLIST_PATH}" >&2
    exit 1
  fi
  mkdir -p "${HOME}/Library/LaunchAgents"
  cat > "${PLIST_PATH}" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>${BUNDLE_ID}</string>
  <key>ProgramArguments</key>
  <array>
    <string>${MACOS_DIR}/untyped</string>
    <string>daemon</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardErrorPath</key>
  <string>${HOME}/Library/Logs/untyped.log</string>
</dict>
</plist>
EOF
  plutil -lint "${PLIST_PATH}" >/dev/null
  launchctl bootout "gui/$(id -u)" "${PLIST_PATH}" 2>/dev/null || true
  launchctl bootstrap "gui/$(id -u)" "${PLIST_PATH}"
  echo "Loaded LaunchAgent ${PLIST_PATH}"
fi
