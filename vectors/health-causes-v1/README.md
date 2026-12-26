# Health causes wire examples

These are exact UTF-8 JSON bodies (or one entry of a body), without trailing
newlines. See the [health contract](../../docs/health.md) for what the daemon
relays.

- `health-check.json`: a module's `health.check` reply with two causes.
- `supervisor-health-entry.json`: the corresponding cached entry; the daemon
  attributes the first cause to the answering module and keeps the attribution
  the module supplied for the second.
- `invalid-entry-left-out.json`: the same cached entry if the second cause has
  an invalid `started` value. The report and the first cause still count.
- `without-causes.json`: the `health.check` reply without causes, byte for byte
  the legacy reply.

The daemon test `health_causes::tests::health_causes_v1_vectors` compares these
files to the bytes from the Rust wire types. To regenerate from the repository
root, run:

```sh
UPDATE_HEALTH_CAUSES_VECTORS=1 scripts/test-daemon-lib.sh -- --exact health_causes::tests::health_causes_v1_vectors
(cd vectors/health-causes-v1 && sha256sum *.json > SHA256SUMS)
```
