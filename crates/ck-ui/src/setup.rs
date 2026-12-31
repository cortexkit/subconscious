//! The `ck setup` screen: its data, its keys, and the full-screen loop that
//! shows it while setup runs.
//!
//! ck-ui can't depend on the setup engine (the engine's crate depends on
//! ck-ui), so the setup command turns the engine's events into the plain
//! types here: a row per part, the messages, the approval panel, the open
//! question and the summary. [`SetupScreen`] owns the terminal from the
//! moment setup starts until the person closes the summary.

mod checklist;
mod page;
mod password;
mod run;
mod safety;

pub use checklist::{Checklist, ChecklistRow};
pub use page::{AddCode, Page};
pub use password::{
    ask_password_on_terminal, Password, PasswordAnswer, PasswordForm, PasswordKey, PasswordPage,
    PASSWORDS_DIFFER, PASSWORD_MIN_CHARS, PASSWORD_TOO_SHORT, PASSWORD_WRONG,
};
pub use run::{Input, PageAnswer, ReleasedTerminal, SetupScreen, TerminalInput};
pub use safety::{
    ask_safety_on_terminal, SafetyChoice, SafetyHighlight, SafetyStatus, SAFETY_QUESTION,
};
pub(crate) use safety::{SafetyQuestion, PREVIEW_LIMIT, SENTENCE_COLUMN};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// The screen's title.
pub const TITLE: &str = "CortexKit setup";

/// The last line of the summary panel.
pub const CLOSE_LINE: &str = "Press Enter to close";

/// Where a part is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// Not started.
    Waiting,
    /// What the plan would do, before the person confirms and in a dry run.
    Planned,
    Working,
    Done,
    /// Setup left the part unchanged, without an error.
    Skipped,
    /// Installed with a limitation.
    Limited,
    Failed,
}

/// One part of the plan, as its row shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The part's name and id, such as "Model Runner (broca)".
    pub name: String,
    pub mark: Mark,
    /// The short state text, such as "downloading 8 MB" or "installed".
    pub text: String,
}

/// A question asked as a choice list: arrow keys move, Enter picks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// The panel's title.
    pub title: String,
    /// The question's text above the choices, with empty lines between paragraphs.
    pub body: Vec<String>,
    pub choices: Vec<String>,
    /// Optional lines under each choice, in choice order.
    pub(crate) choice_details: Vec<Vec<String>>,
    /// The choice the cursor is on.
    pub selected: usize,
    pub(crate) safety: Option<SafetyQuestion>,
    paragraph_layout: bool,
}

impl Question {
    pub fn new(title: &str, body: &[&str], choices: &[&str]) -> Question {
        Question {
            title: title.to_string(),
            body: body.iter().map(|line| line.to_string()).collect(),
            choices: choices.iter().map(|choice| choice.to_string()).collect(),
            choice_details: Vec::new(),
            selected: 0,
            safety: None,
            paragraph_layout: false,
        }
    }

    /// Adds explanatory lines below the choices without making them selectable.
    pub fn with_choice_details(mut self, details: Vec<Vec<String>>) -> Self {
        self.choice_details = details;
        self
    }

    pub fn choice_detail(&self, index: usize) -> &[String] {
        self.choice_details.get(index).map_or(&[], Vec::as_slice)
    }

    /// Builds a question with a heading and prose separated by blank lines.
    pub fn paragraphs(title: &str, paragraphs: &[&str], choices: &[&str]) -> Self {
        let mut question = Self::new(title, &[], choices);
        for (index, paragraph) in paragraphs.iter().enumerate() {
            if index != 0 {
                question.body.push(String::new());
            }
            question.body.push((*paragraph).into());
        }
        question.paragraph_layout = true;
        question
    }

    /// Whether this question has a heading and may take over the setup body.
    pub fn uses_paragraph_layout(&self) -> bool {
        self.paragraph_layout
    }

    /// Builds the level picker with a preview and a scrollable details view.
    pub fn safety(choices: &[SafetyChoice], selected: usize, status: SafetyStatus) -> Self {
        Self {
            title: "Safety level".into(),
            body: Vec::new(),
            choices: choices.iter().map(|choice| choice.label.clone()).collect(),
            choice_details: Vec::new(),
            selected: selected.min(choices.len().saturating_sub(1)),
            paragraph_layout: false,
            safety: Some(SafetyQuestion {
                choices: choices.to_vec(),
                status,
                preview_offset: 0,
                detail_offset: None,
            }),
        }
    }
}

/// How a summary line reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Plain,
    /// The count line of a run where every part is healthy.
    Good,
    /// A part installed with a limitation.
    Warn,
    /// A failed part, or a run that stopped.
    Bad,
    /// Where the settings and the log are.
    Quiet,
}

/// Everything the setup screen shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupView {
    /// What setup does, under the title and above the parts, such as
    /// "This installs CortexKit: 3 parts, about 24 MB to download.".
    /// Its first line can be a heading for the lines after it.
    /// Empty while setup is still looking at this computer.
    pub header: String,
    pub rows: Vec<Row>,
    /// Notices and other lines that must stay readable, oldest first.
    pub messages: Vec<String>,
    /// The sentence that announces a system prompt (Touch ID or a
    /// password), shown in a panel while the prompt is up.
    pub prompt: Option<String>,
    /// The question waiting for an answer.
    pub question: Option<Question>,
    /// The multi-select question waiting for an answer.
    pub checklist: Option<Checklist>,
    /// The question for a password waiting for an answer. The typed text is
    /// not here: [`PasswordForm`] keeps it.
    pub password: Option<PasswordPage>,
    /// The page of a step that goes on while the person looks at it.
    pub page: Option<Page>,
    /// The panel at the end, once setup has finished.
    pub summary: Option<Vec<(String, Tone)>>,
    /// Ten a second; drives the spinner of a working part.
    pub tick: u64,
}

/// What a key press asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOutcome {
    /// Nothing the screen uses.
    Ignored,
    /// The cursor moved; draw again.
    Moved,
    /// The open question's choice at this index was picked.
    Answer(usize),
    /// The checklist's ticks were accepted.
    AcceptChecklist,
    /// The open question was dismissed without a choice (esc).
    Dismissed,
    /// The summary was closed.
    Close,
    /// Ctrl-C.
    Interrupt,
}

impl SetupView {
    /// Applies a key press. Only presses count: Windows also reports
    /// releases, which would otherwise move the cursor twice.
    pub fn key(&mut self, key: KeyEvent) -> KeyOutcome {
        self.key_in_viewport(key, 0, 0)
    }

    /// Applies a key press using the last drawn viewport to size a page of preview text.
    pub fn key_in_viewport(&mut self, key: KeyEvent, columns: u16, rows: u16) -> KeyOutcome {
        if key.kind == KeyEventKind::Release {
            return KeyOutcome::Ignored;
        }
        let ctrl_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
        if let Some(checklist) = &mut self.checklist {
            return match key.code {
                _ if ctrl_c => KeyOutcome::Interrupt,
                KeyCode::Up | KeyCode::Left => {
                    checklist.selected = checklist.selected.saturating_sub(1);
                    checklist.status.clear();
                    KeyOutcome::Moved
                }
                KeyCode::Down | KeyCode::Right => {
                    let last = checklist.rows().len().saturating_sub(1);
                    checklist.selected = (checklist.selected + 1).min(last);
                    checklist.status.clear();
                    KeyOutcome::Moved
                }
                KeyCode::Char(' ') => {
                    checklist.status = match checklist.toggle(&[checklist.selected]) {
                        Ok(status) | Err(status) => status,
                    };
                    KeyOutcome::Moved
                }
                KeyCode::Enter => KeyOutcome::AcceptChecklist,
                KeyCode::Esc => KeyOutcome::Dismissed,
                _ => KeyOutcome::Ignored,
            };
        }
        if let Some(question) = &mut self.question {
            if ctrl_c {
                return KeyOutcome::Interrupt;
            }
            if let Some(safety) = &mut question.safety {
                if let Some(outcome) = safety.key(key.code, question.selected) {
                    return outcome;
                }
                if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                    return crate::screens::setup::page_safety(
                        safety,
                        question.selected,
                        i32::from(columns),
                        i32::from(rows),
                        key.code == KeyCode::PageDown,
                    );
                }
            }
            let last = question.choices.len().saturating_sub(1);
            let previous = question.selected;
            let outcome = match key.code {
                KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab | KeyCode::Left => {
                    question.selected = question.selected.saturating_sub(1);
                    KeyOutcome::Moved
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab | KeyCode::Right => {
                    question.selected = (question.selected + 1).min(last);
                    KeyOutcome::Moved
                }
                KeyCode::Enter => KeyOutcome::Answer(question.selected.min(last)),
                KeyCode::Esc => KeyOutcome::Dismissed,
                _ => KeyOutcome::Ignored,
            };
            if question.selected != previous {
                if let Some(safety) = &mut question.safety {
                    safety.preview_offset = 0;
                }
            }
            return outcome;
        }
        if let Some(page) = self.page.as_mut().filter(|page| !page.choices.is_empty()) {
            let last = page.choices.len() - 1;
            return match key.code {
                _ if ctrl_c => KeyOutcome::Interrupt,
                KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab | KeyCode::Left => {
                    page.selected = page.selected.saturating_sub(1);
                    KeyOutcome::Moved
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab | KeyCode::Right => {
                    page.selected = (page.selected + 1).min(last);
                    KeyOutcome::Moved
                }
                KeyCode::Enter => KeyOutcome::Answer(page.selected.min(last)),
                KeyCode::Esc => KeyOutcome::Dismissed,
                _ => KeyOutcome::Ignored,
            };
        }
        if self.summary.is_some() {
            return match key.code {
                _ if ctrl_c => KeyOutcome::Close,
                KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q') => KeyOutcome::Close,
                _ => KeyOutcome::Ignored,
            };
        }
        if ctrl_c {
            KeyOutcome::Interrupt
        } else {
            KeyOutcome::Ignored
        }
    }

    /// Whether a part is working, so the spinner needs frames.
    pub fn working(&self) -> bool {
        self.rows.iter().any(|row| row.mark == Mark::Working)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn a_question_moves_with_the_arrows_and_answers_with_enter() {
        let mut view = SetupView {
            question: Some(Question::new("Install", &[], &["Install", "Cancel"])),
            ..SetupView::default()
        };
        assert_eq!(view.key(press(KeyCode::Up)), KeyOutcome::Moved);
        assert_eq!(view.question.as_ref().unwrap().selected, 0);
        assert_eq!(view.key(press(KeyCode::Down)), KeyOutcome::Moved);
        assert_eq!(view.key(press(KeyCode::Down)), KeyOutcome::Moved);
        assert_eq!(view.question.as_ref().unwrap().selected, 1);
        let mut release = press(KeyCode::Up);
        release.kind = KeyEventKind::Release;
        assert_eq!(view.key(release), KeyOutcome::Ignored);
        assert_eq!(view.key(press(KeyCode::Char('x'))), KeyOutcome::Ignored);
        assert_eq!(view.key(press(KeyCode::Enter)), KeyOutcome::Answer(1));
        assert_eq!(view.key(press(KeyCode::Esc)), KeyOutcome::Dismissed);
    }

    #[test]
    fn setup_checklist_cascades_through_indirect_needs_and_answers_with_all_ticks() {
        let rows = [
            ("Locked", true, vec![]),
            ("Need", false, vec![0]),
            ("Dependent", false, vec![1]),
            ("Indirect dependent", false, vec![2]),
        ]
        .into_iter()
        .map(|(name, locked, requires)| ChecklistRow {
            name: name.into(),
            detail: "installed".into(),
            ticked: locked,
            locked,
            requires,
        })
        .collect();
        let mut view = SetupView {
            checklist: Some(Checklist::new("Choose modules", vec![], rows)),
            ..SetupView::default()
        };
        assert_eq!(view.checklist.as_ref().unwrap().selected(), 1);
        view.key(press(KeyCode::Down));
        view.key(press(KeyCode::Down));
        view.key(press(KeyCode::Char(' ')));
        let checklist = view.checklist.as_ref().unwrap();
        assert_eq!(checklist.ticked(), [0, 1, 2, 3]);
        assert_eq!(checklist.needed_by(0), None);
        assert_eq!(
            checklist.needed_by(1).as_deref(),
            Some("needed by Dependent")
        );
        assert_eq!(view.key(press(KeyCode::Enter)), KeyOutcome::AcceptChecklist);
        view.key(press(KeyCode::Up));
        view.key(press(KeyCode::Up));
        view.key(press(KeyCode::Char(' ')));
        let checklist = view.checklist.as_ref().unwrap();
        assert_eq!(checklist.ticked(), [0]);
        assert_eq!(
            checklist.status,
            "Unticked: Need, Dependent, Indirect dependent."
        );
        assert_eq!(view.key(press(KeyCode::Esc)), KeyOutcome::Dismissed);
    }

    #[test]
    fn ctrl_c_interrupts_until_the_summary_shows() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let mut view = SetupView::default();
        assert_eq!(view.key(press(KeyCode::Enter)), KeyOutcome::Ignored);
        assert_eq!(view.key(ctrl_c), KeyOutcome::Interrupt);
        view.question = Some(Question::new("Install", &[], &["Install", "Cancel"]));
        assert_eq!(view.key(ctrl_c), KeyOutcome::Interrupt);
        view.question = None;
        view.summary = Some(Vec::new());
        assert_eq!(view.key(ctrl_c), KeyOutcome::Close);
        assert_eq!(view.key(press(KeyCode::Enter)), KeyOutcome::Close);
    }
}
