#!/usr/bin/env bash
# Builds the DMG people download, for Apple silicon.
#
#   scripts/release-macos.sh            signed, notarized and stapled: opens with a double-click
#   scripts/release-macos.sh --unsigned test build, never for sharing: macOS blocks it on other Macs
#
# A signed build sends the app to Apple to be notarized, and needs:
#   SIGN_IDENTITY    a "Developer ID Application" certificate (its SHA-1 from `security find-identity -v -p codesigning`)
#   NOTARY_PROFILE   a notarytool profile, made once with `xcrun notarytool store-credentials <name>`
# The certificate holder's name shows in the signature.
set -euo pipefail
cd "$(dirname "$0")/.."

signed=yes
[ "${1:-}" = --unsigned ] && signed=no
if [ "$signed" = yes ]; then
  : "${SIGN_IDENTITY:?set SIGN_IDENTITY, or pass --unsigned}" "${NOTARY_PROFILE:?set NOTARY_PROFILE, or pass --unsigned}"
  [ -z "$(git status --porcelain)" ] || { echo "release: uncommitted changes" >&2; exit 1; }
fi

conf() { python3 -I -c 'import json,sys; print(json.load(open("src-tauri/tauri.conf.json"))[sys.argv[1]])' "$1"; }
name=$(conf productName)
version=$(conf version)
app="src-tauri/target/release/bundle/macos/$name.app"
dmg="src-tauri/target/release/bundle/$name-$version.dmg"
rm -rf "$app" "$dmg"

# Keep the builder's home folder out of the app: compilers write source paths into it.
export RUSTFLAGS="--remap-path-prefix=$HOME=/build"
export CFLAGS="-ffile-prefix-map=$HOME=/build" CXXFLAGS="-ffile-prefix-map=$HOME=/build"
CMAKE_POLICY_VERSION_MINIMUM=3.5 bun run tauri build --bundles app
if grep -rqaF "$HOME" "$app"; then echo "release: the app contains $HOME" >&2; exit 1; fi
[ "$(lipo -archs "$app/Contents/MacOS/"*)" = arm64 ] || { echo "release: not an Apple silicon build" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
notarize() {
  xcrun notarytool submit "$1" --keychain-profile "$NOTARY_PROFILE" --wait --output-format json > "$work/notary.json"
  grep -q '"status" *: *"Accepted"' "$work/notary.json" || { cat "$work/notary.json" >&2; echo "release: Apple did not accept $1" >&2; exit 1; }
}

if [ "$signed" = yes ]; then
  codesign --force --options runtime --timestamp --entitlements src-tauri/Entitlements.plist --sign "$SIGN_IDENTITY" "$app"
  codesign --verify --strict "$app"
  ditto -c -k --keepParent "$app" "$work/app.zip"
  notarize "$work/app.zip"
  xcrun stapler staple "$app"
fi

mkdir "$work/dmg"
ditto "$app" "$work/dmg/$name.app"
ln -s /Applications "$work/dmg/Applications"
hdiutil create -quiet -volname "$name" -srcfolder "$work/dmg" -format UDZO "$dmg"

if [ "$signed" = yes ]; then
  codesign --force --timestamp --sign "$SIGN_IDENTITY" "$dmg"
  notarize "$dmg"
  xcrun stapler staple "$dmg"
  # Checked as a downloaded copy, the way another Mac will.
  ditto "$app" "$work/check.app"
  xattr -w com.apple.quarantine "0081;$(printf %x "$(date +%s)");release;" "$work/check.app"
  spctl --assess --type execute --verbose=2 "$work/check.app" 2>&1 | tee "$work/spctl"
  grep -q "source=Notarized Developer ID" "$work/spctl" || { echo "release: macOS would block it" >&2; exit 1; }
fi
echo "$dmg ($signed: signed and notarized), commit $(git rev-parse --short HEAD)"
