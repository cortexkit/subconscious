# Hub join v1

These are management-operation request and reply samples from the real
entorhinal handlers. The join fixtures use two live NATS hubs and a scoped key
provider with separate epoch-1 keys for the two fleets. The production-provider
refusal is also captured: until the production key vault can hold the old and
new fleet's keys at the same time, a nonempty join replies `join_keys_pending`.

- `join-report.json` shows a review and all report refusals, including the count
  of unsettled writes in `pending_writes`.
- `join-report-empty.json` shows `done` without review for an empty registry.
- `join-apply.json` shows Direct confirmation refusals and the durable result.
- `join-status.json` shows all four durable/observable states. Watch `registry`
  in the account-local `entorhinal.changes` KV bucket and re-read join status;
  when it is `done`, consume `id_changes` as project and agent id mappings.

`hub.move_status` gains `join_pending`, meaning the selected hub holds a
separate fleet. `hub-move-v1` remains unchanged. A later position mismatch
under a shared first entry still means `fenced`.

The first `summary` line is the confirmation question; print all lines
verbatim. The digest is the lowercase SHA-256 of the structured report with
recursively sorted object keys and no insignificant whitespace. It excludes
`state`, `summary`, and `report_digest` itself. Supply it unchanged to apply.
The saved report's project and agent ids are preserved across retries; only a
head merged into another agent appears as an agent id change.

To regenerate using the live rig and `served_vectors.rs`:

```sh
ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --all-targets --locked -- hub_join
(cd test-vectors/hub-join-v1 && shasum -a 256 *.json > SHA256SUMS)
```
