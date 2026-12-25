---
title: First-time setup with ck setup
description: The setup choices, what they install, and what to do next.
---

`ck setup` installs the CortexKit service and the modules, registers the service to start when you log in, and starts it. The installer runs `ck setup` for you, so you've usually seen it once already. You can run it again at any time. It installs only what's missing, and when everything is in place it prints `CortexKit is set up: service running.` To update programs that are already installed, use `ck upgrade` instead. If something that is installed is too old for setup, setup updates CortexKit first and then goes on.

## Before you start

Install `ck` first: see [macOS](./install-macos.md), [Linux](./install-linux.md), or [Windows](./install-windows.md).

To see what setup would do without changing anything, run:

```sh
ck setup --dry-run
```

The plan lists each program to install and numbers the steps, such as downloading and checking each program, placing it, and registering and starting the CortexKit service. If a module is left out on your system, the plan says why.

## What ck setup asks

On a first install, `ck setup` asks these questions in its terminal screen. Use the arrow keys to select an answer and Enter to confirm.

If this computer has an older CortexKit that setup can't build on, setup starts with one more question: **Update CortexKit first?** Choose **Update** to update it and go on, or **Cancel** to stop without making changes. The update is the one that [`ck upgrade`](../using-ck/update-and-undo.md) does, and you can undo it in the same way.

1. On a computer with a desktop: **Install the Alfonso app, too?** In [Alfonso](./alfonso.md) you talk to your Fonsos and answer their questions. The question names the size of the download. With **Yes**, setup installs the app in the same run. After a **No**, setup doesn't ask again; `ck setup alfonso-desktop` installs the app at any time.
2. After it shows the plan: **Install CortexKit?** Choose **Install** to go ahead or **Cancel** to stop without making changes.
3. After the local message bus is running, setup asks whether this is your first computer or you're adding to computers you already have.
   - **This is my first CortexKit computer** makes this computer the hub, the computer that holds the shared records. On success, setup reports `Message-bus hub: this computer is the hub; the shared registry is enabled.`
   - **Add this computer to my other computers** leaves the hub alone and shows the steps to join your other computers. See [Add a second computer](./second-computer.md).

You can answer them on the command line instead:

```sh
ck setup --yes --first-computer
ck setup --yes --add-computer
```

`--yes` (or `-y`) skips the install confirmation and includes the Alfonso app where setup would offer it. Without a terminal and without `--yes`, the app isn't installed. With `--yes`, or when there's no terminal, setup makes this computer its own hub if it has no hub and has never linked to one. Use `--add-computer` to join your other computers instead. Setup leaves existing hubs alone.

## What each choice installs

Every installation includes these parts of CortexKit:

- the CortexKit service, which starts and watches the modules
- [Message Bus](https://docs.cortexkit.io/modules/ckbus), which carries messages between modules and between your computers
- [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp), which lets your Fonsos (your long-lived AI partners) use the modules' tools
- [Credential Vault](https://docs.cortexkit.io/modules/claustrum), which keeps your secrets

A plain `ck setup` installs these and every module available for your system, and offers the Alfonso app. It doesn't ask you to pick modules.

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

During setup, this can happen when the first computer becomes the hub, or when a module asks before turning on a feature. If you decline, or Verify it's you can't be shown, setup still finishes the local install and prints the command to run later. Local features work without the hub. Shared rooms, Fonso locations, and memory sharing wait until the hub and shared registry are set up.

[Approvals and prompts](../how-it-works/approvals.md) explains why CortexKit asks.

## After setup

When setup is done, it prints `Done.` It then names what is still missing:

- `Alfonso isn't installed.` on a computer that can have the app, with the command that installs it.
- `No safety level is chosen yet` when nobody could be asked for one. `ck safety set balanced` sets the recommended one.

You can look again at any later time, also after a restart:

```sh
ck stack status
```

If something is still missing, it ends with a list that begins with `Not finished yet:`. Each line says what doesn't work now, for example `Saved keys: Your Fonsos' commands can't use your saved keys.` Run `ck setup` again to finish it. It asks only about what is missing. For the few things that setup doesn't do itself, such as opening a locked vault, the line names the command.

After a first install, it also prints how to connect an agent:

```text
next: connect your agent — Claude Code: claude mcp add ck -- ck subc-mcp shim --harness claude-code
```

For Claude Code, run that command. For other MCP hosts, run `ck subc-mcp shim --harness <name>` as a stdio MCP server, where `<name>` names your harness, for example `opencode` or `codex`.

Then check that everything is running:

```sh
ck health
```

See [Check the stack](../using-ck/check-the-stack.md). Next you can [use Alfonso](./alfonso.md), [add a phone](./phone.md), or [add a second computer](./second-computer.md).
