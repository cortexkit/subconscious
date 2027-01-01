//! Where the pages stand: on setup's full screen, or as lines in the terminal.

use std::{
    io::{self, BufRead, Write},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
};

use ck_ui::setup::{Page, PageAnswer, ReleasedTerminal};
use subc_core::setup::presentation::ScreenSession;

use super::super::super::ck_terminal_confirm;

pub(super) trait Front {
    /// Shows `page` in place of the one before. `answer` gets the choice. Returns
    /// false when nobody can read it any more.
    fn show(&mut self, page: Page, answer: PageAnswer) -> bool;
    fn close(&mut self);
    /// Takes the page away, says `line`, and leaves the terminal to another program,
    /// which may ask a question in it. Until [`Front::take_back`], only this may be
    /// called again, with what to say next.
    fn lend(&mut self, line: &str);
    fn take_back(&mut self);
    /// Whether a page may have choices before it's known that this way works here.
    fn may_ask_early(&self) -> bool {
        true
    }
}

pub(super) struct OnScreen<'a> {
    screen: &'a ScreenSession,
    lent: Option<ReleasedTerminal>,
}

impl<'a> OnScreen<'a> {
    pub(super) fn new(screen: &'a ScreenSession) -> Self {
        Self { screen, lent: None }
    }
}

impl Front for OnScreen<'_> {
    fn show(&mut self, page: Page, answer: PageAnswer) -> bool {
        self.screen.show_page(page, answer)
    }

    fn close(&mut self) {
        self.screen.close_page();
    }

    fn lend(&mut self, line: &str) {
        if self.lent.is_none() {
            self.lent = self.screen.release_terminal().ok();
        }
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    fn take_back(&mut self) {
        ck_terminal_confirm::after_a_childs_question();
        if let Some(released) = self.lent.take() {
            let _ = released.take_back();
        }
    }
}

type ReadLine = dyn Fn(&mut String) -> io::Result<usize> + Send + Sync;
type Output = Arc<Mutex<dyn Write + Send>>;

/// The question that is open, for the thread that reads the terminal.
#[derive(Default)]
struct Reading {
    asked: Option<Asked>,
    /// A thread waits for a line. It can't be called back.
    waits: bool,
}

struct Asked {
    choices: usize,
    selected: usize,
    answer: PageAnswer,
}

/// Prints the pages one below the other. The person's line is read on a thread of
/// its own, because the page can change while nobody types anything.
pub(super) struct AsLines {
    output: Output,
    read_line: Arc<ReadLine>,
    /// The window's columns and rows, or `None` if it shows no colors.
    size: fn() -> Option<(u16, u16)>,
    /// Throws away what was typed before the question.
    discard: fn(),
    reading: Arc<(Mutex<Reading>, Condvar)>,
    shown: Option<Page>,
    had_code: bool,
}

impl AsLines {
    pub(super) fn on_terminal() -> Self {
        Self::new(
            Arc::new(Mutex::new(io::stdout())),
            Arc::new(|line: &mut String| io::stdin().lock().read_line(line)),
            || {
                let dumb = std::env::var("TERM").is_ok_and(|term| term == "dumb");
                terminal_size::terminal_size()
                    .filter(|_| !dumb)
                    .map(|(columns, rows)| (columns.0, rows.0))
            },
            discard_typed,
        )
    }

    pub(super) fn new(
        output: Output,
        read_line: Arc<ReadLine>,
        size: fn() -> Option<(u16, u16)>,
        discard: fn(),
    ) -> Self {
        Self {
            output,
            read_line,
            size,
            discard,
            reading: Arc::default(),
            shown: None,
            had_code: false,
        }
    }

    fn print(&mut self, page: &Page) -> io::Result<()> {
        let before = self.shown.as_ref();
        let waits = lock(&self.reading.0).waits;
        let mut out = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        if waits {
            // The cursor stands behind the open question.
            writeln!(out)?;
        }
        if before.is_none_or(|before| before.title != page.title) {
            writeln!(out, "{}", page.title)?;
        }
        if let Some(code) = &page.code {
            if self.had_code {
                writeln!(out, "New code:")?;
            }
            for line in ck_ui::screens::setup::code_as_text(code, (self.size)()) {
                writeln!(out, "{line}")?;
            }
        }
        for line in page.lead.iter().chain(&page.lines) {
            writeln!(out, "{line}")?;
        }
        for (index, choice) in page.choices.iter().enumerate() {
            writeln!(out, "  {}. {choice}", index + 1)?;
        }
        if !page.choices.is_empty() {
            write_prompt(&mut *out, page.selected)?;
        }
        out.flush()
    }

    fn read_answers(&self) {
        let reading = Arc::clone(&self.reading);
        let read_line = Arc::clone(&self.read_line);
        let output = Arc::clone(&self.output);
        let read = move || loop {
            let mut line = String::new();
            let end = !matches!(read_line(&mut line), Ok(1..));
            let mut state = lock(&reading.0);
            let choice = state.asked.as_ref().map(|asked| {
                let line = line.trim();
                match line.parse::<usize>() {
                    _ if end => Some(None),
                    _ if line.is_empty() => Some(Some(asked.selected)),
                    Ok(number) if (1..=asked.choices).contains(&number) => Some(Some(number - 1)),
                    _ => None,
                }
            });
            match choice {
                Some(None) => {
                    let selected = state.asked.as_ref().map_or(0, |asked| asked.selected);
                    let mut out = output.lock().unwrap_or_else(PoisonError::into_inner);
                    let _ = writeln!(out, "Enter one of the numbers above.");
                    let _ = write_prompt(&mut *out, selected);
                    continue;
                }
                Some(Some(choice)) => {
                    if let Some(asked) = state.asked.take() {
                        (asked.answer)(choice);
                    }
                }
                // The question went away while the person was typing.
                None => {}
            }
            state.waits = false;
            reading.1.notify_all();
            return;
        };
        if thread::Builder::new().spawn(read).is_err() {
            let mut state = lock(&self.reading.0);
            state.waits = false;
            state.asked = None;
        }
    }

    /// Whatever asks next reads the terminal, too, so the line that is still
    /// awaited has to come first.
    fn finish_reading(&self) {
        let mut state = lock(&self.reading.0);
        state.asked = None;
        if state.waits {
            let mut out = self.output.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = write!(out, "\nPress Enter to go on. ");
            let _ = out.flush();
            drop(out);
            while state.waits {
                state = self
                    .reading
                    .1
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
    }
}

fn discard_typed() {
    #[cfg(unix)]
    let _ = rustix::termios::tcflush(io::stdin(), rustix::termios::QueueSelector::IFlush);
    #[cfg(windows)]
    while crossterm::event::poll(std::time::Duration::ZERO).unwrap_or(false) {
        if crossterm::event::read().is_err() {
            return;
        }
    }
}

fn lock(reading: &Mutex<Reading>) -> MutexGuard<'_, Reading> {
    reading.lock().unwrap_or_else(PoisonError::into_inner)
}

fn write_prompt(out: &mut (impl Write + ?Sized), selected: usize) -> io::Result<()> {
    write!(out, "Choose an answer [{}]: ", selected + 1)?;
    out.flush()
}

impl Front for AsLines {
    fn show(&mut self, page: Page, answer: PageAnswer) -> bool {
        // A line that was typed before the page is there can't be about it.
        let waits = {
            let mut state = lock(&self.reading.0);
            state.asked = None;
            state.waits
        };
        if !waits && !page.choices.is_empty() {
            (self.discard)();
        }
        let printed = self.print(&page).is_ok();
        self.had_code |= page.code.is_some();
        let start = {
            let mut state = lock(&self.reading.0);
            state.asked = (!page.choices.is_empty()).then_some(Asked {
                choices: page.choices.len(),
                selected: page.selected,
                answer,
            });
            let start = state.asked.is_some() && !state.waits;
            state.waits |= start;
            start
        };
        self.shown = Some(page);
        if start {
            self.read_answers();
        }
        printed
    }

    fn close(&mut self) {
        self.shown = None;
        self.had_code = false;
        self.finish_reading();
    }

    fn lend(&mut self, line: &str) {
        // The question reads the terminal itself, so a line that is still awaited
        // here has to come first.
        self.finish_reading();
        self.shown = None;
        let mut out = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    fn take_back(&mut self) {
        ck_terminal_confirm::after_a_childs_question();
    }

    fn may_ask_early(&self) -> bool {
        false
    }
}
