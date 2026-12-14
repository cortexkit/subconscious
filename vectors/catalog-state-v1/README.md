# Catalog state v1 samples

Release tag: `catalog-state-v1`.

These channel-0 JSON bodies come from the daemon's real control handlers. Each
file has one trailing LF that is not part of the frame body. Frame headers are
not included. The module ID and declarations are invented.
The route error's `detail` keys are sorted as in a standalone daemon build, so
the recording is unchanged if a workspace build preserves JSON insertion order.

| File | Body |
| --- | --- |
| `catalog-list.request.json` | The request used for all five list replies. |
| `catalog-list.running.reply.json` | `sample-reader` is `running` and `ready: true`. |
| `catalog-list.accepting.reply.json` | The incumbent is still registered and accepting routes, but the replacement drain makes its catalog entry `restarting` and `ready: false`. |
| `catalog-list.warming.reply.json` | After cutoff and disconnect, the entry is still `restarting` and retains the old manifest. The replacement process is up but has not registered. |
| `catalog-list.replaced.reply.json` | The replacement has published version `0.1.1`; the entry is `running` and `ready: true` again. |
| `catalog-list.runtime-stopped.reply.json` | A runtime `set_enabled: false` leaves `configured_enabled: true` while the entry is `disabled` and `ready: false`. |
| `supervisor-restart.request.json`, `supervisor-restart.reply.json` | Start the replacement drain using the module's configured budget. |
| `route-open.request.json`, `route-open.warming.error.json` | Attempt to bind before the replacement registers; the ERROR body reports `module_warming` with `expected_back: true`. Its `detail.state` is supervisor process state, not catalog state. |
| `catalog-watch.request.json`, `catalog-watch.open.stream-data.json` | The first STREAM_DATA push has the same generation as the baseline list immediately before the watch. |
| `catalog-watch.advance.stream-data.json` | The next STREAM_DATA push has the accepting-drain list's generation. Both pushes use the watch request's correlation ID. |

The test holds the accepting window open until the incumbent sends
`module.drain_ready`. It sends each child's HELLO on an in-memory connection, so
the replacement is not registered until after the warming samples are taken.
Only `generation` differs between the two `restarting` list replies: list
readers cannot tell from the entry whether the old registration still accepts
routes.

Regenerate on Linux from the repository root:

```sh
UPDATE_CATALOG_STATE_VECTORS=1 scripts/test-daemon-lib.sh -- catalog_state_v1_vectors
```

Run the same test without `UPDATE_CATALOG_STATE_VECTORS` to compare the bodies
and `SHA256SUMS` byte for byte. Run
`bash scripts/gate.sh fast vector vectors/catalog-state-v1/` to check the
checksums separately. Git preserves these bytes on all platforms.
