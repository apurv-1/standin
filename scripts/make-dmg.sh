#!/bin/bash
# Builds Standin.app and dist/Standin.dmg on a Mac.
#
#   1. builds the standin daemon with cargo, in release mode,
#   2. builds the menu bar app with SwiftPM, in release mode,
#   3. assembles Standin.app with the daemon in Contents/Helpers and its LaunchAgent in
#      Contents/Library/LaunchAgents,
#   4. signs the app ad hoc (no Developer ID, no notarization),
#   5. writes dist/Standin.dmg with an Applications shortcut for drag and drop install.
#
# Needs the Rust toolchain and Xcode (or the Command Line Tools with a macOS SDK).
# Extra flags for `swift build` can be passed in SWIFT_BUILD_FLAGS.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
package="$root/macos/Standin"
resources="$package/Resources"
dist="$root/dist"
app="$dist/Standin.app"
dmg="$dist/Standin.dmg"

step() { printf '\n==> %s\n' "$*"; }
fail() { printf 'make-dmg: %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = Darwin ] || fail "Standin.app can only be built on macOS"

version=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$root/crates/standin/Cargo.toml" | head -n 1)
[ -n "$version" ] || fail "could not read the version from crates/standin/Cargo.toml"

step "Building the standin daemon $version"
cargo build --release --locked --manifest-path "$root/Cargo.toml" -p standin
daemon="${CARGO_TARGET_DIR:-$root/target}/release/standin"
[ -x "$daemon" ] || fail "cargo did not produce $daemon"

step "Building the menu bar app"
# shellcheck disable=SC2086 # SWIFT_BUILD_FLAGS holds several flags on purpose.
swift build -c release --package-path "$package" ${SWIFT_BUILD_FLAGS:-}
# shellcheck disable=SC2086
swift_bin=$(swift build -c release --package-path "$package" ${SWIFT_BUILD_FLAGS:-} --show-bin-path)
[ -x "$swift_bin/Standin" ] || fail "swift build did not produce $swift_bin/Standin"

step "Assembling $app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Helpers" "$app/Contents/Resources" \
    "$app/Contents/Library/LaunchAgents"
sed "s/@VERSION@/$version/g" "$resources/Info.plist" >"$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist" >/dev/null
cp "$swift_bin/Standin" "$app/Contents/MacOS/Standin"
cp "$daemon" "$app/Contents/Helpers/standin"
install -m 755 "$resources/standin-agent" "$app/Contents/Resources/standin-agent"
cp "$root/config.example.toml" "$app/Contents/Resources/config.example.toml"
cp "$resources/dev.standin.app.daemon.plist" "$app/Contents/Library/LaunchAgents/"
plutil -lint "$app/Contents/Library/LaunchAgents/dev.standin.app.daemon.plist" >/dev/null
printf 'APPL????' >"$app/Contents/PkgInfo"

step "Making the app icon"
work=$(mktemp -d "${TMPDIR:-/tmp}/standin-icon.XXXXXX")
trap 'rm -rf "$work"' EXIT
iconset="$work/AppIcon.iconset"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$resources/AppIcon.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "$double" "$double" "$resources/AppIcon.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns"

step "Signing ad hoc"
# Inner code first, then the bundle, so the bundle's seal covers the signed helper.
codesign --force --sign - --identifier dev.standin.standin "$app/Contents/Helpers/standin"
codesign --force --sign - "$app"
codesign --verify --strict --deep "$app"

step "Checking the binaries start"
"$app/Contents/MacOS/Standin" --version
"$app/Contents/Helpers/standin" --version

step "Writing $dmg"
stage="$work/dmg"
mkdir -p "$stage"
ditto "$app" "$stage/Standin.app"
ln -s /Applications "$stage/Applications"
rm -f "$dmg"
hdiutil create -quiet -volname "Standin $version" -srcfolder "$stage" -fs HFS+ -format UDZO -ov "$dmg"
hdiutil verify -quiet "$dmg"

step "Done"
printf '%s\n%s\n' "$app" "$dmg"
