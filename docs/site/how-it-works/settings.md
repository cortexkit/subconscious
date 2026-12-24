---
title: Settings and how they are approved
description: Where CortexKit settings live and how changes take effect.
---

CortexKit keeps its settings in JSONC files: JSON that may contain comments. The service's startup configuration and its live approval settings use separate files. Each module that has settings has its own file, and a workspace or project folder can add its own files on top.

## Where settings live

The settings folder is `~/.config/cortexkit` on macOS and Linux (or `$XDG_CONFIG_HOME/cortexkit` when `XDG_CONFIG_HOME` is set) and `%APPDATA%\cortexkit` on Windows.

| File | What it holds |
| --- | --- |
| `subc.jsonc` in the settings folder | The service's startup configuration and the list of modules it runs. `ck setup` writes it. |
| `daemon.jsonc` in the settings folder | The service's live settings: when it asks you, and whether its questions show technical details. You can set them only in this user file, not in a workspace or project. |
| `<module id>.jsonc` in the settings folder | Your settings for one module. |
| `.cortexkit/<module id>.jsonc` in a workspace folder | Settings for every project in that workspace. |
| `.cortexkit/<module id>.jsonc` in a project folder | Settings for that one project. |

When the same setting appears in more than one place, the most specific one wins:

1. the module's built-in default,
2. your user file,
3. the workspace file,
4. the project file.

A workspace file counts only in a workspace you have approved, and a project file only in a project CortexKit accepts. See [Approve a project folder](../using-ck/approve-a-project.md). A module decides which of its settings a workspace or project file may change; some settings can be set only in your user file.

A project's file belongs to everybody who works in the project, and some may have a newer version of a module than you. If your version doesn't know a setting in that file, or doesn't accept its value, CortexKit leaves out only that setting and uses the rest of the file. `ck config status` and `ck doctor` name what isn't used and why, with a warning when it is a limit. So don't rely on a limit in a project's file that an older version of the module doesn't know.

Settings never hold secrets such as API keys or passwords. A setting that needs one names a credential, and the secret itself stays in the [Credential Vault](./vault.md).

## Settings for all computers

Some settings can be set once for all computers. Run `ck config fleet` to
list them, or `ck config fleet <module>` to look at one module. The command
shows the value this computer uses, whether it comes from all computers, this
computer, or the default, and what happened to any record stored here. It
does not change settings. If the CortexKit service is too old to report the
stored record, the values and their sources are still shown.

## How settings are checked

Each module tells the CortexKit service which settings it has and what values they accept. The service checks your files against that description. If a file can't be read or a value isn't allowed, the service reports it with the file's full path and, when it can, the setting at fault. To see the current state, including any file problems:

```sh
ck config status
```

To check `subc.jsonc` and the installed modules without contacting the service:

```sh
ck daemon lint
```

## Changes that need approval

A new installation reads settings straight from the files. When you save a file, the change takes effect as described under [When a change applies](#when-a-change-applies). Changes to `subc.jsonc` take effect when you apply them:

```sh
ck module rescan --dry-run   # show what would change
ck module rescan             # apply it
```

You can make approved settings authoritative instead of the files. This is called stamping:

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

A small change can be approved with Verify it's you on the computer. Larger ones need the desktop app or your phone. See [Approvals and prompts](./approvals.md). If a file changes after you made a plan, the approval fails with `plan_stale`; make a new plan.

Other commands:

- `ck config history` lists earlier approved versions.
- `ck config rollback <generation>` prepares a plan to go back to one of them.
- `ck config unstamp` prepares a plan to switch approval off, so the files are used again.

Rollback and unstamp each need `ck config apply <digest>` and an approval too. The history command only reads.

## Safety levels

Open, Balanced, Careful and Locked are presets, not modes. A preset writes the settings it covers once; you can change them individually afterwards. Run `ck safety` to see which preset your current user settings match, or `ck safety set careful` to review and apply Careful. On an unstamped install, a preset does not protect the files from later edits. On a stamped install, the settings in force before the change decide whether applying the preset needs approval. See [Approvals and prompts](./approvals.md#prompts-for-service-actions).

### Declaring a setting for a preset

In a module's settings schema, `x-ck-safety` maps one or more of `open`, `balanced`, `careful` and `locked` to objects with exactly two fields: `value`, which must be valid for the setting, and `line`, which tells the person what that value means. Omitting a level leaves that setting unchanged when the level is applied and excludes it when checking for a match. For example, a boolean setting could declare:

```json
{
  "type": "boolean",
  "x-ck-layers": ["user"],
  "x-ck-bound": "raise_only",
  "x-ck-ordering": [false, true],
  "x-ck-safety": {
    "open": { "value": false, "line": "Deleting a saved item doesn't ask" },
    "locked": { "value": true, "line": "Deleting a saved item asks you" }
  }
}
```

- After resolving local `$ref`s, a marked setting must declare `type`. Use `string`, `number`, `integer` or `boolean`, or a non-empty list of those types. For a setting of type `array`, its `items` must be a schema with one of those scalar type declarations, and the setting must not declare `prefixItems`. Any `const`, `enum` or titled `oneOf` values must also be non-null scalars. Do not mark an object, a tagged union, a setting with `x-ck-kind`, or a setting hidden by `x-ck-hidden` on itself or an enclosing group.
- The setting must allow the `user` layer and declare an `x-ck-bound`. From Open through Locked, each declared value must be as strict as or stricter than the earlier ones: at least as high for `raise_only`, at most as high for `lower_only`, or a subset for `subset_only`. Non-numeric `raise_only` and `lower_only` settings need `x-ck-ordering`; booleans use `[false, true]`.
- Use one plain line of 1–80 Unicode scalar values, with no control characters, line breaks, or disallowed invisible or formatting characters.

`config.schema` returns the mark inside the normalized schema. Older versions of the CortexKit service reject unknown `x-ck-*` annotations, so upgrade the service wherever the module will run before declaring the mark.

### When a missing entry means no limit

Use `x-ck-absent: "loosest"` on a managed object with `properties` or `patternProperties` when a missing entry is less restrictive than any present value. Declare a map of entries with `patternProperties`. For example, a map of spending limits can mark the object with `x-ck-absent: "loosest"` and give each limit `x-ck-bound: "lower_only"`.

For approval purposes, adding a key to the marked object counts as tightening only if the key is also new in the effective settings. For example, writing a key already supplied by a default or another layer does not count. Removing a key still requires the usual approval, and changing an existing value still has to follow its bound. Adding a key to an unmarked object does not count as tightening. The mark does not change how settings layers merge. Opaque JSON settings cannot use it.

## When a change applies

Each module setting declares when a change takes effect. A setting may apply:

- at once;
- to new sessions only: sessions that are already running keep the old value. Apps show this as "Applies to new sessions";
- when connections to the module are next reopened, or the next time the service starts the module;
- after the module restarts. While settings are read straight from the files, the service then lets the module finish its work in progress and restarts it for you;
- after the service restarts.

The CortexKit service never restarts itself because a settings file changed. For settings in `subc.jsonc`, `ck module rescan` adds new modules, stops modules you removed, and applies health settings at once. A changed launch setting, such as a module's arguments, applies the next time the module starts. A few service settings, such as `port` and `privileged_operator_prompt`, wait for the next service start; rescan lists them as `restart_required`.

To restart the whole stack, including the service:

```sh
ck stack stop
ck stack start
```

Both commands ask before they act. `ck stack start` waits until the service and its modules are healthy.
