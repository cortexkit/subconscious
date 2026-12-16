# `mcp.server_entry` vectors, v1

These are management-route reply bodies without frame headers. The Rust test
records them from the adapter's handler after installing fixture settings. The
bytes are compact JSON with no trailing newline.

| File | Frame | Meaning |
| --- | --- | --- |
| `no-cwd.json` | RESPONSE | `reserved:plexus` reads `no-cwd`: no working folder, with empty `args` and `env`. |
| `credential-ref.json` | RESPONSE | `reserved:plexus` reads `credential-ref`: `TOKEN` carries a vault reference, not its resolved value. |
| `plain-value.json` | RESPONSE | `reserved:plexus` reads `plain-value`: `cwd` is set and `MODE` carries a plain value. |
| `server-not-configured.json` | ERROR | `reserved:plexus` asks for `missing`, a slug absent from the registry. |
| `caller-refused.json` | ERROR | A `direct` caller asks for `credential-ref` and receives no entry. |

For each RESPONSE, compute SHA-256 over the RFC 8785 canonical JSON bytes of
`entry` alone. Compare its lowercase hex to `server_digest`. The checksums
below cover the full reply files, not just `entry`.

Regenerate from the repository root and inspect the diff:

```sh
UPDATE_GOLDEN=1 cargo test -p mcp-stdio-adapter --lib server_entry_vectors_match_handler_bytes --locked
(cd vectors/mcp-server-entry-v1 && sha256sum caller-refused.json credential-ref.json no-cwd.json plain-value.json server-not-configured.json > SHA256SUMS)
```

Without `UPDATE_GOLDEN`, the test compares every reply byte for byte. The fast
gate checks `SHA256SUMS`, and Git's `-text` attribute keeps the bytes unchanged on
checkout.
