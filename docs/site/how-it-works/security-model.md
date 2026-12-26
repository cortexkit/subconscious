---
title: The security model
description: CortexKit's protections, their limits, and how to report a security problem.
---

CortexKit runs as an ordinary program in your user account and serves your own computer. Your computers share data only through the message bus hub. This page explains what it protects, what it doesn't, and where the real boundary is.

## What CortexKit protects

**Other user accounts on the same computer.** Your user account is the boundary. Another account can't reach your CortexKit service or your modules:

- The service listens only on your own computer (`127.0.0.1`), never on the network.
- A program must prove it holds a secret key before the service accepts its connection. The service writes that key to a file only your account can read, and refuses to place it in a folder another user could change.
- The service's working folder is private to your account, so other accounts can't even see which modules are running.
- Connections that haven't proven the key yet have a limited number of places, and your own account's local connection (a Unix socket, or a named pipe on Windows) has places of its own. Connections to `127.0.0.1` can't take those. When all places are taken and another connection waits, the service closes the one that has waited longest without proving the key, but never one that is younger than half a second.

**Programs pretending to be a module.** When the service starts a module, it gives that module a one-time secret. A module proves who it is with that secret, so another program can't register under a module's name or act with a module's rights. On macOS, modules signed with Apple's hardened runtime also refuse to let other programs attach a debugger to them.

**Actions nobody intended.** CortexKit can ask a person to approve important changes with Verify it's you on the computer, in the desktop app or on the phone. See [Approvals and prompts](./approvals.md).

**Your secrets.** Keys, tokens and logins stay in the [Credential Vault](./vault.md), not in settings files.

**Downloads.** `ck setup` and `ck upgrade` check every download against its published SHA-256 checksum. Both also check the signature on the list of releases, and refuse a list that is unsigned or wrongly signed. The install script itself relies on its HTTPS connection to `cortexkit.io`.

**Traffic between your computers.** The [message bus](./message-bus.md) listens only on your computer, also on the computer that is the hub. The others reach it through Connected Devices. The link to the hub uses TLS, and messages for another computer are encrypted for that computer and signed by the sender.

## What it does not protect

**Other programs running as you.** Every program that runs under your account can do what you can: read your files, including the service's key, and look into other programs you run. CortexKit can't defend against them. On a Mac, such a program can also start one of CortexKit's programs by itself and use what you allowed that one in System Settings, such as your screen or your microphone. All of this includes agents. If you run an agent you don't trust, run it under a separate user account; it then can't connect to your service or modules.

**Prompts answered by such a program.** An approval stops an action nobody meant to take. It doesn't stop a program running as you that can also answer or hide the prompt.

**Modules and the servers they run.** Modules run as your user, with your permissions. An MCP server that CortexKit runs for you can do the same, unless you give it limited access. On macOS and Linux, a limited server can change only the folders you choose, and it can't read your keys or CortexKit's data; it can still read most of your other files. On Linux this needs bubblewrap 0.8.0 or newer, and without it a limited server doesn't start. On Windows a server with limited access doesn't start at all. Install only modules and MCP servers you would be willing to run directly. See [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp).

**Programs replaced on disk.** Someone who can write to your files can replace an installed program.

**A flood of connections from another account.** Another account on the same computer can't get past the key, but it can open many connections to `127.0.0.1`. That can slow down programs of yours that connect this way, and make some of them try again. It can't take the places reserved for your account's local connection.

**Administrators.** CortexKit doesn't defend against an administrator or `root` on your computer.

## Reporting a security problem

Report security problems privately. Don't open a public issue, pull request or discussion, and don't use `ck doctor --issue`, which files public issues.

On GitHub, open the **Security** tab of the repository and choose [**Report a vulnerability**](https://github.com/cortexkit/subconscious/security/advisories/new). Only the maintainers see your report. If you don't know which part of CortexKit is at fault, use the link above. Include:

- the output of `ck --version` and `ck daemon`,
- your platform (for example macOS on Apple silicon, Linux arm64 or Windows x64), and
- the steps that reproduce the problem.
