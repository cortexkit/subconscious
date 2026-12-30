# A computer moves to another account

A person can sign a computer in to another account and keep its work. These samples show how
Connected Devices tells the service, and how the service tells each part. The contract is in
[`docs/control-plane.md`](../../docs/control-plane.md#a-computer-moves-to-another-account).
All ids are invented.

| File | Body |
| --- | --- |
| `set-waiting.json` | Connected Devices: the computer moved, and nobody has said yes yet. |
| `set-accepted.json` | The person keeps the work. |
| `set-none.json` | The computer never moved, or it went back before anybody said yes. |
| `set-check.json` | Would `accepted` be refused? Nothing changes. |
| `set-reply.json` | Written down, and every running part that provides `account-change/v1` has answered. |
| `set-reply-silent.json` | One part didn't answer in time. It's told again at its next registration. |
| `refused-parts-need-update.json` | An installed part keeps permissions and doesn't know this fact yet. |
| `tell-waiting.json`, `tell-accepted.json`, `tell-none.json` | The service tells a part: directly after its hello answer, and at each change. |
| `tell-unknown-state.json` | A state from a later version. A part treats it as `waiting`. |
| `tell-reply.json` | The part has written down what it does about it. |

The bodies are channel-0 JSON without frame headers. The test
`account_change_samples_are_the_real_bodies` in
`crates/subc-protocol/tests/account_change.rs` compares them with the types.
