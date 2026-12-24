# Checking new programs before an update, v1 samples

`config.program_check` on channel 0: `ck upgrade` asks it about every new
program before it stops the first module. See
[the control plane](../../docs/control-plane.md#checking-new-program-files).

Each file has a `request` and its `reply`, recorded from the service's real
handler. The module `a` runs an invented program, and the signed release lists
name invented versions. The temporary folder reads `/home/example`.

| File | What it shows |
| --- | --- |
| `approval-off.json` | Settings protection is off (`stamped` is false). Everything is admitted, and no file is read. |
| `approval-on.json` | A request without modules, which only asks whether Settings protection is on. |
| `admitted.json` | The new file is a release that the newest list names. |
| `needs-approval.json` | No release list names the new file. `stopped` is what `supervisor.list` would say after a refused start. |
| `withdrawn-version.json` | The same release as in `admitted.json`, after a newer list withdrew it. |
| `other-user.json` | A connection of another user gets no answer, as for `config.status`. |

A sample that a release tag contains never changes. Add a new file instead.

Regenerate on Linux from the repository root, then inspect the diff:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- program_check_samples_match_real_handler_bytes
```

Without `UPDATE_GOLDEN`, the same test compares every file and `SHA256SUMS` byte
for byte.
