# A copied computer: channel-0 samples

`control.json` shows [the `machine-copy/v1` operations](../../docs/control-plane.md#a-copied-computer)
on a test installation. It contains every status, the two decisions and a refusal of
the `machine.begin` verification question, completing and dropping the vault step, confirmation by the account,
a replacement notice, the sign-in hold and its release, and operation refusals. The wrappers name the request and
the response or error; they are not part of the frame bodies.

The samples come from `ck-subc-under-test`, with an injected computer id and
scripted local answers. Timestamps are normalized; `server-describe` shows the
relevant members only. Module-only acknowledgements are decoded by the module
fixture before recording the operation and its answer.

To regenerate on Linux and review the diff:

```sh
UPDATE_GOLDEN=1 cargo test --locked -p subc-core --features test-support,subc-daemon/dev-desktop-approval --test live_upgrade machine_copy_control_samples_from_daemon
(cd vectors/machine-copy-v1 && shasum -a 256 control.json > SHA256SUMS)
```
