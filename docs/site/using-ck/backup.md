---
title: Back up a server
description: Turn on, check, and pause the cloud backup of a computer from the terminal.
---

On a computer with a screen, you find the cloud backup in Alfonso under **Backup & Restore**. On a server, `ck backup` does the same from the terminal. Backup and Restore encrypts everything on the server before it is uploaded, and CortexKit can't read it.

## Before you start

The server needs two things once:

1. It is signed in to your CortexKit account: `ck account login`
2. It has a recovery key: `ck auth recovery-key create`

Write the 24 words of the recovery key down, and keep them somewhere else than on the server. If you lose all your computers, nobody can open your backups without them.

If something is missing, `ck backup` says what.

## Turn it on

```sh
ck backup on
```

It says first what happens, and then asks. After your yes, the first backup starts at once. It includes your chats, memories and settings, and the projects with an `.engram` file.

The backups can take up to 50 GB. To set a lower limit, name it in GB:

```sh
ck backup on --limit 20
```

At the limit, new backups stop until you raise it, and nothing is deleted. To change the limit later, open Alfonso.

CortexKit then asks whether it's you. On a Linux server without a desktop, the question for your password comes in the same terminal.

If your account already has backups from another computer, the server joins them. Somebody then has to say yes in Alfonso on the other computer or on your phone. `ck` says where, and waits for the answer. You can press Ctrl-C meanwhile: the question stays open, and `ck backup` shows how it went. Every computer in your backup can read everything in it.

In a script, where nobody can answer, add `--yes`. It answers the question of `ck`, not the one whether it's you.

## See how it is

```sh
ck backup
```

It shows whether backup is on, when the last backup was made, and how much of the limit is used. If you have to do something, it ends with the command for it. For a script, `ck backup --json` prints the same as JSON.

## Make a backup now

CortexKit makes backups by itself. To make one at once, for example before you change something on the server, run:

```sh
ck backup now
```

It shows how far the backup is, and ends when the backup is uploaded. If you press Ctrl-C, the backup goes on.

## Pause it

```sh
ck backup off
```

This pauses backup. The backups made so far stay, and nothing is deleted. To go on, run `ck backup on`.

## If ck says that Backup and Restore needs its newest version

Run `ck upgrade`. Older versions let only Alfonso turn on backup.
