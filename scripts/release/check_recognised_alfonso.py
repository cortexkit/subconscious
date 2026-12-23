#!/usr/bin/env python3
"""Refuse to publish a CortexKit that recognises no released Alfonso.

Usage: check_recognised_alfonso.py <built ck-subc> [--rehearsal]

A service with the reserved version floor, or with one system switched off, shows the
person's released Alfonso no cards and no chats. Development builds of the app hide that
on a developer's computer, so this asks the built program itself: `ck-subc --build-info`.
With --rehearsal it says the same as a warning and lets the build go on.
"""
from __future__ import annotations

import json
import subprocess
import sys

SYSTEMS = {"macos": "macOS", "windows": "Windows", "linux": "Linux"}


def problem(info: dict) -> str | None:
    """One sentence that says what is wrong, or None."""
    alfonso = info.get("recognised_alfonso")
    if not isinstance(alfonso, dict):
        return "This ck-subc doesn't say which released Alfonso it recognises (recognised_alfonso in --build-info)."
    wrong = []
    if not alfonso.get("oldest_version"):
        wrong.append("the oldest accepted Alfonso version is still the reserved one (RELEASE_FLOOR)")
    off = [name for key, name in SYSTEMS.items() if alfonso.get(key) is not True]
    if off:
        wrong.append(f"recognising a released Alfonso is switched off on {' and '.join(off)}")
    return f"This CortexKit can't be published: {', and '.join(wrong)}." if wrong else None


def main(args: list[str]) -> int:
    rehearsal = "--rehearsal" in args
    programs = [arg for arg in args if arg != "--rehearsal"]
    if len(programs) != 1:
        print(__doc__, file=sys.stderr)
        return 2
    answer = subprocess.run([programs[0], "--build-info"], capture_output=True, timeout=60)
    if answer.returncode != 0:
        print(f"::error::{programs[0]} --build-info ended with {answer.returncode}.")
        return 1
    info = json.loads(answer.stdout)
    found = problem(info)
    if found is None:
        print(f"{programs[0]}: recognises Alfonso {info['recognised_alfonso']['oldest_version']} and newer on every system")
        return 0
    print(f"::{'warning' if rehearsal else 'error'}::{found}")
    return 0 if rehearsal else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
