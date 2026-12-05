# Computer-pair device-approval reply vectors v2

`pair-replies.json` holds three reply bodies recorded from the account
service's real rendezvous routes on a fixed clock, copied unchanged from its
published pair route samples, version `v2`:

- `approvals_list`: an approving computer's list with one `roster: pair` card;
- `approval_challenge`: its approve challenge with `target_roster: pair` and
  the `machine` member;
- `status_after_collect`: the joining computer's status after both halves
  collected (`state: active`, `access_ready: true`).

The account service publishes these samples beside its pair transcript
vectors in a repository that isn't public, so this folder keeps the exact
reply bytes the tests read. Each `body` is the exact reply text as a JSON
string. Every key, id and token
is public test material. The transcript vectors are in
`../device-approval-pair-v1`. There is no local generator; `SHA256SUMS` must
match.
