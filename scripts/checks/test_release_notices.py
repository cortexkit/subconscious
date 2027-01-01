#!/usr/bin/env python3
"""Tests for the scripts that keep license texts in every release archive."""

import contextlib
import importlib.util
import io
import json
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

# Loading the scripts must not leave a __pycache__ folder in the checkout.
sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[2]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


checker = load("check_release_notices", "scripts/checks/check-release-notices.py")
engine = load("check_nats_engine_licenses", "scripts/release/check_nats_engine_licenses.py")
notices = load("third_party_notices", "scripts/release/third_party_notices.py")

INPUTS = (
    ".github/workflows/release.yml",
    "scripts/release/third_party_notices.py",
    "scripts/release/package-unix-archives.sh",
    "scripts/release/package-windows-archives.ps1",
    "scripts/release/macos-sign-notarize.sh",
    "engine/nats/go.mod",
    "clients/script-runner/scripts/build.ts",
    "clients/script-runner/bun.lock",
    "clients/script-runner/src/lock.ts",
    "clients/script-runner/src/warnings.ts",
    "clients/script-runner-python/python-archives.lock",
    "clients/script-runner-python/windows-sources.lock",
)


class StaticCheckTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        for name in INPUTS:
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, self.root / name)
        shutil.copytree(ROOT / "licenses", self.root / "licenses")

    def edit(self, name, old, new, count=-1):
        path = self.root / name
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text)
        path.write_text(text.replace(old, new, count), encoding="utf-8")

    def assert_problem(self, expected):
        problems = checker.check(self.root)[0]
        self.assertTrue(any(expected in problem for problem in problems), problems)

    def test_the_repository_passes(self):
        self.assertEqual(checker.check(self.root)[0], [])

    def test_a_new_archive_needs_an_entry(self):
        self.edit("scripts/release/package-unix-archives.sh", "BINARIES=(ck ", "BINARIES=(ck ck-new ")
        self.assert_problem("ck-new (linux) has no entry")

    def test_every_upload_follows_a_check(self):
        for command in (
            "third_party_notices.py check linux",
            "third_party_notices.py check windows",
            "third_party_notices.py check darwin",
        ):
            with self.subTest(command):
                original = (self.root / ".github/workflows/release.yml").read_text(encoding="utf-8")
                self.edit(".github/workflows/release.yml", command, "true")
                self.assert_problem("uploads archives without checking their notices")
                (self.root / ".github/workflows/release.yml").write_text(original, encoding="utf-8")

    def test_notices_are_generated_before_packaging(self):
        self.edit(".github/workflows/release.yml", "third_party_notices.py generate darwin", "true")
        self.assert_problem("job macos-binaries packages archives before generating")

    def test_a_changed_go_module_needs_a_license(self):
        self.edit("engine/nats/go.mod", "golang.org/x/time v0.16.0", "golang.org/x/time v0.17.0")
        self.assert_problem("golang.org/x/time v0.17.0 has no recorded license")

    def test_a_changed_python_archive_needs_a_review(self):
        self.edit("clients/script-runner-python/python-archives.lock", "20261110", "20261201")
        self.assert_problem("python-archives.lock changed")

    def test_a_changed_bun_version_needs_a_review(self):
        self.edit("clients/script-runner/scripts/build.ts", "1.4.4", "1.4.5")
        self.assert_problem("records another Bun version")

    def test_every_npm_package_in_the_bun_runner_is_recorded(self):
        self.assertEqual(list(checker.bundled_packages(self.root)), ["typescript"])
        self.edit("clients/script-runner/src/lock.ts", 'from "node:module"', 'from "is-builtin/x"')
        self.assert_problem("contains the npm package is-builtin (not in bun.lock)")

    def test_a_changed_npm_package_in_the_bun_runner_needs_a_review(self):
        self.edit("clients/script-runner/bun.lock", "typescript@5.9.3", "typescript@5.9.4")
        self.assert_problem("contains the npm package typescript 5.9.4")

    def test_every_text_exists(self):
        next((self.root / "licenses/texts/nats-engine").glob("*nuid*")).unlink()
        self.assert_problem("no text in texts/nats-engine/github.com-nats-io-nuid")


class EngineTests(unittest.TestCase):
    def setUp(self):
        self.recorded = engine.recorded_components("linux", "x64")
        self.modules = {e["name"]: e["version"] for e in self.recorded if " (" not in e["name"]}
        self.texts = {
            (e["name"], e["version"]): (engine.LICENSES / e["text_file"]).read_bytes().decode("utf-8")
            for e in self.recorded
        }

    def test_the_same_modules_and_texts_pass(self):
        self.assertEqual(engine.compare(self.recorded, self.modules, self.texts), [])

    def test_a_removed_record_is_refused(self):
        recorded = [e for e in self.recorded if e["name"] != "github.com/nats-io/nuid"]
        problems = engine.compare(recorded, self.modules, self.texts)
        self.assertIn("the engine contains github.com/nats-io/nuid v1.0.1, which is not recorded", problems)

    def test_a_record_that_is_not_compiled_is_refused(self):
        del self.modules["github.com/nats-io/nuid"]
        problems = engine.compare(self.recorded, self.modules, self.texts)
        self.assertEqual(
            problems, ["github.com/nats-io/nuid v1.0.1 is recorded, but the engine does not contain it"]
        )

    def test_a_changed_license_text_is_refused(self):
        self.texts["github.com/nats-io/nuid", "v1.0.1"] += " "
        problems = engine.compare(self.recorded, self.modules, self.texts)
        self.assertEqual(len(problems), 1)
        self.assertIn("differs from the license of github.com/nats-io/nuid", problems[0])


class DriverTests(unittest.TestCase):
    def test_each_archive_names_only_its_own_parts(self):
        zig = ["--linker", "zig"]
        rust = notices.step_arguments("generate", "ck", "linux", "arm64")
        self.assertEqual(rust[-2:], zig)
        # Which parts of glibc Zig adds depends on the version that the release builds for.
        target = "aarch64-unknown-linux-gnu.2.28"
        self.assertEqual(rust[rust.index("--target") + 1], target)
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        self.assertIn("cargo zigbuild --release --locked --target ${{ matrix.target }}.2.28", workflow)
        self.assertNotIn("--components", rust)
        go = notices.step_arguments("check", "ck-nats-engine", "windows", "x64")
        self.assertNotIn("--manifest-paths", go)
        self.assertEqual(go[-2:], ["--components", "components/ck-nats-engine-windows-x64.json"])
        self.assertNotIn("zig", notices.step_arguments("generate", "ck-menu", "linux", "x64"))
        self.assertNotIn("zig", notices.step_arguments("generate", "ck", "darwin", "arm64"))

    def run_check(self, step, archives):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            (directory / "step.py").write_text(step, encoding="utf-8")
            for name in archives:
                (directory / name).write_bytes(b"")
            errors = io.StringIO()
            with contextlib.redirect_stderr(errors), contextlib.redirect_stdout(io.StringIO()):
                status = notices.main(
                    ["check", "darwin", "arm64", temporary, "--step", str(directory / "step.py")]
                )
            return status, errors.getvalue()

    def test_missing_unknown_and_refused_archives_fail(self):
        names = [f"{name}-darwin-arm64.zip" for name in notices.archives_for("darwin")]
        status, errors = self.run_check("", [*names[1:], "ck-new-darwin-arm64.zip"])
        self.assertEqual(status, 1)
        self.assertIn("ck: missing archive", errors)
        self.assertIn("ck-new-darwin-arm64.zip: this archive has no entry", errors)
        status, errors = self.run_check("raise SystemExit(1)", names)
        self.assertEqual(status, 1)
        self.assertIn("ck-bus: the shared notices step failed", errors)

    def test_a_held_archive_is_refused(self):
        held = {"ck-bus": ["no license text for one part"]}
        self.addCleanup(setattr, notices, "release_holds", notices.release_holds)
        notices.release_holds = lambda archive: held.get(archive, [])
        names = [f"{name}-darwin-arm64.zip" for name in notices.archives_for("darwin")]
        status, errors = self.run_check("", names)
        self.assertEqual(status, 1)
        self.assertIn("ck-bus: held back in licenses/release-holds.json: no license text", errors)
        self.assertIn("1 archive(s) refused", errors)

    def test_a_check_takes_what_this_job_generated(self):
        # Stands in for the shared step: writes a file, or passes on what it was asked to compare.
        step = (
            "import pathlib, sys\n"
            "args = sys.argv[1:]\n"
            "value = lambda name: args[args.index(name) + 1]\n"
            "if args[0] == 'generate':\n"
            "    path = pathlib.Path(value('--output'))\n"
            "    path.parent.mkdir(parents=True)\n"
            "    path.write_bytes(value('--program-name').encode())\n"
            "else:\n"
            "    with open(pathlib.Path(__file__).with_name('asked'), 'a') as asked:\n"
            "        print(value('--notices'), value('--notices-sha256'), file=asked)\n"
        )
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary).resolve()
            (directory / "step.py").write_text(step, encoding="utf-8")
            made, dist, outputs = directory / "made", directory / "dist", directory / "outputs"
            dist.mkdir()
            (dist / "ck-darwin-arm64.zip").write_bytes(b"")
            step_and_only = ["--step", str(directory / "step.py"), "--only", "ck"]
            errors = io.StringIO()
            quiet = contextlib.redirect_stderr(errors), contextlib.redirect_stdout(io.StringIO())
            with quiet[0], quiet[1]:
                with mock.patch.dict(os.environ, {"GITHUB_OUTPUT": str(outputs)}):
                    generate = ["generate", "darwin", "arm64", str(made), *step_and_only]
                    self.assertEqual(notices.main(generate), 0)
                name, sums = outputs.read_text(encoding="utf-8").strip().split("=", 1)
                self.assertEqual(name, "sums")
                check = ["check", "darwin", "arm64", str(dist), *step_and_only, "--finished", str(made)]
                with mock.patch.dict(os.environ, {"NOTICES_SUMS": sums}):
                    self.assertEqual(notices.main(check), 0)
                # Without the checksum from this job, a folder from another build could pass.
                with mock.patch.dict(os.environ, {"NOTICES_SUMS": "{}"}):
                    self.assertEqual(notices.main(check), 1)
                with mock.patch.dict(os.environ, {"NOTICES_SUMS": ""}), self.assertRaises(SystemExit):
                    notices.main(check)
            self.assertIn("ck: NOTICES_SUMS doesn't name it", errors.getvalue())
            asked = (directory / "asked").read_text(encoding="utf-8").splitlines()
            self.assertEqual(asked, [f"{made / 'ck' / notices.NOTICE_NAME} {json.loads(sums)['ck']}"])

    def test_every_release_job_checks_what_it_generated(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        for system in notices.SYSTEMS:
            line = lambda mode: next(
                line.split() for line in workflow.splitlines()
                if f"third_party_notices.py {mode} {system} " in line
            )
            made = " ".join(line("generate")).split("}} ", 1)[1]
            self.assertTrue(" ".join(line("check")).endswith(f" --finished {made}"), system)
        self.assertEqual(workflow.count("NOTICES_SUMS: ${{ steps.notices.outputs.sums }}"), 3)


if __name__ == "__main__":
    unittest.main()
