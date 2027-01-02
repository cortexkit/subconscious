# Update consent control examples

`operations.json` shows the three Connected Devices module calls, their
replies, and representative refusals. In `after_the_plan_changed` both calls
are now refused. `withdrawn_before_it_arrived` includes the signed time and
the later refusal of the delayed approval. `nothing_to_withdraw` gets a false
reply. The refusal `approver_waiting` comes while the device's key waits for a
person's yes at the computer; nothing of the approval is kept. The approval is signed with a test key; its public key and target
computer appear alongside the examples.

`hello-ack-update-consent.json` pins the capability in `subc_capabilities` on
a service that can keep approvals. The operation names alone do not indicate
support for these semantics.

Regenerate from the workspace root:

```sh
WRITE_UPDATE_CONSENT_VECTORS=1 scripts/test-daemon-lib.sh -- control::update_consent::tests::update_consent_
(cd vectors/update-consent-v1 && sha256sum hello-ack-update-consent.json operations.json > SHA256SUMS)
```
