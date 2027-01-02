---
title: Connect computers
description: Checking hub status, joining a hub, and moving the hub with ck.
---

The `ck hub` commands show and change which computer is your [hub](../how-it-works/message-bus.md#the-hub), the computer that holds the shared records for all your computers. To add a new computer from the start, follow [Add a second computer](../getting-started/second-computer.md) first: a computer must be paired before it can join.

When a `ck hub` command asks for a computer, use its name or its fingerprint. `status`, `join`, and `move` accept `--json`.

## ck hub status

```sh
ck hub status
```

This prints one line per computer, with its name and its state, under the heading `Computer | State`. The states you can see include:

| State | Meaning |
| --- | --- |
| `is the hub` | The computer is the hub. |
| `on the hub` | The computer uses the current hub. |
| `connecting` | The computer is connecting to the hub. |
| `waiting for the new hub` | A hub move is under way. |
| `has no message hub yet` | The computer doesn't have a hub. For this computer, run `ck setup join` to finish. |
| `linked, sending its data` | The computer is linked and sending its records. |
| `waiting for join confirmation` | A join is waiting for you to confirm it. |
| `done` | The join or move finished. |
| `offline` | The computer is offline. During a move, the line says `offline: finishes when it reconnects`. |
| `can't tell which hub it uses` (before 0.25.79: `hub link unknown`) | That computer hasn't answered, or it has a message hub of its own. Run `ck hub status` there. |
| `needs to be paired again` | The computer left your account and came back. The line names the command that pairs it again. |
| `removed from your account, no access here` | The computer was removed from your account. |
| `needs attention: fenced` | The computer is held back and needs attention before it can continue. |
| `Its shared list split from the main computer's` | Review the differences on the affected computer. See [below](#computers-that-changed-their-shared-lists-separately). |

If this computer isn't connected to the hub, its line can say the reason instead, and what to do.

## ck hub join

Run this on the computer that is joining, naming the hub computer:

```sh
ck hub join <computer>
```

To sign in, pair and join in one go, use [`ck setup join`](../getting-started/second-computer.md) instead. For `ck hub join`, the computer must already be paired with the hub computer. If it isn't, `ck` prints `Pair with <computer> first.`

What happens:

1. Your computer asks you to approve the hub change.
2. `ck` prints a report that starts with `Joining the hub on <computer>:`. It lists the Fonsos (your long-lived AI partners) that come along and any that stay in the old fleet.

   If this computer has no projects or Fonsos of its own, there is no report and nothing more to confirm. `ck` prints `Joined the hub on <computer>.` and the join is done.

3. Your computer asks you to confirm the join.
4. `ck` follows the join until it prints `done`, with the number of project and Fonso IDs that changed.

A computer that's already in the fleet must be awake and connected for the join to start. If it isn't, `ck` stops waiting after a few minutes and says so. This computer then uses the new hub already, but the join isn't finished. Run `ck hub join` again when the other computer is connected.

If `ck` says that this computer and your other computers changed their shared lists separately, see [below](#computers-that-changed-their-shared-lists-separately).

If `ck` stops waiting, it says the join carries on by itself. Run `ck hub status` to see its progress.

Programs can run the join with `--stream`: `ck` then prints one JSON object a line and reads the answers from its input. The [output reference](https://github.com/cortexkit/subconscious/blob/HEAD/docs/ck-json.md#ckhubjoineventv1) describes it.

If the join is still waiting or was refused, run this on the joining computer and confirm when asked:

```sh
ck hub join --cancel
```

On success, the computer goes back to its own message hub. If `ck` says it's still going back, the work continues on its own. Run the same command again to check the result.

Older versions can forget the pending join without bringing back the message hub. If `ck hub status` still shows no message hub connected, update CortexKit. You can't cancel a join that has already started changing keys or records; follow it with `ck hub status` instead.

## Computers that changed their shared lists separately

Your computers keep a shared list of Fonsos and projects, and its latest state is on the hub. If one computer goes on as its own hub for a while, for example because the hub can't be reached, both sides can change that list. Then the two lists have the same beginning and no longer fit together.

On the affected computer, run `ck hub join <main computer>` in a terminal. Look at what comes from each list and decide what to keep. `ck` asks about every removal separately before asking you to verify it's you. Your local files and folders stay untouched, and a copy of the list from before the join is kept. If `ck` says that it needs a newer version and `ck upgrade` offers none yet, wait for that version. If it names other computers that are too old, or parts on this computer that haven't paused their shared permissions, run `ck upgrade` there first and then join again. Nothing is lost.

If you stop watching after confirming, the join goes on. Run the same command again to see where it stands. Shared permissions are paused until each of your computers has reported. `ck` waits about 20 seconds for that, then names the computers that are missing. Let them reconnect. If you need to resume sooner on this computer, run `ck hub join --resume-permissions`. Review which computers are missing and the risk in the verification question: permission changes they hold may not have been checked yet.

## ck hub move

To make another computer the hub, run:

```sh
ck hub move <computer>
```

You can name this computer or a paired computer. Your computer asks you to approve the hub change. `ck` then prints each computer's progress as `<computer>: <state>`, using the states from `ck hub status`. If the computer is already the hub, `ck` prints `<computer> is already the hub.`

`ck` waits up to 15 minutes for the move. To change that, add `--wait <minutes>`. If `ck` stops waiting, the move carries on by itself; run `ck hub status` to follow it. If the move can't finish because the new hub waits for a join that nobody can confirm, `ck` says so and names the command that goes back to the old hub.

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

## Windows: message hub still in the Roaming folder

Older Windows releases kept the message bus store in Roaming. If it is still
there and you don't already have a store in Local, the message bus stops short
of opening a new store. Run `ck hub help windows-roaming` to see these steps
with this computer's folder paths, even if the service isn't running.

1. If your Credential Vault also needs to move, move it first. The vault holds
   the hub's signing keys. See [Windows: vault still in the Roaming folder](https://github.com/cortexkit/claustrum/blob/HEAD/docs/operator-runbook.md#windows-vault-still-in-the-roaming-folder)
   in the vault runbook.
2. With the service running, stop the hub server and the message bus. Run
   `ck module stop nats-hub --wait`, then `ck module stop ckbus --wait`.
3. Move the entire `%APPDATA%\cortexkit\ckbus` folder to
   `%LOCALAPPDATA%\cortexkit\ckbus`. If `%APPDATA%\cortexkit\nats-hub` exists,
   move it to `%LOCALAPPDATA%\cortexkit\nats-hub` too. If the hub server folder
   is already in Local, leave it there. Leave `nats` (the local broker) alone.
   Replace only empty folders in Local; don't merge or overwrite two copies
   that contain files.
4. Run `ck setup` to repair the hub configuration and start both modules.
5. Run `ck hub status` and check that this computer is linked to the same hub.

The full usage is in the [`ck hub` reference](https://docs.cortexkit.io/using-ck/reference/hub).
