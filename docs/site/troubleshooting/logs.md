---
title: Where logs are
description: Where to find module and service logs on each platform.
---

The CortexKit service and each module write their own log files. The easiest way to read them is `ck module logs`, which merges every log for one module into a single timeline.

In the full-screen `ck` app, press `l` on a module or on the service-down screen to open its log, then press `w` to show long lines in full or switch back to one row per line.

## Module logs

```sh
ck module logs <id>
```

This shows the newest 200 lines from the module's own log, its plugins, the error output the service captured, and the service's lines about that module. Without an id, `ck module logs` lists every module's log files with their size and the time of the last line. Useful options:

```sh
ck module logs <id> -n 500           # the newest 500 lines
ck module logs <id> --since 30m      # only the last 30 minutes (also 10s, 2h, 1d)
ck module logs <id> --level warn     # warnings and errors only
ck module logs <id> --lane stderr    # one source: module, stderr, daemon, or a harness
```

A harness is the agent program a module's plugin runs inside, such as `opencode`; its lane holds the lines that plugin wrote.

```sh
ck module logs <id> -f               # keep following new lines
```

`-f` keeps following when a new day's file starts, and waits for a log file that doesn't exist yet.

Two more commands help when a module keeps failing:

```sh
ck module stderr <id> -n 50    # the module's recent error output
ck module terminals <id>       # when and how the module's process exited
```

These commands need the CortexKit service to run. When it's down, open the files yourself; [Logs on each platform](#logs-on-each-platform) says where they are.

Each module writes one log file per day. Module log files are kept for 14 days by default.

## Service logs

The service writes its own log, one file per day. It records starts, stops, restarts and health changes for each module. Nothing a module writes goes into the service's log.

The service also keeps a file per module with anything that module printed outside its log, such as a crash message.

`ck daemon triage` shows the last lines of the service's log, even when the service isn't answering. See [Troubleshooting](./index.md#when-the-cortexkit-service-is-down).

## Logs on each platform

| | macOS and Linux | Windows |
| --- | --- | --- |
| Module logs | `~/.local/share/cortexkit/<module>/logs/<module>.<date>.log` | `%LOCALAPPDATA%\cortexkit\<module>\logs\<module>.<date>.log` |
| Service log | `~/.local/share/cortexkit/run/logs/subc.<date>.log` | `%LOCALAPPDATA%\cortexkit\run\logs\subc.<date>.log` |
| A module's captured output | `~/.local/share/cortexkit/run/logs/<module>.stderr.log` | `%LOCALAPPDATA%\cortexkit\run\logs\<module>.stderr.log` |

On macOS and Linux, if `XDG_DATA_HOME` is set, replace `~/.local/share` with its value.

Dates in file names and times in log lines are in UTC, so a file's date can differ from your local date. The files are readable only by your account.

## Reading a log line

Each line is one event:

```text
2026-09-19T07:58:58.970Z INFO  subc.supervise: module reported non-ok health module_id=engram status=Degraded
```

From left to right:

1. the time, in UTC;
2. the level: `TRACE`, `DEBUG`, `INFO`, `WARN` or `ERROR`;
3. which part of which module wrote it, followed by a colon. The first word is the module id, or `subc` for the service;
4. sometimes, a bracketed context such as `[harness=opencode session=…]`;
5. the message;
6. details as `key=value` pairs.

When you look for the cause of a problem, start with `ERROR` and `WARN` lines around the time it happened:

```sh
ck module logs <id> --level warn --since 1h
```

If you send a log to someone, check it first: logs can contain file paths and project names. `ck doctor --issue` prepares a cleaned-up report for you; see [Send a report](./send-a-report.md). `ck doctor --report <file>` saves a private, unsanitized report that includes these module log lines and can contain names of folders and projects.
