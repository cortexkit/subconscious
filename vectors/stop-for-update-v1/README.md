# Stop for update v1 samples

These samples show `supervisor.stop_for_update` and the `route.open` refusal a
caller gets while a module is stopped for an update. The module ID and times are
invented.

| File | Body |
| --- | --- |
| `stop-for-update.jsonl` | A request with no `within_ms`, which takes the daemon's ten-minute default, and its reply. |
| `stop-for-update-within.jsonl` | A request for a five-minute window and its reply. |
| `stop-ends-helpers.jsonl` | A stop that asks CortexKit to end the carried container and a reply that proves it is empty. |
| `route-open-updating.error.json` | The ERROR body for a `route.open` to the stopped module while the window is open: `target_unavailable` with `detail.expected_back: true`, `detail.reason: "updating"` and `detail.until_ms`. |

Each `.jsonl` file has two lines: the client control request body and its reply
body, as compact JSON, each followed by a newline that is not part of the body.
The replies are written by the daemon's response frame encoder from fixed data.

The refusal comes from the daemon's real handler, after a real
`supervisor.stop_for_update`; only `detail.until_ms`, which depends on the clock,
is replaced by a fixed value. Its keys are sorted. The file has one trailing LF
that is not part of the body. `detail.state` is the supervisor's process state
(`disabled` after this stop), exactly as for any other refusal.

When the window ends, by `supervisor.set_enabled` with `enabled: true` or at its
deadline, the same refusal reports `expected_back: false` and carries neither
`reason: "updating"` nor `until_ms`.

Regenerate on Linux from the repository root:

```sh
UPDATE_STOP_FOR_UPDATE_VECTORS=1 scripts/test-daemon-lib.sh -- --exact control::tests::stop_for_update_v1_vectors
```

Run the same command without `UPDATE_STOP_FOR_UPDATE_VECTORS` to compare the
generated bodies with these files, then update `SHA256SUMS` after reviewing any
change.
