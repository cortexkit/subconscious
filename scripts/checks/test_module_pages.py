#!/usr/bin/env python3
"""Tests for the module page check and for the script that packs the pages."""

import hashlib
import importlib.util
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

# Loading the checker must not leave a __pycache__ folder in the checkout.
sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("module_pages", ROOT / "scripts/checks/check-module-pages.py")
checker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checker)
PACKER = "scripts/release/package-module-pages.sh"


class ModulePageTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        for name in ("site/components.json", checker.WORKFLOW, checker.CANDIDATE, checker.INVENTORY, PACKER):
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / name, self.root / name)
        shutil.copytree(ROOT / "docs/module", self.root / "docs/module")

    def edit(self, name, old, new):
        path = self.root / name
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text)
        path.write_text(text.replace(old, new, 1), encoding="utf-8")

    def assert_problem(self, text):
        problems, _ = checker.check(self.root)
        self.assertEqual(len(problems), 1, problems)
        self.assertIn(text, problems[0])

    def test_the_repository_passes(self):
        self.assertEqual(checker.check(self.root)[0], [])

    def test_missing_page(self):
        (self.root / "docs/module/ckbus.md").unlink()
        self.assert_problem("docs/module/ckbus.md is missing")

    def test_page_without_a_module(self):
        (self.root / "docs/module/other.md").write_text("# Other\n", encoding="utf-8")
        self.assert_problem("other is not in site/components.json")

    def test_wrong_first_heading(self):
        self.edit("docs/module/subc-mcp.md", "# MCP Gateway", "# subc-mcp")
        self.assert_problem("must start with '# MCP Gateway'")

    def test_page_missing_from_the_expected_release_files(self):
        self.edit(checker.CANDIDATE, 'MODULE_PAGES = ("ckbus", ', "MODULE_PAGES = (")
        self.assert_problem("core_candidate.py: its list of expected files lacks the page of ckbus")

    def test_page_missing_from_the_operator_inventory(self):
        self.edit(checker.INVENTORY, 'MODULE_PAGES=("ckbus" ', "MODULE_PAGES=(")
        self.assert_problem("inventory.sh: its list of expected files lacks the page of ckbus")

    def test_pages_are_not_packed(self):
        self.edit(checker.WORKFLOW, checker.PACK, "true")
        self.assert_problem("expected one job that runs")

    def test_pages_are_packed_too_late(self):
        path = self.root / checker.WORKFLOW
        text = path.read_text(encoding="utf-8")
        before, after = text.split(checker.PACK, 1)
        after = after.replace("\n      - name: Upload rehearsal archives", f"\n      - run: bash {checker.PACK}\n      - name: Upload rehearsal archives", 1)
        path.write_text(before + "true" + after, encoding="utf-8")
        self.assert_problem("the candidate doesn't upload the module pages")

    def test_packed_pages_have_the_names_and_digests_that_the_site_reads(self):
        dist = self.root / "dist"
        # The script finds the pages from its own place, so this packs the copied ones.
        subprocess.run(["bash", str(self.root / PACKER), str(dist)], check=True)
        expected = set()
        for page in (self.root / "docs/module").glob("*.md"):
            name = f"module-{page.name}"
            expected |= {name, f"{name}.sha256"}
            self.assertEqual((dist / name).read_bytes(), page.read_bytes())
            digest = hashlib.sha256(page.read_bytes()).hexdigest()
            self.assertEqual((dist / f"{name}.sha256").read_text().split(), [digest, name])
        self.assertEqual({path.name for path in dist.iterdir()}, expected)


if __name__ == "__main__":
    unittest.main()
