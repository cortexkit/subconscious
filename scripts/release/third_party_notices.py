#!/usr/bin/env python3
"""Write and check THIRD-PARTY-NOTICES.md for every archive of a core release.

    third_party_notices.py generate <darwin|linux|windows> <arm64|x64> <output dir>
    third_party_notices.py check    <darwin|linux|windows> <arm64|x64> <archive dir>

`generate` writes <output dir>/<archive>/THIRD-PARTY-NOTICES.md for each archive of
the platform. The packaging scripts put that file in the archive. `check` compares the
copy inside every finished ZIP with that text.

To build the texts takes minutes. So `check --finished <output dir>` takes the files that
`generate` wrote earlier in the same job. Their checksums must come with them in the
environment variable NOTICES_SUMS, from the `sums` output of that step, so that a folder
left over from another build can't pass. Without --finished, `check` builds them again.

The text comes from the shared notices step in the cortexkit/commons repository.
release.yml checks that repository out at a pinned commit; --step names its
notices.py. The step reads the Rust dependencies from Cargo. Everything else an
archive contains is listed in licenses/components/ (see licenses/README.md).

--only <archive> limits a local run to the named archives. A release never uses it.
Needs Python 3.11 or newer, because the shared step does.
"""

import argparse
import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_STEP = ROOT / "target/third-party-notices/.github/actions/third-party-notices/notices.py"
NOTICE_NAME = "THIRD-PARTY-NOTICES.md"
REPOSITORY = "https://github.com/cortexkit/subconscious"

TARGETS = {
    ("darwin", "arm64"): "aarch64-apple-darwin",
    ("darwin", "x64"): "x86_64-apple-darwin",
    ("linux", "x64"): "x86_64-unknown-linux-gnu",
    ("linux", "arm64"): "aarch64-unknown-linux-gnu",
    ("windows", "x64"): "x86_64-pc-windows-msvc",
    ("windows", "arm64"): "aarch64-pc-windows-msvc",
}
SYSTEMS = ("darwin", "linux", "windows")
# The glibc version that release.yml gives cargo zigbuild after the target.
ZIG_GLIBC = ".2.28"

# manifest: the crate the program is built from, or None if it contains no Rust.
# zig: the Linux build is linked by Zig (cargo zigbuild) for glibc 2.28. Zig adds parts
#      of LLVM's runtime and of glibc to the program, and which ones depends on the glibc
#      version. The Linux menu and Python runner use other linkers.
# components: the archive contains parts that Cargo doesn't know. Their list is
#      licenses/components/<archive>-<this value>.json.
ARCHIVES = {
    "ck": {"manifest": "crates/subc-core/Cargo.toml", "zig": True},
    "ck-subc": {"manifest": "crates/subc-core/Cargo.toml", "zig": True},
    "ck-subc-mcp": {"manifest": "crates/subc-mcp/Cargo.toml", "zig": True},
    # The registration helper is the only Rust code inside the Bun runner.
    "ck-script-runner-bun": {
        "manifest": "clients/subc-registration-native/Cargo.toml",
        "zig": True,
        "components": "{system}",
    },
    "ck-script-runner-python": {
        "manifest": "clients/script-runner-python/Cargo.toml",
        "components": "{system}",
    },
    "ck-nats-server": {"manifest": "crates/ck-nats-server/Cargo.toml", "zig": True},
    # Go compiles different packages for each processor, so the lists differ too.
    "ck-nats-engine": {"manifest": None, "components": "{system}-{arch}"},
    "ck-bus": {"manifest": "crates/ck-bus/Cargo.toml", "zig": True},
    "ck-menu": {"manifest": "crates/ck-menu/Cargo.toml"},
    "ck-mcp-stdio-adapter": {"manifest": "crates/mcp-stdio-adapter/Cargo.toml", "zig": True},
    "ck-sandbox-launch": {
        "manifest": "crates/mcp-stdio-adapter/Cargo.toml",
        "zig": True,
        "systems": ("darwin", "linux"),
    },
}


def archives_for(system):
    return [name for name, spec in ARCHIVES.items() if system in spec.get("systems", SYSTEMS)]


def component_list(archive, system, arch):
    """Path of an archive's own component list, relative to licenses/."""
    suffix = ARCHIVES[archive].get("components")
    return f"components/{archive}-{suffix.format(system=system, arch=arch)}.json" if suffix else None


def release_holds(archive):
    """Reasons why an archive must not be released yet, such as a missing license text."""
    recorded = json.loads((ROOT / "licenses/release-holds.json").read_text(encoding="utf-8"))
    return recorded.get(archive, [])


def step_arguments(mode, archive, system, arch):
    """Arguments for the shared step, without the output or archive path."""
    spec = ARCHIVES[archive]
    zig = system == "linux" and spec.get("zig")
    target = TARGETS[system, arch] + (ZIG_GLIBC if zig else "")
    arguments = [mode, "--target", target, "--program-name", archive]
    if spec["manifest"]:
        arguments += ["--manifest-paths", spec["manifest"], "--repository", REPOSITORY]
    if zig:
        arguments += ["--linker", "zig"]
    components = component_list(archive, system, arch)
    if components:
        arguments += ["--components", components]
    return arguments


def run_step(step, arguments):
    """Run the shared step and return an error message, or None if it succeeded."""
    result = subprocess.run([sys.executable, "-B", str(step), *arguments], cwd=ROOT)
    return None if result.returncode == 0 else "the shared notices step failed (see above)"


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("mode", choices=("generate", "check"))
    parser.add_argument("system", choices=SYSTEMS)
    parser.add_argument("arch", choices=("arm64", "x64"))
    parser.add_argument("directory", type=Path)
    parser.add_argument("--step", type=Path, default=DEFAULT_STEP)
    parser.add_argument("--only", action="append", choices=tuple(ARCHIVES))
    parser.add_argument("--finished", type=Path, metavar="OUTPUT_DIR")
    options = parser.parse_args(argv)
    sums = {}
    if options.finished:
        if options.mode != "check":
            parser.error("--finished is for check")
        try:
            sums = json.loads(os.environ.get("NOTICES_SUMS", ""))
        except ValueError:
            parser.error("--finished needs NOTICES_SUMS, the sums output of the generate step")
    system, arch = options.system, options.arch
    if (system, arch) not in TARGETS:
        parser.error(f"there is no {system}-{arch} release")
    if not options.step.is_file():
        parser.error(f"shared notices step not found: {options.step}")
    # The step runs from the repository root, so relative paths must not depend on it.
    directory = options.directory.resolve()

    names = [name for name in archives_for(system) if not options.only or name in options.only]
    failures = {}
    if options.mode == "check" and not options.only:
        expected = {f"{name}-{system}-{arch}.zip" for name in names}
        for path in sorted(directory.glob("*.zip")):
            if path.name not in expected:
                failures[path.name] = "this archive has no entry in third_party_notices.py"
    for name in names:
        print(f"{options.mode} {name}-{system}-{arch}", flush=True)
        holds = release_holds(name)
        if holds:
            failures[name] = "held back in licenses/release-holds.json: " + "; ".join(holds)
            continue
        arguments = step_arguments(options.mode, name, system, arch)
        if options.mode == "generate":
            arguments += ["--output", str(directory / name / NOTICE_NAME)]
        else:
            archive = directory / f"{name}-{system}-{arch}.zip"
            if not archive.is_file():
                failures[name] = f"missing archive: {archive}"
                continue
            arguments += ["--archive", str(archive)]
            if options.finished:
                if name not in sums:
                    failures[name] = "NOTICES_SUMS doesn't name it"
                    continue
                finished = options.finished.resolve() / name / NOTICE_NAME
                arguments += ["--notices", str(finished), "--notices-sha256", sums[name]]
        error = run_step(options.step.resolve(), arguments)
        if error:
            failures[name] = error
        elif options.mode == "generate":
            written = (directory / name / NOTICE_NAME).read_bytes()
            sums[name] = hashlib.sha256(written).hexdigest()

    for name, reason in failures.items():
        print(f"third-party notices: {name}: {reason}", file=sys.stderr)
    if failures:
        print(f"third-party notices: {len(failures)} archive(s) refused", file=sys.stderr)
        return 1
    if options.mode == "generate" and os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as outputs:
            outputs.write(f"sums={json.dumps(sums)}\n")
    print(f"third-party notices: {options.mode} passed for {len(names)} archive(s)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
