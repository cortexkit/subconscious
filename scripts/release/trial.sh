#!/usr/bin/env bash
# trial.sh update|fresh <core version>
#
# On an empty computer of GitHub's: `update` installs what the public release
# list names today, updates it to <core version> and takes the update back;
# `fresh` installs <core version> at once. The new version comes from the next list, which the
# list service fills while the public one is held. When no list is held, the
# public one has to name the version already.
set -euo pipefail
kind=${1:?update or fresh}
version=${2:?core version}
lists=https://cortexkit.io/releases/v1
logs=${RUNNER_TEMP:-/tmp}/trial-logs
mkdir -p "$logs"

case "$(uname -s)" in
  Darwin) ck=$HOME/.local/share/cortexkit/cmd/ck; data=$HOME/.local/share/cortexkit ;;
  *) local_data=$(cygpath -u "$LOCALAPPDATA"); ck=$local_data/CortexKit/cmd/ck.exe; data=$local_data/CortexKit ;;
esac
python=$(command -v python3 || command -v python)

core_of() {
  curl -fsS -m 30 "$1" 2>/dev/null |
    "$python" -c 'import json,sys; print(json.load(sys.stdin)["components"]["core"]["version"])' 2>/dev/null || true
}

list=
for _ in $(seq 60); do
  for candidate in "$lists/next/index.json" "$lists/index.json"; do
    if [ "$(core_of "$candidate")" = "$version" ]; then list=$candidate; break 2; fi
  done
  sleep 30
done
[ -n "$list" ] || { echo "no release list names core $version"; exit 1; }
echo "core $version is in $list; the public list has $(core_of "$lists/index.json")"

keep_logs() {
  status=$?
  # What each setup and update did. The last line about Settings protection says why it's off.
  for folder in "$HOME/.local/state/cortexkit" "$data/state"; do
    [ ! -d "$folder/setup" ] || cp "$folder"/setup/*.log "$logs/" 2>/dev/null || true
  done
  grep -h 'settings protection:' "$logs"/setup-*.log || true
  if [ "$status" -ne 0 ]; then
    "$ck" doctor --verbose > "$logs/doctor.txt" 2>&1 || true
    "$ck" --json health > "$logs/health.json" 2>&1 || true
    find "$data" -type f \( -name '*.log' -o -name 'updates-report.json' \) -size -20M -print0 2>/dev/null |
      while IFS= read -r -d '' file; do
        cp "$file" "$logs/$(echo "${file#"$data"/}" | tr / _)" || true
      done
  fi
  # An unset variable ends bash with 0 inside a trap; that is no success.
  if [ "$status" -eq 0 ] && [ "${finished:-}" != 1 ]; then status=1; fi
  exit "$status"
}
trap keep_logs EXIT

install_from() {
  export CK_RELEASE_INDEX_URL=$1
  # The page's own line. Without a terminal it leaves the setup to the next command.
  case "$(uname -s)" in
    Darwin) curl -fsSL https://cortexkit.io/install | bash || true ;;
    *) powershell -NoProfile -ExecutionPolicy Bypass -Command 'irm https://cortexkit.io/install.ps1 | iex' || true ;;
  esac
  [ -x "$ck" ] || { echo "the install line left no ck at $ck"; exit 1; }
  watch() {
    local store="$data/config-store/approved.json" before=
    for _ in $(seq 240); do
      now=$("$python" - "$store" <<'P'
import json, sys, os, time
try:
    d = json.load(open(sys.argv[1]))["body"]
    print("rev", d.get("base_revision"), "gens", sorted(map(int, d["generations"]))[-3:], "proposal", bool(d.get("proposal")), "obs", d.get("observed") is not None)
except Exception as e:
    print("no store", e)
P
)
      now="$now $(ls -lT "$HOME/.config/cortexkit" | awk '{print $5,$8,$10}' | tr '\n' ';')"
      [ "$now" = "$before" ] || echo "WATCH $("$python" -c 'import time;print(time.strftime("%H:%M:%S", time.gmtime()))') $now"
      before=$now; sleep 0.25
    done
  }
  watch > "$logs/watch.txt" 2>&1 & watcher=$!
  if ! "$ck" setup --yes; then
    for wait in 0 5 20; do
      sleep $wait; echo "again after $wait s"; "$ck" config plan 2>&1 | head -20; "$ck" setup --yes && break
    done
  fi
  kill $watcher 2>/dev/null || true; cat "$logs/watch.txt"
}

# Every part has to say that it's fine, within ten minutes of the last change.
# One that doesn't makes the trial fail at its end: until then the rest is still
# worth seeing.
wrong=
healthy() {
  for _ in $(seq 60); do
    if "$ck" --json health > "$logs/health.json" 2>/dev/null; then
      bad=$("$python" - "$logs/health.json" <<'P'
import json, sys
parts = json.load(open(sys.argv[1]))["modules"]
print(" ".join(f'{p["module_id"]}={p["status"]}' for p in parts if p["status"] != "ok") if parts else "nothing runs")
P
)
      if [ -z "$bad" ]; then "$ck" health; return 0; fi
    else
      bad="the service doesn't answer"
    fi
    sleep 10
  done
  "$ck" health || true
  echo "not healthy after ten minutes: $bad"
  wrong="$wrong $bad"
}

if [ "$kind" = update ]; then
  install_from "$lists/index.json"
  healthy
  before=$("$ck" --version | tr -d '\r')
  echo "installed: $before"
  protected_before=
  ! "$ck" config status | grep -q '^Settings protection is on' || protected_before=yes
  export CK_RELEASE_INDEX_URL=$list
  "$ck" upgrade --backup
  "$ck" upgrade --last
else
  install_from "$list"
fi
healthy
[ "$("$ck" --version | tr -d '\r')" = "ck $version" ] || { "$ck" --version; echo "ck isn't $version"; exit 1; }
"$ck" doctor
"$ck" config status | tee "$logs/protection.txt"
# On an empty computer nothing stands in the way of it.
grep -q '^Settings protection is on' "$logs/protection.txt" || { echo "Settings protection stayed off"; wrong="$wrong settings-protection-off"; }
if [ "$kind" = update ] && [ "$before" != "ck $version" ] && [ -z "$protected_before" ]; then
  # This update turned protection on. The way back then begins with turning it
  # off, which asks a person, and there is none here.
  if "$ck" upgrade --undo > "$logs/undo.txt" 2>&1; then
    echo "an update that turned protection on was taken back without a question"
    wrong="$wrong undo-unasked"
  elif ! grep -q 'Nothing was changed' "$logs/undo.txt"; then
    wrong="$wrong undo-refusal"
  fi
  cat "$logs/undo.txt"
  healthy
elif [ "$kind" = update ] && [ "$before" != "ck $version" ]; then
  "$ck" upgrade --undo
  healthy
  [ "$("$ck" --version | tr -d '\r')" = "$before" ] || { "$ck" --version; echo "the undo didn't bring $before back"; exit 1; }
  "$ck" config status
fi
[ -z "$wrong" ] || { echo "TRIAL FAILED: $kind to $version:$wrong"; exit 1; }
echo "TRIAL OK: $kind to $version"
finished=1
