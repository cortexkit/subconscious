---
title: Update
description: Updating CortexKit from the command line.
---

CortexKit looks for new versions by itself, but it installs none without you. You update it in Alfonso, under **Settings**, **Updates**, with **Update this computer…**, or with `ck upgrade`. Both do the same. If `ck setup` finds that CortexKit is too old for what you add, it asks and then runs the same update first.

These are the steps. [Updates](../how-it-works/updates.md) explains what happens during each one.

## ck upgrade

See what is newer, then the full plan. Neither command changes anything:

```sh
ck upgrade --check
ck upgrade --dry-run
```

When release notes are available, the check shows a hint. Run `ck upgrade --check --changes` to read them in the terminal, grouped by part and version, including versions you skipped.

Then update:

```sh
ck upgrade
```

`ck upgrade` updates the CortexKit service, then the modules, then `ck` itself. It checks that each running module comes back healthy and ready before it moves on. If a module waits for something that the update didn't cause, such as a locked vault, the update says so and goes on. A module that wasn't running before the update gets its new version and a start; if it still doesn't run, the update says so and goes on. If a module is off, it checks the new program without starting it and reports that it was left stopped.

Model Runner may finish an answer before it restarts. `ck` shows what it is waiting for and how much time is left. If the terminal says **Press R to restart it now**, press **R** to stop waiting. An unfinished answer starts again from the beginning.

On macOS and Linux, `ck upgrade` can exchange the service without stopping it, and your chats go on. `ck upgrade --dry-run` says so if it's possible this time. On Windows, CortexKit restarts, and your chats wait until it's back.

`ck upgrade` never changes Alfonso while it may be open. It downloads the new version, and Alfonso gets it as soon as you close it.

If your vault has a password and is locked since the computer started, `ck upgrade` asks for the password first.

To see how the last update went, run `ck upgrade --last`.

Before an update changes anything, you can stop it with `ck upgrade --stop <run id>`; `ck upgrade --last` shows the id. If it's too late to stop, the update carries on.

An update brings new versions of what you have. It doesn't add new parts. If your CortexKit is older than 26 December 2026, run `ck setup` after the update: it adds the parts that are new since then, and offers the Alfonso app.

`ck module stop` lasts until a rescan or service restart, including a service restart during an upgrade. Set `"enabled": false` in `subc.jsonc` to keep a module stopped through both.

## The backup before an update

`ck upgrade` first asks whether to take a backup:

```text
Back up before upgrading? It takes about <size>. [Y/n]
```

Press Enter to take it. If there isn't enough free space, `ck` says so and asks whether to update without a backup or stop. If an update damages something, support can bring the state from before it back with this backup, until the new version has run well for a day. Then CortexKit deletes the old programs and the backup by itself. While a part that worked before the update isn't well, it keeps them longer, for 30 days at most. To answer in advance, add `--backup` or `--no-backup`.
