# MCP Gateway

The MCP Gateway lets AI apps such as Claude Code, Codex and OpenCode use the tools of the CortexKit modules on your computer. MCP is a common standard for calling tools in other programs. You connect an app once, and CortexKit appears in it as one MCP server. The program is called `ck-subc-mcp`, and its module id is `subc-mcp`.

## What it does

The gateway collects the tools of all running modules, passes each call to the right module, and returns the answer. A tool's name starts with the module's id, for example `aft_read` for the file reader of the [Agent Foundational Toolkit](https://docs.cortexkit.io/modules/aft). You can hide modules and single tools.

Outside apps keep their own file, command and search tools by default. CortexKit gives them its other tools. This does not change the tools available in a session started through Third-Party Harnesses.

CortexKit can also run other people's MCP servers on your computer. A separate module does that: **Local MCP Servers** (`mcp-stdio-adapter`), which comes with [Service Connections](https://docs.cortexkit.io/modules/plexus). The gateway doesn't list the tools of these servers itself. Service Connections decides how they reach your agents.

The gateway asks [Fonsos and Projects](https://docs.cortexkit.io/modules/entorhinal) which project a folder belongs to, so that modules know where an agent is working.

## How to use it

`ck setup` always installs the gateway. You only connect your apps.

### Connect an app

Any app that can start a local MCP server with a command can use the gateway. The command starts a small helper between the app and the gateway, and `--harness` says which app it is.

**Claude Code:**

```sh
claude mcp add ck -- ck subc-mcp shim --harness claude-code
```

**OpenCode,** in `opencode.json`:

```json
{ "mcp": { "ck": { "type": "local", "command": ["ck", "subc-mcp", "shim", "--harness", "opencode"] } } }
```

**Codex,** in `~/.codex/config.toml`:

```toml
[mcp_servers.ck]
command = "ck"
args = ["subc-mcp", "shim", "--harness", "codex"]
```

**Any other app:** add a local ("stdio") MCP server with the command `ck subc-mcp shim --harness <name>`, and put the app's name in place of `<name>`.

Then start a new session in the app. If the app can't find `ck`, use the full path: `cortexkit/cmd/ck` in `~/.local/share` on macOS and Linux, or `%LOCALAPPDATA%\cortexkit\cmd\ck.exe` on Windows.

To disconnect an app, remove the entry from its settings. In Claude Code, run `claude mcp remove ck`.

### CortexKit's tools in Claude Code, Codex and Cursor

Run `ck mcp` to see which installed or connected apps can replace their tools.

| App | Groups you can replace |
| --- | --- |
| Claude Code | Files, commands and search. On macOS, Linux and WSL, replace commands and search together. |
| Codex | Commands and search together. Codex keeps its own patch tool. |
| Cursor and other apps | None. Keep the app's own tools for these groups. |

Connect the app before replacing its tools. For example, run `ck mcp replace claude-code files` to use CortexKit's file tools in Claude Code. Run `ck mcp replace codex commands,search` to replace both groups in Codex.

Close Claude Code before you replace its tools. A running window reads changes to its own tools at once, but it does not get the new CortexKit tools until it starts again.

Run `ck mcp give-back claude-code files` to return that group to the app. Leave out the groups to give back all groups that CortexKit supplies to the app. If Settings protection is on, approve the change when asked. After either command, start the app again.

Undo and backups cover only changes made with CortexKit's file tools.

If the command cannot finish both changes, the app can have both sets of tools. Run the same command again to finish. Run `ck doctor` to see which settings disagree.

### Add a local MCP server

You need Service Connections. If it's missing, run `ck setup --with plexus`. Then open or create `mcp-stdio-adapter.jsonc` in the CortexKit settings folder: `~/.config/cortexkit` on macOS and Linux, `%APPDATA%\cortexkit` on Windows. This example adds one server:

```json
{
  "servers": {
    "my-notes": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/Users/me/notes"],
      "access": "folders_internet",
      "folders": ["/Users/me/notes"]
    }
  }
}
```

A server's name may contain lowercase letters, digits and `-`. The most useful entries are:

| Entry | What it does |
| --- | --- |
| `command`, `args` | The program to start, and its arguments |
| `access` | What the server may do: `full` (default), `folders_internet` or `folders_offline` |
| `folders` | The folders that a limited server may write to, as full paths |
| `env` | Its environment variables: `{"MODE": {"value": "fast"}}` for ordinary text, `{"TOKEN": {"credential_ref": {"vault_ref": "<id>"}}}` for a secret from the [Credential Vault](https://docs.cortexkit.io/modules/claustrum) |
| `disabled` | `true` keeps the server from starting |

The change applies at once, or after you approve it if [your settings need approval](https://docs.cortexkit.io/how-it-works/settings). A server starts when something needs it and stops after 5 minutes without use.

### Remove a local MCP server

Delete its entry from the file. To only switch it off, add `"disabled": true`. Neither deletes files that the server or its package tool put on your disk.

## Features

- When a module restarts, a call that hasn't reached it waits for up to 90 seconds and then goes through.
- When CortexKit itself restarts, for example during an update, your apps stay connected. A call that wasn't sent waits for up to a minute. If CortexKit still doesn't answer then, the agent is told so. A call that was already running may have done its work, so it isn't repeated, and the agent is told to check. The next message to CortexKit tries again. The helper that the app starts does this. So an app that was open during the update that brought it has to reconnect once by itself; from then on that isn't needed.
- Tasks that a tool runs for an app, and questions that a tool asks you, end with such a restart if the gateway restarts too.
- A result may have at most 65,536 bytes of text. A longer one is dropped, and the agent is told to ask for less.
- If an app has trouble with a long list of tools, the gateway can offer a search instead; see `/surface_mode`.
- The gateway works on macOS, Linux and Windows. Limited access for local MCP servers works on macOS and Linux only. On Windows a server with limited access doesn't start.
- The phone can't connect to the gateway. It serves only apps on the same computer.

## Security

**What a connected app can reach.** The tools of all modules, except the ones you hide. That can include changing files and running commands. The gateway has no approval of its own. Some modules ask you before they act, and an AI app may have its own prompts. Connect only apps you trust with that.

**Who can connect.** Programs that run under your user account on this computer. The gateway listens only at `127.0.0.1`, on a port that changes at each start. A program must prove that it knows a secret key, which is in a file that only your account can read. You don't approve each app separately.

**What limited access means.** For a local MCP server with `folders_internet` or `folders_offline`, the operating system enforces these rules:

- It can write only to the folders you chose, its own temporary folder, and the shared download folders of package tools such as npm, pip and Cargo.
- It can't read CortexKit's own files or a fixed list of private places: SSH keys, the macOS keychain, browser profiles, password managers, and the sign-ins of common cloud, developer and AI tools.
- With `folders_offline`, it also has no network. A server that `npx` or a similar tool must download first can't start that way.

**What it doesn't mean.** The server can still **read** most of your other files, such as documents and photos, also outside the chosen folders. With `folders_internet` it could send them somewhere. A secret in an unusual place isn't on the list, so the server can read that too.

`full` means no limits: the server can do everything you can do. If your computer can't enforce the limit you chose, the server doesn't start. It never starts without the limit.

**What it stores.** A log and, if it converted an old settings file, a backup of that file. It stores no tool calls or results. Both are in `subc-mcp` in the CortexKit data folder: `~/.local/share/cortexkit` on macOS and Linux, `%LOCALAPPDATA%\cortexkit` on Windows.

**What leaves the computer.** The gateway sends nothing over the network. But the AI app gets the tool results, and it normally sends them to its AI provider.

## Settings

The gateway's settings are in `subc-mcp.jsonc` in the CortexKit settings folder. This example shows the tools of the [Context and Memory Manager](https://docs.cortexkit.io/modules/magic-context) and hides one tool of another module:

```json
{
  "providers": {
    "magic-context": { "enabled": true },
    "aft": { "tools": { "overrides": { "read": { "enabled": false } } } }
  }
}
```

A project can have its own `.cortexkit/subc-mcp.jsonc`. It can hide more, but it can't show what you have hidden, rename tools, or change descriptions or `refresh`.

To give Claude Code the CortexKit file reader too, add this to your user `subc-mcp.jsonc`, not the project's file:

```json
{
  "harness": { "claude-code": { "providers": { "aft": { "tools": { "overrides": { "read": true } } } } } }
}
```

**When a change applies:** an app that is already connected keeps its old tools until it starts a new session or the gateway restarts, unless `/refresh` is `immediate`. This is the same for every setting below.

### `/surface_mode`

`full` (default) lists every enabled tool. `search` lists only two tools, one to search for enabled tools and one to call them, plus the enabled tools marked `upfront`.

### `/refresh`

When a connected app sees changed settings. `on_attach` (default): in its next session. `immediate`: within about a second, if the app supports it.

### `/prompts/default_enabled`

Whether the gateway offers its two prompts, which some apps show as slash commands: `status` sums up the state of the conversation, and `wrapup` shortens it. `true` or `false` (default).

### `/prompts/overrides/enabled`

The same for one prompt, `status` or `wrapup`. `true` or `false`. Without it, `default_enabled` decides.

### `/providers/enabled`

Whether a module's tools are shown. The entry's name is the module id. `true` or `false`. Default: `true`, but `false` for `magic-context`.

### `/providers/namespace`

The first part of the module's tool names: letters, digits, `_` and `-`. Default: the module id. With any other character, the module's tools disappear.

### `/providers/tools/default_enabled`

Whether the module's tools are shown when they have no entry of their own. `true` (default) or `false`.

### `/providers/tools/overrides/enabled`

Whether one tool is shown. The entry's name is the tool's name without the module id. `true` or `false`. Without it, `default_enabled` decides.

### `/providers/tools/overrides/description`

The text that tells the AI model what the tool does. Default: the description that comes with the tool from its module.

### `/providers/tools/overrides/mode`

`forward` (default) sends calls to the module. `ack_only` doesn't: the agent gets a fixed answer, and nothing happens. It exists for context tools whose work is done elsewhere.

### `/providers/tools/overrides/upfront`

Whether the tool stays visible in `search` mode and in Claude Code's own tool search. `true` or `false`. Default: `true` for five tools of `magic-context`, otherwise `false`.

### `/harness`

Settings for one app only. They take the same values as above and win over the general ones, which are their default. The entry's name is the plain name that you gave after `--harness`, for example `claude-code`. A name that doesn't match has no effect.

### `/harness/surface_mode`

`/surface_mode` for one app.

### `/harness/refresh`

`/refresh` for one app.

### `/harness/replace_groups`

The groups that use CortexKit's tools instead of the app's own tools. This setting works only in the user file. Use `ck mcp replace` or `ck mcp give-back` to change it together with the app's settings.

### `/harness/prompts/default_enabled`

`/prompts/default_enabled` for one app.

### `/harness/prompts/overrides/enabled`

`/prompts/overrides/enabled` for one app.

### `/harness/providers/enabled`

`/providers/enabled` for one app.

### `/harness/providers/namespace`

`/providers/namespace` for one app.

### `/harness/providers/tools/default_enabled`

`/providers/tools/default_enabled` for one app.

### `/harness/providers/tools/overrides/enabled`

`/providers/tools/overrides/enabled` for one app.

### `/harness/providers/tools/overrides/description`

`/providers/tools/overrides/description` for one app.

### `/harness/providers/tools/overrides/mode`

`/providers/tools/overrides/mode` for one app.

### `/harness/providers/tools/overrides/upfront`

`/providers/tools/overrides/upfront` for one app.

## Commands

| Command | When to use it |
| --- | --- |
| `ck subc-mcp shim --harness <name>` | In an AI app's settings. The app runs it to connect. |
| `ck mcp` | List outside apps and the tool groups they can replace. |
| `ck mcp replace <app> <group>[,<group>...]` | Switch groups to CortexKit's tools. |
| `ck mcp give-back <app> [<group>...]` | Give groups back to the app. |
| `ck health subc-mcp` | Check the gateway |
| `ck module logs subc-mcp` | Read its log |
| `ck health mcp-stdio-adapter --verbose` | See under `access_choices` which limited access works on this computer |

## Troubleshooting

`ck doctor` checks for conflicting old and new settings files, groups the gateway ignores, and differences between the gateway's settings and the app's settings.

**The app shows no CortexKit tools.** Run `ck health subc-mcp`. If the CortexKit service isn't running, run `ck stack start`. If the gateway is missing, run `ck setup`. Then start a new session in the app.

**"The MCP Gateway has two settings files".** Keep the settings you want in `subc-mcp.jsonc`, delete `mcp.jsonc`, and run `ck module restart subc-mcp`.

**One module's tools are missing.** Check with `ck module list` that the module runs, and check that your settings don't hide it.

**A changed setting does nothing.** Start a new session in the app. For a setting under `harness`, check that the name is the one after `--harness` in the app's settings.

**A local MCP server doesn't start.** Check `command`; some programs need a full path. After three failed starts, CortexKit waits a minute before it tries again. `cwd_outside_folders` means that one of the `folders` doesn't exist or the server's working folder `cwd` isn't inside them. `access_unavailable` means that this computer can't limit the server; on Linux, installing `bubblewrap` often helps.
