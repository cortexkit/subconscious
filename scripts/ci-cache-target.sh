#!/usr/bin/env bash
# The build cache of the test archives: the crates from outside this workspace, built.
#
#   build SUITE      builds them for a suite of ci-nextest.sh, into an empty target folder
#   pack ARCHIVE     packs the target folder and the downloaded crates
#   restore ARCHIVE  unpacks both
#
# Our own crates are left out: they change with every commit, and with them the folder
# has more than 30 GB. Four lanes share a budget of 7.2 GB, which leaves room for the
# other caches of this repository.
set -euo pipefail
usage='usage: ci-cache-target.sh build SUITE|pack ARCHIVE|restore ARCHIVE'
mode=${1:?$usage}
argument=${2:?$usage}
target_dir=${CARGO_TARGET_DIR:-$PWD/target}
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Git Bash on Windows hands tar `C:\Users\...`, which GNU tar can't `-C` into.
if command -v cygpath >/dev/null 2>&1; then
  target_dir=$(cygpath -u "$target_dir")
  cargo_home=$(cygpath -u "$cargo_home")
fi

case "$mode" in
  build)
    scripts=$PWD/scripts
    stub=$(mktemp -d)
    python "$scripts/ci-dependencies.py" stub "$stub"
    cd "$stub"
    # ci-nextest.sh asks git for the root of the checkout.
    git init --quiet
    # The very commands that build the tests and their helper programs, so a new one
    # needs no second place where its dependencies are listed.
    for part in fixtures archive; do
      CARGO_TARGET_DIR=$target_dir bash "$scripts/ci-nextest.sh" "$part" "$argument" "$stub/archives"
    done
    CARGO_TARGET_DIR=$target_dir cargo clean --workspace --locked
    cd /
    rm -rf -- "$stub"
    ;;
  pack)
    mkdir -p "$cargo_home/registry" "$cargo_home/git"
    if tar --format=pax -cf - -C "$(dirname "$target_dir")" target -C "$cargo_home" registry git | gzip -1 | python -c '
import sys

remaining = 1_800_000_000
with open(sys.argv[1], "wb") as archive:
    while chunk := sys.stdin.buffer.read(1024 * 1024):
        remaining -= len(chunk)
        if remaining < 0:
            sys.exit(75)
        archive.write(chunk)
' "$argument"; then
      du -h "$argument"
      echo 'ready=true' >> "${GITHUB_OUTPUT:?set by the cache pack step}"
    else
      rm -f -- "$argument"
      echo "::warning::The build cache is over its limit or can't be packed, so none is saved. Test builds stay correct, but build more crates."
    fi
    ;;
  restore)
    mkdir -p "$cargo_home"
    # Read the archive on stdin: GNU tar takes a `-f` name with a colon
    # (`D:\a\_temp\...` on Windows runners) as host:path and fails.
    # Unpacking takes minutes on Windows, so read the archive only once: target/ goes
    # into the checkout, and the downloaded crates go into Cargo's home. -P allows
    # their absolute names, and S leaves the targets of symbolic links as they are.
    tar -xzPf - --transform "s,^\(registry\|git\)\(/\|\$\),$cargo_home/\1\2,S" < "$argument"
    ;;
  *) echo "$usage" >&2; exit 64 ;;
esac
