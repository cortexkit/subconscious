---
title: Add the desktop app
description: Using the CortexKit desktop app with the daemon on your computer.
---

The CortexKit desktop app is a window onto the CortexKit running on your computer. It connects to the local daemon, so install CortexKit and run [first-time setup](./first-setup.md) before you use it.

## How the daemon recognizes the app

When the app connects, the daemon checks which build it is:

- A released build is recognized by its signature. It needs nothing more from you.
- A development build, one you built yourself, must be trusted first on macOS. Until then the daemon refuses its connection with a message that the build is not trusted. See [Trust an app](../using-ck/trust-an-app.md).

## Approvals in the app

The app shows your chats and the approval requests from your modules, and lets you change settings. When you approve something in the app, your computer first asks you to verify it's you, for example with Touch ID or your password on a Mac. [Approvals and prompts](../how-it-works/approvals.md) explains why.

You can do the same work from the terminal. Type `ck` on its own to open the full-screen terminal view, or see [Using ck](../using-ck/index.md).

## Updates

To update CortexKit (the daemon, the modules, and `ck`), run `ck upgrade`. See [Updates and undo](../how-it-works/updates.md).
