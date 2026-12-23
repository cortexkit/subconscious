# App confirmation v1 samples

These channel-0 JSON bodies omit the frame headers. Only a trusted Alfonso
Desktop connection can request a local prompt. The daemon owns the prompt
text and supports `delete_account`, `approve_for_computer`, `approve_grant`,
and `screen_reader`. Vector revision `app-confirm-v1-v1.3` adds the
`screen_reader` requests and replies.

| File | What it shows |
| --- | --- |
| `app-confirm-request.json` | The request to confirm account deletion. |
| `app-confirm-approve-for-computer-request.json` | The request to confirm an approval for another computer. |
| `app-confirm-approve-grant-this-computer-request.json` | Confirm a fleet approval for this computer. |
| `app-confirm-approve-grant-every-computer-request.json` | Confirm a fleet approval for every computer. |
| `app-confirm-approve-grant-names-request.json` | Confirm a fleet approval for a fixed list of named computers. |
| `app-confirm-approve-grant-count-request.json` | Confirm a fleet approval for a fixed list of seven computers shown in the app. |
| `app-confirm-approve-grant-count-too-small-request.json` | A fixed list of six must use names; reply `invalid_control_body`. |
| `app-confirm-approve-grant-count-too-large-request.json` | A count of 65 exceeds the limit; reply `invalid_request` with `too_many_targets`. |
| `app-confirm-approve-grant-too-many-targets.json` | `invalid_request` for more than six names or a count over 64. |
| `app-confirm-approve-grant-target-too-long.json` | `invalid_request` for a name over 64 Unicode scalars. |
| `app-confirm-approve-grant-summary-too-long.json` | `invalid_request` for a summary over 200 Unicode scalars. |
| `app-confirm-screen-reader-request.json` | Confirm a screen-reader action without requesting reuse. |
| `app-confirm-screen-reader-reuse-request.json` | Confirm a screen-reader action and ask to reuse the check. |
| `app-confirm-screen-reader-single-confirmed.json` | A confirmation with no reuse window. |
| `app-confirm-screen-reader-window-confirmed.json` | A confirmation with a 15-minute window. |
| `app-confirm-screen-reader-summary-too-long.json` | `invalid_request` with `summary_too_long` for a summary over 200 Unicode scalars. |
| `app-confirm-confirmed.json` | The person confirmed the action. The reply contains no token. |
| `app-confirm-approve-for-computer-bad-computer.json` | The computer name has leading whitespace. |
| `app-confirm-approve-for-computer-bad-summary.json` | The summary contains a newline. |
| `app-confirm-invalid-control-body.json` | The reply to a malformed request. No prompt was shown. |
| `app-confirm-operator-declined.json` | `operator_declined`, with reason `person`. |
| `app-confirm-backoff.json` | `operator_declined`, with reason `backoff` and a full ten-minute cooldown remaining. |
| `app-confirm-no-presence.json` | `operator_presence_unavailable`, with reason `no_presence`. |
| `app-confirm-account-without-password.json` | `operator_presence_unavailable`, with reason `account_without_password`. The account has no password, so the person must set one first. |
| `app-confirm-operator-carrier-required.json` | The caller is not a trusted Alfonso Desktop connection. No prompt was shown. |

All refusals are daemon-origin error frames. Wait up to 290 seconds; cancelling
or closing the connection withdraws the prompt. Treat anything other than
`confirmed` as not confirmed. See the [control plane](../../docs/control-plane.md#appconfirm).

The daemon tests decode the samples and compare them to the production wire
bodies. `SHA256SUMS` covers the samples in filename order. To check the bytes,
run `sha256sum --check SHA256SUMS` in this directory. The repository's
`vectors/** -text` attribute preserves the bytes across platforms.
