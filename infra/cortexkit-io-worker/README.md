# cortexkit.io worker

Serves the install script mirror and the signed release index at the
`cortexkit.io` apex. Worker name stays `ck-install` so the deployed worker
and its custom domain are unchanged.

Do not deploy from this checkout; the operator deploys.

The component table in `src/components.ts` accepts an optional `withheldReleases`
map from exact release tags to one-line reasons. Use it to keep a known unsuitable
release out of the public index without blocking future releases: rebuilds log
each skipped tag and reason, choose from the remaining releases, and omit a
component entirely when none remain. Withheld releases are also ineligible as
last-known-good fallback entries when ingestion fails.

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
while webhook and cron requests use a 30-second debounce.

## Release index health

`GET /releases/v1/health` is public and read-only. It returns JSON cached for up
to 60 seconds. `HEAD` returns the same status and headers without a body.

- `generated_at`: UTC timestamp of the last index publication confirmed by the
  coordinator, or `null` if none has been confirmed since health tracking began.
- `last_attempt_at` and `last_result`: start time in UTC and result (`ok` or
  `failed`) of the latest completed rebuild. Both are `null` before any attempt
  finishes; an in-progress rebuild does not replace the previous result.
- `code`: present only when `last_result` is `failed`; one of `signing_failed`,
  `storage_failed`, or `other`. No raw error details are published.
- `stale`: `true` if `generated_at` is unknown or more than 25 hours old: the
  daily rebuild interval plus an hour for a late rebuild.

A refused component or asset does not by itself fail the index rebuild and is
not shown here. Use the authenticated `/releases/v1/status` and
`/releases/v1/refusals.json` routes for diagnostics.
