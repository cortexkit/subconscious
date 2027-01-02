---
title: Using ck
description: An overview of the CortexKit command line.
---

`ck` is the CortexKit command line. The installer puts it on your `PATH`, so you can run it from any terminal.

## How ck works

Type `ck` on its own in a terminal to open the full-screen view. It has tabs for Home, Modules, Activity, Usage, Fonsos (your long-lived AI partners), Devices, and Settings. Press a tab's number (`1` to `7`) to switch to it, `?` for help, and `q` to quit. When you pipe `ck` into another program, it prints a short summary instead.

To run one command, type a domain and a verb:

```sh
ck <domain> <verb> [arguments]
```

For example, `ck hub status` runs the `status` verb of the `hub` domain. Add `--help` to see a domain's commands and options, for example `ck hub --help`. Some domains need no verb: `ck setup` and `ck upgrade`, for example, start working right away. `ck --help` lists every domain.

The domains you'll use most:

| Command | What it does |
| --- | --- |
| `ck setup` | Install CortexKit and add modules. See [First-time setup](../getting-started/first-setup.md). |
| `ck upgrade` | Update CortexKit. See [Update](./update.md). |
| `ck health` | Show one line of health per module. See [Check the stack](./check-the-stack.md). |
| `ck doctor` | Find and explain problems. See [Check the stack](./check-the-stack.md). |
| `ck backup` | See, turn on, or pause the cloud backup of this computer. See [Back up a server](./backup.md). |
| `ck hub` | Show or change which computer is your main computer. See [Connect computers](./connect-computers.md). |
| `ck safety` | Show the safety level, or change it with `ck safety set <level>`. |
| `ck config` | Show CortexKit's settings and what waits for your approval. |
| `ck mcp` | Choose whether Claude Code or Codex uses its own tools or CortexKit's. See [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp). |
| `ck app` | Open Alfonso, or trust a development build of it. See [Trust an app](./trust-an-app.md). |
| `ck module` | List, restart, stop, and start modules, and read their logs. |
| `ck stack` | Stop, start, restart, and check CortexKit with all its modules. |

Some modules add their own domains. For example, `ck projects` comes from [Fonsos and Projects](https://docs.cortexkit.io/modules/entorhinal) and `ck callosum` comes from [Connected Devices](https://docs.cortexkit.io/modules/callosum). `ck` passes their arguments on unchanged, so use `--help` with those commands to see their options.

Remote Builds is optional. Run `ck setup motor`, or tick Remote Builds in
`ck setup --choose`. It runs builds and tests on CortexKit's build servers.
Your CortexKit account needs access to them. To remove it, untick it in
`ck setup --choose`.

The [command reference](https://docs.cortexkit.io/using-ck/reference/setup) shows the full help for every built-in domain.

## Options for ck

Put these options before the domain. They work with the built-in domains:

| Option | What it does |
| --- | --- |
| `--json` | Print JSON instead of tables. |
| `--verbose` | Include diagnostic detail and complete metrics. |
| `--subc <file>` | Talk to the service named in this connection file, instead of the one `ck` finds by itself. You rarely need this. |
| `--version` | Print the version of `ck`. |

Built-in domains also accept `--json` and `--subc` after the verb, for example `ck hub status --json`. A few commands have no JSON form and refuse `--json`, for example `ck setup`.

With a command that comes from a module, put every option after the command's name. `ck` refuses one that stands before it.

## JSON output

`ck --json <command>` prints a built-in command's raw JSON, with no colors or progress lines.

For scripts and agents, use `ckni` instead. Setup installs `ckni` beside `ck`: it's the same program under another name. `ckni` never opens the full-screen view. `ckni setup` refuses where `ck setup` would ask, unless you add `--yes`. `ckni upgrade` can still ask about a backup in a terminal; add `--backup` or `--no-backup` to answer in advance. Actions that need your approval still show your computer's approval prompt. With `ckni --json`, a JSON object gets a top-level `schema` field that names its format and version, and a list is wrapped as an object with `schema` and `entries` fields. Commands that follow output as it happens, such as `ckni --json module logs <module> -f`, print one JSON object per line.

Commands that come from modules, such as `ck projects` and `ck callosum`, print their own output unchanged under both names.
