#!/bin/bash
# Build the pinned source on this Mac. Never replace or launch an existing copy.
set -euo pipefail

readonly revision=34ebffb55b0c3178735f61826b30a21ec1488cb8
readonly repository=https://github.com/Xuisuki/Kumo.git
export PATH="$HOME/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin:$PATH"
export GIT_TERMINAL_PROMPT=0

fail() { printf '%s\n' "$*" >&2; exit 1; }
show_gatekeeper_status() {
    # spctl also returns 1 when it successfully reports "assessments disabled".
    local state
    if state=$(/usr/sbin/spctl --status) || [[ -n "$state" ]]; then
        printf 'Gatekeeper: %s\n' "$state"
    else
        printf 'Unable to read Gatekeeper status.\n' >&2
    fi
}
absent() {
    if [[ -e "$1" || -L "$1" ]]; then
        fail "Found $1. Keeping the existing copy. Use Settings > General in Kumo for updates."
    fi
}
verify_bundle() {
    local app="$1" id version
    id=$(plutil -extract CFBundleIdentifier raw "$app/Contents/Info.plist")
    version=$(plutil -extract CFBundleShortVersionString raw "$app/Contents/Info.plist")
    [[ "$id" == com.kumo.app && "$version" == 1.0.0 ]] || fail "Unexpected app identifier or version."
    codesign --verify --strict --deep --all-architectures "$app"
}

[[ $(uname -s) == Darwin ]] || fail 'Kumo requires macOS.'
[[ $(sw_vers -productVersion | cut -d. -f1) -ge 14 ]] || fail 'Kumo requires macOS 14 or later.'
[[ $EUID -ne 0 ]] || fail 'Run as your regular user without sudo.'
root=${KUMO_INSTALL_DIR:-"$HOME/Applications"}
[[ "$root" == /* ]] || fail 'KUMO_INSTALL_DIR must be an absolute path.'
dest="$root/Kumo.app"
if [[ ${1:-} == --check ]]; then
    [[ $# -le 2 ]] || fail 'Usage: install.sh --check [path-to-Kumo.app]'
    if [[ $# -eq 2 ]]; then
        dest=$2
    elif [[ ! -d "$dest" && -z "${KUMO_INSTALL_DIR:-}" ]]; then
        dest=/Applications/Kumo.app
    fi
    [[ -d "$dest" ]] || fail "No app found at $dest."
    show_gatekeeper_status
    codesign --verify --strict --deep --all-architectures "$dest"
    echo "Bundle integrity verified. Checking eligibility for distribution…"
    exec /usr/bin/syspolicy_check distribution "$dest"
fi
[[ $# -eq 0 ]] || fail 'Usage: install.sh [--check [path-to-Kumo.app]]'
if [[ -z "${KUMO_INSTALL_DIR:-}" ]]; then
    absent /Applications/Kumo.app
fi
absent "$dest"

for tool in git xcrun codesign otool install_name_tool cargo rustup; do
    command -v "$tool" >/dev/null || fail "Missing $tool. Install Xcode with Swift 6 and stable Rust from https://rustup.rs/."
done
xcrun --sdk macosx --show-sdk-path >/dev/null || fail 'Select an Xcode installation with the macOS SDK.'
xcrun swift --version | grep -Eq 'Swift version ([6-9]|[1-9][0-9]+)\.' || fail 'Kumo requires Swift 6 or later.'
mkdir -p "$root"
[[ -w "$root" ]] || fail "Cannot write to $root."
# Stage on the destination volume so publication is a single rename.
stage=$(mktemp -d "$root/.kumo-install.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT

printf 'Fetching Kumo 1.0.0 from GitHub…\n'
git init -q "$stage/src"
git -C "$stage/src" fetch -q --depth=1 --no-tags "$repository" "$revision"
[[ $(git -C "$stage/src" rev-parse FETCH_HEAD) == "$revision" ]] || fail 'Source revision mismatch.'
git -C "$stage/src" checkout -q --detach "$revision"
cd "$stage/src"
rustup target add aarch64-apple-darwin x86_64-apple-darwin
export KUMO_DIST="$stage/dist" SWIFT_DIR="$stage/swift" CARGO_TARGET_DIR="$stage/rust"
printf 'Building for Apple Silicon and Intel. This can take several minutes.\n'
./scripts/package_macos_app.sh
app="$KUMO_DIST/Kumo.app"
verify_bundle "$app"

printf 'Local signature verified. This build has no Apple notarization.\n'
show_gatekeeper_status
cd "$root"
absent "$dest"
mv -n "$app" "$dest"
[[ ! -e "$app" ]] || fail 'Destination changed during installation.'
verify_bundle "$dest"
printf 'Installed %s\nOpen Kumo in Finder or run the following command.\n' "$dest"
printf 'open %q\n' "$dest"
