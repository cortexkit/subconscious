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

The vault's data is protected by a master key. By default, the vault keeps that key in your operating system's key store. On Linux this is the Secret Service. If no key store is available, setup stops with a hint that shows the commands to use a key file instead, with `ck setup claustrum --key-path <file>`. Run the commands it prints.

Setup makes the key file readable only by you. The vault refuses a key file inside its own data folder.

## Who may read what

A module never gets the whole vault. It asks for a credential, and the vault decides whether to hand it out.

When settings approval is switched on (see [Settings and how they are approved](./settings.md#changes-that-need-approval)), the service also tells the vault which credentials each module's approved settings name, so the vault knows which credentials you approved for that module.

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
