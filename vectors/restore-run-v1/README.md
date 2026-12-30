# Restore run v1 samples

These are channel-0 JSON bodies for [`restore-run/v1`](../../docs/control-plane.md#restore-runs). They use invented computers, records, folders and builds. They are generated from Rust wire types and a daemon test, not captured from a live restore. The `request`, `response`, `error` and `events` wrappers merely label frame bodies for the sample.

| Files | What they show |
| --- | --- |
| `begin-yes.json`, `begin-no.json`, `begin-plan-refused.json` | The byte-identified plan and a confirmed run, a declined question, or a refusal before a question. |
| `source.json`, `source-plan-not-confirmed.json` | The source and account effects of one backup, or a refusal because the account list has not arrived yet. |
| `active.json`, `run.json`, `formats.json` | The active run id (or absence) with the modules whose data is only half replaced (`stopped_response`: after a stopped restore no run is active, and one module is still half), the current step and confirmed plan a stopped program reads, and the installed data formats. |
| `drive.json`, `next.json`, `steps.json` | How a worker takes a run, everything that `restore.next` can say, and every step with its `restore.done`. |
| `backup-and-prepared.json` | Acknowledgements from Backup and Restore. |
| `operator.json` | Stop, continue and put away a run. |
| `undo-confirmation.json` | The service's reply to `restore.undo` after a Yes and after a No. |
| `status-*.json` | A run making progress, one cut off, a refusal before changes, a stop after removing a computer, partial and expired restores with a held module, an undo under way, and a finished run with a to-do list. |
| `status-done-unnamed.json` | A finished run of a backup that names no computer: nothing was removed from the account, and a task asks the person to do it. |
| `watch.json`, `todo.json` | Whole watch snapshots, to-do mutations and dismissing a run. |

On Linux, regenerate and review the diff with:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- --exact control::restore::tests::undo::taking_a_restore_back_asks_before_any_module_stops
UPDATE_GOLDEN=1 cargo test -p subc-control --test restore_vectors restore_vectors_match_wire_types
```

Without `UPDATE_GOLDEN`, the test compares the recorded bytes and checksums.
