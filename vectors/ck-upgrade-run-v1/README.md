# Updating CortexKit, v1 samples

What the app reads about an update of CortexKit. See the wire contract for
[the stream](../../docs/ck-json.md#updates),
[the review](../../docs/ck-json.md#ckupgradev1),
[the check report](../../docs/ck-json.md#ckupgradecheckv1) and
[the newest run](../../docs/ck-json.md#ckupgradelastv1).

The real code writes these from a made-up update of four parts. Run ids, times
and paths are replaced, because they differ on every computer.

## Streams

Each `.jsonl` file is what `ck upgrade --stream` prints.

| File | What happens |
| --- | --- |
| `updated.jsonl` | Everything is updated, and the app's new version waits until the app is closed. |
| `updated-app-placed.jsonl` | Without a prompt and without a backup. The app was closed, so its new version is installed. Sharing between computers is set up at the end. |
| `updated-chrome-extension-pending.jsonl` | The plan includes the Chrome extension. The update succeeds, but the end still names a step that CortexKit repeats by itself. |
| `partly-app-download-failed.jsonl` | Only the app couldn't be downloaded. One part was off and stays off. |
| `failed-service-replacement.jsonl` | The new service could not replace the old one. Every part still has its old version. |
| `partly-service-only.jsonl` | The new service runs, but the ck command and the remaining parts still have their old versions. |
| `service-not-installed-by-setup.jsonl` | The plan refuses to replace a service that Setup didn't install. Starting the update again will not help. |
| `updated-app-needs-newer-system.jsonl` | Everything but the app is updated. Its new version can't run on this computer, because its Linux is too old, and the installed one stays. |
| `updated-protection-on.jsonl` | Everything is updated. This was a standard installation whose settings protection had never been on, so the run turned it on: `end.upgrade.settings_protection` is `{"state": "on"}`. Every other run leaves that member out. |
| `updated-one-protected.jsonl` | Everything but one module is updated. Settings protection is on, and the service wouldn't start that module's new file, so its old version keeps running. This is no error. |
| `updated-one-not-running.jsonl` | Everything is updated. One module didn't run before the update and doesn't after it. Its part is `done`, a `notice` names it, and `end.upgrade.not_running` names it. This is no error. |
| `updated-one-worse.jsonl` | The update changed something, but Model Runner was well before and isn't at the end. `end.upgrade.worse` names it. |
| `protected-module.jsonl` | The same module is the only thing to update. The plan names it already, and nothing changes. |
| `updated-one-needs-approval.jsonl`, `needs-approval.jsonl` | The same two from a `ck` that called it "settings approval". They are kept as released and aren't written again. |
| `locked-two-prompts.jsonl` | A computer that asks before a part stops. The person is asked again after the service has restarted. |
| `locked-second-no.jsonl` | The same, and the person says no the second time. |
| `part-put-back.jsonl` | A new version didn't work, so the old one runs again. |
| `part-kept-data-updated.jsonl` | A new version stays although it doesn't run, because the old one can't use the updated data. |
| `part-kept-unproved.jsonl` | A new version stays although it doesn't run properly. |
| `download-failed.jsonl` | Nothing was changed. |
| `stopped-download.jsonl` | The person stopped the run while it was downloading. Nothing was changed. |
| `stopped-question.jsonl` | The person stopped the run while "Verify it's you" was open. The question is withdrawn. |
| `up-to-date.jsonl` | There was nothing to update. |
| `not-approved.jsonl` | The person said no or didn't answer. This is no error. |
| `cannot-verify.jsonl` | The computer couldn't ask the person. |
| `plan-stale.jsonl` | The release list changed after the review. |
| `plan-stale-finished.jsonl`, `plan-stale-put-back.jsonl` | The same, after the run finished or undid what an earlier update had left. |
| `recovered-and-updated.jsonl` | The run first dealt with an update that was cut off, and then went on. The plan comes after the prompt. |
| `put-back-and-updated.jsonl` | The same from a later `ck`. A `notice` after the plan says that the last update was cut off and what became of the part at which it stopped. |
| `finished-last-and-updated.jsonl` | The update before stopped between two parts. The run first completes the undo record of that update and says so. |
| `recovery-failed.jsonl` | An update that was cut off couldn't be finished or undone. |
| `backup-not-possible.jsonl` | There isn't enough free space for the backup. |
| `busy.jsonl` | Another `ck` works on the installation. |
| `no-list-offline.jsonl` | The release list couldn't be downloaded. |
| `second-start.jsonl` | Another update runs already. Its lines follow the first one. |
| `interrupted.jsonl` | The process of the update ended without a last line. The last two lines aren't in its file. |
| `refused-bad-args.jsonl`, `refused-ckni.jsonl`, `refused-macos-too-old.jsonl`, `refused-not-installed.jsonl`, `refused-not-started.jsonl`, `refused-run-not-found.jsonl` | There is no run. |

## Documents

| File | Command | What it shows |
| --- | --- | --- |
| `review.json` | `ck --json upgrade --dry-run` | A plan. One part stays off, and one starts again with the service. |
| `review-protected-module.json` | same | One of the parts won't be updated, because the service wouldn't start its new file (`needs_approval`). |
| `review-needs-approval.json` | same | The same in the words of an earlier `ck`, kept as released. |
| `review-asks.json` | same | The person will be asked "Verify it's you" before anything changes (`asks`). |
| `review-asks-again.json` | same | The person will be asked twice. |
| `review-in-place.json` | same | The running service hands over to its new version, so chats go on (`in_place`). |
| `review-no-backup.json` | same | There isn't enough free space for the backup. |
| `review-up-to-date.json` | same | Nothing to update. |
| `review-finishes-last.json` | same | The last update stopped between two parts, and this one completes it first (`note`). |
| `review-offline.json`, `review-refused.json` | same | Nothing can be planned. |
| `review-macos-too-old.json` | same | This Mac's macOS is older than CortexKit supports. |
| `review-busy.json` | same | Another `ck` is in the middle of a change. |
| `review-recovery-needed.json` | same | An update was cut off after one of four parts. |
| `review-recovery-needed-no-progress.json` | same | The same, and no file tells how far it came. |
| `review-recovery-needed-unknown-plan.json` | same | The same, by a `ck` that didn't note its plan. |
| `review-recovery-needed-setup.json` | same | Setup was cut off. |
| `running.json` | `ck --json upgrade` | Another update runs already and can be stopped. |
| `too_late.json` | `ck --json upgrade --stop <run id>` | The update has reached its first change and continues. |
| `already_ended.json` | same | The named run has already ended. |
| `check-recovery-needed.json` | `ck --json upgrade --check --report` | The check report after an update was cut off, with that run in `apply`. |
| `last-*.json` | `ck --json upgrade --last` | The newest run: none, running, updated, partly updated, up to date, not approved, interrupted, refused because the plan was stale, or stopped without changes. |

The recorded reasons and error texts now carry their structured causes, including the service's own cause for an interrupted update.

Earlier readers can ignore the added `can_stop` field. Older samples without
it describe runs that cannot be stopped.

Regenerate from the repository root, then inspect the diff:

```sh
UPDATE_GOLDEN=1 cargo test -p subc-core --lib update_run_samples_match_what_ck_writes
```

Without `UPDATE_GOLDEN`, the same test compares every file and `SHA256SUMS` byte
for byte.
