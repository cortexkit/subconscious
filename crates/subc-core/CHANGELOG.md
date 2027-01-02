# Changelog

## 0.25.86

- On a computer at its limit, an update no longer ends in the middle because the service needed more than ten seconds for one answer. It waits up to a minute.
- `ck`, Setup and the doctor speak of your main computer, through which your computers stay in sync, and no longer of a message hub, a shared registry or shared lists. Two computers whose Fonsos and projects were changed separately are out of sync, and `ck hub join` shows the differences and syncs them again. Commands, codes and JSON members keep their names.
- When a join is refused because nobody knows where some Fonsos run, `ck hub join` names them and says which computer has to be on.
- A server without a screen can have a cloud backup now. `ck backup on` turns it on, or lets the computer into the backups that your account already has. `ck backup` shows whether it is on, when the last backup was made and how much of the limit is used, `ck backup now` makes one at once, and `ck backup off` pauses. Turning it on needs the newest Backup and Restore.
- On Windows and Linux, a link on a package's page on the Catalog's website opens that package's page in Alfonso (from Alfonso 0.8.0 on). A link only shows a page; it never installs anything. Uninstalling removes the registration.
- When this computer is its own main computer but is out of sync with an earlier state of itself, `ck hub join` can now show the differences and sync it again. The join stream also gives apps the identities of computers and parts involved, when known, alongside the existing sentences.

## 0.25.85

- When a second try at a partly finished update changes nothing, `ck upgrade` no longer says that every part still has its old version.
- If CortexKit can no longer confirm the file or folder whose settings you approved, it asks you to approve the change again.
- When shared lists that changed separately can't be joined yet, `ck hub join` names the computers that need an update first, or the parts on this computer that haven't paused their shared permissions, and says what to do. It gives those parts about 10 seconds before it shows the lists, so that nobody decides about every item for a join that is then refused.
- When permissions stay paused after such a join, `ck hub join` also says if a part on this computer is holding them up, not only which computers haven't reported.
- After such a join, `ck hub join` gives your computers about 20 seconds to report before it says that permissions stay paused. Until now it said so at once, even when the permissions counted again a second later.
- `ck hub join` and `ck hub join --resume-permissions` no longer list this computer by a number among the computers that haven't reported. If only this computer is missing, they say so.
- When joining two such lists is refused, `ck hub join` says that nothing was joined and why, for example that Connected Devices isn't ready yet. Until now it could say that it isn't clear whether the join has begun.
- The sentence that whoever adds a computer with a code may also approve for it comes in your language.
- When you update another computer from this one and its update can't begin, for example because its list of updates has changed meanwhile, that computer now reports that nothing was changed, not that its update failed.
- When you add this computer with a code, its last page says that it will also work with computers that you add later. The button there is called Continue, as the other computer says.

## 0.25.84

- `ck restore` says more clearly what it does and what went wrong: the part that failed, the parts that weren't tried because of it, the lost computer's name right above the question, and what you still have to do, in the second person. After a refusal that going on can't solve, it offers to take the restore back instead of `--continue`.
- `ck restore` says when it is waiting for Credential Vault to open, instead of blaming a part that needs the vault.
- `ck upgrade --undo` works after a restart of the computer, too. On a Mac it could refuse with "Store location changed since capture", because macOS numbers its volumes anew at a start.
- `ck doctor --fix` offers a part's own repair first. It offers to undo an update only if a part still fails afterwards, and not because of a part that says itself what else is wrong, such as a damaged database, a full disk or a locked vault. Until now it could take back a whole update because of a damaged database, and then the older program couldn't repair it.
- On a Linux computer without a desktop, or over SSH, a part's repair asks for your password in the terminal of `ck doctor --fix`. Until now such a repair was always refused there.
- `ck doctor --fix` says in plain sentences what happened to each repair and what you can do next.
- `ck hub move` and `ck hub join` no longer say that the other computer can't be reached when a part of CortexKit on this computer didn't answer. They show what Connected Devices says about it.
- When the service refuses a restore plan, `ck restore` names the part that doesn't fit, is missing or is too old, and says what to do.
- At the end of an update, `ck upgrade` gives a part that is only still waiting for another one up to a minute before it counts as worse. Model Catalog was reported after nearly every update, because it had just started again.
- The computer or phone with which you add a new computer by code may then also approve what the new computer asks for. If a device that isn't allowed to approve yet wants to update this computer, CortexKit asks here whether to allow the device.

## 0.25.83

- `ck upgrade` records which parts were healthy before the update so the service can spot failures that show up later.
- When Chat Bots is available, add it with `ck setup wernicke` or choose it in Setup so your Fonsos can answer in Slack, Discord and Telegram. It stays off unless you choose it.
- `ck restore` asks for the 24 words only once this computer is signed in, and says before that how long a sign-in takes without another device.
- On Linux, an update of Credential Vault no longer fails now and then with "authenticated module provenance does not match the placed executable". It did when the service hadn't seen the vault's program file at its start, for example right after the computer had started.
- On a Linux server, `ck config apply` can ask about a new entry in a settings file, such as one more provider in AI Model Routing. Until now it said that this computer can't ask about the change.
- After a restore that stopped halfway, this computer's own backup leaves out the parts that still wait for the lost computer's data. Until now a backup could mix two computers.
- On Windows and Linux, Alfonso can open again by itself after it closes, for example after a change of language. This needs the next Alfonso.
- When two of your computers have the same name, the command that `ck hub status` and `ck hub move` show names the right one by its fingerprint.

## 0.25.82

- On Windows, `ck app trust` and `ck app trusted` show a program's path as it is, without doubled backslashes.
- An app can give `ck restore` recovery words through a pipe, or tell it to go on without saved sign-ins and keys when an earlier key is needed.
- When `ck doctor --fix` brings a repaired part back, its health no longer counts crashes from before the repair.
- The service-started update worker follows the service's remote-update policy, including `routine_actions: prompt`. Older services still work with the worker's policy fallback.
- `ck upgrade` ignores invalid or far-future run journal names and removes them in clean-up.

## 0.25.81

- `ck restore` says when your account has a cloud backup before asking for the recovery words. It names parts that take time to answer, lists what you still need to do, and checks whether parts are ready after taking a restore back.
- `ck upgrade --undo` explains when the last update changed only Alfonso, before asking about an earlier update.
- CortexKit can install an approved update started from another computer, with a backup and without a terminal.
- `ck restore` shows a part's own reason when it refuses, and distinguishes removing the lost computer from changing this computer. The restore preview counts a Fonso only once, even if several parts hold it.
- The restore preview and start show the same ways to remove a computer that's still in the account. A named backup keeps its name after the computer leaves, and the preview shows a part's own reason if it can't say what would be lost.
- A local MCP server that takes a key from the Credential Vault now starts. The key was read as text, but the vault sends it as bytes. (#321)
- On Windows Server, `ck upgrade` in a Remote Desktop session comes to its end. Such a session has a temporary folder of its own, and the program that lets the message bus use its keys didn't find the running service from there.

## 0.25.80

- A new computer can join a main computer that it reaches only through a relay. `ck` gave up after ten seconds while the other computer was still reading what comes along.
- `ck doctor --fix` shows the part’s own repair updates and result when it sends them. A repair that keeps moving forward has up to two hours instead of ten minutes, so a large database can be rebuilt.
- Setup no longer warns at its end that the shared Fonsos and projects registry isn't on while it is still being turned on.
- On computers without Alfonso, `ck config status`, `ck doctor` and `ck upgrade` say what you can do in the terminal.
- `ck module status` shows the module's version when known and says when another release is waiting for its restart.
- `ck setup join` lets you make this your first computer if you signed in to an account with no other computers. A computer that is already in your account no longer offers to show a code, unless it was added with a code and still needs you to continue.
- Setup says when the other computer still needs to finish its setup. `ck hub status` distinguishes a computer with no message hub from one waiting for a hub move.
- `ck upgrade` names the step it is waiting for and says how long it has taken. It checks access to the message bus keys together instead of setting each permission again.
- After `ck upgrade` changed something, its record lists the parts that ran well before the update and don't at its end, when it can compare their health.
- The service lets Alfonso show the parts, health, memory and update status of each connected computer, without sharing local process or installation details.

## 0.25.79

- An update no longer waits three minutes and ends as unfinished while the computer that runs the message hub is switched off. It named the wrong fault, too: the message bus server had started.
- When you add a computer that was in another account, Setup waits for you to decide whether to bring its earlier chats, saved keys and permissions along.
- When Setup stops before its end, the installer says how this terminal finds `ck`, so the command that Setup names can be run.
- `ck config protect on|off`, `apply`, `approve-program` and `approvers start-anew` say that they wait for your answer on the computer's screen. They showed nothing until then.
- `ck setup join --continue --json` passes on each computer's `fingerprint`, and its sentence about the message hub tells two computers with the same name apart.
- A computer that was added with a code and restarted before "Continue" says so: `ck setup` and `ck stack status` name it under "Not finished yet", with the way to finish.
- Settings protection goes on by itself also where an older installer left a `$schema` line in the settings of Agent Foundational Toolkit or Context and Memory Manager.
- `ck hub status` tells two computers with the same name apart, too.
- Setup's page about search by meaning says what it installs without the words "embedding model" and "reranker".
- Where `ck setup` tells two computers with the same name apart, it writes "Studio · 1a2b3c4d", as Alfonso and `ck account` do.
- `ck setup` shows the code for adding a computer only while the account service takes such codes, and the sign-in otherwise. This needs `ck account` 0.1.13; older ones show the sign-in.
- `ck upgrade` updates the other parts before Model Runner and Third-Party Harnesses, which can take longer to restart. The plan shows the order of the update.
- The setup and update logs no longer repeat long replies while waiting. They show what changed and keep error messages in full.
- `ck hub status` says "can't tell which hub it uses" where it said "hub link unknown".
- `ck connect` (not offered yet) needs Third-Party Harnesses 0.1.12 or newer and looks at that before it changes anything. If that part still refuses your own chats, the sentence names it, and not the part that passed the refusal on.
- `ck connect` and the last page of Setup say what stayed in Magic Context's old database, and why: "1 memory stayed in Magic Context's old database, because its folder no longer exists." `ck connect --json` has the numbers in `left_behind`.
- `ck connect --report` also reads a report with more than 100 entries. It ended with an error after the first 100.
- Without Alfonso on the computer, the end of Setup names the terminal's way, for example `ck config protect on`, and no longer the app. That command doesn't send you to Alfonso there either.
- While `ck connect` and `ck disconnect` wait for an open app, they don't speak of Setup, name each app once, and show `opencode2 service stop` instead of a long path where that is the same program.
- A computer that knows of no other one is told how to make a recovery key, not how to bring one over from "your other computer".
- `ck hub join` no longer sends you to an update that doesn't exist yet when two computers changed their shared lists separately. It says that nothing is lost and that a coming version can put the lists together.
- The extension for your own Chrome gets its new version without a command from you, also if an earlier version put its folder there without a record, or if the folder was changed. CortexKit keeps that folder beside the new one. Until now, every update ended with "run `ck setup cerebellum`".

## 0.25.78

- On a new Linux computer, Alfonso's setup window gets the word to show the code for adding the computer only after an administrator allowed "Verify it's you". It came before, and the page said at once that nobody had confirmed.
- A search model that Setup has just installed no longer stands under "Next" on the last page.

## 0.25.77

- With a service on another release list, an update from Alfonso takes that list, too (Linux and Windows).
- A call that reaches a part just while it restarts is sent again. It ended with "may have run", although the part never saw it.
- The questions for adding a computer with a code are in your language. They were in English on every computer.

## 0.25.76

- After an update with Settings protection on, a settings file that changed can be approved in Alfonso again. Alfonso said that it couldn't show all of the change, and had no button for a yes, until something else was approved in a terminal or on a paired device.
- Setup's sentence about search by meaning on a computer without a graphics card is also right when you say no to it.
- `ck connect` (not offered yet): when Magic Context was switched off in your own chats, or only added memories there, the last page says that it stays so, and where to change it.

## 0.25.75

- Adding a computer to the ones you have is a scan. Setup, and `ck setup join`, show a code: point your phone's camera at it, or type its 12 digits in Alfonso on another computer, say yes there, and press "Go on" on the new computer once you've read whose account it is in. There's no browser, no list of computers and no second code, and "That's wrong: undo it" takes it back. "Sign in instead" is there if you have no device at hand. It needs a version of CortexKit account that can do it; until then everything is as before.
- If a computer that you add with a code is the first one in your account, Setup also sets up its message hub, as on every first computer. On a Linux server without a desktop, the password for "Verify it's you" is typed in the terminal in which Setup runs; if the server can't ask for it yet, Setup says which command helps.
- On Linux with a closed keyring, `ck upgrade` no longer ends with an error after everything is updated. It says how to open the keyring and finish.
- A new computer starts using your other computers' message hub by itself as soon as one of them can be reached. Until now you had to run `ck setup join` again. This is for a computer that has no Fonsos or projects of its own yet.
- For apps: Setup's stream says when the code page can start (`add_computer`), and `ck setup join --continue --json` does what comes after the person's "Continue".

## 0.25.74

- On Linux, `ck upgrade` updates everything, Alfonso too, when the desktop logs in by itself and its keyring is closed. It stopped halfway at "Allow the message bus to use its keys". Now it goes on and says how to open the keyring and finish.
- When this computer is paired with another one but the two don't use one message hub yet, Setup and `ck upgrade` point to `ck setup join`. They pointed to a command that makes this computer a hub of its own.
- On Windows Server, `ck` works over Remote Desktop. It said that the CortexKit service isn't answering, because such a session has a temporary folder of its own.
- On Windows without PowerShell 7, Setup says that CortexKit can't keep your Fonsos' commands within their limits. It said that they can't run commands at all, which is no longer so.
- On Windows, a script that reads the output of `ck upgrade` goes on when the update is done. It used to wait until somebody quit the CortexKit menu, if the update had started the menu again.
- On a Windows account without a password, turning Settings protection on or off says that the account needs a password. It said that another question had perhaps taken its place.
- Setup and `ck connect` can use the Local AI Engine for search by meaning on a computer without a usable graphics card. They download just the search model and run it on the processor.
- Setup and `ck upgrade` stop waiting when the CortexKit service keeps ending. If the service wrote an error during this start, they show it.
- `ck upgrade --last` shows when the update started in this computer's time. Use `--verbose` or `--json` to see its run ID.
- `ck doctor` lists a refused value in your settings file once, even when many projects use it.
- The Setup preview says why it leaves an installed part as it is. It no longer asks you to install that part again.
- While Setup waits for a pairing, it says to start it on the other computer, too, and that both have two minutes to answer.
- In test builds that offer `ck restore`, the terminal asks for an earlier recovery key when the sign-ins and keys in the backup open only with that one. If you don't have it, you can go on without them.
- In test builds that offer `ck connect`, `ck upgrade` and `ck upgrade --undo` tell you which of your connected apps, OpenCode or Pi, is still open and has to be started again to use the other version of the plugin.
- On Windows, the CortexKit menu, its dots and its questions are sharp on a display with a scale above 100 %. Their letters were blurred.

## 0.25.73

- On a Mac, Alfonso's page Computer permissions goes on working after somebody has touched Browser and Computer Use in Finder or in System Settings. It said "CortexKit couldn't verify Browser and Computer Use on this Mac" until the part had restarted.
- On Ubuntu and other Linux systems with GNOME, the CortexKit menu's icon is white. It was black on the black top bar.
- `ck setup` counts every part in the plan, so the number above the list agrees with the rows below it.
- On Linux, Setup and `ck auth` work when you became the user with `su` or `sudo`. Setup installed some parts and then said that the Credential Vault couldn't be reached.
- On a Mac, Alfonso is in the Applications folder, where every other app is. An update moves an Alfonso that is in the Applications folder of your home folder, and your Dock icon stays. If macOS needs an administrator's password for that and you don't have one, Alfonso stays in your home folder.
- After Setup or an update has installed Alfonso, `ck` says how to open it.
- When a part has a problem and names it only by its code, `ck health` and `ck doctor` say in words what is wrong. They showed only “Working, with a problem”.
- With Settings protection on, `ck safety set` and Setup can set the level for the other modules when one refuses it or has a broken settings file. They say which module is left out.
- When an update fails and a part is still off afterwards, `ck upgrade` and Alfonso now name that part and say what helps, in most cases a restart of CortexKit. Until now you only read that the update failed.
- `ck doctor` tells you to run `ck stack restart` when a part is stuck and can't start again by itself. For a part that runs but doesn't work, it suggests `ck module restart`. It used to suggest a command that only shows a table.
- `ck doctor` names every part as you know it, for example Message Bus. The internal name stands in `ck doctor --verbose`.
- `ck stack stop`, `start` and `restart` say that they wait for your answer on the computer's screen. Over a remote login, or with the screen locked, they seemed to hang.
- If a part can't be installed, Setup now installs the other parts and tells you which one to try again. It still stops when CortexKit, the Credential Vault, or the Message Bus can't be installed.
- When Setup was interrupted and you start it again, the size it announces leaves out what is already downloaded.
- `ck upgrade` now updates the Chrome extension for Browser and Computer Use and registers it with Chrome. It also repairs a missing or outdated extension when the program is already current. If Chrome needs your attention, the rest of the update still finishes.
- In test builds that offer `ck restore`, the terminal asks for your recovery key as soon as the restore stops for it. You no longer have to run `ck restore --continue` just to answer.
- The restore preview tells you when a backup can't bring back your saved sign-ins and keys because it has no recovery entry for them.
- `ck restore --status` shows where a restore is without changing it.
- When a part has nothing to bring back, the restore says only what still needs your attention.

## 0.25.72

- Setup leaves an entry in your settings file as it is when it starts CortexKit's own program for a part that is installed. An entry that somebody had written before Setup existed kept every other part from being installed, Alfonso too. Where Setup has to refuse an entry, it names the file and says what to do.
- On a Mac, an update no longer fails when a part ends in the moment in which the service looks at it. Rarely, the service missed that the old message bus, or another part, had ended, and waited for it forever. The update then put the old versions back, and the part stayed off until CortexKit was restarted.
- `ck upgrade` works when you start it right after the computer has started. If it was quicker than CortexKit's service, it put every part back to its old version and said that the new version didn't work here.

## 0.25.71

- On Ubuntu, "Open browser" and links in Alfonso open your browser. They did nothing, or opened the page in the text editor, because the service that starts Alfonso didn't tell it where Snap and Flatpak apps are.
- On a Mac, Setup goes on when Google Chrome is installed but was never opened. It used to stop there, with 3 of 22 parts installed. Now it says that a Fonso can use your own Chrome once you've opened it and run `ck setup cerebellum`. The same goes for every other failed registration with Chrome.
- `ck doctor | head` ends quietly. It used to report that it couldn't print its report.
- When Connected Devices refuses `ck hub join`, `ck` says why, for example that archived Fonsos have to be restored first. Until now it only said that the change was refused.
- When you run Setup again in a terminal, it lists what's still open and what Setup will change. It counts the parts that are already up to date instead of listing them.
- `ck doctor` also leaves out "If this continues, run `ck doctor`" from a part's own message.

## 0.25.70

- On Linux, the color that you pick for Alfonso's icon also shows in the dock, the next time you open Alfonso.
- In test builds that offer `ck restore`: the list of backups says which computer was removed from the backup.
- If `ck upgrade` only refreshes the release list, it no longer records an update. You can still undo the previous update.
- On a Mac, `ck` shows how to sign a module's unsigned program when Settings protection stops it from starting.
- When you run Setup again on a computer that is already joined to others, it no longer asks whether this is your first computer.
- `ck doctor` asks every part how it is right now. A part that got into trouble shortly after its start was still counted as fine for up to half a minute.
- `ck upgrade --undo` and the `ck stack` commands wait when CortexKit is just clearing away old copies. They used to refuse at once, naming a command that nobody had typed.
- On Windows, `ck upgrade` deletes the old `ck.exe` that the update before had to leave behind. Until now each one stayed, about 50 MB per update, and `ck upgrade --check` spoke of leftovers.
- If you stopped Setup before it was finished, `ck upgrade` tells you to run Setup. It used to ask you to move `ck` away.
- If you run a downloaded copy of `ck` and the command itself isn't installed, `ck upgrade` and `ck doctor` show the command that installs it.
- On Windows, a "Verify it's you" question that ran out, or that you answered on another device, no longer keeps CortexKit from asking the next one.
- Taking an update back shows its count of files on one line. It used to print a line for each file.
- If you close the window during `ck upgrade`, CortexKit puts the interrupted change in order and runs again without finishing the update for you.
- On Windows and Linux, opening Alfonso from the menu installs a waiting version before starting the app, even if the computer shut down with Alfonso open.
- `ck upgrade --check` and `ck upgrade` say when a new Alfonso is ready and will be installed as soon as you close it.

## 0.25.69

- When an update repairs a part that kept crashing, `ck` says so. It used to call the part failing for up to fifteen minutes more, and asked you to run Setup again for the Message Bus after a repaired Credential Vault.
- On Linux, restarting the computer gives CortexKit time to finish. On Ubuntu it used to be cut off after 5 seconds.
- `ck config approvers allow` can ask you in the terminal on a server without a screen. It reports an error if you say no or nobody can be asked.
- `ck config approvers start-anew` empties the list of devices that may approve here after Connected Devices gave this computer a new identity. It asks whether it's you in the terminal, so it also works on a server without a screen.
- Connected Devices hears about a changed list of approving devices when it names `approver.changed/v1` in its hello's `control_ops`. The documented way, in the manifest, was refused at every start, so nobody could receive the notice.
- `ck config approvers` accepts `--json` and is in `ck config --help`. Until now it was refused as an unknown option.
- `ck upgrade --backup` shows how much of the backup is saved and which part is being copied. It prints the size and time when the backup is ready.
- On a Mac, a part with a very large database works at once after an update. With 0.25.68 it could stand still for up to a minute after it had started.
- If somebody changed the CortexKit service definition, `ck upgrade` names the file and stops before asking for approval or downloading update files.
- If a new `ck` can update an installed part that this one didn't recognize, `ck upgrade` names the part and tells you to run the update again.
- When you run Setup again in a terminal, it asks once whether to continue. What is still open stands under its heading, above the list of parts.
- Setup no longer says that settings were written when nobody answered its question. It only names your settings file.
- `ck doctor` says how many parts have no health report yet. For half a minute after a start it counted a part with a damaged database as fine.
- Setup waits for a part that is still opening its data. On a new computer it could say that Model Catalog has a problem because it was starting.
- `ck doctor` also shows a damaged database, a full disk and a wrong setting while your vault is locked. It left them out for every part that needs the vault, and said that all parts are fine.
- `ck doctor` no longer sends you to `ck doctor` when a part's own message does.
- When Setup can't fetch the recovery key from your other computer, its next question says why, and you can try again. The full screen used to hide the reason.
- On a computer that another one replaced, or a copy, `ck health` says why the parts are stopped. It used to say that each was switched off and how to start it, which can't work there.
- `ck config protect off` says when it couldn't ask you, instead of sending you to Alfonso for "more than one change".

## 0.25.68

- Setup keeps an optional part installed if it won't start or reports a problem. It goes on with the other parts and names the problem at the end, including when you run Setup again. The service, Credential Vault, and Message Bus still have to work.
- `ck upgrade` keeps an update when a part reports database damage that was already there. It repeats the part's advice. When a backup is requested, undo can put a damaged database and its logs back exactly as they were.
- With Settings protection on, Setup leaves someone else's waiting settings changes alone when it has none of its own to approve. When one approval would cover both, Setup lists the other changes before asking.
- Setup turns Settings protection on again on a new Mac. On some new Macs it stayed off without a word since 0.25.60. The next update turns it on where it's missing, except where somebody turned it off.
- On a computer that starts slowly, Setup waits until the shared list of Fonsos and projects is on. It used to say that the list wasn't on yet and left Settings protection off until the next update.
- With Settings protection on, `ck setup` works again after an update. It took the service's note that a new version had looked at the approved settings for somebody else's waiting change and stopped, with advice that led nowhere. `ck config plan` now says that nothing waits then.
- Setup checks whether Alfonso can be opened before it keeps the installed app. It repairs an app that no longer passes that check and names any parts it did not finish, instead of counting them as installed and healthy.
- `ck upgrade --backup` starts a part again before checking its new database backup, so a large database keeps the part stopped for much less time. If the check fails, the update says what undo can still restore.
- On Linux, `ck doctor` says when this computer can't ask "Verify it's you" and shows what to run. The JSON report now names a missing password `account.password_missing` instead of `service.operator_prompt`.
- `ck upgrade` no longer says a part won't update just because it can't tell whether the service has a current release list. The service still checks the list before replacing anything.
- Update checks include dated Markdown release notes across skipped versions. Use `ck upgrade --check --changes` to read them in the terminal.
- `ck upgrade` finishes faster on a computer with much data: it no longer opens the folder of every single chat and job to look for format floors.
- While an update waits for a part, the terminal says that only the current steps have to end, not whole tasks.
- `ck doctor` shows what a module says about a serious problem beyond its one sentence: a longer explanation and the commands it suggests, for example how to start again after a database is damaged. For smaller problems, `--verbose` shows them. `ck` doesn't run these commands. The JSON report and the stream have them as `detail` and `commands`.

## 0.25.67

- `ck hub join` lets you review and rejoin shared lists that split from your main computer's. It keeps a copy of the old list and leaves permissions paused while other computers report. Use `ck hub join --resume-permissions` to review the risk and resume sooner on this computer.
- If this shell cannot open the Credential Vault on a Mac, `ck upgrade` stops before replacing anything and tells you where to run it.
- After a partly completed update, a retry that only finishes setup still offers undo for the parts installed in the first run, while their backup is available. If the retry makes a separate backup, undo covers that run first.
- `ck upgrade --check` and `ck app open` can fetch a fresh signed release list when the kept copy is damaged.
- As soon as the Credential Vault offers it, Setup can bring over your recovery key without typing the 24 words or finding the file. Verify it's you here, then approve on a device you use with your other computer.
- If CortexKit's download server cannot supply an install or update file, Setup can try GitHub instead.
- `ck config approvers` shows which devices can approve on this computer and lets you allow or remove them.
- **For modules:** a module can keep the person's settings in `<module id>.module.jsonc`, where a plugin of the same name reads `<module id>.jsonc` in a form of its own.
- `ck mcp` lists outside apps and the tool groups you can replace. Use `ck mcp replace` to switch groups to CortexKit's tools and `ck mcp give-back` to switch back. `ck doctor` reports when the app's settings and the gateway's settings disagree.
- `ck upgrade --undo` no longer puts back unchanged settings or names them as part of the update. If only Alfonso was downloaded, undo removes the waiting version without restarting CortexKit.
- After undoing an update, `ck upgrade --undo` tells you if Alfonso's new version stayed installed or its waiting download was removed.
- `ck doctor` no longer says "exited without a report" about the MCP Gateway or the Message Bus if the settings folder or the data folder is a link, for example into your dotfiles or to another disk (issue #281).
- When you approve a change that lets a program run, the system's question names the program. Until now it spoke of settings only.

## 0.25.66

- **Remote Builds is optional.** Add it with `ck setup motor`, or select it in `ck setup --choose`. It needs a CortexKit account with access to the build servers.
- CortexKit's own programs come for Intel Macs, too. A whole installation there has to wait until every part has an Intel download; until then Setup names the missing parts and changes nothing.
- After a start or an update, a part that reads its keys from the vault gets them at the first try. Until now one could be refused and stay without its keys until it was restarted.
- If `ck upgrade` can't replace the service, `ck` and Alfonso no longer say CortexKit is updated. The update check explains when Setup didn't install the service and refuses before downloading the update.
- An update can be stopped with `ck upgrade --stop` until it changes something; Alfonso shows a button for it with one of its next versions.
- If a join is still waiting or was refused, `ck hub join --cancel` can bring back this computer's own message hub.
- CortexKit's own programs have a new icon, the coloured brain on night blue: in System Settings, in macOS's questions, and in Windows' Task Manager. Until now "Subconscious" had none, and the menu bar app a blurry one.
- Connected Devices can check which devices may approve settings on this computer and learn when a device is allowed or refused.
- When Settings protection kept an update from being installed, `ck upgrade --undo` no longer offers to undo "message bus" and restarts everything for nothing. It goes to the update before that one.
- `ck upgrade` and `ck upgrade --undo` leave a module's data alone unless CortexKit can confirm that the programs that used its old data have ended. An ordinary update that keeps the same store formats leaves those programs running. To ask for the check directly, use `ck module stop <id> --for-update --end-helpers`.
- During an update or restart, `ck` says what a part of CortexKit is finishing and how long it may take. In a terminal, press **R** to restart it now instead of waiting. An unfinished answer starts again from the beginning.
- `ck module logs` and the reports of `ck doctor` skip the zero bytes that a power cut leaves in a log.
- Through the MCP gateway, Claude Code, Codex and Cursor get only those of CortexKit's code tools that they don't have themselves, once Agent Foundational Toolkit says which those are. A tool that you switch on in the gateway's settings stays on.
- `ck upgrade` ends as soon as the update is done. With a large Agent Foundational Toolkit, it went on looking through the command output of all chats for minutes after "Done".
- Module authors: the TypeScript client finds the service's connection file by itself.
- On a Mac, Alfonso's page "Computer permissions" keeps its content after you grant a permission. It could say that nothing needs one, until Alfonso was started again.
- Alfonso's Updates page shows every part's name. Context and Memory Manager stood there as "mc".

## 0.25.65

- Alfonso Setup installs CortexKit on a computer that already has our plugins for OpenCode or Pi, such as Magic Context. Those keep their data in CortexKit's folder. Setup ended there with "Setup couldn't save its files on this computer" or "CortexKit's folder on this computer holds files that Setup doesn't know". It now leaves the plugins' folders alone, and closes CortexKit's folder for other people who use the same computer. The installer for the terminal didn't have this problem.

## 0.25.64

- One setting in your settings file that a version doesn't know no longer stops that part of CortexKit. It starts and uses all other settings, for example after `ck upgrade --undo`. `ck config status` and `ck doctor` name the setting that isn't used. A new edit with an unknown setting is still refused.
- On Windows, CortexKit no longer runs with a lower priority than your other programs. Windows starts the service that way by default, and all parts of CortexKit inherited it, for the processor, the disk and memory. Starts, Setup and commands took longer than needed, and on a busy computer the service could stand still for a minute.
- On a Mac, macOS no longer slows the service down as it does with programs in the background. After this update it takes effect with the next start of your computer.
- The service and the parts that it starts may keep more files and connections open on every Mac.
- If another program takes the ports that Setup picked for the message bus, Setup tries other ports, also when you run it again. If the bus still can't start, the summary names the message bus instead of the next part, and `ck doctor` says which program uses the port.
- `ck module list` stops calling a module failing as soon as it replies again. After a busy start it went on saying "no replies" for two minutes.
- `ck upgrade | head`, or any other command whose reader stops early, goes on to its end. Until now `ck` ended at that point, also in the middle of an update or of Setup.
- `ck` waits up to 20 seconds for a busy service, instead of two, and says so. On a small Windows computer, a second Setup right after the first one could stop with "This part could not be installed", because the service was starting all its modules.
- An update in Alfonso is no longer refused with "There is a newer version now" only because another part, which isn't in your update, was published in the meantime.
- `ck hub move` back to a computer that was the hub before works. Until now its hub never started, all computers stayed on "waiting for the new hub", and nothing said why. `ck hub status` now shows the reason when a hub can't start.

## 0.25.63

- `ck machine use-again` is refused for now, and `ck machine` no longer offers it. On a computer that another one had replaced, it deleted the Fonsos and their chats. If you chose it in an earlier version and haven't signed in yet, the update takes the choice back. Go on using the computer that you chose with `ck machine replaces-old`.

## 0.25.62

- After a power cut, your message hub still has everything that it confirmed to your other computers. It could lose the last two minutes: a permission you had just taken back could go on counting on another computer, or no computer watched GitHub any more. On every computer, a power cut now costs at most the last second of messages between CortexKit's parts.
- The service tells Connected Devices when a device's presence answer did not count, so it can tell the person who answered.
- With Settings protection on, the service no longer keeps a processor core busy for minutes after a start or an update. That was worst on Windows.
- If Setup or an update stops, the next run reuses the downloads that were verified and could be kept on disk.
- Setup downloads up to four files at once when there is enough room to unpack them before installing the parts in order.
- In the CortexKit menu, a dot in front of each module's name shows how it is: green is running, yellow is starting, stopping or has a problem, red isn't working, and a grey ring is off. The first line says how many modules have a problem.
- On a Linux computer without a screen, joining a message hub right after pairing asks for the password in the terminal. Until now the join stopped there, saying that nobody could be asked.
- On Windows and Linux, the question "Verify it's you" begins with a capital letter.
- `ck hub move` lets Connected Devices do the whole move in one step when both parts know how. A hub that was changed in the meantime is then never overwritten.

## 0.25.61

- `ck upgrade` downloads up to four files at once when there is room, and goes back to one at a time if the network won't allow several connections. With Settings protection on, Setup does the same.
- On a computer that was set up before core 0.25.47, an update lets Model Runner and Third-Party Harnesses open each other's chats, so a Fonso can move between them.
- Setup on a new computer no longer says "CortexKit is installed. Still open: Setup was cut off before it finished" when the install command has just started it.
- If Setup leaves out a part that still has data on this computer, it says why and shows the command to install that part.
- When Setup finds a Service Connections catalog it did not install, it keeps that catalog beside the new one. If you replaced `ck` by hand, the installer names the file to move aside before you retry.
- When you add a part to an installed CortexKit, Setup asks about that part and work you have not finished.
- Setup does not offer to join a message hub until the message bus is set up. `ck hub join` says what it is waiting for if the bus takes more than five seconds to answer.
- Setup puts the prompt to press Enter on its own terminal line after a command fails.
- Setup and `ck hub join` no longer report an error when this computer already uses the message hub.
- On Linux, undoing an update restarts the previous CortexKit menu if it was open. Updating or undoing from a terminal can restart the menu in the desktop session you are signed in to.
- On Windows `ck` no longer reports that the service isn't there when another program connects at the same moment.
- `ck config status` says when approval keys are waiting. The service asks before trusting a waiting key and no longer accepts a yes with a missing or wrong proof from an up-to-date Connected Devices.

## 0.25.60

- `ck config status --json` counts the keys that can approve on this computer and those still waiting. The service logs missing or wrong signatures on approvals without refusing them yet.
- Paid requests for chat summaries can count toward the same spending limits as the chat itself.
- When `ck setup --uninstall` removes `ck`, it also removes the PATH entry CortexKit added. It leaves shell settings you changed alone and names the file.
- With Settings protection on, the parts of an update are recorded together instead of one by one. A second Setup or a card that is open during an update has to start over less often.
- When a download's certificate is out of date or not yet valid, Setup, `ck upgrade`, and the update check show this computer's time and ask you to check its clock.

## 0.25.59

- For module authors: subc-protocol 0.40.24 and subc-client-rs 0.52.42 have the types and calls with which Connected Devices tells the service which phones and computers may sign an approval for this computer.

## 0.25.58

- **On Windows, updating from Alfonso works.** When CortexKit had opened Alfonso, the update ended at once and said to check the network. `ck` didn't find Windows PowerShell, which downloads the updates. If a download program really doesn't start, the message says so now.
- When Settings protection can't go on because CortexKit's own parts have old entries, the message says to run `ck upgrade`. It named the parts by their internal names and told you to edit a file.
- With Settings protection on, the CortexKit service needs less than half the memory it took before.
- After `ck machine use-again` on a computer that shares the other computer's key, ask for account sign-in before the rest of CortexKit runs. `ck hub join` waits for the message bus to come up after sign-in.
- Updates can still repair a computer that needs sign-in. They leave the held parts stopped and do not try to set up the message bus.
- **After `ck upgrade` on a copied computer, every part starts once you have said which computer counts.** Browser and Computer Use and Local MCP Servers stayed stopped, and `ck machine` waited two minutes for them. `ck upgrade` also no longer says "restarted" of Local MCP Servers when it is stopped.
- On a copied computer, `ck auth`, `ck callosum` and the other parts' commands say first that nothing runs there and why. `ck doctor` leaves out what the stopped parts' own checks advise. `ck machine undecide` says so when there was no choice to take back.
- When two of your computers have the same name, Setup puts the start of the fingerprint beside it wherever it names one of them.
- When several parts ask the service for a newer list of signing keys at the same moment, each gets the answer. On a slow disk, some heard that the refresh had failed.
- When you run `ck setup` again, the first page says what's still open and what will be updated. The summary still reminds you if you need to unlock your vault after a restart, and counts the same parts as the first Setup.
- In a terminal, Setup says at its end when nobody is signed in to a CortexKit account, which a phone and other computers need.
- After you install from the downloaded Alfonso Setup app, new terminal windows can find `ck`.
- `ck uninstall` says which command removes CortexKit: `ck setup --uninstall`.
- When CortexKit's settings change while `ck setup` is running, Setup tries the same change again. If it can't go on, it says to run `ck setup` again instead of saying the plan is stale or counting parts it hasn't checked.
- `ck doctor` gives the installation more time to answer. If checking it or the disk still takes too long, Doctor says to try again, without counting it as a problem.
- Before `ck setup --uninstall` removes anything, it says what stays. The summary lists the folders you can delete to remove your data too, and names apps it kept because they changed. On a Mac, uninstall also removes the CortexKit menu's login job.
- On Windows, `ck restore` waits briefly if it cannot read the file that says whether a part has taken over the backup's data. It no longer puts the old files back just because Windows held the status file for a moment.

## 0.25.57

- `ck machine replaces-old` keeps your choice when the computer's password store is locked, as it is on a Linux computer that signs you in without a password. It says how to unlock it. It gave up and asked for the recovery key.
- `ck upgrade` on a copied computer that waits for your answer no longer advises to run `ck setup` or `ck doctor` for the Credential Vault. Nothing runs there on purpose, and `ck machine` shows what to do.

## 0.25.56

- Setup stops downloading the same version of Local AI Engine after finding no graphics hardware it can use. You can still ask Setup to try again.
- If you decline `ck config apply`, the card for that change goes away on your devices. The files are left as they are, and you can still apply or revert the change.
- `ck` uses CortexKit's signed list of signing keys to check which releases are genuine, so it can keep updating when a key is replaced.
- In a short terminal window, Setup's questions show every choice.
- Names, folders and settings with letters outside English are readable in `ck`'s lists and questions. "Jörg Müller" was shown as `J\xc3\xb6rg M\xc3\xbcller`.
- `ck config apply`, `ck config status` and `ck config plan` no longer send you to a paired phone for a change that never gets a card: one of `subc.jsonc`, of a program, or of a project's settings that no Fonso made. They name what does help.
- On a Linux computer with several administrators, Setup says to choose your own name when the window for the administrator's password names somebody else.
- On a Mac, the installer no longer prints "Saving session…" at its end.
- If Settings protection is still off and Setup can turn it on, `ck stack status` says so. This can happen when the computer restarts before Setup finishes.
- **On a computer without a phone or a second computer, a Fonso's settings change shows up in Alfonso.** It waited, and nobody told you.
- **With Settings protection on, you can approve a setting that restarts its part with `ck config apply`,** such as the number of undo steps. It said "This computer can't ask you about this change", and on a server without a phone nothing else could approve it. `ck config plan` says such a change in words, too, and calls every setting by its title.
- In test builds that offer `ck restore`: a service that can't read its record of restores no longer keeps Setup and `ck upgrade` from repairing it, as long as no part is half restored.
- In test builds that offer `ck restore`: a CortexKit part is refused until the first version that restores safely is known, and Browser and Computer Use needs 0.3.0. A copied part finds this computer's earlier data again.
- In test builds that offer `ck restore`, use the service's confirmed source computer and account facts. Wait briefly if Connected Devices hasn't reported the list yet.

## 0.25.55

- **After Migration Assistant or a clone, CortexKit asks which computer counts.** Nothing runs on the new computer until you have said so. `ck machine` shows the choices, and every command says so in its first line. `ck machine replaces-old` lets this computer replace the old one: it asks whether it's you, checks that your saved keys open here, helps with your recovery key or the vault's password if they don't, and only then starts CortexKit's parts. If it is cut off, run it again. `ck machine undecide` takes back a choice that isn't finished. Don't use CortexKit on the old computer again after that. A copy is noticed only if CortexKit ran on the old computer in this version or a later one.
- When another computer took this one's place, `ck machine use-again` takes it back.
- Keeping both computers comes with a later version. Until then, a copied computer can wait: nothing runs on it, and the old one goes on as before.
- `ck doctor` reports a copied or replaced computer as one finding, no longer each stopped part. `ck setup` and `ck upgrade --undo` change nothing there. Updates, `ck setup --uninstall` and the setup of "Verify it's you" stay possible.
- **Setup offers a speech model for voice messages.** It should have done so since 0.25.49, but it didn't recognise the setting of Voice and Media 0.1.1 and later, and never asked.
- `ck config plan` names a changed setting once, no longer again for every project that only takes the new value over.
- `ck upgrade --undo` tells you to unpair a device again only when the data of Connected Devices goes back, and speaks of permissions only for parts that keep some, or that it knows nothing about.
- `ck machine adopt` no longer makes this computer look like a copy at the next start. Even with CortexKit stopped, it won't change the id on a copied or replaced computer. Uninstall won't tell you to remove the other computer from your account.
- For apps: `ck machine replaces-old --json --stream` goes through the same steps and takes the recovery key or the password on its standard input. `ck --json machine` says which choices there are and which ones this version can carry out.
- **CortexKit can withdraw a signing key without a new version of every program.** The service keeps the signed list of the keys that count, asks `cortexkit.io` for a newer one with every check for updates, and gives it to the programs that check signatures. While Third-Party Harnesses 0.1.0 is installed, it waits with that: update the module with `ck upgrade`.

## 0.25.54

- **When a Fonso or another program changes a settings file, you get a card:** in Alfonso on this computer, on your phone, and on your other computers. One card holds everything that waits, about half a minute after the last change. The change never had an effect without your yes, but until now nobody told you that it waits.
- `ck config status` no longer names a part whose update needs nothing from you.
- Linux: an update keeps its downloads on the disk. Where `/tmp` is in memory, as on Ubuntu 26.04 and Fedora, a large update failed on a computer with 4 GB of memory, with the advice to check the network connection.
- When there isn't enough room for an update's download, `ck upgrade` says that.
- `ck setup --stream --bootstrap-desktop` says how far the first download is, with `download` lines before `start`. An app can show that instead of a page that stands still.
- A computer that already has a Fonso joins your other computers' hub without stopping halfway. `ck hub join` and Alfonso ended with "CortexKit couldn't read what comes along" while the lists were still being copied.
- "Verify it's you" asks in plainer words: "Stop Usage Limits? It won't run until somebody starts it." instead of "Stop module insula". It names who asked in a sentence of its own.

## 0.25.53

- **Alfonso Setup works with a slow internet connection.** It gave its first download 30 seconds. With less than about 5 megabits per second it ended with "CortexKit couldn't be downloaded", and trying again ended the same way. Now it goes on for as long as something arrives, and starts again by itself when the connection breaks off or stands still for a minute.

## 0.25.52

- Apps can offer “Check now” for one part with `ck doctor --full --json --stream --module <id>`. The stream shows progress and asks before stopping the part, then reports whether it started again. Close stdin to cancel the check without leaving the part stopped.
- Setup and Doctor tell apps which setting, port, or folder needs attention, or which parts an update was for and when it ran, so the app can explain it in your language. An unusable proxy setting is named, too.
- `ck safety set` lists what it changes with the settings' names in words. `ck safety` right after it names each part that hasn't taken over the new settings yet once, no longer every one of its settings.
- `ck setup` and `ck upgrade` work in a shell that has a `PYTHON…` variable, `BUN_INSTALL` or `NODE_OPTIONS`. CortexKit's script runners refuse these variables, and Setup installed nothing.
- When Settings protection went on after an update, often as its last step, `ck upgrade --undo` says how to go back: turn protection off first. It gave a reason that didn't help.
- `ck upgrade --undo` asks in plain words: "Undo the update of Automations at 10:24 and restart CortexKit?"
- When the check that a review in Alfonso asks for hangs on this computer, your phone and other computers can still answer the next question.
- `ck module list` and `ck module status` no longer call a part failing for two minutes after it has become ready, for example after you unlock the vault.
- An update that starts right after the CortexKit service itself waits a moment and then keeps your chats running. It could end in a full restart.
- When a part answers again after it was stuck, a second program that opens it at the same moment is no longer refused.
- `ck upgrade` asks you to run `ck setup` for the Chrome extension only after an update that brought a new Browser and Computer Use.
- If you build your own modules, `ck config approve-program <module>` shows what changed, asks for approval at this computer, and tells you whether the module starts.
- `ck config status`, `ck doctor`, and updates now point to ways you can act on waiting settings instead of sending you to a page that doesn't show them.
- `ck config apply` can ask about your own settings file even when projects inherit the same change. A project that overrides that setting keeps its own value.
- `ck config apply` can ask at this computer when a change to one project's settings file fits in a single question. Until now you needed the Alfonso desktop app or a paired phone, even to approve one setting.

## 0.25.51

- With Settings protection on, `ck safety set` asks "Verify it's you" in a terminal and then changes the level. It ended with "This computer can't ask you about this change", so without Alfonso and without a paired phone nobody could change the level. The page of Setup that chooses the model for speech had the same fault on a computer with projects.
- A settings change that `ck config apply` asks about can be allowed from your phone and your other computers, too. The first answer counts, and the other questions go away. Changing programs, turning Settings protection on or off, and the settings of Connected Devices still ask only on this computer.
- Linux: starting from the beginning after a forgotten vault password, and removing a waiting app, no longer stop with "These programs still run" because of a program that had just ended.
- When "Verify it's you" hangs on this computer, your phone and other computers can still answer the next question, and this computer asks again as soon as the old window is really gone.
- The password question for a settings change made in Alfonso says "requested by Alfonso". On Linux it said "requested by a program that CortexKit can't identify".
- Windows: "Verify it's you" takes the keyboard when it opens. It stood in front, but a PIN or an Enter went to the program used before: with a message half written in Alfonso, Enter sent it.
- `ck upgrade --undo` ends with the number of files that are as they were before the update, no longer with a line for each, and shows Windows paths without `\\?\` in front. `--json` names every file, as before.
- `ck upgrade --undo`, `ck stack start` and `ck stack restart` end 15 seconds after only parts are left that work and have something to say, for example that something waits for your approval. They waited two minutes for such a part.
- `ck upgrade --undo` says what goes away before it begins, and asks at a terminal, also at the standard safety level. Until now that text only stood in the question that a stricter level asks. It says that the replaced files stay in a folder, and that running work is interrupted if the service can't hand over to the earlier version. It also says that removed permissions *may* count again: one that your other computers know stays removed. And it warns that a message or job that was waiting at the update can go out a second time when a part's data goes back.
- Settings protection goes on by itself at the end of a setup that runs without a terminal, too, for example one that another program starts. The service refused it there, because it couldn't see a person. And a setup that chose the safety level just before no longer gives up because modules still take it in.
- Windows on an Arm processor: the install line run from a program that Windows only emulates, for example Git Bash, and the Alfonso Setup for x64 install the Arm programs now. They installed the x64 ones, which run emulated, and Automations didn't start there. To exchange an x64 installation, remove it with `ck setup --uninstall`, which keeps your data, and install again from a PowerShell window.
- cortexkit.io gives out the install script also while GitHub can't be reached. The line ended with "install script temporarily unavailable".
- `ck config plan` says when a value stays as it is and is only written down now, or no longer written down. It said "15000 becomes 15000". The part that runs local MCP servers has a plain name there, too: Local MCP Servers.
- `ck config apply` and `ck config revert` take a plan's digest also without its `sha256:` in front. Until now they answered with the whole help text.
- `ck doctor` and `ck config status` no longer say that one change waits for approval when nothing does. It stood there on every computer where a safety level was chosen in Setup and Settings protection was on.
- The Alfonso Setup app can install CortexKit again. It said that the download arrived damaged, because its `ck` accepted only an archive without license texts. The install line and updates weren't affected.
- While Setup downloads a part, the Alfonso app shows how much of it has arrived. It stood at 0 until the part was complete.
- `ck doctor` says when CortexKit's programs for x64 are installed on a Windows computer with an Arm processor, where some parts don't work that way, and how to exchange them.
- `ck upgrade --undo`: when a part's data goes back, the text says that permissions you gave since then may be missing, too, and no longer only that removed ones may count again.
- `ck upgrade --undo` works for Agent Foundational Toolkit and other parts also on a computer whose CortexKit began with version 0.24.99. It said that the previous version can't read the saved data. It counts for each update that brings this version of `ck`, or comes after it.
- For apps and scripts: the reports of `ck setup`, `ck upgrade`, `ck doctor`, `ck hub`, `ck stack` and `ck app` also say what went wrong as facts (`causes`), so that an app can say it in the person's language. Texts, codes and exit codes stay as they were. `ck-subc --causes` and `ck --causes` print the lists; both are also files of the release. A report that you prepare for sharing leaves the values out.

## 0.25.50

- **On Linux, added local MCP servers start again.** On a computer with systemd and bubblewrap, each one with limited Access, the usual choice, ended at once and Alfonso said only that something is wrong with it.
- The install line says what it downloads and shows the progress. A download on macOS and Linux that stands still for a minute starts again, no longer waits for ever.
- `ck upgrade --backup` and an update from Alfonso wait up to 20 seconds for the service's first answer, no longer 2. On a slow or just started computer they said "The update couldn't start, so nothing was changed."
- `ck app open` and `ck app open alfonso` open Alfonso. Until now only its id, `alfonso-desktop`, did.
- `ck quota` names stored keys separately, counts them as keys, and leaves them out of account capacity totals.
- In the full-screen `ck` app, press `w` in a module or service log to read long lines in full.
- `ck safety set` and the safety page in Setup save values that already match because of defaults, too. They still work with services that can only plan value changes.
- `ck policy-root` and the daemon's agent policy pin are gone. Module permissions come from shared permission records now, so nobody has to do anything for this removal. An `agent_policy_root` section left in `subc.jsonc` is ignored like any other entry the service doesn't know; removing it goes through the normal settings gate. Setup no longer reads a vault key to pin a policy root. Setup still reads vault public keys for the message bus's signing keys.
- Two updates that begin in the same second can't fail any more with "could not reserve an update id".
- At a terminal, `ck config apply` and `revert` explain the result, and `stamp`, `unstamp` and `rollback` say what their plan would do and how to approve it. Piped output and `--json` are unchanged.
- At a terminal, `ck upgrade --undo` says when it stops CortexKit, puts files back, starts CortexKit and waits for its parts to be healthy. Piped output and `--json` are unchanged.
- When a file left by an update is still in use, the update saves the detail in its log instead of warning you about a file it will try to remove again.
- After installing parts from the release list, Setup says if newer versions came out while it ran. It does not install those versions. Its closing summary also describes the chosen safety level with Settings protection as it stands at the end.

## 0.25.49

- A changed setting can be approved in the terminal also after you changed another module's settings in Alfonso.
- `ck config status`, `ck doctor` and an update name `ck config plan` first when a change waits for your approval. Alfonso 0.2.1 doesn't show such a change yet.
- `ck upgrade --undo`: the service's look at the new version every ten minutes no longer ends the question with "The newest update changed while waiting for confirmation".
- Windows: `ck` has as much stack as on the other systems, so a long setup can't end it.
- macOS and Linux: setup, an update and the install line try a download again when its connection breaks off. Until now one broken connection ended the whole update. On Windows this was already so.
- Right after an update, `ck config plan` in a terminal shows a waiting settings change in words, too. It showed the service's whole answer as JSON when it was asked for the first time.
- When you type `ck upgrade` and close it at its question, Alfonso and `ck upgrade --last` no longer say that the update stopped before it was finished. Nothing was changed, and that's what they say.
- `ck setup` offers a model that turns voice messages into text on your computer. If you choose one, it downloads in the background. You can also choose Not now.
- Right after `ck upgrade` from an older version, `ck doctor` no longer says that parts aren't "running the version that CortexKit installed". The service hadn't loaded its first list of our releases yet, so it knew no program at all.

## 0.25.48

- `ck` says when nobody answered a settings question, rather than calling that a decline. `ck safety set --json` reports `safety_level_reason: "timeout"`, and Setup can ask for a safety level again next time.
- CortexKit keeps the copies needed to undo an update while a part that may have worked before is no longer ready, even if it still reports healthy.
- Reinstalling over a kept Credential Vault no longer offers to create a new recovery key when setup doesn't know whether this computer is paired with others.
- `ck upgrade --check` reports an unfinished setup or update instead of planning over the files it left behind, including with `--json`.
- `ck doctor` gives a busy CortexKit service the full diagnostic wait to accept its connection and describe itself before reporting it offline.
- Uninstall names the paths it kept on the affected parts' completion rows instead of saying the parts were removed.
- On Windows, the update says that the service was asked to stop and that it stopped, without claiming that every running tool call finished.
- The macOS installer uses the zsh startup file selected by `.zshenv` and checks that a real login shell finds `ck`, even if startup files print messages.
- The update guide clarifies that automatic rollback in a terminal applies when the installed `ck` is already at 0.25.48 or later, not when updating to it from an older version.
- `ck` can reach the installed CortexKit service when the terminal's `XDG_DATA_HOME` points at a stopped test installation. It still uses an answering service there and never switches services after an authentication failure or an explicit connection-file choice.
- A settings file that CortexKit doesn't accept no longer keeps the safety level from being set for the other modules, for example the file of a plugin that is older than CortexKit. `ck setup` and `ck safety set` apply the level, name the module that isn't included, its file and the setting, and say what to do. Setup then goes on to Settings protection instead of ending with "Not finished". `ck safety set --json` lists such modules in `safety_level_left_out`. If nothing at all can be changed because of the file, the level still counts as failed, and the file is named, too.
- `ck config status`, `ck config show`, `ck safety` and `ck config protect on` say the same sentence about a settings file that CortexKit doesn't accept, such as "CortexKit doesn't accept `format_on_edits` in ~/.config/cortexkit/aft.jsonc." Before, they showed the module's id with the setting's internal path, and `ck safety` once for each setting of the module.
- `ck hub join` no longer waits three minutes when this computer and your other computers changed their shared lists of Fonsos and projects separately, for example because one of them went on as its own hub. It stops within seconds and says so. `ck hub status` says the same instead of "needs attention: fenced". Nothing is lost, but this version can't join them again.
- For apps, `ck hub join --stream` ends with the new code `lists_parted` in this case.
- `ck hub join` on a computer that joined another hub earlier no longer stops with "The join report is for a different hub" while the new report is still on its way.
- `ck quota --verbose` and `ck quota <provider>` show why an account has no Usage Limits data, including when its plan doesn't report limits. `--verbose` shows the whole reason; the shorter view marks where it cuts the text. If a failed reading has no email, the account shows the sign-in label you can use with `ck auth login --replace`. `--redact` hides both names.
- When the vault is locked, `ck quota` tells you to unlock it instead of saying you have no accounts. When you haven't connected an account yet, it points to `ck auth login`. Credit resets and expiries use your local date. JSON output is unchanged.
- `ck upgrade --undo` says what happens to permissions, before you confirm it and at its end: permissions you removed on this computer since the update count again, so look at Permissions afterwards. When the data of Approvals goes back, questions you answered since then may be asked again. It says so only if a part that keeps permissions gets its older data back.
- An update that puts the old version of a part back says the same, if the part's data went back too.
- After a complete `ck upgrade --undo`, the copies of the update are deleted. They stayed on the disk for good. The last sentence names the folder that keeps what the newer version saved.
- CortexKit keeps the old programs and copies of an update for up to 30 days while a part that worked before the update isn't well. They went after a week, just when they could have helped.
- After an update, a part that works and says something, for example that a login has to be renewed, counts as well. The old programs then go after a day and not after a week.
- `ck doctor` advises undoing an update only if it knows that the part worked before. It also advised that after an update by a `ck` that didn't note this yet.
- After an update on a Mac, macOS learns the readable names of CortexKit's parts within ten minutes, also when an older `ck` made that update. macOS asked about "ck-callosum" until the part's next update.
- When the backup before an update doesn't fit and nobody can be asked, for example in cron, `ck upgrade` says what an update without it costs: nothing can bring your data back then, and the backups of earlier updates are deleted. It also shows the size as "3.4 GB" and not in bytes.
- A download that stands still no longer waits without an end. After a minute, `ck` says "The download stands still. Trying again." It tries again three times, and then says that the download failed. A slow connection may take as long as it needs.
- `ck upgrade`, `ck stack status` and `ck doctor` work from cron, after `su - name` and with `sudo -u name` on Linux, if that user is logged in or `loginctl enable-linger` is on for them. `ck upgrade` took the running service for one that you had stopped: it exchanged the programs, restarted nothing and said "Done". Where Linux or macOS still doesn't say whether CortexKit runs, `ck upgrade` and `ck upgrade --undo` stop before they change anything and say what helps.
- When the new version of a part doesn't work, `ck upgrade` in a terminal puts the old version back by itself, as an update from Alfonso does. The new version stays only if it may have changed data that there is no copy of. `ck` says which of the two happened and what helps. It left the broken version in place until now, unless `CK_UPGRADE_ROLLBACK=accept` was set. That variable is gone.
- When an update makes its backup, it says "Saving a backup." It also promised that you can go back until the new version has run well for a day.
- On Linux, `ck config apply` can approve up to ten changed settings of one module or of `subc.jsonc` with one question, also on a server without a phone. `ck config status`, `ck config plan` and `ck doctor` say what to do if that isn't possible.
- On Linux, a wrong password at "Verify it's you" says "The password was wrong, or the question was closed." and no longer counts as a "No". After three real ones, `ck` says for every command when it can ask again.
- On Windows, `ck stack restart`, `ck stack stop` and an update of the CortexKit service let a tool call that a Fonso is running finish first, for up to 20 seconds, as on macOS and Linux. They ended it in the middle. If the service doesn't answer or doesn't end in time, `ck` still ends it. The first update to this version is still done the old way, because the old service can't be asked to finish first.
- `ck config protect on` no longer turns Settings protection on where CortexKit can't ask whether it's you and no phone is paired, for example on a Linux server before `ck setup operator-prompt`. Nobody could have approved a change there, or turned protection off again. It now says what is missing. `ck config protect off` says the same if it was turned on like that before.
- When CortexKit doesn't answer, `ck` says what helps: right after the computer started, to try again in a moment; if it isn't running, `ck stack start`. Before, it gave a command that is meant for the service itself.
- `ck app open alfonso-desktop` opens Alfonso on a Mac, too. It said "this platform never launches apps through the service".
- When a part of CortexKit wants to reach a computer or phone in the home network for the first time, the question that macOS shows names the part, for example "Connected Devices", and says what it's for. On a new Mac it said "ck-callosum", with a general sentence.
- `ck stack status --quick --json` also has the modules as `ck module list --json` shows them (`menu`), so a program such as the CortexKit menu needs one command instead of two.
- Setup works from a terminal that sets `XDG_DATA_HOME` or `XDG_CONFIG_HOME` to another folder. It passes them on to the CortexKit service, which looked in the usual folders until now, and `ck` finds this installation also where the variables aren't set. A service that is already installed keeps its folders.
- `ck setup --dry-run --verbose` shows the lines that setup would add to the entries of installed modules from an earlier version. Setup wrote them without naming them before.
- The backup before an update looks for the data where the CortexKit service keeps it, also with the settings that Setup writes. It still looked in the folder that the terminal's `XDG_DATA_HOME` names, found nothing there, and the update went on without a copy.
- `ck setup` stops before it changes anything when `XDG_CONFIG_HOME` or `XDG_DATA_HOME` names another folder than the installed service uses, and says which variable to remove. It wrote settings that the service never read, or moved the service to other settings.
- The service keeps its data and settings folders when somebody has added spaces to its systemd unit. The next update dropped them, and the service started without its data.
- The log view of `ck` takes less memory and time when a module writes a lot at once. It keeps the newest 2,000 lines and no longer collects all the others first.
- The Cargo feature `loom` is gone. It only checked a prototype in the tests of `subc-daemon`.
- When an update goes back to the old version, a database that the backup didn't find is moved to the update's folder and kept. It was deleted, although the old version could have made it after the backup.
- Going back an update no longer loses what the old version saved while the update already ran. A part whose data format changes is now stopped before its last copy is made, and then gets its new program. If it doesn't end in time, or somebody starts it again twice meanwhile, it keeps its old version, and `ck upgrade` says so.
- `ck upgrade --undo` leaves the data of a part alone if that part was put back during the update. It could bring back an older copy.
- `ck upgrade --undo` says before you confirm it, and at its end, that changes you made since the update are undone, too. A device that you unpaired is paired again, and a permission that you took away counts again.
- `ck` no longer starts an old version of a part on data that a newer one may have changed, also not in the full-screen `ck`. If the update has a copy of the data, that goes back first, also when the part is switched off and when the new version has damaged its database. If it has none, the new version stays, `ck` doesn't ask about going back, and it says why. This counts from the moment the new program is in its place, because the service or you can start it before `ck upgrade` does.
- An update of a part that was cut off is always finished, and the part's data stays as it is. The next `ck upgrade` could put the old version back, although the new one had already worked for days. To take the update back, use `ck upgrade --undo`.
- When a part doesn't work after `ck upgrade` and its new version stays, nothing is left open. The next `ck upgrade` tried once more and could then put the old version back. Alfonso says to run the check of CortexKit for such a part, not to start the update again.
- The copy of a part's data is taken where the service really keeps it, also when the part makes its first database during the update. If two folders have data and it isn't certain which one counts, the part keeps its old version, and `ck upgrade` says so.
- If an update was cut off by an older `ck` so that it can neither be finished nor taken back safely, `ck upgrade` changes nothing and says what to do. It put the old version back, although the data could be newer.
- `ck upgrade --undo` refuses before it changes anything if a part has data that would stay as it is and that the old version may not be able to read. It names the part.
- A part that you stop right before `ck upgrade` wants to stop it stays off. The update started it again.
- After an update that was cut off at the wrong moment, CortexKit's list of installed files no longer names a program that the update had removed.
- Automations, Browser and Computer Use and, on Windows, the Local AI Engine are stopped for an update as in a restart: they may finish their work first, and whoever uses them is told that they come back. They were switched off.
- `ck upgrade` no longer waits forever for a new program that hangs at its first start. After 30 seconds the part goes back to its old version, unless the new one may already have changed data of which there is no copy.
- With settings protection on, an update keeps one copy of its release list instead of two.
- An older folder that somebody left commented out in the service's file on macOS no longer counts. The backup before an update could look for the data there, and the update could move the service to that folder. When the file has two folders for the same variable and it isn't certain which one the service uses, `ck` says so and changes nothing.
- `ck module logs -f` shows the first lines after a restart also when the new log file begins like the old one and is already as long. When the log was rotated more than once between two looks, it shows the files in between, too.
- `ck doctor` advises you to undo an update only when a part has stopped working since then. It also did so for a part that still works and only has something to report, for one that is well again, and for one that didn't work before the update either.
- The page about the recovery key says what the key does today: it opens your vault again on this computer when its own key is lost or you forget the password. It also promised that for a backup on a new computer, which isn't possible yet.
- You can close the terminal window while Setup shows the recovery words. The Credential Vault is running again by then. It stayed off until CortexKit was started again.
- After `ck setup` starts from the beginning because the vault's password and the recovery key are gone, `ck account login` works. What it had noted about the old sign-in now moves aside, too, for example to `account.before-20261225-182233`, and Setup says where.
- `ck setup --uninstall` names the folders in which your data, the Credential Vault and its key stay. It named one in which the vault isn't. Before it begins, it reminds you to sign in to your services on another computer, and to remove this computer from your account.
- `ck health`, `ck doctor` and `ck stack status` show why the Credential Vault can't open when a password won't help. Setup skips the recovery key while the vault is closed and shows what the vault says if it refuses to give a module access to saved keys.
- `ck upgrade --undo` warns that a restored copy of the Credential Vault can bring back the old recovery key.
- `ck upgrade` counts a part as updated only when it can be used. A part says that it's healthy while it still opens its data, so an update could be reported as done although the new version then failed to open them. A part that isn't ready after three minutes has failed its update now. One that says what it waits for, for example the locked Credential Vault, or that wasn't ready before the update either, doesn't stop the update.
- When a part is updated and runs, but another part that it needs doesn't, `ck upgrade` goes on after a minute. If the other part is still missing at the end, the last lines name it.
- `ck setup synapse` gives Local AI Engine up to 30 seconds to finish starting before it says it couldn't find local models. If search already works by meaning, setup offers only the missing ranking model, and `ck stack status` says what still needs it.
- `ck setup --uninstall` names the folder where downloaded models stay and shows its size if it can read it within two seconds.
- On Windows, when you press Ctrl-C while `ck` runs a module command, `ck` waits for the command to finish and returns its exit code. The prompt came back before the command finished writing, and scripts saw a crash code instead.
- `ck doctor` gives the CortexKit service ten seconds to answer instead of five. On a slow computer that has just started, or right after an install, it called a healthy service unreachable and sent you to look for an approval prompt.
- `ck setup --uninstall` says for each part that it was removed. It ended with "Done. 1 of 23 parts were removed", although all were gone, and it said that no recovery key was set up.
- When `ck setup` stops before it has finished, its last page no longer shows parts as "downloading" or "waiting".
- `ck upgrade --check` no longer says that the last update was cut off when it ended by itself and some parts still have their old version. It repeats what that update said at its end.
- On Windows, `ck doctor` no longer says "Checking the background service took too long" right after a start of the computer.
- `ck` without arguments checks for updates again if the last check has a date in the future, because the computer's clock was ahead then. It said for up to eight days that everything is up to date.
- Windows: after `ck upgrade --undo`, the older `ck` can update again also if a program of a part still ran while its update ended. The note about that program's old copy, which waits in `installer.retired`, was written in a way that only the newer `ck` can read, and the older one refused each `ck upgrade` and `ck setup`. The undo now deletes such leftovers first, and what is still in use stays with a note that `ck` 0.25.45 to 0.25.47 can read.
- `ck setup` offers a third way to keep your recovery key: "Save a protected file". It asks for a place for a new file, never replaces one, and you type a password for it twice. Before, setup only showed the 24 words.
- The help of `ck setup` and the Linux page no longer explain how to keep the vault's key in a plain text file. `--key-path` still works if you have such a file.
- `ck doctor` names a setting in a project's settings file that this computer doesn't use, and says why. It only counted it, and you had to know `--verbose`.
- `ck setup` saves the fixed proxy from the network settings of macOS or Windows for CortexKit's parts, with its exceptions, when your terminal has none. Some parts didn't find it by themselves. If a script chooses the proxy, setup says that CortexKit can't use that yet.
- `ck setup join` asks less. On a computer that has nothing of its own yet, the pairing is the last thing you confirm: it then joins the other computer's message hub without a question about the hub and without "Verify it's you" once more.
- Removing CortexKit's permission on a Linux computer leaves the setting for saved keys and Alfonso in place while another account there uses CortexKit, and says so. That account lost its saved keys after the next restart.
- The install script on a Mac makes `ck` available in Terminal also when your shell is bash. It wrote to a file that Terminal doesn't read, and said that new terminals find `ck`.

## 0.25.47

- On a Mac, `ck setup` installs CortexKit again after `ck setup --uninstall` and a restart of the computer. It stopped with "Other changes to CortexKit's settings are waiting, too" and removed everything that it had just installed.
- When a Setup was stopped before its end, the next one also installs Automations and Browser and Computer Use again. It left them out as incomplete, and then nothing at all was installed.

## 0.25.46

- `ck setup` installs CortexKit again after `ck setup --uninstall` when Settings protection was on. It stopped with "failed to spawn module … ck-mcp-stdio-adapter" and installed nothing.
- An update goes on when the new version of a part runs and says that something needs your attention, for example a login that has to be renewed. `ck upgrade` waits a minute, repeats that sentence and counts the part as updated. It gave up on such a part before, or put the old version back, at every try.
- On Windows, the CortexKit service could end by itself at a second "Verify it's you" and come back a minute later.
- When an approval is refused, Setup's last page says "Not finished" and why. It said "Done", and the reason came only after the page was closed.

## 0.25.45

- On a Mac, Alfonso can really set up the permissions for Computer Use, Calendar, Reminders, Contacts, Mail and Messages now. The repair in 0.25.44 was only half of it.
- Setup goes on after the recovery key when a login in the Credential Vault has to be renewed. It stopped there, with most parts not installed.

## 0.25.44

- On a Mac, Alfonso can set up the permissions for Computer Use, Calendar, Reminders, Contacts, Mail and Messages again. It said "Can't be set up".

## 0.25.43

- With Settings protection on, a project's settings can be saved in Alfonso again. Every attempt ended with "The proposed changes don't match your edits."
- `ck config status` names projects' settings files with a change that waits, and says how to approve it. It said "Nothing waits for an approval" although a changed file counted for nothing.
- `ck config plan` at a terminal says in words what would change, the old and the new value, and how to approve it. A plan with programs or `subc.jsonc` in it, and one that is piped or saved, is the complete reply as before.
- Setup and updates never overwrite a change of `subc.jsonc` that somebody saves in the same moment. They checked for one only in most places.
- `ck hub join` says so when a Fonso archived on this computer has to be restored first (Fonsos and Projects 0.1.183). After the join, its archive couldn't be restored.
- When Settings protection needs your look first, `ck config protect on`, `ck setup` and `ck doctor` say how many reasons there are beside the first two.

## 0.25.42

- On Windows, `ck upgrade --undo` takes an update back again, and `ck stack stop` succeeds. After Third-Party Harnesses had ended, `ck` waited until its time was up for a proof that none of the programs it had started still ran, and then undid nothing. On Windows they always end with the service.
- While the vault is locked, `ck health` says so above the list, with the command that opens it. On a server after a restart, more than half of the parts reported a problem, and nothing said that one password solves them all. `ck doctor` no longer names Automations as a problem of its own then.
- Several shared settings can be confirmed with one "Verify it's you" (`subc-daemon` 0.75.2), as soon as all your computers have this version.
- Linux: somebody who forgot the vault's password and has no recovery key can use CortexKit on that computer again. After a wrong password, `ck setup` in a terminal asks how to go on: enter the password again, open the vault with the recovery key, or start from the beginning. The last one moves CortexKit's old folder aside, for example to `cortexkit.before-20261225-182233`, and runs Setup anew. Nothing is deleted, and the settings stay. Until now Setup only named the recovery key. `ck upgrade` and setups for single modules point to `ck setup`.
- Where a password locks the vault, the page about the recovery key and the last page of Setup say what it means to have none: "If you forget your password, everything saved in CortexKit on this computer is lost."
- `ck setup --help` no longer speaks of Windows previews, and the help of `ck app` names commands that work.
- When a module that you added yourself keeps Settings protection off, setup and `ck doctor` name it and say what helps. An update wrote that only to its log.
- On a computer without CortexKit, `ck stack`, `ck safety` and `ck app open` say so and name `ck setup`. They named files that don't exist, or a setup step that doesn't help there.
- When an earlier "Verify it's you" question is still open on the screen, `ck` says that it has to be cancelled there first. It only said that an earlier one is stuck.
- `ck setup` over an installation of an earlier version turns Settings protection on, too. Until now it named a missing line in the settings file and left protection off until the next `ck upgrade`.
- On a slow Mac, `ck upgrade --undo` and `ck stack stop` no longer say that CortexKit didn't stop when it did. macOS can name the service for a moment after it has ended.
- `ck upgrade` can update Context and Memory Manager. It compared the name of the release with the version that the program prints, stopped there, and left the parts after it at their old version. An update now checks a new program as a first install does: by what the release list says that it prints.
- `ck upgrade` in a terminal shows how much of the new versions it has downloaded. On a slow connection it said nothing for minutes. What it says about the Chrome extension now stands at the end and in plain words.
- On Windows, Setup offers to install PowerShell 7 with winget when Agent Foundational Toolkit has no shell that it can keep within its limits. Without one, Fonsos can't run any command there. `ck stack status` lists it while it's missing, and `ck setup operator-prompt` installs it later, also for an app with `--stream`.

## 0.25.41

- With Settings protection on, sharing between your computers works after a restart of the computer. Several parts could say "hub_unavailable" until the message bus was restarted.
- On Windows, Agent Foundational Toolkit could stay off after a restart with Settings protection on. It starts now (`subc-daemon` 0.75.1).
- After `ck config protect off`, `ck config protect on` turns Settings protection on again with "Verify it's you" (`subc-daemon` 0.75.1). It sent the person to Alfonso.
- `ck upgrade` ends ten seconds sooner while the service is stopped, if it wrote no setting.
- With Settings protection on, `ck upgrade` no longer says that some of its settings wait for your approval when nothing waits. It took its own new programs for changes that had waited before, so lines that an update really adds weren't approved with it either.
- When `ck hub move` can't finish because the new main computer waits for a join that nobody can confirm, it says so and names the command to go back. It said that the move carries on by itself.
- `ck hub status` on your main computer names a computer that was removed from your account: "removed from your account, no access here". Its row just disappeared. For one that signed in again, it says that the two need to be paired again, with the command. It said "offline".
- A computer that becomes your main computer again starts sharing afresh, and no part works with what it knew from before (with `ck-bus` 0.13.100).
- `ck doctor` and `ck config protect on` need much less computing time: the service reads a module's program again only when its file changed. On Linux, it also starts modules faster with Settings protection on, and gives the memory that `ck doctor` needed back within seconds (`subc-daemon` 0.75.1).

## 0.25.40

- Settings protection goes on without a standstill and without a card about nothing, and CortexKit's parts all start after a restart of the computer (`subc-daemon` 0.75.0).
- The first `ck upgrade` turns Settings protection on where it left it off without a word before: it also waits, for up to 20 seconds, for parts that are still starting and for the list of projects. The log of a setup and of an update has the outcome with every reason.
- `ck hub status` says why this computer isn't connected to your main computer, for example because it is signed out of CortexKit, and what to do. It said "hub link unknown". This needs `ck-bus` 0.13.99; with an older one, the words stay as they were. With `--json`, the sentence is the new optional member `message` of this computer's row.
- Windows: after a setup or an update in a window that runs as administrator, `ck upgrade` waits for Alfonso as usual, `ck doctor` can call its helper, and an update can be taken back. Windows gives such files to the administrators, and `ck` refused them as somebody else's.
- Setup and updates no longer fail because some other module is off and its settings have changed. They said `module_review_unavailable`, although they had nothing to do with that module. If setup changes a module that is off itself, it still stops, and now says so in words.
- `ck config plan` works while a module with changed settings is off. It shows the other changes and says which module's settings wait, for example: "Chat Views is off, so its changed settings wait until it runs again. Start it with: ck module start occipital". It also says when there is nothing else to approve.
- CortexKit deletes the old programs and the backup of an update by itself once the new version has run well for a day (with `subc-daemon` 0.75.0). They stayed until somebody ran `ck upgrade` or `ck doctor` again, about 600 MB for each update. What was deleted is in a log in setup's log folder.
- "A day" is time in which the updated parts were seen running well. A computer that was asleep or switched off no longer loses the way back before the new version has run, and one that is switched off every evening gets to its day as well. If a part is off or not well, the copies go after a week in which CortexKit ran for at least a day.
- The update says that you can go back until the new version has run well for a day. It said 24 hours.
- When the old programs are already deleted, an undo says that and why. It said "No open update."
- Windows: when a saved file is still open, the others are deleted all the same, and this one the next time.
- New argument for the service: `ck upgrade --clean-up`.
- Linux: approvals in Alfonso that ask "Verify it's you" work again, and ordinary settings changes in Alfonso ask no more often than on a Mac (`subc-daemon` 0.75.0).
- `ck upgrade` no longer fails because of a part that didn't run before the update, such as the Local AI Engine on a computer whose graphics card it can't use. It installs the new version and starts it, because that may be the repair. If the part still doesn't run after 20 seconds, the update says so, goes on with the next part and ends as finished. Until now it waited three minutes, failed, and left all later parts at their old version. With `--json`, the new optional member `not_running` names such parts, also at the end of `ck upgrade --stream`. A part that ran before the update still has to become healthy.
- `ck upgrade --undo` finishes also when the command itself is cut off in the middle: by Ctrl-C, by a closed terminal, or because a Fonso ran it. With Ctrl-C, it says that the undo goes on. Until now CortexKit could stay off with only some of its files put back.
- After a power loss in the middle of an update, `ck upgrade --last` and Alfonso say that this update was cut off. They named the update before it, because the new one's record hadn't reached the disk. The record is saved now before the first program is exchanged, and an empty one counts as an update that was cut off.
- After an update that was cut off, `ck upgrade` goes on in the same call. It says that the last update was cut off and that the part at which it stopped has its old version again or is finished now. Until now it only said "rolled back" and asked for a second `ck upgrade`. If `ck` itself was put back, that one does the rest.
- After `ck upgrade --check` named a new version, the look at that update (`ck upgrade --dry-run`, or in Alfonso) could show the list from before for up to ten minutes. Starting the update then said that the list had changed.
- Setup on a new Linux server no longer leaves out the recovery key. It looked once whether the Credential Vault was ready, while the other parts were still starting, and then said only "The Credential Vault is not healthy yet." It waits up to a minute now.

## 0.25.39

- When setup updates an older CortexKit and you say that this is your first computer, it offers to make a recovery key. It told you to bring the key from your other computer.
- CortexKit starts after a restart also when one part didn't take its settings as Settings protection went on (`subc-daemon` 0.73.3). A computer on which nothing started any more because of this starts again after the update.
- Windows: CortexKit can be installed and updated on a Windows in any language. Where Windows isn't in English, setup didn't see that the service ran, waited three minutes and put everything back. Updates that restart the service, `ck stack` and `ck setup --uninstall` had the same problem.
- Windows: setup works when the name of your account folder has a letter such as ü or ł, or letters of another alphabet. Windows was told a damaged path, and the service never started.
- Windows: when the install command fails, the PowerShell window stays open with the reason. It closed at once.
- Linux: `ck stack` and `ck setup --uninstall` understand systemd in every language.
- When CortexKit can't read its approved settings and so starts no modules, `ck` and `ck doctor` say that and what to do. `ck` said that the service was stopped, and `ck doctor` that it couldn't check the modules' health.
- Linux: an app can set up "Verify it's you" with a button, also on a computer that was set up over SSH. The app asks the same question as Setup does at its end, and Linux asks for the administrator's password in its own window. What else is missing there is on the same page: the setting for saved keys and Alfonso, and bubblewrap. If settings protection waited for this, it goes on right after it. Until now, the app could only name a command for the terminal. For apps, the command is `ck setup operator-prompt --stream`, and `docs/ck-json.md` describes its lines.
- When Settings protection can't go on yet, the end of Setup and `ck doctor` say why once and not twice.
- Linux: if your account is no administrator of the computer, `ck setup operator-prompt` and Setup say so when the password isn't accepted: "Only an administrator of this computer can allow this. Ask one to run this command:", with one command that an administrator copies and runs under their own account. Before, they told you to do it later with the command that had just failed. The app gets the command, too (`command` in the setup stream).
- Linux: without a terminal, `ck setup operator-prompt` prints that same single command, and nothing else on its standard output. What it is for stands on standard error. Before, it printed several commands with comments, and some shells couldn't take them as one block.
- Linux: two setups that install the rule for "Verify it's you" at the same moment no longer get in each other's way.
- Builds with the `key-list` feature serve the signed list of CortexKit signing keys to programs that aren't modules, too (`subc-daemon` 0.73.3). Shipped builds don't have the feature.
- With a long activity history, the service starts several seconds sooner, and Activity in the Alfonso app and `ck activity` answer much faster (`subc-daemon` 0.73.3).
- Linux: local MCP servers with limited access can't read the key of an open vault from the system's key memory any more (`mcp-stdio-adapter` 0.12.0).
- `ck doctor` also checks the databases of parts that aren't running, for example after a crash (`cortexkit-doctor` 0.7.4). A part does so once it's built with that version, too.
- Shared settings go on after your approval key was replaced: the service prepares them, and the Alfonso app has them signed with the new key. Without that, a computer that joined later could miss a shared limit (`subc-daemon` 0.73.3).
- An update of the service leaves no module switched off that should run (`subc-daemon` 0.73.3): not after an update that failed, not when a module has to start again while the service is busy, and not a module that had failed before the update.
- `ck module rescan` applies every change that it can, and names all modules that failed.
- `ck upgrade --undo` starts CortexKit again when a part of it doesn't end. It says that nothing was undone, and which part it was. CortexKit stayed off before, and `ck stack start` refused to start it. `ck stack start` and `ck upgrade` now also work after an undo that was cut off before it changed anything.
- `ck stack restart` ends with a running CortexKit also when the command itself is cut off in the middle: by Ctrl-C, by a closed terminal, or because a Fonso ran it. With Ctrl-C, it says that the restart goes on.
- When you told setup to add this computer to your other computers and haven't paired it yet, an update or a later setup no longer makes it a message hub of its own. `ck setup` still asks, and offers that answer first.
- macOS: `ck upgrade --undo` takes an update back in which Agent Coordination, Agents and Projects, Automations, Backup and Restore, Chat Views, Magic Context or Remote Builds became an app. It stopped before any change with "could not start ck-menu", because their app has the same file name as the one of CortexKit's menu.
- Several calls to one local MCP server run at the same time, and a cancelled call no longer ends the server (`mcp-stdio-adapter` 0.12.0). The calls ran one after the other.
- Every `ck` command that asks the service answers about 40 ms sooner. On Linux, `ck health` took 51 ms and now takes 9.
- A command such as `ck auth` works again once its program answers. When the first start of the program took longer than two seconds, `ck` remembered that as a no and refused the command until the program's next update.
- `ck --help` appears at once. It started every CortexKit program each time, one after another. Now it remembers their answers, asks only new and updated programs, all at the same time, and waits two seconds at most. A program that answers later is missing from that page only.
- `ck` without a command uses less power while nobody types (`ck-ui` 0.9.55).
- An update needs less space in the temporary folder: it deletes each download as soon as its program is unpacked. An update of every part takes about 650 MB there instead of 850 MB.
- An update that was cut off, for example by a power cut, no longer leaves its files in the temporary folder for good. The next update deletes them. An update that fails deletes them itself.
- Setup and updates unpack a program while the next one downloads, so they are done a little sooner.
- An update reads each program less often to see that nobody changed it in between, which helps most on older processors.
- Linux: an update no longer cuts what your agents are doing. Until now the updated service could stop right after its start, and every part of CortexKit started anew with it; commands that were running were lost. If one part can't be kept running at an update, only that part starts again (`subc-daemon` 0.73.2).
- `ck doctor` no longer keeps the service busy while it measures it. With Settings protection off, it asked for the same plan of all settings again and again, which took up to 13 seconds of processor time on Linux, and then it could warn that the service uses too much.

## 0.25.38

- With Settings protection on, an update keeps running chats and tools running, too: the service hands its modules over instead of starting each one again. The first update from an older version still starts them again once.
- Turning Settings protection on, also at the end of a setup or an update, keeps the modules running that are exactly what the approval would start (`subc-daemon` 0.73.1). If Setup saves a proxy in the same step, every module starts again, because it gets the proxy at its start.
- `ck setup` saves the proxy that its terminal has in a variable, so that the modules go online through it from their first start, too: "CortexKit's parts use the proxy http://proxy.example:8080, as this terminal does." The entries of `NO_PROXY` go with it. It never changes a proxy that is saved already. If the first module that Setup installs in a run fails, the saved proxy is taken back with it. With Settings protection on, the proxy is part of Setup's one question. A proxy with a name and password isn't saved, and Setup says so.
- `ck` uses the new setting `proxy` of `daemon.jsonc` (`subc-daemon` 0.73.1) after a variable of its terminal and before the network settings of macOS or Windows, also while the service doesn't run.
- `ck doctor` warns when only this terminal knows the proxy (`network.proxy_only_here`) and when the saved one can't be used (`network.proxy_unusable`).
- With a saved proxy, `ck config protect on` turns Settings protection on with one question that names it. Setup's last page and `ck doctor` say so.
- `ck config apply` names `ck stack restart` when a change counts only after a restart.
- A failed `ck upgrade` says in one sentence what is updated and what isn't, then the reason, and names the log that has every step. Before, it listed all steps.
- `ck doctor` names the part by its name when it was unhealthy after an update. If a newer update followed and the part is well again, that is a note and no longer a warning.

## 0.25.37

- macOS: a part of CortexKit that comes as an app of its own is recognised as CortexKit's own. Until now the vault refused it, and `ck doctor` said that it isn't the version that CortexKit installed.
- Linux: for an account without a password, `ck setup operator-prompt` and `ck doctor` name both steps: set a password, then run `ck setup operator-prompt`.
- Linux: Alfonso's icon in the applications menu runs the app's own launcher when the app brings one. An Alfonso that is open already comes to the front, and the app also opens when the CortexKit service doesn't run. Before, the icon did nothing then.
- Windows: the shortcut in the Start menu carries the name by which the taskbar knows Alfonso, so that a pinned Alfonso and the open one share a button.
- The setup stream names the headings of the page for the administrator's password in `headings`.
- When setup updates an older CortexKit first, the stream names each step once and in one style, and a part ends with what the update did. After a failed update that changed nothing, it says so once.
- Linux: when you forgot the password of a vault that was never used, plain `ck setup` offers to start again with an empty one, for example after a setup that was cut off before the recovery key. It asked for the password again and again. Nothing happens without your yes. The old vault moves aside, and setup goes on as on a new computer. An older Credential Vault doesn't say whether it was ever used, and then setup makes no offer.
- Linux: the summary of setup no longer says that your vault asks for its password after a logout. It asks only after a restart of the computer.
- After a wrong password, `ck setup` and `ck upgrade` say what helps when you forgot it: your recovery key, with the commands to copy, or `ck setup` for a vault that was never used.
- Linux: setup and `ck setup operator-prompt` offer to change `kernel.yama.ptrace_scope` on every computer where it is 0, also on a server without Alfonso. Red Hat, Rocky Linux, AlmaLinux and Debian start with it. Without the change, your Fonsos' commands can't use your saved keys, and until now nobody said so. The page, its result and the printed commands name saved keys, and Alfonso only where it is installed.
- `ck doctor` reports that setting as a warning on every computer, with `ck setup operator-prompt` (`service.program_protection`). When Agent Foundational Toolkit finds the same (`aft.saved_keys`), it stands in the report once.
- `ck stack status` says at its end what a setup left unfinished, with the command for it, and `ck stack status --json` lists it in `unfinished` (`null` when `ck` can't say): each entry has `component`, `name`, a plain `text`, and `in_setup`, which says whether another setup takes it up.
- `ck stack start`, `stop` and `restart` ask about "CortexKit" and no longer about "the stack".
- `ck config apply` and `ck safety set` say when a change waits for the person's approval, and end with 0. That is so for a command that an agent runs while settings protection is on. With `--json`, `ck config apply` prints `"applied": false, "waiting": true`.
- Windows and Linux: Alfonso opens after an update was taken back. The installed Alfonso stays as it is then, but the older release list came back, which doesn't know a newer Alfonso, and the service refused to open the app until the next update.
- macOS: CortexKit needs macOS 15 or newer. On an older one, the install script, `ck setup` and `ck upgrade` say so before they download or change anything, and how to go on. It is also said by `ck upgrade --check` and `--dry-run`, by the update report, and in the streams that apps read, with the code `macos_too_old`. If the version can't be read, setup and updates go on and note it in their log. `ck upgrade --undo` and `ck setup --uninstall` work on every macOS.
- macOS: `ck doctor` warns when macOS is older than 15.
- macOS: the apps of the service and of the menu say that they need macOS 15.
- An update that you didn't confirm says so, and nothing else. With an older service it could say that the update couldn't start and to try again later.
- `ck doctor` no longer reports its own checks as load of the CortexKit service. If the service was busy while they ran, doctor measures again afterwards.
- macOS: `ck doctor` no longer says now and then that a healthy part's check "exited without a report". macOS ended the check's process before it had started.
- `ck upgrade` and its help no longer mention `ck upgrade --undo`, and an update no longer ends with a line about undo. `ck upgrade --undo` itself and `ck doctor` work as before.

## 0.25.36

- Windows: `ck upgrade` finishes. After it had replaced and restarted the service, it waited three minutes for the message server, although that ran, and ended with an error before the other parts were updated.
- `ck upgrade` works when the home folder is a link to another place, as on some Linux systems. It refused with "ck setup did not install these … ckni", because setup had recorded the other path to the same folder.
- When setup over an older CortexKit can't plan the update, its log says the technical cause.
- Linux: setup and `ck setup operator-prompt` offer to install bubblewrap when Agent Foundational Toolkit misses it. Without it, a command that runs with limits can still use your SSH keys, and it can change CortexKit's own files. On Ubuntu 24.04 and newer, setup also switches on the rule that bubblewrap needs there. It works on Ubuntu, Debian, Fedora, Red Hat and systems made from them, with the same administrator's password as the other things on that page. Afterwards setup asks Agent Foundational Toolkit whether it really works, and says so if it doesn't. Removing CortexKit leaves bubblewrap in place and says so.
- That page has new words. It names one, two or three things, only those that are missing, and says of each what doesn't work without it.
- `ck setup operator-prompt` shows the same page in a terminal, with "Do it now" and "Not now".
- `ck doctor` names `ck setup operator-prompt` when setup can solve what a module found.
- `ck setup` in the terminal offers the Alfonso app on a computer with a desktop, with the size of the download. With a yes, or with `--yes`, the app is part of the same run. After a No, setup doesn't ask again. Where Linux is too old for the app, setup finds that out with the download once and then says it instead of asking.
- Setup's last page names `ck setup alfonso-desktop` when Alfonso isn't installed and this computer can have it, and `ck safety set balanced` when nobody was asked for a safety level yet.
- When the vault can't use the file of `--key-path`, setup says what is wrong with that file and how to make a right one. On Linux it spoke of the computer's keyring instead.
- Setup, the app and the output of `ck` can be read in the older Windows console, the only one on Windows 10. It showed an empty box for the marker before the chosen safety level, for the key that goes on and for about forty other characters (`ck-ui` 0.9.53).
- Windows shows `ck` as "CortexKit command line" and the service as "CortexKit service", with CortexKit's icon: in Task Manager, in firewall questions and in its notices. It showed the file names.
- macOS: a module can come as a small app with a readable name, so that macOS asks for permissions with a name that people know and not with "ck-callosum". `ck setup`, `ck upgrade`, `ck upgrade --undo`, removal and uninstall place it at `apps/<module>/<Name>.app` in the data folder; `bin/<program>` becomes a link to the program in it, so paths in scripts and settings stay valid. Modules that still come as a plain program work as before. Linux and Windows don't change.
- macOS: the two helpers of Browser and Computer Use that macOS asks about separately, `ck-cerebellum-pim` and `ck-cerebellum-fda`, can come in an app of their own beside the module's.
- macOS: `ck` accepts such an app only if CortexKit signed it and nothing else lies in the download, and says in words what is wrong otherwise.
- macOS: `ck doctor` says when a module's app is missing or changed or when its link leads nowhere, and setup repairs it.
- Setup on a computer with an older CortexKit, such as the public 0.24.99, updates it first and then goes on by itself. It says so before, for example "This computer has CortexKit 0.24.99. Setup updates it to 0.25.33 first, then goes on.", with Update and Cancel; in the app, the update is part of the plan that you agree to. It used to stop and ask for `ck upgrade` and another setup, and in the app there was no way on. The update takes a backup, so `ck upgrade --undo` works. Setup never updates a program that it didn't install, and leaves an older version alone when nothing needs a newer one.
- Windows and Linux: Setup and `ck upgrade` download the Local AI Engine's part for NVIDIA cards only on a computer that has NVIDIA's driver. It is by far the largest download (392 MB on Windows). If the driver is installed later, `ck setup synapse` adds the part, and so does the next new version of the engine.
- Without the driver, an update to a new version of the engine removes an installed part for NVIDIA cards and says so. `ck upgrade --undo` brings it back.
- Linux: Setup and `ck upgrade` place the math libraries from NVIDIA that come with a release beside the program that needs them, so nobody has to install them. Releases without them still install as before.
- The backup before an update counts the files of the part for NVIDIA cards, and the space that a new one takes while it is installed.
- `ck doctor` reports a missing file of the installed part for NVIDIA cards and names `ck setup synapse`, but only on a computer with the driver.
- CortexKit can be installed and updated in networks that let programs out only through a proxy. `ck setup`, `ck upgrade`, the update check and `ck doctor` use the proxy from `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY`, and without one the proxy in the network settings of macOS or Windows (`cortexkit-tls` 0.1.1). `NO_PROXY` names exceptions; this computer and private addresses always go direct. Scripts that choose a proxy aren't run.
- A proxy that is set is never bypassed. If it doesn't answer, refuses or wants a sign-in, setup, Alfonso Setup and updates name it and where it is set. Its password isn't shown and isn't on a command line.
- `ck doctor` reports a proxy that doesn't let CortexKit through (`network.proxy_failed`), and a computer that has only a script or automatic detection for its proxy and can't connect without one (`network.proxy_script`).
- The rescue agent of `ck doctor` and `gh`, which files a problem report, get the proxy from the network settings of macOS and Windows, too.
- `ck setup` turns settings protection on at its end, without a question, if everything ended well and the service says that this is a standard installation. When a program or a Fonso changes CortexKit's settings, the change then waits for the person's approval. If it stays off, the last page says why and what turns it on. Once a person has turned it off, Setup and updates leave it off.
- `ck upgrade` does the same at the end of an update that went well, and says so in one line. If protection stays off, only `ck doctor` says why.
- With settings protection on, `ck setup` asks one question for all modules that it adds, repairs or removes. It writes everything first and starts the modules one after the other once they are approved. A "no", or no answer, puts back what the run wrote and stops nothing. A module that doesn't work after its approval keeps its entry and program and is switched off, Setup says "Not finished", and the next run tries it again without a question. Setup used to stop at the first rescan, and undoing its own step could stop a module that worked.
- With settings protection on, the lines that `ck upgrade` adds to `subc.jsonc` go through a plan as well.
- `ck safety` and every sentence that said "Settings approval" now say "Settings protection", with the command that turns it off.
- `ck hub join` says after five seconds what it waits for, instead of showing nothing for three minutes.
- `ck config protect on` and `ck config protect off` turn settings protection on and off. `ck config stamp` and `unstamp` stay. `ck config status` and the help say "Settings protection" in place of "stamped" and "settings approval".
- `ck doctor` has a note when settings protection is off, with the reason, and a finding when changes wait. It says nothing if the person turned it off.
- The last lines of `ck setup --stream` and `ck upgrade --stream` can have `settings_protection`. Readers that don't know it can ignore it.

## 0.25.35

- Windows without Windows Hello: the right password confirms "Verify it's you" also on a newer Windows, where it always counted as a "no" (`subc-presence` 0.2.12).
- If an update of the service is cut off right after the new one was started, the next command goes back to the old version and waits until it answers. Before, it could end with an error and leave the update unfinished.
- `ck hub join <computer> --stream` joins another computer's hub for an app: JSON lines on stdout, answers on stdin, as with `ck setup --stream`. It says what this computer has, asks before anything changes, and names the Fonsos that come along, get a new name or stay behind. `--yes-if-empty` doesn't ask on a computer that has nothing of its own, and settles which one stays when two such computers join each other. `--resume` goes on with a join that waits or runs.
- `ck doctor` no longer says on a slow or busy computer that the service didn't answer while it runs well. It waits five seconds for the answer, no longer two.
- `ck setup` and `ck upgrade` read a `daemon.jsonc` with the new `question_details` setting also while the service doesn't run.
- "Verify it's you" shows no checksums and no process numbers any more, unless `question_details` is on (`subc-daemon` 0.72.0). On macOS, the questions of `ck` read on from the system's own words (`subc-presence` 0.2.12).
- Setup on a new computer says "Nothing is chosen yet." above the safety levels, no longer "Now: Custom, closest to Balanced", marks no level as the closest one, and calls the way out "Decide later" (`ck-ui` 0.9.52). Its last page says once that the level can be changed.
- macOS and Linux: `ck upgrade` replaces the running service without stopping it, so chats go on through an update and running answers aren't cut. Nobody is asked for it, because the service checks that the new program is a published CortexKit release; a computer that confirms every start and stop asks as before. The first update to this version still restarts the service, because the version before can't do this yet.
- Where the service can't hand over, it is restarted once, as before. If nothing proves how a hand-over ended, `ck` waits for evidence and never starts a second service.
- `ck upgrade --undo` goes the same way when it puts back only CortexKit's own programs.
- The review of an update (`ck --json upgrade --dry-run`) has `in_place: true` when the service can do this, and the terminal says that chats go on.
- Linux: when Setup needs the administrator's password, the system's window names CortexKit Setup and what the password is for. It showed a piece of shell code. Before polkit 123 (Debian 12, Ubuntu 22.04) the window still names only `/bin/sh`.
- Windows: after a restart of the computer, `ck stack` no longer takes one of Windows' own protected services for a module that still runs, when that service got the module's old process number.
- Windows: `ck upgrade` works after a fresh install. It refused with "ck setup did not install these … ckni.exe", because setup had recorded that file under the long spelling of its path (`\\?\C:\…`). An installation that has this row already is repaired by a newer `ck`: run the install line once, then `ck upgrade`.

## 0.25.34

- Windows: `ck setup alfonso-desktop` and `ck upgrade` install Alfonso again. They refused its package because of the license file in it.
- `ck upgrade` started from a copy of `ck`, such as the one that was downloaded first, names the installed one that can do the update. It asked to move the copy aside and to run setup again.
- When a settings file fails because keys repeat, `ck config status` and `ck doctor` now say which key paths stand twice, the line of each second occurrence and to keep one (or how many more repeat beyond the first five), instead of a generic unique-keys or refused-value text. The refusal code stays `value_invalid`. Raised `subc-daemon`, `subc-config`, `subc-jsonc` and `subc-protocol` requirements.
- `ck config status` and `ck doctor` name the lines of projects' settings files that this computer doesn't use, and why. A limit among them is a warning. The rest of such a file counts now; before, one line that didn't fit cost the project all of its settings on that computer.
- On a further computer, Setup offers to make a recovery key when none of your computers has one, and says so plainly while another computer hasn't answered yet. It used to name a command that needs a key from the other computer, even when there was none. Setup learns this from the next Credential Vault; with an older one it says that the answer is missing.
- Linux: setup and `ck setup operator-prompt` offer to change the setting without which Alfonso isn't recognized and its window stays empty (`kernel.yama.ptrace_scope`, 0 on Debian and Red Hat). The administrator's password is typed once for this and for "Verify it's you". The change lasts over a restart, in `/etc/sysctl.d/60-cortexkit.conf`; if another file turns it off again, setup names that file. `ck doctor` names `ck setup operator-prompt`, too, instead of a command whose effect is gone after a restart. Removing CortexKit names the file that stays.
- Linux: while Linux waits for the administrator's password, no other program can exchange the rule for "Verify it's you" that setup is about to install.
- `ck doctor` reports when no safety level is in force on this computer, and when the service refuses to set one.
- Setup ends with "Not finished" when the safety level couldn't be set; it began its summary with "Done." and named the failure only in a later line. When the service refuses for good, setup and `ck safety set` say why, and no longer advise to try again.
- `ck catalog <module>` says in plain sentences what the module declares that it does in chats, or that its declaration can't be read.

## 0.25.33

- CortexKit works in networks and beside antivirus programs that inspect encrypted connections. When nobody on the built-in list signed a server's certificate, `ck` now also accepts this computer's own certificate list, where the administrator put the inspecting program's certificate. This is for the first download of Alfonso Setup and for the check whether a problem report goes to a public repository; the other downloads of `ck` use the system's download program, which knows that list already. A wrong name, or an expired or damaged certificate, is still refused, and an ordinary computer's list isn't read.
- `ck setup` and `ck doctor` say in such a network that CortexKit accepts the inspecting program, and that whoever runs it can read what CortexKit sends to the internet. When its certificate isn't on this computer's list, both say so, and to ask the administrator to add it. Setup says this also when it can't download anything for that reason.
- The rescue agent of `ck doctor` downloads and signs in in such a network, too.
- On a new Mac, Login Items shows the service as "CortexKit". It showed the name of the person who signed the program, because macOS didn't know the CortexKit app yet when the service was first started.

## 0.25.32

- Linux: Alfonso works on kernels before 6.5, such as those of Debian 12, Red Hat Enterprise Linux 9 and Ubuntu 22.04 (`subc-daemon` 0.71.5). `ck doctor` no longer asks for Linux 6.5; opening Alfonso needs 5.9.
- Linux: `ck doctor` first names what can't be changed on this computer, such as a kernel that is too old for Alfonso or was built without Yama, and only then a setting.
- Red Hat and Fedora: setup and `ck setup operator-prompt` notice an account without a password, which can't answer "Verify it's you" (`subc-presence` 0.2.10). Where the computer doesn't tell, they say "If your account has no password, set one first with `sudo passwd $USER`."

## 0.25.31

- When Local AI Engine can't run yet for a reason that a person can change, Setup says it in the engine's own words, for example that the computer has to be restarted after a driver update. It said "This computer has no graphics hardware Local AI Engine can use".
- A further computer that has only a terminal can be paired inside Setup. On Linux, pairing needs a rule that lets CortexKit ask whether it's you, and Setup offered that rule only at its end, so every pairing before it was refused. It comes first now, also in `ck setup join`. Where nobody can confirm anything, Setup says why and doesn't offer the pairing.
- Setup shows your other computers in one list, those that are connected first, and says when the others were last there, if Connected Devices knows it. It asked about each one separately. A computer that you don't choose no longer counts as unfinished.
- `ck setup join` says at its end whose message hub this computer is on.
- When a step in the terminal fails during Setup, its reason stays on the screen until you press Enter.
- A part that arrives damaged is downloaded once more before Setup or an update gives up.

## 0.25.30

- macOS: `ck upgrade` updates the CortexKit service again. After placing the new one and restarting, it tried to remove the program it had just placed, because it mistook it for the single file that the service was in early versions. With a backup, the update stopped there with "overlaps earlier bundle target"; without one, the service would have been gone. No released version had this.
- `ck setup` no longer stops after the 24 words of the recovery key when the terminal is slow to answer (`ck-ui` 0.9.50).

## 0.25.29

- The end of an update names `ck upgrade --undo` only if an undo would work. When a new version has already saved data that the old one can't read, it says so instead, and `undo` in the last line of `--stream` is null. `ck upgrade --undo` refuses such an update before it asks "Verify it's you".

## 0.25.28

- `ck upgrade` updates Browser and Computer Use on Linux and Windows, and Local AI Engine on Windows Arm. There these parts are one program, and the update refused with "placement target has no managed worker".
- An update no longer stops at a module that was degraded before it and is so again, for example because a starter package waits for the person. It waited three minutes, undid that part and left the parts behind it with their old version. A module that was healthy still has to become healthy again.

## 0.25.27

- `ck upgrade` starts also when many parts have an update at once. With about nine of them it refused with "window note must be at most 200 characters", every time.
- The review of an update says in `asks` whether "Verify it's you" comes before anything changes, so Alfonso's button promises the question only where it comes.
- Linux and Windows: `ck setup` connects Browser and Computer Use to your own Google Chrome, as on macOS. It installs the program that talks to Chrome and the extension, and names the folder to load in `chrome://extensions`. An existing installation gets the program with the next `ck upgrade` and the extension with `ck setup` after that. If Chrome can't be connected, setup says why and goes on.
- Setup no longer says that Browser and Computer Use offers only the agent browser on Linux; it works in other apps there, too.
- A settings file that an editor on Windows saved with a byte order mark is read like any other file; the service refused it as invalid before (`subc-jsonc` 0.1.6).
- Live display and run notices of a module no longer stay off until its next start when the message bus started in the same moment (`ck-bus` 0.13.91).

## 0.25.26

- Linux: `ck stack restart` starts CortexKit again. With Third-Party Harnesses installed, it waited a minute, reported `container_unproven` and left everything stopped. When only a module can't be proven gone, a restart now goes on, and `ck stack stop` says in words what may still be running.
- Alfonso offers updates on a new computer: the service finds `ck` in `cmd/` (`subc-daemon` 0.71.2). So does the CortexKit menu, which could do nothing there (`ck-menu` 0.1.3).
- `ck doctor` and the last page of `ck setup` say when a program on this computer or in its network inspects encrypted connections, as some antivirus programs and company networks do. Signing in and answers from AI providers fail there, although Setup can download everything. To find out, both ask `cortexkit.io` once whether it can be reached.

## 0.25.25

- When the CortexKit service can't start, `ck setup` says why, for example that another program uses its port. On Linux, `ck setup`, `ck upgrade` and `ck stack start` stop waiting as soon as systemd has given up, where Setup waited three minutes before. Setup shows "starting" once the download is through, and its log no longer repeats the same question thousands of times.
- Linux: setup and `ck upgrade` also place `alfonso-desktop-bus`, without which Alfonso can't open a file or folder dialog. An Alfonso that was installed without it is completed by the next `ck upgrade`.
- The message hub starts on a computer with only a few gigabytes of free disk space (`ck-nats-engine` 0.1.6). Setup ended there with "the message hub did not finish starting".

## 0.25.24

- Linux: Alfonso opens again after the computer was restarted, and `ck app open` says when there is no desktop, or when the app closes again at once.
- With settings approval on, a second `ck upgrade --undo` in a row says that it can go back only one version. It could say that the version which the first undo brought back isn't a CortexKit release.
- New: `ck config show <module>` lists a module's settings, where each value comes from, and what its last update means for them, such as "Version 1.4.0 suggests 30 instead of 60." `ck config status` names the settings to look at after an update.
- Linux: on a server where neither a keyring nor the system can keep the vault's own key safe, `ck setup` asks you to choose a password for it. Before, it told you to log out and log in again, which never helped there. The password goes to the vault only, and into no log. The last page says when you need it again, and how to keep the vault open after you log out (`loginctl enable-linger`). When you install CortexKit again and the vault from before is still there, `ck setup` asks for its password instead of a new one.
- `ck setup` and `ck upgrade` ask for the vault's password when the vault is locked since the computer started, before they change anything. Without a person at the terminal they stop and name `ck auth unlock`.
- `ck doctor` says first that the vault is locked, and leaves out the modules that only wait for it. `--verbose` and `--json` still show them.
- No message suggests a key file in plain text for the vault any more. `ck setup --key-path` works as before.
- With settings approval on, `ck upgrade` asks the service about every new program before it stops the first module. A module whose new file the service wouldn't start keeps running its old version, `ck` says why, and the others are updated. Until now such a module stayed off after a wait of three minutes. The exit status stays 0; `ck --json upgrade`, its review and `ck upgrade --stream` name the module in `needs_approval`.
- The review before an update names such a module already, as far as the signed release list tells. This includes `ck upgrade --dry-run`, the plan in the app and the full-screen `ck`.
- The message bus server is updated only together with the service. If the service wouldn't start the new server, all of CortexKit's own programs keep their old version. Modules that only the new service admits are updated in the same run.
- `ck module restart` doesn't stop a module whose program file the service would refuse. It says why, and that the module keeps running.

## 0.25.23

- `ck setup join` and `ck hub join` wait up to three minutes while this computer connects to the hub, also when the hub was chosen by itself after the pairing. They gave up after a few seconds and said that the join wasn't finished, although it was a minute later.
- `ck setup join` tells computers with the same name apart by their fingerprint, in its questions and in the command for the other computer.
- `ck doctor` no longer leaves `ck-account` running when it hangs.
- `ck auth`, `ck account` and every other command of a module start at once. `ck` looked through every folder of the search path first, and waited for a disk or network drive that didn't answer.
- macOS: the public install command (`curl … | bash`) no longer freezes at Setup's first question. The script handed Setup `/dev/tty`, which macOS can't watch for key presses. Both the script and `ck` now use the terminal under its own name.
- macOS: `ck upgrade`, `ck setup` and `ck app` work in a terminal window that may not manage apps. macOS refused every change to the CortexKit service there ("Terminal was prevented from modifying apps on your Mac"), and the update stopped before it began.
- `ck health`, `ck module list` and `ck module status` say that a module is stopped and why. A stopped module showed "ok Running normally" until now.
- `ck config status` says in words whether settings approval is on, and what waits for an approval. `ck config status --json` prints everything, as before.
- `ck upgrade` can take its backup with settings approval on, and `ck upgrade --undo` works there, one version back. An undo that the service wouldn't start afterwards refuses before it stops anything, and says why.
- `ck doctor` has a finding for a module that the service refuses to start, in the same words as the other commands.

## 0.25.22

- `ck setup share-keys` also lets Model Runner read a deployment key that this computer already has, for example because the vaults exchanged it by themselves. Before, a Fonso from the other computer couldn't be read here until you gave the permission by hand.
- While your CortexKit account is scheduled for deletion, `ck doctor` says so first and names `ck account delete --cancel` to keep it.
- `ck upgrade` and its undo name what they changed by the names people know ("Updated CortexKit and Credential Vault at 20:16"), give the size of a backup in MB or GB, and no longer mention the message hub on a computer without Connected Devices.
- When an update can't be undone because a part has saved data that its previous version can't read, `ck upgrade --undo` says so in one sentence, with the technical detail below it.
- `ck setup` starts its last page with "Not finished:" when a part failed, no longer with "Done."
- On Linux and Windows, Setup's recovery key page no longer talks about Face ID and iCloud Drive.
- Linux: `ck harness` can ask for your password in the terminal, too, when it installs a chat program on a computer without a screen.
- When something can't be confirmed because this account has no password, `ck`, Setup and `ck doctor` say so and how to set one. Before, it looked as if somebody had said no.

## 0.25.21

- Linux: `ck setup operator-prompt` without a terminal ends with an error after it has printed the commands for the administrator, because nothing is set up until somebody runs them. When it's set up already, it says so.
- Linux: on a computer without a screen, `ck packages`, `ck agents`, `ck projects`, `ck workspaces`, `ck roles` and `ck plexus-admin` ask for your password in the terminal, as `ck auth` and `ck callosum` do. Before, they ended with "Verifying it's you didn't complete".
- A second computer without projects or Fonsos of its own joins the first one's hub to the end. `ck hub join` and `ck setup join` waited for a report that never comes for such a computer. Right after a pairing they also wait up to a minute until the other computer has named its hub; before, they gave up with "no fleet hub was reported".
- `ck setup share-keys` shows why the other computer refused a key. It showed `transfer_gone`, the failure of its own second try.
- `ck hub status` and `ck hub join` read the message bus's answer again. They always said "hub link unknown" and "This computer is still connecting to the hub", however well it was connected.
- `ck upgrade --undo` after the first update from version 0.24.99 no longer takes the rights of CortexKit's own modules away for up to a day. It removed the release list by which the service recognises them. Its sentence now starts with "Undone:".
- `ck upgrade` and `ck setup` say in one plain sentence that the message bus may use its keys, instead of listing every permission of the vault. When nothing changed, they say so again: they had counted the vault's longer answer as a change.
- CortexKit works with the released Alfonso app, version 0.2.0 and newer, on macOS, Windows and Linux. The first start of Alfonso after setup shows your chats and approval cards, and you don't have to trust the app by hand.
- Linux: `ck doctor` no longer says that Alfonso was changed after its installation while a downloaded update waits for the app to be closed. When the installed version is too old to be accepted, it says so and names `ck upgrade`.
- Setup and upgrades don't install an Alfonso that the service couldn't recognise afterwards, because the release list lacks the checksum of its program. They say so before they change anything.
- `ck-subc --build-info` names the oldest released Alfonso that this version accepts, and on which systems.
- Messages, help texts, `ck doctor` findings and stream labels, safety pages, and Setup part names now call the daemon the CortexKit service (or "Service" in short labels); Setup lists its own part as `CortexKit (subconscious)`. Command names such as `ck daemon` and file names are unchanged.
- Linux: on a computer that is too old for the Alfonso app, `ck setup` says so and which glibc the app needs, leaves the app out and installs everything else. Before, it installed an app that never opened. `ck upgrade` keeps the Alfonso you have when a new version needs a newer Linux, and says so. Once you have updated the computer, the next `ck upgrade` installs the new version.
- `ck module logs` and the reports of `ck doctor` show the newest lines again for a module whose log has lines that `ck` can't read completely. Such a line has a time, but it was sorted as if it had none, so the last lines shown could be weeks old.
- `ck doctor --issue` can report a problem of a module that writes its log only to its error output, such as AI Model Routing. It left such a module out with "The module did not provide a valid manifest".
- The title of a public problem report names the worst finding. It named the first one, which could be a mere note such as `store.in_use`. Without an error or a warning, the title is "problem report" with the module's name.

## 0.25.20

- After an update from the public version 0.24.99, `ck doctor` no longer warns for good that CortexKit's own modules aren't the installed version. That version kept no signed release list, so the service couldn't recognise them. The check for updates that the service runs by itself now keeps the first list if there is none. `ck upgrade --check` still changes nothing.
- `ck doctor` says once that some project settings could not be checked, no longer once for each module. In `--json` it is one finding, `module.config_project_scan_incomplete`, with the ids of the modules.
- Alfonso can start an update of CortexKit now, with `ck upgrade --stream`. The update runs on its own: it goes on when Alfonso closes, when the service restarts and when `ck` itself is replaced.
- Only one update runs at a time, wherever it was started. `ck upgrade --last` says how the newest one went, and `ck upgrade --follow <run id>` shows one from its first line, also while it runs.
- `ck --json upgrade --dry-run` has everything a review needs in `plan`: old and new versions, what restarts, the download size, whether a backup fits, and whether you will be asked "Verify it's you" twice.
- An update that Alfonso starts downloads and checks everything before it changes anything. It refuses a plan that is out of date.
- If an update was cut off in the middle, the review and the check report say so (`recovery_needed`), and starting the update again finishes it. Before, they only said that nothing could be planned.
- If an update with a backup stopped between two parts, for example in a power cut, the next `ck upgrade` completes its undo copy by itself, says so and goes on. Before, it refused until you ran `ck upgrade --undo` or `ck upgrade --undo --forget`. Both updates can still be undone, one after the other. An undo that was cut off still has to be finished with `ck upgrade --undo`.
- When a part doesn't work after its update and goes back to its old version, its databases go back too if this update's backup has them. Before, the old version could start on data that the new one had already changed. If there is no copy, an update that Alfonso started keeps the new version and says so.
- If the new version of a part doesn't work and you keep it, the next `ck upgrade` no longer puts the old version back on databases that the new one has already changed. It tries the new version once more and keeps it, so a repaired release can replace it. If the backup has the databases, they go back together with the old version.
- Setup and upgrades call the app "Alfonso" everywhere, no longer "Alfonso Desktop".
- Linux: `ck upgrade --undo` works on a computer where systemd manages CortexKit's processes. It stopped with "could not stop the stack" and left CortexKit stopped, although everything had ended: systemd had already removed the folders in which `ck` looked for remaining processes. `ck stack stop` reported the same.
- Two people with their own accounts on one computer can both use CortexKit. The first account has the usual ports of the message bus, and `ck setup` gives every other account a pair of its own, also when the first one is signed out. Every later run keeps the pair. On Windows, the first account keeps the start task `\CortexKit\subc-daemon`, and every other account gets a task of its own with its account's SID at the end of the name. Nothing changes for an existing installation.
- When your settings name a port that another program has, `ck stack status`, `ck stack start` and `ck doctor` say so and how to fix it. Before, they told you to start the stack, which failed again.
- When the message bus server doesn't come up during setup, the message names the ports it needs.
- Linux without a desktop: the end of `ck setup` says that CortexKit stops when you log out, and how to keep it running (`loginctl enable-linger`). Before, it marked the CortexKit service as limited, also on computers with a desktop.
- When "Verify it's you" isn't confirmed, `ck` no longer says that you declined: it may have been a wrong password.
- `ck setup` writes `"reserved": true` for every module, so no other program can register under a module's name while the module is stopped. `ck upgrade` adds the line to installations from before.
- `ck setup` no longer gives Service Connections the private keys of your GitHub bots. `ck auth github-app create` gives it the narrow permission to use one.
- Chat files that Model Runner locked can be opened by every runner of CortexKit from the start, so a chat can move between them.
- macOS: Backup and Restore gives memory back after a large backup. It kept about 900 MB.
- `ck upgrade`, and `ck setup` without a terminal, turn the shared list of Fonsos and projects on when setup couldn't do it at first. They never ask you for it. If it needs your "Verify it's you", they name the command: `ck projects log enable`.

## 0.25.19

- Linux: `ck setup operator-prompt` installs a rule with which "Verify it's you" also works over SSH, and replaces an older rule. It says so when nothing is left to do.
- Linux: over SSH, or at a computer without a screen, `ck` commands that need "Verify it's you" ask for your password in the terminal in which you typed them, for example `ck module restart`, `ck safety set`, `ck stack stop` and `ck upgrade`. `ck callosum` and `ck auth` do it, too. At a desktop, its window asks as before. Commands of other modules follow as soon as each of them is ready for it.
- `ck doctor --fix --stream` typed at a terminal no longer takes part of the password for itself.
- Linux: at its end, `ck setup` asks whether CortexKit may ask "Verify it's you", and sets it up with the administrator password. In Alfonso's Setup, the system's own window asks for that password. "Not now" leaves everything else installed; `ck setup operator-prompt` does it later. When your account has no password, setup and that command say so and what to do. `ck setup --yes` only says how.
- `ck doctor` says when this Linux computer can't ask "Verify it's you", and names the command that helps. A request that was refused for that reason says it, too.
- Linux without a screen: the full-screen `ck` app leaves its screen while you type your password to pair a phone or a computer, or to turn on sharing, and then comes back.
- When `ck upgrade`, `ck setup`, `ck hub join` or `ck doctor --fix` can't ask whether it's you, they say why and name the command that helps, for example `ck setup operator-prompt`. Before, they only said to try again.
- A new installation's key for encrypted chats has the category `broca-deployment`, so that Third-Party Harnesses can read it with a declared permission once it can take over such a chat. The vault's key itself doesn't change.

## 0.25.18

- `ck stack stop` and `ck stack start` say in a sentence why "Verify it's you" couldn't be asked, for example that it needs `ck setup operator-prompt` first. They showed internal words such as `SetupRequired`. A cancelled Touch ID window counts as declined.
- The private report of `ck doctor --report <file>` now also has the last lines of each module's own log file while the service runs. It had only what modules print to stderr, which for most is almost nothing. The new entries have `source: "log_file"`. The lines are not cleaned and can name folders and projects, so look at the report before you send it. `--json` without `--report` and `--issue` don't contain them.
- Setup turns on the shared registry of Fonsos and projects also when the Credential Vault needs a moment to reach the new message hub. On a fast start setup asked too early and ended with "this computer is missing a key". Now it asks again for up to two and a half minutes.
- After you choose a safety level in setup, its last page says what the level means and no longer lists the settings behind it by their technical names. They are in the setup log.
- `ck doctor` no longer ends with two technical lines about Alfonso on Linux and Windows. They are in `ck doctor --verbose`. When you can do something so that CortexKit recognises Alfonso on Linux, one sentence says what.
- `ck doctor` counts all notes in one line. It listed every module with "1 note", mostly because the module runs and its store is in use. `ck doctor --verbose` still lists them.
- After `su` or `sudo -u` on Linux, `ck` finds the running service of that user. It looks in the user's own runtime folder when `XDG_RUNTIME_DIR` isn't set.
- "Try again" in Alfonso Setup continues a first install that stopped halfway. Before, it refused the folder that the first run had made, for ever. It also adds the Alfonso app to a CortexKit that was installed in the terminal. If the installed `ck` is older, missing or changed, it is first replaced with the listed one; a changed one is kept beside setup's logs. If Alfonso is open and works, but isn't the current version, it stays as it is and the current version waits until Alfonso is closed.
- When Alfonso Setup finds a folder it doesn't know, or another installer at work, it says so in plain words. When a program named `ck` of somebody else is in the way, it says to move it aside and offers "Try again".
- When setup in Alfonso leaves out a part that needs a newer CortexKit, it names the part and says what to do. The first setup after the download now names its log also when it fails in its first checks.

## 0.25.17

- Upgrades on Linux, macOS and Windows no longer change the desktop app's files while it may be running. `ck upgrade` downloads and checks a new version with everything else and keeps it.
- Add `ck app place-waiting`, which installs the version that waits once Alfonso is closed. `--wait` does that in the background for up to two minutes and goes on when Alfonso quits, and `--reopen` opens Alfonso afterwards. `ck setup`, `ck upgrade` and, on Windows and Linux, opening Alfonso do it too.
- An Alfonso that setup didn't install, or that was changed or removed since, is left alone and no longer stops `ck upgrade`. If only the download of Alfonso fails, the upgrade of everything else counts.
- `ck upgrade --undo` deletes a version that still waits. If the last update brought only Alfonso, it does nothing else: it restarts nothing and asks nothing. `--undo --list` names a version that waits. Removing Alfonso deletes everything about it.
- `ck --json upgrade --check --report` shows a version that waits (`app.staged`, `app.restart_needed`) and the last result of putting one in place (`app_placement`), with the reason why it waits right now.
- While Alfonso's files are replaced, also by `ck setup alfonso-desktop`, setup holds the lock that Alfonso holds while it runs, so nobody can open an Alfonso that is half replaced.

## 0.25.16

- When setup prepares the message bus, it signs only if the prepared files authorize exactly the keys it read from the vault itself, and the same system account as before. It used to check only that the files matched the plan, so a replaced plan with replaced files would have been signed. Suggested in issue #177.
- On Windows, setup writes settings and its own records through a new temporary file with a random name. A file or link that someone left at the old, fixed name is no longer used.
- `ck doctor` warns when a running module isn't the version that CortexKit installed, for example because its program file was swapped by hand. Other modules may refuse some of its functions. The warning names the command that installs the module again, `ck setup <module>`; `ck upgrade` leaves such a file alone while its release is current. On a computer with development builds, the warning says that the build has no matching placement record.

## 0.25.15

- `ck upgrade` and `ck setup` let a module finish the work it's doing before they restart it. Before, `ck upgrade` cut that work after 30 seconds, even when you had set a longer limit. When a module needs more than a few seconds, they say so once, for example "Model Runner finishes the work it's doing before it restarts. This can take up to 10 minutes." The time for the new version to start is counted only after that.
- `ck module restart` in a terminal follows a restart to its end, also when the module works for several minutes first. Before, it gave up after two minutes.

## 0.25.14

- When Alfonso Setup can't download or place CortexKit, it says in plain words what happened and whether trying again can help. Each case has its own code in the setup stream, and the technical explanation stands apart in `detail`, without URL query strings or user names.
- On Windows, a program that reads the output of `ck` no longer waits for a slow check of the release list. The check ran on in the background after `ck` had finished, for up to two minutes on a busy computer. Now it ends with `ck`.

## 0.25.13

- On macOS, "Background items added" and Login Items show CortexKit for both of our entries, not the name of the certificate's holder. Entries that exist already stay as they are.
- The Linux app menu lists **Alfonso**. On Linux and Windows, setup uses Alfonso's icon when the download includes one and keeps the icon you choose in the app on later installs and updates.
- The service tells programs whether its module list is complete, so they can tell a module that isn't set up on this computer from one that isn't listed yet.
- Setup in Alfonso explains each safety level in plain words, with one closing summary instead of a warning box for every sentence. Recovery-key next steps point to Sign-ins & keys, and setup's messages no longer send an app user to a terminal or name raw commands and settings.

## 0.25.12

- Setup says what to do when the Linux keyring isn't open: log out, log in with your password and run `ck setup` again.
- When a program can't start on Windows, setup and `ck upgrade` say why, for example that a DLL it needs is missing on this computer. Before, they printed only a number.
- `ck doctor` gets an answer again from Message Bus, its server and the MCP Gateway on Windows. Their Windows builds carried their check descriptions with changed line ends and ended without a report. The release now runs these checks on the finished programs of every system it can start.
- On Windows, setup shows file paths from the home folder (`~`) and with one kind of slash.
- On Windows, the setup that Alfonso starts can run the installed `ck` also when its path is longer than 260 characters.

## 0.25.11

- Every download includes `THIRD-PARTY-NOTICES.md` with the license texts of the open-source software inside it. A release isn't published if one is missing or wrong.
- On Windows, a log folder that already exists keeps your own access entries, both what they allow and what they deny. Only access for other people and accounts is removed. Before, the folder's whole access list was replaced. Logs can also be written to folders whose path is longer than 260 characters.
- Builds with both the `key-list` and `test-support` features refresh a signed list of CortexKit signing keys before they read the release index over the network. They pick the index key from that list, and install nothing if the refresh fails. Shipped builds have neither feature: they still use the fixed release-index key, write no key list and request none.

## 0.25.10

- After a first install that Alfonso started, setup keeps the verified app download until the person presses Continue, and the last line of the setup stream names the app it placed in `installed_app`.
- New: `ck app open alfonso-desktop --after-setup <index_pair_sha256> --json` compares the installed app with that download, opens it and deletes the download. It answers with `ck.app.open_after_setup/v1` and changes nothing when it refuses.
- Every later `ck setup`, `ck upgrade`, `ck upgrade --undo` and removal deletes the kept download.
- `ck setup alfonso-desktop` installs and repairs Alfonso on macOS and Windows too: `~/Applications/Alfonso.app` on macOS, and `%LOCALAPPDATA%\Programs\Alfonso` with a Start menu entry on Windows. A repeated run now also repairs a damaged app; an intact one is left alone. Setup never replaces an Alfonso it didn't install: it stops and asks to move that one aside. Removing CortexKit removes the app.
- A first install that Alfonso started (`ck setup --stream --bootstrap-desktop`) also installs the app where the release list has one. A plain `ck setup` still leaves it out.
- `ck upgrade` updates the app on Linux only. On macOS and Windows it leaves the app as it is and says so in one line.
- Desktop can start a first install with `ck setup --stream --bootstrap-desktop`. The bundled `ck` verifies and installs the current `ck` from the signed release index, then hands off the setup stream. The installed `ck` refuses to continue if the index no longer describes the release that was placed. Terminal setup is unchanged.

## 0.25.9

- Add a private staged form of the in-place service upgrade for macOS and Linux, driven by a parent program over stdin and stdout. It asks for approval before any file is replaced, sends at most one commit, and reports an unclear outcome as unknown instead of as a failure. `ck daemon upgrade --in-place` is unchanged.
- Every final line of the staged form that isn't a success says which program is running (`serving`), and a refusal carries the service's own reason (`detail`). The parent may put the old files back only when `serving` is `original`. If the parent goes away while the prompt is open, the prompt is withdrawn.
- Add `ck config fleet [<module>]` to show settings for all computers, the values and sources this computer uses, and the states of records stored here. This command makes no changes.
- `ck setup` and `ck upgrade` keep the open-source license notices shipped with each program. Undoing an upgrade restores the notices for the version you return to.
- `ck upgrade --undo` says in plain words what is lost before you confirm, and that sign-ins renewed since the upgrade may need to be done again when it puts an older Credential Vault back.
- `ck setup` installs the module that runs local MCP servers with Service Connections, and on macOS and Linux the program that starts servers with limited access. `ck upgrade` adds both to an installation that has Service Connections and keeps them up to date. If the module can't start, Service Connections stays installed. An adapter you set up yourself is left alone. `ck doctor` reports a missing or changed copy.
- `ck upgrade` updates a stopped module without restarting it, then continues with the other modules. The dry run and upgrade report say which modules are left stopped.

## 0.25.8

- `ck quota --redact` and rows without an email give each person on a shared ChatGPT Business plan their own label. Before, everyone on one plan had the same one (ck-ui 0.9.41).
- On macOS, `ck setup` and `ck upgrade` no longer add certificates to your login keychain when they check the service app. Before, that step failed over SSH, where the login keychain is locked.
- On Windows, new installations keep the service's scheduled-task file in the CortexKit data folder instead of your home folder. Existing installations keep using their original file.
- On Windows, `ck setup` and `ck upgrade` can install into a folder whose path is longer than 260 characters (subc-os 0.1.75).

## 0.25.7

- `ck quota` names the pools a provider doesn't measure, such as an enterprise plan's shared allowance, as "quota unknown (included in plan)" or "pay as you go" instead of "no limits reported" (ck-ui 0.9.40). On Windows, a refused app launch logs a process handle it could not close again (subc-os 0.1.74).

## 0.25.6

- `ck` calls the computer's approval check "Verify it's you" in help, refusals and progress lines: `ck app trust` help, `ck setup operator-prompt` output, operator refusals, `ck hub join` refusals, `ck doctor --fix` ("this computer can't show the Verify it's you prompt"), `ck upgrade --undo` and the stack refusals. A check that ran but failed or went unanswered reads "<what didn't happen>. Verifying it's you didn't complete." Codes and JSON fields are unchanged. Built with subc-daemon 0.68.17, subc-presence 0.2.5, subc-config 0.2.12, subc-client-rs 0.52.11 and ck-ui 0.9.39.

## 0.25.5

- `ck doctor --fix` explains a module fix refused with `no_presence_prompt`: the computer can't show a Touch ID, Windows Hello or password prompt to approve it, so the fix steps are done by hand. Module fixes are confirmed only through that prompt (cortexkit-doctor 0.6.0).

## 0.25.4

- `ck upgrade` waits for the signed release index once, before checking each program, instead of counting the download against the first program checked. On Windows the download runs in `powershell.exe`, whose start alone can take longer than one program's 10-second check, so `ck upgrade` could fail with "update check for ck-nats-engine expired after 10 seconds". The index download now gets its own 10-second network deadline plus 120 seconds for the PowerShell start; if it still does not finish, `ck upgrade` reports the index as unreachable.

## 0.25.3

- `ck setup` offers Browser and Computer Use (`cerebellum`) on Windows x64 and Windows Arm64. It installs only `ck-cerebellum.exe`: Windows has no Chrome native messaging host and no extension.
- On every platform, a new Browser and Computer Use install writes `cerebellum.jsonc` as `{"browser":{"mode":"automatic"}}`. Setup no longer checks for Google Chrome first or writes `executable_path` and `expected_identity`; the module finds Chrome itself and reports a missing Chrome in its own browser status. The "the agent browser stays off until Google Chrome is installed" warning is gone. An existing `cerebellum.jsonc` is still never changed. On macOS the native host registration still waits for Chrome.

## 0.25.2

- `ck module stop <id> --for-update [--within <duration>]` stops a module so its program can be replaced and tells callers it is coming back, for 10 minutes by default and at most 30. `ck` refuses the flag when the daemon does not offer `supervisor.stop_for_update`. `ck module list`, `ck module status` and `ck health` show such a module as `stopped for update (until HH:MM)`. Requires subc-control 0.52.5 and subc-daemon 0.68.11.

## 0.25.1

- `ck activity`'s test-support handoff writes `head.json` with a rename, so a test waiting
  for the file never reads it half written (a Windows CI flake).

## 0.25.0

- `ck setup <module>` checks managed program files against the installed release. It restores missing or changed files from that same signed release, preserves settings and data, and re-applies the module's setup steps.

## 0.24.165

- `ck doctor` describes saved-settings problems with readable module names and explanations.
- `ck doctor` offers each sign-in command from module checks and health summaries as a separate next step.

## 0.24.164

- Tests only: keep live-upgrade fixture events from interleaving when the test module calls its own route during configuration startup.

## 0.24.163

- Built with subc-daemon 0.68.10 and subc-protocol 0.40.6: confirmation prompts show only single-line, printable summaries and module names.

## 0.24.162

- Built with subc-daemon 0.68.9: a route.open refusal log line names the role the caller asked for.

## 0.24.161

- `ck provenance` allows up to two minutes for the daemon to verify executable images. If that deadline expires, it reports that it was waiting for the image proof; other control operations keep their existing deadlines.

## 0.24.160

- The next `ck setup claustrum` run removes a saved vault key path inside the vault's data folder if no key file exists there. If a key file exists, setup keeps the path and points to the recovery instructions ([issue #79](https://github.com/cortexkit/claustrum/issues/79)).

## 0.24.159

- Tests only: keep the retired Windows `ck` image mapped until the setup test explicitly releases it.

## 0.24.158

- `ck setup` installs Agent Coordination and Context and Memory Manager on Windows.

## 0.24.157

- User-facing text says Fonso for the partner (Alfonso stays the app name).

## 0.24.156

- Show when the daemon observes that calls are not working, even if the module reports healthy. `ck health`, `ck module list`, `ck module status` and `ck doctor` give the reason and preserve the daemon's observation in JSON.
- Don't report an observed module failure in `ck doctor` after the module has been disabled.
- Build against `subc-daemon` 0.68.2, `subc-protocol` 0.40.5 and `subc-client-rs` 0.52.6.

## 0.24.155

- Include a GitHub release notes link in update reports when the signed index names a CortexKit repository and a valid release tag. The check does not visit the link.
- Build against `cortexkit-release-index` 0.3 and `subc-daemon` 0.68.

## 0.24.153

- Record named module data formats from signed releases. `ck upgrade --undo`
  checks format floors against those names as well as SQLite stores, without
  opening or snapshotting files for named formats.

## 0.24.152

- Add `ck --json upgrade --check --report` (`ck.upgrade.check/v1`) for read-only update checks, with a plan digest and explicit reasons when a check is unavailable. Manifest observations survive an offline index, and Plexus catalog refreshes count in the plan digest. Legacy check and apply output are unchanged.

## 0.24.151

- `ck setup` offers Local AI Engine on Arm Linux and Arm Windows, places GPU workers on Linux and Windows, and marks the engine as experimental when all runnable GPU backends are uncertified. On Windows x64, setup also installs the CUDA worker's runtime DLLs and licenses, and Windows upgrades replace the engine and workers together while the engine is stopped.

## 0.24.150

- Use subc-daemon 0.67.4 (Windows app launches for Browser and Computer Use outlive its restart), subc-protocol 0.40.4 and subc-os 0.1.69.

## 0.24.149

- Accept both `screen_reader_actions` values in the offline daemon-settings check used for module control. Use subc-daemon 0.67.3, subc-control 0.52.1 and subc-client-rs 0.52.1.

## 0.24.148

- Setup and upgrade install and maintain the CortexKit menu on supported desktops, with a setting to turn off launch at login. Stack stops last until you start the stack again, including across restarts and upgrades. The CLI reports pending update targets, module display names, and structured start, stop, restart, and app-open errors in JSON.

## 0.24.147

- Use subc-daemon 0.67 with fleet inheritance previews, and the control and client 0.52 release lines.

## 0.24.146

- Tests only: send a terminal prompt answer and Enter in one write to avoid
  a Windows ConPTY race between processing the answer and pressing Enter.

## 0.24.145

- Requires subc-daemon 0.66.0 (fleet-wide settings).
- Tests only: `subc-probe`'s byte-for-byte test keeps a witness when the
  workspace enables serde_json's `float_roundtrip`, which the fleet record
  format needs.

## 0.24.144

- `ck doctor` identifies saved settings a module's declaration refuses and names the file to edit when known.
- Use the new Rust control, client and daemon release lines for Settings watch diagnostics. The JSON wire is unchanged by the version correction.

## 0.24.143

- On Apple silicon macOS, setup and upgrade place `ck-cerebellum-pim` and
  `ck-cerebellum-fda` when the signed release lists them. The helpers share
  Cerebellum's atomic update and undo, are removed when a release omits them,
  and are included in managed program inventory and removal.

## 0.24.142

- `ck setup` refuses to install a component whose `requires_core` floor exceeds the CortexKit version the same setup would install.

## 0.24.141

- Requires subc-daemon 0.64.18 and subc-os 0.1.68 (the operator app's bundle-seal verdict is reused while the bundle is unchanged).

## 0.24.140

- Install-journal crash tests wait up to 60 s, not 10 s, for their child test process to reach the crash point. Several child starts at once took longer than 10 s on a Windows CI runner. No change outside tests.

## 0.24.139

- Requires subc-daemon 0.64.13 and subc-jobobject 0.2.6 for Windows operator-app launches from the daemon's root job.

## 0.24.138

- Requires subc-daemon 0.64.12, subc-control 0.50.2 and subc-client-rs 0.50.4 (`app.confirm` `approve_grant`). No change of its own.

## 0.24.137

- `ck daemon upgrade --in-place` reports `failed` (exit 4) with reason
  `daemon_restarted_cold`, the old and new daemon pids and the attempt id when
  a new daemon started after the call, instead of waiting 60 s and printing
  `unknown`. When the outcome is `unknown` it prints what it last saw: daemon
  pid, `last_upgrade` and elapsed time.
- Requires subc-daemon 0.64.10 (cold restart after an unfinished resume).

## 0.24.136

- Tests only: observe the swap drain notice before the fixture's short child
  exit budget can end, without changing daemon behavior or timeouts.

## 0.24.135

- On Linux, setup and upgrade install the Alfonso Desktop PDF helper when the
  release archive includes it. Archives without it still work, and upgrade
  undo restores the previous helper state.

## 0.24.134

- Requires subc-daemon 0.64.5 (published project-layer edit plan samples).

## 0.24.133

- `ck <domain>` names why the managed bin folder looked empty instead of
  reporting a missing binary: when the CortexKit bin folder cannot be listed,
  or a `ck-<domain>` entry found there cannot be read, the unknown-command
  error says so with the operating-system reason.

## 0.24.132

- Use daemon 0.64.3, which keeps a carried module whose resume arrives while the configuration owner is busy.
- Keep accounts without a quota plan out of all `ck quota` tables, including verbose and provider-specific views. They still count as not configured, and JSON output is unchanged.

## 0.24.131

- Tests only: the doctor full-retry timeout test gives its first full check 5 s to finish, so a
  slow runner's cold start no longer times out the wrong check.

## 0.24.130

- Use daemon 0.64.0, which preserves qualifying first-party marks across in-place upgrades.

## 0.24.129

- Setup and upgrade write one signed release index under the install home's
  `release-index/` directory before placing managed modules and the desktop app.
  On rollback, the install journal restores the previous release-index pointer.
  After commit, the installer keeps the newest five indexes and any older index
  that verifies an installed managed binary.

## 0.24.128

- `ck doctor` gives saved-update cleanup its own deadline and preserves its findings if the subsequent window read times out. If cleanup itself times out, doctor reports it and does not offer undo based on a potentially incomplete sweep.

## 0.24.127

- `ck setup` installs the CortexKit account command from its signed release so a second computer can join. The account command appears as a required setup part and needs Credential Vault 0.5.0 or later.

## 0.24.126

- Build against the daemon, client, and control releases that support confirmation before approving a request from another computer.

## 0.24.125

- Build against subc-daemon 0.61.0, which lists installed modules in the catalog.

## 0.24.124

- Unattended `ck setup` and `ck upgrade` make the computer its own message hub if no hub is selected and the message bus confirms it has never linked to one. Existing links and `ck setup --add-computer` keep their behavior. Upgrade reports the hub step separately without rolling back a successful install if the step fails.

## 0.24.123

- Add `ck app open` and Linux app verification diagnostics in `ck doctor`. On Linux, explicitly selecting Alfonso Desktop in `ck setup` installs the app, its page-view helper, and a desktop launcher. Setup and upgrade keep the signed release index used to verify the app. Windows and Linux support `ck app trust`, `ck app list`, and revocation by checksum prefix or path; `ck doctor` reports daemon app launch reasons.

## 0.24.122

- `ck setup --choose` lets you add and remove modules from an installed stack through a checklist in either terminal renderer or `ck setup --stream`. Required modules stay selected. Setup previews the changes, preserves settings and data when removing a module so you can re-add it, and rolls back unfinished work if you stop setup. The setup stream includes recordings for the checklist, confirmation, refusal, and stop paths.

## 0.24.121

- `ck hub status` identifies the selected hub and shows which computers are on it instead of reporting a move when none is in progress. If Connected Devices has no name for this computer, the settled view uses its system name when available.

## 0.24.120

- `ck setup` on a first computer explains the Credential Vault and the recovery key on two screens before the 24 words, with "Show my recovery key" and "Skip for now". The words start on an empty terminal screen and end with "Press Enter when you've written them down." The password-protected file option is no longer offered during setup; the Alfonso app keeps the recovery key as a passkey file instead.

## 0.24.119

- `ck setup --stream` gives next steps in plain language for apps instead of asking people to run terminal commands. Interactive terminal setup keeps its command advice.

## 0.24.118

- `ck hub help windows-roaming` shows how to move an existing Windows message hub from the Roaming folder to Local, even when the daemon is down. After the move, `ck setup` points the hub entry at the Local configuration and starts the bus and hub again, and setup reports the move instead of waiting when ck-bus refuses to start.

## 0.24.117

- `ck setup` no longer labels Model Catalog, AI Model Routing and Model Runner "still being tested on Windows"; they install on Windows like every other module.

## 0.24.116

- `ck setup` on Windows suppresses PowerShell download progress so it no longer writes over the setup screen.
- The Windows daemon starts without opening a console window at logon or when started by Task Scheduler.

## 0.24.115

- `ck setup` on Windows no longer tells people to start Agent Coordination for the shared agents and projects registry: setup doesn't offer it on Windows yet, so the summary says so.

## 0.24.114

- `ck setup --stream`: a `plan` row's `name` is the part's plain name ("Credential Vault"), and the new `module_id` member carries the id (`claustrum`, `subconscious` for the daemon). The terminal keeps its "Name (id)" labels.

## 0.24.113

- Record byte-for-byte JSON samples and exit codes for `ck stack status` and `ck stack start`.

## 0.24.112

- Remember when you keep current safety settings, and group the chooser's highlights by module without repeating lines.

## 0.24.111

- `ck setup` on Windows sees the daemon's scheduled task as running. It matched `status: running`, but schtasks pads that row (`Status:        Running`), so a fresh install stopped at the daemon with "candidate did not become ready".

## 0.24.110

- Give `ck config plan` 30 seconds to receive a plan or the daemon's typed timeout refusal.

## 0.24.109

- `ck setup` on a fresh computer grants AFT and Magic Context their vault access right after the Credential Vault is installed, not while placing them, when `ck auth` does not exist yet. Before this, a fresh install stopped at AFT. Without a vault, no part asks for grants.

## 0.24.108

- Add `ck setup --stream` for interactive setup over JSON Lines, including
  progress, choices, and private input for importing an existing recovery key.

## 0.24.107

- Offer to create or import a Credential Vault recovery key during interactive setup.

## 0.24.106

- Install Magic Context without probing for or converting its standalone plugin store.
  `ck setup aft --convert` still requires confirmation.

## 0.24.105

- Show the daemon's safety card sentences and nutshell, and record the answer
  through the daemon when supported. Keep the local marker fallback for older daemons.

## 0.24.104

- Give each test kit a random short socket directory, so two test processes never pick the same
  `/tmp/ckk-*` name.

## 0.24.103

- Add `ck safety` to show and change the daemon safety level and report whether
  settings approvals are protected by a key. Let setup choose a level.
- Request module control approval in setup and upgrade when required. Report the
  daemon version and block undo to versions that cannot read newer approval records.

## 0.24.102

- Keep `ck health` text metric ordering stable across builds with different JSON map features.

## 0.24.101

- `ck setup` grants AFT and Magic Context `list` and `read` on the vault's `embedding-provider`
  group, so search by meaning can use a hosted embedding or rerank key even when the modules'
  own declared grants haven't reached the vault.

## 0.24.100

- Raise the minimum `subc-control` and `subc-client-rs` versions to the
  releases that read catalog lifecycle state. Daemon catalog replies are unchanged.

## 0.24.99

- `ck setup` on Linux accepts a module that hides its running image (the vault turns off
  its dumpable flag) when the daemon spawned it from the placed file after placement,
  instead of rolling the install back.

## 0.24.98

- `ck setup` installs AI Model Routing with Model Runner: Model Runner asks routing
  for an account before every run, so without it no run can start.

## 0.24.97

- Use the daemon's built-in list for setup's CortexKit module names, without
  changing the displayed names or upgrade behavior.

## 0.24.96

- On a Mac, setup recommends the Qwen3 embedding model with the GTE reranker.

## 0.24.95

- Stop installing `ck-synapse-opctl`, remove its managed copy when Synapse is
  upgraded, and show `ck synapse models download` for later model downloads.

## 0.24.94

- Share the merged log reader with the daemon without changing `ck module logs` output.

## 0.24.93

- Include the daemon's settings requirement and platform advice in configuration replies.

## 0.24.92

- Explain search by meaning during setup and offer runnable local embedding
  and reranking models with their source and download sizes.
- Start Connected Devices and retry account pairing once if the sign-in command
  reports that Connected Devices is unavailable.
- Require ck-ui 0.9.27.

## 0.24.91

- Let setup sign in, pair with existing computers, and join their message hub
  without leaving the operator to run three commands. Resume with `ck setup join`.
- Require ck-ui 0.9.25 for the Add a computer account states and terminal handoff.

## 0.24.90

- Check GPU support before enabling Local AI Engine and offer the local memory
  search model as a separate, optional download after setup installs the engine.
- Require ck-ui 0.9.24 for neutral setup rows on unsupported computers.
- Grant Connected Devices exact `read` on `signing:ck-account-machine:1`, so it can
  check that a joining computer pairs with this computer's own account key.

## 0.24.89

- Keep setup full screen when it opens from the app. If the screen can't
  open, record the reason in the setup log before using the plain renderer.
- Require subc-daemon 0.57.3 so in-place upgrades give slow announcement
  writers more time before restarting carried modules.

## 0.24.88

- Require ck-ui 0.9.22 so interactive setup reuses the app's terminal palette
  and selection and footer text stay readable on dark terminals.

## 0.24.87

- When the daemon service isn't installed, bare `ck` offers interactive setup
  and reopens the app after setup completes. Daemon commands tell you to run
  `ck setup` if they can't find a daemon and its service isn't installed.
- `ck setup` waits for this computer's own link to its new hub (`fed.hub_state=ok`),
  not only for the hub server (`fed.hub_setup=ready`), before turning on the
  shared registry, and allows 120 s for it. Hub credentials come only after
  that link, so the registry step no longer times out on a fresh computer.
- The app and `ck upgrade` check registered module versions before using
  saved install records or running `--version`. An unreadable version skips
  that program and any programs it must update with, not the entire check.

## 0.24.86

- Require subc-daemon 0.56.23, which tells opted-in modules when the daemon
  shutdown ends processes they keep across their own restarts.

## 0.24.85

- Setup no longer asks to enable GitHub agent policies during installation.
- Show hub and shared-registry setup as progress. Wait for the hub to finish
  starting before enabling the registry, and explain refusals in the summary
  while keeping the service's reply in the setup log.
- Install the command names declared by a module, such as `ck projects`, and
  update them when upgrading the module.
- Require ck-ui 0.9.19 so queued keys cannot dismiss setup questions or the
  summary before they can be read.

## 0.24.84

- Require subc-daemon 0.56.22, whose `route.open` answers a retryable
  `target_unavailable` when the target module restarts mid-open.

## 0.24.83

- On macOS, `ck setup` now asks you to sign in to the desktop before changing
  the installation if your desktop session is unavailable. The same guidance
  appears if the session disappears before the daemon can register.

## 0.24.82

- Require ck-ui 0.9.18 for the optional-motor, backup-enrollment and readable,
  groupable Activity presentation used by the terminal app.

## 0.24.81

- Interactive `ck setup` (stdin and stdout are terminals, no `--json`, `TERM` not
  `dumb`) runs in the `ck` terminal app's full screen: Install/Cancel and the
  first-or-add-computer question are choice lists, system prompts show in a
  panel, and the summary stays in the terminal after the screen closes. Every
  other run keeps the plain output unchanged.
- Add `SetupEvent::PromptEnded`, emitted when a daemon confirmation returns.

## 0.24.80

- `ck setup` creates the message-signing key and starts the message bus after the Credential Vault, before starting modules that use the bus. Connected Devices starts with built-in defaults instead of a generated federation profile.

## 0.24.79

- `ck setup` no longer tries to restart a newly installed module after rollback removes it.

## 0.24.78

- `ck setup` now presents a short part-by-part terminal screen, keeps detailed
  operations and child output in a private log, and announces system prompts.
- Remove the agent-connection instructions from setup's completion output.

## 0.24.77

- Tests: the terminal prompt helper allows a command 60 seconds to exit, because a loaded Windows runner can take most of the old 15 seconds just to start it under ConPTY.
- Tests: the in-place upgrade rig retries an upgrade the daemon refuses as `upgrade_busy` / `settings` while it is still delivering module settings after boot.

## 0.24.76

- Build against cortexkit-release-index 0.1.0 and subc-daemon 0.56.20.

## 0.24.75

- Operator-facing setup and upgrade text now calls the installed package CortexKit and the background program the daemon, without changing machine-facing component ids.
- Correct setup, doctor, upgrade, module-help, installer, and vault key-path guidance; use module display names in operator messages.

## 0.24.74

- Show help at the selected `ck` command before opening a connection or
  starting work. Name malformed options and point to that command's help.
- Refuse unsupported `--json` instead of silently printing text, and keep
  arguments after an external command name intact.

## 0.24.73

- `ck doctor --issue` previews can include the reporter's scrubbed words from stdin and show GitHub CLI sign-in state before confirmation.

## 0.24.72

- Tests: the in-place upgrade rig starts again on another port when a parallel test took the one it picked, instead of failing "daemon did not come up".

## 0.24.71

- The `ck doctor` GitHub HTTPS check now offers hybrid post-quantum
  `X25519MLKEM768` first, with classical `X25519` as a fallback.
- Build against subc-protocol 0.39.2, subc-control 0.47.3 and subc-daemon 0.56.10.

## 0.24.70

- Build against subc-transport 0.19.1 and subc-daemon 0.56.6.

## 0.24.69

- Build against subc-protocol 0.39.1, subc-control 0.47.2 and subc-daemon 0.56.5
  (optional operation titles, groups and dependencies).

## 0.24.68

- Test `ck hub join --cancel` against recorded replies and check that a cancelled join can be reviewed again without switching hubs.

## 0.24.67

- Build against subc-daemon 0.56.4. The Linux upgrade race tests use small
  pathname replacements and report the daemon's thread states on timeout.

## 0.24.66

- `ck hub join --cancel` cancels a confirmed hub join before it starts changing keys or records.

## 0.24.65

- Builds against subc-client-rs 0.47.2, subc-control 0.47.1 and subc-daemon 0.56.3.

## 0.24.64

- `ck hub join` lists the agents staying in the old fleet, marks returning agents, and shows how recently agent locations were checked. It reports agent renames and explains additional join refusals.

## 0.24.63

- The test stub can crash in its first process only (`FAKE_AFT_CRASH_ONCE_PATH`), so the respawn-survival test no longer races the replacement's own crash timer on slow runners.

## 0.24.62

- Use `subc-daemon` 0.56.0 and update tests and the Rust SDK sample to the
  re-released connection SDK.

## 0.24.61

- Refresh eleven built-in module display names in `ck setup` and `ck doctor`
  without changing module IDs, catalog-name precedence, or upgrade eligibility.

## 0.24.60

- `ck setup` and `ck doctor` call Thalamus "Third-Party Harnesses", its agreed
  plain name, instead of "Agent Harnesses".

## 0.24.59

- `ck doctor` names modules by their catalog `display_name`, falling back to
  ck's built-in names for modules that declare none. Those built-in names gain
  "Code Tools" (was "AFT"), "Usage Limits", "Memory", "Remote Builds", "Local
  Models" and "Chat Delivery". Its module health line is the module's `summary`, else a fixed line
  for the status; the module's `detail` moves to `--verbose` and `--json`.
- `ck health` and `ck health <id>` show the same health line instead of the
  module's `detail`, which `--verbose` still shows.

## 0.24.58

- Test doctor program error classifications separately from the short timeout used by the sleeping fixture.

## 0.24.57

- Update workspace dependencies for the new protocol and control wire releases.

## 0.24.56

- Protect the `ck-subc` startup thread, Tokio runtime workers and blocking-pool
  threads on Windows.

## 0.24.55

- `ck hub status` shows “on the hub” (`on_hub` in JSON) for linked computers
  with Entorhinal installed when no new hub ID is known.

## 0.24.54

- `ck upgrade` waits for a restarted daemon to publish its identity before
  marking its activation done.

## 0.24.53

- Build against the daemon's protected Windows module launcher and verify it
  against the native module process and its primary thread.

## 0.24.52

- `ck app trusted` labels its two times: when the build was made, and when it was
  trusted on this computer. The list used to show only the build time, unlabelled.

## 0.24.51

- Tests: the ckni JSON comparison waits for the daemon's first resource reading
  before it reads the module list twice.

## 0.24.50

- `ck setup` on Linux Arm and Windows Arm expects only `ck-synapse` and
  `ck-synapse-opctl` from Synapse's release: there is no GPU worker build for Arm.

## 0.24.49

- Require subc-client-rs 0.45.0.

## 0.24.48

- Build against subc-daemon 0.54.21.

## 0.24.47

- Manage Callosum, Thalamus, Prefrontal, Occipital, Colliculus, and Engram in
  `ck setup` and `ck upgrade` when their releases are available.
- Use the direct Apple Neural Engine worker from the macOS Synapse release
  instead of requiring the retired worker and unreleased assets.

## 0.24.46

- Show low disk space on the `ck` dashboard. `ck doctor` reports an error below
  2 GiB or 1% free on the data volume, and otherwise warns below 5 GiB.

## 0.24.45

- Use the operating system's computer name and show plain names for known
  modules in `ck doctor`, in the check stream and the readable output.
- Prefer a backtick-quoted `ck` command from module health details over the
  generic status command in `ck doctor`.

## 0.24.44

- Test only: the doctor program-pool test gives each wave a second of slack, so a
  slow runner no longer starts the second wave after the admission window.

## 0.24.43

- In `ck upgrade --undo`, announce the on-screen confirmation, explain stack
  stop failures, rediscover the restored daemon while it starts, and leave an
  already running restored daemon alone on retry. On macOS, check for
  survivors in the recorded process groups rather than across the system.

## 0.24.42

- Prepare a policy-root pin from a public key and key ID on computers that only verify signatures.

## 0.24.41

- Forward check-after events from nested fixes in `ck doctor --agent --json --stream`.

## 0.24.40

- On Windows, recognize and resume an interrupted `ck upgrade --undo` even
  while the exited process still has an open handle.

## 0.24.39

- Finish all approved `ck doctor --fix --stream` fixes even if the reader closes.

## 0.24.38

- Read module store formats from the signed release index. A malformed
  declaration refuses the affected module without rejecting the index.
- Record declared store formats during setup and upgrade, and prepare checked
  SQLite snapshots for store format changes.
- Back up managed upgrades before applying them. `ck upgrade --backup` and
  `--no-backup` answer the backup question, and previews report the backup size.
- Undo the newest backed upgrade with `ck upgrade --undo`, or use `--list`
  to see saved updates and `--forget` to close them without restoring files.
- Expire saved upgrades after a healthy day or after seven days, and reclaim
  older backups when disk space is low. Doctor reports unhealthy updates and
  backups closed early for space.
- Doctor no longer asks you to keep updates. It points to `ck upgrade --undo`
  when the affected update can be undone next, or names the newer updates first.
- Let fleet drivers record cuts and placements in one saved update, and remove
  the `ck window` commands in favor of `ck upgrade --undo`.
- Document the JSON reports for upgrade and undo. Older `ck` versions can still
  read the journals and inventory written by a backed upgrade.
- Correct the doctor stream fix samples to show findings that remain after a
  refused fix or a skipped stale plan.

## 0.24.37

- `ck upgrade` extracts release archives itself instead of running PowerShell or unzip.

## 0.24.36

- Allow only the `ck-subc-under-test` target to opt in to test operator-app
  route stamping.

## 0.24.35

- Build against subc-transport 0.18.3 (a test-only change there).

## 0.24.34

- Add live JSON Lines output to `ck doctor --json --stream`, with optional
  evidence and a failure file to prioritize the module a user came from.
- Distinguish the module ID in a `--from` file from the `ck` owner label on
  stack and fleet findings.
- Use module display names in plain doctor output when available.
- Apply selected doctor stream fixes after one OS confirmation for the batch,
  recheck each approved plan before applying it, and stream the checks after.
- `ck doctor --agent --stream` runs the pinned rescue assistant as a talk:
  consent-bound prompts, API-key sign-in read from stdin and kept out of
  arguments, environment and logs.
- Fixes the assistant proposes in a talk run in a worker the talk owns, with
  the person's usual confirmation; an approved fix finishes even if the
  assistant is stopped.
- `ck doctor --issue --json --stream` previews the report, and `--submit <digest>` files it after
  confirmation, refusing if the snapshot changed in between.
- Document the doctor stream for apps and publish byte-checked samples of
  checks, fixes, assistant talks, and issue previews and submissions.
- Verify supervisor state before a needs-stop doctor stream repair, and restore
  modules the repair stopped.
- Send the approved doctor stream issue body directly to GitHub CLI on stdin.
- Name selected fixes and issue targets in the system confirmation prompt.
- Redact previously saved rescue API keys from doctor talk output.
- Redact free-text secrets in the `--from` record before composing rescue context.
- Report macOS authentication refusals as declined in doctor stream confirmations.

## 0.24.33

- Keep the daemon's loopback TCP port reserved through an in-place upgrade on
  Linux and macOS.

## 0.24.32

- Add `ck app trust`, `ck app trusted`, and `ck app untrust` for managing
  macOS desktop development builds over the local daemon connection.

## 0.24.31

- Test-only: the in-place upgrade tests connect clients with the long wait
  budget while the daemon under test hashes a candidate image, so a loaded
  CI runner doesn't time out the two-second test handshake.

## 0.24.30

- Name what `ck setup` and `ck upgrade` found when they leave a hand-made
  message bus alone: the `ckbus` or `nats-server` entry names its fix, and a
  NATS install file or the legacy vault-held operator root is named as found.

## 0.24.29

- Summarize `ck doctor` checks in plain language with next commands. Use
  `--verbose` to read every note and `--report` for private diagnostic details.
- Use registered `doctor/v1` claims to distinguish failed checks from modules
  that do not provide checks yet. Valid reports still work without a claim.

## 0.24.28

- `ck policy-root set` reads the public key through `ck auth`, without a vault
  read grant, and reports why the vault could not provide it.

## 0.24.27

- Show live module-entry changes in `ck module rescan`. Use the daemon’s own
  PID and uptime in CLI status headers.

## 0.24.26

- Let `ck window revert` and `ck stack stop`/`start` use a customized daemon
  start file if it still starts this install's daemon with the setup arguments.
  Refusals say which setting differs and how to repair it.

## 0.24.25

- Test-only: `ck setup` output tests stub `loginctl` so they do not depend on
  the host's linger setting, and check that the hint appears only for `Linger=no`.

## 0.24.24

- Test-only: the doctor program-pool test gives its twelve quick checks
  limits that only a hung pool would reach, so a slow runner that takes more
  than 450 ms to start a check no longer fails it.

## 0.24.23

- Bundle SQLite 3.54.1 via rusqlite 0.43 to include the WAL-reset fix.

## 0.24.22

- Pin Entorhinal's tagged `hub-join-v1` wire samples beside the hub-move
  vectors and replay them in the `ck hub join` tests, so a change on
  Entorhinal's side breaks the tests instead of a live join.

## 0.24.21

- Use `ck hub join` on the computer giving up its hub to review and confirm
  which shared records it will add to the fleet.
- `ckni --json` labels `hub move` results `ck.hub.move/v1` and `hub join`
  results `ck.hub.join/v1`; `hub status` keeps `ck.hub.status/v1`.
- `ck setup` no longer writes `fusiform.jsonc`; Fusiform uses the CortexKit model
  store by default.
- Require subc-client-rs 0.44.2.

## 0.24.20

- Move the message-bus hub to another paired computer with `ck hub move`, and
  read each computer's progress without starting a move with `ck hub status`.
- Require subc-client-rs 0.44.1.

## 0.24.19

- Require subc-client-rs 0.44.0 for SDK tests and ck-ui 0.9.10 for the dashboard.

## 0.24.18

- Test builds can widen the bare `ck` dashboard's two-second daemon probe, so
  the live-daemon dashboard tests no longer render a healthy daemon as stopped
  on a loaded CI runner. Shipped `ck` is unchanged.

## 0.24.17

- Set up a message-bus hub and shared registry on the first computer. Guide
  additional computers through pairing, and call out missing hubs in `ck doctor`.
  Unattended setup without a computer choice skips the hub step, not the install.
- Let `ck upgrade` set up the hub on an existing lone computer or finish
  bootstrapping its existing self hub.

## 0.24.16

- On Windows, briefly retry install-journal file operations blocked by sharing
  or lock violations so transient file users do not interrupt setup or rollback.

## 0.24.15

- On Windows, make new setup and upgrade data, staging, and private parent
  directories owner-only even when their parents are shared. Leave existing
  data and parent directory permissions alone.

## 0.24.14

- Refuse to use a rescue credential with another hard link on Windows.

## 0.24.13

- Run `ck doctor` checks and repairs natively on Windows.
- Extract the pinned Windows Node distribution ZIP safely when installing the
  rescue agent.

## 0.24.12

- Let `ck upgrade` and the terminal update wizard proceed when the ownership
  check reports only informational notes.
- Refuse upgrades before any writes if a signed release is missing a required
  program for the current platform.

## 0.24.11

- Preserve installer inventory bytes when an otherwise unchanged message-bus
  setup sets and clears its activation recovery flag.
- Keep Windows scheduled-task ownership independent of JSON key order and the
  order of settings that Task Scheduler treats as unordered.

## 0.24.10

- Test-only: Give answering doctor fixtures time to run on a busy test runner
  while keeping short deadlines for intentionally blocked checks.

## 0.24.9

- Release restart-window locks when their guards end, even if a concurrently
  forked child has not yet executed its new program.

## 0.24.8

- Add the message-bus trust preparation for setup: check ownership, ensure
  vault keys and grants, and sign validated ceremony inputs with a one-time root.
- Journal the managed NATS and ckbus entries, recover interrupted activations,
  and verify both modules are live and healthy before clearing pending activation.
- Install ck-bus with Core and configure it after vault grants. Setup requires
  Claustrum 0.4.0 or later and never runs an unowned ck-bus.
- `ck upgrade` also places ck-bus and configures the message bus after the vault
  grants, on the daemon it was pointed at, and refuses a signed release that has
  no ck-bus file. Release archives now include ck-bus.

## 0.24.7

- Install Basal (Automations) with `ck setup` and upgrade its module and worker
  together with `ck upgrade`.

## 0.24.6

- Test-only: the installer crash tests wait for the installer to reach its crash point
  instead of giving up after 15 seconds, and send its output to files rather than pipes
  nobody reads, so a loaded runner can't fail them.

## 0.24.5

- Add `ck setup share-keys` to exchange Broca deployment keys between verified
  paired computers. Setup still creates a local key but no longer pins its ID
  in Broca settings.

## 0.24.4

- Require subc-daemon 0.54.4 so `ck module rescan` applies drain timeout edits
  to subsequent drains without a module or daemon restart.

## 0.24.3

- Install and upgrade Plexus with its admin command and a verified, journaled
  connector catalog. Setup ensures the two vault category grants and offers
  to enable signed GitHub agent policies after Plexus holds its connector lease.

## 0.24.2

- Show why a previous instance blocks a module in `ck module list`, including
  the surviving process ID when a container remains after a daemon crash.
- Require subc-daemon 0.54.3, which resumes modules that keep their container
  across restarts during an in-place upgrade. Test-only: cover that resume end
  to end, including a module that restarted inside its container.

## 0.24.1

- Have `ck setup` and `ck upgrade` add `registration_channel: true` to managed
  subc module entries that don't already declare a value.

## 0.24.0

- Make bare `ck setup` select every available component and explain what it
  leaves out. Explicit selections include their dependencies automatically.
- Add setup support for fusiform, cingulate, entorhinal, astrocyte, striatum,
  broca, and cerebellum.
- Let setup retain individual inventory rows across interrupted installs and
  publish new settings files without replacing an existing entry.
- Ensure the new components' vault grants, Broca's deployment key, and
  Fusiform and Cerebellum settings during setup without overwriting user files.
- Register Cerebellum's native host on macOS and verify, install, and recover
  its Chrome extension independently of the program transaction.
- Upgrade the new components' owned programs and point to setup for missing
  commands or a Chrome extension refresh. Verify Cerebellum's native host
  by archive digest without running a version probe at setup or upgrade.
- Recover interrupted Chrome extension installs during uninstall and remove
  only the extension tree setup owns. Keep module settings, vault records and
  grants, and Chrome's native-messaging manifest.
- Require subc-daemon 0.54.1, which exposes the default data-home resolver.

## 0.23.2

- Require subc-daemon 0.54.0 for narrow flow-scope authority.

## 0.23.1

- Cancel a stopped module's full doctor check on Ctrl-C and restart the module
  after the check process is reaped, without waiting for the check's deadline.

## 0.23.0

- Add `ck doctor --full` via cortexkit-doctor 0.3.0. Full module checks run one
  at a time, report which mode ran, and can stop and restart a module with consent.

## 0.22.3

- Use subc-daemon 0.53.3, which delivers Windows launch nonces only by pipe.
  The module status test checks that the environment copy is disabled.
- Require subc-client-rs 0.43.0 and ck-ui 0.9.9.

## 0.22.2

- Use cortexkit-doctor 0.2.0 for module launch diagnostics and sanitized local-only issue reports.

## 0.22.1

- Keep stack daemon checks and doctor CPU samples bound to the same process
  when Linux adjusts its wall clock.

## 0.22.0

- Add module program checks and consented repairs to the doctor library.
- `ck doctor` shows module program findings even when the daemon is down.
  `--fix` asks before applying module repairs, and `--issue` saves sanitized
  module reports and can file them in public GitHub repositories with consent.
- Rust API break: `Layer` and `FixSkip` gain `ModuleProgram` and `Interrupted`,
  respectively, and `Finding`, `DoctorReport`, and `FixReport` gain fields.
- Additive doctor report JSON: program runs include `modules`, program findings
  include `fix`, and fix reports include `module_fixes`.

## 0.21.59

- Show the accepting drain phase in `ck module list` without changing the supervisor state string.

## 0.21.58

- Require subc-daemon 0.52.0.

## 0.21.57

- Require subc-daemon 0.51.0.

## 0.21.56

- Require subc-daemon 0.50.66 for synchronized in-place upgrade tests.

## 0.21.55

- Briefly retry `ck daemon upgrade --in-place`'s initial identity lookup while
  a cold-booted daemon hashes its executable. Require subc-daemon 0.50.65.

## 0.21.54

- Require subc-daemon 0.50.64, subc-control 0.42.10 and subc-client-rs 0.41.16
  for settings plan views that report whether the store was unstamped.

## 0.21.53

- Add `ck daemon upgrade --in-place` to replace a running Linux or macOS
  daemon and report the confirmed outcome and disposition of its modules.
- Resume from authenticated daemon handover records (format version 2). The
  offline `ck-subc --build-info` probe advertises the supported format without
  starting a daemon, and only the daemon entry point can take ownership of
  inherited descriptors.
- Require subc-daemon 0.50.63, subc-control 0.42.9, subc-client-rs 0.41.15,
  subc-os 0.1.54 and subc-protocol 0.37.9.

## 0.21.52

- Add `ck config revert <digest>` to drop a pending file-capture plan and
  restore its approved settings without overwriting newer edits.
- Require subc-daemon 0.50.62, subc-control 0.42.8 and subc-client-rs 0.41.14.

## 0.21.51

- Require subc-daemon 0.50.61.

## 0.21.50

- Require subc-daemon 0.50.58.

## 0.21.49

- Show the opener for each route in `ck routes` plain and JSON output.
- Require subc-daemon 0.50.57, subc-control 0.42.7 and subc-os 0.1.52.

## 0.21.48

- Test doctor module-state mapping independently of RPC worker deadlines.
- Wait for the installer crash marker or child exit instead of timing out slow publication.
- Release rescue installer locks before sign-in even if a concurrent fork inherited a descriptor.

## 0.21.47

- Expose the mapping from managed program names to daemon supervisor IDs through
  `setup::supervised_module_ids`.
- Add the standalone doctor rescue library with pinned Pi and Node installed
  for Pi only, protected sign-in and session files, and local credential removal.
- Add `ck doctor --agent` to open Pi with a local diagnostic report and rescue
  guide, and `ck doctor --agent --forget` to remove the rescue login.

## 0.21.46

- Add `ck doctor` to diagnose the stack even when the daemon is down, write a
  local report on request, and offer to restore files and stores replaced by an update.

## 0.21.45

- Shorten the intentional no-reply CLI test with a test-support operator budget
  override. Shipped `ck` still reserves 290 seconds for the operator response.
- Require subc-daemon 0.50.47.

## 0.21.44

- Fix `ck window` protection checks against running daemons by querying
  `config.status` over the owner-local connection. Require subc-client-rs 0.41.13.

## 0.21.43

- Add the stack stop, start and status implementation for the `ck` dispatcher,
  including manager observation, presence approval and read-only process checks
  using subc-daemon 0.50.46's reader for the daemon's persisted child-process roster.
- Report running degraded modules and their notes without failing the stack start.
- Add durable placement windows with separate journals, recorded owners and saved copies.
- Take ownership of store snapshots by rename when the window is on the same filesystem.
- Revert placement windows explicitly, preserving displaced bundles and store data
  and resuming interrupted restores before restarting the stack.
- Add the built-in `ck stack` and `ck window` commands and document their JSON
  completion and status reports for `ck` and `ckni`.

## 0.21.42

- Require subc-daemon 0.50.45 to avoid redundant project settings validation.

## 0.21.41

- Require ck-ui 0.9.7 so `ck` shows modules stopping and prevents duplicate
  Start or Stop requests while a stop is in flight.

## 0.21.40

- Require subc-daemon 0.50.43 for empty-object source attribution in settings replies.

## 0.21.39

- During setup and upgrade, grant Entorhinal exact `read` and `sign` on `signing:fleet-record:1`.

## 0.21.38

- Preserve the refused project settings file's layer and path in human and JSON
  `ck config status` output. Require subc-control 0.42.6, subc-client-rs 0.41.10,
  and subc-daemon 0.50.36.

## 0.21.37

- `ck module status` tests no longer hash the test executable as the daemon's
  running image. The exact status fixture checks live reader-wait counts
  separately from the stable output.

## 0.21.36

- `ck config status` includes the daemon's settings file diagnostics in its JSON
  output. Require subc-daemon 0.50.33 and subc-control 0.42.5.
- Require subc-client-rs 0.41.9.

## 0.21.35

- The installer's test crash point publishes its marker file with its contents in
  one step, so a test can't read an empty marker.
- Require subc-daemon 0.50.32.

## 0.21.34

- Setup, upgrade, uninstall and both install scripts use one locked write-ahead
  journal. A retry finishes a transaction only when the journal records its
  complete plan and recovery verifies the changes. Otherwise it restores the
  prior installation without starting a daemon that was previously stopped. On
  Windows, mapped executables move aside before replacement, and closed journals
  with in-use files wait for cleanup without blocking subsequent installs. The
  lock is released while awaiting confirmation. Setup honors an absolute
  `XDG_CONFIG_HOME` for the systemd user unit and checks the loaded path. Shell
  profile updates preserve mode and symlinks, but not hard-link identity, ACLs,
  extended attributes or group ownership. CLI discovery skips unreachable
  implicit connection files but stops on authentication failure. Log tailing
  bounds the sort and follows from the initial read, buffering partial lines.
  Requires subc-os 0.1.50 and subc-transport 0.18.2.
- An app upgrade that does not need to recover an activation no longer loads
  daemon connection details before checking installation ownership.

## 0.21.32

- Add `ck policy-root show`, `set` and `recover` for the daemon's agent policy
  trust root. Setting or recovering a root prepares a plan for approval.
- Require subc-daemon 0.50.27.

## 0.21.31

- `ck health <id>` names the nested metric groups of a module that headlines none,
  instead of printing "metrics: none" (requires ck-ui 0.9.6).

## 0.21.30

- Require subc-daemon 0.50.25 and subc-os 0.1.48.
- During setup and upgrade, grant ck-bus exact `open` on `kem:bus-seal:1` and exact `sign` on `signing:msgsig`, and grant Callosum exact `read` on `kem:bus-seal:1`, `kem:fleet-epoch-wrap:1` and `signing:fleet-record:1`.

## 0.21.29

- Requires subc-daemon 0.50.23 (stamped delivery of project settings tuples).

## 0.21.28

- Requires subc-daemon 0.50.22 (the router audit fixes).

## 0.21.27

- Test fixtures: the fake module stub can start helpers outside its process group, so
  supervision tests can exercise stale registrations and pipes held past a group's exit.

## 0.21.26

- Grant ck-bus read and sign access to the federation-account signing key during setup and upgrade.

## 0.21.25

- The macOS daemon app is now named Subconscious.

## 0.21.24

- Setup and upgrade grant the message module read/sign access to the bus leaf, hub operator, hub account and hub TLS signing keys and the hosted hub token audience through the installed vault CLI, including on already-current installs. Add an enabled `nats-hub` entry that idles until ck-bus says this computer is the hub, without changing an existing entry, and remove only the entry added by the failed run on Core rollback.

## 0.21.23

- Keep CLI file-based planning compatible with edit-plan request members; require subc-control 0.42.0, subc-daemon 0.50.0, subc-client-rs 0.41.2, ck-ui 0.9.4 and subc-os 0.1.42.
- Test-only: budget daemon configuration rescan and restart RPC replies for child admission rather than a plain frame read, while retaining the short deadline for ordinary reads.

## 0.21.22

- Test-only: compare NATS executable paths with native path components and construct operator-program fixtures through JSON fields so Windows separators cannot bypass the intended refusal assertion. Run the macOS bundle LaunchAgent path test only on macOS.

## 0.21.21

- Keep the daemon configuration path fixed when constructing an upgrade backend. Isolated installations and tests no longer fall back to the current user's configuration when their inventory has no configuration record.

## 0.21.20

- Install the paired NATS wrapper and engine with Core. Setup does not create a message bus; an existing one moves to the new server without moving its config or JetStream store. Restore the previous entry and stock server on rollback.
- Require the co-shipped daemon 0.49.5 and OS helpers 0.1.41 for the managed daemon installation and lifecycle paths.

## 0.21.19

- On macOS, `ck setup` and `ck upgrade` install the daemon as a signed app bundle in the data directory's `apps` folder. Verify its signature and embedded application identifier before replacement, remove the legacy bare executable only after the new daemon passes verification, and restore the previous bundle or bare binary and LaunchAgent if activation fails. Linux and Windows retain their existing executable paths.

## 0.21.18

- Test-only: the `ck module check-script` tests write their fake runners through a short-lived
  `sh`, so another test thread's fork can't inherit a writable descriptor and make the exec fail
  with "Text file busy" on Linux.

## 0.21.17

- Ship the pinned Python script runner with Core on macOS arm64, Linux x64/arm64,
  and Windows x64/arm64, with compiled-code-only hardened-runtime signing on macOS.
- Setup and upgrade install the Python runner from the signed release index and
  verify its downloaded archive before placement.
  Older Core installs remain recognized, and rollback restores a missing runner.

## 0.21.16

- Require Rust client 0.41.0 for the public registration-channel adoption API.
- Raise the daemon requirement to 0.49.0 for opt-in phone build facts on route
  binds, and align the co-bumped protocol and Rust client requirements.
- Raise subc-control to 0.41 and subc-daemon to 0.49 for scope lifecycle watches, with matching minimum dependency versions for the Rust SDK and sibling crates; no direct behavior changes.

## 0.21.15

- Select the installed Python script runner for `ck module check-script` files
  ending in `.py` or `.pyz`, or override selection with `--runtime bun|python`.
  Other extensions continue to use Bun. Strip runtime startup environment
  settings before invoking either runner's check mode.
- Require subc-daemon 0.48.0 for typed script runtime selection and Python
  admission, launch, and status support.
- Show unapplied module-entry fields and their activation boundaries in rescan
  tables and module status; JSON preserves the optional control diagnostics.
- Raise the control requirement to 0.40.2.

## 0.21.14

- Ship the pinned Bun script runner beside Core on darwin-arm64, Linux x64/arm64,
  and Windows x64/arm64, with JIT-only hardened-runtime signing on macOS.
- Install the runner through setup and upgrade's verified companion path. Older
  Core installs remain recognized, and rolling back a new runner restores absence.

## 0.21.13

- Raise the Rust client requirement to 0.40.2 and UI to 0.9.2 for process-local
  module re-exports.

## 0.21.12

- Raise the Rust client requirement to 0.40.1 for additive module control hooks.

## 0.21.11

- Add `ck module check-script <file>` using the runner installed beside ck,
  without requiring a running daemon.
- Show a script module's runtime, content digest, size, and review status.

## 0.21.10

- Tests only: the setup fixtures write the config store argument that 0.21.9
  installs, and one Windows path assertion uses the same path resolution as
  the renderer. No change to the shipped CLI.

## 0.21.9

- Pin the daemon configuration store's absolute path in installed launchd,
  systemd and Task Scheduler definitions, beneath the private data directory.
  Windows uses machine-local application data rather than roaming data.
- Restore the saved service definition when rolling back a daemon upgrade, so
  older daemons are not restarted with arguments they do not recognize.

## 0.21.8

- Build with subc-daemon 0.46.1: a `ck-subc` signed with an Apple Development
  certificate starts with its config store verified rather than in recovery.

## 0.21.7

- Accept an optional offline manifest for `ck config place-program`, carrying
  development origin evidence without executing the program or granting approval.
- Require daemon 0.46, client/control 0.40 and UI 0.9 for the first-party mark
  release. These dependency types are internal to the CLI and setup API.

## 0.21.6

- Add `ck config` status, plan, apply-by-digest, stamp, unstamp, history and
  rollback commands. The gate ships with the stamp off: unstamped installs
  behave as before, and editing a file does not approve it while stamped.
  Configure one absolute `ck-subc --config-store-root` service argument to open
  the approved store; embedded or standalone daemons without a root open none.
- Review an immutable plan before applying its digest. Stamping and changes to
  the consent module require trusted desktop review and interactive OS presence;
  other eligible changes can use bounded OS confirmation or phone consent.
  Approval records a generation, not a promise that every module has applied it.
  Status distinguishes pending delivery, active configuration, recovery and
  daemon settings requiring a restart. An uncertain commit is not retried.
- Stamped startup uses the last active approved daemon configuration, not edited
  live files. Rollback uses retained configuration bytes and freshly checks
  programs at the restored paths; program changes require review again.
- Support child-bound registration over the daemon's private inherited channel
  and explicit provider claims. Upgrade supervised module SDKs and enable their
  registration-channel support before stamping: stamped script entry points are
  refused. The development-only program-placement command records an unapproved
  placement and cannot replace production approval.

## 0.21.5

- Configure the reserved, supervised MCP gateway during core setup, including repair of older installs missing its entry, and rescan the daemon after core configuration.
- List only optional modules available to add on this host in bare setup and dry-run output, without prompting for a selection. Correct the Insula note: cookies come only from vault deposits on every OS, never browser stores.

## 0.21.4

- Raise dependency pins to subc-daemon 0.44.9, subc-client-rs 0.38.4, subc-control 0.38.3 and subc-protocol 0.36.3.

## 0.21.3

- Require subc-client-rs 0.38.0 for scoped managed calls and watches. This dependency-only patch keeps wire behavior unchanged.

## 0.21.2

- Test-only: accept a pre-fetched, SHA-256-verified published ck-auth archive so Linux CI can cache the pinned release without changing bootstrap coverage. Cache the pinned nats-server archive in CI as well, with checksum verification and download retries on cache misses.

## 0.21.1

- Refresh the daemon, control, Rust-client and UI requirements for extensible supervisor resources. CLI and executable behavior is unchanged.

## 0.21.0

- Adopt the coordinated protocol 0.36 scope-type dependency family. **Rust migration:** add a wildcard arm to any `ScopeKind` match; `ScopeKind` is now non-exhaustive and includes `Federated`. Existing wire traffic to non-declaring providers is unchanged.

## 0.20.162

- Show cumulative tree CPU separately from own-process resources; prefix only CPU lower bounds with `≥`. Stopped modules report `not running`, distinct from a pending first measurement.
- `ck module list` can briefly show an unknown reload verdict immediately after a module starts while the daemon finishes its bounded image observation. Per-process resource readings take priority over optional tree diagnostics.
- Show `not measured yet` for a new daemon's pending tree measurement, retaining `not reported by this daemon` for older daemons. Unknown unavailability reasons render as `not measured` without guessing a cause.
- Read the new cumulative tree resource field when displaying module memory, retaining the process-only resource display. Update fixture expectations because tree replaces unavailable memory-only subtree readings on non-container platforms.

## 0.20.161

- Ship daemon 0.41.2 with validated optional module display names in `catalog.list`, and cover registration and catalog projection with an isolated child-daemon integration test. Refresh co-bumped wire-crate requirements.

## 0.20.160

- Require subc-daemon 0.41 and subc-os 0.1.29 so opted-in modules keep their process
  containers and helpers across module replacements. Existing module specifications
  retain the default behavior: a replacement gets a fresh container.

## 0.20.159

- Adopt the updated route-open types without enabling busy refusals in existing CLI callers.
- Show nonzero per-module/principal busy refusals and reader waits exceeding five seconds in `ck module status`, including a separate control-operations row. Quiet modules retain their existing output; diagnostic JSON keys are sorted explicitly.

## 0.20.158

- `ck --json quota --redact` now exits with a usage error before connecting instead of printing the unredacted reply. JSON output keeps every account field; `--redact` applies to the text view only.
- `ck quota --redact` also masks account emails, account ids, organization names and credential labels inside a provider's error text, which could quote the account it is about.

## 0.20.157

- Add `ck setup operator-prompt [--uninstall]` for the current user's Linux polkit action. Terminal use runs interactive sudo; non-terminal use prints the complete administrator commands and policy without changing the system. Explain missing operator-prompt setup in CLI refusal messages.
- Explain why Linux operator prompts refuse daemons running as root. Require subc-daemon 0.39.2 and use subc-presence 0.2 for the CLI's Linux policy renderer.

## 0.20.156

- Test-only: Linux CI now runs the default `ck setup` vault path against the published ck-auth v0.3.0 with a real Secret Service on a private D-Bus session, in a clean home and in one holding an empty store left by an earlier refused setup. No change to `ck` itself.

## 0.20.155

- Fix `ck setup claustrum` failing on Linux and Windows by leaving the master key in the vault's OS key store unless `--key-path` is supplied. Preserve existing operator key paths and suggest a file outside the data folder when the OS key store is unavailable.
- Remove partial vault data after a refused bootstrap only when the vault directory did not exist before the attempt; existing vault directories are always left in place.

## 0.20.154

- Upgrade the daemon to 0.39 and Rust wire crates to their project-free identity releases. CLI management routes no longer claim the current directory as a project. For project-free openers, project attribution comes from an admitted session scope stamp.
- `subc-probe` no longer sends a project root. Its old `--root` flag is accepted but ignored; the probe opens unscoped routes with no project.

## 0.20.153

- Show memory including child processes and its source in `ck module status`. Versioned `ckni` JSON retains the optional subtree reading without changing the existing process counters.

## 0.20.152

- Announce daemon restarts immediately before setup and upgrade stop the runtime,
  tolerating old daemons and connection errors. Add the script-only command
  `ck daemon announce-restart`, which is left out of `ck daemon --help`. Requires subc-control 0.33.6 and subc-daemon 0.38.9.

## 0.20.151

- `ck module resources` and `ck module profile` read the value inside inspect 0.1.4's `{"result": ...}` reply, and `ck module profile` waits for the requested `seconds`, which now sits inside `params`.

## 0.20.150

- `ck module resources` and `ck module profile` send the standard management envelope, `{"method": ..., "params": {...}}`, matching inspect 0.1.3.

## 0.20.149

- Add `ck module resources` and `ck module profile <id> [--seconds N]` through
  the optional `inspect` module, with plain summaries and versioned ckni JSON.

## 0.20.148

- `ck` and `ckni` setup and upgrade output now uses the same checked stdout writes as other commands, exiting quietly with status 0 when a reader closes the pipe early on Unix or Windows.
- An empty install record is now covered for both `ck upgrade --check` and `ckni`: the summary explains that `ck upgrade` manages only what `ck setup` installed, never claims to be up to date, and makes no index request.

## 0.20.147

- `ck quota --redact` also hides a reading's stored-credential label
  (`credentialRef`), through ck-ui 0.2.11.

## 0.20.146

- When the release index omits Magic Context, `ck setup` treats its module as unavailable without failing and prints how to install the Magic Context plugin, which works without the module. A module release published later still installs normally.

## 0.20.145

- Builds against subc-daemon 0.38.0, whose shipped daemon serves a same-user local socket or pipe beside loopback TCP.
- Tests only: the daemon test kit gives each test a short private data home, so the run directory's local socket path fits the platform limit on every runner and `ck`'s pinned output is unchanged.

## 0.20.144

- Formatting only: one test binding reflowed by `cargo fmt`; no behaviour change.

## 0.20.143

- `ck module logs --since` now also filters the module's own log files: a line carrying its own timestamp is dropped when it is older than the window, even when the strict log grammar would not parse the rest of the line. Lines with no timestamp are shown as before.

## 0.20.142

- Removed an unused internal setup helper (`desired_values`, never called or exported); no behaviour change.

## 0.20.141

- In a terminal, `ck health` opens with a coloured one-line summary and lists
  only the modules that need attention; `--verbose` still lists every module.
  `ck module list` marks each status with a coloured glyph. Piped output and
  `--json` are unchanged.
- Activity names the subject module in a terminal and in `ckni` ("alpha
  restarted" instead of "module restarted"). Piped `ck` output is unchanged.
- `ck` exits 0 without an error when its reader closes early, as in
  `ck health | head -1`, instead of panicking on the broken pipe.

## 0.20.140

- `ck module restart`, `stop` and `start` no longer follow the module inline
  when `ck` itself runs inside a supervised module's process tree, for example
  from an agent's shell. Waiting there could hold up the very restart being
  watched, so `ck` prints the acknowledgement and says why it is not following.
  `--wait` still follows; `--no-wait` is unchanged.

## 0.20.139

- Terminal module restart, stop and start show live phases and an observed result.
  Ctrl-C stops watching without cancelling the daemon's action. `--no-wait`
  retains acknowledgement-only output; `--wait` also follows silently under
  piped `ck` and `ckni`, adding a plain summary and reporting unhealthy outcomes
  with exit code 1. `--wait --json` is a usage error.
- Accept `--drain-timeout-ms` as an alias for restart's `--drain-ms` and carry
  the override through the shared lifecycle follower.

## 0.20.138

- The daemon now recovers supervised subc children that never send HELLO; a real-daemon regression test covers killing, respawning, terminal reason and the warning log with isolated XDG directories. `ck module status` shows the last exit's supervisor reason in plain output and `last_exit_reason` in JSON by reading the supervisor's terminal history.

## 0.20.137

- `ckni --json` versions built-in object outputs with a `schema` string and
  wraps arrays in `{schema, entries}`. Activity and module-log followers emit
  one versioned object per line. Commands without JSON, including help and
  version, fail with a usage error before doing any work. Machine probes,
  `module restart` (including `--swap`), `module stop`, `module start` and
  external command faces retain their existing bytes. `docs/ck-json.md`
  describes the schemas and plain-output coverage.
- Piped `ck --json` output is unchanged, including when run on a terminal.

## 0.20.136

- `ckni` prints dedicated plain tables for the health overview, the module list
  and activity, with the DETAILS columns shown only under `--verbose`.
  `--json` still prints JSON. Other built-ins print what piped `ck` prints, and
  `ckni` refuses the terminal app. External `ck-<domain>` commands keep their
  own output bytes and exit status.
- Formatted `ckni` errors carry a stable code and next step on stderr,
  including the original code from a decoded refusal. Piped `ck` error text
  stays unchanged.

## 0.20.135

- `ck setup` no longer refuses the binary it has just installed because that
  binary's first `--version` took longer than two seconds. A first run can be
  delayed by the system's security checks, or by antivirus software scanning a
  new executable. A binary this run placed from a release archive whose
  SHA-256 it verified now gets up to 30 seconds, and so does `ck upgrade`'s
  read of the build identity of the core it just replaced. A binary found on
  disk that this run didn't place keeps the two-second bound, so one that
  hangs on `--version` is still refused quickly and planning never stalls on
  it.

## 0.20.134

- `ck` started under the name `ckni` runs as ckni. The name is the last
  part of argv[0]: exactly `ckni` on Unix, and on Windows `ckni` with or
  without `.exe`, in any case. With no command ckni is a usage error (exit
  2) instead of the dashboard or the terminal app, and `ckni setup` fails
  with a usage error where `ck setup` would ask "Continue? [y/N]". `ck
  upgrade` never asks, so `ckni upgrade` behaves as it does.
- `ck setup` puts `ckni` beside the `ck` the installer manifest owns: a
  relative symlink on Unix, a `ckni.exe` copy on Windows. It is recorded
  under the existing `managed-link` kind, which uninstall already removes;
  a copy's row carries its `sha256`. The plan lists it ("would link ckni to
  ck at …" / "would copy ck to ckni at …"), and setup touches nothing else
  for it. A `ckni` the manifest doesn't list is refused with the
  unowned-binary refusal, and nothing changes.
- The engine's `ck` replacement step (`ck upgrade` and Settings → Updates),
  and a rollback of `ck`, bring `ckni` in line with the new `ck`: on
  Windows the copy is rewritten and its digest recorded. `ck upgrade` and
  the update wizard refuse up front when an unowned `ckni` sits beside the
  managed `ck`, listing it with the other unowned binaries.
- Under a `ckni.exe` copy, setup and upgrade act on the `ck.exe` beside it.
- Uninstall removes a `ckni` symlink only while it is still a symlink
  pointing where setup pointed it, even when `ck` is already gone. A regular
  file, or a link pointing elsewhere, is kept and reported as a modified
  managed destination, as a changed copy already was.

## 0.20.133

- The terminal app's update wizard asks the person whether to roll back a
  component that failed after it was replaced, quoting the failing stage's
  reason, instead of reading `CK_UPGRADE_ROLLBACK`. Inline and piped
  `ck upgrade` still read `CK_UPGRADE_ROLLBACK` and decline by default.

## 0.20.132

- `ck module list` and `ck module status` show failed modules' automatic recovery countdown as `failed, retrying in 9m` when the daemon supplies a next-retry time. Older daemons and failures without a scheduled retry keep their existing output on every OS.

## 0.20.131

- Take subc-client-rs 0.32: handler panics now fail module serving. After the module handshake completes, daemon disconnects remain clean exits on every OS, with EOF/reset reported through the connection-end hook; handshake disconnects remain errors. Includes IPv6 connection, bounded-reply and cooperative-stop fixes.

## 0.20.130

- The terminal app's Settings → Updates runs the same setup engine as
  `ck upgrade` (`setup::wizard::SetupUpgradeService`): the same refusals,
  word for word, and the same plan, reported stage by stage. `ck upgrade`
  output is unchanged; its refusal text now comes from
  `setup::text::upgrade_ownership_refusal` and `upgrade_plan_refusal`, which
  the wizard uses too.
- `SystemUpgradeBackend::new` takes an `UpgradeOutput`, so where its lines go
  is fixed before it does anything. `Terminal` (what `ck upgrade` passes)
  prints as before. `Kept`, for the app, which owns the terminal, prints
  nothing and hands every cleanup warning to `take_warnings`, including those
  from the sweep of previous images that runs while the backend is built.
- Sweeping previous images returns its warnings instead of printing them.
  `ck setup` and `ck upgrade` print them as before: the same text, in the same
  order, on stderr.

## 0.20.129

- `ck upgrade` no longer says "Everything is up to date." without checking.
  When ck setup installed nothing here, a managed destination holds a program
  ck setup didn't install, or the running `ck` isn't the one ck setup
  installed, upgrade refuses before any release lookup or write. It lists the
  programs once under one explanation, with setup's next step. `--check` still
  exits 0 when everything is current or updates are available; these refusals
  exit 1. Setup's refusal now reads "ck setup did not install <path>, so it
  won't replace it", from the same shared text.
- Windows installation records accept `/` and `\` as the same separator in
  ordinary paths, so a program ck setup installed is recognised whichever
  separator its recorded path used. Recorded strings, case and verbatim or
  device paths are unchanged.

## 0.20.128

- Internal only: name the setup rescan-preview function type. No behaviour
  change.

## 0.20.127

- The setup engine and shared upgrade text are available from the subc-core
  library. CLI summaries, refusal wording and verbose diagnostics are unchanged.
- Tests pin redirected upgrade checks, current and available releases, and setup
  and upgrade output for binaries without an ownership record.

## 0.20.126

- Settings can save the reviewed configuration with a retained backup (owner-only
  on Unix; on Windows it inherits the config folder's access), apply it once,
  and restart the reviewed modules in order. `ck module rescan` shares the same
  fleet drain-response budget as Settings.

## 0.20.125

- Takes subc-daemon 0.37, subc-protocol 0.33, subc-control 0.33, subc-transport 0.14 and subc-client-rs 0.31 (`ToolCallRequest` gains the optional `output_refs` member). No behavior change.

## 0.20.124

- Setup compares registered Windows task behavior with its inventory-verified previous definition, treating the registering account's SID and name as the same principal and applying Task Scheduler defaults. Registration metadata no longer looks like a user edit; a real edit refuses with the differing field. A trusted older definition still upgrades to this release's desired definition, including its restart and power policies.
- Bootstrap installers move only the old-layout `ck` in the module directory to a dated backup, recording its retirement in the installer manifest. All other PATH commands are left untouched. The installers prioritize `cmd`, verify CLI resolution in a fresh environment, and refuse with `cli-shadowed` naming any remaining shadowing application and PATH entry. Existing module PATH entries are retained.

## 0.20.123

- Daemon restarts on Windows and macOS wait for the previous daemon process to exit before starting its replacement, including after replacing a running Windows executable. A stop that exceeds 40 seconds refuses with the old PID instead of racing another instance. Linux continues to use systemd's synchronous restart.
- Upgrade retries a start once when the service manager reports a finished task or job with no daemon process. If that retry also ends, it reports "the daemon did not stay running" with process presence, service state and last result instead of waiting the full health budget. Slow starts with a process or a pending job retain their health budget.

## 0.20.122

- `ck module start` and `stop` explain when the result differs from `subc.jsonc`, including that any rescan or daemon restart reapplies the file and how to make the change persistent. They read `configured_enabled` from the target's post-acknowledgement list entry, not the unchanged lifecycle acknowledgement. Matching, unconfigured or missing entries keep their plain output unchanged; JSON passes through `configured_enabled` in the nested module entry only.
- `ck module list` and `status` mark enabled drift as `running (config: disabled)` or `stopped (config: enabled)`. The full-screen app is unchanged. Document both start and stop as runtime-only operations.

## 0.20.121

- The span-preserving JSONC editor that setup uses to add its entries to `subc.jsonc`, and the reader that loads the file with its text, moved to `subc-jsonc` (0.1.3), which also gains the edits a settings screen needs: setting a member's value (adding the key when absent), removing a member, and replacing, appending or removing an array element. Setup writes exactly the bytes it wrote before; tests pin them for every setup fixture, including a CRLF file and the nats-server health check. Adding a value under a parent that exists but is not an object is now refused instead of adding a second member with the parent's name. Setup writes `subc.jsonc` and its inventory file with sorted keys however `ck` was built; before, a build with serde_json's `preserve_order` feature on wrote some keys in a different order. Release builds already wrote sorted keys, so their output is unchanged.

## 0.20.120

- Keep bare `ck`'s 800 ms refresh limit in production while allowing the local-index CLI integration test to use a longer test-only budget, so scheduler load does not decide whether its refresh assertion passes.

## 0.20.119

- The `ck quota --redact` rule (the pseudonym that replaces an account's email and id, and dropping its organization name) and the quota module's id, operation and reply rows moved to `ck_ui::quota`, so the app reads and names accounts the way `ck quota` does. `ck quota` output is unchanged.
- Tests pin what piped `ck quota` prints (the default table, `--verbose`, `--redact` and `--json`: stdout, stderr and exit code) against two fresh private daemons, masking only the countdowns and ages that move with the clock, each by a named rule.

## 0.20.118

- `ck setup claustrum` creates the folder for the claustrum key before running `ck-auth bootstrap` on every platform. On a clean Windows machine the folder (`%LOCALAPPDATA%\cortexkit\claustrum`) did not exist yet, ck-auth refused the key path, and setup rolled back the changes it had made. Unix keeps creating it owner-only.
- `ck upgrade` on Windows can replace a daemon or module binary while it is running. Windows refuses to overwrite the file of a running program but lets it be renamed, so the upgrade first renames the running binary to a temporary name beside it (`.ck-subc.exe.replaced-<pid>-<time>`), puts the new binary in its place, and lets the old process keep running until the restart the upgrade already does. The old file is deleted once the restarted binary is verified; if Windows still holds it then, the next `ck setup` or `ck upgrade` deletes it. If the new binary cannot be put in place, the old one is renamed back. An accepted rollback (`CK_UPGRADE_ROLLBACK=accept`) after a failed restart or verification uses the same step, so it works while the new binary is running: the new binary is renamed aside, the previous one is put back, and the next `ck setup` or `ck upgrade` deletes the renamed file once its process has exited. Unix replacement is unchanged.
- A `ck upgrade` that fails before a binary was replaced no longer leaves its staging file (`.ck-subc.upgrade`) or its rollback copy (`ck-subc.exe.rollback` on Windows) in the bin folder; the folder is left as the upgrade found it. A failure after replacement still keeps the rollback copy, as before.

## 0.20.117

- On Unix, `ck <domain>` replaces itself with the domain binary so signals reach the work being done and signal exits are preserved. Windows keeps spawning and waiting because console Ctrl-C and process-tree termination cover the child.

## 0.20.116

- `ck daemon` (plain and `--json`) leaves `config_path` out of what it prints of the daemon's `server.describe` reply, so a daemon that starts reporting the configuration file it reads does not change `ck daemon`'s output. Today's daemons don't send the field; the output is unchanged.
- Tests pin what piped `ck health`, `ck module list`, `ck module restart`, `ck module rescan --dry-run`, `ck activity` and `ck daemon` print (stdout, stderr and exit code, plain and `--json`) against two fresh private daemons, masking only the values that differ between them by named rules.
- The `fake-aft-stub` test module gains `FAKE_AFT_HOLD_EXIT_PATH`: after the daemon ends its connection, the process keeps running until that file exists, so a test can read a module mid-drain deterministically.
- Test harnesses that run `ck` against a private daemon, and every `ck_cli` test, now give it its own HOME and temp directory as well as its own XDG folders, kept on disk while the command runs. Connection-file discovery's home rung (`~/.local/share/cortexkit/run/subc-connection.json`) ignores `XDG_DATA_HOME`, so a `ck` with only private XDG folders could reach the operator's daemon; a test on every platform proves the kit's `ck` looks nowhere else.

## 0.20.115

- `ck module logs -f` no longer stops with "failed to fill whole buffer" when a log is rotated and its replacement is still shorter than the start of the old file it compares against.
- `ck` with no arguments, when stdin and stdout are both terminals, opens the full-screen app (`ck-ui`) on live data from the daemon and its modules; piped or redirected it prints the dashboard as before. When the daemon is down the app says so, shows the daemon's last log line and the installed service's state, starts the service on ⏎, and reconnects by itself every 2 s.
- Modules in the app restart (`r`), stop and start (`s`) with the same requests `ck module restart|stop|start` send; restart and stop always ask first, naming the open routes, the work in flight the module reports and its drain limit. Each action shows its live phase and the result says what happened (new pid, time to healthy, or the refusal). `l` opens the module's log from the same sources as `ck module logs <id>`: its newest lines once, then only what is appended, with the follower `ck module logs -f` uses; `m` lists all its metrics.
- The setup engine gains `installed_service_facts` (whether the installed service is loaded and restarts on failure) and `start_installed_service` (starts a loaded service the way setup does); `ck setup` is unchanged.
- The rule for which health metrics `ck health <id>` headlines, and the wording of their values, moved to `ck_ui::metrics` so the app and `ck health` share it; `ck health` output is unchanged.
- `ck quota`'s reading of the quota module's usage rows (provider and account, every window shape including `extraRateWindows`, spend pools, errors and disconnected-row classes) moved to `ck_ui::quota`, which the app's Usage panel also reads; `ck quota` output is unchanged, pinned by a test over recorded rows.

## 0.20.114

- Ship subc-daemon 0.36.22: a drain that runs to its ceiling now says which declared busy gauge held it and why.

## 0.20.113

- Ship subc-daemon 0.36.21: a client whose egress queue fills during a burst gets up to 250 ms to drain it instead of being disconnected at once, so a healthy client keeps its routes. A client that has stopped reading is still closed within that bound.

## 0.20.112

- Ship subc-daemon 0.36.20: `ck module restart` no longer silently does nothing when a module is already serving before its spawn generation is published; queued restarts still share a replacement created after their requests.

## 0.20.111

- `ck` adds the daemon's `detail.retry_after_ms` to module operator-confirm backoff refusals as `· try again in N s`, rounded up to seconds. Refusals from older daemons keep the existing message.

## 0.20.110

- Exercise scope service history against real daemons, including refused and missing bind acknowledgements and daemon restart; extend the module test fixture with standalone control requests.

## 0.20.109

- `ck quota` shows a credit pool's expiry (`expires 2026-11-06`) when the provider states one (`expiresAt`, cortexkit-provider-usage 0.12.0), as its own clause beside the reset date. An expiry means unused credit is lost, not refilled, so the two are never merged.

## 0.20.108

- Restore the existing-install service-definition update withdrawn in 0.20.107. Windows setup fixtures now spell the daemon path with native separators, exactly as the managed binary inventory does; the daemon path comparison remains strict.
- Compare Windows' registered-task defaults separately from the strict file-ownership check, and preserve existing scheduler options when applying the generated recovery settings. Native Windows tests register and update a temporary task; Windows GitHub CI additionally requires its running process to survive that update.
- Setup detects outdated, setup-owned daemon service definitions and shows the update in its dry run and confirmation. On macOS the confirmed update reloads the LaunchAgent, restarting the daemon and all modules; Windows updates the task in place without stopping it. Linux reconciles changed systemd units too. User-edited or unowned definitions are refused rather than overwritten.
- Upgrade refreshes owned service definitions inside its existing daemon restart, so existing installs gain crash recovery without a second restart. Definition comparisons ignore formatting, not changed settings. See the setup contract and daemon recovery instructions for ownership and platform details.

## 0.20.107

- Withdraw 0.20.106's service-definition update for existing installs. On Windows its comparison reported setup's own freshly written task definition as user-edited, so `ck setup` refused and exited with an error. 0.20.106 was never released. The update returns in a later version once it passes on Windows.

## 0.20.105

- Setup reads the installed core version from the managed `ck-subc --version`, also while the daemon runs. The connection file's `daemon_ver` is the daemon library's version, which is numbered separately from the core release, so comparing it with a release or a module's core floor was wrong.
- Upgrade reads the installed core version the same way. It also proves the running daemon is the new release: a new offline `ck-subc --build-info` prints the placed binary's core version and build identity (commit SHA and lock digest), and upgrade compares that with the running daemon's build identity from `server.describe`. An older daemon still running with the same library version keeps readiness waiting and fails post-verification. A placed binary without a clean build identity is never reported as verified.
- Refuse setup at plan time when an unowned binary would be replaced, unless its version matches the release and apply can adopt identical bytes. Never downgrade a newer installed daemon, even when already managed. Real runs and dry runs report the same refusal before downloading binary archives or changing configuration or services.
- Interactive setup shows the dry-run plan and asks `Continue? [y/N]` before changes. Only `y` or `yes` proceeds; `--yes` (`-y`) skips the question. Non-terminal callers continue without prompting.

## 0.20.104

- New macOS service definitions restart the daemon after a crash, paced by a 10-second throttle, while clean shutdowns stay stopped. New Windows tasks retry failures every minute (up to 255 times), run without a time limit, and keep running on battery power. Existing service definitions are not replaced by upgrade or by setup while the daemon is running; see the recovery-settings instructions in `docs/operating-the-daemon.md` to apply them during a planned interruption. Linux restart behavior is unchanged.
- Record Rust panics in the dated daemon log with their payload, source location and thread name, while preserving stderr diagnostics. Log normal daemon exits and require subc-daemon 0.36.12 for an explicit completed-SIGTERM shutdown marker. Log dates and timestamps remain UTC.

## 0.20.103

- Require subc-daemon 0.36.11. `ck module list` and `ck module status` show the launch-spec dimension of a pending reload, so an `env`, `args` or `protocol` edit applied by rescan reads as pending until the module restarts; a daemon that does not report it shows "not reported".

## 0.20.102

- Test-only: give macOS privacy-identity checks a dedicated module fixture whose required feature preserves its observation reporter when other workspace tests rebuild the ordinary fake module without test support. Production daemon behavior and exec timeouts are unchanged.

## 0.20.101

- Require subc-daemon 0.36.9. When a client connection ends because the peer closed it or a read failed, the daemon now stops the connection's outgoing writer after a two-second flush grace, as it already did for a requested close, so a peer that stops reading can no longer hold the connection's cleanup forever.

## 0.20.100

- Require subc-daemon 0.36.8. On Windows, every module is now ended with the daemon even if the daemon is killed; the daemon's record of running modules survives a crash; and the activity log records a module start only once its program has actually run.

## 0.20.99

- Require subc-daemon 0.36.7 to prevent duplicate starts beside unverifiable or surviving previous instances and bound inline health-probe admission. Describe a previous-instance startup wait without assuming the process is hidden; the existing status PID also covers instances that could not be verified or stopped.

## 0.20.98

- Set installed executables to 0755 and private data/staging paths to 0700 regardless of the caller's umask. Keep generated `subc.jsonc` owner-only because module env blocks can hold tokens; non-secret inventory, update metadata, and daemon service definitions are at most 0644. Setup tightens loose modes on owned paths; run `ck setup` to tighten an existing install without changing unrelated files.

## 0.20.97

- Add a hidden `--ck-cli-face-reserved-names` mode that prints the subcommands `ck` handles itself, one per line, without contacting the daemon. Module placement reads it to refuse a module command (`ck <name>`, served by a `ck-<name>` link) that a built-in would shadow.

## 0.20.96

- When `ck <domain>` cannot find a command, name the managed bin folder it searched (or say when its data home could not be resolved) and state where that data home came from (XDG_DATA_HOME or HOME).

## 0.20.95

- Require subc-daemon 0.36.6 so Linux crash recovery records the module's executable rather than the daemon executable briefly inherited by a newly spawned child. Recording the wrong executable prevented the next daemon from recognizing and stopping that child after a crash. Orphan shutdown test timeouts now report the initial and current observations, persisted record, configured executable's device/inode and Linux `/proc/<pid>/exe` link.

## 0.20.94

- `ck` prints a metric or field whose value is JSON `null` as "unknown" instead of "none". A null means the module could not determine the value, so it must not read like an empty result. Empty strings, arrays and objects still print "none".

## 0.20.93

- Test-only: let the fake module opt into parked grandchildren that ignore daemon EOF and retain its stderr writer. Strengthen the Windows crash/respawn hard-kill regression to verify both generations' descendants, alternating tree kills and daemon-only termination with a separate sampling gate for each mode.

## 0.20.92

- Ship daemon 0.36.2's atomic idle-only scope rotation and connection-held presence support; add `scope_epoch_in_use` to the shared terminal-code contract checks.

## 0.20.91

- `ck`'s fixed test clock now lives in a helper chosen at build time, so release builds read the real clock with no constant-None call that release-profile clippy refuses.

## 0.20.90

- Keep terminal-table byte-for-byte rendering deterministic by allowing the test-support CLI to use a fixed clock for relative ages.

## 0.20.89

- Upgrade the daemon and SDK wire crates for per-scope bind proofs. Add real-daemon tests, each starting its own daemon on a throwaway data, runtime and config folder, for a missing, wrong, malformed and matching proof, the owner needing the proof too, a new epoch replacing the hash, and unchanged admission for scopes registered without a hash.

## 0.20.88

- Test-only: the `ck` quota fixture uses a placeholder account address (`person@example.invalid`) instead of a real-looking email.

## 0.20.87

- Update the internal CLI and daemon executable to `subc-daemon` 0.35, which adds the `privileged_operator_prompt` config key and the matching restart-required section. Setup reports a pending `privileged_operator_prompt` edit on a live host as restart-required.
- `ck` allows an extra 290 seconds (the daemon's default operator budget) for every privileged command before reporting outcome-unknown, against any daemon and in both modes, because the wire does not say whether a request will prompt. `ck module restart` now reports outcome-unknown after 300 seconds instead of 10 when the daemon never replies; `ck` still never retries. Replies that arrive are handled as before.
- `ck` prints a one-line reason for `operator_declined` and `operator_presence_unavailable`, and "refused without asking: too many recent declines" for `detail.reason` `backoff`, then exits non-zero.

## 0.20.85

- `ck` and `ck upgrade` never offer or install a release older than what is installed, including binaries that don't report their own version (judged by a sibling from the same release that does). Cached update metadata that names a release older than the installed one predates this install, so it is refetched even inside its 24-hour lifetime; if the refetch fails, no update is shown. Replacing a damaged binary with the same release, and restoring the previous binary when an upgrade fails, still work as before.

## 0.20.84

- Make forwarding-test stub spawn helpers and replacement attachments wait for catalog publication on a separate authenticated connection, so route.open cannot race installation of the module's forwarding endpoint.

- Make the crash route-close tests wait for catalog publication and trigger crashes only after binding, rather than racing a launch-relative timer that could attach to an already restarted process. Verify that the client can reopen after the non-terminal close and that crashing the replacement exhausts the one-restart budget. The test provider supports crashing on a bound-route request.

## 0.20.83

- Add `ck activity` with agent, project, module, kind, inclusive millisecond time-range and limit filters, a UTC time/module/actor/summary table, and JSON output. `--follow` subscribes from the query's head without a handoff gap and applies the same filters to live entries; JSON follow output is one entry per line.

## 0.20.81

- Order legacy unstamped capture lines using their position relative to stamped lines in the same capture file, apply `--since` to inherited capture times, and identify inherited times in JSON.

## 0.20.80

- Update the internal CLI and daemon executable to `subc-protocol` 0.31, `subc-control` 0.30, `subc-transport` 0.12 and `subc-daemon` 0.34 for call modes and stamped deadlines. Restart the daemon before writing delegating run scopes; providers opt into `call-modes/v1` only after implementing mode handling. CLI commands are unchanged. The test provider ignores the new optional `call_mode` bind field.

## 0.20.79

- Render Linux executable permission denial as `not readable (non-dumpable)` in module status and provenance rather than as an image difference or a generic unavailable result. The image is still unavailable for verification; this does not weaken upgrade checks.
- Show `not observable (process hidden)` when procfs hides a live process, and identify the previous PID when a module is waiting for its hidden predecessor to exit.

## 0.20.78

- Require the health-triggered restart test to find exactly one terminal record immediately after observing a failed, reaped module. It then checks that the record names the exhausted restart budget and that enabling the module starts it again. An ordering violation now fails explicitly rather than indexing an empty history.

## 0.20.77

- Show daemon-observed Windows launch-nonce sources in module list, status and provenance alongside the running-image and resource reports. Update exact CLI expectations for the Windows `pipe` column and lines; Unix output stays unchanged when the observation is absent.
- Require exact `pipe` provenance from a reserved Windows module, including the daemon-observed source; Unix still requires `fd`.

## 0.20.76

- `ck module status` and `ck module list` show Windows resource readings (working set and CPU time) and the running-image check where they previously said "unavailable".

## 0.20.75

- Fix two tests broken by the Linux setup preflight: the adoption test now boxes its command runner, and the core-version-floor test skips only the preflight (through a test-support switch), since a Linux CI container has no systemd user manager.

## 0.20.74

- Refuse Linux setup before downloading or writing when the systemd user manager is unavailable, and explain how to keep the daemon running after logout.

## 0.20.73

- Fresh installers keep `ck` in `cmd/` and place only that directory on PATH; setup adopts the installed command, and the MCP gateway is dispatched as `ck subc-mcp`.

## 0.20.72

- Discover external `ck-<name>` domains from the CortexKit bin directory before searching PATH, so a domain command works as `ck <name>` without its binary being on PATH.

## 0.20.71

- On Windows, register the logon task only for the current account and update the installer session PATH immediately while notifying other processes of persisted PATH changes.

## 0.20.70

- Built on `subc-daemon` 0.33: the daemon enforces scope deadlines, serves `scope.apply`, and gates agent-run scopes on `agent-run-scopes/v1`. No CLI change.

## 0.20.69

- Test-only: the tests' helpers (temporary directories, process-liveness checks, and copies of test programs under `ckdev-` names) now come from the published `cortexkit-test-support` crate, which other CortexKit repositories also use, instead of a private copy in this repository. No runtime change.

## 0.20.68

- Test only: the `test-support` feature also enables `subc-daemon/test-support`, which the `operator.confirm` real-daemon tests need to run the daemon with a scripted confirmation provider.

## 0.20.67

- Test only: the rollback-over-a-running-executable test ran a copy of `/bin/sleep` named `ck-aft` and never checked it stayed alive. macOS kills a copied platform binary run outside its system path, and a multicall coreutils refuses an unknown name, so the test passed with nothing running. It now runs a `ckdev-aft` copy of its own test binary, held open, and fails if that copy exits early.

## 0.20.66

- Build time only: the build script watches the workspace `Cargo.lock` only when it exists. Built from a registry or vendored copy there is no workspace lock two levels up, and cargo treats a missing watched path as always changed, so every consumer rebuilt this crate on every build.

## 0.20.65

- Build time only, no runtime change: the build script, which stamps the git commit into the binary, no longer recompiles the crate on every cargo run in a git worktree. It watched `.git/HEAD` and `.git/refs` paths that don't exist when `.git` is a worktree's file, and cargo treats a missing watched path as always changed. It now resolves paths with `git rev-parse --git-path` and watches only the existing HEAD, current branch ref, `packed-refs` and index, so a rebuild happens only when the checked-out commit or the index changes.

## 0.20.64

- Show a module's latest health detail and headline metrics in `ck module status`, including healthy modules.

## 0.20.63

- Tests run the daemon, the CLI and test modules under `ckdev-*` names, so no test process is listed as a production `ck-*` binary. No change to the shipped binaries.

## 0.20.62

- `ck setup` now health-checks nats-server on an existing bus install. It still does not install the message bus: nats-server and ck-bus are still placed with `ck-bus install-plan` and `install-apply`. When `subc.jsonc` already declares `nats-server` (`protocol: "none"`, `-c <absolute path>/server.conf`) and `ckbus` (an absolute `program`), setup first has ck-bus add the loopback monitoring listener `http: "127.0.0.1:18222"` to `server.conf` (`ck-bus install-apply --conf-only --keep-existing`). Only after that succeeds does it add `modules.nats-server.health = { http: "http://127.0.0.1:18222/healthz", cadence_ms: 30000, deadline_ms: 5000 }`. A monitoring port or `health` entry you already set is kept, and setup reports "kept your setting". A non-loopback listener is refused. An install setup cannot identify is reported and skipped. Running setup again changes nothing. To start the check, restart nats-server so it opens the listener (`ck module restart nats-server`), then run `ck module rescan`. Setup restarts neither.

## 0.20.61

- Require subc-daemon 0.32.5 so an exhausted restart budget's exit record is retained before module status reports `failed`.

## 0.20.60

- Require subc-daemon 0.32.4 so a macOS `#!/bin/sh` module is recognised as its own orphan after a daemon crash, including the system shell launcher's transition to its selected interpreter. Other process-identity checks remain strict.

## 0.20.59

- Require subc-daemon 0.32.3, which adds test-only seams for the macOS launch boundary. Shipped behaviour is unchanged.

## 0.20.58

- Require subc-daemon 0.32.2 so `ck module list` stops showing a wire module as `ok` after a failed health probe. It shows `unknown` until another report arrives, while restarts still wait for the configured failure threshold.

## 0.20.57

- Require subc-daemon 0.32.1: on macOS a module's pid briefly runs a re-executed `ck-subc` (the launch trampoline) before becoming the module, and status, provenance and resource readings now wait until the module image is confirmed instead of reporting `ck-subc`. The physical spawn/exit feed is unchanged.

## 0.20.56

- Update to subc-daemon 0.32: every macOS supervised module gets its own privacy identity, without a config switch. `ck-subc` handles its hidden launch-trampoline argument before runtime, logging, config and CLI probes; explicitly configure and probe the daemon's executable at startup. Grants to `ck-subc` no longer cover modules. Modules needing permissions must have a stable team code signature (ad-hoc rebuilds prompt again). Linux and Windows are unchanged.
- Add real-process identity, inherited direct-spawn control, nonce/group, failure, executable-roster and swap tests. Fault injection is confined to a dedicated test executable, never production config.

## 0.20.55

- Take subc-daemon 0.31.1: flow-scoped opens to a module that does not declare `flow-scopes/v1` are refused with terminal `target_flow_unsupported`.

## 0.20.54

- Updates the daemon and wire dependency cascade for subc-protocol 0.29.0 (`ToolCallRequest.preset` and `ScopeAttributes.flow_id`), a release breaking for Rust struct literals. Absent-field wire bytes remain unchanged.

## 0.20.53

- Keep module compatibility floors enforced when repairing an existing core configuration.
- Refuse incompatible setup requests with an actionable nonzero result, and let read-only upgrade checks report availability while the daemon is stopped.
- Preserve prerelease versions and the `ck-mc-<train>` build tags that the magic-context (`mc`) component reports as its version; pin each upgraded file's identity when it is placed, reconcile self-update versions, and remove rollback copies after a successful upgrade.
- Use fixed PowerShell extraction scripts and escaped service definitions; reload changed registrations without stopping live macOS jobs.
- Distinguish download failures from missing release assets, refresh incomplete dashboard cache coverage, and render release transitions consistently.
- Refuse non-ASCII reset timestamps safely and label reset clock times as UTC.

## 0.20.51 — 2026-10-02

- Add an inherited-daemon-socket fixture and real-process health restart regression, plus coverage for cancelling every restart backoff and recovering from exhausted health restart budgets. Supervision and daemon shutdown fixtures isolate all three XDG directories.

## 0.20.48 — 2026-10-01

- Takes `subc-daemon` 0.27.0, a minor release that follows `subc-protocol` 0.28.0 (its `ToolCallRequest` gains an `origin` field).
- `fake-aft-stub` records the bind's `role_versions` in its `attach` event, as it does `consumer_capabilities`.
