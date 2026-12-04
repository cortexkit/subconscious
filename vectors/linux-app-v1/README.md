# Linux app stamp samples

These bodies come from the daemon's `connection.describe` handler with fixed
launch and kernel observations. Requests and replies are shown without their
frame headers. A stamped app has `operator_app` and no `linux_app` field; an
unrelated connection has neither. An unstamped launch candidate has only the
diagnostic `linux_app` object. Only the `operator_app` stamp is forwarded on
binds to modules that opt in.

Regenerate on Linux from the repository root:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- --exact control::peer_identity::linux_stamp::tests::linux_app_vectors_match_real_handler_bytes
```

Without `UPDATE_GOLDEN`, the test compares all sample bytes and `SHA256SUMS`.
Run `sha256sum --check SHA256SUMS` in this directory to check independently.
