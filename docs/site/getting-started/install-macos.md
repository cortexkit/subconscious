---
title: Install on macOS
description: Requirements and installation steps for macOS.
---

The installer downloads `ck`, checks it, and then starts [first-time setup](./first-setup.md) for you.

## Requirements

- A Mac with Apple silicon. Intel Macs aren't supported.
- `bash` and `curl`. Both come with macOS.
- `unzip` (also built in).
- A terminal. You don't need administrator rights.

## Install

Open Terminal and run:

```sh
curl -fsSL https://cortexkit.io/install | bash
```

Pipe the script into `bash`, not `sh`. Under another shell it stops with `this installer needs bash`.

The script:

1. Downloads the release list from `https://cortexkit.io/releases/v1/index.json`.
2. Downloads the `ck` archive for your Mac and checks its SHA-256 against that list. A mismatch stops the install.
3. Places `ck` at `~/.local/share/cortexkit/cmd/ck`. If you set `XDG_DATA_HOME`, it uses `$XDG_DATA_HOME/cortexkit/cmd/ck` instead.
4. Adds that folder to your `PATH`, in a block marked `# cortexkit-managed PATH begin` and `# cortexkit-managed PATH end` in your shell's startup file (`~/.zshrc` for zsh, `~/.bashrc` for bash, `config.fish` for fish).
5. Asks: `Is this your first CortexKit computer, or are you adding one to computers you already have? [first/add]`. Answer `first` for your first computer, or `add` if you already use CortexKit on another computer.
6. Runs `ck setup`. Setup shows its plan and asks `Continue? [y/N]` before it changes anything. [First-time setup](./first-setup.md) explains the plan.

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

On macOS, the daemon runs as a launchd agent named `cortexkit.subc`, registered at `~/Library/LaunchAgents/cortexkit.subc.plist`. It starts when you log in.

## Uninstall

Preview what would be removed, then remove it:

```sh
ck setup --uninstall --dry-run
ck setup --uninstall
```

Uninstall removes the programs it placed, the `PATH` block, and the launchd agent. It keeps your settings and every module's data, and lists what it kept. To remove those too, delete `~/.config/cortexkit/` and `~/.local/share/cortexkit/` yourself.
