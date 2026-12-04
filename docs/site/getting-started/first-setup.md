---
title: First-time setup with ck setup
description: The setup choices, what they install, and what to do next.
---

`ck setup` installs the daemon and the modules, registers the daemon to start when you log in, and starts it. The installer runs `ck setup` for you, so you've usually seen it once already. You can run it again at any time. It installs only what's missing, and when everything is in place it prints `CortexKit is set up: daemon running.` To update programs that are already installed, use `ck upgrade` instead.

## Before you start

Install `ck` first: see [macOS](./install-macos.md), [Linux](./install-linux.md), or [Windows](./install-windows.md).

To see what setup would do without changing anything, run:

```sh
ck setup --dry-run
```

The plan lists each program to install and numbers the steps, such as downloading and checking each program, placing it, and registering and starting the daemon. If a module is left out on your system, the plan says why.

## What ck setup asks

On a first install, `ck setup` asks two questions in its terminal screen. Use the arrow keys to select an answer and Enter to confirm.

1. After it shows the plan: **Install CortexKit?** Choose **Install** to go ahead or **Cancel** to stop without making changes.
2. After the local message bus is running, setup asks whether this is your first computer or you're adding to computers you already have.
   - **This is my first CortexKit computer** makes this computer the hub, the computer that holds the shared records. On success, setup reports `Message-bus hub: this computer is the hub; the shared registry is enabled.`
   - **Add this computer to my other computers** leaves the hub alone and shows the steps to join your other computers. See [Add a second computer](./second-computer.md).

You can answer both questions on the command line instead:

```sh
ck setup --yes --first-computer
ck setup --yes --add-computer
```

`--yes` (or `-y`) skips the install confirmation. With `--yes`, or when there's no terminal, setup skips the hub question. Pass `--first-computer` or `--add-computer` to tell setup what to do. Without either flag, setup reports:

```text
Message-bus hub: not set — run `ck setup --first-computer` on your first computer, or pair this one with your hub computer (`ck callosum pair --computer <name>`).
```

## What each choice installs

Every installation includes these parts of CortexKit:

- the daemon, which starts and watches the modules
- [Message Bus](https://docs.cortexkit.io/modules/ckbus), which carries messages between modules and between your computers
- [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp), which lets your agents use the modules' tools
- [Credential Vault](https://docs.cortexkit.io/modules/claustrum), which keeps your secrets

A plain `ck setup` installs these and every module available for your system. It doesn't ask you to pick modules.

To install only some modules, name them:

```sh
ck setup aft
ck setup --with aft,insula --dry-run
```

A module you name also brings the modules it needs. For example, `ck setup --with basal` also installs Approvals and Agents and Projects.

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
| `entorhinal` | [Agents and Projects](https://docs.cortexkit.io/modules/entorhinal) |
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

Each module's page explains what it does and its settings.

## The approval prompts

The setup questions only confirm your choices. Some actions also require separate approval before they go ahead:

- macOS asks for Touch ID or your login password.
- Windows asks for Windows Hello or your password.
- Linux asks for your password through polkit. This needs a one-time `ck setup operator-prompt`; see [Install on Linux](./install-linux.md#approval-prompts-on-linux).

During setup, this can happen when the first computer becomes the hub, or when a module asks before turning on a feature. If you decline, or the prompt can't be shown, setup still finishes the local install and prints the command to run later. Local features work without the hub. Shared rooms, agent locations, and memory sharing wait until the hub and shared registry are set up.

[Approvals and prompts](../how-it-works/approvals.md) explains why CortexKit asks.

## After setup

When setup is done, it prints `Done.` After a first install, it also prints how to connect an agent:

```text
next: connect your agent — Claude Code: claude mcp add ck -- ck subc-mcp shim --harness claude-code
```

For Claude Code, run that command. For other MCP hosts, run `ck subc-mcp shim --harness <name>` as a stdio MCP server, where `<name>` names your harness, for example `opencode` or `codex`.

Then check that everything is running:

```sh
ck health
```

See [Check the stack](../using-ck/check-the-stack.md). Next you can [add the desktop app](./desktop-app.md), [add a phone](./phone.md), or [add a second computer](./second-computer.md).
