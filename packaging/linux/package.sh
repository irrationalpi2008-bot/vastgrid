#!/usr/bin/env bash
# Packages a built Linux binary as a .tar.gz, a .deb and an AppImage.
#
#   packaging/linux/package.sh BINARY VERSION OUT_DIR
#
# Needs: tar, dpkg-deb, and appimagetool on PATH (or $APPIMAGETOOL). Set SKIP_APPIMAGE=1 to skip it.
set -euo pipefail

bin=$1
version=$2
out=$(mkdir -p "$3" && cd "$3" && pwd)
root=$(cd "$(dirname "$0")/../.." && pwd)
arch=x86_64
deb_arch=amd64
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

docs=("$root/README.md" "$root/CHANGELOG.md" "$root/LICENSE-MIT" "$root/LICENSE-APACHE")

# --- tar.gz: binary, desktop file, icon, docs ----------------------------------------------
name="vastgrid-$version-$arch-unknown-linux-gnu"
mkdir -p "$work/$name"
install -m755 "$bin" "$work/$name/vastgrid"
install -m644 "$root/packaging/linux/vastgrid.desktop" "$work/$name/"
install -m644 "$root/packaging/icons/vastgrid-256.png" "$work/$name/vastgrid.png"
install -m644 "${docs[@]}" "$work/$name/"
tar -C "$work" -czf "$out/$name.tar.gz" "$name"

# --- .deb ----------------------------------------------------------------------------------
pkg="$work/deb"
install -Dm755 "$bin" "$pkg/usr/bin/vastgrid"
install -Dm644 "$root/packaging/linux/vastgrid.desktop" "$pkg/usr/share/applications/vastgrid.desktop"
for n in 32 64 128 256 512; do
  install -Dm644 "$root/packaging/icons/vastgrid-$n.png" "$pkg/usr/share/icons/hicolor/${n}x${n}/apps/vastgrid.png"
done
install -Dm644 "$root/README.md" "$pkg/usr/share/doc/vastgrid/README.md"
install -Dm644 "$root/CHANGELOG.md" "$pkg/usr/share/doc/vastgrid/changelog"
{
  echo "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/"
  echo "Upstream-Name: vastgrid"
  echo "Source: https://github.com/irrationalpi2008-bot/vastgrid"
  echo
  echo "Files: *"
  echo "Copyright: vastgrid contributors"
  echo "License: MIT or Apache-2.0"
  echo " See /usr/share/doc/vastgrid/LICENSE-MIT and LICENSE-APACHE."
} > "$work/copyright"
install -Dm644 "$work/copyright" "$pkg/usr/share/doc/vastgrid/copyright"
install -Dm644 "$root/LICENSE-MIT" "$pkg/usr/share/doc/vastgrid/LICENSE-MIT"
install -Dm644 "$root/LICENSE-APACHE" "$pkg/usr/share/doc/vastgrid/LICENSE-APACHE"
size=$(du -sk "$pkg/usr" | cut -f1)
mkdir -p "$pkg/DEBIAN"
# The binary links only glibc/libgcc; X11/Wayland/GL/xkbcommon are loaded at run time.
cat > "$pkg/DEBIAN/control" <<CTRL
Package: vastgrid
Version: $version
Section: misc
Priority: optional
Architecture: $deb_arch
Installed-Size: $size
Depends: libc6 (>= 2.35), libgcc-s1, libgl1, libegl1, libxkbcommon0
Recommends: libxkbcommon-x11-0, libx11-6, libxcursor1, libxrandr2, libxi6, libwayland-client0, libwayland-egl1, xdg-desktop-portal
Maintainer: vastgrid contributors <noreply@github.com>
Homepage: https://github.com/irrationalpi2008-bot/vastgrid
Description: fast desktop spreadsheet for multi-GB CSV, TSV and XLSX files
 vastgrid memory-maps CSV/TSV files and indexes them in the background, so
 multi-gigabyte files open near-instantly and scroll smoothly. It reads and
 writes XLSX and evaluates Excel-compatible formulas.
CTRL
dpkg-deb --root-owner-group --build "$pkg" "$out/vastgrid_${version}_${deb_arch}.deb"

# --- AppImage ------------------------------------------------------------------------------
if [ "${SKIP_APPIMAGE:-0}" != 1 ]; then
  app="$work/vastgrid.AppDir"
  install -Dm755 "$bin" "$app/usr/bin/vastgrid"
  install -Dm644 "$root/packaging/linux/vastgrid.desktop" "$app/vastgrid.desktop"
  install -Dm644 "$root/packaging/linux/vastgrid.desktop" "$app/usr/share/applications/vastgrid.desktop"
  install -Dm644 "$root/packaging/icons/vastgrid-256.png" "$app/vastgrid.png"
  install -Dm644 "$root/packaging/icons/vastgrid-256.png" "$app/usr/share/icons/hicolor/256x256/apps/vastgrid.png"
  ln -s usr/bin/vastgrid "$app/AppRun"
  ARCH=$arch "${APPIMAGETOOL:-appimagetool}" --no-appstream "$app" "$out/vastgrid-$version-$arch.AppImage"
fi

ls -l "$out"
