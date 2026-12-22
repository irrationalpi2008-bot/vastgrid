#!/usr/bin/env bash
# Smoke-tests the macOS packages in DIST: universal binary, --version from the .zip and the .dmg,
# code signature, and a GUI launch that must still be running after a few seconds.
#
#   packaging/smoke/macos.sh DIST VERSION
set -euo pipefail
dist=$1
version=$2
want="vastgrid $version"
name="vastgrid-$version-macos-universal"
work=$(mktemp -d)
mnt="$work/mnt"
cleanup() { hdiutil detach "$mnt" -quiet 2>/dev/null || true; rm -rf "$work"; }
trap cleanup EXIT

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

ditto -x -k "$dist/$name.zip" "$work/zip"
app="$work/zip/vastgrid.app"
bin="$app/Contents/MacOS/vastgrid"
lipo "$bin" -verify_arch arm64 x86_64
echo "ok  universal: $(lipo -archs "$bin")"
codesign --verify --strict --verbose=2 "$app"
check ".zip (native arch)" "$bin" --version
if arch -x86_64 /usr/bin/true 2>/dev/null; then
  check ".zip (x86_64 slice via Rosetta)" arch -x86_64 "$bin" --version
else
  echo "    x86_64 slice not run: Rosetta is not installed on this machine"
fi

mkdir -p "$mnt"
hdiutil attach "$dist/$name.dmg" -nobrowse -readonly -mountpoint "$mnt" -quiet
test -L "$mnt/Applications"
check ".dmg" "$mnt/vastgrid.app/Contents/MacOS/vastgrid" --version
hdiutil detach "$mnt" -quiet

# GUI launch with a small CSV: must still be running after 8 s.
printf 'id,name,amount\n1,alpha,3.5\n2,beta,4\n3,"gamma, delta",=1+1\n' > "$work/smoke.csv"
"$bin" "$work/smoke.csv" &
pid=$!
sleep 8
if ! kill -0 "$pid" 2>/dev/null; then
  wait "$pid"; code=$?
  echo "::error::GUI launch: vastgrid exited with code $code before 8 s"
  exit 1
fi
kill "$pid"; wait "$pid" 2>/dev/null || true
echo "ok  GUI launch: window stayed up for 8 s with smoke.csv"
