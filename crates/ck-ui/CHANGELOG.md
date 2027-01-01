# Changelog

## 0.9.72

- The page that chooses the vault's password says what waits while the vault is locked, in words that fit everybody: what needs your sign-ins or keys.

## 0.9.71

- The setup screen has a page that changes while it is open. It shows the code that adds a computer, as a picture for a phone and as digits.

## 0.9.70

- No change in behaviour: its dependencies are newer.

## 0.9.69

- Setup choice lists and checklists can show a short explanation under each row.

## 0.9.68

- The setup screen can show several lines above the list of parts: a heading and what it stands for.

## 0.9.67

- Built with the newest client library.

## 0.9.66

- No change in behaviour: its dependencies are newer.

## 0.9.65

- Updates show the work a module is finishing before restart, and accept **R** to restart it early when the service supports it.

## 0.9.64

- No change in behaviour: its dependencies are newer.

## 0.9.61

- Explain on the home screen when a computer needs sign-in before the other parts can start.

## 0.9.60

- In a short terminal window, Setup's questions show every choice, and a long summary says that the rest follows when you close it. The last choices and the end of the summary fell behind the key line.

## 0.9.59

- Setup's last page listens for Enter from the moment that it shows. An Enter in its first instant was ignored.
- After CortexKit was copied to another computer, or when another computer took this one's place, Home says so and names `ck machine`. It counted every stopped module as a problem of its own.

## 0.9.58

- In the log view, `w` shows long lines in full or switches back to one row per line. This also works for the service log when the service is down.
- Usage shows each stored key separately, without treating keys as accounts or adding their usage together. When only keys have percentages, the provider bar shows the fullest key.

## 0.9.57

- When a provider doesn't say whose key it is, the account shows the name under which the key was saved, for example `apikey:deepseek:server`. Two keys of one provider had the same name in the list. The screenshot view hides it.
- When Usage Limits can't read an account and has no email for it, the account shows the stored sign-in label, if available. The screenshot view hides it. In `ck quota`, credit resets and expiries show the local date rather than the date in the provider's reply.
- The app uses less of the processor on Home, Modules and Activity. A new reading draws up only the parts of the app that show it, and the last exits of all modules arrive together instead of one module after the other.
- The log view goes on after a line that begins with a long word with an accent or another such character. It could stop there until the next connection.
- Credit that remains in one unit and is limited in another, for example dollars and credits, shows both units. The limit was shown in the unit of the rest, so 20 credits read as $20.
- A module that is slow to answer when the app starts no longer holds up the others.
- After an older version of the service ran for a while, two entries of the Activity list can have the same number. The app could leave one of them out. It now shows both.
- No change in behaviour: `live::LOG_KEEP` says how many lines the log view keeps, so a program doesn't have to hand over more.
- A command to Connected Devices, for example confirming a pairing or turning on a switch for another computer, is sent only once. When its answer gets lost, the app says that the outcome isn't known, and for another computer it reads the state again. When the answer to opening a code for a phone gets lost, it no longer says that this failed, but that a code may have opened and that a new one replaces it. A restart or start whose answer gets lost is no longer called refused.
- After the service restarted twice while the app was away, the Activity list could leave out an entry whose number another entry has too. When reading the list again failed halfway, it could leave out the entries it hadn't read yet. It now shows them.
- A command from the palette acts on the module it names, also when another module is called like a verb, for example `Stop`, or when the name has spaces.
- Enter in the palette runs only the command that is highlighted on the screen. When a module started or stopped just before you pressed Enter, another module's command could move into that row and run instead. Now nothing runs, and you see the new list first.
- The app uses less of the processor while many events or log lines arrive.

## 0.9.56

- No change in behaviour: its dependencies are newer.

## 0.9.55

- The app uses less power while nobody types: a second after the last key it asks for input ten times a second instead of sixty. The first key after a pause can take up to a tenth of a second.

## 0.9.54

- A question for a password can have a note below its text, for example what helps after a wrong one (`PasswordForm::with_note`).

## 0.9.53

- The setup screen and the app can be read in the older Windows console, the only one on Windows 10. Its font lacks about forty of the characters they use, and it showed an empty box for each, for example for the marker before the chosen safety level and for the key that goes on. That console gets a second set of characters that its font has, and the key is called `Enter` there. Every other terminal stays as it was (`glyphs`).

## 0.9.52

- The safety level page says "Nothing is chosen yet." the first time. It called the settings of a new computer "Custom, closest to Balanced", as if somebody had chosen them (`SafetyStatus::Unanswered`). No level is marked as the closest one there, and the way out is called "decide later" instead of "keep current settings" (`SafetyStatus::leave`).

## 0.9.51

- No change in behaviour: its dependencies are newer.

## 0.9.50

- The setup screen comes back after a program had the terminal, also when the terminal doesn't tell where its cursor is. Setup stopped there with "could not redraw the setup screen", for example right after the recovery key on a slow connection.

## 0.9.49

- The setup screen can ask for a password: a masked field, or two when the password is new. `ask_password_on_terminal` asks the same question on a plain terminal.

## 0.9.48

- When the keyboard can't be read, a setup screen that waits for a key ends with a sentence. It used to stay, and not even Ctrl-C closed it.
- A module that isn't running shows why.

## 0.9.47

- Pairing a phone by code works when the phone comes through your account instead of your own network: the page then says "Through your account" where it shows an address otherwise. It used to stop at the scan. The page no longer says that the code works only on your own network.
- Built with subc-client-rs 0.52.21 and subc-protocol 0.40.10.

## 0.9.46

- The full-screen app now calls the background program "CortexKit service" or "Service" instead of "Daemon": in Activity (who did something), on Home and Devices, in Settings tabs and details, and on safety pages.

- `SetupScreen::release_terminal` takes the setup screen off the terminal until its result is dropped, for a question that comes while setup waits for the service.
- Linux without a screen: when you pair a phone or a computer in the full-screen app, or turn on sharing, the app leaves the screen for your password and comes back after it.

## 0.9.44

- Require `subc-transport` 0.20.1, so that the terminal app also finds the service of a user reached with `su` or `sudo -u` on Linux.

## 0.9.43

- The restart view follows a module through a long drain. Before, it gave up two minutes after the restart began.
- While an update waits for a module to finish its work, the Updates page says so and how long it can take.

## 0.9.42

- Setup's safety page shows the current or closest level and how many settings each level changes, so the app and the numbered prompt can share the same plain explanations.

## 0.9.41

- Name each person's seat on a shared plan apart: the hidden name is made from the account and the person together, and a row without an email adds ", person" and four hex digits. Rows without `personId` keep their names.

## 0.9.40

- The Usage screen names the pools a provider doesn't measure, such as an enterprise plan's shared allowance: "quota unknown (included in plan)" or "pay as you go".

## 0.9.39

- The pairing screens call the computer's approval check "Verify it's you", for example "Turning a switch on asks you to verify it's you." and "Waiting for you to verify it's you".

## 0.9.38

- User-facing text says Fonso for the partner (Alfonso stays the app name).

## 0.9.37

- Build against the control and client 0.52 release lines.

## 0.9.36

- Build against the control and client 0.51 release lines.

## 0.9.35

- Pin the Usage screen's behavior: accounts without a quota plan stay hidden, and rejected credentials still show their sign-in error.

## 0.9.34

- Use the client and control releases that support confirmation before approving a request from another computer.

## 0.9.33

- Show a full-screen module checklist in `ck setup --choose`. Required rows are locked, and toggling a module updates the rows it depends on or that depend on it.

## 0.9.32

- Show setup question descriptions as separate paragraphs, wrapping them to fit the terminal.

## 0.9.31

- Put safety levels beside a scrollable preview of what each level changes, and show how to keep current settings.

## 0.9.30

- Show safety level sentences and ordered highlights in the setup chooser.

## 0.9.29

- Let people choose a daemon safety level in setup and show when it will take
  effect or needs approval.

## 0.9.28

- Build against subc-control and subc-client-rs 0.48.

## 0.9.27

- Prioritize setup's question panel over part rows when the model choices need
  the screen space.

## 0.9.26

- Show readable usage failures instead of machine codes on Usage and Home.

## 0.9.25

- Read account status before showing the Add a computer list. Hand the terminal
  to setup for sign-in or approval when needed, then reopen the app.
- Let the setup screen release and reclaim the terminal for foreground commands.

## 0.9.24

- Show parts that setup left out, such as Local AI Engine on an unsupported
  computer, without styling them as warnings.

## 0.9.23

- Stop reading input before handing the terminal to setup. Setup clears its
  opening screen without asking for the cursor position and retries background
  detection if the terminal doesn't answer the first request.

## 0.9.22

- Reuse the terminal palette between the app and setup. Painted backgrounds
  supply readable text colors even when the terminal palette is misdetected.

## 0.9.21

- The app offers “Set up now” when the daemon service isn't installed and
  “Repair with setup” when it's installed but not loaded.
- Home and Agents say when agent states are unavailable and show “No agents
  yet” for an empty list. Agent activity comes from the current fleet status
  operation; session residence does not stand in for machine location.
- Settings → Updates keeps raw errors in diagnostics and identifies programs
  it couldn't compare instead of calling them up to date.

## 0.9.20

- Build against subc-protocol 0.39.5 and subc-client-rs 0.47.4.

## 0.9.19

- Discard buffered keys before a setup question or summary accepts input.

## 0.9.18

- Home hides the optional Build server panel rows and heading warning when
  motor isn't installed. Backup enrollment off, or an enrolled computer before
  its first upload, is neutral instead of a stale-backup warning.
- Activity names the daemon and local or module actors in plain language,
  keeps raw principals in the support detail, and groups consecutive daemon
  settings/rescan/start/stop entries from one actor within ten seconds. Enter
  expands or collapses a group without changing the ledger.

## 0.9.17

- Add the `ck setup` screen (`setup` and `screens::setup`): a row per part that
  changes in place, choice-list questions, an approval panel while a system
  prompt is up, messages under the list, and a summary closed with Enter. Its
  loop restores the terminal after the summary, after Ctrl-C and during a panic.

## 0.9.16

- Use `subc-client-rs` 0.47.0 and `subc-transport` 0.19.0 for the re-released
  connection SDK.

## 0.9.15

- The module screens show the module's health `summary`, else a fixed line for
  its health status. The module's operator `detail` appears only in the
  module's detail pane, as "Details".

## 0.9.14

- Update workspace dependencies for the new protocol and control wire releases.

## 0.9.13

- Require subc-client-rs 0.45.0.

## 0.9.12

- Require subc-control 0.45.0 and subc-client-rs 0.44.5.

## 0.9.11

- Require subc-control 0.44.0 and subc-client-rs 0.44.4.

## 0.9.10

- Require subc-client-rs 0.44.0.

## 0.9.9

- Require subc-client-rs 0.43.0.

## 0.9.8

- Raise the dependency floors for the accepting-drain release.

## 0.9.7

- Show a module as stopping after confirmation and ignore further Start or Stop
  presses for that module until the stop request completes.

## 0.9.6

- `metrics::no_headline_line` names a module's nested metric groups, and points at the
  verbose view, instead of reporting "metrics: none" when no top-level value is headlined.

## 0.9.5

- The agents screen reads agent residence from the prefrontal module under
  either name, `prefrontal` or `prefrontal-core`, preferring the one that is
  running, so it keeps working across the module's rename.

## 0.9.4

- Require subc-client-rs 0.41.2 and subc-control 0.42.0 for the settings release.

## 0.9.3

- Require Rust client 0.41.0 for the public registration-channel adoption API.
- Raise subc-control to 0.41 for scope lifecycle watches, with matching minimum dependency versions for the Rust SDK and sibling crates; no direct behavior changes.

## 0.9.2

- Raise the Rust client requirement to 0.40.2 for process-local module re-exports.

## 0.9.1

- Raise the Rust client requirement to 0.40.1 for additive module control hooks.

## 0.9.0

- Dependency-only breaking upgrade to client/control 0.40; public UI state,
  resource, activity and settings APIs expose their types. Upgrade direct SDK
  dependencies together; UI behavior is unchanged.

## 0.8.0

- Adopt client/control 0.39, protocol 0.37 and transport 0.18 types. Public
  live-state fields expose the upgraded client/control types, so applications
  using them must upgrade direct dependencies together. Route-close reasons
  are now non-exhaustive and include `AuthorityChanged`. UI behavior is unchanged.

## 0.7.0

- Adopt subc-client-rs 0.38.0 for scoped managed calls and watches. This is a breaking Rust dependency upgrade because the public API exposes SDK types; downstream users must upgrade their SDK dependency too. No wire behavior changes.

## 0.6.0

- Show module process trees, hourly CPU in cores, daemon and agents' command rows, and a pinned whole-stack total in Modules; preserve the older daemon view when tree accounting is absent.
- Show the module's own process, from the optional `tree.own` reading, before its child-only program groups, and show no own-process line when the reading is absent.
- Adopt control 0.38 and Rust client 0.37. Public live-state fields and mapping/settings methods now expose that control type family, requiring a breaking Rust dependency release. Rendering behavior is unchanged.

## 0.5.0

- Adopt the coordinated protocol 0.36 scope-type dependency family. **Rust migration:** add a wildcard arm to any `ScopeKind` match; `ScopeKind` is now non-exhaustive and includes `Federated`. Existing wire traffic to non-declaring providers is unchanged.

## 0.4.0

- Raise dependency floors for the resource-accounting wire release; the public dependency types require a breaking minor version.

## 0.3.2

- Add the named-computer picker and an explicit forget action, including recovery when forgetting only partly succeeds.
- Pair two computers by comparing a six-digit code, with per-window deadlines, confirmation on both computers, cancellation and plain failure reasons.
- Turn sharing switches on and off by module and switch name, with confirmation, declined-confirmation recovery and cooldowns. Read optional platform and pairing evidence without guessing missing facts.

## 0.3.1

- Adopt compatible dependency requirements for the updated route-open control types; no behavior change.

## 0.3.0

- Breaking: upgrade the control types in the public UI mapping API to control 0.34. Management and pairing routes use project-free identities; their unscoped routes no longer attribute the current directory as a project.

## 0.2.11

- `ck quota --redact` also hides a reading's stored-credential label
  (`credentialRef`), which can read like a nickname. It is masked wherever an
  account's identifiers are masked, including on API-key rows with no account.

## 0.2.10

- Add `Theme::foreground_text`, which colours inline command output with the
  palette's foreground roles and leaves the terminal background alone.
  `NO_COLOR` returns the text unchanged.

## 0.2.9

- Share lifecycle sending and following between the terminal app and inline
  commands, including restart drain overrides, observed health outcomes and
  process-bound busy-gauge summaries.

## 0.2.8

- The live app serves `ckni`: the keys page shows its "Scripts and agents"
  paragraph, now that setup and upgrade put `ckni` beside `ck`.

## 0.2.7

- When an upgrade run from Settings → Updates fails after replacing a
  component, the wizard asks "<component> <new> failed its check:
  <reason>." with "⏎ Roll back to <old>" and "esc Keep <new>". The run
  waits for the answer on its own thread with no time limit, and the
  section then says what happened; when a rollback ran, its account
  follows as the engine gave it. `UpgradeService::run` takes an `ask` callback for this,
  and `Request::Rollback` carries the answer.
- While an upgrade runs, `q`, ctrl-c, `:`, ctrl-k, the tab keys, tab and
  `l` are refused with "An update is running; ck can quit when it
  finishes", and the daemon-down screen takes no keys. If the app goes away
  before the question is answered, the run keeps the new version and says
  "no answer; kept <new>".

## 0.2.6

- Take subc-client-rs 0.32 with its module-serving lifecycle fixes. Consumer APIs used by the UI are unchanged.

## 0.2.5

- Settings → Updates shows what an upgrade would do, from the program's own
  setup engine through a new `upgrade::UpgradeService` (plan rows, the
  refusal as the engine words it, the stages a run takes, and an event per
  stage). The check runs once per session, the first time Updates shows,
  and the section list marks Updates only after it found a newer version.
  The section names the version you have and when it checked; the release
  source, date, signer, time estimate and release notes have no source and
  aren't shown.
- A check that is refused before anything is checked (programs ck setup
  didn't install, or a refused plan) reads "Updates can't be checked" and
  shows the refusal as the engine gives it, with no component table and no
  check age. Only a plan that checked and found nothing to do reads "up to
  date".
- The daemon-restart sentence, and the confirmation's mention of it, appear
  only when the plan replaces the daemon. `⏎` asks once; `l` goes back to
  Settings and is not remembered.
- A confirmed run lists every planned stage, pending until it starts, then
  done or failed with the engine's reason as given. The wizard stays on
  screen while the upgrade restarts the daemon, and ends with the versions
  installed and how many modules are healthy.

## 0.2.4

- Save reviewed configuration bytes atomically with retained backups (owner-only
  on Unix; on Windows a backup inherits the config folder's access). Rebase
  concurrent changes and require explicit conflict resolution.
- Apply once with the fleet drain budget, then follow only the reviewed restarts
  in order, stopping at the first unsuccessful outcome.

## 0.2.3

- `w` in Settings opens the Save overlay: the exact change to `subc.jsonc`
  with line numbers and comments, scrolled with ↑/↓ and PgUp/PgDn, and what
  saving would do. Each module the daemon names reads "needs a restart",
  "applies the change without a restart", "starts" or "stops", with its runs
  in flight and drain time when it declares busy gauges. Modules still
  waiting for an earlier restart, sections that apply only when the daemon
  restarts, and capability warnings are listed too.
- Every edit and undo makes a new revision of the staged text, which the
  daemon previews with `supervisor.rescan_checked`. Only the reply to the
  newest request counts, and a reconnect previews the revision again. A
  candidate the daemon refuses shows its message as it gave it; any other
  failure shows "Couldn't check what saving does: <code>".
- The unsaved-changes banner names the restarts from the preview.
- Nothing is written yet: the live app's overlay only reviews the change and
  offers `esc`. Requires subc-client-rs 0.31.1.

## 0.2.2

- Add the Settings tab. It reads the daemon's config file when the daemon
  reports its path and supports previewing a candidate config, and lists each
  module entry with its program, arguments, environment and its comments in
  file order. Policy blocks such as `health` show as aligned rows, not JSON.
  A setting the file leaves out shows a dim "default"; one that is present but
  empty shows "none".
- Edit module entries, arguments and environment values in memory, with undo
  and a filter. Quitting with unsaved edits asks first. Nothing is written to
  the config file yet.
- `e` on the Modules tab opens that module's entry in Settings.

## 0.2.1

- No Mac-only wording: every screen says "this computer", and the pairing
  flow says "Waiting for confirmation on this computer" instead of naming
  Touch ID. The top bar's default label is "This computer" on every OS.
- Read Callosum's `computer` device class, and keep reading the older `mac`
  spelling; both show as "computer".

## 0.2.0

- Minor bump because this crate's public API carries subc-control types (`live::map::route_consumers` takes a `SupervisorRouteModule`), and subc-control moves to 0.33 with subc-protocol 0.33.0. Move to subc-protocol 0.33, subc-control 0.33, subc-client-rs 0.31 and subc-transport 0.14 together. No behavior change.
