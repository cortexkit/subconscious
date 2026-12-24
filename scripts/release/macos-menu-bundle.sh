#!/usr/bin/env bash
# Assemble the menu bundle before codesigning seals its resources.
set -euo pipefail

if [[ $# != 3 ]]; then
  echo "Usage: $0 <ck-menu> <out-dir> <third-party notices>" >&2
  exit 2
fi
binary=$1
out_dir=$2
notices=$3
bundle="$out_dir/CortexKit.app"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
icon="$root/crates/ck-menu/assets/running-light.png"

fail() { echo "$*" >&2; exit 1; }
[[ -f "$binary" && -x "$binary" ]] || fail "menu binary is not executable: $binary"
[[ -s "$notices" ]] || fail "missing third-party notices: $notices"
[[ ! -e "$bundle" && ! -L "$bundle" ]] || fail "refusing to overwrite existing bundle: $bundle"
version=$("$binary" --version)
minimum=$("$root/scripts/release/macos-minimum-version.sh" "$binary")

mkdir -p "$out_dir"
scratch=$(mktemp -d "$out_dir/.menu-bundle.XXXXXX")
finished=
cleanup() {
  local rc=$?
  rm -rf "$scratch"
  if [[ "$rc" == 0 && "${finished:-}" != 1 ]]; then
    echo 'menu bundle exited before assembly finished' >&2
    rc=1
  fi
  exit "$rc"
}
trap cleanup EXIT
contents="$scratch/CortexKit.app/Contents"
mkdir -p "$contents/MacOS" "$contents/Resources"
cp -p "$binary" "$contents/MacOS/ck-menu"
cp "$notices" "$contents/Resources/THIRD-PARTY-NOTICES.md"

python3 - "$version" "$contents/Info.plist" "$minimum" <<'PY'
import plistlib
import re
import sys

match = re.fullmatch(r"ck-menu (\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.+-]+)?)", sys.argv[1])
if not match:
    sys.exit(f"unrecognized ck-menu --version output: {sys.argv[1]!r}")
with open(sys.argv[2], "wb") as dest:
    plistlib.dump({
        "CFBundleIdentifier": "io.cortexkit.menu",
        "CFBundleExecutable": "ck-menu",
        "CFBundleName": "CortexKit",
        "CFBundleDisplayName": "CortexKit",
        "CFBundlePackageType": "APPL",
        "CFBundleIconFile": "CortexKit.icns",
        "CFBundleVersion": match[1],
        "CFBundleShortVersionString": match[1],
        "LSUIElement": True,
        "LSMinimumSystemVersion": sys.argv[3],
    }, dest)
PY

iconset="$scratch/CortexKit.iconset"
mkdir "$iconset"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" "$icon" --out "$iconset/icon_${size}x${size}.png" >/dev/null
  retina=$((size * 2))
  sips -z "$retina" "$retina" "$icon" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$contents/Resources/CortexKit.icns"
mv "$scratch/CortexKit.app" "$out_dir/"
printf 'Built %s\n' "$bundle"
finished=1
