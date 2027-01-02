# Message Bus

The Message Bus carries messages between CortexKit's modules, and between your own computers when you connect more than one. Every CortexKit installation has it, because other modules use it to pass on events and to hand over work. The program is called `ck-bus`, and its module id is `ckbus`.

## What it does

A module is one of the programs that make up CortexKit. When a module has news for others, or work that must not get lost, it gives a message to the Message Bus. The bus stores the message on disk and delivers it, so a module that is restarting gets it a moment later.

The Message Bus has three parts, and `ck module list` shows each one:

- **Message Bus** (`ckbus`) manages the bus. It gives each module its own login, takes the login away when the module's process ends, and sets up the places where messages are stored.
- **Message Bus Server** (`nats-server`) carries the messages. It runs an open source message server called NATS.
- **Message Bus Hub** (`nats-hub`) is a second server for connecting your computers. It is installed on every computer, but it only works on your main computer. On the others it reports that it is idle.

With more than one computer, one of them is your **main computer**: all the others connect to it and stay in sync through it. Messages from one of your computers to another go through the main computer. They don't go directly to the other one. The commands for it are called `ck hub …`.

The Message Bus uses the [Credential Vault](https://docs.cortexkit.io/modules/claustrum) for its keys and [Connected Devices](https://docs.cortexkit.io/modules/callosum) to find and reach your other computers. [Fonsos and Projects](https://docs.cortexkit.io/modules/entorhinal), [Context and Memory Manager](https://docs.cortexkit.io/modules/magic-context) and [Spending Tracker](https://docs.cortexkit.io/modules/astrocyte) are some of the modules that share records through the main computer. A Fonso is a long-lived AI partner in the Alfonso app.

## How to use it

You don't start or set up the local bus yourself. `ck setup` installs it, and the CortexKit service, the program `ck-subc` that runs all modules, starts it.

**See whether the bus works.**

```sh
ck health ckbus
ck health nats-server
```

**See which computer is the main computer.** This changes nothing.

```sh
ck hub status
```

**Make another computer the main computer.** Choose a computer that is on most of the time. Use its name or its fingerprint, the code that identifies it in Connected Devices.

```sh
ck hub move <computer>
```

You approve the change first. Then every computer connects to the new main computer, and its modules send their records there. The command waits up to 15 minutes. The change goes on after that, and a computer that is offline finishes when it comes back.

If you go back to a computer that was the main computer before, it starts empty and your computers send their records again. The old records stay on that computer for 7 days, in `nats-hub/earlier` in the CortexKit data folder, and are then deleted.

**Bring together two computers that are each their own main computer.** Run this on the one that should use the other's main computer, and name a paired computer of the group you want to join:

```sh
ck hub join <computer>
```

You see a report of what will change before you confirm. `ck hub join --cancel` cancels a join that hasn't started to change records yet.

To connect a new computer, follow [Add a second computer](https://docs.cortexkit.io/getting-started/second-computer).

## Features

- The local bus works the same way on macOS, Linux and Windows, and it needs no internet connection.
- It works without a main computer. That is only needed for what your computers share.
- Messages between modules are stored for up to 7 days, and the bus limits how much space they take. Work that a module still has to do stays until the module has done it.
- Messages for another computer wait for up to 7 days while the main computer or that computer is off.
- The phone doesn't run a bus. It reaches your computers through Connected Devices.

**When the main computer is off,** each computer keeps working on its own, and its modules keep exchanging messages locally. Only what goes through the main computer stops: messages to your other computers wait, and shared records on the other computers are not updated. When the main computer comes back, the waiting messages are delivered. A message that has waited longer than 7 days is deleted and isn't delivered any more. If the main computer is gone for good, choose another one with `ck hub move`.

## Security

**What it listens on.** The Message Bus Server listens only on your own computer, at `127.0.0.1`: port 14222 for the modules and port 18222 for its status. The first account on a computer has these ports, and another account has its own; `listen` and `http` in `nats/server.conf` in the CortexKit data folder say which. Other computers can't reach these ports. The status port has no password, so any program on this computer can read counters and connection details there. It shows no message contents.

The main computer opens one more port for the connection between computers, 7422 for the first account on it, also only at `127.0.0.1`. Another account has its own; `leaf_port` in `ckbus/hub.json` in the CortexKit data folder says which. Nobody else on your network can see it. Your other computers reach it through Connected Devices, so you never open a port in your router. The main computer also asks for a login, which it gives only to computers you have paired. When you remove a computer in Connected Devices, the main computer takes its login away. The other computers don't open the port, and a former main computer closes it about 10 minutes after the change.

**What is encrypted, and by whom.**

- The Message Bus on the sending computer encrypts each message that is addressed to another computer, for that one computer, and signs it. The main computer passes it on and can't read its text. It does see which computer it comes from, which one it is for, what kind of message it is and how large it is.
- Records that all your computers share, such as shared rooms, shared memories and spending totals, are different. The connection to the main computer is encrypted with TLS, the method websites use, but the Message Bus doesn't encrypt the records themselves. The main computer stores them and can read them, unless the module that wrote a record encrypted it first. The Credential Vault does that with shared logins.
- Messages between modules on one computer are not encrypted. They don't leave the computer, and they are stored on its disk as they are.

So the main computer should be one you trust as much as the one you work on. Turn on disk encryption there if other people can get at it.

**What it stores.** Everything is in the CortexKit data folder. That is `~/.local/share/cortexkit` on macOS and Linux, and `%LOCALAPPDATA%\cortexkit` on Windows.

| Folder | What is in it |
| --- | --- |
| `nats` | The local server's settings and the stored messages |
| `ckbus` | The bus's own records: who has a login, and messages on their way to other computers |
| `nats-hub` | On the main computer: its settings, waiting messages and the shared records |

The private keys that sign logins are in the Credential Vault, not in these folders. A module's login is valid for 15 minutes and is renewed while the module runs.

**What leaves the computer.** Only messages and records for your other computers, and they go to your main computer. Connected Devices carries them there; its page explains which way the connection takes. The bus itself contacts no online service.

**What it asks you.** The bus itself asks nothing. Changing the main computer needs your approval through Connected Devices.

**Limits.** Any program that runs under your user account can read these folders, just as it can read your other files.

## Settings

This module has no settings.

The Message Bus Server and the Message Bus Hub have none either. CortexKit writes the server's configuration file, so don't edit it by hand. You choose the main computer with `ck hub`.

## Commands

The Message Bus adds no commands of its own. These commands of `ck` belong to it:

| Command | When to use it |
| --- | --- |
| `ck hub status` | See which computer is the main computer, and whether each computer is connected |
| `ck hub move <computer>` | Make another computer the main computer |
| `ck hub join <computer>` | Use another computer as the main computer of this one |
| `ck hub join --cancel` | Cancel a join that is still waiting |
| `ck health ckbus` | Check the bus now |
| `ck module logs ckbus` | Read its log |
| `ck module logs nats-server` | Read the server's log |

## Troubleshooting

`ck doctor` checks that the server's program and files are there, and that the bus can read its own records: its account, the logins it has given out, its record of the main computer, and the messages waiting for your other computers. The check only reads. These checks have no automatic repair.

**"Files the Message Bus Server needs are missing" or "engine program is missing".** Run `ck setup`. It puts them back.

**"The Message Bus can't read …".** One of its files is damaged. Don't delete or edit the file, because it may hold the only record of your account or of waiting messages. Send a report first; see [Send a report](https://docs.cortexkit.io/troubleshooting/send-a-report).

**`ck health ckbus` says "Message bus is down."** The server may still be starting, or the Credential Vault isn't available. Check `ck health nats-server` and `ck health claustrum`. If both are fine and the bus is still down after a minute, read `ck module logs ckbus`.

**"Not connected to your main computer."** `ck health ckbus` and `ck hub status` say this while the main computer can't be reached, and `ck hub status` names it. The bus on this computer works, so its status stays `ok`. If the sentence says that this computer is signed out, run `ck account login`: without your account, it only reaches computers on the same network. Otherwise turn the main computer on and check its internet connection. This computer connects by itself within a few minutes.

**`ck health nats-server` says "This computer is not connected to your main computer."** Modules on this computer still exchange messages. Check that the main computer is on, then run `ck hub status`.

**`ck health nats-hub` says "Another program uses port …, which your other computers connect to."** You don't have to do anything. The main computer looks again for 15 seconds and then moves to two other ports by itself. Your other computers find it there. If the message stays for more than a few minutes, read `ck module logs ckbus`.

**A computer that you made the main computer again isn't ready.** It needs a new key from the Credential Vault first. If the vault is locked, unlock it. `ck module logs ckbus` says what it waits for.

**Another computer doesn't get your changes.** Run `ck hub status`. If it shows `offline` for that computer or for the main computer, turn that computer on. If it shows `needs attention`, run `ck doctor` on both computers. If it says that this computer is out of sync, nothing is lost: run `ck hub join` with the name of your main computer to see the differences and sync again.

**"This computer has no main computer yet."** Shared rooms, Fonso locations and shared memory wait until there is one. With one computer, run `ck upgrade`. With paired computers, run `ck callosum hub set <computer>`.

**On Windows: "The message bus store is still in the Windows Roaming folder."** An older version kept its files in another place. Run `ck hub help windows-roaming` and follow the steps. The bus waits until you have moved the files, so nothing is lost.
