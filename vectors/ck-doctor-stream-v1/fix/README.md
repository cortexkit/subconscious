# Fix samples

Invocation: `ck doctor --fix --json --stream --only <key>@<digest>[,...]`. The generator supplies validated fixture plans and module results, and exercises the confirmation path with a fixture prompt, not an OS dialog.

- `approved`: one module fix succeeds, the other refuses; includes the check after.
- `declined`: confirmation declined, no fixes applied.
- `cancelled`: stdin closes while the prompt is waiting, no fixes applied.
- `changed-plan`: a stale digest is skipped, and another selected fix succeeds.
- `all-skipped`: no fix is left to apply, so no prompt is raised.
