"""Usage: dev_origin_record.py MODULE COMMIT DIGEST (empty COMMIT removes)."""

import hashlib
import json
import os
import pathlib
import re
import stat
import subprocess
import sys
import tempfile
import unicodedata


COMPANION_MODULE = "cerebellum"
COMPANIONS = ("ck-cerebellum-pim", "ck-cerebellum-fda")
SHA256 = re.compile(r"[0-9a-f]{64}")
# On macOS a staged checksum file can name a program inside its app.
IN_APP = re.compile(rb"[A-Za-z]+(?: [A-Za-z]+)*\.app/Contents/MacOS/")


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


def companion_path(record):
    return record.with_suffix(".companions.json")


def invalidate_companions(record, module):
    if module == COMPANION_MODULE:
        companion_path(record).unlink(missing_ok=True)


def main_record(module, commit, digest):
    return {"schema": 1, "module_id": module, "program_sha256": digest,
            "published_commit": commit}


def write_record(record, document):
    record.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    # Rename within the same directory so concurrent readers never see a partial write.
    fd, name = tempfile.mkstemp(dir=record.parent, prefix=".placement-")
    temp = pathlib.Path(name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as pending:
            temp.chmod(0o600)
            json.dump(document, pending, separators=(",", ":"))
        temp.replace(record)
    finally:
        temp.unlink(missing_ok=True)


def update_record(record, module, commit, digest):
    invalidate_companions(record, module)
    if not commit:
        record.unlink(missing_ok=True)
        return
    write_record(record, main_record(module, commit, digest))


def verified_companion_digests(directory, sidecar, staged):
    # Check and extract from the same bytes. In particular, a sidecar replaced
    # during placement cannot add helpers to the card that passed verification.
    card = (directory / sidecar).read_bytes()
    subprocess.run(["shasum", "-c"], cwd=directory, input=card, check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    main = os.fsencode(staged)
    expected = (IN_APP.sub(b"", main, count=1), *(name.encode("ascii") for name in COMPANIONS))
    if len(set(expected)) != len(expected):
        return ()
    rows = {}
    for line in (card[:-1] if card.endswith(b"\n") else card).split(b"\n"):
        row = re.fullmatch(rb"([0-9a-f]{64}) [ *]((?:" + IN_APP.pattern
                           + rb")?)([A-Za-z0-9_.-]+)", line)
        if row is None:
            return ()
        digest, _, name = row.groups()
        if name in rows or name in (b".", b"..", b"-"):
            return ()
        rows[name] = digest.decode("ascii")
    if all(name in rows for name in expected):
        return tuple(rows[name] for name in expected)
    return ()


def matches_digest(path, expected):
    def identity(info):
        return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)

    before = path.lstat()
    if not stat.S_ISREG(before.st_mode):
        return False
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    with os.fdopen(os.open(path, flags), "rb") as image:
        if identity(os.fstat(image.fileno())) != identity(before):
            return False
        digest = hashlib.sha256()
        for chunk in iter(lambda: image.read(1024 * 1024), b""):
            digest.update(chunk)
        return (digest.hexdigest() == expected
                and identity(os.fstat(image.fileno())) == identity(path.lstat()) == identity(before))


def installed_program(launch):
    """The program at a path in bin/, also when it lies in its module's app."""
    import module_app
    app = module_app.installed(launch, COMPANION_MODULE)
    return launch if app is None else app / "Contents/MacOS" / launch.name


def publish_companions(bin_dir, destination, commit, digest, card):
    installed_main = bin_dir / ("ck-" + COMPANION_MODULE)
    hashes = card.split()
    if (destination.absolute() != installed_main.absolute()
            or len(hashes) != 1 + len(COMPANIONS) or hashes[0] != digest
            or not all(SHA256.fullmatch(value) for value in hashes)
            or not re.fullmatch(r"[0-9a-f]{40}", commit)):
        return
    import module_app
    record = record_path(COMPANION_MODULE)
    companions = dict(zip(COMPANIONS, hashes[1:]))
    try:
        if not matches_digest(installed_program(installed_main), digest):
            return
        if not all(matches_digest(installed_program(bin_dir / name), sha256) for name, sha256 in companions.items()):
            return
        expected = json.dumps(main_record(COMPANION_MODULE, commit, digest), separators=(",", ":"))
        if record.read_text(encoding="utf-8") != expected:
            return
    except (OSError, UnicodeError, module_app.Refused):
        return
    write_record(companion_path(record), {"schema": 1, "program_sha256": digest,
                                          "published_commit": commit, "companions": companions})


def main(args):
    action = args[:1]
    if action == ["--verify-companions"] and len(args) == 4:
        directory, sidecar, staged = args[1:]
        try:
            print(" ".join(verified_companion_digests(pathlib.Path(directory), sidecar, staged)))
        except (OSError, subprocess.CalledProcessError):
            sys.exit(1)
        return
    if action == ["--invalidate-companions"] and len(args) == 1:
        try:
            invalidate_companions(record_path(COMPANION_MODULE), COMPANION_MODULE)
        except OSError:
            sys.exit("could not invalidate the development companion record")
        return
    if action == ["--publish-companions"] and len(args) == 6:
        bin_dir, destination, commit, digest, card = args[1:]
        try:
            publish_companions(pathlib.Path(bin_dir), pathlib.Path(destination), commit, digest, card)
        except OSError:
            sys.exit("could not publish the development companion record")
        return
    if len(args) != 3:
        sys.exit(__doc__)
    module, commit, digest = args
    try:
        record = record_path(module)
    except ValueError as error:
        sys.exit(str(error))
    update_record(record, module, commit, digest)


if __name__ == "__main__":
    main(sys.argv[1:])
