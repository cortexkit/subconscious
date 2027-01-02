# Hub join stream v1 samples

Sample set v1.1 adds split-list reconciliation, and v1.2 adds the parts and computers
that are in the way of it. v1.6 has new sentences: they say "main computer" and "in sync"
instead of speaking of shared lists. v1.7 adds structured blocker details and
computer identities, and shows a review of this computer's own earlier state.
The event schema stays v1.

These are stdout recordings of `ck hub join <computer> --stream`. See the
[wire contract](../../docs/ck-json.md#ckhubjoineventv1). The real code writes them
against scripted replies of the modules. "Studio" is the other computer. The
`version` in `start` is fixed, because it changes with every release.

| Recording | What happens |
|---|---|
| `one-stays-one-merges.jsonl` | Two Fonsos come along, one of them with a new name. One becomes one with another, and one stays behind, so a second question comes after the report. |
| `renamed.jsonl` | A Fonso gets a new name. That alone doesn't ask again. The report has a member that `ck` doesn't know. |
| `empty.jsonl` | A computer with nothing of its own, without `--yes-if-empty`. |
| `empty-yes.jsonl` | The same with `--yes-if-empty`. The other computer has something and doesn't join, so this one does, without any question. |
| `both-empty-joins.jsonl` | Two empty computers. This one joined the account later, so it joins at once. |
| `both-empty-stays.jsonl` | This one joined the account first. The other one chooses it. |
| `both-empty-crossed.jsonl` | Both chose each other. This one goes back to itself and stays. |
| `both-empty-crossed-asked.jsonl` | The same, but Connected Devices wants "Verify it's you" for each choice. |
| `not-now.jsonl` | "Not now" before anything changed. |
| `not-now-null.jsonl` | The same with a null choice. |
| `stdin-closed.jsonl` | The app closes stdin while the question is open. |
| `not-now-after-report.jsonl` | "Not now" after the report. This computer uses the other main computer already. |
| `resume-waiting.jsonl` | `--resume` goes on from there. |
| `resume-applying.jsonl` | `--resume` follows a join that runs. |
| `second-start.jsonl` | The ordinary command, while the join runs already. |
| `nothing-to-join.jsonl` | `--resume` without a join. |
| `already-joined.jsonl` | Both computers share one main computer already. |
| `report-changed.jsonl` | The report changes once before it is confirmed. A Fonso stays behind in the new one, so the question comes. |
| `continues.jsonl` | The time limit is reached, and the join goes on by itself. |
| `bad-answer.jsonl` | Three malformed answers, then a good one to the same question. |
| `declined.jsonl` | "Verify it's you" is declined when the hub is chosen. Nothing has changed. |
| `declined-join.jsonl` | It is declined when the join is confirmed. |
| `part-not-answering.jsonl` | A part of CortexKit on this computer didn't answer when the hub was chosen. Nothing has changed. |
| `other-computer-names-its-hub.jsonl` | Right after a pairing, the other computer first has to say which main computer it uses. |
| `other-computer-silent.jsonl` | It doesn't say it and isn't connected. |
| `no-report-in-time.jsonl` | The hub is chosen, but no other computer lets this one in within three minutes. |
| `lists-parted.jsonl` | An older service cannot compare the lists. The join ends within a few seconds and names the update. |
| `split-paused.jsonl` | Four invalid answers are refused. The accepted join ends with permissions paused. |
| `split-paused-blocked-parts.jsonl` | The same end, found with `--resume`. A part on this computer hasn't paused its shared permissions yet either. |
| `split-blocked.jsonl` | A hand-made unknown blocker stops the join before any question. |
| `split-computers-too-old.jsonl` | Two other computers need a newer CortexKit first. Their names are known, but their fingerprints aren't. |
| `split-remove-again.jsonl` | The computer to remove again has a name and a fingerprint. The comparison runs again after removing it. |
| `split-blocker-details.jsonl` | The same computer reappears after removal, and two parts haven't paused their shared permissions. There is one detail for the computer and one for the parts. |
| `split-earlier-state.jsonl` | This computer is the main computer and is out of sync with an earlier state of itself. The named join goes straight to the comparison. |
| `split-changed.jsonl` | A changed row is shown again; the answer to an unchanged removal is kept. |
| `split-stale-twice.jsonl` | Another change after confirmation ends the join. |
| `split-permission-recovery-unavailable.jsonl` | Connected Devices cannot help recover permissions. |
| `split-guards-pending.jsonl` | After the confirmation, two parts on this computer haven't paused their shared permissions. `ck` has no name for one of them, so its ID is there. |
| `split-parts-not-paused.jsonl` | The same two parts haven't paused before the preview either. `ck` waits about 10 seconds for them, then ends the join without a preview or a question. |
| `split-devices-not-ready.jsonl` | Connected Devices on this computer isn't ready yet, so the join is refused before it begins. |
| `split-unknown-refusal.jsonl` | The join is refused with a code that `ck` doesn't know. Nothing was joined, and the refusal's own message says why. |
| `pending-changes.jsonl` | This computer has changes that aren't saved yet with the main computer it used before. |
| `contents-unread.jsonl` | It can't be read what this computer has. |

Failures carry `causes` beside their original text; the report puts causes on the rows for Fonsos that stay behind.

Split-list fixtures replay recorded Fonsos and Projects replies. The pending
status, stale and blocker variants, the blocked parts, and the refusals other than
`permission_recovery_unavailable` are hand-made; permission preview
and override replies used by the terminal tests are also hand-made.

The test compares every recording byte for byte:

```sh
cargo test -p subc-core --bin ck ck_hub::tests::join_stream::
```

To record them again:

```sh
CK_RECORD_HUB_JOIN_STREAM="$PWD/vectors/ck-hub-join-stream-v1" \
  cargo test -p subc-core --bin ck ck_hub::tests::join_stream::
(cd vectors/ck-hub-join-stream-v1 && sha256sum README.md *.jsonl > SHA256SUMS)
```
