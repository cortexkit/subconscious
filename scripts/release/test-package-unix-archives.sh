#!/usr/bin/env bash
set -euo pipefail
# A failed [[ ]] doesn't end a script in bash 3.2, which macOS has: every check
# needs its `|| exit 1`.
finished=

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
FIXTURE_DIR="$(mktemp -d "${SCRIPT_DIR}/.test-release-package.XXXXXX")"
finish() {
  local rc=$?
  rm -rf "$FIXTURE_DIR"
  if [ "$rc" -eq 0 ] && [ "${finished:-}" != 1 ]; then
    echo "test-package-unix-archives.sh: exited early without finishing" >&2
    rc=1
  fi
  exit "$rc"
}
trap finish EXIT

mkdir -p "$FIXTURE_DIR/source" "$FIXTURE_DIR/dist"
binaries=(ck ck-subc ck-subc-mcp ck-script-runner-bun ck-script-runner-python ck-nats-server ck-nats-engine ck-bus ck-menu ck-mcp-stdio-adapter ck-sandbox-launch)
for binary in "${binaries[@]}"; do # nonempty-array: literal fixture binaries
  mkdir -p "$FIXTURE_DIR/source/notices/$binary"
  printf '%s notices\n' "$binary" > "$FIXTURE_DIR/source/notices/$binary/THIRD-PARTY-NOTICES.md"
  [[ "$binary" == ck ]] && continue
  printf '%s fixture\n' "$binary" > "$FIXTURE_DIR/source/$binary"
done
# ck must answer for its own build shape; the packager refuses a ck that
# carries the test-only release-index key path.
write_ck_fixture() {
  # Emit a literal $1 for the fixture script to inspect when it runs.
  # shellcheck disable=SC2016
  printf '#!/bin/sh\ncase "$1" in --ck-build-shape) echo "test-support: %s";; esac\n' "$1" \
    > "$FIXTURE_DIR/source/ck"
  chmod 755 "$FIXTURE_DIR/source/ck"
}

write_ck_fixture on
if "${SCRIPT_DIR}/package-unix-archives.sh" linux x64 "$FIXTURE_DIR/source" "$FIXTURE_DIR/dist" 2>/dev/null; then
  echo "packager accepted a ck built with test-support" >&2
  exit 1
fi
[[ ! -e "$FIXTURE_DIR/dist/ck-linux-x64.zip" ]] || exit 1

write_ck_fixture off
mv "$FIXTURE_DIR/source/notices/ck-bus" "$FIXTURE_DIR/ck-bus-notices"
if "${SCRIPT_DIR}/package-unix-archives.sh" linux x64 "$FIXTURE_DIR/source" "$FIXTURE_DIR/dist" 2>"$FIXTURE_DIR/error"; then
  echo "packager accepted a binary without third-party notices" >&2
  exit 1
fi
grep -Fq 'refusing to package ck-bus: missing third-party notices' "$FIXTURE_DIR/error"
[[ ! -e "$FIXTURE_DIR/dist/ck-bus-linux-x64.zip" ]] || exit 1
mv "$FIXTURE_DIR/ck-bus-notices" "$FIXTURE_DIR/source/notices/ck-bus"
"${SCRIPT_DIR}/package-unix-archives.sh" linux x64 "$FIXTURE_DIR/source" "$FIXTURE_DIR/dist"

for binary in "${binaries[@]}"; do # nonempty-array: literal fixture binaries
  archive_name="${binary}-linux-x64.zip"
  archive_path="$FIXTURE_DIR/dist/$archive_name"
  sidecar_path="${archive_path}.sha256"

  [[ "$(unzip -Z1 "$archive_path")" == "$binary"$'\nTHIRD-PARTY-NOTICES.md' ]] || exit 1
  [[ "$(unzip -p "$archive_path" THIRD-PARTY-NOTICES.md)" == "$binary notices" ]] || exit 1
  [[ "$(wc -l < "$sidecar_path" | tr -d ' ')" == "1" ]] || exit 1
  grep -Eq "^[[:xdigit:]]{64}  ${archive_name}$" "$sidecar_path"
  (
    cd "$FIXTURE_DIR/dist"
    shasum -a 256 -c "${archive_name}.sha256"
  )
done
printf 'Unix package fixtures passed (11 archives and sidecars, test-support and missing-notices refusals)\n'
if command -v ditto >/dev/null; then
  bundle="$FIXTURE_DIR/source/Subconscious.app"
  mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources" "$bundle/Contents/_CodeSignature"
  cp "$FIXTURE_DIR/source/notices/ck-subc/THIRD-PARTY-NOTICES.md" "$bundle/Contents/Resources/"
  cp "$FIXTURE_DIR/source/ck-subc" "$bundle/Contents/MacOS/ck-subc"
  printf 'info fixture\n' > "$bundle/Contents/Info.plist"
  printf 'profile fixture\n' > "$bundle/Contents/embedded.provisionprofile"
  printf 'seal fixture\n' > "$bundle/Contents/_CodeSignature/CodeResources"
  bundle="$FIXTURE_DIR/source/CortexKit.app"
  mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources" "$bundle/Contents/_CodeSignature"
  cp "$FIXTURE_DIR/source/ck-menu" "$bundle/Contents/MacOS/ck-menu"
  printf 'menu info fixture\n' > "$bundle/Contents/Info.plist"
  cp "$FIXTURE_DIR/source/notices/ck-menu/THIRD-PARTY-NOTICES.md" "$bundle/Contents/Resources/"
  printf 'icon fixture\n' > "$bundle/Contents/Resources/CortexKit.icns"
  printf 'menu seal fixture\n' > "$bundle/Contents/_CodeSignature/CodeResources"
  "${SCRIPT_DIR}/package-unix-archives.sh" darwin arm64 "$FIXTURE_DIR/source" "$FIXTURE_DIR/dist"
  for binary in "${binaries[@]}"; do # nonempty-array: literal fixture binaries
    archive_name="$binary-darwin-arm64.zip"
    archive_path="$FIXTURE_DIR/dist/$archive_name"
    if [[ "$binary" == ck-subc ]]; then
      unzip -Z1 "$archive_path" > "$FIXTURE_DIR/entries"
      grep -Fxq 'Subconscious.app/Contents/MacOS/ck-subc' "$FIXTURE_DIR/entries"
      grep -Fxq 'Subconscious.app/Contents/embedded.provisionprofile' "$FIXTURE_DIR/entries"
      grep -Fxq 'Subconscious.app/Contents/Resources/THIRD-PARTY-NOTICES.md' "$FIXTURE_DIR/entries"
      grep -Fxq 'Subconscious.app/Contents/_CodeSignature/CodeResources' "$FIXTURE_DIR/entries"
      if grep -Fxq ck-subc "$FIXTURE_DIR/entries"; then
        echo 'darwin daemon archive included the bare binary' >&2; exit 1
      fi
    elif [[ "$binary" == ck-menu ]]; then
      unzip -Z1 "$archive_path" > "$FIXTURE_DIR/entries"
      grep -Fxq 'CortexKit.app/Contents/MacOS/ck-menu' "$FIXTURE_DIR/entries"
      grep -Fxq 'CortexKit.app/Contents/Info.plist' "$FIXTURE_DIR/entries"
      grep -Fxq 'CortexKit.app/Contents/Resources/CortexKit.icns' "$FIXTURE_DIR/entries"
      grep -Fxq 'CortexKit.app/Contents/Resources/THIRD-PARTY-NOTICES.md' "$FIXTURE_DIR/entries"
      grep -Fxq 'CortexKit.app/Contents/_CodeSignature/CodeResources' "$FIXTURE_DIR/entries"
      if grep -Fxq ck-menu "$FIXTURE_DIR/entries"; then
        echo 'darwin menu archive included the bare binary' >&2; exit 1
      fi
    else
      [[ "$(unzip -Z1 "$archive_path")" == "$binary"$'\nTHIRD-PARTY-NOTICES.md' ]] || exit 1
    fi
    (cd "$FIXTURE_DIR/dist" && shasum -a 256 -c "$archive_name.sha256")
  done
  printf 'Darwin package fixtures passed (11 archives and sidecars, bundle contents)\n'
else
  printf 'Darwin package fixtures skipped: native ditto not available\n'
fi
finished=1
