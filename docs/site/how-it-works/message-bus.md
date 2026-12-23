---
title: The message bus and connected computers
description: How CortexKit components and devices communicate.
---

Modules reach each other in two ways: through the CortexKit service, for calls that expect a reply, and through the [Message Bus](https://docs.cortexkit.io/modules/ckbus), for messages that are sent and stored, such as events and shared records. The message bus is also how your computers share data with each other.

## The message bus

Every CortexKit installation includes a local message bus. `ck setup` installs it, configures it and starts it; you don't set it up yourself. It has two parts:

- a NATS server (`nats-server`), which carries the messages, and
- the Message Bus module (`ckbus`), which manages it: it gives each module its own bus login, takes logins away again, and sets up the places where messages are stored.

The local bus listens only on your computer (`127.0.0.1`). It works on its own, without a hub or any other computer.

The keys the bus uses to sign its logins are kept in the [Credential Vault](./vault.md), not in a file.

## The hub

When you have more than one computer, one of them is the hub. The other computers connect their local bus to the hub's bus. Shared rooms, locations for your Fonsos (your long-lived AI partners), and memory sharing go through the hub. Everything else keeps working on each computer without it.

What protects the link between computers:

- The connection to the hub uses TLS.
- The hub's port is open only on the hub computer itself (`127.0.0.1`). The other computers reach it through Connected Devices, so you never open a port in your router.
- Messages delivered to another computer are encrypted for that computer and signed by the sender. The keys come from the computers you have paired with [Connected Devices](https://docs.cortexkit.io/modules/callosum).
- If a computer is offline, messages for it wait and are delivered when it reconnects.

### Choosing the hub

The first time you run `ck setup`, it asks whether this is your first CortexKit computer:

- On your **first computer**, setup makes it the hub and turns on the shared registry, which your computers need before they can share rooms, Fonso locations and memory. You can give the answer in advance with `ck setup --first-computer`.
- On an **additional computer**, setup leaves the hub alone. Use `ck setup --add-computer`, then follow [Add a second computer](../getting-started/second-computer.md).

Joining a computer to the others takes two steps, both from Connected Devices:

1. Run `ck callosum enroll` on the new computer and approve the enrollment on a computer you already have.
2. Run `ck callosum pair --computer <name of your hub computer>` on both computers.

### Checking and moving the hub

```sh
ck hub status
```

`ck hub status` shows which computer is the hub and the state of each computer. It changes nothing.

To make a different computer the hub:

```sh
ck hub move <computer>
```

Use the computer's name or fingerprint. Connected Devices asks you to approve the change. Each computer then reconnects to the new hub and sends its own data there. The command waits up to 15 minutes for progress; the move carries on after it exits, and offline computers finish when they come back.

If two of your computers each have their own hub, run `ck hub join <computer>` on the computer that should give up its hub, naming a paired computer in the group you want to join. Approve the hub change, then review the report of shared records and confirm.

For more about pairing and managing computers, see [Connect computers](../using-ck/connect-computers.md).

## Phones and apps

Desktop apps and the phone don't run a CortexKit service of their own. A desktop app talks to the service on the same computer. The phone reaches your computers through [Connected Devices](https://docs.cortexkit.io/modules/callosum); see [Add a phone](../getting-started/phone.md) for how to pair it. The phone is also where you approve larger changes; see [Approvals and prompts](./approvals.md).
