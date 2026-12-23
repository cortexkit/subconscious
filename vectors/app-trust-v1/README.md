# App trust v1 samples

These JSON samples show the channel-0 wire format for recognizing and trusting
macOS, Windows and Linux development builds. The Rust test serializes the real wire types and
checks that every sample decodes with those same types. Frame headers are not
included. The HELLO_ACK samples contain only the named `subc_ops` or
`subc_capabilities` array, not the full acknowledgment. Build metadata, paths,
and the pid are fixtures; the refusal messages and details are those sent by
the daemon.

| File | What it shows |
| --- | --- |
| `connection-describe-operator-app.json` | A stamped connection with `operator_app` and no `dev_build`. |
| `connection-describe-untrusted.json` | An eligible but unstamped development build, with its cdhash. |
| `connection-describe-ineligible.json` | An ineligible development build, with a reason. |
| `connection-describe-unavailable.json` | A development build whose trust status could not be checked, with a reason. |
| `connection-describe-unknown-status.json` | A future `dev_build.status` that decodes as `Unknown`. |
| `connection-describe-neither.json` | Neither member is present, as for another app or on Windows and Linux. |
| `connection-describe-check-incomplete.json` | The CortexKit service answered before it finished checking the connection. Ask again after a short pause. |
| `route-open-operator-carrier-required.json` | An untrusted desktop build cannot open a module route. Channel-0 `connection.describe` remains available. |
| `app-trust-request.json` | The request to trust the build at an absolute app bundle path. |
| `app-trust-request-expected-cdhash.json` | A macOS request that approves only the build with the given code hash. |
| `app-trust-build-changed.json` | `build_changed`: the bundle hash differs from `expected_cdhash`. `detail.cdhash` is the hash the daemon found. No prompt is shown and nothing is stored. |
| `app-trust-added.json` | Success after approval and addition to the trust list. |
| `app-trust-already-trusted.json` | Success for a build already on the list. No prompt was shown; the reply has the same shape. |
| `app-trust-busy.json` | `app_trust_busy`: another trust request is in progress. |
| `app-trust-build-ineligible.json` | `app_build_ineligible`: the build failed the eligibility checks. |
| `app-trust-operator-declined.json` | `operator_declined` with `detail.reason: "person"`. |
| `app-trust-no-presence.json` | `operator_presence_unavailable` with `detail.reason: "no_presence"`. |
| `app-trust-timeout.json` | `operator_presence_unavailable` with `detail.reason: "timeout"`. |
| `app-trust-caller-not-authorized.json` | `caller_not_authorized`: the caller did not meet the local owner requirement. |
| `app-trust-store-unavailable.json` | `app_trust_store_unavailable`: the daemon could not use the trust store. |
| `app-trust-checksum-added.json` | Windows/Linux reply with a checksum entry after approval. |
| `app-untrust-selector.json` | Windows/Linux request to revoke a digest prefix. |
| `app-trusted-launch-check-request.json` | Check whether a Windows/Linux app could launch without opening it. |
| `app-trusted-launch-check-reply.json` | The trusted list with a daemon launch diagnostic. |
| `hello-ack-subc-ops-macos.json` | macOS advertises `app.trust`, `app.trusted`, `app.untrust` and the five `permission.setup_*` operations. Linux advertises the same list without the `permission.setup_*` operations. |
| `hello-ack-subc-ops-windows.json` | Windows advertises the trust operations and the two suspended launch operations. |
| `hello-ack-subc-ops-other.json` | Unsupported platforms advertise none of the three trust operations. |
| `hello-ack-subc-capabilities-macos.json` | macOS advertises `app-trust-expected-cdhash/v1`. |
| `hello-ack-subc-capabilities-windows.json` | Windows does not advertise `app-trust-expected-cdhash/v1`. |
| `hello-ack-subc-capabilities-other.json` | Linux and unsupported platforms do not advertise `app-trust-expected-cdhash/v1`. |

Do not offer the trust button if HELLO_ACK does not advertise `app.trust`.
On macOS, send `expected_cdhash` only if HELLO_ACK advertises
`app-trust-expected-cdhash/v1`. Older daemons ignore the member and would trust
whatever build is at the path. Windows and Linux ignore the member.
Treat any unknown `dev_build.status` as not trusted. The `detail.reason` lists
are open: log unknown reasons and still handle the refusal by its code.

After a successful macOS `app.trust`, reconnect to get the `operator_app`
stamp. On Windows and Linux, launch through `app.open` first. The store write finishes before the reply, but an open connection does
not gain a stamp. `dev_build` is a `connection.describe` diagnostic and never
appears on `route.bind`.

Regenerate from the repository root (then inspect the diff):

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- --exact control::app_trust_vectors::app_trust_vectors_match_wire_bytes
```

Without `UPDATE_GOLDEN`, the same test byte-compares all 30 JSON samples and
`SHA256SUMS`. On macOS, `app_trust_vectors_match_macos_daemon` also checks the
refusals and the macOS operation list against the daemon's replies. The
checksum file covers the samples in filename order. To check it independently,
run `sha256sum --check SHA256SUMS` in this directory. Git preserves these bytes
on every platform with `-text` attributes.
