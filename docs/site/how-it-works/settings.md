---
title: Settings and how they are approved
description: Where CortexKit settings live and how changes take effect.
---

CortexKit keeps its settings in JSONC files: JSON that may contain comments. The daemon has one file for itself and the modules it runs. Each module that has settings has its own file, and a workspace or project folder can add its own files on top.

## Where settings live

The settings folder is `~/.config/cortexkit` on macOS and Linux (or `$XDG_CONFIG_HOME/cortexkit` when `XDG_CONFIG_HOME` is set) and `%APPDATA%\cortexkit` on Windows.

| File | What it holds |
| --- | --- |
| `subc.jsonc` in the settings folder | The daemon's own settings and the list of modules it runs. `ck setup` writes it. |
| `<module id>.jsonc` in the settings folder | Your settings for one module, for example `broca.jsonc`. |
| `.cortexkit/<module id>.jsonc` in a workspace folder | Settings for every project in that workspace. |
| `.cortexkit/<module id>.jsonc` in a project folder | Settings for that one project. |

When the same setting appears in more than one place, the most specific one wins:

1. the module's built-in default,
2. your user file,
3. the workspace file,
4. the project file.

A workspace file counts only in a workspace you have approved, and a project file only in a project CortexKit accepts. See [Approve a project folder](../using-ck/approve-a-project.md). A module decides which of its settings a workspace or project file may change; some settings can be set only in your user file.

Settings never hold secrets such as API keys or passwords. A setting that needs one names a credential, and the secret itself stays in the [Credential Vault](./vault.md).

## How settings are checked

Each module tells the daemon which settings it has and what values they accept. The daemon checks your files against that description. If a file can't be read or a value isn't allowed, the daemon reports it with the file's full path and, when it can, the setting at fault. To see the current state, including any file problems:

```sh
ck config status
```

To check `subc.jsonc` and the installed modules without contacting the daemon:

```sh
ck daemon lint
```

## Changes that need approval

A new installation reads settings straight from the files. When you save a file, the change takes effect as described under [When a change applies](#when-a-change-applies). Changes to `subc.jsonc` take effect when you apply them:

```sh
ck module rescan --dry-run   # show what would change
ck module rescan             # apply it
```

You can switch on settings approval, so that no change takes effect until a person approves it. This is called stamping:

```sh
ck config stamp
ck config apply <digest>
```

`ck config stamp` prepares a snapshot of the current settings and prints its digest. `ck config apply <digest>` asks for approval of exactly that snapshot. The first stamp can be approved only in the desktop app. If no app that can approve it is available, `ck config apply` reports `approval_surface_unavailable` and nothing changes.

After a stamp is approved, CortexKit uses the approved settings, not the files. Editing a file then only proposes a change. To make it take effect:

```sh
ck config plan               # prepare a plan of the changes and print its digest
ck config apply <digest>     # request approval for that plan
```

A small change can be approved with your system prompt. Larger ones need the desktop app or your phone. See [Approvals and prompts](./approvals.md). If a file changes after you made a plan, the approval fails with `plan_stale`; make a new plan.

Other commands:

- `ck config history` lists earlier approved versions.
- `ck config rollback <generation>` prepares a plan to go back to one of them.
- `ck config unstamp` prepares a plan to switch approval off, so the files are used again.

Each of these needs `ck config apply <digest>` and an approval too.

## When a change applies

Each module setting declares when a change takes effect. A setting may apply:

- at once;
- to new sessions only: sessions that are already running keep the old value. Apps show this as "Applies to new sessions";
- when connections to the module are next reopened, or the next time the daemon starts the module;
- after the module restarts. While settings are read straight from the files, the daemon then lets the module finish its work in progress and restarts it for you;
- after the daemon restarts.

The daemon never restarts itself because a settings file changed. For settings in `subc.jsonc`, `ck module rescan` adds new modules, stops modules you removed, and applies health settings at once. A changed launch setting, such as a module's arguments, applies the next time the module starts. A few daemon settings, such as `port` and `privileged_operator_prompt`, wait for the next daemon start; rescan lists them as `restart_required`.

To restart the whole stack, including the daemon:

```sh
ck stack stop
ck stack start
```

Both commands ask before they act. `ck stack start` waits until the daemon and its modules are healthy.
