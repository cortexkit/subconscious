---
title: Update
description: Updating CortexKit from the command line.
---

CortexKit changes only when you run `ck upgrade`. These are the steps. [Updates](../how-it-works/updates.md) explains what happens during each one.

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

`ck upgrade` updates the CortexKit service, then the modules, then `ck` itself. It checks that each running module comes back healthy before it moves on. A module that wasn't running before the update gets its new version and a start; if it still doesn't run, the update says so and goes on. If a module is off, it checks the new program without starting it and reports that it was left stopped.

`ck module stop` lasts until a rescan or service restart, including a service restart during an upgrade. Set `"enabled": false` in `subc.jsonc` to keep a module stopped through both.

## The backup before an update

`ck upgrade` first asks whether to take a backup:

```text
Back up before upgrading? It takes about <size>. [Y/n]
```

Press Enter to take it. If an update damages something, support can bring the state from before it back with this backup, until the new version has run well for a day. Then CortexKit deletes the old programs and the backup by itself. To answer in advance, add `--backup` or `--no-backup`.
