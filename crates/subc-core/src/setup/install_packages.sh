# shellcheck shell=sh
# The last part of the script that Setup runs once as administrator (`SCRIPT` in
# app_protection.rs). It installs packages of the Linux system, and for Ubuntu the
# rule without which they don't work. Everything comes from the fixed table in
# setup_steps.rs:
#
#   $6  apt or dnf; empty when there is nothing to install
#   $7  the folder that holds /usr and /etc: empty, or a test's own folder
#   $8  how many seconds to wait while another program installs something
#   $9  how many seconds to wait between two tries
#   ${10}  the rule's file name, or empty
#   ${11}  the packages, with spaces between them
#   ${12}  words for the password window, which nothing here uses
#
# It tells ck on stdout, one word per line, what it is doing, and ends with
# "result <reason>". Its exit status stays 0: what the first two parts did must
# not look undone because a package couldn't be installed.
set +e
[ -n "${6-}" ] || exit 0
manager=$6 root=$7 patience=$8 pause=$9
shift 9
rule=$1
# shellcheck disable=SC2086 # Each package is an argument of its own.
set -- $2
PATH=/usr/sbin:/usr/bin:/sbin:/bin
# needrestart, which Ubuntu brings, would otherwise restart other services.
LC_ALL=C DEBIAN_FRONTEND=noninteractive APT_LISTCHANGES_FRONTEND=none NEEDRESTART_SUSPEND=1
export PATH LC_ALL DEBIAN_FRONTEND APT_LISTCHANGES_FRONTEND NEEDRESTART_SUSPEND
# The package managers themselves give up on a server that sends nothing. This is for
# one that sends almost nothing.
slowest_download=1800
deadline=$(($(date +%s) + patience))
said='' status=0 waiting='' updated='' unreachable=''

# ck may be gone, for example after Ctrl-C. Writing to it must not end this script.
say() { (
  trap '' PIPE
  printf '%s\n' "$*"
) 2>/dev/null; }

finish() {
  (
    trap '' PIPE
    printf '%s\n' "$said" | tail -n 40 | sed 's/^/log /'
  ) 2>/dev/null
  say "result $1"
  exit 0
}

# Run a program and keep what it says, to find out what went wrong.
run() {
  said=$("$@" </dev/null 2>&1)
  status=$?
  return "$status"
}

why() {
  case $status in
  124 | 137) echo offline && return ;; # timeout ended a download
  200) echo locked && return ;;        # dnf's own number for it
  esac
  case $said in
  *"Could not get lock"* | *"Unable to lock"* | *"Unable to acquire the dpkg frontend lock"* | \
    *"already locked by"* | *"transaction lock"*) echo locked ;;
  *"No space left on device"* | *"enough free space"* | *" more space "*) echo disk_full ;;
  # The package list is older than the server's packages.
  *"404  Not Found"*) echo not_found ;;
  *"Could not resolve"* | *"Couldn't resolve"* | *"Temporary failure resolving"* | \
    *"Could not connect"* | *"Couldn't connect"* | *"Cannot initiate the connection"* | \
    *"Network is unreachable"* | *"onnection timed out"* | *"Failed to fetch"* | \
    *"Failed to download"* | *"Cannot download"* | *"Curl error"* | *"mirrorlist"*) echo offline ;;
  *"Unable to locate package"* | *"no installation candidate"* | \
    *"Unable to find a match"* | *"No match for argument"*) echo not_found ;;
  *) echo failed ;;
  esac
}

wait_for_the_other() {
  [ "$(date +%s)" -lt "$deadline" ] || finish locked
  [ -n "$waiting" ] || say waiting
  waiting=1
  sleep "$pause"
}

waits_for_a_lock() {
  case $(tail -n 1 "$output") in *"Waiting for a lock"*) return 0 ;; *) return 1 ;; esac
}

# Downloading can end at any moment without harm, so it has a time limit. dnf5 also
# waits for another package manager here without an end, and only its output shows it.
download() {
  if ! output=$(mktemp); then
    said='No space left on device' status=1
    return 1
  fi
  timeout -k 10 "$slowest_download" "$@" </dev/null >"$output" 2>&1 &
  child=$!
  trap 'kill "$child" 2>/dev/null; rm -f "$output"; exit 130' HUP INT TERM
  too_long=''
  while kill -0 "$child" 2>/dev/null; do
    if waits_for_a_lock; then
      [ -n "$waiting" ] || say waiting
      waiting=1
      if [ "$(date +%s)" -ge "$deadline" ]; then
        too_long=1
        kill "$child" 2>/dev/null
      fi
    fi
    sleep 1
  done
  wait "$child"
  status=$?
  trap - HUP INT TERM
  said=$(cat "$output")
  rm -f "$output"
  [ -z "$too_long" ] || finish locked
  return "$status"
}

# Unpacking has no limit, and neither Ctrl-C nor a closed terminal ends it: a package
# manager that is killed there leaves the system with a half-installed package, and
# refuses everything else until somebody repairs it.
install_them() {
  download "$@" "$only_download" || return
  [ -z "$waiting" ] || say installing
  waiting=''
  trap '' HUP INT QUIT TERM
  run "$@"
  trap - HUP INT QUIT TERM
  return "$status"
}

if [ "$manager" = apt ]; then
  tool=$root/usr/bin/apt-get only_download=--download-only
  set -- "$tool" install -y --no-remove "$@"
else
  tool=$root/usr/bin/dnf only_download=--downloadonly
  # dnf4 would wait for another one without an end. dnf5 takes the setting and
  # ignores it.
  set -- "$tool" --setopt=exit_on_lock=True install -y "$@"
fi

new_package=1
[ ! -e "$root/usr/bin/bwrap" ] || new_package=''
say installing
until install_them "$@"; do
  case $(why) in
  locked) wait_for_the_other ;;
  not_found)
    [ "$manager" = apt ] && [ -z "$updated" ] || finish "${unreachable:-not_found}"
    kept=$said
    run timeout -k 10 "$slowest_download" "$tool" update
    # Some servers can fail while the one that matters answers. The next try shows it.
    case $(why) in
    locked) wait_for_the_other ;;
    offline) updated=1 unreachable=offline ;;
    *) updated=1 ;;
    esac
    said="$kept
$said"
    ;;
  *) finish "$(why)" ;;
  esac
done
[ -z "$new_package" ] || say put package

[ -n "$rule" ] || finish complete
from=$root/usr/share/apparmor/extra-profiles/$rule
to=$root/etc/apparmor.d/$rule
new_rule=''
if [ -e "$to" ] || [ -L "$to" ]; then
  # Ubuntu 25.04 and newer bring the file there themselves and have none to copy.
  # Any other difference is an administrator's own work.
  if [ -e "$from" ] && ! cmp -s "$from" "$to"; then finish foreign_rule; fi
else
  new_rule=1
  if ! run cp "$from" "$to.new" || ! run mv "$to.new" "$to"; then
    rm -f "$to.new"
    [ "$(why)" != disk_full ] || finish disk_full
    finish rule_failed
  fi
fi
if ! run "$root/usr/sbin/apparmor_parser" -r "$to"; then
  # Linux would try it again at each start.
  [ -z "$new_rule" ] || rm -f "$to"
  finish rule_failed
fi
[ -z "$new_rule" ] || say put rule
finish complete
