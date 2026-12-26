---
title: Updates
description: How CortexKit applies updates and takes a backup before them.
---

CortexKit updates only when you run `ck upgrade` or start the update in Alfonso. The service looks for new versions every ten minutes, but it never installs one by itself. Running `ck` with no arguments shows available updates, too. It refreshes its list at most once a day and never waits long for the network. For the steps, see [Update](../using-ck/update.md).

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

Press Enter for yes, or type `n` for no. If there isn't enough free disk space for the backup (CortexKit keeps 1 GiB free), it asks instead whether to upgrade without a backup. Type `y` to go on; any other answer stops the upgrade before anything changes. You can answer in advance with `--backup` or `--no-backup`. Without a terminal, `ck upgrade` takes a backup when it fits. Otherwise it stops and says how much space it needs, and what an update with `--no-backup` costs you. If an update damages something, support can bring the state from before it back with the backup, until the new version has run well for a day. Then CortexKit deletes the old programs and the backup by itself. While a part that worked before the update isn't well, it keeps them longer, for 30 days at most.

If a download stands still for a minute, `ck upgrade` says so and tries again, up to three times. Nothing has changed until everything is downloaded.

The installed `ck` drives the update. It updates the parts in this order: the service, then the modules, then `ck` itself. For each one, it:

1. checks the download against its published SHA-256 checksum,
2. keeps a copy of the current version,
3. puts the new version in place,
4. restarts it, and
5. checks that it came back healthy at the new version and is ready to be used.

If that last check fails, the update stops and says what is updated and what isn't. When the update starts from `ck` 0.25.48 or later, it puts the old version of that part back by itself. The new version stays only if it may have changed data that there is no copy of, for example because you updated without a backup. An update from an older `ck` can keep the new version even when copies exist, including when you are updating to 0.25.48 itself. The update says what happened. Run `ck doctor` to see what is wrong with a new version that stayed. A module that didn't run before the update doesn't stop it: if the module still doesn't run after 20 seconds, the update says so and goes on.

A module that was healthy and ready before must be so again. Healthy alone isn't enough, because a module answers while it still opens its data. The update goes on all the same when the module runs and the update isn't at fault:

- The module says what it waits for, for example that the vault is locked. After a minute the update repeats that sentence and goes on.
- The module needs another one that isn't running. After a minute the update says so and goes on. If the other module is still missing when the update ends, the last lines name it.
- The module wasn't ready before the update either, for the same reason.

For a switched-off module, the upgrade checks the program on disk instead of restarting it. A temporary stop ends if the upgrade restarts the service. A module with `"enabled": false` in `subc.jsonc` stays off.

On macOS and Linux, a new version of the service normally takes over without a restart, so your chats go on. On older Linux systems, the modules start again (see [Known limits](../troubleshooting/known-limits.md#updates)). On Windows, the service restarts, and your chats wait until it's back.

A restart lets work in progress finish first. A command or another tool call that a Fonso is running gets up to 20 seconds, and the service has 30 seconds to finish all its work. Each module then has up to 180 seconds to report healthy again and to be ready. A module that is in the middle of longer work, such as the Model Runner during a model's answer, finishes it first. That can take up to 10 minutes, and `ck upgrade` tells you when it happens.

These waits do not guarantee that all work finished. If a restart cuts off a running tool call, it may or may not have taken effect. Check what happened before you repeat the call.

If the upgrade is interrupted, for example because the computer shut down, the next `ck setup` or `ck upgrade` finishes it or puts the previous version back. `ck upgrade` then goes on with the update. On Windows, if `ck` itself is missing after an interrupted upgrade, run the install command again (see [Install on Windows](../getting-started/install-windows.md)); it restores the previous version, and you can then run `ck upgrade` again.

If recovery itself is interrupted, it can leave a module stopped; run `ck module start <id>` when you want it running again.

An update never replaces Alfonso while the app is open. The new version waits until you've closed it.

Only one of these commands can change the installation at a time. A second one waits up to 30 seconds, then stops and, when it can, names the command that is running.
