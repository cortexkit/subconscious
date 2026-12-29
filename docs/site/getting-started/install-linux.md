---
title: Install on Linux
description: Requirements and installation steps for Linux.
---

There are two ways, and both install the same: the app **Alfonso Setup** on a computer with a desktop, or one command in the terminal.

## Requirements

- Linux on x64 or arm64.
- systemd, with a user session you can reach with `systemctl --user`. CortexKit runs as a systemd user service.
- `bash`, `curl`, and `unzip`.
- One of `shasum`, `sha256sum`, or `openssl`, to check the download. Most systems have `sha256sum`.
- You don't need root. Everything installs into your home folder.
- Google Chrome from Google's `.deb` or `.rpm` package, if your Fonsos should open websites in a browser of their own. The Snap and Flatpak versions, and other browsers, don't work for it. CortexKit runs without it.

To check the systemd requirement, run:

```sh
systemctl --user show-environment
```

If that prints a list of variables, you're ready. If it fails over SSH or in a container, log in normally first, or run `loginctl enable-linger $USER` and start a new login session.

## Install with Alfonso Setup

This needs a desktop and glibc 2.34 or newer, as in Ubuntu 22.04, Debian 12 and Red Hat Enterprise Linux 9.

1. Download Alfonso Setup for [x64](https://github.com/cortexkit/alfonso-desktop/releases/latest/download/alfonso-setup-linux-x64.zip) or [Arm64](https://github.com/cortexkit/alfonso-desktop/releases/latest/download/alfonso-setup-linux-arm64.zip), and extract the ZIP. Leave its files together.
2. Open **alfonso-setup** in the new folder.
3. Follow the steps.

Setup downloads CortexKit, shows what it installs, and asks the same questions as [first-time setup](./first-setup.md). At its end it opens Alfonso, where a welcome page helps you connect an AI plan and make your first Fonso. Then you can delete the ZIP and the folder that came out of it.

If CortexKit is already on the computer, you don't need this app. New versions come through [Updates](../using-ck/update.md).

## Install in the terminal

The installer downloads `ck`, checks it, and then starts first-time setup for you. Run:

```sh
curl -fsSL https://cortexkit.io/install | bash
```

Pipe the script into `bash`, not `sh`. On Debian and Ubuntu, `sh` is a different shell, and the script stops with `this installer needs bash`.

The script:

1. Checks for systemd, `curl`, and `unzip`.
2. Downloads the release list from `https://cortexkit.io/releases/v1/index.json`.
3. Downloads the `ck` archive for your system and checks its SHA-256 against that list. A mismatch stops the install.
4. Places `ck` at `~/.local/share/cortexkit/cmd/ck`. If you set `XDG_DATA_HOME`, it uses `$XDG_DATA_HOME/cortexkit/cmd/ck` instead.
5. Adds that folder to your `PATH`, in a block marked `# cortexkit-managed PATH begin` and `# cortexkit-managed PATH end` in your shell's startup file (`~/.bashrc` for bash, `~/.zshrc` for zsh, `config.fish` for fish).
6. Runs `ck setup` in your terminal. On a computer with a desktop, setup asks whether to install the Alfonso app, too. Then it shows its plan. On a fresh install, it asks a few more questions, such as whether this is your first CortexKit computer. [First-time setup](./first-setup.md) explains them.

When it finishes, the script prints how to load `ck` in the terminal you're using:

```text
New terminals find ck on PATH. To load it in this terminal, run:
  source /home/you/.bashrc
```

Run that `source` command, or open a new terminal.

If the install stops, it prints one line starting with `refusal:` that says why. For example, `refusal: systemd-unavailable` means the system has no systemd. If setup itself didn't finish, run `ck setup` again.

## The Alfonso app on Linux

`ck setup` offers the app when you're logged in with a desktop, or when the computer starts into one. That also works over SSH. On a server without a desktop, setup doesn't mention the app.

The app can need a newer Linux than CortexKit itself does. Setup finds that out with the download. It then says which version of glibc the app needs, installs everything else, and doesn't ask again until the system is updated.

## Approval prompts on Linux

Before something important, such as pairing a phone, CortexKit asks for your password to make sure it's you. Linux asks for it, not CortexKit, and an administrator has to allow that once. At its end, `ck setup` offers to do it, on one page with [the setting for your saved keys](#the-setting-for-saved-keys-and-alfonso) and [bubblewrap](#limits-for-commands) if they are missing. `sudo` then asks for your password in the terminal; if you set up CortexKit in the Alfonso app, the system's own window does.

You can also do it later:

```sh
ck setup operator-prompt
```

If your account is no administrator of the computer, Linux doesn't accept your password for this. `ck` then shows one command. Send it to an administrator, who runs it on this computer under their own account. Afterwards everything works for yours.

Until then, those actions stop with this message:

```text
Verify it's you isn't set up on this computer; run `ck setup operator-prompt`
```

An update of CortexKit can bring a newer version of the rule. Run the same command again to install it. To remove it, run `ck setup operator-prompt --uninstall`.

### The setting for saved keys and Alfonso

On some Linux systems, such as Debian, Red Hat, Rocky Linux and AlmaLinux, any of your programs may look into another one while it runs, and change it. Two things don't work then:

- Your Fonsos' commands can't use your saved keys. Another program could read a key from a running command, so the [Credential Vault](../how-it-works/vault.md) gives none out.
- Alfonso's window stays empty, if you have the app on this computer. CortexKit can't tell whether Alfonso itself approves something, so it doesn't recognize it.

`ck setup` and `ck setup operator-prompt` offer to turn that off, with the same password, also on a server without Alfonso. `ck doctor` tells you as long as it's on.

They write one file, `/etc/sysctl.d/60-cortexkit.conf`, which sets `kernel.yama.ptrace_scope` to 1, now and after each restart. Afterwards a debugger needs `sudo` to look into a program that already runs. `ck setup operator-prompt --uninstall` removes the file again. If you remove CortexKit, the file stays, and `ck` names the command that deletes it. The setting counts for the whole computer. So while another account on it uses CortexKit, `ck` leaves the file alone and says so.

A few Linux kernels are built without this setting. Setup can't change anything there, so it offers nothing.

### Limits for commands

Agent Foundational Toolkit limits what a command may do. On Linux it needs bubblewrap for that, a small program that many computers don't have. Without it, a command that runs with limits can still use your SSH keys, and it can change CortexKit's own files.

When Agent Foundational Toolkit misses it, `ck setup` and `ck setup operator-prompt` offer to install it, with the same password as the rest of the page:

| System | What Setup does |
| --- | --- |
| Ubuntu 24.04 and newer | Installs the packages `bubblewrap` and `apparmor-profiles`, copies Ubuntu's own rule to `/etc/apparmor.d/bwrap-userns-restrict`, and switches it on. |
| Older Ubuntu, Debian | Installs the package `bubblewrap`. |
| Fedora, Red Hat | Installs the package `bubblewrap`. |

Systems made from one of these, such as Linux Mint or Rocky Linux, are treated the same. On other systems, install bubblewrap with the system's own tools.

This can take a few minutes. If your system is installing updates at that moment, Setup waits up to three minutes for them. Once the packages are being unpacked, Setup doesn't stop halfway, not even when you press Ctrl-C. If an administrator already has another rule with that name, Setup leaves it as it is.

Afterwards Setup asks Agent Foundational Toolkit whether it really works, and tells you if it doesn't. If you remove CortexKit, bubblewrap and its rule stay, because other programs may use them.

### On a server, without a screen

Without a desktop, the question appears in the terminal in which you typed the command, also over SSH:

This example is from a computer with the safety level Locked, which also asks before a module restarts:

```text
$ ck module restart aft
==== AUTHENTICATING FOR io.cortexkit.subc.elevate.u1000 ====
Restart module aft — requested by ~/.local/share/cortexkit/cmd/ck
Authenticating as: ada
Password:
```

Type the password of your account. It's asked for every time. A phone that you paired can confirm most things, too, and is the better way, because it's another device.

**An account without a password** is normal on rented servers, where you log in with a key. Then there is nothing to type, and nobody can confirm anything. `ck setup` and `ck doctor` tell you so. Set a password with:

```sh
sudo passwd $USER
ck setup operator-prompt
```

Choose a long one: if the server allows logins with a password, it works there, too. Logging in with your key stays as it is.

## On a server

The [Credential Vault](../how-it-works/vault.md) locks your sign-ins and keys with a key of its own. On a computer with a desktop, your keyring keeps that key. On a server, the system encrypts it for this computer, if it has systemd 256 or newer. You don't have to do anything then.

On an older system, a password does it. `ck setup` asks you to choose one, with at least 12 characters. Run it yourself in a terminal the first time, because `ck setup --yes` can't ask.

After every restart of the computer, enter the password once:

```sh
ck auth unlock
```

Until then, your Fonsos on this computer wait, and your phone can't reach it. `ck doctor` tells you when the vault is locked. CortexKit doesn't store the password anywhere. If you forget it, only your recovery key helps, unless the vault was never used: see [If you forgot the password](../how-it-works/vault.md#if-you-forgot-the-password).

## Keep it running on a server

On a computer without a desktop, Linux ends everything of your account when your last session closes, CortexKit and the work of your Fonsos included. To keep CortexKit running after you log out, and to have it start with the computer, type this once:

```sh
loginctl enable-linger
```

It needs no administrator. `ck setup` reminds you at its end, as long as it isn't set. `loginctl disable-linger` takes it back.

What this protects, and what it doesn't, is in [Approvals and prompts](../how-it-works/approvals.md#on-a-linux-server).

## Check the install

```sh
ck --version
ck health
```

`ck --version` prints the installed version. `ck health` prints one line per module. See [Check the stack](../using-ck/check-the-stack.md) for what the lines mean.

CortexKit runs as the systemd user service `cortexkit-subc.service`. The unit file is in `~/.config/systemd/user/`, or in `$XDG_CONFIG_HOME/systemd/user/` if you set `XDG_CONFIG_HOME`. To see it, run:

```sh
systemctl --user status cortexkit-subc.service
```

## Uninstall

Preview what would be removed, then remove it:

```sh
ck setup --uninstall --dry-run
ck setup --uninstall
```

Uninstall removes the programs it placed, the Alfonso app that setup installed, and the systemd service. It keeps your settings and every module's data, and lists what it kept. The marked block that adds `ck` to your `PATH` stays in your shell's startup file; it does no harm, and you can delete it. If your vault has a password, a later `ck setup` asks for it and opens the vault again. To remove your settings and data, too, delete `~/.config/cortexkit/`, `~/.local/share/cortexkit/` and `~/.local/state/cortexkit/` yourself. That deletes your chats and your vault, too, with every key and sign-in in it.

If you go on using our plugins in OpenCode or Pi, don't delete those folders: the plugins keep their settings and data in the same place, in `aft.jsonc`, `magic-context.jsonc` and the folders `aft` and `magic-context`.
