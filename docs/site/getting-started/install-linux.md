---
title: Install on Linux
description: Requirements and installation steps for Linux.
---

The installer downloads `ck`, checks it, and then starts [first-time setup](./first-setup.md) for you.

## Requirements

- Linux on x64 or arm64.
- systemd, with a user session you can reach with `systemctl --user`. CortexKit runs its daemon as a systemd user service.
- `bash`, `curl`, and `unzip`.
- One of `shasum`, `sha256sum`, or `openssl`, to check the download. Most systems have `sha256sum`.
- You don't need root. Everything installs into your home folder.

To check the systemd requirement, run:

```sh
systemctl --user show-environment
```

If that prints a list of variables, you're ready. If it fails over SSH or in a container, log in normally first, or run `loginctl enable-linger $USER` and start a new login session.

## Install

Run:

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
6. Asks: `Is this your first CortexKit computer, or are you adding one to computers you already have? [first/add]`. Answer `first` for your first computer, or `add` if you already use CortexKit on another computer.
7. Runs `ck setup`. Setup shows its plan and asks `Continue? [y/N]` before it changes anything. [First-time setup](./first-setup.md) explains the plan.

When it finishes, the script prints how to load `ck` in the terminal you're using:

```text
New terminals find ck on PATH. To load it in this terminal, run:
  source /home/you/.bashrc
```

Run that `source` command, or open a new terminal.

If the install stops, it prints one line starting with `refusal:` that says why. For example, `refusal: systemd-unavailable` means the system has no systemd. If setup itself didn't finish, run `ck setup` again.

## Approval prompts on Linux

Some actions ask you to confirm with your password, through polkit. That needs a small policy file that only an administrator can install. Without it, those actions stop with this message:

```text
operator prompt needs setup: run `ck setup operator-prompt`
```

To install the policy, run:

```sh
ck setup operator-prompt
```

This command runs `sudo` to install the policy, so it asks for your password once. To remove the policy later, run `ck setup operator-prompt --uninstall`. See [Approvals and prompts](../how-it-works/approvals.md).

## Check the install

```sh
ck --version
ck health
```

`ck --version` prints the installed version. `ck health` prints one line per module. See [Check the stack](../using-ck/check-the-stack.md) for what the lines mean.

The daemon runs as the systemd user service `cortexkit-subc.service`. The unit file is in `~/.config/systemd/user/`, or in `$XDG_CONFIG_HOME/systemd/user/` if you set `XDG_CONFIG_HOME`. To see it, run:

```sh
systemctl --user status cortexkit-subc.service
```

## Uninstall

Preview what would be removed, then remove it:

```sh
ck setup --uninstall --dry-run
ck setup --uninstall
```

Uninstall removes the programs it placed, the `PATH` block, and the systemd service. It keeps your settings and every module's data, and lists what it kept. To remove those too, delete `~/.config/cortexkit/` and `~/.local/share/cortexkit/` yourself.
