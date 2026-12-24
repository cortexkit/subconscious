---
title: Install on Windows
description: Requirements and installation steps for Windows.
---

The installer downloads `ck`, checks it, and then starts [first-time setup](./first-setup.md) for you.

## Requirements

- Windows on x64 or arm64.
- PowerShell. Both Windows PowerShell, which comes with Windows, and PowerShell 7 work.
- You don't need administrator rights. Everything installs into your own account.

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
5. Runs `ck setup` in your terminal. Setup asks whether to install the Alfonso app, too, shows its plan and, on a fresh install, asks whether this is your first CortexKit computer. [First-time setup](./first-setup.md) explains the choices.
6. Checks that a new terminal finds this `ck.exe` before any other `ck` on your `PATH`.

When it finishes, open a new PowerShell or terminal window so the new `PATH` applies.

If the install stops, it prints one line starting with `refusal:` that says why. For example, `refusal: cli-shadowed` means another `ck` comes first on your `PATH`; the message names it. If that entry is in the system `PATH`, an administrator may need to change it. If setup itself didn't finish, run `ck setup` again.

## Check the install

In a new window, run:

```powershell
ck --version
ck health
```

`ck --version` prints the installed version. `ck health` prints one line per module. See [Check the stack](../using-ck/check-the-stack.md) for what the lines mean.

On Windows, CortexKit runs as the Task Scheduler task `\CortexKit\subc-daemon`. If another account on the computer already has that task, yours has your account's SID at the end of its name. It starts when you log on.

Over SSH, and on Windows Server without a desktop, setup doesn't ask about the Alfonso app. On a computer with a desktop, `ck setup alfonso-desktop` installs it from there, too.

Not every module runs on Windows yet. Setup leaves out Context and Memory Manager and Agent Coordination, and says so in its plan. It marks Model Catalog, AI Model Routing, and Model Runner as Windows previews.

When an action needs your approval, Windows asks you to verify it's you, with Windows Hello or your password. See [Approvals and prompts](../how-it-works/approvals.md).

## Uninstall

Preview what would be removed, then remove it:

```powershell
ck setup --uninstall --dry-run
ck setup --uninstall
```

Uninstall removes the programs it placed, the `PATH` entry, and the scheduled task. It keeps your settings and every module's data, and lists what it kept. To remove those too, delete `%APPDATA%\cortexkit\` and `%LOCALAPPDATA%\cortexkit\` yourself.
