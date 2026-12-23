---
title: Add a phone
description: Pairing a phone with your computer, what it can do, and how to remove it.
---

The Alfonso app on your phone shows the Fonsos that run on your computers. You read and write their chats, answer their questions, approve what they ask for, and get a notification when one needs you. Nothing runs on the phone itself: it talks to your computers over end-to-end encrypted links, through [Connected Devices](https://docs.cortexkit.io/modules/callosum). A plain `ck setup` installs that module.

The phone apps come a little later than the first release of CortexKit for computers.

## Before you start

- The computer must be signed in to your CortexKit account. If you haven't done that yet, run `ck account login --pair` there.
- On the phone, open Alfonso and sign in **the same way you did on the computer**. Another way of signing in can create a second account, and the phone then doesn't find your computers.
- Phone and computer must be on the same network while you scan. Afterwards the phone also works from anywhere.

If your account requires new devices to be approved, the phone shows a 12-digit code and waits. Approve it on a device you already use: type the code there, never read it from anywhere but the new phone.

## Pair the phone

1. On the computer, open a terminal and run:

   ```sh
   ck callosum pair --qr
   ```

   It shows a QR code that works for five minutes.
2. On the phone, tap **Scan or paste its pairing code** and scan it. Without a camera, copy the text that starts with `ckpair:` from the terminal and paste it.
3. The phone shows four words. Type them on the computer.
4. The computer asks you to verify it's you, for example with a fingerprint or your password.
5. On the phone, tap **Yes, it accepted them**.

The Fonsos of that computer appear on the phone's home screen.

If the computer never asks for the words, the phone reached some other computer: cancel, and don't add it. If the words didn't match or the code ran out, run the command again.

To add another computer later, open the menu on the phone, then **Computers**, then **Scan or paste a pairing code**.

## What the phone can do

A phone that proved it runs the genuine app gets the actions that your modules offer to phones. There's nothing to switch on for each one.

- **To see them**, open **Computers** on the phone, choose the computer, and tap **What this phone may use**.
- **To switch one off**, use Alfonso or `ck` on the computer. A phone can't change what it may do itself.

Some approvals count only after you've verified it's you on the phone, with its fingerprint or face check or its passcode. The approval is then signed by a key that never leaves the phone.

## Notifications

The phone asks whether it may notify you. If you allow it, your Fonsos' questions, approvals and messages arrive as notifications. They're sealed for your phone before they leave your computer, so neither the CortexKit cloud nor Apple or Google can read them.

## Remove a phone

- **From one computer:** run `ck callosum unpair <phone>` there. It takes the phone's name or its fingerprint.
- **From the phone:** open **Computers**, choose the computer, and tap **Remove from this phone**.
- **From your account:** in Alfonso on the phone, open **Settings** and tap **Remove this phone**.
- **A phone you lost:** remove it from your account on a computer. See [Remove a device](https://docs.cortexkit.io/modules/callosum#remove-a-device). Its links close, and it's refused from then on.

## If it doesn't work

- **The phone can't connect while pairing:** check that both are on the same network, and that the computer's firewall allows CortexKit.
- **The phone shows no computers under your account:** it's probably signed in to another account. Sign in the way you did on the computer.
- **"The computer isn't answering":** it's asleep, switched off or offline. The phone keeps what it showed last, and your messages wait and go out by themselves.
- **An approval says this phone can't prove the app:** run `ck callosum pair --qr --attest <fingerprint>` on the computer and scan the code. The phone shows the whole command.
