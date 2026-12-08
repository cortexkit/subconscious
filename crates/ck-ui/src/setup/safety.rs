use std::io::{self, BufRead, Write};

use crossterm::event::KeyCode;

use super::KeyOutcome;

/// Safe, single-line display text supplied by the settings client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafetyChoice {
    pub label: String,
    pub highlights: Vec<String>,
    pub details: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SafetyQuestion {
    pub(crate) choices: Vec<SafetyChoice>,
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
                    KeyCode::Esc => KeyOutcome::Dismissed,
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

/// The numbered equivalent of the full-screen chooser. Empty input and EOF
/// leave the question open rather than accepting the highlighted level.
pub fn ask_safety_on_terminal(
    input: &mut impl BufRead,
    output: &mut impl Write,
    choices: &[SafetyChoice],
    mut selected: usize,
) -> io::Result<Option<usize>> {
    let Some(initial) = choices.get(selected) else {
        return Ok(None);
    };
    writeln!(output, "Safety level")?;
    for (index, choice) in choices.iter().enumerate() {
        writeln!(output, "  {}. {}", index + 1, choice.label)?;
    }
    writeln!(output, "\n{}:", initial.label)?;
    for line in &initial.highlights {
        writeln!(output, "  {line}")?;
    }
    loop {
        write!(
            output,
            "Choose a level [1-{}], ? <number> for details, or Enter to skip: ",
            choices.len()
        )?;
        output.flush()?;
        let mut line = String::new();
        input.read_line(&mut line)?;
        let answer = line.trim();
        if answer.is_empty() || answer == "q" {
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
