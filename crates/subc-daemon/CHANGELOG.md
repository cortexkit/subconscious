# Changelog

## 0.84.18

- Deliver Catalog page requests from `app.open` to a trusted Alfonso connection. If no watch can take the page, the newest request waits for up to 60 seconds.
- On Windows, an update that you started from another computer no longer ends with "Start the update again to finish it" after all parts were updated.
- A module can pass a confirmation back to the terminal of the command that called its opener module. This changes where the question appears, not who may ask or which actions can skip it. Closing either route withdraws the question.
- On Linux with Settings protection off, the service sometimes could not tell which version of the Credential Vault ran. `ck upgrade` then took its update back although it had worked.
- When the service refuses a module's registration, the module hears why, and the log says it. Until now, most of these answers were lost because the channel closed first, and only "connection closed" was left.

## 0.84.17

- If CortexKit can no longer confirm the file or folder whose settings you approved, it asks you to approve the change again.

## 0.84.16

- On Linux, Alfonso and `ck module list` show the version of Credential Vault, too.
- Local MCP Servers is shown as part of CortexKit, which brings its updates, and no longer as part of Service Connections.
- The questions and the status of a restore speak of parts, not of modules, and name the lost computer if the account confirms its name.
- A restore waits for Credential Vault to open, even after a power cut, and goes on by itself when the vault is ready.
- The computer or phone with which you add a new computer by code may then also approve what the new computer asks for, as the page on which you confirm it says. Until now its key only waited, and nobody was told. On a computer that isn't new, the question before the code is shown says so.
- An app on that device can approve, too, if it's offered by the device within 24 hours and the pairing allows apps.
- If a device that isn't allowed to approve yet asks this computer for an update, this computer asks whether to allow the device. Until now the device only heard that it can't approve.

## 0.84.15

- For ten minutes after an update ends, apps can see which previously healthy parts fail or recover, even after `ck upgrade` has finished.
- The log names a module that isn't well when its report changes, and once an hour while it stays the same. Until now it got the same line every 30 seconds. It also says when the module is well again.
- Every `app.open` is in the log with its answer, the process it names and who asked.
- Settings now recognizes Chat Bots as a standard CortexKit module when installed from a CortexKit release.
- On Windows and Linux, the running app can ask to be opened again when it exits. The service waits up to 20 seconds and logs the outcome.
- `restore.active` names in `waiting` the modules that an unfinished restore still has to bring back, so that no backup mixes two computers.
- On a Linux server, `ck config apply` can ask about a new entry of a group of settings, such as one more provider in AI Model Routing. Until now it said that this computer can't ask about the change.

## 0.84.14

- An Alfonso that isn't a released one and approves changed settings is told so (`person_only`, `app_not_released`), and the change goes on waiting. Until now it heard that the change waits, and the plan was dropped.
- When you start a part again, its health no longer counts crashes from before the start. If the part keeps crashing, those new crashes still count.
- Keep signed update approvals separately per device; recheck them at start, remember withdrawals received first, and retire approvals after key removal or any run. Recover unusable approval files without replaying old statements.
- Advertise `update-consent/v1` on installations that can keep approvals, show usable approvals in `computer.read`, and attribute a run only to a matching service start. Share the effective remote-update policy with the worker.
- `plan_unknown` says that the settings changed since, and how to see what waits now.
- Ignore invalid and far-future update journal names when finding the newest run.

## 0.84.13

- Backup and Restore can show when a part hasn't answered yet and use the part's own words for tasks left after the restore.
- Keep a paired device’s signed update approval and start the approved plan in its own process.
- Parts can check whether a restore fits before other downloads begin. If an early check refuses, no parts or settings are placed, and the person sees the part's reason. The restore question counts each item only once and names all parts that hold it.
- Status and the question about taking a restore back can show the backup's name after its computer leaves the account. That name doesn't change which computer the service can remove.

## 0.84.12

- The log no longer holds mail addresses that stand in a question (`operator_confirm_audit`).
- The desktop app can read and follow the CortexKit service's own log, including redirected stderr, with `supervisor.logs` and `supervisor.logs_subscribe`.
- The supervisor reports module versions when the program matches the installer receipt, without making a list request wait for disk reads.
- `updates.status` passes on the parts that ran well before an update and don't at its end.
- Report this computer's parts, health, resources and update status to local apps and Connected Devices, without local process or installation diagnostics. `updates.status` now reports progress during a running update.
- Read the notes of one waiting update separately, without sending release notes with each status snapshot.

## 0.84.11

- A `$schema` line in a module's settings file no longer keeps Settings protection from going on without a question. It tells an editor where to look up the settings, and older installers wrote it.
- The service finishes pending updates to the extension for your own Chrome and checks again so the reminder goes away.

## 0.84.10

- On Linux and Windows, an app that the service opens gets the address of the service's release list, if it has another one (`CK_RELEASE_INDEX_URL`). The app starts `ck` for an update, and the two used different lists.

## 0.84.9

- After an update, a plan has no row any more for each part whose new version looked at the approved settings (`policy_changes` with the path `reviewed_program`). Nobody decides about them, and Alfonso up to 0.5.0 offers no "Approve" for a plan with such a row. What the plan records stays in `apply_plan.reviewed_programs`.
- A module that is being restarted is expected back, also in the moment when its new process has started and not registered yet. A waiting call was told that the module had stopped, and gave up.

## 0.84.8

- A new computer starts using the message hub of the other computers by itself, once one of them can be reached: every ten minutes the service runs `ck setup join --continue --retry --json`, as long as `ck` has left a note that this is still to do.

## 0.84.7

- When nobody could be asked about a change of the settings, the refusal says why: for example, that this account has no password. It said that another question had perhaps taken its place.

## 0.84.6

- In a restore, a part finds its empty undo folder already when it prepares its data.
- The way back of a restore still works after the computer was restarted with another disk attached.
- With Settings protection on, a module that refuses a safety level or has a broken settings file is left out. The other modules can take the level with one approval.
- When a part was told to stop and killed, and the service still doesn't see its process end, the log says so once a minute, with the part, its process ID and how long the service has waited. It used to wait in silence, and the log didn't show why a part stayed off.

## 0.84.5

- On a Mac, a part that the service took over in an update without a restart starts again when it has ended. Rarely, the service missed the end of the old program and waited for it forever; the update then failed with "completion did not become healthy" and the part stayed off until CortexKit was restarted.

## 0.84.4

- On Linux, Alfonso finds the browser when that is a Snap or Flatpak app. On Ubuntu, "Open browser" did nothing, so a sign-in could go on only with "Copy link".
- When you answer a settings card and the change still can't be applied, the service's log now says why.

## 0.84.3

- When Settings protection refuses an unsigned program on a Mac, the message shows how to sign it and names the file.
- A module gets the value of a line in the person's own settings file that it doesn't know (`left_out[].value` in its own view), so it can go on with a setting that it renamed.
- On Windows, a "Verify it's you" question that ran out no longer keeps the service from asking the next one.

## 0.84.2

- A module that starts with a replacement program no longer inherits the old program's crashes or restart-loop warning.
- On Linux, restarting the computer gives CortexKit time to finish. On Ubuntu it used to be cut off after 5 seconds.
- After a start of the computer, the Credential Vault, the Message Bus and the parts that a chat needs start first. They started in the order of their names, so a Fonso on a computer with a slow disk could only answer after all the others.
- A new identity of this computer in Connected Devices needs one yes, not two. `operator.confirm` accepts `approver_list: "start_anew"` from Connected Devices, adds the sentence "Your devices can't approve here until you allow them again.", and asks only at this computer. The next take-over with the new identity then starts the list of approval keys anew. Advertised as `approver-list-start-anew/v1`.
- `approver.start_anew` starts that list anew from a terminal, for a server without a screen. Without a new identity it asks nobody and changes nothing.
- You can allow a device to approve on a server without a screen by answering the service's question in your terminal.
- `supervisor.health` gives the same reason as `supervisor.list` for a module that is held back, for example on a copied computer or during a restore.

## 0.84.1

- Settings protection goes on by itself again on a new Mac. The service took the list of approval keys, which Connected Devices saves right after its first start, for a sign that somebody had turned protection off.
- Setup uses the same executable check as `ck app open` to decide whether to keep the installed Alfonso, without opening it.
- `restore.active` names in `half_placed` the modules whose data a restore has begun to replace and not finished, also after a stopped restore.
- When a supervised part is not ready and reports failing health, route opens tell callers to stop retrying and show the part's health summary if it has one that the service can relay.
- A module that starts just after another connection registers the same name keeps its own channel. It can register once that name is free.
- Pass optional Markdown release notes through update status and watch snapshots without requiring a newer `ck`. Allow the update report to contain up to 2 MiB of stdout.

## 0.84.0

- On a computer whose place another one took, the sentence points to that other computer, no longer to `ck machine`: the way back is still closed.
- "Verify it's you" for a reviewed plan says which programs it lets run or stops, for example "Let my-weather run on this computer". Until now it spoke of settings only.
- `config.status` says why changed settings wait without a card as a code, too (`pending_settings_card_code`).
- If a module has already exited, CortexKit puts off a restart, reload, or swap until it records that exit.
- A device that a person took off the approval list or refused stays there as `removed` and can be allowed again.
- Update the release index dependency to read indexes with an optional archive fallback URL.
- Local clients can see which devices may approve here, ask to allow a waiting device, or remove a device from the approval list.
- `config.safety_question`: one of the lines that hold at every level says "settings", no longer "settings files".
- `config.declare` accepts `<module id>.module.jsonc` as `user_file` beside `<module id>.jsonc`.

## 0.83.0

- `permission.setup_inventory` waits up to five seconds for a module that is just restarting, instead of answering that nothing needs a permission.
- A module's question is found in the word list as one whole sentence, and straight and curly quotes count as the same. Until now no module's question could be shown in another language.
- `scope.sync` and `scope.apply` check `agent_id` like `on_behalf_of_agent`: 1 to 256 visible ASCII bytes.
- The catalog serves module tool tags. Registration logs each invalid entry without dropping the other entries or rejecting the module.

## 0.82.6

- Connected Devices can read the approval list after take-over and receive a notice when a person's decision changes it.
- Report whether the process behind a direct connection is confined to providers declaring `peer-confined/v1`.
- Keep personal chats separate from managed scopes, and send their stamps only to providers that declare `scope-personal/v1`.
- When a module is stopped to replace its data, CortexKit ends the programs it carries over a restart and checks that none are still running. A restore waits for the same check. Ordinary stops for an update still keep those programs running.
- Listen for the kinds of work a module is finishing before restart. A client can end the wait early without asking for a second restart.

## 0.82.5

- A module can start when its user or workspace file has a setting that this version doesn't know. The service uses the rest, names the unused setting without showing its value, and still refuses unknown settings in new edits through the service.

## 0.82.4

- The service sets its open-file limit before starting its workers on macOS and Linux, including when a new release takes over in place.

- A module's observed health ends "no replies" with its next reply, not two minutes later.

## 0.82.3

- A computer whose place another one took can't be used again yet: `machine.begin` and `machine.finish` answer `machine_use_again_not_yet`, and a pending decision of that kind is discarded at the start.

## 0.82.2

- Connected Devices can receive the service's verdict on each presence answer, including when a device's yes could not be verified or another answer came first.
- With Settings protection on, the service reads its approval store again only when the file has changed or five minutes have passed, and before each write. A start of all modules read a long store over a thousand times, which took minutes of processor time on Windows.
- `restore.status` and `restore.watch` name the time of the backup that comes back (`backup_made_at_ms`), so that a phone can say which one it is when the lost computer has no name.
- The question whether a new device may approve here no longer names a button that the system's own window doesn't have.

## 0.82.1

- A card for changed personal, workspace or service settings says as a code, too, that a "no" puts the approved contents back (`note_code: "restores_the_file"`).
- A device with a waiting key needs permission before its approvals count. An up-to-date Connected Devices must send a fitting signed proof with each yes. The person can still answer on this computer.
- A key of this computer that turns out to be the Credential Vault's own no longer counts as one that the app keeps. It can only lose by such a correction.
- After a change of this computer's account identity, the service asks here before replacing its list with an empty one.

## 0.82.0

- The service remembers which devices may approve on this computer and checks the signatures on their answers. A missing or wrong signature is logged; it does not yet change the answer.
- Scopes that opt in can count toward their parent's spending limits. They cannot open routes until the parent is verified, and they close those routes when the link ends.
- With Settings protection on, changed programs from verified releases that are waiting together are recorded in one settings generation. A part that still needs approval does not prevent the others from starting.

## 0.81.1

- Asks for subc-protocol 0.40.24. The contract for the keys that may approve is in `docs/control-plane.md`; the service answers those operations from its next version on.

## 0.81.0

- When Settings protection can't go on because entries of CortexKit's own parts are old, the refusal names the parts for people and says that `ck upgrade` writes what is missing. It told the person to edit a file.
- When a copied or replaced computer counts again, the parts that an update had stopped in the meantime start, too.
- On Windows, an app that the service opens finds Windows PowerShell in its `PATH`. An update started in Alfonso needs it.
- **With Settings protection on, the service needs less than half the memory.** In a trial with 25 modules it held 294 MB instead of 725 MB a short while after an update, and 377 MB instead of 883 MB at most. It keeps one copy of what many saved versions have in common, and checks the saved record's file without holding all of it in memory. The record itself and the checks are the same.
- For Rust callers: the entries of `StoreBody::generations` and `DeliverySnapshot` are shared values now (`Shared<T>`).
- After taking back a computer with the same account key, start only the Credential Vault and Connected Devices until the account hears the decision. Keep this hold across a restart.

## 0.80.0

- With Settings protection on, "Verify it's you" can ask about a personal setting that restarts its part or counts only after a restart. The plan carried a second table of these settings in its `review`, and with anything in there the question was refused. The table is gone. The list of the parts that the plan restarts (`module_transitions`) and each field's `apply` say the same. Making such a setting stricter still needs a yes.
- **Alfonso shows a settings change that waits, also after Settings protection was turned off and on again.** `config.modules` and `config.watch` named a leftover plan on every module (`pending_plan`), and an app that looks for the one plan that waits found two and showed none. A row names only a plan of changed files that can still be approved.
- **On a computer without a phone or a second computer, Alfonso shows a settings change that waits.** The service made a plan for a card, found nobody to send it to and threw the plan away, so no app could show the change. The plan now stays for as long as the change waits: `config.modules` and `config.watch` name it as `pending_plan`, and `config.plan_get` returns it with `settings_file_change`. The same goes for a project's file that a Fonso changed.
- The question about such a setting says "The part restarts for it." It said "It counts after its next start", although the service restarts the part at once.
- Declining a settings change at this computer takes its card off paired devices without changing the files. You can still apply or revert the change in the terminal.
- A changed settings file still shows up in status, but no card is sent for a plan without rows.
- After eight hours, an unanswered project settings card gives its place to another project whose card is ready.
- After a file takes back its third card in an hour, the next card waits until the writing has stopped for ten full minutes, even if the file keeps changing for hours.
- The service checks kept release lists against the installation's signed list of signing keys. Programs already installed can still be recognized after their signing key is retired, but not after it is marked compromised.
- Flush the new restore undo folder and its parents before handing it to the worker. Never replace a folder already at the name used to keep an earlier attempt.
- A stop request that reaches a module's restore program does not also cancel the recovery that takes its changes back.
- In restore test builds, accept only the worker started by the service, and keep the worker's acknowledged journal length in the restore record. The service creates and records undo folders before placement.
- Keep an interrupted undo going in the same direction. A later restore only ends an earlier Undo when it places data, and retention uses elapsed time counted at periodic checks.
- Keep modules with unfinished data changes stopped even if the settings record is lost. Persist the list of modules waiting to start, and recover the unfinished step if a worker fails to stop.
- On Windows, clean up retained undo trees without following reparse points, and delete entries through checked handles.
- In test builds that offer restores, verify the backup and account facts from the modules that know them, before asking for approval and again before recording a run.

## 0.79.0

- The question of a module names Alfonso also when Alfonso started the program that asked, such as `ck` for adding a computer. It said "a local program".
- A copy of the data folder on another computer stops before starting any module. The service stays available so the person can choose which computer counts. An account notification that another computer took its place also holds the old computer's modules. `server.describe` and a module's hello answer name this `machine-copy/v1`.
- A replaced computer stays stopped even when its system id can't be read. Another notification retries any stops that didn't finish. An unfinished choice only resumes on the computer where it was made.
- Not in released services yet, only in builds with the tests' features (`RESTORES_OFFERED`): bringing a computer's backup back. The service keeps a confirmed restore in the settings authority's sealed store, decides each step, holds and starts the modules, starts the worker of `ck`, and can take a finished restore back for 30 days.
- Every build serves `trust.keys_get`: the signed list of CortexKit's signing keys, for modules and clients. Each update check asks for a newer one. The feature `key-list` is gone.

## 0.78.1

- **A changed settings file comes as a card, on this computer, on your phone and on your other computers.** With Settings protection on, the service held the change back and told nobody: the cards were switched off in every public version. Letting a phone skip "Verify it's you" stays switched off, and has a switch of its own.
- Only the service sends such a card. A program that applies a settings change with `config.apply` can't put one on your phone, so it can't send them without end or push another card aside. And the service sends cards only to a Connected Devices that says it refuses a yes to content it can't show (`consent.strict/v1`).
- A settings file that keeps changing under its card gets at most three cards in a row. After that the service waits until the file has been left alone for ten minutes.
- While the card is out, you can also answer at the computer with `ck config apply`. A yes there takes the card away, and after a no there the card still counts.
- After many updates, `ck config status` no longer says of a module that its new version waits for a configuration review. It took a CortexKit release for a program of your own once the release had left the history.
- The daemon can use a supplied phrase catalog for the system’s confirmation window without changing the audit, review, or English summary.

## 0.78.0

- When the check that a person starts from a review in Alfonso hangs in the system after the review has ended, paired devices can answer the next question. It waited in the queue until it ran out. And when Alfonso closes while it asks for another computer's review, the system's window closes, too.
- `ck module list` and `ck module status` stop saying "failing: not ready for 50 minutes" as soon as the module is ready. They went on for two minutes.
- An in-place update that is asked for in the first moment after the service started, or during a planned restart, is refused as busy, so that `ck` tries again. It could be refused as not supported, and the update became a full restart.
- With Settings protection on, you can approve a small change to one project's own settings file at this computer without the Alfonso desktop app or a paired phone. The question names the file and shows every old and new value ([issue 226](https://github.com/cortexkit/subconscious/issues/226)).
- With Settings protection on, `config.apply` can ask at this computer about the changed program of a module that isn't part of CortexKit, with the operation `config.approve_program`. The question names the module and the file, and it goes to no other device.
- With Settings protection on, a change of your own settings file, or of the safety level, can be asked about at this computer also when projects inherit the same change.
- Windows: the question about an Alfonso test build shows its path with single backslashes.
- The card for a project's own settings file says as a code, too, that a "no" leaves the file as it is (`note_code`), so that the apps can say it in your language.
- A program that opens its next route at once, as soon as a module answers again after it didn't for a while, is no longer refused with "one test route is already being tried". The service sent the reply before it noted that the module works again.

## 0.77.2

- With Settings protection on, `config.status` no longer counts one waiting change for ever on a computer where a safety level was chosen. It compared the approved settings of the service itself with nothing, because the poll didn't read `daemon.jsonc`, and it named the service among the modules without approved settings.
- With Settings protection on, a change of the safety level can be asked about on this computer ("Change the safety level from Balanced to Careful. 6 settings change."), also when it changes settings of several modules. Before, only Alfonso or a paired phone could approve it, so `ck safety set` failed in a terminal.
- A settings change that a program other than Alfonso plans with `edits` can be asked about on this computer again when the changed module keeps settings per project. It was refused with `approval_surface_unavailable`.
- When a "Verify it's you" question hangs in the system, paired devices can still answer the next one, and local questions go on as soon as the old call has returned.
- The password question for a settings change made in Alfonso says "requested by Alfonso". On Linux it said "requested by a program that CortexKit can't identify", because Alfonso hides its process from other programs.
- A settings change that is refused before anybody was asked leaves a line in the service's log, with the reason and the ways to ask that were there.
- Update status and watch keep the updater's causes and report a service-owned cause when the updater stopped without an outcome.
- Verification and module-availability refusals include a cause for translation alongside the existing error code, message and details.
- A short Verify it's you question for `config.apply` can be answered on paired devices as well as on this computer. The first answer withdraws the other prompts, and approval history stays readable by older services.

## 0.77.1

- An in-place update right after a start waits up to ten seconds, not two, until the service knows its own program. On a busy computer it was refused as unsupported, and the update became a full restart.
- Relay causes reported by modules in cached and fresh supervisor health. Invalid and oversized entries are omitted without affecting the rest of the answer.

## 0.77.0

- After an update, a changed settings file can be approved with "Verify it's you" or on the card, as before the update. The next plan also notes which newer programs have checked the settings, and because of these rows the service said that it can't ask about the change.
- The system question for a changed setting names the setting and part as the approval card does, when CortexKit has checked the part. For other programs, or when the title does not fit, it keeps the setting's path. It says when the new value counts and shows its source only when the source alone changes.
- `config.plan_level_all` saves matching defaults when a person chooses a safety level, so a change to a module's defaults doesn't change that choice. `server.describe` advertises `config-level-all/v1`.
- The agent policy root and its `policy_root.get`, `policy_root.set`, `policy_root.rotate` and `policy_root.recover` operations are removed. The service no longer advertises or serves them: a module that sends one gets `unsupported_control_frame` and a client gets `unknown_control_op`, as for any other unknown operation. Permissions come from shared permission records now, and nobody has to do anything for the removal.
- An `agent_policy_root` member left in `subc.jsonc` is ignored like any other unknown member, with no effect and no extra approval question. Removing it from `subc.jsonc` goes through the normal settings gate like removing any other member the service does not use. Any old `policy-root/ledger.json` file in the service's `cortexkit` data folder is left alone and is never read or deleted. Approved settings stores from earlier versions that hold `policy_root_ledger` in their change sets still open, list their history and roll back.
- `ck policy-root` is removed and no longer appears in `ck --help` or command help. Running it is refused locally as an unknown command rather than searching PATH for an external `ck-policy-root` program.

## 0.76.1

- With Settings protection on, a computer without Alfonso couldn't ask about a changed setting if another settings file had been written by CortexKit itself before, for example by a change in Alfonso. `ck config apply` answered `approval_surface_unavailable`, and the plan showed a second changed file whose old and new content were the same. Such a file is no longer part of a plan.
- A module can send `config.safety_levels` on the channel that it inherited at its start.
- On Windows with Settings protection on, the service read a module's whole program again each time that the module opened a connection. On a slow computer, that kept it busy for minutes after a start or an update, and Agent Coordination or Third-Party Harnesses could end up stopped. It reads a running program once now.
- `updates.status` reports a run of `ck upgrade` that was closed at its question as `failed` with the reason `not_approved` and no error. It reported `interrupted`.
- Right after an update from Alfonso, the parts it had updated could still show as waiting for an update for up to a minute. The service now checks again as soon as the update has ended.
- With Settings protection on, every module's page in Settings said "The admitted program awaits configuration review." right after an installation, and again after each update, although nothing was changed and nobody had to do anything. A release of CortexKit no longer causes it. `config.modules` gives such a module its real state now, for example `adopted` or `pending_proposal`.
- With Settings protection on, you get a card when a Fonso changes a project's own settings file. There's one card for each project, about half a minute after the last change. "Use the new settings" makes them count. "Keep the approved ones" leaves the file as it is, and its new values have no effect; you aren't asked about the same change again. A change from a commit, another branch or an editor still raises no card, and `ck config status` names it as before.

## 0.76.0

- When a settings question ends without an answer, the service says so. The reply keeps `approval_declined` and adds `detail.reason: "timeout"`; it still doesn't count as a No.
- The small settings question is used only when it can clearly show the old and new values. Changes that could look the same, such as a second space in a value, need the fuller review.
- If the service can't write the shutdown marker to the terminal journal, it reports the write failure and continues shutting down.
- When Alfonso can't start on Linux because a package is missing, `ck app open` says so and how to learn which one. It said to open Alfonso once more.
- When a setting is refused because it holds `{env:…}` or `{file:…}`, the error's message says so. It only named the setting. The value itself is still never in it.
- The reason why Settings protection needs a review names the setting and the file that CortexKit doesn't accept in a plain sentence: "CortexKit doesn't accept `format_on_edits` in ~/.config/cortexkit/aft.jsonc."
- A settings file of a module that takes no settings from CortexKit no longer keeps Settings protection from going on without a question, for example the file of a plugin whose module leaves it alone. That holds once the module runs from its genuine program, works and has declared no settings. If it declares settings later, for example after an update, its file waits for an approval.
- On Linux, one "Verify it's you" can approve up to ten changed settings of one module or of `subc.jsonc`. The question lists each one with its old and new value. That also works in the terminal of a server without a phone. If a change can't be asked about, the refusal says what helps instead of "required trusted review surface is unavailable".
- On Linux, a wrong password at "Verify it's you" no longer counts as a "No", of which three within ten minutes stop all questions for ten minutes. The refusal is `operator_declined` with the new `detail.reason` `not_authenticated`. A refusal because of too many declines has `retry_after_ms` for every operation now, also for `config.apply` and `app.open`.
- CortexKit opens a Windows app for Browser and Computer Use only without arguments. It refuses a request with arguments with `app_arguments_not_allowed`. The log names the refusal, never the arguments.
- The safety levels' fixed line says that adding a device or a computer and moving keys always ask you to verify it's you. It said "Approve in Alfonso", although `ck` can ask, too.
- The message to an Alfonso that is too old names the oldest version that works, 0.2.1. It said 0.2.0.
- On Windows, the service can be asked to finish its work and end itself (`daemon.shutdown_intent` with `intent: "end"`). Its modules then hear the same notice as on macOS and Linux, and running tool calls get up to 20 seconds. Before, Task Scheduler ended everything at once.
- A module can ask for a restart after a person grants a permission that only a new process can use. These requests allow three restarts in ten minutes, separate from the limit for other reasons. One restart can serve both and counts toward both limits.
- An Alfonso that isn't a released one, such as a build that you trusted with `ck app trust`, now hears why it can't turn Settings protection on or off, and what can: a released Alfonso, or `ck config protect` in a terminal. Before, it said that only a person can do that.
- After an older version ran for a while, two entries of the activity history can have the same number. A page of the history could then end between them, and the second one never appeared. Both now come on the same page, and the service logs when its history has such numbers.
- Reading the activity history holds up new entries for less time, because a query opens only the files that it needs instead of all of them.
- A computer at rest has less to do. The service looks at the projects' settings every two seconds, and each time it copied the whole list of settings of every module. All looks share one copy now, and they wait less often for each other.
- When a module has a setting that comes from your other computers, a change of its settings file on this computer is checked against the projects again. Settings didn't say that a project's value no longer fits.
- With Settings protection on, a project's settings file without any setting no longer shows as waiting for an approval in Settings.
- A module can ask on the channel that it registered on whether Settings protection is on, and read its settings' state there (`config.status`, `config.modules`, `config.schema`, `config.show`, `config.watch`). Before, it got `owner_required`, so a module couldn't tell whether a mistake in its settings file had to wait for an approval.
- Older lines of a module's log load without a repeated line when the log file was rotated between two pages.
- A page of a module's log no longer reads every old log file again. The service remembers from when to when the lines of each file are, and skips the files that can't have a line of the page.
- When a program disconnects, or a module is stopped and its last calls are waited for, the service looks only at the routes of that program or module. It went through the routes of all of them, and everybody else waited meanwhile.
- With many modules, `ck module list` shows the memory and the program of more of them. It read them one after the other within a tenth of a second for all, and now reads two at a time.
- The look at every module's and command's memory and processor time takes less computing time on a computer with many processes.
- No change in behaviour: `subc-transport` now says where the run directory lies, for the service and for its clients.
- `catalog.list` takes `provides`, the name of a capability, and answers with the modules that declare it. On a Mac with 28 modules the whole list has 546 KB, and programs that only looked for one module loaded it every few seconds.
- The marker for older lines of a module's log (`before`) no longer holds the beginning of the log file. Somebody who passed on a filtered page passed that text on, too. When the service can't tell anymore where a page ended, for example with a marker from before the update, it answers `log_cursor_stale`, and the reader starts at the newest lines again.
- A page of a module's log always has its newest line. It could be missing when the line had no end yet and somebody was following the log.
- A module that writes a lot at once needs less memory and time while somebody follows its log. The service looks at the lines one by one and keeps only those that match.
- An app's tool calls go on while it opens Settings or while a plan of changes is made. They waited for at least two seconds while a settings file had an error, and for up to 30 seconds for a module that didn't answer.
- After Settings protection went on, the service could try to take over the settings files of projects again and again without a pause, for up to five minutes, while its approved settings couldn't be read. It now waits five seconds after each try that failed.
- With Settings protection on, all modules start sooner. Each start checked the signature of every release list on the computer; now each list is checked once for all of them. The files are still read at each start, so a change counts at once.
- Approving a change takes less computing time on a computer with many settings for "Everywhere". The size of all of them was counted again for each module; now it is counted once.
- Stopping or restarting a module with thousands of open routes takes less computing time.
- With many modules, each change in the service's settings state takes less memory and time: it copied the settings declarations of all modules only to find that they were the same.
- On Linux, the list of modules says more often whether each of them runs the program file on disk. The service compared two modules at a time for one list, and one of the two then often had no answer yet. An answer can still be missing when the time for the list is over or when another list is made at the same moment.
- No change in behaviour: the Cargo feature `loom` and the prototype that it checked are gone. Another way to pass on waiting requests is in use.
- `supervisor.stop_for_update` (`ck module stop <id> --for-update`) now stops a module as a restart does: it may finish long work first, open connections are told that it comes back, and the hosts it keeps over a restart live on. It still stays down until it's started. Other modules can be started and stopped while it finishes its work, which can take ten minutes; only what concerns this module waits.
- Following a module's log no longer keeps the memory of the longest line that ever came by, for as long as somebody follows.
- Following a module's log shows the first lines after a restart also when the new log file begins like the old one and is already as long. On some file systems they were left out. When the log was rotated more than once between two looks, the files in between are shown, too, and an unfinished line is no longer joined with text of another file.
- A page of a module's log neither repeats lines nor leaves some out when the log is rotated while the page is read. The service reads the page again, and when the log doesn't keep still, or somebody cut the log file short, an older page answers `log_cursor_stale`.
- An approval of changed settings can say who changed them. Agent Foundational Toolkit tells the service with the new operation `config.edit_note` which agent wrote a settings file, and the plan and the card on the phone name it (`authors` and `field_authors`; for `subc.jsonc` also `service_file_authors`, in the plan only). When a change came about without such a message, `others` says so. The names are for display: what a person approves is as before. A name says who wrote these bytes, as far as the service was told, and isn't a proof: who undoes an agent's change by hand and makes the same one again gets the agent's name. Once a change is approved or put back, its names are forgotten. The service keeps the last 64 notes for each file and about 1 MB for all together in memory, and knows no name after a restart.
- On macOS, a development build that you trusted with `ck app trust` while the computer's clock was ahead stays trusted after the clock is put right. It counted as untrusted until the clock reached that time again, and trusting it once more didn't help.
- The activity history goes on by itself after an entry couldn't be written, for example because the disk was full for a moment. Before, nothing was recorded any more until the service was restarted, `ck activity` and the apps got an error even for the old entries, and an approval by a click in Alfonso asked for "Verify it's you" each time. The old entries now stay readable while nothing can be written.
- When the exit of a module couldn't be written completely, `ck module terminals` and Doctor also missed the next exit. Now only the one is missing, and it's counted.
- While one of these two files can't be written, the service's log names the first lost entry and later says how many there were, instead of one line for each.

## 0.75.7

- With Settings protection on, settings files that hold exactly what was approved no longer count as a change when only their place on the disk is another one. On a Mac this happens after a restart, because macOS can give the same disk another number, and in every editor that saves by writing a new file. `config.plan` answers `nothing_to_approve` then. It made a plan that only Alfonso's review could approve, so Setup stopped although nothing had changed.

## 0.75.6

- On Windows, the service could end by itself at the second or a later "Verify it's you" (`subc-presence` 0.2.14).

## 0.75.5

- On a Mac, the service can check the programs that need permissions. It asked macOS' `codesign` in a form that `codesign` takes for a file name, so every check failed, for every program, and Alfonso said "Can't be checked".

## 0.75.4

- On a Mac, Alfonso can set up the permissions for Computer Use, Calendar, Reminders, Contacts, Mail and Messages again. Since these programs are small apps with their own names, the service took them for unknown ones, and Alfonso said "Can't be set up".

## 0.75.3

- With Settings protection on, a project's settings can be saved in Alfonso again. The first plan for a project named every setting of the module, with no old value, and Alfonso refused it because the person had changed only one. It now names what the change really changes.
- `config.status` names projects' settings files that wait for an approval (`waiting_project_files`). A change that came with a commit had no effect, and nothing said so until somebody asked for a plan.
- A module that takes a project's new settings in time never loses them because the service was busy when the answer arrived.
- When Settings protection goes on, the settings files of projects and workspaces go on counting as they are at that moment. Until now every value from a project's file stopped counting then, and nothing said so. The service takes these files over by itself right after the approval, which covers them, and `config.history` shows that as a generation of its own. A file that changed in the meantime, or that its module refuses, waits for an approval, and the log names it.

## 0.75.2

- Several changes to one module's settings for "Everywhere" are checked together, as for a project. A setting whose parts are all required, such as the start and the end of quiet hours, couldn't be set there: the first change was refused because the second was still missing.
- Shared settings can be confirmed together: the service reads a setting whose signature covers a list of up to 64 digests (`cortexkit-fleet-records` 0.2.7), and says so with `fleet-setting-list/v1` in `HELLO_ACK` and `server.describe`. Older services refuse such a setting.
- On Windows with Settings protection on, `ck module list` no longer says "pending (spec)" for every module. The service compared two spellings of the same program.

## 0.75.1

- With many projects, a computer at rest has less to do. The service asked for the whole list of projects up to three times a second, and for each time Agents and Projects looked at every project's folder on the disk. It now asks whether the list has changed (`projects.generation`, Agents and Projects 0.1.180), and for the list itself only then and every five minutes.
- On Windows, a large module such as Agent Foundational Toolkit starts with Settings protection on. Windows notes beside a program that it has checked its signature, shortly after the program's start, and that moves one of the file's times. The service was still reading the file then, took it for changed, ended the module, and started it again without end.
- On a Mac, the approval that turns Settings protection on also counts when the power goes out just before the keychain has noted it. The service started without any module then, until somebody approved again.
- When the approved settings can't be verified at a start, the log says why.
- A running module no longer counts as gone for a moment while somebody lists the modules. An approval of settings was refused then ("review requires the current admitted supervised channel"), and a card could miss the phone. The refusal of a module that really starts or ends names it.
- `ck config protect on` turns Settings protection on again after `ck config protect off`, with "Verify it's you". It sent the person to Alfonso, which a server doesn't have. It also knows the MCP gateway's program still, so nothing has to be restarted first.
- `server.describe` lists `settings-protection/v1`: an app may offer to turn Settings protection on. With an older service, modules could stay off after it.
- While Settings protection is off, the service still knows which program each running module was started from. It forgot that when protection went off, so protection couldn't go on again before every module was restarted.
- An approval of settings whose "Verify it's you" nobody answers in time is refused as `approval_declined`, no longer as `approval_surface_unavailable`. `ck config protect off` sent the person to Alfonso then, although only the time was up.
- A module that the service starts and ends again, over and over, because its program or its approval can't be checked, is named in the log after ten seconds, with the reason, and the pauses between the tries grow to two seconds. Nothing said so until now.
- `ck doctor` and `ck config protect on` need much less computing time. For each plan of all settings the service read every module's program three times. It now reads a program again only when its file changed.
- With Settings protection on, modules start with less computing time on Linux. The service read each program eight times at a start. Two times are left: right before the start, and the running program right after it.
- On Linux, the service gives the memory that a plan needed back after a few seconds. It took up to ten minutes before.

## 0.75.0

- Turning Settings protection on ends within seconds, also with 25 modules and while other programs ask the service a lot. Until now the service could stay busy with itself for good: the modules that it had stopped never came back, and it used a whole core.
- With Settings protection on, a service in peace uses about as little of the processor as without it. It looks at its approved settings again only when something changed.
- With Settings protection on, every module starts at its first try after a restart of the computer. Until now the starts got in each other's way, read the programs again and again, and most modules stayed off.
- A module that doesn't take its settings when Settings protection goes on gets them once more each time it starts. It has no earlier approved settings to go back to, and stayed off for good until now. If it keeps failing, it stops like every module that keeps failing. The log and `stopped` in `supervisor.list` and `supervisor.health` name the reason.
- A module whose start has to wait for more than about ten seconds is named in the log, once, with the reason, and has the code `start_waits` in `stopped`.
- After a start in recovery, the service takes all of its own settings when the person approves again or turns Settings protection off. Until now modules that need the service's storage section ended with "daemon supplied no storage descriptor" until the service was started again.
- `config.status` no longer counts a change of the settings files when a module just isn't connected. That showed "1 change waits" right after Settings protection went on.
- A module that the service stops at its own end no longer counts as one that refused its settings.
- The service runs `ck upgrade --clean-up` with every update check, also when the check fails or finds nothing. CortexKit then deletes the old programs of an update by itself once the new version has run well for a day (`subc-core` 0.25.40).
- On Linux, the Credential Vault starts where Settings protection is on. The vault tells Linux that nobody may look into its process. The service wanted to look at its program before each sign-in, couldn't, and closed the connection without a word. It now counts what it saw when it started the program: the very file it had checked. Any other program that hides itself in the same way starts, too.
- Settings protection can be turned off whatever the modules do. Until now, `ck config protect off` failed while a module was off and its settings file had changed, or when a module refused its file.
- With Settings protection on, a Credential Vault that waits for its password can be unlocked at any time after its start. If its program or a setting had just changed, the service counted the time for its answer from the start, took a late unlock for a failure, and stopped the vault at once.
- Changed settings can be approved on this computer while another module is off. Until now, one module that was off, stopped or failed, and whose settings file had changed, made every `config.plan` fail with `module_review_unavailable`. The plan now goes on without that module's files, also when such a file has a mistake. They stay as they were approved last, and the change can be approved once the module runs. `waiting_modules` in the answer names each of these modules with its files and a sentence. If nothing else changed, the answer has `nothing_to_approve`, and nobody is asked. A module that runs and refuses its settings still stops the plan.
- On Linux, approvals in Alfonso that ask "Verify it's you" work again. The service refused each of them with "Only a trusted Alfonso Desktop connection can request app confirmation.", although Alfonso had been opened as it should. If Alfonso ends or loses its trust while the question is open, your answer doesn't count.
- On Linux, ordinary settings changes in Alfonso no longer ask where they don't ask on a Mac: a change that only makes a rule stricter, or one of an ordinary setting. Dangerous changes still ask. This holds for a released Alfonso, never for a test build.
- On Linux, questions say "requested by Alfonso" when Alfonso asked. They said "a local program". Actions that Alfonso may do without a question on a Mac, such as restarting a module, no longer ask on Linux either, unless your settings want a question each time.
- After a power loss in the middle of an update, the service reports that update as cut off, with the time when it began. When its first lines were lost with the power, it named the update before it.
- With Settings protection on, the service starts with its approved settings also when the power went out in the middle of an approval and the system's keychain refuses for a moment at the next start. Until now it started without any module. It delivers nothing new until the keychain has taken the new approval.
- `SuperviseError::ConfigDeliveryDeferred` also carries the reason why the module has to wait.

## 0.74.0

- Shared settings live on after a new approval key. A computer that joined after the old key was removed refused the values that this key had signed, so it could miss a spending limit without a word. The new operation `config.fleet_renew` prepares exactly these values as new records for the app: the person checks them, signs them with the new key, and every computer takes them. The value itself can't change on the way, and an edit that the person makes at the same time wins.
- "Verify it's you" says "requested by Alfonso" for every part of CortexKit. For some parts, such as when you add a project, it said "requested by a local program" although the request came from Alfonso.
- A reload that waits for a module's new settings and is overtaken by switching the module off answers `module_disabled`, as a reload after it does. It said `reload_failed`.
- `config_store::ProjectWriteBackIntent` is non-exhaustive, so a new member no longer breaks code that uses this library.

## 0.73.2

- The service starts again after one module didn't take its settings when Settings protection went on. Until now that one module spoiled the approval for the service itself: the next start found nothing approved, started no module and said that the approved settings can't be read. The module's failure stays with the module. A computer that is in this state already starts again with this version. Approved settings whose restart failed are still never started again.
- Where a module's running program isn't confirmed yet, the reason why Settings protection is off names the command that helps.
- A service that can't read its approved settings answers `supervisor.health`, so `ck` and `ck doctor` can show the state of the modules. Its refusals (`config_gated`) say what is wrong and what to do.
- `server.describe` lists `operator-prompt-setup/v1` on every system: the `ck` installed with this service has `ck setup operator-prompt --stream`, with which an app sets up "Verify it's you", the setting for saved keys, and bubblewrap. Modules don't get it in `HELLO_ACK`.
- Programs that aren't modules can read the signed list of CortexKit signing keys with `trust.keys_get`, too, with the same request and reply as modules. Every client may read the stored list. Only a connection of the desktop app may have it refreshed; others get `operator_carrier_required`. Still only in a service built with the `key-list` feature and given a source for the list. Any other service answers `unknown_control_op`.
- The service starts with much less work when it has a long activity history. It read the whole history again for every module that started, which came to several seconds of computing time at each start or update. It now reads it once.
- A page of the activity history (Activity in the Alfonso app, `ck activity`) comes much faster from a long history and needs little memory, because the service reads only the files that the page needs. The replies are the same. `activity_unparseable_lines` in `server.describe` rises more slowly, as it counts a damaged line each time it is read.
- The service no longer rewrites its file with the manifests of all modules (`catalog-manifests.json`) when a module starts without a change, and it gathers the changes of about a second into one write. Everything is on disk after an orderly stop and before an update without a restart. After a crash, a change of the last second can be missing until the module registers again.
- When an update of the service without a restart fails, the modules that it had stopped start again. Until now most of them could stay off, because they all asked for their settings at the same time. A start that fails for another reason is tried again after ten minutes, as after a crash.
- After an update of the service without a restart, a module that has to start again while the settings are busy starts a moment later, not after ten minutes. Until then, at most for 30 seconds, `last_upgrade` calls it `pending`.
- A module that failed and waits for its next try is no longer switched off by an update of the service. The new service starts it at once, as after a restart of the service. `last_upgrade` doesn't name it, and the update succeeds also if the module fails again. A module that waits for its approval goes on waiting for it. A module that a person stopped stays stopped.
- When the service restarts a module by itself, for changed settings or because the module asked for it, and the start fails, it tries again after ten minutes. After a restart by a person it still doesn't.
- `supervisor.rescan` and `supervisor.rescan_checked` apply every change that they can. If modules fail, `rescan_failed` names each one with its reason, separated by "; ". Until now, the first failure kept the changes after it from being applied.
- `supervisor.reload` gives the new process the module's `register_timeout_s` to register, as every other start does. Until now it ended the process after one second, and always for a module with `protocol: "none"`, which never registers and isn't waited for any more. Other modules can be started and stopped in the meantime.
- The service's HTTP health checks send their request without delay.
- A setting that you approved is no longer undone by the next card. While another, unapproved change waited in the same settings file, the service stored your yes but didn't write it into the file, and the card for the other change then asked to set yours back. Your value now goes into the file next to the change that waits, in a workspace's file, too, and the card lists only that change.
- A full disk no longer stops new sessions and module starts until CortexKit is restarted. Only the step that couldn't be written fails, with the reason, and the next one works again. The same holds when the approved settings or their keychain item can't be read for a moment. The service no longer reports such a failed read as a change that somebody made to them.
- A settings change that a module refused gets its card once the module's update knows the value, and also after another approval. Before, nobody was asked again until CortexKit was restarted, and the error disappeared from the status.
- The status no longer says that a change waits for a device after you approved it on the computer.
- An approved setting whose file couldn't be written, because the disk was full or CortexKit ended in between, is written later by itself. Before, a card asked to undo it if no settings page was open or something else was approved in the meantime.
- At the safety level Open, an agent's settings change always waits for you. Until now it applied at once if it changed more than 64 settings, or if no card could come to a phone. More than 64 settings in one change are refused (`approval_plan_too_large`), and without a phone the question comes on the computer and names the program.
- Linux: an update of the service without a restart keeps a module with `carry_containment` running, and the programs in its container with it, also where the container is a cgroup, as on every normal installation. Until now the new service took the container's record for a second process of the module. If the module had not been restarted since the service started, the new service exited with "verified child is not staged for adoption", and systemd then ended every module. If it had been restarted, the new service ended the module and everything in its container. The update from 0.25.36 or 0.25.37 already works, because the new service reads what they write.
- When one module can't be taken over at such an update, only that module is started again, and the log says why. Until now the whole service could exit.
- Linux: if the new service fails before the modules are back, the cold start after it keeps such a module and its container until the module has ended. It ended both at once.

## 0.73.1

- Settings protection can go on where the MCP gateway runs, which is on every standard installation. The service waited for a proof that the gateway runs from its program file, and never made one for a program that runs the code of others. It still doesn't count as one of CortexKit's own.
- When Settings protection goes on, a module keeps running if a start under the approval would give exactly the same process: same program file, arguments, environment, proxy, working folder and settings. Until now every module was started again, which ended all running chats. A module where something differs is still started again.
- The hand-over record has format 6. It says how each module was started and which settings it was given first. A module that came from an older service without this is started again when Settings protection goes on. A service that reads only older formats still gets one of them.
- A program that a Fonso runs reaches the checks of a plugin. A route that selects only the role `step-transform-provider` at `v2`, to a module that provides it, opens under a run scope without `call-modes/v1`, `agent-run-scopes/v1` or `worker-runs/v1`. Until now it was refused with `target_agent_run_unsupported`, and with it every call that the plugin should have checked.
- With Settings protection on, an update of the service without a restart keeps the modules running. Until now it started every one of them again, because the running service handed over nothing about their approval. The first update from an older version still does that once.
- New setting `proxy` in `daemon.jsonc`: the proxy that modules take to the internet, and the servers that go direct. The service reads it at every module start and sets `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY`, on macOS and Linux in both spellings, and takes `ALL_PROXY` away. A variable in the module's own `env` wins. Without the setting nothing changes. An address with a name or password is refused. A value that can't be used doesn't stop the service.
- With Settings protection on, every change of `proxy` asks, also taking it away, unless settings changes apply without asking. "Verify it's you" shows the whole setting, alone, beside added, repaired or removed modules, and when protection is turned on. `config.apply` answers `restart_required: true` for it.

## 0.73.0

- On macOS, a module that comes as an app of its own is recognised as CortexKit's, and starts with Settings protection on.
- macOS: a module could stay off after an update of the service, with "previous instance (pid …) is still running but hidden", although that process had ended. It stayed off until the service itself was started anew. This happened when the service before the update had never seen the module's program start.
- Changed settings files get one card for everything that waits, 30 seconds after the last change in any file and at the latest 5 minutes after the first one. A change in another file while a card is out leaves that card alone; after two quiet minutes a new card with everything takes its place.
- A card for changed settings files waits until somebody answers, if the paired-device service can keep it (`consent.waits/v1`). It is only taken away when its change no longer waits, and an update of the service doesn't wait for it. Before, a card ended after five minutes and the change was never asked about again.
- When an agent applies a settings change while settings protection is on, nobody is asked "Verify it's you". The change goes into the settings file, unapproved, and the person gets the card. An agent can't turn settings protection on or off or go back to earlier settings (`person_only`). A `ck` that the Alfonso app starts is the person's and asks at once, as before.
- A change that only this computer may approve no longer holds up the card for other files, and `config.status` says so.
- The service's own settings file waits for the same quiet time as every other settings file.
- `config.status` no longer counts a change as waiting after its file was put back or the change was approved. Before, the count stayed until something made a plan again.
- Settings protection can be turned on, and a changed safety level approved, on every installation. The message bus and other modules without a check of their own for their settings answered every such question with a refusal. The service no longer counts that answer as one.
- A refused plan says which module refused which settings, instead of a code and an empty list.

## 0.72.1

- Windows: the service's questions open in the middle of the screen and stay in front of other windows (`subc-presence` 0.2.13).
- macOS: the service works with a module whose program lies in a small app and is started by a link in `bin/`, so that macOS asks for permissions under a readable name. With settings approval on, a genuine release that `ck` moves into the module's own app, or out of it again, starts without an approval of its own, and an update can bring the app and an undo take it away. Any other link still needs an approval.
- macOS: questions to a person, and the page that approves a program, name such a program by its path in `bin/` as before, not by its place in the app.
- macOS: `permission.setup_resolve` finds a program behind that link. Its `path` is the regular file inside the app.
- Settings protection can go on without a question on a computer that holds exactly what `ck setup` installs: standard entries, genuine releases, and settings that are built in, written by Setup or part of a safety level. The service judges again when the plan is applied. Everything else needs the review in Alfonso, and the plan says what differs. After a person turned protection off, only a person turns it on again.
- "Verify it's you" at the computer can turn Settings protection off, not only the Alfonso app. A phone still can't.
- "Verify it's you" can approve added, repaired and removed modules, if their entries are the standard ones and their programs are releases. A new module from a release starts with its built-in settings, also if its entry was approved in the app. Lines that its settings file still holds from before wait for an approval.
- What `ck upgrade` writes into the entries of approved modules counts as approved with the release. Other changes in the same file keep waiting.
- In the Alfonso app, a changed setting that the module's approved declaration calls ordinary (`x-ck-guards: false`) is saved without a check, unless every settings change should ask.
- Settings protection can go on although a module refuses its settings file. The plan leaves that file out, but `config.stamp` answered `plan_stale` every time if the module was installed.
- The texts of the safety levels no longer promise a question that comes only with Settings protection, while it's off.

## 0.72.0

- Windows: Browser and Computer Use can open the programs that come with Windows, such as Notepad and Paint. The service refused every program file with more than one name, and those normally have two. Now it reads all names and refuses the program only if one of them lies in a refused folder, or if it can't read them all.
- "Verify it's you" no longer shows checksums and process numbers, because almost nobody can check them. An update now reads "Update the CortexKit service without a restart — requested by ~/.local/bin/ck". This counts for the system's prompt, for the question in a Linux terminal and for the review in Alfonso and on a paired phone, also for service actions, settings changes and test builds of the app. The path of the asking program stays, with `~` for your home folder. A program that can't be named is called "a program that CortexKit can't identify". The fingerprint of a policy trust root and the check code of a review stay, because you compare them.
- New setting `question_details` in `daemon.jsonc`, "Show technical details in questions", off by default. It shows checksum and process number again and takes effect without a restart. The audit and the logs always keep both. The service still starts only a program with exactly the requested checksum.
- A question that also appears on your other devices names the computer it comes from: "Opened by a program on <computer name>". It said "a program on this computer" on every device.
- Windows: a module could stay off after a restart of the computer, with "previous instance (pid …) is still running but could not be verified". Windows had given its old process number to one of its own protected services, and the service took that for the module. It now compares when the process started.
- The question about trusting a build of Alfonso shows Windows paths with one `\` and quotes as they are.
- Undoing the approval of settings after a damaged store asks "Make the config files authoritative again", and replacing a lost trust root asks "Replace the Fonso policy trust root without the old root's consent", so that both read well after macOS's own words.
- `daemon.prepare_upgrade` with `release: true` asks nobody when the candidate is a published CortexKit release: a signed release list on this computer names its checksum as the service program for this system, it is newer than the running service, and it isn't withdrawn. The program that handed over to this service may come back too, which is what an undo does. With `confirm_module_control` on, the question comes as before. Everything else is refused with `upgrade_release_refused` and never asked about instead.
- At most three releases replace a service without a question within 24 hours, and none do after an upgrade that found another file at the last check before the switch. Both are passed on from one service to the next and end only with a cold start. `server.describe` lists `release-upgrade/v1` while the service takes releases this way.
- "Verify it's you" says that nobody answered when nobody did. A question that also went to your devices ended at the same moment in which the module stopped waiting, so the module reported a service that didn't answer. The question now ends five seconds earlier, after 285 seconds. If this computer couldn't show it and no device answered in time, `detail.reason` is `timeout`, no longer `no_presence`.
- The hand-over record has format 5 for this. A service that reads only formats 3 or 4 still gets one of them.

## 0.71.7

- Mac: Alfonso no longer waits at "Connecting" on a busy computer. At its start the service checked the whole app again for each of its connections; now it does that once, as long as no file of the app has changed.
- Settings files with repeated keys now refuse with a message naming the repeated JSON Pointers (first five in file order), the line of each second occurrence in the file as written, and what to keep, without values. The machine-readable code stays `value_invalid`. The text reaches `file_error` and `file_errors` `message`, `view_problems[].detail` and the module's `config.get` `ErrorBody.message`. Raised `subc-config`, `subc-jsonc` and `subc-protocol` requirements.
- One setting in a project's file (`.cortexkit/<module>.jsonc`) that this computer's version of the module doesn't accept no longer costs the project all of its settings here. Only the smallest piece that doesn't fit is left out, for example a setting that only a newer version knows. Modules, `config.show` and `config.status` name each piece with a sentence, and a limit that doesn't count is a warning. The settings files of the person and of a workspace are checked as before, and so is an edit of a project's file in the app.
- A line that a project's approved file has but that wasn't used stays unused when an update of the module brings the setting. It counts after somebody changes the line and the change is approved.
- A project's file of one MiB with many entries is checked in about a second or less. It could need minutes.
- Serve `module.restart_self {reason}`: a supervised module asks for one planned restart of itself, for example because it has new settings to declare. The daemon answers `scheduled` at once and does it when no update, rescan, stop or other restart is under way, at most once in ten minutes for each module. It spends no crash budget and gives none back. A module with `overlap: "safe"` is swapped, so callers see no gap. A person's stop forgets a waiting request, a newer process fulfils it, and an in-place upgrade restarts a module that has one.
- A plan says its changed settings in words: `config.plan`, `config.plan_get` and `config.plan_level` have `field_texts` with the module's name, the setting's title and both values, such as "Waiting time", "30 min" and "2 h 15 min". A saved key is only ever "a saved key". The digest doesn't cover the texts.
- The settings card for the phone gets `field_texts` and `field_directions`, too, each when it takes at most 16 KB.
- `catalog.list` serves the manifest's new optional `hooks`: what a module declares that it does in chats, for running and stopped modules. An entry with an unknown name is served as it stands. A list with a wrong shape doesn't refuse the module: it is served as `{"malformed": "<reason>"}`, and the log names the reason. No digest changes.

## 0.71.6

- The changed program of one module can be approved by itself, with the new operation `config.plan_program`. Before, the only way was a plan that also approved everything else that waited. Changed settings files and other modules' programs keep waiting.
- The plan that turns settings approval on says for every program file whether it's a CortexKit release, and which version, and on a Mac who signed it. The service never starts a program to find that out.
- `config.status` says since when settings approval is on or off, and how a person confirmed that (`approval`). It's unknown for a change made by an earlier version.

## 0.71.5

- Linux: Alfonso works on kernels before 6.5, such as those of Debian 12, Red Hat Enterprise Linux 9 and Ubuntu 22.04. The service didn't recognise the app there, and its window stayed empty. On such a kernel, the service now proves by its own launch which connection is the app's, so another program can't take its place through a reused process number. Newer kernels work as before.
- Linux before 6.5: changing settings, `ck app trust` and `ck app untrust` work. The service refused them with "configuration control requires a kernel-observed owner-user connection", although the kernel does tell it the account.
- Red Hat and Fedora: the service notices an account without a password and says so, instead of asking a question that nobody can answer (`subc-presence` 0.2.10).

## 0.71.4

- Only a test changed.

## 0.71.3

- A settings file that begins with a byte order mark, as some Windows editors and PowerShell write it, is read like any other. The service refused it as invalid before (`subc-jsonc` 0.1.6).

## 0.71.2

- The service finds `ck` where setup installs it, in `cmd/`. It only looked beside itself, in `bin/`, so on a new computer Alfonso said "Update information is unavailable." and a waiting version of Alfonso was never put in place when it was opened.

## 0.71.1

- "Verify it's you" for a module's request says "requested by Alfonso" when Alfonso asked, and no longer "requested by a local program". It says so only for an app that the service has recognised on that connection.
- The other questions call the app "Alfonso", as its window does, instead of "Alfonso Desktop".

## 0.71.0

- Linux: `app.open` takes the screen from the person's service manager at each start. The service often starts before the desktop, so after the computer's first restart Alfonso opened no window and nobody said why. A display counts only when its server runs under this account, or as root for a session of this account.
- Linux: without a desktop `app.open` is refused with `app_no_desktop`, and an app that ends with an error within its first second with `app_ended_at_start`. Until now both were reported as launched.
- With settings approval on, a release starts with its new settings at once, each with its built-in value. The module receives them together with its other settings at the start, so it starts once and not twice. The history names them ("New in version 1.4.0."), and so do the `notes` of `config.show`.
- A release changes no value that was in force. When it has another built-in value for a setting nobody set, the one from before stays and `config.show` names the suggestion. A value it no longer accepts gives way to its built-in value, or the feature stays off. Lines of a settings file that only the new version understands, also in workspace and project files, wait for an approval. Settings that are gone are left out, and the file isn't changed.
- Nothing gets wider by itself: a bounded setting whose refused value would become looser makes all new settings of that version wait for an approval, and new settings of Connected Devices start by themselves only with their strictest value.
- An undo of the update brings back the settings and the values from before.
- `config.status` lists kept, replaced and waiting settings in `setting_notes`.
- The new read operation `config.program_check` says whether modules could start with program files that aren't installed yet, and why not. It changes nothing, and the start still checks the files itself. It needs the same connection as `config.status`.
- `supervisor.restart`, `supervisor.reload` and `supervisor.swap` read the module's program file before they stop anything. If the service wouldn't start it, they answer `config_gated` with the reason, and the module keeps running. Until now the module stopped first and stayed off.
- With settings approval on, a genuine CortexKit release is recognised as CortexKit's own (`origin: release`, `first_party: true`), as it is without it. Until now, the vault, the message bus and others refused CortexKit's own modules on such a computer. The program must be the one that a person approved or that the service let start as a release, a current signed release list must name it and not withdraw it, and the module must have taken its active settings and answered a health check. It says itself that it runs no code of others, and the script runners and the MCP gateway stay excluded.
- Its own provider declarations count as approved with it, without a question. When they changed, `config.history` shows them as an entry of its own with `approval_channel: "release"`. A program that isn't a release gets nothing from them.
- A release that is withdrawn while it runs is no longer recognised, now also with settings approval on. Turning settings approval on or off keeps the recognition of a running release, if the service proved it at its start.
- A program to which our release lists give no version is recognised as well, with and without settings approval, as long as the newest list names exactly this file.

## 0.70.0

- **Breaking:** `config_store::StoreBody` has the new member `releases` and is `#[non_exhaustive]`, so the next member breaks nobody. Start from `StoreBody::default()` and set members.
- Takes any `cortexkit-project-identity` from 0.1.7 on, so a module can use a newer one beside this crate. It was fixed to exactly one version.
- "Verify it's you" names the asking program as "process 4121" and no longer as "pid 4121".
- When Alfonso or a phone shows a question of the service in full, "Who asked" says "A program on this computer" with its path and process number, instead of "pid 11099 (…)".
- A module that isn't running is never reported as healthy. Until now, `supervisor.health` and `supervisor.list` repeated the last answer it gave while it ran. Both now carry `stopped` with a code and a sentence: switched off, stopped for an update, ended by itself, failed too often, or refused, and then why.
- With settings approval on, a refused program is no longer refused for ever. The service reads the file again at every start, and starts the module by itself when the approved file is back. Until now, only the approval of a different program ended a refusal, also after a restart of the service.
- A copy of an approved program is the approved program. The service compares path, length, SHA-256 and, on macOS, the signature. The place of the file on the disk only counts between the check and the start.
- A refused module has the state `failed` in `supervisor.list`, which every client knows, instead of `stopped`.
- With settings approval on, a genuine CortexKit release starts without an approval of its own. The service records it as a generation with the source `release`. All of this must be true: only the content of program files changed, each changed file stands in a signed release list for this program and this kind of computer, the version isn't older than the highest one approved for the module, and the newest list the service ever read hasn't withdrawn it. Arguments, environment, folder and settings always stay the approved ones.
- The version that the last update replaced may come back once, so an update can be undone. A component without a version in our lists passes only with the program that the newest list names.
- The approved store keeps the highest version of each module, the replaced version, and how new the newest release list was. A restart or an older list put back on disk lowers none of them. A store with such a generation needs service 0.70.0 or later.
- On a development service, a build with a matching placement record starts too, as a development generation. Released services have no code for that.
- `config.status` names each program file that waits for an approval in `waiting_programs`, also while the old program still runs, and counts them in `pending_proposals`.

## 0.69.4

- A module can ask for a "Verify it's you" that only a person at this computer may answer. It adds `answer_at: "this_computer"` to `operator.confirm`. Then no paired phone or desktop is asked, and no shortcut approves the request. The reply says in `interactive` whether a person really confirmed in a prompt on this computer, and the audit line says so too. The service advertises `operator-confirm-answer-at/v1` to modules. It refuses an unknown value, and the member together with `review`, before it asks anybody. Requests without the member work as before.
- "Verify it's you" on an account without a password is refused with the new reason `account_without_password`, so an app can say "set a password first". On Linux nobody is asked first; as soon as a password is set, the next question works without a restart. On Windows without Windows Hello it is the answer when the person typed nothing. A paired phone can still answer, and everything that isn't certainly a missing password is asked as before.

## 0.69.3

- A setting for all computers can be saved again, for example a spending limit. The service refused it for every module whose name is reserved, and since `ck setup` reserves all names, that was every module. Now each module's own `x-ck-fleet` mark decides; only Connected Devices and the service itself take no such setting.
- The service recognises the released Alfonso app from version 0.2.0 on, on macOS, Windows and Linux. The app can then show approval cards and chats and act for you, without `ck app trust`. Older and pre-release versions stay out. On Windows and Linux the service recognises only an app that it opened itself, from the signed release list: open Alfonso from the menu or with `ck app open alfonso-desktop`. An app whose file was changed isn't opened.
- macOS: when a released Alfonso isn't accepted, the message says that it is too old or was changed, and how to install it again. Before, it named `ck app trust`, which can't help a released app.
- `operator_apps::release_recognition()` says which released Alfonso a build recognises.
- The built-in `daemon` settings group is now titled "CortexKit service" in settings lists, approval cards and safety pages. Refusals, approval prompts, setting descriptions, and machine-id and config errors now call it "the CortexKit service" or "the service" instead of "the daemon".
- A log line with a time that the strict reader refuses for another reason, such as a bracket at its end, keeps its place in time. It was sorted after all lines with a time.
- On Macs and Linux computers with an Arm processor, the service reads its programs about nine times faster when it checks them, because it uses the processor's own SHA-256 instructions. A start with all modules reads over two gigabytes.

## 0.69.2

- A module that started before this computer had any signed release list is recognised as CortexKit's own as soon as the first list appears, without a restart. Its running program is proven at its start, as for every other module.
- Without a module that knows projects, the settings of all modules count as completely checked. Before, `ck doctor` reported for every module that some project settings could not be checked.
- Linux: the service gives memory back that it needed only at its start. On an empty computer it held 352 MB, of which 143 MB were free.
- `updates.status` and `updates.watch` show the newest update run in `apply`: whether it runs, how it ended and why.
- Connections over TCP and connections over the local endpoint (the Unix socket, or the named pipe on Windows) no longer share the 256 places for connections that haven't proven the connection key yet. Each kind has 256 of its own.
- When all places of one kind are taken and a newer connection waits, the oldest connection that has had its place for at least 500 ms without finishing the handshake is closed to make room. Before, it kept the place for up to two seconds. While nobody waits, a slow client still has the full two seconds. The log names it with the reason `slot_given_to_newer_connection`, at most once a second. `ConnectionError` reports it as `UnauthenticatedCapacity`.
- Built with subc-cgroup 0.1.12.
- Two people with their own accounts on one computer can both use CortexKit. When port 8757 is in use and neither `SUBC_PORT` nor `port` in the settings names one, the service takes a free port, and its log says which. A port that you named is never replaced.
- A module that reports "degraded" is recognised as CortexKit's own, too, and gets the permissions that come with that. Before, it had to be healthy once. The Credential Vault, for example, stayed unrecognised for as long as one of your sign-ins had expired, and a module that was degraded because it lacked those permissions could never get them.
- When "Verify it's you" goes to your phone and other devices, the log names the question's id, so it can be found in the log of Connected Devices as well.
- Linux: `ck module list` says whether the Credential Vault needs a restart after an update. It always showed `unknown`, because the vault hides its program file from every other process. The service now compares the file it recorded when it started that same process with the file on disk, and names this check `linux_spawn_inode` in `ck --json provenance`.
- Linux: an update with `ck upgrade` no longer stops at the Credential Vault with "the running image did not match the destination". The answer is there as soon as the vault runs, also for the `ck` of an earlier version that installs this one.
- Linux: the Credential Vault is recognised as CortexKit's own program on a busy computer, too. It could hide its program file before the service had looked at it. For a signed program, the service then goes by the open file that it started.

## 0.69.1

- Linux: with the new rule from `ck setup operator-prompt`, "Verify it's you" can also ask a person who is logged in over SSH.
- Linux: a "Verify it's you" that a command on this computer needs is asked where that command runs, also when a module asks for it. The service proves first which process it is. Requests of Fonsos and other modules never appear in that terminal.
- `server.describe` says in `operator_prompt` whether "Verify it's you" can be asked on this computer: ready, not set up, an account without a password, or not possible. It comes with a finished sentence. Nobody is asked for it.

## 0.69.0

- The module `privileged_prompt` is no longer public. Nothing outside this crate used it, and every change to a question would have needed a new minor version.
- On Linux, modules start again after the service's systemd unit gets another name. A record from the old unit blocked each of its modules for ever, because the service refuses to touch a folder outside its own unit. Now it looks whether the recorded folder still exists. When the folder and the recorded process are both gone, the row is dropped. A folder that still exists is left alone and keeps the module blocked. (issue #179)
- When such a record still blocks a module, `ck module status` and `ck module list` name the module, the record file and the recorded folder, and say what to do.
- A planned stop waits until the last change to `live-children.json` is on disk. Before, the process could end between writing the new file and putting it in place, so the next start found stopped modules in the record. The wait stays inside the existing time limit for a stop. The next start removes temporary record files left by earlier versions.
- On Linux, the Credential Vault is recognised as CortexKit's own program. It hides its program file from every other process, so the service couldn't prove what it runs, other modules could refuse some of its functions, and `ck doctor` warned about it. The service now uses what it saw itself when it started that same process. That also works where Linux hides such a process completely (`hidepid=invisible`).
- "Verify it's you" names the program that asks also when it reached the service over its local socket or pipe, as `ck` does. The question said "an unidentified local process". After three refusals, the ten-minute pause then counts for that program and not only for one connection.
- The question before an in-place upgrade of the daemon (`daemon.upgrade_in_place`) shows the SHA-256 of the program it starts. Only a program with that checksum can start. Suggested in issue #177.
- Built with subc-cgroup 0.1.11.

## 0.68.35

- `app.open` lets the installed `ck` put a waiting new version of Alfonso in place before it opens the app. While another `ck` does that, or when it takes longer than a minute, the call refuses with `app_updating`.
- `updates.status` and `updates.watch` show the last result of that in `app_placement`.
- A refresh request that comes less than a minute after the last check still answers `throttled`, but it isn't lost: what `ck` recorded about a waiting app version shows at once, and the check itself runs as soon as the minute is over.

## 0.68.34

- A program that announces a restart (`daemon.shutdown_intent`) but never stops the service can no longer hold back an update for good. Repeated announcements refuse an update for at most 10 minutes in total. What an announcement means for modules and for the next stop stays the same. When an announcement no longer counts, the update also withdraws the restart that it recorded for approved settings: the new version starts with the settings that are active now, and the approved ones keep waiting for a real restart. Until now, one such announcement could refuse every update until the next restart. Suggested in issue #177.

## 0.68.33

- Before settings approval is switched on, a module whose settings were refused because its settings file had a mistake now hears when the file can be read again, within about 2 seconds. Before, a module that had never received its settings stayed without them until it restarted (issue #175).
- A module that finishes its running work before a restart (one that declares `accepting-drain/v1`) now gets up to 10 minutes for that when no limit is set. Before, it got 30 seconds, so a restart or update could cut a model's answer in the middle. An idle module still restarts at once. A limit you set yourself always wins, also a shorter one. Stopping a module, `ck module restart --now`, and a restart after failed health checks keep the 30 seconds, and so do all other modules. `ck module list` shows the limit that applies.
- A plan that sets a safety level also says which level was in force before, in `apply_plan.level_before`, so that an approval card can say "from Careful to Balanced". The new table in `docs/control-plane.md` says for each member of `apply_plan` whether a card must show it, may leave it out, or must never offer approval.

## 0.68.32

- Automations can act on every computer. `flow_scope_authority_owners` now has the default `["basal"]`, the automations module. Before, the default was empty and `ck setup` didn't set it, so on a newly installed computer the service refused every automation's rights. An explicit list still replaces the default.

## 0.68.31

- `catalog.list` says whether the list is complete, in the new member `catalog_complete`. It is `true` when every module in the settings that speaks the service's protocol is listed, and `false` while the service starts, and while settings are read again and modules are added or removed. A program can now tell a module that isn't set up on this computer from one that isn't listed yet. When the value changes, the catalog generation rises and `catalog.watch` reports it.
- A module that the service refuses to manage is listed with the state `failed`. Before, it was missing from the list.
- A method that only tests still use is no longer part of the macOS build. No behavior changed.

## 0.68.30

- A Return or Escape typed for another window just as "Verify it's you" appears no longer declines the request. A decline within 1.2 seconds is asked once more, inside the same time limit. Built with subc-presence 0.2.6.
- `ck module rescan --dry-run` answers in time on a computer with many large modules, and names the real reason when it can't. It read and checked every module's whole program inside a five-second limit meant for the settings file. Now it reads no programs before settings approval is switched on. After that it remembers the programs that haven't changed, doesn't hold up modules that read their settings, and has its own refusal `rescan_program_observation_timeout`, which you can simply retry. Approvals and starts still read every program again.
- When the daemon has not finished checking the app on a connection, `connection.describe` says so instead of making it look like the app was not recognised.
- Alfonso's developers get recorded replies for turning settings approval on and off (`vectors/config-stamp-v1/`), and the guide now says correctly that a trusted Alfonso release can approve both. No behavior changed.
- On macOS, Alfonso's Trust button approves only exactly the build it showed. If the app at that place has changed meanwhile, the service refuses (`build_changed`) before it asks for Touch ID.

## 0.68.29

- When an approval question went to the person's other devices and none of them can show the full list, the service's own record says so (`review_unsupported`) instead of `unknown`.

## 0.68.28

- On Linux, settings of a module that hides its program file can be changed again. The credential vault hides it to protect its memory, so the service refused every settings change for it (`program_refused`), and the safety level Locked couldn't be applied. The service now uses the file it saw itself when it started that same process.
- On macOS, the question whether to trust an Alfonso development build names the program that asks, also on a busy computer. Before, it could say "Unknown local program".

## 0.68.27

- `catalog.list` answers while many modules start or stop at once. Before, it refused with `backend_error` (`catalog changed during serialization`) when the catalog changed three times in a row while a reply was built.
- With the new `key-list` feature and a configured key-list source, serve `trust.keys_get` to registered modules. The feature is off by default, and a default build neither advertises nor answers the operation.
- On Windows, the daemon confirms the started program with the kernel's own record of its image before it lets Alfonso Desktop, a module or a manifest probe run. A module with an approved program must also run the exact file that was approved. A program that can't be confirmed is ended and the launch is refused.
- On Windows, a module program configured without an extension is now identified and approved as the `.exe` beside it when that file exists, because that is the file Windows starts. If such a module has an approved program recorded under the name without the extension, it needs a new approval.

## 0.68.26

- A freshly started module gets its first-party mark about a second after it registers, not after about 30 seconds: the service asks it early and repeatedly whether it is ready. Requests to the credential vault then hardly ever meet a route that is being replaced. Early answers other than `ok` never count as failures.
- Add `operator_apps::check_installed_release(bundle)` on macOS, so `ck` can check an installed Alfonso with the daemon's own rule before opening it.
- On Windows the daemon knows where setup installs Alfonso (`%LOCALAPPDATA%\Programs\Alfonso\Alfonso.exe`). The daemon still opens no Alfonso release on Windows, so `app.open` answers as before.

## 0.68.25

- Add staged in-place upgrades on Linux and macOS: `prepare` asks the operator before anything is replaced, and `commit` uses that approval once, on the connection that received it, after checking the placed program. An expired, revoked or undelivered approval can't be used. Both requests are Direct-only. The one-call upgrade is unchanged.
- Add the macOS permission guide. A module can ask an attached Alfonso Desktop to help a person give it a macOS permission, and Desktop can watch those requests, list the programs that need a permission and look up the installed copy of one. All five `permission.setup_*` operations are served on macOS only. They accept a need only from a current first-party module and answer only a freshly checked local Alfonso Desktop. The daemon never gives or records a permission itself.
- An installed program is offered only while the running module, the installed files and their signatures agree with the current release record, or with the development placement record on a development build. Each helper program needs its own record. A program without that proof stays in the list without an installation ID.
- `prepare` refuses for everything `commit` would refuse for (another upgrade, a shutdown, settings work, a module that is starting or stopping, a module not yet settled), before it asks anyone and again before it issues the approval. An approval's five minutes include time the computer spends asleep. On Linux, a staged upgrade stops before the switch if the startup path no longer names the verified file.
- A daemon resumed by an in-place upgrade reports the executable digest it measured itself.
- A frame in dispatch takes about 11 KB instead of 43 KB, because the state of a control request moved to the heap.

## 0.68.24

- A settings plan uses the daemon's own list of changed fields. A module's `config.review` reply now decides only whether to refuse. Before, one module that listed its settings in larger groups made `ck config plan` and `ck config stamp` fail for the whole computer with `module_review_invalid`.
- When a route closes to apply newly verified permissions, requests refused before forwarding now get a daemon-origin `module_reloading` error. Callers can reopen the route. Requests already sent to the module are not replayed.

## 0.68.23

- During an in-place upgrade, record how a carried module was admitted before checking its eligibility. A concurrent settings check can no longer permanently disqualify the module while its image verification is pending.

## 0.68.22

- Module-control prompts, grants, and in-place daemon upgrades can also be answered as operator reviews on a marked Alfonso Desktop or through Connected Devices. The first valid decision closes the other surfaces. Existing grants and shortcuts still skip the prompt. Module names that fold to the reserved daemon name `CortexKit` use a non-reserved display fallback.

## 0.68.21

- Operator reviews: a module's `operator.confirm` can carry a full sectioned review (up to 64 KiB canonical) that the
  person verifies once. Reviews never take summary prompts or shortcuts, and an answer is bound to the admitted request,
  route, review digest and attempt. A marked Alfonso Desktop watches open reviews (`operator.review_watch`) and answers
  one (`operator.review_answer`, `app.confirm` `approve_review`) behind one OS prompt at a time; Connected Devices relays
  reviews to paired phones and Desktops when it advertises review support for the route. `HELLO_ACK` advertises the
  operations and `operator.review_ready` reports which surfaces can show a review. Revoking the Desktop mark invalidates
  its attempt before the mark is removed; when the revocation also closes the connection, the close ends the watch.
  Malformed reviews are refused with value-free paths and never fall back to a summary confirmation.

## 0.68.20

- Synchronize the configuration delivery restart tests on supervisor process events instead of the child fixture's launch log. No runtime behavior changed.

## 0.68.19

- Record a user-only `project_ref` map in the settings display-hints sample and check that `config.schema` serves the key kind unchanged. No runtime behavior changed.

## 0.68.18

- When a spawn gains its first-party mark, the daemon drains and closes its earlier own-caller routes to providers in its approved declarations, so the SDK can reopen them with the mark and the provider's approved entry. Other routes and the spawn's authority epoch are unchanged.

## 0.68.17

- Settings schemas may give an integer or number duration or byte count its unit with the `x-ck-unit` display hint (`"ms"`, `"s"`, `"min"`, `"h"`, `"d"` beside `x-ck-kind: "duration"`; `"bytes"`, `"KiB"`, `"MiB"`, `"GiB"` beside `x-ck-kind: "bytes"`), through subc-config 0.2.12. `config.schema` serves it unchanged; anywhere else the declaration is refused as `schema_invalid`.
- User-facing text calls the computer's approval check "Verify it's you": the safety-level cards ("Dangerous actions also ask you to verify it's you."), the missing approval surface in `config.status` ("Verify it's you (Linux requires the per-user polkit action file)"), and the policy-root refusal messages. Error codes are unchanged. Built with subc-presence 0.2.5 and subc-config 0.2.12.

## 0.68.16

- Settings schemas may mark a string setting as a schedule (`x-ck-kind: "schedule"`), through subc-config 0.2.11. An edit with a schedule the module can't run is refused as `value_invalid` with the problem in plain words, for example "must be a valid schedule: day-of-week must be between 0 and 7". The refusal's `settings_field` rule name is left out, as for other rules without a wire name.

## 0.68.15

- On Windows, serve a module's launch nonce pipe until its register deadline (spawn time plus the module's register timeout, 120 s by default), the deadline the registration channel already uses. It used to close 1 second after spawn. A module that read its nonce any later under load, for example on a first boot, got "could not read the launch nonce". That failure is cached for the life of the process, so every later vault call failed until the module restarted. Service still ends after the one delivery, when the child exits, or at teardown. When the window ends with the nonce unread while the module still runs, the daemon logs one warning naming the module. Requires subc-os 0.1.73.

## 0.68.14

- On macOS, a restart or stop no longer marks a module failed when its drain budget runs out just as the module is exiting. For a short time while a process exits, the macOS kernel skips it when signalling its process group and `killpg` returns EPERM, while waitid does not yet report the exit. The group KILL took that refusal as a failed kill, so the module ended `failed` with a crash exit carrying neither a code nor a signal, and was not restarted. The refusal is now accepted when the leader is still this daemon's unreaped child and no live process remains in the group, as it already was once the leader was a zombie.

## 0.68.13

- Settings schemas may declare project_ref map keys (`x-ck-key-kind: "project_ref"`), through subc-config 0.2.10.

## 0.68.12

- A held launch record no longer stalls a module's connection through capability recomputes. A HELLO queues its HELLO_ACK and then recomputes capability verdicts, and `catalog.update` recomputes inline as well. Both read every supervised module's launch record with a waiting lock, and the connection reads no further frame until they finish. When a record was held at that moment, a module's next request (such as `scope.sync`) went unanswered instead of getting `busy`, and a CI test timed out after 10 s. Recomputes now read launch records without waiting. If one is locked, the recompute is skipped and the capability deadline loop retries it on a short backoff until it goes through. A skipped recompute withdraws any `provided` verdict whose provider is no longer registered, so that verdict reads as a retryable unprovided rather than a stale `provided`. `catalog.update` and the configuration preview read only registrations for their duplicate-claim checks and no longer touch launch records.

## 0.68.11

- Serve `supervisor.stop_for_update` and list it in `subc_ops`. It stops the module like `supervisor.set_enabled` with `enabled: false`, under the same approval, and opens an update window (default 10 minutes, at most 30). While the window is open, `route.open` refusals for the module carry `expected_back: true`, `reason: "updating"` and `until_ms`. Any successful start, enable or plain stop ends the window. At its deadline the module stays stopped, refusals say `expected_back: false` again, and the daemon logs one warning naming the module. The window is kept in memory only, so a daemon restart drops it. `supervisor.list` and `supervisor.health` entries carry `update_hold_until_ms` while it is open. Requires subc-control 0.52.5.

## 0.68.10

- Apply the same single-line text rules to confirmation summaries and module names. When there is no display name and the module ID is unsuitable for display, the prompt shows `a module`.

## 0.68.9

- A route.open refusal log line names the role the caller asked for.

## 0.68.8

- Record whether module confirmations asked paired devices, the result of that attempt, and whether the local or paired-device path decided the confirmation in the daemon audit log. No wire change.

## 0.68.7

- Make two configuration watch tests deterministic when a project rescan is incomplete or a file observation is delayed. No runtime behavior changed.

## 0.68.6

- On macOS, supervise modules and catalog probes with only their named descriptor slots, and start daemon helpers without unrelated descriptors.

## 0.68.5

- Keep module connections reading while live project configuration waits for the registry. A full project queue refuses new project gets with retryable `config_busy` and reports incomplete project diagnostics for declarations that already committed.

## 0.68.4

- User-facing text says Fonso for the partner (Alfonso stays the app name).

## 0.68.3

- Use the shared settings parser when reading layers for approval and display. The rules for reading settings are unchanged.

## 0.68.2

- Ask for module confirmations on paired devices as well as on this computer when Connected Devices supports it. The first verification or decline wins, and the other prompts are withdrawn.

## 0.68.1

- Report a running module as failing, with a reason, when calls to it don't work: it has been unable to take calls for more than two minutes (or, while starting, longer than its configured registration timeout); its calls are stalled (at least 60 seconds without a terminal reply, at least five ordinary calls waiting, three of them arrived after the last terminal reply with the oldest waiting at least 60 seconds, and an ordinary call arrived in the last 60 seconds; watch updates don't hide a stall); or the daemon restarted it twice for the same cause within fifteen minutes. Failures and recoveries go to the log and the activity ledger. Restart rules are unchanged, and a failure clears after its condition has been gone for two minutes.
- A missing required provider doesn't mark its dependents failing. A replacement child starts with fresh observations, and operator and placement actions clear the restart-loop history.
- Measure the share of error replies outside the current two-minute window, counting only callers that received errors. This doesn't change health yet.

## 0.68.0

- Build against the incompatible 0.3 release line of `cortexkit-release-index`.

## 0.67.8

- Record the module-facing fleet `config.get` and `config.review` settings samples from the daemon handlers. Fleet snapshots have no local file path or proposal ID. No runtime behavior changed.

## 0.67.7

- Use `subc`, the settings guard, as the issuer of planned fleet setting records instead of the computer's machine id.

## 0.67.6

- Run a read-only update check after startup and ten minutes after each completed check, keep its report in memory, and write a diagnostic copy to the daemon run directory.
- Serve it through `updates.status` and `updates.watch`. A refresh won't start another check until 60 seconds after the last one finished; a lagging watcher gets `updates_watch_lagged` and subscribes again. Samples in `vectors/updates-v1`.

## 0.67.5

- Accept fleet-wide settings with directional bounds (subc-config 0.2.8). Add samples for shared and local spending limits, including when a local edit is classified as tightening.

## 0.67.4

- On Windows, let Browser and Computer Use launch an app through its verified registration, outside the daemon and module jobs. Validate the executable against the containment floor, and clean up unclaimed suspended processes without closing settled apps. The Windows operation list is pinned separately (`hello-ack-subc-ops-windows.json`).
- Advertise Windows suspended app launch only to the current verified module when the service is available. Bind nonce registrations to the observed process, audit refusals, and settle pending apps on graceful shutdown.
- Keep and report pending launch records when the matching app survives but its original thread cannot be safely cleaned up.

## 0.67.3

- Confirm screen-reader actions from trusted Alfonso Desktop with a local check. The live `screen_reader_actions` setting lets the app reuse a check for up to 15 minutes by default; Locked requires a check for each action.

## 0.67.2

- Add settings samples for overriding a daily spending limit without changing its shared monthly sibling, removing that override, and saving an empty or identical local copy of a shared project map.

## 0.67.1

- Keep empty objects and arrays as local overrides of fleet-wide settings (subc-config 0.2.7). Add settings samples showing independent fleet-wide units, clearing a map locally, and removing the local key to use the fleet value again.

## 0.67.0

- Support `config.show` with `through: "fleet"` to preview an inherited fleet setting without user, workspace or project values. Requires the `subc-control` 0.52 release line.
- Include the fleet-records digest of the canonical record on held and pending `config.fleet_status` records, distinguishing records that share an id and generation.

## 0.66.1

- Report optional `configured_enabled` on live and installed `catalog.list` rows from the loaded module configuration. Runtime `supervisor.set_enabled` changes do not overwrite it, and configuration-only changes invalidate cached catalog bodies. `supervisor.list` already exposes the same distinction.

## 0.66.0

- Breaking for crate users: `StoreBody` and `ConfigCapturer` gain fleet fields,
  and `ProjectLayerSchema::review_tuple` takes the fleet layer.
- Fleet-wide settings. `config.fleet_deliver` (from the reserved fleet key
  registry module only) verifies fleet setting records against the delivered
  device keys and keeps, per subject, the newest record whose value passes its
  own check, in the sealed configuration store. A newer record that can't be
  taken yet (refused here, or its module isn't installed) is kept as the
  subject's pending record and taken once it passes; a record older than the
  held one, or at or below the tombstone of a dropped row, is answered
  `superseded`. Applying or removing a value commits a generation with approval
  channel `fleet_record` and sends `config.changed`; modules whose schema marks
  a setting with `x-ck-fleet` receive a `fleet` layer under their user
  settings. A marked setting takes the fleet value or this computer's own
  values as one unit, never a mix (subc-config 0.2.5).
- A held record that doesn't apply yet (waiting, refused or pending) is
  verified again against each delivery's device keys before it can apply; one
  whose device was removed is dropped with a tombstone. A check without a
  delivery promotes it only when the last delivery verified it, so a device that
  delivery removed or left out keeps it from applying.
- A module whose approved schema this release can't parse gets no new fleet
  values, but a fleet switch still takes the old fleet's values out of its
  views (merged again under the schema with its `x-ck-fleet` hints taken out of
  schema positions only, never out of defaults or other values).
  `config.fleet_status` reports its subjects with reason `schema_damaged`, and
  lists any old values its views still carry.
- While a project settings write planned against fleet records is running,
  deliveries and checks leave those subjects exactly as they are (their records
  answer `waiting`, `guard_unavailable`), they still count toward the row
  limits, and a fleet switch answers `config_busy`. Their records are still
  verified against each delivery's device keys; one whose device was removed
  is marked and dropped once the subject can change, so it never applies.
  Every delivery writes its verdict on each held record before the row limits
  can put one back, so a record put back carries this delivery's verdict.
  Only a record whose own signer was removed is buried. A pending record whose
  signer is only left out, behind a row dropped for its removed signer, leaves
  the rows without a tombstone and can be delivered again. When the write ends, the
  daemon checks those modules again. The plan's binding also names the fleet
  and the record's digest, so a same-generation record with other bytes, or
  another fleet, makes the plan stale.
- `config.plan` with a `fleet` edit returns the unsigned record to sign,
  chained past any pending record or tombstone. `config.fleet_status` reports
  each subject's held record, its state (`applied_overridden` while the user
  settings set something inside the setting), and its pending record. A user,
  workspace or project edit inside a fleet setting binds the record it was
  planned against (`apply_plan.fleet_records`), and approving or applying the
  plan refuses `plan_stale` once that record changed.
- Limits: 64 records per delivery, 8 KiB containers, 64 KiB values, 1024
  subjects and 8 MiB of rows per fleet, 128 subjects per module, tombstones
  for the current and previous fleet only, within 512 KiB, and a 24 MiB share of the store for rows, fleet
  generations and their pruned summaries. Fleet generations have their own
  recent-history allowance, so they never push the person's own generations
  out of rollback history.
- A store holding fleet rows or tombstones raises its version floor to 0.66.0.
- Open: fleet values copied into the views of the person's own generations are
  not counted in the fleet's share (they are bounded by the row limit and the
  history allowance); a recheck still busy after four tries is logged, and the
  record waits for the next declare, approval or delivery; once a subject's
  tombstone is dropped (or after a store recovery), a record older than its
  last one is taken as new.
- Tests only: `config.show` reports defaults for a referenced optional object,
  and removing an override with `config.plan` reports the default value and its
  layer.

## 0.65.1

- Tests only: verify that `config.show` reports defaults for a referenced
  optional object and that removing an override with `config.plan` reports the
  default value and its layer. No runtime change.

## 0.65.0

- **Breaking for Rust crate users:** the daemon uses `subc-control` 0.51, whose `ConfigWatchEvent::Change` adds a `problems` field. Build integrations that share control types against this release line. Existing JSON readers can still decode Settings responses.
- Compare native Settings file paths in Windows tests and use portable paths in the sample vectors.
- Report saved settings conflicts at declaration and in Settings without refusing the declaration or changing settings delivery. Log refusal pointers and rule names without values.

## 0.64.18

- On macOS, keep the static bundle-seal verdict of the operator app's last successful full check and reuse it for route binds, `connection.describe`, operator shortcuts and settings review while no file in the bundle has changed, for up to ten minutes. The live process, trust and release floor are still checked every time; a dev-build untrust forces a full check.

## 0.64.17

- Agent-command declarations probe only the declaring module's accounting scope and the processes needed to verify the batch. A declaration that needs a full walk no longer widens pending scoped validations. The sampler no longer serves a narrowed cached table to a full-walk request.

## 0.64.16

- Reuse unchanged settings file observations across daemon polls and desktop watches instead of rereading and revalidating their contents.

## 0.64.15

- Tests only: add a `config.plan` sample for the first user override of an optional nested opaque JSON setting without a default. No runtime change.

## 0.64.14

- Tests only: add two opaque JSON `config.plan` samples, for the first user override and for changing an amount in an existing rule array. No runtime change.

## 0.64.13

- Fix Windows `app.open` failing with access denied when the daemon's root job is installed. Requires subc-jobobject 0.2.6; supervised modules still cannot break away.

## 0.64.12

- Confirm fleet grants and settings through `app.confirm` with a daemon-written prompt for this computer, every computer, or a fixed list of up to 64 computers.
- Tests only: settings watch tests wait up to 30 s for each event, so a loaded Windows runner no longer times them out at 5 s.

## 0.64.11

- A daemon resumed by an in-place upgrade no longer exits on one failed
  readiness probe. It waits for its local socket to accept, then retries the
  TCP probe with a short backoff until the carried children's reconnect
  deadline. A cold start keeps its single probe. A failed probe now logs its
  endpoint, error kind and elapsed time at WARN.
- The old image writes a small record of the resume attempt beside the
  handover; the resumed image removes it once it has published its connection
  file. A cold boot that finds a fresh record holds the carried children it
  names (after checking pid, start time and executable) instead of ending
  them, blocks their modules' fresh starts until each exits, ends any still
  running at the hold deadline with the usual verified signals, and reports
  the attempt in `server.describe` `last_upgrade` with
  `stage: "daemon_restarted_cold"`.

## 0.64.10

- Validate and preserve the `x-ck-fleet` hint in module declarations. The daemon
  does not send a fleet settings layer yet.

## 0.64.9

- Tests only: record catalog list and watch vectors across a supervised replacement drain, including the route refusal while the replacement warms.

## 0.64.8

- Tests only: two bootstrap tests wait up to 30 s, sleeping between checks, for the daemon to publish its connection file, so a cold Windows runner no longer times them out at 5 s.

## 0.64.7

- Tests only: pin user-layer `pending_plan` samples showing a capture plan in `config.modules`, `config.watch` and `config.show`, the absence of the marker for edit plans, and capture-wins when both are pending.

## 0.64.6

- Return a final `target_unavailable` refusal with `reason: "role_not_provided"`
  and `expected_back: false` when a live, registered target lacks the requested
  role. Availability checks come first so a restarting target can still be
  retried even if its old registration lacked the role.

## 0.64.5

- Tests only: publish stamped project-layer settings edit plans for setting and removing a key.

## 0.64.4

- Accept `x-ck-inherits` in module settings schemas and return it to settings
  readers. Deploy this daemon before modules declare the hint; older daemons
  refuse it. Merging and source attribution are unchanged.
- Tests: pin how `config.plan` reports nested arrays, empty sections,
  overrides equal to the inherited value, and shadowed edits.
- Preserve live launch-nonce consumer identity across in-place daemon upgrades for modules whose primary registered over the inherited channel.

## 0.64.3

- Keep a carried module running when its resume HELLO arrives while the configuration owner is briefly busy after an in-place daemon upgrade. The HELLO now waits for the owner until the adoption deadline instead of being refused, which restarted the module.

## 0.64.2

- Keep carried modules running during an in-place daemon upgrade when configuration publication is briefly busy.

## 0.64.1

- Wait for the added module's process to start before reading its status in the latched-failure reconcile test.

## 0.64.0

- Carry unstamped launch evidence in handover format 4 and re-evaluate it after resume so eligible modules can keep their first-party mark across an in-place daemon upgrade. Send format 3 without evidence to older recipients.

## 0.63.1

- Wait for the survivor fixture to exec `sleep` before checking its name in the group recovery test.

## 0.63.0

- On unstamped installs, mark a ready supervised module as first-party after
  verifying its running image against the signed kept release index. Its own
  registration-channel HELLO must declare that it does not host third-party
  code. Legacy nonce registrations and launches with loader environment
  variables do not qualify. When the mark is activated, the daemon approves
  the provider declarations requested in the verified module's HELLO. A
  process adopted during a daemon upgrade stays unmarked until the module
  restarts and the new launch can be verified.
- Recheck verified release spawns when the current index changes and every ten
  minutes. A withdrawal permanently clears that spawn's origin and grants
  without restarting it or affecting other spawns.
- Development daemons also accept placement records published before a fleet
  restart, with signed release evidence taking precedence. A changed placement
  record clears that spawn's origin and first-party grants. Release builds
  do not include the placement reader.
- `app.open` can verify an installed desktop app against kept signed history
  after a module-only upgrade. Platform release floors and current index version
  bounds still apply. On Windows, the kept index's `current` pointer can be a
  regular file or a legacy symlink.

## 0.62.0

- Allow trusted desktops to request local presence before approving a request from another computer. Validate both display fields before showing the prompt.

## 0.61.4

- `scope.describe` reports a scope whose deadline has passed as `ended`, with its
  epoch and no stamp, before the expiry sweep runs. It no longer answers `live`
  for up to a second after the deadline.
- Box the control-frame dispatch future. A caller that awaits several control frames in one
  async function no longer overflows a Windows debug thread stack.

## 0.61.3

- Log routes closed after a planned module exit at INFO instead of WARN. Name
  both the module that opened the route and its target. The `route.closed` wire
  reason is unchanged.

## 0.61.2

- Stop forwarding new requests on a scoped route at its deadline rather than
  waiting for the next expiry sweep. A refused request also triggers normal
  scope expiry and route closure.

## 0.61.1

- Log a WARN with the module id, code and reason whenever the daemon refuses a
  module's HELLO. Before, a refused registration left only the module's crash
  exits in the daemon log.

## 0.61.0

- Keep installed modules in `catalog.list` and `catalog.watch` and report their
  lifecycle state. Retain the last accepted declarations for modules that are
  not running, with bounded storage that favors recent registrations. A
  filtered lookup stays available during changes to other modules. Manifest
  probes use the launcher's containment and cannot overlap a new launch while
  their container is still populated, including across a Linux daemon restart.
  Route admission is unchanged.

## 0.60.6

- Return Balanced and the seven rules that never change at any safety level in
  `config.safety_question`. Safety level previews and config plan views label
  each setting that tightens or loosens its schema bound, without changing
  approval digests or decisions.

## 0.60.5

- Count adding an effective entry to an object marked `x-ck-absent: "loosest"`
  as tightening when reviewing a settings change on a stamped store. Additions
  masked by defaults or other layers still require approval.

## 0.60.4

- Ask the paired Alfonso Desktop that opened a route to approve module requests
  through Connected Devices. Desktop approvals use the registered hardware key;
  paired phones still require a production build, proven on each connection.

## 0.60.3

- Let marked Alfonso Desktop connections request local interactive confirmation of account deletion with `app.confirm`. No shortcut or settings level can approve it.

## 0.60.2

- On Windows and Linux, ask before letting each trusted Alfonso test build act as Alfonso Desktop. Approval lasts until the daemon restarts or the build is no longer trusted. Signed releases do not ask.

## 0.60.1

- `route.open` with `expect_target` now matches a module carried across an in-place daemon upgrade. The check and the reply's `target` use the incarnation of the daemon that launched the spawn, the same pin the catalog reports, instead of the running daemon's incarnation, which refused every pinned call to a carried module with `target_changed`.

## 0.60.0

- Launch Alfonso Desktop on Linux from a sealed memfd and revalidate its stamp for connection descriptions and opted-in route delivery; the production Linux release switch stays off. On Windows and Linux, launch and mark a build verified against the signed release index or a revocable, presence-approved checksum test build. Test builds never review daemon settings; untrust closes the launch's connections, is rechecked at route attachment, takes effect in memory first and waits for a launch in progress. Windows launches run a sealed, held private copy with protected DACLs, mitigation policies and an environment allowlist, and pipe clients are matched by creation time; Linux launches disable implicit Vulkan layers and refuse traced apps. Captures stop at 1 GiB, launch checks are bounded, and stored records `app.trust` would refuse are ignored.

## 0.59.5

- Serve unstamped user settings without capturing program files, log module settings request outcomes, and bound `config.plan` to 25 seconds.

## 0.59.4

- Test only: the carried-stop containment test waits for the roster to remove a
  retained group record after stop, instead of expecting it gone at once.

## 0.59.3

- Serve the safety preset card text and headline order from the daemon. A
  local owner can read and record the per-user answer state without a prompt.
- Match Balanced on a fresh install: undoing an update does not ask by
  default, and Balanced and Careful ask about routine actions only outside the
  Alfonso app.

## 0.59.2

- Add plain-language titles for built-in daemon settings and their choices.

## 0.59.1

- Recovery test: wait for both the started module and the completed exit, since the daemon
  starts staged modules before it completes the exit.

## 0.59.0

- Add built-in daemon safety settings and APIs to read and plan safety levels.
- Enforce safety settings for routine actions, terminal requests, and module
  control. Production phone routes still ask the phone for approval.
- Record when settings approval was skipped by policy and prevent undo to a
  daemon too old to read those history records.

## 0.58.6

- Test only: use a fixture process that is not a group leader for the stale-PID adoption assertion.

## 0.58.5

- On macOS, declared operations requested through the trusted Alfonso Desktop
  no longer show an unnecessary Touch ID prompt when the app's signature takes
  longer to verify. This also applies to modules that do not request desktop
  identity in their route metadata, and to tightening-only settings changes
  from a verified Alfonso Desktop release.

## 0.58.4

- A module's operator confirmation on a route a production phone opened asks that phone,
  through Connected Devices (`presence.request`), instead of the computer. An
  unavailable phone path fails closed without prompting on the computer.

- A module's operator confirmation on a route a production phone opened asks that phone,
  through Connected Devices (`presence.request`), instead of the computer. An
  unavailable phone path fails closed without prompting on the computer.

## 0.58.3

- Report known CortexKit providers of unmet capabilities in `config.schema`
  and `config.show` from a built-in module list shared with setup.

## 0.58.2

- Pass through the `x-ck-needs-fleet` settings hint in `config.schema` without
  reporting fleet membership in `dependencies`.

## 0.58.1

- Test only: config-settings-v1 samples for a tightening-only `config.plan` and `config.plan_get`.

## 0.58.0

- Serve per-process measurements and merged module logs over client channel 0, including a live log subscription.
- Breaking for library users: builds against subc-control 0.48.
- Report unmet settings requirements and host platform exclusions in
  `config.schema` and `config.show`, independent of module health.

## 0.57.9

- Identify tightening-only settings plans and apply them without a presence
  prompt when requested by the trusted Alfonso desktop app. Retained history
  records the exemption separately from the approval channel.

## 0.57.8

- Relay publisher-owned event `body_schema` objects unchanged in `catalog.list`.
  HELLO refuses malformed or oversized schema declarations; the daemon does
  not check event bodies against the schema.

## 0.57.7

- Advertise `route-open-expect-target/v1` and refuse a mismatched target pin
  with `target_changed` before sending `route.bind`.

## 0.57.6

- On graceful Unix daemon shutdown, give supervised primaries opting into
  `drain-daemon-shutdown/v2` up to 20 seconds to finish running tool calls
  while other modules still serve requests. The existing drain follows as soon
  as every participating primary is ready or gone, or the deadline expires.
- Shorten the wait after closing connections when necessary so the daemon
  signals stragglers within 29 seconds of starting its graceful drain.

## 0.57.5

- Start Unix registration-channel authentication before the supervisor writes the
  live-child record. Modules do not time out waiting for the daemon's proof
  when that write stalls; registration still waits for launch admission.

## 0.57.4

- `operator.confirm` and every other operator confirmation now need a person to
  answer a prompt on every platform. On Linux, a site polkit rule that grants
  the CortexKit action without asking used to confirm a module's request; it
  now answers unavailable, as settings approval already did.

## 0.57.3

- Give carried modules' upgrade announcements two seconds to flush before
  unwinding, and log the announcement step and elapsed wait if it fails.

## 0.57.2

- Show schema-default sources for untouched settings inside an object first
  supplied by a higher layer, including individual dynamic map keys.

## 0.57.1

- Admit `x-ck-level` display hints at declaration and preserve them in `config.schema`.

## 0.57.0

- Refuse live catalog updates that change a known management operation's kind
  or a known tool's execution mode. Removing a name does not reset its kind;
  changing it requires a new HELLO registration.
- `RegistryError` gains `OperationKindChanged` and is now `#[non_exhaustive]`,
  so later refusals can be added without another breaking release.

## 0.56.23

- Tell opted-in supervised modules when an announced daemon shutdown or an
  in-place upgrade will end their kept processes. Module restarts and client
  route notices keep their existing reasons.

## 0.56.22

- Return a retryable `target_unavailable` when a module registration disappears
  or changes during `route.open`, rather than treating it as a grant denial.

## 0.56.21

- Use module display names in operator confirmation prompts when available.

## 0.56.20

- Build against cortexkit-release-index 0.1.0. Enable its release-key and Linux
  version-floor overrides only through the non-default `test-support` feature.

## 0.56.19

- Build against subc-presence 0.2.4: the Windows confirmation prompt is titled "CortexKit confirmation".

## 0.56.18

- Tests: pin which route openers cannot obtain operator app metadata on a module bind.
- Revalidate the Windows launch incarnation before delivering cached operator app metadata. Windows delivery stays off by default.

## 0.56.17

- Admit settings with a string `oneOf` of titled constants, and plan edits to
  them as scalar field changes.

## 0.56.16

- Refuse module routes from untrusted Alfonso Desktop builds on macOS, regardless of the target module’s capabilities. Channel-0 control stays available for trust diagnostics.

## 0.56.15

- Drain and restart a running module after an unstamped user settings edit
  whose strongest apply policy is `module_restart`.

## 0.56.14

- Tests: check that replaying an agent command finish adds no CPU of its own,
  independently of Windows job accounting crediting previously measured CPU.

## 0.56.13

- Tests: the phone approval tests wait up to 30 s for a card instead of 5 s, so a heavily loaded CI run no longer fails the full-writer-queue case on a slow first delivery.

## 0.56.12

- Validate optional `module_name` declarations at HELLO and mirror them in
  `catalog.list` without changing `display_name`.

## 0.56.11

- Add `catalog.list` test vectors for modules with and without a declared icon.

## 0.56.10

- Log one `subc.control` WARN (not for `anchor_pending`, a normal wait) per refused module settings operation
  (`config.declare`/`config.get`/`config.applied`) with the daemon's refusal
  code and message, and one INFO per admitted `config.declare`.

## 0.56.9

- Accept the `x-ck-ordered` settings display hint on arrays and preserve it in
  `config.schema` replies.

## 0.56.8

- Accept settings schema display hints for tables, model keys and filesystem
  pickers and preserve them in `config.schema` replies.
- Name the schema root in declaration errors and tell module owners when the
  `$schema` declaration must specify draft 2020-12.

## 0.56.7

- Refuse malformed module icon names at HELLO with `invalid_manifest`, and
  mirror valid declarations in `catalog.list`.

## 0.56.6

- Tests: Keep caller attestations off binds to targets with unrelated capabilities, and scope bind proofs tied to the live epoch.

## 0.56.5

- Validate optional management operation titles, groups, and dependencies at
  HELLO, and mirror them in `catalog.list` when declared.

## 0.56.4

- Refuse an in-place upgrade before rereading the executable when its file
  metadata has already changed before the final digest.

## 0.56.3

- Include a setting JSON pointer in file errors when a refusal identifies one
  setting. Whole-file errors omit it.

## 0.56.2

- Log one info line per in-place upgrade step from the handover write to
  exec (handover write, fsync, final hash, exec call and return), with the
  attempt id and the milliseconds since the request was admitted. The
  listeners stay paused for the whole attempt, so a stalled step otherwise
  shows only as client handshake timeouts.
- Test fixture gates log when they wait and when they give up, and a gate
  that gives up reports its own error text.

## 0.56.1

- On macOS, let route binds wait up to five seconds for desktop app evidence
  while keeping the shorter deadline for connection descriptions and shortcuts.
  Binds can extend a shared native check without asking shorter waiters to stay.
- Cache the trusted development-build list in the daemon and count unstamped
  binds in rate-limited warnings when desktop app evidence is unavailable.

## 0.56.0

- Require `subc-transport` 0.19.0, the minor release for `subc-protocol` 0.39.

## 0.55.2

- Give the two FIFO-executable spawn tests a 10 s bound instead of 250 ms, so a loaded runner does not fail a correct refusal.

## 0.55.1

- Record a settings edit plan with a `new_sessions` field and a `live` module transition.

## 0.55.0

- Relay a module's health `summary` to `supervisor.health` and
  `supervisor.health_probe` when it passes the summary rule (one line of at
  most 200 Unicode scalar values, no control characters, no `{` or `[`, no
  backticks except one final `ck …` command). Drop one that breaks the rule,
  log the reason once per module per reason at WARN without the text, and still
  count the rest of the answer. A failed probe or a new spawn clears it.
- **Breaking:** `ModuleHealthStatus` gains a public `summary` field, so code
  building it with a struct literal must set it.

## 0.54.25

- Deliver `new_sessions` settings exactly like `live` ones: a plan changing only
  `live` and `new_sessions` fields keeps the module's transition at `live`, and
  nothing restarts or rebinds.

## 0.54.24

- Publish a spawn-bound module's requested provider declarations as effective
  when its HELLO explicitly declares that it does not host third-party code.
  Otherwise use the approved set. Report the effective digest on catalog entries
  and on route replies for the serving spawn.

## 0.54.23

- Protect the daemon's dedicated worker threads as soon as their entry points
  run on Windows.

## 0.54.22

- Create Windows modules with restricted process and primary-thread access
  from the first instant, then resume through the retained creation handle
  after job assignment and roster admission.
- On Windows, a successful job termination now completes a module kill; the
  direct-child kill runs only when there is no job or the job termination
  failed.

## 0.54.21

- Keep trusted macOS app stamps on routes reopened during bursts by waiting for
  peer identity capacity and sharing overlapping checks on each connection.
- Rate-limit warnings when a route stamp cannot be revalidated, without treating
  a failed check as a signature mismatch.
- Prevent a hung initial verification from taking a second identity worker, and
  check for development-build revocation again before attaching a route stamp.

## 0.54.20

- Check space on the data volume at startup and every minute, logging when
  space becomes low or recovers. Report the latest sample in `server.describe`.

## 0.54.19

- Warn when a module spawn reaches its claim connection cap, with live and
  reserved counts. Rate-limit repeated warnings without logging bearer tokens.
- Fix an unused import in macOS release builds without `test-support`.

## 0.54.18

- Let `ckdev-` test daemons stamp routes from one named harness as
  `alfonso-desktop` for modules that advertise `operator-app/v1`.

## 0.54.17

- Publish byte-checked samples for the macOS desktop development build trust
  wire format.

## 0.54.16

- Build against subc-presence 0.2.3: the doctor stream's batch confirmation on
  Windows and the fixed Linux polkit bus connection.

## 0.54.15

- Keep the loopback TCP listeners bound across in-place daemon upgrades on
  Linux and macOS, so another socket cannot take the port between images.

## 0.54.14

- On macOS, let the owner approve individual signed desktop development builds
  with an OS presence prompt. Pin each approved build in the daemon's keychain
  access group, and check the resource and nested-code seal before recognition.
- Name the requesting program and bundle path in trust prompts. Revalidate
  stamps against the receiving registration at route bind, and end affected
  connections when a build is untrusted.

## 0.54.13

- Report health and drain timeout changes in rescan results. Serve the daemon
  PID and uptime from daemon startup.
- Update the `subc-presence` dependency to 0.2.2.

## 0.54.12

- Test-only: config status vectors use fixed startup environment inputs instead
  of reading the test runner's environment.

## 0.54.11

- `server.describe` lists `hub-commands/v1`: the `ck` installed with this
  daemon has `ck hub status`, `ck hub move` and `ck hub join`. Apps check it
  before telling the person to run one of them. `HELLO_ACK` doesn't carry it.

## 0.54.10

- Test-only: supervision tests check the original child rather than mistaking
  a process that reused its PID for a child that survived cleanup.

## 0.54.9

- Test-only: a Windows supervision test switched its accepted socket back to
  blocking mode before reading, so it waits for the child's report instead of
  failing with WouldBlock.

## 0.54.8

- On Windows, keep module stores and daemon runtime data in local app data
  rather than roaming app data. `XDG_DATA_HOME` still overrides the default,
  and configuration still uses its separate roaming location.

## 0.54.7

- Test-only: keep the registration retirement socket open in an execed helper
  so it cannot stall concurrent child spawns before the tests reach retirement.

## 0.54.6

- Apply workspace settings files only when the workspace root is approved.
  Roots without a reported approval are ignored.
- Test-only: the late project write test gives the root I/O pool 3 seconds
  instead of 500 ms to start its write, so a loaded Windows runner doesn't
  miss the write it holds open.

## 0.54.5

- Log when the daemon ends a carried container, including the module ID, the
  reason, and the number of members when known.

## 0.54.4

- Apply drain timeout edits on module rescan, including changes to the inherited
  daemon default. A drain or swap already in progress keeps its original budget.

## 0.54.3

- An in-place upgrade now resumes a module that keeps its container across
  restarts (`carry_containment: true`) when no cgroup holds it, as on macOS.
  The old image hands over the pinned process group in an optional
  `carried_container` handover member. The new image takes the container
  over only after proving that the pin is still its unreaped child, with the
  recorded birth, boot and session, and that the module is in that group.
  The container then keeps its helpers through later module restarts.
  Without that proof, or if taking it over fails later, the module is held
  until the handed-over group is proven empty, even when its recorded row is
  missing. The pin is reaped only after an exact identity check and an empty
  scan, and only then does a replacement start. Reaping the module never drops
  the container's recorded row. A missing row is restored before settlement;
  failed writes keep the module held and are retried. If process visibility is
  incomplete, the daemon keeps the module held rather than guessing the group is
  empty. Resume HELLO refuses a module that has left its carried group.
- Keep the reaped carried container's record, which holds back a replacement,
  until the roster removal is durable. If that record is missing during
  shutdown, write it again within the module's shutdown budget, even after a
  second termination request. Without a proven pin, stop
  only the recorded anchor with a matching birth, and hold the module while
  any unrecorded group members survive.
- Keep shutdown within the module's deadline even if saving the record that
  prevents a replacement from starting stalls, or a carried container's
  cleanup waits for another record write. An in-flight write keeps ownership
  of the run directory until it finishes, so it cannot overwrite the next
  daemon's record. Signal a carried group's original leader immediately after
  checking its identity, without letting the daemon reap that child between
  the check and the signal.
- Include the reason a previous instance blocks a new start in supervisor
  list and provenance replies, including surviving container members' PIDs.

## 0.54.2

- Test-only: wait for macOS exec confirmation before checking module PIDs in
  the live-upgrade tests for lingering registrations.

## 0.54.1

- Expose the daemon's default data-home resolver so setup can check the same
  Fusiform store location that the daemon describes to the module.

## 0.54.0

- Add the restart-required `flow_scope_authority_owners` config list with narrow,
  per-record authority for installed head flow scopes and expiring ephemeral
  target scopes. `DaemonConfig` gains the corresponding public field.

## 0.53.3

- Stop putting Windows module launch nonces in the environment. Start the
  named-pipe delivery window just before resuming the admitted child so durable
  recording cannot spend the child's time to connect. Refuse a launch if pipe
  setup fails, and report the failing step in the module's status.

## 0.53.2

- Accept a command's recorded finish after PID reuse or when a pinned Windows
  handle confirms exit despite an unreadable process snapshot.
- Test-only: wait for the settings permit to release before retrying an upgrade
  after a stalled project write.

## 0.53.1

- Keep agent-command attribution and daemon CPU history stable across Linux
  wall-clock steps without changing reported timestamp formats.

## 0.53.0

- Add accepting restart and reload drains for opted-in modules, with `module.drain_ready` and a bounded post-ready route wait.

## 0.52.3

- Warn once when a module has not sent a terminal 30 seconds after a forwarded CANCEL. Report the number of such requests still holding credit in `server.describe` as `stalled_cancels`; request and watch credit release is unchanged.

## 0.52.2

- Test-only: pause the settings integrity poller during slow-retry recovery tests so it cannot delay retry admission.

## 0.52.1

- Log each scope ended by an accepted sync or apply, including its cause and route count.

## 0.52.0

- Present project settings refusals as sentences without redundant module and project prefixes.
- Minor release: `config_gate::project_layers` `record_layer` and `refuse_project_apply_kinds` no longer take the
  module and project ids, which they only put into messages.

## 0.51.0

- Minor release: the public enums `PrivilegedOperation`, `SuperviseError`, `ForwardingError`
  and `RouterError` gained variants and `BootstrapConfig` is no longer unwind-safe (in-place upgrade,
  first published here), which a patch must not change.
- Name the pending request when the launch-record contention test times out.
- Check published control decoder compatibility outside the workspace, using
  a golden response verified by the daemon's live supervisor list test.
- Require subc-protocol 0.37.10.

## 0.50.66

- Synchronize the upgrade test fixture with the receipt stall and final executable
  hash so it can test pathname replacement before and during verification.

## 0.50.65

- Answer `server.describe` without waiting for the boot executable hash, so
  client route opens are not blocked by upgrade identity discovery.

## 0.50.64

- Report the store's stamp state at plan creation on settings plan views,
  including pending views returned by `config.plan_get`. Require subc-control 0.42.10.

## 0.50.63

- Add the privileged in-place upgrade operation on Linux and macOS. Verify
  the replacement image, require operator approval, pause listeners and hand
  over the locks and eligible children. If exec fails, recover on the same
  listening sockets. Settings work and module lifecycle changes can block an
  upgrade rather than being interrupted by it.
- Authenticate the handover and validate inherited locks, child streams and
  containment before adopting children with exit watchers. Preserve partial
  output lines, prepare adopted modules concurrently and publish discovery only
  once both listeners are ready. Report the new image and module dispositions
  in `server.describe`, and distinguish a resume from a cold start in the log.
- Issue supervised primary modules resume tokens after persisting their hashes,
  and accept tokens only on the local Unix endpoint for a matching adoption and
  process identity. Planned restarts of other running children don't count
  toward their crash-restart limit. Preserve manual start and stop choices and
  block replacement until the old process group or cgroup is proven empty.
- Require subc-control 0.42.9, subc-os 0.1.54 and subc-protocol 0.37.9.

## 0.50.62

- On a stamped install, review quiet user and workspace settings changes in one
  daemon-filed phone card, without opening a local OS prompt. Decline or
  `config.revert` restores approved bytes only if the file still has the
  reviewed identity and contents. Project settings keep their pending badges.
- Report the open card digest, or why a change is too large for the phone card,
  in `config.status`. Require subc-control 0.42.8 and subc-os 0.1.53.

## 0.50.61

- Open routes without waiting for configuration approvals or other writes to release the configuration owner. Recovery refusals use the last published configuration state.
- Return the same recovery refusal whether a configuration request or the background integrity check first finds the approved store unusable.

## 0.50.60

- Attest which vault keys an opening module's approved settings name when binding a route to the vault.

## 0.50.59

- Tests only: run the Windows agent CPU stop fixtures without a console and
  wait for job membership to reflect process exits before sampling. No daemon
  behavior changes.

## 0.50.58

- Add a byte-checked `config.schema` example for a declared module with no settings fields.

## 0.50.57

- Report the connection and available process details that opened each route in `supervisor.routes`.

## 0.50.56

- On a planned daemon shutdown, wait up to 500 ms for the shutdown marker to
  reach the terminal journal before telling modules the daemon is stopping.
  Since 0.50.21 the marker was only queued, so a module told of the shutdown
  could look at the journal before the marker was written. A stalled journal
  writer still delays the notice by at most that wait.

## 0.50.55

- List every changed field, with its old and new values, in an edit plan on
  an unstamped install. The module is still not asked to review there; the
  daemon compares the settings before and after the edit itself, for user,
  workspace and project files, with the same redaction as reviewed fields.
- Name the rule a refused user settings edit breaks, such as "must be at most
  90" or "must be one of \"fast\", \"slow\"", instead of a generic refusal.
  The rule comes from the validator's refusal (subc-config 0.1.11). The
  refusal code is unchanged.

## 0.50.54

- On Unix without `XDG_RUNTIME_DIR`, publish the connection file in the daemon's
  run directory so system temporary-file cleanup cannot remove it.

## 0.50.53

- Tests only: the helper processes that the bootstrap recovery tests start
  write the files those tests wait for by renaming a finished file into
  place, so a test never reads one half-written. The Windows carried-job test
  counts only processes started after it began, so a system process naming a
  reused process id as its parent no longer fails it. No daemon behaviour changes.

## 0.50.52

- Explain in configuration status why a module's schema refuses a whole project
  or workspace settings file. Field-level refusals still name the field.

## 0.50.51

- Report refused user settings files in the daemon log and configuration
  status, and clear the error when the file is accepted. A refused edit leaves
  the module's last good settings in place.

## 0.50.50

- On Windows without a job object, keep the final CPU of exited command
  descendants without counting CPU already included in the process-tree sample twice.

## 0.50.49

- On macOS, finish stopping a module whose process group has already exited
  instead of reporting a permission error while its leader awaits reaping.

## 0.50.48

- Test only: verify that reapproving registration support starts one replacement
  without counting it against the crash-restart limit, even when a deferred
  launch skips a generation.

## 0.50.47

- Use a zero teardown drain budget in route-open recovery tests without changing
  the production budget or the refusal assertions.

## 0.50.46

- Export a read-only live-children roster reader for record versions 1 and 2.
  It distinguishes a missing file from read, decode, and unsupported-version
  errors without sweeping or quarantining anything.
- Require subc-os 0.1.51.

## 0.50.45

- Cut idle CPU on installs without a sealed approval store (unstamped installs),
  where the daemon re-reads requested project settings every two seconds. A
  project requested by several connections with the same declaration is now
  checked once per pass, and a project whose settings files, user file and
  daemon file are unchanged is not rebuilt and re-validated.

## 0.50.44

- Test only: the project-registry root-outcome test gives unblocked roots a 5 s pool
  deadline instead of 0.3 s, which a loaded Windows CI runner exceeded, and prints
  the outcome when an assertion fails.

## 0.50.43

- Report the source of empty objects in module and project `config.show` replies,
  including replies that stop at a requested layer.

## 0.50.42

- Allow config plan edits to target individual entries in declared maps and
  fields inside those entries. Require subc-config 0.1.7.

## 0.50.41

- Keep registrations under another module's reserved prefix out of settings
  views unless they have declared or approved local settings.

## 0.50.40

- Reserve the exact module ID `subc` for the daemon. Daemon configuration
  refuses any module with that ID so it cannot be mistaken for the daemon.

## 0.50.39

- Require subc-config 0.1.6 so settings bounds apply only to workspace and project writes.

## 0.50.38

- Settings views on an unstamped install (one whose settings are not yet
  approved through the config gate) read only settings files and no longer
  capture the module's program. This covers a module's `config.get`, with or
  without `project_id`, `config.show` and the two-second project poll. Capturing
  a program hashes the whole binary, and the poll did it for every requested
  project, which kept the daemon busy on about two cores.

## 0.50.37

- Keep daemon workers available to answer requests while the supervisor waits
  for a contended launch record on a multi-threaded runtime.

## 0.50.36

- Name the refused workspace or project settings file in watch and status
  diagnostics when the failure identifies a single file. Require subc-config
  0.1.5 and subc-control 0.42.6.

## 0.50.35

- Test only: advance the paused clock through the process group's TERM grace
  before checking how a registration timeout affects restart scheduling.

## 0.50.34

- Wait within the root I/O deadline when an unstamped module fetches project
  settings while the daemon is already reading that root.

## 0.50.33

- Advertise the enabled settings capabilities to modules in `HELLO_ACK` as well
  as to clients in `server.describe`.
- Include user and project settings file errors in `config.status` without the
  watch's settling grace. Mark incomplete project observations even when a
  repository stalls or the project registry is unavailable. Require subc-control 0.42.5.
- Test only: let the cold-discovery fixture finish reading the workspace
  before removing it on Windows.

## 0.50.32

- Split `control.rs` and `supervise.rs` into modules by area. No behaviour change.

## 0.50.31

- Log agent command roots that exit before admission at debug level rather than
  warning. If the daemon never verified ownership, their CPU remains in the
  module total even when the module later reports the command finished. Refs #153.
- Give the next module the production admission deadline in the stalled-placement
  test, so a loaded runner can't time out its ordinary start.

## 0.50.30

- Test when a manual restart reuses a health-check replacement and when it
  must start another process.
- Move the restart-ordering tests out of the supervisor source into their own
  test file.

## 0.50.29

- Document project settings and pin the daemon's project replies and refusals in
  wire samples. Compare legacy watch bytes with and without project layers.

## 0.50.28

- Advertise project settings. Show a project's effective settings and approval
  cutoffs, and include project rows in settings watches that opt in.

## 0.50.27

- Hold the agent policy trust root in approved daemon settings; review all pin
  moves and keep an independent history of rotated and retired keys.
- Checkpoint stamped pin history, retire a known prior pin when a stamp or
  store recovery replaces it, and refuse recreation of a deleted pin ledger.

## 0.50.26

- Read workspace and project settings directly on unstamped installs when project
  settings are enabled. Poll requested projects independently, so invalid project
  settings or a stuck repository do not block unrelated project notifications.

## 0.50.25

- Prepare workspace and project edits behind the project settings guard. Review
  settings for every project that reads an edited file. Write each file through the
  project directory handle held from the approval's final check, without overwriting
  unapproved changes or a competing first file.
- Require subc-os 0.1.48 (checked replace).

## 0.50.24

- Review a changed entry in a settings map whose keys are matched by `patternProperties`
  (for example `/servers/<id>/command`) with the apply kind its schema declares, instead
  of refusing it as `module_review_invalid`.

## 0.50.23

- Prepare stamped project delivery behind the project settings guard. Project
  notifications and acknowledgements are tracked separately from user settings,
  and a project update waits for the user generation it was reviewed against.

## 0.50.22

Fixes from a review of the router and forwarding code:

- Fence an attested opener's route.bind to the target registration admission
  checked: refuse a reservation on a different registration, and recheck the
  opener's `must_never_reach` against the current manifests when the target
  acknowledges, refusing with `capability_forbidden` and a channel-scoped
  GOODBYE for the module's binding.
- Spend `route.open`'s absolute relay deadline on its egress waits too. A bind
  never queued by the deadline is refused with `module_timeout` without charging
  the target's ack-timeout breaker.
- Retire a request's drain credit only once its terminal reply is on the
  client's queue, or its bounded send has failed, so a restart drain no longer
  sends the route GOODBYE ahead of a final reply.
- When a module stream chunk is too large for the client, end the request for
  the client with one `frame_too_large`, drop the module's later frames for it,
  send the module a CANCEL, and keep the credit until the module's terminal.
- Reserve an `activity.subscribe` correlation when the reader hands it off, so
  an immediate CANCEL ends it with one STREAM_END.
- Refuse a scoped route.bind acknowledged after its scope's deadline with
  `scope_not_live`, even before the expiry sweep publishes the end.
- On routes opened without `busy_refusals`, queue a request waiting for credit
  in a per-route FIFO of 64 frames instead of parking the connection reader. A
  CANCEL for a waiting request goes directly behind it; other frames bypass the
  queue when it is empty; the queue's task ends when the route closes.
- Build a busy refusal's occupancy from exact counters instead of walking every
  held credit under the flow lock.
- Accept local Unix socket paths up to the platform's real `sun_path` capacity
  minus its terminating NUL, so a long run directory no longer drops the local
  endpoint on Linux.

## 0.50.21

- Stop ordinary Unix process groups before reaping their leaders, so a stopped,
  restarted or crashed module no longer leaves helpers running beside its next
  process. Capture pipes that outlive the group are closed after a short grace,
  and the lost late output is recorded.
- Bound ordinary Linux cgroup teardown, and refuse a replacement while the previous
  subtree still contains processes or cannot be inspected.
- Recover ordinary Linux module cgroups at daemon startup, after checking that the
  recorded path is inside the current daemon-owned delegation.
- Keep a swapped-out process's exit in terminal history and its own spawn
  generation, without replacing the active module's last exit.
- Record abandoned swap candidates in terminal history, and report their observed
  or forced exit in the swap failure reply, without charging the active module's
  restart budget.
- Append terminal records on a dedicated writer. Blocked storage no longer delays
  supervision or shutdown; dropped writes count in `journal_write_failures`.
- Fit Linux cgroup labels within the filesystem's encoded component limit without
  shortening their per-spawn identity suffix.
- Count automatic crash-budget replacements when they spawn, so backoff or a
  configuration publication cannot age a restart out of the window before it starts.

## 0.50.20

- Refuse a rollback plan whose target was approved for a different build of a
  running module, and serve a pending generation only to a connection whose
  declaration matches it; other connections keep the active view marked
  `declaration_pending`.
- Verify the approved settings store once per settings observation instead of
  17 times, skip it on idle watch polls, and limit each connection to four open
  `config.watch` subscriptions (`too_many_watches`).
- Stop waking the configuration delivery workers for read-only settings
  requests.

## 0.50.19

- On installations that require settings approval, review workspace and project settings against the last approval for each project. Save both the user-only view and the view that includes workspace settings but omits project overrides. Defer shared changes when a project that reads the file is unavailable, and recheck the affected registry entries before approval.
- Serve only active, approved project settings (or the active user fallback) while a new project declaration is awaiting approval.

## 0.50.18

- Use subc-config 0.1.4: a settings object whose single `env` or `file` key holds a map or list
  validates as data; only the old `{"env": "<string>"}` and `{"file": "<string>"}` reference
  shapes are refused. An optional settings object with no default stays absent until a layer
  sets it.

## 0.50.17

- Adopt subc-config 0.1.3 for scalar type lists and report opaque JSON as whole fields in reviews.

## 0.50.16

- Persist approved project views and cutoffs, tuple delivery outcomes, confirmed registry membership, and the newest write-back intent per project or workspace file.
- Commit only the configuration tuples named by the reviewed plan. An absent tuple list means a user-only plan whose targets are derived from its digest-bound module inputs, preserving existing reply bytes.

## 0.50.15

- Refuse settings declarations before storing them if a number cannot be
  encoded as canonical JSON, including integers outside ±9,007,199,254,740,991.
  The refusal identifies the offending JSON pointer.
- Keep configuration status, module listings and settings watches readable when
  one module has an invalid declaration or user file. On an unstamped install,
  which applies settings files directly, an edit plan reads only the modules it
  edits; plans still refuse invalid inputs they select.
- Development-only program placement and approvals to widen provider
  declarations still read every module's live settings. If an unsupported
  number in a user file blocks either operation, the refusal names the module,
  file and JSON pointer.

## 0.50.14

- Log the first `route.open` refusal and summarize identical repeats across
  reconnects, without changing the responses sent to clients.

## 0.50.13

- Capture workspace and project layers through retained registry roots on the root I/O pool, with per-project refusals and shared physical file observations.
- `ProjectRegistry` now implements `snapshot_scoped` (explicit-ID `snapshot` remains available); `recheck` takes the reviewed `RegistryScope` to detect new readers and changed root or layer identities.
- Add shared validation for project-layer expansion, credential and apply-kind refusals.

## 0.50.12

- Adopt subc-config 0.1.2 for tagged-union defaults and optional credential references.

## 0.50.11

- Do not report registration channel changes as pending on installs without a
  protected settings store.

## 0.50.10

- Stop settings watches from waking themselves and coalesce bursts of changes.
- Read only the registry fields needed by settings watches and configuration
  delivery instead of cloning full module registrations.

## 0.50.9

- Validate registry roots on a dedicated bounded I/O pool and report outstanding
  past-deadline jobs in `config.status`.
- `RegistryRevision::from_enumerate` is now async and takes a `&RootIoPool`.

## 0.50.8

- Build with subc-control 0.42.3 and subc-protocol 0.37.5 while keeping settings
  watches and plan refusals user-only.
- Advertise `scope-federated/v2` in HELLO_ACK and `server.describe`: this daemon
  accepts and stamps the federated scope members subc-protocol 0.37.4 added.

## 0.50.7

- Drain module output independently of the daemon runtime and slow log sinks, report runtime stalls from a separate thread, and bound config reads for supervisor rescans. Concurrent rescans queue behind each other instead of failing, and none holds the supervisor operation lock while it reads the config file.

## 0.50.6

- macOS: capture only the kernel peer credentials when accepting a local
  connection. Verify and revalidate operator-app identity on demand in a
  dedicated, bounded lane, so delayed code-signing queries cannot stall the
  listener or routing runtime. Require subc-os 0.1.43.

## 0.50.5

- Accept the new federated stamp members (origin principal, peer box id, project, run id on run
  claims, owning agent on flow claims, the `app` peer class); require subc-protocol 0.37.4.
- Validate, freeze per epoch and stamp a typed repository root key beside the project id.

## 0.50.4

- Retry settings rows when write-back status changes during file capture, keeping watches on their last consistent observation without advancing file-error grace.

## 0.50.3

- Serve the last approved active configuration while a newer module declaration
  awaits approval. Track catch-up acknowledgements separately from activation
  and expose the pending declaration in status and settings.

## 0.50.2

- Require subc-config 0.1.1 to admit setup feature annotations at declaration and
  preserve them in `config.schema`; add real-handler setup schema samples.

## 0.50.1

- Keep settings watches alive through invalid user-file saves, settle matching file failures before reporting `file_error`, and expose the same diagnostic alongside approved show values; require subc-control 0.42.1.
- `scope_authority_owners` defaults to both `prefrontal-core` and `prefrontal`
  while the prefrontal module is renamed; the old name goes in a later release.

## 0.50.0

- Retry capture-consistency races when opening or refreshing settings watches;
  opening retries are bounded, and unrelated refusals keep their existing behavior.
- `GateError` now has private origin metadata; construct it with its constructors,
  not Rust struct literals. Wire refusal codes and messages are unchanged.
- Serve module settings, admitted schemas and approved layer documents without
  prompting. Unstamped reads explicitly identify current file settings as
  unreviewed generation zero. Project reads require that project's approved
  workspace and project layers.
- Stream settings resyncs and changes with cancellation and reconnect support;
  publish byte-pinned handler samples and advertise `config.settings/v1`.
- Plan user-layer edits from approved documents, report field refusals, and read
  or discard pending plans by digest. Workspace and project edits return
  `layer_not_served`; daemon settings are not editable through this surface.
- Serve a plan's field refusals at `view.refusals` (clients read only there),
  pinned by samples, and publish apply, stale-base and unsupported-layer
  examples alongside the settings samples.
- Reconcile approved user edits to their files with comment-preserving edits
  and atomic replacement, without overwriting concurrent file changes.
- User-layer write-back keeps the file's mode, but not explicit ACLs or extended
  attributes. Repository-layer write-back requires stronger path protections.
- On unstamped installs, edit plans compare and replace the active user files
  without approval or an approved-store publication.
- Require subc-control 0.42.0, released alongside.
- Require subc-os 0.1.42 so Windows write-back can atomically replace a user file
  while configuration captures and polling readers still hold file handles.
- Compare content digests on every unstamped user-file poll so same-size edits
  sharing a timestamp are not missed. Hash at most 1 MiB; larger or unstable
  files are always treated as changed, never as unchanged.
- Pin examples of supervisor health and list response serialization for status
  clients (`vectors/supervisor-health-v1`).
- Test-only: expose the existing child-admission timeout through the test-support
  feature so integration RPC deadlines can follow the daemon's spawn budget.

## 0.49.5

- macOS: use subc-os's data protection keychain for the configuration sealing
  key and classify a missing access-group entitlement as unavailable key access.
  The old login-keychain item is left in place and never read again.

## 0.49.4

- Let unstamped macOS installs run modules when the configuration sealing key
  cannot be read, with a warning and degraded configuration status. Stamped
  installs still hold modules, and stamping still requires a readable key.
- Refuse all configuration-record publications while key access is degraded,
  preserving sealed bytes for verification when the key becomes readable again.
- Only the unverified record's unstamped bit (or an absent store) selects this
  fallback; its approvals, history, programs and settings are never used while
  the key is unreadable, and the record file stays as it was. A same-user program
  that deletes the key and rewrites the record can make a stamped install look
  unstamped; like changes made while the daemon is stopped, that is an accepted
  limitation. Keeping the key in the data protection keychain removes the
  deletion half.

## 0.49.3

- Keep a module's carried process group when the replacement's launch is
  deferred because the configuration gate was briefly busy. The deferral
  only postponed the launch, but the supervisor ended the group (killing its
  helpers) and started the module in a fresh group. The retry now joins the
  carried group. The warning for a failed carried-group spawn now includes
  the spawn error.
- Cache serialized catalog replies until registry or effective-readiness facts
  change, keeping filtered declaration replies separate from the full catalog.
- Report bounded, one-minute channel-zero operation counts by caller principal
  in `server.describe` counters, including overflow accounting.
- Check desktop review delivery only for review-producing requests, avoiding
  another JSON scan of every catalog response.
- For modules retaining their container across restarts, observe Unix child
  exits every 50 ms rather than every millisecond, without reaping the leader.
- Log successful route opens at DEBUG rather than INFO; refusal and outage
  recovery diagnostics keep their existing levels.
- Share immutable route-admission metadata between opens instead of cloning
  every provider manifest. Keep unpublished providers and both processes of a
  provider replacement distinct.
- The configuration owner republishes its status, admission and approved-daemon
  views only when something they derive from changed. Read-only recovery checks
  before each control request still check the store every time, but no longer
  rebuild the projection when the store is unchanged.
- A closed connection wakes configuration delivery only when it held
  configuration state (a declaration, a delivery, an approval or its request,
  a desktop view, or a wait for the approved store to become readable again)
  or ran a `config.review` worker. Other client disconnects no longer wake
  every `config.review` worker.
- While the config gate is off (no approved configuration stamped), the
  two-second user-file poll takes no owner lock guard and publishes nothing when the file and the served
  view are unchanged. A changed file, or any notification, still runs the full
  delivery pass.

## 0.49.2

- Test-only: wait for the stub's recorded exit before testing operator-restart
  outage logging, so the restart cannot race the supervisor's exit observation.

## 0.49.1

- Enable the macOS operator-app policy for the signed Alfonso desktop app,
  with cross-platform app id `alfonso-desktop`. Release builds still stamp
  nothing: the reserved release floor admits no version and skips native
  signature verification. Windows, Linux and phone switches remain off.
- With `dev-desktop-approval` only, compile a development floor from
  `SUBC_DEV_OPERATOR_APP_FLOOR` (SemVer; unset or invalid admits nothing).
  `ck config status` reports the effective compiled-in floor beside the
  development feature in `development_switches` when the override is set.
  The override is absent from builds without that feature.

## 0.49.0

- Advertise `peer-build/v1` in HELLO_ACK and relay `peer_build: "production"`
  only to targets whose captured manifest declares it, and only for the honoured
  production phone build claim from `reserved:callosum`. Other claims and
  openers produce no fact. Binds to targets without the capability retain their
  legacy bytes, and the raw `build_class` key is never relayed.
- Require subc-protocol 0.37.2 for the optional peer-build wire field.
- Advertise `scope.watch` on registered module connections: atomically snapshot up to 256 selected epochs, push each first ending or superseding once, and retain events behind backpressure. Reuse describe authorization; cap connections at 16 watches and cancel on channel zero. Re-parented live worker scopes keep their routes and produce no lifetime event.

## 0.48.3

- Test only: the script-runner environment test retries its runner start while Linux reports
  "Text file busy", which happens when another test in the process forks while the freshly
  copied runner is still open for writing.

## 0.48.2

- Add an Entorhinal-backed project registry reader using the nonce-verified
  `projects.enumerate` control op. Validate registry roots with published
  filesystem identities and compare only affected entries at review recheck.
- Project layers remain unsupported until project-tuple planning and delivery
  are implemented; existing user-tuple delivery needs no registry connection.

## 0.48.1

- Test-only: the script environment test compares the runner's reported path to the
  installed one as files, so Windows' short and long path spellings both match.

## 0.48.0

- Accept Python script modules with the installed `ck-script-runner-python`,
  approving the runner executable and script content as for Bun. Send the checked
  script bytes over a private pipe, never by asking the runner to reopen a path.
  Refuse configured `PYTHON*` settings and strip inherited ones for both
  script runtimes.
- Upgrading: `ModuleSpec::script` and `ConfiguredModule::script` now hold
  `Option<ScriptEntry>` rather than `Option<PathBuf>`. Construct script entries
  with `ScriptEntry::new(runtime, path)`, using `ScriptRuntime::Bun` or
  `ScriptRuntime::Python`;
  compiled programs continue to use `None`. Both new types are non-exhaustive.
- Report the configured runtime in script status; runner versions remain unknown.
- Test-only fix: identify network rig connections by both TCP endpoints so a
  reused client source port cannot cause one connection to be mistaken for another.
- Count module-entry edits outside launch, health and enabled state as pending
  instead of unchanged, and retain their values for status diagnostics.
  Preserve existing supervision, config-gate and startup application boundaries.
- Raise the control dependency to 0.40.2 for the additive pending diagnostics.

## 0.47.2

- Describe configuration field changes from the last approved generation, even
  before it activates, while binding activation transitions from the running
  generation. Reviewers receive the same last-approved base as the approval card.
- Expose otherwise uncovered layer-file changes with raw-byte SHA-256 and length
  (or absence) in policy rows, including comment-only edits and same-byte file
  replacements.

## 0.47.1

- Test-only fix: stop equating spawn numbers with successful starts in a
  config-gate delivery test; deferred launch attempts also reserve a number.

## 0.47.0

- Upgrading: `ModuleSpec` and `ConfiguredModule` struct literals must add
  `script: None` for compiled programs (or `Some(path)` for bundled scripts).

- Add opt-in Bun script modules: approve the installed runner and bundled content,
  read without following symlinks, and deliver the checked bytes over a private pipe.
- Reject runtime preload settings in script configuration and remove inherited
  Bun/Node runtime options before starting the runner.
- Report script content identity and changed-on-disk review status. Identify
  script modules as user-provided code (`other` origin), never as first-party
  CortexKit modules.

## 0.46.2

- Report `approval_surface_unavailable` when the phone approval service replies
  with that error, rather than reporting a declined approval. No generation is
  created and the reviewed plan remains pending; other phone errors still
  report `approval_declined`.

## 0.46.1

- Require subc-os 0.1.37, so a daemon signed with an Apple Development
  certificate can open its config store's keychain item instead of starting
  in recovery with every module held.

## 0.46.0

- Activate the first-party mark only after a qualifying spawn acknowledges its
  approved configuration and reports ready. Revoking a spawn's mark closes its
  existing routes and refuses pending route opens captured before the change.
  Catalog watchers are notified; route-close reasons are sent only to recipients
  declaring that they understand them. Provider declarations are fixed at
  registration and approvals bind their canonical digest; catalog discovery is
  not authorization evidence.
- Derive development origin from the reviewed program and optional offline
  placement manifest. A development manifest may declare third-party hosting;
  release origin still requires signed evidence rather than a declaration.
- A route.open on a connection whose launch has ended is refused
  `registration_channel_closed` (was `bad_consumer_identity`). Connections
  authenticated with `claim.present` must omit `consumer_identity`, including
  their own module id.
- Adapt the first-party mark's supervisor readiness test to the native fixture's
  mode argument, keeping its child alive until the readiness assertions finish.
- A dying swap candidate no longer erases the published mark, approved
  declarations or authority epoch of the live incumbent beside it. A dead
  spawn's epoch is kept while a pending bind names it, so such a bind is
  still refused `stale_authority_epoch`.
- A HELLO refused after its checks (a duplicate module id, a registry error,
  a role conflict) no longer binds its connection to the live spawn or freezes
  the spawn's requested declarations, so closing it leaves the spawn's routes
  and epoch alone.
- A route.open that presents a launch nonce resolves the nonce and its launch's
  authority record together. A nonce whose launch had a record that is gone is
  refused `bad_consumer_identity`; before, the route opened in the module's name
  with no spawn record, no `caller` attestation and no refusal of a bind made
  stale by an authority change. A nonce no launch was ever recorded for still
  opens as before.
- A placement or approval that changes a module's program record or development
  origin evidence permanently withdraws the first-party mark from every spawn
  admitted under the old one: a marked spawn loses it and its routes close, and
  a spawn not yet marked can never earn it.
- A warm-up health probe answering not ready no longer settles, and so refuses,
  the acknowledgement a spawn is asked for only for its mark.
- A failed delivery rules a spawn out of the mark even before it is marked.
- Readiness counts toward a spawn's mark only when the registration that
  answered the probe is the spawn's own.
- **Dev dependency:** cortexkit-test-support 0.1.15, which finds helper
  programs when Cargo keeps its build folder apart from the target folder.
- **Rust migration:** adopt control 0.40 types together with client 0.40.
  Public supervisor and configuration APIs expose the updated control family.

## 0.45.4

- While unstamped, notify opted-in modules of declared user-file edits within
  about two seconds, without pushing for unchanged bytes or changing stamped delivery.

## 0.45.3

- Windows agent commands whose pid had last belonged to the exited parent of a
  still-running process are admitted again. Such a command was kept pending on
  every retry, because an unopenable system process (csrss.exe, wininit.exe) still
  named that pid as its parent and made the command's process tree unknown. Requires
  subc-os 0.1.36, which drops such stale parent links from Windows process
  tables.

## 0.45.2

- The Windows write-exclusion test waits for the second child's own registration
  instead of reusing the stopped child's retired one.
- An unstamped macOS module whose program re-execs another program is no longer
  refused and restarted. Orphan cleanup records the image actually observed.
- Use native sleeping fixtures and bounded launch, reply, and synchronization
  waits to make supervision and registration-claim tests deterministic.
- Make configuration-gate test fixtures and readiness waits valid on macOS.
- Recreate stale PID-reused scratch directories once in configuration-gate tests.
- Declare registration-channel support in Windows configuration-admission test
  fixtures so they exercise file-handle retention and nonce withholding after
  stamping the configuration gate. Production admission rules are unchanged.

## 0.45.0

- Add an opt-in configuration gate backed by a separately approved store. The
  gate ships with the stamp off, and unstamped installs behave as before.
  Stamped installs treat live-file edits as proposals, not authority; missing
  or unverified stores enter recovery without replacing running active views.
- Review immutable plans before approval. Stamping and consent-module changes
  require trusted desktop review and interactive OS presence; eligible changes
  can use bounded OS confirmation or phone consent. Production requires a
  verified desktop; development-only approval and placement features are not
  production approval bypasses. Embedded daemons open no store without an
  explicit root.
- Deliver approved generations to opted-in modules only while they are serving.
  Bind delivery and ACK/NACK to the active connection and durable publication,
  retain the last active view on refusal, and report pending, refused and
  restart-required outcomes separately. Stamped boot loads the last active
  approved daemon generation rather than edited live files.
- Roll back retained configuration bytes while freshly capturing programs at
  their restored paths. Program changes are reviewed again, even when module
  configuration bytes are unchanged. Approval never restarts the daemon itself.
- Bind supervised registration to a private inherited child channel, with
  explicit bounded claims for helper and provider identities. Upgrade module
  SDKs and declare registration-channel support before stamping. Stamped script
  entry points are refused; unstamped script launches retain legacy behavior.
  Retired children cannot retain registration or agent-command authority.
- Preserve narrowed process-table accounting and shared declaration walks.
  Retaining newly reported command-process roots while validation is pending
  and committing their accounting both recheck the current child-bound
  registration or legacy launch nonce.
- **Rust migration:** exhaustive `ConfiguredModule` literals must add
  `registration_channel` (`false` preserves legacy configuration). Set it to
  `true` only for modules supporting the private channel. `BootstrapError`
  adds `ConfigStore` and is now non-exhaustive; add a wildcard match arm.
  Adopt protocol 0.37, control/client 0.39 and transport 0.18 types together.

## 0.44.15

- Agent-command declarations and the resource sampler walk only the processes
  accounting can ask about: supervised module processes and container members,
  declared roots, and every pid held in module state (command roots, members,
  pending, omitted and lost roots, CPU-ledger and credit identities). A table
  that turns out not to cover state committed during the walk is not used:
  validation retries with a fresh walk, and the sampler pass stays incomplete.
  On macOS a declaration's walk drops from hundreds of milliseconds to about
  10 ms.
- Declarations arriving while a validation walk runs share the next walk
  instead of each starting one. A declaration still uses only a walk that
  began after it arrived.
- A declaration retry after busy accounting state reuses the walk it already
  took. After a commit conflict it walks again.
- Stop retrying a declaration once its validation has timed out or been
  cancelled, so abandoned validations no longer hold the reader slots with
  further walks.
- Log each validated declaration's arrival-to-validation latency at debug
  level.

## 0.44.14

- Satisfy Rust 1.100 clippy (`needless_bool` in the running-image match,
  `needless_range_loop` in an overload-hold test). No behaviour change.

## 0.44.13

- Add supervisor `state` and `expected_back` recovery metadata to route-open
  availability refusals for supervised targets, preserving existing codes,
  messages and readiness details. Unknown recovery verdicts remain absent;
  required-capability refusals do not predict another module's recovery.
  Declared-not-ready, not-yet-registered (`module_warming`) and planned-replacement
  refusals expect the module to serve again without spending crash-restart
  budget, even when that budget is zero.

## 0.44.12

- Hold silence-based health restarts while the host is overloaded, using distinct late modules and a daemon scheduler-lag tick over a 60-second window. Held probes report degraded health with `host overloaded`; lane loss, process exits, and restart budgets keep their existing behavior. Resume counting new failures when the hold clears, and log hold transitions.

## 0.44.11

- Test-only: the resource fixture's CPU-burning child no longer waits forever for the test's next marker. It gives up after a minute, or as soon as the test's scratch directory is gone, so a failed or cancelled test run no longer leaves it running. No daemon runtime changes.

## 0.44.10

- Test-only: let resource fixtures exit cooperatively after supervisor draining begins on Windows. Hold the shared resource-reader isolation guard only during reader work, not fixture setup and shutdown. No daemon runtime changes.

## 0.44.9

- Advertise and serve `catalog.update_role_declarations` on registered module connections. Replace or clear the whole map atomically; refuse invalid maps with `invalid_role_declarations` and preserve the previous catalog entry. Require protocol 0.36.3 and control 0.38.3.

## 0.44.8

- Retain agent-command starts pending validation when its deadline or revision retries are exhausted, without extending the validation window. Acknowledge start-only batches; retain starts but return retryable `busy` for unapplied finished/known entries in mixed batches. Keep retries idempotent, isolate declaration tests from native walk cost, and configure the rescan test's required macOS launch helper.
- Bypass pre-declaration cached walks when validating pending starts and retry every five seconds while pending starts remain, on every platform, without extra idle walks or extending their 60-second expiry. Isolate cache and pipeline-budget fixtures from native process-walk latency and unrelated reader-pool contention.

## 0.44.7

- Retain agent-command starts whose ownership snapshots are incomplete, reserving root capacity for up to 60 seconds and revalidating on fresh observations. Begin prospective CPU attribution only after acceptance; drop exited or expired pending roots without moving earlier CPU. Keep declaration replies unchanged and wait for acceptance in the Windows finish-accounting fixture.

## 0.44.6

- Wait for complete process-tree observations in Windows resource-accounting tests before checking CPU retention and stopped attribution. Production accounting and its unreadable-tree rules are unchanged.

## 0.44.5

- Add owner-restricted route.authorize over shared pure route admission, with exact claim matching and restart-stable content versions. Ordinary opens keep their existing refusal precedence; authorization does not promise transient availability.
- Refuse federated_stamp_required at admission and captured-connection relay instead of stripping required stamps. Never expose the daemon instruction to providers or non-owner describe readers.
- Validate operation_deferral at HELLO, warn and drop the whole invalid map, and relay valid metadata through catalog.list. Require protocol 0.36.2 and control 0.38.2.

## 0.44.4

- Use clock-independent Windows process snapshots so a backward wall-clock adjustment cannot hide live agent-command roots or silently reduce their resource trees. Add native Windows coverage for declaring a live contained command after clock rollback.

## 0.44.3

- Adopt protocol 0.36.1 remote display names. Drop invalid names at decode; accept same-epoch name-only updates and serve the new name without invalidating in-flight binds, draining routes or losing service history. Pairing-roster and claim identity facts remain fixed for the epoch.

## 0.44.2

- Serve `supervisor.list` resources from committed measurements without walking processes inside the list's diagnostics budget. Lists older than two seconds request a single background refresh; minute samples serialize with refreshes and use their own completed walk. No refresh timer runs without list callers.
- Retain successful trees and their measurement timestamps when a newer walk is unreadable or rejects a launch transition. Report `unreadable` and `launch_changed` reasons, keep hourly history independent of current-tree failures, and never reuse a tree across module launches.
- Leave the committed view unchanged when a background pass cannot complete; log admission, deadline and state-contention causes at debug level instead of assigning an inaccurate wire reason.
- Adopt the confirmed-exit process reader so exited children no longer void their parent's tree. Recover their CPU from the operating system's parent accounting without counting it twice.

## 0.44.1

- Credit acknowledged scoped binds to both the target registration and its reserved-prefix owner when HELLO verified that owner's spawn nonce. Keep this identity fact on the connection, so later prefix-policy changes cannot grant service credit retroactively. Refused and unacknowledged binds still credit nobody; `scope.served_by` keeps its existing reply shape.

## 0.44.0

- Construct all supervisor resource and pending-reload wire structs through their extensible control API, rather than public struct literals. Tree resource and reload-verdict JSON stays unchanged.
- Report the module root's funded share separately as optional `tree.own`, and keep only child processes in `tree.groups`, even when root and children share a program name. Preserve initial CPU funding and row bounds; cap root plus emitted child groups by the attributed row's CPU and memory. Adopt control 0.38's breaking Rust construction API.

## 0.43.1

- Correct the native Windows finished-command test's reference to respect the independently rounded job CPU increase. Fixed 100 ns counters now cover the one-millisecond difference between a combined job total and individually rounded process endpoints. Production accounting is unchanged and continues to conserve measured job CPU without a tolerance.

## 0.43.0

- Add restart-required `federated_scope_owner` (default `callosum`), exclusive scope-kind ownership and epoch-fixed paired-peer facts. Parent and child-owner links cannot cross that owner boundary.
- Advertise `scope-federated/v1`; gate federated bind stamps and describe replies by the target/reader manifest, preserving legacy unstamped binds and epoch tracking. Federated flow/run claims refuse unsupported targets at admission and relay.
- **Behavior changes:** enabling `delegates` within an epoch now drains that scope's existing routes, just as disabling it does. Describing a federated scope without `scope-federated/v1` is refused, even before owner re-sync.
- Freeze `scope-federated/v1` membership at HELLO; `catalog.update` refuses additions and removals as `catalog_update_frozen_capability` under the registry lock. Re-register on a new connection to change it.
- Refuse local `workdir`/`project_id` and untargeted carrier entries on federated records.
- Adopt non-exhaustive protocol 0.36 scope kinds. **Rust migration:** add a wildcard arm to `ScopeKind` matches; existing non-declaring wire readers remain unchanged.

## 0.42.0

- Preserve hourly uncertainty when the last inherited command finishes or is swept after a restart. On Windows, keep the first validation pass's per-process finish counters across declaration retries; later attempts cannot attribute additional CPU, while independent live sampler credit stays monotone. Stopped commands report no live program groups.
- Derive hourly CPU bounds from uncertainty retained on the same samples as the hour figure, including across clock corrections and source changes. Omit agents rows for modules with no declarations or command history, while keeping inherited active commands and current-hour CPU visible.
- On Windows, freeze live command attribution at the finish/replacement snapshot and leave later work module-side. Limit saved identities for roots omitted by a replacement, and do not remove them using process walks begun before declaration acceptance. Match resumed roots to their validated native identity, and reject oversized batches before loss tracking. Share declaration refusal retry classes with the SDK.

- When missing command identities exceed the bounded tracking set, keep agents' hourly CPU marked as a lower bound for a full hour after that overflow and until a complete validated resync. A partial resync keeps missing live commands marked as gaps in CPU attribution. Return retryable `agent_roots_full` at the live-root cap, show rows with a zero CPU lower bound, and deliver duplicate/closed-queue refusals without blocking the shared connection reader.
- Age attribution metadata with the suspend-inclusive monotonic clock and report separate, expiring hourly CPU bounds while retaining cumulative loss markers. Validate native Windows totals against raw per-identity reader inputs rather than derived accounting counters.

- Order finished-CPU transfers by monotonic observation sequence and check both rows before reclassification, so clock corrections and tied timestamps cannot panic accounting or lose CPU. Protect first-seen module-owned work and cap finish eligibility at its first validation or confirmed-exit observation; consume eligible reaped work oldest first.
- Preserve missing-command coverage after refused or timed-out declarations, with bounded per-identity diagnostics and replay recovery. Keep list refusals off the connection reader when its reply queue is full, cap registered-module refusal labels, and retain lower bounds after lost Windows final counters. Verify list and status decoding against the published control crate.
- Bound Unix finished-command claims by daemon-observed reaped CPU and the module CPU measured since the command was accepted; reclassify the original sampled minutes without changing the total measured CPU. Missing final command CPU keeps the reported totals lower bounds. Declaration and list admission now refuse excess work immediately instead of parking readers, and stalled reply sends expire.
- Keep refusal delivery off the shared module reader even when its writer is full; bound the fallback queue and expose dropped refusals per module in `server.describe` counters. Replayed command identities remain idempotent.
- Account for declared command CPU prospectively from its first successful measurement, retaining monotone lifetime rows and Unix CPU lower bounds that retain observed exited work without counting it again when a parent reaps it. Serialize declarations with four in-flight replies per connection; timeout cancellation and accounting commit share one atomic decision.
- Restrict command resynchronization to previously accepted identities in the current launch or its carried container. Distinguish pending observations from stopped processes and real image-hash failures; keep required resource numbers strict while allowing optional diagnostics to be omitted.

- Identify unavailable tree measurements with the additive `tree_unavailable: "not_yet_measured"` reason instead of making a startup read look like an older daemon without tree support. Measured tree counters remain absent until a safe reading is available.
- Bound optional `supervisor.list` diagnostics to one 100 ms budget and prioritize per-process resource readings and completed image observations over process-table walks. `ck module list` can briefly show an unknown image status immediately after a start while the bounded background hash finishes. Explicit provenance requests still wait for their complete image observation.
- Bound agent-command validation away from connection readers, reject oversized batches and overlapping command roots, and recheck the declaring launch before committing. Unknown or contended resource reads no longer erase attribution facts or claim an empty agents row.
- Expire launch-scoped command state and ten-minute tombstones without requiring a successful process-table read. Keep bounded hourly histories and settled totals through restarts, and key carried-container accounting to the actual cgroup or job rather than its path or process launch.
- Preserve CPU high-water marks through partial reads and expire stopped histories by wall time. Limit CPU transferred from a module to its agents to work already measured inside that module, preserving cumulative and hourly totals; finish reports cannot inflate daemon-confirmed CPU. Windows in-job commands retain exited-descendant CPU and settle the pinned root's final counter without double counting it.
- Report the configured daemon version consistently with the handshake and server description.
- Preserve readable cgroup/job totals even when no live process remains, and use container membership for process counts.
- Account for complete module trees and separately declared agent commands, cache process-table reads, report daemon resources, and retain 60 minutes of sampled CPU. Finished commands are debited once from their originating module. Windows command trees keep the CPU of members that have already exited, as last sampled. Adopt the breaking `ModuleControlRequestFromModule::AgentCommands` request variant and the optional supervisor resource fields.

## 0.41.2

- Refuse HELLO manifests with invalid `display_name` as malformed manifests and mirror accepted names in `catalog.list`. Require protocol 0.34.5 and control 0.35.1.

## 0.41.1

- Report recorded configuration enabled-state changes in rescan previews even
  when the module is already in the requested runtime state.

## 0.41.0

- Keep carried Unix children behind a serialized, bounded pre-exec admission
  barrier until placement and complete recovery identity are durable. Preserve
  failure-atomic container cleanup, including shutdown races, and quarantine a
  failed late record write rather than admitting an unrecorded second copy.
- Persist carried containers with their boot UUID and inherited session in a
  version-2 recovery record. Skip all signalling after a boot mismatch, verify
  the session again at delivery, and block legacy containers missing evidence.
- Quarantine unusable child-recovery records and persistently block opted-in
  carried modules until offline clearance, including across daemon restarts.
  An existing carried container remains subject to that block even after its
  configuration flag is turned off; never-carried modules remain unaffected.
- Preserve non-carried children's per-spawn cgroup cleanup before wait returns,
  including ordinary restarts and shutdown stragglers.
- Confirm process-group emptiness with two sequential complete enumerations;
  retain unknown groups and unverified possible members instead of treating them as gone.
- Require the first module process's recorded start time to match before
  signalling or joining its carried group. Reap operator app launches only
  through their owned child handles.
- Preserve failed-admission and destructor cleanup ownership until container
  emptiness is established; allow exactly one fresh retry after a failed group join.
- Breaking: `ModuleSpec` and `ConfiguredModule` add `carry_containment: bool`.
  Struct-literal callers must supply it (`false` preserves the default).
- Opted-in modules retain their process container for a named, pending
  replacement. Terminal transitions, including stop during restart backoff,
  destroy the container even without a live module leader. The flag is set in
  daemon config, not HELLO, is incompatible with safe overlap, and applies to
  the next fresh container after a reload.
- Recover unpinned process groups by checking and signalling individual members,
  never a recycled group ID. Retain unverifiable containers and show the block in
  module status and supervisor health until verified rechecks confirm them empty.
  Count an unexpectedly reaped first leader as a supervisor defect.
- Persist carried cgroup paths and recover them only beneath the daemon's
  current trusted delegation. Unverifiable roots or surviving members block
  fresh starts until kernel-confirmed subtree emptiness; an empty directory
  awaiting removal is retried without blocking. Hard-kill cleanup also works
  without an async runtime through a frozen-member fallback.
- If joining a carried process group fails, confirm the old container is gone
  and try one fresh container within the same restart attempt. Unconfirmed
  cleanup blocks the retry; cgroups and Windows jobs do not use this retry.

## 0.40.0

- Keep ready forwarding waits free of diagnostic timers, label allocations and counter clones; observe decoded control operations without reparsing their bodies.

- Breaking: adopt subc-control 0.35.0 route-open types. Clients may opt in to immediate, never-forwarded `route_busy` refusals instead of waiting for a request credit. An opted-in `module_managed` route reserves eight of its unchanged 32 credits for ordinary requests by limiting watches to 24. Route-open replies advertise both windows atomically with publication; module-facing binds and routes without the opt-in are unchanged.
- Count busy refusals per module and client principal, and observe reader waits exceeding five seconds without changing their behavior. Refusal warnings are rate-limited per route; wait warnings are rate-limited per module and principal.

## 0.39.4

- Test-only: the Linux `app.open` tests write their launch scripts through a
  short-lived `sh` child, so a child forked by a parallel test can't inherit a
  writable descriptor and make the launch fail with "Text file busy". No
  change to the daemon itself.

## 0.39.3

- On Windows, when the connection file falls back to the system temporary
  directory (`XDG_RUNTIME_DIR` absent or empty), also publish the same
  connection information at `<profile>\AppData\Local\cortexkit\run\subc-connection.json`,
  where `<profile>` is the profile folder Windows records for the account
  (`subc_os::profile_dir()`), never a folder derived from the environment. Both
  files use the atomic writer with protected access-control lists. At startup,
  under that file's start lock, the daemon keeps an existing file that passes
  two authenticated loopback checks 1.5 s apart, and removes a stale one. At
  publication it repeats that check for a file naming another `daemon_id`, and
  republishes one naming its own without a check. The primary file stays the
  only required write: once it's written, a failure to prepare or write the
  profile copy only logs a warning.

## 0.39.2

- Route Linux operator confirmations through polkit, including withdrawal. A missing per-user policy refuses with `operator_prompt_setup_required`; all existing cancellation, timeout and late-result guards remain in force.
- Require subc-presence 0.2 and refuse future unknown provider outcomes. Report effective-root Linux prompt attempts as provider failures with the `root_user` reason rather than accepting polkit's unconditional root authorization.

## 0.39.1

- Mirror each module's declared build provenance from its HELLO manifest into `catalog.list`, so consumers can detect build changes without a module version bump. Modules without provenance keep their existing catalog entry bytes. Requires subc-control 0.34.1.

## 0.39.0

- Accept project-free protocol 0.34 route opens and retain transitional decoding of legacy opener project fields. Internal root attribution prefers the canonical opener root, else the admitted scope workdir, else no internal project root.
- Targets declaring `bind-no-project/v1` receive no project fields in their bind identity. Targets without `bind-no-project/v1` receive compatibility JSON fields: `project_root` is the canonical opener root, else the admitted stamp workdir, else `/`, even if `scope-workdir/v1` stamp members are stripped. The `/` compatibility fallback does not supply an internal project root. An opener-supplied root preserves its `project_id`, including absence, without adding a stamp ID. For rootless openers the ID is the opener ID, else the stamp ID, else absent.
- For targets without `bind-no-project/v1`, opener-root binds with otherwise identical bind metadata preserve the pre-0.34 bytes after root canonicalization.

## 0.38.10

- Report memory including child processes in `supervisor.list`, with a source, process count, or unavailability reason. Linux uses cgroup charges or a process sum, Windows sums job working sets, and macOS reports unavailable. Each process and subtree target gets its own 200 ms budget, off the connection reader and supervisor, with at most two blocking workers globally. The budget bounds how long the reply waits for a target, not how long a stuck read runs, and a stuck read keeps its worker slot until it returns. Completed targets are kept when another times out, and earlier status/image work cannot consume a later PID read's budget. No limits or restart rules use the figures.
- A slow process table now reports the existing process resources as unreadable rather than waiting indefinitely. Successful process reading bytes stay unchanged, timeouts are not cached, and debug timeout logs are limited to once a minute per module.

## 0.38.9

- Accept `daemon.shutdown_intent` without an operator prompt, keeping a restart
  announcement for 120 seconds on a suspend-inclusive elapsed clock. On macOS and
  Linux, graceful shutdown now sends every module connection `module.draining`
  with reason `disable`, unless an unexpired restart was announced, in which case
  the reason is `restart`; previously every daemon shutdown said `restart`.
  Delivery is attempted within the shutdown's notice budget, not guaranteed.
  Clients' `route.closing` and `route.closed` still carry `restart`, and the
  drain, GOODBYE and EOF sequence is unchanged. Windows sends no shutdown notice,
  as before. Requires subc-control 0.33.6.

## 0.38.8

- Answer unprivileged `connection.describe` calls with the caller's local-listener status and the same current operator-app recognition used by `route.bind`. Recognition is a snapshot and may change on revalidation; no build is admitted by the production app floor today. Requires subc-control 0.33.5.
- Add byte-checked `app-open-v1` samples generated through the real `app.open` handler's platform and policy test seams, covering both success statuses and all five refusals with a fixed fixture pid.

## 0.38.7

- WARN when a data-plane frame cannot be forwarded because of an unknown channel, stale epoch, missing binding or vanished endpoint. Limit these diagnostics to one per connection, channel and reason per 60 seconds, reporting the suppressed count on the next warning. Include the route epoch and direction, never the body; existing egress-budget and GOODBYE delivery warnings remain in place.

## 0.38.6

- On Linux, give processes left in a module's cgroup after its parent exits
  SIGTERM and up to two seconds to exit before `cgroup.kill`; the wait ends as
  soon as the cgroup is empty. Freeze the subtree before collecting and
  signalling PIDs, then thaw it; if freezing fails or is unavailable, skip
  SIGTERM and attempt `cgroup.kill` at once. Empty cgroups are removed
  without waiting. Forced teardown, spawn rejection, and shutdown races still
  kill immediately; macOS and Windows behavior is unchanged.

## 0.38.5

- Add operator shortcuts that can answer a confirmation without a prompt, each
  behind a compiled switch. They apply only to operations a module declares in
  `confirm_operations`, and to privileged requests while privileged operations
  are enforced rather than logged. They come only from a verified operator app
  connection or a production phone build relayed by the federation module.
  Every switch is off in this release, and no configuration enables one.
- Before any shortcut grants, the daemon writes an attempt record to its
  activity ledger. Cancellation, route or module removal, connection close and
  the original deadline can end a pending attempt without waiting for that
  write. If the write fails, or the operator app connection no longer verifies,
  the daemon tries to queue the same request for the ordinary prompt without
  extending its deadline; the queue's usual refusals and every withdrawal
  condition still apply. The record of each attempt's outcome is best effort.
- At the moment of granting, the daemon checks again that the route is still
  the same one and, on Windows, that the app it launched is still the same
  process, so a replaced app can't authorize an older connection.

## 0.38.4

- Serve `app.open`: start a known operator app from its installed location
  or report why it cannot. The decision is ordered: `app_open_not_used` on
  macOS and on platforms without a launcher (neither launches through the
  daemon), `app_open_disabled` when the platform switch is off,
  `app_unknown` for an app the compiled table does not name,
  `already_running` while a launch entry is live, `app_not_installed` when
  the installed file is missing, and only then verification and launch. In
  production every switch is off, so Windows and Linux answer
  `app_open_disabled` and macOS answers `app_open_not_used`; with the
  Windows or Linux switch forced on, the non-test table, which names no app,
  answers `app_unknown`.
- Track one launch entry per app in memory: a daemon-generated incarnation
  id, the pid, and the platform liveness handle (pidfd on Linux, the owned
  process handle on Windows). On Windows the entry is published before the
  image is resumed, so a child that connects at once is matched; on Linux it
  is published after spawn and tracking, so the image may run first, which is
  safe because Linux connections are never stamped. Entries retire when the
  handle reports exit, and die with the daemon, so a restarted daemon never
  mistakes an older process for its launch and a reused pid confers nothing.
  A pipe client is eligible only when its pid is that of a live launch
  entry; Linux records entries but never stamps.
- Launch on Windows from a read-sharing held handle. Before any process
  exists, an injected check receives the held capture with the expected
  publisher and floor, and the daemon enforces the floor on the version it
  returns; production carries no verifier and fails closed, and no
  production Windows binary is eligible while the publisher is unset. The
  child starts suspended outside the daemon's root job and its image is
  compared before resume. Every failure after the child exists stops it and
  refuses `app_verification_failed`; a failure before that refuses with no
  child to stop. `already_running` starts nothing: Windows calls an optional
  best-effort attention hook (production only logs) and Linux does nothing.
- Launch on Linux with a clean environment (no `LD_PRELOAD`,
  `LD_LIBRARY_PATH` or `LD_AUDIT`). With `systemd-run` and a user bus it
  starts in its own transient user scope, which a daemon or installed-service
  restart does not reach; otherwise it gets its own process group, which
  does not move it out of a service cgroup, so service cleanup can still
  stop it. Either way it reconnects unstamped.
- `app.open` is classified `None`: it never prompts in `enforce` mode and
  never logs in `log` mode. Delivery of a Windows launch stamp on
  `route.bind` is gated by the Windows switch, like the macOS stamp by its
  own.

## 0.38.3

- Test-only: each local-listener test gets its own socket directory. Two
  listeners whose test tags started with the same letter shared one, and an
  aborted listener removing its socket could delete the next one's, which
  failed a connect on Linux CI. No library change.

## 0.38.2

- Compile the desktop identity table, semver release floor and four operator shortcut switches into the daemon, with every switch off and no configuration override. Production app ids, Windows publisher and Windows/Linux install paths remain unset; Linux has no release-index identity and the reserved floor admits no release.
- On macOS, derive operator-app stamps at connection time from the captured audit token, the code requirement, hardened runtime and the validated code's signed version. Carry the stamp on routes and relay `operator_app` only to `operator-app/v1` targets with the switch enabled. A new connection after a daemon restart is checked afresh; the stamp preserves its token for subsequent revalidation. This release enables no prompt shortcut.

## 0.38.1

- Send accept-time local peer observations in `route.bind` only to targets declaring `observed-peer/v1`. TCP and unavailable observations carry `unobserved`; targets without the capability keep their legacy bind bytes. Observations do not change the route's principal or stamp it as an operator app.
- Validate advisory `confirm_operations` lists at HELLO like `flow_operations`: drop an invalid list with one warning naming the module while registration proceeds, and relay valid lists unchanged in `catalog.list` without enforcing them.
- Require subc-protocol 0.33.5 and subc-control 0.33.4 for the peer metadata and confirmation-operation wire shapes.
- Capture the opener's harness and the federation module's exact `production` build claim on the route for daemon-side prompt policy. Ignore other openers' build claims with one warning per connection, and never forward `build_class` to modules.

## 0.38.0

- Serve a same-user local listener beside loopback TCP: a Unix-domain socket on macOS and Linux, a named pipe on Windows. The socket file is mode 0600 inside a directory only this user can reach, and a stale socket left by a dead daemon is replaced; the pipe name is fresh for every daemon start and its DACL admits only the current user's SID, and it is created with `PIPE_REJECT_REMOTE_CLIENTS` so a client from another machine is refused before the handshake. The connection file gains `local_endpoint` (`{"kind":"unix","path":…}` or `{"kind":"pipe","name":…}`), written through subc-transport's endpoint-aware writer; a daemon with no local listener writes the file exactly as before.
- A local connection completes the same key handshake and carries the same frames as TCP. The endpoint serves clients only: a module HELLO, with or without a launch nonce, is refused `local_endpoint_clients_only` before any registration, catalog entry or route exists.
- Where the socket goes follows the same rule as the daemon's other production locations: the shipped binary puts it in its run directory (`$XDG_DATA_HOME/cortexkit/run`, otherwise `~/.local/share/cortexkit/run`) as `subc.sock`, while an in-process daemon serves no local endpoint unless its config names a directory with `LocalListenerConfig::in_socket_dir`. A fixed name is enough because a run directory belongs to one data home, and two daemons sharing one already collide on the activity ledger and the live-children record. The directory is private, already kept for the ledger, and no operating system cleans it; the per-user temporary directory is not used, because macOS removes old files from it and on Linux without `XDG_RUNTIME_DIR` it is shared with every user. It is created 0700 when missing and refused when another user owns it or can reach it; it is never changed. A socket path over the platform limit keeps the daemon on TCP with a warning, no `local_endpoint`, and the reason in `server.describe`.

## 0.37.15

- Every ERROR frame the daemon writes itself now carries the daemon-origin flag (bit 6), so a client can tell a daemon refusal apart from a module's reply. That covers the data-plane errors (`unknown_channel`, `stale_route_epoch`, `frame_too_large`), the daemon's own channel-0 refusals including `route.open` refusals and the drain `module_reloading`, operator-confirmation refusals, and the lagged spawn-subscriber terminal. Responses and other non-error frames are unchanged. A module's own rejection relayed to a client (a refused route.bind answered as a route.open refusal, or a refused health probe) keeps plain flags with the bit clear, so a module that refuses with a daemon code like `module_reloading` still cannot mint a daemon refusal.
- The daemon clears the daemon-origin flag on every frame it forwards between a module and a client (responses, errors, stream data and ends, reverse requests, GOODBYEs, and client frames relayed to a module). A module can no longer set the bit on one of its own frames and have it delivered looking daemon-authored, so the bit always means the daemon wrote the frame. It does not by itself mean the request never reached the module: `frame_too_large`, for one, replaces a reply the module already produced. Which daemon codes prove a request was never delivered stays the client's decision, code by code. Bodies, codes, messages, channels and epochs are unchanged; only the flag bit differs.

## 0.37.14

- A module re-registering with a new version but the same capability claims now logs `module version changed` at INFO with `from` and `to`, instead of the `capability claims drifted from the cached manifest` WARN (#148). The WARN is kept for a real change to `provides` and now names the `added` and `removed` capability ids in sorted order, plus `from` and `to` when the version changed too. Claims listed in a different order are no longer treated as a change.

## 0.37.13

- `route.bind` never carries the opener's `build_class`. The daemon clears it from the identity before relaying the bind, so no module can come to rely on a claim any local process can make. The federation module's production-build claim stays evidence for the daemon's own prompt decision only.

## 0.37.12

- Project manifest `flow_operations` through `catalog.list` unchanged, so an install check can refuse a flow naming an operation its target never serves to flows. The daemon does not enforce the list; each module refuses the operations it does not admit. An invalid list (no `flow-scopes/v1` or `call-modes/v1`, an undeclared or repeated operation, more than 256 names, or not an array of strings) is dropped at HELLO with one WARN naming the reason, and the module still registers. Absent lists keep existing catalog bytes. Requires subc-protocol 0.33.4 and subc-control 0.33.3.

## 0.37.11

- Accept worker runs: a record with `run_id` must now carry exactly one of `agent_id` (an agent run, unchanged) or `on_behalf_of_agent` (a worker run, attribution only). Both is refused `scope_attribute_not_permitted`, neither stays `scope_run_id_without_agent`, and a worker run still refuses `delegates` and `flow_id`. No parent-kind check: a worker run may hang under a worker's task scope or a not-yet-linked parent.
- A worker run's route binds only to a target whose captured endpoint declares `worker-runs/v1`; every other target, including `call-modes/v1`-only and legacy `agent-run-scopes/v1` ones, is refused with the terminal `target_agent_run_unsupported` naming `worker-runs/v1`, at admission and relay re-check. A declarer receives `call_mode: codemode`, the deadline, and `on_behalf_of_agent` in the stamp even without `scope-on-behalf-of/v1`. Advertise `worker-runs/v1` in HELLO_ACK and `server.describe`. Require subc-protocol 0.33.3.

## 0.37.10

- Require subc-protocol 0.33.2, the first release with the flow-identity
  fields and validators this crate uses. 0.37.9 asked for 0.33.1, so its
  published package could not build against the registry, and it was never
  published; 0.37.10 carries the same changes.

## 0.37.9

- Validate approved installed flow identity (`flow_version`, `flow_code_hash`, `flow_install_id`) from the scope-authority owner. Refuse incomplete identities or identities without `flow_id` per record, and refuse same-epoch additions, changes or removals as `scope_flow_identity_changed`. Advertise `flow-identity-scopes/v1` and include the new fields only for bind targets and describe callers declaring it, preserving legacy-reader stamps.

## 0.37.8

- Bound ordinary supervised subc children to a first HELLO within 120 seconds of spawn, with per-module `register_timeout_s` from 10 to 3600 seconds. Expiry stops and reaps the child and records `registration_timeout` in terminal disposition detail as a crash, using the normal restart budget and slow retry. HELLO, child exit, operator stop/disable/removal and daemon shutdown cancel the wait. Non-wire children and the separate reload/swap deadlines are unchanged.
- Unix registration timeouts retain the unreaped process-group leader through the full TERM grace and group KILL, then reap it. Group ids come only from the recorded spawn pid, must exceed 1, and are rejected after reaping so pid reuse cannot target an unrelated group. Windows Job Object and Linux cgroup termination are unchanged.
- Send the client a per-route GOODBYE after `route.closed` when a newly added attested capability deny edge or target capability claim closes an existing route. This ends the client's route handle and settles accepted in-flight calls as outcome unknown instead of leaving them pending until their deadlines. Claim removal still leaves routes open.

## 0.37.7

- Keep health-probe and slow-retry uptime-reset deadlines absolute until their timer is polled, so a delayed executor poll does not postpone recovery. Paused-clock supervision tests now wait for the running process's current select and advance from its recorded uptime origin rather than treating `Running` as a timer-readiness barrier. The readiness timeout is unchanged.

## 0.37.6

- After a module exhausts its crash or health restart budget, retry it automatically after 10, 20, 40, then 60 minutes, capped at hourly retries. Each retry starts normally with a fresh restart budget. Healthy checks spanning the module's `RestartPolicy::window` reset the slow schedule. Operator start runs immediately; stop, disable, removal and daemon shutdown cancel pending retries. Rescans that retain the module retain its schedule. Timers use the daemon's monotonic clock, which pauses during sleep on macOS, so delays count awake time. `supervisor.list` includes an optional next-retry estimate for failed modules, and scheduling and starting each attempt produce INFO logs.
- Slow recovery now also covers daemon-initiated initial spawn failures, failed automatic respawns or previous-instance starts, wait errors, registration-release failures and stranded operations. Failures in operator start/restart/reload/swap operations and during shutdown do not arm retries. Operation ownership is carried explicitly through deferred respawns and failure helpers; repeated publication of one failure preserves its existing timer.
- Modules with no health checks reset slow-retry escalation after uninterrupted uptime spanning `RestartPolicy::window`. Modules with configured HTTP checks or advertised wire health checks still require healthy samples; a wire module waiting for HELLO is not assumed to have no checks. Both reset paths use the same monotonic awake-time clock.

## 0.37.5

- Shutdown always sends TERM before KILL: a late shutdown poll could kill a module without ever having sent TERM.
- Saving the running-module record no longer holds the live-roster lock across file and directory sync, so a slow disk can't make shutdown overrun its bounded wait for children. A process admitted while a record write is queued is published first, and a failed admission keeps its roster entry until the rejected child is killed and reaped.
- New INFO lines report shutdown drain and completion timings.

## 0.37.4

- Test-only: the role-declarations catalog test compares JSON values, not bytes. Workspace builds unify serde_json's `preserve_order`, so the byte comparison failed in CI; 0.37.3 was never published for that reason.

## 0.37.3

- Validate manifest `role_declarations` at HELLO for capability-name keys, object values and a 16,384-byte compact whole-map limit. Malformed or oversized maps are dropped whole with a WARN naming the module and reason, without refusing HELLO. Retain valid declarations in the registry and relay them unchanged through `catalog.list`, including after catalog updates, without interpreting any role's schema.

## 0.37.2

- Reset process-local health samples and consecutive failures on every accepted spawn, including restarts, starts after failure, and promoted swap candidates. HTTP-only children now get a fresh full probe cadence (plus the existing jitter) to start instead of inheriting an overdue probe from their predecessor. Wire children still wait for HELLO. Health-triggered restarts keep spending the same restart budget; sustained failures still end in `failed`. Escalation history and restart ledgers remain available across replacements.

## 0.37.1

- The `route.open refused` log line now names who asked, so a refusal can be attributed without matching connection ids, which restart with the daemon and belong to different modules before and after a restart. It gains `principal=` (the attested principal as on the `route.open accepted` line: `direct`, `reserved:<module>`, or `unattested` when a consumer identity's launch nonce did not verify; the claimed module id is never printed as a principal), `scope=` (`none`; the admitted stamp's label as on the accepted line once scope admission issued one; before that `requested/"<owner>"/"<ref>"@<epoch>`), and `harness=` (quoted). Every caller-chosen string is escaped and cut to 64 characters, so a refusal cannot forge a log line. Bodies, bind proofs and scope attributes are never logged. The launch nonce is now checked once at the start of a `route.open` instead of just before principal enforcement; which check refuses an open, and with which code, is unchanged.

## 0.37.0

- Minor bump because this crate's public API carries subc-protocol types, and subc-protocol moves to 0.33.0 (`ToolCallRequest` gains the optional `output_refs` member). Also takes subc-control 0.33 and subc-transport 0.14. Tool-call bodies, including `output_refs`, stay opaque to the daemon. No other change.

## 0.36.38

- Project manifest `operation_payload` declarations through `catalog.list` alongside `operation_delivery`. Empty declarations preserve the existing catalog response bytes; gateways can join declared limits onto negotiated federation catalog operations. Requires subc-control 0.32.7 and subc-protocol 0.32.12.

## 0.36.37

- A duplicate daemon start verifies an authenticating peer again after a 1.5-second settling interval before exiting successfully. If the peer disappears, the starter continues through normal singleton locking and binding instead of reporting success for a departing daemon. A remaining bind or ownership conflict still fails, allowing launchd's restart-on-failure policy to retry; a healthy peer still produces exit 0.

## 0.36.36

- Report the loaded configuration's `configured_enabled` in `supervisor.list` entries, omitting it for modules without a configured entry. Lifecycle acknowledgements are unchanged. This exposes temporary runtime start/stop overrides without changing reconciliation: every rescan or daemon restart reapplies the file's enabled values, even for unchanged entries. Requires subc-control 0.32.6.

## 0.36.35

- Test-only release; daemon behaviour is unchanged from 0.36.34, which was never
  published. Five new scope tests now build their expected folder the way the
  daemon stores it, in the plain Windows spelling rather than the verbatim
  `\\?\` form `std::fs::canonicalize` returns.

## 0.36.34

- Accept and canonicalize scope workdirs, validate opaque project ids and keep both fixed per epoch. Advertise `scope-workdir/v1` and stamp these fields only to declaring targets. Bound scoped workdirs join legacy live roots; activity copies scope folder/project without changing legacy fields.
- Workdirs are resolved before the scope table's write lock is taken, so a slow filesystem never holds up unrelated scoped route opens.

## 0.36.33

- Validate rich-UI descriptors during HELLO and recheck the registered descriptor before applying catalog updates; catalog updates preserve it. The daemon copies the descriptor from the registered manifest into `catalog.list`, and refusals identify malformed fields by name. Catalog entries expose `nonce_verified` only when HELLO passes the launch-nonce check required for a reserved module or blue/green swap candidate; registrations without a verified nonce keep their previous wire bytes.

## 0.36.32

- Successful rescans that add, remove or change modules append one `subc.config_changed` activity entry with sorted module ids and the caller's actor. No-op rescans, previews and refused checked applies remain silent; per-module rescan entries are unchanged.

## 0.36.30

- Serve `supervisor.rescan_checked`. A preview parses the candidate text with the loader used for the config file, compares it with the staged module specs under the supervisor operation lock, and reports each module's action (a launch-input edit on an enabled module is `restart`, a health edit or an edit to a module that stays disabled is `reload`, enable changes and enabled additions or removals are `start` or `stop`), the drain budget and declared busy gauges' cached readings for `restart` and `stop`, the modules still waiting for a restart from an earlier rescan, `restart_required`, `capability_warnings` (which also name a provider the candidate disables), and the `expect` to apply with. The apply reads the config file once under the lock and refuses `config_changed_since_preview` unless its SHA-256 and the staged generation match, then rescans those bytes exactly as `supervisor.rescan` does; only the apply asks for privileged-operation approval. Candidates over 1 MiB are refused `candidate_too_large`. The staged generation counter moves when an executed rescan's plan changes any module, before the first change is made, so it stays moved if that rescan fails partway.
- `server.describe` lists `rescan-candidate-preview/v1` and `config_path` only for a daemon started with a reloadable config file, and `config_path` only when that path is absolute. The op is announced by that capability and is not added to `subc_ops`, which `ck daemon --json` prints. Requires subc-control 0.32.3.

## 0.36.29

- Test-only release; daemon behaviour is unchanged. The test that holds a restart's live-children record write while a module authenticates spawned its module as `/bin/sh -c "exec sleep 600"`. On macOS every module goes through the privacy trampoline, which admits a module that is not a `#!` script only when its running image is the configured program; the shell replaces itself with `/bin/sleep`, which is not `/bin/sh`, so every process was refused and killed right after spawn and crash-looped with 100 ms, 1 s and 10 s backoff until the restart budget ran out. The test read the raw pid, which is published before that check, so it passed only when its 10 ms poll happened to see a replacement that was about to be refused; on a Mac it took 3 s, 14 s, or failed at its 20 s limit. The module is now `/bin/sleep 600`, and the test waits for `reported_pid`, which names a process only once it is confirmed as the module. With the module admitted the test passes in about 3.2 s, of which 3 s is the held write. The seven `health_event_tests` and `restart_queued_before_replacement_spawn_keeps_the_new_child` used the same shell-wrapped module and now run `/bin/sleep 600` too. The health tests wait for a confirmed pid and passed on macOS only because the image was read before the shell had exec'd `sleep`; with a 50 ms delay injected before that read, all seven timed out waiting for the module to run.

## 0.36.28

- `server::CONNECTION_EGRESS_BYTE_BUDGET` is now defined as `subc_protocol::MAX_DELIVERED_FRAME_LEN`. The router refuses any module-to-client frame larger than the client connection's egress budget, so the budget is the delivered-frame limit modules size their replies against; deriving it from the protocol constant keeps the two from drifting. The value is unchanged (4 MiB), so behaviour is unchanged. Requires subc-protocol 0.32.9.

## 0.36.27

- A planned daemon shutdown no longer logs a required capability as missing at ERROR (issue #139). During the ordered shutdown modules exit one by one, so a provider can deregister before a consumer that requires its capability; the requirement's verdict then becomes `never_provided`, and that was logged at ERROR although nothing was missing. Once the daemon has begun its announced shutdown (the same flag that stops respawns and records exits as `daemon_shutdown`), every `capability.requirement` event logs at INFO with `cause=daemon_shutdown`. Verdicts are computed exactly as before, so `route.open` refusals during the shutdown stay truthful. A provider that crashes or is stopped while the daemon keeps running still logs at ERROR.

## 0.36.26

- A restart no longer stalls the whole daemon while the live-children record is written. Admitting a spawned child and releasing a reaped one rewrite that record, syncing the file and its directory to disk, and a busy disk can make that take seconds. The write ran on a tokio worker thread, and the worker that runs a supervisor task woken by a child exit or a timer is the one that was polling the runtime's I/O and timer driver; while it was blocked no other worker took the driver over, so no socket or timer in the daemon moved. A replacement module that connected in that window got no server proof, and the Rust SDK's 2 s handshake deadline made it exit 1 (`Timeout { stage: ServerProof }`). Roster work that writes the record, or waits for the lock the write holds, now runs under `block_in_place` on a multi-threaded runtime, which hands the worker's other tasks to another thread for the duration. The write is still finished before a spawn is admitted, as before.

## 0.36.25

- The `route.open accepted` log line now says whether the open carried a scope: `scope=none`, or `scope=<kind>/<owner>/"<ref>"@<epoch>` from the stamp admission issued, with the ref quoted and cut to 64 characters. The bind proof and the scope's attributes are never logged.
- The operator confirmation audit line now carries the LocalAuthentication error domain and code (`os_error_domain`, `os_error_code`). A locked or non-interactive Mac (system cancel, not interactive) is reported as `no_presence`; a failed authentication or a user cancel is still a decline, any other error is `provider_error`, and nothing but an explicit success approves.
- Requires subc-presence 0.1.2.

## 0.36.24

- Test-only release; daemon behaviour is unchanged. 0.36.23 was never published: its Windows lint failed, because a log-capture helper used only by Unix tests was compiled on Windows too. It is now Unix-only. The caller-identity prompt test now holds its connecting socket in a dedicated child process: on Linux and macOS the lookup leaves a caller unresolved when more than one process holds the socket, and on Unix a test process that spawns children in parallel tests lends them copies of its own sockets until they exec. A new test pins an ordering that a client test had wrongly assumed: a configured module reads `starting` in `supervisor.list` until its first process is admitted, although that process may already be registered and listed in `catalog.list`. The startup-order test that waits for a `supervisor.set_enabled` reply now prints the in-process daemon's log when the reply does not arrive.

## 0.36.22

- When a restart, reload or swap drain runs to its ceiling, its timeout line now names why: for each declared busy gauge, its latest reading and when it was taken (`zero`, `non_zero(n)`, `not_a_count(value)`, `missing_from_health_body`, or `probe_failed(<kind>)`), the last value actually read, and how many probes ran (`gauge_probes`). A health answer that lacks a declared gauge is warned about once per drain, by gauge name; before, it only moved a counter. Drain behaviour is unchanged.

## 0.36.21

- A module frame bound for a client whose 4 MiB egress queue is full no longer closes the client at once. The daemon waits for room for at most 250 ms minus the age of the oldest queued frame, so a reading client that receives a large fan-out burst keeps its connection. A client whose oldest queued frame is already older than 250 ms has stopped reading and is closed at once, as before, so a stuck client still holds a module's frame reader for at most 250 ms. The same rule covers module GOODBYE delivery and the error that replaces an oversized reply, and each keeps its own close reason. The wait ends as soon as the client connection closes. Queue accounting stays lock-free: the age is that of the frame the writer is on, or of the frame that made the queue non-empty. The close warning now names the refused frame's type and flags and the close cause, never body bytes.

## 0.36.20

- Do not drop `supervisor.restart` requests received after a child starts serving but before its spawn generation is published. Coalesce requests only into a child created after the request, or a replacement still waiting to spawn, preserving protection against back-to-back restarts killing the same fresh replacement.

## 0.36.19

- Module `operator.confirm` refusals caused by the 30-second `(module, principal)` decline backoff include `detail.retry_after_ms`, rounded up to the remaining cooldown. Other refusal details are unchanged.

## 0.36.18

- Track acknowledged scoped binds per live epoch and expose owner-namespace `scope.served_by`; advertise `scope-served-by/v1`. Refused or unacknowledged binds never count and history is not persisted.

## 0.36.17

- Upgrade to subc-protocol 0.32.7 so HELLO accepts event names with one to four dot-separated tokens according to bus-naming 0.2.6. Modules must not declare dotted events until the running daemon carries this release; older daemons refuse dotted names at HELLO.

## 0.36.16

- Support attribution-only `ScopeAttributes.on_behalf_of_agent` from scope-authority owners. Reject conflicting agent/delegation/flow/run attributes, validate the agent token, and close scoped routes when attribution changes. Advertise `scope-on-behalf-of/v1` in HELLO_ACK and `server.describe`; send the attribute in bind stamps only to declaring targets and in `scope.describe` replies only to declaring callers. Legacy readers never receive the field.

## 0.36.15

- Project registered `ModuleManifest.operation_delivery` maps into typed `catalog.list` entries. Empty maps remain absent on the wire; unknown delivery strings are preserved. Watch hints naming missing or non-query operations do not refuse HELLO and are not subscribable according to the manifest helper. Supervisor replies do not expose manifests and are unchanged.

## 0.36.14

- With `test-support`, in-process harnesses can install the existing scripted operator-confirm provider through `ForwardingTable::configure_operator_script`, including optional event logging and timing limits, without bootstrapping a daemon process. The executable must still be named `ckdev-*`; other names retain the OS provider and log the same refusal as bootstrap. Builds without the feature are unchanged.

## 0.36.13

- Tests only, no behaviour change. Pin two scope-table rules that codemode run scopes rely on: a parent ending never ends a child, which stays live, drains with `scope_parent_ended`, and still admits binds stamped `parent_state: ended`; and re-pointing a child's `parent` at its parent's new epoch in the same sync keeps the link `linked` and drains nothing, while a re-point in a later sync makes it `linked` again.

## 0.36.12

- Write an INFO log when an intentional Unix SIGTERM shutdown finishes draining and ending children, so operators can distinguish a completed shutdown from a daemon that disappeared without a final record. Signal handling and the clean exit status are unchanged.

## 0.36.11

- At spawn, record a private fingerprint of the module's configured launch inputs (program, ordered arguments, the configured `env` block, protocol), excluding inherited environment and the per-spawn values the daemon injects. `supervisor.list` reports `pending_reload.spec`: `mismatch` after a rescan changes any of them until the module restarts, `unavailable` when no fingerprint was recorded for the running process. The fingerprint itself never leaves the daemon.

## 0.36.10

- A drain now re-checks a module's declared busy gauges every 250 ms while they read busy, instead of once per health cadence. The default cadence (30 s) equals the default drain ceiling, so a module busy at the drain's first check was never checked again: it waited the full 30 s and was cut with `drained: false` even after its gauges reached zero. Each check still starts only after the previous one finished and is still bounded by the drain ceiling; a missing or unreadable gauge still counts as busy. Health checks outside a drain keep their configured cadence.

## 0.36.9

- When a client connection ends because the peer closed it or a read failed, the daemon now gives its outgoing writer the same two-second flush grace as a requested close, then stops it. Before, teardown waited with no limit, so a peer that stopped reading could hold the connection's cleanup forever.

## 0.36.8

- At startup the daemon stops modules left running by a previous daemon that died. If such a module was identified and signalled, and its executable then becomes unreadable (usually because it is exiting), the daemon now keeps waiting for it to go. Previously it recorded the module as unidentifiable, which held back that module's restart until the old process disappeared. A module still running at the kill deadline is recorded as surviving, as before.
- On Windows, contain the daemon in a process-lifetime, non-breakaway kill-on-close root job before module creation. Suspended children inherit protection even before per-module job assignment, including `protocol: "none"` modules. Root setup failures disable launches; per-module containment failures kill and reap the suspended child rather than resume it unprotected. Service and scheduler host jobs must support nested assignment (Windows 8+).
- Durably flush live-children records before replacement and synchronize their containing directory on Unix (Windows has no directory sync, so a plain replacing rename is used there, which also tolerates a concurrent reader). Failed admission or confirmed-image publication now refuses and kills the child instead of continuing with an unrecorded process.
- A module's HELLO registration queues `subc.module_started` activity, but the ledger now waits for confirmation that its launch executed the module program. Late refusals discard queued starts; confirmed modules that exit immediately still count, and retained-build deduplication remains unchanged.

## 0.36.7

- Retain previous daemon children whose identity cannot be verified or that survive the stop deadlines. Their module ID alone waits for the previous PID to disappear, with a reason distinguishing unverifiable instances from instances that did not stop. Preserve the blocker and reason across roster rewrites; positive PID, start-time and image mismatches remain unsignalled and are not retained.
- Include module-egress queue admission in an explicit health probe's existing deadline and return `module_timeout` when admission stalls, so later requests on the caller's connection can proceed. Cancel activity-task-cap refusal sends when the connection closes. Other inline backpressure behavior is unchanged.

## 0.36.6

- On Linux, wait for the kernel's first-exec flag to clear before sampling a spawned child's executable for the live-children record. `posix_spawn` can return while `/proc/<pid>/exe` still names the inherited daemon image. Recording that image permanently prevented strict orphan cleanup after a hard daemon kill, including for `protocol: "none"` children that never register. PID, start-time and executable matching remain strict; PATH and shebang launches still record the actual kernel image.

## 0.36.5

- Always refuse module→client frames whose header plus body exceeds the client sink's total egress byte budget (4 MiB), even though previously they could pass through an empty queue. Oversized replies become daemon-origin `ERROR frame_too_large` on the same channel/epoch/correlation, ending only that request; other routes on the connection remain usable. Oversized reverse Requests are answered with the same ERROR to the module instead of reaching the client. This backstop complements the fleet's 3 MiB per-frame rule. A frame that would fit an empty queue but meets a full one is different: the client has stopped reading, so the slow client is still closed as before. The same applies when the replacement ERROR itself meets a full queue, so the module's frame reader never waits on a stuck client.
- An oversized Push remains the one oversize case that closes the client connection, with a WARN naming the module, client principal, channel, frame size and limit. Route-local recovery requires a dedicated `route.closed` reason and a decoder-first rollout because deployed Rust clients cannot decode new reason variants. Control and other egress admission accounting is unchanged.

## 0.36.4

- Slow `route.open` dispatch warnings now name the target module and attested opener and report time spent in admission and scope checks, project-root filesystem resolution, egress reservation, bind send, and the bind ACK wait. Fast opens emit no additional logs; routing and scope admission semantics are unchanged. Refusals before opener attestation report `principal=unresolved`.

## 0.36.3

- Require scope bind proofs only from non-reserved daemon-stamped openers, both at admission and before captured relay. Launch-attested reserved owners and carriers need no proof and ignore any proof sent. Their binds do not count toward idle-only rotation, and their `hold_presence` records no presence. Advertise `scope-bind-proof/v2` alongside v1 and `scope-replace-if-idle/v1`; owners can gate hashes on v2.

## 0.36.2

- With `replace_only_if_idle: true`, atomically refuse epoch replacement or same-epoch bind-proof change with per-record `scope_epoch_in_use` while the live epoch has routes, admitted binds in flight, or connection-held presence. An absent or false flag keeps unconditional replacement and its usual route drains. Scoped opens can hold presence until client disconnect or epoch end, surviving target restart; cap holders at eight, so further connections may bind but acquire no presence. Refused opens leave no presence. Advertise `scope-replace-if-idle/v1` in HELLO_ACK and `server.describe`.

## 0.36.1

- Advertise `scope-bind-proof/v1` in HELLO_ACK and `server.describe`. Owners should set `bind_proof_sha256` only when the connected daemon advertises this capability.

## 0.36.0

- **Breaking wire dependency upgrade.** Store optional scope bind-proof hashes. When a scope has one, every route open under it needs the matching proof: from the scope's owner and from every principal the owner lists as a carrier alike. It's checked at admission and again just before the bind is relayed to the module, in case the owner re-registered the scope meanwhile. Decode unpadded base64url of 32 bytes, hash the decoded bytes with SHA-256 and compare digest bytes in constant time. Without a hash, admission remains unchanged and proofs are ignored. Proofs never enter describe replies, logs, refusal details, activity attribution or module bind stamps; the hash stays out of describe and bind stamps.

## 0.35.0

- Shared peer sockets detected on macOS or Linux are described as "an unidentified local process" and use connection-keyed cooldowns rather than attributing requests to whichever holder is found first. Caller and executable-cooldown tests open their connecting socket in a re-exec child that never forks, so unrelated child spawns cannot make their identity ambiguous.
- Explicitly unlock the singleton start lock when its bootstrap owner is dropped. Closing the daemon's descriptor alone can leave an inherited open file description locked until a concurrent child execs; restart can now reacquire immediately. Blocking filesystem tasks still retain their lock guards until the protected work finishes.
- **Breaking.** Add the top-level daemon config key `privileged_operator_prompt` (`log` or `enforce`; omitted means `log`, any other value fails loading and rescan answers `invalid_daemon_config`). It adds the public `DaemonConfig::privileged_operator_prompt` field, the `PrivilegedOperatorPrompt` enum and the `RestartRequiredSection::PrivilegedOperatorPrompt` variant (`ALL` now has six entries), so struct literals and exhaustive matches must be updated. The key is restart-required: a rescan that changes it reports `privileged_operator_prompt` and the running mode stays until the daemon restarts, because the setting guards rescan itself.
- Classify every client channel-0 request in one exhaustive match. Restart, swap, reload, applying rescan, set_enabled and release_reserved are privileged; reads, `route.open`, `route.poll`, health probes and the rescan preview are not. A connection that owns a module registration still gets `unsupported_control_frame` for them, unchanged in both modes.
- In `log` (the default), every privileged client request runs as before and logs one INFO line naming the operation, target and caller that would have been prompted.
- In `enforce`, the daemon holds each privileged client request and asks the operator through the same provider, queue and limits as `operator.confirm`. It runs the request as received only on approval; a decline or withdrawal answers `operator_declined` and no possible prompt answers `operator_presence_unavailable`, both with the existing `detail.reason` strings. No wire code is added. Held requests do not block their connection's reader, and a disconnect withdraws the prompt and runs nothing. Linux keeps refusing with `operator_presence_unavailable`.
- The prompt text is built by the daemon from the operation, its target and the caller, never from client text, and fits the `operator.confirm` 200-character summary rule (`privileged_prompt::prompt_text`). An applying rescan's prompt promises no module count: the config is read after approval.
- Add `caller_identity::CallerIdentity`, which resolves the pid and executable of the process on the other end of an accepted loopback connection (libproc on macOS, `/proc` socket inodes on Linux, `GetExtendedTcpTable` on Windows, through `subc-os` 0.1.17). A failed lookup is described as "an unidentified local process" and never refuses a request on its own.
- Three person declines of privileged requests within a sliding 10 minutes from one executable (one connection when the executable is unresolved) start a 10-minute cooldown and log one WARN line naming the executable. During it, that executable's requests, including ones already queued and a reconnect, are answered at once with `operator_declined` and `detail.reason` `backoff`, without a prompt, and audited with `prompt_shown` false. Disconnects, withdrawals, timeouts and unavailability do not count, and refusals during the cooldown do not extend it.

## 0.34.10

- Change the reason to “approve a request from {module_id}: {summary} (requested by {opener}).” The macOS Touch ID sheet places that reason after “{app} is trying to,” so this verb phrase makes the whole sentence grammatical.

## 0.34.9

- Register every accepted configured module with the supervisor before publishing the connection file, in `starting` or `disabled` state. Start enabled processes and their monitors only after publication, so children can read their `--subc` file and discovery-time status requests cannot incorrectly report an accepted configured module as unsupervised. Preserve per-module health, restart and drain policies and record spawn failures on the existing status handle. Entries refused during registration are logged and skipped without preventing publication or startup of the other modules.
- Keep `configured module supervised` as the activation-time log, separate from the earlier registration log. Verify that a configured `protocol: "none"` child's first spawn persists its PID, start time and executable identity without a HELLO. The shutdown child roster (`ChildRoster::admit`) still writes `live-children.json` synchronously, with macOS executable confirmation following the trampoline's exec acknowledgement.

## 0.34.8

- Withdraws 0.34.7, which was never published: listing configured modules before the connection file is published returns in a later release with a fix for the orphan-sweep regression it caused. The code is identical to 0.34.6.

## 0.34.6

- Keep a crash's `route.closed` non-terminal when the supervisor has reserved the last available restart slot but has not yet published `Restarting`. Publish the pending-recovery fact atomically with the budget reservation, so connection cleanup cannot mistake the replacement's exhausted budget for the crashed process's recovery verdict. Terminal exit history still precedes the visible state change. Add a deterministic terminal-record barrier regression test.

## 0.34.5

- Publish the connection file at startup from tokio's blocking-thread pool instead of an async worker thread. The write fsyncs, and on a slow or busy disk that held a runtime worker for seconds (an in-process daemon in a test harness may share two workers with everything else). The order and guarantees are unchanged: the file is still written owner-only, fsynced and atomically renamed, only after the readiness probe authenticates, and the singleton start lock stays held until the write finishes, even if the startup future is dropped meanwhile. If the write task panics or is cancelled, startup fails with `ConnectionFileWrite` naming the file. Loading or minting the machine id, which fsyncs a newly minted file, also moved to the blocking pool, holding the start and run-directory locks the same way.

## 0.34.4

- Test only: the lifecycle provenance test waits for macOS exec confirmation before reading the running image, instead of failing when the status read comes first.

## 0.34.3

- List a module in `catalog.list`, and advance the catalog generation, only once its forwarding endpoint is installed and `route.open` can reach it. A HELLO now reserves the module's registry entry unpublished (the id is claimed, so a duplicate HELLO is still refused), installs the forwarding endpoint (queueing HELLO_ACK first, as before), then publishes the entry. Previously a client that opened a route as soon as the module was listed could be refused `target_unavailable` ("has no live forwarding connection"). While the entry is reserved but not yet published, `catalog.list` omits it but `route.open` and supervisor lookups still find it, so `route.open` answers `target_unavailable`, never `unknown_module`. A HELLO whose forwarding registration fails leaves the catalog generation unchanged. Swap candidates are published the same way, so the swap supervisor no longer sees a candidate as registered before the candidate's forwarding endpoint exists, which could fail the cutover. Add `Registry::register_unpublished_with_control_ops`, `register_unpublished_candidate_with_control_ops`, `publish_registration`, `published_registration` and `list_registered_modules`; the existing `register_with_control_ops` and `register_candidate_with_control_ops` still publish immediately.

## 0.34.2

- Record best-effort `subc.module_started` activity when a registered module's running-image identity differs from its latest start entry still present in the retained activity log. Compare the complete provenance evidence: Linux SHA-256 digest, macOS device/inode, or Windows volume/file ID. Include the tagged values in `details.old_evidence` and `details.new_evidence`, and identify the control requester as actor, or `reserved:subc` (the daemon itself) for a start with no requester. Count a skipped start only when no running-image evidence is available. A change between evidence methods, for example after moving a module to another platform, records a new start because identities measured by different methods cannot establish that the executable is unchanged.
- Record requested stop, restart/reload, swap cutover, disable and roster-changing rescan outcomes with the requester's verified principal. Refusals, no-ops, crash restarts and unrequested exits do not produce transition events.
- Queue lifecycle appends without waiting on storage or spending module rate credit. Count and warn with the event kind on failed or dropped appends; expose `activity_lifecycle_append_failures` and `activity_started_digest_skips` alongside the activity capability in `server.describe`.

## 0.34.1

- Add `ActivityConfig`, `load_with_activity` and a bootstrap retention builder without changing the public `DaemonConfig` struct or exhaustive wire enums. Module and activity policies are parsed from the same config document during bootstrap and rescan.
- Serve `activity.query` and `activity.subscribe` for Direct readers and nonce-verified `reserved:callosum` / `reserved:ckbus`. A registered module connection uses that module's reserved principal and ignores any supplied consumer identity, so only Callosum and ck-bus can read activity data through that connection. A separate consumer connection presenting no consumer identity is Direct, including one opened by a supervised module: the daemon cannot distinguish it from the operator's `ck` connection, so it retains local operator read access.
- Filter retained JSONL by agent, project, module, kind and inclusive time bounds, ordered by sequence with exclusive sequence pagination. Pin every query's current-incarnation head and file handles/lengths under the writer lock; scan after unlocking, off the connection reader. Count and skip malformed lines and repair incomplete tails on reopen.
- Replay successful appends from the current incarnation's 1024-entry ring and end a lagging feed after its queued entries with `activity_subscriber_lagged`. After restart, a query's head cursor combines the new daemon's incarnation ID with the previous daemon's highest retained sequence; it is accepted while no entry after that cursor has left the ring, but once eviction would leave a gap it refuses `activity_cursor_too_old` and requires query recovery. Foreign incarnation cursors refuse `activity_cursor_incarnation_mismatch`.
- Add `activity.max_age_days` (30) and `activity.max_total_mb` (64), both positive integers. Bootstrap uses these bounds and executed `supervisor.rescan` reopens the sink under the writer lock to apply changes without a restart; previews do not prune. The size budget includes the active file plus rotated generations, scaling per-file size for budgets beyond 256 MiB.

## 0.34.0

- **Breaking.** Upgrade direct dependencies to `subc-protocol` 0.31, `subc-control` 0.30 and `subc-transport` 0.12 together with the daemon: its public API passes their types to consumers. Replace `ScopeStamp` literals with its constructor and setters and account for optional `call_mode` in raw bind constructors and exhaustive patterns. Restart the daemon before scope owners send delegating runs. Providers must read every bind's mode, handle all three known modes and refuse unknown modes before declaring `call-modes/v1`; the daemon does not enforce per-tool mode restrictions.
- Require subc-protocol 0.31. Targets declaring `call-modes/v1` receive a scope-derived `call_mode` on every bind and `expires_at_ms` on stamps with deadlines. Legacy targets receive neither new field: non-delegating runs still bind through `agent-run-scopes/v1`, and flows through `flow-scopes/v1`. Both route admission and the captured relay endpoint require `call-modes/v1` or the matching legacy capability.
- Accept delegating run scope records, but refuse their binds unless the target declares `call-modes/v1`. Older run providers assumed no delegated agent authority; the refusal names that delegation and a relay refusal releases its reservation.
- Include the immutable epoch deadline in `scope.describe` stamps. Existing Rust stamp decoders accept extra fields, and Swift's management reply path preserves them. The TypeScript client has no describe API or reply decoder; its provider bind decoder ignores extra fields. Swift has no provider bind decoder.
- Update the record-validation test that formerly required `run_id` with `delegates` to be refused: delegation is now checked against each route's target, not rejected in scope records. Add daemon bind golden fixtures and reconnect tests that replace an admitted declarer with a legacy endpoint, verifying field omission and delegation refusal at relay re-check.

## 0.33.12

- On a daemon cut, `route.closed` keeps `reason: restart` and now reports the module connection's measured `drained` result, just like a single-module restart. A quiet route reports `true`; a drain that exceeds the two-second budget, fails, or has no recorded measurement reports `false`. Results belong to the connection drained by the cut, not a replacement registration with the same module id. `abandoned` still counts route.bind relays torn down separately and is not covered by `drained`.

## 0.33.11

- Correct activity tests that failed in CI: compare Windows project roots without the verbatim path prefix, and drop a test that read this changelog. No runtime change from 0.33.10, which was never published.

## 0.33.10

- Serve additive `activity.record` requests from registered modules and advertise `activity-ledger/v1` in HELLO_ACK and server.describe. The daemon verifies route ownership/epoch and live scope tags before recording the verified identity of the client that opened the route, its project and scope attributes. Events with no route or scope citation identify the calling module.
- Append `activity.jsonl` beside the terminal journal through cortexkit-log on a bounded single-writer queue. Replies follow successful writes, sequence numbers resume across retained rotated files, and reopening adds a newline after an incomplete final record so it cannot swallow the next append. Open/write failures and queue saturation refuse recording without holding connection readers or stopping routing, supervision or shutdown.
- Enforce module-owned kinds, Unicode scalar and compact JSON size limits, strict request shape and incarnation-long per-module token buckets (60 initial tokens, 10/s). Add controlled-clock, fault-injection and isolated TCP daemon tests.

## 0.33.9

- Sweep recorded Linux children whose PID and start time match when executable access is denied with EACCES/EPERM. Log at info that the executable is not readable (non-dumpable), without claiming image agreement. Missing recorded identities, PID reuse, different executables, and other read failures still refuse signalling; macOS and Windows are unchanged.
- Report permission-denied running images with a distinct unavailable reason after confirming the process start time. This remains unavailable, not an image match, for reload and upgrade decisions.
- On Linux procfs with `hidepid`, keep alive-but-unobservable orphans without signalling them. Merge their records across roster rewrites, block only their module IDs with an explicit previous-PID waiting reason, and keep unrelated modules serving. Recheck existence with signal-zero about every five seconds; only ESRCH releases the record and permits normal configured startup, without spending crash-restart budget. Start, restart, reload, swap, and route requests report the waiting reason while that previous instance exists.

## 0.33.8

- Record terminal history before publishing a health-budget failure or clearing the reaped child's process facts. Apply the same ordering to every child-bearing drain, ordinary exit and daemon-shutdown exit; failed waits and drain teardown errors record their unknown exit before publishing failure. Journal errors still retain the exit record in memory and publish the requested stopped, disabled, restarting or failed state. A panic during terminal recording also publishes that state before resuming the unwind. No-child spawn failures remain failures without fabricated exit records.
- Add a test-only socket barrier at the terminal writer to prove health-budget and ordinary exits cannot publish failure or process death before history is available, plus health-budget journal-error and recording-panic coverage.

## 0.33.7

- Give each Windows module process a separate named pipe, including a replacement started alongside a still-serving module. Before writing the nonce, the server requires the connected process's PID to equal the PID returned when the daemon spawned that module. Keep `SUBC_LAUNCH_NONCE` and `SUBC_LAUNCH_NONCE_PIPE_FALLBACK=env` until every module reads the pipe, so failed pipe preparation or delivery does not prevent registration. Only after the client reads every byte does the daemon record `pipe` in `supervisor.list` and `supervisor.provenance` under `daemon_observed.launch_nonce_source`; module list/status displays that record.
- Keep the process handle used for Windows executable-identity and resource checks alongside the pipe handles. Remove the fallback permission with the environment copy once every module reads the pipe; keeping the copy still exposes the secret to other processes running as the same user.

## 0.33.6

- Compare Windows configured and spawned paths after OS canonicalization so ordinary and verbatim spellings do not falsely require a reload. A different resolved configured program still requires a reload even when the child's executable matches the file at its original spawn path.
- Preserve Windows launches by explicit path to extensionless executable images; only try the `.exe` suffix when the exact path is absent.
- Capture Windows executable identity before suspended spawn and retain the child's handle for provenance and resource readings. Provenance now reports match, mismatch or unavailable using creation time and the full file ID; orphan cleanup only forces a stop on a matching creation time, and waits for exit. Persist Windows file IDs as additive version-1 fields so rollback readers keep reading the roster; Unix records and supervision are unchanged.

## 0.33.5

- Advertise `catalog-events/v1` in `server.describe`, so a consumer can tell a catalog entry without `events` (the module declares none) from a daemon that does not report declared events.
- Create Windows run directories with protected owner-only DACLs instead of trusting inherited permissions, including redirected paths. Tighten existing run directories and remove broad inherited access from unprotected descendants using `subc-os`.

## 0.33.4

- Include each registered module's declared bus events in `catalog.list` without changing entries whose manifests omit events.
- Rate-limit pre-authentication rejection logs per listener instead of process-wide, so one listener's rejects can no longer suppress another listener's first line.

## 0.33.3

- Keep an exited child's stdout reader running to EOF when it exceeds the 250 ms restart wait, just like stderr. Aborting that reader discarded output still buffered in the pipe, which could leave Windows capture files permanently short after a burst. The restart remains bounded; late output from either pipe may arrive after the replacement starts.

## 0.33.2

- Log pre-authentication rejections at info level with the peer, elapsed time, and a reason that distinguishes capacity waits, handshake deadlines, invalid proofs, malformed messages, and peers that close early. Rate-limit each reason and include its accumulated suppressed count on the next permitted line.

## 0.33.1

- Fix a route that `route.open` reported as open but that silently dropped the client's first requests. When a module answered the route bind very quickly, the daemon could commit the route and then, a moment later, also tell the module to drop it (a GOODBYE on the route's channel). The client got "accepted", the module logged `dropped module frame without a matching route binding cause=unbound_channel` for the client's requests, and the client waited forever for answers. The daemon now sends that GOODBYE only for a bind it really abandoned (the client went away, or the module began draining, before the module answered), and never for a route it committed. A bind the module acked for a client that had already gone still gets exactly one GOODBYE.

## 0.33.0

- Enforce scope deadlines (`expires_at_ms`) on wall-clock time: an expired scope ends with every route under it closed as `scope_ended`, and is refused if resent. A route.open under a scope past its deadline is refused `scope_not_live` even before the next sweep. The expiry check runs only while some live scope has a deadline, so a daemon without deadlines never wakes for it.
- Serve `scope.apply` (advertised in `subc_ops`) and the `run_id` rules, with the `agent-run-scopes/v1` admission gate checked at admission and again on the captured relay connection.
- **Breaking.** Requires `subc-protocol` 0.30, `subc-control` 0.29 and `subc-transport` 0.11, whose types appear in this crate's public API.

## 0.32.16

- Test-only: the tests' helpers (temporary directories, process-liveness checks, and copies of test programs under `ckdev-` names) now come from the published `cortexkit-test-support` crate, which other CortexKit repositories also use, instead of a private copy in this repository. No runtime change.

## 0.32.15

- Log each mutating supervisor request before handling it, including the daemon-verified caller principal and connection id. Preview rescans and read-only requests are not logged.

## 0.32.14

- Log each module registration ending (`module registration ended`, with the reason: connection closed, goodbye, supervisor stop or restart, failed registration, or replaced), and log when a swap restart promotes the new process's registration over the old one (`module registration promoted`). The existing `module registered` line is unchanged.

## 0.32.13

- Park running children that have no health check instead of polling registration every 10 ms. For modules that register over the subc wire, health probing now starts and stops on registry notifications (HELLO, reconnect, disconnect, catalog updates and swap promotion) instead of a timer; live HTTP health configuration still changes through supervisor commands. Non-wire children without HTTP health wait only for exit or commands. Unknown-health snapshots are written only when their fields change. The advertised-health jittered cadence (30–33 seconds by default) and exit/registration-release waits are unchanged.

## 0.32.12

- Test only: three supervisor tests no longer fail when tests run in parallel. The test log capture keeps a second log dispatcher alive, so a parallel test with no subscriber can't make the logging library cache a log line as disabled; the exec-status test waits for the module's process id instead of reading it once; and the warming-snapshot test uses a fixture with no live supervisor task.

## 0.32.11

- 0.32.10 was never published (its CI failed on a Linux lint error); this release carries its changes plus that fix.
- Connect `operator.confirm` to the isolated macOS LocalAuthentication and Windows Hello/CredUI providers. Only a successful OS authentication confirms; errors remain fail-closed. Linux still returns `unsupported_platform` without a prompt. Withdrawing a prompt that is on screen is supported only after the person-present checks in subc-presence's README pass on that platform.

## 0.32.9

- Build time only: the build script watches the workspace `Cargo.lock` only when it exists. Built from a registry or vendored copy there is no workspace lock two levels up, and cargo treats a missing watched path as always changed, so every consumer rebuilt this crate on every build.

## 0.32.8

- Build time only, no runtime change: the build script, which stamps the git commit into the binary, no longer recompiles the crate on every cargo run in a git worktree. It watched `.git/HEAD` and `.git/refs` paths that don't exist when `.git` is a worktree's file, and cargo treats a missing watched path as always changed. It now resolves paths with `git rev-parse --git-path` and watches only the existing HEAD, current branch ref, `packed-refs` and index, so a rebuild happens only when the checked-out commit or the index changes.

## 0.32.7

- Serve and advertise the additive `operator.confirm` operation with nonce/route permission checks, validated summaries, a bounded FIFO queue, decline back-off, independent withdraw/timeout/stuck timers, and bounded answer delivery. Audit every outcome with an escaped summary. Until a platform prompt is installed, every request is answered `operator_presence_unavailable`, so nothing can be approved by default. The scripted provider used by tests exists only with the `test-support` feature and only for daemons running under a `ckdev-` name, so a production `ck-subc` can never approve through it.

## 0.32.6

- Validate optional module event declarations at HELLO before registry admission, refusing malformed blocks with `invalid_event_declaration` and a field-naming reason. Requires subc-protocol 0.29.3, whose manifest decoder retains `events` in the registry alongside the other manifest data. Older modules without events are unchanged.
- Declarations are **not yet served** in `catalog.list`, `server.describe`, or `ck catalog`; serving lands in the next subc-control minor release. Older daemons drop the field. Deploy readers before publishers depend on event discovery; this validation-only release is not a discovery guarantee.

## 0.32.5

- Record the exhausted crash budget's terminal history before publishing the module as `failed`, so status readers cannot observe the failure before its exit record. Journal write failures still leave the module failed; an exit-recording panic publishes failure before continuing its unwind. Commands and health actions remain serialized by the supervisor, and journal I/O does not hold the status snapshot lock.

## 0.32.4

- On macOS, a `#!/bin/sh` module is recognised as its own orphan after a daemon crash even when the system shell launcher has re-executed the selected bash, dash or zsh interpreter. The selected interpreter's file identity is saved at launch, not resolved again after a crash or upgrade. Other image differences, reused pids and changed start times still refuse cleanup. Previous daemon versions can read the extended roster but retain their stricter single-image matching.

## 0.32.3

- Add deterministic macOS privacy boundary tests: one holds a module launch while the privacy trampoline (the daemon's own binary, before it execs the module) is still running, and checks that the live-children roster doesn't record the trampoline as the module; the other makes a module exit 121 on its own right after a successful exec and checks it's recorded as the module's exit, not a trampoline refusal. The sampling seam exists only in unit-test builds and the exec barrier only in the fixture binary; production behaviour is unchanged.

## 0.32.2

- `ck module list` and cached health now show `unknown` as soon as a wire module fails a health probe, instead of continuing to show its last `ok` report. A later successful report restores the reported health. Restarts still wait for the configured consecutive-failure threshold; route admission and HTTP-probed `protocol: "none"` modules are unchanged.

## 0.32.1

- On macOS a module's pid first runs the `ck-subc` launch trampoline, which replaces itself with the module. Status, provenance and resource readings now leave that pid out until the exec acknowledgement confirms the module image, so they never report `ck-subc` as the module. The spawn/exit feed still reports physical process facts, while status and provenance report a confirmed module.

## 0.32.0

- macOS behaviour change: every supervised module (wire or `protocol: "none"`, including swaps) launches as its own responsible process. Privacy prompts name the module; grants to `ck-subc` no longer reach modules. There is no opt-in or opt-out. Grants follow the module's code signature, so modules needing Screen Recording, Accessibility, Files and Folders, Local Network or Full Disk Access must use a stable team signing identity, not ad-hoc signing which prompts again after rebuilds. Linux and Windows are unchanged.
- Require embedded macOS supervisors to configure an explicitly probed privacy trampoline. Missing symbols and trampoline failures refuse launches by name while the daemon control server remains available. Preserve pid, stdio, process group and fd-3 launch nonce with SETEXEC, and asynchronously confirm the executable before recording it for orphan cleanup. Per-spawn INFO/WARN logs expose the identity and refusal cause.
- Existing releases ignore unknown per-module config keys. This release adds no privacy config key and requires no configuration rollout ordering.
- The launch acknowledgement pipe tells a trampoline refusal (a tagged record naming the cause) from a successful launch (the pipe closes with no bytes), so a real module that exits immediately with codes 120–123 keeps its normal exit record.
- Isolate the run-directory lock release test from concurrent forks. A forked child can temporarily retain the flock even when the descriptor is close-on-exec; a deterministic process test observes that interval and verifies release at the trampoline's first exec. No production lock or spawn behaviour changes.

## 0.31.1

- Refuse a flow-scoped `route.open` before relaying any bind unless the target's registered manifest provides `flow-scopes/v1` in `capabilities.provides`. The refusal is terminal `target_flow_unsupported` and names the target and the capability. The check runs at admission and again against the connection the relay actually captured, so a replacement module cannot inherit its predecessor's declaration. The daemon never strips `flow_id`. Scopes without `flow_id` and unscoped routes are unaffected.

## 0.31.0

- Takes subc-protocol 0.29.0 and the matching control/transport minor releases: `ToolCallRequest.preset` and `ScopeAttributes.flow_id` are optional wire fields, but this release is breaking for Rust struct literals. Tool-call bodies, including presets, remain opaque to the daemon.
- Only owners listed in `scope_authority_owners` may set `flow_id` in `scope.sync`; any other owner's record is refused with the same `scope_attribute_not_permitted` as an unauthorized `agent_id`. A malformed flow id refuses the whole sync with `invalid_control_body`, and the message names `flow_id`. A valid one is copied verbatim into the scope stamp the daemon attaches when a module accepts a route (`route.bind`), even when the scope has no agent. Changing a flow id within the same scope epoch raises the scope's content version and closes every route under the scope with `scope_delegation_changed`.

## 0.30.0

- Breaking Rust API: `HealthConfig` owns an optional HTTP URL and is `Clone`, no longer `Copy`; `ForwardingError` gains `ConnectionRoleConflict`, so exhaustive matches must handle it. Requires subc-jobobject 0.2.0 on Windows and subc-cgroup 0.1.5 on Linux.
- Reject reserved capability claims in `catalog.update` before changing active or swap-candidate registrations, using the same `reserved_capability` error as HELLO.
- Module GOODBYE now performs disconnect teardown immediately, including requirement recomputation, route-closed client pushes and scope-sync authority release, without waiting for the socket to close.
- Scope sync propagates parent refusals through direct dependencies and shares ancestor walks (including shared cyclic ancestry), avoiding cubic work on leaf-first scope chains.
- Route-bind breaker probes now own a unique admission token; settling an older relay cannot release a newer probe or misreport it as a failed probe.
- Requirement episode numbers remain monotonic for each consumer/capability pair when a consumer is disabled or a declaration disappears and later returns.
- Runtime supervisor start/stop overrides configuration defaults when evaluating enabled capability candidates, cached consumer requirements and satisfiability; starting a config-disabled provider now gets the normal pending window.
- Reserved-capability refusal warnings describe the current attempt only; unrelated catalog updates no longer re-log historical claimants that never registered.
- Fleet lint still reports duplicate module IDs as operational failures but no longer labels them as modules that do not expose a manifest.
- Rescans preserve a running process's launch protocol until its next spawn, including liveness, health probing, and clean-exit classification.
- Managed `protocol: "none"` modules can opt into a loopback-only `health.http` probe. Health endpoint, cadence, deadline, and failure threshold changes apply live on rescan; failed HTTP probes use the existing consecutive-failure restart policy. Config refuses HTTPS, non-loopback hosts, and HTTP probes on wire modules. `HealthConfig` now owns an optional URL and is `Clone`, no longer `Copy`.
- Ephemeral IPv6 bind collisions fall back to the bound IPv4 listener; fixed-port collisions still fail. On macOS the open-file limit is clamped to the kernel's per-process ceiling.
- Daemon discovery is published after orphan cleanup and authentication serving are ready. The low-level singleton binding API retains its existing publication contract.
- Orphan records identify the running executable image after PATH lookup and shebang interpretation, while provenance still records the configured program.
- Swap retirement drains and journals the incumbent in the background, leaving the promoted process supervised and operator commands responsive. Linux kill domains are unique per spawn, and reaping cleans the process tree and its cgroup.
- Stderr read failures stop marking the tail incomplete after their historical process section is evicted; failures in retained history remain visible.
- Refuse a second HELLO on a registered module connection without changing its identity, launch nonce, or existing routes.
- Serialize module registration and client-route reservation admission, refusing mixed roles with terminal `invalid_hello` or `invalid_request` rather than allowing unusable, leaked routes.
- Settle late accepted route binds during daemon drain with `module_reloading`, releasing both reserved channels and preserving the shared module connection for ordered shutdown.
- Repair `bench-harness` sink receivers to consume accounting-bearing `OutboundFrame` values, restoring feature compilation.
- Preserve FIFO order when the test-only dispatch prototype (`dispatch_spike`, built only for tests) reuses a cancelled correlation id, by fencing queued entries with request-incarnation tickets.

## 0.29.2 — 2026-10-02

- Close registrations whose sockets outlive a reaped supervised process before restarting. Failed release attempts leave an operator-revivable state; start also revives Restarting modules with no child or scheduled respawn.
- Serve supervisor commands during health, operator, and reload retry backoffs, allowing disable or drain to cancel the replacement. Reload acknowledgements still wait for registration, or report cancellation.
- Health restart budget exhaustion leaves the module enabled and failed, with the limit and window in its terminal record. Keep a reaped reload child's roster entry until its terminal record is written so daemon shutdown cannot exit first.

## 0.29.1 — 2026-10-02

- Linux module teardown atomically kills the contained process tree with `cgroup.kill` after waiting for graceful module shutdown. If cgroup delegation or kernel support is unavailable, teardown kills only the direct child as before. I/O failures produce a warning but do not change the teardown result.

## 0.29.0 — 2026-10-02

- Lifecycle control pushes name exactly the client-side channels covered on each receiving connection, including scope revocations, module drains and daemon shutdown. Route GOODBYE still carries no body; the reason is conveyed only by the control push.
- Minor bump because this crate's public API carries `subc-control` types and moves to `subc-control` 0.27 (`RouteClosing` and `RouteClosed` gain `channels`). A consumer that also depends on `subc-control` directly must move both together, or two incompatible copies would meet.

## 0.28.1 — 2026-10-02

- The warning for a retired `launch_nonce_env` key now goes to the daemon's log (`run/logs/subc.<date>.log`) with the module named, not to stderr. Under launchd and systemd the daemon's stderr is usually discarded, so in 0.28.0 the warning reached no operator.

## 0.28.0 — 2026-10-01

- Unix supervised wire modules now receive launch nonces only through the inherited pipe and `SUBC_LAUNCH_NONCE_FD`; the daemon never supplies `SUBC_LAUNCH_NONCE`, including on swaps. Windows retains its environment handoff because std cannot restrict inherited pipe handles to one child.
- Removed `launch_nonce_env` from daemon config and the public module launch spec. Existing config entries still load and log a module-named deprecation warning for one release. The status wire field remains for that release as a platform constant (`false` on Unix, `true` on Windows); it no longer controls a spawn or pending reload.

## 0.27.0 — 2026-10-01

- Minor bump because this crate's public types come from `subc-protocol`, which moves to 0.28.0 (its `ToolCallRequest` gains an `origin` field; see that crate's changelog). A consumer that also depends on `subc-protocol` directly must move both together, or two incompatible copies of the protocol types would meet. Also takes `subc-control` 0.26 and `subc-transport` 0.9, which moved for the same reason.
- `route.open` checks `role_versions` with `subc_protocol::session::validate_role_versions` before anything else. A malformed map is refused as terminal `invalid_request` with `detail.field = "role_versions"`, and the module never sees a bind. An empty map becomes no field. A well-formed map is forwarded unchanged on the module's `route.bind`.
- `route-role-versions/v1` is advertised in HELLO_ACK and `server.describe`.
- The route.open refusal counter gains the `invalid_request` key.

