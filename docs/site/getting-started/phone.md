---
title: Add a phone
description: Pairing a phone, using it with CortexKit, and removing it.
---

Pairing connects the CortexKit app on your phone to one of your computers. Pairing is handled by [Connected Devices](https://docs.cortexkit.io/modules/callosum), so that module must be installed on the computer. A plain `ck setup` installs it.

## Pair the phone

You pair from the computer's terminal view and the phone app at the same time.

1. On the computer, open a terminal and type `ck` on its own. The full-screen view opens.
2. Press `6` to open the **Devices** tab.
3. Press `a` (**Add a phone**). The computer shows a QR code and the access group the phone will get, under **Access**. If the computer has a group named `phone`, it's chosen for you. To pick another group, press `tab`.
4. On the phone, open CortexKit, tap **Add a computer**, and scan the code.
5. The phone shows four words. On the computer, type them and press Enter (**Pair**).
6. The computer shows `Waiting for you to verify it's you on this computer`. Verify it's you there, for example with Touch ID or your password.

When it works, the computer shows that the phone `is paired.` and which access group it has. Press Enter to close.

If the words don't match, the code closes and you see `The words didn't match`. Press Enter for a new code and start again from step 4. A code also expires if you wait too long.

If you see `This computer has no access groups`, the computer has no group to give the phone yet. See the next section.

You can also start pairing from the command line:

```sh
ck callosum pair --qr --class phone --expose-profile <group>
```

## What the phone can do

The phone can use only the tools and operations in its access group. A new installation starts with empty groups, so a newly paired phone can't do anything until you add access.

To see what paired devices can use:

```sh
ck callosum expose show
```

To let a group use a tool or an operation from a module:

```sh
ck callosum expose add --profile <group> --module <module> --tool <tool>
ck callosum expose add --profile <group> --module <module> --operation <operation>
```

To move a paired phone to another group:

```sh
ck callosum peer set-profile --peer <name> --profile <group>
```

Giving a device more access asks for your approval. See [Connected Devices](https://docs.cortexkit.io/modules/callosum) for more about access groups. [The message bus and connected computers](../how-it-works/message-bus.md#phones-and-apps) explains how phones connect.

## Remove a phone

The Devices tab in the terminal view can't remove a phone. Its `x` (forget) key works only for computers.

To see the devices this computer knows about, run:

```sh
ck callosum roster list
```

For the commands that remove a device, see [Connected Devices](https://docs.cortexkit.io/modules/callosum).
