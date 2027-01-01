# Update check and watch v1 samples

These are Linux x86_64 recordings of [`ck.upgrade.check/v1`](../../docs/ck-json.md#ckupgradecheckv1)
and the daemon's [`updates.status` and `updates.watch`](../../docs/control-plane.md#update-checks)
control operations.

| File | What it shows |
| --- | --- |
| `ck-service-and-module.json` | A module update with a release notes link from the signed index and a service update without a link. |
| `ck-mixed.json` | Update rows beside an unmanaged program at an uninstalled component's destination. Desktop is installed and current. |
| `ck-index-stale.json` | The same installation after a successful report, with a stale signed index. App and unmanaged observations are unchanged. |
| `ck-ownership-refused.json` | An unowned companion blocks the check before it fetches the index. |
| `ck-service-not-installed-by-setup.json` | The signed list would replace the hand-built service. The check refuses before fetching any archives, with `retry: false`. |
| `ck-held.json` | Basal is wholly held. Claustrum has both an update row and a held entry. |
| `ck-current.json` | The installation, including Desktop, is current. No rows, but a digest is present. |
| `ck-chrome-extension-pending.json` | Cerebellum's program is current, but the Chrome extension is missing. `updates` is empty and `still_to_do` marks it for CortexKit to finish. |
| `ck-app-update.json` | A new version of the desktop app is listed. Its row finishes with `app_restart`. |
| `ck-app-waiting.json` | That version was downloaded and waits until the app is closed: `app.staged`, `app.restart_needed` and `app_placement`. The app has no row any more. |
| `ck-app-waiting-app_running.json` | The same while the app is open: `app_placement.reason` is `app_running`. |
| `ck-app-waiting-app_state_unknown.json` | The same while nobody can tell whether the app is open, here because a link is in the place of its lock. |
| `ck-app-place-failed.json` | The same after putting it in place failed. It still waits. |
| `ck-app-placed.json` | The new version is installed, and `app_placement` says so. |
| `ck-plan-digest.json`, `ck-plan-preimage.json` | A Plexus program update also refreshes the current catalog. `to` is `2.0.0`, not the index release tag `plexus-v2.0.0`. The preimage is RFC 8785 JSON without a trailing newline; its SHA-256 is the report's `plan_digest`. |
| `ck-changelogs.json`, `daemon-changelogs.json` | Paired report and status examples checked by the daemon: two versions of notes for Core, incomplete history for another component, a shared Core reference, and a row without notes. |
| `notes-from-releases.json` | GitHub release bodies and their expected Markdown notes, checked by the release-list worker. |
| `daemon-pending.json` | The `updates.status` response to `refresh: true` before the first check starts. |
| `daemon-app-waiting.json` | The `updates.status` response after a check with `ck-app-waiting.json`. It repeats the report's `app_placement`. |
| `daemon-update-worse.json` | The `updates.status` response with a finished run whose `apply.worse` names Model Runner. |
| `daemon-watch.jsonl` | Opening snapshot, four queued changes, terminal `updates_watch_lagged`, and a fresh opening on a new correlation id. |

The CLI recorder runs the real test-support `ck` with a fixed clock
(`CK_TEST_UPGRADE_NOW_MS=1000000000`), installer inventory, supervised roster,
and empty catalog. It serves fixed fresh and stale index bodies signed with
the test-only Ed25519 seed `42` repeated 32 times. The archive URLs in the signed bytes are
fixed and are not fetched. The recorder replaces the temporary inventory data
directory with `<DATA_ROOT>` and the requested loopback URL with `<INDEX_URL>`
where they appear in the report. It otherwise keeps stdout unchanged.

The daemon recorder sends real control frames to the daemon's dispatcher. It
replays the recorded mixed, stale-index and waiting-app CLI stdout through the daemon's check
runner, then removes the replay executable to exercise `ck_missing`. It uses
a fixed daemon wall clock and advances paused time between refreshes. The
watch fixture holds the opening frame before acknowledging its write so the
change queue fills deterministically. Each JSONL line wraps the frame's type,
channel, epoch, correlation id and last flag alongside the unmodified JSON
body. The wrapper is for the sample only, not part of the wire format.

To regenerate from the repository root on Linux x86_64, then review the diff:

```sh
UPDATE_GOLDEN=1 cargo test -p subc-core --test updates_vectors updates_ck_vectors_match_recordings
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- --exact control::updates::tests::vectors::updates_daemon_vectors_match_recordings
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- updates_status_passes_on_worse_only_when_ck_wrote_it
(cd vectors/updates-v1 && sha256sum ck-*.json daemon-*.json daemon-*.jsonl notes-from-releases.json > SHA256SUMS)
```

Set `UPDATE_CK_GOLDEN_DIR` to an existing writable directory to record the CLI
samples outside this directory.

Without `UPDATE_GOLDEN=1` both tests record in two independent temporary roots,
compare the bytes to each other and to the committed samples, and check the
corresponding `SHA256SUMS` entries. To verify the checksums separately, run
`sha256sum --check SHA256SUMS` in this directory.
