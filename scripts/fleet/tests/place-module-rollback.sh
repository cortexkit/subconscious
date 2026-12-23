#!/usr/bin/env bash
set -euo pipefail
finished=

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
PLACE_SCRIPT="$ROOT/scripts/fleet/place-module.sh"
TEST_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/place-module-rollback.XXXXXX")
finish() {
  local rc=$?
  rm -rf "$TEST_ROOT"
  if [ "$rc" -eq 0 ] && [ "${finished:-}" != 1 ]; then
    echo "place-module-rollback.sh: exited early without finishing" >&2
    rc=1
  fi
  exit "$rc"
}
trap finish EXIT

CASE_NAME=""
CASE_DIR=""
BIN_DIR=""
STAGING=""
STUBS=""
DEST=""
STAMP="20200101T000000Z"
CONTROL="ROLLBACK_TEST_CONTROL"

fail() {
  printf 'FAIL: %s: %s\n' "$CASE_NAME" "$*" >&2
  exit 1
}

assert() {
  "$@" || fail "assertion failed: $*"
}

assert_contains() {
  [[ "$1" == *"$2"* ]] || fail "expected output to contain: $2"
}

new_sandbox() {
  CASE_NAME="$1"
  CASE_DIR="$TEST_ROOT/$CASE_NAME"
  BIN_DIR="$CASE_DIR/bin"
  STAGING="$CASE_DIR/staging"
  STUBS="$CASE_DIR/stubs"
  DEST="$BIN_DIR/ck-demo"
  mkdir -p "$BIN_DIR" "$STAGING" "$STUBS" "$CASE_DIR"/{data,run,config,home,tmp}

  cat >"$STUBS/file" <<'EOF'
#!/usr/bin/env bash
printf 'ELF 64-bit LSB executable\n'
EOF
  cat >"$STUBS/nm" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
  cat >"$STUBS/codesign" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
  cat >"$STUBS/strings" <<'EOF'
#!/usr/bin/env bash
cat "$1"
EOF
  cat >"$STUBS/ck" <<'EOF'
#!/usr/bin/env bash
if [ "$*" = 'stack status --json' ]; then
  echo '{"schema":"ck.stack.status/v1","manager":"running","stopped_by_person":false,"login_start":"on"}'
  exit 0
fi
if [ "${1:-}" = "--ck-cli-face-reserved-names" ]; then
  printf '%s\n' activity catalog config daemon health help machine module provenance quota routes setup upgrade
  exit 0
fi
if [ "${1:-}" = module ] && [ "${2:-}" = status ]; then exit 0; fi
if [ "$*" = 'upgrade --record-current' ]; then
  [ "${FIXTURE_UPDATE:-0}" = 1 ] || exit 3
  echo '20200101-000000-aaaa'
  exit 0
fi
if [ "$1 $2" = 'upgrade --record-step' ]; then
  printf 'record-step %s\n' "$3" >>"$CK_CALLS"
  echo 1
  exit 0
fi
if [ "$1 $2" = 'upgrade --record-done' ]; then
  printf 'record-done %s\n' "$3" >>"$CK_CALLS"
  exit 0
fi
if [ "$*" = '--json config status' ]; then
  case "${CK_CONFIG_STATE:-unstamped}" in
    older) printf 'unknown_control_op — config.status\n' >&2; exit 1 ;;
    oldck) printf "unknown command 'config'. No ck-config in the CortexKit bin folder (~/.local/share/cortexkit/bin, from HOME) or on PATH. Run ck --help.\n" >&2; exit 1 ;;
    inactive) printf 'config_gate_inactive — no config store configured\n' >&2; exit 1 ;;
    broken) printf 'daemon unreachable\n' >&2; exit 3 ;;
    malformed) printf '{broken'; exit 0 ;;
    *) printf '{"status":{"state":"%s","development_switches":%s}}\n' "${CK_CONFIG_STATE:-unstamped}" "${CK_CONFIG_SWITCHES:-[]}" ;;
  esac
  exit 0
fi
if [ "${1:-}" = config ] && [ "${2:-}" = place-program ]; then
  printf 'place-program %s\n' "${3:-}" >>"$CK_CALLS"
  [ "${CK_CONFIG_PLACE_REFUSE:-0}" = 0 ] || exit 1
  [ "$(shasum -a 256 "$4" | cut -d' ' -f1)" = "$5" ] || exit 1
  [ "${6:-}" = "$("$4" --manifest)" ] || { echo 'placed manifest was not recorded' >&2; exit 1; }
  exit 0
fi
if [ "$1 ${2:-}" = '--json provenance' ]; then
  printf '{"modules":[{"daemon_observed":{"pid":%s}}]}\n' "${CK_MODULE_PID:-null}"
  exit 0
fi
if [ "${1:-}" = module ] && { [ "${2:-}" = stop ] || [ "${2:-}" = start ] || [ "${2:-}" = restart ]; }; then
  printf '%s %s\n' "$2" "${3:-}" >>"$CK_CALLS"
  printf 'module %s %s\n' "$2" "${3:-}"
  exit 0
fi
exit 64
EOF
  cat >"$STUBS/sqlite3" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$1 $2" >>"$CK_SQL_CALLS"
if grep -q 'GARBAGE_DATABASE' "$1"; then
  printf 'Error: file is not a database\n' >&2
  exit 1
fi
printf 'ok\n'
EOF
  chmod +x "$STUBS/file" "$STUBS/nm" "$STUBS/codesign" "$STUBS/strings" "$STUBS/ck" "$STUBS/sqlite3"
  : >"$CASE_DIR/ck-calls"
  : >"$CASE_DIR/sqlite-calls"
  write_image "$DEST" '{"cli_faces":[{"name":"agents","binary":"ck-demo"}]}' CURRENT_IMAGE_BYTES
}

write_image() {
  local image="$1" manifest="$2" marker="$3"
  cat >"$image" <<EOF
#!/usr/bin/env bash
if [ "\${1:-}" = "--manifest" ]; then
  printf '%s\\n' '$manifest'
elif [ "\${1:-}" = "--version" ]; then
  printf 'ck-demo $marker\\n'
fi
# $marker
# $CONTROL
EOF
  chmod +x "$image"
}

make_binary_rollback() {
  write_image "$STAGING/ck-demo.rollback-$STAMP" '{"cli_faces":[{"name":"roles","binary":"ck-demo"}]}' ROLLED_BACK_IMAGE_BYTES
  (cd "$STAGING" && shasum -a 256 "ck-demo.rollback-$STAMP" >"ck-demo.rollback-$STAMP.sha256")
}

invoke_script() {
  CK_BIN_DIR="$BIN_DIR" \
  CK_STAGING="$STAGING" \
  CK_CALLS="$CASE_DIR/ck-calls" \
  CK_SQL_CALLS="$CASE_DIR/sqlite-calls" \
  HOME="$CASE_DIR/home" TMPDIR="$CASE_DIR/tmp" \
  XDG_DATA_HOME="$CASE_DIR/data" \
  XDG_RUNTIME_DIR="$CASE_DIR/run" XDG_CONFIG_HOME="$CASE_DIR/config" \
  PATH="$STUBS:$PATH" \
    bash "$PLACE_SCRIPT" "$@"
}

invoke() {
  invoke_script --module demo --dest "$DEST" --rollback "$STAMP" "$@"
}

# The daemon takes the mark from a running module whose record names other bytes.
case_no_restart_leaves_the_running_program_its_record() {
  local record direction output
  for direction in forward rollback; do
    new_sandbox "no-restart-record-$direction"
    make_binary_rollback
    write_image "$STAGING/ck-demo" '{"cli_faces":[]}' STAGED_IMAGE_BYTES
    (cd "$STAGING" && shasum -a 256 ck-demo >ck-demo.sha256)
    record="$CASE_DIR/data/cortexkit/run/dev-origin/demo.json"
    mkdir -p "$(dirname "$record")"
    local args=(--module demo --dest "$DEST" --rollback "$STAMP")
    if [ "$direction" = forward ]; then
      args=(--module demo --dest "$DEST" --staged "$STAGING/ck-demo" --marker STAGED_IMAGE_BYTES --control "$CONTROL" --tool-defs none)
    fi
    printf 'record of the running program' >"$record"
    output=$(CK_MODULE_PID=4242 invoke_script "${args[@]}" --place --no-restart 2>&1) || fail "$direction failed: $output" # nonempty-array: args names the module
    assert_contains "$output" "its record stays as it is"
    assert test "$(cat "$record")" = 'record of the running program'
    # The copies are named by the second, and the next placement comes within the same one.
    find "$STAGING" -name 'ck-demo.rollback-*' ! -name "*$STAMP*" -delete
    # Nothing runs any more, so the record follows the file: this build has no published commit.
    if [ "$direction" = forward ]; then
      write_image "$STAGING/ck-demo" '{"cli_faces":[]}' SECOND_IMAGE_BYTES
      (cd "$STAGING" && shasum -a 256 ck-demo >ck-demo.sha256)
      args=(--module demo --dest "$DEST" --staged "$STAGING/ck-demo" --marker SECOND_IMAGE_BYTES --control "$CONTROL" --tool-defs none)
    fi
    output=$(invoke_script "${args[@]}" --place --no-restart 2>&1) || fail "$direction, stopped, failed: $output" # nonempty-array: args names the module
    assert test ! -e "$record"
  done
}

case_rollback_restores_and_saves_current() {
  new_sandbox rollback-restores-and-saves-current
  make_binary_rollback
  local original_digest output candidate found=0
  original_digest=$(shasum -a 256 "$DEST" | awk '{print $1}')
  ln -s ck-demo "$BIN_DIR/ck-agents"
  output=$(invoke --place --no-restart 2>&1) || { printf '%s\n' "$output" >&2; fail "rollback failed"; }
  assert cmp -s "$DEST" "$STAGING/ck-demo.rollback-$STAMP"
  assert_contains "$output" "placed sha"
  assert_contains "$output" "warm-exec at destination: ck-demo ROLLED_BACK_IMAGE_BYTES"
  assert_contains "$output" "rolled back to $STAMP"
  assert_contains "$output" "cli face: removed ck-agents"
  assert_contains "$output" "cli face: created ck-roles"
  assert test ! -e "$BIN_DIR/ck-agents"
  assert test -L "$BIN_DIR/ck-roles"
  assert test "$(readlink "$BIN_DIR/ck-roles")" = ck-demo
  assert test "$(<"$CASE_DIR/ck-calls")" = ""
  for candidate in "$STAGING"/ck-demo.rollback-*; do
    [ -f "$candidate" ] || continue
    [[ "$candidate" == *.sha256 ]] && continue
    [ "$candidate" = "$STAGING/ck-demo.rollback-$STAMP" ] && continue
    if [ "$(shasum -a 256 "$candidate" | awk '{print $1}')" = "$original_digest" ]; then
      assert test -f "$candidate.sha256"
      (cd "$STAGING" && shasum -c "$(basename "$candidate").sha256" >/dev/null) \
        || fail "new current-binary rollback sidecar did not verify"
      found=1
    fi
  done
  assert test "$found" = 1
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_corrupted_sidecar_refused() {
  new_sandbox corrupted-sidecar-refused
  make_binary_rollback
  local before output count=0 candidate
  before=$(shasum -a 256 "$DEST" | awk '{print $1}')
  printf '%064d  ck-demo.rollback-%s\n' 0 "$STAMP" >"$STAGING/ck-demo.rollback-$STAMP.sha256"
  if output=$(invoke --place --no-restart 2>&1); then fail "corrupted rollback unexpectedly succeeded"; fi
  assert_contains "$output" "rollback sidecar does not verify"
  assert test "$(shasum -a 256 "$DEST" | awk '{print $1}')" = "$before"
  for candidate in "$STAGING"/ck-demo.rollback-*; do
    [ -f "$candidate" ] || continue
    [[ "$candidate" == *.sha256 ]] && continue
    count=$((count + 1))
  done
  assert test "$count" = 1
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_missing_stamp_refused() {
  new_sandbox missing-stamp-refused
  local before output
  before=$(shasum -a 256 "$DEST" | awk '{print $1}')
  if output=$(invoke --place --no-restart 2>&1); then fail "missing rollback unexpectedly succeeded"; fi
  assert_contains "$output" "rollback snapshot not found"
  assert test "$(shasum -a 256 "$DEST" | awk '{print $1}')" = "$before"
  assert test "$(ls -A "$STAGING" | wc -l | tr -d ' ')" = 0
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_restart_without_store_uses_daemon() {
  new_sandbox restart-without-store-uses-daemon
  make_binary_rollback
  local output
  output=$(invoke --place 2>&1) || { printf '%s\n' "$output" >&2; fail "rollback restart failed"; }
  assert test "$(<"$CASE_DIR/ck-calls")" = "restart demo"
  assert_contains "$output" "restart initiated -- verify on a lane opened AFTER this point:"
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_bad_store_restores_current_files() {
  new_sandbox bad-store-restores-current-files
  make_binary_rollback
  local store="$CASE_DIR/data/demo.store.db" before output
  printf 'CURRENT_DATABASE_BYTES\n' >"$store"
  printf 'CURRENT_WAL_BYTES\n' >"$store-wal"
  printf 'CURRENT_SHM_BYTES\n' >"$store-shm"
  printf 'GARBAGE_DATABASE\n' >"$STAGING/demo.store.db.rollback-$STAMP"
  before=$(shasum -a 256 "$DEST" | awk '{print $1}')
  if output=$(invoke --place --restore-store "$store" 2>&1); then fail "garbage store snapshot unexpectedly succeeded"; fi
  assert_contains "$output" "failed PRAGMA integrity_check"
  assert test "$(<"$store")" = CURRENT_DATABASE_BYTES
  assert test "$(<"$store-wal")" = CURRENT_WAL_BYTES
  assert test "$(<"$store-shm")" = CURRENT_SHM_BYTES
  assert test "$(shasum -a 256 "$DEST" | awk '{print $1}')" = "$before"
  assert test "$(<"$CASE_DIR/ck-calls")" = "stop demo"
  assert test "$(wc -l <"$CASE_DIR/sqlite-calls" | tr -d ' ')" = 1
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_good_store_restarts_module() {
  new_sandbox good-store-restarts-module
  make_binary_rollback
  local store="$CASE_DIR/data/demo.store.db" output saved_dir mode
  printf 'CURRENT_DATABASE_BYTES\n' >"$store"
  printf 'CURRENT_WAL_BYTES\n' >"$store-wal"
  printf 'CURRENT_SHM_BYTES\n' >"$store-shm"
  printf 'VALID_DATABASE_SNAPSHOT\n' >"$STAGING/demo.store.db.rollback-$STAMP"
  output=$(invoke --place --restore-store "$store" 2>&1) \
    || { printf '%s\n' "$output" >&2; fail "valid store rollback failed"; }
  assert test "$(<"$store")" = VALID_DATABASE_SNAPSHOT
  # GNU stat can print filesystem data before rejecting BSD's format option.
  # Separate assignments discard that output when the fallback succeeds.
  mode=$(stat -f %Lp "$store" 2>/dev/null) || mode=$(stat -c %a "$store")
  assert test "$mode" = 600
  assert test "$(<"$CASE_DIR/ck-calls")" = $'stop demo\nstart demo'
  assert_contains "$output" "store integrity_check: ok"
  assert_contains "$output" "restart initiated -- verify on a lane opened AFTER this point:"
  local saved_dirs
  saved_dirs=("$STAGING"/.demo.store-set-aside.*)
  saved_dir="${saved_dirs[0]}"
  assert test -f "$saved_dir/demo.store.db"
  assert test -f "$saved_dir/demo.store.db-wal"
  assert test -f "$saved_dir/demo.store.db-shm"
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_dry_run_changes_nothing() {
  new_sandbox dry-run-changes-nothing
  make_binary_rollback
  local before output count=0 candidate
  before=$(shasum -a 256 "$DEST" | awk '{print $1}')
  ln -s ck-demo "$BIN_DIR/ck-agents"
  output=$(invoke --no-restart 2>&1) || { printf '%s\n' "$output" >&2; fail "rollback dry run failed"; }
  assert_contains "$output" "NOTHING placed and NOTHING restarted"
  assert_contains "$output" "would remove ck-agents"
  assert test "$(shasum -a 256 "$DEST" | awk '{print $1}')" = "$before"
  assert test "$(readlink "$BIN_DIR/ck-agents")" = ck-demo
  for candidate in "$STAGING"/ck-demo.rollback-*; do
    [ -f "$candidate" ] || continue
    [[ "$candidate" == *.sha256 ]] && continue
    count=$((count + 1))
  done
  assert test "$count" = 1
  assert test "$(<"$CASE_DIR/ck-calls")" = ""
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_config_gate_preflight() {
  local state before output
  for state in older oldck inactive unstamped stamped broken malformed store_unverified; do
    new_sandbox "config-gate-$state"
    make_binary_rollback
    before=$(shasum -a 256 "$DEST" | awk '{print $1}')
    if output=$(CK_CONFIG_STATE="$state" invoke --place 2>&1); then
      case "$state" in older|oldck|inactive|unstamped) ;; *) fail "$state unexpectedly placed" ;; esac
      assert test "$(<"$CASE_DIR/ck-calls")" = 'restart demo'
      assert test "$(shasum -a 256 "$DEST" | awk '{print $1}')" != "$before"
      if [ "$state" = older ] || [ "$state" = inactive ]; then
        assert_contains "$output" 'config gate inactive on this daemon; placing as before'
      fi
      if [ "$state" = oldck ]; then
        assert_contains "$output" 'this ck has no config command'
      fi
    else
      case "$state" in stamped|broken|malformed|store_unverified) ;; *) fail "$state unexpectedly refused: $output" ;; esac
      assert_contains "$output" 'REFUSED:'
      assert test "$(shasum -a 256 "$DEST" | awk '{print $1}')" = "$before"
      assert test "$(<"$CASE_DIR/ck-calls")" = ''
    fi
    printf 'PASS: %s\n' "$CASE_NAME"
  done
}

case_config_gate_placement_order() {
  local refused output
  for refused in 0 1; do
    new_sandbox "config-gate-placement-$refused"
    make_binary_rollback
    if output=$(CK_CONFIG_STATE=stamped CK_CONFIG_SWITCHES='["dev-placement"]' CK_CONFIG_PLACE_REFUSE="$refused" invoke --place 2>&1); then
      [ "$refused" = 0 ] || fail 'refused placement restarted'
      assert test "$(<"$CASE_DIR/ck-calls")" = $'place-program demo\nrestart demo'
    else
      [ "$refused" = 1 ] || fail "placement failed: $output"
      assert test "$(<"$CASE_DIR/ck-calls")" = 'place-program demo'
    fi
    assert_contains "$output" 'equals rollback snapshot'
    printf 'PASS: %s\n' "$CASE_NAME"
  done
}

case_config_gate_forward_and_install() {
  local install output
  for install in 0 1; do
    new_sandbox "config-gate-forward-install-$install"
    write_image "$STAGING/staged" '{"cli_faces":[]}' STAGED_IMAGE_BYTES
    # Execute the production placement tail with the already-passed arm inputs.
    # Signing and currency arms have their own fixtures; no daemon is contacted.
    mkdir "$CASE_DIR/lib"
    cp "$ROOT/scripts/fleet/lib/dev_origin_record.py" "$CASE_DIR/lib/"
    python3 - "$PLACE_SCRIPT" "$CASE_DIR/tail.sh" <<'PY'
import pathlib,sys
source=pathlib.Path(sys.argv[1]).read_text()
functions=[]
for name in ("config_gate_preflight", "probe_cli_faces", "record_program_placement", "module_runs", "update_dev_origin_record", "settle_dev_origin_record", "invalidate_dev_origin_companions"):
    body=source.split(name+"() {\n",1)[1].split("\n}\n",1)[0]
    functions.append(name+"() {\n"+body+"\n}\n")
tail=source.split('\nfind_staged_map() {\n',1)[1]
tail='find_staged_map() {\n'+tail.split('\nif [ "$RESTART" -eq 1 ]; then',1)[0]
pathlib.Path(sys.argv[2]).write_text('set -euo pipefail\nsay() { printf "%s\\n" "$*"; }\nrefuse() { say "REFUSED: $*"; exit 2; }\nreconcile_cli_faces() { :; }\n'+''.join(functions)+'config_gate_preflight\n'+tail)
PY
    if [ "$install" -eq 1 ]; then rm "$DEST"; fi
    output=$(CK_CONFIG_STATE=stamped CK_CONFIG_SWITCHES='["dev-placement"]' \
      CK_CALLS="$CASE_DIR/ck-calls" PATH="$STUBS:$PATH" INSTALL="$install" RESTART=1 \
      MODULE=demo DEST="$DEST" STAGED="$CASE_DIR/staging/staged" STAGING="$STAGING" \
      HOME="$CASE_DIR/home" TMPDIR="$CASE_DIR/tmp" XDG_DATA_HOME="$CASE_DIR/data" \
      XDG_RUNTIME_DIR="$CASE_DIR/run" XDG_CONFIG_HOME="$CASE_DIR/config" \
      published_commit='' origin_reason='no verified published commit' \
      MIGRATES='' PATH_FACE='' UPDATE='' bash "$CASE_DIR/tail.sh" 2>&1) \
      || fail "forward placement failed: $output"
    assert_contains "$output" 'equals staged'
    if [ "$install" -eq 1 ]; then
      assert_contains "$output" 'ck config plan'
      assert_contains "$output" 'ck config apply <digest>'
      assert test "$(<"$CASE_DIR/ck-calls")" = ''
      if [[ "$output" == *'ck module rescan'* ]]; then fail 'stamped install named rescan'; fi
    else
      assert test "$(<"$CASE_DIR/ck-calls")" = 'place-program demo'
    fi
    printf 'PASS: %s\n' "$CASE_NAME"
  done
}

make_companion_card() {
  local module=${1:-cerebellum} exe="ck-${1:-cerebellum}"
  DEST="$BIN_DIR/$exe"
  CARD_DIR="$STAGING/card"
  STAGED="$CARD_DIR/$exe"
  CARD_COMMIT=0123456789abcdef0123456789abcdef01234567
  COMPANION_RECORD="$CASE_DIR/data/cortexkit/run/dev-origin/cerebellum.companions.json"
  mkdir "$CARD_DIR"
  write_image "$DEST" '{"cli_faces":[]}' CURRENT_IMAGE_BYTES
  write_image "$STAGED" "{\"cli_faces\":[],\"provenance\":{\"build_git_sha\":\"$CARD_COMMIT\"}}" STAGED_IMAGE_BYTES
  printf 'stage=card\nrevision=%s\n' "$CARD_COMMIT" >"$STAGING/$module.current"
  printf '#!/bin/sh\ntouch "%s"\n# PIM\n' "$CASE_DIR/helper-executed" >"$CARD_DIR/ck-cerebellum-pim"
  printf '#!/bin/sh\ntouch "%s"\n# FDA\n' "$CASE_DIR/helper-executed" >"$CARD_DIR/ck-cerebellum-fda"
  chmod 755 "$CARD_DIR/ck-cerebellum-pim" "$CARD_DIR/ck-cerebellum-fda"
  cp "$CARD_DIR/ck-cerebellum-pim" "$CARD_DIR/ck-cerebellum-fda" "$BIN_DIR"
  (cd "$CARD_DIR" && shasum -a 256 "$exe" >"$exe.sha256" \
    && shasum -a 256 "$exe" ck-cerebellum-pim ck-cerebellum-fda >"$exe.sha256.postsign")
}

invoke_forward() {
  invoke_script --module "$1" --staged "$STAGED" --dest "$DEST" \
    --marker STAGED_IMAGE_BYTES --control "$CONTROL" --tool-defs none \
    --place --no-restart --reexec-safe
}

seed_companion() {
  mkdir -p "$(dirname "$COMPANION_RECORD")"
  printf 'previous companion evidence\n' >"$COMPANION_RECORD"
  chmod 600 "$COMPANION_RECORD"
}

case_companion_card() {
  local variant=$1 output rc=0 pinned
  new_sandbox "$variant"
  make_companion_card
  seed_companion
  case "$variant" in
    companion-card-published|companion-card-recorded-update) ;;
    companion-card-unlisted) rm "$STAGED.sha256.postsign" ;;
    companion-card-mismatch) printf 'different installed file\n' >"$BIN_DIR/ck-cerebellum-fda" ;;
    companion-card-duplicate)
      (cd "$CARD_DIR" && shasum -a 256 ck-cerebellum-fda >>"$STAGED.sha256.postsign") ;;
    companion-card-alias)
      (cd "$CARD_DIR" && shasum -a 256 ./ck-cerebellum-pim >>"$STAGED.sha256.postsign") ;;
    companion-card-corrupt)
      printf 'not the verified staged bytes\n' >>"$CARD_DIR/ck-cerebellum-fda" ;;
    companion-card-changed-after-gate)
      pinned="$STAGED.sha256.postsign"
      mv "$pinned" "$pinned.later"
      cp "$STAGED.sha256" "$pinned"
      printf '[ ! -f "%s.later" ] || mv "%s.later" "%s"\n' "$pinned" "$pinned" "$pinned" >>"$STUBS/file" ;;
    companion-card-main-changed-after-gate)
      printf 'if [ ! -e "%s/main-mutated" ]; then\n' "$CASE_DIR" >>"$STUBS/file"
      printf '  touch "%s/main-mutated"\n  echo "# replaced after verification" >>"%s"\nfi\n' \
        "$CASE_DIR" "$STAGED" >>"$STUBS/file" ;;
    *) fail 'unexpected fixture' ;;
  esac
  if [ "$variant" = companion-card-recorded-update ]; then
    output=$(FIXTURE_UPDATE=1 invoke_forward cerebellum 2>&1) || fail "placement failed: $output"
    assert test "$(<"$CASE_DIR/ck-calls")" = $'record-step file\nrecord-done 1'
  else
    output=$(invoke_forward cerebellum 2>&1) || rc=$?
  fi
  if [ "$variant" = companion-card-corrupt ]; then
    assert test "$rc" = 2
    assert_contains "$output" 'staged sidecar does not verify its own artifact:'
    assert test "$(<"$COMPANION_RECORD")" = 'previous companion evidence'
  else
    [ "$rc" = 0 ] || fail "placement failed ($rc): $output"
    assert_contains "$output" 'equals staged'
    assert cmp -s "$DEST" "$STAGED"
    assert test -f "${COMPANION_RECORD%.companions.json}.json"
    if [ "$variant" = companion-card-published ]; then
      python3 - "$COMPANION_RECORD" "$STAGED" "$CARD_COMMIT" <<'PY'
import hashlib
import json
import os
from pathlib import Path
import stat
import sys

record, staged = map(Path, sys.argv[1:3])
commit = sys.argv[3]
assert record.stat().st_uid == os.getuid()
assert stat.S_IMODE(record.stat().st_mode) == 0o600
expected = {"schema": 1, "program_sha256": hashlib.sha256(staged.read_bytes()).hexdigest(),
            "published_commit": commit, "companions": {
                name: hashlib.sha256((staged.parent / name).read_bytes()).hexdigest()
                for name in ("ck-cerebellum-pim", "ck-cerebellum-fda")}}
assert json.loads(record.read_text()) == expected
PY
    else
      assert test ! -e "$COMPANION_RECORD"
    fi
  fi
  assert test ! -e "$CASE_DIR/helper-executed"
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_companion_interrupted() {
  new_sandbox companion-interrupted
  make_companion_card
  seed_companion
  local real_mv output rc=0
  real_mv=$(command -v mv)
  cat >"$STUBS/mv" <<EOF
#!/usr/bin/env bash
set -e
"$real_mv" "\$@"
if [ "\$*" = "$DEST.tmp $DEST" ]; then
  test ! -e "$COMPANION_RECORD"
  kill -TERM "\$PPID"
fi
EOF
  chmod 755 "$STUBS/mv"
  output=$(invoke_forward cerebellum 2>&1) || rc=$?
  [ "$rc" = 143 ] || fail "expected interruption after replacing main, got $rc: $output"
  assert cmp -s "$DEST" "$STAGED"
  assert test ! -e "$COMPANION_RECORD"
  assert test ! -e "${COMPANION_RECORD%.companions.json}.json"
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_companion_post_swap_failure() {
  new_sandbox companion-post-swap-failure
  make_companion_card
  seed_companion
  local output
  if output=$(CK_CONFIG_STATE=stamped CK_CONFIG_SWITCHES='["dev-placement"]' \
      CK_CONFIG_PLACE_REFUSE=1 invoke_forward cerebellum 2>&1); then
    fail 'placement verification unexpectedly succeeded'
  fi
  assert_contains "$output" 'config.place_program refused after placement;'
  assert cmp -s "$DEST" "$STAGED"
  assert test ! -e "$COMPANION_RECORD"
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_companion_rollback() {
  new_sandbox companion-rollback
  make_companion_card
  seed_companion
  local snapshot="$STAGING/ck-cerebellum.rollback-$STAMP" output
  write_image "$snapshot" '{"cli_faces":[]}' ROLLED_BACK_IMAGE_BYTES
  (cd "$STAGING" && shasum -a 256 "${snapshot##*/}" >"$snapshot.sha256")
  output=$(invoke_script --module cerebellum --dest "$DEST" --rollback "$STAMP" \
    --place --no-restart --reexec-safe 2>&1) || fail "rollback failed: $output"
  assert_contains "$output" "rolled back to $STAMP"
  assert cmp -s "$DEST" "$snapshot"
  assert test ! -e "$COMPANION_RECORD"
  printf 'PASS: %s\n' "$CASE_NAME"
}

case_companions_ignored_for_unrelated_module() {
  new_sandbox companion-unrelated-placement
  make_companion_card demo
  seed_companion
  local output baseline snapshot="$STAGING/ck-demo.rollback-20200102T000000Z"
  printf '#!/bin/sh\necho 20200102T000000Z\n' >"$STUBS/date"
  chmod 755 "$STUBS/date"
  mv "$STAGED.sha256.postsign" "$CASE_DIR/complete-sidecar"
  cp "$STAGED.sha256" "$STAGED.sha256.postsign"
  baseline=$(invoke_forward demo 2>&1) || fail "baseline placement failed: $baseline"
  cp "$snapshot" "$DEST"
  rm "$snapshot" "$snapshot.sha256"
  mv "$CASE_DIR/complete-sidecar" "$STAGED.sha256.postsign"
  output=$(invoke_forward demo 2>&1) || fail "placement failed: $output"
  [ "$output" = "$baseline" ] || fail "unrelated placement output changed: $output"
  assert test "$(<"$COMPANION_RECORD")" = 'previous companion evidence'
  assert test ! -e "$(dirname "$COMPANION_RECORD")/demo.companions.json"
  printf 'PASS: %s\n' "$CASE_NAME"
}

run_case() {
  case "$1" in
    config-gate-preflight) case_config_gate_preflight ;;
    config-gate-placement-order) case_config_gate_placement_order ;;
    config-gate-forward-and-install) case_config_gate_forward_and_install ;;
    rollback-restores-and-saves-current) case_rollback_restores_and_saves_current ;;
    no-restart-leaves-the-running-program-its-record) case_no_restart_leaves_the_running_program_its_record ;;
    corrupted-sidecar-refused) case_corrupted_sidecar_refused ;;
    missing-stamp-refused) case_missing_stamp_refused ;;
    restart-without-store-uses-daemon) case_restart_without_store_uses_daemon ;;
    bad-store-restores-current-files) case_bad_store_restores_current_files ;;
    good-store-restarts-module) case_good_store_restarts_module ;;
    dry-run-changes-nothing) case_dry_run_changes_nothing ;;
    companion-card-*) case_companion_card "$1" ;;
    companion-interrupted) case_companion_interrupted ;;
    companion-post-swap-failure) case_companion_post_swap_failure ;;
    companion-rollback) case_companion_rollback ;;
    companion-unrelated-placement) case_companions_ignored_for_unrelated_module ;;
    *) printf 'unknown test case: %s\n' "$1" >&2; exit 2 ;;
  esac
}

if [ "$#" -eq 0 ] || [ "$1" = all ]; then
  for test_case in \
    config-gate-preflight \
    config-gate-placement-order \
    config-gate-forward-and-install \
    rollback-restores-and-saves-current \
    no-restart-leaves-the-running-program-its-record \
    corrupted-sidecar-refused \
    missing-stamp-refused \
    restart-without-store-uses-daemon \
    bad-store-restores-current-files \
    good-store-restarts-module \
    dry-run-changes-nothing \
    companion-card-published \
    companion-card-unlisted \
    companion-card-mismatch \
    companion-card-duplicate \
    companion-card-alias \
    companion-card-corrupt \
    companion-card-changed-after-gate \
    companion-card-main-changed-after-gate \
    companion-card-recorded-update \
    companion-interrupted \
    companion-post-swap-failure \
    companion-rollback \
    companion-unrelated-placement; do
    run_case "$test_case"
  done
else
  run_case "$1"
fi
finished=1
