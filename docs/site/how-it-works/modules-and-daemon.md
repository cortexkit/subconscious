---
title: Modules and the daemon
description: What runs in the daemon and how it manages modules.
---

CortexKit is made of one background program, the daemon, and a set of modules. The daemon starts the modules, keeps them running and passes calls between them. Each module does one job, such as keeping your credentials or running models.

## What the daemon does

The daemon is a background service that runs under your own user account. There is one daemon per account. `ck setup` installs it and registers it with your system's service manager, so it starts when you log in:

| Platform | Service |
| --- | --- |
| macOS | launchd agent `cortexkit.subc` |
| Linux | `systemd --user` unit `cortexkit-subc.service` |
| Windows | Task Scheduler task `\CortexKit\subc-daemon`, started at logon |

The daemon does three things:

- **Starts and supervises modules.** It starts every module that is turned on in its configuration, checks their health, and restarts a module that crashes.
- **Routes calls.** Fonsos (your long-lived AI partners), apps, the `ck` command and other modules all reach a module through the daemon. It forwards each call to the right module and the reply back to the caller.
- **Stays out of your data.** The daemon forwards calls without reading what is inside them. It reads only its own control messages, such as "open a connection to this module".

The daemon listens only on your own computer (`127.0.0.1`). Other computers can't connect to it directly. To link computers, see [The message bus and connected computers](./message-bus.md).

To check that the daemon is running:

```sh
ck daemon
```

It prints the daemon's version, how long it has been running and its connection details. Run `ck` with no arguments for a dashboard of the daemon, its modules and their health.

## What a module is

A module is a separate program that provides one part of CortexKit. A few examples:

- [Credential Vault](https://docs.cortexkit.io/modules/claustrum) keeps your keys, tokens and logins.
- [Message Bus](https://docs.cortexkit.io/modules/ckbus) carries messages between modules and between your computers.
- [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp) lets MCP clients, such as coding agents, use the tools that modules offer.
- [Approvals](https://docs.cortexkit.io/modules/cingulate) shows requests that need your decision.

Every module has its own page under Modules in the sidebar. `ck setup` installs the modules you choose; the vault and the message bus are always installed.

Modules run as your user, with your permissions. Install only modules you would be willing to run yourself.

To see the modules the daemon is running:

```sh
ck module list
ck health
```

`ck module list` shows each module with its state and health. `ck health` prints one line of health per module. A health of `unknown` means the module doesn't report its health, not that it is broken.

For one module in detail, use its id, for example:

```sh
ck module status claustrum
```

## Restarts and updates

The daemon restarts a module on its own when the module crashes. If a module crashes too often in a short time, the daemon stops restarting it and leaves it down. Start it again with:

```sh
ck module start <id>
```

You can also restart a module yourself:

```sh
ck module restart <id>
```

A restart waits for calls already in progress to finish, then stops the module and starts it again. Fonsos that were connected reconnect on their own. A call that was in progress when the module stopped may or may not have completed; check before you repeat it.

`ck module stop <id>` and `ck module start <id>` change only the running daemon. The next time the daemon starts, it again runs every module its configuration turns on.

Some settings changes also restart a module. See [Settings and how they are approved](./settings.md).

When you update CortexKit with `ck upgrade`, the daemon is updated first, then each module, then `ck` itself. Each one is restarted and checked before the next. See [Updates and undo](./updates.md).

If the daemon itself stops, the next start cleans up any module it left running before it starts them again. If the daemon doesn't answer, see [Troubleshooting](../troubleshooting/index.md).
