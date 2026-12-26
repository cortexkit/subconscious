---
title: Modules and the CortexKit service
description: What runs in the CortexKit service and how it manages modules.
---

CortexKit is made of one background program, the CortexKit service, and a set of modules. It starts the modules, keeps them running and passes calls between them. Each module does one job, such as keeping your credentials or running models.

## What the CortexKit service does

The CortexKit service runs in the background under your own user account. There is one per account. `ck setup` installs it and registers it with your system's service manager, so it starts when you log in:

| Platform | Service |
| --- | --- |
| macOS | launchd agent `cortexkit.subc` |
| Linux | `systemd --user` unit `cortexkit-subc.service` |
| Windows | Task Scheduler task `\CortexKit\subc-daemon`, started at logon |

The service does three things:

- **Starts and supervises modules.** It starts every module that is turned on in its configuration, checks their health, and restarts a module that crashes.
- **Routes calls.** Fonsos (your long-lived AI partners), apps, the `ck` command and other modules all reach a module through the service. It forwards each call to the right module and the reply back to the caller.
- **Stays out of your data.** The service forwards calls without reading what is inside them. It reads only its own control messages, such as "open a connection to this module".

The service listens only on your own computer (`127.0.0.1`). Other computers can't connect to it directly. To link computers, see [The message bus and connected computers](./message-bus.md).

To check that the service is running:

```sh
ck daemon
```

It prints the service's version, how long it has been running and its connection details. Run `ck` with no arguments for a dashboard of the service, its modules and their health.

## What a module is

A module is a separate program that provides one part of CortexKit. A few examples:

- [Credential Vault](https://docs.cortexkit.io/modules/claustrum) keeps your keys, tokens and logins.
- [Message Bus](https://docs.cortexkit.io/modules/ckbus) carries messages between modules and between your computers.
- [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp) lets MCP clients, such as coding agents, use the tools that modules offer.
- [Approvals](https://docs.cortexkit.io/modules/cingulate) shows requests that need your decision.

Every module has its own page under Modules in the sidebar. `ck setup` installs every available module, or only the ones you choose. The vault, the message bus, MCP Gateway and the program for your CortexKit account are always installed.

Modules run as your user, with your permissions. Install only modules you would be willing to run yourself.

To see the modules the service is running:

```sh
ck module list
ck health
```

`ck module list` shows each module with its state and health. `ck health` prints one line of health per module. A health of `unknown` means the module doesn't report its health, not that it is broken. If your vault is locked, a line above the list says so, because other modules wait for it.

For one module in detail, use its id, for example:

```sh
ck module status claustrum
```

## Restarts and updates

The service restarts a module on its own when the module crashes. If a module crashes again after three restarts within ten minutes, the service waits ten minutes before it tries again. If the module keeps failing, the pauses get longer, up to one hour. To start it at once, run:

```sh
ck module start <id>
```

You can also restart a module yourself:

```sh
ck module restart <id>
```

A restart waits for calls already in progress to finish, then stops the module and starts it again. Fonsos that were connected reconnect on their own. A call that was in progress when the module stopped may or may not have completed; check before you repeat it.

`ck module stop <id>` and `ck module start <id>` change only the running service. The next time the service starts, it again runs every module its configuration turns on.

Some settings changes also restart a module. See [Settings and how they are approved](./settings.md).

When you update CortexKit with `ck upgrade`, the service is updated first, then each module, then `ck` itself. The service and each module are checked before the next part. See [Updates](./updates.md).

If the service itself stops, the next start cleans up any module it left running before it starts them again. If it doesn't answer, see [Troubleshooting](../troubleshooting/index.md).
