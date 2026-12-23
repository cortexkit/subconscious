---
title: Updates and undo
description: How CortexKit applies updates and what undo restores.
---

CortexKit updates only when you run `ck upgrade`. The service never checks for updates itself. Running `ck` with no arguments refreshes a list of available updates in the background, at most once a day, and never waits long for the network. For the steps, see [Update and undo](../using-ck/update-and-undo.md).

## How an update runs

You can look before you change anything:

```sh
ck upgrade --check     # what is newer; changes nothing
ck upgrade --dry-run   # the full plan; changes nothing
```

When you run `ck upgrade`, it first asks whether to take a backup:

```text
Back up before upgrading? It takes about <size> bytes, and `ck upgrade --undo` works only with a backup. [Y/n]
```

The answer is yes unless you type `n`. If there isn't enough free disk space for the backup (CortexKit keeps 1 GiB free), it asks instead whether to upgrade without a backup; the answer is no unless you type `y`. You can answer in advance with `--backup` or `--no-backup`. Without a terminal, `ck upgrade` takes a backup when it fits and otherwise stops and tells you to run `ck upgrade --no-backup`.

Then it updates the parts in this order: the service, then the modules, then `ck` itself. For each one, it:

1. checks the download against its published SHA-256 checksum,
2. keeps a copy of the current version,
3. puts the new version in place,
4. restarts it, and
5. checks that it came back healthy at the new version.

If that last check fails, `ck upgrade` offers to put the old version back.

For a switched-off module, the upgrade checks the program on disk instead of restarting it. A temporary stop ends if the upgrade or undo restarts the service. A module with `"enabled": false` in `subc.jsonc` stays off.

A restart lets work in progress finish first. The service has 30 seconds to finish its work; each module then has up to 180 seconds to report healthy again. A module that is in the middle of longer work, such as the Model Runner during a model's answer, finishes it first. That can take up to 10 minutes, and `ck upgrade` tells you when it happens.

If the upgrade is interrupted, for example because the computer shut down, the next `ck setup` or `ck upgrade` finishes it or puts the previous version back. On Windows, if `ck` itself is missing after an interrupted upgrade, run the install command again (see [Install on Windows](../getting-started/install-windows.md)); it restores the previous version, and you can then run `ck upgrade` again.

If recovery itself is interrupted, it can leave a module stopped; run `ck module start <id>` when you want it running again.

Only one of these commands can change the installation at a time. A second one waits up to 30 seconds, then stops and, when it can, names the command that is running.

At the end, `ck upgrade` tells you how long you can undo:

```text
If something breaks, `ck upgrade --undo` puts the previous versions back until Tuesday 12:34.
```

If you skipped the backup, it says `No backup was taken, so this upgrade can't be undone.` instead.

## What undo restores

```sh
ck upgrade --undo
```

Undo works on the newest update you can still undo. It asks you to confirm, stops the stack, puts back the programs and installation records from before the update, and starts the stack again.

If the update changed module data, undo also puts back the copies of that data taken before the update. The confirmation lists each data store and when its copy was taken. Anything written to those stores after that time is lost.

Other undo commands:

```sh
ck upgrade --undo --list     # show the updates you can still undo
ck upgrade --undo --forget   # give up undo for the newest update, without restoring it
```

`ck doctor` also offers undo when an update left something unhealthy. See [What ck doctor findings mean](../troubleshooting/doctor-findings.md).

## How long undo lasts

You can undo an update at least until the time `ck upgrade` printed: 24 hours after the update finished. After that, CortexKit deletes the backup once every module the update touched has stayed healthy for a full day. If a module was unhealthy after the update, the backup is kept longer, but never more than seven days.

Taking a new upgrade without a backup also ends undo for all earlier updates. `ck upgrade` warns you about this when it asks about the backup.
