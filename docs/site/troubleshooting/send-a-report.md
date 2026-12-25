---
title: Send a report
description: Creating and reviewing a diagnostic report from ck doctor.
---

If `ck doctor` finds a problem you can't fix, you can send a report to the people who maintain the module. `ck doctor --issue` prepares one report per module, removes sensitive details, shows you each report in full, and files it as a public GitHub issue only if you say yes.

For a security problem, don't use `ck doctor --issue`: its reports are public. See [Reporting a security problem](../how-it-works/security-model.md#reporting-a-security-problem).

## ck doctor --issue

```sh
ck doctor --issue
```

Run it in a terminal; it asks you questions as it goes.

1. `ck doctor` runs its normal quick checks.
2. For each module whose own check found something, it asks for an issue title (required) and a description (optional):

   ```text
   broca: Issue title (required):
   Issue description (optional):
   ```

3. It builds the report, removes sensitive details, and saves it on your computer.
4. It checks that the module's GitHub repository is public. A report for a repository that isn't public stays on your computer.
5. It prints the title and the complete report, then asks:

   ```text
   File this report as a public issue in github.com/<owner>/<repository>? [y/N]
   ```

   Read the report before you answer. Nothing is filed unless you type `y`.

6. If you agree and the GitHub CLI (`gh`) is installed and logged in, it creates the issue and prints its link. Otherwise it prints a link that opens a new issue in your browser, and the path of the saved report, so you can paste the report into the issue yourself.

At the end, `ck doctor` prints its usual report, and then one line per module with what happened and where the report was saved, for example:

```text
broca: declined [<path to the saved report>]
```

The possible results include `filed <link>`, `url_printed` (you got a link to file it yourself), `declined`, `not_public` (the repository isn't public, so the report stayed local) and `saved_only` (there was no terminal to ask you). If no module found anything to report, it prints `No module findings to file.`

Without a terminal, `ck doctor --issue` only saves the reports. On Windows, answer the questions in a console window.

`--issue` can't be combined with `--fix`, `--full`, `--json`, `--agent` or `--subc`.

## What a report contains

Each report is about one module and is limited to 64 KiB. It contains:

- which module it is about,
- the title and description you typed,
- what the module's own check found, and
- recent lines from that module's log.

Sensitive details are removed before the report is saved, but no automatic cleaning is perfect. Before you confirm, read the whole report on screen and look for anything you don't want to make public, such as names of private projects, folder names or account names. If you see something, answer `n`, and edit the saved report before you file it by hand.

Saved reports are readable only by your account. They are kept in:

| Platform | Folder |
| --- | --- |
| macOS and Linux | `~/.local/share/cortexkit/doctor/reports/` |
| Windows | `%LOCALAPPDATA%\cortexkit\doctor\reports\` |

## A private report

`ck doctor --report <file>` saves a different kind of report: the full `ck doctor` result with recent log lines. Sensitive details are not removed. While the service is running it holds both each module's captured error output and the end of each module's own log files, in `log_tails` (`source` is `stderr_tail` or `log_file`).

This file holds log lines of the modules, which can contain names of folders and projects, file paths, and other private details. Do not post it publicly. It is for your own use, or to share privately after you have read it, for example with [help@cortexkit.io](mailto:help@cortexkit.io).

Each module gets at most 20 lines and 8,000 bytes of text from its own log files. If a log file is very large, slow or unreadable, the report says so for that module and doesn't wait for it.

If the file exists already, `ck doctor` keeps it and saves the report under a name with a number, such as `ck-report-1.json`. It doesn't save a report in CortexKit's own folders. Only your account can read the file.

```sh
ck doctor --report ~/ck-report.json
```
