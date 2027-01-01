# Computer snapshots, v1

`snapshots.json` contains portable objects and examples of the channel-zero
reply and stream bodies. A read reply puts `op` beside the object members.
Each watch frame carries `kind: "status"` and the complete object in `status`.
The SDKs hand out only the portable object. The three watch frames show the
initial reading, changed part status, and a running update.

`size-limit.json` exercises the bound with a sentence made from repeated
multibyte characters. The ellipsis is itself part of the bounded object. No
part is removed to meet the bound.

The figures are invented. The current service doesn't decide `no_room`: the
backup size and disk free space are not both present in its cached update
check. That case has no daemon sample.

Regenerate the samples with the actual daemon projection and framing:

```sh
WRITE_COMPUTER_READ_VECTORS=1 bash scripts/test-daemon-lib.sh -- computer_read_vectors
(cd vectors/computer-read-v1 && shasum -a 256 snapshots.json size-limit.json > SHA256SUMS)
```
