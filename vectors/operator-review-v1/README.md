# Operator review v1: daemon-side vectors

[`samples.json`](samples.json) contains 15 numbered samples. Each named case is
independent. Cases use synthetic identities, fixed request IDs and deadlines,
and test-only correlations. They start with a permitted module and a live local
route unless a `route_binding` context overrides it. Desktop watches and
Connected Devices registrations are absent at the start of each case.

[`service-samples.json`](service-samples.json) adds daemon-authored reviews
and module display-name projections. Each service review records the control
request, fixed carrier fields and exact unpadded canonical bytes and digest.
`opened_by` names the asking computer, because a paired device shows it too.
The recorded `review` is carried as `canonical` on a Desktop watch. The name
samples record the projected catalog fields and exact local prompt text.

## Reading the cases

- `frame` steps describe channel-0 exchanges. `direction` is relative to the
  daemon. `peer` and `correlation` identify the connection and request stream.
  `type` is the frame kind; `subscription: true` sets the watch request flag.
  `body` is the literal JSON body; `CANCEL` has no body. An ERROR exemplar with no
  `message` asserts only the code and detail, not the human-readable message.
- `context` steps describe the synthetic setup, stimulus, or expected local
  effect, not extra wire fields. For example, `set_wall_clock` changes only the
  wall clock, and `expect_no_frames` checks that the preceding stimulus (such
  as a late provider result) produced no frames.
- `canonicalize` freezes the supplied daemon fields with the case's
  `operator.confirm` summary and review. `canonical_bytes` counts UTF-8 bytes
  including the header. For an accepted review, `canonical` is unpadded
  base64url of RFC 8785 JSON, `review_digest` is lowercase SHA-256 hex, and
  `check_code` is its first six hex digits, uppercased and grouped in threes.
  Rejected oversized inputs give only the byte count; they have no digest,
  check code, or transport body.

The post-admission daemon frames are **recorded by hand**. S9/S10 replay these
against the real daemon and must fail on any byte difference in the asserted
frame fields. Compare the JSON bodies independently of object member order and
insignificant whitespace. Compare canonical payload bytes exactly. The step
order describes the scenario, not a global delivery order across separate
connections or correlations. Ordering within a watch, including its snapshot,
is significant.

## Samples

| # | Case | What it shows |
|---|---|---|
| 1 | Small canonical review | UTF-8 and JSON escaping, an entry with `detail`, an empty section, canonical bytes, digest, and check code. |
| 2 | Canonical size boundary | Exactly 65,536 bytes including the header is accepted; its entries have no `detail` member. Appending one ASCII byte to the last label, still within its own limit, is refused as `too_large`. |
| 3 | Same summary, different reviews | Only the review detail changes; with all other header fields fixed the two digests and check codes differ. |
| 4 | Private validation refusals | All ten `operator_review_invalid` reasons, including null and wrong-shaped review, null versus empty detail, and a nested unknown key. Each input contains a sentinel (sometimes also the unknown key) that must not appear in output. The path for an unknown member points to its containing object. |
| 5 | Desktop snapshot and approval | A watch receives a snapshot with an open review, then a fresh press and successful OS check produce the bound `confirmed` module response and `ended` with reason `answered`. |
| 6 | Busy slot | Another prompt holds the only slot. The first press gets `busy` without queuing; a fresh press succeeds after release. |
| 7 | Cancel then decline | OS cancellation returns `check_failed`, leaving the review open. Only the subsequent explicit Decline ends it with module refusal `operator_declined` / `person`. |
| 8 | Paired device wins | A verified paired answer wins while the local OS prompt is up. The prompt is cancelled, the watch sees `ended` / `answered`, and the pending answer gets `not_open`. Its late OS success changes nothing. |
| 9 | Answering connection closes | Its prompt attempt dies. A new watch generation sees the same review in its snapshot. The old attempt's late success changes nothing; a new press can succeed. |
| 10 | Desktop mark revoked | The watch sees `ended` / `withdrawn_here`. An answer already in the OS check gets `not_open`; an answer frame arriving after revocation gets ERROR `operator_carrier_required`. |
| 11 | Wall-clock expiry | The wall clock reaches the deadline while the monotonic deadline is still ahead. The module gets `timeout`; the watch sees `ended` / `expired`. |
| 12 | End inside the snapshot | The daemon counts one review at `snapshot_begin`, sends its `ended` in place of `open`, and then `snapshot_end`. `count` is still one. |
| 13 | Paired-device approval | An any-device `presence.request` carries the review; a verified `presence.review_answer` binds the digest and device. The module gets `answered_on: "paired_device"` and `device`. |
| 14 | Device route | The single-device request targets only the phone that opened the route, even with a Desktop watch present. Approval yields `answered_on: "this_device"` and `device`. If that device's live watch cannot take reviews, Connected Devices answers its leg `review_unsupported` and the module gets `review_unsupported`. |
| 15 | No review surface | Connected Devices supports only the older any-device request, and there is no watch. The daemon sends no review to either surface and refuses `review_unsupported`; a free OS prompt slot cannot substitute. |
| 16 | Daemon restart review | CortexKit asks to restart Example Module, with its structured module ID and the requester, here a program that CortexKit can't identify. |
| 17 | In-place upgrade review | CortexKit names the update. By default, a review shows neither the checksum of the new program nor the process number of the asking one; the `question_details` setting adds both. |
| 18 | Module-control grant review | CortexKit states the grant's scope and its 30-minute, connection-bound lifetime. |
| 19 | Reserved display name | A module claiming `CortexKit` appears by its ID in the catalog and prompts. |
| 20 | Reserved display name and ID | Look-alike letters and spaces also match; when the ID is reserved too, the catalog and prompts say `a module` without changing the structured ID. |

## Verification

Run `cargo test -p subc-protocol --test operator_review_vectors` for checksums,
canonical bytes and carrier bindings, protocol validation refusals, and checks
on the recorded exchanges. This test does not run a daemon: it replays the
protocol-owned validation and checks the expected frame shapes, correlations,
and reasons for the recorded post-admission scenarios. `scripts/gate.sh fast`
also checks the published file checksums.
`scripts/test-daemon-lib.sh -- service_review` replays the service samples against
the real control, watch, relay and catalog handlers.
