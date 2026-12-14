# Installed module catalog v1 sample

`catalog-list.reply.json` is a synthetic channel-0 `catalog.list` reply body.
It omits frame headers and ends with a newline that is not part of the frame
body. `SHA256SUMS` records the SHA-256 digest of the JSON file.

- `sample-live` is running and accepting route binds, with `configured_enabled: true`.
- `sample-stopped` is stopped and shows its last accepted manifest, with `configured_enabled: true`.
- `sample-dormant` is disabled in settings (`configured_enabled: false`) and has never run. Its declarations came from
  a successful `--manifest` probe.

Both non-running entries are not ready. They omit `not_ready`, `incarnation`,
`spawn`, `nonce_verified`, `first_party`, `origin` and the effective declaration
fields. The reply records the daemon's advertised `subc_ops`.

On Linux, regenerate the reply and checksum with:

```bash
UPDATE_CATALOG_INSTALLED_VECTORS=1 scripts/test-daemon-lib.sh -- catalog_installed_v1_vectors
```
