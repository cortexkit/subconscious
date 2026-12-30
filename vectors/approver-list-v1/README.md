# Devices that may approve on this computer

Each JSON file contains a channel-0 `request` and its `response` body.
Files beginning with `refuse-` have an ERROR response; the rest have a RESPONSE.
The device names are made up. The revisions are opaque and the timestamps can
depend on when the service ran. Do not copy them into a live request.

`start-anew.json` is the answer after a person's yes, `start-anew-nothing-to-do.json`
the one that comes without a question, and `refuse-start-anew-declined.json` the
one after a no.

`approver_client_vectors_are_handler_bodies` calls the daemon's control handler.
To record the bodies again, run this from the repository root:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- approver_client_vectors_are_handler_bodies
```

Without `UPDATE_GOLDEN`, the test compares the replies (except for revisions and
the time of the interactive yes) and checks the recorded `SHA256SUMS`.
