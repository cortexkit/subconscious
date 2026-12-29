# Hub move v1

These samples come from the Entorhinal management handler. With
`hub-move-callosum/v1`, Direct and unscoped local `reserved:callosum` can admit
one hold at a time. A live same-key replay returns the original deadline. An
unused key receives `hub_move_held` while another hold is live, and an ended
key receives `request_key_reused` even when no hold is live. Keyed cancellation
clears only the matching live hold. Callosum must supply the key; Direct can
still clear a hold with `{}`. Paired computers may only read `hub.move_status`.

Status samples cover expiry, seeding, a fence, a pending join, and an unrecorded
hub. All times are milliseconds since the Unix epoch. A monotonic timer measures
the remaining hold once the process is running, so a wall-clock change does not
extend an active hold.

Claim generations are compared from the signed records. Role leases are not copied.
The first valid role preference to land wins: the signed preference has no ordering
field. A conflicting preference means one computer's old cache lagged; the operator
can set the preference again on the new hub.

`hub.move_status` states:

- `installed`: the store's hub is running and no hold, fence, or join is active.
- `seeding`: the connection has moved to a new hub whose records are still being copied.
- `fenced`: writes are blocked after a bucket reset or while the log tail is stalled.
- `backfill_incomplete`: the applied hub log or committed epoch is not yet retained.
- `join_pending`: a different fleet was noticed on the new hub and the join has not finished.

When `state` is `fenced` and the cause is known, `cause` names it: `lists_parted`
(the lists went apart after a common start), `bucket_reset` (the hub's list was
emptied or made anew while not seeding), `log_gap` (entries between the local
position and the hub's are missing), `signature_invalid` (a signature or member
episode could not be verified), or `record_unreadable` (an entry could not be
decoded or applied). `cause` is omitted when the cause is unclear or unknown, is
never `null`, and is omitted on every other state. The fourth `hub.move_status`
sample (index 3) is `fenced` without `cause`; the last five samples cover
`lists_parted`, `bucket_reset`, `log_gap`, `signature_invalid`, and
`record_unreadable` in that order.

`installed_hub_id` is null when no hub has been recorded yet; the reply then still
reports `installed` with `moves_held` false. `join_pending` covers the whole join
from the moment the different fleet is noticed until the apply finishes.

Regenerate `admit-move.json` and `cancel-move.json` with
`ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --all-targets --locked -- hub_move_served_vectors_and_monotonic_hold`.
`move-status.json` retains its published bytes. Verify all recordings with
`sha256sum -c SHA256SUMS` from this directory.
