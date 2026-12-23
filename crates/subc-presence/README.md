# subc-presence

> [!WARNING]
> **Alpha.** subc-presence is in early development and is not yet released for general use.
> Breaking changes will happen between versions, including changes to its settings,
> stored data and interfaces. Pin an exact version if you depend on it.

An OS-binding leaf crate used by the daemon on macOS, Windows and Linux (the CLI
also shares its Linux policy renderer). It denies unsafe code by default and
enables it only on individual
FFI items. The daemon owns authorization, deadlines, cancellation reasons and
audit; this crate only supplies a blocking prompt and a cross-thread withdraw
handle. An explicit OS authorization is the only approving outcome.

A decline within 1.2 seconds after the system was asked for the prompt is most
likely a Return or Escape meant for another window, so the same prompt is shown
once more and the second answer counts, whatever it is. No second prompt appears
if the caller has withdrawn or has less than two seconds left before the deadline
it passed to `prompt_with_deadline`.

- macOS creates a fresh `LAContext` for every request and evaluates
  `DeviceOwnerAuthentication` (Touch ID or password). Withdrawal sends an
  invalidation command to the context's blocking thread and waits for the reply.
- Windows probes Hello availability and the input desktop **before creating any
  window**. The four-second receive limit also covers stuck COM activation; one
  bounded worker prevents accumulating stalled probe threads. Only Hello
  `Verified` approves. Without Hello, secure-desktop CredUI credentials are checked
  with `LogonUser`, and the resulting SID must match the daemon's current process
  user. Credential buffers are wiped before being discarded. Withdrawal cancels
  the Hello operation and dispatches owner-window destruction to its creating
  thread. The prompt call waits for the actual Hello/CredUI return, not merely a
  cancellation request. If that never returns, the daemon's independent stuck
  timer keeps later requests unavailable and never reuses the prompt slot.
- Linux uses a blocking, pure-Rust system D-Bus client and a fresh polkit check
  for every request. See [Linux setup and verification](#linux-setup-and-verification).
- Other platforms return `UnsupportedPlatform` without publishing a handle.

## Person-present release checks

The checks below need a person at the machine and can't be inferred from unit
tests: approving, cancelling, the password fallback, and withdrawing a prompt
that is on screen. In particular, **Windows
secure-desktop dialog dismissal on owner destruction is unmeasured** until the
interactive check passes; a dialog that remains after withdraw is a failed check.

On macOS, run:

```sh
cargo run -p subc-presence --example ckdev-presence -- 'approve this smoke check'
cargo run -p subc-presence --example ckdev-presence -- 'withdraw this smoke check' 5
```

Use the first command three times: approve, Cancel, then Use Password and approve.
Wait at least two seconds before Cancel; a quicker one shows the prompt again.
Use the second command without responding and verify the window disappears.
Record the machine, OS version/build, date, rendered sentence and printed outcome.
The exact reason sentence is printed before prompting. The example exercises the
provider directly and does **not** emit a daemon audit line; the integrated daemon
check must separately verify an `operator_declined` audit outcome on withdrawal.

On Windows, use the same commands for Hello approve/cancel/withdraw; repeat on a
machine/account without available Hello for CredUI approve/cancel/withdraw.
Record the Windows build and which dialog, if any, failed to disappear. Unit tests
on the existing Windows CI leg include the real, no-window pre-check with a 5 s
deadline; they do not show either authentication dialog.

## Linux setup and verification

Run `ck setup operator-prompt` as the operator. On a terminal it uses interactive
sudo to install only
`/usr/share/polkit-1/actions/io.cortexkit.subc.elevate.u<uid>.policy`, owned by root
with mode 0644. Without a terminal it prints a complete shell recipe, including
the XML, for administrator approval; it changes nothing. Remove the same file
with `ck setup operator-prompt --uninstall`. Missing setup refuses with a distinct
reason and the CLI suggests the setup command. No polkit service restart is needed.

The per-user action names that uid as its owner, allowing the daemon to supply
details. Its three defaults are `auth_self`, **never** `auth_self_keep`: a
retained grant would not bind the next request's text. Before 0.2.7,
`allow_any` and `allow_inactive` were `no`, so nobody could confirm anything over
SSH. The same setup command recognizes such a file and replaces it. An
administrator's separate polkit rules can change these decisions; setup does not
install or alter any rules.

### Whom polkit asks about

polkit decides where a question appears by the process it is asked about.
`prompt_for_program` names the program that the question belongs to, for example
the `ck` that a person typed: by pid and start time for older polkit versions,
and by a pidfd. The caller must have proven that this is the process. Without
such a program, this process names itself, as `prompt` does. polkit then uses the
session of that process, or the account's display session if it has none. A
terminal window on GNOME and a user service both have none. So on a desktop both
reach the same window.

If the program's session can't ask anyone, the question is asked once more about
this process. That happens over SSH on a computer with a desktop, and in a `tmux`
that was started over SSH: without the second question, a command that brings no
terminal agent could no longer reach the desktop's window. It follows only when
polkit answers that nobody was asked. A wrong password, a closed window, a time
limit or an error ends the question. On a server the second question finds nobody
either, and it never lands in a terminal.

### Where the terminal asks

polkit's own `pkttyagent` asks in a terminal. `subc-client-rs` starts it for a
command (`terminal_confirm`). Over SSH, or when the account has no graphical
session, it is registered as the command's agent. Otherwise it is registered with
`--fallback`: polkit then takes the desktop's window if there is one, and the
terminal only if nothing else can ask, as on a desktop without a polkit agent.
`--fallback` can't be used everywhere, because polkit ignores such an agent for a
process without any session.

polkit 0.105 (Ubuntu 22.04) doesn't switch the terminal's echo back on when its
agent is stopped while it waits for a password. The command does that itself
whenever it ends normally. Only after `kill -9` of the command is it left to the
shell there.

### A rule file that is out of date

A rule from before 0.2.7 still works for the desktop's window. So it only counts
as missing setup when the account has no graphical session. Otherwise every
person with a Linux desktop would have to type the administrator password again
for something that already works.

Everything the person needs to see is in `polkit.message`: a fixed
`$(cortexkit.request)` template whose detail value is the complete daemon sentence.
Upstream polkit 126 performs substitution once, appending values without
re-expanding them, so module text containing `$(x)` stays literal. See
[the expansion loop](https://github.com/polkit-org/polkit/blob/126/src/polkitbackend/polkitbackendinteractiveauthority.c#L1990-L2064),
[caller trust](https://github.com/polkit-org/polkit/blob/126/src/polkitbackend/polkitbackendinteractiveauthority.c#L945-L986),
[agent selection](https://github.com/polkit-org/polkit/blob/126/src/polkitbackend/polkitbackendinteractiveauthority.c#L1722-L1787)
and [session lookup](https://github.com/polkit-org/polkit/blob/126/src/polkitbackend/polkitbackendsessionmonitor-systemd.c#L380-L428).

A non-interactive preflight distinguishes a policy denial (no presence) from a
person declining. A challenge proceeds to an interactive check. An authorized
non-interactive probe is an administrator's policy-rule grant, not a person's
approval: the generated `auth_self` policy has no retained grants. It returns
`Outcome::AuthorizedWithoutPrompt`, distinct from the interactive check's
`Outcome::Approved`, so callers can require an interactive confirmation. Linux refuses
an effective-root daemon with a `root_user` provider error before any D-Bus call,
because polkit otherwise authorizes root subjects unconditionally.
Authorization is
the only approving result; no agent, errors, withdrawal and daemon timeouts never
approve. Withdrawal uses the same connection and a unique cancellation id, with
at most five seconds of cancellation attempts at approximately 100 ms intervals;
an unresponsive cancellation call is bounded by that same deadline. A withdrawn
prompt still waits for the check's actual return before the daemon may start
another prompt, and can only decline even after withdrawal stops retrying.

Host-neutral unit tests cover the policy defaults/owner, literal template/detail
split and both result-mapping phases. The root-only `linux_polkit` integration
test drives real polkitd and pkttyagent through a pty: right/wrong passwords, no
agent, withdrawal with an observed agent cancellation, literal `$(x)` text,
missing setup, the rule of earlier versions, and a question about another program
while a second question of the same account stays out of its terminal.
`SUBC_REQUIRE_POLKIT_TEST=1` makes missing prerequisites fail rather than skip;
CI creates a disposable password user and supplies `SUBC_POLKIT_TEST_USER` and
`SUBC_POLKIT_TEST_PASSWORD`. It uses the unmodified policy that setup installs
and removes it on exit. `scripts/checks/linux-terminal-confirm.sh` checks the
whole path on a real computer over SSH.

**CI does not verify graphical dialogs, desktop agent rendering, or real logind
Display-session selection.** A person must separately run the example above on
real GNOME and KDE desktops from the daemon's user-service context. Record the
desktop, polkit/agent versions, exact rendered sentence (including `$(x)`),
approve/cancel outcomes, and withdrawal while the dialog is visible. Do not infer
graphical text visibility or prompt dismissal from the terminal-agent test.
