---
title: Install on macOS
description: Requirements and installation steps for macOS.
---

There are two ways, and both install the same: the app **Alfonso Setup**, or one command in the terminal.

## Requirements

- macOS 15 or newer. On an older macOS, the installer stops before it downloads anything. To update macOS, open System Settings, General, Software Update.
- A Mac with Apple silicon. Intel Macs aren't supported.
- `bash` and `curl`. Both come with macOS.
- `unzip` (also built in).
- A terminal. You don't need administrator rights.
- Google Chrome, if your Fonsos should open websites in a browser of their own. CortexKit runs without it.

## Install with Alfonso Setup

1. Download [Alfonso Setup for Apple silicon](https://github.com/cortexkit/alfonso-desktop/releases/latest/download/alfonso-setup-darwin-arm64.zip) and open the ZIP.
2. Open **Alfonso Setup**. macOS asks whether you want to open an app from the internet: press **Open**.
3. Follow the steps.

Setup downloads CortexKit, shows what it installs, and asks the same questions as [first-time setup](./first-setup.md). At its end it opens Alfonso, where a welcome page helps you connect an AI plan and make your first Fonso. Then you can delete the ZIP and the folder that came out of it.

If CortexKit is already on the computer, you don't need this app. New versions come through [Updates](../using-ck/update.md).

## Install in the terminal

The installer downloads `ck`, checks it, and then starts first-time setup for you. Open Terminal and run:

```sh
curl -fsSL https://cortexkit.io/install | bash
```

Pipe the script into `bash`, not `sh`. Under another shell it stops with `this installer needs bash`.

The script:

1. Downloads the release list from `https://cortexkit.io/releases/v1/index.json`.
2. Downloads the `ck` archive for your Mac and checks its SHA-256 against that list. A mismatch stops the install.
3. Places `ck` at `~/.local/share/cortexkit/cmd/ck`. If you set `XDG_DATA_HOME`, it uses `$XDG_DATA_HOME/cortexkit/cmd/ck` instead.
4. Adds that folder to your `PATH`, in a block marked `# cortexkit-managed PATH begin` and `# cortexkit-managed PATH end` in your shell's startup file (`~/.zshrc` for zsh, `~/.bash_profile` for bash, `config.fish` for fish). If you use bash and have a `~/.bash_login` or `~/.profile` but no `~/.bash_profile`, it uses that file, because bash reads only one of them.
5. Runs `ck setup` in your terminal. Setup asks whether to install the Alfonso app, too, and shows its plan. On a fresh install, it asks a few more questions, such as whether this is your first CortexKit computer. [First-time setup](./first-setup.md) explains them.

When it finishes, the script prints how to load `ck` in the terminal you're using:

```text
New terminals find ck on PATH. To load it in this terminal, run:
  source /Users/you/.zshrc
```

Run that `source` command, or open a new terminal window.

If the install stops, it prints one line starting with `refusal:` that says why. If setup itself didn't finish, run `ck setup` again.

## Check the install

```sh
ck --version
ck health
```

`ck --version` prints the installed version. `ck health` prints one line per module. See [Check the stack](../using-ck/check-the-stack.md) for what the lines mean.

On macOS, CortexKit runs as a launchd agent named `cortexkit.subc`, registered at `~/Library/LaunchAgents/cortexkit.subc.plist`. It starts when you log in.

## Uninstall

Preview what would be removed, then remove it:

```sh
ck setup --uninstall --dry-run
ck setup --uninstall
```

Uninstall removes the programs it placed, the Alfonso app that setup installed, and the launchd agent. It keeps your settings and every module's data, and lists what it kept. The marked block that adds `ck` to your `PATH` stays in your shell's startup file; it does no harm, and you can delete it. To remove your settings and data, too, delete `~/.config/cortexkit/`, `~/.local/share/cortexkit/` and `~/.local/state/cortexkit/` yourself. That deletes your chats and your vault, too, with every key and sign-in in it.

If you go on using our plugins in OpenCode or Pi, don't delete those folders: the plugins keep their settings and data in the same place, in `aft.jsonc`, `magic-context.jsonc` and the folders `aft` and `magic-context`.
