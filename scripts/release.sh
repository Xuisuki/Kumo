#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT=$PWD
OUT="${KUMO_DIST:-$PWD/dist}"
SWIFT_DIR="${SWIFT_DIR:-$PWD/macos/KumoMenuBar/.build}"
TOOLS="$SWIFT_DIR/artifacts/kumomenubar/Sparkle/bin"
ACCOUNT=com.kumo.app.updates
./scripts/package_macos_app.sh
[[ "$("$TOOLS/generate_keys" --account "$ACCOUNT" -p)" == "$(cat scripts/sparkle-public-key.txt)" ]] || {
    echo 'The release signing key is not available in this Keychain.' >&2
    exit 1
}
VERSION=$(plutil -extract CFBundleShortVersionString raw "$OUT/Kumo.app/Contents/Info.plist")
NAME="Kumo-$VERSION-universal.dmg"
TEMP=$(mktemp -d "$OUT/.release.XXXXXXXX")
trap 'rm -rf "$TEMP"' EXIT
mkdir "$TEMP/volume" "$TEMP/publish"
ditto --noextattr --noqtn "$OUT/Kumo.app" "$TEMP/volume/Kumo.app"
ln -s /Applications "$TEMP/volume/Applications"
python3 scripts/dmg_layout.py "$TEMP/volume"
hdiutil create -quiet -volname Kumo -fs HFS+ -format UDZO -srcfolder "$TEMP/volume" "$TEMP/publish/$NAME"
hdiutil verify -quiet "$TEMP/publish/$NAME"
TZ=UTC "$TOOLS/generate_appcast" --account "$ACCOUNT" --download-url-prefix "https://github.com/Xuisuki/Kumo/releases/download/v$VERSION/" "$TEMP/publish"
cd "$TEMP/publish"
swift "$ROOT/scripts/verify_release.swift" "$ROOT/scripts/sparkle-public-key.txt" appcast.xml "$NAME"
shasum -a 256 "$NAME" appcast.xml > SHA256SUMS
cp "$NAME" appcast.xml SHA256SUMS "$OUT/"
