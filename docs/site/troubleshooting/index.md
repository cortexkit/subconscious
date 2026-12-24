---
title: Troubleshooting
description: Where to start when CortexKit is not working.
---

When something in CortexKit isn't working, start with `ck doctor`. It checks the installation, the background service, the CortexKit service and each module, and tells you what to run next. It works even when the service is down.

## Start with ck doctor

```sh
ck doctor
```

The report has two parts. Under "things need attention", each line starting with `!` is a problem, often followed by the command that deals with it:

```text
1 thing needs attention
  ! The CortexKit service isn't running.
      Run: ck stack start
```

Under "Fine", it sums up what is working: whether the service is running, how many modules are running, and how many notes each module's own check left.

Run the command it suggests, then run `ck doctor` again. For what each finding means and how `ck doctor` can fix some problems for you, see [What ck doctor findings mean](./doctor-findings.md).

More detail:

```sh
ck doctor --verbose          # every note, in full sentences
ck doctor --full             # deep checks, one module at a time
ck doctor --report <file>    # save a private report with module log lines (can name folders and projects)
```

If you can't solve the problem yourself, see [Send a report](./send-a-report.md).

## When the CortexKit service is down

If `ck` commands say they can't reach the CortexKit service, check the background service:

```sh
ck stack status
```

It reports the state of the stack even when the service is offline. To start everything again:

```sh
ck stack start
```

It asks before it acts, then waits up to two minutes for the service and its modules to become healthy.

If the service is running but doesn't answer, look at what it left behind:

```sh
ck daemon triage
```

`ck daemon triage` reads only the service's working folder; it never contacts the service. It tells you whether the service looks alive, down or unclear, which connection files it found, whether its process is still there, and the last lines of its log.

A service that runs but doesn't answer may be waiting for you. Check whether your system is showing an approval prompt. See [Approvals and prompts](../how-it-works/approvals.md).

If the stack still won't start, restart the service through your system's service manager:

```sh
# macOS
launchctl kickstart -k "gui/$(id -u)/cortexkit.subc"

# Linux
systemctl --user restart cortexkit-subc.service
```

On Windows, in PowerShell:

```powershell
schtasks /End /TN "\CortexKit\subc-daemon"
schtasks /Run /TN "\CortexKit\subc-daemon"
```

If another account on this computer set CortexKit up before you, that task is theirs. Yours is named `\CortexKit\subc-daemon-` followed by your account's SID, which `whoami /user` prints. `ck stack restart` always restarts your own.

If a CortexKit program is missing, `ck doctor` tells you to run `ck setup`, which puts it back. To see why the service stopped, read its log; see [Where logs are](./logs.md).

## Known limits

**Antivirus programs and company networks that inspect encrypted connections.** Some antivirus programs, and many companies, open every encrypted connection and close it again with a certificate of their own. CortexKit accepts that when the certificate is on your computer's own list, as your browser does. Whoever runs the inspection can then read what CortexKit sends to the internet, including sign-in tokens and what you ask an AI provider. `ck setup` and `ck doctor` tell you when they notice an inspection.

If they say that the certificate can't be found on your computer's list, ask the administrator to add it there. It must be on the list of the system itself: a certificate that only your browser or a variable such as `CURL_CA_BUNDLE` knows isn't enough. You can also exclude CortexKit's programs from the inspection (often called "HTTPS scanning" or "encrypted connections scanning"). They are in `~/.local/share/cortexkit/bin` on macOS and Linux, and in `%LOCALAPPDATA%\cortexkit\bin` on Windows.

**A proxy set only in your system's settings.** CortexKit doesn't use it yet, so a computer that reaches the internet only through such a proxy can't run it.

**Linux before 6.5.** When the CortexKit service updates itself there, its modules start again instead of going on without a pause. On newer kernels they keep running.

## Ask a person

If nothing here helps, write to [help@cortexkit.io](mailto:help@cortexkit.io). Say which system your computer runs, what you did, and what you saw, word for word if you can. You don't need an account for it.

If you're fine with a public answer, you can also [open an issue on GitHub](./send-a-report.md).
