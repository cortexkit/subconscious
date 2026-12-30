#!/usr/bin/env bash
# Check the actual ZIPs on Intel after signing and packing on Apple silicon.
set -euo pipefail
dist="${1:?usage: $0 <archive-dir> [--notarized]}"
notarized="${2:-}"
[[ -z "$notarized" || "$notarized" == --notarized ]] || exit 2
scripts="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ "$(uname -sm)" != 'Darwin x86_64' || "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" == 1 ]]; then
  echo 'Run the Intel release checks on an Intel Mac.' >&2
  exit 1
fi

# The hardened runtime must start from a copy outside the per-user TMPDIR,
# where macOS can delay its first system-policy check.
work="$(mktemp -d /tmp/subc-archives.XXXXXX)"
finished=
cleanup() {
  local rc=$?
  rm -rf "$work"
  if [ "$rc" -eq 0 ] && [ "${finished:-}" != 1 ]; then
    rc=1
  fi
  exit "$rc"
}
trap cleanup EXIT
export XDG_DATA_HOME="$work/data" XDG_CONFIG_HOME="$work/config" XDG_RUNTIME_DIR="$work/run"

for program in ck ck-subc ck-subc-mcp ck-script-runner-bun ck-script-runner-python ck-nats-server ck-nats-engine ck-bus ck-menu ck-mcp-stdio-adapter ck-sandbox-launch; do
  archive="$program-darwin-x64.zip"
  (cd "$dist" && shasum -a 256 -c "$archive.sha256")
  ditto -x -k "$dist/$archive" "$work"
  bundle=
  case "$program" in
    ck-subc) bundle=Subconscious.app ;;
    ck-menu) bundle=CortexKit.app ;;
  esac
  path="$work/$program"
  if [[ -n "$bundle" ]]; then
    codesign --verify --strict --verbose=2 "$work/$bundle"
    if [[ "$notarized" == --notarized ]]; then
      xcrun stapler validate "$work/$bundle"
    fi
    path="$work/$bundle/Contents/MacOS/$program"
  else
    codesign --verify --strict --verbose=2 "$path"
  fi
  [[ "$(lipo -archs "$path")" == x86_64 ]]
  version="$("$path" --version)"
  [[ -n "$version" ]]
  case "$program" in
    ck)
      [[ "$version" == 'ck '* && "$("$path" --ck-build-shape)" == 'test-support: off' ]]
      core_version=${version#ck }
      ;;
    ck-menu) [[ "$version" == "ck-menu $core_version" ]] ;;
  esac
  echo "signed $program runs: $version"
done

python3 "$scripts/check_doctor_manifests.py" "$work"
if [[ "$notarized" == --notarized ]]; then
  python3 "$scripts/check_recognised_alfonso.py" "$work/Subconscious.app/Contents/MacOS/ck-subc"
else
  python3 "$scripts/check_recognised_alfonso.py" "$work/Subconscious.app/Contents/MacOS/ck-subc" --rehearsal
fi
bash "$scripts/../../clients/script-runner-python/tests/smoke-signed.sh" "$work/ck-script-runner-python" "$(command -v python3)"
finished=1
