# app.open v1 samples

These JSON bodies are produced by the daemon's real channel-0 `app.open`
dispatcher and handler. Each file pairs a request with its response body or
error body, exactly as framed by the daemon. Frame headers are not included.

The samples cover `launched`, `after_exit`, `already_running` (including a
request with `after_exit` from a different process), and every refusal in check
order: `app_open_not_used` (macOS), `app_open_disabled`, `app_unknown`,
`app_updating`, `app_not_installed`, `app_verification_failed`, and, on Linux,
`app_no_desktop` and `app_ended_at_start`. The
already-running check comes between the unknown-app and updating checks. For
`app_updating` the installed `ck` answers with the sample
[`waiting-placing.json`](../ck-app-place-v1/README.md).

The Linux `app_verification_failed` samples cover each message prefix:
`index_missing`, `index_signature_invalid`, `asset_missing`, `digest_missing`,
`below_floor`, `install_unreadable`, `digest_mismatch`, and `memfd_exec_denied`.

The test injects a platform and policy, and replaces the OS launcher with a
fixed outcome. Successful samples use fixture pid `4242`; no machine paths or
real process ids are recorded. The verification-failure sample uses a fixed
`app_verification_failed` error, not a machine-specific signature diagnostic.
The Linux samples use the launcher's stable refusal messages. These samples
describe the wire format, not which apps the production policy admits.

Regenerate from the repository root (then inspect the diff):

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- --exact app_open::tests::app_open_vectors_match_real_handler_bytes
```

Without `UPDATE_GOLDEN`, the same test byte-compares every file and
`SHA256SUMS`. The checksum file covers the twenty JSON samples, in filename
order. To check it independently, run `sha256sum --check SHA256SUMS` in this
directory. Git preserves the bytes on every platform with `-text` attributes.

