---
title: Check the stack
description: Health checks, diagnostics, and logs for CortexKit.
---

The stack is the CortexKit service and the modules it runs. Use `ck health` for a quick look, `ck doctor` when something is wrong, and `ck module logs` to see what a module did.

## ck health

```sh
ck health
```

This prints one line per module: the module's ID, its status, and a short summary. The status is one of:

| Status | Meaning |
| --- | --- |
| `ok` | The module is running and answering. |
| `degraded` | The module is running, but part of it isn't working. The summary says what. |
| `unhealthy` | The module failed or stopped answering. |
| `unknown` | The service has no answer from the module yet, for example right after it starts. |
| `stopped` | The module isn't running. The summary says why. |

To check one module now, with its main figures, name it:

```sh
ck health <module-id>
```

Add `--verbose` to see every figure the module reports.

If your vault has a password and is locked since the computer started, a line above the list says so. Other modules wait for it. Run `ck auth unlock` and enter the password.

If you see `no supervised modules`, the service runs no modules yet; run `ck setup` to install them.

`ck health` needs the service to be running. To see whether the service and its modules are running even when it is down, run:

```sh
ck stack status
```

It prints the state of the service manager, the service's process and version, and one line per module. Below the modules, it says whether CortexKit is running and, if it isn't, when it starts again. If a setup left something unfinished, that stands at the end, with the command for it.

## ck doctor

```sh
ck doctor
```

`ck doctor` checks the CortexKit service, the modules, and the programs they need. It works even when the service is down. It asks `cortexkit.io` once whether it can be reached.

Its report has two parts. If something is wrong, it starts with a count such as `1 thing needs attention`, followed by one line per problem, each starting with `!`. Then comes `Fine`, a summary of everything that passed. [What ck doctor findings mean](../troubleshooting/doctor-findings.md) explains the findings.

`ck doctor` exits with `0` when it finds no errors and `1` when it finds at least one. A warning appears under "needs attention" but doesn't change the exit code.

Useful options:

| Option | What it does |
| --- | --- |
| `--verbose` | Show every note, including the ones that passed. |
| `--full` | Also run deeper checks, one module at a time. This can take a long time: up to 30 minutes for each module. |
| `--fix` | Offer to fix what it found. It asks before each fix. |
| `--report <file>` | Save a private, unsanitized report with module log lines for yourself. It holds log lines of the modules, which can contain names of folders and projects, so don't post it publicly. |
| `--issue` | Save cleaned-up reports and ask before filing them. See [Send a report](../troubleshooting/send-a-report.md). |

The [`ck doctor` reference](https://docs.cortexkit.io/using-ck/reference/doctor) lists every option.

## Read logs

To see which log files there are, how large they are and when something was last written to them, run:

```sh
ck module logs
```

To see one module's logs, name it. These options narrow the output:

```sh
ck module logs <module-id> -n 50
ck module logs <module-id> --since 10m
ck module logs <module-id> --level warn
ck module logs <module-id> -f
```

`-n` sets how many of the newest lines to show (200 by default). `--since` shows lines newer than a duration such as `10m` or `2h`. `--level` shows that level and anything more severe. `-f` keeps following new lines until you press Ctrl-C.

[Where logs are](../troubleshooting/logs.md) shows where the log files are on each system.
