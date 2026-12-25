#!/usr/bin/env bash
# Cache four lanes under a combined 7.2 GB budget, leaving room for other CI caches.
set -euo pipefail
mode=${1:?usage: ci-cache-target.sh pack|restore ARCHIVE}
archive=${2:?usage: ci-cache-target.sh pack|restore ARCHIVE}
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Git Bash on Windows hands tar `C:\Users\...`, which GNU tar can't `-C` into.
if command -v cygpath >/dev/null 2>&1; then
  cargo_home=$(cygpath -u "$cargo_home")
fi

pack() {
  local result
  if tar --format=pax -cf - target -C "$cargo_home" registry git | gzip -1 | python -c '
import sys

remaining = 1_800_000_000
with open(sys.argv[1], "wb") as archive:
    while chunk := sys.stdin.buffer.read(1024 * 1024):
        remaining -= len(chunk)
        if remaining < 0:
            sys.exit(75)
        archive.write(chunk)
' "$archive"; then
    return 0
  else
    result=$?
    rm -f -- "$archive"
    return "$result"
  fi
}

case "$mode" in
  restore)
    mkdir -p "$cargo_home"
    # Read the archive on stdin: GNU tar takes a `-f` name with a colon
    # (`D:\a\_temp\...` on Windows runners) as host:path and fails.
    # Unpacking takes minutes on Windows, so read the archive only once: target/ goes
    # into the checkout, and the downloaded crates go into Cargo's home. -P allows
    # their absolute names, and S leaves the targets of symbolic links as they are.
    tar -xzPf - --transform "s,^\(registry\|git\)\(/\|\$\),$cargo_home/\1\2,S" < "$archive"
    ;;
  pack)
    mkdir -p "$cargo_home/registry" "$cargo_home/git"
    if pack; then
      echo 'Cache payload: full target'
    elif [ "$?" -eq 75 ]; then
      echo 'Full target exceeds the lane budget; saving dependencies only'
      # Archives have already been uploaded. Keep dependencies and their
      # fingerprints, but drop workspace outputs and incremental state.
      cargo clean --workspace --locked
      rm -rf target/debug/incremental
      if ! pack; then
        echo 'Dependency cache does not fit or could not be packed; skipping save'
        exit 0
      fi
    else
      echo 'Cache could not be packed; skipping save'
      exit 0
    fi
    du -h "$archive"
    echo 'ready=true' >> "${GITHUB_OUTPUT:?set by the cache pack step}"
    ;;
  *) echo "unknown cache mode: $mode" >&2; exit 64 ;;
esac
