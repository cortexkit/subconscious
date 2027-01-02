---
title: Connect computers
description: Seeing and changing your main computer, and keeping your computers in sync, with ck.
---

Your computers stay in sync through your [main computer](../how-it-works/message-bus.md#your-main-computer), which holds the shared records for all of them. The commands that show and change it are called `ck hub …`. To add a new computer from the start, follow [Add a second computer](../getting-started/second-computer.md) first: a computer must be paired before it can join.

When a `ck hub` command asks for a computer, use its name or its fingerprint. `status`, `join`, and `move` accept `--json`.

## ck hub status

```sh
ck hub status
```

This prints one line per computer, with its name and its state, under the heading `Computer | State`. The states you can see include:

| State | Meaning |
| --- | --- |
| `is the main computer` | Your computers stay in sync through this one. |
| `connected to the main computer` | The computer uses the current main computer. |
| `connecting` | The computer is connecting to the main computer. |
| `waiting for the new main computer` | The main computer is being changed. |
| `has no main computer yet` | No main computer is chosen. For this computer, run `ck setup join` to finish. |
| `linked, sending its data` | The computer is linked and sending its records. |
| `waiting for join confirmation` | A join is waiting for you to confirm it. |
| `done` | The join or move finished. |
| `offline` | The computer is offline. During a move, the line says `offline: finishes when it reconnects`. |
| `can't tell which main computer it uses` | That computer hasn't answered, or it is its own main computer. Run `ck hub status` there. |
| `needs to be paired again` | The computer left your account and came back. The line names the command that pairs it again. |
| `removed from your account, no access here` | The computer was removed from your account. |
| `needs attention: fenced` | The computer is held back and needs attention before it can continue. |
| `This computer is out of sync with …` | Look at the differences on that computer. See [below](#computers-that-are-out-of-sync). |

If this computer isn't connected to the main computer, its line can say the reason instead, and what to do.

## ck hub join

Run this on the computer that is joining, naming the main computer:

```sh
ck hub join <computer>
```

To sign in, pair and join in one go, use [`ck setup join`](../getting-started/second-computer.md) instead. For `ck hub join`, the computer must already be paired with the main computer. If it isn't, `ck` prints `Pair with <computer> first.`

What happens:

1. Your computer asks you to approve the change.
2. `ck` prints a report that starts with `Syncing this computer with <computer>:`. It lists the Fonsos (your long-lived AI partners) that come along and any that stay behind.

   If this computer has no projects or Fonsos of its own, there is no report and nothing more to confirm. `ck` prints `This computer is in sync with <computer>.` and the join is done.

3. Your computer asks you to confirm the join.
4. `ck` follows the join until it prints `done`, with the number of project and Fonso IDs that changed.

One of your other computers must be awake and connected for the join to start. If none is, `ck` stops waiting after a few minutes and says so. This computer then uses the new main computer already, but the join isn't finished. Run `ck hub join` again when the other computer is connected.

If `ck` says that this computer is out of sync, see [below](#computers-that-are-out-of-sync).

If `ck` stops waiting, it says the join carries on by itself. Run `ck hub status` to see its progress.

Programs can run the join with `--stream`: `ck` then prints one JSON object a line and reads the answers from its input. The [output reference](https://github.com/cortexkit/subconscious/blob/HEAD/docs/ck-json.md#ckhubjoineventv1) describes it.

If the join is still waiting or was refused, run this on the joining computer and confirm when asked:

```sh
ck hub join --cancel
```

On success, the computer is its own main computer again. If `ck` says that this is still going on, it continues on its own. Run the same command again to check the result.

Older versions can forget the pending join without that. If `ck hub status` still shows no main computer, update CortexKit. You can't cancel a join that has already started changing keys or records; follow it with `ck hub status` instead.

## Computers that are out of sync

Your computers have the same Fonsos and projects, and your main computer holds their latest state. If one computer goes on as its own main computer for a while, for example because yours can't be reached, both sides can change Fonsos and projects. Then the two are out of sync: what was changed on one side is missing on the other. That can also happen when the main computer loses its last changes in a power cut.

On the affected computer, run `ck hub join <main computer>` in a terminal. Look at the differences and decide what to keep. `ck` asks about every removal separately before asking you to verify it's you. Your local files and folders stay untouched, and a copy of what this computer had before is kept. If `ck` says that it needs a newer version and `ck upgrade` offers none yet, wait for that version. If it names other computers that are too old, or parts on this computer that haven't paused their shared permissions, run `ck upgrade` there first and then sync again. Nothing is lost.

If you stop watching after confirming, syncing goes on. Run the same command again to see where it stands. Shared permissions are paused until each of your computers has reported. `ck` waits about 20 seconds for that, then names the computers that are missing. Let them reconnect. If you need to resume sooner on this computer, run `ck hub join --resume-permissions`. Review which computers are missing and the risk in the verification question: permission changes they hold may not have been checked yet.

## ck hub move

To make another computer the main computer, run:

```sh
ck hub move <computer>
```

You can name this computer or a paired computer. Your computer asks you to approve the change. `ck` then prints each computer's progress as `<computer>: <state>`, using the states from `ck hub status`. If the computer is already the main computer, `ck` prints `<computer> is already the main computer.`

`ck` waits up to 15 minutes for the move. To change that, add `--wait <minutes>`. If `ck` stops waiting, the move carries on by itself; run `ck hub status` to follow it. If the move can't finish because the new main computer waits for a join that nobody can confirm, `ck` says so and names the command that goes back to the old one.

When the move is done, `ck` lists any computers that were offline. Those finish when they reconnect.

## Which devices may approve here

A paired phone or computer can answer CortexKit's questions for this computer once you allow it. To see the list, run:

```sh
ck config approvers
```

| The list says | What it means |
| --- | --- |
| may approve | Its answers count on this computer. |
| waits for your permission | It asked, and its answers don't count yet. |
| may not approve | You removed it. Its answers don't count. |

To allow a device, run `ck config approvers allow <name>`. On a Linux server without a screen, run it in a terminal so CortexKit can ask you there. If you say no or don't get to answer, the command reports an error and the device can't approve here.

To take a device off, run `ck config approvers remove <name>`; that asks nothing. You can allow a removed device again later. If two devices have the same name, use the ID from the list.

If you gave this computer a new identity in Connected Devices, the old list no longer fits, and no device can approve here. CortexKit then asks whether to start the list anew. On a computer without a screen, or if you missed the question, run:

```sh
ck config approvers start-anew
```

You verify that it's you, and the list is empty. When a device connects again, it waits for your permission. If there's no new identity, the command says so and changes nothing.

If you lose a device, remove it here first. Then remove it from your account.

## Windows: message bus data still in the Roaming folder

Older Windows releases kept the message bus store in Roaming. If it is still
there and you don't already have a store in Local, the message bus stops short
of opening a new store. Run `ck hub help windows-roaming` to see these steps
with this computer's folder paths, even if the service isn't running.

1. If your Credential Vault also needs to move, move it first. The vault holds
   the signing keys. See [Windows: vault still in the Roaming folder](https://github.com/cortexkit/claustrum/blob/HEAD/docs/operator-runbook.md#windows-vault-still-in-the-roaming-folder)
   in the vault runbook.
2. With the service running, stop both parts of the message bus. Run
   `ck module stop nats-hub --wait`, then `ck module stop ckbus --wait`.
3. Move the entire `%APPDATA%\cortexkit\ckbus` folder to
   `%LOCALAPPDATA%\cortexkit\ckbus`. If `%APPDATA%\cortexkit\nats-hub` exists,
   move it to `%LOCALAPPDATA%\cortexkit\nats-hub` too. If the `nats-hub` folder
   is already in Local, leave it there. Leave `nats` (the local broker) alone.
   Replace only empty folders in Local; don't merge or overwrite two copies
   that contain files.
4. Run `ck setup` to repair the settings and start both modules.
5. Run `ck hub status` and check that this computer uses the same main computer as before.

The full usage is in the [`ck hub` reference](https://docs.cortexkit.io/using-ck/reference/hub).
