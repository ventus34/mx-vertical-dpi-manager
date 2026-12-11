#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$REPO_ROOT"

APP_NAME="MX DPI Manager.app"
CONTENTS="$APP_NAME/Contents"
MACOS_DIR="$CONTENTS/MacOS"
RESOURCES_DIR="$CONTENTS/Resources"
VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)"
VERSION="${VERSION:-0.1.0}"

TARGET="${1:-}"
if [[ -n "$TARGET" ]]; then
  CARGO_ARGS=(--release --bin mxdpi --target "$TARGET")
  BIN_PATH="target/$TARGET/release/mxdpi"
else
  CARGO_ARGS=(--release --bin mxdpi)
  BIN_PATH="target/release/mxdpi"
fi

echo "[*] Building release binary (mxdpi${TARGET:+ for $TARGET})..."
cargo build "${CARGO_ARGS[@]}"

echo "[*] Creating $APP_NAME (v$VERSION)..."
rm -rf "$APP_NAME"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"

cp "$BIN_PATH" "$MACOS_DIR/mxdpi"
chmod +x "$MACOS_DIR/mxdpi"

sed "s/__VERSION__/${VERSION}/g" packaging/macos/Info.plist.template > "$CONTENTS/Info.plist"

echo "[*] Ad-hoc signing $APP_NAME (com.local.mxdpi)..."
# Note: Ad-hoc signing binds TCC Input Monitoring to this build's CDHash/bundle,
# which is not equivalent to Developer ID signing + notarization across upgrades.
codesign -s - --force --deep "$APP_NAME"
codesign --verify --deep --strict "$APP_NAME"

echo "[OK] Built $APP_NAME"
