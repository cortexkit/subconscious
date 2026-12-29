---
title: A new Mac or a copied computer
description: What CortexKit does after Migration Assistant or on a copied computer, and how to choose which computer counts.
---

Migration Assistant copies CortexKit with everything in it. So does a copy of your home folder on another computer. Two computers that take themselves for the same one harm each other: sign-ins end, and messages can get lost. So CortexKit runs nothing on the copy until you have said which computer counts.

This works from core 0.25.55 on, and only if CortexKit ran on the old computer in that version at least once before you made the copy. If it's older there, run `ck upgrade` on the old computer first. If you have already copied an older version, see [Known limits](../troubleshooting/known-limits.md#more-than-one-computer).

### Clones of a virtual computer

CortexKit knows a computer by the ID that its system has. A clone of a virtual Linux or Windows computer has the same ID as the original, so CortexKit can't tell the two apart and runs on both. Give the clone an ID of its own before you connect it to the network:

- **Linux:** run these commands, then restart the clone:

  ```sh
  sudo rm /etc/machine-id
  sudo systemd-machine-id-setup
  ```

- **Windows:** prepare the original with Microsoft's `sysprep /generalize` before you clone it.

After that, CortexKit asks on the clone which computer counts, as below.

## On the copy

Every `ck` command says in its first line that this CortexKit was copied. No Fonso works, no automation runs, and no sign-in is renewed. The old computer goes on as before. There is no hurry.

Alfonso doesn't say it yet: its window stays empty. So open a terminal.

`ck machine` shows what you can do.

### This computer replaces the old one

For a new Mac, this is what you want:

```sh
ck machine replaces-old
```

1. It asks whether it's you.
2. It checks that your saved keys open here. The key of the vault stays in the old Mac's keychain unless the keychain was copied, too. If the keys don't open, it asks for your recovery key or for the vault's password. On a Linux computer that signs you in without a password, unlock the login keyring first.
3. It starts CortexKit's parts.

The second step needs Credential Vault 0.8.1 or later. If the command ends with "Update CortexKit first", run `ck upgrade` and then the command again. See [Known limits](../troubleshooting/known-limits.md#more-than-one-computer).

If you ran `ck upgrade` on the copy with a core older than 0.25.59, it ends with an error about Local MCP Servers, and two parts stay stopped after your choice: the command waits two minutes and then names them as unhealthy. The choice counts all the same. Start the two once:

```sh
ck module start mcp-stdio-adapter
ck module start cerebellum
```

If it was cut off, run it again. To take back a choice that isn't finished, run `ck machine undecide`.

**Don't use CortexKit on the old computer again after that.** The two would harm each other.

The way back isn't finished yet. `ck machine use-again` on the old computer lets CortexKit run there again, but a Fonso there may refuse your messages. So keep the old computer as it is until the new one works as you want, and [report it](../troubleshooting/send-a-report.md) if you have to go back.

If the command then says that one step is left, run `ck account login --pair` there. Until you have signed in, the other computer goes on. Then it stops, and the rest of CortexKit starts here. If you change your mind before that, run `ck machine undecide`: the other computer stays the one that counts.

### You want to keep both

That comes with a later version. Until then, leave the copy as it is: nothing runs there, and you can uninstall CortexKit on it with `ck setup --uninstall`.
