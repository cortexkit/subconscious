#!/usr/bin/env bash
# Usage: write-dev-origin-record.sh <module-id> --repo <owner-checkout> [--write]
# Check a running development module and preview its record. Only --write
# installs the record; neither mode places a program or restarts the module.
set -euo pipefail

refuse() { printf 'REFUSED: %s\n' "$*" >&2; exit 2; }
usage='usage: write-dev-origin-record.sh <module-id> --repo <owner-checkout> [--write]'

[[ $# -ge 3 && -n $1 && $1 != -* && $2 == --repo && -n $3 && $3 != -* ]] \
  || refuse "$usage"
module=$1 repo=$3 write=no
shift 3
if [[ $# -gt 0 ]]; then
  [[ $1 == --write ]] || refuse "unknown argument '$1'"
  write=yes
  shift
fi
[[ $# -eq 0 ]] || refuse "unknown argument '$1'"

# Do not create a Python bytecode cache in the repository, even on a dry run.
exec python3 -B - "$0" "$module" "$repo" "$write" <<'PY'
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys

script, module, repo, write = sys.argv[1:]
sys.path.insert(0, str(Path(script).resolve().parent / "lib"))
from dev_origin_record import record_path, update_record


def refuse(message):
    print(f"REFUSED: {message}", file=sys.stderr)
    sys.exit(2)


def ck(*args):
    return subprocess.run(["ck", "--json", *args], stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True, encoding="utf-8")


def running_module():
    response = ck("provenance", module)
    if response.returncode != 0:
        refuse(f"cannot read provenance for '{module}': {response.stdout.strip()}")
    try:
        entry = json.loads(response.stdout)["modules"][0]
        observed = entry["daemon_observed"]
        status = observed["running_image"]["status"]
        path, pid = observed["spawned_from"], observed["pid"]
        commit = entry["module_declared"]["build"]["build_git_sha"]
    except (ValueError, KeyError, IndexError, TypeError):
        refuse(f"missing or malformed running-image or build provenance for '{module}'")
    if status != "match":
        refuse(f"'{module}' running_image.status is {status!r}, expected 'match'")
    if not isinstance(path, str) or not path or type(pid) is not int or pid < 1:
        refuse(f"'{module}' provenance did not identify a spawned_from path and running PID")
    if not isinstance(commit, str) or re.fullmatch(r"[0-9a-f]{40}", commit) is None:
        refuse(f"invalid build commit {commit!r} for '{module}' in repository '{repo}'")
    return pid, path, commit


def check_config_gate():
    response = ck("config", "status")
    if response.returncode != 0:
        # Older daemons and clients have no active config gate to bypass.
        if response.stdout.startswith((
            "unknown_control_op — ", "unsupported_control_frame — ",
            "unsupported_control_op — ", "config_gate_inactive — ", "unknown command 'config'",
        )):
            return
        refuse(f"cannot read config gate status: {response.stdout.strip()}")
    try:
        status = json.loads(response.stdout)["status"]
        state, switches = status["state"], status["development_switches"]
    except (ValueError, KeyError, TypeError):
        refuse("cannot verify config gate placement authority")
    if state not in ("stamped", "unstamped") or not isinstance(switches, list):
        refuse("cannot verify config gate placement authority")
    if state == "stamped" and "dev-placement" not in switches:
        refuse("stamped daemon has no dev-placement; no record written")


def verify_published(commit):
    git = ["git", "-C", repo]
    # Do not accept a branch that was deleted upstream but still exists locally.
    if subprocess.run([*git, "fetch", "-q", "--prune", "origin"]).returncode != 0:
        refuse(f"cannot verify commit {commit} in repository '{repo}': fetching origin failed")
    # Owners publish module builds from release branches and module lines as well
    # as the default branch, so any branch on origin counts as published.
    branches = subprocess.run(
        [*git, "for-each-ref", "--format=%(refname)", "--contains", commit, "refs/remotes/origin/"],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    if branches.returncode == 0 and any(
            ref != "refs/remotes/origin/HEAD" for ref in branches.stdout.split()):
        return
    refuse(f"commit {commit} is not on any branch of origin in repository '{repo}'")


def main():
    record = record_path(module)
    observed = running_module()
    _, path, commit = observed
    program = Path(path)
    if not program.is_file():
        refuse(f"spawned_from is not a program file: {path}")
    digest = hashlib.sha256()
    with program.open("rb") as image:
        for chunk in iter(lambda: image.read(1024 * 1024), b""):
            digest.update(chunk)
    sha256 = digest.hexdigest()

    verify_published(commit)
    check_config_gate()
    # The published commit and the digest must belong to the same running image.
    if running_module() != observed:
        refuse(f"running provenance for '{module}' changed while checking the program")

    print(f"{'Writing' if write == 'yes' else 'Would write'} development placement record:")
    print(f"  module: {module}\n  sha256: {sha256}\n  commit: {commit}\n  record: {record}")
    if write == "yes":
        update_record(record, module, commit, sha256)
        print(record.read_text(encoding="utf-8"))


try:
    main()
except (OSError, ValueError) as error:
    refuse(error)
PY
