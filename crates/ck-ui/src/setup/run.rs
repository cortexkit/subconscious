//! The full-screen loop behind [`SetupScreen`].
//!
//! Setup runs on the caller's thread and blocks there (downloads, installs,
//! restarts), so the screen runs on its own thread: it draws the shared
//! [`SetupView`] ten times a second, reads keys, and answers questions over
//! a channel. Its [`TerminalGuard`] puts the terminal back when the loop
//! ends, when the screen is dropped (also while a panic unwinds the setup
//! thread), and before Ctrl-C ends the process.

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, MutexGuard, PoisonError, Weak,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::Terminal;
use zeroize::Zeroize;

use super::{
    Checklist, KeyOutcome, Page, Password, PasswordForm, PasswordKey, Question, SetupView,
};
use crate::app::{
    clear_screen, install_panic_hook, restore_panic_hook, CrosstermRawMode, PanicHook, RawMode,
    TerminalGuard,
};
use crate::theme::{detect_theme, Theme};

/// How long the loop waits for a key before drawing the next spinner frame.
const TICK: Duration = Duration::from_millis(100);

/// After this many failed reads in a row, the keyboard counts as unreadable.
const UNREADABLE_TICKS: u32 = 20;

/// Where the screen reads key presses. The real one is [`TerminalInput`];
/// tests feed events without a terminal.
pub trait Input: Send + 'static {
    /// The next event, or `None` when none came within `timeout`.
    fn next(&mut self, timeout: Duration) -> io::Result<Option<Event>>;
}

/// Key presses from the terminal.
pub struct TerminalInput;

impl Input for TerminalInput {
    fn next(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
        if crossterm::event::poll(timeout)? {
            crossterm::event::read().map(Some)
        } else {
            Ok(None)
        }
    }
}

/// What runs after Ctrl-C, once the terminal is back to normal.
pub type Interrupt = Box<dyn FnOnce() + Send + 'static>;

/// Gets the choice that the person made on a [`Page`], or `None` for esc. It is
/// dropped without a call when another page takes the place of this one.
pub type PageAnswer = Box<dyn FnOnce(Option<usize>) + Send + 'static>;

enum Command {
    Ask(Question, Reply),
    AskChecklist(Checklist, Reply),
    AskPassword(PasswordForm, Reply),
    ShowPage(Page, PageAnswer),
    ClosePage(Sender<()>),
    /// The summary shows; answer once the person closes it.
    Close(Sender<()>),
    /// Clear the terminal and draw every cell again, over anything a child
    /// program printed on top of the screen.
    Repaint,
    Suspend(Sender<io::Result<()>>, Receiver<Sender<io::Result<()>>>),
    Stop,
}

enum Reply {
    Choice(Sender<Option<usize>>),
    Checklist(Sender<Option<Vec<usize>>>),
    Password(Sender<Password>),
    Page(PageAnswer),
}

/// The setup screen while it is on the terminal.
pub struct SetupScreen {
    view: Arc<Mutex<SetupView>>,
    commands: Sender<Command>,
    thread: Mutex<Option<JoinHandle<()>>>,
    panic_hook: Mutex<Option<Arc<PanicHook>>>,
    drain_key: Arc<Mutex<Weak<AtomicBool>>>,
}

impl SetupScreen {
    /// Takes over this process's terminal. `interrupt` runs on Ctrl-C, after
    /// the terminal is restored.
    pub fn start(interrupt: Interrupt) -> io::Result<SetupScreen> {
        let hook = install_panic_hook();
        let started = (|| {
            let guard = TerminalGuard::enter(io::stdout(), CrosstermRawMode)?;
            // The background color query needs raw mode, and must finish
            // before the loop starts reading keys.
            let theme = detect_theme();
            crate::glyphs::choose_for_terminal();
            let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
            clear_screen(&mut terminal)?;
            Self::spawn(terminal, guard, TerminalInput, theme, interrupt)
        })();
        match started {
            Ok(screen) => {
                *screen
                    .panic_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(hook);
                Ok(screen)
            }
            Err(error) => {
                restore_panic_hook(hook);
                Err(error)
            }
        }
    }

    /// [`SetupScreen::start`] with every terminal part supplied, so tests
    /// can run the loop without a terminal.
    pub fn start_with<B, W, R, I>(
        terminal: Terminal<B>,
        out: W,
        raw: R,
        input: I,
        theme: Theme,
        interrupt: Interrupt,
    ) -> io::Result<SetupScreen>
    where
        B: Backend + Send + 'static,
        W: Write + Send + 'static,
        R: RawMode + Send + 'static,
        I: Input,
    {
        let guard = TerminalGuard::enter(out, raw)?;
        Self::spawn(terminal, guard, input, theme, interrupt)
    }

    fn spawn<B, W, R, I>(
        terminal: Terminal<B>,
        guard: TerminalGuard<W, R>,
        input: I,
        theme: Theme,
        interrupt: Interrupt,
    ) -> io::Result<SetupScreen>
    where
        B: Backend + Send + 'static,
        W: Write + Send + 'static,
        R: RawMode + Send + 'static,
        I: Input,
    {
        let view = Arc::new(Mutex::new(SetupView::default()));
        let (commands, receiver) = mpsc::channel();
        let shared = Arc::clone(&view);
        let drain_key = Arc::new(Mutex::new(Weak::new()));
        let screen_key = Arc::clone(&drain_key);
        let thread = thread::Builder::new()
            .name("ck-setup-screen".into())
            .spawn(move || {
                Loop {
                    terminal,
                    guard,
                    input,
                    theme,
                    view: shared,
                    commands: receiver,
                    interrupt: Some(interrupt),
                    asked: None,
                    password: None,
                    closing: None,
                    unreadable: 0,
                    drain_key: screen_key,
                }
                .run()
            })?;
        Ok(SetupScreen {
            view,
            commands,
            thread: Mutex::new(Some(thread)),
            panic_hook: Mutex::new(None),
            drain_key,
        })
    }

    /// Changes what the screen shows; the next frame draws it.
    pub fn update(&self, change: impl FnOnce(&mut SetupView)) {
        change(&mut lock(&self.view));
    }

    /// Gives R to a displayed accepting drain until its caller drops the flag.
    /// The screen still owns key reads, questions and terminal restoration.
    pub fn watch_drain_key(&self) -> Arc<AtomicBool> {
        let requested = Arc::new(AtomicBool::new(false));
        *self
            .drain_key
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&requested);
        requested
    }

    /// What the screen shows now.
    pub fn view(&self) -> SetupView {
        lock(&self.view).clone()
    }

    /// Asks `question` and waits for the answer: the index of the picked
    /// choice, or `None` when the person dismissed it or the screen is gone.
    pub fn ask(&self, question: Question) -> Option<usize> {
        self.try_ask(question).ok().flatten()
    }

    /// Like [`Self::ask`], but reports a closed screen separately from dismissal.
    pub fn try_ask(&self, question: Question) -> io::Result<Option<usize>> {
        let closed = || io::Error::other("the setup screen closed before receiving an answer");
        let (answer, answered) = mpsc::channel();
        self.commands
            .send(Command::Ask(question, Reply::Choice(answer)))
            .map_err(|_| closed())?;
        answered.recv().map_err(|_| closed())
    }

    /// Asks for all ticked row indexes, or returns `None` when left.
    pub fn ask_checklist(&self, checklist: Checklist) -> Option<Vec<usize>> {
        let (answer, answered) = mpsc::channel();
        self.commands
            .send(Command::AskChecklist(checklist, Reply::Checklist(answer)))
            .ok()?;
        answered.recv().ok().flatten()
    }

    /// Asks for a password with `form` and waits for it. `None` when the screen
    /// is gone, for example after Ctrl-C.
    pub fn ask_password(&self, form: PasswordForm) -> Option<Password> {
        let (answer, answered) = mpsc::channel();
        self.commands
            .send(Command::AskPassword(form, Reply::Password(answer)))
            .ok()?;
        answered.recv().ok()
    }

    /// Shows `page` in place of the one before and returns at once. `answer` gets
    /// the person's choice. Returns false when the screen is gone.
    pub fn show_page(&self, page: Page, answer: PageAnswer) -> bool {
        self.commands.send(Command::ShowPage(page, answer)).is_ok()
    }

    /// Takes the page away. A code that was on it is off the terminal when this
    /// returns.
    pub fn close_page(&self) {
        let (closed, waiting) = mpsc::channel();
        if self.commands.send(Command::ClosePage(closed)).is_ok() {
            let _ = waiting.recv();
        }
    }

    /// Draws every cell again on the next frame.
    pub fn repaint(&self) {
        let _ = self.commands.send(Command::Repaint);
    }

    /// Releases the terminal and stops reading keys until `run` returns.
    pub fn with_terminal<T>(&self, run: impl FnOnce() -> T) -> io::Result<T> {
        let released = self.release_terminal()?;
        let result = run();
        released.take_back()?;
        Ok(result)
    }

    /// Releases the terminal and stops reading keys until the returned value is
    /// given back or dropped. A [`Page`] that is open closes for good, so that its
    /// code doesn't stay behind.
    pub fn release_terminal(&self) -> io::Result<ReleasedTerminal> {
        let (ready, released) = mpsc::channel();
        let (resume, suspended) = mpsc::channel();
        self.commands
            .send(Command::Suspend(ready, suspended))
            .map_err(|_| io::Error::other("the setup screen is closed"))?;
        released.recv().map_err(closed_during_handoff)??;
        Ok(ReleasedTerminal {
            resume: Some(resume),
        })
    }

    /// Waits until the person closes the summary (set it first with
    /// [`SetupScreen::update`]), then gives the terminal back. Later calls
    /// return at once.
    pub fn close(&self) {
        let (closed, waiting) = mpsc::channel();
        if self.commands.send(Command::Close(closed)).is_ok() {
            let _ = waiting.recv();
        }
        self.stop();
    }

    fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        let hook = self
            .panic_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            restore_panic_hook(hook);
        }
    }
}

fn closed_during_handoff(_: mpsc::RecvError) -> io::Error {
    io::Error::other("the setup screen closed during terminal handoff")
}

/// The terminal while the setup screen is off it.
#[must_use = "the screen comes back when this is dropped"]
pub struct ReleasedTerminal {
    resume: Option<Sender<Sender<io::Result<()>>>>,
}

impl ReleasedTerminal {
    /// Puts the screen back and reports whether that worked.
    pub fn take_back(mut self) -> io::Result<()> {
        self.resume_screen()
    }

    fn resume_screen(&mut self) -> io::Result<()> {
        let Some(resume) = self.resume.take() else {
            return Ok(());
        };
        let (ready, resumed) = mpsc::channel();
        resume
            .send(ready)
            .map_err(|_| io::Error::other("could not resume the setup screen"))?;
        resumed.recv().map_err(closed_during_handoff)?
    }
}

impl Drop for ReleasedTerminal {
    fn drop(&mut self) {
        let _ = self.resume_screen();
    }
}

impl Drop for SetupScreen {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock(view: &Mutex<SetupView>) -> MutexGuard<'_, SetupView> {
    // A panic while the view was held leaves it readable; the screen should
    // still be able to restore the terminal and show what it has.
    view.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Loop<B: Backend, W: Write, R: RawMode, I: Input> {
    terminal: Terminal<B>,
    guard: TerminalGuard<W, R>,
    input: I,
    theme: Theme,
    view: Arc<Mutex<SetupView>>,
    commands: Receiver<Command>,
    interrupt: Option<Interrupt>,
    asked: Option<Reply>,
    /// The open question for a password. The view knows only its dots.
    password: Option<PasswordForm>,
    closing: Option<Sender<()>>,
    /// How often in a row the keyboard couldn't be read.
    unreadable: u32,
    drain_key: Arc<Mutex<Weak<AtomicBool>>>,
}

impl<B: Backend, W: Write, R: RawMode, I: Input> Loop<B, W, R, I> {
    fn run(mut self) {
        loop {
            if !self.take_commands() {
                break;
            }
            let (columns, rows) = self.draw();
            match self.input.next(TICK) {
                Ok(Some(Event::Key(key))) => {
                    self.unreadable = 0;
                    if self.asked.is_none()
                        && self.closing.is_none()
                        && key.kind == KeyEventKind::Press
                        && matches!(key.code, KeyCode::Char('r' | 'R'))
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
                    {
                        if let Some(requested) = self
                            .drain_key
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .upgrade()
                        {
                            requested.store(true, Ordering::Relaxed);
                            continue;
                        }
                    }
                    let outcome = if self.password.is_some() {
                        self.password_input(|form| form.key(key))
                    } else {
                        lock(&self.view).key_in_viewport(key, columns, rows)
                    };
                    if !self.act(outcome) {
                        break;
                    }
                }
                Ok(Some(Event::Paste(mut text))) => {
                    self.unreadable = 0;
                    let outcome = self.password_input(|form| form.paste(&text));
                    text.zeroize();
                    if !self.act(outcome) {
                        break;
                    }
                }
                // A resize needs nothing more: the next draw fits the new
                // size and draws every cell.
                Ok(_) => self.unreadable = 0,
                // Work goes on without input. A screen that waits for a key
                // nobody can press must not stay.
                Err(_) => {
                    self.unreadable += 1;
                    if self.unreadable > UNREADABLE_TICKS && self.waits_for_a_key() {
                        self.leave_unreadable_terminal();
                        break;
                    }
                    thread::sleep(TICK);
                }
            }
            lock(&self.view).tick += 1;
        }
        let _ = self.leave();
    }

    /// Gives the terminal back, without a code that is still on it: some terminals
    /// keep the last picture of a full screen.
    fn leave(&mut self) -> io::Result<()> {
        let page = lock(&self.view).page.take();
        if page.is_some_and(|page| page.code.is_some()) {
            let _ = clear_screen(&mut self.terminal);
            let _ = self.terminal.backend_mut().flush();
        }
        self.guard.restore()
    }

    fn show_page(&mut self, mut page: Page, answer: PageAnswer) {
        let before = lock(&self.view).page.take();
        match &before {
            // A new code comes by itself. It must neither move the cursor nor take
            // the key that the person is pressing.
            Some(before) if before.choices == page.choices => page.selected = before.selected,
            _ => self.discard_pending_input(),
        }
        let old_code = before.and_then(|before| before.code);
        if old_code.is_some() && old_code != page.code {
            let _ = clear_screen(&mut self.terminal);
        }
        self.asked = (!page.choices.is_empty()).then_some(Reply::Page(answer));
        lock(&self.view).page = Some(page);
    }

    /// Takes the setup thread's requests. Returns false to stop.
    fn take_commands(&mut self) -> bool {
        loop {
            match self.commands.try_recv() {
                Ok(Command::Ask(question, answer)) => {
                    self.discard_pending_input();
                    lock(&self.view).question = Some(question);
                    self.asked = Some(answer);
                }
                Ok(Command::AskChecklist(checklist, answer)) => {
                    self.discard_pending_input();
                    lock(&self.view).checklist = Some(checklist);
                    self.asked = Some(answer);
                }
                Ok(Command::AskPassword(form, answer)) => {
                    self.discard_pending_input();
                    lock(&self.view).password = Some(form.page());
                    self.password = Some(form);
                    self.asked = Some(answer);
                }
                Ok(Command::ShowPage(page, answer)) => self.show_page(page, answer),
                Ok(Command::ClosePage(closed)) => {
                    lock(&self.view).page = None;
                    if matches!(self.asked, Some(Reply::Page(_))) {
                        self.asked = None;
                    }
                    let _ = clear_screen(&mut self.terminal);
                    self.draw();
                    let _ = closed.send(());
                }
                Ok(Command::Close(closed)) => {
                    self.discard_pending_input();
                    self.closing = Some(closed);
                }
                Ok(Command::Repaint) => {
                    let _ = clear_screen(&mut self.terminal);
                }
                Ok(Command::Suspend(ready, suspended)) => {
                    if matches!(self.asked, Some(Reply::Page(_))) {
                        self.asked = None;
                    }
                    let restored = self.leave();
                    let ok = restored.is_ok();
                    if ready.send(restored).is_err() || !ok {
                        return false;
                    }
                    let Ok(resumed) = suspended.recv() else {
                        return false;
                    };
                    let result = self.guard.resume().and_then(|()| {
                        clear_screen(&mut self.terminal)
                            .map_err(|_| io::Error::other("could not redraw the setup screen"))
                    });
                    let ok = result.is_ok();
                    if resumed.send(result).is_err() || !ok {
                        return false;
                    }
                }
                Ok(Command::Stop) | Err(TryRecvError::Disconnected) => return false,
                Err(TryRecvError::Empty) => return true,
            }
        }
    }

    fn waits_for_a_key(&self) -> bool {
        self.asked.is_some() || self.closing.is_some()
    }

    fn leave_unreadable_terminal(&mut self) {
        let _ = self.leave();
        if let Some(closed) = self.closing.take() {
            let _ = closed.send(());
            return;
        }
        eprintln!("ck can't read the keyboard in this window. Open a new terminal window and run the command again.");
        if let Some(interrupt) = self.interrupt.take() {
            interrupt();
        }
    }

    fn discard_pending_input(&mut self) {
        // A key pressed during the previous step must not answer a question
        // or dismiss a summary the person has not had a chance to read.
        while let Ok(Some(_)) = self.input.next(Duration::ZERO) {}
    }

    /// Gives a key press or pasted text to the open question for a password,
    /// and answers the question when the password is complete.
    fn password_input(
        &mut self,
        input: impl FnOnce(&mut PasswordForm) -> PasswordKey,
    ) -> KeyOutcome {
        let Some(form) = &mut self.password else {
            return KeyOutcome::Ignored;
        };
        match input(form) {
            PasswordKey::Ignored => KeyOutcome::Ignored,
            PasswordKey::Interrupt => KeyOutcome::Interrupt,
            PasswordKey::Changed => {
                lock(&self.view).password = Some(form.page());
                KeyOutcome::Moved
            }
            PasswordKey::Done => {
                lock(&self.view).password = None;
                if let (Some(form), Some(Reply::Password(answer))) =
                    (self.password.take(), self.asked.take())
                {
                    let _ = answer.send(form.into_password());
                }
                KeyOutcome::Moved
            }
        }
    }

    /// Carries out a key press. Returns false to stop.
    fn act(&mut self, outcome: KeyOutcome) -> bool {
        match outcome {
            KeyOutcome::Answer(_) | KeyOutcome::AcceptChecklist | KeyOutcome::Dismissed => {
                self.answer(outcome);
            }
            KeyOutcome::Close => {
                if let Some(closed) = self.closing.take() {
                    let _ = self.guard.restore();
                    let _ = closed.send(());
                    return false;
                }
            }
            KeyOutcome::Interrupt => {
                // Put the terminal back before whatever the interrupt does,
                // since it usually ends the process.
                let _ = self.leave();
                if let Some(interrupt) = self.interrupt.take() {
                    interrupt();
                }
                return false;
            }
            KeyOutcome::Ignored | KeyOutcome::Moved => {}
        }
        true
    }

    fn answer(&mut self, outcome: KeyOutcome) {
        let mut view = lock(&self.view);
        view.question = None;
        let checklist = view.checklist.take();
        if let Some(page) = &mut view.page {
            // The page stays until the next one, but it has its answer.
            page.choices.clear();
        }
        match self.asked.take() {
            Some(Reply::Choice(answer)) => {
                let choice = match outcome {
                    KeyOutcome::Answer(index) => Some(index),
                    _ => None,
                };
                let _ = answer.send(choice);
            }
            Some(Reply::Checklist(answer)) => {
                let ticks = checklist
                    .filter(|_| outcome == KeyOutcome::AcceptChecklist)
                    .map(|question| question.ticked());
                let _ = answer.send(ticks);
            }
            Some(Reply::Page(answer)) => answer(match outcome {
                KeyOutcome::Answer(index) => Some(index),
                _ => None,
            }),
            // Only `password_input` answers a question for a password.
            Some(Reply::Password(_)) | None => {}
        }
    }

    fn draw(&mut self) -> (u16, u16) {
        let mut view = lock(&self.view).clone();
        if self.closing.is_none() {
            // The summary asks for Enter, and until the request to close is here,
            // an Enter would be thrown away.
            view.summary = None;
        }
        let theme = self.theme;
        self.terminal
            .draw(|frame| crate::screens::setup::render(frame.buffer_mut(), &view, theme))
            .map_or((0, 0), |frame| (frame.area.width, frame.area.height))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::Tone;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Raw;

    impl RawMode for Raw {
        fn enable(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn disable(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct BufferedEnter {
        queued: bool,
        fresh: Arc<AtomicBool>,
    }

    impl Input for BufferedEnter {
        fn next(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
            if self.queued {
                self.queued = false;
            } else if timeout.is_zero() {
                return Ok(None);
            } else {
                self.fresh.store(true, Ordering::Relaxed);
            }
            Ok(Some(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            ))))
        }
    }

    #[test]
    fn an_enter_queued_before_the_summary_does_not_close_it() {
        let (commands, receiver) = mpsc::channel();
        let (closed, waiting) = mpsc::channel();
        let fresh = Arc::new(AtomicBool::new(false));
        let input = BufferedEnter {
            queued: true,
            fresh: Arc::clone(&fresh),
        };
        let view = Arc::new(Mutex::new(SetupView {
            summary: Some(vec![("Done.".into(), Tone::Plain)]),
            ..SetupView::default()
        }));
        commands.send(Command::Close(closed)).unwrap();
        Loop {
            terminal: Terminal::new(TestBackend::new(80, 24)).unwrap(),
            guard: TerminalGuard::enter(io::sink(), Raw).unwrap(),
            input,
            theme: Theme::test(),
            view,
            commands: receiver,
            interrupt: None,
            asked: None,
            password: None,
            closing: None,
            unreadable: 0,
            drain_key: Arc::default(),
        }
        .run();
        assert_eq!(waiting.try_recv(), Ok(()));
        assert!(
            fresh.load(Ordering::Relaxed),
            "the queued Enter closed the summary before a new Enter arrived"
        );
    }

    #[test]
    fn the_summary_shows_only_once_enter_can_close_it() {
        let (_commands, receiver) = mpsc::channel();
        let (closed, _waiting) = mpsc::channel();
        let mut screen = Loop {
            terminal: Terminal::new(TestBackend::new(80, 24)).unwrap(),
            guard: TerminalGuard::enter(io::sink(), Raw).unwrap(),
            input: NoKeyboard,
            theme: Theme::test(),
            view: Arc::new(Mutex::new(SetupView {
                summary: Some(vec![("All is well.".into(), Tone::Plain)]),
                ..SetupView::default()
            })),
            commands: receiver,
            interrupt: None,
            asked: None,
            password: None,
            closing: None,
            unreadable: 0,
            drain_key: Arc::default(),
        };
        let mut shows = |closing| {
            screen.closing = closing;
            screen.draw();
            let cells = screen.terminal.backend().buffer().content();
            let text: String = cells.iter().map(|cell| cell.symbol()).collect();
            text.contains("All is well.")
        };
        assert!(!shows(None));
        assert!(shows(Some(closed)));
    }

    /// Keys that were waiting before the question, then keys typed after it.
    struct EarlyAndTyped {
        early: Vec<KeyCode>,
        typed: Vec<KeyCode>,
    }

    impl Input for EarlyAndTyped {
        fn next(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
            let next = match self.early.pop() {
                None if timeout.is_zero() => None,
                None => self.typed.pop(),
                early => early,
            };
            Ok(next.map(|code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE))))
        }
    }

    #[test]
    fn a_key_queued_before_the_password_question_does_not_count() {
        let (commands, receiver) = mpsc::channel();
        let (answer, answered) = mpsc::channel();
        commands
            .send(Command::AskPassword(
                PasswordForm::unlock_vault(),
                Reply::Password(answer),
            ))
            .unwrap();
        let stop = thread::spawn(move || {
            let password = answered.recv().unwrap();
            commands.send(Command::Stop).unwrap();
            password
        });
        Loop {
            terminal: Terminal::new(TestBackend::new(80, 24)).unwrap(),
            guard: TerminalGuard::enter(io::sink(), Raw).unwrap(),
            input: EarlyAndTyped {
                early: vec![KeyCode::Enter, KeyCode::Char('x')],
                typed: vec![KeyCode::Enter, KeyCode::Char('b'), KeyCode::Char('a')],
            },
            theme: Theme::test(),
            view: Arc::new(Mutex::new(SetupView::default())),
            commands: receiver,
            interrupt: None,
            asked: None,
            password: None,
            closing: None,
            unreadable: 0,
            drain_key: Arc::default(),
        }
        .run();
        assert_eq!(stop.join().unwrap().as_bytes(), b"ab");
    }

    struct NoKeyboard;

    impl Input for NoKeyboard {
        fn next(&mut self, _: Duration) -> io::Result<Option<Event>> {
            Err(io::Error::other("no keyboard"))
        }
    }

    fn without_a_keyboard(command: Command, stopped: Arc<AtomicBool>) {
        let (commands, receiver) = mpsc::channel();
        commands.send(command).unwrap();
        Loop {
            terminal: Terminal::new(TestBackend::new(80, 24)).unwrap(),
            guard: TerminalGuard::enter(io::sink(), Raw).unwrap(),
            input: NoKeyboard,
            theme: Theme::test(),
            view: Arc::new(Mutex::new(SetupView::default())),
            commands: receiver,
            interrupt: Some(Box::new(move || stopped.store(true, Ordering::Relaxed))),
            asked: None,
            password: None,
            closing: None,
            unreadable: 0,
            drain_key: Arc::default(),
        }
        .run();
        drop(commands);
    }

    #[test]
    fn a_question_that_nobody_can_answer_ends_the_screen() {
        let (answer, answered) = mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let question = Question::new("Install CortexKit?", &[], &["Install", "Cancel"]);
        without_a_keyboard(
            Command::Ask(question, Reply::Choice(answer)),
            Arc::clone(&stopped),
        );
        assert!(stopped.load(Ordering::Relaxed));
        assert_eq!(answered.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn a_summary_that_nobody_can_close_closes_by_itself() {
        let (closed, waiting) = mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        without_a_keyboard(Command::Close(closed), Arc::clone(&stopped));
        assert_eq!(waiting.try_recv(), Ok(()));
        assert!(!stopped.load(Ordering::Relaxed));
    }
}
