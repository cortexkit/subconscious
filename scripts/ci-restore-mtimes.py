"""Keep cached Cargo inputs fresh without accepting stale objects after a branch change."""

import os
import re
import subprocess
import sys
from pathlib import Path


def git(*args: str) -> bytes:
    return subprocess.check_output(["git", *args])


def restore(cached_commit: str) -> None:
    if not re.fullmatch(r"[0-9a-f]{40}", cached_commit):
        raise ValueError(f"not a cache commit SHA: {cached_commit!r}")
    if subprocess.run(
        ["git", "cat-file", "-e", f"{cached_commit}^{{commit}}"], check=False
    ).returncode:
        # A cache may come from history no longer reachable after a force-push.
        print("Cache commit unavailable; keeping checkout mtimes for recompilation")
        return

    changed = set(
        git("diff", "--name-only", "--no-renames", "-z", cached_commit, "HEAD").split(b"\0")
    )
    # Any path equal to the cached tree was already present at that commit's
    # time, before Cargo built it. A single timestamp avoids walking history
    # for the last change to each unchanged path.
    timestamp = int(git("show", "-s", "--format=%ct", cached_commit))
    paths = git("ls-files", "-z").split(b"\0")
    restored = 0
    for raw in filter(None, paths):
        path = Path(os.fsdecode(raw))
        if path.is_symlink() or not path.is_file():
            continue
        if raw in changed:
            # A commit can change a path without being newer than the cached
            # build. Give changed content a time after cache restore.
            os.utime(path, None)
        else:
            os.utime(path, (timestamp, timestamp))
            restored += 1
    print(f"Restored git mtimes for {restored} unchanged tracked files")


if __name__ == "__main__":
    restore(sys.argv[1])
