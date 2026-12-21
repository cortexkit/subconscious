"""Reject non-inbox Visual C++ runtimes in Windows release PE imports."""

import re
import subprocess
import sys


IMAGE_HEADERS = {"File Type: EXECUTABLE IMAGE", "File Type: DLL"}
DEPENDENCY_HEADERS = {
    "Image has the following dependencies:",
    "Image has the following delay load dependencies:",
}
IMPORT_NAME = re.compile(r"[\w.-]+\.(?:dll|exe)", re.IGNORECASE | re.ASCII)
VC_RUNTIME = re.compile(r"(?:vcruntime|msvcp|msvcr|concrt|vccorlib|vcomp).*\.dll")
INBOX_VC_NAMES = {"msvcrt.dll", "msvcp_win.dll"}


def imported_modules(output):
    """Read both dependency lists from MSVC dumpbin /DEPENDENTS."""
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    image_header = next((index for index, line in enumerate(lines) if line in IMAGE_HEADERS), None)
    if image_header is None:
        raise ValueError("dumpbin did not identify a PE image")

    modules = []
    section_start = None
    for line in lines[image_header + 1 :]:
        if line == "Summary" or line in DEPENDENCY_HEADERS:
            if section_start == len(modules):
                raise ValueError("dumpbin listed an empty dependency section")
        if line == "Summary":
            if modules:
                return modules
            break
        if line in DEPENDENCY_HEADERS:
            section_start = len(modules)
        elif section_start is not None and IMPORT_NAME.fullmatch(line):
            modules.append(line)
        else:
            raise ValueError(f"unexpected dumpbin dependency line: {line!r}")
    raise ValueError("dumpbin did not list a complete set of PE imports")


def is_non_inbox_runtime(module):
    name = module.lower()
    # The release build of the Universal C Runtime (UCRT) and its API sets ships
    # with Windows; the debug build does not.
    return name == "ucrtbased.dll" or (
        name not in INBOX_VC_NAMES and VC_RUNTIME.fullmatch(name) is not None
    )


def main(paths):
    if not paths:
        print("usage: check_windows_imports.py PATH [PATH ...]", file=sys.stderr)
        return 2

    failed = False
    for path in paths:
        try:
            result = subprocess.run(
                ["dumpbin.exe", "/NOLOGO", "/DEPENDENTS", path],
                capture_output=True,
                text=True,
                errors="replace",
                check=True,
            )
            modules = imported_modules(result.stdout)
        except subprocess.CalledProcessError as error:
            detail = (error.stderr or error.stdout).strip()
            print(f"{path}: dumpbin failed (exit {error.returncode}): {detail}", file=sys.stderr)
            failed = True
            continue
        except (OSError, ValueError) as error:
            print(f"{path}: could not inspect PE imports: {error}", file=sys.stderr)
            failed = True
            continue

        forbidden = [module for module in modules if is_non_inbox_runtime(module)]
        if forbidden:
            failed = True
            print(f"{path}: non-inbox VC runtime imports: {', '.join(forbidden)}", file=sys.stderr)
        else:
            print(f"{path}: PE imports: {', '.join(modules)}")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
