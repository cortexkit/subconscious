---
title: What ck doctor findings mean
description: How to read diagnostic findings and decide whether to approve a fix.
---

`ck doctor` sorts what it finds into two groups. "Things need attention" are problems. "Fine" sums up what works, with a count of notes. Each problem is one sentence, often followed by the command to run. This page explains how to read them and what happens when you let `ck doctor` fix something.

## Reading a finding

A finding looks like this:

```text
  ! Model Runner has crashed at least three times in ten minutes.
      Run: ck module stderr broca
```

The first line says what is wrong, using the module's name. The second line, when there is one, is the next step. Some lines have a different label; for example, a locked vault shows `Enter its password: ck auth unlock`.

Findings you are likely to see:

| Finding | What to do |
| --- | --- |
| Your vault is locked since this computer started. | Run `ck auth unlock` and enter your vault's password. Modules that wait for the vault aren't listed until then; `ck doctor --verbose` shows them. See [The vault](../how-it-works/vault.md). |
| The CortexKit service isn't running. | Run `ck stack start`. |
| The stack was stopped on purpose. | Someone ran `ck stack stop`. Run `ck stack start` when you want it back. |
| The stack's background service isn't installed in the service manager, or is loaded but isn't running. | Run `ck stack start`. |
| The CortexKit service is running but didn't answer in time. It may be busy, for example right after a start. Run ck doctor again in a minute. | Run `ck doctor` again. If the line stays, run `ck daemon triage`. |
| CortexKit can't ask whether it's you (Linux). | Run the command shown: `ck setup operator-prompt`, or `sudo passwd <your account>` if your account has no password, and `ck setup operator-prompt` after it. See [Approvals](../how-it-works/approvals.md). |
| Agent Foundational Toolkit can't fully keep limited commands within their limits, because bubblewrap is missing or its rule isn't switched on (Linux). | Run the command shown: `ck setup operator-prompt`. It needs the administrator password once. On a Linux system that Setup doesn't know, `ck doctor` shows no command; install the package `bubblewrap` with your system's own tools. See [Limits for commands](../getting-started/install-linux.md#limits-for-commands). |
| No safety level is in force on this computer. | Choose one: `ck safety set balanced`, or `open`, `careful` or `locked`. |
| No safety level can be in force: the CortexKit service refuses every change of a setting. | If you run `ck` with `sudo` or from another account, use the account that CortexKit runs under. Otherwise send a doctor report. |
| Other programs on this computer may look into a running one (Linux). Until that's off, your Fonsos' commands can't use your saved keys, and Alfonso's window stays empty if you have the app here. | Run `ck setup operator-prompt`. It needs the administrator password once. See [The setting for saved keys and Alfonso](../getting-started/install-linux.md#the-setting-for-saved-keys-and-alfonso). |
| CortexKit can open Alfonso only on Linux 5.9 or later. | Update your Linux system. The rest of CortexKit works without Alfonso. |
| CortexKit can't recognize Alfonso, because your Linux kernel can't keep other programs from changing a running one. | Use a kernel with Yama, the part of Linux that prevents this. The kernel that your Linux system came with usually has it. The rest of CortexKit works without Alfonso. |
| A program on this computer or in its network inspects encrypted connections, and CortexKit accepts it because its certificate is on this computer's list. | Nothing is wrong. Whoever runs that program can read what CortexKit sends to the internet, as with your browser. See [Company networks and antivirus programs](./inspected-connections.md). |
| A program on this computer or in its network inspects encrypted connections, but CortexKit can't find that program's certificate on this computer's list, so it can't connect to the internet. | Ask the administrator to add the certificate to this computer's list, then try again. See [Company networks and antivirus programs](./inspected-connections.md#if-the-certificate-cant-be-found). |
| The proxy that is set in a variable, in CortexKit's settings or in this computer's network settings didn't answer, refused the connection, or wants a sign-in. | Follow the advice below the finding, or ask your network's administrator. See [Networks with a proxy](./inspected-connections.md#networks-with-a-proxy). |
| The proxy in CortexKit's settings can't be used. | The finding names the file and what is wrong. Correct it there or in Alfonso, in the settings of the CortexKit service. See [Save the proxy for CortexKit](./inspected-connections.md#save-the-proxy-for-cortexkit). |
| Only this terminal uses a proxy, and CortexKit's parts go online without it. | Run `ck setup`. It saves the proxy for them. If the proxy needs a name and password, see [A proxy with a name and password](./inspected-connections.md#a-proxy-with-a-name-and-password). |
| This computer's network settings leave the choice of a proxy to a script or to automatic detection, which CortexKit doesn't use, and it can't connect to the internet without a proxy. | Check that this computer is online. If your network has a proxy, set `HTTPS_PROXY` to its address. See [Networks with a proxy](./inspected-connections.md#networks-with-a-proxy). |
| Changes to CortexKit's settings wait for your approval. | In a terminal, `ck config plan` shows them and how to approve them. See [Settings protection](../how-it-works/settings.md#settings-protection). |
| Settings protection is off (a note, shown by `--verbose`). | The note names the reason and what turns it on. If you turned it off yourself, nothing is said. |
| This computer doesn't use a setting in a settings file. | The note names the file, the setting and the reason, for example that this version doesn't know it. Other valid settings still count. Check the spelling or update CortexKit. |
| CortexKit needs macOS 15 or newer, and this Mac has an older one. | Update macOS in System Settings, General, Software Update. Until then CortexKit gets no updates, and parts of it can fail. `ck setup --uninstall` still works. |
| CortexKit's programs for x64 are installed, but this computer has an Arm processor (Windows). | In a PowerShell window, run `ck setup --uninstall`. It keeps your settings and data. Then [install CortexKit again](../getting-started/install-windows.md), also from PowerShell. |
| This installation is missing a program, or a program was changed after it was installed. | Run the command shown: `ck setup`, or `ck setup` with the name of the part. |
| CortexKit can't read its approved settings, so it starts no modules. | Approve the settings again in Alfonso, or turn settings protection off with `ck config protect off`. |
| A module is stopped, and a sentence says why. For example, settings protection is on, and the module's program isn't the approved one. | Do what the sentence says. `ck config status` shows what waits for your approval. |
| A module has crashed at least three times in ten minutes, or stopped after a failure. | Read its recent error output with `ck module stderr <id>`, and its logs (see [Where logs are](./logs.md)). The service tries it again later by itself, first after ten minutes. To start it at once, run `ck module start <id>`. |
| An operator stopped a module. | Run `ck module start <id>` if you want it running. |
| A module isn't responding, isn't accepting requests, or isn't ready. | Run the command shown: `ck module restart` with the module's id. |
| A module is off and can't start again by itself. | Run `ck stack restart`. It starts CortexKit again, and your Fonsos pause for about a minute. |
| CortexKit couldn't tell whether its background service is running. | Follow the sentence. On a Linux server, this happens after `su` or `sudo -u`, or in a scheduled job, when that user isn't logged in. Log in as that user, or type `loginctl enable-linger` once as that user. |
| An update left something unhealthy. | First look whether a login needs signing in again or the vault waits for its password: then the update is fine. Otherwise run `ck doctor --fix`. See [Updates](../how-it-works/updates.md). |
| The database of a part lies in another folder, so it wasn't checked. | The part's folder holds a link, and the part works with it. But `ck doctor` can't check the database, and an update can stop because it can't save a copy of it. [Move it back](#move-a-database-back-into-its-parts-folder). |
| Only a little space is free on the disk holding the stack's data. | Free some space before you update. |
| The stack's data, settings or connection files are accessible to other users. | Restrict access to the location named. |
| This computer has no main computer yet. | Run the command shown: `ck upgrade` on a lone computer, or `ck callosum hub set <computer>` when another computer is paired. See [The message bus and connected computers](../how-it-works/message-bus.md). |
| The Message Bus can't read its saved account, access records, or messages waiting for other computers. | Send a doctor report before changing anything. |
| The Message Bus Server is missing something it needs to start. | Run `ck setup` to put it back. If doctor says its engine isn't marked as a program, follow the steps it shows instead. |
| Two sets of MCP Gateway settings are keeping apps from connecting. | Keep the settings you want to use and remove the other set. |

A module's "starting", "restarting" or "finishing work before it stops" is a passing state. Run `ck doctor` again in a minute. If the module is still off after a few minutes, `ck doctor` says so and names the command that helps.

For more detail on each finding, and for the id of its module, run `ck doctor --verbose`. For the whole report in a form scripts can read, run `ck doctor --json`.

For a serious problem, a module can add a longer explanation and up to four commands. They stand below the problem, further to the right, under a line such as "Credential Vault suggests:". `ck` doesn't run these commands. Read them, and type them yourself if you agree. For smaller problems and notes, `ck doctor --verbose` shows them.

## Module checks

Many modules come with their own check, which `ck doctor` runs. A module check can find problems inside the module and offer to repair them.

The normal run is quick. For a deeper check:

```sh
ck doctor --full
```

`--full` checks modules one at a time, and each check can take up to 30 minutes. If a deep check needs the module to stop, `ck doctor` asks first. Fonsos are your long-lived AI partners:

```text
Stop <module> for up to 30 minutes to finish its deep checks? Fonsos that use it wait until it is back. [y/N]
```

## Fixes that ask first

`ck doctor` changes nothing unless you ask it to fix:

```sh
ck doctor --fix
```

With `--fix`, it does two kinds of repair.

**Repairs of the parts.** These come first. Each repair a part offers is either safe or risky. `ck doctor --fix` offers the safe repairs first and the risky ones after them, one at a time. For each, it shows the part, the problem, the steps it will take and whether the part must stop:

```text
Backup and Restore: <the problem>
  - <step>
  - <step>
CortexKit stops this part for the fix and starts it again afterwards.
Apply this fix? [y/N]
```

For a risky repair, the question is `Apply this risky fix? [y/N]`.

Nothing happens unless you type `y`. Read the steps before you answer, especially for a risky repair.

If the part must stop, `ck doctor` stops it, applies the repair, and starts it again. Stopping or starting a part may itself ask for your approval.

The repair then asks whether it's you. On a computer with a desktop, a window asks. On a Linux computer without one, or over SSH, the question for your password appears in the same terminal.

You need a terminal to answer. Without one, no repair starts. On Windows, type the answer in a console window.

At the end, `ck doctor` prints one line per repair. It says what happened and, if the repair didn't start or didn't work, what you can do next.

If the problem was found by a deep check, the finding suggests `ck doctor --full --fix`; run that to repair it.

**Undoing an update.** If a part worked before an update and still fails after the repairs, `ck doctor --fix` can offer to bring back the state from before the update. It doesn't offer that when the part itself says that something else is wrong, for example a damaged database, a full disk, a sign-in or a vault that waits for its password: an older version would have the same trouble. Only when an update stopped halfway does the undo come first. Run `ck doctor --fix` again after it for the repairs.

`--fix` checks only this computer's own CortexKit service. It can't be combined with `--subc`.

## Move a database back into its part's folder

Each part of CortexKit keeps its databases in its own folder: `~/.local/share/cortexkit/<id>` on macOS and Linux, and `%LOCALAPPDATA%\cortexkit\<id>` on Windows. If a file there is only a link to another place, `ck doctor` leaves that database out, and an update that has to save a copy of it stops before it changes anything. The part itself works.

To move it back:

1. Run `ck stack stop`. A database may be moved only while nothing writes to it.
2. In the part's folder, look where the link leads. On macOS and Linux, `ls -l` shows it.
3. Delete the link. Then move the database from the other place into the part's folder, under the link's name. If files with the same name and the endings `-wal` and `-shm` lie beside it, move them, too. They belong to it.
4. Run `ck stack start`, and then `ck doctor --full`.

If the disk has no room for the database, make room first. A backup or an update needs the same room again for its copy.
