---
title: Add a second computer
description: Joining a hub and using CortexKit across computers.
---

Your computers share one hub: the computer that holds the shared records for all of them. Usually that's the first computer you set up. A new computer joins in three steps: sign in to your CortexKit account, pair with the hub computer, and join the hub. Setup leads you through all three.

## Add it with a code

When `ck setup` asks about your computers, choose **Add this computer to my other computers**. If your CortexKit account program can do it, Setup then shows a code:

1. Point your phone's camera at the picture. Without a phone, open **Computers** in Alfonso on another computer, choose **Add a computer…**, and type the 12 digits.
2. Say yes there.
3. Read on the new computer whose account it is in, and choose **Go on**. Until then it works with none of your other computers.

If the account isn't yours, choose **That's wrong: undo it**. If you have no such device at hand, choose **Sign in instead**. To do it later, run `ck setup join` in a terminal.

If Setup asks you to sign in instead of showing a code, follow the steps below.

## Join a hub

1. **Install.** On the new computer, install CortexKit for [macOS](./install-macos.md), [Linux](./install-linux.md), or [Windows](./install-windows.md). When `ck setup` asks about your computers, choose **Add this computer to my other computers**.

   If CortexKit is installed on it already, or if you skipped a step, run this in a terminal. It skips what is done:

   ```sh
   ck setup join
   ```

2. **Sign in.** Setup asks **Sign in to your CortexKit account now to join your other computers?** Choose **Sign in now**. Use the same account as on your other computers.

   **Approve it on a computer or phone that is in your account already.** The new computer shows a 12-digit code and waits. On the other one, open **Computers** in Alfonso, look for the request under **Device approvals**, and type the code. In a terminal, `ck account devices list` shows the request with its id, and `ck account devices approve` takes the id and the code. After your approval the new computer goes on by itself.

   If nobody answers, the computer joins after 48 hours. That way you get in again if you've lost your other devices. If a request isn't yours, cancel it on the same page or with `ck account devices cancel`. Accounts created before 30 December 2026 can let a new computer in without this step.

3. **Pair.** Setup lists the computers of your account that you can pair with. Choose the hub computer, then **Pair now**. On that computer, open **Computers** in Alfonso, or run the `ck callosum pair --computer` command that the question shows. Confirm on both computers that they show the same 6-digit code.

   On Linux, a person has to confirm the pairing with a password. If that isn't set up yet, setup offers it first. See [Approval prompts on Linux](./install-linux.md#approval-prompts-on-linux).

4. **Join.** A computer that has nothing of its own yet joins the other computer's message hub by itself right after the pairing.

   If the new computer already has projects or Fonsos (your long-lived AI partners), or if you paired it earlier, setup asks whether to use the other computer's message hub. Choose **Join the hub**, and approve the change when your computer asks. With projects or Fonsos of its own, `ck` prints a report that starts with `Joining the hub on <name>:`. The report lists the Fonsos that come along and any that stay behind. Read it, then confirm the join when asked.

At its end, setup says `Joined your other computers.` If a step is still open, it names the step. Run `ck setup join` to finish it.

You can also do the steps one by one: `ck account login --pair` on the new computer, `ck callosum pair --computer <name>` on both computers, each naming the other, then `ck hub join <name of the hub computer>` on the new computer. To pair in the terminal view, type `ck`, press `6` for **Devices**, and press `c` (**Add a computer**).

When a join with a report is done, `ck hub join` prints `done`, with the number of project and Fonso IDs that changed. If a Fonso is renamed, a line says `Fonso <old> is renamed <new>`. After it, look at your Fonsos' roles: see [Known limits](../troubleshooting/known-limits.md).

If you see `Pair with <name> first.`, pair with that computer first. If you see `A computer that's already in the fleet must be awake and connected.`, wake the hub computer, check it's online, and run `ck setup join` again.

If `ck` stops waiting, the join goes on by itself. Run `ck hub status` to follow it. [Connect computers](../using-ck/connect-computers.md) describes each `ck hub` command.

## What is shared

After the join, the new computer uses the hub's shared records. Its projects and Fonsos become part of the shared registry, which is why some IDs can change during the join. Shared rooms, Fonso locations, and memory sharing work across all the joined computers.

Each computer still runs its own service and its own modules. [The message bus and connected computers](../how-it-works/message-bus.md) explains how computers connect, and [The vault](../how-it-works/vault.md#sharing-between-computers) explains how secrets are shared.

To make another computer the hub later, use `ck hub move`. See [Connect computers](../using-ck/connect-computers.md#ck-hub-move).

## Cancel or leave

If the join is still waiting or was refused, run this on the joining computer:

```sh
ck hub join --cancel
```

Confirm when your computer asks. The computer goes back to its own message hub. If `ck` says it's still going back, run the same command again to check the result. If your version only forgets the pending join and `ck hub status` still shows no message hub connected, update CortexKit.

You can cancel only before the join starts changing keys or records. After that, `ck` says the join can only finish now, and you can follow it with `ck hub status`.

To stop pairing with a computer, open the terminal view with `ck`, press `6` for **Devices**, select the computer, press `x` (forget), and press `x` again to confirm. The other computer keeps listing this one until you do the same there.
