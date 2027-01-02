# Setup and upgrade contract

The rules the bootstrap installers, `ck setup`, `ck upgrade` and uninstall
follow. The task-first guide is [`install-and-upgrade.md`](install-and-upgrade.md);
the implementation is `crates/subc-core/src/setup/` and `scripts/install/`.
Where this document and the code disagree, the code is authoritative and the
disagreement is a defect to report.

## Flow

```text
curl -fsSL https://cortexkit.io/install | bash
irm https://cortexkit.io/install/win | iex
ck setup
ck upgrade
```

The repository-canonical shell and PowerShell installers are mirrored at
`cortexkit.io`; the mirror must not become a fork. They derive, fetch, verify, and
place `ck`, then run `ck setup` by its installed path. The scripts do not write
configuration, register a runtime, or detect standalone components themselves.
All lifecycle management after bootstrap belongs to commands in `ck`.

`ck setup` and `ck upgrade` are idempotent, check-then-act commands. A refused
operation prints its evidence and exits non-zero. Required checks must set the
exit status directly; decorative shell gates are forbidden. Partial setup is
resumable, and already-correct state is reported as unchanged.

## Refusal classes

The installer, setup planner, and upgrade planner must distinguish these
non-zero refusals:

- **unsupported-platform:** The host target is not one of the fixed alpha
  target tuples. This refusal is made before looking for release assets and
  names the unsupported tuple.
- **macos-too-old:** The Mac's macOS is older than 15. The installer, setup and
  every form of `ck upgrade` that updates or looks for updates say so, with both
  versions and how to update macOS, before they download or change anything. The
  streams and JSON answers call it `macos_too_old`. The version is the number that
  the system names, compared as numbers. One that can't be read counts as supported,
  and setup and updates write that to their log. `ck upgrade --undo` and `ck setup --uninstall`
  work on every macOS, and `ck doctor` reports `install.macos_too_old`.
- **release-incomplete:** The host target is supported, but a required
  convention-derived archive or its matching digest sidecar is unavailable
  from the release lane. This refusal names the missing asset or sidecar and
  the component whose release lane is incomplete.

A digest mismatch, extraction failure, placement failure, failed warm
execution, failed health verification, and incompatible user configuration
are separate evidence-bearing refusals; none may be reported as either
platform or release availability.

## Alpha support and release inventory

The fixed alpha support set is exactly (`AlphaTarget::ALL` in
`crates/subc-core/src/setup/model.rs`):

- `darwin-arm64`
- `linux-x64`
- `linux-arm64`
- `windows-x64`
- `windows-arm64`

No other OS/architecture tuple is an alpha target. WSL is treated as Linux and
requires a working systemd user session; without it, setup gives a typed
refusal rather than attempting a Windows runtime path.

The release inventory gate runs before the operator-assisted matrix. For each
supported tuple, it verifies the actual archives and matching `.sha256`
sidecars required by the selected components. A supported target with a missing
required asset is **release-incomplete**, not unsupported.

## Release index

`ck setup`, `ck upgrade`, the update check,
and the bootstrap installers resolve releases from **one signed document that
CortexKit owns**, never from `api.github.com`. GitHub's release model does not
match CortexKit's (tag prefixes, release trains, crate versions that appear in
no release), and its unauthenticated rate limit is shared per source address.
The question the installers ask, *what is the current release of each
component, and what are its verified assets*, is answered by CortexKit.

### Document

```text
https://cortexkit.io/releases/v1/index.json       the index (application/json)
  response header  X-CortexKit-Signature-Ed25519: <base64>   Ed25519 over the exact response body
  optional header  X-CortexKit-Next-Signature-Ed25519: <base64>   second signature during rotation
https://cortexkit.io/releases/v1/index.json.sig   the same signature as a detached file, for tooling and humans
```

The signatures are over the exact bytes served as `index.json`. **`ck` reads
both signature headers from the response that supplied the index** — a body
and signatures that arrived together are consistent by
construction, whereas two URLs (or two KV keys) have independent cache and
propagation clocks and can be read torn for up to a minute after every
release, which would refuse a correct index as tampered. The producer
stores body and signature as ONE KV value and serves both views from it;
`.sig` exists for tooling; `ck` never fetches it. The primary header is
required, and duplicate or malformed signature headers are refused. Either
signature can verify with an active `release-index` key from the
[signed signing key list](control-plane.md#signing-key-list). During rotation,
the site can keep signing with the old key in the primary header for older
versions of `ck` and use the new key in the second header. Kept generations
store the second signature, when present, as `index.json.next.sig` next to
`index.json.sig`; older generations still read with only the primary signature.
There is no unsigned mode and no GitHub fallback for the index. Private signing keys are not
in this repository.

```jsonc
{
  "schema": 1,
  "channel": "alpha",                       // one document per channel; alpha is the only channel today
  "generated_at_ms": 1788425000000,
  "components": {
    "core": {
      "repository": "cortexkit/subconscious",
      "release": "subc-core-v0.14.1",       // the source release's tag, verbatim
      "published_at_ms": 1788400000000,
      "version": "0.14.1",                  // present when the tag carries one
      "train": null,                         // present for train-tagged components (mc): the tag's build sha id
      "requires_core": null,                 // modules: the oldest CortexKit (ck-subc) version this release registers against; null = no declared floor
      "assets": {
        "darwin-arm64": {
          "ck-subc": { "url": "https://cortexkit.io/releases/v1/files/<sha256>/ck-subc-darwin-arm64.zip",
                       "source_url": "https://github.com/cortexkit/subconscious/releases/download/subc-core-v0.14.1/ck-subc-darwin-arm64.zip",
                       "sha256": "<64 hex, VERIFIED at ingest against the downloaded bytes>", "bytes": 6149696,
                       "reports": "0.14.1" },   // substring `<binary> --version` must print; null when the release does not say
          "ck-subc-mcp": { "url": "…", "sha256": "…", "bytes": 4100000, "reports": null }
        },
        "linux-x64": { … }, "linux-arm64": { … }, "windows-x64": { … }
      }
    },
    "aft": { …, "stores": { "db/index.sqlite": 2 } },
    "mc": { … }, "insula": { … }, "claustrum": { … }, "synapse": { … }
  }
}
```

Rules:

- **Assets are listed, not chosen.** The index lists every `{name}-{os}-{arch}.zip`
  the release carries. Which binaries a component needs on a target is `ck`'s
  table (`component_binaries_for_target`); the index never restates it.
- **`url`** is the first download address. CortexKit serves the files at
  `https://cortexkit.io/releases/v1/files/<sha256>/<name>`.
  **`source_url`** is optional. It names the same archive on GitHub and is
  tried if the first address fails or returns the wrong bytes. Both downloads
  must match the one `sha256` in the signed index. Older indexes can list only `url`.
- **A component absent from `components` has no published release** (the
  owner has not shipped one, or the latest is a draft). A component present
  but missing an asset for the host target is the `not yet published`
  outcome for that target. A component whose release the ingester
  **refused** (see below) is absent, with the refusal visible only to the
  owner — a user never sees a half-ingested release.
- **`reports`** is the placement acceptance: after placing a binary, `ck`
  runs `<binary> --version` and requires the `reports` substring when it is
  non-null; when null the binary must execute and print a name and a
  version (`RunsAndReports`), and provenance rests on the verified sha256.
  The ingester derives `reports` from the tag (`v<ver>` and
  `<crate>-v<ver>` → the version for the tag-named binary only; a train tag
  → the full build sha for every binary) and prefers an owner-published
  `release-manifest.json` asset when present (`{"binaries": {"<name>": {"reports": "…"}}}`).
  Each `reports` there is text or null. Any other value would make the whole
  index unreadable for `ck`, so the ingester refuses that release with
  `binaries_malformed` and keeps the module's previous one.
- **`requires_core`** is a module release's declared daemon floor: the
  oldest `ck-subc` version whose HELLO parser accepts this release's
  manifest, as a plain `MAJOR.MINOR.PATCH`. The owner publishes it in
  `release-manifest.json` (`{"requires_core": "0.17.20", "binaries": {…}}`)
  and the ingester copies it verbatim; absent means null, and null means
  no declared floor (today's behaviour). The ingester refuses a release
  whose `requires_core` is present but not `MAJOR.MINOR.PATCH`, is higher
  than the indexed core version, or cannot be checked because the indexed
  core version is unavailable. A previous release may be kept only if it
  also meets this check. The ingester ignores the key on `core` itself.
  Why it exists: a module built against
  subc-protocol ≥ 0.19 sends a HELLO that ck-subc < 0.17.20 refuses
  ("missing field `consumes`"), so placing such a module beside an old
  daemon fails at registration — a fact no release stated until now.
- **`requires_parts`** names the oldest releases of other parts that this
  release works with. Set it in `release-manifest.json` when a part starts
  relying on something another part only provides from a particular version
  onward (for example, `{"requires_parts": {"entorhinal": "0.1.189"}}`).
  Use the component IDs from the release list and plain `MAJOR.MINOR.PATCH`
  versions, optionally with a prerelease suffix such as `-alpha.10`.
  Omit the field or use `{}` when there is no such floor. An unknown ID,
  the part's own ID, `core` (use `requires_core` instead), or a malformed
  value causes a `requires_parts_malformed` refusal. Core cannot declare a
  part floor: the updater installs it first, so it must work with older parts.
  The ingester checks the public and next lists separately. If a needed part
  is missing or too old on that list, the ingester tries earlier releases or
  keeps the previously listed release if it still fits. It rechecks the list
  after each round of changes, so compatible releases can be listed together
  even when they require each other. These floors are not in the signed list.
- **`min_version`** is an optional signed SemVer floor for verifying an
  executable as release code, not a daemon compatibility requirement. The
  worker takes it only from the component's own `release-manifest.json`. A
  malformed floor, a floor above the release's version or a floor without a
  release version is logged as a floor refusal. The worker publishes the new
  entry without that floor rather than refusing the release.
  Floors are not carried forward. A later release manifest that lowers or
  omits `min_version` re-admits older releases. This is a publisher mistake
  in the signed pipeline, not something a program running under the same
  user account can cause by editing the signed floor.
- **`changelog`** is optional. Write the notes in the GitHub release body, not
  in an attachment. The list service drops an opening level-one title and, if
  present, starts after the first “What's new” heading (or consecutive copies
  of it). Headings, lists, emphasis, code and links in the notes stay as written.
  Put download and upgrade instructions after the notes: the first heading
  beginning with “The files”, “Files”, “Download”, “Install”, “Upgrading”,
  “If you go back”, “Before you go back”, “Going back”, “Checksums” or
  “Full changelog” ends the notes, ignoring case. If that would leave no notes,
  those sections are skipped and the other Markdown is kept. A final bold
  “Full Changelog” link line, outer blank lines, control characters other than
  tabs and line breaks, and bidirectional formatting characters are removed.
  The service uses the listed release and older published, non-withheld releases
  of the same tag family, newest first, excluding drafts and prereleases. Empty
  notes are left out. It considers at most ten versions and cuts each version
  at a line boundary at 16 KiB, closing an open code fence if needed. It marks
  that version as truncated. `notes.json` is at most 256 KiB; the service drops
  the oldest versions if needed. The signed entry contains only `url`, `sha256`
  and `bytes` and is present only when our own file storage is enabled for the
  list (`LIST_OWN_FILES=1`). Only `core` publishes notes for its shared release.
  Missing notes never hold back the release.
- **`stores`** declares the module's SQLite stores and their format numbers.
  The owner publishes it in `release-manifest.json` (`{"stores":{"db/index.sqlite":2}}`)
  and the ingester copies the object into the component entry. An absent field,
  `null`, or `{}` declares no stores; the ingester leaves the index field out
  for an absent or `null` declaration. CortexKit's declaration is ignored.
  Both the ingester and `ck` require an object with unique keys and integer
  values from 1 to 2147483647. Keys are relative to the module's data folder,
  use `/` separators, and may not contain empty, `.` or `..` segments,
  backslashes, or colons. Keys that differ only in JSON escaping are duplicates.
  The ingester refuses a violation as `stores_malformed`. `ck` names and refuses
  the malformed declaration for that module, not the index. An explicitly
  requested setup still fails if any of its requested targets is refused.
  At use time `ck` refuses store paths that traverse a symlink or reparse point
  in the module folder. Only `stores` names SQLite files for snapshotting and
  integrity checks. The field is additive: older `ck` versions ignore it,
  and newer `ck` versions accept indexes with or without it.
  A store's number is the lowest version of its format that a program must
  know to work with it. `ck` never reads it out of the file. It copies exactly
  the stores whose number changes in an update, and `ck upgrade --undo` puts
  those copies back. So raise the number only when the release before can't go
  on with the migrated store, not for every migration. Putting a copy back
  loses what happened since the update, and what was waiting at the update can
  happen again: a queued message is sent a second time. A module whose number
  has to rise should recognise at its start what it already did, where it can.
  A test should run the public release on a migrated store before the number
  stays the same.
  **Programs that a module carries over its restart** (`carry_containment`, for example the
  chat programs of Third-Party Harnesses) go on running through an ordinary update of the module. When a
  store's number changes, they end first: `ck` stops the module with `end_helpers`
  ([control-plane.md](control-plane.md)) and waits for the proof that nothing of it runs, before it
  copies the store or places anything. Undo and restore do the same before they put a store back. Without
  the proof nothing is changed: `ck` starts the module's old version again and says which part couldn't be updated and why.
  Undo checks with CortexKit before stopping the service. When the service doesn't answer,
  `ck` checks the recorded process and container identities instead. If it can't show that
  they are gone, it leaves the update in place. Close the named programs or restart the
  computer, then run `ck upgrade --undo` again.
- **`formats`** declares named data formats, not paths to files.
  The owner publishes it in `release-manifest.json` (`{"formats":{"grants":2}}`)
  and the ingester copies it into the component entry. An absent field, `null`,
  or `{}` declares no named formats; the ingester leaves the index field out
  for an absent or `null` declaration. CortexKit's declaration is ignored.
  Names are 1 to 64 bytes of lowercase ASCII letters, digits, `.`, `_` or `-`,
  and start with a letter or digit. Values must be integers from 1 to
  2147483647. Names must be unique, including across JSON escape spellings,
  and must not also appear in `stores`. The ingester refuses a violation as
  `formats_malformed`; `ck` refuses the module, not the index. Older `ck`
  versions ignore the field; newer versions accept indexes with or without it.
  `ck` records named formats alongside stores in the install inventory but
  never opens or snapshots a file based on a format name.
- **`restore`** says how the module's data comes back from a backup on another
  computer. The members and their limits are in the contract of the crate
  `cortexkit-restore`. The ingester checks the members it knows, keeps unknown
  ones, and copies the object into the component entry. An absent or `null`
  declaration is left out, and CortexKit's own is ignored. A malformed one is
  reported as `restore_malformed` and left out too, but it doesn't refuse the
  release: a mistake here mustn't hold back a repair. A module without a
  declaration is left out of a restore, which says so.
  The entry describes only the listed release. Before a restore, the installed
  program must therefore be the listed one, checked by `executable_sha256`.
- **Format floors** stop `ck upgrade --undo` from putting back a program that
  would misread newer data. A module writes `format-floor.json` under its data
  folder, `{"floors":{"db/index.sqlite":3,"grants":2}}`, using keys from its
  `stores` or `formats` declaration. Each value is the lowest format number a program must
  read for that data to be safe. Write the floor before the first write that an
  older program must not read, and never lower it. For an update made by
  `ck setup` or `ck upgrade`, before undo stops anything and again after it
  stops the stack, `ck` compares every floor in the module's data folder with
  the combined `stores` and `formats` declarations recorded for the release
  that undo would put back.
  It takes the floors as they will be after any store copies the undo
  restores. Undo refuses when that release declares a lower number for a
  floored key, leaves the key out, or declares neither stores nor formats, and when a
  floor file is not that shape. The refusal names the module, the key, the
  floor and the number the restored release reads.
  A floor file goes back as a whole with a database in its folder. Undo also
  refuses if that would lower or remove the floor of data that it doesn't put
  back, such as a named format, which has no copy.
  Floors are read without following symbolic links or reparse points; keep
  the file next to the data it covers. From core 0.25.66, `ck` looks for them in the data folder
  and three levels of folders below it, and beside each declared store. A file that lies deeper isn't seen.
  From core 0.25.68, neither is one inside of the subfolders of a folder below the data folder that has more than 256 of
  them (one for each chat or job, for example); beside those subfolders it is.
- **Digests are verified at ingest.** The ingester downloads every listed
  archive once, computes sha256, and compares it to the sidecar; a mismatch
  refuses the whole release. `ck` still verifies the sidecar-equal digest
  from the index against the bytes it downloads — the index is the source
  of the expected digest, the sidecar files remain on the release for
  humans and other tooling.
- **Freshness.** `ck` treats an index older than 7 days
  (`generated_at_ms`) as `index_stale` and refuses to install from it;
  the update check renders it as `updates: index stale`. The worker
  regenerates on every release event and on a daily cron, so a stale index
  means the ingester is down, never that nothing was released.
- **Typed refusals** in `ck`: `index_unreachable` (network/5xx),
  `index_signature_invalid`, `index_malformed`, `index_stale`. None of them
  install anything; all name the URL and, for signature failures, the key
  generation `ck` expected.

### Producer: the index worker

The worker at `infra/cortexkit-io-worker` (the same worker that serves
`/install`) owns the index. It HMAC-verifies and acknowledges accepted org
`release` webhooks (`published`, `edited`, `deleted`) immediately; one Durable
Object coordinator rebuilds the whole document once per burst after a
30-second debounce, single-flight, including requests from the daily cron,
using a server-side GitHub token, so no user's request budget is spent. Per component it resolves the current
release by the owner's rule — `latest` non-draft for every component except
mc, whose current release is the newest by `created_at` among
`ck-mc-*`-prefixed prereleases (owner-ruled; the repo's Latest surface
belongs to its npm product) — downloads each listed archive and sidecar,
verifies, reads the checksum of the program (`executable_sha256`) from the
archive's root or, on macOS, from its only app, derives `reports`, canonicalizes (stable key order, no
whitespace), signs, and writes `index.json` + `index.json.sig` to KV in one
put. A macOS archive with an app but without its program there is refused as
`program_missing`. A release that fails verification is **refused**: the previous good
entry for that component stays, the refusal is logged with the asset and
the reason, and the owner is notified (a GitHub issue on the component's
repository, opened once per offending tag). The serving path is
`GET /releases/v1/index.json[.sig]` with `Cache-Control: public, max-age=60`;
an admin `POST /releases/v1/reingest` (bearer) exists for bootstrap and
operator repair.

Installers get the list and files from `cortexkit.io`. The original GitHub
release asset is the second way to download each file.
Files are served at `https://cortexkit.io/releases/v1/files/<sha256>/<name>`;
`GET` and `HEAD https://cortexkit.io/download/<name>` redirect to
the Alfonso Setup archive for the Alfonso release in the public list, or to GitHub's latest
download if no copy is available. Alfonso Setup archives are not part of the signed index.

### Kept index and first-party launches

On macOS, Linux and Windows, setup and upgrade publish one verified index
and signature even when no desktop app is installed. Module origin and
desktop release verification use this same pair. Setup and upgrade commit
`current` through the install journal before placing programs from that index
or starting or restarting modules. If the kept pair is byte-identical, they
do not stage or swap it. See [layout and retention](data-model.md#kept-release-index).
Recovery from a process crash can restore the previous pointer; Windows
does not guarantee pointer consistency after power loss.

An old `ck`, such as the public 0.24.99, keeps no list, and it runs the whole
update to a newer version. The service's own check for updates therefore keeps the first list; see
[update checks](#update-checks-that-the-service-runs).

Setup and upgrade do not stamp the configuration store. With and without a
stamped store, the first-party mark means the running image of a ready, supervised
spawn was verified as a release admitted by the kept index, or as a verified
placement on a development daemon, and the spawn's own HELLO says it does
not host third-party code. Activation approves exactly that HELLO's
requested declarations; on a stamped store, a person approves those of a
development build. If a recheck lowers the spawn's first-party mark, the spawn shows
`origin: other` and has no approved declarations.

The install does not restart an unchanged module just to get the mark. A spawn lowered against a generation whose swap is later undone
also stays lowered until restarted. A publisher's revocations reach the
machine only through setup or upgrade. See the daemon's
[first-party mark and launch limits](operating-the-daemon.md#first-party-mark).

### Bootstrap installers

`install.sh` / `install.ps1` read `index.json` for `ck`'s asset url and
sha256 and verify the downloaded archive against that sha256. They do not
verify the index signature (no Ed25519 in a bootstrap shell); bootstrap
trust is TLS to `cortexkit.io`, and the placed `ck` verifies the signed
index on its first `ck setup`. This is stated, not hidden.

## Release assets and component availability

Release assets use the direct convention:

```text
{binary}-{os}-{arch}.zip
{binary}-{os}-{arch}.zip.sha256
```

`os` is `darwin`, `linux`, or `windows`; `arch` is `arm64` or `x64`. The
matching per-asset sidecar is the only digest source. Installers and upgrade do
not use a platform mapping table or an aggregate digest manifest.

The binaries each component needs on each target are listed in
`component_binaries_for_target` (`crates/subc-core/src/setup/components.rs`).
CortexKit includes `ck-subc`, `ck-subc-mcp`, `ck-script-runner-bun`,
`ck-script-runner-python`, `ck-nats-engine`, `ck-nats-server`, and `ck-bus`
from this repository's release lane; `ck` itself is placed by the bootstrap
installer. The CortexKit release also carries `ck-mcp-stdio-adapter` and, on
macOS and Linux, `ck-sandbox-launch`. They aren't CortexKit components: setup
installs them with Service Connections (see
[local MCP servers](#local-mcp-servers)). On macOS Synapse requires `ck-synapse`,
`ck-synapse-worker-ane-direct`, and `ck-synapse-worker-llama`. Linux x64 and
Windows x64 use the same set without the Apple Neural Engine worker; Arm Linux
and Arm Windows take only `ck-synapse`. Releases that still carry the retired
`ck-synapse-opctl` install as before, and the file is not placed; a Synapse
upgrade removes a copy an earlier setup placed. Its commands are `ck synapse`. Setup checks `ck health synapse`, not
whether the VM or host has a usable inference backend. For a person's own
Chrome, Cerebellum has a native host, `ck-cerebellum-native-host`, and a browser extension zip
(`ck-cerebellum-extension-<target>.zip`), which is a separate release asset, not
a binary. macOS releases must have both. On Linux and Windows both are optional:
a release without them is complete, and setup and upgrade then say nothing about
them. `ck upgrade` adds a missing native host together with the module, and
downloads the extension with the other files, counting its size and checking
its digest in the same way. It changes the Chrome folder and registers the
native host only after the update has succeeded and the installed Cerebellum
matches the signed release that lists the extension. An already-current
program can get a missing or outdated extension this way, too. Chrome does
not load the new files until you reload the extension in `chrome://extensions`
or restart Chrome.

Setup and upgrade use the same extension swap and native-host `--register`.
On macOS registration is skipped when Google Chrome is not installed. If
Chrome needs to be opened first, or if downloading, installing or registering
fails during upgrade, the update still succeeds, and one sentence tells you
what to do. Upgrade leaves a manually changed extension alone. If replacing
the extension is interrupted, the next upgrade finishes the refresh.
A backed-up update keeps the prior extension with its undo window if
the tree was owned and matched the prior program. Undo restores that tree
after the earlier program is back and the undo has succeeded; if it cannot
restore a matching extension, it says so without failing the undo.

Both JSON check forms, the update stream's `plan`, and `end.upgrade` can name
optional work in a nonempty `still_to_do` list. A row has `code`, `module_id`,
`name`, and a complete `sentence` for the person, even if the reader does not
recognize the code. The sentence never names a command.
In a check, `fix: "upgrade"` marks work CortexKit can finish; `fix: "setup"`
and `part: "cerebellum"` mean Setup can help. An entry never changes the exit
code or means the update failed. These entries are not part of the approval
digest, though the download size includes the extension archive when needed.
The check can name a Chrome extension beside a current program, but not one
that waits for a new program from the update itself.

Plexus requires `ck-plexus`, `ck-plexus-admin`,
and `ck-plexus-catalog` archives. The Windows release is incomplete while those
assets are withheld. Basal requires `ck-basal` and `ck-basal-worker` archives.
Setup checks for every required asset before placing any
part of a missing component.

## Installation destinations, PATH, and ownership

Fresh installer destinations separate the operator command from managed daemon and module binaries:

| Platform | `ck` command destination | Managed binary home | PATH mechanism |
| --- | --- | --- | --- |
| macOS and Linux | `<data home>/cortexkit/cmd/ck` | `<data home>/cortexkit/bin` | Append a marker-delimited `# cortexkit-managed PATH begin` / `# cortexkit-managed PATH end` block to the appropriate user shell profile (`~/.zshrc`, `~/.bashrc`, or Fish `config.fish`; for bash on macOS `~/.bash_profile`, or an existing `~/.bash_login` or `~/.profile` if there is no `~/.bash_profile`), with only `cmd/` on PATH. |
| Windows | `%LOCALAPPDATA%\cortexkit\cmd\ck.exe` | `%LOCALAPPDATA%\cortexkit\bin` | Add only `%LOCALAPPDATA%\cortexkit\cmd` to the user-scope `PATH` through the `HKCU` `Environment` registry value. |

Existing installations are not moved by `ck setup` or `ck upgrade`; their owners move their PATH entry by hand if they want only `ck` on PATH. No automatic migration is attempted.

On macOS a module's main program can come in an app, `<Name>.app`, because macOS asks for permissions with the name of the app's folder. Then the ZIP holds exactly that app and nothing beside it, with the program at `Contents/MacOS/<program>`; the name has only letters and single spaces. `ck` refuses any other form in words, also links that lead out of the app. Before it places the app it checks the whole signature (`codesign --verify --strict`), the release team, an identifier that starts with `io.cortexkit.`, and that the app names this program. Two helpers can come the same way, each in a package and an app of its own, because macOS asks a person separately for each: `ck-cerebellum-pim` and `ck-cerebellum-fda`. Their apps lie beside the module's in `apps/cerebellum/`. The one program in `Contents/MacOS` tells whose app it is, so an app holds no second program there, and none of the three replaces or removes another's app. This is a closed list, `infra/cortexkit-io-worker/src/module-apps.json`: commands, every other helper such as `ck-basal-worker`, and core's own programs stay plain programs in `bin/`.

The app lies at `<data home>/cortexkit/apps/<module id>/<Name>.app`, and `bin/<program>` is the relative link `../apps/<module id>/<Name>.app/Contents/MacOS/<program>`. The settings and the inventory go on naming the path in `bin/`. The new app is complete before the link leads to it, and the old one goes only when nothing leads to it any more. A new version under the same name takes the old one's place in one step. So `bin/<program>` leads to a whole program at every moment. After an interruption, the install journal brings the app and the link back together or forward together. `ck upgrade --undo` puts back what was there before, a plain program or an app, and removes what the update brought. Wherever `ck` reads, compares, saves or removes a module's program, it accepts a link only if it says exactly the text above and no folder on the way is a link; any other link is refused. `ck doctor` reports an app that is missing or changed and a link that leads nowhere, and `ck setup` repairs them.

Setup puts Alfonso at `/Applications/Alfonso.app` on macOS, `%LOCALAPPDATA%\Programs\Alfonso` with a Start menu entry on Windows, and `apps/alfonso-desktop` in the data folder with a desktop entry on Linux. Setup installs it for `ck setup alfonso-desktop` and in a first install that the small downloaded Alfonso started, never in a plain `ck setup`. An app that Setup didn't install at the destination stops Setup before any change. On macOS, a genuine signed Alfonso owned by this account can be adopted; if it belongs to another account, Setup uses `~/Applications/Alfonso.app` instead. A release list without a checksum for the app's main program also stops Setup: the service recognises the app by that checksum on Windows and Linux.

On macOS the install manifest names the installed app, including a copy still in `~/Applications`. The next version placed moves that copy to `/Applications`; `ck setup alfonso-desktop` can also move it when Alfonso is closed. If the account can't write to `/Applications`, macOS asks for an administrator's password once to create an empty app folder owned by the account. With no window, or if permission is declined, the app goes into `~/Applications` instead and `ck` says so; only `ck setup alfonso-desktop` asks again. The app also stays in `~/Applications` when the data folder is on another volume than `/Applications`, and an installed copy stays there beside an app of the same name that isn't ours. Ordinary updates exchange the app's `Contents` with a tree staged on the same volume in CortexKit's data folder. The app folder keeps its identity; Setup checks the full signature after replacement and updates the folder's modification time.

On Linux, setup reads from the downloaded app's programs which glibc they need, before it puts them in place: the newest `GLIBC_` version they ask for, whether or not it is marked as weak. If this computer's glibc is older, or if it has none, a first install leaves the app out, says so and finishes everything else successfully; there is no app folder and no menu entry. An update leaves the installed version, says so and finishes everything else. The version is noted with the reason `app_needs_newer_system` and isn't downloaded again until this computer has the glibc it needs; another version is looked at again. If a program or the computer's version can't be read, setup goes on and writes that to its log.

A new version of the app is a normal upgrade target on every system, but the upgrade only downloads and verifies it, as its last step, and keeps the archive in `setup/app-next/<archive sha256>/` in the data folder: `app.zip` with a record `app.json` that names the version, the system and the signed release list it came from. Pruning keeps that release list. One version waits at most, and a newer one replaces it. Its size counts when the upgrade checks for free disk space. If this step fails, the rest of the upgrade is still a success, and the next one tries again. An app that setup didn't install, or whose main program isn't the recorded one any more, is left out of the plan, and nothing is kept for it.

[`ck app place-waiting`](ck-json.md#ckappplacev1) puts that version in place under the install lock. In this order it checks the archive against the release list in its record, asks the current release list whether it still admits the version, and takes the lock that Alfonso holds from its start to its end. If Alfonso has it, the version waits. The lock's file is `Alfonso/<bundle id>.lock` in `~/Library/Application Support` on macOS, `Alfonso\running.lock` in the roaming profile folder on Windows and `~/.config/Alfonso/running.lock` on Linux. If that folder is missing, Alfonso never ran here. If the file can't be used, for example because it is a link, the version waits as well (`app_state_unknown`). Alfonso's helper programs don't hold the lock, so the version also waits while a program runs from the app's folder; a copy in another folder doesn't count. Then it replaces the app in one install transaction and keeps the lock until that is finished or undone, so nobody can open an app that is half replaced. After an interruption at any point, the next `ck` leaves either the old app with its new version still waiting, or the new app, each complete. With `--wait` a process of its own does this for up to two minutes. It survives the end of the program that started it.

`ck setup` tries to place a waiting version before it does anything else with the app. `ck upgrade` tries before it does anything else with the app and once more at its end; on Windows and Linux [`app.open`](control-plane.md#windows-and-linux-operator-apps) tries before it starts the app. Only the exact installed `alfonso-launcher.exe` on Windows or `alfonso-launcher` on Linux may still be running from the app's folder during placement, because it waits for `app.open` to finish. `setup/app-placement.json` holds the last result. `ck upgrade --undo` deletes a version that the undone update kept and that still waits. It never changes the installed app: neither its version nor, on macOS, its place. Uninstall deletes the copy named by the manifest, the waiting version and the last result. When undo or uninstall can't delete the empty system app folder, it says that the folder can be deleted; Setup can also reuse it without a password.

The Windows and Linux menu entries are named **Alfonso**. On Windows, setup seeds `%LOCALAPPDATA%\Alfonso\app-icon.ico` from `Alfonso.ico` in the release ZIP and leaves an existing icon alone.

On Linux, the entry names `io.cortexkit.alfonso-desktop`. Setup seeds `$XDG_DATA_HOME/icons/hicolor/256x256/apps/io.cortexkit.alfonso-desktop.png` from `alfonso.png` in the release ZIP, or from the person's existing icon in `$XDG_DATA_HOME/Alfonso/app-icon.png` the first time. The default data home is `~/.local/share`. An update replaces the theme icon only if it still matches what setup wrote. Setup still seeds the older `Alfonso/app-icon.png` for older app versions and uses its path in the entry if the theme icon can't be used. If no icon is available, the entry works without a custom icon.

Removing the entry also removes Alfonso's icon files, but leaves logs, other app data, and other apps' icons in place.

A first install that placed the app keeps the verified download in `setup/first-app/<index_pair_sha256>/` in the data folder, as `app.zip` with a record `app.json`, both readable only by their owner. When the person presses Continue, [`ck app open alfonso-desktop --after-setup`](ck-json.md#ckappopen_after_setupv1) compares the installed app with it, opens the app and deletes the download. The check finds damage and mix-ups. It can't protect against a program that runs as the same person. Every later `ck setup`, `ck upgrade`, `ck upgrade --undo` and removal also deletes the download. A first install that the small Alfonso continues keeps a download that still fits the release list.

No installation path or PATH operation requires elevation. The bootstrap script verifies the archive digest and asks the extracted `ck` to journal placement. The installed `ck setup` then records ownership and reconciles PATH.

The small downloaded Alfonso installs `ck` itself on a computer without CortexKit. On an installation of ours it continues instead, also when an earlier run stopped halfway: it hands over to the installed `ck`, after replacing one that is older, missing or not the recorded file. The replacement uses the same journaled placement as the terminal installer, and it stays when the person cancels afterwards. On a first install it leaves everything in the data folder alone that isn't an installation's, for example `magic-context` and `aft` of the plugins, and makes the folder private if it is this person's own. Traces of an installation without a usable record (`bin`, `apps`, `setup`, `trust`, `release-index`, or a name that starts with `installer` or `config-store`) are refused unchanged. See [Continuing on an existing installation](ck-json.md#continuing-on-an-existing-installation).

`installer-manifest.json` in the platform data directory is the installed
ownership inventory. `installer.journal` holds write-ahead evidence for an
in-progress transaction; transaction-owned inventory changes publish at commit.
The retained `bus-trust` row is written separately and survives transaction
undo. Setup, uninstall, and self-update check ownership before replacing or
removing installed files. User configuration and component stores are never
treated as managed binaries.

## Setup command model

The command surface is:

- `ck setup` selects CortexKit and the standard components: `aft`, `mc`, `insula`, `claustrum`,
  `synapse`, `fusiform`, `cingulate`, `entorhinal`, `astrocyte`, `striatum`,
  `broca`, `cerebellum`, `plexus`, `basal`, `callosum`, `thalamus`, `prefrontal`,
  `occipital`, `colliculus`, and `engram`. The plan with
  `--verbose` says why bare setup left out an
  standard component, including dependents whose needs could not be satisfied.
  It still installs the rest. CortexKit and the vault cannot be left out.
- Remote Builds (`motor`) is optional. Add it with `ck setup motor`, or tick it
  in `ck setup --choose`. Bare setup, including first install and `--yes`, does
  not install it. Setup includes the account program and configures the message
  bus. Remote Builds starts without an account that can reach the build servers;
  its health line says what's missing. Once installed, it gets updates and can
  be removed like any other module.
- Chat Bots (`wernicke`) is optional. When a signed release is available, add
  it with `ck setup wernicke` or tick it in `ck setup --choose`. It lets your
  Fonsos answer in Slack, Discord and Telegram, and needs Agent Coordination
  (`prefrontal`) and the Credential Vault (`claustrum`). Bare setup and upgrades
  never add it; once installed, it gets updates like any other module.
- `ck setup broca` selects one component. `ck setup --with cerebellum,cingulate`
  selects several. Explicit picks include their needs, transitively, and the
  plan names any missing ones added implicitly. A required component that cannot
  be installed blocks the request, except that an explicit `ck setup mc` keeps
  its unavailable notice when the module is not published.
- Every setup that installs CortexKit installs or keeps the Claustrum vault and
  configures the local message bus, even on a component-specific setup. The
  planner refuses to remove Claustrum while CortexKit remains installed. When
  placing the vault, it requires a complete release for the host at or above
  `SETUP_VAULT_FLOOR`; without one, the plan refuses. If setup keeps an owned
  `ck-auth`, it checks that binary's version instead, and an older or unreadable
  version is [updated first](#an-older-installation-is-updated-first). The
  message bus needs `ck auth public-key`, which every vault above the floor has.
- `--key-path <file>` sets the claustrum key path for both bootstrap and daemon
  configuration, including bare setup and an explicit component selection such
  as `ck setup --with striatum --key-path <file>`. The key is in plain text in
  that file, so this is only for installations that have such a file already. The
  help, the pages for people and the messages don't name it. Without it, the vault
  chooses where its key is:
- **The vault's own key** never lies in plain text on a disk. `ck auth bootstrap`
  puts it into the desktop's keyring or lets the system encrypt it
  (`systemd-creds`, on Linux with systemd 256 or newer). If only a password is
  left, it writes nothing and exits with 50.
- **The vault's password**, on Linux. Setup first asks
  `ck auth bootstrap --check --json`, which changes nothing:
  - A new vault that needs a password (`key_source` is `password`, `existing` is
    false): with a person at the terminal, setup asks for a new password, twice,
    in the middle of the run, and hands it to
    `ck auth bootstrap --password-stdin`. It needs at least 12 characters.
  - A vault with a password that is already there, for example one that an
    uninstall kept: if `ck auth key status --json` says that it isn't open, setup
    asks for that password as often as the person wants, and hands it to
    `ck auth unlock --password-stdin`. After an empty field the vault's part
    fails and the vault stays locked.
  - A forgotten password: after a wrong one, setup reads `never_used` from
    `ck auth key status --json`. Only `true` means that nothing in the vault can
    come from a person. Then setup offers to start again with an empty vault.
    After a yes it asks for a new password and hands it to
    `ck auth bootstrap --replace-empty --password-stdin`, which moves the old
    vault aside. The line with its folder goes into the setup log. Exit 53 means
    that the vault holds something after all and that nothing was changed. For
    that, for `false`, and for an older vault that leaves the member out, setup
    asks how to go on: enter the password again, use the recovery key (it names
    `ck auth recover`), or start from the beginning.
  - **From the beginning**, after a second page that says what stays behind. Setup
    stops the service, checks that no program from the data folder runs, and
    prepares a new data folder with this `ck` and a first install record under the
    old folder's future name, `cortexkit.before-<date>-<time>`. The record takes
    over what setup owns outside the data folder: the service's start file, its
    entries in the settings and the shell profile. Then the two folders change
    names in one step (`RENAME_EXCHANGE`), and `ck setup` starts again from the new
    one with the same arguments. Nothing is copied or deleted. If anything fails,
    the folders change back and the service starts again. A run that is killed
    leaves either the old installation, stopped, or a new one in which `ck setup`
    and the install script work. A data folder that is a link or a mount point
    stays, and so does one on a file system that can't exchange two names.
  - Only a plain `ck setup` makes these offers, because only its plan gives a new
    vault every module's permissions, Model Runner's deployment key and the
    message bus's keys, and only it has the recovery key's step. A run for
    single modules, `--choose` and `ck upgrade` point to `ck setup`. Without a
    person nothing is offered, and the stream has no question for it.
  - Everything else, also a `key_source` that setup doesn't know and an older
    vault that doesn't know `--check`: the plain `ck auth bootstrap`. If that
    exits with 50, setup asks for a new password only if the check said that
    there is no vault yet. It never offers a new password for a vault that may
    exist.

  A password goes through a pipe only: it is never an argument, an environment
  variable or a line in the setup log. Nothing is downloaded again. Without a
  person (`--yes`, no terminal, `--stream`, or `ckni`, the `ck` for scripts that
  never asks) the vault's part fails and says what to do; it rolls back like any
  other part that fails. Exit 4 of an older vault, whose keyring isn't open, never
  asks for a password.
- When a run created the vault's key, the last page says where it is, from
  `ck auth key status --json`: encrypted for this computer
  (`system-credential`), or behind a password that is needed after every restart
  (`password`). It says nothing for the others, nor for a value it doesn't know.
- **A locked vault.** A vault with a password is locked after a restart of the
  computer; its health says `locked: "password_needed"`. `ck setup` (also with
  `--choose`) and `ck upgrade` need it open, so they look before they change
  anything. With a person at the terminal they ask for the password, up to three
  times, hand it to `ck auth unlock --password-stdin` and wait until the vault
  isn't locked any more. A plain `ck setup` asks how to go on after each wrong
  password, so it doesn't count them for a vault that holds something. Without a
  person they stop with a sentence that names `ck auth unlock` and, for a
  forgotten password, `ck setup`, and have changed nothing; a stream ends with the error code
  `vault_locked`. A dry run, `ck setup --uninstall`, `ck upgrade --check` and
  `ck upgrade --undo` work with a locked vault. For a forgotten password the
  rules above hold here, too. This vault runs, so setup stops it for the
  replacement and starts it again. If the person then declines the plan, setup
  says that the vault is new and that `ck setup` has to run again.
  Per-module settings (such as `broca.jsonc` and `cerebellum.jsonc`) live
  under the config home's `cortexkit/` directory, alongside `subc.jsonc`.
  Setup does not overwrite existing settings files. On every platform a new
  Cerebellum install writes `cerebellum.jsonc` as
  `{"browser":{"mode":"automatic"}}` without checking for Chrome first; the
  module finds Chrome itself and reports a missing Chrome in its own browser
  status.
- `ck setup broca` creates a deployment key only if the local vault has no
  active deployment key, and ensures Broca can read each active key. It does
  not write `session_storage.deployment_key_id`.
- After pairing two separately set-up computers, run
  `ck setup share-keys --with <paired-computer>` on each computer, naming the
  other by its verified Callosum name, fingerprint, or `fed-computer:` member ID.
  The command checks the local vault's receiving prerequisites and prints any
  missing setup commands without running them. It sends all local Broca
  deployment keys and processes only incoming deployment keys from that
  computer. It grants Broca read access before accepting a new key and rejects
  an ID already held rather than replacing a key. Run it again on the first
  computer if the return transfers arrived after its initial run. The computers
  retain their existing keys and, absent an explicit key ID, Broca chooses the
  lowest-numbered readable key for new sessions. No settings are changed.
- `ck setup --with plexus` selects Claustrum and Entorhinal as hard dependencies
  of Service Connections. Setup places `ck-plexus` and `ck-plexus-admin` and writes
  a reserved `modules.plexus` entry with a registration channel but no arguments,
  environment, or module settings file. It authorizes `reserved:plexus` to read
  vault entries in the `web-search` category. The private keys of bots
  (`github-app-native`) stay closed to it; `ck auth github-app create` gives it the narrow
  permission to use one. Setup
  places the verified catalog as one directory at `<data home>/cortexkit/plexus/catalog/`
  when the release supplies a catalog that matches the programs. Upgrade uses
  the same journaled replacement and places the catalog before restarting an
  enabled Plexus. Setup checks the daemon with `ck daemon triage` and the module
  with `ck health plexus`, retrying module health for 60 seconds if needed. Setup
  does not check whether Plexus has permission to host connections or ask about
  GitHub policies. After a successful install, interactive setup can ask the usual
  safety-level question if it has not already been answered and the settings do not
  already match a level. Choosing to keep the current settings does not undo the
  install. If nobody answers the approval question for a chosen safety level,
  Setup leaves that step unfinished and can ask again on its next run. The same
  answer from `ck safety set --json` is `safety_level_reason: "timeout"`. Readers
  treat an unfamiliar reason as "not set yet", not as a decline.
- `ck setup --with basal` selects CortexKit, Cingulate, Entorhinal and their
  dependencies. It installs `ck-basal` and `ck-basal-worker` in the same managed
  binary directory and writes a reserved `modules.basal` entry with a
  registration channel so the daemon can bind registration to its own child.
  Only `ck-basal` is supervised. Setup leaves both
  binaries as unpacked and does not create a settings file or data directory.
  Basal creates `<data home>/cortexkit/basal/` on first start; uninstall retains
  it. Upgrade stops an enabled Basal and waits for it to exit, replaces the
  worker and then the module, and starts Basal and checks its health. On a
  placement failure, the journal restores both old binaries before restarting
  Basal. Upgrade does not start a module that was left disabled.
- `ck setup callosum` installs `ck-callosum`, needs CortexKit and Claustrum, and
  writes a reserved `modules.callosum` entry with a registration channel, the
  reserved `fed:` prefix and `FED_PROFILE` pointing at the data directory's
  `callosum/fed-profile.json`. It creates that profile only if absent, enabling
  account rendezvous and the direct listener on port 7841. Callosum makes its
  own identity on first start. Setup grants Callosum exact read access to
  `kem:bus-seal:1`, `kem:fleet-epoch-wrap:1`, `kem:vault-transfer:1`,
  `signing:fleet-record:1` and `signing:msgsig`. Setup does not run
  `ck auth transfer init` to create the transfer key. First-computer setup sets
  the hub through Callosum without forcing a hub change on a paired computer;
  account enrollment is separate. The initial profile's exposure lists are
  empty, so a paired phone or desktop gets no operations until configured by
  hand. Known gap: **declaration-based access** would let modules declare the
  operations paired devices may call instead of requiring manual lists.
- `ck setup thalamus` installs `ck-thalamus-harness`, needs CortexKit and Claustrum,
  and grants `reserved:thalamus-harness` read access to the vault's `llm-provider`
  and `llm-gateway` categories. Setup writes a reserved `modules.thalamus-harness` entry with a
  registration channel and `carry_containment: true`, but no settings file.
  Setup installs only the binary from the release archive. The module can
  report healthy without any hosts, but cannot run an agent session until a host is
  deployed. Known gap: **ck setup places Thalamus host plugins** will cover the
  bundled plugins, hosts, deployment configuration and sign-in plugin.
- `ck setup prefrontal` installs `ck-prefrontal` (`ck-prefrontal.exe` on Windows)
  and needs only CortexKit. Setup writes a reserved `modules.prefrontal` entry
  with a registration channel. The daemon treats it as critical and reports
  degraded health without restarting it solely for being degraded. Setup does
  not write a Prefrontal settings file. In the vault, setup creates `kem:mac-push:1` and
  `signing:agent-assertion:1` only if absent, then grants `reserved:prefrontal`
  exact read and seal access to the former and exact read and sign access to
  the latter.
- `ck setup occipital` installs `ck-occipital` for app chats. It needs only
  CortexKit and uses its managed storage. Setup writes a reserved `modules.occipital`
  entry with a registration channel and binds `app-server/v1` and
  `tool-display/v1` to `occipital` in `reserved_capabilities`. Occipital needs
  no vault grants or settings file. Callosum controls access from paired devices.
- `ck setup colliculus` installs `ck-colliculus`, selecting CortexKit, Striatum,
  Claustrum and Fusiform. It writes a reserved `modules.colliculus` entry with a
  registration channel and grants `reserved:colliculus` read access to the
  vault's `media-provider` category. Setup does not write Colliculus settings.
- `ck setup engram` installs `ck-engram` and needs only CortexKit. Setup writes a
  reserved `modules.engram` entry with a registration channel, but no settings
  file. Setup grants `reserved:engram` exact `open` access to `kem:bus-seal:1`.
  Engram creates its own data directory and catalog.
  It creates its backup and device keys when the operator enables backup and
  opens the bus seal only during a move; setup leaves cloud backup off.
- <a id="an-older-installation-is-updated-first"></a>**An older installation is
  updated first.** Setup installs what is missing and never replaces a program that
  is there. Two things that it installed earlier can therefore be too old for it: the
  vault below `SETUP_VAULT_FLOOR`, and the daemon below the `requires_core` of a
  part that this run would install. If a complete update would remove everything that
  is in the way, setup runs one first and then starts over with a fresh look.
  Otherwise the plan refuses, or leaves the part out, as described here. A program
  that setup doesn't own never leads to an update, and neither does a newer version
  that nothing in this run needs.
  - In a terminal, one question names both versions and offers Update and Cancel.
    Cancel changes nothing and exits 0. Update runs the code of `ck upgrade` in the
    same process, so the lock, the run file, the backup question and "Verify it's
    you" are the same. If the update doesn't succeed, setup exits with its reason and
    code and hasn't begun.
  - Without a terminal and with `--yes`, setup says the same sentence and doesn't
    ask. The update then takes its backup; if no backup is possible, it doesn't
    start. `ckni` still refuses where it would have to ask.
  - In `ck setup --stream`, one plan and one confirmation cover both; see
    [An update before setup](ck-json.md#an-update-before-setup).
  - `--dry-run` says that an update would come first and shows the plan with it.
  - Setup runs at most one update. If a part is still too old afterwards, for
    example because the release needs an approval first, the plan refuses.
- `ck setup --dry-run` is strictly read-only: it prints the full setup plan,
  including observations, proposed mutations, and refusals, without creating,
  replacing, registering, starting, or changing anything. Its plan must be
  equivalent to the plan used by the corresponding non-dry-run invocation.
- When stdin and stdout are both terminals, a mutating setup (including
  uninstall) shows the plan and asks for confirmation. In the full-screen UI,
  select the action to proceed; the plain `Continue? [y/N]` prompt accepts only
  `y` or `yes`. Declining or ending input exits successfully with
  `Nothing was changed.` No-op plans and refusals do not ask. `--yes` (`-y`)
  skips this question, not safety checks or the separate `--confirm` required
  for AFT conversion. If either stream is not a terminal, setup skips the plan
  confirmation. Setup can also finish without setting up a hub (see
  [Message-bus hub](#message-bus-hub)). The Unix bootstrap installer connects
  setup's stdin to the controlling terminal when available, since its own
  stdin may carry the script. The PowerShell installer runs setup in the current
  console. Neither installer asks about the hub itself.
  The shell installer cannot change the PATH of the shell that ran
  it, so when its inherited PATH lacks the command directory it first names the
  profile it changed and prints the `source` command that loads it in the
  current terminal. The PowerShell installer updates the current session's
  PATH itself.
- `ck setup aft --convert` requires confirmation before any mutation.
- `ck setup --uninstall` prints a removal plan, deregisters only manifest-owned
  runtime registrations, removes manifest-owned links and binaries, and leaves
  user configuration and stores on disk with a retention note. It keeps the
  `bus-trust` row, the NATS directory and both bus module entries. The vault's
  data and the folder with its own key, `claustrum-key/` beside it in the data
  folder, stay together: one is of no use without the other. Only the rollback
  of a first bootstrap that failed removes them, and only what that bootstrap
  created.

Before planning installation, setup inspects existing unowned binary
destinations and reads `--version` with a two-second deadline. A newer binary,
or a newer installed daemon even when inventory-owned and otherwise correct,
refuses the entire plan: `ck setup will not downgrade it. Nothing was changed.`
The refusal names the observed version (including a reported build suffix) and
the latest release version. An older or unreadable unowned binary refuses with
its path, explains that setup did not install it, and asks the operator to move
it aside and run `ck setup` again. Neither refusal downloads binary archives,
writes configuration, nor registers services, in a real run or a dry run.
An unowned binary reporting the same version remains eligible for adoption:
apply downloads the release and adopts only byte-identical files; a version
match alone does not establish ownership.

`ck-bus` is an exception: setup and upgrade refuse any occupied unowned
`ck-bus` destination before changes, even when the file is byte-identical to
the release. Neither command executes or adopts it. Move it aside before
rerunning either command. An owned pre-bus CortexKit installation that lacks `ck-bus` gets the
missing binary as a later companion under either command; setup does not
replace the owned daemon to add it.

The installed CortexKit release comes from the managed `ck-subc --version`, whether
the daemon is running or stopped. The connection file's `daemon_ver` identifies
the separately versioned `subc-daemon` library and must not be compared with a
CortexKit release or a module's `requires_core` floor.

Upgrade discovery uses the managed binary's CortexKit release as well. After
activation, reading the disk version alone is not evidence about the running
daemon. `ck-subc --build-info` is an offline JSON probe (CortexKit version, build SHA,
lock digest, and in `recognised_alfonso` the oldest released Alfonso it accepts and
on which systems), evaluated before runtime/configuration or daemon startup. Upgrade
requires its CortexKit version and `--version` to equal the expected release, then
compares its build SHA and lock digest with the authenticated running daemon's
`server.describe` response (`ck --json daemon`). A healthy old daemon with a
different build does not satisfy readiness or verification. Missing, malformed,
or dirty offline build identity refuses verification; absent or mismatching
running identity never satisfies readiness. No new wire field is required.

Configuration writes are normally additive. Setup prints the proposed diff
before a write and refuses a conflicting user-owned value by naming the key
and leaving the file byte-identical. Adding one component must not disturb
another component’s valid configuration.

CortexKit configuration includes `version: 1`, `storage.backend: "sqlite"`, and
`modules.subc-mcp` with `program` set to the binary home's `ck-subc-mcp`
(`ck-subc-mcp.exe` on Windows), `args: ["module"]`, and `reserved: true`.
The shim needs the connection file written by this daemon-supervised gateway;
installing the binary alone is not enough. Rerunning setup on an older install
adds the missing entry and rescans the daemon so it starts the gateway. An
already-correct entry is left byte-identical; a different entry refuses by
naming `modules.subc-mcp`. `reserved: true` makes the daemon accept the
gateway's registration only with the one-time launch nonce it handed that
process at spawn, so no other local program can register as `subc-mcp`, and
providers see the gateway as `reserved:subc-mcp`.

Insula never reads browser stores. Its cookie providers use vault deposits on
every OS; file/API providers do not depend on browser-cookie encryption.

After successful wiring, setup validates with `ck daemon triage`, `ck health`,
and `ck fleet lint`, and then prints the MCP harness snippet. The relevant
triage command and selected-component health checks must succeed.

### Local MCP servers

`ck-mcp-stdio-adapter` runs the MCP servers a person adds, and
`ck-sandbox-launch` starts the ones with limited access. Windows gets only the
adapter, because limited access isn't available there. Both belong to Service
Connections: their inventory rows and license notices name `plexus`, and removing
`plexus` stops the adapter and removes the programs. They are published with the
CortexKit release, so setup and upgrade look them up under `core` in the index.
No other component takes programs from another component's release.

- **When:** setup handles them last, after Service Connections is healthy.
  Upgrade handles them after the modules and before `ck`, whether or not
  `plexus` itself has a new release, and adds them to an installation that has
  Service Connections without them.
- **Together:** both programs, the settings entry and the adapter's start are one
  install transaction. If the adapter isn't healthy in time, only that
  transaction is undone. Setup still succeeds and ends with a line saying that
  `ck setup plexus` tries again. Upgrade finishes its other steps, reports the
  failure as `local MCP servers` and exits non-zero.
- **Settings:** a missing `modules.mcp-stdio-adapter` entry is added with
  `program`, `reserved: true` and `registration_channel: true`. An existing
  entry is never changed. If it runs another program, setup and upgrade leave
  the adapter to the person: they install neither program, and setup says so in
  one line. Removing Service Connections removes the entry only if it runs the
  installed adapter.
- **Same release:** setup adds the programs only when the installed daemon has the
  version of the index's CortexKit release, or is being installed from it.
  Otherwise it prints `Run ck upgrade to add local MCP servers.` Upgrade makes
  the same comparison with the daemon it will leave running.
- **Not published:** if the CortexKit release lacks a program for this computer,
  Service Connections installs without them and installed copies stay.
- **Placed by hand:** a file at either destination that setup didn't install
  refuses setup of Service Connections and the whole upgrade, and is never run.
- **Stopped:** an adapter the person disabled is updated but not started.
- **Doctor:** `ck doctor` reports an installed program that is gone
  (`install.binary_missing`) or no longer has the recorded SHA-256
  (`install.binary_changed`). `ck setup plexus` puts it back.

### Local message bus

After component transactions have committed and setup has applied the
message-key grants, it configures the local message bus in a separate step.
The preview prints `message bus: checked after the vault is live`. Setup
records ownership in a retained `bus-trust` row. It mints only missing bus keys
and, when either install-time JWT is missing or needs replacement, signs both
with a fresh in-memory root. The [NATS install trust chain](nats-install-trust-chain.md)
describes the trust record and activation rules. Without a row, an existing
bus module entry, NATS install file or legacy vault-held root makes the step report
`message bus installed outside setup; left as is` followed by what it found
and how to fix it, rather than take over. A `ckbus` or `nats-server` entry
names the entry and says to remove it and run `ck setup` again when it only
reserves the name; a NATS install file or the legacy vault-held operator root
names what was found and is left alone. `ck upgrade` reports the same message.
Separate legacy NATS monitoring is not planned for a setup-managed bus.

For a setup-managed bus, the bus step writes or repairs `modules.nats-server`
and `modules.ckbus` in one journaled transaction, preserving settings such as
custom health intervals. It commits changed entries before asking the daemon
to rescan. The daemon starts added or re-enabled entries during the rescan;
setup never calls `ck module start` for them. A bus-step failure does not undo
already-committed component installations or vault grants. Rerunning setup
can complete the bus using the retained state.

### Message-bus hub

After the vault and local message bus are live, applying setup asks whether
this is the first CortexKit computer or an additional computer. Without a
terminal, with `--yes`, or when using the non-interactive `ckni` command, setup
uses the first-computer flow automatically if Connected Devices reports no hub
and the live message bus reports `not_set_up` with no link history. An older
message bus that doesn't report link history is not enough to start the flow.
`--first-computer` and `--add-computer` keep their explicit behavior. Previews
do not ask or make changes.

Setup keeps the answer "Add this computer to my other computers" in the install
manifest, as a row of the kind `computer-answer`. While it is there, neither
`ck upgrade` nor an unattended `ck setup` makes this computer a hub, and nobody is
told about a hub. The row goes when the person answers "first", and at the next of
these commands after this computer got a hub or was paired with another computer.
An interactive `ck setup` still asks and offers "add" first.

For the first computer, setup makes it its own hub unless it is already the
hub, then enables the shared registry. Setup waits briefly for the hub to
become ready. If the hub or registry step cannot finish, setup continues and
reports it as not done with `ck callosum hub set self` or
`ck projects log enable` to retry. The registry also waits until Prefrontal
has started once, because Prefrontal's first start records which Fonsos
already exist; if setup reports that, start Prefrontal and then run
`ck projects log enable`. For an additional computer, setup does not
create a hub; it prints the enrollment and pairing commands instead.

After the install lock is released, applying `ck upgrade` uses the same
automatic first-hub rule. It skips the step if a required module is missing.
If this computer is its own hub but the shared registry never came on, because
the hub or the vault wasn't ready when setup tried, both `ck upgrade` and an
unattended `ck setup` turn it on now. They never ask the person for it. When
Agents and Projects would have to ask, because this computer already has
projects or Fonsos, the registry stays off and the output names
`ck projects log enable`. A registry whose state can't be read is left alone.
The hub step is reported separately: its failure does not roll back the upgrade
or change its exit status, and `ck upgrade --undo` does not undo the hub choice.

### When a part cannot be installed

Setup takes back the failed part's journaled changes and continues with the
other parts, even ones that need it. A repair that fails leaves the part as
it was. For each missing part, the summary gives its name, says why it isn't
installed, and asks the person to run Setup again. Setup counts only the
parts that are installed and healthy as such. If the rest of Setup completes,
it exits successfully, including when a part is missing. The next Setup
tries the missing part again and does not reinstall the ones that succeeded.

Setup still stops for a failure in CortexKit, the Credential Vault, or the
Message Bus, or if the person stops or declines the work, the service is
unreachable or refuses the command, the install lock is lost, the disk is
full, the network can't be reached, or a rollback fails. An individual file
that can't be fetched or doesn't match the release list isn't enough to stop
the whole run. Setup still finishes configuring the message bus and hub,
the shared registry, Settings protection and recovery, and still offers
Alfonso if selected and installed.

The vault owns its keys and grants, so a grant may remain after the part's
files and settings are taken back. That grant names the part that isn't
installed. A Chrome extension folder may also remain after its program is
taken back. The next Setup puts the matching program in place. Setup puts
these steps after the writes it can take back and before module startup.

### Settings protection

Settings protection (on the wire: a stamped configuration store) makes the
daemon use only approved settings and programs. `supervisor.rescan` then answers
`config_gated`, so whatever setup writes to a settings file counts only after
`config.plan` and `config.apply`.

While it is on, setup works in this order:

1. Fetch and check all programs. Set up what isn't in a settings file, such as
   vault grants, if the vault runs already.
2. In one journaled transaction, place the programs and write every entry. If
   a part's step fails recoverably, undo the staged changes and stage only
   the surviving parts again, reusing their checked downloads.
3. Plan the files. If the plan has no changes of Setup's own, leave it for
   separate approval and say in the summary how many changes wait. Otherwise,
   apply the whole plan in one question. When the same approval also covers
   somebody else's changes, list them before asking. On a refusal or timeout,
   undo the transaction without undoing somebody else's edits. No module has
   been stopped or started by then.
4. Start one module after the other, each in a transaction of its own. If an
   optional part's remaining steps fail, undo only that transaction. The part
   keeps its approved entry and program without starting, and the summary says
   it isn't running. The others go on. The next Setup tries the unfinished steps
   and needs no question for them if the approved settings didn't change.

If a process of one of the daemon's modules started setup, the daemon asks
nobody and answers that the change waits. The person gets a card in Alfonso that
shows what differs between the files and the approved settings. So setup leaves
the files as it wrote them; putting them back would empty that card.
The next Setup still treats those entries and settings as its own, including
when the earlier run was interrupted before it could ask.

The proxy setting that setup writes (see `proxy` in
[operating-the-daemon.md](operating-the-daemon.md#safety-levels-and-live-daemon-settings))
is part of step 2 and of that one question. With protection off, it belongs to the
transaction of the first part that this run changes, or to one of its own if none
does, so a part that fails takes it back.

Removing modules goes through the same single plan. The programs are deleted only
after it was applied.

At its end, a complete run turns protection on when it has never been on. It asks
for `config.stamp` and applies the plan only if the daemon marks it `standard`:
nothing differs from what setup installs and writes (see
[control-plane.md](control-plane.md#turning-settings-protection-on-without-a-question)).
Setup doesn't judge that itself. It leaves protection off when a person has
turned it off, when the plan isn't standard, and when "Verify it's you" doesn't
work on this computer. None of these makes the run a failure. A successful
`ck upgrade` does the same.

## AFT conversion

Automatic AFT standalone detection is disabled for alpha. Alpha must not infer
an AFT installation from `aft.jsonc`, NDJSON transport evidence, an environment
variable, a process, or any other heuristic, and it must not present an
automatic AFT conversion offer.

The only alpha AFT conversion entry point is `ck setup aft --convert`. It
prints the conversion plan, requires confirmation, and then uses the normal
component-add path. Declining it changes binaries, configuration, runtime
registration, and stores by zero bytes.

An implementation-grade automatic AFT detector is an AFT-owner, post-alpha
dependency. Before a later detection slice may be implemented, that owner must
specify its path, environment precedence, qualifying predicate,
malformed-or-locked classification, and false-positive fixtures. This installer implementation
must not invent that contract.

## Magic Context stores

Setup does not probe Magic Context's `context.db` to decide whether to install
the module. Magic Context creates `mc.db` on a fresh install and leaves 0.49
plugin stores (schema 105 or earlier) for a later import from the desktop app.
If `context.db` is already a module store (schema 106 or later), Magic Context
renames it and its SQLite sidecars to `mc.db` on startup, not during setup.

## Per-user runtime registration

Runtime registration is persistent and user-scoped on every alpha platform:

| Platform | Runtime identifier and definition | Registration and immediate start |
| --- | --- | --- |
| macOS | launchd label `cortexkit.subc` at `~/Library/LaunchAgents/cortexkit.subc.plist` | Register with launchd, then bootstrap/kickstart it immediately. |
| Linux | systemd user unit `cortexkit-subc.service` under `~/.config/systemd/user/` | Run `systemctl --user enable --now` so the unit is both persistent and live now. |
| Windows | Scheduled task `\CortexKit\subc-daemon`, or `\CortexKit\subc-daemon-<SID>` when another account has that one | Create the user-session task at logon, then run it immediately with `schtasks`. |

The Windows path is native PowerShell, requires neither Git Bash nor WSL, and
requires no UAC prompt or elevation. An elevated Windows service is not an
alpha target. Setup must separately report current liveness and persistent
registration; logon registration alone is not sufficient acceptance.

### Service-definition reconciliation

Setup observes definitions even when the daemon is healthy. An outdated owned
definition adds `update the daemon service definition (includes restart after a
crash)` to both the dry run and interactive confirmation. Current definitions
add no update step. An unowned or user-edited definition reports a blocking
refusal before any setup mutation, like an unowned binary; apply checks ownership
again before writing. A registered service without its owned definition file is
also refused. Symlinks and non-regular definition files are not overwritten.

Comparison is semantic, not byte-based:

- macOS: parse the plist dictionary, including all keys, typed booleans/integers,
  strings and ordered arrays. Dictionary order, XML indentation, comments and
  entity spelling do not matter; string contents and array order do.
- Windows: parse the submitted XML and export the registered task with
  `Export-ScheduledTask`. Compare element names/namespaces, attributes, text and
  children, sorting only unordered schema containers. Resolve exported SID
  UserIds to account names. Ignore registration Date/Author and known optional
  schema defaults added by Task Scheduler; non-default settings and extra
  elements remain visible as edits. The registered task must agree with the
  inventory-owned XML before it may be updated.
  Registration comparison additionally accounts for version-1.4 tasks exporting
  `UseUnifiedSchedulingEngine=true` when omitted at creation, and omitting the
  default `RunLevel=LeastPrivilege` and logon-trigger `Enabled=true`. This
  projection is never used to establish file ownership: an explicit engine value,
  elevation, disabled trigger, command-path change or other setting still
  participates in comparison. Both explicit engine values remain distinct.
- Linux: parse section names and directive/value lists, ignoring blank lines,
  full-line comments and whitespace around `=`. Repeated directives retain their
  order. All directives, including `ExecStart`, delegation, stop and restart
  policies, participate. Old units can differ even though this release does not
  change `Restart=on-failure`.

The `runtime-definition` inventory row records canonical `definition_semantics`
after a successful write. Later semantic edits invalidate that ownership. Older
rows have only a path and identifier: accept them only when the file matches a
known historical generated template for this daemon path and Windows account
(including the pre-recovery templates). This cannot distinguish a user edit
that exactly reproduces a historical template. Unknown legacy variants are
conservatively refused, not adopted merely because their path is recorded.

Application is platform-specific:

- A loaded, live macOS agent requires bootout/bootstrap to read a replacement
  plist. The update step says it restarts the daemon **and every module** and
  runs only through the accepted setup plan. Ordinary `ensure` still refuses a
  changed live definition without writing or issuing commands; a daemon that
  becomes live after a non-restarting plan requires replanning. Configuration
  restart requirements coalesce into the same planned reload.
  An in-place daemon upgrade can save a plist whose only change is
  `ProcessType=Interactive` without a reload; it takes effect the next time
  launchd loads the job.
  The update journals the plist and its ownership record together, so an
  in-place undo restores the old text without reloading the job.
- Windows updates the existing registration in place with `Set-ScheduledTask`
  (generated action, logon trigger, principal and settings), never `/End` or
  `/Run` for a live setup update. Microsoft's [Set-ScheduledTask documentation](https://learn.microsoft.com/en-us/powershell/module/scheduledtasks/set-scheduledtask)
  states that changes to the definition do not affect its running instance;
  [New-ScheduledTaskSettingsSet](https://learn.microsoft.com/en-us/powershell/module/scheduledtasks/new-scheduledtasksettingsset)
  supplies settings usable for an existing registration. New registrations
  still use `schtasks /Create /XML` and immediate start. The update merges only
  the generated settings into the existing settings object, preserving other
  scheduler options such as `UseUnifiedSchedulingEngine`; it reads setup's UTF-8 XML
  explicitly as UTF-8.
- Linux writes the owned unit and runs `daemon-reload`; an already live service
  is not stopped or restarted by setup. Starting an inactive service remains
  part of setup. Reloaded restart/stop policies apply through systemd; changed
  process arguments take effect on its next start.

Daemon upgrade activation uses the same ownership checks before stopping and
regenerates inside its existing restart: macOS bootout → write → bootstrap;
Windows `/End` → write/update → `/Run`; Linux write → daemon-reload → restart.
There is exactly one restart, not a setup start followed by another restart.
An unowned definition refuses activation without overwriting it. No daemon
activation (for example a module-only or no-op upgrade) means no definition
refresh; `ck setup` is the explicit reconciliation path in that case.

## Update checks

Only a user-invoked `ck` process may use or refresh the 24-hour update metadata
cache. A check that is dated in the future, because the clock was set back since,
counts as expired. The daemon runs its own check every ten minutes. The check
installs nothing.

Bare `ck` starts cache refresh asynchronously and has a hard 800 ms refresh
budget. On cache expiry, timeout, offline release infrastructure, or rate
limiting, the dashboard completes normally and prints the cached state with its
age, for example `updates: not checked (cache 3d old)`. The refresh may never
block the bare command.

`ck upgrade --check` is the explicit update-check surface. It may wait at most
10 seconds per target. On expiry it fails with a typed failure naming that
target. It prints the current target plan and availability without replacing
binaries or restarting a runtime. It changes nothing in the installation.
When release notes are available, the terminal shows one hint to run
`ck upgrade --check --changes` to read the notes, grouped by part and version.

### Update checks that the service runs

Every ten minutes the service runs `ck --json upgrade --check --report`. The
check keeps validated notes by digest in `update-changelogs` under the CortexKit
data folder and removes files that the current signed list no longer names.
It also keeps the signed list that it has
just verified if all of these hold:

- The installer's manifest exists and has rows. The check never creates an
  installation folder.
- There is no kept list at all, so `current` is absent. An existing list is
  never replaced, renewed or pruned, not even a damaged one. That is left to
  setup and upgrade.
- Nobody else is installing. The check doesn't wait for the install lock, and
  the next one tries again. The same holds while an installation that was cut
  off still has to be recovered.

If the list can't be kept, the report doesn't change and the debug log says why.
The pointer is placed in one step, without the install journal: a check that is
cut off leaves no list or a complete one, and nothing to recover.

### Finishing pending work after a check

When a check reports `still_to_do` with `fix: "upgrade"`, the service runs
`ck upgrade --finish` and checks again. It skips this work while an update
runs and on the check directly after an update, so Undo has the first chance
to take the install lock. If the work is still pending then, the service
schedules a check after a minute instead of ten. It waits at least an hour
after a failed attempt before trying again, including when `ck` is too old
to know the command. The service never acts on a row marked for Setup.

`--finish` uses the signed list and only the Chrome extension archive that
matches the installed Cerebellum program. It takes the install lock without
waiting, and neither replaces nor restarts programs. A folder of the extension
that has no receipt, or differs from it, is moved aside to
`cerebellum-extension.kept-<time>-<n>` beside it and never deleted. It does not record an update run. Before replacing an
owned extension, it keeps the earlier tree in the open undo window if that
window would put back its program and did not already save the tree. It
leaves the live tree alone if saving the earlier tree runs out of space.

The command writes one JSON line with `result: "nothing_to_do"`, `"busy"`,
`"finished"` with `changed` (whether the extension tree changed) and an
optional `warning`, or `"failed"` with `error`. Only `"failed"` exits nonzero (1).

### Old programs that the service deletes

An update keeps the programs that it replaced, and copies of the databases that
it changed, so that it can be undone until the new version has run well for a
day. With every update check, also one that failed or found nothing, the service
runs `ck upgrade --clean-up`, which deletes the copies that have become useless.
It has its own argument because `--check` changes nothing in the installation.

Each run looks at the health of the modules that the update changed. The time
between two looks counts for a module if both found it healthy, and at most ten
minutes of it, so time asleep or switched off doesn't count. The copies go once
every one of these modules has 24 hours. For a module that is off, or that didn't
work before the update either, they go a week after the update, if the service was
seen running for 24 hours since then. While a module that worked before isn't well,
they stay for 30 days at most, because an undo may be what helps. `ck upgrade` and
`ck doctor` look, too.

A module that runs, is `degraded` and has a `summary` for the person counts as
healthy here, as it does for `ck upgrade`, unless the catalog says it is no longer
ready. Newly not-ready modules do not count toward the healthy day and can keep
the copies for up to 30 days. `update.json` notes modules that didn't work before
the update in `down_before` and modules that ran but were not ready in
`not_ready_before`. If the earlier state is unknown, cleanup treats the module as
one that may have worked. `ck doctor` doesn't advise an undo based on an unknown
earlier state.

The clean-up takes `installer.lock` without waiting. While a setup, an update or
an undo has it, or while a transaction is unfinished, it does nothing. An update
that hasn't finished or is being undone keeps its copies. A file that Windows
can't delete because it is open stays for the next run. The command prints
nothing; what it deleted is in a log in setup's log folder, one line for each
update.

## Update runs

Every applying `ck upgrade` is a run with a file of its own,
`updates/<run id>.jsonl` in the installation folder, with one flushed JSON line
per event. The folder and its files belong to their owner alone. The process that
updates holds an exclusive lock on its file until it ends, however it ends, so
nobody has to clean up after a run that was cut off. Two starts at the same time
take turns on `updates/.lock`; the second one finds the first one's run and
follows it. The five newest files are kept.

`ck upgrade --stream` starts that process apart from its own, so that it doesn't
end with the program that called it: in a session of its own on macOS and Linux,
in a systemd scope of its own on Linux, and on Windows outside the caller's job
object, which ends all its processes together. If that job object forbids its
processes to leave, the update doesn't start. On macOS the process also answers
for itself when the system asks about privacy permissions, not in the name of the
calling app.
This process asks the service for "Verify it's you" itself, on its own
connection, because the approval belongs to the connection.

A streamed run refuses a plan that isn't the current one before it changes
anything. It also downloads and verifies everything before the first change. The
file never contains a secret, an environment value or the query of a URL.

The backup shows its size before copying. A terminal shows the bytes saved
and the part being copied, when known. A pipe gets only the start and a line
with the size and time when the backup is ready. In the run file, `backup`
phase lines carry `done_bytes` and `total_bytes`, and `component` when known.
The final backup line also carries `elapsed_ms`. The total stays fixed even
if a file grows, and the run writes progress at most once a second between
the first and last lines. Readers that do not use these members can show the
phase as before. See the [recorded run](../vectors/ck-upgrade-run-v1/updated.jsonl).

If the run replaces `ck`, it names any newer release of an installed part that
the running `ck` does not recognize. It asks you to run `ck upgrade` again.
The new `ck` checks for the part like any other update. Nothing starts a second
run for you.

The install journal of an update records the digest of its plan. As long as a
journal is unfinished and nobody holds `installer.lock`, commands that only look
answer `recovery_needed` and change nothing. This includes `ck upgrade --check`,
which gives the same reason as the app and does not report available updates.
The next applying command finishes or undoes the transaction.

An update can also stop between two parts. Then no journal is open, every part is
complete, and only the record for `ck upgrade --undo` is unfinished. The next
applying `ck upgrade` completes that record, under `installer.lock` and only if
the process that wrote it is proven gone by its id and start time. The record
keeps its copies and gets a day of its own, so undoing the newer update and then
this one leads back to the start. A half-finished undo still refuses, and so does
an unfinished record that a placement script wrote with `--record-begin`: it has
no install journal that could tell whether its last step was completed. The [stream](ck-json.md#updates) and the
[review](ck-json.md#ckupgradev1) describe what the app reads.

## Upgrade ordering and target restarts

If the update would replace the CortexKit service definition, `ck upgrade`
checks for edits to that definition before asking for approval or downloading
update files. It names the edited file and stops without changing it. An update
that only replaces a module does not check the definition. The installer checks
again before writing the definition, in case somebody edited it since the plan.

`ck upgrade` discovers installed targets, reads binary `--version` output and
daemon catalog build information, compares them with the applicable latest
release data, and produces an ordered plan. Magic Context (`ck-mc`) is an
upgrade target on the targets that have its archive; its releases are build
trains, so its version is compared as a train id rather than a number.

For every selected non-self target, the executor verifies the archive SHA-256,
journals the previous and candidate files, places and warm-executes the
candidate, and verifies the resulting process identity, destination, health,
and version. If that fails, the update can go back at once: `ck` restores the
previous files and verifies the previous live build before it closes the
transaction. If the new version may have updated its databases and nothing has a
copy, it stays, whoever would like to go back: nobody is asked about a rollback
then, and one sentence says why. A streamed run has nobody to ask. It rolls back in
every other case. If the person doesn't approve the rest after the service has
restarted, it restores the part whose new version was placed and not started yet.

A new version that doesn't work and stays is committed: a later command could
decide nothing else about it, and `ck upgrade --undo` can still take the update
back. Only when the service hasn't said whether its new version took over does the
transaction stay open for the next `ck upgrade`.

**Recovery goes forward. Only the running update itself, or the person with
`ck upgrade --undo`, takes the update of a module back.** An update that was cut off
can lie there for days, and the service starts modules from their places
meanwhile, because it keeps the switch of a module in memory only. So the next
command can't know what the new version has done with the data. These rules follow:

- Before the first new program of a module is placed, everything that recovery
  needs lies ready beside the programs. `ck` then writes `keep-new` into the install
  journal, with the ownership record for the new files.
- Recovery that finds `keep-new` places the remaining files, publishes the ownership
  record, starts the new version if the module isn't switched off, and commits
  whether or not that version works. It never touches a database. What the update
  did after the record is put back, so that the record and the files agree. A record
  from before everything was placed has no archive digest for the part, so the next
  update does the part once more.
- An update that goes back stops the module, gets all its databases ready beside
  their places and checks them, and exchanges the database files. Then it puts the
  main program back, then the helper programs, and starts the module. While the new
  main program is at its place, a cut-off is still recovered forward, and the new
  version reads the older data as in any update. Once the old one is back, recovery
  only completes the programs. A cut-off in the milliseconds between two renames
  leaves some databases as they were before the update and some as the new version
  had them.
- If the module was off or the service is stopped, files are exchanged and nothing
  is started or asked.
- If recovery can't finish, for example because an older `ck` was cut off before it
  wrote the ownership record, it changes nothing, and says so.

A journal without `keep-new`, as an older `ck` wrote it, is recovered as before, and
so is one of the service, of `ck` itself or of a setup: complete transactions are
finished, others are undone.

Before `ck upgrade` starts changing the installation, it tries to start a
detached keeper. Once the update process ends, the keeper uses the same recovery
rules to put CortexKit in order and get it running again. It does not continue
the update or ask for approval. If another command still has the install lock
after a short wait, or recovery needs a person, the keeper leaves recovery to
that command or the next one. The run record still says the interrupted update
needs to be started again to finish it. This keeper is for `ck upgrade` only;
rerun `ck setup` to recover an interrupted Setup.

Before anything changes, `ck` usually makes a checked SQLite backup of each
database whose format will change. It stops the module before placing its new
program ([`supervisor.stop_for_update`](control-plane.md), or
`supervisor.set_enabled` on a service without it). If the module can leave helper
programs running that write its data, `ck` also needs proof that they ended and
does not make the first copy. `ck` waits for the end as long as for a restart,
and longer while the module finishes its work.

Once the writers have ended, `ck` copies the database files into a private folder.
It clones them on filesystems that support cloning, and copies them directly
otherwise. The SQLite write-ahead log (`-wal`) and any rollback journal
(`-journal`) are copied with the main file, never the shared-memory file (`-shm`).
If the module doesn't end or its files can't be copied, its old program stays.
If the service cannot observe the module, `ck` instead uses SQLite to make a
second checked copy before placement, without assuming the writers have stopped.

When SQLite reports damage during the first checked backup, `ck` notes the
store in the update record and takes the raw copy when the writers have ended.
It selects that copy before starting the new program. Undo verifies the saved
bytes, not SQLite integrity, and puts back the main file and exactly the logs
that were saved. An older `ck` refuses to restore this kind of copy. If `ck`
cannot confirm that the writers have ended, that part keeps its old version
and the other parts go on.

After the new program is started, `ck` opens the private copy, brings the log into
the database, checks it, and flushes it to disk. Only then does the undo record use
it. The earlier copy stays until that point, unless an ordinary file copy would
run out of space with both copies present. In that case `ck` makes room by
deleting the earlier one first. If checking the newer copy fails, the update
doesn't fail: it says which earlier copy undo can use, or that it has none. If
the command is interrupted, recovery discards the unchecked copy and says the
same. Undo waits for a live copy to finish; if the install transaction is still
unfinished, it asks the person to run upgrade to recover the install first.

The folder of the data is looked up again for the second copy, because a module can
make its first database after the backup was taken. If two folders have data and
nothing says which one counts, the module keeps its old version. If there is no data
anywhere, there is nothing to copy, and the module is updated like one without a
copy. Right before the new program is placed, `ck` looks once more whether the module
is still stopped. If somebody has started it, it is stopped and copied once more. The
second time it keeps its old version.

The install journal says before every such stop that it is the update's
(`update-stop`). Recovery starts those modules again, and leaves a module off that
the person switched off. If the service answers that it has changed nothing, the
person was faster, and the journal says that instead. If the answer gets lost, the
stop counts as the update's, because the module was on right before. Before an undo
stops anything, the journal keeps which modules stay off (`undo-plan`), so that a
command that goes on with it doesn't take the undo's own stop for the person's.

A rollback never deletes the present database. It keeps it in the update's folder
under `windows/`, in `aside/back-<change>/<attempt>/`. SQLite first brings the log
(`-wal`) into the file. If it can't, because the database is damaged, the log is kept
beside it. No old log ever lies beside a database that was put back. An undo moves a
database that was missing when the backup was taken to
`aside/new-<change>/<attempt>/`. These folders stay even if a rollback left nothing
else of the update. After a complete undo, `ck` deletes the copies in `saved/`, and
its last sentence names `aside/` and whose data is there. An undo that isn't complete
deletes nothing.

A part whose new version doesn't work goes back by itself, in a terminal as in an
app's update. Only the full-screen `ck` asks first. The new version stays when it may
have changed data that the update has no copy of.

Before anything changes, `ck upgrade` and `ck upgrade --undo` ask the service manager
whether the service runs. Without an answer they stop and say what helps: a
missing answer doesn't mean that the person stopped CortexKit. On Linux, `ck` sets `XDG_RUNTIME_DIR` to `/run/user/<uid>` for
`systemctl` and `loginctl` if it is missing, `HOME` is the account's own, and the folder
exists and belongs to the account. cron, `su - <user>` and `sudo -u <user>` need that.

A download waits 30 seconds for a connection and 60 seconds for the next byte, and is
tried again three times. It has no limit as a whole. When it stands still, the person
reads "The download stands still. Trying again." An app's run writes that sentence as a
`notice`.

The command prints evidence for each completed stage.

With settings protection on, the daemon starts only programs that it accepts. So
after the downloads, and before anything is backed up, stopped or replaced, `ck`
keeps the new release list beside the current one and asks the daemon about
every new program
([`config.program_check`](control-plane.md#checking-new-program-files)). A
module whose new program would be refused keeps running its old version, and the
other targets proceed. The exit status stays 0, and every form of output names
the module.

- The message bus server can only be upgraded together with the daemon. If its
  new program would be refused, all of CortexKit's own programs stay as they are,
  and so do modules that need the new daemon.
- Once a new daemon runs, `ck` asks it again about the modules that are still to
  come, because a new daemon can accept what the old one didn't. An old daemon
  that doesn't know the question changes nothing; `ck` then goes on without it.
- When the daemon doesn't answer, for example because the person stopped
  CortexKit, `ck` compares the new programs itself with the settings and programs
  that the person approved (`approved.json` in the config store) and with the
  kept release lists, as an undo does.

The ladder runs the daemon first, then the modules, then `ck`. A module built
against a newer wire crate can send a HELLO that an older daemon refuses (the
manifest diet dropped fields a pre-0.17.20 daemon required), so a module
replaced ahead of the daemon would restart into a registration refusal and the
ladder would stop before the daemon that accepts it was touched. The reverse
is safe because the daemon parses older manifests leniently; that premise is
pinned by a test that registers a pre-diet manifest against the current daemon,
so the ordering fails loudly if the premise ever moves.

The floor a module declares (`requires_core`) is enforced by the planner,
never by the executor:

- `ck upgrade` compares each module's `requires_core` with the **CortexKit
  version the plan will leave running** — the index's CortexKit release when
  CortexKit is in the plan, the installed daemon otherwise. A module whose
  floor is above that is not upgraded; the plan carries a `Refusal` naming
  the module, its floor, and the CortexKit version that falls short, and every
  other target proceeds. Daemon-first ordering already covers the common
  case (CortexKit and the module bump together); the check exists for the case
  the order cannot fix, an index whose CortexKit release is behind a module's floor.
- `ck setup <module>` compares `requires_core` with the **installed CortexKit**
  version (`"${XDG_DATA_HOME:-$HOME/.local/share}/cortexkit/bin/ck-subc" --version`; the catalog build when the daemon is live).
  Below the floor, setup [updates the installation
  first](#an-older-installation-is-updated-first) and says so before, because it must
  not silently replace the daemon to satisfy a module. If an update wouldn't help, it
  refuses before downloading anything: "needs CortexKit X or later; CortexKit Y is
  installed. Run `ck upgrade` first." When setup installs
  CortexKit from the index, it compares the module's floor with that
  indexed CortexKit version instead.
- Comparison is numeric on `MAJOR.MINOR.PATCH`; a `requires_core` that does
  not parse is a refusal of that module naming the malformed value (the
  ingester should have refused it; `ck` does not guess).

Restart semantics are target-specific:

- The daemon restarts through its platform service manager, with a 30-second
  drain and service-manager initiation acknowledgement. It does not use the
  module restart path.
- Supervised modules, including CortexKit setup's `subc-mcp`, restart through
  `supervisor.restart`, with initiation
  acknowledgement and completion polling; their clients absorb the transition
  through retry patience. The restart names no drain limit, so the module's own
  applies: 30 seconds by default, or 10 minutes for a module that declares
  `accepting-drain/v1` and finishes its running work first. When such a module
  takes longer than 5 seconds, setup and upgrade say so once, for example "Model
  Runner finishes the work it's doing before it restarts. This can take up to 10
  minutes." Setup's stream carries that sentence as an ordinary `notice`. A module absent from the supervisor roster keeps its
  binary upgrade and post-verification, but reports that its restart was omitted.
  Upgrade does not add a separate process-start path for unsupervised modules.
  The `ck-bus` target upgrades after the daemon and restarts as `ckbus` when
  supervised.
- Completion polling waits up to 180 seconds for a restarted target to be live
  and healthy. For a module, the 180 seconds start again for as long as the
  daemon reports its old process as `draining`, so the drain doesn't use up the
  time for the module's own startup (`aft` reports healthy only after warming
  its roots, which has taken over a minute on a loaded host). A budget equal to the drain alone refused restarts that succeeded
  seconds later.
- `ck upgrade` also waits, within the same time, until the module is ready, and
  looks once more at the end of its update. It reads `ready` and `not_ready` of the
  module's `catalog.list` entry, because a module that declares `ready: false`
  answers its health check with `ok` while it opens its store. An entry without
  `ready` counts as ready, and a module without an entry, such as one with
  `protocol: "none"`, is judged by its health alone. What then counts:

  | Health | `not_ready.reason` | Result |
  | --- | --- | --- |
  | `ok` | `declared_not_ready`, or none | The update of this module fails when the time is over. |
  | `ok` | Any other, such as `required_capability_unprovided` | The module itself is ready, so it counts as updated after 60 seconds. The update names the module that is missing, and does so again at its end if it's still missing then. |
  | `degraded` with a `summary` | Any | Counts as updated after 60 seconds, and the update repeats the summary. |
  | `failing` with verified database damage | Any | Counts as updated after 20 seconds, and the update repeats the module's advice. |
  | As before the update | As before the update | Counts as updated after 20 seconds. |

 A checked backup can prove that a declared database was already damaged.
 Without a copy, `ck` checks a database declared by either release only when
 the new program first says `failing` and reports the `database_damaged`
 cause. This check is read-only and includes the WAL. Busy, missing, or
 unreadable files do not prove damage. A healthy module gets no extra check.

  A module that didn't run before the update never fails it. If it says `ok` and
  isn't ready when the time is over, it is reported as not working properly, as
  before.
- A failed or partly finished `ck upgrade` looks at every part that ran before
  it. That happens after the old versions are back. A part gets time to come up:
  its own stop limit plus 35 seconds while it is `draining` or `restarting`, 60
  seconds for a start, and 20 seconds when it has ended, but all parts together
  no more than two minutes. The update then names the parts that are still off
  and what helps: `ck stack restart`, or `ck doctor` if their programs ended by
  themselves, because they would do so again. In the stream this is a `notice`
  that names no command, because apps show it. A part that was off before the update isn't named here, nor is one
  that waits for a decision about this computer. If the service doesn't answer,
  no part is named. `ck upgrade` never restarts CortexKit for this by itself,
  because a restart ends running turns.
- `ck` self-update has no runtime restart. It is always the final selected
  target, after the daemon and all modules have completed, so its failure
  cannot undo or strand their completed sequence.

Upgrade undo stops the managed stack before replacing its stores; processes
outside the managed stack must not write to those stores during undo.

On Unix, self-update atomically publishes the replacement while the running
process retains its previous inode. On Windows it moves the mapped `ck.exe`
into private journal staging before publishing the replacement. Both moves are
durable and do not overwrite their destination. If Windows setup or upgrade is
interrupted between those moves and `ck` is missing, the verified installer
helper can recover it. A committed backup still in use is cleaned up on a
later applying run.

### Message bus during upgrade

When `ck-auth` is installed, the plan places the shared bus configuration
operation immediately after the message-key grants, before any `ck`
self-update and after placement of a missing `ck-bus` companion. The operation
targets `ck-bus` and is reported as `message bus`. It runs outside any binary
upgrade transaction and uses its own transaction for module entry changes.

If that stage fails, upgrade records `failed: <reason>` under `message bus`
and continues through the remaining stages, including a planned `ck`
self-update. It neither aborts the upgrade transaction nor offers rollback
for the bus failure. It exits non-zero, reports the bus error with
`run ck setup to retry`, and also reports any later stage failure. Bus entries
already committed are not rolled back when a later stage fails.

Upgrade runs the same hub and registry step when no hub is configured and no
other computer is in Callosum's roster, in any state. Phones and desktop apps do not count as paired
computers. On a lone self hub, upgrade only confirms the shared registry is enabled;
otherwise it leaves existing fleets alone. A hub step that cannot finish is
reported separately from a failed local bus stage.

Without an installed vault, upgrade does not install one or run the bus
operation. It upgrades the installed targets and prints
`the vault and message bus are not installed yet; run ck setup`.

## Release lanes

The subconscious Windows release lane is in this repository’s alpha scope.
AFT release-lane work is cross-repository and belongs to the AFT owner; no
installer change may implement it here. Until that lane publishes the required
supported-target archive and matching sidecar, an AFT selection on an otherwise
supported target fails with the **release-incomplete** refusal.

Magic Context publishes prereleases with a build train ID instead of a numeric
version. When the release index lists the archive for the target, setup and
upgrade use `ck-mc` on macOS and Linux and `ck-mc.exe` on Windows.

The macOS release lane uses a Developer ID Application identity, App Store
Connect API-key authentication, one identity for every binary in an archive,
and `notarytool submit --wait`. It hard-fails if only an Apple Development
identity is available. Staple-pending is the documented degradation; ad-hoc
development identities never enter the release path.

A release tag builds nothing. It publishes the files of an earlier candidate run, so the
published files are the ones that were tested. See [`core-release.md`](core-release.md).

## Verification requirements

Tests must prove observable effects and preserved state, not only success
messages. At minimum they cover the fixed target tuples; refusals when a target
is unsupported or its release archive is missing; installer handover to setup
and idempotence; dry-run read-only behavior
and plan equivalence; all per-user runtime registrations with immediate
liveness; manifest-limited uninstall and self-update ownership; explicit AFT
conversion; Magic Context precedence, two tiers, foreign and torn state, `SQLITE_BUSY`,
  and Windows release availability; the bare-`ck` 800 ms budget; the 10-second
per-target `--check` bound; target-specific restart behavior; upgrade ordering;
and both self-update replacement lifecycles.

Before a release, ShellCheck, PSScriptAnalyzer and Rust `clippy -D warnings`
must pass, and the release inventory gate
(`scripts/checks/ck-alpha-release-inventory.sh`) must succeed.

## Non-goals

- Automatic AFT detection in alpha.
- Automatic updates, daemon-triggered update checks, OS notifications, and GUI
  installer work.
- An elevated Windows service, MSI, winget, Homebrew formula, or Linux distro
  package in alpha.
- Cloudflare mirror-route deployment in this installer implementation.
- New daemon RPCs or module wire-protocol changes.
