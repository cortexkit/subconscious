---
title: Approvals and prompts
description: When CortexKit asks for approval and how you can respond.
---

Some actions change what CortexKit is allowed to do, or touch data you care about. For those, CortexKit asks the person at the computer to approve. Depending on the action, you approve with Verify it's you on the computer, in the desktop app, or on your phone. [Approvals](https://docs.cortexkit.io/modules/cingulate) shows these requests in the desktop and phone apps and records your answers.

## Why CortexKit asks

Fonsos (your long-lived AI partners) and modules run as your user, so they can do much of what you can do. An approval makes sure that a person, not a program, decided on an important change. CortexKit asks before, for example:

- a module makes a change that it has asked you to confirm first;
- a program or a Fonso has changed CortexKit's settings (see [Settings protection](./settings.md#settings-protection));
- `ck setup` adds or removes modules. It asks once for all of them;
- a new computer joins your other computers, or the hub moves to another computer (see [The message bus and connected computers](./message-bus.md)).

Typing a command never counts as an approval. When a `ck` command needs one, it asks for it on a trusted surface and waits. For example, `ck config protect off` asks whether it's you before it turns settings protection off. When a Fonso changes a setting with a command, CortexKit doesn't put a question in front of you: the change waits, and you get a card. A Fonso can't turn settings protection on or off. CortexKit refuses that, and nothing changes.

Some `ck` commands also ask a plain question in the terminal, such as `Install CortexKit?` in `ck setup` or `Apply this fix? [y/N]` in `ck doctor --fix`. Those questions only confirm that you want the command to go ahead. They don't grant any new permission.

An approval protects you against an action nobody intended. It can't protect you against another program running as your user that can also answer the prompt. See [The security model](./security-model.md).

## Verify it's you

For a request that fits in a short summary, CortexKit asks you to verify it's you, with your operating system's own prompt. The prompt names the module and the request, in this form:

```text
approve a request from <module>: <what it wants to do> (requested by <caller>)
```

When the CortexKit service itself asks, the prompt says what will happen and shows the path of the program that asks. `~` stands for your home folder:

```text
Update the CortexKit service without a restart — requested by ~/.local/share/cortexkit/cmd/ck
```

On macOS, the system writes "Subconscious is trying to" in front of the text.

| Platform | What you see |
| --- | --- |
| macOS | The system authentication prompt. Use Touch ID, or your account password. |
| Windows | Windows Hello when it is set up; otherwise the Windows credential prompt, titled `Verify it's you`, on the secure desktop. |
| Linux | Your account's password. A desktop asks in its own window. Over SSH, or on a computer without a screen, the terminal in which you typed the command asks. |

On Linux, Verify it's you needs a one-time setup with administrator rights:

```sh
ck setup operator-prompt
```

`ck setup` offers it at its end, or earlier if you pair this computer with another one during setup. It installs a polkit policy for your user with `sudo`. If your system lets programs look into each other, it also offers [the setting for saved keys and Alfonso](../getting-started/install-linux.md#the-setting-for-saved-keys-and-alfonso). If bubblewrap is missing, it offers to install that, too (see [Limits for commands](../getting-started/install-linux.md#limits-for-commands)). Without a terminal, `ck setup operator-prompt` changes nothing and prints one command that an administrator can run. To remove the policy again, run `ck setup operator-prompt --uninstall`. On macOS and Windows, Verify it's you needs no setup.

### Show technical details

Most people can't check a program's checksum or a process number, so the prompts leave them out. To see them, turn on "Show technical details in questions" for the CortexKit service, or write this in `daemon.jsonc`:

```json
"question_details": true
```

It counts from the next question on, without a restart. It changes only what you read, here and in the review on your phone. CortexKit's log always records both. One thing is always shown, because you compare it with a second copy: the check code of a review.

### On a Linux server

- **A terminal is asked only for what its own command started.** If a Fonso (one of your AI partners) or a module needs something else in the same second, that question never lands in your terminal. It goes to your paired phone, or it's refused.
- **Every question needs the password again.** Nothing is remembered.
- An AI agent or another program in your account can start a `ck` command, but it doesn't know your password. So it can't confirm anything.
- **It's weaker than the window on a desktop.** A hostile program in your account could watch the terminal while you type the password. That's true for `sudo` on every server, too.
- If your account may use `sudo` without a password, a program in your account can become administrator and change anything, CortexKit included. No question of ours can prevent that.
- If CortexKit runs as root, it asks nobody and refuses, because Linux says yes to root without asking.
- **A paired phone is the better way.** It's another device. See [Add a phone](../getting-started/phone.md).

The full-screen `ck` app leaves the screen while you type the password to pair a phone or a computer, or to turn on sharing, and then comes back. For its other actions, and for commands of modules that aren't ready for it, the terminal can't ask yet. If one of them needs a confirmation, it's refused and says so. Type the action as a command instead, for example `ck module restart <id>`.

### Prompts for service actions

The Locked [safety preset](./settings.md#safety-levels) requires Verify it's you before restarting, stopping, starting, swapping or reloading a module, or applying a rescan. A rescan preview does not ask. With this preset, `ck setup` and `ck upgrade` ask for one approval for their module-control steps on the same connection. It lasts up to 30 minutes or until the connection closes. If you decline Verify it's you or it doesn't complete, the command stops and tells you what to rerun. The approval does not cover settings changes or replacing the running CortexKit service, so with settings protection on, adding modules asks once more.

If the installation is stopped, setup or upgrade may need to start the CortexKit service and the modules it normally runs before it can ask. If it cannot start the installed service early, it asks after installation steps and before requesting module control. Neither a yes in the terminal nor `--yes` answers Verify it's you.

Locked also blocks actions that haven't been declared eligible for the confirmation shortcut when they come from the terminal or a module-opened route. For those actions, use the desktop app or a trusted phone route. That includes pairing a computer or phone, which at Locked works only from the desktop app or a phone. Folder approvals and catalog installs from `ck` do not become prompt-free at any level.

For service actions governed by the legacy prompt policy, the default is to record that a prompt would have been shown and go ahead. To turn on that policy's prompts, set this in the service configuration file, `subc.jsonc`:

```json
"privileged_operator_prompt": "enforce"
```

The CortexKit service reads `privileged_operator_prompt` only when it starts. The separate `confirm_module_control` setting in `daemon.jsonc` takes effect without a restart and can require Verify it's you even when the legacy policy only logs.

## Approving from the apps

The Verify it's you prompt has room for a short summary only. Whatever needs a closer look comes as a card in Alfonso, on your computer or on your phone.

### The card for changed settings

With [settings protection](./settings.md#settings-protection) on, changes that a program or a Fonso makes to CortexKit's settings wait for you. You get one card for all of them, about half a minute after the last change, so that a Fonso that changes several things doesn't ask you several times.

- **Approve**, and the changes count.
- **Decline**, and CortexKit puts the approved settings back into the files.
- **Leave it**, and the changes keep waiting. The settings from before stay in use, and the card doesn't run out.

If the files change again while the card is open, a new card with everything replaces it, about two minutes after the last change.

When a Fonso changes a project's own settings file, you get a card for that project, as soon as you have an Agent Foundational Toolkit newer than 0.77.0. There you choose between **Use the new settings** and **Keep the approved ones**. If you keep the approved ones, CortexKit doesn't touch the file. Its new values just have no effect.

Some decisions need Alfonso on this computer, such as turning settings protection on where something isn't as CortexKit sets it up. If no app that can show the request is there, the command says so and nothing changes. To set up the apps, see [Use Alfonso on your computer](../getting-started/alfonso.md) and [Add a phone](../getting-started/phone.md).
