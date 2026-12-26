---
title: Known limits
description: What this version of CortexKit can't do yet, and what to do instead.
---

This page lists what the current version can't do yet or gets wrong, and what helps meanwhile. Most of it goes away with an update. Type the commands in a terminal, on the computer that the entry is about.

Two words are used throughout: a **Fonso** is an agent that you hire in Alfonso, the desktop app, and a **harness** is the program it works in, such as Claude Code, OpenCode or CortexKit's own Model Runner.

## If you already use our plugins

**The Agent Foundational Toolkit's plugin in OpenCode or Pi.** Update it after Setup: run `npx @cortexkit/aft@latest doctor --fix`. A plugin older than 0.65 refuses edits and commands as soon as CortexKit is installed, because both use the same data.

**Setup says "Safety level Balanced: failed".** This happens when your settings file from a plugin has an entry that CortexKit doesn't accept, such as a typing mistake, `{env:…}` or `{file:…}`. Everything is installed and works. `ck config status` names the file and the entry. Correct it or take it out, then run `ck safety set balanced` and turn on Settings protection in Alfonso, under *Settings*, *Settings protection*.

**One wrong entry in `aft.jsonc`.** The Agent Foundational Toolkit then uses its standard settings with the strictest limits, not your own. Fonsos go on working, but their commands can do less than you allowed. This happens mostly with the plugin's file, which can hold old names. Run `ck doctor`: it names the entry. `ck doctor --fix` renames the old ones. Then restart it: `ck module restart aft`.

**Settings protection beside the Magic Context plugin.** Setup doesn't turn it on by itself then. Turn it on in Alfonso, under *Settings*, *Settings protection*.

**The Magic Context plugin in OpenCode, Pi or Oh My Pi, on macOS and Linux.** CortexKit leaves the plugin's settings file as it is, and the plugin works as before. Until an update, CortexKit's own part, Context and Memory Manager, uses its standard settings there, and Alfonso shows no settings for it.

## Privacy and safety

**Claude Code or Antigravity that your company manages.** If your company manages Claude Code or Antigravity on your computer, through a Windows policy, a macOS profile or a settings file, don't use that program in CortexKit yet. Your chats could go to the company's own address or proxy instead of the account that you chose.

**A mistake in a project's settings file, with Settings protection off.** If a project's `magic-context.jsonc` can't be read, Context and Memory Manager uses your general settings for that project after its next start. If you had switched memory off for this project, it's on again until the file is right. After you edit such a file, run `ck config status`: it names a file with a mistake. With Settings protection on, the last version that you approved goes on counting.

**Programs of your own account on a Mac.** The page of Browser and Computer Use says that macOS keeps other programs of your account out of the Fonso's own browser and out of the module. That isn't so. As on Windows and Linux, a program that runs as you can use the sign-ins in that browser and change permissions that you saved. This includes a Fonso's commands when no limits are set for them. Such a program can also start a CortexKit program by itself and use what you allowed it in System Settings, for example to see your screen. See [The security model](../how-it-works/security-model.md#what-it-does-not-protect).

**Linux without bubblewrap.** A Fonso's command can then start programs outside its limits, so it can also reach your saved keys and passwords. Setup offers to install bubblewrap; see [Limits for commands](../getting-started/install-linux.md#limits-for-commands).

**A coding worker's setup commands run outside the sandbox.** Before a coding worker starts, CortexKit runs the project's own install and build commands in the worker's copy of the project, with your rights, as if you ran them yourself. That also happens when a Fonso starts a worker from another worker's changes that nobody has read yet. To run nothing there, set *Setup commands* under *Worker checkouts* in the project's settings to an empty list.

**Approving larger changes of settings on a server.** Without Alfonso and without a paired phone, the terminal can approve up to ten changed settings of one module at a time. It can't approve changed lists, or a change of which programs run. For those, run `ck config protect off`, make the change, and turn protection on again.

**Removing a computer that you lost or sold.** A lost computer keeps every key and login that it had. So change the keys and passwords that were saved there, and use `ck auth login` to sign in again to the services whose sign-in was on it.

Then remove the lost computer from your account. Alfonso can't do this yet. Do all of these steps in a terminal on one of your other computers:

1. Only if the lost one was your main computer: `ck hub move <name of the computer that you're using now>`.
2. `ck account devices list` shows your computers. Take the lost one out with `ck account devices remove <its key ID>`, and sign in when it asks.
3. `ck account human-token --output sign-in.txt` asks you to sign in to your CortexKit account once more, and writes a proof of it into that file. If you don't use GitHub, add `--method` with `passkey`, `google`, `apple` or `email`. Use the file for the next step within 15 minutes. For another lost computer, make a new one.
4. `ck callosum devices list`, then `ck callosum devices remove <its fingerprint> --account-file sign-in.txt`. It shows a code. Type it in where the command asks for it, and confirm that it's you. Then delete `sign-in.txt`.

To go on with a Fonso of the lost computer, run `ck agents take <the Fonso's name>` on the computer where it should live now.

If the Fonso lived on that computer before and was moved away, it can't start there in this version, although `ck agents take` succeeds. Take another computer.

**Deleting chats of a harness that is switched off.** Before you delete chats of OpenCode, Pi, Claude Code or Antigravity, leave that program switched on in Alfonso's settings. A chat that you delete while it's off stays on this computer and in the backup until you switch it on again.

## Money

**A first spending limit while a Fonso is working.** If you set your first limit while a Fonso in OpenCode, Pi or Claude Code works on a paid key, that work isn't stopped at the limit. The limit applies from the next time the Fonso starts to work. To stop it now, press Stop. The same can happen to work that began in the seconds of an update of the Spending Tracker.

**A little too much room under a spending limit while a Fonso works.** When a Fonso's program asks a paid model for a decision, the Spending Tracker can take the price from the money that it set aside for the Fonso's other work. Until the turn ends, and up to two minutes after it, other requests can go over the limit by the cost of those decisions. The total that you spent is always right, and a limit of zero isn't affected.

**"Ask me first" at a spending limit.** "Allow once" lets the Fonso take exactly one more step, which is one reply of the model. For the next step it asks again. If it should finish a longer piece of work, raise the limit on the Budgets page instead.

**When your own spending limit stops the history summary.** If the model for summaries costs money and your limit is reached, a chat says "Summarizing history" for up to 20 minutes and then pauses, again and again. It doesn't try another model, and doesn't name the limit as the reason. Raising the limit helps. No message is lost.

**Leave "Read local app usage" on if you use spending limits.** That switch in the Spending Tracker's settings doesn't only cover apps such as Claude Code or Codex, but also what CortexKit itself spends. Switched off, your limits count nothing and never stop anything. To leave out one app, add it under "Skip usage sources" instead.

**A spending limit for one key.** It doesn't stop web searches, voice messages, dictation, transcripts, pictures, video or speech that use this key, and it ends a voice call only after the call's first minute. All of it is counted. Limits for all usage, for a Fonso and for a project do stop it.

**The part of a plan that you keep for your own chats.** It counts for all your accounts of that plan together, not for each one. Background work can still use it on one account while another has room. If one of the accounts has bought credit, nothing is kept.

**Model rules in a project's settings file.** They can choose runners, speed and token limits. They can't keep work off people's own accounts: CortexKit leaves such lines out and uses the rest.

**Credit on a ChatGPT or Claude account.** If you bought credit there, or allowed extra usage, CortexKit can go on with it once your plan's quota is used up. The Spending Tracker doesn't count that as money spent yet, and a spending limit doesn't stop it. If you don't want CortexKit to use that credit, open its file `~/.config/cortexkit/striatum.jsonc` in a text editor (on Windows `%APPDATA%\cortexkit\striatum.jsonc`) and add `"accounts": { "paid_credits": false }`. Then no new run starts on it, but a run that's already under way can still use it. To rule that out as well, switch the credit or extra usage off at the provider.

**Videos and long transcripts.** If CortexKit restarts or updates while one is being made, or your computer sleeps for a longer time, the job can fail. The provider may finish it and charge for it all the same, and the charge can be missing in CortexKit. Look at the provider's page before you order it again.

## Updates

**Commands that run during an update on Linux.** An update of CortexKit ends the commands that a Fonso is running at that moment. Everything else in the chat goes on. The Fonso hears that the command was cut off. If it doesn't run it again by itself, ask it in the chat.

**Work that runs during your first update on Windows.** The update from CortexKit 0.25.47 or older ends the tool calls that are running at that moment. The Fonso notices and can try again. Later updates and restarts let them finish first.

**Updating on Linux from cron, or after `su` or `sudo -u`.** `ck upgrade` can say there that the new version runs at the next start, although CortexKit is running. Run `export XDG_RUNTIME_DIR=/run/user/$(id -u)` first.

**Linux before 6.5.** When the CortexKit service updates itself there, its modules start again instead of going on without a pause. On newer kernels they keep running.

## Networks

**Antivirus programs and company networks that inspect encrypted connections.** CortexKit works there when the inspecting program's certificate is on your computer's own list, but whoever runs the inspection can read what CortexKit sends to the internet, including your sign-ins. See [Company networks and antivirus programs](./inspected-connections.md).

**A proxy set only in your system's settings.** On macOS and Windows, `ck setup` saves a fixed proxy for CortexKit's parts. A script that chooses the proxy and a SOCKS proxy aren't saved, and a part of CortexKit may not use them. On Linux, `ck` doesn't read the system's settings. If a part can't connect, save the proxy in CortexKit's settings: see [Save the proxy for CortexKit](./inspected-connections.md#save-the-proxy-for-cortexkit).

**A proxy that needs a name and password.** CortexKit doesn't save them, so its parts need them in another way. See [Networks with a proxy](./inspected-connections.md#networks-with-a-proxy).

**A proxy that changes.** Setup saves the proxy that it finds, and the saved one counts before your network settings. If your company changes its proxy, change it in CortexKit's settings, too, and restart CortexKit with `ck stack restart`. See [Save the proxy for CortexKit](./inspected-connections.md#save-the-proxy-for-cortexkit).

**macOS asks whether "Connected Devices" or "ck-callosum" may find devices on local networks.** That's Connected Devices, the part of CortexKit that links your computers and phones, and at home it needs an "Allow" to find them directly. Other parts can ask, too, for example when your internet connection uses a proxy in your own network. The question shows their readable names. If you were asked with a name that begins with `ck-`, your answer still counts.

## Vault, keys and sign-ins

**Creating your account with an emailed code.** If you'll use CortexKit on more than one computer, choose GitHub, Google, Apple or a passkey when you create your account. With an emailed code you can add your first computer, but a further one only once your account has another way to sign in. Add one on the first computer: `ck account link --primary email --secondary github`, or `google` or `apple`. If your account already has a device, it takes effect after up to 48 hours.

**Your vault on a new computer.** CortexKit's cloud backup can't bring your vault to a new computer yet. If you lose your only computer, sign in and add your keys again on the new one. Keep your recovery key: your backups stay good for the update that brings this. Don't put a copy of the old computer's vault folder in the place of the new computer's vault, because Connected Devices doesn't start with it.

**Moving your home folder on a Linux server.** The vault's key opens only while CortexKit's folder keeps its path. In another place, the right password is "not the password". Before you move your home folder, make a recovery key, or mount the new disk at the old path. If you've moved it already, put the folder back under its old path. Your vault is still there.

**After you start again with an empty vault on Linux.** If this computer was signed in to your account before, `ck account login` stops with "The Credential Vault didn't sign for this computer". Move its old sign-in aside, then run setup again:

```sh
mv ~/.local/state/cortexkit/account ~/.local/state/cortexkit/account.before
ck setup
```

If you've set `XDG_STATE_HOME`, the folder is there instead. Afterwards, remove this computer's old entry: `ck account devices list` shows its key ID, and `ck account devices remove <key ID>` takes it out.

## More than one computer

**Moving to a new Mac with Migration Assistant.** It copies CortexKit with everything in it, so the new Mac takes itself for the old one, and the two must never run at the same time: sign-ins could end, and messages could get lost. Before you start the copy, run `ck setup --uninstall` on the old Mac. Your settings and data stay. Then run the install line on the new Mac. Don't use CortexKit on the old Mac again.

**Joining two computers that were each used on their own.** Joining keeps the plugins and personas of your main computer. Those that you had installed only on the other one go away, together with their connections and rules, even when Alfonso says that nothing is deleted. Before you join, install on your main computer what you want to keep.

**Bringing back a computer that you removed.** If you took a computer out under Connected Devices and want it back, run these on that computer: `ck account devices list`, then `ck account devices remove` with the ID of its own key, then `ck account login --pair`. Without the first two, the last one says that this machine is already enrolled, and changes nothing. Then pair the computer with your other computers again.

**Adding a computer whose clock is wrong.** If `ck account login --pair` ends with "… does not match this computer's request; nothing was saved for it", look at that computer's clock. It mustn't be more than five minutes ahead. Set it right, and run `ck account login --pair` again.

**Correcting a memory after a move to another computer.** Each computer numbers its memories itself, and a chat remembers the numbers of the computer that it came from. If you ask a moved Fonso to correct or remove a memory, it may take the wrong one. Do it on Alfonso's Memories page instead, or ask the Fonso to search for the memory first.

**A move to another computer that was stopped halfway.** If the Fonso had been on that computer before, every later move there can end with "Model Runner has newer data", although that isn't so. Your Fonso goes on where it is, and moves to other computers still work. An update repairs it, also where it has already happened.

**Letting a computer add your other computers later.** `ck callosum remote-pair allow <computer> --class computer` also takes back the permission to add phones and Alfonso, if you had given it. To keep it, name all three: `--classes phone,app,computer`. What was added before stays paired.

**Computers in different time zones.** A spending limit for all computers adds them up only while their days start at the same moment. If yours are in different time zones, each one counts only what it spends itself, so together they can spend more than the limit. Give all of them the same time zone: add `"time_zone": "Europe/Madrid"` under `spend_limits` in `cortexkit/astrocyte.jsonc` in the config folder of each computer. Computers in Madrid and Paris, for example, need nothing.

**Rooms are shared between your computers.** The page of Agent Coordination says that sharing is off by default. That's out of date: once your computers are in one account, each new room and its posts are copied to all of them, encrypted, over your own message hub. Boards aren't shared. A computer without a message hub can't make rooms yet.

**A login that another computer keeps.** While that computer sleeps or is off, Fonsos on your other computers can't use the login, and work that waits for an account's limit ends there. Wake that computer, or sign in on the other one with an account or key of its own.

**A plugin that is signed in on another computer.** A plugin's sign-in stays on the computer where you made it. While that computer sleeps or is off, the plugin doesn't work on your other computers. If you remove that computer, sign in again on one of the others.

**Watching GitHub from several computers.** Another computer takes over only while the one that holds the message hub is on; `ck callosum hub show` names it. If that one is off, nothing is lost: the notices come when it's back.

**The first minutes after sleep.** With more than one computer, messages between them can take up to six minutes to arrive after one of them wakes from sleep. The next version needs only a few seconds.

**Automations of a Fonso that moves to another computer.** The automations that it wrote itself stay switched off there, and nothing tells you so. Ask it there: "Please set up your automations again on this computer." Its reminders go on by themselves.

**Fonsos that run on Pi, and Windows.** You can't bring such a Fonso to a Windows computer yet. CortexKit refuses the move, and nothing is lost.

**A Fonso in Claude Code or Pi whose program is newer than CortexKit knows.** It can't move to another computer, even if both have the same version. This version knows Claude Code up to 2.1.358 and Pi up to 1.11.0, and Claude Code updates itself. Update CortexKit first.

**Bringing a project whose database is open.** If a project contains a SQLite database, close the program that uses it before you bring the project's files from another computer. Otherwise you can get the database and its log from two different moments.

## Chats, harnesses and models

**A company's AI gateway works for Claude models only.** You can save a gateway's key for other vendors, but no model uses it yet. For those vendors, use a key of the vendor itself.

**Switching a Fonso to another harness.** A Fonso can change from OpenCode to Claude Code and back, from either of them to Antigravity, and from OpenCode to Model Runner. There's no way back from Antigravity or Model Runner yet. All other changes, such as to or from Pi, aren't possible yet: CortexKit refuses them, and nothing is lost. Choose the harness when you hire the Fonso.

**Changing a Fonso to a model with a larger context window.** On Model Runner, its chat goes on with the smaller window of the two models, so it summarizes earlier than it has to. The next version puts that right by itself with the chat's next message. Until then, hire a new Fonso to get the full window.

**A message sent while AI Model Routing restarts.** During an update, for example, a message that starts in those seconds in OpenCode, Pi or Claude Code can go out on another of your sign-ins than the one you chose. Your account rules and a spending limit don't count for that one answer. The same can happen to a side question in a chat that hasn't run since Third-Party Harnesses was updated.

**When your only sign-in for a provider has ended.** A Fonso on one of its models, on Model Runner, then gets no new messages. The notice speaks of `open_failed` and an API key, but what's missing is the sign-in. Sign in again under *Sign-ins & keys* in Alfonso. A message that you typed yourself you then send again. Everything else that waits arrives by itself within half an hour.

**A chat that waits for a sign-in can stay that way after you signed in again.** This happens only when a provider refuses your sign-in in the middle of a reply. The chat goes on saying "Waiting for you to sign in" and takes no new messages. Nothing is lost. If you have a second account or key for the same model, restarting CortexKit lets the chat go on with that one. Otherwise it goes on after an update.

**A Fonso says that it can't leave the sandbox, although the command is an ordinary one.** The Agent Foundational Toolkit refuses to ask you when a command first loads a script and then uses relative paths, for example `source .venv/bin/activate; python test.py`. Tell the Fonso to name the program and the file with their full paths, for example `/Users/you/project/.venv/bin/python /Users/you/project/test.py`. Then the question comes.

**A Fonso whose account is used up.** It may miss that a command has finished: if a long command ends, or you say something on a call, while no account is free, the Fonso doesn't hear of it. When it can work again, ask it to look at the command, or say it once more.

**Chats from OpenCode.** You can bring in chats that you had with the Magic Context plugin in OpenCode, with their summaries, memories and notes. The old chat stays as it was. Chats from Pi and Oh My Pi can't be brought in yet.

**An import from the Magic Context plugin that stops before the history came.** This happens to chats that began in OpenCode 1 and got new summaries in OpenCode 2. The import then says "Couldn't bring its Magic Context history." Your old chat stays as it was, and the memories and notes are here already. Leave the new Fonso as it is: after the next update of Context and Memory Manager and of Agent Coordination, *Try again* goes on where the import stopped.

**A chat from OpenCode that wasn't started in the project's own folder.** CortexKit can only bring in a chat that was started in the main folder of its project. If you started it in a subfolder or in a separate Git worktree, leave it out for now: it can't start yet, and the import says "Couldn't start it." The same goes for a chat whose folder was renamed or moved since. That one works if you put the folder back under its old name first.

**Chats that you began in OpenCode 1 after you had opened OpenCode 2 once.** They can't be brought in yet.

**Reading old OpenCode chats.** That works only while OpenCode is installed and switched on.

**Shutting the computer down while an answer is being written.** It goes on by itself only if CortexKit starts again within an hour. After that, send a message such as "go on".

**Updating Claude Code, Antigravity and OpenCode that CortexKit installed for you.** They don't update by themselves yet. Run `ck harness install claude-code` again, or the same with `antigravity` or `opencode`.

**An approval that a Claude Code chat waits for.** It ends after about 28 hours, and the chat goes on without it. In the other programs it waits.

**A Pi chat doesn't start on a very busy computer.** It has ten seconds to do so. Try again when the computer has less to do.

## Archiving and retiring a Fonso

**Archiving a Fonso whose project has no folder.** Archiving works and nothing is lost, but this version can't bring the Fonso back, and it can't move it to another computer. Leave such a Fonso where it is until the next version.

**When a Fonso proposes to retire another one.** If you approve it, that Fonso's chat is deleted as well, and the card doesn't say so yet. First save what you still need from the chat.

## Automations, plugins and GitHub

**Reminders while your computer is off.** A reminder that falls due while your computer is asleep or off comes when you open it again. If the computer stays off for many hours after that time, the reminder can be lost without a message. For an important one, tell your Fonso: "Keep this reminder for a week after its time." Automations that run regularly aren't affected.

**Approval cards for plugins.** A card for a plugin's action waits five minutes for your answer. After that it expires, and nothing has run. If you come later, ask the Fonso to try again.

**Removing a plugin.** That doesn't sign you out at the service. If you want that, too, delete the plugin's sign-in under *Sign-ins & keys* in Alfonso. A tool server that you added by its address can't be removed in Alfonso yet: turn it off on the page of each Fonso, and delete its key under *Sign-ins & keys* if it has one.

**The open MCP directory.** Alfonso says that every action asks you first. Tools that the server itself marks as read-only run without asking; everything else asks.

**Two commands in the guide of Service Connections need more than it says.** Use `ck roles take watch.github --reason "this computer should watch"`, and `ck auth github-app create --agent <id of your Fonso>`. For repositories of an organization, add `--org <its name>` to the second one.

**New releases on GitHub.** CortexKit's GitHub app doesn't bring notices about them yet, although the guide of Service Connections says so. For those, add a GitHub key as well.

**Watching GitHub for another project.** If you ask a Fonso to tell you when something changes in the repository of another project of yours, it says that it's watching, but it doesn't hear anything. Ask a Fonso of that project instead.

**A reminder or watch that you removed can come back without asking you.** That happens if its Fonso sets it up again with other words or another interval. So tell the Fonso, too, that you don't want it any more. Automations that a Fonso wrote itself come back only with your approval.

## Backup and restore

**Putting chats back from a backup.** This isn't finished yet. On the same computer it works if none of your Fonsos has moved to another computer or come back since the backup. If one has, its chat may open on neither computer until an update. On a new computer the chats come back as files, but you can't go on with them yet. Keep the backup: an update brings the rest.

**A chat taken over from a cloud backup.** Another computer may say that the chat is still in use. Stop CortexKit on the computer that last used it (`ck stack stop`), leave it stopped for six minutes and try again on the other computer. If a takeover was interrupted and another computer took over in the meantime, the chat can still work on the first computer, but its new messages aren't backed up and nothing says so. Go on with the chat on the computer that took over. If you already wrote on the first one, keep CortexKit's data there. Moving a Fonso between your computers isn't affected.

**`ck doctor` tells you to restore a part from Backup and Restore.** That isn't possible in this version. Leave the part's folder as it is and send us a report with `ck doctor --issue`. For two parts you can help yourself. Approvals: run `ck module stop cingulate`, move `store.db` out of `~/.local/share/cortexkit/cingulate` (on Windows `%LOCALAPPDATA%\cortexkit\cingulate`), and `store.db-wal` and `store.db-shm`, too, if they are there. Then run `ck module start cingulate`. Approvals starts with an empty database. The permissions that you've given stay; open requests and the history are gone. Until you've answered the next request, Agent Coordination may say that permission requests are being handled slowly. That goes away by itself. AI Model Routing: the same steps, with `striatum` in place of `cingulate`. Your settings and sign-ins stay, the record of past work is gone, and running chats can move to another account once.

**Restoring a single file with special characters in its name.** Backup and Restore can't restore one file by itself if its name contains `[`, `]`, `*`, `?` or `#`, such as `[id].tsx`. Restore its folder to a separate place and take the file from there.

## Fonsos that use your apps

**After you allow a permission on a Mac.** Browser and Computer Use can use a new permission only after a restart. The Fonso tells you so. Run `ck module restart cerebellum`.

**Pictures on a Mac.** A Fonso can't take a picture of an app's window while a notification stands at the top right of the screen. Close the notifications first. Reading the app and working in it go on without a picture.

**Typing into apps on Windows.** On a slow or very busy computer, text that a Fonso types into an app can come out wrong. The Fonso notices and says so. Check the text before you use it. And while Task Manager is open, a Fonso can read and press in other apps, but not type into them. Close Task Manager first.

**Saving a sign-in from the Fonso's browser on Windows.** This can fail in this version: the sign-in window stays empty or behind other windows, and the Fonso says that the page didn't load. Nothing is saved then. Sign in in your own Chrome instead, and let the Fonso use the site there.

**Firefox and some other apps on Linux.** A Fonso can't see Firefox, and probably not Qt apps or apps such as VS Code, until you switch on the desktop's accessibility support. Run `gsettings set org.gnome.desktop.interface toolkit-accessibility true` once in a terminal, then close the app and open it again.

**Apps on Linux after a system update.** When Linux has updated a library that an open app uses, a Fonso can't use that app any more. It says that the app can't be read now and that waiting may help. Waiting doesn't help: close the app and open it again.

**Several Fonsos that open their browser at the same moment.** One of them may say that Google Chrome couldn't be verified. Nothing is wrong with Chrome. Ask the Fonso to try again.

## Installing and the terminal

**Installing a harness from Alfonso on Linux.** If installing OpenCode, Claude Code or Pi says "operator confirmation refused", run `ck setup operator-prompt` in a terminal once, and press **Try again**.

**Another place for your data or settings folder.** If only your shell sets `XDG_DATA_HOME` or `XDG_CONFIG_HOME`, `ck` and the CortexKit service look in different folders, and setup doesn't finish. On Linux, set the variable for your whole session, for example in a file in `~/.config/environment.d/`, and log in again before you install. On macOS, install and use `ck` without these variables.

**Typing hidden text in a terminal on Windows.** Backspace doesn't work while `ck auth` asks for something it doesn't show: a key, a password or your recovery words. `ck setup` asks for the recovery words the same way when you add a second computer. Paste the text instead of typing it. If you mistype, press Ctrl+C and run the command again. Alfonso isn't affected.

**Commands on your build servers, on Windows.** The settings page of the Agent Foundational Toolkit says that this isn't for your system, but it works. To turn it on, add `"remote_exec": {"enabled": true}` to `aft.jsonc` in CortexKit's config folder.

**Downloading the search models later.** If you download them while a project is open, the model that puts the best results first isn't used in that project until the Agent Foundational Toolkit starts again. Run `ck module restart aft` once after the download.

**Speech-to-text on your own computer can leave out parts of a recording.** No CortexKit app uses these models yet, so this concerns you only if you download one and use it from your own program. `parakeet-tdt-0.6b-v3` can miss parts when several people speak or the loudness changes, `qwen3-asr-1.7b` in recordings of more than a few minutes, and sometimes in shorter ones with uneven loudness. Nothing says that text is missing. Short recordings of one voice are fine. Cut longer ones at pauses before you send them. The next version repairs both.

**Transcribing on a slow graphics chip.** On a slow graphics chip, for example the one inside an older AMD laptop processor, the Local AI Engine may not be able to transcribe recordings on the computer itself. Every try then ends with an error. Search isn't affected.
