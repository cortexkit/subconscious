#!/usr/bin/env python3
"""Place a module's macOS app the way `ck` does.

On macOS a module's program can lie in an app, because macOS names a program in
its permission windows by its app's folder. The app is at
`<data home>/apps/<module id>/<Name>.app`, and `<data home>/bin/<program>` is a
relative link to the program in it. A link to anywhere else is refused.

  check <app> <program> <module id>  Is this one app of ours, with that program?
  installed <bin path> <module id>   Print the app that the link leads to, or
                                     nothing if a plain program lies there.
  place <app> <bin path> <module id> Put a copy of the app in place, then the link.
  remove <app>                       Remove an app that no link leads to any more.
"""
import ctypes
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import stat
import subprocess
import sys

NAME = re.compile(r"[A-Za-z]+(?: [A-Za-z]+)*\.app")


# The closed list of programs that can come in an app, each with its module.
# Setup and the release list's worker use the same one. Tests name their own.
PROGRAMS = os.environ.get("CK_MODULE_APPS") or str(
    Path(__file__).resolve().parents[3] / "infra/cortexkit-io-worker/src/module-apps.json")


class Refused(Exception):
    pass


def check_program(program, module):
    with open(PROGRAMS, encoding="utf-8") as listed:
        if json.load(listed).get(program) != module:
            raise Refused(f"{program} of module '{module}' has to stay a plain program")


def real_folder(path):
    try:
        return stat.S_ISDIR(os.lstat(path).st_mode)
    except FileNotFoundError:
        return False


def tree(app):
    """Every entry of the app with its kind, executable bit and content."""
    found = {}
    for folder, folders, files in os.walk(app):
        for name in folders + files:
            path = Path(folder, name)
            mode = os.lstat(path).st_mode
            if stat.S_ISLNK(mode):
                value = ("link", os.readlink(path))
            elif stat.S_ISDIR(mode):
                value = ("folder",)
            elif stat.S_ISREG(mode):
                value = ("file", bool(mode & 0o100), hashlib.sha256(path.read_bytes()).hexdigest())
            else:
                raise Refused(f"{path} is neither a file, a folder nor a link")
            found[str(path.relative_to(app))] = value
    return found


def check(app, program):
    if not NAME.fullmatch(app.name):
        raise Refused(f"the app's name may only have letters and single spaces: {app.name}")
    for folder in (app, app / "Contents", app / "Contents/MacOS"):
        if not real_folder(folder):
            raise Refused(f"{folder} is not a folder")
    image = app / "Contents/MacOS" / program
    try:
        mode = os.lstat(image).st_mode
    except FileNotFoundError:
        raise Refused(f"{app.name} has no program Contents/MacOS/{program}")
    if not stat.S_ISREG(mode) or not mode & 0o100:
        raise Refused(f"{image} is not an executable file")
    others = sorted(set(os.listdir(app / "Contents/MacOS")) - {program})
    if others:
        raise Refused(f"{app.name} holds {others[0]} beside the program {program}")
    root = os.path.realpath(app)
    for name, value in tree(app).items():
        if value[0] == "link":
            target = os.path.realpath(app / name)
            if os.path.isabs(value[1]) or os.path.commonpath([root, target]) != root:
                raise Refused(f"the link {name} leads out of {app.name}")


def link_text(name, module, program):
    return f"../apps/{module}/{name}/Contents/MacOS/{program}"


def installed(launch, module):
    """The app that the program's link leads to, or None for a plain program."""
    try:
        text = os.readlink(launch)
    except FileNotFoundError:
        return None
    except OSError:
        return None  # A plain file.
    parts = text.split("/")
    name = parts[3] if len(parts) == 7 else ""
    if not NAME.fullmatch(name) or text != link_text(name, module, launch.name):
        raise Refused(f"{launch} is a link to {text}, which is not an app of module '{module}'")
    app = launch.parent.parent / "apps" / module / name
    try:
        if not real_folder(app.parent.parent) or not real_folder(app.parent):
            raise Refused(f"{app.parent} is missing or a link")
        check(app, launch.name)
    except Refused as error:
        raise Refused(f"the link {launch} doesn't lead to a whole app: {error}")
    return app


def sync(folder):
    descriptor = os.open(folder, os.O_RDONLY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def exchange(first, second):
    """Swap two folders in one step, so the link never leads nowhere."""
    libc = ctypes.CDLL(None, use_errno=True)
    if sys.platform == "darwin":
        result = libc.renamex_np(os.fsencode(first), os.fsencode(second), 2)
    else:
        here = -100  # AT_FDCWD
        result = libc.renameat2(here, os.fsencode(first), here, os.fsencode(second), 2)
    if result != 0:
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code), str(second))


def remove(app):
    if app.exists():
        # Out of its place in one step: half an app must never look like one.
        gone = app.with_name(f".{app.name}.old.{secrets.token_hex(8)}")
        os.rename(app, gone)
        shutil.rmtree(gone)
    for folder in (app.parent, app.parent.parent):
        try:
            os.rmdir(folder)
        except OSError:
            break


def place(source, launch, module):
    if not re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", module):
        raise Refused(f"'{module}' is not a module id")
    check_program(launch.name, module)
    check(source, launch.name)
    before = installed(launch, module)
    apps = launch.parent.parent / "apps"
    home = apps / module
    for folder in (apps, home):
        if not real_folder(folder):
            os.mkdir(folder, 0o700)
    target = home / source.name
    if target != before and os.path.lexists(target):
        raise Refused(f"{target} is there already, and {launch} doesn't lead to it; move it aside first")
    new = home / f".{source.name}.new.{secrets.token_hex(8)}"
    try:
        # cp keeps the links and the extended attributes that a signature needs.
        subprocess.run(["cp", "-pR", str(source), str(new)], check=True)
        if tree(new) != tree(source):
            raise Refused("the copied app differs from the staged one")
        sync(home)
        if target == before:
            exchange(new, target)
        else:
            os.rename(new, target)
        sync(home)
    finally:
        if os.path.lexists(new):
            shutil.rmtree(new)
    if target == before:
        return
    link = launch.with_name(f".{launch.name}.{secrets.token_hex(8)}.tmp")
    try:
        os.symlink(link_text(source.name, module, launch.name), link)
        os.replace(link, launch)
        sync(launch.parent)
    except BaseException:
        # Nothing leads to the new app, and the old program is still in place.
        if os.path.lexists(link):
            os.unlink(link)
        if installed(launch, module) == before:
            remove(target)
        raise
    if before is not None:
        remove(before)


def main(arguments):
    command, *rest = arguments
    if command == "check" and len(rest) == 3:
        check_program(rest[1], rest[2])
        check(Path(rest[0]), rest[1])
    elif command == "installed" and len(rest) == 2:
        found = installed(Path(rest[0]), rest[1])
        if found is not None:
            print(found)
    elif command == "place" and len(rest) == 3:
        place(Path(rest[0]), Path(rest[1]), rest[2])
    elif command == "remove" and len(rest) == 1:
        remove(Path(rest[0]))
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    try:
        main(sys.argv[1:] or [""])
    except (Refused, OSError, subprocess.CalledProcessError) as problem:
        print(problem, file=sys.stderr)
        sys.exit(2)
