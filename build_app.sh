#!/bin/bash
set -e

DIR="$( cd "$( dirname "${BASH_SOURCE[0]}" )" >/dev/null 2>&1 && pwd )"
cd "$DIR"

APP_NAME="MX DPI Manager.app"
CONTENTS="$APP_NAME/Contents"
MACOS="$CONTENTS/MacOS"
RESOURCES="$CONTENTS/Resources"

echo "[*] Building $APP_NAME..."

# Create directory structure
mkdir -p "$MACOS"
mkdir -p "$RESOURCES"

# Compile native Mach-O executable with embedded Python runtime
echo "[*] Compiling native launcher..."
clang $(python3-config --cflags --embed) launcher.c -o "$MACOS/MX_DPI" $(python3-config --ldflags --embed)
chmod +x "$MACOS/MX_DPI"

# Copy python sources to Resources
echo "[*] Bundling python sources..."
cp gui.py "$RESOURCES/"
cp mx_dpi.py "$RESOURCES/"

# Create Info.plist
echo "[*] Creating Info.plist..."
cat << 'EOF' > "$CONTENTS/Info.plist"
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>MX DPI Manager</string>
    <key>CFBundleDisplayName</key>
    <string>MX DPI Manager</string>
    <key>CFBundleIdentifier</key>
    <string>com.local.mxdpi</string>
    <key>CFBundleVersion</key>
    <string>1.0</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleExecutable</key>
    <string>MX_DPI</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSUIElement</key>
    <false/>
</dict>
</plist>
EOF

# Code-sign bundle ad-hoc so macOS TCC associates permissions with com.local.mxdpi
echo "[*] Signing application bundle..."
codesign -s - --force --deep "$APP_NAME"

echo "[OK] Successfully created $APP_NAME!"
echo "     You can now launch it directly from Finder or move it to /Applications."
