#!/usr/bin/env bash
# Repeats the daemon library's tests for 75 minutes. A test that takes longer than four minutes is ended, and its
# threads are written down first.
set -u
cat >> .config/nextest.toml <<'T'

[profile.hunt]
fail-fast = false
slow-timeout = { period = "60s", terminate-after = 5 }
status-level = "slow"
final-status-level = "slow"
failure-output = "immediate-final"
T
end=$(( $(date +%s) + 75*60 ))
( while sleep 20; do
    ps -axo pid=,etime=,command= | awk '$3 ~ /subc_daemon-/ && $0 ~ /--exact/ { split($2,t,":"); if (length(t) > 2 || t[1]+0 >= 4) print $1 }' | while read -r p; do
      [ -e /tmp/sampled-$p ] && continue; touch /tmp/sampled-$p
      echo "== stuck: $(ps -o pid=,etime=,command= -p "$p")"; sample "$p" 3 -mayDie 2>/dev/null | head -150
      ps -axo pid=,ppid=,etime=,command= | awk -v p="$p" '$2==p'
    done
  done ) &
n=0; while [ "$(date +%s)" -lt "$end" ]; do n=$((n+1)); s=$(date +%s)
  scripts/test-daemon-lib.sh --nextest > run.log 2>&1; r=$?
  echo "run $n: $r, $(( $(date +%s) - s )) s: $(sed 's/\x1b\[[0-9;]*m//g' run.log | grep -E 'Summary' | tail -1)"
  [ $r = 0 ] || sed 's/\x1b\[[0-9;]*m//g' run.log | grep -vE 'Compiling|Download|warning' | tail -150
done
kill %1
