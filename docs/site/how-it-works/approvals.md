---
title: Approvals and prompts
description: When CortexKit asks for approval and how you can respond.
---

Some actions change what CortexKit is allowed to do, or touch data you care about. For those, CortexKit asks the person at the computer to approve. Depending on the action, you approve with Verify it's you on the computer, in the desktop app, or on your phone. [Approvals](https://docs.cortexkit.io/modules/cingulate) shows these requests in the desktop and phone apps and records your answers.

## Why CortexKit asks

Fonsos (your long-lived AI partners) and modules run as your user, so they can do much of what you can do. An approval makes sure that a person, not a program, decided on an important change. CortexKit asks before, for example:

- a module makes a change that it has asked you to confirm first;
- a settings change needs approval on a stamped install (see [Settings and how they are approved](./settings.md));
- a new computer joins your other computers, or the hub moves to another computer (see [The message bus and connected computers](./message-bus.md)).

The terminal never counts as an approval. When a `ck` command needs one, it asks for it on a trusted surface and waits. For example, `ck config apply <digest>` requests approval for a settings plan; running the command doesn't approve it.

Some `ck` commands also ask a plain question in the terminal, such as `Continue? [y/N]` in `ck setup` or `Apply this fix? [y/N]` in `ck doctor --fix`. Those questions only confirm that you want the command to go ahead. They don't grant any new permission.

An approval protects you against an action nobody intended. It can't protect you against another program running as your user that can also answer the prompt. See [The security model](./security-model.md).

## Verify it's you

For a request that fits in a short summary, CortexKit asks you to verify it's you, with your operating system's own prompt. The prompt names the module and the request, in this form:

```text
approve a request from <module>: <what it wants to do> (requested by <caller>)
```

| Platform | What you see |
| --- | --- |
| macOS | The system authentication prompt. Use Touch ID, or your account password. |
| Windows | Windows Hello when it is set up; otherwise the Windows credential prompt, titled `Verify it's you`, on the secure desktop. |
| Linux | A polkit authentication prompt: "Verify it's you to approve a CortexKit request." |

On Linux, Verify it's you needs a one-time setup with administrator rights:

```sh
ck setup operator-prompt
```

It installs a polkit policy for your user with `sudo`. Without a terminal, it prints the commands to run instead. To remove the policy again, run `ck setup operator-prompt --uninstall`. On macOS and Windows, Verify it's you needs no setup.

On Linux, only someone in your active local session can approve. A prompt from a session that isn't active is refused.

### Prompts for daemon actions

The Locked [safety preset](./settings.md#safety-levels) requires Verify it's you before restarting, stopping, starting, swapping or reloading a module, or applying a rescan. A rescan preview does not ask. With this preset, `ck setup` and `ck upgrade` ask for one approval for their module-control steps on the same connection. It lasts up to 30 minutes or until the connection closes. If you decline Verify it's you or it doesn't complete, the command stops and tells you what to rerun. The approval does not cover settings changes or replacing the running daemon.

If the installation is stopped, setup or upgrade may need to start the daemon and the modules it normally runs before it can ask. If it cannot start the installed daemon early, it asks after installation steps and before requesting module control. Neither a terminal `Continue?` nor `--yes` answers Verify it's you.

Locked also blocks actions that haven't been declared eligible for the confirmation shortcut when they come from the terminal or a module-opened route. For those actions, use the desktop app or a trusted phone route. That includes pairing a computer or phone, which at Locked works only from the desktop app or a phone. Folder approvals and catalog installs from `ck` do not become prompt-free at any level.

For daemon actions governed by the legacy prompt policy, the default is to record that a prompt would have been shown and go ahead. To turn on that policy's prompts, set this in the daemon configuration file, `subc.jsonc`:

```json
"privileged_operator_prompt": "enforce"
```

The daemon reads `privileged_operator_prompt` only when it starts. The separate `confirm_module_control` setting in `daemon.jsonc` takes effect without a restart and can require Verify it's you even when the legacy policy only logs.

## Approving from the apps

The Verify it's you prompt has room for a short summary only. When a settings plan needs approval, larger requests need a full review in the desktop app or on your phone:

- A plan with a single field and a single changed input can be approved with Verify it's you if its complete description fits.
- Other settings changes need a review in the desktop app or on your phone.
- Turning on settings approval for the first time (a "stamp") can be approved only in the desktop app.

The request appears in the app with what will change. Approve or decline it there. If nobody answers, or you decline, nothing changes.

If no app that can review the request is available, the command reports `approval_surface_unavailable` and nothing changes. To set up the apps, see [Add the desktop app](../getting-started/desktop-app.md) and [Add a phone](../getting-started/phone.md).
