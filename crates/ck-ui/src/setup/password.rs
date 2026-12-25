//! The password question: one or two masked fields that show a dot for every
//! typed character. The full screen and the plain terminal use the same form.
//!
//! The typed text stays in the form. What a screen draws is a
//! [`PasswordPage`], which knows only how many characters there are.

use std::fmt;
use std::io::{self, Write};
use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use zeroize::{Zeroize, Zeroizing};

use super::Input;
use crate::app::RawMode;

/// How many Unicode scalar values a new password needs at least.
pub const PASSWORD_MIN_CHARS: usize = 12;

/// Shown when a new password has fewer than [`PASSWORD_MIN_CHARS`] characters.
pub const PASSWORD_TOO_SHORT: &str = "Use at least 12 characters.";

/// Shown when the two entries of a new password differ.
pub const PASSWORDS_DIFFER: &str = "The two don't match. Type both again.";

/// Shown after a password that didn't open the vault.
pub const PASSWORD_WRONG: &str = "That's not the password.";

/// A typed password. Its `Debug` shows nothing of it, and dropping it clears
/// its memory.
#[derive(Default, PartialEq, Eq)]
pub struct Password(Zeroizing<String>);

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(..)")
    }
}

impl Password {
    /// The password itself, for the pipe to the program that needs it.
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    /// Whether the person left the field empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn chars(&self) -> usize {
        self.0.chars().count()
    }

    fn push(&mut self, letter: char) {
        let needed = self.0.len() + letter.len_utf8();
        if needed > self.0.capacity() {
            // Growing a String in place can leave the old text behind in freed
            // memory. Copy it into a larger one, so that the old one is cleared.
            let mut larger = Zeroizing::new(String::with_capacity(needed.max(256) * 2));
            larger.push_str(&self.0);
            self.0 = larger;
        }
        self.0.push(letter);
    }

    fn clear(&mut self) {
        self.0.zeroize();
    }
}

/// What a key press did to the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordKey {
    Ignored,
    Changed,
    /// The password is complete: take it with [`PasswordForm::into_password`].
    Done,
    /// Ctrl-C.
    Interrupt,
}

/// What the screen shows of a [`PasswordForm`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswordPage {
    pub title: String,
    /// The text above the fields, with empty lines between paragraphs.
    pub body: Vec<String>,
    /// Each field's label and how many characters it has.
    pub fields: Vec<(String, usize)>,
    /// The field that takes the keys.
    pub focus: usize,
    /// What was wrong with the last entry, or empty.
    pub status: String,
}

/// The question for a password: the field being typed into, and the checks.
#[derive(Debug)]
pub struct PasswordForm {
    title: &'static str,
    body: Vec<String>,
    fields: Vec<(&'static str, Password)>,
    focus: usize,
    status: &'static str,
    /// Enter on an empty field is an answer: leave the vault locked.
    may_be_empty: bool,
}

impl PasswordForm {
    /// Asks twice for the password of a new vault.
    pub fn choose_for_vault() -> Self {
        Self::new(
            "Choose a password for your vault",
            &[
                "The Credential Vault locks your sign-ins and keys. This computer can't keep the vault's own key safe by itself, so a password does it.",
                "After every restart of this computer, enter it with `ck auth unlock`. Until then your Fonsos here wait, and your phone can't reach this computer. CortexKit doesn't store the password anywhere. If you forget it, only your recovery key helps, which Setup shows you next.",
            ],
            &["Password", "Again"],
        )
    }

    /// Asks once for the password of a vault that is locked.
    pub fn unlock_vault() -> Self {
        Self::new(
            "Credential Vault",
            &["Your vault is locked since this computer started. Enter its password."],
            &["Password"],
        )
    }

    /// Asks once for the password of a vault that an earlier installation left
    /// behind. An empty field leaves it locked.
    pub fn unlock_kept_vault() -> Self {
        let mut form = Self::new(
            "Your vault is still here",
            &[
                "The vault from your earlier installation is still on this computer. Its password opens it, and your sign-ins and keys are back.",
                "If you leave the field empty, Setup ends here and your vault stays locked.",
            ],
            &["Password"],
        );
        form.may_be_empty = true;
        form
    }

    fn new(title: &'static str, paragraphs: &[&str], labels: &[&'static str]) -> Self {
        let mut body = Vec::new();
        for paragraph in paragraphs {
            if !body.is_empty() {
                body.push(String::new());
            }
            body.push((*paragraph).to_string());
        }
        Self {
            title,
            body,
            fields: labels
                .iter()
                .map(|label| (*label, Password::default()))
                .collect(),
            focus: 0,
            status: "",
            may_be_empty: false,
        }
    }

    /// Says what was wrong with the previous answer to the same question.
    pub fn with_status(mut self, status: &'static str) -> Self {
        self.status = status;
        self
    }

    /// Adds `lines` as a last paragraph above the fields, for example what helps
    /// somebody who forgot the password. Each line starts on a line of its own.
    pub fn with_note(mut self, lines: &[String]) -> Self {
        self.body.push(String::new());
        self.body.extend_from_slice(lines);
        self
    }

    /// What a screen may show.
    pub fn page(&self) -> PasswordPage {
        PasswordPage {
            title: self.title.to_string(),
            body: self.body.clone(),
            fields: self
                .fields
                .iter()
                .map(|(label, typed)| (label.to_string(), typed.chars()))
                .collect(),
            focus: self.focus,
            status: self.status.to_string(),
        }
    }

    /// The password, once [`PasswordKey::Done`] came back.
    pub fn into_password(mut self) -> Password {
        std::mem::take(&mut self.fields[0].1)
    }

    /// Applies a key press. Every printable character belongs to the password,
    /// also the letters that other questions use to move around.
    pub fn key(&mut self, key: KeyEvent) -> PasswordKey {
        if key.kind == KeyEventKind::Release {
            return PasswordKey::Ignored;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c') if control => PasswordKey::Interrupt,
            // Windows reports a character typed with AltGr as Control and Alt.
            KeyCode::Char(letter) if control == alt => self.type_letter(letter),
            KeyCode::Backspace => {
                self.status = "";
                let typed = &mut self.fields[self.focus].1;
                if typed.0.pop().is_none() {
                    PasswordKey::Ignored
                } else {
                    PasswordKey::Changed
                }
            }
            KeyCode::Up | KeyCode::BackTab if self.focus > 0 => {
                self.focus -= 1;
                PasswordKey::Changed
            }
            KeyCode::Down | KeyCode::Tab if self.focus + 1 < self.fields.len() => {
                self.focus += 1;
                PasswordKey::Changed
            }
            KeyCode::Enter => self.enter(),
            _ => PasswordKey::Ignored,
        }
    }

    /// Adds pasted text. A password is one line, so the text ends at the first
    /// line break.
    pub fn paste(&mut self, text: &str) -> PasswordKey {
        let line = text.split(['\r', '\n']).next().unwrap_or_default();
        let mut outcome = PasswordKey::Ignored;
        for letter in line.chars() {
            if self.type_letter(letter) == PasswordKey::Changed {
                outcome = PasswordKey::Changed;
            }
        }
        outcome
    }

    fn type_letter(&mut self, letter: char) -> PasswordKey {
        if letter.is_control() {
            return PasswordKey::Ignored;
        }
        self.status = "";
        self.fields[self.focus].1.push(letter);
        PasswordKey::Changed
    }

    fn enter(&mut self) -> PasswordKey {
        let is_new = self.fields.len() > 1;
        if is_new && self.fields[0].1.chars() < PASSWORD_MIN_CHARS {
            self.focus = 0;
            self.status = PASSWORD_TOO_SHORT;
            return PasswordKey::Changed;
        }
        if self.fields[0].1.is_empty() && !self.may_be_empty {
            return PasswordKey::Ignored;
        }
        if self.focus + 1 < self.fields.len() {
            self.status = "";
            self.focus += 1;
            return PasswordKey::Changed;
        }
        if is_new && self.fields[0].1 != self.fields[1].1 {
            for (_, typed) in &mut self.fields {
                typed.clear();
            }
            self.focus = 0;
            self.status = PASSWORDS_DIFFER;
            return PasswordKey::Changed;
        }
        PasswordKey::Done
    }
}

/// How a question for a password on the plain terminal ended.
#[derive(Debug, PartialEq, Eq)]
pub enum PasswordAnswer {
    Entered(Password),
    /// Ctrl-C.
    Interrupted,
}

/// Asks on a terminal without the full screen: the text, then one line per
/// field with a `dot` for every character. `input` must read single keys, so
/// raw mode is on until this returns.
pub fn ask_password_on_terminal(
    mut form: PasswordForm,
    columns: u16,
    dot: char,
    input: &mut impl Input,
    raw: &mut impl RawMode,
    out: &mut impl Write,
) -> io::Result<PasswordAnswer> {
    use crate::screens::upgrade::wrap_verbatim;

    struct Raw<'a, R: RawMode>(&'a mut R);
    impl<R: RawMode> Drop for Raw<'_, R> {
        fn drop(&mut self) {
            let _ = self.0.disable();
        }
    }

    writeln!(out, "{}\n", form.title)?;
    for paragraph in &form.body {
        for line in wrap_verbatim(paragraph, usize::from(columns.max(1))) {
            writeln!(out, "{}", line.trim_end())?;
        }
    }
    writeln!(out)?;
    out.flush()?;

    raw.enable()?;
    let _raw = Raw(raw);
    // A key pressed before the question was there doesn't belong to the answer.
    while let Some(event) = input.next(Duration::ZERO)? {
        if let Event::Paste(mut text) = event {
            text.zeroize();
        }
    }

    // Raw mode needs its own carriage returns.
    let show_field = |out: &mut dyn Write, page: &PasswordPage| {
        if !page.status.is_empty() {
            write!(out, "{}\r\n", page.status)?;
        }
        let (label, typed) = &page.fields[page.focus];
        write!(out, "{label}: {}", dot.to_string().repeat(*typed))?;
        out.flush()
    };
    let mut shown = form.page();
    show_field(out, &shown)?;
    loop {
        let outcome = match input.next(Duration::from_millis(100))? {
            Some(Event::Key(key)) => form.key(key),
            Some(Event::Paste(mut text)) => {
                let outcome = form.paste(&text);
                text.zeroize();
                outcome
            }
            _ => continue,
        };
        match outcome {
            PasswordKey::Ignored => {}
            PasswordKey::Changed => {
                let page = form.page();
                if page.focus != shown.focus || !page.status.is_empty() {
                    write!(out, "\r\n")?;
                    show_field(out, &page)?;
                } else {
                    let (now, before) = (page.fields[page.focus].1, shown.fields[page.focus].1);
                    write!(
                        out,
                        "{}",
                        dot.to_string().repeat(now.saturating_sub(before))
                    )?;
                    write!(out, "{}", "\u{8} \u{8}".repeat(before.saturating_sub(now)))?;
                    out.flush()?;
                }
                shown = page;
            }
            PasswordKey::Done => {
                write!(out, "\r\n")?;
                out.flush()?;
                return Ok(PasswordAnswer::Entered(form.into_password()));
            }
            PasswordKey::Interrupt => {
                write!(out, "\r\n")?;
                out.flush()?;
                return Ok(PasswordAnswer::Interrupted);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn press(form: &mut PasswordForm, code: KeyCode) -> PasswordKey {
        form.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(form: &mut PasswordForm, text: &str) {
        for letter in text.chars() {
            assert_eq!(press(form, KeyCode::Char(letter)), PasswordKey::Changed);
        }
    }

    #[test]
    fn a_new_password_needs_twelve_unicode_characters() {
        let mut form = PasswordForm::choose_for_vault();
        // Eleven characters, but many more bytes.
        type_text(&mut form, "ééééééééééé");
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Changed);
        let page = form.page();
        assert_eq!(page.status, "Use at least 12 characters.");
        assert_eq!((page.focus, page.fields[0].1), (0, 11));

        type_text(&mut form, "é");
        assert_eq!(form.page().status, "", "typing takes the message away");
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Changed);
        assert_eq!(form.page().focus, 1);
        form.paste("éééééééééééé\n");
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Done);
        assert_eq!(form.into_password().as_bytes(), "éééééééééééé".as_bytes());
    }

    #[test]
    fn different_entries_empty_both_fields() {
        let mut form = PasswordForm::choose_for_vault();
        type_text(&mut form, "correct horse");
        press(&mut form, KeyCode::Enter);
        type_text(&mut form, "correct house");
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Changed);
        let page = form.page();
        assert_eq!(page.status, "The two don't match. Type both again.");
        assert_eq!(page.focus, 0);
        assert_eq!(
            page.fields,
            [("Password".to_string(), 0), ("Again".to_string(), 0)]
        );
    }

    #[test]
    fn a_short_first_entry_is_refused_from_the_second_field_too() {
        let mut form = PasswordForm::choose_for_vault();
        type_text(&mut form, "short");
        press(&mut form, KeyCode::Tab);
        type_text(&mut form, "short");
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Changed);
        assert_eq!(form.page().status, PASSWORD_TOO_SHORT);
        assert_eq!(form.page().focus, 0);
    }

    #[test]
    fn letters_that_move_elsewhere_are_typed_and_backspace_removes_one() {
        let mut form = PasswordForm::unlock_vault();
        type_text(&mut form, "jkq ?");
        assert_eq!(press(&mut form, KeyCode::Backspace), PasswordKey::Changed);
        assert_eq!(press(&mut form, KeyCode::Esc), PasswordKey::Ignored);
        let mut release = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert_eq!(form.key(release), PasswordKey::Ignored);
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(form.key(ctrl_u), PasswordKey::Ignored);
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Done);
        assert_eq!(form.into_password().as_bytes(), b"jkq ");
    }

    #[test]
    fn an_existing_password_may_be_short_but_not_empty() {
        let mut form = PasswordForm::unlock_vault();
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Ignored);
        type_text(&mut form, "old");
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Done);
    }

    #[test]
    fn only_a_kept_vault_can_be_left_locked_with_an_empty_field() {
        let mut form = PasswordForm::unlock_kept_vault();
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Done);
        assert!(form.into_password().is_empty());
        let mut form = PasswordForm::unlock_kept_vault();
        type_text(&mut form, "old");
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Done);
        assert_eq!(form.into_password().as_bytes(), b"old");
        let mut form = PasswordForm::choose_for_vault();
        press(&mut form, KeyCode::Enter);
        assert_eq!(form.page().status, PASSWORD_TOO_SHORT);
    }

    #[test]
    fn a_note_follows_the_text_and_leaves_the_rest_as_it_is() {
        let plain = PasswordForm::unlock_kept_vault().page();
        let note = ["Forgot it? Run:".to_string(), "  ck example".to_string()];
        let mut form = PasswordForm::unlock_kept_vault().with_note(&note);
        let page = form.page();
        let (before, after) = page.body.split_at(plain.body.len());
        assert_eq!(before, plain.body);
        assert_eq!(after, ["", "Forgot it? Run:", "  ck example"]);
        assert_eq!((page.fields, page.status), (plain.fields, plain.status));
        assert_eq!(press(&mut form, KeyCode::Enter), PasswordKey::Done);
    }

    #[test]
    fn debug_output_never_has_the_password() {
        let mut form = PasswordForm::choose_for_vault();
        type_text(&mut form, "correct horse");
        assert!(!format!("{form:?} {:?}", form.page()).contains("correct"));
        press(&mut form, KeyCode::Enter);
        type_text(&mut form, "correct horse");
        press(&mut form, KeyCode::Enter);
        assert_eq!(format!("{:?}", form.into_password()), "Password(..)");
    }

    #[test]
    fn a_long_password_survives_growing() {
        let long = "abcdefghij".repeat(200);
        let mut form = PasswordForm::unlock_vault();
        form.paste(&long);
        assert_eq!(form.into_password().as_bytes(), long.as_bytes());
    }

    struct Keys {
        early: VecDeque<Event>,
        later: VecDeque<Event>,
    }

    impl Input for Keys {
        fn next(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
            if timeout.is_zero() {
                return Ok(self.early.pop_front());
            }
            assert!(self.early.is_empty(), "an early key answered the question");
            self.later
                .pop_front()
                .map(Some)
                .ok_or_else(|| io::Error::other("no more keys"))
        }
    }

    #[derive(Default)]
    struct Raw(Vec<&'static str>);

    impl RawMode for Raw {
        fn enable(&mut self) -> io::Result<()> {
            self.0.push("enable");
            Ok(())
        }

        fn disable(&mut self) -> io::Result<()> {
            self.0.push("disable");
            Ok(())
        }
    }

    fn keys(text: &str) -> VecDeque<Event> {
        text.chars()
            .map(|letter| {
                let (code, modifiers) = match letter {
                    '\n' => (KeyCode::Enter, KeyModifiers::NONE),
                    '\u{8}' => (KeyCode::Backspace, KeyModifiers::NONE),
                    '\u{3}' => (KeyCode::Char('c'), KeyModifiers::CONTROL),
                    letter => (KeyCode::Char(letter), KeyModifiers::NONE),
                };
                Event::Key(KeyEvent::new(code, modifiers))
            })
            .collect()
    }

    fn ask(early: &str, later: &str) -> (io::Result<PasswordAnswer>, String, Vec<&'static str>) {
        let mut raw = Raw::default();
        let mut out = Vec::new();
        let answer = ask_password_on_terminal(
            PasswordForm::choose_for_vault(),
            80,
            '•',
            &mut Keys {
                early: keys(early),
                later: keys(later),
            },
            &mut raw,
            &mut out,
        );
        (answer, String::from_utf8(out).unwrap(), raw.0)
    }

    #[test]
    fn the_plain_terminal_shows_dots_and_starts_after_early_keys() {
        let (answer, out, raw) = ask(
            "early\n",
            "short\ncorrect hors\u{8}se\nother\nshortcorrect horse\nshortcorrect horse\n",
        );
        let PasswordAnswer::Entered(password) = answer.unwrap() else {
            panic!("the password was complete");
        };
        assert_eq!(password.as_bytes(), b"shortcorrect horse");
        assert_eq!(raw, ["enable", "disable"]);
        assert!(!out.contains("short") && !out.contains("correct"), "{out}");
        let fields = out.split_once("shows you next.\n\n").unwrap().1;
        assert_eq!(
            fields,
            format!(
                "Password: {}\r\nUse at least 12 characters.\r\nPassword: {}{}\u{8} \u{8}{}\r\n\
                 Again: {}\r\nThe two don't match. Type both again.\r\nPassword: {}\r\nAgain: {}\r\n",
                "•".repeat(5),
                "•".repeat(5),
                "•".repeat(12),
                "•".repeat(2),
                "•".repeat(5),
                "•".repeat(18),
                "•".repeat(18),
            )
        );
    }

    #[test]
    fn ctrl_c_ends_the_plain_question_and_restores_the_terminal() {
        let (answer, _, raw) = ask("", "secret words\u{3}");
        assert_eq!(answer.unwrap(), PasswordAnswer::Interrupted);
        assert_eq!(raw, ["enable", "disable"]);
        // A keyboard that can't be read ends the question as well.
        let (answer, _, raw) = ask("", "x");
        assert!(answer.is_err());
        assert_eq!(raw, ["enable", "disable"]);
    }
}
