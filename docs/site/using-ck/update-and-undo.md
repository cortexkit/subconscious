---
title: Update and undo
description: Updating CortexKit and reverting an update from the command line.
---

CortexKit changes only when you run `ck upgrade`. These are the steps. [Updates and undo](../how-it-works/updates.md) explains what happens during each one.

## ck upgrade

See what is newer, then the full plan. Neither command changes anything:

```sh
ck upgrade --check
ck upgrade --dry-run
```

Then update:

```sh
ck upgrade
```

`ck upgrade` updates the CortexKit service, then the modules, then `ck` itself. It checks that each running module comes back healthy before it moves on. If a module is off, it checks the new program without starting it and reports that it was left stopped.

`ck module stop` lasts until a rescan or service restart, including a service restart during upgrade or undo. Set `"enabled": false` in `subc.jsonc` to keep a module stopped through both.

## The backup before an update

`ck upgrade` first asks whether to take a backup:

```text
Back up before upgrading? It takes about <size> bytes, and `ck upgrade --undo` works only with a backup. [Y/n]
```

Press Enter to take it. Without a backup, you can't undo the update. To answer in advance, add `--backup` or `--no-backup`.

When the update is done, `ck upgrade` prints how long you can undo it:

```text
If something breaks, `ck upgrade --undo` puts the previous versions back until Tuesday 12:34.
```

## ck upgrade --undo

If something breaks after an update, run:

```sh
ck upgrade --undo
```

Undo asks you to confirm, then puts back the programs from before the update, and the module data copies taken before it. It restarts CortexKit when it's done. Anything a module wrote after its copy was taken is lost, and the confirmation names each data store and when its copy was taken.

If the last update brought only a new Alfonso that isn't installed yet, undo just deletes that download. Nothing restarts, and it doesn't ask. Run it again to undo the update before it.

To see which updates you can still undo, or to give up undo for the newest one:

```sh
ck upgrade --undo --list
ck upgrade --undo --forget
```

If an update left a module unhealthy, `ck doctor` also offers the undo. See [What ck doctor findings mean](../troubleshooting/doctor-findings.md).
