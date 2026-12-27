# Placing a waiting version of the app, v1 samples

Each file is one answer of `ck app place-waiting --json`, with its trailing
newline. See the [wire contract](../../docs/ck-json.md#ckappplacev1).

The file name is the `state`, then the `reason` where there is one, then
`reopened` where the command opened the app. The exit code is 1 for `failed` and
0 for every other state.

The waiting and failed answers include causes beside their unchanged reasons and sentences.

| File | What it shows |
| --- | --- |
| `nothing.json` | No version waits. `version` is null. |
| `started.json` | Only with `--wait`: a process of its own now waits until the app is closed. The app may quit. |
| `placed.json`, `placed-reopened.json` | The new version is installed, without and with `--reopen`. |
| `waiting-app_running.json` | The app or one of its helper programs still runs, so the version still waits. |
| `waiting-app_state_unknown.json` | Nobody can tell whether the app runs, so the version still waits. |
| `waiting-busy.json` | Another `ck` works on the installation. |
| `waiting-placing.json` | Another `ck` is placing the version right now. |
| `failed-download_changed.json` | The kept download no longer matches the signed release list. It was deleted. |
| `failed-withdrawn.json` | The current release list no longer admits the version. It was deleted. |
| `failed-not_managed.json` | Setup did not install the app that is there. |
| `failed-app_needs_newer_system.json` | The version can't run on this computer, because its Linux is too old. The version was deleted, and the installed app is unchanged. |
| `failed-place_failed.json`, `failed-place_failed-reopened.json` | The version could not be put in place, and the installed app is unchanged. With `--reopen` the app is opened after a failure too. |

Regenerate from the repository root, then inspect the diff:

```sh
UPDATE_GOLDEN=1 cargo test -p subc-core --lib waiting_app_answers_match_the_samples
```

Without `UPDATE_GOLDEN`, the same test compares every file and `SHA256SUMS`
byte for byte.
