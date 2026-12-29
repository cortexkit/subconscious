#!/usr/bin/env python3
"""Keep the recorded Go licenses equal to what is compiled into ck-nats-engine.

    check_nats_engine_licenses.py check <darwin|linux|windows> <arm64|x64> <engine binary>
    check_nats_engine_licenses.py record

`check` reads the module list from the finished binary (`go version -m`) and the
license files from the source of every compiled package (`go list -deps`). It refuses
any difference from licenses/components/ck-nats-engine-<system>-<arch>.json: a
missing or extra module, another version, or a changed license text.

`record` rewrites those lists and their texts after a change to engine/nats/go.mod or
the Go version. It never decides what a license is: a new entry gets an empty
"license" field, which the release refuses until a person has read the text and
entered its identifier from https://spdx.org/licenses/.

Run it with the pinned Go: bash scripts/go-toolchain.sh python3 <this script> ...
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LICENSES = ROOT / "licenses"
TEXTS = LICENSES / "texts/nats-engine"
MODULE = ROOT / "engine/nats"
STANDARD = "Go standard library"
ARCHES = {"arm64": "arm64", "x64": "amd64"}
RELEASES = (
    ("darwin", "arm64"), ("darwin", "x64"), ("linux", "x64"), ("linux", "arm64"),
    ("windows", "x64"), ("windows", "arm64"),
)
# This text covers a BoringSSL object file that Go links only when it is built with
# GOEXPERIMENT=boringcrypto. The engine isn't, and the rest of that folder is under
# Go's own license.
NOT_COMPILED = {"src/crypto/internal/boring/LICENSE"}
LICENSE_FILE = re.compile(r"(?:(?:un)?licen[cs]e|copying|copyright|notice|patents)(?:$|[-_.])", re.I)


def fail(message):
    sys.exit(f"check_nats_engine_licenses.py: {message}")


def go(*arguments, **variables):
    environment = dict(os.environ, GOWORK="off", CGO_ENABLED="0", **variables)
    result = subprocess.run(
        ["go", *arguments], cwd=MODULE, env=environment, capture_output=True, encoding="utf-8"
    )
    if result.returncode:
        fail(f"go {' '.join(arguments)} failed:\n{result.stderr.strip()}")
    return result.stdout


def license_files(directory, root):
    """License files that apply to a package: its own folder's and every parent's up to root."""
    found = {}
    while True:
        for path in directory.iterdir():
            if path.is_file() and LICENSE_FILE.match(path.name):
                found[path.relative_to(root).as_posix()] = path
        if directory == root:
            return found
        directory = directory.parent


def compiled_licenses(system, arch):
    """{(name, version): license text} for every compiled package, read from its source."""
    output = go(
        "list", "-deps", "-json=Dir,Module,Standard", ".", GOOS=system, GOARCH=ARCHES[arch]
    )
    go_root = Path(go("env", "GOROOT").strip())
    go_version = go("env", "GOVERSION").strip()[2:]
    decoder, position, texts = json.JSONDecoder(), 0, {}
    while position < len(output):
        package, position = decoder.raw_decode(output, position)
        while position < len(output) and output[position].isspace():
            position += 1
        module = package.get("Module")
        if package.get("Standard"):
            name, version, root = STANDARD, go_version, go_root
        elif module and not module.get("Main"):
            name, version, root = module["Path"], module["Version"], Path(module["Dir"])
        else:
            continue
        files = license_files(Path(package.get("Dir") or root), root)
        if name == STANDARD and "LICENSE" not in files:
            # Homebrew's Go keeps the license next to GOROOT instead of inside it.
            files["LICENSE"] = go_root.parent / "LICENSE"
        if "LICENSE" not in files and not any("/" not in relative for relative in files):
            fail(f"{name} {version} has no license file at its root")
        for relative, path in files.items():
            if name == STANDARD and relative in NOT_COMPILED:
                continue
            if not path.is_file():
                fail(f"{name} {version}: missing {path}")
            label = name if relative == "LICENSE" else f"{name} ({relative})"
            texts[label, version] = path.read_bytes().decode("utf-8")
    if not any(name == STANDARD for name, _ in texts):
        fail("go list reported no standard library packages")
    return texts


def binary_modules(binary):
    """{name: version} of the Go version and modules that the linker wrote into the binary."""
    lines = go("version", "-m", str(binary)).splitlines()
    match = re.search(r": go(\d+\.\d+(?:\.\d+)?)", lines[0]) if lines else None
    if not match:
        fail(f"{binary} has no Go build information")
    modules = {STANDARD: match[1]}
    for line in lines[1:]:
        fields = line.split()
        if fields[:1] == ["dep"]:
            modules[fields[1]] = fields[2]
    if len(modules) == 1:
        fail(f"{binary} lists no modules")
    return modules


def list_path(system, arch):
    return LICENSES / f"components/ck-nats-engine-{system}-{arch}.json"


def recorded_components(system, arch):
    return json.loads(list_path(system, arch).read_text(encoding="utf-8"))


def differences(expected, actual, what):
    problems = []
    for name, version in sorted(set(expected.items()) - set(actual.items())):
        problems.append(f"{what} contains {name} {version}, which is not recorded")
    for name, version in sorted(set(actual.items()) - set(expected.items())):
        problems.append(f"{name} {version} is recorded, but {what} does not contain it")
    return problems


def compare(components, modules, texts):
    """Every difference between the recorded list, the binary and the license files."""
    problems = []
    recorded = {entry["name"]: entry["version"] for entry in components}
    # An entry such as "module (s2/LICENSE)" is a further license file of a listed module.
    recorded_modules = {name: version for name, version in recorded.items() if " (" not in name}
    problems += differences(modules, recorded_modules, "the engine")
    sources = {name: version for name, version in texts}
    problems += differences(sources, recorded, "the engine's source")
    for entry in components:
        text = texts.get((entry["name"], entry["version"]))
        path = LICENSES / entry["text_file"]
        if text is not None and (not path.is_file() or path.read_bytes() != text.encode("utf-8")):
            problems.append(f"{entry['text_file']} differs from the license of {entry['name']}")
    return problems


def text_name(name, version):
    return re.sub(r"[^A-Za-z0-9.]+", "-", f"{name}-{version}").strip("-").lower() + ".txt"


def record():
    known = {}
    for system, arch in RELEASES:
        if list_path(system, arch).is_file():
            known.update({e["name"]: e["license"] for e in recorded_components(system, arch)})
    written, unread = set(), {}
    TEXTS.mkdir(parents=True, exist_ok=True)
    for system, arch in RELEASES:
        components = []
        for (name, version), text in sorted(compiled_licenses(system, arch).items()):
            path = TEXTS / text_name(name, version)
            path.write_bytes(text.encode("utf-8"))
            written.add(path)
            module = name.split(" (")[0]
            source = (
                f"https://go.dev/dl/go{version}.src.tar.gz"
                if module == STANDARD
                else f"https://proxy.golang.org/{module}/@v/{version}.zip"
            )
            if not known.get(name):
                unread[name] = path
            components.append({
                "name": name,
                "version": version,
                "license": known.get(name, ""),
                "source": source,
                "text_file": path.relative_to(LICENSES).as_posix(),
            })
        path = list_path(system, arch)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(components, indent=2) + "\n", encoding="utf-8")
        print(f"Recorded {len(components)} license files for {system}-{arch}")
    for name, path in unread.items():
        print(f"{name}: read {path.relative_to(ROOT)} and enter its SPDX identifier")
    for path in TEXTS.iterdir():
        if path not in written:
            path.unlink()


def main(arguments):
    if arguments == ["record"]:
        record()
        return 0
    if len(arguments) != 4 or arguments[0] != "check" or tuple(arguments[1:3]) not in RELEASES:
        print(__doc__, file=sys.stderr)
        return 2
    system, arch, binary = arguments[1], arguments[2], Path(arguments[3]).resolve()
    modules = binary_modules(binary)
    problems = compare(
        recorded_components(system, arch), modules, compiled_licenses(system, arch)
    )
    for problem in problems:
        print(f"{binary.name}: {problem}", file=sys.stderr)
    if problems:
        print(
            "Run `bash scripts/go-toolchain.sh python3 scripts/release/"
            "check_nats_engine_licenses.py record`, then review licenses/.",
            file=sys.stderr,
        )
        return 1
    print(f"{binary.name}: licenses recorded for Go and all {len(modules) - 1} compiled modules")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
