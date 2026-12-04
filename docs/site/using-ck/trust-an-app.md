---
title: Trust an app
description: Trusting and managing app builds with ck.
---

The daemon lets only a trusted desktop app act for you. `ck app` trusts a development build of the CortexKit desktop app on macOS. It's for builds you made yourself; a released build doesn't need it.

## When an app needs trust

When the desktop app connects, the daemon checks which build it is.

- A **released build** is recognized by its signature. You don't need to do anything.
- A **development build**, one you built yourself, is refused until you trust it. The app's connection fails with a message that the build is not trusted. Trust the build, then reconnect the app.

Trust belongs to one exact build, identified by its code hash, not by its path. When you rebuild the app, trust the new build again. Putting a different build at the same path doesn't carry the trust over.

The `ck app` commands work on macOS only.

## ck app trust

Give the path to the app bundle:

```sh
ck app trust /path/to/YourBuild.app
```

The daemon first checks the bundle. It must be signed (an ad-hoc signature is fine), use the hardened runtime, and have a sealed bundle. It refuses a build with entitlements that weaken that protection: `get-task-allow`, `disable-library-validation`, or `allow-dyld-environment-variables`, even when they're set to false.

Then macOS asks for Touch ID or your password. The prompt shows the app's path, the program asking, the version, the build time, and the start of the build's code hash. It says `Only approve a build you just built or installed.` Check the details before you approve.

The prompt is there because a trusted app can act for you: it can show approval requests and change settings. Asking for Touch ID or your password proves that you, at this computer, chose to trust this build, and not a program running in your name. [Approvals and prompts](../how-it-works/approvals.md) explains these prompts.

When it works, `ck` prints `Trusted development build:` and the build's details. If you trust a build that's already trusted, `ck` shows the existing entry and doesn't ask again.

## List and remove trusted builds

To list the trusted builds:

```sh
ck app trusted
```

Each line shows the build's code hash (cdhash), its identifier, its version, when it was built, and when you trusted it. If there are none, it prints `No trusted development builds.`

To remove one, give its code hash from that list:

```sh
ck app untrust <cdhash>
```

It prints `Untrusted <cdhash>.` If no trusted build has that hash, it prints `No trusted build matched <cdhash>.` Removing trust doesn't ask for Touch ID.

Add `--json` to any `ck app` command to get the daemon's reply as JSON.
