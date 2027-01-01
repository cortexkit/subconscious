# License texts for release archives

Every archive of a core release carries `THIRD-PARTY-NOTICES.md` with the license
texts of everything inside it. `ck setup` keeps that file on the person's computer.

The file has two sources:

- Rust dependencies and the Rust standard library come from Cargo. The shared notices
  step in the `cortexkit/commons` repository reads them. It also adds C libraries built
  into those dependencies, LLVM's runtime in programs linked by Zig, and Microsoft's C
  runtime on Windows. This includes the phrase catalog and sentence libraries pinned
  from the public `cortexkit/alfonso-rules` repository. Don't list any of those here.
- Everything else is listed in this folder: Go modules, the Bun runtime and CPython.

## Files

| Path | What it holds |
| --- | --- |
| `components/<archive>-<platform>.json` | The parts of one archive that Cargo doesn't know. An archive names only what it contains, so the lists differ between platforms. |
| `components.json` | `[]`. The step reads it for archives that contain only Rust. |
| `texts/` | The license texts, copied unchanged from the exact version named in the list. Never edit or retype one. |
| `notes/` | Notices that we wrote ourselves, for example where the source of an LGPL library is. |
| `release-holds.json` | Reasons why an archive can't be released yet, such as a part without a license text. The release refuses an archive while it has an entry here. |
| `python-pins.json` | Digests of the pin files that the CPython lists were made from. |

Each list entry has a `name`, `version`, `license` (one identifier from the
[SPDX license list](https://spdx.org/licenses/), such as `MIT`), `source` (where that
exact version can be downloaded) and `text_file` (relative to this folder). A part
under two licenses has two entries. A library under the LGPL also needs `public_source`
and `rebuild`, as the README of the shared step describes. If the source names its license but contains no text,
use SPDX's standard text and link to that statement in `declared_at`. If the text is from
another version than the one we ship, or the version isn't known, `name` says so. If a license file covers several licenses, `license`
names the main one and the text shows all of them.

The shared step has a list of accepted licenses. A license that isn't on it stops the
release, and accepting one is a decision for the owner of the product, not a change to
make here. Don't relabel a component to get past it.

## Checks

- `scripts/release/third_party_notices.py generate` writes the notices of every archive
  before packaging. For the two macOS apps this is before signing, so the signature
  covers the file.
- `scripts/release/third_party_notices.py check` compares the file inside every finished
  ZIP with the notices that the same job generated. Nothing is uploaded before it passes.
- `scripts/release/check_nats_engine_licenses.py check` compares the Go modules in the
  finished `ck-nats-engine`, and their license files, with the lists here.
- `scripts/gate.sh fast notices` finds most mistakes without network access: an archive
  without notices, a changed Go module, a new npm package in the Bun runner, or a
  changed Bun or CPython version.

## After an update

**Go (`engine/nats/go.mod` or the Go version).** Run

```sh
bash scripts/go-toolchain.sh python3 scripts/release/check_nats_engine_licenses.py record
```

It rewrites the lists and texts. Read the text of each new module and enter its SPDX
identifier in the lists.

**CPython (`clients/script-runner-python/*.lock`).** On macOS and Linux the runner links
the static libraries of the pinned python-build-standalone archive. Its `PYTHON.json`
names the libraries of each extension module, and
`pythonbuild/downloads.json` at the same release tag names their versions. macOS uses the
system's zlib, so its list has none. On Windows the versions are those in
`windows-sources.lock`. Copy the license file from each library's own source archive,
then update `python-pins.json`; the failing check prints the new digest.

**Bun (`clients/script-runner/scripts/build.ts`).** Start from `LICENSE.md` at Bun's
release tag. `scripts/build/deps/*.ts` there pins the commit of each linked library,
`src/node-fallbacks/bun.lock` the version of each embedded npm package, and
`test/cli/lint/conformance/` the versions and licenses of the ported lint rules. Prettier
publishes the licenses of the parsers it bundles. SQLite is linked only on Linux and
Windows, and libuv only on Windows. Bun names no version for some tools it ports. Use the
version that a project at a commit named by Bun has in its lockfile, and say so in `name`.
For the few parts without even that, use the text of the newest version and say that in
`name`. Put any part that still has no text in `release-holds.json`.

**npm packages in the Bun runner.** `bun build --compile` puts every package that
`clients/script-runner/src` imports into the program. Record its license files too.

JavaScriptCore, WebKit and TinyCC are under the LGPL. The owner of the product decided to
ship them. `notes/bun-lgpl.txt` tells people where their exact source is and how to use a
changed copy. Their entries name it in `rebuild`, and the shared step refuses them without
it. Update its commits together with Bun.
