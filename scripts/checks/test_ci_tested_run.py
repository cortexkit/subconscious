#!/usr/bin/env python3
"""Tests for ci-tested-run.py, and for the conditions in ci.yml that rely on it."""
import copy
import importlib.util
import re
import subprocess
import sys
import unittest
from pathlib import Path

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("ci_tested_run", ROOT / "scripts/checks/ci-tested-run.py")
tested = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(tested)

REPOSITORY = "owner/repository"
COMMIT, HEAD, TREE = "c" * 40, "b" * 40, "7" * 40
JOBS = ["Lint (ubuntu)", "Test (windows) / Partition slice:1/4", "Test verdict", "Record the tested files"]


class Github:
    """The answers of the API for one good run. A test changes one of them."""

    def __init__(self):
        self.trees = {COMMIT: TREE, HEAD: TREE}
        self.artifacts = [{"name": f"tested-tree-{TREE}", "expired": False, "workflow_run": {"id": 7}}]
        self.run = {
            "path": ".github/workflows/ci.yml", "event": "pull_request", "status": "completed",
            "conclusion": "success", "head_sha": HEAD, "html_url": "https://github.com/run/7",
            "repository": {"full_name": REPOSITORY}, "head_repository": {"full_name": REPOSITORY},
        }
        self.jobs = [{"name": name, "conclusion": "success"} for name in JOBS]
        self.jobs.append({"name": "Build cache", "conclusion": "skipped"})
        self.total = len(self.jobs)
        self.others = {}

    def __call__(self, path):
        path = path.removeprefix(f"repos/{REPOSITORY}/")
        if path.startswith("git/commits/"):
            return {"tree": {"sha": self.trees[path.rpartition("/")[2]]}}
        if path.startswith("actions/artifacts?"):
            assert f"name=tested-tree-{self.trees[COMMIT]}&" in path, path
            return {"artifacts": self.artifacts}
        if "/jobs?" in path:
            return {"total_count": self.total, "jobs": self.jobs}
        number = int(path.rpartition("/")[2])
        return self.others.get(number, self.run)


class FindTests(unittest.TestCase):
    def setUp(self):
        self.github, self.said = Github(), []

    def find(self):
        return tested.find(self.github, REPOSITORY, COMMIT, self.said.append)

    def refused(self, reason):
        self.assertIsNone(self.find())
        self.assertIn(reason, " ".join(self.said))

    def test_a_green_run_with_the_same_files_counts(self):
        self.assertEqual(self.find(), ("https://github.com/run/7", JOBS[:2]))

    def test_a_run_without_an_artifact_for_this_tree_is_not_found(self):
        self.github.artifacts = []
        self.refused("No pull request run tested")

    def test_an_expired_or_differently_named_artifact_does_not_count(self):
        self.github.artifacts[0]["expired"] = True
        self.github.artifacts.append({"name": "tested-tree-x", "expired": False, "workflow_run": {"id": 7}})
        self.refused("No pull request run tested")

    def test_what_makes_a_run_count_is_all_needed(self):
        for change, reason in (
            ({"path": ".github/workflows/other.yml"}, "a run of .github/workflows/other.yml"),
            ({"repository": {"full_name": "other/repository"}}, "in other/repository"),
            ({"event": "push"}, "started by push"),
            ({"event": "workflow_dispatch"}, "started by workflow_dispatch"),
            ({"head_repository": {"full_name": "fork/repository"}}, "belongs to another repository"),
            ({"head_repository": None}, "belongs to another repository"),
            ({"status": "in_progress", "conclusion": None}, "it is in_progress"),
            ({"conclusion": "failure"}, "result failure"),
            ({"conclusion": "cancelled"}, "result cancelled"),
        ):
            with self.subTest(change):
                self.setUp()
                self.github.run.update(change)
                self.refused(reason)

    def test_a_branch_with_other_files_does_not_count(self):
        self.github.trees[HEAD] = "8" * 40
        self.refused("has other files")

    def test_a_job_that_failed_or_can_not_be_read_does_not_count(self):
        self.github.jobs[0]["conclusion"] = "failure"
        self.refused("not every job of it is green")
        self.setUp()
        self.github.total += 1
        self.refused("could be read")
        self.setUp()
        self.github.jobs[2]["conclusion"] = "skipped"
        self.refused("no green Test verdict")

    def test_an_older_run_counts_when_the_newest_does_not(self):
        self.github.artifacts.append({**self.github.artifacts[0], "workflow_run": {"id": 9}})
        self.github.others[9] = {**copy.deepcopy(self.github.run), "conclusion": "failure"}
        self.assertEqual(self.find()[0], "https://github.com/run/7")

    def test_without_an_answer_from_github_nothing_is_printed_and_nothing_fails(self):
        result = subprocess.run(
            [sys.executable, "-B", ROOT / "scripts/checks/ci-tested-run.py", REPOSITORY, COMMIT],
            capture_output=True, encoding="utf-8", env={"PATH": "/nonexistent"},
        )
        self.assertEqual((result.returncode, result.stdout), (0, ""))
        self.assertIn("Can't find out", result.stderr)


class WorkflowTests(unittest.TestCase):
    """A job without the condition would run although it's reported as tested before."""

    def test_every_job_either_waits_for_the_answer_or_runs_by_itself(self):
        text = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8").split("\njobs:\n", 1)[1]
        parts = re.split(r"^  ([a-z][a-z-]*):\n", text, flags=re.M)
        jobs = dict(zip(parts[1::2], parts[2::2]))
        condition = (
            "    needs: find-tested-run\n"
            "    if: ${{ !cancelled() && needs.find-tested-run.outputs.run == '' }}\n"
        )
        without = {name for name, body in jobs.items() if condition not in body}
        self.assertEqual(without, {
            "find-tested-run", "tested-before", "record-tested-files", "published-crate-semver", "build-cache",
            "test-verdict",
            # Skipped together with the build that it starts.
            "smoke-macos-intel",
        })
        self.assertIn("    needs: build-macos-intel\n", jobs["smoke-macos-intel"])
        # Without a condition of its own it would be skipped together with find-tested-run.
        self.assertIn(
            "    if: ${{ !cancelled() && needs.build-macos-intel.result == 'success' }}\n",
            jobs["smoke-macos-intel"],
        )
        for name in tested.OWN_JOBS:
            self.assertIn(f"    name: {name}\n", text)
        lanes = re.search(r"^    needs: \[(.*)\]$", jobs["test-verdict"], re.M)[1].split(", ")
        self.assertEqual(
            {name for name in jobs if name.startswith(("lint", "test-", "doc-tests", "linux-")) or name.endswith("-macos-intel")} - {"test-verdict"},
            set(lanes) - {"find-tested-run", "tested-before"},
        )


if __name__ == "__main__":
    unittest.main()
