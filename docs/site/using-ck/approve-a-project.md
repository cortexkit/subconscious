---
title: Approve a project folder
description: Approving project folders and managing their settings.
---

CortexKit treats a folder as part of a project only after you approve it. Approving is how you tell CortexKit that it may treat a folder on your computer as that project. Projects are kept by [Fonsos and Projects](https://docs.cortexkit.io/modules/entorhinal), and you manage them with `ck projects` and `ck workspaces`.

Fonsos are your long-lived AI partners.

## Projects and workspaces

- A **project** has a name and one or more root folders. Each root is a checkout of the project on one of your computers.
- A **workspace** groups projects. It can have a root folder of its own.

When an agent connects through [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp), CortexKit asks Fonsos and Projects which project the agent's folder belongs to. To see the answer for any folder, run:

```sh
ck projects resolve <dir>
```

To list the projects, or only those in one workspace:

```sh
ck projects list
ck projects list <workspace>
```

## Approve a folder

You approve folders yourself, from your own terminal. An agent or a module can't approve one for you. Each approval asks for your computer's check: Touch ID or your password on macOS, Windows Hello or your password on Windows, or your password through polkit on Linux.

To add a new project and approve its folder in one step:

```sh
ck projects register <name> <dir>
```

To approve the root folders of projects that are already registered, run this from your terminal. One confirmation covers every folder you name:

```sh
ck projects approve <dir> [<dir>...]
```

To add another checkout of an existing project and approve it:

```sh
ck projects add-root <project> <dir>
```

To see a folder's identity and whether it's approved:

```sh
ck projects trust <dir>
```

To withdraw an approval:

```sh
ck projects unapprove <dir>
```

Withdrawing an approval doesn't ask for Touch ID or your password.

Workspaces work the same way:

```sh
ck workspaces list
ck workspaces assign <project-id> <workspace-id>
ck workspaces root <workspace> <directory>
ck workspaces approve <workspace>
ck workspaces unapprove <workspace>
```

`ck workspaces root` sets a workspace's root folder and approves it, with one confirmation. `ck workspaces approve` approves the root it already has. `ck workspaces unapprove` withdraws the approval but keeps the root.

Run `ck projects --help` or `ck workspaces --help` to see every command. See the [Fonsos and Projects](https://docs.cortexkit.io/modules/entorhinal) page for the rest.

## Project settings

A project or workspace can have its own module settings. Put them in the root folder, in a file named after the module ID:

```text
<root>/.cortexkit/<module-id>.jsonc
```

For example, settings for Agent Foundational Toolkit in a project go in `<project root>/.cortexkit/aft.jsonc`.

These settings sit on top of your own settings: workspace settings override yours, and project settings override the workspace's. CortexKit reads them only from approved roots. A settings file in a folder you haven't approved has no effect.

What you can set depends on the module; each module's page lists its settings. [Settings and how they are approved](../how-it-works/settings.md) explains how changes are applied.
