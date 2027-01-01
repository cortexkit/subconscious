# Fix samples

Invocation: `ck doctor --fix --json --stream --only <key>@<digest>[,...]`. The generator supplies validated fixture plans and module results, and exercises the confirmation path with a fixture prompt, not an OS dialog.

- `approved`: the first fix succeeds and the second is refused. The check after
  still reports `vault/second` with the same plan digest; the command exits 1.
- `declined`: confirmation declined, no fixes applied.
- `cancelled`: stdin closes while the prompt is waiting, no fixes applied.
- `changed-plan`: `vault/first` is skipped because the requested digest is stale,
  and the fix for `vault/second` succeeds. The check after reports `vault/first`
  with its current plan digest. It is a warning, so the command exits 0.
- `all-skipped`: no fix is left to apply, so no prompt is raised.
- `part-progress`: the part sends two steps, one with counts, then reports its
  own result sentence after a successful repair.
