use std::io::{self, BufRead, Write};

use crossterm::event::KeyCode;

use super::KeyOutcome;

pub const SAFETY_QUESTION: &str = "How careful should CortexKit be on this computer?";
pub(crate) const SENTENCE_COLUMN: usize = 16;
pub(crate) const PREVIEW_LIMIT: usize = 6;

/// A marked setting's preview line and the module it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafetyHighlight {
    pub module_id: String,
    pub heading: String,
    pub line: String,
}

/// The current settings, expressed using indices into the level list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafetyStatus {
    Current(usize),
    Custom {
        nearest: Option<usize>,
    },
    /// Nobody was ever asked here. The modules bring settings of their own that may
    /// match no level, but calling them "Custom" would say that somebody chose them.
    Unanswered,
}

impl SafetyStatus {
    /// The level that the settings match, or come closest to, and the word for it.
    pub fn mark(self) -> Option<(usize, &'static str)> {
        match self {
            Self::Current(index) => Some((index, "current")),
            Self::Custom { nearest } => nearest.map(|index| (index, "closest")),
            Self::Unanswered => None,
        }
    }

    /// Where the settings stand now, such as "Now: Custom, closest to Careful."
    pub fn sentence(self, choices: &[SafetyChoice]) -> String {
        let label = |index: usize| choices.get(index).map(|choice| choice.label.as_str());
        let now = match self {
            Self::Unanswered => return "Nothing is chosen yet.".into(),
            Self::Current(index) => label(index).unwrap_or("Custom").into(),
            Self::Custom { nearest } => nearest.and_then(label).map_or_else(
                || "Custom".into(),
                |name| format!("Custom, closest to {name}"),
            ),
        };
        format!("Now: {now}.")
    }

    /// The way out of the question without choosing a level.
    pub fn leave(self) -> &'static str {
        match self {
            Self::Unanswered => "Decide later",
            Self::Current(_) | Self::Custom { .. } => "Keep current settings",
        }
    }
}

/// Safe, single-line display text supplied by the settings client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafetyChoice {
    pub label: String,
    pub sentence: String,
    pub recommended: bool,
    pub highlights: Vec<SafetyHighlight>,
    pub changed_settings: usize,
    pub details: Vec<String>,
}

impl SafetyChoice {
    /// How many settings the level would change on this computer.
    pub fn summary(&self) -> String {
        match self.changed_settings {
            0 => format!("Your settings already match {}.", self.label),
            1 => format!("Applying {} changes 1 setting here.", self.label),
            count => format!("Applying {} changes {count} settings here.", self.label),
        }
    }

    /// The first `limit` highlights by module: its heading and its lines.
    pub fn highlight_groups(&self, limit: usize) -> impl Iterator<Item = (&str, Vec<&str>)> {
        let mut groups: Vec<(&str, &str, Vec<&str>)> = Vec::new();
        for item in self.highlights.iter().take(limit) {
            if let Some((_, _, lines)) = groups.iter_mut().find(|(id, _, _)| *id == item.module_id)
            {
                lines.push(&item.line);
            } else {
                groups.push((&item.module_id, &item.heading, vec![&item.line]));
            }
        }
        groups
            .into_iter()
            .map(|(_, heading, lines)| (heading, lines))
    }

    pub(crate) fn sentence_lines(&self, width: usize) -> Vec<String> {
        let mut sentence = self.sentence.clone();
        if self.recommended {
            if !sentence.is_empty() {
                sentence.push_str("  ");
            }
            sentence.push_str("(recommended)");
        }
        crate::screens::upgrade::wrap_verbatim(&sentence, width)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SafetyQuestion {
    pub(crate) choices: Vec<SafetyChoice>,
    pub(crate) status: SafetyStatus,
    pub(crate) preview_offset: usize,
    pub(crate) detail_offset: Option<usize>,
}

impl SafetyQuestion {
    pub(super) fn key(&mut self, key: KeyCode, selected: usize) -> Option<KeyOutcome> {
        match key {
            KeyCode::Char('?') => {
                self.detail_offset = self.detail_offset.is_none().then_some(0);
                Some(KeyOutcome::Moved)
            }
            KeyCode::Char('q') => Some(KeyOutcome::Dismissed),
            key if self.detail_offset.is_some() => {
                let offset = self.detail_offset.as_mut().unwrap();
                let Some(choice) = self.choices.get(selected) else {
                    return Some(KeyOutcome::Dismissed);
                };
                let last = choice.details.len().saturating_sub(1);
                Some(match key {
                    KeyCode::Esc => {
                        self.detail_offset = None;
                        KeyOutcome::Moved
                    }
                    KeyCode::Enter => KeyOutcome::Answer(selected),
                    KeyCode::Up | KeyCode::Char('k') => {
                        *offset = offset.saturating_sub(1);
                        KeyOutcome::Moved
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        *offset = (*offset + 1).min(last);
                        KeyOutcome::Moved
                    }
                    _ => KeyOutcome::Ignored,
                })
            }
            _ => None,
        }
    }
}

/// The numbered equivalent of the full-screen chooser on a new computer. A blank
/// answer leaves everything as it is, while EOF means the terminal closed without an answer.
pub fn ask_safety_on_terminal(
    input: &mut impl BufRead,
    output: &mut impl Write,
    choices: &[SafetyChoice],
    mut selected: usize,
) -> io::Result<Option<usize>> {
    let Some(initial) = choices.get(selected) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no safety choice at the selected index",
        ));
    };
    let columns = crossterm::terminal::size().map_or(80, |(width, _)| width.min(80));
    let sentence_width = (columns as usize).saturating_sub(SENTENCE_COLUMN);
    writeln!(output, "{SAFETY_QUESTION}")?;
    for (index, choice) in choices.iter().enumerate() {
        let cursor = if index == selected { '›' } else { ' ' };
        let lines = choice.sentence_lines(sentence_width);
        let first = format!("{cursor} {}  {:<8}   {}", index + 1, choice.label, lines[0]);
        writeln!(output, "{}", first.trim_end())?;
        for line in &lines[1..] {
            writeln!(output, "{:SENTENCE_COLUMN$}{}", "", line.trim_end())?;
        }
    }
    writeln!(output, "\n{}:", initial.label)?;
    for (heading, lines) in initial.highlight_groups(PREVIEW_LIMIT) {
        writeln!(output, "  {heading}")?;
        for line in lines {
            writeln!(output, "    {line}")?;
        }
    }
    let more = initial.highlights.len().saturating_sub(PREVIEW_LIMIT);
    if more > 0 {
        writeln!(output, "  + {more} more (press ?)")?;
    }
    loop {
        write!(
            output,
            "Choose a level [1-{}], ? <number> for details, or Enter to decide later: ",
            choices.len()
        )?;
        output.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "no safety answer",
            ));
        }
        let answer = line.trim();
        if matches!(answer, "" | "q" | "\x1b") {
            return Ok(None);
        }
        let number = |text: &str| {
            text.trim()
                .parse::<usize>()
                .ok()?
                .checked_sub(1)
                .filter(|&i| i < choices.len())
        };
        if let Some(detail) = answer.strip_prefix('?') {
            if let Some(index) = if detail.trim().is_empty() {
                Some(selected)
            } else {
                number(detail)
            } {
                selected = index;
                writeln!(output, "{} details:", choices[index].label)?;
                for row in &choices[index].details {
                    writeln!(output, "  {row}")?;
                }
                continue;
            }
        } else if let Some(index) = number(answer) {
            return Ok(Some(index));
        }
        writeln!(output, "Choose a number from 1 to {}.", choices.len())?;
    }
}
