#!/usr/bin/env bash
# Smoke-tests the Linux packages in DIST: every package must print the right --version, and the
# tarball binary must open a CSV window under Xvfb and still be running after a few seconds.
#
#   packaging/smoke/linux.sh DIST VERSION        (needs xvfb-run, sudo for the .deb install)
set -euo pipefail
dist=$1
version=$2
want="vastgrid $version"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

check() { # check LABEL COMMAND...
  local label=$1; shift
  local got
  got=$("$@")
  if [ "$got" != "$want" ]; then
    echo "::error::$label: --version printed '$got', expected '$want'"
    exit 1
  fi
  echo "ok  $label: $got"
}

tar -C "$work" -xzf "$dist"/vastgrid-"$version"-x86_64-unknown-linux-gnu.tar.gz
bin="$work/vastgrid-$version-x86_64-unknown-linux-gnu/vastgrid"
check "tar.gz" "$bin" --version
echo "    linked libraries:"; ldd "$bin" | sed 's/^/      /'
echo "    max glibc symbol: $(objdump -T "$bin" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1)"

appimage=$(ls "$dist"/vastgrid-"$version"-x86_64.AppImage)
chmod +x "$appimage"
check "AppImage" env APPIMAGE_EXTRACT_AND_RUN=1 "$appimage" --version

sudo apt-get install -y --no-install-recommends "$(realpath "$dist"/vastgrid_"$version"_amd64.deb)" >/dev/null
check ".deb" /usr/bin/vastgrid --version
dpkg -L vastgrid | sed 's/^/      /'
sudo apt-get remove -y vastgrid >/dev/null

# GUI launch: open a small CSV; the app must still be alive (killed by timeout => 124) after 8 s.
printf 'id,name,amount\n1,alpha,3.5\n2,beta,4\n3,"gamma, delta",=1+1\n' > "$work/smoke.csv"
set +e
xvfb-run -a -s "-screen 0 1280x800x24" timeout 8 "$bin" "$work/smoke.csv"
code=$?
set -e
if [ "$code" != 124 ]; then
  echo "::error::GUI launch: vastgrid exited with code $code before the 8 s timeout"
  exit 1
fi
echo "ok  GUI launch: window stayed up for 8 s with smoke.csv"
