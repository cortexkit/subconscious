//! The setup page that changes while it is open: the code that adds this computer
//! can be read back from what is drawn, and it leaves the terminal when it is used up.

use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ck_ui::app::RawMode;
use ck_ui::screens::setup::{code_as_text, render};
use ck_ui::setup::{AddCode, Input, Page, SetupScreen, SetupView};
use ck_ui::theme::{Bg, Fg, Mode};
use ck_ui::Theme;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Modifier;
use ratatui::Terminal;

const DIGITS: &str = "471183025519";
const TEXT: &str = "https://cortexkit.io/add#4711.SAMPLE1NOTAREALCODEAAAAAAAAAAAAAAAAAAAAAAAA";

fn code_page() -> Page {
    let mut page = Page::new("Add this computer", &[], &["Sign in instead", "Later"]);
    page.code = Some(AddCode::new(DIGITS, TEXT));
    page
}

fn drawn(page: Page, columns: u16, rows: u16, theme: Theme) -> Buffer {
    let view = SetupView {
        page: Some(page),
        ..SetupView::default()
    };
    let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
    terminal
        .draw(|frame| render(frame.buffer_mut(), &view, theme))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn text(buf: &Buffer) -> String {
    let rows = buf.content().chunks(usize::from(buf.area.width));
    rows.map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>() + "\n")
        .collect()
}

/// Turns half blocks into modules, dark ones true.
fn modules(rows: &[String]) -> Vec<Vec<bool>> {
    rows.iter()
        .flat_map(|row| {
            let half = |dark: [char; 2]| row.chars().map(|ch| dark.contains(&ch)).collect();
            assert!(row.chars().all(|ch| " █▀▄".contains(ch)), "{row:?}");
            [half(['█', '▀']), half(['█', '▄'])]
        })
        .collect()
}

/// Takes the light border off and returns its narrowest side.
fn without_border(rows: Vec<Vec<bool>>) -> (Vec<Vec<bool>>, usize) {
    let dark: Vec<(usize, usize)> = rows
        .iter()
        .enumerate()
        .flat_map(|(y, row)| row.iter().enumerate().map(move |(x, dark)| (x, y, *dark)))
        .filter_map(|(x, y, dark)| dark.then_some((x, y)))
        .collect();
    let (left, top) = (
        dark.iter().map(|at| at.0).min().unwrap(),
        dark.iter().map(|at| at.1).min().unwrap(),
    );
    let (right, bottom) = (
        dark.iter().map(|at| at.0).max().unwrap() + 1,
        dark.iter().map(|at| at.1).max().unwrap() + 1,
    );
    let border = [left, top, rows[0].len() - right, rows.len() - bottom];
    let code = rows[top..bottom]
        .iter()
        .map(|row| row[left..right].to_vec())
        .collect();
    (code, border.into_iter().min().unwrap())
}

/// Reads a QR code of version 2 to 6 as a camera does, but without repairing
/// errors: every module has to be right. Written from the standard and not from the
/// encoder, so that it can't share a mistake with it.
fn read(code: &[Vec<bool>]) -> String {
    let size = code.len();
    assert!(code.iter().all(|row| row.len() == size), "not a square");
    assert_eq!((size - 17) % 4, 0);
    let version = (size - 17) / 4;
    assert!((2..=6).contains(&version), "version {version}");
    let at = |x: usize, y: usize| code[y][x];

    // The 15 format bits beside the corner at the top left, the last one first.
    let mut places: Vec<(usize, usize)> = (0..6).map(|y| (8, y)).collect();
    places.extend([(8, 7), (8, 8), (7, 8)]);
    places.extend((0..6).rev().map(|x| (x, 8)));
    let format = places.iter().enumerate().fold(0u32, |bits, (bit, (x, y))| {
        bits | u32::from(at(*x, *y)) << bit
    }) ^ 0b101_0100_0001_0010;
    let mask = (format >> 10) & 7;
    // Codewords for repairs in each block, and the number of blocks.
    let (repair, blocks) = match format >> 13 {
        0b01 => [(10, 1), (15, 1), (20, 1), (26, 1), (18, 2)],
        0b00 => [(16, 1), (26, 1), (18, 2), (24, 2), (16, 4)],
        0b11 => [(22, 1), (18, 2), (26, 2), (18, 4), (24, 4)],
        _ => [(28, 1), (22, 2), (16, 4), (22, 4), (28, 4)],
    }[version - 2];
    let flips = |x: usize, y: usize| match mask {
        0 => (x + y).is_multiple_of(2),
        1 => y.is_multiple_of(2),
        2 => x.is_multiple_of(3),
        3 => (x + y).is_multiple_of(3),
        4 => (x / 3 + y / 2).is_multiple_of(2),
        5 => x * y % 2 + x * y % 3 == 0,
        6 => (x * y % 2 + x * y % 3).is_multiple_of(2),
        _ => ((x + y) % 2 + x * y % 3).is_multiple_of(2),
    };
    let near = size - 9;
    let fixed = |x: usize, y: usize| {
        x == 6
            || y == 6
            || (x < 9 && y < 9)
            || (x > near && y < 9)
            || (x < 9 && y > near)
            || (x.abs_diff(size - 7) <= 2 && y.abs_diff(size - 7) <= 2)
    };
    let mut bits = Vec::new();
    let mut right = size - 1;
    let mut up = true;
    loop {
        for step in 0..size {
            let y = if up { size - 1 - step } else { step };
            for x in [right, right - 1] {
                if !fixed(x, y) {
                    bits.push(at(x, y) != flips(x, y));
                }
            }
        }
        if right == 1 {
            break;
        }
        right -= if right == 8 { 3 } else { 2 };
        up = !up;
    }
    let number = |bits: &[bool]| {
        bits.iter()
            .fold(0usize, |n, bit| n << 1 | usize::from(*bit))
    };
    let words: Vec<u8> = bits
        .chunks(8)
        .filter(|bits| bits.len() == 8)
        .map(|bits| number(bits) as u8)
        .collect();
    assert_eq!(words.len() % blocks, 0, "blocks of different length");
    let each = words.len() / blocks - repair;
    let data: Vec<bool> = (0..blocks)
        .flat_map(|block| (0..each).map(move |word| word * blocks + block))
        .flat_map(|index| (0..8).rev().map(move |bit| (index, bit)))
        .map(|(index, bit)| words[index] >> bit & 1 == 1)
        .collect();
    assert_eq!(number(&data[..4]), 0b0100, "bytes");
    let length = number(&data[4..12]);
    let bytes = data[12..12 + 8 * length]
        .chunks(8)
        .map(|bits| number(bits) as u8);
    String::from_utf8(bytes.collect()).unwrap()
}

#[test]
fn a_camera_reads_the_drawn_code_in_every_window_that_shows_it() {
    for (columns, rows, border) in [(80, 24, 2), (100, 30, 4), (120, 36, 4), (160, 48, 4)] {
        for theme in [Theme::light(), Theme::dark()] {
            let buf = drawn(code_page(), columns, rows, theme);
            let light = theme.bg(Bg::QrLight);
            let lines: Vec<String> = buf
                .content()
                .chunks(usize::from(columns))
                .map(|row| {
                    let cells = row.iter().filter(|cell| cell.bg == light);
                    cells
                        .inspect(|cell| assert_eq!(cell.fg, theme.fg(Fg::QrDark)))
                        .map(|cell| cell.symbol())
                        .collect::<String>()
                })
                .filter(|line| !line.is_empty())
                .collect();
            let (code, narrowest) = without_border(modules(&lines));
            assert_eq!(read(&code), TEXT, "{columns}x{rows}");
            assert!(narrowest >= border, "{columns}x{rows}: {narrowest}");
            let shown = text(&buf);
            for part in ["4711 8302 5519", "❯ Sign in instead", "Later", "and type"] {
                assert!(shown.contains(part), "{columns}x{rows}: {part}\n{shown}");
            }
        }
    }
}

#[test]
fn a_window_without_room_for_the_code_shows_the_digits_and_says_so() {
    for (columns, rows) in [(75, 24), (80, 22), (60, 16), (120, 20)] {
        let shown = text(&drawn(code_page(), columns, rows, Theme::test()));
        assert!(!shown.contains(['█', '▀', '▄']), "{shown}");
        for part in [
            "A larger window shows",
            "4711 8302 5519",
            "❯ Sign in",
            "Later",
        ] {
            assert!(shown.contains(part), "{columns}x{rows}: {part}\n{shown}");
        }
        assert!(!shown.contains("Point your phone"), "{shown}");
    }
    // What a person can't do without stays longest.
    let shown = text(&drawn(code_page(), 50, 12, Theme::test()));
    for part in ["4711 8302 5519", "❯ Sign in", "Later"] {
        assert!(shown.contains(part), "{part}\n{shown}");
    }
}

/// `NO_COLOR` leaves only the terminal's own colors, and on a dark one the light
/// parts of the code would be dark.
#[test]
fn without_colors_the_code_is_still_light_on_a_dark_terminal() {
    for (mode, swapped) in [(Mode::Light, false), (Mode::Dark, true)] {
        let buf = drawn(code_page(), 80, 24, Theme::no_color(mode));
        let cells = buf.content().iter();
        let count = cells
            .filter(|cell| cell.modifier.contains(Modifier::REVERSED))
            .count();
        assert_eq!(count, if swapped { 37 * 19 } else { 0 });
    }
}

#[test]
fn the_code_as_text_is_the_same_code_or_only_the_digits() {
    let code = AddCode::new(DIGITS, TEXT);
    let lines = code_as_text(&code, Some((80, 24)));
    let picture: Vec<String> = lines
        .iter()
        .filter_map(|line| line.strip_prefix("\x1b[38;5;16;48;5;231m"))
        .map(|line| line.strip_suffix("\x1b[0m").unwrap().to_owned())
        .collect();
    assert_eq!(read(&without_border(modules(&picture)).0), TEXT);

    for size in [Some((36, 24)), Some((80, 22)), None] {
        let lines = code_as_text(&code, size);
        assert!(lines.iter().all(|line| !line.contains('\x1b')), "{lines:?}");
        assert_eq!(lines.last().unwrap(), "  4711 8302 5519");
        let larger = lines.iter().any(|line| line.contains("larger window"));
        // A terminal without colors doesn't show it at any size.
        assert_eq!(larger, size.is_some());
    }
}

#[test]
fn neither_the_code_nor_the_text_of_a_page_is_in_debug_output() {
    let mut page = code_page();
    page.lines.push("https://example.com/#secret".into());
    let view = SetupView {
        page: Some(page),
        ..SetupView::default()
    };
    let shown = format!("{view:?}");
    for secret in ["4711", "SAMPLE1", "secret"] {
        assert!(!shown.contains(secret), "{shown}");
    }
    assert!(shown.contains("Sign in instead"));
}

struct Raw;

impl RawMode for Raw {
    fn enable(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn disable(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Keys(Receiver<Event>);

impl Input for Keys {
    fn next(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
        match self.0.recv_timeout(timeout) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                std::thread::sleep(timeout);
                Ok(None)
            }
        }
    }
}

/// What is on the terminal when it goes back to the shell.
#[derive(Clone, Default)]
struct Left(Arc<Mutex<Option<bool>>>);

fn screen(interrupt: impl FnOnce() + Send + 'static) -> (SetupScreen, Sender<Event>) {
    let (keys, input) = mpsc::channel();
    let terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
    let screen = SetupScreen::start_with(
        terminal,
        io::sink(),
        Raw,
        Keys(input),
        Theme::test(),
        Box::new(interrupt),
    )
    .unwrap();
    (screen, keys)
}

fn press(keys: &Sender<Event>, code: KeyCode) {
    keys.send(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
        .unwrap();
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn show(screen: &SetupScreen, page: Page) -> Receiver<Option<usize>> {
    let (send, answer) = mpsc::channel();
    let title = page.title.clone();
    let send = Box::new(move |choice| send.send(choice).unwrap());
    assert!(screen.show_page(page, send));
    until("the page shows", || {
        screen.view().page.is_some_and(|page| page.title == title)
    });
    answer
}

#[test]
fn a_new_code_leaves_the_cursor_where_it_is_and_another_page_does_not() {
    let (screen, keys) = screen(|| panic!("nobody pressed Ctrl-C"));
    let first = show(&screen, code_page());
    press(&keys, KeyCode::Down);
    until("the cursor moves", || {
        screen.view().page.unwrap().selected == 1
    });
    let mut newer = code_page();
    newer.title = "Newer".into();
    newer.code = Some(AddCode::new("902214476038", TEXT));
    let second = show(&screen, newer);
    assert_eq!(screen.view().page.unwrap().selected, 1);
    assert!(first.recv().is_err(), "the old page has no answer any more");

    // The page about the account starts at its own first choice.
    let last = show(
        &screen,
        Page::new("Last", &[], &["Go on", "That's wrong: undo it"]),
    );
    assert_eq!(screen.view().page.unwrap().selected, 0);
    assert!(second.recv().is_err());
    press(&keys, KeyCode::Esc);
    assert_eq!(last.recv().unwrap(), None, "leaving isn't a choice");
    screen.close_page();
    assert_eq!(screen.view().page, None);
}

/// Keys that wait already when the page comes, then none.
struct Early(Vec<KeyCode>, Arc<Mutex<bool>>);

impl Input for Early {
    fn next(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
        if !*self.1.lock().unwrap() {
            std::thread::sleep(Duration::from_millis(5));
            return Ok(None);
        }
        let key = self.0.pop();
        if key.is_none() && !timeout.is_zero() {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(key.map(|code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE))))
    }
}

/// The Enter was meant for what the person saw before. On the page about the account
/// it would let a stranger's account in.
#[test]
fn an_enter_from_before_does_not_go_on_with_the_account() {
    let typed = Arc::new(Mutex::new(false));
    let screen = SetupScreen::start_with(
        Terminal::new(TestBackend::new(120, 36)).unwrap(),
        io::sink(),
        Raw,
        Early(vec![KeyCode::Enter], Arc::clone(&typed)),
        Theme::test(),
        Box::new(|| panic!("nobody pressed Ctrl-C")),
    )
    .unwrap();
    let mut waiting = Page::new("Add this computer", &["Now allow it."], &[]);
    waiting.title = "Waiting".into();
    show(&screen, waiting);
    let released = screen.release_terminal().unwrap();
    *typed.lock().unwrap() = true;
    let (send, answer) = mpsc::channel();
    let send = Box::new(move |choice: Option<usize>| send.send(choice).unwrap());
    assert!(screen.show_page(Page::new("Last", &[], &["Go on", "Undo"]), send));
    released.take_back().unwrap();
    until("the page shows", || {
        screen.view().page.is_some_and(|page| page.title == "Last")
    });
    assert!(answer.recv_timeout(Duration::from_millis(300)).is_err());
}

/// Another program asks for a password in the terminal, so neither the code nor the page may
/// be left, and nobody gets an answer of the page any more.
#[test]
fn leaving_the_terminal_closes_the_page() {
    let (screen, keys) = screen(|| panic!("nobody pressed Ctrl-C"));
    let answer = show(&screen, code_page());
    let released = screen.release_terminal().unwrap();
    assert_eq!(screen.view().page, None);
    assert!(answer.recv().is_err());
    press(&keys, KeyCode::Enter);
    released.take_back().unwrap();
    assert_eq!(screen.view().page, None);
}

#[test]
fn ctrl_c_takes_the_code_off_the_terminal() {
    let left = Left::default();
    let seen = left.clone();
    let slot: Arc<Mutex<Option<Arc<SetupScreen>>>> = Arc::default();
    let inner = Arc::clone(&slot);
    let (screen, keys) = screen(move || {
        let screen = inner.lock().unwrap().take().unwrap();
        *seen.0.lock().unwrap() = Some(screen.view().page.is_some());
    });
    let screen = Arc::new(screen);
    *slot.lock().unwrap() = Some(Arc::clone(&screen));
    show(&screen, code_page());
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    keys.send(Event::Key(ctrl_c)).unwrap();
    until("Ctrl-C runs", || left.0.lock().unwrap().is_some());
    assert_eq!(*left.0.lock().unwrap(), Some(false));
}
