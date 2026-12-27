---
title: A new Mac or a copied computer
description: What CortexKit does after Migration Assistant or a clone, and how to choose which computer counts.
---

Migration Assistant copies CortexKit with everything in it. So does a clone of a virtual computer. Two computers that take themselves for the same one harm each other: sign-ins end, and messages can get lost. So CortexKit runs nothing on the copy until you have said which computer counts.

This works from core 0.25.55 on, and only if CortexKit ran on the old computer in that version at least once before you made the copy. If it's older there, run `ck upgrade` on the old computer first. If you have already copied an older version, see [Known limits](../troubleshooting/known-limits.md#more-than-one-computer).

## On the copy

Every `ck` command says in its first line that this CortexKit was copied. No Fonso works, no automation runs, and no sign-in is renewed. The old computer goes on as before. There is no hurry.

`ck machine` shows what you can do.

### This computer replaces the old one

For a new Mac, this is what you want:

```sh
ck machine replaces-old
```

1. It asks whether it's you.
2. It checks that your saved keys open here. The key of the vault stays in the old Mac's keychain unless the keychain was copied, too. If the keys don't open, it asks for your recovery key or for the vault's password.
3. It starts CortexKit's parts.

If it was cut off, run it again. To take back a choice that isn't finished, run `ck machine undecide`.

**Don't use CortexKit on the old computer again after that.** The two would harm each other. If you want to go back to the old one, run `ck machine use-again` there.

### You want to keep both

That comes with a later version. Until then, leave the copy as it is: nothing runs there, and you can uninstall CortexKit on it with `ck setup --uninstall`.
