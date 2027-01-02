# The keys that may approve on this computer

These samples show the operations with which Connected Devices tells the service which keys
may approve on this computer, and the proof beside a yes. The contract is in
[`docs/control-plane.md`](../../docs/control-plane.md#keys-that-may-approve). All names,
keys and digests are invented; the signature is only a form, not a real one.
[`cortexkit-approval-statement`](https://crates.io/crates/cortexkit-approval-statement) has
recorded statements with signatures that verify.

| File | Body |
| --- | --- |
| `take-over.json` | Connected Devices' first message on each registration: every key it has. |
| `take-over-empty.json` | The same without any device. It counts as well. |
| `take-over-taken.json` | The keys were taken over now. `notice` names the devices; it stands in every answer until it was shown. |
| `take-over-already-taken.json` | The service has its list already. It answers with it and takes nothing from the request. |
| `offer.json` | A device registers its key at this moment. |
| `offer-taken.json`, `offer-waits.json` | Its yes counts, or it has to wait until a person says yes to the key. |
| `offer-added-by.json` | The same for an app, with the computer that vouches for it. One key is taken this way if that computer's place has `"app"` in `may_add`. |
| `place.json`, `place-reply.json` | The device that adds this computer with a code gets the place for its first key. The answer is the same body. |
| `place-refused-not-confirmed.json`, `place-refused-key-invalid.json` | The bodies of the two refusals: the computer isn't new and no person has said yes, or a member has another form. |
| `end-device.json`, `end-key.json`, `end-reply.json` | A device isn't paired any more, or one key ends. |
| `read.json`, `read-reply.json` | Read the service's current list and its opaque revision without changing it. |
| `read-reply-removed.json` | A person took the first key off the list. It can't approve, but it is listed until `approver.end`. |
| `changed.json` | A best-effort push to Connected Devices, if it names `approver.changed/v1` in its hello's `control_ops`. |
| `announced.json` | The notice was shown. The answer is the same body. |
| `confirm-pairing.json`, `confirm-own-key.json` | `operator.confirm` for a pairing, and for the key of Alfonso on this computer. |
| `confirm-start-anew.json` | `operator.confirm` for a new identity of this computer, whose yes also starts the list anew. The service adds a sentence to the question; see [`operator-confirm-answer-at-v1`](../operator-confirm-answer-at-v1/README.md). |
| `confirm-place-adder.json` | `operator.confirm` before this computer shows a code. The yes allows one `place.json` within 30 minutes. The service adds a sentence to this question, too. |
| `proof.json` | The member `proof` of `consent.answer`, of the answer to `presence.request` and of `presence.review_answer`. |
| `hello-ack-approver-ops.json` | The approver operations in the service's hello answer when a settings store is configured. |

The bodies are channel-0 JSON without frame headers. The test
`approver_samples_are_the_real_bodies` in `crates/subc-protocol/tests/approver_vectors.rs`
compares them with the types. `approver_place_refusals_are_the_recorded_ones` in the daemon
compares the two refusals with its real answers. The daemon separately checks the approver entries in the hello answer.
