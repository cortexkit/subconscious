# Catalog capability words, version 1

`cases.json` is made by the production catalog builder. The `body` of each case
is the JSON body of a `catalog` snapshot, and `peer_class` is the receiver's
class in the sender's roster (fed-wire §7.1). The module, tool and capability
words are synthetic; its tool exposure is the same in every case.

- `phone` and `desktop_app` see the words, sorted and with duplicate declarations removed.
- `computer` sees the same exposed tool but no `provides` member.
- `module_without_words` is the phone's view when the module declares no words;
  its snapshot body is byte-for-byte identical to `computer`.

To regenerate into an output directory, from the repository root:

```sh
CATALOG_PROVIDES_VECTOR_OUTPUT="$PWD/vector-output" cargo test --locked -p cortexkit-fed-core --lib catalog::tests::catalog_provides_vectors_match_production -- --exact
```

Without `CATALOG_PROVIDES_VECTOR_OUTPUT`, the test compares the checked-in bytes.
`SHA256SUMS` covers `cases.json`, and `scan-vendored-ids.py` checks the hashes of
all three published files.
Publish changed samples as a new version instead of editing these.
