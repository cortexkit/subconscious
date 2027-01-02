---
title: The message bus and connected computers
description: How CortexKit components and devices communicate.
---

Modules reach each other in two ways: through the CortexKit service, for calls that expect a reply, and through the [Message Bus](https://docs.cortexkit.io/modules/ckbus), for messages that are sent and stored, such as events and shared records. The message bus is also how your computers share data with each other.

## The message bus

Every CortexKit installation includes a local message bus. `ck setup` installs it, configures it and starts it; you don't set it up yourself. It has two parts:

- a NATS server (`nats-server`), which carries the messages, and
- the Message Bus module (`ckbus`), which manages it: it gives each module its own bus login, takes logins away again, and sets up the places where messages are stored.

Setup also installs a second server, the Message Bus Hub (`nats-hub`). It works only on [your main computer](#your-main-computer). On the others it reports that it is idle.

The local bus listens only on your computer (`127.0.0.1`). It works on its own, without any other computer.

The keys the bus uses to sign its logins are kept in the [Credential Vault](./vault.md), not in a file.

## Your main computer

When you have more than one computer, one of them is your main computer, and the others stay in sync through it. Shared rooms, locations for your Fonsos (your long-lived AI partners), and memory sharing go through it. Everything else keeps working on each computer without it.

The commands for it are called `ck hub …`: inside CortexKit, the main computer is the hub that the message buses of the other computers connect to.

What protects the link between computers:

- The connection to the main computer uses TLS.
- Its port for the others is open only on the main computer itself (`127.0.0.1`). The other computers reach it through Connected Devices, so you never open a port in your router.
- Messages delivered to another computer are encrypted for that computer and signed by the sender. The keys come from the computers you have paired with [Connected Devices](https://docs.cortexkit.io/modules/callosum).
- If a computer is offline, messages for it wait for up to 7 days and are delivered when it reconnects.

Records that all your computers share, such as shared rooms, are different. The main computer stores them and can read them, except those that a module encrypts first, as the Credential Vault does. So choose a main computer that you trust as much as the one you work on.

### Choosing the main computer

The first time you run `ck setup`, it asks whether this is your first CortexKit computer:

- On your **first computer**, setup makes it the main computer and turns on syncing, which your computers need before they can share rooms, Fonso locations and memory. You can give the answer in advance with `ck setup --first-computer`.
- On an **additional computer**, choose **Add this computer to my other computers**, or give the answer in advance with `ck setup --add-computer`. In a terminal, setup then takes you through the next steps: you sign in, pair with your other computers and choose the same main computer. To do this later, or to finish it, run `ck setup join`.

You can also take each step yourself:

1. Run `ck callosum enroll` on the new computer and approve the enrollment on a computer you already have.
2. Run `ck callosum pair --computer <name of the other computer>` on both computers.
3. Run `ck hub join <name of your main computer>` on the new computer.

[Add a second computer](../getting-started/second-computer.md) explains them.

### Checking and changing the main computer

```sh
ck hub status
```

`ck hub status` shows which computer is the main computer and the state of each computer. It changes nothing.

To make a different computer the main computer:

```sh
ck hub move <computer>
```

Use the computer's name or fingerprint. Connected Devices asks you to approve the change. Each computer then connects to the new main computer and sends its own data there. The command waits up to 15 minutes for progress; the change carries on after it exits, and offline computers finish when they come back.

If two of your computers are each their own main computer, run `ck hub join <computer>` on the one that should use the other's main computer, and name a paired computer of that group. Approve the change, then review the report of shared records and confirm.

For more about pairing and managing computers, see [Connect computers](../using-ck/connect-computers.md).

## Phones and apps

Desktop apps and the phone don't run a CortexKit service of their own. A desktop app talks to the service on the same computer. The phone reaches your computers through [Connected Devices](https://docs.cortexkit.io/modules/callosum); see [Add a phone](../getting-started/phone.md) for how to pair it. The phone is also where you approve larger changes; see [Approvals and prompts](./approvals.md).
