# Continue after a first install, v1 samples

Each file is one answer of
`ck app open alfonso-desktop --after-setup <index_pair_sha256> --json`, with its
trailing newline. See the
[wire contract](../../docs/ck-json.md#ckappopen_after_setupv1).

`opened.json` comes with exit code 0. Every other sample is named after its
`reason` and comes with exit code 1. A sentence that tells the person how to
open Alfonso by hand differs per system; those files end in `-macos`,
`-windows` or `-linux`. `files` is present only for `files_differ`.
The refusal answers also record the causes, without putting any of those file paths in the facts.

Regenerate from the repository root, then inspect the diff:

```sh
UPDATE_GOLDEN=1 cargo test -p subc-core --lib first_app_answers_match_the_samples
```

Without `UPDATE_GOLDEN`, the same test compares every file and `SHA256SUMS`
byte for byte.
