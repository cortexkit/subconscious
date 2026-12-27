#!/usr/bin/env bash
# Use native icon tools to check the resource Launch Services actually reads.
set -euo pipefail
# A failed [[ ]] doesn't end a script in bash 3.2, which macOS has: every check
# needs its `|| exit 1`.

if ! command -v sips >/dev/null || ! command -v iconutil >/dev/null; then
  printf 'Menu bundle fixtures skipped: native sips and iconutil are required\n'
  exit 0
fi
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$SCRIPT_DIR/../.." && pwd)"
mkdir -p "$root/target/scratch"
fixture=$(mktemp -d "$root/target/scratch/menu-bundle.XXXXXX")
finished=
cleanup() {
  local rc=$?
  rm -rf "$fixture"
  if [[ "$rc" == 0 && "${finished:-}" != 1 ]]; then
    echo 'menu bundle fixtures exited before finishing' >&2
    rc=1
  fi
  exit "$rc"
}
trap cleanup EXIT

cat > "$fixture/ck-menu" <<'EOF'
#!/bin/sh
[ "$1" = --version ] || exit 64
echo "${CK_MENU_TEST_VERSION:-ck-menu 1.2.3}"
EOF
chmod +x "$fixture/ck-menu"
# The stand-in program is a script, so vtool has nothing to read from it.
mkdir "$fixture/bin"
cat > "$fixture/bin/vtool" <<'EOF'
#!/bin/sh
printf 'cmd LC_BUILD_VERSION\n platform MACOS\n minos 11.0\n'
EOF
chmod +x "$fixture/bin/vtool"
export PATH="$fixture/bin:$PATH"
out="$fixture/with spaces"
notices="$fixture/notices.md"
printf 'menu notices\n' > "$notices"
bash "$SCRIPT_DIR/macos-menu-bundle.sh" "$fixture/ck-menu" "$out" "$notices"
contents="$out/CortexKit.app/Contents"
cmp "$fixture/ck-menu" "$contents/MacOS/ck-menu"
[[ -x "$contents/MacOS/ck-menu" ]] || exit 1
cmp "$notices" "$contents/Resources/THIRD-PARTY-NOTICES.md"
python3 - "$contents/Info.plist" <<'PY'
import plistlib
import sys

with open(sys.argv[1], "rb") as source:
    info = plistlib.load(source)
assert info["CFBundleIdentifier"] == "io.cortexkit.menu"
assert info["CFBundleExecutable"] == "ck-menu"
assert info["CFBundlePackageType"] == "APPL"
assert info["CFBundleIconFile"] == "CortexKit.icns"
assert info["CFBundleVersion"] == info["CFBundleShortVersionString"] == "1.2.3"
assert info["LSUIElement"] is True
assert info["LSMinimumSystemVersion"] == "15.0"
PY
iconutil -c iconset "$contents/Resources/CortexKit.icns" -o "$fixture/unpacked.iconset"
properties=$(sips -g pixelWidth -g pixelHeight -g hasAlpha "$fixture/unpacked.iconset/icon_32x32.png")
grep -Fq 'pixelWidth: 32' <<< "$properties"
grep -Fq 'pixelHeight: 32' <<< "$properties"
grep -Fq 'hasAlpha: yes' <<< "$properties"

if bash "$SCRIPT_DIR/macos-menu-bundle.sh" "$fixture/ck-menu" "$out" "$notices" >"$fixture/error" 2>&1; then
  echo 'menu bundler overwrote an existing bundle' >&2; exit 1
fi
grep -Fq 'refusing to overwrite existing bundle' "$fixture/error"
cmp "$fixture/ck-menu" "$contents/MacOS/ck-menu"
if CK_MENU_TEST_VERSION='ck-menu unknown' bash "$SCRIPT_DIR/macos-menu-bundle.sh" "$fixture/ck-menu" "$fixture/refused" "$notices" >"$fixture/error" 2>&1; then
  echo 'menu bundler accepted an invalid version' >&2; exit 1
fi
grep -Fq 'unrecognized ck-menu --version output' "$fixture/error"
[[ ! -e "$fixture/refused/CortexKit.app" ]] || exit 1
if bash "$SCRIPT_DIR/macos-menu-bundle.sh" "$fixture/ck-menu" "$fixture/refused" "$fixture/missing.md" >"$fixture/error" 2>&1; then
  echo 'menu bundler accepted missing third-party notices' >&2; exit 1
fi
grep -Fq 'missing third-party notices' "$fixture/error"
[[ ! -e "$fixture/refused/CortexKit.app" ]] || exit 1
printf 'Menu bundle fixtures passed (4 checks: structure and icon, existing bundle refusal, version refusal, notices refusal)\n'
finished=1
