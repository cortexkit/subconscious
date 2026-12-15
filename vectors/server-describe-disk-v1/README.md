# `server.describe` disk vectors, v1

These are channel-0 `server.describe` response bodies without frame headers.
The Rust test serializes the same response type as the daemon, using fixture
values for the path, timestamp and process. The bytes are compact JSON with no
trailing newline.

| File | Meaning |
| --- | --- |
| `low.json` | The daemon measured low space. Show the warning. |
| `healthy.json` | The daemon measured space and its low-space flag is clear. |
| `legacy.json` | The daemon omitted `disk`, as older daemons do. A daemon also omits it before sampling or after a read failure, so absence is not a healthy reading. |
| `machine-id.json` | `healthy.json` plus a `machine_id`: 32 lowercase hex characters (a synthetic value). A daemon started from its usual data home always sends one. The other samples omit it, as daemons that predate the field do. |

Regenerate from the repository root and inspect the diff:

```sh
UPDATE_GOLDEN=1 cargo test -p subc-control --test server_describe_disk_vectors --locked
(cd vectors/server-describe-disk-v1 && sha256sum healthy.json legacy.json low.json machine-id.json > SHA256SUMS)
```

Without `UPDATE_GOLDEN`, the test compares every reply byte for byte. The fast
gate checks `SHA256SUMS`, and Git's `-text` attribute keeps the bytes unchanged on
checkout.
