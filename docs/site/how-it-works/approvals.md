---
title: Approvals and prompts
description: When CortexKit asks for approval and how you can respond.
---

Some actions change what CortexKit is allowed to do, or touch data you care about. For those, CortexKit asks the person at the computer to approve. Depending on the action, you approve with a system prompt on the computer, in the desktop app, or on your phone. [Approvals](https://docs.cortexkit.io/modules/cingulate) shows these requests in the desktop and phone apps and records your answers.

## Why CortexKit asks

Agents and modules run as your user, so they can do much of what you can do. An approval makes sure that a person, not a program, decided on an important change. CortexKit asks before, for example:

- a module makes a change that it has asked you to confirm first;
- a settings change takes effect, once settings approval is turned on (see [Settings and how they are approved](./settings.md));
- a new computer joins your other computers, or the hub moves to another computer (see [The message bus and connected computers](./message-bus.md)).

The terminal never counts as an approval. When a `ck` command needs one, it asks for it on a trusted surface and waits. For example, `ck config apply <digest>` requests approval for a settings plan; running the command doesn't approve it.

Some `ck` commands also ask a plain question in the terminal, such as `Continue? [y/N]` in `ck setup` or `Apply this fix? [y/N]` in `ck doctor --fix`. Those questions only confirm that you want the command to go ahead. They don't grant any new permission.

An approval protects you against an action nobody intended. It can't protect you against another program running as your user that can also answer the prompt. See [The security model](./security-model.md).

## Touch ID, Windows Hello and polkit

For a request that fits in a short summary, CortexKit uses your operating system's own prompt. The prompt names the module and the request, in this form:

```text
approve a request from <module>: <what it wants to do> (requested by <caller>)
```

| Platform | What you see |
| --- | --- |
| macOS | The system authentication prompt. Use Touch ID, or your account password. |
| Windows | Windows Hello when it is set up; otherwise the Windows credential prompt, titled `subc operator confirmation`, on the secure desktop. |
| Linux | A polkit authentication prompt: "Authenticate to confirm the requested CortexKit operation." |

On Linux, the polkit prompt needs a one-time setup with administrator rights:

```sh
ck setup operator-prompt
```

It installs a polkit policy for your user with `sudo`. Without a terminal, it prints the commands to run instead. To remove the policy again, run `ck setup operator-prompt --uninstall`. On macOS and Windows, the prompt needs no setup.

On Linux, only someone in your active local session can approve. A prompt from a session that isn't active is refused.

### Prompts for daemon actions

The daemon can also ask before it restarts, stops, starts or reloads a module. This is off by default: the daemon records that it would have asked, and goes ahead. To turn it on, set this in the daemon configuration file, `subc.jsonc`:

```json
"privileged_operator_prompt": "enforce"
```

The daemon reads this setting only when it starts. See [Settings and how they are approved](./settings.md#where-settings-live) for where the file is.

## Approving from the apps

A system prompt has room for a short summary only. Larger requests need a full review in the desktop app or on your phone. For settings, that means:

- A change whose complete description fits in the system prompt can be approved with the system prompt alone.
- Other settings changes need a review in the desktop app or on your phone.
- Turning on settings approval for the first time (a "stamp") can be approved only in the desktop app.

The request appears in the app with what will change. Approve or decline it there. If nobody answers, or you decline, nothing changes.

If no app that can review the request is available, the command reports `approval_surface_unavailable` and nothing changes. To set up the apps, see [Add the desktop app](../getting-started/desktop-app.md) and [Add a phone](../getting-started/phone.md).
