# Approval cards without an end

These samples show the `consent/v1` request and its answers for a card that waits
until somebody answers it, also for days. The contract is in
[`docs/control-plane.md`](../../docs/control-plane.md#approval-cards-on-a-paired-device).
All names, digests and values are invented. The plan is an empty one, because
only the members around it matter here.

| File | Body |
| --- | --- |
| `request.json` | The request to a surface that advertises `consent.waits/v1`: `waits` is `true`. The card has no end. |
| `request-replaces.json` | A request whose card takes the place of a waiting one: `replaces` names the digest of the earlier card. |
| `request-older-surface.json` | The same request to a surface that doesn't advertise `consent.waits/v1`. Neither member is there, and the digest is the same. |
| `response-approved.json` | A person said yes. |
| `response-declined.json` | A person said no. The service puts the approved files back. |
| `response-expired.json` | The card ended without a person's answer, also because another one took its place. The files stay as they are. |
| `error-approval-plan-too-large.json` | An `ERROR`: the plan doesn't fit on a card. The service doesn't ask again for this plan. |
| `error-approval-surface-unavailable.json` | An `ERROR`: nobody can answer yet. The service asks again later. |

After a restart the service doesn't know the digest of a card it filed before. If
the changes are different by then, its new request carries no `replaces`, and the
surface shows two cards until the older one is withdrawn: two minutes after the
connection is back, because no request names its digest. A yes to it approves
nothing, because the service refuses an answer for a digest it didn't ask about.

The bodies are channel-0 JSON without frame headers. The test
`config_wire_consent_waits_v1_samples_are_the_real_bodies` in
`crates/subc-protocol/tests/config_wire.rs` compares them with the types that the
service and a surface use.
