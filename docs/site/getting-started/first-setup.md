---
title: First-time setup with ck setup
description: The setup choices, what they install, and what to do next.
---

`ck setup` installs the CortexKit service and the modules, registers the service to start when you log in, and starts it. The installer runs `ck setup` for you, so you've usually seen it once already. You can run it again at any time. It installs only what's missing. When everything is in place, it changes no programs and ends with a line such as `Done. 22 of 22 parts are installed and healthy.` To update programs that are already installed, use `ck upgrade` instead. If something that is installed is too old for setup, setup updates CortexKit first and then goes on.

## Before you start

Install `ck` first: see [macOS](./install-macos.md), [Linux](./install-linux.md), or [Windows](./install-windows.md).

To see what setup would do without changing anything, run:

```sh
ck setup --dry-run
```

The plan lists each part and the size of the download. Add `--verbose` to see every step, such as downloading and checking each program, placing it, and registering and starting the CortexKit service. Setup leaves out a module that isn't available for your system. Only the plan with `--verbose` names it and says why.

If your terminal goes online through a proxy, set in `HTTPS_PROXY` or a similar variable, setup uses it and saves it for the modules, too. Without one, setup saves the fixed proxy from the network settings of macOS or Windows. It doesn't save a proxy that needs a name and password, and says so.

Setup gets the list and files from `cortexkit.io`. If a file download fails, GitHub is the second way to get it.

## What ck setup asks

On a first install, `ck setup` asks these questions in its terminal screen. Use the arrow keys to select an answer and Enter to confirm.

If this computer has an older CortexKit that setup can't build on, setup starts with one more question: **Update CortexKit first?** Choose **Update** to update it and go on, or **Cancel** to stop without making changes. The update is the one that [`ck upgrade`](../using-ck/update.md) does.

1. On a computer with a desktop: **Install the Alfonso app, too?** In [Alfonso](./alfonso.md) you talk to your Fonsos and answer their questions. The question names the size of the download. With **Yes**, setup installs the app in the same run. After a **No**, setup doesn't ask again; `ck setup alfonso-desktop` installs the app at any time.
2. After it shows the plan: **Install CortexKit?** Choose **Install** to go ahead or **Cancel** to stop without making changes.
3. **Your computers:** is this your first computer, or are you adding one to computers you already have?
   - **This is my first CortexKit computer** makes this computer your main computer, which holds the shared records.
   - **Add this computer to my other computers** leaves your main computer as it is. After the installation, setup helps you sign in, pair with your other computers and get in sync with them. See [Add a second computer](./second-computer.md).
4. On some Linux computers without a desktop: **Choose a password for your vault.** Setup asks this only when neither a keyring nor the system can keep the vault's key safe. See [On a server](./install-linux.md#on-a-server).
5. **Your recovery key:** first a page explains the [Credential Vault](../how-it-works/vault.md). Then you can choose **Show my recovery key**, **Save a protected file** or **Skip for now**. The key is 24 words that you write on paper, or a file that opens with a password you choose. For the file, setup asks where to save it, and you type the password twice. If you forget your vault's password or its key is lost, only the recovery key opens your vault again, and nobody can show the words to you again or reset the file's password. Keep a copy of the file somewhere else than on this computer. Bringing the vault back from CortexKit's cloud backup to a new computer isn't possible yet. It comes with an update, and your recovery key stays good for it. If you skip this, run `ck auth recovery-key create` later. If you're adding a computer, this step comes after the pairing, and setup can bring the key from your other computer.
6. If this computer's graphics hardware can run it: **Search by meaning.** Setup offers to download models that let your Fonsos search by what words mean. The question names the size, which can be more than 2 GB. The models run on this computer, and your text never leaves it. With **Not now**, search works by exact words.
7. If Voice and Media can use a model on this computer and none is installed: **Voice messages.** Choose a model to turn your voice messages into text without sending the audio away. Setup shows the size of each model and downloads the one you choose in the background. **Not now** is selected at first. Without a local model, voice messages use an online speech service if you've set one up.
8. **Safety level:** how often CortexKit asks you before a Fonso does something. The levels are **Open**, **Balanced**, **Careful** and **Locked**. Balanced is recommended. If you already used one of our plugins, and its settings file has an entry that CortexKit doesn't accept, setup names the file and the entry and sets the level for everything else. To choose later, press Esc and run `ck safety set <level>` when you're ready. See [Safety levels](../how-it-works/settings.md#safety-levels).
9. On Linux, if something is missing: a page about what only an administrator can allow, with **Do it now** and **Not now**. See [Approval prompts on Linux](./install-linux.md#approval-prompts-on-linux). If you're adding a computer, setup asks this before the pairing.

On Windows, setup also offers to install PowerShell 7 if it's missing. The commands of your Fonsos need it.

At its end, setup turns on [settings protection](../how-it-works/settings.md#settings-protection) without a question. When a program or a Fonso then changes CortexKit's settings, the change waits for your approval. If it stays off, for example because you chose the safety level Open, the last page says why and what turns it on. Once you have turned it off yourself, setup leaves it off.

You can answer some of them on the command line instead:

```sh
ck setup --yes --first-computer
ck setup --yes --add-computer
ck setup --yes --safety-level careful
```

`--yes` (or `-y`) skips the install confirmation and includes the Alfonso app where setup would offer it. If no safety level is chosen yet, it sets Balanced. It asks none of the other questions: it makes no recovery key, downloads no search or voice models, and can't choose a password for the vault. `--safety-level` picks a level, with or without `--yes`. Without a terminal and without `--yes`, the app isn't installed. With `--yes`, or when there's no terminal, setup makes this computer its own main computer if it has none and never had one. With `--yes --add-computer`, it doesn't do that and tells you to run `ck setup join` in a terminal. Setup never changes a main computer that you have already.

## What each choice installs

Every installation includes these parts of CortexKit:

- the CortexKit service, which starts and watches the modules
- [Message Bus](https://docs.cortexkit.io/modules/ckbus), which carries messages between modules and between your computers
- [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp), which lets your Fonsos (your long-lived AI partners) use the modules' tools
- [Credential Vault](https://docs.cortexkit.io/modules/claustrum), which keeps your secrets
- CortexKit account, with which you sign in if you want to reach this computer from another one

A plain `ck setup` installs these and every module available for your system, and offers the Alfonso app. It doesn't ask you to pick modules. To add or remove modules afterwards, run `ck setup --choose` and tick the ones you want. The settings and data of a module you remove stay on this computer.

To install only some modules, name them:

```sh
ck setup aft
ck setup --with aft,insula --dry-run
```

A module you name also brings the modules it needs. For example, `ck setup --with basal` also installs Approvals and Fonsos and Projects.

These are the names to use with `ck setup`:

| Name in `ck setup` | Module |
| --- | --- |
| `aft` | [Agent Foundational Toolkit](https://docs.cortexkit.io/modules/aft) |
| `mc` | [Context and Memory Manager](https://docs.cortexkit.io/modules/magic-context) |
| `insula` | [Usage Limits](https://docs.cortexkit.io/modules/insula) |
| `claustrum` | [Credential Vault](https://docs.cortexkit.io/modules/claustrum) |
| `account` | CortexKit account |
| `synapse` | [Local AI Engine](https://docs.cortexkit.io/modules/synapse) |
| `fusiform` | [Model Catalog](https://docs.cortexkit.io/modules/fusiform) |
| `cingulate` | [Approvals](https://docs.cortexkit.io/modules/cingulate) |
| `entorhinal` | [Fonsos and Projects](https://docs.cortexkit.io/modules/entorhinal) |
| `astrocyte` | [Spending Tracker](https://docs.cortexkit.io/modules/astrocyte) |
| `striatum` | [AI Model Routing](https://docs.cortexkit.io/modules/striatum) |
| `broca` | [Model Runner](https://docs.cortexkit.io/modules/broca) |
| `cerebellum` | [Browser and Computer Use](https://docs.cortexkit.io/modules/cerebellum) |
| `plexus` | [Service Connections](https://docs.cortexkit.io/modules/plexus) |
| `basal` | [Automations](https://docs.cortexkit.io/modules/basal) |
| `callosum` | [Connected Devices](https://docs.cortexkit.io/modules/callosum) |
| `thalamus` | Third-Party Harnesses |
| `prefrontal` | Agent Coordination |
| `occipital` | [Chat Views](https://docs.cortexkit.io/modules/occipital) |
| `colliculus` | Voice and Media |
| `engram` | Backup and Restore |
| `alfonso-desktop` | The [Alfonso app](./alfonso.md) |

Each module's page explains what it does and its settings.

## The approval prompts

The setup questions only confirm your choices. Some actions also ask you to verify it's you before they go ahead:

- On macOS, use Touch ID or your login password.
- On Windows, use Windows Hello or your password.
- On Linux, enter your password, in the desktop's window or, on a server, in the terminal. Setup offers to allow that at its end; see [Install on Linux](./install-linux.md#approval-prompts-on-linux).

During setup, this can happen when the first computer becomes the main computer, when you pair with another computer, or when a module asks before turning on a feature. It also happens when settings protection is on and setup changes a module's settings: setup then asks once for all of them. If you decline, or Verify it's you can't be shown, setup still finishes the local install and prints the command to run later. Local features work without a main computer. Shared rooms, Fonso locations, and memory sharing wait until there is one and syncing is on.

[Approvals and prompts](../how-it-works/approvals.md) explains why CortexKit asks.

## After setup

When setup is done, its summary starts with `Done.` and the number of parts that are installed and healthy. If a part failed, it starts with `Not finished:` and names the part and the reason. Run `ck setup` again then. The line `Details:` names the log of this run.

The summary also names what is still missing, for example:

- `Alfonso isn't installed.` on a computer that can have the app, with the command that installs it.
- `No safety level is chosen yet` when nobody could be asked for one. `ck safety set balanced` sets the recommended one.

You can look again at any later time, also after a restart:

```sh
ck stack status
```

If something is still missing, it ends with a list that begins with `Not finished yet:`. Each line says what doesn't work now, for example `Saved keys: Your Fonsos' commands can't use your saved keys.` Run `ck setup` again to finish it. It asks only about what is missing. For the few things that setup doesn't do itself, such as opening a locked vault, the line names the command.

To let another agent program use CortexKit's tools, connect it to [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp). For Claude Code, run:

```sh
claude mcp add ck -- ck subc-mcp shim --harness claude-code
```

For other MCP hosts, run `ck subc-mcp shim --harness <name>` as a stdio MCP server, where `<name>` names your harness, for example `opencode` or `codex`. Alfonso doesn't need this step.

Then check that everything is running:

```sh
ck health
```

See [Check the stack](../using-ck/check-the-stack.md). Next you can [use Alfonso](./alfonso.md), [add a phone](./phone.md), or [add a second computer](./second-computer.md).
