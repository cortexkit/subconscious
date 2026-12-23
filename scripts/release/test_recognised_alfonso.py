#!/usr/bin/env python3
"""The release guard for the recognised Alfonso, run against stand-ins for ck-subc."""
import contextlib
import io
import json
import pathlib
import tempfile
import unittest

import check_recognised_alfonso as guard

GOOD = {"oldest_version": "0.2.0", "macos": True, "windows": True, "linux": True}


class GuardTests(unittest.TestCase):
    def run_guard(self, alfonso, *flags):
        info = {"core_version": "1.0.0"}
        if alfonso is not None:
            info["recognised_alfonso"] = alfonso
        with tempfile.TemporaryDirectory() as folder:
            program = pathlib.Path(folder) / "ck-subc"
            program.write_text(f"#!/bin/sh\n[ \"$1\" = --build-info ] || exit 9\ncat <<'END'\n{json.dumps(info)}\nEND\n")
            program.chmod(0o755)
            said = io.StringIO()
            with contextlib.redirect_stdout(said):
                code = guard.main([str(program), *flags])
        return code, said.getvalue()

    def test_a_build_that_recognises_released_apps_passes(self):
        self.assertEqual(self.run_guard(GOOD)[0], 0)

    def test_each_closed_value_stops_a_release_with_one_sentence_that_names_it(self):
        cases = [({"oldest_version": None}, "RELEASE_FLOOR"), ({"macos": False}, "off on macOS."),
                 ({"windows": False}, "off on Windows."), ({"linux": False}, "off on Linux."),
                 ({"windows": False, "linux": False}, "off on Windows and Linux.")]
        for change, named in cases:
            with self.subTest(change):
                code, said = self.run_guard({**GOOD, **change})
                self.assertEqual(code, 1)
                self.assertTrue(said.startswith("::error::"), said)
                self.assertIn(named, said)
                self.assertEqual(said.count("\n"), 1, said)
                code, said = self.run_guard({**GOOD, **change}, "--rehearsal")
                self.assertEqual(code, 0)
                self.assertTrue(said.startswith("::warning::"), said)

    def test_a_program_without_the_fact_is_refused(self):
        self.assertEqual(self.run_guard(None)[0], 1)


if __name__ == "__main__":
    unittest.main()
