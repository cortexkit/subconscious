# cortexkit.io worker

Serves the install script mirror and the signed release index at the
`cortexkit.io` apex. Worker name stays `ck-install` so the deployed worker
and its custom domain are unchanged.

Do not deploy from this checkout; the operator deploys.

`/privacy`, `/terms` and `/support` are the files in `src/pages/`. A change of the privacy
policy or the terms needs the operator's approval of the text and a new date on the page.

The component table in `src/components.ts` accepts an optional `withheldReleases`
map from exact release tags to one-line reasons. Use it to keep a known unsuitable
release out of the public index without blocking future releases: rebuilds log
each skipped tag and reason, choose from the remaining releases, and omit a
component entirely when none remain. Withheld releases are also ineligible as
last-known-good fallback entries when ingestion fails.

## Programs

`executable_sha256` is the checksum of the program inside an archive, and the
CortexKit service recognises our programs by it. The program lies at the root of
the archive. On macOS it can also lie in the archive's only app, at
`<Name>.app/Contents/MacOS/<program>`, where the name has only letters and
single spaces and nothing else lies beside the app. `src/module-apps.json` is the
closed list of the modules' programs that can come in an app; every other helper
stays a plain program. A release with an app but without its program there, or
with an app around a program that isn't on the list, is refused with `program_missing`, because neither the
service nor setup would accept it.

## Copies of the archives

GitHub serves a file at about 1 MB/s to some places, so the worker copies every archive that it
lists into the R2 bucket `cortexkit-release-files` (`src/files.ts`) and serves it at
`/releases/v1/files/<sha256>/<file name>`. The bucket compares the checksum while it stores a file.
The deployed setting `LIST_OWN_FILES = "1"` names that address as `url` and GitHub's as `source_url`. A file that
isn't copied yet is listed with GitHub's address, so a release never waits for its copy, and a copy
that is missing is answered with a redirect to the GitHub address in the list. Copies are deleted 45
days after a list last named them. To go back to GitHub's files, set `LIST_OWN_FILES` to `"0"` and
deploy; the next rebuild writes the list.

`GET` and `HEAD /download/<name>` redirect to the Alfonso Setup copy for the release in the
public list, or to GitHub's latest download when a copy is unavailable. The supported ZIP names
are `alfonso-setup-darwin-arm64.zip` and `alfonso-setup-{linux,windows}-{arm64,x64}.zip`.
These installers stay out of the signed index. Before publishing, the worker copies them with the
download budget remaining after the listed archives and keeps them under the same 45-day rule.

## Release floors

A release can set a top-level `min_version` in its `release-manifest.json`.
The worker signs that floor in the component entry if it is valid SemVer and
does not exceed the release's version. An invalid or incomparable floor is
logged and recorded in KV; the release still publishes without the floor.
Set the intended floor on every release: lowering or omitting it re-admits
older releases. A newly ingested release never inherits its predecessor's floor.

## Secrets

```bash
wrangler secret put GITHUB_WEBHOOK_SECRET
wrangler secret put ADMIN_TOKEN
wrangler secret put RELEASE_INDEX_SIGNING_KEY
wrangler secret put GITHUB_APP_ID
wrangler secret put GITHUB_APP_INSTALLATION_ID
wrangler secret put GITHUB_APP_PRIVATE_KEY
```

| Secret | Source |
| --- | --- |
| `GITHUB_WEBHOOK_SECRET` | The secret configured on the org webhook below. The operator keeps a copy in the vault record `cortexkit:release-index-github-webhook-secret-local:1`. |
| `ADMIN_TOKEN` | Operator-chosen bearer for `/releases/v1/reingest`, `/releases/v1/status`, and `/releases/v1/refusals.json`. |
| `RELEASE_INDEX_SIGNING_KEY` | PKCS#8 Ed25519 PEM from the claustrum vault record `cortexkit:release-index-signing-local:1:ed25519-pem`. The record is marked this-computer-only, so vault sync never copies it to another computer. |
| `GITHUB_APP_ID` | GitHub App `cortexkit-ci` (4124360). |
| `GITHUB_APP_INSTALLATION_ID` | Org installation 142118098. |
| `GITHUB_APP_PRIVATE_KEY` | PKCS#8 or PKCS#1 RSA PEM of the `cortexkit-ci` App's private key. The key is kept only as this Worker secret; no vault record holds a copy, so rotating it means generating a new key on the App and putting it here. |

A PAT is a long-lived user credential in a Worker secret. The App installation
token is org-owned, short-lived, and scoped by the installation.

## KV

```bash
wrangler kv namespace create RELEASE_INDEX
```

Put the returned id in `wrangler.toml` under the `RELEASE_INDEX` binding.

## Durable Object migration

The release-index coordinator is a Durable Object. The first deploy after this
change must use `wrangler deploy` so Wrangler applies its `new_classes`
migration; do not deploy from this checkout.

## Org webhook

Create an organization webhook on `cortexkit`:

- Payload URL: `https://cortexkit.io/webhooks/github`
- Content type: `application/json`
- Secret: the same value as `GITHUB_WEBHOOK_SECRET`
- SSL verification: enabled
- Events: **Let me select individual events** → **Releases** (`published`, `edited`, `deleted`)
- Active: yes

## Cron

Daily rebuild at `0 4 * * *` (04:00 UTC), in addition to the webhook and
`POST /releases/v1/reingest` (`Authorization: Bearer <ADMIN_TOKEN>`). All three
sources queue the same single-flight coordinator; reingest starts immediately,
while a webhook or cron request waits 30 seconds, so that a burst makes one
rebuild. A later request never postpones a rebuild that is already planned.

## Publishing several components together

A rebuild publishes after each of its runs, so while a large release is being
checked, the public list has only a part of it. A new CortexKit whose vault isn't
listed yet can't be installed. To publish everything at once:

1. `npx wrangler deploy --var HOLD_LIST:1`. From then on a rebuild makes and
   signs the next list and leaves the public one as it is. `/releases/v1/health`
   says `"held": true`.
2. Publish the releases. The webhook starts the rebuilds. `refusals.json` names
   what the next list lacks.
3. Install from the next list: `CK_RELEASE_INDEX_URL=https://cortexkit.io/releases/v1/next/index.json`.
   It answers only while the list is held, and it has the real signature.
4. `npx wrangler deploy`, then `POST /releases/v1/reingest`. Every archive is
   remembered, so one run publishes the whole list.

To let one release wait on the next list while the others go public, add
`--var NEXT_ONLY:prefrontal=v0.1.14` (several with commas) to every deploy until it
may go, too. The public list then keeps that component's version before. A value
that names no component stops the rebuild, and the list stays as it is.

## Incremental rebuilds

A verified ZIP is stored in the coordinator's Durable Object storage before the
next ZIP starts. Its cache identity includes the ZIP's GitHub asset id,
`updated_at`, size, optional digest and URL, the same sidecar metadata, and a
SHA-256 of the exact sidecar contents. Missing replacement metadata disables
reuse. A remembered result contains the archive SHA-256, byte count and optional
executable SHA-256. Release listing, manifests, sidecars, checksum parsing,
withholding, manifest validation and core-floor checks still run every time.

Archive bytes are hashed as a stream. The ZIP directory and executable member
use authenticated HTTP range requests, so the whole ZIP is never buffered; a
missing or unsupported member only omits the optional executable digest. The
programs in `src/programs.json` are the exception: the CortexKit service
recognises the Alfonso app by that digest alone, so a release whose archive lacks
it, on any system, is refused as `program_missing` or `program_unreadable`.
Independent sidecar reads within one component run at most six at a time, the
runtime's documented simultaneous connection limit; archives stay sequential.

The 20-second and 256 MiB limits gate only whether another new archive may
start. Listing releases, reading remembered results, manifests and sidecars,
and applying policy checks continue through every component even after either
limit. The first new archive may always start, even after 20 seconds, if it is
at most GitHub's 2 GiB file limit. Once a first archive starts after the time
limit or above the byte limit, subsequent new archives wait for the one-second
continuation. Later components are still examined in the current run. An
archive over 2 GiB is refused by name.

A continuation is requested only when at least one new archive was durably
verified and at least one was deferred, so each continuation has less new work.
Leftovers with no durable progress return `rebuild_no_progress` and use the
ordinary bounded failure retries instead. A component with a deferred archive
keeps its previous entry only if it is neither withheld nor incompatible with
the core selected by this run; other components still publish their results.

A run can contain one archive of up to 2 GiB, or smaller archives up to its
ordinary byte budget. Streamed SHA-256 of 2 GiB in one-megabyte chunks took
1.11 seconds in the Workers test runtime; downloads and executable decompression
are additional. That measurement is far below the 300,000 ms CPU limit and
Cloudflare's 15-minute wall-clock limit for one alarm invocation.

The pending request remains durable until a terminal outcome. Termination or a
failed attempt is retried at most five times with a 30-second pause doubling to
a 15-minute cap; the daily cron resets that retry budget. With every ZIP
remembered, a rebuild makes no ZIP or ZIP-range requests and transfers no
archive bytes. For 25 components with five archives each, it makes 25
release-list fetches and 125 sidecar fetches (150 total), plus at most 25
manifest fetches and one installation-token fetch (176 total), assuming one
release page per component. The seven KV operations bring that path to at most
183 counted subrequests before redirects. [Cloudflare's limits](https://developers.cloudflare.com/workers/platform/limits/#subrequests)
are 50 subrequests per invocation on Workers Free and 10,000 by default on
Workers Paid, configurable up to 10 million; each redirect counts separately.

## Candidate list

`scripts/candidate-list.ts` makes the list that this Worker would serve if the
packages in some local folders were already released, so that they can be
installed and tested before anything is public. It runs `src/rebuild.ts` itself
and only answers its GitHub requests from the folders. A package that the Worker
would refuse is therefore an error here. It needs Node 24 and no `npm ci`.

```json
{
  "base_url": "http://<address of this computer>:8765",
  "public_key": "<base64 of the expected key's 32 bytes; optional>",
  "core": { "folder": "~/candidate", "tag": "subc-core-v0.3.0" },
  "aft": { "folder": "../aft/release", "tag": "v0.1.0" }
}
```

Every other key is a component id of `src/components.ts` with the folder of its
release files and the tag that the release will have. Relative folders start at
the config file. Files are also taken from subfolders; two files with one name
are refused, because a release has no folders. A component that isn't named isn't
in the list. `alfonso-desktop` is accepted even while
`ALFONSO_DESKTOP_RELEASE_PUBLISHED` is `false`.

```sh
<command that prints the signing key> | node scripts/candidate-list.ts build config.json out
node scripts/candidate-list.ts serve out --host <address of this computer> --port 8765
```

`build` takes the PKCS#8 Ed25519 PEM only from standard input and prints its
public key. It exits with 1 and writes nothing if a component is refused or
missing, or if a `.zip` file isn't in the list. Otherwise it writes `index.json`,
`index.json.sig` and `files.json`, which names the local file and SHA-256 behind
each archive's address. The archives aren't copied.

`serve` first compares every archive with its SHA-256 and refuses to start if one
changed. `/loopback/index.json` and `/loopback/index.json.sig` are the same list
with `http://127.0.0.1:<port>` in every address, for a computer that reaches this
one through a forwarder on its own loopback address.

`npm test` also runs the tool's tests, with Node's own test runner.

## Release index health

`GET /releases/v1/health` is public and read-only. It returns JSON cached for up
to 60 seconds. `HEAD` returns the same status and headers without a body.

- `generated_at`: UTC timestamp of the last index publication confirmed by the
  coordinator, or `null` if none has been confirmed since health tracking began.
- `last_attempt_at` and `last_result`: start time in UTC and result (`ok`,
  `failed`, or `interrupted`) of the latest completed rebuild. `interrupted`
  means the coordinator found a durable attempt whose executor did not finish.
  Both are `null` before any attempt finishes; an in-progress rebuild does not
  replace the previous result.
- `code`: present only when `last_result` is `failed`; one of `signing_failed`,
  `storage_failed`, or `other`. No raw error details are published.
- `stale`: `true` if `generated_at` is unknown or more than 25 hours old: the
  daily rebuild interval plus an hour for a late rebuild.

A refused component or asset does not by itself fail the index rebuild and is
not shown here. Use the authenticated `/releases/v1/status` and
`/releases/v1/refusals.json` routes for diagnostics.
