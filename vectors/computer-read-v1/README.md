# Computer snapshots, v1

`snapshots.json` contains portable objects and examples of the channel-zero
reply and stream bodies. A read reply puts `op` beside the object members.
Each watch frame carries `kind: "status"` and the complete object in `status`.
The SDKs hand out only the portable object. The three watch frames show the
initial reading, changed part status, and a running update. One state shows the
end of an update after which a part is worse than before.

`two_approvals_before_start` shows two usable approvals sorted by device
fingerprint. `after_two_approvals_one_run_starts` shows that neither remains
in the snapshot after the run begins; the run itself names the device that
approved it and the signed time.

`notes.json` shows a cached `computer.notes` reply with its own entries, another
that only references that row, a bounded reply that keeps the latest note and
marks older notes missing, and the unknown-part refusal.

`size-limit.json` exercises the bound with a sentence made from repeated
multibyte characters. The ellipsis is itself part of the bounded object. No
part is removed to meet the bound.

The figures are invented. The current service doesn't decide `no_room`: the
backup size and disk free space are not both present in its cached update
check. That case has no daemon sample.

Regenerate the samples with the actual daemon projection and framing:

```sh
WRITE_COMPUTER_READ_VECTORS=1 bash scripts/test-daemon-lib.sh -- control::computer::
(cd vectors/computer-read-v1 && shasum -a 256 notes.json size-limit.json snapshots.json > SHA256SUMS)
```
