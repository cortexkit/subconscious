#!/usr/bin/env bash
set -euo pipefail
finished=
tool_dir=

finish() {
  local rc=$?
  if [[ -n "$tool_dir" ]]; then
    rm -rf "$tool_dir"
  fi
  if [ "$rc" -eq 0 ] && [ "${finished:-}" != 1 ]; then
    echo "check-published-crate-semver.sh: exited early without finishing" >&2
    rc=1
  fi
  exit "$rc"
}
trap finish EXIT

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
candidates=$(bash scripts/release/unpublished-wire-crates.sh --semver-candidates "$@")
if [[ -z "$candidates" ]]; then
  echo "No bumped crates with a crates.io baseline to check"
  finished=1
  exit 0
fi

# Pin the Linux x86-64 release binary used by both CI and the publisher.
tool_version=0.51.0
tool_sha256=cacadafaa5cd27ae6d05a74a103266917ebab4c5e43c898360e177d4fbf06a65
tool_dir=$(mktemp -d)
archive="$tool_dir/cargo-semver-checks.tar.gz"
# GitHub's release download sometimes answers a status curl does not count as
# transient (a 618 once failed a publish), so retry on every error.
curl --fail --silent --show-error --location --retry 4 --retry-all-errors --connect-timeout 10 --max-time 120 \
  --output "$archive" \
  "https://github.com/obi1kenobi/cargo-semver-checks/releases/download/v${tool_version}/cargo-semver-checks-x86_64-unknown-linux-gnu.tar.gz"
printf '%s  %s\n' "$tool_sha256" "$archive" | sha256sum --check
tar -xzf "$archive" -C "$tool_dir" cargo-semver-checks
checker="$tool_dir/cargo-semver-checks"
"$checker" semver-checks --version

failed=0
while read -r crate version baseline; do
  echo "Checking $crate $baseline -> $version for public API compatibility"
  # Build the baseline from the commit that published it, where its sibling
  # crates resolve as the path dependencies they were then. A crates.io
  # baseline is resolved fresh, so one sibling patch that broke compatibility
  # (subc-transport 0.18.5 and 0.18.6 each moved to a newer subc-protocol)
  # makes the old release fail to build and blocks every later release of
  # crates that depend on it. Without the tag, fall back to crates.io.
  tag="$crate-v$baseline"
  git rev-parse --verify --quiet "refs/tags/$tag^{commit}" >/dev/null \
    || git fetch --quiet --no-tags origin "refs/tags/$tag:refs/tags/$tag" 2>/dev/null || true
  if git rev-parse --verify --quiet "refs/tags/$tag^{commit}" >/dev/null; then
    baseline_args=(--baseline-rev "$tag")
  else
    echo "No tag $tag here; comparing against crates.io $baseline"
    baseline_args=(--baseline-version "$baseline")
  fi
  # Let the tool classify the bump from both versions. A 0.x patch (x > 0)
  # is a minor change to the tool, so breaking API lints still run.
  if ! "$checker" semver-checks check-release --manifest-path "crates/$crate/Cargo.toml" \
    --package "$crate" "${baseline_args[@]}"; then # nonempty-array: both branches set two words
    echo "Semver check failed for $crate $baseline -> $version" >&2
    failed=1
  fi
done <<< "$candidates"
finished=1
if ((failed)); then
  exit 1
fi
