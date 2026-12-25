#!/usr/bin/env python3
"""What the build cache of CI holds: the crates from outside this workspace.

    ci-dependencies.py key
        Print a digest that changes when those crates, their versions or their features
        can change. A release of our own crates changes Cargo.lock and most manifests,
        but only by version numbers that no crate from outside sees.

    ci-dependencies.py stub <empty folder>
        Write this workspace there with every source file empty. The same cargo commands
        then build the same crates from outside, with the same features, and almost
        nothing else. Only the crates of ours that a crate from outside uses keep their
        sources, because it wouldn't compile without them.

Needs Python 3.11 or newer.
"""
import hashlib
import json
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def without_own_versions(value):
    if isinstance(value, dict):
        own = "path" in value
        return {k: without_own_versions(v) for k, v in value.items() if not (own and k == "version")}
    if isinstance(value, list):
        return [without_own_versions(item) for item in value]
    return value


def key():
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    parts = [[p["name"], p["version"], p["source"]] for p in lock["package"] if "source" in p]
    listed = subprocess.check_output(["git", "ls-files", "-z", "*Cargo.toml"], cwd=ROOT)
    for name in sorted(filter(None, listed.decode().split("\0"))):
        manifest = tomllib.loads((ROOT / name).read_text(encoding="utf-8"))
        manifest.pop("package", None)
        parts.append([name, without_own_versions(manifest)])
    # The commands that decide which targets and features are built.
    for name in (".cargo/config.toml", "scripts/ci-nextest.sh"):
        parts.append([name, (ROOT / name).read_text(encoding="utf-8")])
    return hashlib.sha256(json.dumps(parts, sort_keys=True).encode()).hexdigest()


def used_from_outside(metadata):
    """The ids of our crates that a crate from outside depends on, directly or not."""
    ours = {package["id"] for package in metadata["packages"] if package["source"] is None}
    needs = {node["id"]: node["dependencies"] for node in metadata["resolve"]["nodes"]}
    waiting = [need for crate, crates in needs.items() if crate not in ours for need in crates if need in ours]
    used = set()
    while waiting:
        crate = waiting.pop()
        if crate not in used:
            used.add(crate)
            waiting += [need for need in needs[crate] if need in ours]
    return used


def stub(folder):
    answer = subprocess.check_output(["cargo", "metadata", "--locked", "--format-version", "1"], cwd=ROOT)
    metadata = json.loads(answer)
    root = Path(metadata["workspace_root"])
    whole = used_from_outside(metadata)
    packages = [package for package in metadata["packages"] if package["source"] is None]
    for name in ("Cargo.toml", "Cargo.lock", ".cargo/config.toml", ".config/nextest.toml"):
        copy(root / name, folder / name)
    libraries = {"lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"}
    for package in packages:
        manifest = Path(package["manifest_path"])
        copy(manifest, folder / manifest.relative_to(root))
        for target in package["targets"]:
            source = folder / Path(target["src_path"]).relative_to(root)
            source.parent.mkdir(parents=True, exist_ok=True)
            source.write_text("" if libraries & set(target["kind"]) else "fn main() {}\n", encoding="utf-8")
        if package["id"] in whole:
            shutil.copytree(manifest.parent, folder / manifest.parent.relative_to(root), dirs_exist_ok=True)


def copy(source, target):
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, target)


if __name__ == "__main__":
    if sys.argv[1:] == ["key"]:
        print(key())
    elif len(sys.argv) == 3 and sys.argv[1] == "stub":
        stub(Path(sys.argv[2]))
    else:
        sys.exit(__doc__)
