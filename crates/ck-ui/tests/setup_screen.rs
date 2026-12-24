//! The setup screen's loop, driven without a terminal: questions answered
//! with keys, the summary closed with Enter, and the terminal restored after
//! the summary, after Ctrl-C, and while a panic unwinds the setup thread.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ck_ui::app::RawMode;
use ck_ui::setup::{Input, PasswordForm, Question, SetupScreen, Tone};
use ck_ui::Theme;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

#[derive(Clone, Default)]
struct Out(Arc<Mutex<Vec<u8>>>);

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Out {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[derive(Clone, Default)]
struct Raw(Arc<Mutex<Vec<&'static str>>>);

impl RawMode for Raw {
    fn enable(&mut self) -> io::Result<()> {
        self.0.lock().unwrap().push("enable");
        Ok(())
    }
    fn disable(&mut self) -> io::Result<()> {
        self.0.lock().unwrap().push("disable");
        Ok(())
    }
}

impl Raw {
    fn calls(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().clone()
    }
}

struct Keys(Receiver<Event>);

impl Input for Keys {
    fn next(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
        match self.0.recv_timeout(timeout) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                thread::sleep(timeout);
                Ok(None)
            }
        }
    }
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn start(interrupt: Box<dyn FnOnce() + Send>) -> (SetupScreen, Out, Raw, Sender<Event>) {
    let (out, raw) = (Out::default(), Raw::default());
    let (keys, input) = mpsc::channel();
    let terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
    let screen = SetupScreen::start_with(
        terminal,
        out.clone(),
        raw.clone(),
        Keys(input),
        Theme::test(),
        interrupt,
    )
    .unwrap();
    (screen, out, raw, keys)
}

fn no_interrupt() -> Box<dyn FnOnce() + Send> {
    Box::new(|| panic!("nothing pressed Ctrl-C"))
}

/// Waits until the screen shows a question, then presses `codes`.
fn answer(screen: &SetupScreen, keys: &Sender<Event>, codes: &[KeyCode]) {
    while screen.view().question.is_none() {
        thread::sleep(Duration::from_millis(5));
    }
    for code in codes {
        keys.send(key(*code)).unwrap();
    }
}

fn hub() -> Question {
    Question::new(
        "Your computers",
        &[],
        &[
            "This is my first CortexKit computer",
            "Add this computer to my other computers",
        ],
    )
}

#[test]
fn a_question_is_answered_with_the_arrow_keys_and_enter() {
    let (screen, _, raw, keys) = start(no_interrupt());
    let picked = thread::scope(|s| {
        s.spawn(|| answer(&screen, &keys, &[KeyCode::Down, KeyCode::Enter]));
        screen.ask(hub())
    });
    assert_eq!(picked, Some(1));
    assert_eq!(screen.view().question, None, "an answered question closes");

    let dismissed = thread::scope(|s| {
        s.spawn(|| answer(&screen, &keys, &[KeyCode::Esc]));
        screen.ask(hub())
    });
    assert_eq!(dismissed, None);
    assert_eq!(raw.calls(), ["enable"], "the screen is still up");
}

#[test]
fn the_summary_waits_for_enter_then_gives_the_terminal_back() {
    let (screen, out, raw, keys) = start(no_interrupt());
    screen.update(|view| view.summary = Some(vec![("Done.".into(), Tone::Plain)]));
    let closed = AtomicBool::new(false);
    thread::scope(|s| {
        s.spawn(|| {
            // Enter only counts once the summary waits for it.
            while !closed.load(Ordering::SeqCst) {
                let _ = keys.send(key(KeyCode::Enter));
                thread::sleep(Duration::from_millis(20));
            }
        });
        screen.close();
        closed.store(true, Ordering::SeqCst);
    });
    assert_eq!(raw.calls(), ["enable", "disable"]);
    assert!(out.text().contains("\x1b[?1049l"), "alternate screen off");
    assert!(out.text().contains("\x1b[?25h"), "cursor shown");
    drop(screen);
    assert_eq!(raw.calls(), ["enable", "disable"], "restored once");
}

#[test]
fn ctrl_c_restores_the_terminal_before_setup_ends() {
    let raw_at_interrupt = Arc::new(Mutex::new(None));
    let (done, interrupted) = mpsc::channel();
    let seen = Arc::clone(&raw_at_interrupt);
    let slot: Arc<Mutex<Option<Raw>>> = Arc::new(Mutex::new(None));
    let raw_slot = Arc::clone(&slot);
    let (screen, out, raw, keys) = start(Box::new(move || {
        let raw = raw_slot.lock().unwrap().clone().unwrap();
        *seen.lock().unwrap() = Some(raw.calls());
        done.send(()).unwrap();
    }));
    *slot.lock().unwrap() = Some(raw.clone());
    keys.send(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )))
    .unwrap();
    interrupted
        .recv_timeout(Duration::from_secs(10))
        .expect("Ctrl-C runs the interrupt");
    assert_eq!(
        raw_at_interrupt.lock().unwrap().clone().unwrap(),
        ["enable", "disable"],
        "raw mode is off before the interrupt runs"
    );
    assert!(out.text().contains("\x1b[?1049l"));
    // Nothing is left to answer a question.
    assert_eq!(screen.ask(hub()), None);
}

#[test]
fn a_panic_while_setup_runs_restores_the_terminal() {
    let (out, raw) = (Out::default(), Raw::default());
    let (o2, r2) = (out.clone(), raw.clone());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let (_keys, input) = mpsc::channel();
        let terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let _screen =
            SetupScreen::start_with(terminal, o2, r2, Keys(input), Theme::test(), no_interrupt())
                .unwrap();
        panic!("setup failed");
    }));
    assert!(result.is_err());
    assert_eq!(raw.calls(), ["enable", "disable"]);
    assert_eq!(out.text().matches("\x1b[?1049l").count(), 1);
}

/// Waits until the screen asks for a password, then types `text`; a line break
/// is Enter.
fn type_password(screen: &SetupScreen, keys: &Sender<Event>, text: &str) {
    while screen.view().password.is_none() {
        thread::sleep(Duration::from_millis(5));
    }
    for letter in text.chars() {
        keys.send(key(match letter {
            '\n' => KeyCode::Enter,
            letter => KeyCode::Char(letter),
        }))
        .unwrap();
    }
}

#[test]
fn a_typed_and_pasted_password_never_reaches_the_view() {
    let (screen, _, raw, keys) = start(no_interrupt());
    let password = thread::scope(|s| {
        s.spawn(|| {
            type_password(&screen, &keys, "correct ");
            keys.send(Event::Paste("horse\n".into())).unwrap();
            keys.send(key(KeyCode::Enter)).unwrap();
            while screen.view().password.unwrap().focus == 0 {
                thread::sleep(Duration::from_millis(5));
            }
            let view = screen.view();
            assert_eq!(view.password.as_ref().unwrap().fields[0].1, 13);
            assert!(!format!("{view:?}").contains("horse"));
            type_password(&screen, &keys, "correct horse\n");
        });
        screen.ask_password(PasswordForm::choose_for_vault())
    });
    assert_eq!(password.unwrap().as_bytes(), b"correct horse");
    assert_eq!(screen.view().password, None, "an answered question closes");
    assert_eq!(raw.calls(), ["enable"], "the screen is still up");
}

#[test]
fn ctrl_c_ends_the_question_for_a_password() {
    let (done, interrupted) = mpsc::channel();
    let (screen, _, raw, keys) = start(Box::new(move || done.send(()).unwrap()));
    let answer = thread::scope(|s| {
        s.spawn(|| {
            type_password(&screen, &keys, "correct horse");
            keys.send(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            )))
            .unwrap();
        });
        screen.ask_password(PasswordForm::choose_for_vault())
    });
    assert_eq!(answer, None);
    interrupted.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(raw.calls(), ["enable", "disable"]);
}
