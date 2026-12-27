# ck doctor stream v1 samples

These fixtures accompany the [doctor JSON contract](../../docs/ck-json.md#ckdoctoreventv1). Pin the release tag `ck-doctor-stream-v1` (or a later `v1.N` tag) to use a fixed set of bytes. Each directory describes what its scenarios cover.

The recorded `findings`, `declined`, and `signin-refused` cases show `causes` on a local finding, a confirmation refusal, and a rescue sign-in refusal, respectively.

Each sample has UTF-8, LF-terminated `<name>.stdout.jsonl` and a decimal `<name>.exit`; `<name>.stdin.jsonl` is present only when the app sends commands. Closing stdin is an action, not a record in that file. The sole stdout substitution is the `text_path` value, which becomes `<text_path>`. Agent API-key stdin uses `<redacted>` rather than the key passed in the test.

Check without contacting a host daemon, OS prompt, model provider or GitHub:

```sh
cargo build -p subc-core --features test-support --bin doctor-module-fixture
cargo test -p subc-core --features test-support --bin ck doctor_stream_vectors
```

For an intentional wire change, inspect the diff after regenerating:

```sh
cargo build -p subc-core --features test-support --bin doctor-module-fixture
UPDATE_GOLDEN=1 cargo test -p subc-core --features test-support --bin ck doctor_stream_vectors
(cd vectors/ck-doctor-stream-v1 && LC_ALL=C shasum -a 256 */*.exit */*.jsonl */SHA256SUMS > SHA256SUMS)
```

The per-mode checksums are verified by the Rust tests. The root manifest also lets the repository vector gate check all sample files and per-mode manifests in one pass.
