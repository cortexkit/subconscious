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

if [ "$kind" = update ] && [ "$(uname -sm)" = 'Darwin x86_64' ]; then
  # There is no old Intel installation to update until the first public release.
  public=$(curl -fsS -m 30 "$lists/index.json")
  intel_ck=$("$python" -c 'import json,sys; print(json.load(sys.stdin)["components"]["core"]["assets"].get("darwin-x64", {}).get("ck", {}).get("url", ""))' <<< "$public")
  if [ -z "$intel_ck" ]; then
    echo 'The public list has no CortexKit command for Intel Macs yet, so only a fresh install can be tested.'
    exit 0
  fi
fi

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

# A service counts the list that was signed last as today's, and what it doesn't
# name as withdrawn. After an install from the public list, a next list signed
# before it can't update anything.
signed_at() {
  curl -fsS -m 30 "$1" 2>/dev/null |
    "$python" -c 'import json,sys; print(json.load(sys.stdin)["generated_at_ms"])' 2>/dev/null || echo 0
}
if [ "$kind" = update ] && [ "$list" != "$lists/index.json" ]; then
  for _ in $(seq 60); do
    [ "$(signed_at "$list")" -le "$(signed_at "$lists/index.json")" ] || break
    sleep 30
  done
  [ "$(signed_at "$list")" -gt "$(signed_at "$lists/index.json")" ] || {
    echo "$list was signed before the public list. Rebuild it, then try again."
    exit 1
  }
fi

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
  "$ck" setup --yes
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
  if ! "$ck" upgrade --undo > "$logs/undo.txt" 2>&1; then
    cat "$logs/undo.txt"
    # A part whose data has moved on refuses the way back, and nothing changes.
    grep -q "update can't be undone" "$logs/undo.txt" || { echo "the undo failed"; exit 1; }
    before="ck $version"
  else
    cat "$logs/undo.txt"
  fi
  healthy
  [ "$("$ck" --version | tr -d '\r')" = "$before" ] || { "$ck" --version; echo "the undo didn't bring $before back"; exit 1; }
  "$ck" config status
fi
[ -z "$wrong" ] || { echo "TRIAL FAILED: $kind to $version:$wrong"; exit 1; }
echo "TRIAL OK: $kind to $version"
finished=1
