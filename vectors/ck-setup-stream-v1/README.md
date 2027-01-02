# Setup stream v1 samples

These are stdout recordings of `ck setup --stream`, `ck setup --stream --choose`,
`ck setup operator-prompt --stream`, and the
`--bootstrap-desktop` downloader's error stream. See the
[wire contract](../../docs/ck-json.md#cksetupeventv1). The test CLI runs
ordinary setup against a signed fixture index, scripted daemon responses,
and a fake recovery import command. Fixture paths, the time-based log filename,
and the account number in administrator commands are replaced. Recovery words
appear on stdin only. The
`bootstrap-*` recordings use fixed diagnostics with the same stream serializer
as the small downloader.

| Recording | What happens |
|---|---|
| `full-install.jsonl` | Confirm a fresh install, choose the first computer, and choose search and voice models before either download starts. The voice model downloads in the background while setup goes on to the safety level. |
| `fresh-install-declined.jsonl` | The original confirmation page on a computer without CortexKit. The person cancels. The fixture lists fixed download sizes. |
| `resume-open-points.jsonl` | Setup opens by naming two points that still need an administrator. The person continues, leaves both for later, and is reminded that the kept vault needs its password after a restart. |
| `resume-check-restored-grant.jsonl` | Setup opens without a question and checks the installation. It finds and restores a missing permission, which it names in the summary. |
| `newer-parts-available.jsonl` | Two parts get a newer release during the install. Setup puts neither newer version in place and shows one `newer_parts_available` summary note. |
| `safety-timeout.jsonl` | Choose a safety level during a fresh install, but leave the approval question unanswered. The summary says so, and Setup can ask for a level next time. `ck safety set --json` reports `safety_level_reason: "timeout"` for the same refusal. |
| `search-unavailable.jsonl` | Add a computer, defer joining to the app, and acknowledge that local models are unavailable. |
| `first-install-app-alfonso.jsonl` | The setup that a first install hands over to the installed `ck` places the Alfonso app and names it in the last line. |
| `first-install-app.jsonl` | The same from a `ck` before 0.25.20, which called the part "Alfonso Desktop". It is kept as released and isn't recorded again. |
| `continued-first-install.jsonl` | After a failed Alfonso download, Setup retries the missing app and names it in the last line. |
| `continued-app-in-place.jsonl` | Setup continues with every part in place already; the last line still names the app. |
| `continued-failed-part.jsonl` | Alfonso cannot be installed in a continued first install, but the rest of Setup goes on. `start` and `summary` name the log with the exact cause. |
| `bootstrap-setup-running.jsonl` | Another installer holds the install lock; trying again may succeed. |
| `bootstrap-setup-unavailable.jsonl` | The install folder has files that setup doesn't know, so it changes nothing. |
| `bootstrap-download-progress.jsonl` | The small downloader says how far it is. The download breaks off once and starts at zero again. Then the downloaded `ck` begins its own stream with `start`. |
| `bootstrap-download-failed.jsonl` | The small first-install downloader cannot fetch CortexKit; trying again may succeed. |
| `bootstrap-list-unusable.jsonl` | The signed download list cannot be used. |
| `bootstrap-setup-too-new.jsonl` | Alfonso Setup is newer than the listed CortexKit. |
| `bootstrap-download-damaged.jsonl` | The downloaded archive fails verification and is removed. |
| `bootstrap-no-space.jsonl` | The disk is full during the first-install download. |
| `bootstrap-cannot-write.jsonl` | The small downloader cannot save its staging files. |
| `bootstrap-unsupported-computer.jsonl` | CortexKit has no target for this computer. |
| `bootstrap-other-ck.jsonl` | An unowned `ck` blocks first install without being changed. |
| `bootstrap-other-app.jsonl` | An Alfonso app that CortexKit did not install blocks first install without being changed. |
| `declined.jsonl` | Cancel the proposed install. |
| `leave-question.jsonl` | Dismiss confirmation with a null choice. |
| `could-not-continue.jsonl` | The release index is unreachable; setup tells the reader to see the log and try again. |
| `failed-part.jsonl` | An asset fails verification; the stream explains why the part isn't installed and `end.failed_parts` names it. Setup exits 0. |
| `stopped.jsonl` | Interrupt setup during an asset download. |
| `bad-command.jsonl` | Refuse malformed and out-of-state input without closing the question. |
| `macos-too-old.jsonl` | This Mac's macOS is older than CortexKit supports. Nothing is downloaded or changed. `--bootstrap-desktop` writes the same three lines. |
| `bad-args.jsonl` | Refuse a command-line flag that bypasses questions. |
| `plan-changed.jsonl` | Refuse to apply the confirmed plan after the installation changes. |
| `recovery-words.jsonl` | Ask for recovery words, retry after a refused entry, and import the next entry. |
| `stopped-recovery.jsonl` | Interrupt a recovery-word import and end after the vault restarts. |
| `update-first.jsonl` | The installed vault is too old for setup. One plan and one yes cover the update and the setup after it. |
| `update-first-declined.jsonl` | The update is not approved, so Setup stops without adding the requested part. |
| `update-first-dry-run.jsonl` | The same as a preview: a notice names the update, and nothing changes. |
| `update-first-failed.jsonl` | The update can't download its release, so setup ends with the update's error and hasn't begun. |
| `operator-prompt-done.jsonl` | Setup's last part on Linux: let CortexKit ask "Verify it's you". The administrator's password is accepted. |
| `operator-prompt-not-now.jsonl` | Leave that question; the part ends as `not_now` and setup as finished. |
| `operator-prompt-closed-window.jsonl` | Close the system's password window; the same result. An older rule was installed. |
| `operator-prompt-refused.jsonl` | The administrator's password is refused; the part is limited and setup finished. |
| `operator-prompt-no-password.jsonl` | It is allowed, but the account has no password that could be asked for. |
| `operator-prompt-with-alfonso.jsonl` | The rule is missing, and Alfonso and saved keys need a setting changed: one question and one password for both. |
| `operator-prompt-alfonso-not-now.jsonl` | Only that setting is missing. Leave the question; the state says what doesn't work. |
| `operator-prompt-saved-keys.jsonl` | The same setting on a computer without Alfonso. The texts speak only of saved keys. |
| `operator-prompt-saved-keys-not-now.jsonl` | The same, but the question is left. |
| `operator-prompt-all-three.jsonl` | The rule, the setting for Alfonso and saved keys, and bubblewrap are missing: one question with numbered headings, and one password. `headings` names their places in `body`. |
| `operator-prompt-packages.jsonl` | Only bubblewrap is missing. After the password, the part stays `working` with a new text while it is installed. |
| `operator-prompt-packages-not-now.jsonl` | The same, but the question is left. Nothing is installed. |
| `operator-prompt-packages-limited.jsonl` | bubblewrap is installed, and the module's own doctor still finds that commands aren't kept within their limits. |
| `operator-prompt-powershell.jsonl` | Windows without PowerShell 7: Setup installs it with winget. No `prompt` line comes, because Windows asks nothing. |
| `operator-prompt-powershell-not-now.jsonl` | The same, but the question is left. Nothing is installed. |
| `operator-prompt-powershell-limited.jsonl` | winget succeeds, and the module's own doctor still finds no shell that it can use. |
| `operator-prompt-alone-done.jsonl` | `ck setup operator-prompt --stream`: that part without the rest of a setup. The administrator's password is accepted, and settings protection, which waited for this, is turned on. |
| `operator-prompt-alone-not-now.jsonl` | The same, but the question is left. Nobody is asked for a password, and `end` has exit code 0. |
| `operator-prompt-alone-limited.jsonl` | The same, but the administrator's password is refused. `end` has exit code 0 here, too. |
| `operator-prompt-alone-needs-administrator.jsonl` | The same, but this account is no administrator. The last `part` has `reason` and, in `command`, what an administrator can run. The account's number in it is replaced by 1000. |
| `operator-prompt-alone-nothing-missing.jsonl` | The same on a computer where nothing is missing, as always on macOS. The row's action is `keep`, and no question follows. |
| `protection-on.jsonl` | The end of a complete setup turned settings protection on. `summary` has the optional member `settings_protection` with `state` `on`. |
| `protection-part-down.jsonl` | A kept part isn't running, but settings protection turns on. The part is `done` with `running: false` and a `sentence`, which also appears in the final notes and `end.installed_with_problems`. Setup exits 0. |
| `protection-missing-part.jsonl` | One download fails and another part installs. Settings protection turns on despite the missing part, and `end.failed_parts` names it. |
| `protection-not-standard.jsonl` | It stays off, because something here isn't as CortexKit sets it up. `reason` holds at most two finished sentences for the person. |
| `protection-nobody-to-ask.jsonl` | It stays off, because nobody can be asked on this computer yet. |
| `dry-run.jsonl` | Show the plan without asking questions or applying changes. |
| `choose-add.jsonl` | Tick Magic Context and install it. |
| `choose-remove.jsonl` | Untick AFT; confirm the removal and report that its data and settings stay. |
| `choose-remove-all.jsonl` | Untick every unlocked part; list each removal in its own confirmation sentence. |
| `choose-mixed.jsonl` | Install Magic Context and remove AFT in the same run. |
| `choose-motor-declined.jsonl` | Remote Builds starts unticked. Tick it to see its optional row in the plan, then cancel. |
| `choose-chat-bots-needs.jsonl` | Chat Bots starts unticked. Selecting it without Agent Coordination is refused; Setup asks again. |
| `choose-needs-missing.jsonl` | Show an installed part with a missing dependency; the missing dependency starts ticked. |
| `choose-leave.jsonl` | Leave the checklist with `choices:null` without planning. |
| `choose-leave-choice-null.jsonl` | Leave the checklist the same way using the single-choice `choice:null` form. |
| `choose-unchanged.jsonl` | Submit the installed set; report no change without planning or confirming. |
| `choose-refused.jsonl` | Choose a part without its dependency; refuse the set and ask again with a new question ID. |
| `choose-bad-answer.jsonl` | Reject an integer `choice`; accept a corrected answer to the same question. |
| `choose-stop-during-remove.jsonl` | Stop during the second removal, undo the first removal, and exit 130. |
| `choose-stop-during-add.jsonl` | Stop during an install after a removal commits; undo only the install and exit 130. |
| `choose-not-installed.jsonl` | Refuse before observation because the vault is not installed. |
| `choose-needs-repair.jsonl` | Refuse before observation because Core's NATS migration is pending. |
| `add-computer-code.jsonl` | The Credential Vault, Connected Devices, and CortexKit account are ready. The window can start making a code. |
| `add-computer-sign-in.jsonl` | The same three parts are ready, but the account program is too old to show a code. |
| `add-computer-part-failed.jsonl` | Connected Devices isn't ready. No `add_computer` event comes; Setup still leaves the `join_computers` note. |

The failure, limitation, and protection recordings include causes beside their original text.

On x86-64 Linux, the tests compare every current recording. `first-install-app.jsonl`
is the exception: it came from a version before 0.25.20 and is kept for readers.
Run the comparisons from the repository root:

```sh
cargo test -p subc-core --test ck_cli -- setup_stream:: setup_over_old::
cargo test -p subc-core --lib --features test-support setup::bootstrap_error::
```

To record the samples again on x86-64 Linux:

```sh
CK_RECORD_SETUP_STREAM="$PWD/vectors/ck-setup-stream-v1" \
  cargo test -p subc-core --test ck_cli -- setup_stream:: setup_over_old::
CK_RECORD_SETUP_STREAM="$PWD/vectors/ck-setup-stream-v1" \
  cargo test -p subc-core --lib --features test-support setup::bootstrap_error::
(cd vectors/ck-setup-stream-v1 && sha256sum README.md *.jsonl > SHA256SUMS)
```

The comparisons keep the first and last progress event for each download. In
`full-install`, `newer-parts-available`, `safety-timeout`, and `search-unavailable`,
the sizes of the Core and Credential Vault fixture executables depend on how
they were built. The tests compare the rest of the output, check the event sequence,
and skip intermediate byte counters whose arrival depends on download speed.
For desktop handoff samples, the tests check the reported digest against the
signed fixture index, then leave that value out of the comparison because the
index uses a different local port and timestamp each run.
