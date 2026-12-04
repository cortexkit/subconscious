#!/usr/bin/env bash
set -euo pipefail

case "$#:${1:-}" in
  0:) ;;
  1:--replay) ;;
  *) echo "Usage: $0 [--replay]" >&2; exit 2 ;;
esac

# Resolve paths given by the caller before entering the npm package directory.
if [[ -n ${CK_BIN:-} && $CK_BIN != /* ]]; then
  export CK_BIN="$PWD/$CK_BIN"
fi
cd -- "$(dirname -- "$0")/.."

export NEXT_TELEMETRY_DISABLED=1
if [[ ${1:-} != --replay ]]; then
  npm ci
  npm run assemble
else
  node scripts/check-public-text.ts
fi

# Only the export is isolated: dependency installation and release retrieval
# need a network, but the compiled pages must depend solely on local inputs.
if [[ ${DOCS_SITE_OFFLINE:-} == 1 ]]; then
  # Turbopack uses loopback to talk to its workers. The new namespace still
  # has no external interfaces or routes.
  exec unshare -rn -- bash -c 'ip link set lo up && exec ./node_modules/.bin/next build'
fi
exec ./node_modules/.bin/next build
