---
title: Trust an app
description: Trusting and managing app builds with ck.
---

The CortexKit service lets only a trusted desktop app act for you. Use `ck app trust` for development builds on macOS, Windows, and Linux. A supported release does not need manual approval.

## When an app needs trust

When the desktop app connects, the service checks which build it is.

- A **released build**, version 0.2.1 or newer, is recognized by its Apple signature on macOS. On Windows and Linux, the service opens the app itself and checks the program against the signed release list. Open it from the menu or with `ck app open alfonso-desktop`. The service doesn't recognize an app that you start from its program file.
- A **development build** is not recognized until you trust it. On macOS, reconnect the app after approving it. On Windows and Linux, start it with `ck app open alfonso-desktop`; starting the executable directly does not grant the mark.

Trust belongs to one exact build, identified by its code hash on macOS or its SHA-256 checksum on Windows and Linux. When you rebuild the app, trust the new build again. Putting a different build at the same path doesn't carry the trust over.

On Linux, CortexKit can recognize the app only with Linux 5.9 or newer, and only when other programs aren't allowed to change a running one (`kernel.yama.ptrace_scope` is 1 or higher). `ck doctor` tells you if one of these is missing. To turn the setting on, run `ck setup operator-prompt`.

## ck app trust

On macOS, give the path to the app bundle:

```sh
ck app trust /path/to/YourBuild.app
```

The service first checks the bundle. It must be signed (an ad-hoc signature is fine), use the hardened runtime, and have a sealed bundle. It refuses a build with entitlements that weaken that protection: `get-task-allow`, `disable-library-validation`, or `allow-dyld-environment-variables`, even when they're set to false.

Then macOS asks you to verify it's you, with Touch ID or your password. The prompt shows the app's path, the program asking, the version, and the build time. It ends with `Only approve a build you just built or installed`. Check the details before you approve.

On Windows, give the path to `Alfonso.exe` (not the launcher); on Linux, give the path to the desktop executable. Windows Hello or polkit asks you to verify it's you. The prompt names the path, the requesting program, the executable's size, and any available version and build time. It ends with `Only approve a build you just built or installed`.

To see the start of the code hash or checksum in the prompt too, turn on [Show technical details in questions](../how-it-works/approvals.md#show-technical-details).

Verify it's you is there because a trusted app can act for you: it can show approval requests and change settings. It checks that you, at this computer, chose to trust the build. [Approvals and prompts](../how-it-works/approvals.md) explains these prompts.

When it works, `ck` prints `Trusted development build:` and the build's details. If you trust a build that's already trusted, `ck` shows the existing entry and doesn't ask again.

## List and remove trusted builds

To list the trusted builds:

```sh
ck app trusted
```

On macOS each line shows the build's cdhash, identifier, version, build time, and when you trusted it. On Windows and Linux it shows the checksum, path, version when available, and when you trusted it. If there are none, it prints `No trusted development builds.`

To remove one on macOS, give its full cdhash from that list:

```sh
ck app untrust <cdhash>
```

On Windows and Linux, use the same command with an unambiguous checksum prefix or the executable path. The app loses its mark at the next revalidation, even if it is still running. Removing trust does not prompt.

Add `--json` to any `ck app` command to get the service's reply as JSON.
