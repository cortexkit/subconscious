use std::{
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

use crossterm::{event, terminal};
use subc_control::{SupervisorDrain, SupervisorDrainNowRequest};

use crate::{cli_output, setup::Component};

const LINE_INTERVAL: Duration = Duration::from_secs(60);
const STREAM_INTERVAL: Duration = Duration::from_secs(10);

#[doc(hidden)]
pub fn shows_restart_now(description: &serde_json::Value) -> bool {
    description["subc_ops"].as_array().is_some_and(|ops| {
        ops.iter()
            .any(|op| op.as_str() == Some(SupervisorDrainNowRequest::OP))
    })
}

/// A report's ages advance even when it still describes the same work.
fn same_work(previous: &SupervisorDrain, next: &SupervisorDrain) -> bool {
    previous.more.unwrap_or(0) == next.more.unwrap_or(0)
        && match (&previous.waiting, &next.waiting) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                a.len() == b.len()
                    && a.iter().zip(b).all(|(a, b)| {
                        // Compare the step's start relative to the drain's
                        // start, allowing for rounding to milliseconds.
                        let before = i128::from(a.since_ms) - i128::from(previous.started_ms_ago);
                        let after = i128::from(b.since_ms) - i128::from(next.started_ms_ago);
                        a.kind == b.kind && a.phase == b.phase && before.abs_diff(after) <= 2
                    })
            }
            _ => false,
        }
}

pub(in crate::setup) struct WaitStream<'a> {
    run: Option<crate::setup::update_run::UpdateRun>,
    part: &'a str,
    module: &'a str,
    last: Option<(Instant, SupervisorDrain)>,
}

impl<'a> WaitStream<'a> {
    pub(in crate::setup) fn new(part: &'a str, module: &'a str) -> Self {
        Self {
            run: crate::setup::messages::update_run(),
            part,
            module,
            last: None,
        }
    }

    pub(in crate::setup) fn observe(&mut self, now: Instant, drain: &SupervisorDrain) {
        if self
            .last
            .as_ref()
            .is_some_and(|(last, prior)| now - *last < STREAM_INTERVAL && same_work(prior, drain))
        {
            return;
        }
        if let Some(run) = &self.run {
            run.waiting(self.part, self.module, drain);
            self.last = Some((now, drain.clone()));
        }
    }

    pub(in crate::setup) fn end(&mut self) {
        if self.last.take().is_some() {
            if let Some(run) = &self.run {
                run.waiting_over(self.module);
            }
        }
    }
}

impl Drop for WaitStream<'_> {
    fn drop(&mut self) {
        self.end();
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DrainDisplayMode {
    Terminal,
    Rendered,
    Lines,
    Managed,
    Quiet,
}

#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DrainKey {
    RestartNow,
    Interrupted,
}

/// Holds input only while our own terminal line offers a key. Full-screen
/// views already own their terminal, so they receive text but not a key reader.
#[doc(hidden)]
pub struct DrainDisplay {
    mode: DrainDisplayMode,
    terminal_input: Option<DrainInput>,
    last_line: Option<(Instant, SupervisorDrain, String)>,
    showing: bool,
    attempted: bool,
    told_legacy: bool,
}

impl DrainDisplay {
    pub fn new(mode: DrainDisplayMode) -> Self {
        let mode = if mode == DrainDisplayMode::Terminal && !io::stdout().is_terminal() {
            DrainDisplayMode::Lines
        } else {
            mode
        };
        Self {
            mode,
            terminal_input: None,
            last_line: None,
            showing: false,
            attempted: false,
            told_legacy: false,
        }
    }

    pub fn can_offer_key(&self) -> bool {
        matches!(
            self.mode,
            DrainDisplayMode::Terminal | DrainDisplayMode::Rendered
        ) && io::stdin().is_terminal()
            && !self.attempted
    }

    pub fn showing(&self) -> bool {
        self.showing
    }

    /// Returns text for the owning renderer, except in inline-terminal mode,
    /// where this object redraws and clears its own line.
    pub fn observe(
        &mut self,
        now: Instant,
        module: &str,
        drain: &SupervisorDrain,
        restart_now: bool,
    ) -> Option<String> {
        if self.mode == DrainDisplayMode::Quiet || self.attempted {
            return None;
        }
        if self.mode == DrainDisplayMode::Lines
            && self.last_line.as_ref().is_some_and(|(then, last, _)| {
                now - *then < LINE_INTERVAL || same_work(last, drain)
            })
        {
            return None;
        }
        if restart_now && self.can_offer_key() && self.terminal_input.is_none() {
            self.terminal_input = DrainInput::enter().ok();
        }
        if !restart_now {
            self.terminal_input = None;
        }
        let mut line = super::words::waiting_line(module, drain);
        if self.terminal_input.is_some() {
            line.push(' ');
            line.push_str(&super::words::press_r());
        }
        if self
            .last_line
            .as_ref()
            .is_some_and(|(_, _, last)| last == &line)
            && (self.mode != DrainDisplayMode::Terminal || self.showing)
        {
            return None;
        }
        self.last_line = Some((now, drain.clone(), line.clone()));
        if self.mode == DrainDisplayMode::Terminal {
            super::elapsed::heard_inline();
            self.showing = self.write_terminal(&line, false).is_ok() && !cli_output::is_closed();
            if !self.showing {
                self.terminal_input = None;
            }
            None
        } else {
            Some(line)
        }
    }

    /// Old daemons provide the original accepting bit but no report or key.
    pub fn observe_legacy(&mut self, module: &str, limit_ms: Option<u64>) -> Option<String> {
        if self.told_legacy || self.mode == DrainDisplayMode::Quiet {
            return None;
        }
        self.told_legacy = true;
        let line = super::words::legacy_line(module_name(module), limit_ms.unwrap_or(600_000));
        if self.mode == DrainDisplayMode::Terminal {
            let _ = self.write_terminal(&line, false);
            self.showing = true;
            None
        } else {
            Some(line)
        }
    }

    pub fn key(&mut self) -> io::Result<Option<DrainKey>> {
        if self.terminal_input.is_none() || !event::poll(Duration::ZERO)? {
            return Ok(None);
        }
        let event::Event::Key(key) = event::read()? else {
            return Ok(None);
        };
        if key.kind != event::KeyEventKind::Press {
            return Ok(None);
        }
        match key.code {
            event::KeyCode::Char('c' | 'C')
                if key.modifiers.contains(event::KeyModifiers::CONTROL) =>
            {
                Ok(Some(DrainKey::Interrupted))
            }
            event::KeyCode::Char('r' | 'R')
                if !key
                    .modifiers
                    .intersects(event::KeyModifiers::CONTROL | event::KeyModifiers::ALT) =>
            {
                Ok(Some(DrainKey::RestartNow))
            }
            _ => Ok(None),
        }
    }

    pub fn requested(&mut self, module: &str, ended: bool) {
        self.end();
        self.attempted = ended;
        if ended && self.mode == DrainDisplayMode::Terminal {
            let _ = self.write_terminal(&super::words::restarting_line(module), true);
        }
    }

    pub fn end(&mut self) {
        self.terminal_input = None;
        if std::mem::take(&mut self.showing) {
            super::elapsed::heard();
            let _ = self.write_terminal("", false);
        }
    }

    fn write_terminal(&self, line: &str, newline: bool) -> io::Result<()> {
        let mut out = io::stdout().lock();
        let width = terminal::size().map_or(100, |(width, _)| width.saturating_sub(1) as usize);
        // Keep the action on the one redrawable row even on a narrow terminal.
        let key = self.terminal_input.is_some().then(super::words::press_r);
        let text = if let Some(key) = key.filter(|key| ck_ui::draw::width(key) + 1 < width) {
            let body = line.strip_suffix(&key).unwrap_or(line).trim_end();
            format!(
                "{} {key}",
                ck_ui::draw::trunc(body, width - ck_ui::draw::width(&key) - 1)
            )
        } else {
            ck_ui::draw::trunc(line, width).to_string()
        };
        let line = write!(out, "\r\x1b[2K{text}{}", if newline { "\r\n" } else { "" });
        cli_output::stdout_result(line.and_then(|()| out.flush()))
    }
}

impl Drop for DrainDisplay {
    fn drop(&mut self) {
        self.end();
    }
}

struct DrainInput;

impl DrainInput {
    fn enter() -> io::Result<Self> {
        if terminal::is_raw_mode_enabled()? {
            return Err(io::Error::other("the terminal is already reading keys"));
        }
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for DrainInput {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

pub(super) fn module_name(module: &str) -> &str {
    Component::module_display_name(module).unwrap_or(module)
}
