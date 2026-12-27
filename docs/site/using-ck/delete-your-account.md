---
title: Delete your account
description: How to delete your CortexKit account, how to change your mind, and what stays on your computers.
---

You need a CortexKit account only to connect several computers or a phone, and for a backup in the cloud. You can delete it in three places:

- in any browser, at [account.cortexkit.io/delete](https://account.cortexkit.io/delete)
- in a terminal on a computer that is signed in, with `ck account delete`
- in Alfonso on your computer, under *Computers*, *Delete account…*

You sign in once more, so that nobody else can do it.

If you have chats that are only in the cloud backup, bring them back to a computer first. They can't be brought back later.

## You have 48 hours to change your mind

If your account has or had a computer or a phone, nothing is deleted for 48 hours. Your devices show a notice, and you get an email. To keep the account, use the link in the email, one of the places above, or `ck account delete --cancel` on a computer that is signed in.

An account that never had a device is deleted at once.

## What goes away, and what stays

After the 48 hours, your sign-ins, devices, cloud backups and connections are deleted from our servers for good. We keep billing records for 13 months.

What's on your computers stays there, and CortexKit goes on working on each of them by itself. Your computers and phones no longer reach each other. To clear the old sign-in from a computer, run `ck account forget` on it, or sign in with another account.
