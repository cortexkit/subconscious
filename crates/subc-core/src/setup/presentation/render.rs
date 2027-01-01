use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use super::{
    incomplete_parts, is_listening, listen, log, summary_count, unsettled_part, EventScope,
    PartState, SetupEvent, SetupEventSink, SetupPart,
};
use crate::setup::{model::Component, runtime::MACOS_DESKTOP_SIGN_IN, start_failure};
use ck_ui::setup::{Checklist, PasswordAnswer, PasswordForm, Question};

#[cfg(unix)]
use std::fs::OpenOptions;

/// The owner-only setup diagnostic log.
pub struct SetupLog {
    file: File,
    path: PathBuf,
}

impl SetupLog {
    /// The folder that holds setup's logs.
    pub(in crate::setup) fn directory() -> Result<PathBuf, String> {
        #[cfg(windows)]
        return Ok(super::super::data_directory()?.join("setup"));
        #[cfg(not(windows))]
        Ok(std::env::var_os("XDG_STATE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or(super::super::user_home()?.join(".local/state"))
            .join("cortexkit/setup"))
    }

    pub fn create() -> Result<Self, String> {
        let directory = Self::directory()?;
        super::super::file_modes::create_private_directory(&directory)?;
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
        for sequence in 0..100 {
            let suffix = if sequence == 0 {
                String::new()
            } else {
                format!("-{sequence}")
            };
            let path = directory.join(format!("setup-{stamp}{suffix}.log"));
            match Self::at(path) {
                Ok(log) => return Ok(log),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(format!("could not create {}: {error}", directory.display()))
                }
            }
        }
        Err("could not choose a unique setup log filename".into())
    }

    /// Create a particular new log. Existing files are never truncated.
    pub fn at(path: PathBuf) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            super::super::file_modes::create_private_directory(parent).map_err(io::Error::other)?;
        }
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
        };
        #[cfg(windows)]
        let file = subc_os::windows_acl::create_private_file(&path);
        #[cfg(not(any(unix, windows)))]
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path);
        Ok(Self { file: file?, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn line(&mut self, line: &str) -> io::Result<()> {
        writeln!(self.file, "{line}")
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// A terminal or stream renderer driven solely by scripted setup events.
pub struct TerminalRenderer<W: Write> {
    out: W,
    log: SetupLog,
    terminal: bool,
    unicode: bool,
    verbose: bool,
    live: bool,
    dry_run: bool,
    removing: bool,
    choosing: bool,
    started: bool,
    progress_started: bool,
    opening: Vec<String>,
    opening_shown: bool,
    compact_opening: bool,
    parts: Vec<SetupPart>,
    states: BTreeMap<Component, PartState>,
    part_logs: BTreeMap<Component, Vec<String>>,
    current_part: Option<Component>,
    total_download_bytes: u64,
    drawn_lines: usize,
    frame: usize,
    epilogue: Vec<String>,
    summary_notes: Vec<String>,
    unfinished: bool,
    health_unknown: bool,
    summary_incomplete: bool,
    details_shown: bool,
    last_prompt: Option<String>,
    error: Option<(io::ErrorKind, String)>,
}

impl<W: Write> TerminalRenderer<W> {
    pub fn new(out: W, log: SetupLog, terminal: bool, unicode: bool, verbose: bool) -> Self {
        Self {
            out,
            log,
            terminal,
            unicode,
            verbose,
            live: false,
            dry_run: false,
            removing: false,
            choosing: false,
            started: false,
            progress_started: false,
            opening: Vec::new(),
            opening_shown: false,
            compact_opening: false,
            parts: Vec::new(),
            states: BTreeMap::new(),
            part_logs: BTreeMap::new(),
            current_part: None,
            total_download_bytes: 0,
            drawn_lines: 0,
            frame: 0,
            epilogue: Vec::new(),
            summary_notes: Vec::new(),
            unfinished: false,
            health_unknown: false,
            summary_incomplete: false,
            details_shown: false,
            last_prompt: None,
            error: None,
        }
    }

    pub fn log_path(&self) -> &Path {
        self.log.path()
    }

    pub fn output(&self) -> &W {
        &self.out
    }

    pub fn check(&self) -> Result<(), String> {
        match &self.error {
            Some((kind, message)) => Err(format!("setup display failed ({kind:?}): {message}")),
            None => Ok(()),
        }
    }

    pub fn handle(&mut self, event: SetupEvent) {
        if self.error.is_some() {
            return;
        }
        if let Err(error) = self.try_handle(event) {
            self.fail(error);
        }
    }

    /// Print an early refusal both to the person and to the diagnostic log.
    pub fn important(&mut self, line: &str) {
        let result = self.visible_notice(line);
        self.record(result);
    }

    fn visible_notice(&mut self, line: &str) -> io::Result<()> {
        self.log.line(line)?;
        writeln!(self.out, "{line}")?;
        self.out.flush()
    }

    /// Include the one echoed answer line in the next terminal redraw.
    pub fn account_for_answer_line(&mut self) {
        if self.live {
            self.drawn_lines += 1;
        }
    }

    /// Stop rewriting before an independently managed prompt or follow-up UI.
    pub fn freeze(&mut self) {
        self.live = false;
        self.drawn_lines = 0;
    }

    /// Stop rewriting before a question. One that comes before the plan stands
    /// under the opening, so that the person sees why Setup asks.
    pub fn before_question(&mut self) {
        self.freeze();
        if self.started || self.opening.is_empty() || self.opening_shown {
            return;
        }
        self.opening_shown = true;
        let opening = self.opening.join("\n");
        let result = write!(self.out, "{opening}\n\n").and_then(|()| self.out.flush());
        self.record(result);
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
            } => self.start(parts, total_download_bytes, dry_run, removing),
            SetupEvent::Part { component, state } => self.change_part(component, state),
            SetupEvent::DownloadProgress {
                component,
                state,
                redraw_terminal: true,
                ..
            } => self.change_part(component, state),
            SetupEvent::DownloadProgress { .. } => Ok(()),
            SetupEvent::Prompt { sentence } => self.announce_prompt(sentence),
            SetupEvent::SettingsPrompt {
                sentence,
                other_changes,
            } => self.announce_prompt(super::prompt_with_lines(sentence, &other_changes)),
            // The plain screen leaves the announcement where it printed it.
            SetupEvent::PromptEnded => Ok(()),
            SetupEvent::SettingsProtection { line, .. } => {
                if let Some(line) = line {
                    self.log.line(&line)?;
                    self.summary_notes.push(line);
                }
                Ok(())
            }
            SetupEvent::Notice { line } => self.visible_notice(&line),
            SetupEvent::SummaryNote { line } | SetupEvent::StreamNote { line, .. } => {
                self.log.line(&line)?;
                self.summary_notes.push(line);
                Ok(())
            }
            SetupEvent::UninstallSummary { lines } => {
                for line in lines {
                    if self.started {
                        self.log.line(&line)?;
                        self.summary_notes.push(line);
                    } else {
                        self.visible_notice(&line)?;
                    }
                }
                Ok(())
            }
            SetupEvent::UnlockAfterRestart => self.handle_unlock_hint(),
            SetupEvent::RepairsFound { line } => {
                self.log.line(line)?;
                self.summary_notes.push(line.into());
                Ok(())
            }
            SetupEvent::SummaryCommand { line, command } => {
                self.log.line(&line)?;
                self.summary_notes.push(command_block(&line, &command));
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
            SetupEvent::Log { line } => self.log_line(&line),
            SetupEvent::NothingChanged => self.nothing_changed(),
            SetupEvent::Summary { settings_path } => self.summary(&settings_path),
        }
    }

    fn start(
        &mut self,
        parts: Vec<SetupPart>,
        total_download_bytes: u64,
        dry_run: bool,
        removing: bool,
    ) -> io::Result<()> {
        self.started = true;
        self.progress_started = false;
        self.dry_run = dry_run;
        self.removing = removing;
        self.total_download_bytes = total_download_bytes;
        self.states = parts
            .iter()
            .map(|part| (part.component, PartState::Waiting))
            .collect();
        self.parts = parts;
        self.live = self.terminal && !dry_run;
        self.log.line(&format!(
            "CortexKit setup: {} parts, {total_download_bytes} download bytes, dry_run={dry_run}",
            self.parts.len()
        ))?;
        let header = self.header_line();
        write!(self.out, "CortexKit setup\n{header}\n\n")?;
        if self.terminal || dry_run {
            self.draw_parts()?;
        }
        self.out.flush()
    }

    fn header_line(&self) -> String {
        if !self.opening.is_empty() {
            return self.opening.join("\n");
        }
        header_line(
            &self.parts,
            self.removing,
            self.dry_run,
            self.total_download_bytes,
            self.choosing,
        )
    }

    fn handle_unlock_hint(&mut self) -> io::Result<()> {
        self.log.line(super::UNLOCK_AFTER_RESTART)?;
        self.summary_notes.push(super::UNLOCK_AFTER_RESTART.into());
        Ok(())
    }

    fn change_part(&mut self, component: Component, state: PartState) -> io::Result<()> {
        if !self.started || self.dry_run || !self.states.contains_key(&component) {
            return Ok(());
        }
        self.progress_started = true;
        match state {
            PartState::Working { .. } | PartState::ModelDownload { .. } => {
                self.current_part = Some(component);
            }
            PartState::Done { .. }
            | PartState::InstalledWithProblem { .. }
            | PartState::InstallFailed { .. }
            | PartState::Skipped { .. }
            | PartState::Limited { .. }
            | PartState::Failed { .. } => self.current_part = None,
            PartState::Waiting => {}
        }
        let terminal_state = matches!(
            state,
            PartState::Done { .. }
                | PartState::InstalledWithProblem { .. }
                | PartState::InstallFailed { .. }
                | PartState::Skipped { .. }
                | PartState::Limited { .. }
                | PartState::Failed { .. }
        );
        let failed = matches!(state, PartState::Failed { .. });
        let append_progress = self.terminal && matches!(state, PartState::ModelDownload { .. });
        self.states.insert(component, state);
        if self.live {
            self.redraw_parts()?;
        } else if terminal_state || append_progress {
            self.write_part(component)?;
            if failed {
                self.write_failure_detail(component)?;
            }
        }
        self.out.flush()
    }

    fn log_line(&mut self, line: &str) -> io::Result<()> {
        for line in line.lines() {
            self.log.line(line)?;
            if let Some(component) = self.current_part {
                self.part_logs
                    .entry(component)
                    .or_default()
                    .push(line.to_string());
            }
            if self.verbose {
                if self.live && self.drawn_lines > 0 {
                    self.clear_parts()?;
                    writeln!(self.out, "{line}")?;
                    self.draw_parts()?;
                } else {
                    writeln!(self.out, "{line}")?;
                }
            }
        }
        self.out.flush()
    }

    fn announce_prompt(&mut self, sentence: String) -> io::Result<()> {
        self.log.line(&sentence)?;
        if self.last_prompt.as_deref() == Some(&sentence) {
            return Ok(());
        }
        self.last_prompt = Some(sentence.clone());
        if self.live {
            // A child may print an unknown number of prompt lines. Preserve the
            // current screen and use append-only output after this point.
            self.clear_parts()?;
            self.draw_parts()?;
            self.freeze();
        }
        write!(self.out, "\n{sentence}\n")?;
        self.epilogue.push(String::new());
        self.epilogue.push(sentence);
        self.out.flush()
    }

    fn nothing_changed(&mut self) -> io::Result<()> {
        self.freeze();
        write!(self.out, "\n{NOTHING_CHANGED}\n")?;
        self.epilogue.push(String::new());
        self.epilogue.push(NOTHING_CHANGED.into());
        self.write_details()
    }

    fn summary(&mut self, settings_path: &Path) -> io::Result<()> {
        if self.dry_run {
            return self.nothing_changed();
        }
        self.freeze();
        self.summary_incomplete = self.unfinished
            || self.health_unknown
            || incomplete_parts(&self.parts, &self.states, self.choosing);
        writeln!(self.out)?;
        self.epilogue.push(String::new());
        if !self.health_unknown {
            let line = summary_done_line(
                summary_count(&self.parts, &self.states, self.choosing, self.removing),
                self.summary_incomplete,
                self.removing,
                self.choosing,
            );
            writeln!(self.out, "{line}")?;
            self.epilogue.push(line);
        }
        for part in &self.parts {
            let state = self.states.get(&part.component);
            if let Some(line) = unsettled_part(part, state, self.choosing) {
                writeln!(self.out, "{line}")?;
                self.epilogue.push(line);
            }
            if let Some(
                PartState::InstalledWithProblem { sentence, .. }
                | PartState::InstallFailed { sentence, .. },
            ) = state
            {
                writeln!(self.out, "{sentence}")?;
                self.epilogue.push(sentence.clone());
            }
            if matches!(
                state,
                Some(
                    PartState::Skipped { .. }
                        | PartState::Limited { .. }
                        | PartState::Failed { .. }
                )
            ) {
                let line = self.part_line(part.component);
                writeln!(self.out, "{line}")?;
                self.epilogue.push(line);
            }
        }
        for line in &self.summary_notes {
            writeln!(self.out, "{line}")?;
            self.epilogue.push(line.clone());
        }
        if !self.removing {
            let settings = settings_line(settings_path);
            writeln!(self.out, "{settings}")?;
            self.epilogue.push(settings);
        }
        self.write_details()?;
        self.log.flush()
    }

    fn write_failure_detail(&mut self, component: Component) -> io::Result<()> {
        // These sentences replace the service manager's diagnostic on screen.
        // The commands and their output remain in the setup log.
        if matches!(self.states.get(&component), Some(PartState::Failed { reason })
            if reason.starts_with(MACOS_DESKTOP_SIGN_IN) || start_failure::tells_why(reason))
        {
            return self.write_details();
        }
        if let Some(lines) = self.part_logs.get(&component) {
            for line in lines.iter().rev().take(10).rev() {
                let line = format!("    {line}");
                writeln!(self.out, "{line}")?;
                self.epilogue.push(line);
            }
        }
        self.write_details()
    }

    fn write_details(&mut self) -> io::Result<()> {
        if self.details_shown {
            return Ok(());
        }
        self.details_shown = true;
        let line = details_line(self.log.path());
        writeln!(self.out, "{line}")?;
        self.epilogue.push(line);
        self.out.flush()
    }

    fn redraw_parts(&mut self) -> io::Result<()> {
        self.clear_parts()?;
        self.draw_parts()
    }

    fn clear_parts(&mut self) -> io::Result<()> {
        if self.drawn_lines > 0 {
            write!(self.out, "\r\x1b[{}F\x1b[J", self.drawn_lines)?;
            self.drawn_lines = 0;
        }
        Ok(())
    }

    fn draw_parts(&mut self) -> io::Result<()> {
        if self.compact_opening && !self.progress_started && !self.dry_run {
            return Ok(());
        }
        for part in &self.parts {
            writeln!(self.out, "{}", self.part_line(part.component))?;
            self.drawn_lines += 1;
        }
        self.out.flush()
    }

    fn write_part(&mut self, component: Component) -> io::Result<()> {
        writeln!(self.out, "{}", self.part_line(component))
    }

    fn part_line(&self, component: Component) -> String {
        plain_part_line(
            &self.parts,
            &self.states,
            component,
            if self.dry_run {
                PlanRows::DryRun
            } else if self.live && !self.progress_started {
                PlanRows::Confirm
            } else {
                PlanRows::Progress
            },
            self.unicode,
            self.frame,
        )
    }

    fn tick(&mut self) {
        if !self.live
            || !self.states.values().any(|state| {
                matches!(
                    state,
                    PartState::Working { .. } | PartState::ModelDownload { .. }
                )
            })
        {
            return;
        }
        self.frame += 1;
        if self.error.is_none() {
            if let Err(error) = self.redraw_parts() {
                self.fail(error);
            }
        }
    }

    /// The logical final TTY screen, without the intermediate redraw transcript.
    #[cfg(test)]
    fn final_screen(&self) -> String {
        let mut lines = vec![
            "CortexKit setup".to_string(),
            self.header_line(),
            String::new(),
        ];
        lines.extend(self.parts.iter().map(|part| self.part_line(part.component)));
        lines.extend(self.epilogue.iter().cloned());
        let mut rendered = lines.join("\n");
        rendered.push('\n');
        rendered
    }

    fn record(&mut self, result: io::Result<()>) {
        if let Err(error) = result {
            self.fail(error);
        }
    }

    fn fail(&mut self, error: io::Error) {
        if error.kind() == io::ErrorKind::BrokenPipe {
            // Match ck's other screens: a reader closing early is success.
            let _ = crate::cli_output::stdout_result(Err(error));
            return;
        }
        self.error = Some((error.kind(), error.to_string()));
    }
}

fn megabytes(bytes: u64) -> u64 {
    bytes.div_ceil(1_000_000)
}

/// Redraw one terminal row. Leave room for a trailing count or key hint.
#[doc(hidden)]
pub fn waiting_line(line: &str, suffix: Option<&str>, newline: bool) -> String {
    let width =
        crossterm::terminal::size().map_or(100, |(width, _)| width.saturating_sub(1) as usize);
    let text = if let Some(suffix) = suffix.filter(|s| ck_ui::draw::width(s) + 1 < width) {
        let body = line.strip_suffix(suffix).unwrap_or(line).trim_end();
        format!(
            "{} {suffix}",
            ck_ui::draw::trunc(body, width - ck_ui::draw::width(suffix) - 1)
        )
    } else {
        ck_ui::draw::trunc(line, width).to_string()
    };
    format!("\r\x1b[2K{text}{}", if newline { "\r\n" } else { "" })
}

/// A rough size for people: "1.2 GB" from a gigabyte up, whole megabytes below.
pub fn rough_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
    } else {
        format!("{} MB", megabytes(bytes))
    }
}

/// The Local AI Engine row while its model downloads, e.g. "downloading the model, 600 MB of 1.2 GB".
#[doc(hidden)]
pub fn model_download_progress_text(done: u64, total: u64) -> String {
    format!(
        "downloading the model, {} of {}",
        rough_size(done),
        rough_size(total)
    )
}

pub fn ask_model_download(
    question: &Question,
    input: &mut impl io::BufRead,
    output: &mut impl Write,
) -> io::Result<Option<usize>> {
    ask_model_download_with(question, |line| input.read_line(line), output)
}

fn ask_model_download_with(
    question: &Question,
    read_line: impl FnMut(&mut String) -> io::Result<usize>,
    output: &mut impl Write,
) -> io::Result<Option<usize>> {
    writeln!(output, "{}.", question.title)?;
    for line in &question.body {
        writeln!(output, "{line}")?;
    }
    ask_numbered_answer(question, read_line, output)
}

/// Asks a question with a heading and prose, wrapped to the terminal width.
pub fn ask_paragraph_question(
    question: &ck_ui::setup::Question,
    columns: u16,
    input: &mut impl io::BufRead,
    output: &mut impl Write,
) -> io::Result<Option<usize>> {
    use ck_ui::screens::upgrade::wrap_verbatim;

    writeln!(output, "{}\n", question.title)?;
    for paragraph in &question.body {
        for line in wrap_verbatim(paragraph, usize::from(columns)) {
            writeln!(output, "{}", line.trim_end())?;
        }
    }
    writeln!(output)?;
    ask_numbered_answer(question, |line| input.read_line(line), output)
}

fn ask_numbered_answer(
    question: &ck_ui::setup::Question,
    mut read_line: impl FnMut(&mut String) -> io::Result<usize>,
    output: &mut impl Write,
) -> io::Result<Option<usize>> {
    for (index, choice) in question.choices.iter().enumerate() {
        writeln!(output, "  {}. {choice}", index + 1)?;
        for line in question.choice_detail(index) {
            writeln!(output, "     {line}")?;
        }
    }
    loop {
        write!(output, "Choose an answer [{}]: ", question.selected + 1)?;
        output.flush()?;
        let mut answer = String::new();
        if read_line(&mut answer)? == 0 {
            return Ok(None);
        }
        let answer = answer.trim();
        if answer.is_empty() {
            return Ok(Some(question.selected));
        }
        if let Ok(index) = answer.parse::<usize>() {
            if (1..=question.choices.len()).contains(&index) {
                return Ok(Some(index - 1));
            }
        }
        writeln!(output, "Enter one of the numbers above.")?;
    }
}

fn print_checklist(checklist: &Checklist, output: &mut impl Write) -> io::Result<()> {
    for (index, row) in checklist.rows().iter().enumerate() {
        let mark = if row.ticked { 'x' } else { ' ' };
        let lock = if row.locked { " (locked)" } else { "" };
        writeln!(
            output,
            "  {}. [{mark}] {} — {}{lock}",
            index + 1,
            row.name,
            row.detail
        )?;
    }
    writeln!(
        output,
        "Enter numbers to toggle, Enter to continue, or q to leave."
    )
}

pub(super) fn ask_checklist(
    mut checklist: Checklist,
    mut read_line: impl FnMut(&mut String) -> io::Result<usize>,
    output: &mut impl Write,
) -> io::Result<Option<Vec<usize>>> {
    writeln!(output, "{}", checklist.title)?;
    for line in &checklist.body {
        writeln!(output, "{line}")?;
    }
    print_checklist(&checklist, output)?;
    loop {
        output.flush()?;
        let mut line = String::new();
        if read_line(&mut line)? == 0 || line.trim() == "q" {
            return Ok(None);
        }
        if line.trim().is_empty() {
            return Ok(Some(checklist.ticked()));
        }
        let indexes: Option<Vec<_>> = line
            .split_whitespace()
            .map(|number| number.parse::<usize>().ok()?.checked_sub(1))
            .collect();
        match indexes
            .ok_or_else(|| checklist.number_hint())
            .and_then(|indexes| checklist.toggle(&indexes))
        {
            Ok(status) => {
                writeln!(output, "{status}")?;
                print_checklist(&checklist, output)?;
            }
            Err(error) => writeln!(output, "{error}")?,
        }
    }
}

fn confirm_choice(
    question: &Question,
    read_line: impl FnOnce(&mut String) -> io::Result<usize>,
    output: &mut impl Write,
) -> io::Result<bool> {
    writeln!(output, "{}", question.title)?;
    for line in &question.body {
        writeln!(output, "{line}")?;
    }
    write!(output, "Apply changes? [y/N] ")?;
    output.flush()?;
    let mut line = String::new();
    read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Asks for a password on this process's terminal, outside the full screen.
#[doc(hidden)]
pub fn ask_password(form: PasswordForm, output: &mut impl Write) -> io::Result<PasswordAnswer> {
    let columns = terminal_size::terminal_size().map_or(80, |(width, _)| width.0);
    ck_ui::setup::ask_password_on_terminal(
        form,
        columns,
        if unicode_supported() { '•' } else { '*' },
        &mut ck_ui::setup::TerminalInput,
        &mut ck_ui::app::CrosstermRawMode,
        output,
    )
}

/// The last line of a dry run, and of a run the person declined.
pub(super) const NOTHING_CHANGED: &str = "Nothing was changed.";

/// The line under the title that says what setup does.
pub(super) fn header_line(
    parts: &[SetupPart],
    removing: bool,
    dry_run: bool,
    total_download_bytes: u64,
    choosing: bool,
) -> String {
    if choosing {
        return choice_header(parts, dry_run, total_download_bytes);
    }
    let count = parts.len();
    let word = part_word(count);
    let action = match (removing, dry_run) {
        (true, true) => "This would remove",
        (true, false) => "This removes",
        (false, true) => "This would install",
        (false, false) => "This installs",
    };
    if removing {
        format!("{action} CortexKit: {count} {word}.")
    } else {
        format!(
            "{action} CortexKit: {count} {word}, about {} MB to download.",
            megabytes(total_download_bytes)
        )
    }
}

fn part_word(count: usize) -> &'static str {
    if count == 1 {
        "part"
    } else {
        "parts"
    }
}

fn choice_header(parts: &[SetupPart], dry_run: bool, download_bytes: u64) -> String {
    let added = parts.iter().filter(|part| part.action == "install").count();
    let removed = parts.iter().filter(|part| part.action == "remove").count();
    let (add, remove, change) = if dry_run {
        ("would add", "would remove", "would change")
    } else {
        ("adds", "removes", "changes")
    };
    let action = match (added, removed) {
        (0, 0) => format!("{change} CortexKit parts"),
        (0, removed) => format!("{remove} {removed} {}", part_word(removed)),
        (added, 0) => format!("{add} {added} {}", part_word(added)),
        (added, removed) => format!(
            "{add} {added} {} and {} {removed}",
            part_word(added),
            if dry_run { "remove" } else { "removes" },
        ),
    };
    if download_bytes == 0 {
        format!("This {action}.")
    } else {
        format!(
            "This {action}, about {} MB to download.",
            megabytes(download_bytes)
        )
    }
}

/// The summary's first line. With a failed part it never starts with "Done.",
/// however many parts are healthy.
pub(super) fn summary_done_line(
    (healthy, total): (usize, usize),
    failed: bool,
    removing: bool,
    choosing: bool,
) -> String {
    let outcome = if failed { "Not finished:" } else { "Done." };
    let what = match (choosing, removing) {
        (true, _) => "changes finished",
        (false, true) => "parts were removed",
        (false, false) => "parts are installed and healthy",
    };
    format!("{outcome} {healthy} of {total} {what}.")
}

/// A sentence and the command that it announces, with a blank line around each, so
/// that the command can be copied whole.
#[doc(hidden)]
pub fn command_block(line: &str, command: &str) -> String {
    format!("\n{line}\n\n{command}\n")
}

pub(super) fn settings_line(settings_path: &Path) -> String {
    format!(
        "Your settings file is at {}.",
        super::super::components::display_home_path(settings_path)
    )
}

pub(super) fn details_line(log: &Path) -> String {
    format!(
        "Details: {}",
        super::super::components::display_home_path(log)
    )
}

/// A working part's state text: a download names its size when the plan
/// knows it.
pub(super) fn working_text(part: &SetupPart, phrase: &str) -> String {
    if phrase == "downloading" && part.download_bytes > 0 {
        format!("downloading {} MB", megabytes(part.download_bytes))
    } else {
        phrase.to_string()
    }
}

#[derive(Clone, Copy)]
pub(super) enum PlanRows {
    DryRun,
    Confirm,
    Progress,
}

/// One part's row as plain text: its mark, its name padded to the longest
/// name, and its state text.
pub(super) fn plain_part_line(
    parts: &[SetupPart],
    states: &BTreeMap<Component, PartState>,
    component: Component,
    mode: PlanRows,
    unicode: bool,
    frame: usize,
) -> String {
    let Some(part) = parts.iter().find(|part| part.component == component) else {
        return String::new();
    };
    let width = parts
        .iter()
        .map(|part| part.name.chars().count())
        .max()
        .unwrap_or(0);
    let mark = |ascii: &str| -> String {
        match (unicode, ascii) {
            (true, "ok") => "✓".into(),
            (true, "x") => "✗".into(),
            _ => ascii.into(),
        }
    };
    let state = states.get(&component).unwrap_or(&PartState::Waiting);
    let (mark, text) = match state {
        _ if matches!(mode, PlanRows::DryRun) => (mark("-"), part.planned.clone()),
        PartState::Waiting if matches!(mode, PlanRows::Confirm) => {
            (mark("-"), part.confirmation_text())
        }
        PartState::Waiting => (mark("-"), "waiting".to_string()),
        PartState::Working { phrase } | PartState::ModelDownload { phrase } => {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let spinner = if unicode {
                FRAMES[frame % FRAMES.len()]
            } else {
                "-"
            };
            (spinner.to_string(), working_text(part, phrase))
        }
        PartState::Done { result } => (mark("ok"), result.clone()),
        PartState::InstalledWithProblem { .. } => (mark("!"), "installed".into()),
        PartState::InstallFailed { kept, .. } => (
            mark("x"),
            if *kept {
                "repair failed"
            } else {
                "not installed"
            }
            .into(),
        ),
        PartState::Skipped { reason, .. } => (mark("-"), reason.clone()),
        PartState::Limited { reason } => (mark("!"), reason.clone()),
        PartState::Failed { reason } => (mark("x"), reason.clone()),
    };
    format!("  {mark:<2} {name:<width$}  {text}", name = part.name)
}

/// Owns the stdout renderer and its spinner while setup runs on the caller.
pub struct TerminalSession {
    renderer: Arc<Mutex<TerminalRenderer<io::Stdout>>>,
    stop: Arc<AtomicBool>,
    spinner: Option<thread::JoinHandle<()>>,
    choice_input: Option<ChoiceInput>,
}

impl TerminalSession {
    pub fn stdout(verbose: bool) -> Result<Self, String> {
        Ok(Self::stdout_with_log(verbose, SetupLog::create()?))
    }

    pub(super) fn stdout_with_log(verbose: bool, log: SetupLog) -> Self {
        let terminal = io::stdout().is_terminal();
        let unicode = unicode_supported();
        // Older Windows console builds cannot reliably redraw with terminal
        // control sequences. They still get append-only output and plain ASCII marks.
        let terminal = terminal && (!cfg!(windows) || unicode);
        let renderer = Arc::new(Mutex::new(TerminalRenderer::new(
            io::stdout(),
            log,
            terminal,
            unicode,
            verbose,
        )));
        let stop = Arc::new(AtomicBool::new(false));
        let spinner = terminal.then(|| {
            let renderer = Arc::clone(&renderer);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(100));
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    renderer
                        .lock()
                        .expect("setup renderer lock poisoned")
                        .tick();
                }
            })
        });
        Self {
            renderer,
            stop,
            spinner,
            choice_input: None,
        }
    }

    pub(super) fn choosing(mut self) -> Result<Self, String> {
        self.choice_input = Some(
            ChoiceInput::start()
                .map_err(|error| format!("could not watch for Ctrl-C during setup: {error}"))?,
        );
        self.renderer
            .lock()
            .expect("setup renderer lock poisoned")
            .choosing = true;
        Ok(self)
    }

    pub(super) fn choice_stopping(&self) -> bool {
        self.choice_input
            .as_ref()
            .is_some_and(ChoiceInput::stopping)
    }

    pub(super) fn read_choice_line(&self, line: &mut String) -> io::Result<usize> {
        self.choice_input
            .as_ref()
            .expect("choice input for --choose")
            .read_line(line)
    }

    pub(super) fn confirm_choice(&self, question: &Question) -> io::Result<bool> {
        self.freeze();
        confirm_choice(
            question,
            |line| self.read_choice_line(line),
            &mut io::stdout().lock(),
        )
    }

    /// How this terminal asks for a password: under the rows, which stay as they
    /// are from then on.
    pub(super) fn password_prompt(&self) -> crate::setup::vault_password::PasswordPrompt {
        let renderer = Arc::clone(&self.renderer);
        let choosing = self.choice_input.is_some();
        Arc::new(move |form| {
            renderer
                .lock()
                .expect("setup renderer lock poisoned")
                .before_question();
            match ask_password(form, &mut io::stdout().lock()) {
                Ok(PasswordAnswer::Entered(password)) => Some(password),
                Ok(PasswordAnswer::Interrupted) => {
                    super::screen::end_interrupted(choosing);
                    None
                }
                Err(error) => {
                    log(format!("could not ask for the password: {error}"));
                    None
                }
            }
        })
    }

    /// How this terminal asks a question in the middle of a part, with the rows
    /// as they are from then on.
    pub(super) fn question_prompt(&self) -> crate::setup::vault_password::QuestionPrompt {
        let renderer = Arc::clone(&self.renderer);
        Arc::new(move |question| {
            renderer
                .lock()
                .expect("setup renderer lock poisoned")
                .before_question();
            let columns = terminal_size::terminal_size().map_or(80, |(width, _)| width.0);
            ask_paragraph_question(
                &question,
                columns,
                &mut io::stdin().lock(),
                &mut io::stdout().lock(),
            )
            .unwrap_or_else(|error| {
                log(format!("could not ask: {error}"));
                None
            })
        })
    }

    pub(super) fn ask_model_download(&self, question: &Question) -> io::Result<Option<usize>> {
        let answer = if self.choice_input.is_some() {
            ask_model_download_with(
                question,
                |line| self.read_choice_line(line),
                &mut io::stdout().lock(),
            )
        } else {
            ask_model_download(question, &mut io::stdin().lock(), &mut io::stdout().lock())
        };
        self.account_for_answer_line();
        answer
    }

    pub fn event_scope(&self) -> EventScope {
        let renderer = Arc::clone(&self.renderer);
        let sink: SetupEventSink = Arc::new(move |event| {
            renderer
                .lock()
                .expect("setup renderer lock poisoned")
                .handle(event);
        });
        let scope = listen(sink);
        if io::stdin().is_terminal() && io::stdout().is_terminal() {
            scope.with_drain_input(super::DrainInput::Plain(
                self.choice_input
                    .as_ref()
                    .map(|input| Arc::clone(&input.stopped)),
            ))
        } else {
            scope
        }
    }

    pub fn important(&self, line: &str) {
        self.renderer
            .lock()
            .expect("setup renderer lock poisoned")
            .important(line);
    }

    pub fn account_for_answer_line(&self) {
        self.renderer
            .lock()
            .expect("setup renderer lock poisoned")
            .account_for_answer_line();
    }

    pub fn freeze(&self) {
        self.renderer
            .lock()
            .expect("setup renderer lock poisoned")
            .freeze();
    }

    pub(super) fn before_question(&self) {
        self.renderer
            .lock()
            .expect("setup renderer lock poisoned")
            .before_question();
    }

    pub fn check(&self) -> Result<(), String> {
        self.renderer
            .lock()
            .expect("setup renderer lock poisoned")
            .check()
    }

    pub(super) fn summary_incomplete(&self) -> bool {
        self.renderer
            .lock()
            .expect("setup renderer lock poisoned")
            .summary_incomplete
    }
}

struct ChoiceInput {
    stopped: Arc<AtomicBool>,
    listener: tokio::task::JoinHandle<()>,
}

impl ChoiceInput {
    fn start() -> io::Result<Self> {
        let stopped = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        #[cfg(windows)]
        let mut signal = tokio::signal::windows::ctrl_c()?;
        let flag = Arc::clone(&stopped);
        let listener = tokio::spawn(async move {
            if signal.recv().await.is_some() {
                flag.store(true, Ordering::Relaxed);
            }
        });
        Ok(Self { stopped, listener })
    }

    fn stopping(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    fn read_line(&self, line: &mut String) -> io::Result<usize> {
        if self.stopping() {
            return Ok(0);
        }
        // A cooked terminal read can stay blocked after Ctrl-C. Wait for the
        // reader or for the stop flag; a stopped run never asks for input again.
        let (send, receive) = std::sync::mpsc::channel();
        thread::Builder::new()
            .name("ck-setup-answer".into())
            .spawn(move || {
                let mut answer = String::new();
                let result = io::stdin()
                    .read_line(&mut answer)
                    .map(|size| (size, answer));
                let _ = send.send(result);
            })?;
        while !self.stopping() {
            match receive.recv_timeout(Duration::from_millis(100)) {
                Ok(result) => {
                    let (size, answer) = result?;
                    line.push_str(&answer);
                    return Ok(size);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("the setup input reader closed"));
                }
            }
        }
        Ok(0)
    }
}

impl Drop for ChoiceInput {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(spinner) = self.spinner.take() {
            let _ = spinner.join();
        }
        if let Ok(mut renderer) = self.renderer.lock() {
            let _ = renderer.log.flush();
            let _ = renderer.out.flush();
        }
    }
}

#[cfg(windows)]
pub(super) fn unicode_supported() -> bool {
    // Windows Terminal handles the Unicode marks. Other consoles use plain
    // marks rather than relying on the console's current text encoding.
    std::env::var_os("WT_SESSION").is_some()
}

#[cfg(not(windows))]
pub(super) fn unicode_supported() -> bool {
    if std::env::var("TERM").is_ok_and(|term| term == "dumb") {
        return false;
    }
    let locale = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_CTYPE"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    !matches!(locale.as_str(), "C" | "POSIX")
}

pub(crate) fn diagnostic(line: String) {
    if is_listening() {
        log(line);
    } else {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::presentation::{PartState, SetupPart};
    use cortexkit_test_support::ScratchDir;

    fn part(component: Component, name: &str, bytes: u64) -> SetupPart {
        SetupPart {
            component,
            name: name.into(),
            planned: "would install".into(),
            download_bytes: bytes,
            limit: None,
            action: "install",
            version: None,
            from_version: None,
        }
    }

    fn parts() -> Vec<SetupPart> {
        vec![
            part(Component::Core, "CortexKit (subconscious)", 12_000_000),
            part(
                Component::Claustrum,
                "Credential Vault (claustrum)",
                4_000_000,
            ),
            part(Component::Account, "CortexKit account", 200_000),
            part(Component::Broca, "Model Runner (broca)", 8_000_000),
        ]
    }

    fn renderer(scratch: &ScratchDir, terminal: bool) -> TerminalRenderer<Vec<u8>> {
        let log = SetupLog::at(scratch.path().join("setup/setup-20261204T171500Z.log")).unwrap();
        TerminalRenderer::new(Vec::new(), log, terminal, true, false)
    }

    fn started(renderer: &mut TerminalRenderer<Vec<u8>>, dry_run: bool) {
        renderer.handle(SetupEvent::Started {
            parts: parts(),
            total_download_bytes: 24_200_000,
            dry_run,
            removing: false,
        });
    }

    fn successful_events(renderer: &mut TerminalRenderer<Vec<u8>>) {
        started(renderer, false);
        for (component, phrase, result) in [
            (Component::Core, "starting", "installed, running"),
            (Component::Claustrum, "protecting credentials", "installed"),
            (Component::Account, "downloading", "installed"),
            (Component::Broca, "downloading", "installed"),
        ] {
            renderer.handle(SetupEvent::Part {
                component,
                state: PartState::Working {
                    phrase: phrase.into(),
                },
            });
            renderer.handle(SetupEvent::Log {
                line: "detailed engine output".into(),
            });
            renderer.handle(SetupEvent::Part {
                component,
                state: PartState::Done {
                    result: result.into(),
                },
            });
        }
        renderer.handle(SetupEvent::Summary {
            settings_path: PathBuf::from("~/.config/cortexkit/subc.jsonc"),
        });
        renderer.check().unwrap();
    }

    /// The goldens show paths the way macOS and Linux do; Windows shows the same
    /// paths with its own separator.
    fn golden_paths(shown: &str, log: &Path) -> String {
        shown
            .replace(
                &crate::setup::components::display_home_path(log),
                "~/.local/state/cortexkit/setup/setup-20261204T171500Z.log",
            )
            .replace(
                r"~\.config\cortexkit\subc.jsonc",
                "~/.config/cortexkit/subc.jsonc",
            )
    }

    fn normalized(renderer: &TerminalRenderer<Vec<u8>>) -> String {
        golden_paths(
            &String::from_utf8(renderer.output().clone()).unwrap(),
            renderer.log.path(),
        )
    }

    fn choose_checklist_fixture() -> Checklist {
        use ck_ui::setup::ChecklistRow;

        let rows = [
            ("CortexKit (subconscious)", "installed", true, true, vec![]),
            (
                "Credential Vault (claustrum)",
                "installed",
                true,
                true,
                vec![],
            ),
            ("CortexKit account", "installed", true, true, vec![1]),
            ("Search Index (entorhinal)", "8 MB", true, false, vec![]),
            (
                "Service Connections (plexus)",
                "installed",
                true,
                false,
                vec![3],
            ),
            ("Local AI Engine (synapse)", "1.2 GB", false, false, vec![]),
            ("Model Runner (broca)", "12 MB", false, false, vec![]),
        ]
        .into_iter()
        .map(|(name, detail, ticked, locked, requires)| ChecklistRow {
            name: name.into(),
            detail: detail.into(),
            ticked,
            locked,
            requires,
        })
        .collect();
        Checklist::new("Choose modules", vec![], rows)
    }

    #[test]
    fn setup_choose_plain_checklist_matches_toggle_and_error_transcript() {
        use std::io::BufRead;

        let mut out = Vec::new();
        let mut input = "6 7\n6 3\n7 99\n4\n\n".as_bytes();
        let answer = ask_checklist(
            choose_checklist_fixture(),
            |line| input.read_line(line),
            &mut out,
        )
        .unwrap();
        assert_eq!(answer, Some(vec![0, 1, 2, 5, 6]));
        assert_eq!(
            out,
            include_bytes!("../../../tests/golden/setup/choose-checklist.txt")
        );
    }

    #[test]
    fn setup_choose_plain_checklist_matches_leave_transcript() {
        use std::io::BufRead;

        for mut input in ["q\n".as_bytes(), "".as_bytes()] {
            let mut out = Vec::new();
            let answer = ask_checklist(
                choose_checklist_fixture(),
                |line| input.read_line(line),
                &mut out,
            )
            .unwrap();
            assert_eq!(answer, None);
            assert_eq!(
                out,
                include_bytes!("../../../tests/golden/setup/choose-leave.txt")
            );
        }
    }

    #[test]
    fn a_failed_step_outside_the_plan_keeps_the_plain_summary_from_saying_done() {
        for unfinished in [false, true] {
            let scratch = ScratchDir::new("setup-render-unfinished");
            let mut renderer = renderer(&scratch, false);
            let parts = parts();
            renderer.handle(SetupEvent::Started {
                parts: parts.clone(),
                total_download_bytes: 0,
                dry_run: false,
                removing: false,
            });
            for part in parts {
                renderer.handle(SetupEvent::Part {
                    component: part.component,
                    state: PartState::Done {
                        result: "already current".into(),
                    },
                });
            }
            if unfinished {
                renderer.handle(SetupEvent::Unfinished);
            }
            renderer.handle(SetupEvent::Summary {
                settings_path: PathBuf::from("subc.jsonc"),
            });
            let text = normalized(&renderer);
            assert_eq!(text.contains("\nNot finished: "), unfinished, "{text}");
            assert_eq!(text.contains("\nDone. "), !unfinished, "{text}");
        }
    }

    #[test]
    fn setup_choose_plain_summary_counts_only_finished_plan_changes() {
        let scratch = ScratchDir::new("setup-choose-plain-summary");
        let mut renderer = renderer(&scratch, false);
        renderer.choosing = true;
        for event in super::super::choice_summary_events() {
            renderer.handle(event);
        }
        renderer.check().unwrap();
        assert!(normalized(&renderer).contains("\nNot finished: 2 of 3 changes finished.\n"));
    }

    #[test]
    fn setup_choose_plain_headings_match_plan_golden() {
        let scratch = ScratchDir::new("setup-choose-plain-heading");
        let mut renderer = renderer(&scratch, false);
        renderer.choosing = true;
        for event in super::super::choice_heading_events() {
            renderer.handle(event);
        }
        renderer.check().unwrap();
        assert_eq!(
            normalized(&renderer)
                .lines()
                .filter(|line| line.starts_with("This "))
                .collect::<Vec<_>>(),
            include_str!("../../../tests/golden/setup/choose-plan-headings.txt")
                .lines()
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn model_download_question_matches_plain_golden_and_defaults_to_the_recommendation() {
        use crate::setup::presentation::{model_download_question, SearchModelChoice};

        let question = model_download_question(&[SearchModelChoice {
            label: "Any language",
            bytes: 2_406_021_959,
            models: "Qwen3 Embedding 0.6B + Qwen3 Reranker 0.6B, from huggingface.co, published by Qwen (Alibaba Cloud).".into(),
            has_reranker: true,
        }]);
        let expected =
            include_str!("../../../tests/golden/setup/model-question.txt").trim_end_matches('\n');
        for (input, download) in [
            ("\n", Some(0)),
            ("2\n", Some(1)),
            ("1\n", Some(0)),
            ("", None),
        ] {
            let mut out = Vec::new();
            assert_eq!(
                ask_model_download(&question, &mut input.as_bytes(), &mut out).unwrap(),
                download
            );
            assert_eq!(out.strip_suffix(b" ").unwrap(), expected.as_bytes());
        }
    }

    #[test]
    fn model_download_progress_matches_plain_golden_after_the_rows_freeze() {
        let scratch = ScratchDir::new("setup-model-progress");
        let mut renderer = renderer(&scratch, true);
        renderer.handle(SetupEvent::Started {
            parts: vec![part(
                Component::Synapse,
                "Local AI Engine (synapse)",
                24_000_000,
            )],
            total_download_bytes: 24_000_000,
            dry_run: false,
            removing: false,
        });
        renderer.freeze();
        let start = renderer.output().len();
        for phrase in [
            "queued",
            "downloading the model, 600 MB of 1.2 GB",
            "verifying",
        ] {
            renderer.handle(SetupEvent::Part {
                component: Component::Synapse,
                state: PartState::ModelDownload {
                    phrase: phrase.into(),
                },
            });
        }
        renderer.handle(SetupEvent::Part {
            component: Component::Synapse,
            state: PartState::Done {
                result: "search models ready".into(),
            },
        });
        renderer.check().unwrap();
        assert_eq!(
            &renderer.output()[start..],
            include_bytes!("../../../tests/golden/setup/model-progress.txt")
        );
    }

    #[test]
    fn successful_tty_install_matches_final_screen_golden() {
        let scratch = ScratchDir::new("setup-render-tty-success");
        let mut renderer = renderer(&scratch, true);
        successful_events(&mut renderer);
        let output = normalized(&renderer);
        assert!(
            output.contains("\x1b["),
            "TTY output must redraw live lines"
        );
        assert!(output.contains("⠋"), "working parts use a spinner");
        let final_screen = golden_paths(&renderer.final_screen(), renderer.log.path());
        assert_eq!(
            final_screen,
            include_str!("../../../tests/golden/setup/install-tty.txt")
        );
    }

    #[test]
    fn successful_non_tty_install_matches_golden_without_ansi() {
        let scratch = ScratchDir::new("setup-render-pipe-success");
        let mut renderer = renderer(&scratch, false);
        successful_events(&mut renderer);
        let output = normalized(&renderer);
        assert!(!output.contains("\x1b"));
        assert!(!output.contains("waiting"));
        assert!(!output.contains("detailed engine output"));
        assert_eq!(
            output,
            include_str!("../../../tests/golden/setup/install-piped.txt")
        );
    }

    #[test]
    fn dry_run_matches_golden() {
        let scratch = ScratchDir::new("setup-render-dry-run");
        let mut renderer = renderer(&scratch, false);
        started(&mut renderer, true);
        renderer.handle(SetupEvent::Log {
            line: "  1. would download and verify ck-mc\nproposed configuration diff:\n+    \"magic-context\": {}".into(),
        });
        renderer.handle(SetupEvent::Summary {
            settings_path: PathBuf::from("~/.config/cortexkit/subc.jsonc"),
        });
        assert_eq!(
            normalized(&renderer),
            include_str!("../../../tests/golden/setup/dry-run.txt")
        );
        let log = std::fs::read_to_string(renderer.log.path()).unwrap();
        assert!(log.contains("would download and verify ck-mc"));
        assert!(log.contains("proposed configuration diff:"));
    }

    #[test]
    fn a_service_that_could_not_start_gives_its_reason_in_the_row_and_the_summary() {
        for (words, shown, app) in [
            (
                "port 8757 in use on loopback 127.0.0.1: Address already in use (os error 98); set the port in config",
                "Another program uses port 8757, so the CortexKit service couldn't start. End that program or restart this computer, then run ck setup again.",
                "Another program uses port 8757, so the CortexKit service couldn't start. End that program or restart this computer, then try again.",
            ),
            (
                "failed to load the health settings",
                "The CortexKit service couldn't start: failed to load the health settings",
                "The CortexKit service couldn't start: failed to load the health settings",
            ),
        ] {
            let detail = format!(
                "The CortexKit service couldn't start: {words}\nrefusal: journaled activation; install recovery stopped: x"
            );
            let (terminal, stream) = super::super::plain_failure(&detail);
            assert_eq!((terminal.as_str(), stream.as_str()), (shown, app));

            let scratch = ScratchDir::new("setup-render-service-start");
            let mut renderer = renderer(&scratch, true);
            renderer.handle(SetupEvent::Started {
                parts: parts(),
                total_download_bytes: 0,
                dry_run: false,
                removing: false,
            });
            renderer.handle(SetupEvent::Part {
                component: Component::Core,
                state: PartState::Failed { reason: terminal },
            });
            let row = format!("  ✗  CortexKit (subconscious)      {shown}");
            assert!(normalized(&renderer).contains(&row), "{}", normalized(&renderer));
            renderer.handle(SetupEvent::Summary {
                settings_path: PathBuf::from("subc.jsonc"),
            });
            let screen = renderer.final_screen();
            let summary = screen.split_once("Not finished:").unwrap().1;
            assert!(summary.contains(&row), "{screen}");
        }
    }

    #[test]
    fn a_told_reason_for_a_failed_start_needs_no_log_lines() {
        for (words, told) in [
            ("port 8757 in use on loopback 127.0.0.1: Address already in use (os error 98); set the port in config", true),
            ("failed to load the health settings", true),
            ("", false),
        ] {
            let reason = if told {
                super::super::plain_failure(&format!("The CortexKit service couldn't start: {words}\nx")).0
            } else {
                "The service did not answer.".into()
            };
            let scratch = ScratchDir::new("setup-render-told-reason");
            let mut renderer = renderer(&scratch, false);
            started(&mut renderer, false);
            renderer.handle(SetupEvent::Part {
                component: Component::Core,
                state: PartState::Working {
                    phrase: "starting".into(),
                },
            });
            renderer.handle(SetupEvent::Log {
                line: "$ systemctl --user is-active cortexkit-subc.service".into(),
            });
            renderer.handle(SetupEvent::Part {
                component: Component::Core,
                state: PartState::Failed { reason },
            });
            let output = normalized(&renderer);
            assert_eq!(output.contains("systemctl"), !told, "{output}");
            assert!(output.contains("Details: "), "{output}");
            let log = std::fs::read_to_string(renderer.log.path()).unwrap();
            assert!(log.contains("systemctl"), "{log}");
        }
    }

    #[test]
    fn failed_part_prints_only_its_last_ten_log_lines() {
        let scratch = ScratchDir::new("setup-render-failure");
        let mut renderer = renderer(&scratch, false);
        started(&mut renderer, false);
        renderer.handle(SetupEvent::Part {
            component: Component::Core,
            state: PartState::Done {
                result: "installed, running".into(),
            },
        });
        renderer.handle(SetupEvent::Part {
            component: Component::Broca,
            state: PartState::Working {
                phrase: "downloading".into(),
            },
        });
        for index in 0..12 {
            renderer.handle(SetupEvent::Log {
                line: format!("download detail {index}"),
            });
        }
        renderer.handle(SetupEvent::Part {
            component: Component::Broca,
            state: PartState::Failed {
                reason:
                    "The download failed. Check the network connection, then run ck setup again."
                        .into(),
            },
        });
        renderer.handle(SetupEvent::Summary {
            settings_path: PathBuf::from("~/.config/cortexkit/subc.jsonc"),
        });
        let output = normalized(&renderer);
        assert!(!output.contains("download detail 1\n"));
        assert!(output.contains("download detail 2\n"));
        assert_eq!(
            output,
            include_str!("../../../tests/golden/setup/failure.txt")
        );
    }

    #[test]
    fn setup_bootstrap_error_125_shows_desktop_sign_in_and_keeps_raw_log() {
        let scratch = ScratchDir::new("setup-render-macos-bootstrap");
        let mut renderer = renderer(&scratch, false);
        started(&mut renderer, false);
        renderer.handle(SetupEvent::Part {
            component: Component::Core,
            state: PartState::Working {
                phrase: "registering".into(),
            },
        });
        let raw = "Bootstrap failed: 125: Domain does not support specified action";
        let detail = format!(
            "could not register cortexkit.subc: `launchctl bootstrap gui/501 /fixture.plist` said: {raw}"
        );
        renderer.handle(SetupEvent::Log {
            line: detail.clone(),
        });
        renderer.handle(SetupEvent::Part {
            component: Component::Core,
            state: PartState::Failed {
                reason: super::super::plain_failure(&detail).0,
            },
        });
        renderer.check().unwrap();

        let output = normalized(&renderer);
        assert!(output.contains("Sign in to this Mac's desktop"), "{output}");
        assert!(output.contains("then run ck setup again."), "{output}");
        assert!(!output.contains("Nothing was changed."), "{output}");
        assert!(!output.contains(raw), "{output}");
        assert!(output.contains("Details: "), "{output}");
        let log = std::fs::read_to_string(renderer.log.path()).unwrap();
        assert!(log.contains(&detail), "{log}");
    }

    #[test]
    fn a_closed_keyring_says_how_to_open_it() {
        let hint = super::super::keyring_hint;
        // The line `run_auth_bootstrap` returns when `ck-auth` can't use the key store.
        let detail = "ck auth bootstrap failed with exit status: 4";
        let (terminal, app) = hint(detail).unwrap();
        assert!(terminal.contains("Log out, log in with your password, then run ck setup again."));
        assert!(app.contains("Log out, log in with your password, then try again."));
        // Another failure isn't about the keyring.
        assert!(hint("ck auth bootstrap failed with exit status: 40").is_none());
        assert_eq!(
            super::super::plain_failure(detail).0 == terminal,
            cfg!(target_os = "linux")
        );
    }

    #[test]
    fn a_vault_that_needs_a_password_says_where_to_choose_one() {
        use crate::setup::vault_password::{KEPT_VAULT_LOCKED, NEW_VAULT_NEEDS_PASSWORD};
        assert_eq!(
            super::super::plain_failure(KEPT_VAULT_LOCKED),
            (
                "Your vault from the earlier installation is locked. Run `ck setup` in a terminal and enter its password.".into(),
                "Your vault from the earlier installation is locked. Enter its password, then try again.".into(),
            )
        );
        assert_eq!(
            super::super::plain_failure(NEW_VAULT_NEEDS_PASSWORD),
            (
                "Your vault needs a password. Run `ck setup` in a terminal to choose one.".into(),
                "Your vault needs a password. Run `ck setup` in a terminal to choose one, then try again.".into(),
            )
        );
    }

    #[test]
    fn limited_part_and_prompt_match_goldens() {
        let scratch = ScratchDir::new("setup-render-limited");
        let mut limited = renderer(&scratch, false);
        limited.handle(SetupEvent::Started {
            parts: vec![
                part(Component::Core, "CortexKit (subconscious)", 12_000_000),
                part(
                    Component::Cerebellum,
                    "Browser and Computer Use (cerebellum)",
                    8_000_000,
                ),
            ],
            total_download_bytes: 20_000_000,
            dry_run: false,
            removing: false,
        });
        limited.handle(SetupEvent::Part {
            component: Component::Core,
            state: PartState::Done {
                result: "installed, running".into(),
            },
        });
        limited.handle(SetupEvent::Part {
            component: Component::Cerebellum,
            state: PartState::Limited {
                reason:
                    "installed; run ck upgrade, then ck setup, to refresh the Chrome extension."
                        .into(),
            },
        });
        limited.handle(SetupEvent::Summary {
            settings_path: PathBuf::from("~/.config/cortexkit/subc.jsonc"),
        });
        assert_eq!(
            normalized(&limited),
            include_str!("../../../tests/golden/setup/limited.txt")
        );

        let scratch = ScratchDir::new("setup-render-prompt");
        let mut prompted = renderer(&scratch, false);
        started(&mut prompted, false);
        prompted.handle(SetupEvent::Prompt {
            sentence: "macOS will now ask for your password so Credential Vault can protect the vault key.".into(),
        });
        prompted.handle(SetupEvent::Part {
            component: Component::Core,
            state: PartState::Done {
                result: "installed, running".into(),
            },
        });
        prompted.handle(SetupEvent::Summary {
            settings_path: PathBuf::from("~/.config/cortexkit/subc.jsonc"),
        });
        assert_eq!(
            normalized(&prompted),
            include_str!("../../../tests/golden/setup/prompt.txt")
        );
    }

    /// The event the full screen uses to close its approval panel changes
    /// nothing a piped or redirected run prints.
    #[test]
    fn a_prompt_that_ends_leaves_the_plain_output_byte_for_byte() {
        let scratch = ScratchDir::new("setup-render-prompt-ended");
        let mut prompted = renderer(&scratch, false);
        started(&mut prompted, false);
        prompted.handle(SetupEvent::Prompt {
            sentence: "macOS will now ask for your password so Credential Vault can protect the vault key.".into(),
        });
        prompted.handle(SetupEvent::PromptEnded);
        prompted.handle(SetupEvent::Part {
            component: Component::Core,
            state: PartState::Done {
                result: "installed, running".into(),
            },
        });
        prompted.handle(SetupEvent::Summary {
            settings_path: PathBuf::from("~/.config/cortexkit/subc.jsonc"),
        });
        assert_eq!(
            normalized(&prompted),
            include_str!("../../../tests/golden/setup/prompt.txt")
        );
    }

    #[test]
    fn ascii_renderer_uses_plain_marks_without_escape_codes() {
        let scratch = ScratchDir::new("setup-render-ascii");
        let log = SetupLog::at(scratch.path().join("setup/setup.log")).unwrap();
        let mut renderer = TerminalRenderer::new(Vec::new(), log, false, false, false);
        renderer.handle(SetupEvent::Started {
            parts: vec![part(Component::Core, "CortexKit (subconscious)", 0)],
            total_download_bytes: 0,
            dry_run: false,
            removing: false,
        });
        renderer.handle(SetupEvent::Part {
            component: Component::Core,
            state: PartState::Done {
                result: "installed, running".into(),
            },
        });
        let output = String::from_utf8(renderer.output().clone()).unwrap();
        assert!(output.contains("  ok CortexKit (subconscious)"), "{output}");
        assert!(!output.contains('✓'));
        assert!(!output.contains("\x1b"));
    }

    #[cfg(unix)]
    #[test]
    fn log_file_and_directory_are_owner_only() {
        let scratch = ScratchDir::new("setup-render-log-modes");
        let renderer = renderer(&scratch, false);
        assert_eq!(fs_mode(renderer.log.path().parent().unwrap()), 0o700);
        assert_eq!(fs_mode(renderer.log.path()), 0o600);
    }

    #[cfg(unix)]
    fn fs_mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }
}
