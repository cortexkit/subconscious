---
title: Settings and how they are approved
description: Where CortexKit settings live, how changes take effect, and what settings protection does.
---

CortexKit keeps its settings in JSONC files: JSON that may contain comments. The service's startup configuration and its live approval settings use separate files. Each module that has settings has its own file, and a workspace or project folder can add its own files on top.

## Where settings live

The settings folder is `~/.config/cortexkit` on macOS and Linux (or `$XDG_CONFIG_HOME/cortexkit` when `XDG_CONFIG_HOME` is set) and `%APPDATA%\cortexkit` on Windows.

| File | What it holds |
| --- | --- |
| `subc.jsonc` in the settings folder | The service's startup configuration and the list of modules it runs. `ck setup` writes it. |
| `daemon.jsonc` in the settings folder | The service's live settings: when it asks you, whether its questions show technical details, and the [proxy](../troubleshooting/inspected-connections.md#save-the-proxy-for-cortexkit) that CortexKit's parts use. You can set them only in this user file, not in a workspace or project. |
| `<module id>.jsonc` in the settings folder | Your settings for one module. |
| `.cortexkit/<module id>.jsonc` in a workspace folder | Settings for every project in that workspace. |
| `.cortexkit/<module id>.jsonc` in a project folder | Settings for that one project. |

When the same setting appears in more than one place, the most specific one wins. `ck config show <module>` lists a module's settings and where each value comes from. This is the order:

1. the module's built-in default,
2. your user file,
3. the workspace file,
4. the project file.

A workspace file counts only in a workspace you have approved, and a project file only in a project CortexKit accepts. See [Approve a project folder](../using-ck/approve-a-project.md). A module decides which of its settings a workspace or project file may change; some settings can be set only in your user file.

A project's file belongs to everybody who works in the project, and some may have a newer version of a module than you. If your version doesn't know a setting in that file, or doesn't accept its value, CortexKit leaves out only that setting and uses the rest of the file. `ck config status` and `ck doctor` name what isn't used and why, with a warning when it is a limit. So don't rely on a limit in a project's file that an older version of the module doesn't know.

In your own file or a workspace file, CortexKit also skips settings this version doesn't know. The module can start and use the rest. A value the module knows but doesn't accept still stops it from using that file. If you enter an unknown setting through Alfonso or `ck config`, the edit is refused.

Settings never hold secrets such as API keys or passwords. A setting that needs one names a credential, and the secret itself stays in the [Credential Vault](./vault.md).

## Settings for all computers

Some settings can be set once for all computers. Run `ck config fleet` to
list them, or `ck config fleet <module>` to look at one module. The command
shows the value this computer uses, whether it comes from all computers, this
computer, or the default, and what happened to any record stored here. It
does not change settings. If the CortexKit service is too old to report the
stored record, the values and their sources are still shown.

## How settings are checked

Each module tells the CortexKit service which settings it has and what values they accept. The service checks your files against that description. If a file can't be read or a value isn't allowed, the service reports it with the file and, when it can, the setting at fault. For example, it doesn't fill in `{env:…}` or `{file:…}`. To see the current state, including any file problems:

```sh
ck config status
```

With `--json`, the answer also has the file's full path.

To check `subc.jsonc` and the installed modules without contacting the service:

```sh
ck daemon lint
```

## Settings protection

Settings protection makes CortexKit use only settings and programs that you approved. Without it, any program on your computer could change CortexKit's settings files, and the change would count. A Fonso, one of your long-lived AI partners, is such a program, too: it works in your name and can write any file you can.

Setup turns settings protection on at its end, and its last page says so. On a computer that already had CortexKit, the next update does. What your settings files say at that moment keeps counting, those of your projects too. It stays off if:

- a part of the setup or the update didn't finish;
- nobody can confirm anything on this computer yet (see [Verify it's you](./approvals.md#verify-its-you));
- something isn't as CortexKit sets it up, such as a module of your own, a settings file with an entry that CortexKit doesn't accept, a saved proxy, or the safety level Open. The settings file of a plugin doesn't count if the plugin's module takes no settings from CortexKit;
- somebody turned it off before.

### What happens when something changes

| Who changes a setting | What happens |
| --- | --- |
| You, in Alfonso | It counts at once. CortexKit asks whether it's you only when the change allows more than before. At the [safety levels](#safety-levels) Careful and Locked, it asks more often. At Open, it asks only when a change to a workspace's or project's settings allows more than before. |
| A Fonso or another program, in a settings file | The old value stays. You get one card with everything that waits, about half a minute after the last change. |
| You, in a settings file | The same. CortexKit can't tell who saved a file. |
| A Fonso, in a project's settings file | The old value stays. You get a card for that project, about half a minute after the last change. |
| Anybody else, in a project's settings file, for example with a commit | The old value stays. There's no card. `ck config status` names the file, and `ck config plan` shows the change. Run `ck config apply <digest>` to approve it. If the whole change fits in one question, this computer can ask you. Otherwise, make the change on the part's page in Alfonso with the project selected. |
| `ck setup` adds or removes modules | One question, whatever the number of modules. If you say no, everything stays as it was. |
| `ck upgrade` | Nothing extra. Genuine CortexKit releases need no approval of their own. |

The card shows the old and the new values. Approve it, and the change counts. Decline it, and CortexKit puts the approved settings back into the files. As long as you don't answer, the change waits and the old settings stay in use.

If the file has a setting this version doesn't know, the plan names it but doesn't show its value. Approving the file doesn't approve that setting for a future version. If you've already approved it with a version that knew it, it comes back when that version returns, without another question.

The card comes on your paired phone and on your other computers. If you have neither, Alfonso shows **1 Approval** at the top of its window. **Review in Settings** opens the change, and there you approve it or undo it. On a server without Alfonso, look with `ck config status`.

The card for a project's settings file has other answers, because the file belongs to the project. **Use the new settings**, and they count. **Keep the approved ones**, and the file stays as it is, but its new values have no effect. CortexKit doesn't ask about the same change again. `ck config status` still names the file, and `ck config plan` and `ck config apply <digest>` still work.

You can also approve in a terminal. `ck config plan` shows the change, and `ck config apply <digest>` asks whether it's you when the whole change fits in one question. It can ask about one project's own settings file, and about your own file even when projects inherit the same change. On Linux, one question can list up to ten changed settings of one module, or of `subc.jsonc`; on macOS and Windows, it holds one. `ck safety set` asks about a whole safety level at once, on every system. The small question leaves changes that could look the same, such as a second space in a value, for fuller review. If this computer can't ask you about the whole change, make the change on the part's page in Alfonso, approve it on a paired phone, change fewer settings at a time, or take it back with `ck config revert <digest>`. A phone gets a card only for a changed settings file of your own, never for `subc.jsonc`, for a program, or for a project's file that somebody else changed. `ck config revert` doesn't change `subc.jsonc`; edit that file yourself.

If the program of a module of your own changes, it won't start until you approve the changed files. Run `ck config approve-program <module>` to see which files changed and approve them at this computer. The command then tells you whether the module runs. For a CortexKit module, run `ck upgrade` to put CortexKit's version back.

To see whether settings protection is on and what waits:

```sh
ck config status
```

### When a module doesn't take its settings

A module that refuses newly approved settings, or doesn't confirm them in time, goes back to the ones it had before. CortexKit doesn't give it the refused ones again. Right after settings protection goes on, a module has no earlier approved settings to go back to. It then gets the same approved settings once more each time it starts, because it would stay off for good otherwise. If it keeps failing, it stops like any module that keeps failing, and `ck` names the reason. To try again:

```sh
ck module restart <module>
```

The other modules and CortexKit itself aren't affected.

### Turn it off or on

You can turn it off in Alfonso, under Settings, Settings protection, or with:

```sh
ck config protect off
```

CortexKit asks whether it's you. After that it uses its settings files as they are, so every program and every Fonso can change CortexKit's settings without asking you. That includes the settings that decide when CortexKit asks at all. Setup and updates don't turn it on again.

To turn it on again, use the same page in Alfonso, or:

```sh
ck config protect on
```

If something on this computer isn't as CortexKit sets it up, such as a module of your own, a program can't turn settings protection on alone. Then Alfonso shows you what it found, and you decide. If the only thing is a saved proxy, `ck config protect on` is enough: CortexKit asks whether it's you and names the proxy. `ck doctor --verbose` tells you why settings protection is off, unless somebody turned it off.

### Add a module of your own

A new entry under `modules` in `subc.jsonc` changes more than one question can show: the program, its options and its environment. So CortexKit can't ask you about it, and a phone gets no card for it. Do this instead:

1. Turn settings protection off with `ck config protect off`.
2. Add the entry to `subc.jsonc` and run `ck module rescan`.
3. In Alfonso, open Settings, Settings protection, and turn it on again. Alfonso lists what is set today before you say yes.

Turn it on again soon. While it's off, any program on your computer can change CortexKit's settings.

On an Intel Mac, the linker may leave your program unsigned. Before turning settings protection back on, sign the program you built with `codesign --force --sign - "/path/to/your/program"`.

### While settings protection is off

A saved file takes effect as described under [When a change applies](#when-a-change-applies). Changes to `subc.jsonc` take effect when you apply them:

```sh
ck module rescan --dry-run   # show what would change
ck module rescan             # apply it
```

### Earlier settings

- `ck config history` lists earlier approved versions. It only reads.
- `ck config rollback <generation>` prepares a way back to one of them and prints a digest. `ck config apply <digest>` then asks for your approval.

## Safety levels

Open, Balanced, Careful and Locked are presets, not modes. A preset writes the settings it covers once; you can change them individually afterwards. Run `ck safety` to see which preset your current user settings match, or `ck safety set careful` to review and apply Careful. If CortexKit doesn't accept a module's settings file, that module keeps its settings, and the command names the file. Correct it and set the level again. Without settings protection, a preset does not protect the files from later edits. With it, the settings in force before the change decide whether applying the preset needs approval. At Open, CortexKit applies your own changes in Alfonso without asking, and Setup leaves settings protection for you to turn on. See [Approvals and prompts](./approvals.md#prompts-for-service-actions).

A preset also saves values that already match because they are defaults. If a module later changes its default, the value you chose stays in effect. Matching values set by your fleet are left to the fleet.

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

For approval purposes, adding a key to the marked object counts as tightening only if the key is also new in the effective settings. For example, writing a key already supplied by a default or another layer does not count. When choosing a preset, writing down matching defaults does not stop other changes in the same plan from tightening without a question. Removing a key still requires the usual approval, and changing an existing value still has to follow its bound. Adding a key to an unmarked object does not count as tightening. The mark does not change how settings layers merge. Opaque JSON settings cannot use it.

## When a change applies

Each module setting declares when a change takes effect. A setting may apply:

- at once;
- to new sessions only: sessions that are already running keep the old value. Apps show this as "Applies to new sessions";
- when connections to the module are next reopened, or the next time the service starts the module;
- after the module restarts. The service lets the module finish its work in progress and restarts it for you;
- after the service restarts.

The CortexKit service never restarts itself because a settings file changed. While settings protection is on, a change of `subc.jsonc` waits for your approval, and `ck module rescan` is refused. While it's off, `ck module rescan` adds new modules, stops modules you removed, and applies health settings at once. A changed launch setting, such as a module's arguments, applies the next time the module starts. A few service settings, such as `port` and `privileged_operator_prompt`, wait for the next service start; rescan lists them as `restart_required`.

To restart the whole stack, including the service:

```sh
ck stack restart
```

It asks whether it's you, and then waits until the service and its modules are healthy again.
