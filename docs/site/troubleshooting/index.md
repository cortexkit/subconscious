---
title: Troubleshooting
description: Where to start when CortexKit is not working.
---

When something in CortexKit isn't working, start with `ck doctor`. It checks the installation, the background service, the CortexKit service and each module, and tells you what to run next. It works even when the service is down.

## Start with ck doctor

```sh
ck doctor
```

The report has two parts. Under "things need attention", each line starting with `!` is a problem, often followed by the command that deals with it:

```text
1 thing needs attention
  ! The CortexKit service isn't running.
      Run: ck stack start
```

Under "Fine", it sums up what is working: whether the service is running, how many modules are running, and how many notes there are. `ck doctor --verbose` shows the notes.

Run the command it suggests, then run `ck doctor` again. For what each finding means and how `ck doctor` can fix some problems for you, see [What ck doctor findings mean](./doctor-findings.md).

More detail:

```sh
ck doctor --verbose          # every note, in full sentences
ck doctor --full             # deep checks, one module at a time
ck doctor --report <file>    # save a private report with module log lines (can name folders and projects)
```

If you can't solve the problem yourself, see [Send a report](./send-a-report.md).

## When the CortexKit service is down

If `ck` commands say they can't reach the CortexKit service, check the background service:

```sh
ck stack status
```

It reports the state of the stack even when the service is offline. To start everything again:

```sh
ck stack start
```

It asks whether it's you, then waits up to two minutes for the service and its modules to become healthy.

If the service is running but doesn't answer, look at what it left behind:

```sh
ck daemon triage
```

`ck daemon triage` reads only the service's working folder; it never contacts the service. It tells you whether the service looks alive, down or unclear, which connection files it found, whether its process is still there, and the last lines of its log.

A service that runs but doesn't answer may be waiting for you. Check whether your system is showing an approval prompt. See [Approvals and prompts](../how-it-works/approvals.md).

If the stack still won't start, restart the service through your system's service manager:

```sh
# macOS
launchctl kickstart -k "gui/$(id -u)/cortexkit.subc"

# Linux
systemctl --user restart cortexkit-subc.service
```

On Windows, in PowerShell:

```powershell
schtasks /End /TN "\CortexKit\subc-daemon"
schtasks /Run /TN "\CortexKit\subc-daemon"
```

If another account on this computer set CortexKit up before you, that task is theirs. Yours is named `\CortexKit\subc-daemon-` followed by your account's SID, which `whoami /user` prints. `ck stack restart` always restarts your own.

If a CortexKit program is missing, `ck doctor` tells you to run `ck setup`, which puts it back. To see why the service stopped, read its log; see [Where logs are](./logs.md).

## Alfonso's window stays empty on Linux

CortexKit doesn't recognize the app, so its panes get no answers. Run `ck doctor`; it names the cause and what to do. The most frequent ones:

- **You started Alfonso from its program file.** Close it, and open it from the menu or with `ck app open alfonso-desktop`.
- **Your system lets programs look into each other while they run.** Run `ck setup operator-prompt`, then close Alfonso and open it again. See [The setting for saved keys and Alfonso](../getting-started/install-linux.md#the-setting-for-saved-keys-and-alfonso).

## Known limits

**Antivirus programs and company networks that inspect encrypted connections.** CortexKit works there when the inspecting program's certificate is on your computer's own list, but whoever runs the inspection can read what CortexKit sends to the internet, including your sign-ins. See [Company networks and antivirus programs](./inspected-connections.md).

**A proxy set only in your system's settings.** On macOS and Windows, `ck setup`, `ck upgrade` and `ck doctor` use it, but a part of CortexKit may not. On Linux, `ck` doesn't read it. If a part can't connect, save the proxy in CortexKit's settings: see [Save the proxy for CortexKit](./inspected-connections.md#save-the-proxy-for-cortexkit).

**A proxy that needs a name and password.** CortexKit doesn't save them, so its parts need them in another way. See [Networks with a proxy](./inspected-connections.md#networks-with-a-proxy).

**Switching a Fonso to another harness.** A Fonso can change from OpenCode to Claude Code and back, from either of them to Antigravity, and from OpenCode to Model Runner. There's no way back from Antigravity or Model Runner yet. All other changes, such as to or from Pi, aren't possible yet: CortexKit refuses them, and nothing is lost. Choose the harness when you hire the Fonso.

**Chats from OpenCode.** You can bring in chats that you had with the Magic Context plugin in OpenCode, with their summaries, memories and notes. The old chat stays as it was. Chats from Pi and Oh My Pi can't be brought in yet.

**Removing a computer that you lost or sold.** A lost computer keeps every key and login that it had. So change the keys and passwords that were saved there, and use `ck auth login` to sign in again to the services whose sign-in was on it.

Then remove the computer from your account. Alfonso can't do this yet. Use a terminal on another computer of your account:

1. Only if it was your main computer: `ck hub move <this computer's name>`.
2. `ck account devices list` shows your computers. Take the lost one out with `ck account devices remove <its key ID>`, and sign in when it asks.
3. `ck account human-token --output sign-in.txt`, and sign in once more. If you don't use GitHub, add `--method` with `passkey`, `google`, `apple` or `email`. The file is good for one removal, within 15 minutes.
4. `ck callosum devices list`, then `ck callosum devices remove <its fingerprint> --account-file sign-in.txt`. Type the code that it shows, and confirm that it's you. Then delete `sign-in.txt`.

Its Fonsos come over with `ck agents take <name>`.

**Bringing back a computer that you removed.** If you took a computer out under Connected Devices and want it back, run these on that computer: `ck account devices list`, then `ck account devices remove` with the ID of its own key, then `ck account login --pair`. Without the first two, the last one says that this machine is already enrolled, and changes nothing. Then pair the computer with your other computers again.

**Adding a computer whose clock is wrong.** If it ends with "… does not match this computer's request; nothing was saved for it", look at that computer's clock. It mustn't be more than five minutes ahead. Set it right, and run the command again.

**macOS asks whether "ck-callosum" may find devices on local networks.** That's Connected Devices, the part of CortexKit that links your computers and phones, and at home it needs an "Allow" to find them directly. Other parts can ask, too, for example when your internet connection uses a proxy in your own network. Their names in this question begin with `ck-`. The next version shows their readable names.

**Transcribing on a slow graphics chip.** On a slow graphics chip, for example the one inside an older AMD laptop processor, the Local AI Engine may not be able to transcribe recordings on the computer itself. Every try then ends with an error. Search isn't affected.

**Creating your account with an emailed code.** If you'll use CortexKit on more than one computer, choose GitHub, Google, Apple or a passkey when you create your account. With an emailed code you can add your first computer, but no further one yet.

**Your vault on a new computer.** CortexKit's cloud backup can't bring your vault to a new computer yet. If you lose your only computer, sign in and add your keys again on the new one. Keep your recovery key: your backups stay good for the update that brings this. Don't put a copy of the old computer's vault folder in the place of the new computer's vault, because Connected Devices doesn't start with it.

**After you start again with an empty vault on Linux.** If this computer was signed in to your account before, `ck account login` stops with "The Credential Vault didn't sign for this computer". Move its old sign-in aside, then run setup again:

```sh
mv ~/.local/state/cortexkit/account ~/.local/state/cortexkit/account.before
ck setup
```

If you've set `XDG_STATE_HOME`, the folder is there instead. Afterwards, remove the computer's old entry with `ck account devices list` and `ck account devices remove`.

**`ck doctor` advises undoing a good update.** If a login in your vault needs signing in again, `ck doctor` may say that the Credential Vault was unhealthy after an update, and advise you to undo it. If another line says that a login needs signing in again, don't undo the update: sign in again.

**A chat from OpenCode whose folder has moved.** If the folder of a chat was renamed or moved since, put it back under its old name before you bring in the chat, or leave that chat out for now. In another folder it can't start yet, and the import says "Couldn't start it."

**Automations of a Fonso that moves to another computer.** The automations that it wrote itself stay switched off there, and nothing tells you so. Ask it there: "Please set up your automations again on this computer." Its reminders go on by themselves.

**Watching GitHub for another project.** If you ask a Fonso to tell you when something changes in the repository of another project of yours, it says that it's watching, but it doesn't hear anything. Ask a Fonso of that project instead.

**Fonsos that run on Pi, and Windows.** You can't bring such a Fonso to a Windows computer yet. CortexKit refuses the move, and nothing is lost.

**Restoring a single file with special characters in its name.** Backup and Restore can't restore one file by itself if its name contains `[`, `]`, `*`, `?` or `#`, such as `[id].tsx`. Restore its folder to a separate place and take the file from there.

**Bringing a project whose database is open.** If a project contains a SQLite database, close the program that uses it before you bring the project's files from another computer. Otherwise you can get the database and its log from two different moments.

**Another place for your data or settings folder.** If only your shell sets `XDG_DATA_HOME` or `XDG_CONFIG_HOME`, `ck` and the CortexKit service look in different folders, and setup doesn't finish. On Linux, set the variable for your whole session, for example in a file in `~/.config/environment.d/`, and log in again before you install. On macOS, install and use `ck` without these variables.

**Linux without bubblewrap.** A Fonso's command can then start programs outside its limits, so it can also reach your saved keys and passwords. Setup offers to install bubblewrap; see [Limits for commands](../getting-started/install-linux.md#limits-for-commands).

**Changing a Fonso to a model with a larger context window.** On Model Runner, its chat goes on with the smaller window of the two models, so it summarizes earlier than it has to. The next version puts that right by itself with the chat's next message. Until then, hire a new Fonso to get the full window.

**Fonsos that type into your apps on Windows.** On a slow or very busy computer, text that a Fonso types into an app can come out wrong. The Fonso notices and says so. Check the text before you use it. And while Task Manager is open, a Fonso can read and press in other apps, but not type into them. Close Task Manager first.

**The first minutes after sleep.** With more than one computer, messages between them can take up to six minutes to arrive after one of them wakes from sleep. The next version needs only a few seconds.

**Typing hidden text in a terminal on Windows.** Backspace doesn't work while `ck auth` asks for something it doesn't show: a key, a password or your recovery words. `ck setup` asks for the recovery words the same way when you add a second computer. Paste the text instead of typing it. If you mistype, press Ctrl+C and run the command again. Alfonso isn't affected.

**Commands that run during an update on Linux.** An update of CortexKit ends the commands that a Fonso is running at that moment. The Fonso hears that the command was cut off. If it doesn't run the command again by itself, ask it to.

**Linux before 6.5.** When the CortexKit service updates itself there, its modules start again instead of going on without a pause. On newer kernels they keep running.

## Ask a person

If nothing here helps, write to [help@cortexkit.io](mailto:help@cortexkit.io). Say which system your computer runs, what you did, and what you saw, word for word if you can. You don't need an account for it.

If you're fine with a public answer, you can also [open an issue on GitHub](./send-a-report.md).
