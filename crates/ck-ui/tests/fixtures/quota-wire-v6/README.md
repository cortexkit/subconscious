# Quota wire v6: one line for each stored key

These are real handler and publisher outputs, driven by synthetic vault rows and
provider readings. No keys or account details from a live vault are used.

- `usage-get-two-keys.json`: two DeepSeek rows, the second labelled `server`.
- `usage-get-one-failing.json`: the same keys, one with an error and no figures.
- `usage-get-other-computer.json`: one differently named row has the same `sameKey`
  as the bare key in the first two replies; the `server` key appears only on the
  first computer.
- `usage-get-unnamed-sign-in.json`: an unresolved Claude sign-in still prevents
  the named account from being shown or claimed complete.
- `usage-watch-key-change.json` and `bus-change.json`: the `server` line changes
  without changing its sibling. The bus notice includes `credential` in its
  headers and event-key identity while both accountless rows are present.

Show one line per entry. Use `(provider, account)` for verified accounts (and
`personId` for a seat) or `(provider, credentialRef)` for a stored key without
an account. Never add, average or count accountless lines as accounts. Join
accountless lines across computers only when both carry the same `sameKey`.
Never join by label or record id. Hide `label` wherever you hide `credentialRef`.

Regenerate both outputs and the checksums in this order:

```sh
INSULA_WRITE_VECTORS=1 cargo test -p quota-module --lib committed_stored_key_bus_vector_matches
INSULA_WRITE_VECTORS=1 cargo test -p quota-module --bin ck-insula committed_quota_wire_v6_vectors_match
```
