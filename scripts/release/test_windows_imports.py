import contextlib
import io
import subprocess
import unittest
from unittest.mock import patch

import check_windows_imports as checker


def dumpbin_output(direct, delayed=(), *, image_type="EXECUTABLE IMAGE"):
    lines = [f"File Type: {image_type}", ""]
    for header, modules in (
        ("Image has the following dependencies:", direct),
        ("Image has the following delay load dependencies:", delayed),
    ):
        if modules:
            lines.extend([f"  {header}", "", *(f"    {module}" for module in modules), ""])
    return "\r\n".join(lines + ["  Summary", "", "        1000 .text", ""])


def result(output):
    return subprocess.CompletedProcess(["dumpbin.exe"], 0, stdout=output, stderr="")


class RuntimeImportTests(unittest.TestCase):
    def run_checker(self, *paths, outputs):
        stdout, stderr = io.StringIO(), io.StringIO()
        with patch.object(checker.subprocess, "run", side_effect=outputs) as run:
            with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                exit_code = checker.main(paths)
        return exit_code, stdout.getvalue(), stderr.getvalue(), run

    def test_inbox_imports_are_accepted(self):
        output = dumpbin_output(
            ["KERNEL32.dll", "ucrtbase.dll", "api-ms-win-crt-runtime-l1-1-0.dll"],
            ["USER32.dll", "msvcrt.dll", "MSVCP_WIN.dll"],
        )
        path = "source files/ck-nats-engine.exe"
        code, stdout, stderr, run = self.run_checker(path, outputs=[result(output)])
        self.assertEqual(code, 0, stderr)
        self.assertIn("USER32.dll", stdout)
        self.assertEqual(run.call_args.args[0], ["dumpbin.exe", "/NOLOGO", "/DEPENDENTS", path])
        self.assertTrue(run.call_args.kwargs["check"])

    def test_embedded_addon_is_a_dll_image(self):
        output = dumpbin_output(["KERNEL32.dll"], ["node.exe"], image_type="DLL")
        path = "subc-registration-win32-arm64.node"
        code, stdout, stderr, _ = self.run_checker(path, outputs=[result(output)])
        self.assertEqual(code, 0, stderr)
        self.assertIn(f"{path}: PE imports: KERNEL32.dll, node.exe", stdout)

    def test_vcruntime_is_rejected_after_a_clean_executable(self):
        code, stdout, stderr, run = self.run_checker(
            "ck.exe", "ck-script-runner-bun.exe",
            outputs=[
                result(dumpbin_output(["KERNEL32.dll"])),
                result(dumpbin_output(["KERNEL32.dll", "VcRuNtImE140_1.DlL"])),
            ],
        )
        self.assertEqual(run.call_count, 2)
        self.assertEqual(code, 1)
        self.assertIn("ck.exe: PE imports: KERNEL32.dll", stdout)
        self.assertIn("ck-script-runner-bun.exe: non-inbox VC runtime imports: VcRuNtImE140_1.DlL", stderr)

    def test_delayed_runtime_imports_are_rejected(self):
        for module in ("MSVCP140_ATOMIC_WAIT.dll", "CONCRT140.dll", "UCRTBASED.DLL",
                       "MSVCR120D.dll", "VCCORLIB140.dll", "VCOMP140.dll"):
            with self.subTest(module=module):
                output = dumpbin_output(["KERNEL32.dll"], ["USER32.dll", module])
                code, _, stderr, _ = self.run_checker("ck.exe", outputs=[result(output)])
                self.assertEqual(code, 1)
                self.assertIn(f"ck.exe: non-inbox VC runtime imports: {module}", stderr)

    def test_invalid_or_incomplete_tool_output_is_rejected(self):
        for output in (
            "",
            dumpbin_output([]),
            dumpbin_output(["KERNEL32.dll"]).split("Summary")[0],
            dumpbin_output(["KERNEL32.dll"], ["USER32.dll"]).replace("    USER32.dll\r\n", ""),
            dumpbin_output(["KERNEL32.dll", "unrecognized dependency line"]),
        ):
            with self.subTest(output=output):
                code, _, stderr, _ = self.run_checker("ck.exe", outputs=[result(output)])
                self.assertEqual(code, 1)
                self.assertIn("ck.exe: could not inspect PE imports:", stderr)

    def test_failed_or_missing_dumpbin_is_rejected(self):
        failed = subprocess.CalledProcessError(1, ["dumpbin.exe"], stderr="invalid image")
        for error in (failed, FileNotFoundError("dumpbin.exe not found")):
            with self.subTest(error=error):
                code, _, stderr, _ = self.run_checker("ck.exe", outputs=[error])
                self.assertEqual(code, 1)
                self.assertIn("ck.exe:", stderr)

    def test_empty_inventory_is_rejected(self):
        code, _, stderr, run = self.run_checker(outputs=[])
        self.assertEqual(code, 2)
        self.assertIn("usage:", stderr)
        run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
