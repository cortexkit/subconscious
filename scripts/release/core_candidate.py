#!/usr/bin/env python3
"""The rules under which a core release publishes the files of a candidate run.

A candidate run of release.yml builds, signs and notarizes the archives and keeps them
as artifacts. After the tests with these files, the tag subc-core-v<version> names that
run in its message, and the files by the digest of their SHA256SUMS:

    Candidate-Run: <run id>
    Candidate-Sums: <SHA-256 of SHA256SUMS>

The tag's run builds nothing. It publishes exactly the files of the candidate run. This
script holds every decision on the way, and reads only files, so it runs without GitHub:

    core_candidate.py write-sums    <artifact folder> <SHA256SUMS to write>
    core_candidate.py judge-checks  <the commit's runs of ci.yml as JSON> <tagged commit>
    core_candidate.py tag-object    <git/ref/tags/<tag> as JSON>
    core_candidate.py candidate-run <git/tags/<object> as JSON> <checked out commit>
    core_candidate.py judge-run     <actions/runs/<id> as JSON> <its artifacts as JSON>
                                    <owner/repository> <tagged commit>
    core_candidate.py tested-sums   <git/tags/<object> as JSON> <SHA256SUMS>
    core_candidate.py check-files   <artifact folder> <SHA256SUMS>
    core_candidate.py check-draft   <the release's assets as JSON> <SHA256SUMS>
    core_candidate.py notes

An artifact folder has one subfolder for each artifact, as actions/download-artifact
leaves them. A refusal is one sentence on standard error, and the exit code is 1.
"""
from __future__ import annotations

import hashlib
import json
import re
import sys
from pathlib import Path

from third_party_notices import ARCHIVES, SYSTEMS, TARGETS, archives_for

WORKFLOW = ".github/workflows/release.yml"
ARTIFACT = "subc-core-candidate-"
SUMS_ARTIFACT = f"{ARTIFACT}sums"
REHEARSAL = "subc-core-rehearsal-"
# Documentation pages and the service cause list are identical for every system.
MODULE_PAGES = ("ckbus", "subc-mcp")
PAGES_ARTIFACT = f"{ARTIFACT}linux-x64"

SYSTEM_NAMES = {"darwin": "macOS", "linux": "Linux", "windows": "Windows"}
NEW_CANDIDATE = (
    "Start a candidate run for the commit you want to release "
    "(gh workflow run release.yml --ref <branch> -f candidate=true), "
    "test its files, and set the tag again with the id of that run."
)
SET_AGAIN = (
    "Delete the tag and set it again with: git tag -a <tag> <commit> "
    '-m <tag> -m "Candidate-Run: <run id>" -m "Candidate-Sums: <digest>". The summary of the candidate run has the line.'
)


class Refusal(Exception):
    """A sentence that says what is wrong and what to do."""


def expected_files() -> dict[str, set[str]]:
    """The published files of each platform artifact: the inventory of a release."""
    expected = {}
    for system, arch in TARGETS:
        names = {f"{archive}-{system}-{arch}.zip" for archive in archives_for(system)}
        expected[f"{ARTIFACT}{system}-{arch}"] = names
    expected[PAGES_ARTIFACT] |= {f"module-{page}.md" for page in MODULE_PAGES}
    expected[PAGES_ARTIFACT] |= {"causes-subc.json", "causes-ck.json"}
    return {
        artifact: names | {f"{name}.sha256" for name in names}
        for artifact, names in expected.items()
    }


def digest_of(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for block in iter(lambda: file.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def checked_digests(folder: Path) -> dict[str, str]:
    """{published name: SHA-256} of a complete artifact folder whose sidecars all match."""
    expected = {f"{artifact}/{name}" for artifact, names in expected_files().items() for name in names}
    found = {path.relative_to(folder).as_posix() for path in folder.rglob("*") if path.is_file()}
    if expected - found:
        raise Refusal(f"The candidate lacks files: {', '.join(sorted(expected - found))}. {NEW_CANDIDATE}")
    if found - expected:
        raise Refusal(
            f"The candidate has files that no release has: {', '.join(sorted(found - expected))}. "
            f"Add them to the inventory in scripts/release/ or stop building them. {NEW_CANDIDATE}"
        )
    digests = {Path(name).name: digest_of(folder / name) for name in found}
    for name in sorted(expected):
        if name.endswith(".sha256"):
            continue
        asset = Path(name).name
        record = (folder / f"{name}.sha256").read_text(encoding="utf-8").split()
        if record != [digests[asset], asset]:
            raise Refusal(f"{asset}.sha256 doesn't match {asset}. {NEW_CANDIDATE}")
    return digests


def read_sums(path: Path) -> dict[str, str]:
    sums = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        record = re.fullmatch(r"([0-9a-f]{64})  (\S+)", line)
        if not record or record[2] in sums:
            raise Refusal(f"SHA256SUMS has a line that can't be used: {line!r}. {NEW_CANDIDATE}")
        sums[record[2]] = record[1]
    return sums


def differences(found: dict[str, str | None], sums: dict[str, str]) -> list[str]:
    """What is wrong with the found digests; None is a digest that isn't known."""
    problems = [f"{name} is missing" for name in sorted(set(sums) - set(found))]
    problems += [f"{name} isn't in SHA256SUMS" for name in sorted(set(found) - set(sums))]
    problems += [
        f"{name} has another digest"
        for name in sorted(set(found) & set(sums))
        if found[name] is not None and found[name] != sums[name]
    ]
    return problems


def write_sums(folder: str, target: str) -> str:
    digests = checked_digests(Path(folder))
    lines = [f"{digests[name]}  {name}\n" for name in sorted(digests)]
    Path(target).write_text("".join(lines), encoding="utf-8")
    return f"inventory complete: {len(digests)} assets"


def check_files(folder: str, sums: str) -> str:
    digests = checked_digests(Path(folder))
    problems = differences(digests, read_sums(Path(sums)))
    if problems:
        raise Refusal(f"The candidate's files differ from its SHA256SUMS: {', '.join(problems)}. {NEW_CANDIDATE}")
    return f"{len(digests)} files match their sidecars and SHA256SUMS"


def check_draft(assets_file: str, sums_file: str) -> str:
    # `gh api --paginate --slurp` gives a list of pages, and a release has over 100 files.
    assets = [asset for page in load(assets_file) for asset in page]
    sums = read_sums(Path(sums_file))
    digests = {
        asset["name"]: (asset.get("digest") or "").replace("sha256:", "", 1) or None for asset in assets
    }
    problems = differences(digests, sums)
    # An interrupted upload leaves an asset with its name but without its content.
    problems += [f"{a['name']} isn't fully uploaded" for a in assets if a.get("state") != "uploaded"]
    if problems:
        raise Refusal(
            f"The draft release differs from SHA256SUMS: {', '.join(problems)}. It stays a draft. "
            "Delete the draft and run this job again."
        )
    known = sum(digest is not None for digest in digests.values())
    unknown = f" GitHub gave no digest for {len(digests) - known}." if known < len(digests) else ""
    return f"The draft has the {len(digests)} files of SHA256SUMS, {known} compared by digest.{unknown}"


def judge_checks(runs_file: str, commit: str) -> str:
    """The checks of a pull request must have passed for the commit itself, on its branch.

    A run on master can rely on a pull request's run that tested exactly the same files
    (scripts/checks/ci-tested-run.py). It is green only if that run was, so it counts here.
    """
    runs = [
        run for run in load(runs_file)["workflow_runs"] if run["head_sha"] == commit and run["event"] == "push"
    ]
    if not runs:
        raise Refusal(f"Commit {commit} has no run of ci.yml. Push it to master, wait for the run, then run this job again.")
    newest = max(runs, key=lambda run: run["id"])
    if newest["status"] != "completed":
        raise Refusal(f"The checks of commit {commit} still run: {newest['html_url']}. Wait, then run this job again.")
    if newest["conclusion"] != "success":
        raise Refusal(f"The checks of commit {commit} didn't pass ({newest['conclusion']}): {newest['html_url']}.")
    return f"The checks of {commit} passed: {newest['html_url']}"


def tested_sums(tag_file: str, sums_file: str) -> str:
    """Repeating a job of the run after the tests gives new files under the same run id."""
    named = re.findall(r"^Candidate-Sums:[ \t]*(.*?)[ \t\r]*$", load(tag_file)["message"], re.M)
    if len(named) != 1 or not re.fullmatch(r"[0-9a-f]{64}", named[0]):
        raise Refusal(f"The tag's message must have one line 'Candidate-Sums: <SHA-256 of SHA256SUMS>'. {SET_AGAIN}")
    found = digest_of(Path(sums_file))
    if found != named[0]:
        raise Refusal(
            f"The run's files aren't the tested ones: its SHA256SUMS has the digest {found}, and the tag names "
            f"{named[0]}. {NEW_CANDIDATE}"
        )
    return "The run still has the files that the tag names"


def tag_object(ref_file: str) -> str:
    target = load(ref_file)["object"]
    if target["type"] != "tag":
        raise Refusal(f"This is a lightweight tag, which can't name its candidate run. {SET_AGAIN}")
    return target["sha"]


def candidate_run(tag_file: str, commit: str) -> str:
    tag = load(tag_file)
    if tag["object"]["type"] != "commit" or tag["object"]["sha"] != commit:
        raise Refusal(
            f"The tag now points at {tag['object']['type']} {tag['object']['sha']}, but this run belongs to "
            f"commit {commit}. Look at the run of the moved tag, or set the tag on a commit again."
        )
    runs = re.findall(r"^Candidate-Run:[ \t]*(.*?)[ \t\r]*$", tag["message"], re.M)
    if not runs:
        raise Refusal(f"The tag's message has no line 'Candidate-Run: <run id>'. {SET_AGAIN}")
    if len(runs) > 1 or not re.fullmatch(r"[0-9]+", runs[0]):
        raise Refusal(
            f"The tag's message must name one run by its number, but it says: {', '.join(runs)}. {SET_AGAIN}"
        )
    return runs[0]


def judge_run(run_file: str, artifacts_file: str, repository: str, commit: str) -> str:
    run, answer = load(run_file), load(artifacts_file)
    named = f"Run {run['id']}, which the tag names,"
    if run["repository"]["full_name"] != repository:
        raise Refusal(f"{named} belongs to {run['repository']['full_name']}, not to {repository}. {NEW_CANDIDATE}")
    # GitHub can add the branch to the path: .github/workflows/release.yml@master.
    if run["path"].partition("@")[0] != WORKFLOW:
        raise Refusal(f"{named} is a run of {run['path']}, not of {WORKFLOW}. {NEW_CANDIDATE}")
    if run["event"] != "workflow_dispatch":
        raise Refusal(f"{named} was started by {run['event']}, not as a candidate. {NEW_CANDIDATE}")
    if run["head_sha"] != commit:
        raise Refusal(f"{named} built commit {run['head_sha']}, but the tag is on {commit}. {NEW_CANDIDATE}")
    if run["status"] != "completed":
        raise Refusal(f"{named} hasn't finished ({run['status']}). Wait for it, test its files, then run this job again.")
    if run["conclusion"] != "success":
        raise Refusal(f"{named} didn't succeed ({run['conclusion']}). {NEW_CANDIDATE}")

    artifacts = answer["artifacts"]
    if answer["total_count"] > len(artifacts):
        raise Refusal(
            f"{named} has {answer['total_count']} artifacts, but only {len(artifacts)} were read. "
            f"Read all of them in {WORKFLOW}."
        )
    # A repeated job can leave a second artifact with the same name, and a download takes
    # the newest one.
    newest = {item["name"]: item for item in sorted(artifacts, key=lambda item: item["id"])}
    # GitHub doesn't tell a run's inputs, so the names of its artifacts show what it built.
    if not any(name.startswith(ARTIFACT) for name in newest):
        kind = "is a rehearsal" if any(name.startswith(REHEARSAL) for name in newest) else "has no candidate files"
        raise Refusal(f"{named} {kind}, so its files can't be published. {NEW_CANDIDATE}")
    needed = [*expected_files(), SUMS_ARTIFACT]
    missing = [name for name in needed if name not in newest]
    if missing:
        raise Refusal(f"{named} lacks the artifacts {', '.join(missing)}. {NEW_CANDIDATE}")
    expired = [name for name in needed if newest[name]["expired"]]
    if expired:
        raise Refusal(f"{named} has expired artifacts: {', '.join(expired)}. {NEW_CANDIDATE}")
    return f"Run {run['id']} is a complete candidate of {commit}: {run['html_url']}"


def notes() -> str:
    """The text of the release page."""
    programs = []
    for name, spec in ARCHIVES.items():
        systems = spec.get("systems", SYSTEMS)
        only = "" if len(systems) == len(SYSTEMS) else f" ({' and '.join(SYSTEM_NAMES[s] for s in systems)})"
        programs.append(name + only)
    return (
        f"Subconscious alpha archives: {', '.join(programs[:-1])}, and {programs[-1]}. If the previous release "
        "could not install the CortexKit menu during upgrade, run ck upgrade again or ck setup with the new ck."
    )


def load(path: str):
    return json.loads(Path(path).read_text(encoding="utf-8"))


COMMANDS = {
    "write-sums": (write_sums, 2),
    "judge-checks": (judge_checks, 2),
    "tag-object": (tag_object, 1),
    "candidate-run": (candidate_run, 2),
    "judge-run": (judge_run, 4),
    "tested-sums": (tested_sums, 2),
    "check-files": (check_files, 2),
    "check-draft": (check_draft, 2),
    "notes": (notes, 0),
}


def main(args: list[str]) -> int:
    command, count = COMMANDS.get(args[0] if args else "", (None, 0))
    if command is None or len(args) != count + 1:
        print(__doc__, file=sys.stderr)
        return 2
    try:
        print(command(*args[1:]))
    except Refusal as refusal:
        # Standard output can be the value that the workflow reads, such as the run id.
        print(f"::error::{refusal}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
