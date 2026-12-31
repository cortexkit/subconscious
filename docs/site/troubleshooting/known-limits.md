---
title: Known limits
description: What this version of CortexKit can't do yet, and what to do instead.
---

This page lists what the current version can't do yet or gets wrong, and what helps meanwhile. Most of it goes away with an update. Type the commands in a terminal, on the computer that the entry is about.

Two words are used throughout: a **Fonso** is an agent that you hire in Alfonso, the desktop app, and a **harness** is the program it works in, such as Claude Code, OpenCode or CortexKit's own Model Runner.

## If you already use our plugins

**The Agent Foundational Toolkit's plugin in OpenCode or Pi.** Update it after Setup: run `npx @cortexkit/aft@latest doctor --fix`. A plugin older than 0.65 refuses edits and commands as soon as CortexKit is installed, because both use the same data.

**One wrong entry in `aft.jsonc`.** The Agent Foundational Toolkit leaves out this one entry and keeps your other settings. If the entry is about safety, the strictest value counts until you correct it. This happens mostly with the plugin's file, which can hold old names. Run `ck doctor`: it names the entry. `ck doctor --fix` renames the old ones. Then restart it: `ck module restart aft`.

**The Magic Context plugin in OpenCode, Pi or Oh My Pi, on macOS and Linux.** CortexKit leaves the plugin's settings file as it is, and the plugin works as before. Until an update, CortexKit's own part, Context and Memory Manager, uses its standard settings there, and Alfonso shows no settings for it.

## Privacy and safety

**Claude Code or Antigravity that your company manages.** If your company's rules would send your chats to another address or account, the chat doesn't start in CortexKit and names the rule. Your own Claude Code or Antigravity goes on working outside CortexKit.

**Programs of your own account on a Mac.** The page of Browser and Computer Use says that macOS keeps other programs of your account out of the Fonso's own browser and out of the module. That isn't so. As on Windows and Linux, a program that runs as you can use the sign-ins in that browser and change permissions that you saved. This includes a Fonso's commands when no limits are set for them. Such a program can also start a CortexKit program by itself and use what you allowed it in System Settings, for example to see your screen. See [The security model](../how-it-works/security-model.md#what-it-does-not-protect).

**A key in a program's environment, on a Mac.** A Fonso's command can read the environment variables and the command line of your other running programs, also from inside the sandbox. macOS offers no way to forbid that. CortexKit's own programs keep no secret there. So don't start a program with a key in a variable, such as `API_KEY=… npm start`, while a Fonso works that shouldn't have the key, and give a key for a local MCP server as a [saved key](../how-it-works/vault.md) where the server allows it.

**Linux without bubblewrap.** A Fonso's command can't use PostgreSQL, Docker or an SSH agent through their usual socket files then. A database on `localhost` works. Setup offers to install bubblewrap; see [Limits for commands](../getting-started/install-linux.md#limits-for-commands).

**A coding worker's setup commands run outside the sandbox.** Before a coding worker starts, CortexKit runs the project's own install and build commands in the worker's copy of the project, with your rights, as if you ran them yourself. That also happens when a Fonso starts a worker from another worker's changes that nobody has read yet. To run nothing there, set *Setup commands* under *Worker checkouts* in the project's settings to an empty list.

**You chose the level Open before 27 December.** Since the Agent Foundational Toolkit 0.77.0, commands of your main Fonsos can't read keys and passwords there. If you want them to, choose the level once more: `ck safety set open`, or **Settings → Safety** in Alfonso.

**A command says "No such file or directory", although the file is there.** Fonsos' commands can't open closed places such as `~/.ssh`, and some programs then say this. `ssh` also doesn't know the short server names from your `~/.ssh/config` there. The Fonso can ask you to run such a command outside its sandbox.

**A Fonso changes your settings, and you have no paired phone or second computer.** The change waits for your yes. With core 0.25.57 or later, Alfonso shows it. On a server without Alfonso nothing tells you: look with `ck config status`. `ck config plan` shows the change, and `ck config apply <digest>` approves it.

**Approving larger changes of settings on a server.** Without Alfonso and without a paired phone, the terminal can approve up to ten changed settings of one module at a time. `ck safety set` changes a whole safety level with one question. The terminal can't approve changed lists, or a change of which programs run. For those, run `ck config protect off`, make the change, and turn protection on again. With a module of your own, only Alfonso can turn it on again, so on a server without Alfonso it stays off.

**Removing a computer that you lost or sold.** A lost computer keeps every key and login that it had. So change the keys and passwords that were saved there, and use `ck auth login` to sign in again to the services whose sign-in was on it.

Then remove the lost computer from your account. Alfonso can't do this yet. Do all of these steps in a terminal on one of your other computers:

1. Only if the lost one was your main computer: `ck hub move <name of the computer that you're using now>`.
2. `ck account devices list` shows your computers. Take the lost one out with `ck account devices remove <its key ID>`, and sign in when it asks.
3. `ck account human-token --output sign-in.txt` asks you to sign in to your CortexKit account once more, and writes a proof of it into that file. If you don't use GitHub, add `--method` with `passkey`, `google`, `apple` or `email`. Use the file for the next step within 15 minutes. For another lost computer, make a new one.
4. `ck callosum devices list`, then `ck callosum devices remove <its fingerprint> --account-file sign-in.txt`. It shows a code. Type it in where the command asks for it, and confirm that it's you. Then delete `sign-in.txt`.

To go on with a Fonso of the lost computer, run `ck agents take <the Fonso's name>` on the computer where it should live now.

If the Fonso lived on that computer before and was moved away, it can't start there in this version, although `ck agents take` succeeds. Take another computer.

## Money

**A little too much room under a spending limit while a Fonso works.** When a Fonso's program asks a paid model for a decision, the Spending Tracker can take the price from the money that it set aside for the Fonso's other work. Until the turn ends, and up to two minutes after it, other requests can go over the limit by the cost of those decisions. The total that you spent is always right, and a limit of zero isn't affected.

**A reply that costs more than expected.** If one reply costs more than the Spending Tracker expected, it can let the next steps start although they go over your limit. That can be more than one step in a row. The Tracker still records what each step really cost.

**A question at a spending limit for a model that has just lost its price.** If a chat waits for your answer at a limit, and the model's price disappears from the model list before the chat is opened again, the question can count the step as free. The Fonso then goes on, although the step costs money, and also after a "Don't allow". This needs both things at once, and we haven't seen it cost anybody money. A repaired Model Runner is on its way.

**"Ask me first" at a spending limit.** "Allow once" lets the Fonso take exactly one more step, which is one reply of the model. For the next step it asks again. If it should finish a longer piece of work, raise the limit on the Budgets page instead.

**A limit for one Fonso or one project doesn't stop everything.** Some work that a Fonso causes doesn't name the Fonso when CortexKit checks your limits: the summaries of its chats, lookups that its coding workers start, comment reviews and Athena's reviews. Nightly tasks and summaries can miss a project's limit, too. Paid work can then go ahead after the limit is reached. In our test, the summary still counted toward the Fonso's spending. The overall limit stopped a new summary while the Spending Tracker was running, but not when it was stopped. So if you set limits, set an overall one, too, and keep the Spending Tracker running.

**When your own spending limit stops the history summary, in Model Runner.** If the model for summaries costs money and your limit is reached, a chat in Model Runner says "Summarizing history" for up to 20 minutes and then pauses, again and again. It doesn't try another model, and doesn't name the limit as the reason. Raising the limit helps. No message is lost.

**Leave "Read local app usage" on if you use spending limits.** That switch in the Spending Tracker's settings doesn't only cover apps such as Claude Code or Codex, but also what CortexKit itself spends. Switched off, your limits count nothing and never stop anything. To leave out one app, add it under "Skip usage sources" instead.

**The part of a plan that you keep for your own chats.** It counts for each account's week, not for its five-hour limit. It holds back new workers only when CortexKit chooses the model. Work that is running already goes on, and work that names its model can use the part that you keep.

**Model rules in a project's settings file.** They can choose runners, speed and token limits. They can't keep work off people's own accounts: CortexKit leaves such lines out and uses the rest.

**Automatic sorting needs a key.** Some plugins and automations let a small model sort texts into categories. A plan's sign-in alone doesn't offer such a model. To allow a paid key for this work only, set `automatic_for` to `["broca.classifier"]` for its provider in the settings of AI Model Routing.

**Credit on a ChatGPT or Claude account.** If you bought credit there, or allowed extra usage, CortexKit can go on with it once your plan's quota is used up. The Spending Tracker doesn't count that as money spent yet, and a spending limit doesn't stop it. If you don't want CortexKit to use that credit, open its file `~/.config/cortexkit/striatum.jsonc` in a text editor (on Windows `%APPDATA%\cortexkit\striatum.jsonc`) and add `"accounts": { "paid_credits": false }`. Then no new run starts on it, but a run that's already under way can still use it. To rule that out as well, switch the credit or extra usage off at the provider.

**Pictures, speech and short voice messages.** If CortexKit restarts or updates at the very moment when a provider sends its answer, the job can fail, and the provider can charge for it all the same. Look at the provider's page before you order it again. Videos and long transcripts go on after a restart.

**Voice messages in another language.** With a speech model installed, a voice message in a language that the model doesn't know can fail, and **Try again** can pick the same model. Choose **Online first** in the settings of Voice and Media, under **Voice messages**.

## Updates

**Commands that run during an update on Linux.** The commands of a Fonso go on during an update, and the Fonso gets their result afterwards. Two cases differ: commands that run outside the sandbox end, and without a systemd user session, as in many containers, every update ends all of them. The Fonso hears that the command was cut off. If it doesn't run it again by itself, ask it in the chat.

**An update on a Mac fails, and a part stays off.** Rarely, the update ends with "completion did not become healthy within 180 seconds" and puts the old versions back, but the part that it named, for example the message bus (`ck-bus`), doesn't come back. Nothing is lost. Run `ck stack restart` in the Terminal; your Fonsos pause for about a minute. Then update again. CortexKit 0.25.72 repairs it.

**An update on Windows takes a quarter of an hour, and the computer is busy.** With Settings protection on, the CortexKit service up to 0.25.61 reads its approved settings far too often, for some minutes also after each start of the computer. The update still goes through, so let it finish. Later versions don't do this any more.

**Updating from Alfonso on Windows, up to CortexKit 0.25.57.** When CortexKit opened Alfonso, the update ends at once with "The list of updates couldn't be downloaded. Check the network connection, then try again." The network is fine: the update doesn't find a program of Windows that it needs. Open a terminal and run `ck upgrade` once. From CortexKit 0.25.59 on, the button in Alfonso works.

**Work that runs during your first update on Windows.** The update from CortexKit 0.25.47 or older ends the tool calls that are running at that moment. The Fonso notices and can try again. Later updates and restarts let them finish first.

**Linux before 6.5.** When the CortexKit service updates itself there, its modules start again instead of going on without a pause. On newer kernels they keep running.

**Large updates on Linux with 4 GB of memory.** Where `/tmp` is in memory, as on Ubuntu 26.04 and Fedora, a large update from core 0.25.53 or older can stop with "The download failed, so nothing was changed". Your network is fine. Run `TMPDIR=/var/tmp ck upgrade --backup` instead. Later versions keep their downloads on the disk.

**Alfonso says "There is a newer version now", but shows the same versions.** Any part that is published while you look at the update renews the list, and then CortexKit refuses your press. Nothing was changed. Press **Update** again. This ends after CortexKit 0.25.63.

**CortexKit is slow on Windows.** Windows starts it with a lower priority than your other programs, so starts and commands take longer, above all while the computer is busy. This ends after CortexKit 0.25.63.

**You close the window while `ck upgrade` runs on Windows.** If that happens while CortexKit restarts, the CortexKit service stays off until you sign in to Windows again. Run `ck upgrade` once more: it puts the interrupted part in order, starts the service and finishes the update. This ends after CortexKit 0.25.69.

**Alfonso keeps its old version after an update on Windows or Linux.** If Alfonso is open during an update, its new version waits until you close it. When you shut the computer down with Alfonso open, the old version opens again the next time. Close Alfonso, wait a few seconds and open it again. This ends after CortexKit 0.25.69.

## Networks

**Antivirus programs and company networks that inspect encrypted connections.** CortexKit works there when the inspecting program's certificate is on your computer's own list, but whoever runs the inspection can read what CortexKit sends to the internet, including your sign-ins. See [Company networks and antivirus programs](./inspected-connections.md).

**A proxy set only in your system's settings.** On macOS and Windows, `ck setup` saves a fixed proxy for CortexKit's parts. A script that chooses the proxy and a SOCKS proxy aren't saved, and a part of CortexKit may not use them. On Linux, `ck` doesn't read the system's settings. If a part can't connect, save the proxy in CortexKit's settings: see [Save the proxy for CortexKit](./inspected-connections.md#save-the-proxy-for-cortexkit).

**A proxy that needs a name and password.** CortexKit doesn't save them, so its parts need them in another way. See [Networks with a proxy](./inspected-connections.md#networks-with-a-proxy).

**A proxy that changes.** Setup saves the proxy that it finds, and the saved one counts before your network settings. If your company changes its proxy, change it in CortexKit's settings, too, and restart CortexKit with `ck stack restart`. See [Save the proxy for CortexKit](./inspected-connections.md#save-the-proxy-for-cortexkit).

**macOS asks whether "Connected Devices" or "ck-callosum" may find devices on local networks.** That's Connected Devices, the part of CortexKit that links your computers and phones, and at home it needs an "Allow" to find them directly. Other parts can ask, too, for example when your internet connection uses a proxy in your own network. The question shows their readable names. If you were asked with a name that begins with `ck-`, your answer still counts.

**macOS asks whether "Alfonso Setup" may find devices on local networks.** If you installed with the Alfonso Setup app, macOS can show that name in the question for Alfonso itself, and in **System Settings → Privacy & Security → Local Network**. It is Alfonso, and it wants to reach your other computers directly. Your answer counts for Alfonso either way.

## Vault, keys and sign-ins

**Setup says that this computer is missing a key for the shared registry.** This happened on new first computers with Credential Vault 0.11.0, which was offered on 30 and 31 December 2026 between 22:44 and 00:46 UTC. Everything else is installed and works. The shared list of your Fonsos and projects stays off, and another computer can't join. Credential Vault 0.11.1 repairs it: run `ck upgrade`, then `ck setup`. Nothing is lost.

**Creating your account with an emailed code.** If you'll use CortexKit on more than one computer, choose GitHub, Google, Apple or a passkey when you create your account. With an emailed code you can add your first computer, but a further one only once your account has another way to sign in. Add one on the first computer: `ck account link --primary email --secondary github`, or `google` or `apple`. If your account already has a device, it takes effect after up to 48 hours.

**Two computers with different recovery keys lose their vault.** This happens only with Credential Vault 0.10.0. When two computers in one account have two different recovery keys, the vault stops on both and can't start again. Without the vault, chats have no sign-ins and no keys. Nothing in it is lost. Credential Vault 0.11.1 repairs it: run `ck upgrade` on both computers. `ck` 0.25.68 may still say afterwards that the vault isn't working properly. Wait 15 minutes, then look with `ck module list`. Until both computers have 0.11.0 or later, don't replace your recovery key, and don't make a separate one on the second computer.

**An old "Verify it's you" window on Windows.** When a question runs out after two minutes, or when you answer it on your phone, Windows leaves its window open. A PIN that you enter there does nothing any more. As long as the window is open, CortexKit can't ask you anything new on this computer. Close it with **Cancel**, then try again. After CortexKit 0.25.69 an old window no longer holds up new questions.

**Your vault on a new computer.** CortexKit's cloud backup can't bring your vault to a new computer yet. If you lose your only computer, sign in and add your keys again on the new one. Keep your recovery key: your backups stay good for the update that brings this. Don't put a copy of the old computer's vault folder in the place of the new computer's vault, because Connected Devices doesn't start with it.

**Moving your home folder on a Linux server.** The vault's key opens only while CortexKit's folder keeps its path. In another place, it doesn't open, although the password is right. Before you move your home folder, make a recovery key, or mount the new disk at the old path. If you've moved it already, put the folder back under its old path. Your vault is still there.

## More than one computer

**After a move, `ck machine replaces-old` says "Update CortexKit first".** It needs Credential Vault 0.8.1 or later. Run `ck upgrade` on the new computer, then `ck machine replaces-old` again. Nothing is lost.

**Don't run `ck machine use-again`: it deletes your Fonsos and their chats on that computer.** `ck machine` offers it on an old computer after a copy has replaced it. The deletion can't be undone. Core 0.25.63 and later refuse the command until it works. `ck machine replaces-old` on the new computer isn't affected: go on using that one. Don't run `ck callosum keep-as-new` there either: it can do the same. If you have run one of them already, run `ck stack stop` on both computers and [send a report](send-a-report.md).

**Alfonso doesn't say that the computer was copied.** On a copied computer, its window stays empty and shows "Checking modules" for good. Open a terminal and type `ck machine`: that shows what to do.

**Moving to a new Mac with Migration Assistant, from an older version.** Since core 0.25.55, CortexKit notices that it was copied and [asks which computer counts](../using-ck/new-mac-or-copy.md). It can't notice it if the old Mac never ran that version. So run `ck upgrade` on the old Mac before you start the copy. If you have copied an older version already, use CortexKit on one of the two Macs only: run `ck setup --uninstall` on the other one. Your settings and data stay there. If both have run already, `ck health` says that another computer uses this computer's identity.

**A clone of a virtual Linux or Windows computer.** It has the same system ID as the original, so CortexKit can't tell the two apart and runs on both. They then harm each other: sign-ins end, and messages can get lost. [Give the clone an ID of its own](../using-ck/new-mac-or-copy.md#clones-of-a-virtual-computer) before you connect it to the network. CortexKit then asks on it which computer counts.

**Joining two computers that were each used on their own.** From then on, the main computer's list of installed plugins, skills and personas counts for both, even when Alfonso says that nothing is deleted. Your Fonsos keep the persona that they have. A plugin that only the other computer had is gone, with its connection and your permissions for it. When you install it again on that computer, your sign-in is still there, and you choose again which Fonsos may use it. To hire new Fonsos with a persona that only the other computer had, install it again, too. With Agent Coordination 0.1.10 or older, such a Fonso became a Software Head: choose its persona again on its page.

**Unpairing a phone.** The phone then says that it can't reach your computer. It doesn't say yet that you unpaired it. It has no access any more; to use it again, pair it anew.

**Bringing back a computer that you removed.** If you took a computer out under Connected Devices and want it back, run `ck account login --pair` on that computer and follow what it says. Then pair the computer with your other computers again. Your other computers may show the Fonsos that live there as "Another computer", and can't open their chats: run `ck agents take <Fonso>` for each of them on the computer that came back.

**Opening Alfonso from the Start menu on Windows while it's open.** Its window doesn't come to the front. Instead, a small window says that Alfonso is already open. Click Alfonso in the taskbar. This holds up to Alfonso 0.3.0.

**A permission for a saved key that you gave from another computer.** It can be missing from the list on the computer where you look, also when both are up to date. To take it away, open *Permissions* in Alfonso on the computer whose Fonso uses it.

**Permissions on a computer that comes back.** A permission for a key or a sign-in that you took away on another computer meanwhile can count again on it for a while, until your computers have caught up with each other. So turn your other computers on first. Then open *Permissions* in Alfonso on the computer that came back, and take away what you had taken away before. Let its Fonsos and automations work only after that.

**Correcting a memory of a Fonso that moved before 27 December 2026.** Each computer numbers its memories itself, and the chat of a Fonso that moved with an older version remembers the numbers of the computer that it came from. If you ask it to correct or remove a memory, it may take the wrong one. Do it on Alfonso's Memories page instead, or ask the Fonso to search for the memory first. Moves between two updated computers don't have this problem.

**Computers in different time zones.** A spending limit for all computers adds them up only while their days start at the same moment. If yours are in different time zones, each one counts only what it spends itself, so together they can spend more than the limit. Give all of them the same time zone: add `"time_zone": "Europe/Madrid"` under `spend_limits` in `cortexkit/astrocyte.jsonc` in the config folder of each computer. Computers in Madrid and Paris, for example, need nothing.

**Moving the message hub back to a computer that had it before.** The hub doesn't start there, and every computer stays on "waiting for the new hub". If that happens, delete the folder `ocsp` on that computer. It's empty, and it lies in `~/.local/share/cortexkit/nats-hub/js` on a Mac and on Linux, and in `%LOCALAPPDATA%\cortexkit\nats-hub\js` on Windows. The move then goes on by itself within five minutes. This ends with CortexKit 0.25.64.

**When a computer that already has Fonsos joins another computer's message hub.** Fonsos with a role of their own, such as the Assistant, can get the Software Head's instructions and tools on the joining computer. Chats, memory and permissions stay as they are. Look at each Fonso's page in Alfonso after the join: under **About**, press **Change…**, choose the role again, and press **Change now**. If you had changed ticks on the Tools page or added skills, do that again, too. Agent Coordination repairs this after 0.1.9; what was changed before has to be chosen again. New computers without Fonsos aren't affected.

**Boards aren't shared between your computers.** Rooms are. A computer without a message hub can't make rooms yet.

**A login that another computer keeps.** While that computer sleeps or is off, Fonsos on your other computers can't use the login. Wake that computer, or sign in on the other one with an account or key of its own. Before you switch that computer off for longer, you can also hand the login over: `ck auth move --id <its id> --to "<the other computer>"`, while both are on and share their logins.

**After `ck callosum start-anew` on your only computer.** The computer then has no message hub, and you can't add projects: "hub_not_ready". Run `ck callosum hub set self` once. Everything you had is still there.

**After `ck callosum start-anew` on a computer that was joined to others.** When you pair it again, the permissions and Fonsos that you share between your computers don't come back there. The next version of Credential Vault repairs that, also on a computer that you have already set up again.

**A plugin that is signed in on another computer.** A plugin's sign-in stays on the computer where you made it. While that computer sleeps or is off, the plugin doesn't work on your other computers. If you remove that computer, sign in again on one of the others.

**Watching GitHub from several computers.** Another computer takes over only while the one that holds the message hub is on; `ck callosum hub show` names it. If that one is off, nothing is lost: the notices come when it's back.

**Bringing a project whose database is open.** If a project contains a SQLite database, close the program that uses it before you bring the project's files from another computer. Otherwise you can get the database and its log from two different moments.

## Chats, harnesses and models

**A Fonso that you brought over from Pi doesn't open.** Alfonso says "This Fonso has no session to read", and automations don't reach it. Nothing is lost: the next version of Agent Coordination opens these chats at its first start, also the ones that you brought over earlier. Fonsos from other programs and Fonsos that you hired on Pi work.

**Pi with a GPT model and the effort "None".** OpenAI refuses these requests, so the reply stops with an error, a new quick session doesn't start, and a chat that you bring over stays at "Starting it". "None" is what Alfonso offers first for some GPT models. Choose another effort, such as "Low", and press **Send again**. Nothing you wrote is lost. Do this soon for a chat that you brought over: as long as it has never started, CortexKit can delete its own copy after a restart. Your file in Pi stays, so you can bring the chat over again.

**A company's AI gateway works for Claude models only.** You can save a gateway's key for other vendors, but no model uses it yet. For those vendors, use a key of the vendor itself.

**Switching a Fonso to another harness.** A Fonso can change from OpenCode to Claude Code and back, from either of them to Antigravity, and from OpenCode to Model Runner. There's no way back from Antigravity or Model Runner yet. All other changes, such as to or from Pi, aren't possible yet: CortexKit refuses them, and nothing is lost. Choose the harness when you hire the Fonso.

**A Fonso on OpenCode can't be moved to Model Runner.** The move is refused and nothing is changed: the Fonso goes on working in OpenCode, with its whole chat. The other changes aren't affected. The repair comes with a later version of Model Runner.

**A change to another harness that stops.** The notice says only that it stopped before it finished, not why. The reason stands on the Fonso's page in Alfonso.

**Chats from OpenCode.** You can bring in chats that you had with the Magic Context plugin in OpenCode, with their summaries, memories and notes. The old chat stays as it was. Chats from Pi and Oh My Pi can't be brought in yet.

**Reading old OpenCode chats.** That works only while OpenCode is installed and switched on.

**Shutting the computer down while an answer is being written.** It goes on by itself only if CortexKit starts again within an hour. After that, send a message such as "go on".

**An approval that a Claude Code chat waits for.** It ends after about 28 hours, and the chat goes on without it. In the other programs it waits.

**Nightly work on memories waits after a start.** When your computer or Context and Memory Manager has started again, the nightly work of a project doesn't run until one of the project's chats is opened. Open one chat of each project after a restart. A version after 1.0.0-alpha6 repairs this.

## Archiving and retiring a Fonso

**A Fonso whose project has no folder.** This version can't move it to another computer. Leave it where it is until the next version.

## Automations, plugins and GitHub

**Reminders while your computer is off.** A reminder that falls due while your computer is off comes when you start it again, for at least a week after its time. If the computer stays off for longer, the reminder can be lost without a message.

**Removing a plugin.** That doesn't sign you out at the service. If you want that, too, delete the plugin's sign-in under *Sign-ins & keys* in Alfonso. A tool server that you added by its address can't be removed in Alfonso yet: turn it off on the page of each Fonso, and delete its key under *Sign-ins & keys* if it has one.

**The open MCP directory.** Alfonso says that every action asks you first. Tools that the server itself marks as read-only run without asking; everything else asks.

## Backup and restore

**Putting chats back from a backup.** This isn't finished yet. Restoring a backup gives you the files. On a new computer it doesn't bring your chats back into the app, so you can't go on with them there yet. Keep the backup: an update brings the rest.

**A chat that two computers bring back from the cloud backup.** If you start bringing back a chat and another computer takes it over before you finish, go on with it on that other computer. New messages on the first computer may not be backed up while the other one holds the chat, and nothing says so. Keep CortexKit's data on the first computer: Backup and Restore can try again there once the other computer releases the chat. Moving a Fonso between your computers isn't affected.

**`ck doctor` tells you to restore a part from Backup and Restore.** That isn't possible in this version. Leave the part's folder as it is and send us a report with `ck doctor --issue`. For two parts you can help yourself. Approvals: run `ck module stop cingulate`, move `store.db` out of `~/.local/share/cortexkit/cingulate` (on Windows `%LOCALAPPDATA%\cortexkit\cingulate`), and `store.db-wal` and `store.db-shm`, too, if they are there. Then run `ck module start cingulate`. Approvals starts with an empty database. The permissions that you've given stay; open requests and the history are gone. Until you've answered the next request, Agent Coordination may say that permission requests are being handled slowly. That goes away by itself. AI Model Routing: the same steps, with `striatum` in place of `cingulate`; move `store.db-journal`, too, if it's there. Your settings and sign-ins stay, the record of past work is gone, and running chats can move to another account once.

**Restoring a single file with special characters in its name.** Backup and Restore can't restore one file by itself if its name contains `[`, `]`, `*`, `?` or `#`, such as `[id].tsx`. Restore its folder to a separate place and take the file from there.

## Fonsos that use your apps

**After you allow a permission on a Mac.** Browser and Computer Use can use a new permission only after a restart. The Fonso tells you so. Run `ck module restart cerebellum`.

**Pictures on a Mac.** A Fonso can't take a picture of an app's window while a notification stands at the top right of the screen. Close the notifications first. Reading the app and working in it go on without a picture.

**Typing into apps on a Mac.** A Fonso can only type and use shortcuts in an app when Browser and Computer Use may also record the screen. On macOS 27.3 and newer, the permission to control the computer isn't enough for that. Open **System Settings → Privacy & Security → Screen Recording**, switch on **Browser and Computer Use**, and run `ck module restart cerebellum`.

**WhatsApp and a few other apps on a Mac.** The name of such an app contains a character that nobody can see, so Browser and Computer Use from 0.3.1 on doesn't find it by its name. Tell the Fonso to use the app's id instead, for WhatsApp `net.whatsapp.WhatsApp`.

**Typing into apps on Windows while Task Manager is open.** A Fonso can then read and press in other apps, but not type into them. The same holds for any window with administrator rights at the front. Close Task Manager first.

**Saving a sign-in from the Fonso's browser on Windows.** This can fail in this version: the sign-in window stays empty or behind other windows, and the Fonso says that the page didn't load. Nothing is saved then. Sign in in your own Chrome instead, and let the Fonso use the site there.

**Firefox and some other apps on Linux.** A Fonso can't see Firefox, and probably not Qt apps or apps such as VS Code, until you switch on the desktop's accessibility support. Run `gsettings set org.gnome.desktop.interface toolkit-accessibility true` once in a terminal, then close the app and open it again.

**Apps on Linux after a system update.** When Linux has updated a library that an open app uses, a Fonso can't use that app any more. It says that the app can't be read now and that waiting may help. Waiting doesn't help: close the app and open it again.

**Several Fonsos that open their browser at the same moment.** One of them may say that Google Chrome couldn't be verified. Nothing is wrong with Chrome. Ask the Fonso to try again.

**A short app name can select the wrong app.** In Browser and Computer Use up to 0.3.0, a Fonso that asks for "Editor" on Windows can get the Registry Editor. Check the name on the approval card. If you already allowed that app, or the whole computer, there may be no card. You can take a permission back in Alfonso under Permissions. If you tell a Fonso which app to use, give its full name.

**The recording sign on a Mac says "Subconscious".** While a Fonso looks at an app's window, macOS shows its purple sign in the menu bar. Control Center names "Subconscious" there, not "Browser and Computer Use". Both are CortexKit: Subconscious is the service that starts the parts, and macOS names the program that started another one. The permission itself still belongs to Browser and Computer Use.

## Installing and the terminal

**On a Mac, Setup stops when Google Chrome was never opened.** If Chrome is installed but you haven't opened it yet with your account, Setup ends early with "Not finished: 3 of 22 parts are installed and healthy", and macOS says that it blocked "ck". Open Chrome once, then run Setup again: it goes on where it stopped. This ends after CortexKit 0.25.70.

**On a new Mac, Settings protection can stay off.** Setup should turn it on, so that no program changes CortexKit's settings without your approval. On some Macs that were set up with CortexKit 0.25.60 to 0.25.67, it stays off without a message. `ck config status` shows it in its first line. To turn it on, run `ck config protect on`. From 0.25.68 on, the next update turns it on, unless you turned it off yourself.

**Installing a harness from Alfonso on Linux.** If installing OpenCode, Claude Code or Pi says "operator confirmation refused", run `ck setup operator-prompt` in a terminal once, and press **Try again**.

**A recovery file made on Windows before Credential Vault 0.7.0.** If you typed its password in a terminal, some characters may be missing from it, and then the file doesn't open. An update doesn't repair the file. Make a new one while your vault still opens: `ck auth recovery-key create --to <file>`.

**Transcribing on a slow graphics chip.** On a slow graphics chip, for example the one inside an older AMD laptop processor, the Local AI Engine may not be able to transcribe recordings on the computer itself. Every try then ends with an error. Search isn't affected.
