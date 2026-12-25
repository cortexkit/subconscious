#!/usr/bin/env python3
"""Find the pull request run that already tested exactly the files of a master commit.

    ci-tested-run.py <owner/repository> <commit>

ci.yml asks this on a push to master. If there is such a run, the push doesn't repeat its
tests, and its checks name the run. Every run for a pull request keeps an artifact named
tested-tree-<git tree of what it checked out>, because GitHub's own data about a run only
names the pull request's branch, and not the merge with master that was tested. A run
counts only if all of this holds, read from GitHub's API:

* it is a run of ci.yml in this repository, for a pull request from a branch of this
  repository. A fork could write what it likes into its artifact;
* it is complete and green, with every job of it;
* its artifact names the tree of the master commit, and the last commit of its branch has
  that tree, too. So the workflow that said "green" is the one that is on master.

Prints `run=<url>` and `checks=<JSON list of its jobs>` for $GITHUB_OUTPUT. If there is no
such run, or if anything can't be read, it prints nothing and says why on standard error:
then the tests run. It always ends with 0, because that isn't a failure of the commit.
"""
import json
import subprocess
import sys

WORKFLOW = ".github/workflows/ci.yml"
VERDICT = "Test verdict"
# Jobs that are only for a pull request, or that a run on master does itself in any case.
OWN_JOBS = {"Record the tested files", "Published crate semver", VERDICT}


class NotTested(Exception):
    """Why a run can't stand in for the tests."""


def github(path):
    answer = subprocess.run(["gh", "api", path], capture_output=True, encoding="utf-8", timeout=60, check=True)
    return json.loads(answer.stdout)


def tree_of(api, repository, commit):
    return api(f"repos/{repository}/git/commits/{commit}")["tree"]["sha"]


def judge(api, repository, tree, number):
    """The URL of a run and the names of its checks, or a reason why it doesn't count."""
    run = api(f"repos/{repository}/actions/runs/{number}")
    # GitHub can add the branch to the path: .github/workflows/ci.yml@master.
    if run["path"].partition("@")[0] != WORKFLOW or run["repository"]["full_name"] != repository:
        raise NotTested(f"it is a run of {run['path']} in {run['repository']['full_name']}")
    if run["event"] != "pull_request":
        raise NotTested(f"it was started by {run['event']}")
    # The head repository is null after a fork was deleted.
    if (run["head_repository"] or {}).get("full_name") != repository:
        raise NotTested("its branch belongs to another repository")
    if run["status"] != "completed" or run["conclusion"] != "success":
        raise NotTested(f"it is {run['status']} with the result {run['conclusion']}")
    if tree_of(api, repository, run["head_sha"]) != tree:
        raise NotTested(f"the last commit of its branch, {run['head_sha']}, has other files")
    answer = api(f"repos/{repository}/actions/runs/{number}/jobs?filter=latest&per_page=100")
    jobs = answer["jobs"]
    if answer["total_count"] != len(jobs):
        raise NotTested(f"only {len(jobs)} of its {answer['total_count']} jobs could be read")
    green = {job["name"] for job in jobs if job["conclusion"] == "success"}
    others = [job["name"] for job in jobs if job["conclusion"] not in ("success", "skipped")]
    if others or not green - OWN_JOBS:
        raise NotTested(f"not every job of it is green: {others}")
    # This job requires every group of tests to have run and passed.
    if VERDICT not in green:
        raise NotTested(f"it has no green {VERDICT}")
    return run["html_url"], sorted(green - OWN_JOBS)


def find(api, repository, commit, say):
    tree = tree_of(api, repository, commit)
    artifacts = api(f"repos/{repository}/actions/artifacts?name=tested-tree-{tree}&per_page=100")["artifacts"]
    numbers = {a["workflow_run"]["id"] for a in artifacts if a["name"] == f"tested-tree-{tree}" and not a["expired"]}
    if not numbers:
        say(f"No pull request run tested the tree {tree} of {commit}.")
    for number in sorted(numbers, reverse=True)[:5]:
        try:
            return judge(api, repository, tree, number)
        except NotTested as reason:
            say(f"Run {number} tested the tree {tree}, but doesn't count: {reason}.")
    return None


def main(arguments):
    if len(arguments) != 2:
        sys.exit(__doc__)

    def say(text):
        print(text, file=sys.stderr)

    try:
        found = find(github, *arguments, say)
    except Exception as error:  # Whatever went wrong, the tests can still run.
        say(f"Can't find out whether these files were tested: {error!r} {getattr(error, 'stderr', '') or ''}")
        return
    if found is None:
        say("The tests run.")
        return
    url, checks = found
    print(f"run={url}")
    print(f"checks={json.dumps(checks)}")
    say(f"{url} tested exactly these files, so its {len(checks)} checks aren't repeated.")


if __name__ == "__main__":
    main(sys.argv[1:])
