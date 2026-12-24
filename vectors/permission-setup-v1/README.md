# Which program needs a macOS permission, v1 sample

`permission.setup_resolve` on channel 0: Alfonso Desktop asks which installed file it
lets a person drag into System Settings. See
[the control plane](../../docs/control-plane.md#which-file-a-person-drags).

The values are invented. The service's own code writes the reply.

| File | What it shows |
| --- | --- |
| `resolve-reply-in-app.json` | The program lies inside an app of its module. `path` is the regular file, with links resolved, and the app is the folder in it that ends in `.app`. |

A reply for a plain program file, and the bodies of the other `permission.setup_*`
operations, are in `crates/subc-control/tests/golden/permission_setup.jsonl`.

A sample that a release tag contains never changes. Add a new file instead.

Regenerate from the repository root, then inspect the diff:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- a_reply_for_a_program_in_an_app_matches_its_sample
```

Without `UPDATE_GOLDEN`, the same test compares the file and `SHA256SUMS` byte for byte.
