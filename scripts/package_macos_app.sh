#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"
export MACOSX_DEPLOYMENT_TARGET=14.0
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$HOME=/build"$'\x1f'"--remap-path-prefix=$ROOT=/src/kumo"
SWIFT_DIR="${SWIFT_DIR:-$ROOT/macos/KumoMenuBar/.build}"
OUT="${KUMO_DIST:-$ROOT/dist}"
VERSION=$(awk -F '"' '/^version = /{print $2; exit}' Cargo.toml)
BUILD=$(awk -F. '{print $1*10000 + $2*100 + $3}' <<<"$VERSION")
PUBLIC_KEY=$(cat scripts/sparkle-public-key.txt)
mkdir -p "$OUT"
TEMP=$(mktemp -d "$OUT/.build.XXXXXXXX")
trap 'rm -rf "$TEMP"' EXIT
APP="$TEMP/Kumo.app"
cargo build --release --locked --target x86_64-apple-darwin --target aarch64-apple-darwin -p kumo-cli
swift build --package-path macos/KumoMenuBar --scratch-path "$SWIFT_DIR" --arch arm64 --arch x86_64 -c release
SPARKLE="$SWIFT_DIR/artifacts/kumomenubar/Sparkle"
mkdir -p "$APP/Contents/"{MacOS,Resources,Frameworks}
cp "$SWIFT_DIR/release/Kumo" "$APP/Contents/MacOS/Kumo"
strip -S -x "$APP/Contents/MacOS/Kumo"
lipo -create "$CARGO_TARGET_DIR"/{aarch64,x86_64}-apple-darwin/release/kumo -output "$APP/Contents/MacOS/kumod"
ditto "$SWIFT_DIR/release/Sparkle.framework" "$APP/Contents/Frameworks/Sparkle.framework"
cp "$SPARKLE/LICENSE" "$APP/Contents/Resources/Sparkle-LICENSE.txt"
cp assets/AppIcon.icns LICENSE NOTICE "$APP/Contents/Resources/"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
    <key>CFBundleName</key><string>Kumo</string>
    <key>CFBundleDisplayName</key><string>Kumo</string>
    <key>CFBundleIdentifier</key><string>com.kumo.app</string>
    <key>CFBundleVersion</key><string>$BUILD</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleExecutable</key><string>Kumo</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>LSMinimumSystemVersion</key><string>14.0</string>
    <key>LSUIElement</key><true/>
    <key>NSHighResolutionCapable</key><true/>
    <key>SUFeedURL</key><string>https://github.com/Xuisuki/Kumo/releases/latest/download/appcast.xml</string>
    <key>SUPublicEDKey</key><string>$PUBLIC_KEY</string>
    <key>SUVerifyUpdateBeforeExtraction</key><true/>
    <key>SURequireSignedFeed</key><true/>
    <key>SURequireFeedBundleIdentifier</key><true/>
    <key>SUEnableAutomaticChecks</key><true/>
    <key>SUAutomaticallyUpdate</key><false/>
    <key>SUSendProfileInfo</key><false/>
</dict></plist>
PLIST
plutil -lint "$APP/Contents/Info.plist"
for tool in "$APP/Contents/MacOS/"{Kumo,kumod} "$APP/Contents/Frameworks/Sparkle.framework/Sparkle"; do
    archs=" $(lipo -archs "$tool") "
    [[ "$archs" == *" x86_64 "* && "$archs" == *" arm64 "* ]] || exit 1
done
if LC_ALL=C grep -aFq -e "$HOME/" -e '/Users/' "$APP"/Contents/MacOS/{Kumo,kumod}; then
    echo "Local build path detected in release binary" >&2
    exit 1
fi
# SwiftPM can add its build toolchain to LC_RPATH. Keep Sparkle inside the bundle.
rpaths() {
    otool -arch "$1" -l "$APP/Contents/MacOS/Kumo" | awk '
        /cmd LC_RPATH$/ {
            getline; getline
            sub(/^[[:space:]]*path /, "")
            sub(/ \(offset [0-9]+\)$/, "")
            print
        }'
}
rpaths arm64 > "$TEMP/rpaths"
while IFS= read -r path; do
    case "$path" in
        /*/Toolchains/*.xctoolchain/usr/lib/swift*/macosx)
            install_name_tool -delete_rpath "$path" "$APP/Contents/MacOS/Kumo" ;;
    esac
done < "$TEMP/rpaths"
for arch in arm64 x86_64; do
    paths=$(rpaths "$arch")
    if [[ "$paths" == *'.xctoolchain/'* ]] || ! grep -Fxq '@executable_path/../Frameworks' <<< "$paths"; then
        echo "Unexpected library search path for $arch" >&2
        exit 1
    fi
done
codesign --force --sign - "$APP/Contents/MacOS/kumod"
codesign --force --sign - "$APP"
codesign --verify --strict --deep --all-architectures "$APP"
if [[ -e "$OUT/Kumo.app" ]]; then
    mv "$OUT/Kumo.app" "$TEMP/previous.app"
fi
if ! mv "$APP" "$OUT/Kumo.app"; then
    [[ ! -e "$TEMP/previous.app" ]] || mv "$TEMP/previous.app" "$OUT/Kumo.app"
    exit 1
fi
echo "Built $OUT/Kumo.app $VERSION"
