#!/usr/bin/env python3
"""Check offline that every release archive is set up to carry its license texts.

The release itself generates and checks THIRD-PARTY-NOTICES.md. This check finds the
mistakes that would only show up there, or not at all:

* an archive that the packaging scripts or release.yml build but
  scripts/release/third_party_notices.py doesn't know, or the other way round;
* a release job that packages before generating the notices, or uploads archives that
  weren't checked;
* a Go module in engine/nats/go.mod, an npm package that the Bun runner imports, or a
  Go, Bun or CPython version, that differs from what licenses/ records;
* a component list that names a missing, empty or unused text file.

Run it from anywhere; it needs no network and no Go.
"""

import hashlib
import importlib.util
import json
import re
import sys
from pathlib import Path

GO_LICENSES = "ck-nats-engine-"
ENTRY_FIELDS = {"name", "version", "license", "source", "text_file"}
# Only for a source that names its license without containing the text.
OPTIONAL_FIELDS = {"declared_at", "public_source", "rebuild"}


def load_archives(root):
    path = root / "scripts/release/third_party_notices.py"
    spec = importlib.util.spec_from_file_location("third_party_notices", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def words(text, pattern, source):
    match = re.search(pattern, text, re.M)
    if not match:
        raise ValueError(f"{source}: cannot find its list of archives")
    return set(re.findall(r"ck[a-z-]*", match[1]))


def archive_problems(root, notices):
    """Compare every list of archives with the one in third_party_notices.py."""
    release = root / "scripts/release"
    unix = r"^BINARIES=\(([^)]*)\)"
    workflow = (root / ".github/workflows/release.yml").read_text(encoding="utf-8")
    everywhere = words(workflow, r'^\s*bins="(ck [^"$]*)"', "release.yml")
    unix_only = words(workflow, r'\*\) bins="\$bins ([^"]*)"', "release.yml")
    lists = [
        ("release.yml inventory", "windows", everywhere),
        ("release.yml inventory", "linux", everywhere | unix_only),
        ("release.yml inventory", "darwin", everywhere | unix_only),
    ]
    for name, systems in (
        ("package-unix-archives.sh", ("linux", "darwin")),
        ("macos-sign-notarize.sh", ("darwin",)),
    ):
        names = words((release / name).read_text(encoding="utf-8"), unix, name)
        lists += [(name, system, names) for system in systems]
    name = "package-windows-archives.ps1"
    names = words((release / name).read_text(encoding="utf-8"), r"^\$binaries = @\(([^)]*)\)", name)
    lists.append((name, "windows", names))

    problems = []
    for source, system, names in lists:
        known = set(notices.archives_for(system))
        for archive in sorted(names - known):
            problems.append(f"{source}: {archive} ({system}) has no entry in third_party_notices.py")
        for archive in sorted(known - names):
            problems.append(f"{source}: {archive} ({system}) is missing, but has notices")
    return problems


# What a job does with the archives, recognised by the command in one workflow line.
PACKAGE = re.compile(
    r"(?<!test-)package-(?:unix|windows)-archives\.(?:sh|ps1)"
    r"|macos-sign-notarize\.sh target/release dist(?! --print-identity)"
)
EVENTS = (
    ("engine-check", re.compile(r"check_nats_engine_licenses\.py")),
    ("generate", re.compile(r"third_party_notices\.py generate")),
    ("check", re.compile(r"third_party_notices\.py check")),
    ("package", PACKAGE),
    ("upload", re.compile(r"gh release upload|path: dist/")),
)


def job_problems(name, lines):
    """Follow one job from top to bottom and report steps in the wrong order."""
    seen, unchecked, problems = set(), False, []
    for line in lines:
        code = line.split(" #", 1)[0]
        if code.lstrip().startswith("#"):
            continue
        for event, pattern in EVENTS:
            if not pattern.search(code):
                continue
            seen.add(event)
            if event == "package":
                unchecked = True
                if "generate" not in seen:
                    problems.append(f"job {name} packages archives before generating their notices")
            elif event == "check":
                unchecked = False
            elif event == "upload" and (unchecked or "check" not in seen):
                problems.append(f"job {name} uploads archives without checking their notices")
    if "package" not in seen:
        return []
    if "upload" not in seen:
        problems.append(f"job {name} packages archives, but no upload was recognised")
    if "engine-check" not in seen:
        problems.append(f"job {name} doesn't compare the NATS engine's Go modules with licenses/")
    return problems


def workflow_problems(root):
    text = (root / ".github/workflows/release.yml").read_text(encoding="utf-8")
    parts = re.split(r"^  ([a-z][a-z-]*):\n", text.split("\njobs:\n", 1)[1], flags=re.M)
    problems, packaging = [], 0
    for name, body in zip(parts[1::2], parts[2::2]):
        lines = body.splitlines()
        packaging += any(PACKAGE.search(line) for line in lines)
        problems += job_problems(name, lines)
    if packaging != 3:
        problems.append(f"release.yml: expected 3 jobs that package archives, found {packaging}")
    return problems


def pin_digest(path):
    """SHA-256 of a pin file without comments and blank lines."""
    lines = path.read_text(encoding="utf-8").splitlines()
    pins = [line.strip() for line in lines if line.strip() and not line.lstrip().startswith("#")]
    return hashlib.sha256("\n".join(pins).encode("utf-8")).hexdigest()


def go_problems(root, lists):
    """Compare the recorded Go modules with go.mod, which pins every compiled module."""
    go_mod = (root / "engine/nats/go.mod").read_text(encoding="utf-8")
    required = set(re.findall(r"^(?:require )?\s*([\w./-]+\.[\w./-]+) (v[^\s]+)", go_mod, re.M))
    toolchain = re.search(r"^toolchain go(\S+)", go_mod, re.M)
    if not required or not toolchain:
        return ["engine/nats/go.mod: cannot read its modules and Go version"]
    required.add(("Go standard library", toolchain[1]))
    recorded = set()
    for name, entries in lists.items():
        if name.startswith(GO_LICENSES):
            # "module (PATENTS)" is a further license file of a module, not another module.
            recorded |= {(e["name"], e["version"]) for e in entries if " (" not in e["name"]}
    problems = [
        f"engine/nats/go.mod: {name} {version} has no recorded license"
        for name, version in sorted(required - recorded)
    ]
    problems += [
        f"licenses/components: {name} {version} is not in engine/nats/go.mod"
        for name, version in sorted(recorded - required)
    ]
    return problems


def bundled_packages(root):
    """{npm package: locked version} that `bun build --compile` puts into the Bun runner."""
    runner = root / "clients/script-runner"
    lock = (runner / "bun.lock").read_text(encoding="utf-8")
    packages = {}
    for path in sorted((runner / "src").glob("*.ts")):
        source = path.read_text(encoding="utf-8")
        for name in re.findall(r"""(?:\bfrom|\bimport|\bimport\(|\brequire\()\s*["']([^"']+)["']""", source):
            if name.startswith((".", "node:", "bun:")) or name == "bun":
                continue
            package = "/".join(name.split("/")[: 2 if name.startswith("@") else 1])
            locked = re.search(rf'^    "{re.escape(package)}": \["{re.escape(package)}@([^"]+)"', lock, re.M)
            packages[package] = locked[1] if locked else "(not in bun.lock)"
    return packages


def runtime_problems(root, lists):
    problems = []
    packages = bundled_packages(root)
    build = (root / "clients/script-runner/scripts/build.ts").read_text(encoding="utf-8")
    bun = re.search(r'Bun\.version !== "([^"]+)"', build)
    for name, entries in lists.items():
        versions = {entry["name"]: entry["version"] for entry in entries}
        if name.startswith("ck-script-runner-bun-") and (
            not bun or versions.get("Bun's own code") != bun[1]
        ):
            problems.append(f"{name}: records another Bun version than script-runner/scripts/build.ts")
        if name.startswith("ck-script-runner-bun-"):
            sources = {entry["source"] for entry in entries}
            for package, version in packages.items():
                if f"https://www.npmjs.com/package/{package}/v/{version}" not in sources:
                    problems.append(f"{name}: the runner contains the npm package {package} {version}, "
                                    "which is not recorded")
    pins = json.loads((root / "licenses/python-pins.json").read_text(encoding="utf-8"))
    folder = root / "clients/script-runner-python"
    if set(pins) != {path.name for path in folder.glob("*.lock")} - {"Cargo.lock"}:
        problems.append("licenses/python-pins.json doesn't name every pin file of the Python runner")
    for name, digest in pins.items():
        if (folder / name).is_file() and pin_digest(folder / name) != digest:
            problems.append(
                f"{name} changed: update the versions and texts in licenses/ for the Python runner, "
                f"then set its digest in licenses/python-pins.json to {pin_digest(folder / name)}"
            )
    return problems


def list_problems(root, notices, lists):
    """Check the shape of every list and that lists, texts and archives match up."""
    licenses, problems, used = root / "licenses", [], set()
    expected = set()
    for system, arch in notices.TARGETS:
        for archive in notices.archives_for(system):
            path = notices.component_list(archive, system, arch)
            if path:
                expected.add(Path(path).name)
    for name in sorted(expected - set(lists)):
        problems.append(f"licenses/components/{name} is missing")
    for name in sorted(set(lists) - expected):
        problems.append(f"licenses/components/{name} belongs to no archive")
    holds = json.loads((licenses / "release-holds.json").read_text(encoding="utf-8"))
    for name in sorted(set(holds) - set(notices.ARCHIVES)):
        problems.append(f"licenses/release-holds.json: there is no archive {name}")
    if json.loads((licenses / "components.json").read_text(encoding="utf-8")) != []:
        problems.append("licenses/components.json must stay []: it applies to every Rust-only archive")
    for name, entries in lists.items():
        if not entries:
            problems.append(f"licenses/components/{name} is empty")
        for entry in entries:
            complete = ENTRY_FIELDS <= set(entry) <= ENTRY_FIELDS | OPTIONAL_FIELDS
            if not complete or not all(entry.values()):
                problems.append(f"licenses/components/{name}: incomplete entry {entry.get('name')}")
                continue
            if entry["license"].startswith("LGPL") and not {"public_source", "rebuild"} <= set(entry):
                problems.append(f"licenses/components/{name}: {entry['name']} needs public_source and rebuild")
            for field in ("text_file", "rebuild"):
                if field in entry:
                    path = licenses / entry[field]
                    used.add(path)
                    if not path.is_file() or not path.read_bytes().strip():
                        problems.append(f"licenses/components/{name}: no text in {entry[field]}")
    for folder in ("texts", "notes"):
        for path in sorted((licenses / folder).rglob("*")):
            if path.is_file() and path not in used:
                problems.append(f"{path.relative_to(root).as_posix()} is used by no component list")
    return problems


def check(root):
    notices = load_archives(root)
    lists = {
        path.name: json.loads(path.read_text(encoding="utf-8"))
        for path in sorted((root / "licenses/components").glob("*.json"))
    }
    problems = archive_problems(root, notices) + workflow_problems(root)
    problems += list_problems(root, notices, lists)
    problems += go_problems(root, lists) + runtime_problems(root, lists)
    return problems, len(lists), sum(
        len(notices.archives_for(system)) for system, _ in notices.TARGETS
    )


def main():
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parents[2]
    problems, lists, archives = check(root)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        return 1
    print(f"Checked license notices for {archives} release archives and {lists} component lists")
    return 0


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    sys.exit(main())
