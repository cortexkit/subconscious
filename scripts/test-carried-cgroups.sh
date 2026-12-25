#!/usr/bin/env bash
# Run the tests of modules that keep a real cgroup across restarts and across
# an in-place upgrade of the service.
#
# They need a delegated cgroup v2, which neither an ordinary shell nor the build
# server has. This script builds the tests, and then runs them as the current
# user in a systemd unit of their own with Delegate=yes. It uses the user's
# service manager, as an installed service does. Where there is none, as on a
# CI runner, it asks the system's service manager through sudo.
#
# Usage, from the repository root, on Linux with systemd:
#   scripts/test-carried-cgroups.sh
set -euo pipefail

daemon_tests=(
  supervise::cgroup_reap_tests::carried::linux_carried_cgroup_operator_restart_keeps_nested_holder
  supervise::cgroup_reap_tests::carried::linux_carried_cgroup_crash_restart_keeps_nested_holder
  supervise::cgroup_reap_tests::carried::linux_carried_cgroup_reload_keeps_nested_holder
  supervise::cgroup_reap_tests::carried::linux_carried_cgroup_health_restart_keeps_nested_holder
  supervise::cgroup_reap_tests::carried::linux_carried_cgroup_disable_during_backoff_kills_nested_holder
  supervise::cgroup_reap_tests::carried::linux_carried_cgroup_recovery_sweeps_nested_holder_without_leader
  supervise::cgroup_reap_tests::carried::linux_carried_cgroup_monitor_abort_kills_the_nested_holder_or_retains_its_identity
)
upgrade_tests=(
  carried_cgroup::a_carried_cgroup_keeps_running_through_two_handovers_and_the_restarts_between
  carried_cgroup::a_restarted_module_is_handed_over_with_its_carried_cgroup
  carried_cgroup::a_module_that_left_its_carried_cgroup_restarts_while_another_resumes
)

# Print the one test executable of this target that cargo builds.
build() {
  cargo test --locked --no-run --message-format=json "${@:2}" |
    python3 -c 'import json, sys
found = [m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("reason") == "compiler-artifact" and m["target"]["name"] == sys.argv[1]
         and m["profile"]["test"] and m["executable"]]
if len(found) != 1:
    sys.exit(f"expected exactly one {sys.argv[1]} test executable, got {found}")
print(found[0])' "$1"
}

# A renamed test must fail here instead of being left out.
require() {
  local binary=$1 name
  shift
  for name in "$@"; do
    "$binary" "$name" --exact --list | grep -Fx "$name: test" > /dev/null ||
      { echo "no such test: $name" >&2; exit 1; }
  done
}

daemon_binary=$(build subc_daemon -p subc-daemon --lib)
upgrade_binary=$(build daemon_upgrade_op -p subc-core --features test-support --test daemon_upgrade_op)
require "$daemon_binary" "${daemon_tests[@]}" # nonempty-array: literal test names
require "$upgrade_binary" "${upgrade_tests[@]}" # nonempty-array: literal test names

if systemctl --user show-environment > /dev/null 2>&1; then
  run=(systemd-run --user)
else
  run=(sudo systemd-run -p "User=$(id -u)" -p "Group=$(id -g)")
fi
# The unit's shell expands these variables, not this one.
# shellcheck disable=SC2016
in_unit='
  while IFS=: read -r hierarchy controllers path; do
    if [[ "$hierarchy" == 0 && -z "$controllers" ]]; then
      export SUBC_TEST_CGROUP_ROOT="/sys/fs/cgroup$path"
      break
    fi
  done < /proc/self/cgroup
  : "${SUBC_TEST_CGROUP_ROOT:?missing unified cgroup path}"
  export SUBC_TEST_CGROUP_REQUIRED=1
  exec "$@" --exact --nocapture --test-threads=1
'
# The service refuses a folder that a group may write, which a CI runner's umask allows.
run_in_unit() {
  ${run[@]+"${run[@]}"} --wait --pipe --collect --expand-environment=no \
    --unit="subc-carried-cgroup-$$-$1" -p Delegate=yes \
    -p "WorkingDirectory=$PWD" \
    -p UMask=0022 \
    /bin/bash -euo pipefail -c "$in_unit" carried-cgroup-tests "${@:2}"
}
run_in_unit daemon "$daemon_binary" "${daemon_tests[@]}" # nonempty-array: literal test names
run_in_unit upgrade "$upgrade_binary" "${upgrade_tests[@]}" # nonempty-array: literal test names
