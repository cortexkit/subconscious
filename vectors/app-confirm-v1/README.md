# App confirmation v1 samples

These channel-0 JSON bodies omit the frame headers. Only a trusted Alfonso
Desktop connection can request a local prompt. The daemon owns the prompt
text and supports `delete_account` and `approve_for_computer`.

| File | What it shows |
| --- | --- |
| `app-confirm-request.json` | The request to confirm account deletion. |
| `app-confirm-approve-for-computer-request.json` | The request to confirm an approval for another computer. |
| `app-confirm-confirmed.json` | The person confirmed either valid request. The reply contains no token. |
| `app-confirm-approve-for-computer-bad-computer.json` | The computer name has leading whitespace. |
| `app-confirm-approve-for-computer-bad-summary.json` | The summary contains a newline. |
| `app-confirm-invalid-control-body.json` | The reply to either invalid request. No prompt was shown. |
| `app-confirm-operator-declined.json` | `operator_declined`, with reason `person`. |
| `app-confirm-backoff.json` | `operator_declined`, with reason `backoff` and a full ten-minute cooldown remaining. |
| `app-confirm-no-presence.json` | `operator_presence_unavailable`, with reason `no_presence`. |
| `app-confirm-operator-carrier-required.json` | The caller is not a trusted Alfonso Desktop connection. No prompt was shown. |

All refusals are daemon-origin error frames. Wait up to 290 seconds; cancelling
or closing the connection withdraws the prompt. Treat anything other than
`confirmed` as not confirmed. See the [control plane](../../docs/control-plane.md#appconfirm).

The daemon tests decode the samples and compare them to the production wire
bodies. `SHA256SUMS` covers the samples in filename order. To check the bytes,
run `sha256sum --check SHA256SUMS` in this directory. The repository's
`vectors/** -text` attribute preserves the bytes across platforms.
