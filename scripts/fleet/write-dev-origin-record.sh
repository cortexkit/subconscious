#!/usr/bin/env bash
# Usage: write-dev-origin-record.sh <module-id> --repo <owner-checkout> [--staged <program>] [--write]
# Check a development module's program and preview its record. Only --write
# installs the record; no form places a program or restarts the module.
# This command has no verified placement card. Replacing the main record
# clears any previous development companion proof without writing a new one.
#
# Without --staged, the record is for the module's running image: the commit
# and spawn path come from `ck provenance`, so a record written after a fresh
# deploy only matches once that image is running.
#
# With --staged, the record is for a program file that is about to be started.
# An owner's own deploy script calls it after swapping the new program into the
# module's spawn path, or just before the restart, so the next spawn is marked.
# Never pass bytes that will not be the ones the daemon starts. The commit is
# read from the staged file itself, never from the caller: the
# `provenance.build_git_sha` its `--manifest` reports (as place-module.sh reads
# it), or, only for a program that does not answer `--manifest`, a single 40-hex
# commit in its `--version` output. Both probes run with throwaway XDG
# directories and a 5 second limit, so they cannot touch the real daemon's data.
set -euo pipefail

refuse() { printf 'REFUSED: %s\n' "$*" >&2; exit 2; }
usage='usage: write-dev-origin-record.sh <module-id> --repo <owner-checkout> [--staged <program>] [--write]'

[[ $# -ge 3 && -n $1 && $1 != -* && $2 == --repo && -n $3 && $3 != -* ]] \
  || refuse "$usage"
module=$1 repo=$3 write=no staged=
shift 3
while [[ $# -gt 0 ]]; do
  case $1 in
    --write)
      [[ $write == no ]] || refuse "--write given twice"
      write=yes
      shift ;;
    --staged)
      [[ -z $staged ]] || refuse "--staged given twice"
      [[ $# -ge 2 && -n $2 && $2 != -* ]] || refuse "$usage"
      staged=$2
      shift 2 ;;
    *) refuse "unknown argument '$1'" ;;
  esac
done

# Do not create a Python bytecode cache in the repository, even on a dry run.
exec python3 -B - "$0" "$module" "$repo" "$write" "$staged" <<'PY'
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile

script, module, repo, write, staged = sys.argv[1:]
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


# A commit in --version output must stand alone, so "<sha>-dirty" or a longer
# hex string is not taken for the commit of a clean build.
COMMIT = re.compile(r"[0-9a-f]{40}")
VERSION_COMMIT = re.compile(r"(?<![0-9A-Za-z_.-])[0-9a-f]{40}(?![0-9A-Za-z_.-])")


def staged_identity(program):
    """Return the file identity and sha256 of a regular, executable, non-symlink file."""
    try:
        before = os.lstat(program)
    except FileNotFoundError:
        refuse(f"staged program does not exist: {program}")
    if stat.S_ISLNK(before.st_mode):
        refuse(f"staged program is a symlink, not a program file: {program}")
    if not stat.S_ISREG(before.st_mode):
        refuse(f"staged program is not a regular file: {program}")
    if not os.access(program, os.X_OK):
        refuse(f"staged program is not executable: {program}")
    # Refuse a symlink swapped in after the check above instead of hashing its target.
    fd = os.open(program, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    with os.fdopen(fd, "rb") as image:
        opened = os.fstat(image.fileno())
        if (opened.st_dev, opened.st_ino) != (before.st_dev, before.st_ino):
            refuse(f"staged program changed while checking it: {program}")
        digest = hashlib.sha256()
        for chunk in iter(lambda: image.read(1024 * 1024), b""):
            digest.update(chunk)
    identity = (opened.st_dev, opened.st_ino, opened.st_size, opened.st_mtime_ns)
    return identity, digest.hexdigest()


def probe(program, flag):
    """Run the staged program with one flag and return its stdout, or None."""
    # Throwaway XDG directories and a time limit, as place-module.sh probes a
    # staged program: one that does not know the flag and starts up anyway
    # cannot reach the real daemon's stores or hang the check.
    with tempfile.TemporaryDirectory(prefix="dev-origin-probe-") as home:
        env = dict(os.environ, XDG_DATA_HOME=f"{home}/data",
                   XDG_RUNTIME_DIR=f"{home}/run", XDG_CONFIG_HOME=f"{home}/config")
        try:
            result = subprocess.run([str(program), flag], env=env, stdin=subprocess.DEVNULL,
                                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                    timeout=5)
        except (OSError, subprocess.TimeoutExpired):
            return None
    if result.returncode != 0:
        return None
    return result.stdout.decode("utf-8", errors="replace")


def staged_commit(program):
    """Return the build commit the staged program reports and where it came from."""
    manifest = probe(program, "--manifest")
    try:
        document = json.loads(manifest) if manifest is not None else None
    except ValueError:
        document = None
    # A program that answers --manifest is judged by its stamped provenance
    # alone: a dirty or unstamped build reports no commit there, and must not
    # get one from its --version text instead.
    if isinstance(document, dict):
        provenance = document.get("provenance")
        provenance = provenance if isinstance(provenance, dict) else {}
        commit = provenance.get("build_git_sha")
        if isinstance(commit, str) and COMMIT.fullmatch(commit):
            return commit, "--manifest provenance.build_git_sha"
        reason = provenance.get("build_git_sha_absence_reason") or f"build_git_sha is {commit!r}"
        refuse(f"staged program's --manifest reports no 40-hex build commit ({reason});"
               " rebuild from a clean, committed tree")
    version = probe(program, "--version")
    if version is None:
        refuse("staged program answered neither --manifest nor --version, so it names no build commit")
    if "dirty" in version.lower():
        refuse("staged program's --version reports a dirty build; rebuild from a clean, committed tree")
    commits = set(VERSION_COMMIT.findall(version))
    if len(commits) != 1:
        refuse(f"staged program's --version names {'no' if not commits else 'more than one'}"
               " 40-hex build commit")
    return commits.pop(), "--version"


def running_main(record):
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


def staged_main(record):
    program = Path(staged).absolute()
    checked = staged_identity(program)
    _, sha256 = checked
    commit, source = staged_commit(program)

    verify_published(commit)
    check_config_gate()
    # The commit came from running the file, so the hashed bytes must still be
    # the bytes that reported it.
    if staged_identity(program) != checked:
        refuse(f"staged program changed while checking it: {program}")

    print(f"{'Writing' if write == 'yes' else 'Would write'} development placement record:")
    print(f"  module: {module}\n  sha256: {sha256}\n  commit: {commit}\n  record: {record}")
    print(f"  program: {program}\n  commit source: {source}")
    if write == "yes":
        update_record(record, module, commit, sha256)
        print(record.read_text(encoding="utf-8"))
    print(f"The record takes effect when '{module}' next spawns. By then the program at its"
          " spawn path must be exactly these bytes, or that spawn gets no development proof.")


def main():
    record = record_path(module)
    if staged:
        staged_main(record)
    else:
        running_main(record)


try:
    main()
except (OSError, ValueError) as error:
    refuse(error)
PY
