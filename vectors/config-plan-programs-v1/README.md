# Service program plan samples

These are Linux recordings of replies to `config.plan` after hand edits while
Settings protection is on. The recorder calls the real control handler and plan
code. Each JSON file contains the reply, not the request.

| File | Change |
| --- | --- |
| `added.json` | A person's module is added. |
| `path-changed.json` | The module entry names another program file. |
| `file-changed.json` | The same program path has different contents. |
| `options-changed.json` | Only arguments and environment change. |
| `removed.json` | The module entry is removed. |
| `switched-off.json` | The module is disabled. |
| `release-replaced-by-hand.json` | A CortexKit release file is replaced by hand. |
| `reserved-capabilities-changed.json` | Reserved capabilities change, without a module change. |
| `two-at-once.json` | A person's module is added and a CortexKit program changes. |
| `questions.json` | For each case, what the system asks when the person approves it in Alfonso, without the program that asks. |
| `apply-after-file-changed.json` | `config.apply` refuses with `config_changed_since_review` after the program changes again. |

The recorder replaces the temporary home directory with `/home/me`, and uses
fixed values for digests that vary by run, device, inode and daemon incarnation.
The `raw` checksums of the fixed program contents are retained. For readability
it removes `plan.input_vector` and `plan.changeset.apply_plan.previous`,
`snapshot` and `reviewed_programs` when present. These are otherwise real
replies; the remaining members are not synthesized.

To regenerate on Linux and review the diff:

```sh
UPDATE_GOLDEN=1 scripts/test-daemon-lib.sh -- config_plan_program_samples_match_real_handler_bytes
```

Without `UPDATE_GOLDEN=1` the test compares the recorded bytes and SHA-256
checksums with the files here. Check the checksums separately with
`sha256sum --check SHA256SUMS` in this directory.
