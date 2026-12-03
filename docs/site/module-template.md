# <Module display name>

Introduce the module in a short paragraph that tells readers who it is for and what problem it solves.

## What it does

Explain the module's role in CortexKit and what it does for the reader.

## How to use it

Show how to get started and walk through a typical task.

## Features

Describe the capabilities readers can use and their important limits.

## Security

Explain what the module can access, which actions require approval, and what security limits readers should know about.

## Settings

Describe each setting's purpose, accepted values, and default if it has one.

Use the exact ATX H2 `## Settings`; the section ends at the next ATX H1 or H2. Within it, use an ATX H3 whose entire content is one code span starting with `/`, for example `` ### `/preload_models/engine` ``; setext headings and headings inside fenced code blocks do not count. Use index-free JSON pointer keys: omit all array indices and user-chosen map keys, and escape `~` as `~0` and `/` within a property name as `~1`.

If the module has no settings, keep `## Settings` and write “This module has no settings.” under it.

## Commands

List the commands readers can run and explain when to use them.

## Troubleshooting

Describe common symptoms, what causes them, and how to diagnose or resolve them.
