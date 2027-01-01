//! Presentation-neutral setup events and their terminal renderer.
//!
//! The engine reports parts and prompts through [`SetupEvent`]. A renderer can
//! consume the same events without knowing about release ids, transactions, or
//! filesystem operations. No serialized event format is defined here.

mod alfonso;
mod render;
mod screen;
mod stream;
mod waiting;

#[doc(hidden)]
pub use alfonso::alfonso_is_installed;
pub(crate) use render::diagnostic;
#[doc(hidden)]
pub use render::waiting_line;
#[doc(hidden)]
pub use render::{ask_model_download, ask_paragraph_question, ask_password, command_block};
#[doc(hidden)]
pub use render::{model_download_progress_text, rough_size};
pub use render::{SetupLog, TerminalRenderer, TerminalSession};
#[cfg(unix)]
pub use screen::signal_setup_group;
#[doc(hidden)]
pub use screen::uninstall_question;
pub use screen::{
    app_question, confirm_question, full_screen_wanted, model_download_question,
    ranking_download_question, search_unavailable_question, terminal_for_question, QuestionLender,
    ScreenRenderer, ScreenSession, SearchModelChoice, SetupSession,
};
pub(super) use stream::OPERATOR_PROMPT;
pub use stream::{
    plain, write_first_download, MapChoices, RecoveryStop, SecretWords, SetupStream, StreamQuestion,
};
pub(in crate::setup) use stream::{sorted, technical_detail};
pub(crate) use waiting::{command_output, waiting, Wait};

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, RwLock},
};

use super::{
    model::{Component, ComponentState, PlanOutcome, SetupObserved, SetupOperation, SetupRequest},
    planner::SetupPlan,
    waiting_app::APP_NEEDS_NEWER_SYSTEM,
};

/// A part in the setup plan, using the same display names as other ck screens.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupPart {
    pub component: Component,
    pub name: String,
    /// The short phrase shown by a dry run, such as "would install".
    pub planned: String,
    /// Total signed-index asset bytes this part would download.
    pub download_bytes: u64,
    /// A known limitation to report if the part otherwise succeeds.
    pub limit: Option<String>,
    pub action: &'static str,
    pub version: Option<String>,
    pub from_version: Option<String>,
}

impl SetupPart {
    fn confirmation_text(&self) -> String {
        match self.planned.strip_prefix("would ") {
            Some(action) => format!("will {action}"),
            None => self.planned.clone(),
        }
    }
}

/// The presentation state of one planned part.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PartState {
    Waiting,
    Working {
        phrase: String,
    },
    ModelDownload {
        phrase: String,
    },
    Done {
        result: String,
    },
    InstalledWithProblem {
        running: bool,
        sentence: String,
    },
    InstallFailed {
        kept: bool,
        sentence: String,
    },
    Skipped {
        reason: String,
        /// The stream's code for a reason that a reader can act on.
        code: Option<&'static str>,
    },
    Limited {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

fn summary_count(
    parts: &[SetupPart],
    states: &BTreeMap<Component, PartState>,
    choosing: bool,
    removing: bool,
) -> (usize, usize) {
    if !choosing {
        let healthy = parts
            .iter()
            .filter(|part| {
                let state = states.get(&part.component);
                matches!(state, Some(PartState::Done { result }) if !removing || result == REMOVED)
                    // Model downloads are offered only after the engine has been checked.
                    || !removing && matches!(state, Some(PartState::ModelDownload { .. }))
            })
            .count();
        return (healthy, parts.len());
    }
    parts
        .iter()
        .filter(|part| choice_change(part))
        .fold((0, 0), |(healthy, total), part| {
            let done = matches!(
                states.get(&part.component),
                Some(PartState::Done { .. } | PartState::InstalledWithProblem { .. })
            );
            (healthy + usize::from(done), total + 1)
        })
}

fn choice_change(part: &SetupPart) -> bool {
    matches!(part.action, "install" | "update" | "remove")
}

fn unsettled_reason(
    part: &SetupPart,
    state: Option<&PartState>,
    choosing: bool,
) -> Option<&'static str> {
    if choosing && !choice_change(part) {
        return None;
    }
    match state {
        None | Some(PartState::Waiting) => Some("Setup did not reach this part."),
        Some(PartState::Working { .. }) => Some("Setup did not finish this part."),
        _ => None,
    }
}

fn unsettled_part(part: &SetupPart, state: Option<&PartState>, choosing: bool) -> Option<String> {
    let problem = unsettled_reason(part, state, choosing)?;
    Some(format!(
        "{}: {problem} See the log, then try again.",
        part.name
    ))
}

fn incomplete_parts(
    parts: &[SetupPart],
    states: &BTreeMap<Component, PartState>,
    choosing: bool,
) -> bool {
    parts.iter().any(|part| {
        let state = states.get(&part.component);
        matches!(state, Some(PartState::Failed { .. }))
            || unsettled_reason(part, state, choosing).is_some()
    })
}

pub(super) const REMOVED: &str = "removed";

/// Events emitted by the setup engine. The terminal renderer is one consumer;
/// a later desktop renderer can consume these events without engine changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SetupEvent {
    /// What an already installed computer opens Setup for, before the plan rows.
    Opening { lines: Vec<String> },
    /// The terminal's opening already describes the plan, so its rows can wait until work starts.
    #[doc(hidden)]
    TerminalOpening { lines: Vec<String> },
    Started {
        parts: Vec<SetupPart>,
        total_download_bytes: u64,
        dry_run: bool,
        removing: bool,
    },
    Part {
        component: Component,
        state: PartState,
    },
    /// Byte counters supplement the display state without changing the terminal's redraws.
    DownloadProgress {
        component: Component,
        state: PartState,
        done_bytes: Option<u64>,
        total_bytes: Option<u64>,
        redraw_terminal: bool,
    },
    /// A plain-language announcement immediately before an OS or tool prompt.
    Prompt { sentence: String },
    /// Settings approval also covers changes that this run didn't make.
    SettingsPrompt {
        sentence: String,
        other_changes: Vec<String>,
    },
    /// The prompt announced last has been answered or has gone away.
    PromptEnded,
    /// A recovery or safety notice that must remain visible without --verbose.
    Notice { line: String },
    /// An optional follow-up that belongs in the closing summary.
    SummaryNote { line: String },
    /// What an uninstall kept, in the terminal's closing summary.
    UninstallSummary { lines: Vec<String> },
    /// The kept vault asks for its password after restarting the computer.
    UnlockAfterRestart,
    /// What Setup put back while checking an installation with no known repairs.
    RepairsFound { line: &'static str },
    /// A sentence in the terminal's closing summary, and the command that it announces.
    /// A person copies the command whole, so it must not be wrapped.
    SummaryCommand { line: String, command: String },
    /// A step that is no part of the plan failed. The summary notes say which; the
    /// closing line must not say "Done.".
    Unfinished,
    /// Setup restored the staged files before checking which parts are healthy.
    HealthUnknown,
    /// A follow-up that the stream reader can offer as an action.
    StreamNote {
        kind: &'static str,
        line: String,
        /// Further sentences under the note. The terminal and the log don't show them.
        lines: Vec<String>,
    },
    /// Whether settings protection is on at the end, and why if it isn't. The
    /// terminal shows `line` in its closing summary.
    SettingsProtection {
        on: bool,
        reason: Option<String>,
        line: Option<String>,
    },
    /// Detailed diagnostics. Normal terminal mode writes these only to the log.
    Log { line: String },
    /// The person declined an existing setup question.
    NothingChanged,
    /// Apply or dry-run presentation has finished.
    Summary { settings_path: PathBuf },
}

pub(in crate::setup) const UNLOCK_AFTER_RESTART: &str =
    "After a restart of this computer, run `ck auth unlock` and enter your vault's password.";

#[cfg(test)]
fn choice_test_part(component: Component, action: &'static str) -> SetupPart {
    SetupPart {
        component,
        name: part_name(component),
        download_bytes: if action == "install" { 4_000_000 } else { 0 },
        planned: action.into(),
        action,
        limit: None,
        version: None,
        from_version: None,
    }
}

#[cfg(test)]
fn choice_heading_events() -> impl Iterator<Item = SetupEvent> {
    [(2, 1), (0, 1), (2, 0)]
        .into_iter()
        .flat_map(|(added, removed)| {
            [false, true].into_iter().map(move |dry_run| {
                let parts: Vec<_> = [Component::Broca, Component::Entorhinal]
                    .into_iter()
                    .take(added)
                    .map(|component| choice_test_part(component, "install"))
                    .chain((removed > 0).then(|| choice_test_part(Component::Plexus, "remove")))
                    .collect();
                SetupEvent::Started {
                    total_download_bytes: parts.iter().map(|part| part.download_bytes).sum(),
                    parts,
                    dry_run,
                    removing: false,
                }
            })
        })
}

#[cfg(test)]
fn choice_summary_events() -> Vec<SetupEvent> {
    let rows = [
        (Component::Core, "keep"),
        (Component::Claustrum, "configure"),
        (Component::Broca, "install"),
        (Component::Cerebellum, "update"),
        (Component::Plexus, "remove"),
    ];
    let parts = rows
        .iter()
        .map(|&(component, action)| choice_test_part(component, action))
        .collect();
    let mut events = vec![SetupEvent::Started {
        parts,
        total_download_bytes: 0,
        dry_run: false,
        removing: false,
    }];
    events.extend(
        rows.into_iter()
            .map(|(component, action)| SetupEvent::Part {
                component,
                state: if action == "update" {
                    PartState::Failed {
                        reason: "Update failed.".into(),
                    }
                } else {
                    PartState::Done {
                        result: "Finished.".into(),
                    }
                },
            }),
    );
    events.push(SetupEvent::Summary {
        settings_path: PathBuf::from("subc.jsonc"),
    });
    events
}

pub type SetupEventSink = Arc<dyn Fn(SetupEvent) + Send + Sync + 'static>;

type PresentationSink = Arc<
    dyn Fn(SetupEvent, Option<SetupEvent>, Option<cortexkit_causes::Causes>)
        + Send
        + Sync
        + 'static,
>;

static SINK: RwLock<Option<PresentationSink>> = RwLock::new(None);

#[derive(Clone)]
pub(in crate::setup) enum DrainInput {
    Plain(Option<Arc<std::sync::atomic::AtomicBool>>),
    Screen(Arc<dyn Fn() -> Arc<std::sync::atomic::AtomicBool> + Send + Sync>),
}

static DRAIN_INPUT: RwLock<Option<DrainInput>> = RwLock::new(None);

pub(in crate::setup) fn drain_input() -> Option<DrainInput> {
    DRAIN_INPUT
        .read()
        .expect("setup drain input lock poisoned")
        .clone()
}

#[cfg(test)]
thread_local! {
    static TEST_SINK: std::cell::RefCell<Option<PresentationSink>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn with_test_sink<T>(sink: PresentationSink, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<PresentationSink>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_SINK.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(TEST_SINK.with(|slot| slot.replace(Some(sink))));
    run()
}

/// Hands the events of `run` to `listener`, on this thread only.
#[cfg(test)]
pub(crate) fn with_test_listener<T>(listener: SetupEventSink, run: impl FnOnce() -> T) -> T {
    with_test_sink(Arc::new(move |event, _, _| listener(event)), run)
}

/// Installs an event consumer for one setup invocation. The guard restores the
/// previous consumer, which keeps nested engine uses and tests independent.
pub struct EventScope {
    previous: Option<PresentationSink>,
    previous_drain_input: Option<DrainInput>,
}

impl Drop for EventScope {
    fn drop(&mut self) {
        *SINK.write().expect("setup event lock poisoned") = self.previous.take();
        *DRAIN_INPUT
            .write()
            .expect("setup drain input lock poisoned") = self.previous_drain_input.take();
    }
}

impl EventScope {
    fn with_drain_input(self, input: DrainInput) -> Self {
        *DRAIN_INPUT
            .write()
            .expect("setup drain input lock poisoned") = Some(input);
        self
    }
}

pub fn listen(sink: SetupEventSink) -> EventScope {
    listen_with_stream(Arc::new(move |event, _, _| sink(event)))
}

fn listen_with_stream(sink: PresentationSink) -> EventScope {
    let previous = SINK
        .write()
        .expect("setup event lock poisoned")
        .replace(sink);
    let previous_drain_input = DRAIN_INPUT
        .write()
        .expect("setup drain input lock poisoned")
        .take();
    EventScope {
        previous,
        previous_drain_input,
    }
}

fn active_sink() -> Option<PresentationSink> {
    #[cfg(test)]
    if let Some(sink) = TEST_SINK.with(|slot| slot.borrow().clone()) {
        return Some(sink);
    }
    SINK.read().expect("setup event lock poisoned").clone()
}

pub fn emit(event: SetupEvent) {
    emit_to_sink(event, None, None);
}

/// Keep structured facts alongside the stream text without changing terminal rendering.
#[doc(hidden)]
pub fn emit_with_causes(event: SetupEvent, causes: cortexkit_causes::Causes) {
    emit_to_sink(event, None, Some(causes));
}

/// Show app-specific wording in the stream while keeping the original wording
/// in the terminal and log.
#[doc(hidden)]
pub fn emit_with_stream(event: SetupEvent, stream: SetupEvent) {
    emit_to_sink(event, Some(stream), None);
}

fn emit_to_sink(
    event: SetupEvent,
    stream: Option<SetupEvent>,
    causes: Option<cortexkit_causes::Causes>,
) {
    if let Some(sink) = active_sink() {
        sink(event, stream, causes);
    }
}

pub fn is_listening() -> bool {
    active_sink().is_some()
}

/// Send one detailed line to the active renderer's log.
pub fn log(line: impl Into<String>) {
    emit(SetupEvent::Log { line: line.into() });
}

/// Keep an engine notice visible for callers without a presentation listener,
/// while setup's terminal screen routes it through the detailed log.
pub fn notice(line: impl Into<String>) {
    let line = line.into();
    if is_listening() {
        log(line);
    } else {
        crate::cli_output::println!("{line}");
    }
}

pub fn prompt(sentence: impl Into<String>) {
    emit(SetupEvent::Prompt {
        sentence: sentence.into(),
    });
}

pub(in crate::setup) fn settings_prompt(
    sentence: &str,
    other_changes: Vec<String>,
) -> Option<ck_ui::setup::ReleasedTerminal> {
    if other_changes.is_empty() {
        prompt(sentence);
        return terminal_for_question();
    }
    let announcement = prompt_with_lines(sentence.into(), &other_changes);
    emit(SetupEvent::SettingsPrompt {
        sentence: sentence.into(),
        other_changes,
    });
    let terminal = terminal_for_question();
    if terminal.is_some() {
        // The full-screen view goes away during the question. Keep the list
        // visible on the terminal that the approval prompt can now use.
        use std::io::Write;
        crate::cli_output::println!("\n{announcement}");
        let _ = std::io::stdout().flush();
    }
    terminal
}

const MIXED_APPROVAL: &str = "Changes that somebody else made to CortexKit's settings wait as well. Your approval counts for them, too; the question names them.";

fn prompt_with_lines(mut sentence: String, other_changes: &[String]) -> String {
    sentence.push(' ');
    sentence.push_str(MIXED_APPROVAL);
    for line in other_changes {
        sentence.push_str("\n  ");
        sentence.push_str(line);
    }
    sentence
}

/// Call once the prompt announced with [`prompt`] has returned, however it
/// ended.
pub fn prompt_ended() {
    emit(SetupEvent::PromptEnded);
}

pub fn important(line: impl Into<String>) {
    let line = line.into();
    if is_listening() {
        emit(SetupEvent::Notice { line });
    } else {
        crate::cli_output::println!("{line}");
    }
}

pub(super) fn summary_note(line: String) {
    if is_listening() {
        emit(SetupEvent::SummaryNote { line });
    } else {
        crate::cli_output::println!("{line}");
    }
}

pub fn working(component: Component, phrase: impl Into<String>) {
    emit(SetupEvent::Part {
        component,
        state: PartState::Working {
            phrase: phrase.into(),
        },
    });
}

pub fn done(component: Component, result: impl Into<String>) {
    emit(SetupEvent::Part {
        component,
        state: PartState::Done {
            result: result.into(),
        },
    });
}

pub(super) fn skipped(component: Component, reason: impl Into<String>) {
    emit(SetupEvent::Part {
        component,
        state: PartState::Skipped {
            reason: reason.into(),
            code: None,
        },
    });
}

/// Setup leaves the app out, because this computer's system is too old for it.
pub(super) fn app_needs_newer_system(reason: String, cause: cortexkit_causes::Cause) {
    if is_listening() {
        emit_with_causes(
            SetupEvent::Part {
                component: Component::AlfonsoDesktop,
                state: PartState::Skipped {
                    reason,
                    code: Some(APP_NEEDS_NEWER_SYSTEM),
                },
            },
            crate::causes::one(cause),
        );
    } else {
        crate::cli_output::println!("{reason}");
    }
}

#[doc(hidden)]
/// The last line of a part that setup has nothing to do for.
pub(super) const ALREADY_CURRENT: &str = "already current";
pub const MODEL_DOWNLOAD_CONTINUES: &str =
    "The local AI model download continues in the background.";

pub fn limited(component: Component, reason: impl Into<String>) {
    emit(SetupEvent::Part {
        component,
        state: PartState::Limited {
            reason: reason.into(),
        },
    });
}

/// Log the engine's exact reason, then show a short reader-facing failure.
pub fn failed(component: Component, detail: &str) {
    log(detail);
    let event = |reason| SetupEvent::Part {
        component,
        state: PartState::Failed { reason },
    };
    if let Some(clock) = super::download_clock::ClockWrong::from_sentence(detail) {
        emit_with_causes(event(clock.sentence()), crate::causes::one(clock.cause()));
        return;
    }
    let (terminal, app) = plain_failure(detail);
    emit_with_stream(event(terminal), event(app));
}

/// A part's install failed, but all of its journaled changes were undone.
pub(in crate::setup) fn install_failed(component: Component, kept: bool, detail: &str) {
    log(detail);
    let name = part_plain_name(component);
    let outcome = if kept {
        format!("{name} couldn't be repaired and was left as it was.")
    } else {
        format!("{name} isn't installed.")
    };
    part_problem(component, detail, |reason, retry| {
        PartState::InstallFailed {
            kept,
            sentence: format!("{outcome} {reason} {retry}"),
        }
    });
}

/// Protection has already approved the entry; only the start was rolled back.
pub(in crate::setup) fn start_failed(component: Component, detail: &str) {
    log(detail);
    let name = part_plain_name(component);
    part_problem(component, detail, |reason, retry| {
        PartState::InstalledWithProblem {
            running: false,
            sentence: format!("{name} isn't running. {reason} {retry}"),
        }
    });
}

fn part_problem(component: Component, detail: &str, state: impl Fn(&str, &str) -> PartState) {
    let reason = if detail.contains("digest mismatch") || detail.contains("SHA-256 mismatch") {
        "The download didn't match the release list."
    } else if detail.contains("could not download") || detail.contains("download failed") {
        "Setup couldn't download a file for this part."
    } else if detail.contains("conflicting user-owned configuration") {
        "Existing settings need your review."
    } else if detail.contains("ck auth grant") {
        "The vault couldn't grant the permissions this part needs."
    } else {
        "See the Setup log for the step that failed."
    };
    let event = |retry| SetupEvent::Part {
        component,
        state: state(reason, retry),
    };
    emit_with_stream(
        event("Run `ck setup` to try again."),
        event("Run Setup again to try again."),
    );
}

/// A release list failure can stop Setup before it has any part to display.
#[doc(hidden)]
pub fn clock_failure_notice(detail: &str) -> bool {
    let Some(clock) = super::download_clock::ClockWrong::from_sentence(detail) else {
        return false;
    };
    emit_with_causes(
        SetupEvent::Notice {
            line: clock.sentence(),
        },
        crate::causes::one(clock.cause()),
    );
    true
}

#[cfg(test)]
#[test]
fn clock_failure_in_setup_keeps_the_specific_cause_for_the_app() {
    let sentence = "This computer's clock may be wrong. It says 2026-01-02 12:34:56 +01:00. Set the clock, then try again.";
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sink = seen.clone();
    with_test_sink(
        Arc::new(move |event, _, causes| {
            if let SetupEvent::Part {
                state: PartState::Failed { reason },
                ..
            }
            | SetupEvent::Notice { line: reason } = event
            {
                assert_eq!(reason, sentence);
                let envelope = causes.unwrap().add_to_object(None);
                crate::causes::tests::pin(&envelope, "network_clock_wrong");
                sink.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }),
        || {
            assert!(clock_failure_notice(&format!(
                "could not resolve the release: {sentence}"
            )));
            failed(Component::Core, sentence);
        },
    );
    assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), 2);
}

fn plain_failure(detail: &str) -> (String, String) {
    if let Some(hint) = super::runtime::macos_bootstrap_hint(detail) {
        return hint;
    }
    if let Some(sentences) = super::vault_key_file::sentences(detail) {
        return sentences;
    }
    if let Some(proxy) = super::proxy::explained(detail) {
        let reason = format!("This part could not be downloaded. {proxy}");
        return (reason.clone(), reason);
    }
    if let Some(hint) = password_hint(detail) {
        return hint;
    }
    if let Some(hint) = service_start_hint(detail) {
        return hint;
    }
    if cfg!(target_os = "linux") {
        if let Some(hint) = keyring_hint(detail) {
            return hint;
        }
    }
    let (problem, next_step) =
        if detail.contains("could not reach") || detail.contains("network error") {
            ("The download failed.", "Check the network connection")
        } else if detail.contains("conflicting user-owned configuration") {
            ("Existing settings need your review.", "See the log")
        } else if detail.contains("validation failed") || detail.contains("health") {
            (
                "The part installed, but its health check failed.",
                "See the log",
            )
        } else {
            ("This part could not be installed.", "See the log")
        };
    (
        format!("{problem} {next_step}, then run ck setup again."),
        format!("{problem} {next_step}, then try again."),
    )
}

/// On Linux the vault keeps its key in the desktop's keyring, which opens with
/// the password typed at login. A desktop that logs in by itself has none.
/// `ck-auth` exits with 4 when it can't use the key store.
fn keyring_hint(detail: &str) -> Option<(String, String)> {
    let hint = |next: &str| {
        format!(
            "The vault needs this computer's keyring, and it isn't open. \
             Log out, log in with your password, then {next}."
        )
    };
    bootstrap_ended_with(detail, 4).then(|| (hint("run ck setup again"), hint("try again")))
}

/// The service said itself why it couldn't start.
fn service_start_hint(detail: &str) -> Option<(String, String)> {
    let hint = |next| super::start_failure::sentence(detail, next);
    Some((hint("run ck setup again")?, hint("try again")?))
}

/// The vault needs a password that nobody was there to choose or enter.
fn password_hint(detail: &str) -> Option<(String, String)> {
    use super::vault_password::{KEPT_VAULT_LOCKED, NEW_VAULT_NEEDS_PASSWORD};

    let (terminal, app) = match detail {
        NEW_VAULT_NEEDS_PASSWORD => (
            "Your vault needs a password. Run `ck setup` in a terminal to choose one.",
            "Your vault needs a password. Run `ck setup` in a terminal to choose one, then try again.",
        ),
        // Setup takes the vault's program away again after this failure, so
        // `ck auth unlock` doesn't exist now. Another setup asks once more.
        KEPT_VAULT_LOCKED => (
            "Your vault from the earlier installation is locked. Run `ck setup` in a terminal and enter its password.",
            "Your vault from the earlier installation is locked. Enter its password, then try again.",
        ),
        _ => return None,
    };
    Some((terminal.into(), app.into()))
}

/// Whether the failure's first line is the one that setup writes when
/// `ck auth bootstrap` ends with `code`.
fn bootstrap_ended_with(detail: &str, code: i32) -> bool {
    detail.lines().next()
        == Some(&format!(
            "ck auth bootstrap failed with exit status: {code}"
        ))
}

/// Build display rows from the plan's existing validation roster and operations.
/// Download sizes are supplied by the backend from its already loaded signed index.
pub fn parts(
    observed: &SetupObserved,
    plan: &SetupPlan,
    request: &SetupRequest,
    downloads: &BTreeMap<Component, u64>,
) -> Vec<SetupPart> {
    let mut included = BTreeSet::new();
    included.extend(plan.validation.iter().copied());
    // Account is a command, not a daemon module. The plan checks its files
    // but doesn't put it in the module validation roster.
    if !request.choose && !request.first_install && super::planner::kept_account(plan) {
        included.insert(Component::Account);
    }
    for operation in &plan.operations {
        match operation {
            SetupOperation::InstallComponent { component }
            | SetupOperation::CheckProgramFiles { component }
            | SetupOperation::RepairProgramFiles { component, .. }
            | SetupOperation::RemoveComponent { component }
            | SetupOperation::RemoveManagedComponent { component } => {
                included.insert(*component);
            }
            _ => {}
        }
    }
    if plan
        .operations
        .iter()
        .any(|operation| operation.mutates() && operation.component().is_none())
    {
        included.insert(Component::Core);
    }

    Component::ALL
        .into_iter()
        .filter(|component| included.contains(component))
        .map(|component| {
            let (action, planned, upgrade) = planned_action(observed, plan, request, component);
            let from_version = upgrade.map(|(from, _)| from).or_else(|| {
                observed
                    .installed_versions
                    .get(&component)
                    .map(String::as_str)
            });
            let version = match action {
                "remove" => None,
                "update" => upgrade.map(|(_, to)| to),
                "install" => observed
                    .release_versions
                    .get(&component)
                    .map(String::as_str),
                _ => from_version,
            };
            SetupPart {
                component,
                name: if plan.checks_program_files() {
                    component.repair_name().into()
                } else {
                    part_name(component)
                },
                planned,
                download_bytes: if action == "remove" {
                    0
                } else {
                    downloads.get(&component).copied().unwrap_or(0)
                },
                limit: limitation(observed, component).map(|(terminal, _)| terminal),
                action,
                version: version.map(str::to_owned),
                from_version: from_version.map(str::to_owned),
            }
        })
        .collect()
}

/// The row label for a part: its plain name, then the id the daemon and the
/// config files use, so a reader can match the screen to `subc.jsonc` and
/// `ck module` output. The CortexKit service itself is listed as "CortexKit (subconscious)".
pub fn part_name(component: Component) -> String {
    match part_module_id(component) {
        Some(id) => format!("{} ({id})", part_plain_name(component)),
        None => part_plain_name(component).to_string(),
    }
}

/// A part's plain name alone, as the app shows it ("Credential Vault").
pub fn part_plain_name(component: Component) -> &'static str {
    if component == Component::Core {
        return "CortexKit";
    }
    component
        .display_name()
        .or_else(|| {
            component
                .module_id()
                .and_then(Component::module_display_name)
        })
        .unwrap_or("CortexKit module")
}

/// The id `subc.jsonc` and `ck module` use for a part, if it has one; the
/// daemon's is "subconscious".
pub fn part_module_id(component: Component) -> Option<&'static str> {
    if component == Component::Core {
        return Some("subconscious");
    }
    component.module_id()
}

fn planned_action<'a>(
    observed: &SetupObserved,
    plan: &'a SetupPlan,
    request: &SetupRequest,
    component: Component,
) -> (&'static str, String, Option<(&'a str, &'a str)>) {
    if let Some(version) = plan.operations.iter().find_map(|op| match op {
        SetupOperation::RepairProgramFiles {
            component: found,
            version,
            ..
        } if *found == component => Some(version),
        _ => None,
    }) {
        return (
            "configure",
            format!("would put back release {version}"),
            None,
        );
    }
    if request.uninstall
        || plan.operations.iter().any(|operation| {
            matches!(
                operation,
                SetupOperation::RemoveComponent { component: found }
                    | SetupOperation::RemoveManagedComponent { component: found }
                    if *found == component
            )
        })
    {
        return ("remove", "would remove".into(), None);
    }
    let installs = plan.operations.iter().any(|operation| {
        matches!(
            operation,
            SetupOperation::InstallComponent { component: found } if *found == component
        )
    });
    if installs {
        if let Some(PlanOutcome::UpgradeAvailable { from, to, .. }) = plan
            .outcomes
            .iter()
            .find(|outcome| matches!(outcome, PlanOutcome::UpgradeAvailable { target, .. } if target.component == component))
        {
            return ("update", format!("would update {from} → {to}"), Some((from, to)));
        }
        return ("install", "would install".into(), None);
    }
    if component == Component::Account && super::planner::kept_account(plan) {
        return ("keep", ALREADY_CURRENT.into(), None);
    }
    if observed.component_state(component) == ComponentState::Correct
        && !plan
            .operations
            .iter()
            .any(|operation| operation.component() == Some(component) && operation.mutates())
    {
        return ("keep", ALREADY_CURRENT.into(), None);
    }
    if observed.component_state(component) == ComponentState::Configured {
        return ("configure", "would register".into(), None);
    }
    ("configure", "would configure".into(), None)
}

pub(super) fn limitation(
    observed: &SetupObserved,
    component: Component,
) -> Option<(String, Option<&'static str>)> {
    let notes = observed.module_notes.get(&component)?;
    if notes.is_empty() {
        return None;
    }
    let note = notes.join("\n");
    let (terminal, app) = if component == Component::Cerebellum
        && note.contains("refresh the Chrome extension")
    {
        ("installed; run ck upgrade, then ck setup, to refresh the Chrome extension.", Some("Installed. Update CortexKit, then try setup again to refresh the Chrome extension."))
    } else if component == Component::Plexus && note.contains("refresh the Plexus catalog") {
        (
            "installed; run ck upgrade to refresh the service catalog and its programs.",
            Some("Installed. Update CortexKit to refresh the service catalog and its programs."),
        )
    } else if note.contains("left as it is") {
        ("installed; existing settings were left unchanged.", None)
    } else {
        (
            "installed; this part needs another step. See the log for details.",
            None,
        )
    };
    Some((terminal.into(), app))
}

/// Human-readable working text for a component transaction.
pub fn working_phrase(operations: &[SetupOperation]) -> String {
    if operations
        .iter()
        .any(|operation| matches!(operation, SetupOperation::InstallComponent { .. }))
    {
        return "checking program files".into();
    }
    if operations.iter().any(|operation| {
        matches!(
            operation,
            SetupOperation::RemoveComponent { .. } | SetupOperation::RemoveManagedComponent { .. }
        )
    }) {
        return "removing".into();
    }
    if operations
        .iter()
        .any(|operation| matches!(operation, SetupOperation::BootstrapClaustrum { .. }))
    {
        return "protecting credentials".into();
    }
    if operations.iter().any(|operation| {
        matches!(
            operation,
            SetupOperation::RegisterRuntime
                | SetupOperation::StartRuntime
                | SetupOperation::EnableComponent { .. }
        )
    }) {
        return "starting".into();
    }
    if operations.iter().any(|operation| {
        matches!(
            operation,
            SetupOperation::RestartRuntime { .. } | SetupOperation::UpdateRuntimeDefinition { .. }
        )
    }) {
        return "restarting the service".into();
    }
    if operations
        .iter()
        .any(|operation| matches!(operation, SetupOperation::ConfigureMessageBus))
    {
        return "connecting the message bus".into();
    }
    if operations
        .iter()
        .any(|operation| matches!(operation, SetupOperation::WriteModuleSettings { .. }))
    {
        return "writing settings".into();
    }
    "configuring".into()
}

pub fn done_phrase(component: Component, operations: &[SetupOperation]) -> String {
    if operations.iter().any(|operation| {
        matches!(
            operation,
            SetupOperation::RemoveComponent { .. } | SetupOperation::RemoveManagedComponent { .. }
        )
    }) {
        return REMOVED.into();
    }
    if operations
        .iter()
        .any(|operation| matches!(operation, SetupOperation::InstallComponent { .. }))
    {
        return if component == Component::Core {
            "installed, running".into()
        } else {
            "installed".into()
        };
    }
    if operations.iter().any(|operation| {
        matches!(
            operation,
            SetupOperation::RegisterRuntime
                | SetupOperation::StartRuntime
                | SetupOperation::EnableComponent { .. }
        )
    }) {
        return "running".into();
    }
    "configured".into()
}
