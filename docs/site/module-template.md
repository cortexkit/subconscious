# <Module display name>

One paragraph: what the module is and who it is for, using its display name (the name `ck` and the apps show). You can name the program or product it ships as.

## What it does

The jobs it does for the person. Then which other modules use it and which modules it uses, by their display names.

## How to use it

Common tasks, each with the commands to run or the steps in the desktop or phone app.

## Features

What it supports, per platform (macOS, Linux, Windows, the phone) where that differs.

## Security

What it can reach, what it stores and where, what it sends off the computer, what it asks the person to approve, and its known limits.

## Settings

For each setting: what it does, the values it takes, its default, and when a change applies.

Use the exact ATX H2 `## Settings`; the section ends at the next ATX H1 or H2. Within it, use an ATX H3 whose entire content is one code span starting with `/`, for example `` ### `/preload_models/engine` ``; setext headings and headings inside fenced code blocks do not count. Use index-free JSON pointer keys: omit all array indices and user-chosen map keys, and escape `~` as `~0` and `/` within a property name as `~1`. Every leaf setting needs a heading; a group object may have its own heading too.

If the module has no settings, keep `## Settings` and write “This module has no settings.” under it.

## Commands

The module's own `ck` commands, if any, and when to use each. If it adds none, say so and point to `ck health <module-id>` and `ck module logs <module-id>`.

## Troubleshooting

First what `ck doctor` checks for this module, or that it has no checks of its own (doctor still checks that its program is installed and that it runs healthy). Then common problems: the symptom, its cause, and what to do.

> Writing rules (delete this note in your page): plain Markdown only, since raw HTML and MDX show as text; link other module pages with full `https://docs.cortexkit.io/modules/<module-id>` URLs; no alpha notice, since the site shows one on every page; no private repository names, machine names, accounts or internal ids.
