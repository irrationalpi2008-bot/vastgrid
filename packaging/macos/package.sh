#!/usr/bin/env bash
# Builds vastgrid.app from one (universal) binary and packages it as a .dmg and a .zip.
#
#   packaging/macos/package.sh BINARY VERSION OUT_DIR
#
# Runs on macOS (sips, iconutil, codesign, hdiutil, ditto). Signing: if MACOS_SIGN_IDENTITY is
# set (a "Developer ID Application: ..." identity already in the keychain) the app is signed
# with the hardened runtime; otherwise it is ad-hoc signed. Notarization is a separate step
# (see docs/releasing.md).
set -euo pipefail

bin=$1
version=$2
out=$(mkdir -p "$3" && cd "$3" && pwd)
root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
name="vastgrid-$version-macos-universal"

app="$work/vastgrid.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
install -m755 "$bin" "$app/Contents/MacOS/vastgrid"
sed "s/@VERSION@/$version/g" "$root/packaging/macos/Info.plist" > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"

# Icon: .iconset from the 1024 px master, then iconutil.
set_dir="$work/vastgrid.iconset"
mkdir -p "$set_dir"
src="$root/packaging/icons/vastgrid-1024.png"
for s in 16 32 128 256 512; do
  sips -z $s $s "$src" --out "$set_dir/icon_${s}x${s}.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) "$src" --out "$set_dir/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$set_dir" -o "$app/Contents/Resources/vastgrid.icns"

if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
  codesign --force --options runtime --timestamp --sign "$MACOS_SIGN_IDENTITY" "$app"
else
  codesign --force --sign - "$app"
fi
codesign --verify --strict --verbose=2 "$app"

# .zip of the .app (ditto keeps the bundle's metadata and signature intact).
ditto -c -k --keepParent "$app" "$out/$name.zip"

# .dmg with an /Applications shortcut for drag-and-drop install.
stage="$work/dmg"
mkdir -p "$stage"
cp -R "$app" "$stage/"
ln -s /Applications "$stage/Applications"
cp "$root/LICENSE-MIT" "$root/LICENSE-APACHE" "$stage/"
hdiutil create -volname "vastgrid $version" -srcfolder "$stage" -ov -format UDZO "$out/$name.dmg"
if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
  codesign --force --timestamp --sign "$MACOS_SIGN_IDENTITY" "$out/$name.dmg"
fi

ls -l "$out"
