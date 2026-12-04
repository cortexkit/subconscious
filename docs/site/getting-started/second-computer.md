---
title: Add a second computer
description: Joining a hub and using CortexKit across computers.
---

Your computers share one hub: the computer that holds the shared records for all of them. Usually that's the first computer you set up. A new computer joins in three steps: enroll it, pair it with the hub computer, and join the hub.

## Join a hub

1. **Install.** On the new computer, install CortexKit for [macOS](./install-macos.md), [Linux](./install-linux.md), or [Windows](./install-windows.md). When the installer asks `Is this your first CortexKit computer, or are you adding one to computers you already have? [first/add]`, answer `add`. When setup finishes, it prints:

   ```text
   Message-bus hub: join your existing computers:
     1. Run `ck callosum enroll` and approve enrollment on an existing device.
     2. Run `ck callosum pair --computer <name of your hub computer>` on both computers.
   ```

2. **Enroll.** On the new computer, run:

   ```sh
   ck callosum enroll
   ```

   Then approve the enrollment on a computer or device you already use.

3. **Pair.** Pair the new computer with the hub computer. Run `ck callosum pair --computer <name>` on both computers, each naming the other. You can also pair from the terminal view: type `ck`, press `6` for **Devices**, and press `c` (**Add a computer**). Choose the computer, start pairing on it too, and check that both computers show the same code.

4. **Join.** On the new computer, run:

   ```sh
   ck hub join <name of the hub computer>
   ```

   Approve the hub change when your computer asks. `ck` then prints a report that starts with `Joining the hub on <name>:`. The report lists the agents that come along and any that stay behind. Read it, then confirm the join when asked.

When the join is done, `ck` prints `done`, with the number of project and agent IDs that changed. If an agent is renamed, a line says `agent <old> is renamed <new>`.

If you see `Pair with <name> first.`, finish step 3 first. If you see `A computer that's already in the fleet must be awake and connected.`, wake the hub computer, check it's online, and run `ck hub join` again.

If `ck` stops waiting, the join goes on by itself. Run `ck hub status` to follow it. [Connect computers](../using-ck/connect-computers.md) describes each `ck hub` command.

## What is shared

After the join, the new computer uses the hub's shared records. Its projects and agents become part of the shared registry, which is why some IDs can change during the join. Shared rooms, agent locations, and memory sharing work across all the joined computers.

Each computer still runs its own daemon and its own modules. [The message bus and connected computers](../how-it-works/message-bus.md) explains how computers connect, and [The vault](../how-it-works/vault.md#sharing-between-computers) explains how secrets are shared.

To make another computer the hub later, use `ck hub move`. See [Connect computers](../using-ck/connect-computers.md#ck-hub-move).

## Cancel or leave

To cancel a join you confirmed, run this on the joining computer:

```sh
ck hub join --cancel
```

Confirm when your computer asks. When it works, `ck` prints:

```text
Hub join cancelled. This computer keeps using its current hub records; run `ck hub status` to check.
```

You can cancel only before the join starts changing keys or records. After that, `ck` says the join can only finish now, and you can follow it with `ck hub status`.

To stop pairing with a computer, open the terminal view with `ck`, press `6` for **Devices**, select the computer, press `x` (forget), and press `x` again to confirm.
