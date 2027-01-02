---
title: What CortexKit is
description: An overview of the CortexKit service, modules, and apps.
---

CortexKit runs on your own computers and gives your Fonsos (your long-lived AI partners) shared tools, memory, and credentials. You install it once per computer, with the app Alfonso Setup or with one command in the terminal. After that you use the Alfonso app, the `ck` command, or both.

## The CortexKit service and the modules

Each computer runs one CortexKit service in the background. It starts the modules, restarts them when they fail, and passes messages between them. Each module does one job. For example, [Credential Vault](https://docs.cortexkit.io/modules/claustrum) keeps secrets, [Approvals](https://docs.cortexkit.io/modules/cingulate) asks you before something important happens, and [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp) lets your Fonsos use the tools the modules offer.

[First-time setup](./first-setup.md) installs every module that is available for your system. You can also name the ones you want. Every installation includes the CortexKit service, the [Message Bus](https://docs.cortexkit.io/modules/ckbus), MCP Gateway, Credential Vault, and CortexKit account. [Modules and the CortexKit service](../how-it-works/modules-and-daemon.md) explains how they fit together.

## The apps

- **`ck`** is the command line. Type `ck` on its own in a terminal to open a full-screen view of the service, modules, Fonsos, and paired devices. Type `ck <command>` to run one command. See [Using ck](../using-ck/index.md).
- **Alfonso** is the app for your computer: you talk to your Fonsos, answer approval requests and change settings there. Both ways to install CortexKit bring it to a computer with a desktop. See [Use Alfonso on your computer](./alfonso.md).
- **The CortexKit phone app** pairs with a computer so you can reach CortexKit from your phone. It comes a little later than this release. See [Add a phone](./phone.md).

## What runs on each computer

Every computer you use runs its own service and its own modules. Your computers connect through a message bus. One of them is your main computer: it holds the shared records, and the others stay in sync through it. The first computer you set up becomes the main computer. [Add a second computer](./second-computer.md) shows how another computer joins it.

CortexKit runs on:

| System | Processors |
| --- | --- |
| macOS 15 or newer | Apple silicon |
| Linux, with systemd | x64 and arm64 |
| Windows | x64 and arm64 |

Everything installs into your own user account. You don't need administrator rights to install it. On Linux, an administrator has to allow a few things once, such as the question whether it's you. Setup offers that at its end; see [Approval prompts on Linux](./install-linux.md#approval-prompts-on-linux).

## Alpha status

CortexKit is in alpha. Commands, settings, and screens can change between releases, and some modules aren't available on every system yet. When something goes wrong, run `ck doctor` and see [Troubleshooting](../troubleshooting/index.md).

Next: install CortexKit on [macOS](./install-macos.md), [Linux](./install-linux.md), or [Windows](./install-windows.md).
