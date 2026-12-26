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

make_store_rollback() {
  printf '%s\n' "$1" >"$STAGING/demo.store.db.rollback-$STAMP"
  (cd "$STAGING" && shasum -a 256 "demo.store.db.rollback-$STAMP" >"demo.store.db.rollback-$STAMP.sha256")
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
  printf 'CURRENT_JOURNAL_BYTES\n' >"$store-journal"
  make_store_rollback GARBAGE_DATABASE
  before=$(shasum -a 256 "$DEST" | awk '{print $1}')
  if output=$(invoke --place --restore-store "$store" 2>&1); then fail "garbage store snapshot unexpectedly succeeded"; fi
  assert_contains "$output" "failed PRAGMA integrity_check"
  assert test "$(<"$store")" = CURRENT_DATABASE_BYTES
  assert test "$(<"$store-wal")" = CURRENT_WAL_BYTES
  assert test "$(<"$store-shm")" = CURRENT_SHM_BYTES
  assert test "$(<"$store-journal")" = CURRENT_JOURNAL_BYTES
  assert test "$(shasum -a 256 "$DEST" | awk '{print $1}')" = "$before"
  assert test "$(<"$CASE_DIR/ck-calls")" = "stop demo"
  assert test "$(wc -l <"$CASE_DIR/sqlite-calls" | tr -d ' ')" = 1
  printf 'PASS: %s\n' "$CASE_NAME"
}

# Another whole database passes integrity_check, so only the checksum tells it apart.
case_unproven_store_refused_before_stop() {
  local variant store before output listing words
  for variant in changed no-checksum; do
    new_sandbox "unproven-store-$variant"
    make_binary_rollback
    make_store_rollback VALID_DATABASE_SNAPSHOT
    store="$CASE_DIR/data/demo.store.db"
    printf 'CURRENT_DATABASE_BYTES\n' >"$store"
    case "$variant" in
      changed)
        printf 'ANOTHER_VALID_DATABASE\n' >"$STAGING/demo.store.db.rollback-$STAMP"
        words='its checksum differs' ;;
      no-checksum)
        rm "$STAGING/demo.store.db.rollback-$STAMP.sha256"
        words='write the file and run the rollback again' ;;
    esac
    before=$(shasum -a 256 "$DEST" | awk '{print $1}')
    listing=$(ls -A "$STAGING")
    if output=$(invoke --place --restore-store "$store" 2>&1); then fail "unproven store snapshot was restored"; fi
    assert_contains "$output" "$words"
    assert test "$(<"$store")" = CURRENT_DATABASE_BYTES
    assert test "$(shasum -a 256 "$DEST" | awk '{print $1}')" = "$before"
    assert test "$(ls -A "$STAGING")" = "$listing"
    assert test "$(<"$CASE_DIR/ck-calls")" = ''
    printf 'PASS: %s\n' "$CASE_NAME"
  done
}

case_good_store_restarts_module() {
  new_sandbox good-store-restarts-module
  make_binary_rollback
  local store="$CASE_DIR/data/demo.store.db" output saved_dir mode
  printf 'CURRENT_DATABASE_BYTES\n' >"$store"
  printf 'CURRENT_WAL_BYTES\n' >"$store-wal"
  printf 'CURRENT_SHM_BYTES\n' >"$store-shm"
  printf 'CURRENT_JOURNAL_BYTES\n' >"$store-journal"
  make_store_rollback VALID_DATABASE_SNAPSHOT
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
  # SQLite would roll a journal that stays into the restored store.
  assert test -f "$saved_dir/demo.store.db-journal"
  assert test ! -e "$store-journal"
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
for name in ("config_gate_preflight", "probe_cli_faces", "record_program_placement", "module_runs", "update_dev_origin_record", "settle_dev_origin_record", "invalidate_dev_origin_companions", "put_program"):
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
      STAGED_APP='' LIVE_APP='' MAP_BASE="$CASE_DIR/staging/staged" \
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

# A stage with the program in an app: write_app <stage> <name> <marker>
write_app() {
  local app="$1/$2.app"
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
  write_image "$app/Contents/MacOS/ck-demo" '{"cli_faces":[{"name":"agents","binary":"ck-demo"}]}' "$3"
  printf 'plist of %s\n' "$3" >"$app/Contents/Info.plist"
  ln -s ../Info.plist "$app/Contents/Resources/inside"
  (cd "$1" && shasum -a 256 "$2.app/Contents/MacOS/ck-demo" >"$2.app.sha256")
}

new_app_sandbox() {
  new_sandbox "$1"
  # macOS signs the app as a whole; this stands in for the checks on it.
  cat >"$STUBS/codesign" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  '-dvv '*.app) printf 'Identifier=%s\n' "${APP_IDENTIFIER:-io.cortexkit.demo}" >&2 ;;
  '--verify --strict '*) [ "${APP_SIGNATURE:-good}" = good ] ;;
esac
EOF
  # Snapshots are named by the second, and these placements take less than one.
  cat >"$STUBS/date" <<'EOF'
#!/usr/bin/env bash
if [ "$*" = '-u +%Y%m%dT%H%M%SZ' ]; then
  count=$(($(cat "$CK_CALLS.clock" 2>/dev/null || echo 0) + 1))
  echo "$count" >"$CK_CALLS.clock"
  printf '20300101T0000%02dZ\n' "$count"
else
  exec /bin/date "$@"
fi
EOF
  chmod +x "$STUBS/date"
  printf '{"ck-demo":"demo","ck-demo-helper":"demo"}\n' >"$CASE_DIR/module-apps.json"
  export CK_MODULE_APPS="$CASE_DIR/module-apps.json"
}

place_app() {
  local stage="$1" name="$2" marker="$3"
  shift 3
  invoke_script --module demo --dest "$DEST" --staged "$stage/$name.app" \
    --marker "$marker" --control "$CONTROL" --tool-defs none "$@"
}

place_plain() {
  local stage="$CASE_DIR/stage-$1"
  mkdir -p "$stage"
  write_image "$stage/ck-demo" '{"cli_faces":[{"name":"agents","binary":"ck-demo"}]}' "$1"
  (cd "$stage" && shasum -a 256 ck-demo >ck-demo.sha256)
  invoke_script --module demo --dest "$DEST" --staged "$stage/ck-demo" \
    --marker "$1" --control "$CONTROL" --tool-defs none --place --no-restart
}

# What lies in bin/ and apps/: every path with its link text or content.
installed_state() {
  (cd "$CASE_DIR" && { find bin apps 2>/dev/null || true; } | LC_ALL=C sort | while IFS= read -r path; do
    if [ -L "$path" ]; then printf '%s -> %s\n' "$path" "$(readlink "$path")"
    elif [ -f "$path" ]; then printf '%s %s\n' "$path" "$(shasum -a 256 <"$path")"
    else printf '%s/\n' "$path"; fi
  done)
}

# The stamp of the snapshot that holds this text in its program.
snapshot_of() {
  local found
  found=$(grep -rl --include='ck-demo*' -- "$1" "$STAGING" | grep -v sha256 | sed 's|.*ck-demo\.rollback-||; s|/.*||' | tail -1)
  [ -n "$found" ] || fail "no snapshot holds $1"
  printf '%s\n' "$found"
}

case_app_placement_and_rollback() {
  new_app_sandbox app-placement-and-rollback
  local output before plain first newer renamed stage="$CASE_DIR/stage"
  write_app "$stage/1" 'Demo Module' APP_ONE_BYTES
  write_app "$stage/2" 'Demo Module' APP_TWO_BYTES
  write_app "$stage/3" 'Other Name' APP_THREE_BYTES

  before=$(installed_state)
  output=$(place_app "$stage/1" 'Demo Module' APP_ONE_BYTES 2>&1) || fail "dry run: $output"
  assert_contains "$output" 'NOTHING placed'
  assert test "$(installed_state)" = "$before"

  output=$(place_plain PLAIN_BYTES 2>&1) || fail "plain: $output"
  plain=$(installed_state)

  output=$(place_app "$stage/1" 'Demo Module' APP_ONE_BYTES --place 2>&1) || fail "plain to app: $output"
  assert test "$(readlink "$DEST")" = '../apps/demo/Demo Module.app/Contents/MacOS/ck-demo'
  assert test "$("$DEST" --version)" = 'ck-demo APP_ONE_BYTES'
  assert test "$("$BIN_DIR/ck-agents" --version)" = 'ck-demo APP_ONE_BYTES'
  assert diff -r "$stage/1/Demo Module.app" "$CASE_DIR/apps/demo/Demo Module.app"
  first=$(installed_state)

  output=$(place_app "$stage/2" 'Demo Module' APP_TWO_BYTES --place --no-restart 2>&1) || fail "app to app: $output"
  assert test "$("$DEST" --version)" = 'ck-demo APP_TWO_BYTES'
  newer=$(installed_state)

  output=$(place_app "$stage/3" 'Other Name' APP_THREE_BYTES --place --no-restart 2>&1) || fail "another name: $output"
  assert test "$("$DEST" --version)" = 'ck-demo APP_THREE_BYTES'
  assert test ! -e "$CASE_DIR/apps/demo/Demo Module.app"
  renamed=$(installed_state)

  # Back step by step. Pruning keeps three snapshots, so hold the older ones.
  local marker state stamps=()
  for marker in APP_TWO_BYTES APP_ONE_BYTES PLAIN_BYTES; do
    stamps+=("$(snapshot_of "$marker")")
    touch "$STAGING/ck-demo.rollback-${stamps[${#stamps[@]} - 1]}.keep"
  done
  local index=0
  for state in "$newer" "$first" "$plain"; do
    output=$(invoke_script --module demo --dest "$DEST" --rollback "${stamps[$index]}" --place --no-restart 2>&1) \
      || fail "rollback $index: $output"
    assert test "$(installed_state)" = "$state"
    index=$((index + 1))
  done
  assert test ! -e "$CASE_DIR/apps"

  # And from the plain program to an app again, out of its snapshot.
  output=$(invoke_script --module demo --dest "$DEST" --rollback "$(snapshot_of APP_THREE_BYTES)" --place --no-restart 2>&1) \
    || fail "forward again: $output"
  assert test "$(installed_state)" = "$renamed"
}

case_app_refusals() {
  new_app_sandbox app-refusals
  local output before kind name app words setting stage="$CASE_DIR/stage"
  before=$(installed_state)
  for kind in number spaces sidecar program link signature identifier update taken; do
    name='Demo Module'
    case "$kind" in
      number) name='Demo Module 2' ;;
      spaces) name='Demo  Module' ;;
    esac
    write_app "$stage/$kind" "$name" APP_BYTES
    app="$stage/$kind/$name.app"
    setting=FIXTURE_UPDATE=0
    case "$kind" in
      number | spaces) words='letters and single spaces' ;;
      sidecar)
        printf 'other\n' >"$stage/$kind/other"
        (cd "$stage/$kind" && shasum -a 256 other >"$name.app.sha256")
        words='must name exactly' ;;
      program) mv "$app/Contents/MacOS/ck-demo" "$app/Contents/MacOS/ck-other"; words='has no program' ;;
      link) ln -s ../../../outside "$app/Contents/out"; words='leads out of' ;;
      signature) setting=APP_SIGNATURE=bad; words='signature does not verify' ;;
      identifier) setting=APP_IDENTIFIER=com.example.demo; words='must start with io.cortexkit.' ;;
      update) setting=FIXTURE_UPDATE=1; words='not supported in update' ;;
      taken) mkdir -p "$CASE_DIR/apps/demo/$name.app"; before=$(installed_state); words='move it aside first' ;;
    esac
    if output=$(export "${setting?}"; place_app "$stage/$kind" "$name" APP_BYTES --place --no-restart 2>&1); then
      fail "$kind was placed"
    fi
    assert_contains "$output" REFUSED
    assert_contains "$output" "$words"
    assert test "$(installed_state)" = "$before"
  done
}

# One module's folder can hold the apps of its helpers too.
case_app_beside_a_helpers_app() {
  new_app_sandbox app-beside-a-helpers-app
  local output helper stage="$CASE_DIR/stage" main="$DEST"
  write_app "$stage/1" 'Demo Module' APP_ONE_BYTES
  write_app "$stage/2" 'Other Name' APP_TWO_BYTES
  output=$(place_app "$stage/1" 'Demo Module' APP_ONE_BYTES --place --no-restart 2>&1) || fail "main: $output"

  # The helper's own app, made from a second one of the same shape.
  write_app "$stage/h" 'Demo Helper' HELPER_BYTES
  mv "$stage/h/Demo Helper.app/Contents/MacOS/ck-demo" "$stage/h/Demo Helper.app/Contents/MacOS/ck-demo-helper"
  write_image "$stage/h/Demo Helper.app/Contents/MacOS/ck-demo-helper" '{"cli_faces":[]}' HELPER_BYTES
  (cd "$stage/h" && shasum -a 256 'Demo Helper.app/Contents/MacOS/ck-demo-helper' >'Demo Helper.app.sha256')
  DEST="$BIN_DIR/ck-demo-helper"
  write_image "$DEST" '{"cli_faces":[]}' BEFORE_THE_APP
  output=$(place_app "$stage/h" 'Demo Helper' HELPER_BYTES --place --no-restart 2>&1) || fail "helper: $output"
  assert test "$("$DEST" --version)" = 'ck-demo HELPER_BYTES'
  helper=$(installed_state | grep Helper)

  # A new name for the module's app takes away only the module's old one.
  DEST="$main"
  output=$(place_app "$stage/2" 'Other Name' APP_TWO_BYTES --place --no-restart 2>&1) || fail "renamed: $output"
  assert test "$("$DEST" --version)" = 'ck-demo APP_TWO_BYTES'
  assert test ! -e "$CASE_DIR/apps/demo/Demo Module.app"
  assert test "$(installed_state | grep Helper)" = "$helper"

  # A program that isn't on the closed list stays a plain one.
  printf '{"ck-demo-helper":"demo"}\n' >"$CASE_DIR/module-apps.json"
  if output=$(place_app "$stage/1" 'Demo Module' APP_ONE_BYTES --place --no-restart 2>&1); then fail 'an unlisted app was placed'; fi
  assert_contains "$output" 'has to stay a plain program'
}

# The daemon marks a development build's helpers only by this record, which must
# be written for programs in apps too.
case_app_companion_card() {
  new_app_sandbox app-companion-card
  make_companion_card
  printf '{"ck-cerebellum":"cerebellum","ck-cerebellum-pim":"cerebellum","ck-cerebellum-fda":"cerebellum"}\n' \
    >"$CASE_DIR/module-apps.json"
  local output name app row=()
  for name in ck-cerebellum ck-cerebellum-pim ck-cerebellum-fda; do
    case "$name" in *-pim) app='Calendar Access' ;; *-fda) app='Mail Access' ;; *) app='Computer Use' ;; esac
    mkdir -p "$CARD_DIR/$app.app/Contents/MacOS"
    mv "$CARD_DIR/$name" "$CARD_DIR/$app.app/Contents/MacOS/$name"
    row+=("$app.app/Contents/MacOS/$name")
    [ "$name" != ck-cerebellum ] || continue
    # The helpers are installed already, as apps beside each other.
    mkdir -p "$CASE_DIR/apps/cerebellum"
    cp -pR "$CARD_DIR/$app.app" "$CASE_DIR/apps/cerebellum/"
    ln -sf "../apps/cerebellum/$app.app/Contents/MacOS/$name" "$BIN_DIR/$name"
  done
  (cd "$CARD_DIR" && rm ./*.sha256* && shasum -a 256 "${row[@]}" >'Computer Use.app.sha256') # nonempty-array: filled above
  STAGED="$CARD_DIR/Computer Use.app"
  output=$(invoke_forward cerebellum 2>&1) || fail "placement failed: $output"
  assert test "$(readlink "$DEST")" = '../apps/cerebellum/Computer Use.app/Contents/MacOS/ck-cerebellum'
  assert test -f "$COMPANION_RECORD"
  python3 - "$COMPANION_RECORD" "$BIN_DIR" <<'PY'
import hashlib, json, sys
from pathlib import Path
record, folder = json.loads(Path(sys.argv[1]).read_text()), Path(sys.argv[2])
digest = lambda name: hashlib.sha256((folder / name).read_bytes()).hexdigest()
assert record["program_sha256"] == digest("ck-cerebellum")
assert record["companions"] == {name: digest(name) for name in ("ck-cerebellum-pim", "ck-cerebellum-fda")}
PY
  assert test ! -e "$CASE_DIR/helper-executed"
}

case_app_foreign_link_refused() {
  new_app_sandbox app-foreign-link-refused
  local output
  mv "$DEST" "$CASE_DIR/elsewhere"
  ln -s ../elsewhere "$DEST"
  if output=$(place_plain PLAIN_BYTES 2>&1); then fail 'a foreign link was replaced'; fi
  assert_contains "$output" "is not an app of module 'demo'"
  assert test "$(readlink "$DEST")" = ../elsewhere
}

case_app_snapshots_are_pruned() {
  new_app_sandbox app-snapshots-are-pruned
  local output number stage="$CASE_DIR/stage"
  for number in 1 2 3 4 5; do
    write_app "$stage/$number" 'Demo Module' "APP_BYTES_$number"
    output=$(place_app "$stage/$number" 'Demo Module' "APP_BYTES_$number" --place --no-restart 2>&1) || fail "app $number: $output"
  done
  assert test "$(find "$STAGING" -maxdepth 1 -name 'ck-demo.rollback-*Z' | wc -l | tr -d ' ')" = 3
  if grep -rq --include=ck-demo APP_BYTES_1 "$STAGING"; then fail 'the oldest app snapshot was kept'; fi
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
    unproven-store-refused-before-stop) case_unproven_store_refused_before_stop ;;
    good-store-restarts-module) case_good_store_restarts_module ;;
    dry-run-changes-nothing) case_dry_run_changes_nothing ;;
    companion-card-*) case_companion_card "$1" ;;
    companion-interrupted) case_companion_interrupted ;;
    companion-post-swap-failure) case_companion_post_swap_failure ;;
    companion-rollback) case_companion_rollback ;;
    companion-unrelated-placement) case_companions_ignored_for_unrelated_module ;;
    app-placement-and-rollback) case_app_placement_and_rollback ;;
    app-refusals) case_app_refusals ;;
    app-beside-a-helpers-app) case_app_beside_a_helpers_app ;;
    app-companion-card) case_app_companion_card ;;
    app-foreign-link-refused) case_app_foreign_link_refused ;;
    app-snapshots-are-pruned) case_app_snapshots_are_pruned ;;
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
    unproven-store-refused-before-stop \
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
    companion-unrelated-placement \
    app-placement-and-rollback \
    app-refusals \
    app-beside-a-helpers-app \
    app-companion-card \
    app-foreign-link-refused \
    app-snapshots-are-pruned; do
    run_case "$test_case"
  done
else
  run_case "$1"
fi
finished=1
