#!/bin/zsh
# Build target/mMail.app from the release binary and sign it with the stable local identity.
#   tools/sign_app.sh            build (cargo build --release -p mmail) + bundle + sign + verify
#   tools/sign_app.sh --no-build use the existing target/release/mmail
set -euo pipefail
cd "$(dirname "$0")/.."
NAME="mMail Local Signing"; ID=me.kpping.mmail
[[ "${1:-}" == "--no-build" ]] || cargo build --release -p mmail
APP=target/mMail.app
rm -rf "$APP"; mkdir -p "$APP/Contents/MacOS"
cp target/release/mmail "$APP/Contents/MacOS/mmail"
cat > "$APP/Contents/Info.plist" <<PL
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>$ID</string>
<key>CFBundleName</key><string>mMail</string>
<key>CFBundleExecutable</key><string>mmail</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>0.1.0</string>
<key>CFBundleShortVersionString</key><string>0.1.0</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PL
codesign --force --sign "$NAME" --identifier "$ID" "$APP"
codesign --verify --strict "$APP" && echo "signature valid"
codesign -d -r- "$APP" 2>&1 | grep designated
echo "run: open $APP   or   $APP/Contents/MacOS/mmail [STORE_DIR]"
