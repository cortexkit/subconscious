//! The full-screen renderer for interactive `ck setup`, and the choice
//! between it and the plain [`TerminalRenderer`](super::TerminalRenderer).
//!
//! [`ScreenRenderer`] consumes the same [`SetupEvent`]s as the plain
//! renderer, writes the same diagnostic log, and turns the events into the
//! `ck` terminal app's setup screen ([`ck_ui::setup::SetupView`]). The
//! engine never learns which renderer listens.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
};

use ck_ui::setup::{Checklist, ChecklistRow, Mark, Question, Row, SetupScreen, SetupView, Tone};

use super::{
    incomplete_parts, listen, part_name,
    render::{
        ask_checklist, command_block, details_line, header_line, plain_part_line, rough_size,
        settings_line, summary_done_line, unicode_supported, working_text, PlanRows,
        NOTHING_CHANGED,
    },
    summary_count, unsettled_part, EventScope, PartState, SetupEvent, SetupEventSink, SetupLog,
    SetupPart, TerminalSession, MODEL_DOWNLOAD_CONTINUES,
};
use crate::setup::{
    model::Component,
    vault_password::{PasswordPrompt, QuestionPrompt},
    SetupChecklist, SetupChoiceError,
};

const COMMAND_FOLLOWS: &str = "It stands in the terminal when you close this page.";

/// Whether `ck setup` shows the full screen: only when a person can both
/// see it and answer it (stdin and stdout are terminals), nobody asked for
/// JSON, the command isn't the scripts-and-agents `ckni`, and the terminal
/// can draw (`TERM` isn't `dumb`). Everything else keeps the plain renderer.
pub fn full_screen_wanted(
    stdin_terminal: bool,
    stdout_terminal: bool,
    json: bool,
    ckni: bool,
    term: Option<&str>,
) -> bool {
    stdin_terminal && stdout_terminal && !json && !ckni && term != Some("dumb")
}

/// The setup question that comes before any change.
pub fn confirm_question(removing: bool) -> Question {
    if removing {
        Question::new("Remove CortexKit?", &[], &["Remove", "Cancel"])
    } else {
        Question::new("Install CortexKit?", &[], &["Install", "Cancel"])
    }
}

#[doc(hidden)]
pub fn uninstall_question(vault: bool) -> Question {
    let mut question = confirm_question(true);
    question
        .body
        .push(super::super::uninstall::kept_data_sentence(vault).into());
    question
}

/// Asked before the plan in a setup that didn't name the app.
#[doc(hidden)]
pub fn app_question(download_bytes: u64) -> Question {
    Question::new(
        "Install the Alfonso app, too?",
        &[
            "In Alfonso you talk to your Fonsos and answer their questions.",
            &format!("The download is about {}.", rough_size(download_bytes)),
        ],
        &["Yes", "No"],
    )
}

fn confirm_choice_question(parts: &[SetupPart]) -> (Question, bool) {
    let removing = parts.iter().any(|part| part.action == "remove");
    let mut question = Question::new("Change modules?", &[], &["Apply", "Cancel"]);
    for (action, verb) in [
        ("install", "Add"),
        ("update", "Update"),
        ("remove", "Remove"),
    ] {
        question.body.extend(
            parts
                .iter()
                .filter(|part| part.action == action)
                .map(|part| format!("{verb} {}.", super::part_name(part.component))),
        );
    }
    if removing {
        question
            .body
            .push("Data and settings of removed parts stay on this computer.".into());
    }
    (question, removing)
}

const SEARCH_BY_MEANING: &str = "Search by meaning";

#[doc(hidden)]
pub struct SearchModelChoice {
    pub label: &'static str,
    pub bytes: u64,
    pub models: String,
    pub has_reranker: bool,
}

#[doc(hidden)]
pub fn model_download_question(choices: &[SearchModelChoice]) -> Question {
    let mut question = Question::new(
        SEARCH_BY_MEANING,
        &["Your Fonsos can find code, memories, notes and skills by what they mean, not only by exact words. It's used by code search, memory and history search, and skill search."],
        &[],
    );
    add_model_choices(&mut question, choices);
    let privacy = if matches!(choices, [choice] if !choice.has_reranker) {
        question
            .body
            .push("Results won't be reordered by a reranker on this computer.".into());
        "This model runs on this computer. Your text never leaves it."
    } else {
        "These models run on this computer. Your text never leaves it."
    };
    question.body.push(privacy.into());
    question
        .choices
        .push("Not now — search by exact words".into());
    question
}

#[doc(hidden)]
pub fn ranking_download_question(choices: &[SearchModelChoice]) -> Question {
    let mut question = Question::new(
        "Improve search results",
        &["Search already finds by meaning. A second model puts the most relevant results first."],
        &[],
    );
    add_model_choices(&mut question, choices);
    question
        .body
        .push("This model runs on this computer. Your text never leaves it.".into());
    question.choices.push("Not now".into());
    question
}

fn add_model_choices(question: &mut Question, choices: &[SearchModelChoice]) {
    for (index, choice) in choices.iter().enumerate() {
        question
            .body
            .push(format!("{}: {}", choice.label, choice.models));
        let recommended = if index == 0 { " (recommended)" } else { "" };
        question.choices.push(format!(
            "{}{recommended} — about {}",
            choice.label,
            rough_size(choice.bytes)
        ));
    }
}

#[doc(hidden)]
pub fn search_unavailable_question(reason: &str) -> Question {
    Question::new(SEARCH_BY_MEANING, &[reason], &["Continue"])
}
/// How the run ended, once it has.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Finished {
    /// A dry run, or the person declined.
    NothingChanged,
    Summary {
        settings_path: PathBuf,
    },
    /// Setup returned before it reached a summary, such as after a refusal.
    Stopped,
}

/// Turns setup events into the setup screen's view and the setup log.
pub struct ScreenRenderer {
    log: SetupLog,
    verbose: bool,
    dry_run: bool,
    removing: bool,
    choosing: bool,
    started: bool,
    opening: Vec<String>,
    compact_opening: bool,
    /// A part has changed state, so the confirmation is behind us: rows
    /// not yet started read "waiting" rather than what the plan says they will do.
    live: bool,
    parts: Vec<SetupPart>,
    states: BTreeMap<Component, PartState>,
    total_download_bytes: u64,
    /// Notices and important lines, also printed after the screen closes.
    messages: Vec<String>,
    summary_notes: Vec<String>,
    uninstall_summary: Vec<String>,
    /// See [`SetupEvent::SummaryCommand`].
    summary_command: Option<(String, String)>,
    unfinished: bool,
    health_unknown: bool,
    /// Lines only the screen shows, such as an error the caller prints
    /// itself once the screen is gone.
    screen_only: Vec<String>,
    follow_up_progress: Vec<String>,
    prompt: Option<String>,
    /// Detailed lines kept for `--verbose`, printed after the screen closes.
    details: Vec<String>,
    finished: Option<Finished>,
    repaint: bool,
    error: Option<(io::ErrorKind, String)>,
}

impl ScreenRenderer {
    pub fn new(log: SetupLog, verbose: bool) -> Self {
        Self {
            log,
            verbose,
            dry_run: false,
            removing: false,
            choosing: false,
            started: false,
            opening: Vec::new(),
            compact_opening: false,
            live: false,
            parts: Vec::new(),
            states: BTreeMap::new(),
            total_download_bytes: 0,
            messages: Vec::new(),
            summary_notes: Vec::new(),
            uninstall_summary: Vec::new(),
            summary_command: None,
            unfinished: false,
            health_unknown: false,
            screen_only: Vec::new(),
            follow_up_progress: Vec::new(),
            prompt: None,
            details: Vec::new(),
            finished: None,
            repaint: false,
            error: None,
        }
    }

    pub fn log_path(&self) -> &Path {
        self.log.path()
    }

    pub fn check(&self) -> Result<(), String> {
        match &self.error {
            Some((kind, message)) => Err(format!("setup log failed ({kind:?}): {message}")),
            None => Ok(()),
        }
    }

    pub fn handle(&mut self, event: SetupEvent) {
        if let Err(error) = self.try_handle(event) {
            self.error.get_or_insert((error.kind(), error.to_string()));
        }
    }

    /// An early refusal or note: logged, and kept in the messages.
    pub fn important(&mut self, line: &str) {
        if let Err(error) = self.log.line(line) {
            self.error.get_or_insert((error.kind(), error.to_string()));
        }
        self.messages.push(line.to_string());
    }

    /// A line for the screen only; whoever adds it prints it after the
    /// screen closes.
    pub fn show_only(&mut self, line: &str) {
        self.screen_only.push(line.to_string());
    }

    fn try_handle(&mut self, event: SetupEvent) -> io::Result<()> {
        match event {
            SetupEvent::Opening { lines } => {
                self.opening = lines;
                self.compact_opening = false;
                Ok(())
            }
            SetupEvent::TerminalOpening { lines } => {
                self.opening = lines;
                self.compact_opening = true;
                Ok(())
            }
            SetupEvent::Started {
                parts,
                total_download_bytes,
                dry_run,
                removing,
            } => {
                self.started = true;
                self.dry_run = dry_run;
                self.removing = removing;
                self.total_download_bytes = total_download_bytes;
                self.states = parts
                    .iter()
                    .map(|part| (part.component, PartState::Waiting))
                    .collect();
                self.parts = parts;
                self.log.line(&format!(
                    "CortexKit setup: {} parts, {total_download_bytes} download bytes, dry_run={dry_run}",
                    self.parts.len()
                ))
            }
            SetupEvent::Part { component, state }
            | SetupEvent::DownloadProgress {
                component,
                state,
                redraw_terminal: true,
                ..
            } => {
                if self.started && !self.dry_run && self.states.contains_key(&component) {
                    self.live = true;
                    self.states.insert(component, state);
                }
                Ok(())
            }
            SetupEvent::DownloadProgress { .. } => Ok(()),
            SetupEvent::Prompt { sentence } => {
                self.log.line(&sentence)?;
                self.prompt = Some(sentence);
                Ok(())
            }
            SetupEvent::SettingsPrompt {
                sentence,
                other_changes,
            } => {
                let sentence = super::prompt_with_lines(sentence, &other_changes);
                self.log.line(&sentence)?;
                self.prompt = Some(sentence);
                Ok(())
            }
            SetupEvent::PromptEnded => {
                self.prompt = None;
                // A program waiting for the approval may have printed a
                // hint over the screen.
                self.repaint = true;
                Ok(())
            }
            SetupEvent::Notice { line } => {
                self.log.line(&line)?;
                self.messages.push(line);
                Ok(())
            }
            SetupEvent::SummaryNote { line } | SetupEvent::StreamNote { line, .. } => {
                self.log.line(&line)?;
                self.summary_notes.push(line);
                Ok(())
            }
            SetupEvent::UninstallSummary { lines } => {
                for line in &lines {
                    self.log.line(line)?;
                }
                self.uninstall_summary = lines;
                Ok(())
            }
            SetupEvent::UnlockAfterRestart => {
                self.log.line(super::UNLOCK_AFTER_RESTART)?;
                self.summary_notes.push(super::UNLOCK_AFTER_RESTART.into());
                Ok(())
            }
            SetupEvent::RepairsFound { line } => {
                self.log.line(line)?;
                self.summary_notes.push(line.into());
                Ok(())
            }
            SetupEvent::SummaryCommand { line, command } => {
                self.log.line(&line)?;
                self.summary_command = Some((line, command));
                Ok(())
            }
            SetupEvent::Unfinished => {
                self.unfinished = true;
                Ok(())
            }
            SetupEvent::HealthUnknown => {
                self.health_unknown = true;
                Ok(())
            }
            SetupEvent::SettingsProtection { line, .. } => {
                if let Some(line) = line {
                    self.log.line(&line)?;
                    self.summary_notes.push(line);
                }
                Ok(())
            }
            SetupEvent::Log { line } => {
                for line in line.lines() {
                    self.log.line(line)?;
                    if self.verbose {
                        self.details.push(line.to_string());
                    }
                }
                Ok(())
            }
            SetupEvent::NothingChanged => {
                self.finish(Finished::NothingChanged);
                Ok(())
            }
            SetupEvent::Summary { settings_path } => {
                if self.unfinished {
                    // The summary covers the messages, and one of them says why.
                    self.summary_notes.splice(0..0, self.messages.drain(..));
                }
                self.finish(if self.dry_run {
                    Finished::NothingChanged
                } else {
                    Finished::Summary { settings_path }
                });
                self.log.flush()
            }
        }
    }

    fn finish(&mut self, finished: Finished) {
        self.prompt = None;
        self.finished = Some(finished);
    }

    /// A run that returns without a summary still ends on one, naming the
    /// log.
    pub fn ensure_finished(&mut self) {
        if self.finished.is_none() {
            self.finish(Finished::Stopped);
        }
        let _ = self.log.flush();
    }

    /// Copies what the events said into the screen's view. The screen owns
    /// the open question and the spinner.
    pub fn fill(&self, view: &mut SetupView) {
        view.header = if !self.opening.is_empty() {
            // The opening described the computer before this run, not the result.
            if self.finished.is_none() {
                self.opening.join("\n")
            } else {
                String::new()
            }
        } else if self.started {
            header_line(
                &self.parts,
                self.removing,
                self.dry_run,
                self.total_download_bytes,
                self.choosing,
            )
        } else {
            String::new()
        };
        view.rows = if self.compact_opening && !self.live && !self.dry_run {
            Vec::new()
        } else {
            self.parts.iter().map(|part| self.row(part)).collect()
        };
        view.messages = self
            .messages
            .iter()
            .chain(&self.screen_only)
            .chain(&self.follow_up_progress)
            .cloned()
            .collect();
        view.prompt = self.prompt.clone();
        view.summary = self.summary();
    }

    fn row(&self, part: &SetupPart) -> Row {
        let state = self
            .states
            .get(&part.component)
            .unwrap_or(&PartState::Waiting);
        let (mark, text) = match state {
            _ if self.dry_run => (Mark::Planned, part.planned.clone()),
            PartState::Waiting if !self.live => (Mark::Planned, part.confirmation_text()),
            // Nothing works or waits any more on the last page of a run that stopped.
            PartState::Waiting | PartState::Working { .. } if self.finished.is_some() => {
                (Mark::Waiting, "not finished".to_string())
            }
            PartState::Waiting => (Mark::Waiting, "waiting".to_string()),
            PartState::Working { phrase } | PartState::ModelDownload { phrase } => {
                (Mark::Working, working_text(part, phrase))
            }
            PartState::Done { result } => (Mark::Done, result.clone()),
            PartState::InstalledWithProblem { .. } => (Mark::Limited, "installed".into()),
            PartState::InstallFailed { kept, .. } => (
                Mark::Failed,
                if *kept {
                    "repair failed"
                } else {
                    "not installed"
                }
                .into(),
            ),
            PartState::Skipped { reason, .. } => (Mark::Skipped, reason.clone()),
            PartState::Limited { reason } => (Mark::Limited, reason.clone()),
            PartState::Failed { reason } => (Mark::Failed, reason.clone()),
        };
        Row {
            name: part.name.clone(),
            mark,
            text,
        }
    }

    fn summary_count(&self) -> (usize, usize) {
        summary_count(&self.parts, &self.states, self.choosing, self.removing)
    }

    fn summary_incomplete(&self) -> bool {
        matches!(self.finished, Some(Finished::Summary { .. }))
            && (self.unfinished
                || self.health_unknown
                || incomplete_parts(&self.parts, &self.states, self.choosing))
    }

    /// The summary panel's lines: how many parts are healthy, each limited
    /// or failed part with its reason, the settings file, and the log.
    fn summary(&self) -> Option<Vec<(String, Tone)>> {
        let details = (details_line(self.log.path()), Tone::Quiet);
        let lines = match self.finished.as_ref()? {
            Finished::NothingChanged => vec![(NOTHING_CHANGED.to_string(), Tone::Plain), details],
            Finished::Stopped => self
                .uninstall_summary
                .iter()
                .cloned()
                .map(|line| (line, Tone::Plain))
                .chain([details])
                .collect(),
            Finished::Summary { settings_path } => {
                let mut lines = Vec::new();
                if !self.health_unknown {
                    let (healthy, total) = self.summary_count();
                    let failed = self.summary_incomplete();
                    let tone = if failed {
                        Tone::Bad
                    } else if healthy == total {
                        Tone::Good
                    } else {
                        Tone::Plain
                    };
                    lines.push((
                        summary_done_line((healthy, total), failed, self.removing, self.choosing),
                        tone,
                    ));
                }
                for part in &self.parts {
                    match self.states.get(&part.component) {
                        Some(PartState::Skipped { reason, .. }) => {
                            lines.push((format!("{}: {reason}", part.name), Tone::Plain))
                        }
                        Some(PartState::Limited { reason }) => {
                            lines.push((format!("{}: {reason}", part.name), Tone::Warn))
                        }
                        Some(
                            PartState::InstalledWithProblem { sentence, .. }
                            | PartState::InstallFailed { sentence, .. },
                        ) => {
                            lines.push((sentence.clone(), Tone::Warn));
                        }
                        Some(PartState::Failed { reason }) => {
                            lines.push((format!("{}: {reason}", part.name), Tone::Bad))
                        }
                        state => {
                            if let Some(line) = unsettled_part(part, state, self.choosing) {
                                lines.push((line, Tone::Bad));
                            }
                        }
                    }
                }
                lines.extend(
                    self.uninstall_summary
                        .iter()
                        .chain(&self.summary_notes)
                        .map(|line| (line.clone(), Tone::Plain)),
                );
                if let Some((line, _)) = &self.summary_command {
                    // The page's frame would be copied with it.
                    let line = line.trim_end_matches(':');
                    lines.push((format!("{line}. {COMMAND_FOLLOWS}"), Tone::Warn));
                }
                if !self.removing {
                    lines.push((settings_line(settings_path), Tone::Quiet));
                }
                lines.push(details);
                lines
            }
        };
        Some(lines)
    }

    /// What stays in the terminal once the screen closes: with `--verbose`
    /// the detailed lines, then the messages, then the summary as the plain
    /// renderer words it.
    pub fn closing_lines(&self, unicode: bool) -> Vec<String> {
        let mut lines = self.details.clone();
        if !lines.is_empty() && !self.messages.is_empty() {
            lines.push(String::new());
        }
        lines.extend(self.messages.iter().cloned());
        let summary = match &self.finished {
            Some(Finished::NothingChanged) => vec![NOTHING_CHANGED.to_string()],
            Some(Finished::Summary { settings_path }) => {
                let mut summary = Vec::new();
                if !self.health_unknown {
                    summary.push(summary_done_line(
                        self.summary_count(),
                        self.summary_incomplete(),
                        self.removing,
                        self.choosing,
                    ));
                }
                for part in &self.parts {
                    let state = self.states.get(&part.component);
                    if let Some(
                        PartState::InstalledWithProblem { sentence, .. }
                        | PartState::InstallFailed { sentence, .. },
                    ) = state
                    {
                        summary.push(sentence.clone());
                    } else if let Some(line) = unsettled_part(part, state, self.choosing) {
                        summary.push(line);
                    } else if matches!(
                        state,
                        Some(
                            PartState::Skipped { .. }
                                | PartState::Limited { .. }
                                | PartState::Failed { .. }
                        )
                    ) {
                        summary.push(self.plain_row(part.component, unicode));
                    }
                }
                summary.extend(
                    self.uninstall_summary
                        .iter()
                        .chain(&self.summary_notes)
                        .cloned(),
                );
                if let Some((line, command)) = &self.summary_command {
                    summary.push(command_block(line, command));
                }
                if !self.removing {
                    summary.push(settings_line(settings_path));
                }
                summary
            }
            Some(Finished::Stopped) => self.uninstall_summary.clone(),
            None => Vec::new(),
        };
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.extend(summary);
        lines.push(details_line(self.log.path()));
        lines
    }

    /// What stays in the terminal after Ctrl-C: each part's row as it
    /// stood, then the log.
    pub fn interrupted_lines(&self, unicode: bool) -> Vec<String> {
        let mut lines: Vec<String> = self
            .parts
            .iter()
            .map(|part| self.plain_row(part.component, unicode))
            .collect();
        if !lines.is_empty() {
            lines.push(String::new());
        }
        if matches!(
            self.states.get(&Component::Synapse),
            Some(PartState::ModelDownload { .. })
        ) {
            lines.push(MODEL_DOWNLOAD_CONTINUES.to_string());
        }
        lines.push(details_line(self.log.path()));
        lines
    }

    fn plain_row(&self, component: Component, unicode: bool) -> String {
        plain_part_line(
            &self.parts,
            &self.states,
            component,
            if self.dry_run {
                PlanRows::DryRun
            } else {
                PlanRows::Progress
            },
            unicode,
            0,
        )
    }

    fn take_repaint(&mut self) -> bool {
        std::mem::take(&mut self.repaint)
    }

    fn note_interrupted(&mut self) {
        let _ = self.log.line("setup was interrupted with Ctrl-C");
        let _ = self.log.flush();
    }
}

fn lock(renderer: &Mutex<ScreenRenderer>) -> MutexGuard<'_, ScreenRenderer> {
    // The log and the rows stay usable after a panic elsewhere, so the
    // closing lines can still be printed.
    renderer.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Shared {
    renderer: Arc<Mutex<ScreenRenderer>>,
    screen: SetupScreen,
}

impl Shared {
    fn show(&self, change: impl FnOnce(&mut ScreenRenderer)) {
        let mut renderer = lock(&self.renderer);
        change(&mut renderer);
        self.screen.update(|view| renderer.fill(view));
        if renderer.take_repaint() {
            self.screen.repaint();
        }
    }
}

/// The setup screen on this process's terminal, fed by setup events.
pub struct ScreenSession {
    shared: Arc<Shared>,
    choice_stopped: Option<Arc<AtomicBool>>,
}

impl ScreenSession {
    /// Takes over the terminal. Fails, leaving the terminal as it was, when
    /// the screen can't start.
    pub fn start(verbose: bool) -> Result<Self, String> {
        Self::start_with_log(verbose, SetupLog::create()?, false).map_err(|(error, _)| error)
    }

    fn start_with_log(
        verbose: bool,
        log: SetupLog,
        choosing: bool,
    ) -> Result<Self, (String, SetupLog)> {
        let slot: Arc<Mutex<Option<Arc<Mutex<ScreenRenderer>>>>> = Arc::new(Mutex::new(None));
        let choice_stopped = choosing.then(|| Arc::new(AtomicBool::new(false)));
        let interrupt = {
            let slot = Arc::clone(&slot);
            let choice_stopped = choice_stopped.clone();
            Box::new(move || {
                if let Some(stopped) = choice_stopped {
                    // The run must finish undoing any in-flight changes before it exits.
                    stopped.store(true, Ordering::Relaxed);
                    return;
                }
                let renderer = slot.lock().unwrap_or_else(PoisonError::into_inner).clone();
                interrupted(renderer.as_deref());
            })
        };
        let screen = match SetupScreen::start(interrupt) {
            Ok(screen) => screen,
            Err(error) => return Err((format!("could not open the setup screen: {error}"), log)),
        };
        let mut renderer = ScreenRenderer::new(log, verbose);
        renderer.choosing = choosing;
        let renderer = Arc::new(Mutex::new(renderer));
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&renderer));
        Ok(Self {
            shared: Arc::new(Shared { renderer, screen }),
            choice_stopped,
        })
    }

    pub fn event_scope(&self) -> EventScope {
        let shared = Arc::clone(&self.shared);
        let sink: SetupEventSink = Arc::new(move |event| shared.show(|r| r.handle(event)));
        let screen = Arc::clone(&self.shared);
        listen(sink).with_drain_input(super::DrainInput::Screen(Arc::new(move || {
            screen.screen.watch_drain_key()
        })))
    }

    pub fn important(&self, line: &str) {
        self.shared.show(|r| r.important(line));
    }

    /// Asks `question` on the screen and waits: the picked choice's index,
    /// or `None` when the person pressed esc.
    pub fn ask(&self, question: Question) -> Option<usize> {
        self.shared.screen.ask(question)
    }

    /// Asks on the screen, reporting a closed screen separately from dismissal.
    pub fn try_ask(&self, question: Question) -> io::Result<Option<usize>> {
        self.shared.screen.try_ask(question)
    }

    /// Shows a page that can change while it is open. See [`SetupScreen::show_page`].
    #[doc(hidden)]
    pub fn show_page(&self, page: ck_ui::setup::Page, answer: ck_ui::setup::PageAnswer) -> bool {
        self.shared.screen.show_page(page, answer)
    }

    /// Leaves the terminal until the returned value is given back or dropped.
    #[doc(hidden)]
    pub fn release_terminal(&self) -> io::Result<ck_ui::setup::ReleasedTerminal> {
        self.shared.screen.release_terminal()
    }

    /// Takes that page away.
    #[doc(hidden)]
    pub fn close_page(&self) {
        self.shared.screen.close_page();
    }

    /// Asks a question for which any number of rows may be selected.
    pub fn ask_checklist(&self, checklist: ck_ui::setup::Checklist) -> Option<Vec<usize>> {
        self.shared.screen.ask_checklist(checklist)
    }

    /// Shows progress without filling the log with each progress update.
    pub fn follow_up_progress(&self, lines: Vec<String>) {
        self.shared
            .show(|renderer| renderer.follow_up_progress = lines);
    }

    pub fn check(&self) -> Result<(), String> {
        lock(&self.shared.renderer).check()
    }

    /// Shows the summary, waits for the person to close it, gives the
    /// terminal back, and prints the closing lines so the result stays in
    /// the terminal's history. `error` shows on the screen only: the caller
    /// prints it after this returns.
    pub fn finish(&self, error: Option<&str>) {
        self.shared.show(|r| {
            if let Some(error) = error {
                r.show_only(error);
            }
            r.ensure_finished();
        });
        self.shared.screen.close();
        let mut renderer = lock(&self.shared.renderer);
        let lines = if self.choice_stopping() {
            renderer.note_interrupted();
            renderer.interrupted_lines(unicode_supported())
        } else {
            renderer.closing_lines(unicode_supported())
        };
        print_lines(&lines);
    }

    fn choice_stopping(&self) -> bool {
        self.choice_stopped
            .as_ref()
            .is_some_and(|stopped| stopped.load(Ordering::Relaxed))
    }
}

fn print_lines(lines: &[String]) {
    let mut out = io::stdout().lock();
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
    let _ = out.flush();
}

/// Ctrl-C on the screen. The terminal is already restored. Setup ends the
/// way Ctrl-C ends it with the plain renderer: the interrupt goes to the
/// whole process group, so the programs setup started stop too.
fn interrupted(renderer: Option<&Mutex<ScreenRenderer>>) {
    if let Some(renderer) = renderer {
        let mut renderer = lock(renderer);
        renderer.note_interrupted();
        print_lines(&renderer.interrupted_lines(unicode_supported()));
    }
    end_interrupted(false);
}

/// Ends setup the way Ctrl-C does when nothing reads single keys. A run that
/// changes the chosen modules (`choosing`) watches for the interrupt itself and
/// first undoes what it began, so only then this returns.
pub(super) fn end_interrupted(choosing: bool) {
    #[cfg(unix)]
    {
        signal_setup_group();
        if choosing {
            return;
        }
        std::process::exit(130);
    }
    #[cfg(windows)]
    {
        let _ = choosing;
        // STATUS_CONTROL_C_EXIT, the code a console program has after Ctrl-C.
        std::process::exit(0xC000_013A_u32 as i32);
    }
    #[cfg(not(any(unix, windows)))]
    std::process::exit(130);
}

/// Interrupt setup and its foreground child programs together.
#[cfg(unix)]
pub fn signal_setup_group() {
    let _ = rustix::process::kill_current_process_group(rustix::process::Signal::INT);
}

static LENDER: std::sync::RwLock<Option<Arc<Shared>>> = std::sync::RwLock::new(None);

/// Keeps [`terminal_for_question`] working for one run.
pub struct QuestionLender {
    previous: Option<Arc<Shared>>,
}

impl Drop for QuestionLender {
    fn drop(&mut self) {
        *LENDER.write().unwrap_or_else(PoisonError::into_inner) = self.previous.take();
    }
}

/// Take the setup screen off the terminal for as long as the returned value
/// lives, because the service may ask for the password there. The screen must be
/// gone before the question can come: it reads every key, and in its terminal
/// mode the Enter key would not end the password. Does nothing without a screen,
/// or when the question appears elsewhere.
pub fn terminal_for_question() -> Option<ck_ui::setup::ReleasedTerminal> {
    let shared = LENDER
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()?;
    shared.screen.release_terminal().ok()
}

/// The renderer `ck setup` uses for one run.
pub enum SetupSession {
    Plain(TerminalSession),
    Screen(ScreenSession),
    Stream(super::SetupStream),
}

impl SetupSession {
    /// A rendered summary names work that didn't finish, even if the apply
    /// call itself returned successfully.
    #[doc(hidden)]
    pub fn summary_incomplete(&self) -> bool {
        match self {
            Self::Plain(plain) => plain.summary_incomplete(),
            Self::Screen(screen) => lock(&screen.shared.renderer).summary_incomplete(),
            Self::Stream(stream) => stream.summary_incomplete(),
        }
    }

    #[doc(hidden)]
    pub fn start_choice_terminal(verbose: bool, full_screen: bool) -> Result<Self, String> {
        Self::start_terminal(verbose, full_screen, true)
    }

    /// Ask for the complete, validated set of modules, or return `None` when left.
    #[doc(hidden)]
    pub fn ask_components(
        &self,
        checklist: &SetupChecklist,
        mut download_bytes: impl FnMut(Component) -> Option<u64>,
    ) -> Result<Option<BTreeSet<Component>>, String> {
        if let Self::Stream(stream) = self {
            return Ok(stream.ask_components(checklist, download_bytes));
        }
        let rows = checklist.rows();
        // The checklist gives each row one line. Put the descriptions where
        // the terminal can wrap them without hiding the download sizes.
        let body = checklist
            .body()
            .iter()
            .cloned()
            .chain(rows.iter().filter_map(|row| {
                row.component
                    .checklist_description()
                    .map(|description| format!("{}: {description}", part_name(row.component)))
            }))
            .collect::<Vec<_>>();
        let mut question = Checklist::new(
            "Choose modules",
            body.clone(),
            rows.iter()
                .map(|row| ChecklistRow {
                    name: part_name(row.component),
                    detail: if row.installed {
                        "installed".into()
                    } else {
                        match download_bytes(row.component) {
                            None => "size unknown".into(),
                            Some(0) => "already downloaded".into(),
                            Some(bytes) => rough_size(bytes),
                        }
                    },
                    ticked: row.ticked,
                    locked: row.locked,
                    requires: row.requires.clone(),
                })
                .collect(),
        );
        while !self.choice_stopping() {
            let answer = match self {
                Self::Screen(screen) => screen.shared.screen.ask_checklist(question.clone()),
                Self::Plain(plain) => ask_checklist(
                    question.clone(),
                    |line| plain.read_choice_line(line),
                    &mut io::stdout().lock(),
                )
                .map_err(|error| format!("could not ask which modules to install: {error}"))?,
                Self::Stream(_) => unreachable!("stream renders its own checklist"),
            };
            let Some(answer) = answer else {
                return Ok(None);
            };
            let chosen = answer
                .into_iter()
                .map(|index| rows[index].component)
                .collect();
            match checklist.validate(&chosen) {
                Ok(()) => return Ok(Some(chosen)),
                Err(SetupChoiceError::Refused(message)) => {
                    question.body = std::iter::once(message)
                        .chain(body.iter().cloned())
                        .collect();
                }
                Err(SetupChoiceError::PlanChanged) => {
                    unreachable!("validation does not observe the installation")
                }
            }
        }
        Ok(None)
    }

    /// `first` says what happens before the changes to `parts`.
    #[doc(hidden)]
    pub fn confirm_choices(
        &self,
        parts: &[SetupPart],
        first: Option<String>,
    ) -> Result<bool, String> {
        let (mut question, removing) = confirm_choice_question(parts);
        question.body.splice(0..0, first);
        match self {
            Self::Stream(stream) => {
                let mut meta = super::StreamQuestion::new("confirm_plan", "Cancel setup");
                meta.danger = removing.then_some(0);
                Ok(stream.ask(question, meta) == Some(0))
            }
            Self::Screen(screen) => Ok(screen.ask(question) == Some(0)),
            Self::Plain(plain) => plain
                .confirm_choice(&question)
                .map_err(|error| format!("could not confirm module changes: {error}")),
        }
    }

    /// Ask the plain-terminal model question, retaining the choose run's stop handling.
    #[doc(hidden)]
    pub fn ask_model_download_on_terminal(&self, question: &Question) -> io::Result<Option<usize>> {
        match self {
            Self::Plain(plain) => plain.ask_model_download(question),
            _ => Err(io::Error::other("setup run has no plain terminal renderer")),
        }
    }

    /// Asks for a password on this run's screen or terminal, also after the
    /// session's borrow has ended. `None` for the stream, which has no terminal.
    #[doc(hidden)]
    pub fn password_prompt(&self) -> Option<PasswordPrompt> {
        match self {
            Self::Plain(plain) => Some(plain.password_prompt()),
            Self::Screen(screen) => {
                let shared = Arc::clone(&screen.shared);
                Some(Arc::new(move |form| shared.screen.ask_password(form)))
            }
            Self::Stream(_) => None,
        }
    }

    /// Asks a question in the same places as [`Self::password_prompt`]. `None`
    /// for the stream.
    #[doc(hidden)]
    pub fn question_prompt(&self) -> Option<QuestionPrompt> {
        match self {
            Self::Plain(plain) => Some(plain.question_prompt()),
            Self::Screen(screen) => {
                let shared = Arc::clone(&screen.shared);
                Some(Arc::new(move |question| shared.screen.ask(question)))
            }
            Self::Stream(_) => None,
        }
    }

    #[doc(hidden)]
    pub fn choice_stopping(&self) -> bool {
        match self {
            Self::Plain(plain) => plain.choice_stopping(),
            Self::Screen(screen) => screen.choice_stopping(),
            Self::Stream(stream) => stream.stopping(),
        }
    }

    /// The full screen when `full_screen` (see [`full_screen_wanted`]) and
    /// it can start; the plain renderer otherwise.
    pub fn start(verbose: bool, full_screen: bool) -> Result<Self, String> {
        Self::start_terminal(verbose, full_screen, false)
    }

    fn start_terminal(verbose: bool, full_screen: bool, choosing: bool) -> Result<Self, String> {
        let plain = |log| {
            let terminal = TerminalSession::stdout_with_log(verbose, log);
            if choosing {
                terminal.choosing().map(Self::Plain)
            } else {
                Ok(Self::Plain(terminal))
            }
        };
        let log = SetupLog::create()?;
        if !full_screen {
            return plain(log);
        }
        match ScreenSession::start_with_log(verbose, log, choosing) {
            Ok(screen) => Ok(Self::Screen(screen)),
            Err((error, mut log)) => {
                log.line(&format!("{error}; using the plain setup renderer"))
                    .map_err(|write| {
                        format!("could not write {}: {write}", log.path().display())
                    })?;
                plain(log)
            }
        }
    }

    pub fn event_scope(&self) -> EventScope {
        match self {
            Self::Plain(session) => session.event_scope(),
            Self::Screen(session) => session.event_scope(),
            Self::Stream(session) => session.event_scope(),
        }
    }

    pub fn important(&self, line: &str) {
        match self {
            Self::Plain(session) => session.important(line),
            Self::Screen(session) => session.important(line),
            Self::Stream(session) => session.important(line),
        }
    }

    pub fn check(&self) -> Result<(), String> {
        match self {
            Self::Plain(session) => session.check(),
            Self::Screen(session) => session.check(),
            Self::Stream(_) => Ok(()),
        }
    }

    /// The plain renderer stops redrawing its rows before a follow-up that
    /// writes to the terminal itself. The screen has nothing to stop.
    pub fn freeze(&self) {
        if let Self::Plain(session) = self {
            session.freeze();
        }
    }

    /// The plain renderer stops redrawing its rows before a question, and first
    /// prints an opening that the plan hasn't shown yet. The screen has it already.
    #[doc(hidden)]
    pub fn before_question(&self) {
        if let Self::Plain(session) = self {
            session.before_question();
        }
    }

    /// The plain renderer counts the line a typed answer echoed.
    pub fn account_for_answer_line(&self) {
        if let Self::Plain(session) = self {
            session.account_for_answer_line();
        }
    }

    pub fn screen(&self) -> Option<&ScreenSession> {
        match self {
            Self::Screen(session) => Some(session),
            _ => None,
        }
    }

    pub fn stream(&self) -> Option<&super::SetupStream> {
        match self {
            Self::Stream(session) => Some(session),
            _ => None,
        }
    }

    /// Lets a foreground command own the terminal, then resumes presentation.
    pub fn with_terminal<T>(&self, run: impl FnOnce() -> T) -> io::Result<T> {
        match self {
            Self::Plain(session) => {
                session.freeze();
                Ok(run())
            }
            Self::Screen(session) => session.shared.screen.with_terminal(run),
            Self::Stream(_) => Err(io::Error::other("setup stream has no terminal")),
        }
    }

    /// Take a full screen off the terminal until the returned value is dropped.
    /// Other presentations leave the terminal as it is.
    #[doc(hidden)]
    pub fn release_terminal(&self) -> Result<Option<ck_ui::setup::ReleasedTerminal>, String> {
        self.screen()
            .map(|session| session.shared.screen.release_terminal())
            .transpose()
            .map_err(|error| format!("could not leave the setup screen: {error}"))
    }

    /// Let "Verify it's you" ask in the terminal while this run shows a full
    /// screen: [`terminal_for_question`] takes the screen away for it. Only for a
    /// command whose terminal is where the question appears.
    pub fn lend_terminal_to_questions(&self) -> QuestionLender {
        let previous = match self {
            Self::Screen(session) => {
                let shared = Arc::clone(&session.shared);
                LENDER
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .replace(shared)
            }
            _ => None,
        };
        QuestionLender { previous }
    }

    /// Ends the run's presentation. The screen waits for the person to
    /// close its summary; the plain renderer has already printed its own.
    pub fn finish(&self, error: Option<&str>) {
        if let Self::Screen(session) = self {
            session.finish(error);
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod choice_tests {
    use super::*;

    #[test]
    fn setup_choose_screen_headings_match_plan_golden() {
        use cortexkit_test_support::ScratchDir;

        let scratch = ScratchDir::new("setup-choose-screen-heading");
        let log = SetupLog::at(scratch.path().join("setup.log")).unwrap();
        let mut renderer = ScreenRenderer::new(log, false);
        renderer.choosing = true;
        let headings: Vec<_> = super::super::choice_heading_events()
            .map(|event| {
                renderer.handle(event);
                let mut view = SetupView::default();
                renderer.fill(&mut view);
                view.header
            })
            .collect();
        renderer.check().unwrap();
        assert_eq!(
            headings,
            include_str!("../../../tests/golden/setup/choose-plan-headings.txt")
                .lines()
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn setup_choose_screen_summary_counts_only_finished_plan_changes() {
        use cortexkit_test_support::ScratchDir;

        let scratch = ScratchDir::new("setup-choose-screen-summary");
        let log = SetupLog::at(scratch.path().join("setup.log")).unwrap();
        let mut renderer = ScreenRenderer::new(log, false);
        renderer.choosing = true;
        for event in super::super::choice_summary_events() {
            renderer.handle(event);
        }
        renderer.check().unwrap();
        let mut view = SetupView::default();
        renderer.fill(&mut view);
        let line = "Not finished: 2 of 3 changes finished.";
        assert_eq!(view.summary.unwrap()[0], (line.into(), Tone::Bad));
        assert!(renderer.closing_lines(true).iter().any(|text| text == line));
    }
    use crate::setup::{
        component_binaries_for_target, AlphaTarget, ComponentState, PlatformObservation,
        SetupObserved,
    };

    #[test]
    fn setup_choose_darwin_arm64_remove_all_names_each_part_in_a_bounded_sentence() {
        let target = AlphaTarget::DarwinArm64;
        let mut observed = SetupObserved::unconfigured_current_host();
        observed.platform = PlatformObservation::Supported(target);
        let installed = Component::ALL
            .into_iter()
            .filter(|&part| !component_binaries_for_target(part, target).is_empty());
        observed
            .components
            .extend(installed.map(|part| (part, ComponentState::Correct)));
        let checklist = SetupChecklist::from_observed(&observed);
        let chosen = checklist
            .rows()
            .iter()
            .filter(|row| row.locked)
            .map(|row| row.component)
            .collect();
        let plan = checklist.plan(&observed, &chosen).unwrap();
        let parts = super::super::parts(
            &observed,
            &plan,
            &checklist.request(&chosen),
            &BTreeMap::new(),
        );
        let removed = checklist
            .rows()
            .iter()
            .filter(|row| row.installed && !row.locked)
            .collect::<Vec<_>>();
        assert!(removed.len() > 5);
        let (question, danger) = confirm_choice_question(&parts);
        assert!(danger);
        assert_eq!(question.title, "Change modules?");
        assert_eq!(question.choices, ["Apply", "Cancel"]);
        assert_eq!(question.body.len(), removed.len() + 1);
        for (line, row) in question.body.iter().zip(removed) {
            assert_eq!(
                line,
                &format!("Remove {}.", super::super::part_name(row.component))
            );
        }
        assert_eq!(
            question.body.last().unwrap(),
            "Data and settings of removed parts stay on this computer."
        );
        assert!(question.body.iter().all(|line| line.chars().count() <= 500));
    }
}
