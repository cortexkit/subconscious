# `trust.keys_get` v1 samples

These channel-0 JSON bodies omit the frame headers. A program asks the service for
CortexKit's signed list of signing keys. The bytes are compact JSON with no
trailing newline.

| File | What it shows |
| --- | --- |
| `request.json` | Read the stored list. Any client may. |
| `request-refresh.json` | Get a newer list from the internet first. Of the clients, only the desktop app may. |
| `reply-stored.json` | The stored list. |
| `reply-none-stored.json` | The service has stored no list. |
| `reply-refresh-advanced.json` | The service got a newer list. |
| `reply-refresh-unchanged.json` | The stored list is the newest, or the service asked less than a minute ago. |
| `reply-refresh-failed.json` | The service couldn't get or verify a list. `envelope` still holds the older one. Don't approve anything new with it. |
| `refresh-refused.error.json` | The ERROR body for a refresh on a connection that isn't the desktop app's. |

`envelope` is the exact text of the signed list, or `null`. Verify its signature
yourself before you use a key: the service only delivers it. The samples hold a list
signed with a public test key: key id `fleet-test-root-1`, Ed25519 public key
`b75f0987501925fdea108243c41869549772979c69bc2a37daf310a7f95d1899`. Never trust
that key in a shipped program.

Go by `code` in the ERROR body; `message` can change. A service that doesn't know
the operation answers with the code `unknown_control_op`. The
[control plane](../../docs/control-plane.md#signing-key-list) has all the rules.

The test sends every request to the service's own handler and compares the
replies byte for byte. It also writes and checks `SHA256SUMS`. Regenerate from the
repository root and inspect the diff:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh --features test-support,key-list -- --exact control::key_list_tests::trust_keys_get_v1_vectors
```
