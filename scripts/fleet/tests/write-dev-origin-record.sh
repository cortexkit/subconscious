#!/usr/bin/env bash
set -euo pipefail
finished=

ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
# macOS sets TMPDIR with a trailing slash; drop it so expected paths match the
# normalized ones the writer prints.
tmp_base=${TMPDIR:-/tmp}
TEST_ROOT=$(mktemp -d "${tmp_base%/}/write-dev-origin-record.XXXXXX")
cleanup() {
  local rc=$?
  rm -rf "$TEST_ROOT"
  if [[ $rc -eq 0 && $finished != 1 ]]; then
    printf 'FAIL: development record fixtures exited early\n' >&2
    rc=1
  fi
  exit "$rc"
}
trap cleanup EXIT
umask 022

export HOME="$TEST_ROOT/home" XDG_DATA_HOME="$TEST_ROOT/data home"
export XDG_RUNTIME_DIR="$TEST_ROOT/run" XDG_CONFIG_HOME="$TEST_ROOT/config"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
mkdir -p "$HOME" "$TEST_ROOT/bin"
export PATH="$TEST_ROOT/bin:$PATH"

owner="$TEST_ROOT/owner checkout"
origin="$TEST_ROOT/origin.git"
git init -q -b main "$owner"
git -C "$owner" -c user.name=Fixture -c user.email=fixture@example.invalid \
  commit -qm published --allow-empty
export BUILD_COMMIT
BUILD_COMMIT=$(git -C "$owner" rev-parse HEAD)
git clone -q --bare "$owner" "$origin"
git -C "$owner" remote add origin "$origin"
git -C "$owner" -c user.name=Fixture -c user.email=fixture@example.invalid \
  commit -qm unpublished --allow-empty
unpublished=$(git -C "$owner" rev-parse HEAD)

export PROGRAM="$TEST_ROOT/program image"
printf 'abc' >"$PROGRAM"
sha256=ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
record_dir="$XDG_DATA_HOME/cortexkit/run/dev-origin"
record="$record_dir/widget.json"

# Stub both queries so no test contacts the operator's daemon.
cat >"$TEST_ROOT/bin/ck" <<'STUB'
#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

module = os.environ.get("FIXTURE_MODULE", "widget")
if sys.argv[1:] == ["--json", "provenance", module]:
    pid = 1234
    if marker := os.environ.get("CHANGE_PID_MARKER"):
        marker = Path(marker)
        if marker.exists():
            pid = 5678
        marker.touch()
    print(json.dumps({"modules": [{
        "module_id": module,
        "daemon_observed": {"pid": pid, "spawned_from": os.environ["PROGRAM"],
                            "running_image": {"status": os.environ.get("IMAGE_STATUS", "match")}},
        "module_declared": {"build": {"build_git_sha": os.environ["BUILD_COMMIT"]}},
    }]}))
elif sys.argv[1:] == ["--json", "config", "status"]:
    switches = [] if os.environ.get("RELEASE_DAEMON") else ["dev-placement"]
    print(json.dumps({"status": {"state": "stamped", "development_switches": switches}}))
else:
    sys.exit(64)
STUB
chmod +x "$TEST_ROOT/bin/ck"

run_writer() { bash "$ROOT/scripts/fleet/write-dev-origin-record.sh" "${FIXTURE_MODULE:-widget}" --repo "$owner" "$@"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

expect_refusal() {
  local name=$1 expect=$2 output rc=0
  shift 2
  output=$(run_writer "$@" 2>&1) || rc=$?
  [[ $rc -eq 2 && $output == *"REFUSED: $expect"* && ! -e $record_dir ]] \
    || fail "$name: expected refusal '$expect' and no record directory; exit $rc: $output"
  printf 'PASS: %s\n' "$name"
}

plan=$(printf '  module: widget\n  sha256: %s\n  commit: %s\n  record: %s' "$sha256" "$BUILD_COMMIT" "$record")
output=$(run_writer)
[[ $output == $'Would write development placement record:\n'"$plan" && ! -e $record_dir ]] \
  || fail "dry run should print the complete plan without creating the record directory: $output"
printf 'PASS: dry run\n%s\n' "$output"

BUILD_COMMIT=$unpublished expect_refusal unpublished-commit \
  "commit $unpublished is not on any branch of origin in repository '$owner'" --write
IMAGE_STATUS=mismatch expect_refusal mismatched-image \
  "'widget' running_image.status is 'mismatch', expected 'match'" --write
RELEASE_DAEMON=1 expect_refusal stamped-release-daemon \
  'stamped daemon has no dev-placement' --write
CHANGE_PID_MARKER="$TEST_ROOT/provenance-called" expect_refusal changed-running-pid \
  "running provenance for 'widget' changed while checking the program" --write
expect_refusal unknown-argument "unknown argument '--unknown'" --write --unknown

# A build published from a release branch rather than main counts as published.
git -C "$owner" -c user.name=Fixture -c user.email=fixture@example.invalid \
  commit -qm release --allow-empty
release_commit=$(git -C "$owner" rev-parse HEAD)
git -C "$owner" push -q origin "HEAD:refs/heads/release/1.0"
output=$(BUILD_COMMIT=$release_commit run_writer 2>&1) \
  && [[ $output == *"commit: $release_commit"* && ! -e $record_dir ]] \
  || fail "a commit on an origin release branch should be accepted: $output"
printf 'PASS: release-branch commit\n'

expected=$(printf '{"schema":1,"module_id":"widget","program_sha256":"%s","published_commit":"%s"}' \
  "$sha256" "$BUILD_COMMIT")
output=$(run_writer --write)
[[ $output == $'Writing development placement record:\n'"$plan"$'\n'"$expected" ]] \
  || fail "write should print the plan and the JSON record: $output"
printf '%s' "$expected" >"$TEST_ROOT/expected.json"
cmp "$TEST_ROOT/expected.json" "$record"
python3 - "$record" <<'PY'
import pathlib
import stat
import sys

record = pathlib.Path(sys.argv[1])
assert stat.S_IMODE(record.stat().st_mode) == 0o600, "record mode must be 0600"
assert stat.S_IMODE(record.parent.stat().st_mode) == 0o700, "record directory mode must be 0700"
PY
printf 'PASS: write\n%s\n' "$output"
rm -rf "$record_dir"

# Staged form: the record is for a program file about to be started, and its
# commit comes from that file's own --manifest or --version. Probes must run
# under throwaway XDG directories; TMPDIR keeps those inside the scratch folder.
export TMPDIR="$TEST_ROOT/tmp" PROBE_LOG="$TEST_ROOT/probe.log"
mkdir -p "$TMPDIR"
staged_dir="$TEST_ROOT/staged programs"
mkdir -p "$staged_dir"

# make_program <path> <--manifest output, empty to fail> <--version output>
make_program() {
  local path=$1 manifest=$2 version=$3 manifest_action='exit 1'
  if [[ -n $manifest ]]; then
    manifest_action="printf '%s\\n' '$manifest'"
  fi
  cat >"$path" <<EOF
#!/bin/sh
printf '%s|%s|%s\n' "\$XDG_DATA_HOME" "\$XDG_RUNTIME_DIR" "\$XDG_CONFIG_HOME" >>"\$PROBE_LOG"
case "\$1" in
  --manifest) $manifest_action ;;
  --version) printf '%s\n' '$version' ;;
  *) exit 64 ;;
esac
EOF
  chmod 755 "$path"
}
file_sha256() { python3 -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$1"; }
manifest_for() { printf '{"module_id":"widget","provenance":{"build_git_sha":"%s"}}' "$1"; }

staged="$staged_dir/widget"
make_program "$staged" "$(manifest_for "$BUILD_COMMIT")" 'widget 9.9.9'
staged_sha256=$(file_sha256 "$staged")
[[ $staged_sha256 != "$sha256" ]] || fail 'the staged program must differ from the running image'
staged_plan=$(printf '  module: widget\n  sha256: %s\n  commit: %s\n  record: %s\n  program: %s\n  commit source: %s' \
  "$staged_sha256" "$BUILD_COMMIT" "$record" "$staged" '--manifest provenance.build_git_sha')
spawn_note="The record takes effect when 'widget' next spawns. By then the program at its spawn path must be exactly these bytes, or that spawn gets no development proof."
output=$(run_writer --staged "$staged")
[[ $output == $'Would write development placement record:\n'"$staged_plan"$'\n'"$spawn_note" && ! -e $record_dir ]] \
  || fail "staged dry run should bind the staged program's sha256 without writing: $output"
printf 'PASS: staged dry run\n%s\n' "$output"

staged_expected=$(printf '{"schema":1,"module_id":"widget","program_sha256":"%s","published_commit":"%s"}' \
  "$staged_sha256" "$BUILD_COMMIT")
output=$(run_writer --write --staged "$staged")
[[ $output == $'Writing development placement record:\n'"$staged_plan"$'\n'"$staged_expected"$'\n'"$spawn_note" ]] \
  || fail "staged write should print the plan, the JSON record and the spawn note: $output"
printf '%s' "$staged_expected" >"$TEST_ROOT/staged-expected.json"
cmp "$TEST_ROOT/staged-expected.json" "$record"
rm -rf "$record_dir"
printf 'PASS: staged write\n'

version_only="$staged_dir/version only"
make_program "$version_only" '' "widget 1.2.3 ($BUILD_COMMIT)"
output=$(run_writer --staged "$version_only" 2>&1) \
  && [[ $output == *"sha256: $(file_sha256 "$version_only")"* && $output == *"commit: $BUILD_COMMIT"* \
        && $output == *'commit source: --version'* && ! -e $record_dir ]] \
  || fail "a program without --manifest should fall back to one commit in --version: $output"
printf 'PASS: staged --version fallback\n'

# The release branch pushed above now contains the earlier unpublished commit.
git -C "$owner" -c user.name=Fixture -c user.email=fixture@example.invalid \
  commit -qm 'staged unpublished' --allow-empty
staged_unpublished=$(git -C "$owner" rev-parse HEAD)
unpublished_program="$staged_dir/unpublished"
make_program "$unpublished_program" "$(manifest_for "$staged_unpublished")" ''
expect_refusal staged-unpublished-commit \
  "commit $staged_unpublished is not on any branch of origin in repository '$owner'" --staged "$unpublished_program" --write

no_commit="$staged_dir/no commit"
make_program "$no_commit" '' 'widget 1.2.3'
expect_refusal staged-no-commit \
  "staged program's --version names no 40-hex build commit" --staged "$no_commit" --write

unstamped="$staged_dir/unstamped"
make_program "$unstamped" '{"provenance":{"build_git_sha_absence_reason":"dirty tree"}}' "widget 1.2.3 ($BUILD_COMMIT)"
expect_refusal staged-unstamped-manifest \
  "staged program's --manifest reports no 40-hex build commit (dirty tree)" --staged "$unstamped" --write

dirty_version="$staged_dir/dirty version"
make_program "$dirty_version" '' "widget 1.2.3 ($BUILD_COMMIT-dirty)"
expect_refusal staged-dirty-version \
  "staged program's --version reports a dirty build" --staged "$dirty_version" --write

symlink="$staged_dir/link"
ln -s "$staged" "$symlink"
expect_refusal staged-symlink \
  "staged program is a symlink, not a program file: $symlink" --staged "$symlink" --write

not_executable="$staged_dir/not executable"
cp "$staged" "$not_executable"
chmod 644 "$not_executable"
expect_refusal staged-not-executable \
  "staged program is not executable: $not_executable" --staged "$not_executable" --write

RELEASE_DAEMON=1 expect_refusal staged-stamped-release-daemon \
  'stamped daemon has no dev-placement' --staged "$staged" --write

# Even when the previous proof names the same main digest and revision, a
# standalone writer cannot carry it into a new main record without a card.
cerebellum="$staged_dir/ck-cerebellum"
make_program "$cerebellum" "{\"module_id\":\"cerebellum\",\"provenance\":{\"build_git_sha\":\"$BUILD_COMMIT\"}}" 'ck-cerebellum 9.9.9'
cerebellum_digest=$(file_sha256 "$cerebellum")
companion="$record_dir/cerebellum.companions.json"
cerebellum_record="$record_dir/cerebellum.json"
mkdir -p "$record_dir"
printf 'unlisted helper\n' >"$staged_dir/ck-cerebellum-pim"
printf 'unlisted helper\n' >"$staged_dir/ck-cerebellum-fda"
for form in staged running; do
  args=()
  if [ "$form" = staged ]; then args=(--staged "$cerebellum"); fi
  helper_digest=$(file_sha256 "$staged_dir/ck-cerebellum-pim")
  printf '{"schema":1,"program_sha256":"%s","published_commit":"%s","companions":{"ck-cerebellum-pim":"%s","ck-cerebellum-fda":"%s"}}' \
    "$cerebellum_digest" "$BUILD_COMMIT" "$helper_digest" "$helper_digest" >"$companion"
  chmod 600 "$companion"
  # The fixture also runs under macOS Bash 3, where an empty array under nounset
  # must be expanded with a default.
  PROGRAM="$cerebellum" FIXTURE_MODULE=cerebellum run_writer ${args[@]+"${args[@]}"} >/dev/null
  [[ -f $companion ]] || fail "$form dry run cleared the previous companion record"
  PROGRAM="$cerebellum" FIXTURE_MODULE=cerebellum run_writer ${args[@]+"${args[@]}"} --write >/dev/null
  [[ -f $cerebellum_record && ! -e $companion ]] || fail "$form write carried forward unattested helpers"
  printf 'PASS: %s write invalidates companion proof\n' "$form"
done

# Every probe saw throwaway XDG directories inside the scratch TMPDIR, never
# the test's data home, and the writer removed them afterwards.
[[ -s $PROBE_LOG ]] || fail 'the staged programs were never probed'
while IFS='|' read -r data runtime config; do
  for dir in "$data" "$runtime" "$config"; do
    [[ $dir == "$TMPDIR/dev-origin-probe-"* ]] \
      || fail "a probe ran outside a throwaway directory: $data|$runtime|$config"
  done
done <"$PROBE_LOG"
# Xcode's command line tools, git among them, sometimes write a cache file there.
left=$(ls -A "$TMPDIR" | grep -vx 'xcrun_db' || true)
[[ -z $left ]] || fail "probe directories were left behind: $left"
printf 'PASS: staged probes stayed in throwaway directories\n'
finished=1
