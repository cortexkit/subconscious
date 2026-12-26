---
title: The vault
description: What the credential vault stores and who can access it.
---

The [Credential Vault](https://docs.cortexkit.io/modules/claustrum) keeps your keys, tokens and logins, and hands them out under your rules. Every CortexKit installation includes it: `ck setup` always installs the vault, and you can't remove it while keeping the rest of CortexKit.

## What it keeps

The vault holds the secrets CortexKit modules need. For example:

- the deployment keys that [Model Runner](https://docs.cortexkit.io/modules/broca) uses;
- login cookies for [Usage Limits](https://docs.cortexkit.io/modules/insula). Usage Limits never reads your browser's cookie store; it uses only cookies deposited in the vault;
- the keys the [Message Bus](./message-bus.md) uses to sign bus logins.

Secrets don't go in settings files. A setting that needs a credential names it, and the secret itself stays in the vault. See [Settings and how they are approved](./settings.md).

## Where the vault's own key is

The vault's data is encrypted with a master key. That key never lies unprotected on your disk:

- **On macOS and Windows,** the system's key store keeps it.
- **On Linux with a desktop,** your keyring keeps it. It opens when you log in with your password.
- **On Linux without an open keyring,** for example on a server, the system encrypts it for this computer. This needs systemd 256 or newer.
- **Otherwise, a password protects it.** `ck setup` asks you to choose one, with at least 12 characters. It can ask only in a terminal.

With a password, the vault is locked after every restart of the computer. Open it with:

```sh
ck auth unlock
```

Until then, your Fonsos on this computer wait, and your phone can't reach it. The vault stays open until the next restart. `ck setup` and `ck upgrade` need it open, and ask for the password if it's locked.

CortexKit doesn't store the password anywhere, and nobody can reset it for you. If you forget it, only your recovery key opens the vault. Setup offers to make that key when it creates the vault. It is 24 words, and they are shown only once, so write them on paper. Or save it in a file that a password of its own protects. If you skipped it, make the key in Alfonso under Sign-ins & keys, or with `ck auth recovery-key create`. If you have no key and forget your password, everything saved in CortexKit on this computer is lost.

### If you forgot the password

If nothing was ever kept in the vault, for example because `ck setup` was cut off right after you chose the password, run `ck setup` in a terminal. After a wrong password, it offers to start again with an empty vault. The old one moves aside.

Otherwise you need your recovery key. If you have none, [start from the beginning](#if-you-have-no-recovery-key-either). With the key, stop the vault, open it with the key, and start it again:

```sh
ck module stop claustrum
ck auth recover --data-dir ~/.local/share/cortexkit/claustrum
ck module start claustrum
```

`ck auth recover` asks for the 24 words, and then for a new password if this computer needs one. If your recovery key is a protected file, add `--recovery-file <file>`, and it asks for the file's password instead. If you set `XDG_DATA_HOME`, the folder is `$XDG_DATA_HOME/cortexkit/claustrum`.

If you removed CortexKit and `ck setup` asks for the password of the vault that it kept, leave that question open. Run only the middle command, in another terminal, then type the new password in Setup.

### If you have no recovery key either

Then nobody can open this vault any more, but you can use CortexKit on this computer again. Run `ck setup` in a terminal and enter any password. Choose **I have neither: start from the beginning**, and confirm it on the next page.

Setup stops CortexKit and moves its folder aside, for example to `~/.local/share/cortexkit.before-20261225-182233`. Then it runs as on a new computer. Your sign-ins, saved keys, chats and memories stay behind in the old folder. Your settings in `~/.config/cortexkit` stay in use. Connect this computer with your phone and your other computers again afterwards.

Nothing is deleted. If you find the password or the recovery key later, the old folder still has everything. If you don't need it any more, you can delete it yourself.

## Who may read what

A module never gets the whole vault. It asks for a credential, and the vault decides whether to hand it out.

While [settings protection](./settings.md#settings-protection) is on, the service also tells the vault which credentials each module's approved settings name, so the vault knows which credentials you approved for that module.

Some modules never see a secret at all. The Message Bus, for example, asks the vault to sign with a key; the key itself stays in the vault.

Like every module, the vault runs as your user. It can't protect secrets from a program that runs as you and can read your files or the memory of your processes. See [The security model](./security-model.md).

## Sharing between computers

If you set up Model Runner separately on two computers, you can share its keys between them. First pair the computers (see [Connect computers](../using-ck/connect-computers.md)). Then run this on **each** computer, naming the other one:

```sh
ck setup share-keys --with <paired-computer>
```

Use the paired name or the computer's fingerprint. Both computers keep the keys they already had.

- If the command reports missing vault transfer prerequisites, run the fix commands it prints.
- A transfer waits until the receiving computer runs `share-keys`. If the first computer ran it before there was anything to receive, run it there again.
