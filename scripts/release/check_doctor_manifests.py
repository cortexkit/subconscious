#!/usr/bin/env python3
"""Check that the built programs answer `ck doctor` with their own checked-in description.

Usage: check_doctor_manifests.py <folder with the built programs>

Every program here embeds its crate's doctor-manifest.json. The doctor library refuses a
description that isn't byte for byte in its canonical form, and the program then ends without
an answer. That happened to a Windows release build whose checkout had changed the line ends,
while every test passed, because the tests kept them. So this runs the programs that ship.
"""
import pathlib
import subprocess
import sys

PROGRAMS = {
    "ck-bus": "crates/ck-bus/doctor-manifest.json",
    "ck-nats-server": "crates/ck-nats-server/doctor-manifest.json",
    "ck-subc-mcp": "crates/subc-mcp/doctor-manifest.json",
}


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    folder = pathlib.Path(sys.argv[1]).resolve()
    root = pathlib.Path(__file__).resolve().parents[2]
    suffix = ".exe" if sys.platform == "win32" else ""
    failed = False
    for name, manifest in PROGRAMS.items():
        program = folder / f"{name}{suffix}"
        expected = (root / manifest).read_bytes()
        try:
            answer = subprocess.run([str(program), "doctor", "manifest"], capture_output=True, timeout=30)
        except (OSError, subprocess.TimeoutExpired) as error:
            print(f"{name}: {error}", file=sys.stderr)
            failed = True
            continue
        if answer.returncode != 0 or answer.stdout != expected:
            print(
                f"{name}: `doctor manifest` ended with {answer.returncode} and {len(answer.stdout)} bytes, "
                f"expected the {len(expected)} bytes of {manifest}. {answer.stderr.decode(errors='replace').strip()}",
                file=sys.stderr,
            )
            failed = True
        else:
            print(f"{name}: answers with {manifest}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
