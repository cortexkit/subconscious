# Changelog

## 0.2.20

- Windows: after a "Verify it's you" question ran out or was answered on another device, CortexKit can ask the next one. Before, it asked nothing more until somebody closed the old window.

## 0.2.19

- Linux without a desktop: the question in the terminal says how to say no, with Ctrl-C.

## 0.2.18

- Windows and Linux: a question that a caller wrote to go on behind the words of macOS begins with a capital letter.

## 0.2.17

- Read the display languages on macOS and Windows. Preserve the wording of a macOS reason already written for the system’s sentence.

## 0.2.16

- Windows: the question takes the keyboard when it opens. It stood in front of the other windows, but what a person typed for it went to the program they had used before, for example their PIN into a chat.

## 0.2.15

- Linux: a wrong password is no longer reported as a "No". If polkit doesn't say that the person closed the question, the outcome is `ProviderErrorWithReason` with the new reason `NOT_AUTHENTICATED` (`not_authenticated`). A question that ends like that within 1.2 seconds is still asked once more.

## 0.2.14

- Windows: the CortexKit service could end by itself at the second or a later "Verify it's you". It asked Windows each time anew whether Windows Hello is set up, and Windows could take the library for that out of the program between two questions.

## 0.2.13

- Windows: a question without a window of its own opens in the middle of the screen that is in use, and stays in front of other windows. It opened in the upper left corner, and the next click elsewhere could cover it for good, because it isn't in the taskbar.

## 0.2.12

- macOS writes "<program> is trying to " in front of a question and a period behind it. A question that begins with a capital letter now reads on from there ("Subconscious is trying to update …"), and its own closing period or question mark is left out. A question in small letters, like that of a module, keeps every word. Linux and Windows show the question as a sentence of its own, unchanged.
- Windows: on a newer Windows (seen with 10.0.26300) every password counted as a "no", also the right one. That Windows no longer hands out the password that its own screen protects, so the protected one now goes to the sign-in as it is. An account without a password is recognised there, too: Windows is asked about a sign-in with an empty password, and only after it has answered that the account may not sign in this way.

## 0.2.11

- Linux: `readiness()` waits a second at most for each answer of the system bus. On a computer whose bus hangs, it never came back.

## 0.2.10

- Red Hat and Fedora: `readiness()` notices an account without a password. `passwd -S` tells an ordinary account nothing there, so the desktop's accounts service is asked instead. Where that is missing, too, the new `password_is_unknown()` says that nobody could tell.

## 0.2.9

- New feature `test-support` for programs built for tests: every question is answered `NoPresence` and nothing appears on the screen, unless `SUBC_TEST_REAL_PROMPT=1` is set. The person at the computer never sees a test's question. Without the feature nothing changes.

## 0.2.8

- Windows: without Windows Hello, an account that has no password could never confirm anything, and it looked like a "no". When the person types nothing and Windows answers that such an account can't sign in this way, the outcome is now `ProviderErrorWithReason` with the new `ACCOUNT_WITHOUT_PASSWORD` (`account_without_password`). A wrong or empty password on an account that has one stays `Declined`.

## 0.2.7

- Linux: the installed rule now asks for the account's own password also over SSH, not only at the computer's own screen. An account with the old rule gets the new one from `ck setup operator-prompt`. Until then, a refusal away from the screen says that setup is needed.
- Linux: new `prompt_for_program`. A question can belong to a program, and then it appears where that program runs: in the desktop's window or in the terminal of the command. If that program's session can't ask anyone, the question is asked as before.
- Linux: control characters, invisible characters and runs of blanks in a request can no longer steer a terminal or push text onto a line of its own.
- New `readiness`: whether this account could be asked now, or what is missing. Nobody is asked for it.

## 0.2.6

- A Return or Escape meant for another window no longer counts as "declined". When the "Verify it's you" prompt is declined within 1.2 seconds, the same prompt is shown once more, and that answer counts. This holds for every caller on every system. No second prompt appears after the caller withdraws.
- New `prompt_with_deadline`: a caller that withdraws at a fixed time passes that time, and no second prompt appears when less than two seconds are left.
- Depends on `tracing` for one debug line when a prompt is shown again.

## 0.2.5

- Name the check "Verify it's you": the Windows credential and Windows Hello prompts are titled "Verify it's you", and the Linux polkit policy's message reads "Verify it's you to approve a CortexKit request." Existing Linux installs keep the old policy text until `ck setup operator-prompt` is run again.

## 0.2.4

- Title the Windows credential prompt "CortexKit confirmation".

## 0.2.3

- Use the fixed Linux system D-Bus socket for polkit authorization.
- Split domain-qualified Windows credentials and pass a null domain for UPN logins.

## 0.2.2

- Let callers associate the Windows Hello and credential prompts with an app
  window while retaining the hidden owner window for existing callers. Doctor
  apps can pass their window handle to `ck doctor` with `--parent-window`.

## 0.2.1

- Report non-interactive polkit authorization separately as
  `Outcome::AuthorizedWithoutPrompt`. Callers that require a person's presence,
  such as configuration stamping and approval, must accept only interactive
  `Approved`; callers preserving policy-authorized legacy operations can
  explicitly accept the new outcome. `Outcome` remains non-exhaustive, so
  existing wildcard matches remain source-compatible.

## 0.2.0

- Add one-shot Linux polkit authentication with literal per-request text, per-user policy rendering, and same-connection withdrawal. Distinguish missing setup and lack of a usable authentication challenge from a person's decline.
- Make `Outcome` non-exhaustive and add setup/provider-error reasons. This is a breaking release rather than a 0.1 patch so older daemons with exhaustive matches cannot resolve an incompatible enum through their existing caret requirements. Callers must refuse unknown outcomes.
- Refuse effective-root Linux daemons before contacting polkit, which otherwise authorizes root subjects without authentication. Bound withdrawal, including each cancellation call, to five seconds while retaining the prompt's withdrawn state until its eventual reply.

## 0.1.3

- Test only: the Windows pre-check test still requires the first check to return within 5 s, but asks for a real answer from the operating system only after any slow first start of Windows Hello's COM (Component Object Model) server has finished, since that start can outlast the 4 s wait on a busy machine.

## 0.1.2

- Treat a locked or non-interactive Mac as having no one present, and retain the LocalAuthentication error domain and code so the daemon can log why the prompt failed.

## 0.1.1

- Use the sample prompt “approve a request from module: write (requested by a local program)” in the unsupported-platform unit test so its input matches the sentence format constructed by subc-daemon.
