---
title: Install on Windows
description: Requirements and installation steps for Windows.
---

The installer downloads `ck`, checks it, and then starts [first-time setup](./first-setup.md) for you.

## Requirements

- Windows on x64 or arm64.
- PowerShell. The installer works in both Windows PowerShell, which comes with Windows, and PowerShell 7. Your Fonsos' commands need PowerShell 7. If it's missing, setup offers to install it.
- You don't need administrator rights. Everything installs into your own account.
- Google Chrome, if your Fonsos should open websites in a browser of their own. CortexKit runs without it.
- **Smart App Control has to be off.** CortexKit's Windows programs don't carry a publisher's signature yet, and Smart App Control stops programs that it doesn't know, without asking you. Look in **Windows Security** under **App & browser control**. Many computers have it off, or in evaluation, which is fine. Before you turn it off, read what Windows says there: on some versions you can't turn it on again without resetting Windows.

## Install

Open PowerShell and run:

```powershell
irm https://cortexkit.io/install/win | iex
```

The script:

1. Downloads the release list from `https://cortexkit.io/releases/v1/index.json`.
2. Downloads the `ck` archive for your system and checks its SHA-256 against that list. A mismatch stops the install.
3. Places `ck.exe` at `%LOCALAPPDATA%\cortexkit\cmd\ck.exe`.
4. Adds that folder to your user `PATH`.
5. Runs `ck setup` in your terminal. Setup asks whether to install the Alfonso app, too, and shows its plan. On a fresh install, it asks a few more questions, such as whether this is your first CortexKit computer. [First-time setup](./first-setup.md) explains them.
6. Checks that a new terminal finds this `ck.exe` before any other `ck` on your `PATH`.

When it finishes, `ck` works at once in the PowerShell window in which you ran the command. Close other terminal windows and open them again, so that the new `PATH` applies there.

If the install stops, it prints one line starting with `refusal:` that says why. For example, `refusal: cli-shadowed` means another `ck` comes first on your `PATH`; the message names it. If that entry is in the system `PATH`, an administrator may need to change it. If setup itself didn't finish, run `ck setup` again.

## Check the install

Run:

```powershell
ck --version
ck health
```

`ck --version` prints the installed version. `ck health` prints one line per module. See [Check the stack](../using-ck/check-the-stack.md) for what the lines mean.

On Windows, CortexKit runs as the Task Scheduler task `\CortexKit\subc-daemon`. If another account on the computer already has that task, yours has your account's SID at the end of its name. It starts when you log on.

Over SSH, and on Windows Server without a desktop, setup doesn't ask about the Alfonso app. On a computer with a desktop, `ck setup alfonso-desktop` installs it from there, too.

If a module has no version for your Windows yet, setup leaves it out and installs everything else. To see which ones and why, run `ck setup --dry-run --verbose`.

When an action needs your approval, Windows asks you to verify it's you, with Windows Hello or your password. See [Approvals and prompts](../how-it-works/approvals.md).

## Uninstall

Preview what would be removed, then remove it:

```powershell
ck setup --uninstall --dry-run
ck setup --uninstall
```

Uninstall removes the programs it placed, the Alfonso app that setup installed, and the scheduled task. It keeps your settings and every module's data, and lists what it kept. The entry for `ck` in your user `PATH` stays; it does no harm, and you can remove it in Windows' settings for environment variables. To remove your settings and data, too, delete `%APPDATA%\cortexkit\`, `%LOCALAPPDATA%\cortexkit\` and, if it's there, `%LOCALAPPDATA%\cortexkit-state\` yourself. That deletes your chats and your vault, too, with every key and sign-in in it.

If you go on using our plugins in OpenCode or Pi, don't delete those folders: the plugins keep their settings and data in the same place, in `aft.jsonc`, `magic-context.jsonc` and the folders `aft` and `magic-context`.
