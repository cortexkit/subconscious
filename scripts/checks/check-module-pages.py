#!/usr/bin/env python3
"""Check the documentation pages of the modules that this repository releases.

The documentation site shows one page per module in site/components.json and downloads
it from the newest GitHub release of the module's repository. For every module listed
there with this repository, this check requires that:

* docs/module/<id>.md exists and starts with the module's plain name as its heading;
* release.yml packs the pages before it uploads the files of a run, for a candidate, whose
  files a release publishes, as well as for a rehearsal;
* core_candidate.py refuses to publish a release without them;
* ck-alpha-release-inventory.sh looks for the same pages.

Unit tests in the module crates compare the Settings section with the settings schema.
"""

import json
import re
import sys
from pathlib import Path

REPOSITORY = "cortexkit/subconscious"
WORKFLOW = ".github/workflows/release.yml"
CANDIDATE = "scripts/release/core_candidate.py"
INVENTORY = "scripts/checks/ck-alpha-release-inventory.sh"
PACK = "scripts/release/package-module-pages.sh dist"


def page_problems(root, modules):
    problems = []
    folder = root / "docs/module"
    for module, name in modules.items():
        path = folder / f"{module}.md"
        if not path.is_file():
            problems.append(f"docs/module/{module}.md is missing: the site has a page for {name}")
            continue
        first = path.read_text(encoding="utf-8").partition("\n")[0]
        if first != f"# {name}":
            problems.append(f"docs/module/{module}.md must start with '# {name}', not {first!r}")
    for path in sorted(folder.glob("*.md")):
        if path.stem not in modules:
            problems.append(f"docs/module/{path.name}: {path.stem} is not in site/components.json")
    return problems


def list_problems(root, modules):
    """Compare the two hand-written lists of expected release files with the site's modules."""
    problems = []
    for source, pattern in ((CANDIDATE, r"^MODULE_PAGES = \(([^)]*)\)"), (INVENTORY, r"MODULE_PAGES=\(([^)]*)\)")):
        match = re.search(pattern, (root / source).read_text(encoding="utf-8"), re.M)
        listed = set(re.findall(r"[a-z0-9-]+", match[1])) if match else set()
        for module in sorted(set(modules) - listed):
            problems.append(f"{source}: its list of expected files lacks the page of {module}")
        for module in sorted(listed - set(modules)):
            problems.append(f"{source}: expects a page of {module}, which the site doesn't have")
    return problems


def upload_problems(root):
    text = (root / WORKFLOW).read_text(encoding="utf-8")
    jobs = re.split(r"^  [a-z][a-z-]*:\n", text.split("\njobs:\n", 1)[1], flags=re.M)
    packing = [job for job in jobs if PACK in job]
    if len(packing) != 1:
        return [f"{WORKFLOW}: expected one job that runs {PACK}, found {len(packing)}"]
    steps = packing[0].split(PACK, 1)[1].split("\n      - ")
    return [
        f"{WORKFLOW}: the {event} doesn't upload the module pages after packing them"
        for event in ("candidate", "rehearsal")
        if not any(f"name: subc-core-{event}-" in step and "path: dist/" in step for step in steps)
    ]


def check(root):
    components = json.loads((root / "site/components.json").read_text(encoding="utf-8"))
    modules = {item["id"]: item["name"] for item in components if item["repository"] == REPOSITORY}
    if not modules:
        return [f"site/components.json names no module from {REPOSITORY}"], 0
    problems = page_problems(root, modules) + list_problems(root, modules) + upload_problems(root)
    return problems, len(modules)


def main():
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parents[2]
    problems, count = check(root)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        return 1
    print(f"Checked {count} module pages and their release files")
    return 0


if __name__ == "__main__":
    sys.exit(main())
