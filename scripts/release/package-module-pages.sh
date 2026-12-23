#!/usr/bin/env bash
# Put the documentation page of every module released from this repository into the
# release folder as module-<id>.md, each with a .sha256 file. The documentation site
# reads both from the module's newest GitHub release.
set -euo pipefail

DIST_DIR="${1:?usage: $0 <dist-dir>}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

mkdir -p "$DIST_DIR"
for page in "$ROOT"/docs/module/*.md; do
  [[ -s "$page" ]] || {
    echo "missing or empty module page: ${page}" >&2
    exit 1
  }
  name="module-$(basename "$page")"
  cp "$page" "$DIST_DIR/$name"
  # Run in the folder so that the .sha256 file holds the published name without a path.
  (
    cd "$DIST_DIR"
    shasum -a 256 "$name" > "$name.sha256"
  )
done
