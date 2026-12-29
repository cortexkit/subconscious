# `ck machine` samples

What an app reads after CortexKit was copied to another computer: the objects of
[`ck --json machine`](../../docs/ck-json.md#ckmachinestatusv1) and the lines of
[`ck machine replaces-old --json --stream`](../../docs/ck-json.md#ckmachineeventv1)
and `use-again`.

| Sample | What happens |
| --- | --- |
| `status-copied.json` | The computer was copied, and nobody has answered yet. |
| `status-replaced.json` | Another computer took its place. |
| `status-copied-closed.json`, `status-replaced-closed.json` | The same two in released versions from core 0.25.63 on, see below. |
| `status-counts.json` | The person has chosen this computer, and the account hasn't confirmed it yet. |
| `out-of-date.jsonl` | The app names a state that isn't so any more. Nobody is asked. |
| `not-verified.jsonl` | The person says no to "Verify it's you". |
| `no-key.jsonl` | The saved keys don't open, and the person has no recovery key. The app answered `{"type":"answer","id":1,"way":null,"secret":""}`. |
| `cannot-tell.jsonl` | The vault couldn't say whether the saved keys open. The choice stays. |
| `store-locked.jsonl` | The system's password store is locked. The choice stays. |
| `recovery-key.jsonl` | The same command goes on with that choice. The first words are wrong, the second ones open the vault. |
| `use-again.jsonl` | A replaced computer is ready for sign-in. Only the vault and Connected Devices may run. |
| `status-needs-sign-in.json` | The new choice is saved, and the person can sign in or take it back. |
| `use-again-resumed.jsonl` | Running `use-again` again leaves the choice as it is and asks no new question. |

**`use_again` is closed in released versions from core 0.25.63 on**, because it deleted
Fonsos and chats. There, `can` is as in the two `-closed` samples, and `use-again` ends with an
`error` of the code `machine_use_again_not_yet` and the `outcome` `refused`, before anybody is
asked. The other samples of `use-again` show how it will work again. Core 0.25.55 to
0.25.61 still list it in `can`: don't offer it for them.

Apart from the two `-closed` ones, the samples come from the real `ck` and the real
service on Linux, with an injected computer id and scripted answers to "Verify it's you". The vault's two programs are stand-ins.
On a Mac, the text of `checking_vault` speaks of the login keychain. Times and the
version are normalized. Of the `progress` lines, only the last one is kept, because the
others depend on how fast the modules start.

To record them again on Linux and review the diff:

```sh
UPDATE_GOLDEN=1 cargo test --locked -p subc-core --features test-support,subc-daemon/dev-desktop-approval --test live_upgrade ck_machine_samples_come_from_the_command
(cd vectors/ck-machine-v1 && LC_ALL=C shasum -a 256 *.json *.jsonl > SHA256SUMS)
```
