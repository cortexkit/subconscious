# `mcp.server_entry`, `mcp.server_list` and `expect_digest` vectors, v1

These are management-route request and reply bodies without frame headers. The
Rust tests record them from the adapter's handler after installing fixture
settings. The bytes are compact JSON with no trailing newline.

| File | Frame | Meaning |
| --- | --- | --- |
| `no-cwd.json` | RESPONSE | `reserved:plexus` reads `no-cwd`: no working folder, with empty `args` and `env`. |
| `credential-ref.json` | RESPONSE | `reserved:plexus` reads `credential-ref`: `TOKEN` carries a vault reference, not its resolved value. |
| `plain-value.json` | RESPONSE | `reserved:plexus` reads `plain-value`: `cwd` is set and `MODE` carries a plain value. |
| `server-not-configured.json` | ERROR | `reserved:plexus` asks for `missing`, a slug absent from the registry. |
| `caller-refused.json` | ERROR | A `direct` caller asks for `credential-ref` and receives no entry. |
| `server-list-request.json` | REQUEST | Ask for the installed servers. Also used for the empty registry and unadmitted caller cases. |
| `server-list.json` | RESPONSE | `reserved:plexus` sees `credential-ref` (disabled) and `plain-value` in slug order. |
| `server-list-empty.json` | RESPONSE | `reserved:plexus` lists an empty registry. |
| `server-list-extra-field-request.json` | REQUEST | Ask for the installed servers with an extra field. |
| `server-list-extra-field.json` | ERROR | `reserved:plexus` receives `invalid_params`, naming `params` as the invalid field. |
| `server-list-caller-refused.json` | ERROR | A `direct` caller receives no list. |
| `expect-digest-request.json` | REQUEST | `tools/list` for `plain-value` with `expect_digest` set to the `server_digest` in `plain-value.json`. |
| `expect-digest-accepted.json` | RESPONSE | The digest matches the installed entry, so the request is served. The test seeds the `tools/list` cache, so no server starts. |
| `expect-digest-stale.json` | ERROR | The same request after `plain-value`'s `MODE` value changes: `server_changed`, naming only the server. |
| `expect-digest-malformed-request.json` | REQUEST | The same request with the digest in uppercase. |
| `expect-digest-malformed.json` | ERROR | `invalid_params`, naming `expect_digest` as the invalid field. |

For each `mcp.server_entry` RESPONSE, compute SHA-256 over the RFC 8785 canonical
JSON bytes of `entry` alone. Compare its lowercase hex to `server_digest`. The
list uses the same digests as the corresponding entry replies. The checksums
cover the full request and reply files.

Regenerate from the repository root and inspect the diff:

```sh
UPDATE_GOLDEN=1 cargo test -p mcp-stdio-adapter --lib vectors_match_handler_bytes --locked
(cd vectors/mcp-server-entry-v1 && LC_ALL=C sha256sum *.json > SHA256SUMS)
```

Without `UPDATE_GOLDEN`, the tests compare every request and reply byte for byte,
except `expect-digest-accepted.json`. Tool replies have no fixed key order, so that
file holds RFC 8785 canonical bytes and the test compares it as JSON.
`scripts/gate.sh fast` checks `SHA256SUMS`, and Git's `-text` attribute keeps the
bytes unchanged on checkout.
