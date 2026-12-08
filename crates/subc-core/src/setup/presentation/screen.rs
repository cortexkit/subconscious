//! The full-screen renderer for interactive `ck setup`, and the choice
//! between it and the plain [`TerminalRenderer`](super::TerminalRenderer).
//!
//! [`ScreenRenderer`] consumes the same [`SetupEvent`]s as the plain
//! renderer, writes the same diagnostic log, and turns the events into the
//! `ck` terminal app's setup screen ([`ck_ui::setup::SetupView`]). The
//! engine never learns which renderer listens.

use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use ck_ui::setup::{Mark, Question, Row, SetupScreen, SetupView, Tone};

use super::{
    listen,
    render::{
        details_line, done_line, header_line, plain_part_line, rough_size, settings_line,
        unicode_supported, working_text, NOTHING_CHANGED,
    },
    EventScope, PartState, SetupEvent, SetupEventSink, SetupLog, SetupPart, TerminalSession,
    MODEL_DOWNLOAD_CONTINUES,
};
use crate::setup::model::Component;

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
        &["Your agents can find code, memories, notes and skills by what they mean, not only by exact words. It's used by code search, memory and history search, and skill search."],
        &[],
    );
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
    started: bool,
    /// A part has changed state, so the confirmation is behind us: rows
    /// not yet started read "waiting" rather than what the plan would do.
    live: bool,
    parts: Vec<SetupPart>,
    states: BTreeMap<Component, PartState>,
    total_download_bytes: u64,
    /// Notices and important lines, also printed after the screen closes.
    messages: Vec<String>,
    summary_notes: Vec<String>,
    /// Lines only the screen shows, such as an error the caller prints
    /// itself once the screen is gone.
    screen_only: Vec<String>,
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
            started: false,
            live: false,
            parts: Vec::new(),
            states: BTreeMap::new(),
            total_download_bytes: 0,
            messages: Vec::new(),
            summary_notes: Vec::new(),
            screen_only: Vec::new(),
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
        view.header = if self.started {
            header_line(
                &self.parts,
                self.removing,
                self.dry_run,
                self.total_download_bytes,
            )
        } else {
            String::new()
        };
        view.rows = self.parts.iter().map(|part| self.row(part)).collect();
        view.messages = self
            .messages
            .iter()
            .chain(&self.screen_only)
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
            PartState::Waiting if !self.live => (Mark::Planned, part.planned.clone()),
            PartState::Waiting => (Mark::Waiting, "waiting".to_string()),
            PartState::Working { phrase } | PartState::ModelDownload { phrase } => {
                (Mark::Working, working_text(part, phrase))
            }
            PartState::Done { result } => (Mark::Done, result.clone()),
            PartState::Skipped { reason } => (Mark::Skipped, reason.clone()),
            PartState::Limited { reason } => (Mark::Limited, reason.clone()),
            PartState::Failed { reason } => (Mark::Failed, reason.clone()),
        };
        Row {
            name: part.name.clone(),
            mark,
            text,
        }
    }

    fn healthy(&self) -> usize {
        self.states
            .values()
            .filter(|state| matches!(state, PartState::Done { .. }))
            .count()
    }

    /// The summary panel's lines: how many parts are healthy, each limited
    /// or failed part with its reason, the settings file, and the log.
    fn summary(&self) -> Option<Vec<(String, Tone)>> {
        let details = (details_line(self.log.path()), Tone::Quiet);
        let lines = match self.finished.as_ref()? {
            Finished::NothingChanged => vec![(NOTHING_CHANGED.to_string(), Tone::Plain), details],
            Finished::Stopped => vec![details],
            Finished::Summary { settings_path } => {
                let healthy = self.healthy();
                let failed = self
                    .states
                    .values()
                    .any(|state| matches!(state, PartState::Failed { .. }));
                let tone = if failed {
                    Tone::Bad
                } else if healthy == self.parts.len() {
                    Tone::Good
                } else {
                    Tone::Plain
                };
                let mut lines = vec![(done_line(healthy, self.parts.len(), self.removing), tone)];
                for part in &self.parts {
                    match self.states.get(&part.component) {
                        Some(PartState::Skipped { reason }) => {
                            lines.push((format!("{}: {reason}", part.name), Tone::Plain))
                        }
                        Some(PartState::Limited { reason }) => {
                            lines.push((format!("{}: {reason}", part.name), Tone::Warn))
                        }
                        Some(PartState::Failed { reason }) => {
                            lines.push((format!("{}: {reason}", part.name), Tone::Bad))
                        }
                        _ => {}
                    }
                }
                lines.extend(
                    self.summary_notes
                        .iter()
                        .map(|line| (line.clone(), Tone::Plain)),
                );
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
                let mut summary = vec![done_line(self.healthy(), self.parts.len(), self.removing)];
                for part in &self.parts {
                    if matches!(
                        self.states.get(&part.component),
                        Some(
                            PartState::Skipped { .. }
                                | PartState::Limited { .. }
                                | PartState::Failed { .. }
                        )
                    ) {
                        summary.push(self.plain_row(part.component, unicode));
                    }
                }
                summary.extend(self.summary_notes.iter().cloned());
                if !self.removing {
                    summary.push(settings_line(settings_path));
                }
                summary
            }
            Some(Finished::Stopped) | None => Vec::new(),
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
            self.dry_run,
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
}

impl ScreenSession {
    /// Takes over the terminal. Fails, leaving the terminal as it was, when
    /// the screen can't start.
    pub fn start(verbose: bool) -> Result<Self, String> {
        Self::start_with_log(verbose, SetupLog::create()?).map_err(|(error, _)| error)
    }

    fn start_with_log(verbose: bool, log: SetupLog) -> Result<Self, (String, SetupLog)> {
        let slot: Arc<Mutex<Option<Arc<Mutex<ScreenRenderer>>>>> = Arc::new(Mutex::new(None));
        let interrupt = {
            let slot = Arc::clone(&slot);
            Box::new(move || {
                let renderer = slot.lock().unwrap_or_else(PoisonError::into_inner).clone();
                interrupted(renderer.as_deref());
            })
        };
        let screen = match SetupScreen::start(interrupt) {
            Ok(screen) => screen,
            Err(error) => return Err((format!("could not open the setup screen: {error}"), log)),
        };
        let renderer = Arc::new(Mutex::new(ScreenRenderer::new(log, verbose)));
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&renderer));
        Ok(Self {
            shared: Arc::new(Shared { renderer, screen }),
        })
    }

    pub fn event_scope(&self) -> EventScope {
        let shared = Arc::clone(&self.shared);
        let sink: SetupEventSink = Arc::new(move |event| shared.show(|r| r.handle(event)));
        listen(sink)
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
        let lines = lock(&self.shared.renderer).closing_lines(unicode_supported());
        print_lines(&lines);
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
    #[cfg(unix)]
    {
        signal_setup_group();
        std::process::exit(130);
    }
    #[cfg(windows)]
    {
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

/// The renderer `ck setup` uses for one run.
pub enum SetupSession {
    Plain(TerminalSession),
    Screen(ScreenSession),
    Stream(super::SetupStream),
}

impl SetupSession {
    /// The full screen when `full_screen` (see [`full_screen_wanted`]) and
    /// it can start; the plain renderer otherwise.
    pub fn start(verbose: bool, full_screen: bool) -> Result<Self, String> {
        if !full_screen {
            return TerminalSession::stdout(verbose).map(Self::Plain);
        }
        match ScreenSession::start_with_log(verbose, SetupLog::create()?) {
            Ok(screen) => Ok(Self::Screen(screen)),
            Err((error, mut log)) => {
                log.line(&format!("{error}; using the plain setup renderer"))
                    .map_err(|write| {
                        format!("could not write {}: {write}", log.path().display())
                    })?;
                Ok(Self::Plain(TerminalSession::stdout_with_log(verbose, log)))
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
