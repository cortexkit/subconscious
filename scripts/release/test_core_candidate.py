#!/usr/bin/env python3
"""The rules for publishing a candidate, run against small files and the shapes of GitHub's API."""
import contextlib
import hashlib
import io
import json
import pathlib
import re
import tempfile
import unittest

import core_candidate as rules

REPOSITORY = "cortexkit/subconscious"
COMMIT = "a" * 40
OTHER = "b" * 40
RUN = 4711
WORKFLOW = pathlib.Path(__file__).resolve().parents[2] / ".github/workflows/release.yml"


def sha(content):
    return hashlib.sha256(content).hexdigest()


class Case(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)

    def json(self, name, value):
        path = self.root / name
        path.write_text(json.dumps(value))
        return str(path)

    def run_rules(self, *args):
        said, errors = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(said), contextlib.redirect_stderr(errors):
            code = rules.main([str(arg) for arg in args])
        return code, said.getvalue(), errors.getvalue()

    def assert_passes(self, *args):
        code, said, errors = self.run_rules(*args)
        self.assertEqual((code, errors), (0, ""))
        return said.strip()

    def assert_refused(self, named, *args):
        code, said, errors = self.run_rules(*args)
        self.assertEqual((code, said), (1, ""), errors)
        self.assertTrue(errors.startswith("::error::"), errors)
        # A workflow command ends with its line, so the rest of the text would get lost.
        self.assertEqual(errors.count("\n"), 1, errors)
        self.assertIn(named, errors)
        return errors


class ChecksTests(Case):
    def checks(self, *runs):
        rows = [
            {"id": number, "head_sha": COMMIT, "event": "push", "status": "completed", "conclusion": "success",
             "html_url": f"https://example.invalid/{number}", **changes}
            for number, changes in enumerate(runs, 1)
        ]
        return "judge-checks", self.json("checks.json", {"workflow_runs": rows}), COMMIT

    def test_the_commits_own_green_run_is_needed(self):
        self.assert_passes(*self.checks({}))
        self.assert_refused("has no run of ci.yml", *self.checks())
        self.assert_refused("has no run of ci.yml", *self.checks({"head_sha": OTHER}))
        self.assert_refused("has no run of ci.yml", *self.checks({"event": "pull_request"}))
        self.assert_refused("still run", *self.checks({"status": "in_progress", "conclusion": None}))

    def test_the_newest_run_counts(self):
        self.assert_passes(*self.checks({"conclusion": "failure"}, {}))
        for conclusion in ("failure", "cancelled", "timed_out"):
            self.assert_refused(f"didn't pass ({conclusion})", *self.checks({}, {"conclusion": conclusion}))


class TestedSumsTests(Case):
    def sums(self, message):
        sums = self.root / "SHA256SUMS"
        sums.write_bytes(b"sums\n")
        return "tested-sums", self.json("tag.json", {"message": message}), sums

    def test_the_tag_names_the_files_that_were_tested(self):
        self.assert_passes(*self.sums(f"v\n\nCandidate-Run: {RUN}\n\nCandidate-Sums: {sha(b'sums' + bytes([10]))}\n"))

    def test_files_built_after_the_tests_are_refused(self):
        self.assert_refused("aren't the tested ones", *self.sums(f"Candidate-Sums: {sha(b'other')}"))

    def test_a_tag_without_one_whole_digest_is_refused(self):
        whole = f"Candidate-Sums: {sha(b'sums' + bytes([10]))}"
        for message in ("v", whole[:-1], f"{whole}\n{whole}"):
            self.assert_refused("must have one line 'Candidate-Sums:", *self.sums(message))


class TagTests(Case):
    def candidate(self, message, commit=COMMIT, kind="commit"):
        tag = self.json("tag.json", {"message": message, "object": {"type": kind, "sha": commit}})
        return "candidate-run", tag, COMMIT

    def test_an_annotated_tag_names_its_run(self):
        ref = self.json("ref.json", {"object": {"type": "tag", "sha": OTHER}})
        self.assertEqual(self.assert_passes("tag-object", ref), OTHER)
        for message in (f"subc-core-v1.2.3\n\nCandidate-Run: {RUN}\n", f"v\r\nCandidate-Run:{RUN} \r\nSigned: x\r\n"):
            with self.subTest(message):
                self.assertEqual(self.assert_passes(*self.candidate(message)), str(RUN))

    def test_a_lightweight_tag_is_refused(self):
        ref = self.json("ref.json", {"object": {"type": "commit", "sha": COMMIT}})
        self.assertIn("git tag -a", self.assert_refused("lightweight tag", "tag-object", ref))

    def test_a_tag_without_the_line_is_refused(self):
        for message in ("subc-core-v1.2.3\n", f"The Candidate-Run: {RUN}\n", f"candidate {RUN}"):
            with self.subTest(message):
                said = self.assert_refused("has no line 'Candidate-Run: <run id>'", *self.candidate(message))
                self.assertIn("git tag -a", said)

    def test_a_tag_that_names_no_single_run_is_refused(self):
        for line in ("Candidate-Run:", "Candidate-Run: latest", "Candidate-Run: 1/../2", "Candidate-Run: 1\nCandidate-Run: 2"):
            with self.subTest(line):
                self.assert_refused("must name one run by its number", *self.candidate(f"v\n\n{line}\n"))

    def test_a_moved_tag_is_refused(self):
        self.assert_refused(f"points at commit {OTHER}", *self.candidate(f"Candidate-Run: {RUN}", commit=OTHER))
        self.assert_refused("points at tree", *self.candidate(f"Candidate-Run: {RUN}", kind="tree"))


class RunTests(Case):
    def setUp(self):
        super().setUp()
        self.facts = {
            "id": RUN, "path": ".github/workflows/release.yml", "event": "workflow_dispatch",
            "status": "completed", "conclusion": "success", "head_sha": COMMIT,
            "repository": {"full_name": REPOSITORY}, "html_url": f"https://github.com/{REPOSITORY}/actions/runs/{RUN}",
        }
        names = ["darwin-arm64", "darwin-x64", "linux-x64", "linux-arm64", "windows-x64", "windows-arm64", "sums"]
        self.artifacts = [
            {"id": number, "name": f"subc-core-candidate-{name}", "expired": False} for number, name in enumerate(names, 1)
        ]

    def arguments(self, total=None):
        answer = {"total_count": len(self.artifacts) if total is None else total, "artifacts": self.artifacts}
        return "judge-run", self.json("run.json", self.facts), self.json("artifacts.json", answer), REPOSITORY, COMMIT

    def refused(self, named, **changes):
        self.facts.update(changes)
        said = self.assert_refused(named, *self.arguments())
        self.assertIn(f"Run {RUN}, which the tag names,", said)
        return said

    def test_a_finished_candidate_of_the_tagged_commit_passes(self):
        self.assertIn(f"actions/runs/{RUN}", self.assert_passes(*self.arguments()))
        self.facts["path"] += "@master"
        self.assert_passes(*self.arguments())

    def test_a_run_of_another_commit_is_refused(self):
        self.assertIn("-f candidate=true", self.refused(f"built commit {OTHER}, but the tag is on {COMMIT}", head_sha=OTHER))

    def test_a_run_that_did_not_succeed_is_refused(self):
        for conclusion in ("failure", "cancelled", "timed_out"):
            with self.subTest(conclusion):
                self.assertIn("-f candidate=true", self.refused(f"didn't succeed ({conclusion})", conclusion=conclusion))

    def test_a_run_that_is_still_going_is_refused(self):
        self.assertIn("Wait for it", self.refused("hasn't finished (in_progress)", status="in_progress", conclusion=None))

    def test_a_run_of_another_workflow_is_refused(self):
        self.refused("is a run of .github/workflows/release-npm.yml", path=".github/workflows/release-npm.yml")

    def test_a_run_of_another_repository_is_refused(self):
        self.refused("belongs to someone/subconscious", repository={"full_name": "someone/subconscious"})

    def test_a_run_that_nobody_started_by_hand_is_refused(self):
        self.refused("was started by push", event="push")

    def test_a_rehearsal_is_refused(self):
        for artifact in self.artifacts:
            artifact["name"] = artifact["name"].replace("candidate", "rehearsal")
        self.assertIn("-f candidate=true", self.refused("is a rehearsal"))

    def test_a_run_without_artifacts_is_refused(self):
        self.artifacts = []
        self.refused("has no candidate files")

    def test_each_missing_artifact_is_named(self):
        for artifact in list(self.artifacts):
            with self.subTest(artifact["name"]):
                self.artifacts.remove(artifact)
                self.refused(f"lacks the artifacts {artifact['name']}.")
                self.artifacts.append(artifact)

    def test_each_expired_artifact_is_named(self):
        for artifact in self.artifacts:
            with self.subTest(artifact["name"]):
                artifact["expired"] = True
                self.refused(f"has expired artifacts: {artifact['name']}.")
                artifact["expired"] = False

    def test_the_newest_artifact_of_a_name_counts(self):
        name = self.artifacts[0]["name"]
        self.artifacts.insert(0, {"id": 99, "name": name, "expired": True})
        self.refused(f"has expired artifacts: {name}.")
        self.artifacts[0].update(id=0)
        self.assert_passes(*self.arguments())

    def test_an_incomplete_list_of_artifacts_is_refused(self):
        self.assert_refused("only 7 were read", *self.arguments(total=101))


class CandidateCase(Case):
    """A complete artifact folder with its SHA256SUMS."""

    def setUp(self):
        super().setUp()
        self.folder = self.root / "files"
        self.sums = self.root / "SHA256SUMS"
        for artifact, names in rules.expected_files().items():
            (self.folder / artifact).mkdir(parents=True)
            for name in names:
                if not name.endswith(".sha256"):
                    self.write(artifact, name, name.encode())
        self.assert_passes("write-sums", self.folder, self.sums)

    def write(self, artifact, name, content, ending="\n"):
        (self.folder / artifact / name).write_bytes(content)
        (self.folder / artifact / f"{name}.sha256").write_bytes(f"{sha(content)}  {name}{ending}".encode())


class FileTests(CandidateCase):
    def check(self):
        return "check-files", self.folder, self.sums

    def test_the_inventory_includes_both_cause_lists_and_their_sidecars(self):
        names = {name for files in rules.expected_files().values() for name in files}
        # Eleven programs, one of them not for Windows, for six platforms, two pages and two cause lists.
        self.assertEqual(len(names), 2 * (11 * 6 - 2 + 2 + 2))
        # The candidate run is the first to compare the two, an hour after the merge.
        packed = set(re.findall(r"causes-[a-z]+\.json", WORKFLOW.read_text()))
        self.assertEqual(packed, {name for name in names if name.startswith("causes-") and name.endswith(".json")})
        self.assertIn("causes-ck.json.sha256", rules.expected_files()["subc-core-candidate-linux-x64"])
        for name in ("ck-darwin-arm64.zip", "ck-darwin-x64.zip", "ck-sandbox-launch-linux-arm64.zip.sha256", "module-ckbus.md"):
            self.assertIn(name, names)
        self.assertNotIn("ck-sandbox-launch-windows-x64.zip", names)

    def test_the_sums_are_sorted_and_cover_every_file(self):
        lines = self.sums.read_text().splitlines()
        names = [line[66:] for line in lines]
        self.assertEqual(names, sorted(names))
        paths = [path for path in self.folder.rglob("*") if path.is_file()]
        self.assertEqual(set(lines), {f"{sha(path.read_bytes())}  {path.name}" for path in paths})

    def test_a_complete_candidate_passes(self):
        self.assertIn("136 files", self.assert_passes(*self.check()))

    def test_the_line_ending_of_a_windows_sidecar_is_accepted(self):
        self.write("subc-core-candidate-windows-x64", "ck-windows-x64.zip", b"x", "\r\n")
        self.assert_passes("write-sums", self.folder, self.sums)
        self.assert_passes(*self.check())

    def test_a_missing_platform_or_file_is_named(self):
        (self.folder / "subc-core-candidate-linux-x64/module-ckbus.md").unlink()
        for path in (self.folder / "subc-core-candidate-windows-arm64").iterdir():
            path.unlink()
        for command in ("write-sums", "check-files"):
            said = self.assert_refused("candidate-windows-arm64/ck-windows-arm64.zip,", command, self.folder, self.sums)
            self.assertIn("module-ckbus.md", said)

    def test_a_sidecar_that_does_not_match_is_refused(self):
        folder, name = "subc-core-candidate-linux-x64", "ck-linux-x64.zip"
        sidecar = self.folder / folder / f"{name}.sha256"
        for record in (f"{sha(b'other')}  {name}\n", f"{sha(name.encode())}  ck-linux-arm64.zip\n", ""):
            with self.subTest(record):
                sidecar.write_text(record)
                for command in ("write-sums", "check-files"):
                    self.assert_refused(f"{name}.sha256 doesn't match {name}.", command, self.folder, self.sums)

    def test_a_file_that_no_release_has_is_refused(self):
        self.write("subc-core-candidate-linux-x64", "ck-new-linux-x64.zip", b"new")
        for command in ("write-sums", "check-files"):
            self.assert_refused("has files that no release has: subc-core-candidate-linux-x64/ck-new",
                                command, self.folder, self.sums)

    def test_the_same_file_in_two_artifacts_is_refused(self):
        self.write("subc-core-candidate-linux-x64", "ck-linux-arm64.zip", b"second")
        self.assert_refused("candidate-linux-x64/ck-linux-arm64.zip", *self.check())

    def test_a_file_more_than_in_the_sums_is_refused(self):
        lines = self.sums.read_text().splitlines(keepends=True)
        self.sums.write_text("".join(line for line in lines if not line.endswith("  ck-linux-x64.zip\n")))
        self.assert_refused("SHA256SUMS: ck-linux-x64.zip isn't in SHA256SUMS.", *self.check())

    def test_a_file_less_than_in_the_sums_is_refused(self):
        with self.sums.open("a") as file:
            file.write(f"{sha(b'x')}  zz.zip\n")
        self.assert_refused("SHA256SUMS: zz.zip is missing.", *self.check())

    def test_other_bytes_than_in_the_sums_are_refused_even_with_a_fitting_sidecar(self):
        self.write("subc-core-candidate-linux-x64", "ck-linux-x64.zip", b"built again")
        self.assert_refused("ck-linux-x64.zip has another digest", *self.check())

    def test_sums_that_cannot_be_read_are_refused(self):
        first = self.sums.read_text().splitlines()[0]
        for line in ("no digest", first):
            with self.subTest(line):
                original = self.sums.read_text()
                self.sums.write_text(f"{original}{line}\n")
                self.assert_refused("has a line that can't be used", *self.check())
                self.sums.write_text(original)


class DraftTests(CandidateCase):
    def setUp(self):
        super().setUp()
        self.assets = [
            {"name": line[66:], "digest": f"sha256:{line[:64]}", "state": "uploaded"}
            for line in self.sums.read_text().splitlines()
        ]

    def draft(self):
        pages = [self.assets[:100], self.assets[100:]]
        return "check-draft", self.json("assets.json", pages), self.sums

    def test_a_draft_with_every_file_passes(self):
        self.assertIn("136 files of SHA256SUMS, 136 compared by digest.", self.assert_passes(*self.draft()))

    def test_a_draft_that_lacks_a_file_is_refused(self):
        # The last one is on the second page of GitHub's answer.
        lost = self.assets.pop()["name"]
        self.assertIn("stays a draft", self.assert_refused(f"SHA256SUMS: {lost} is missing.", *self.draft()))

    def test_a_draft_with_another_digest_is_refused(self):
        self.assets[-1]["digest"] = f"sha256:{'0' * 64}"
        self.assert_refused(f"{self.assets[-1]['name']} has another digest.", *self.draft())

    def test_a_draft_with_a_file_more_is_refused(self):
        self.assets.append({"name": "ck-old.zip", "digest": None, "state": "uploaded"})
        self.assertIn("Delete the draft", self.assert_refused("ck-old.zip isn't in SHA256SUMS.", *self.draft()))

    def test_an_interrupted_upload_is_refused(self):
        self.assets[0].update(state="starter", digest=None)
        self.assert_refused(f"{self.assets[0]['name']} isn't fully uploaded.", *self.draft())

    def test_a_file_without_a_digest_is_compared_by_name_and_counted(self):
        self.assets[0]["digest"] = None
        del self.assets[1]["digest"]
        self.assertIn("134 compared by digest. GitHub gave no digest for 2.", self.assert_passes(*self.draft()))


class WorkflowTests(unittest.TestCase):
    """What must stay true in release.yml for these rules to protect a release."""

    def setUp(self):
        self.text = WORKFLOW.read_text(encoding="utf-8")
        parts = re.split(r"^  ([a-z][a-z-]*):\n", self.text.split("\njobs:\n", 1)[1], flags=re.M)
        self.jobs = dict(zip(parts[1::2], parts[2::2]))

    def test_only_the_publishing_job_can_change_a_release_and_it_builds_nothing(self):
        writing = [name for name, job in self.jobs.items() if "contents: write" in job or "gh release" in job]
        self.assertEqual(writing, ["publish-subconscious-release"])
        job = self.jobs["publish-subconscious-release"]
        for word in ("secrets.", "cargo ", "scripts/release/package", "inputs."):
            self.assertNotIn(word, job)
        # Undrafting is the very last thing, after every comparison.
        last = job.rstrip().splitlines()[-1]
        self.assertIn("--draft=false", last)
        self.assertEqual(job.count("--draft=false"), 1)
        order = [job.index(f"core_candidate.py {command} ") for command in
                 ("judge-checks", "tag-object", "candidate-run", "judge-run", "tested-sums", "check-files", "check-draft")]
        self.assertEqual(order, sorted(order))

    def test_every_job_that_builds_runs_only_when_started_by_hand(self):
        for name in ("linux-binaries", "windows-binaries", "macos-binaries"):
            with self.subTest(name):
                self.assertIn("\n    if: github.event_name == 'workflow_dispatch'\n", self.jobs[name])
                self.assertIn("contents: read", self.jobs[name])

    def test_the_platform_jobs_upload_the_artifacts_that_the_rules_expect(self):
        uploaded = set()
        for job in self.jobs.values():
            arches = re.findall(r"^ +(?:- )?arch: (\w+)$", job, re.M)
            for name in re.findall(r"^          name: (subc-core-candidate-\S.*)$", job, re.M):
                uploaded |= {name.replace("${{ matrix.arch }}", arch) for arch in arches or [""]}
        self.assertEqual(uploaded, {*rules.expected_files(), rules.SUMS_ARTIFACT})

    def test_candidate_sums_wait_for_native_intel_archive_checks_but_not_test_suites(self):
        parts = self.jobs["macos-parts"]
        self.assertIn("runs-on: macos-latest", parts)
        self.assertIn("target: x86_64-apple-darwin", parts)
        self.assertIn("name: subc-core-part-darwin-${{ matrix.arch }}-${{ matrix.part }}", parts)
        archives = self.jobs["macos-intel-archives"]
        self.assertIn("needs: macos-binaries", archives)
        self.assertIn("runs-on: macos-15-intel", archives)
        self.assertIn("check-macos-intel-archives.sh", archives)
        self.assertNotIn("macos-intel-tests", self.jobs)
        self.assertRegex(self.jobs["candidate-sums"], r"needs: \[[^\n]*\bmacos-intel-archives\b")
        self.assertNotIn("macos-intel-tests", self.jobs["candidate-sums"])


class NotesTests(unittest.TestCase):
    def test_the_release_page_names_every_program(self):
        self.assertEqual(
            rules.notes(),
            "Subconscious alpha archives: ck, ck-subc, ck-subc-mcp, ck-script-runner-bun, ck-script-runner-python, "
            "ck-nats-server, ck-nats-engine, ck-bus, ck-menu, ck-mcp-stdio-adapter, and ck-sandbox-launch (macOS and "
            "Linux). If the previous release could not install the CortexKit menu during upgrade, run ck upgrade again "
            "or ck setup with the new ck.",
        )


if __name__ == "__main__":
    unittest.main()
