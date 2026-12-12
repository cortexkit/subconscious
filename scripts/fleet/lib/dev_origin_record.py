"""Usage: dev_origin_record.py MODULE COMMIT DIGEST (empty COMMIT removes)."""

import json
import os
import pathlib
import sys
import tempfile
import unicodedata


def record_path(module):
    if (module in ("", ".", "..") or "/" in module or "\\" in module
            or any(unicodedata.category(c) == "Cc" for c in module)
            or (os.name == "nt" and ":" in module)):
        raise ValueError("module id is not a single record filename")

    # Match subc-daemon's default_data_home, including empty environment values.
    home = os.environ.get("XDG_DATA_HOME")
    if not home and os.name == "nt":
        home = os.environ.get("LOCALAPPDATA")
        if not home and os.environ.get("USERPROFILE"):
            home = pathlib.Path(os.environ["USERPROFILE"]) / "AppData" / "Local"
    if not home:
        home = pathlib.Path(os.environ.get("HOME") or ".") / ".local" / "share"
    return pathlib.Path(home) / "cortexkit" / "run" / "dev-origin" / (module + ".json")


def update_record(record, module, commit, digest):
    if not commit:
        record.unlink(missing_ok=True)
        return

    record.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    # Rename within the same directory so concurrent readers never see a partial write.
    fd, name = tempfile.mkstemp(dir=record.parent, prefix=".placement-")
    temp = pathlib.Path(name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as pending:
            temp.chmod(0o600)
            json.dump({"schema": 1, "module_id": module, "program_sha256": digest,
                       "published_commit": commit}, pending, separators=(",", ":"))
        temp.replace(record)
    finally:
        temp.unlink(missing_ok=True)


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    module, commit, digest = sys.argv[1:]
    try:
        record = record_path(module)
    except ValueError as error:
        sys.exit(str(error))
    update_record(record, module, commit, digest)
