#!/usr/bin/env bash
# Print the oldest macOS for an app around the given program: the one that the
# program itself needs or the oldest one that CortexKit supports, whichever is
# newer. Compilers write 11.0 into our programs, but nobody tests them there.
# The rule for ck itself is in crates/subc-core/src/setup/macos_version.rs.
set -euo pipefail

[[ $# == 1 ]] || { echo "Usage: $0 <program>" >&2; exit 2; }
build_version=$(vtool -show-build "$1")
python3 - "$build_version" "$(basename "$1")" <<'PY'
import re
import sys

OLDEST_SUPPORTED = "15.0"
VERSION = r"(\d+(?:\.\d+){1,2})"
needed = re.findall(rf"^\s*minos {VERSION}\s*$", sys.argv[1], re.M)
# Programs for Intel Macs that are built for an older macOS than 10.14 carry the older command.
needed += re.findall(
    rf"^\s*cmd LC_VERSION_MIN_MACOSX\s*\n\s*cmdsize \d+\s*\n\s*version {VERSION}\s*$",
    sys.argv[1],
    re.M,
)
if not needed:
    sys.exit(f"vtool found no LC_BUILD_VERSION minos for {sys.argv[2]}")
print(max([OLDEST_SUPPORTED, *needed], key=lambda value: tuple(map(int, value.split(".")))))
PY
