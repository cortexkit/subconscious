---
title: Troubleshooting
description: Where to start when CortexKit is not working.
---

When something in CortexKit isn't working, start with `ck doctor`. It checks the installation, the background service, the daemon and each module, and tells you what to run next. It works even when the daemon is down.

## Start with ck doctor

```sh
ck doctor
```

The report has two parts. Under "things need attention", each line starting with `!` is a problem, often followed by the command that deals with it:

```text
1 thing needs attention
  ! The daemon isn't running.
      Run: ck stack start
```

Under "Fine", it sums up what is working: whether the daemon is running, how many modules are running, and how many notes each module's own check left.

Run the command it suggests, then run `ck doctor` again. For what each finding means and how `ck doctor` can fix some problems for you, see [What ck doctor findings mean](./doctor-findings.md).

More detail:

```sh
ck doctor --verbose          # every note, in full sentences
ck doctor --full             # deep checks, one module at a time
ck doctor --report <file>    # save a private report with module log lines (can name folders and projects)
```

If you can't solve the problem yourself, see [Send a report](./send-a-report.md).

## When the daemon is down

If `ck` commands say they can't reach the daemon, check the background service:

```sh
ck stack status
```

It reports the state of the stack even when the daemon is offline. To start everything again:

```sh
ck stack start
```

It asks before it acts, then waits up to two minutes for the daemon and its modules to become healthy.

If the daemon is running but doesn't answer, look at what it left behind:

```sh
ck daemon triage
```

`ck daemon triage` reads only the daemon's working folder; it never contacts the daemon. It tells you whether the daemon looks alive, down or unclear, which connection files it found, whether the daemon process is still there, and the last lines of its log.

A daemon that runs but doesn't answer may be waiting for you. Check whether your system is showing an approval prompt. See [Approvals and prompts](../how-it-works/approvals.md).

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

If a CortexKit program is missing, `ck doctor` tells you to run `ck setup`, which puts it back. To see why the daemon stopped, read its log; see [Where logs are](./logs.md).
