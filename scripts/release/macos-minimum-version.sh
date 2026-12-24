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
needed = re.findall(r"^\s*minos (\d+(?:\.\d+){1,2})\s*$", sys.argv[1], re.M)
if not needed:
    sys.exit(f"vtool found no LC_BUILD_VERSION minos for {sys.argv[2]}")
print(max([OLDEST_SUPPORTED, *needed], key=lambda value: tuple(map(int, value.split(".")))))
PY
