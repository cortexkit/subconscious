---
title: Updates
description: How CortexKit applies updates and takes a backup before them.
---

CortexKit updates only when you run `ck upgrade`. The service never checks for updates itself. Running `ck` with no arguments refreshes a list of available updates in the background, at most once a day, and never waits long for the network. For the steps, see [Update](../using-ck/update.md).

## How an update runs

You can look before you change anything:

```sh
ck upgrade --check     # what is newer; changes nothing
ck upgrade --dry-run   # the full plan; changes nothing
```

When you run `ck upgrade`, it first asks whether to take a backup:

```text
Back up before upgrading? It takes about <size>. [Y/n]
```

The answer is yes unless you type `n`. If there isn't enough free disk space for the backup (CortexKit keeps 1 GiB free), it asks instead whether to upgrade without a backup; the answer is no unless you type `y`. You can answer in advance with `--backup` or `--no-backup`. Without a terminal, `ck upgrade` takes a backup when it fits and otherwise stops and tells you to run `ck upgrade --no-backup`. If an update damages something, support can bring the state from before it back with the backup, until the new version has run well for a day. Then CortexKit deletes the old programs and the backup by itself.

Then it updates the parts in this order: the service, then the modules, then `ck` itself. For each one, it:

1. checks the download against its published SHA-256 checksum,
2. keeps a copy of the current version,
3. puts the new version in place,
4. restarts it, and
5. checks that it came back healthy at the new version.

If that last check fails, `ck upgrade` offers to put the old version back.

For a switched-off module, the upgrade checks the program on disk instead of restarting it. A temporary stop ends if the upgrade restarts the service. A module with `"enabled": false` in `subc.jsonc` stays off.

A restart lets work in progress finish first. The service has 30 seconds to finish its work; each module then has up to 180 seconds to report healthy again. A module that is in the middle of longer work, such as the Model Runner during a model's answer, finishes it first. That can take up to 10 minutes, and `ck upgrade` tells you when it happens.

If the upgrade is interrupted, for example because the computer shut down, the next `ck setup` or `ck upgrade` finishes it or puts the previous version back. On Windows, if `ck` itself is missing after an interrupted upgrade, run the install command again (see [Install on Windows](../getting-started/install-windows.md)); it restores the previous version, and you can then run `ck upgrade` again.

If recovery itself is interrupted, it can leave a module stopped; run `ck module start <id>` when you want it running again.

Only one of these commands can change the installation at a time. A second one waits up to 30 seconds, then stops and, when it can, names the command that is running.
