use ck_ui::app::{App, Tab};
use ck_ui::model::{Daemon, LogLevel, LogLine};
use ck_ui::theme::{Bg, St};
use ck_ui::{Snapshot, Theme};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

fn press(app: &mut App, snap: &Snapshot, key: KeyCode) {
    let event = Event::Key(KeyEvent::new(key, KeyModifiers::NONE));
    assert!(app.handle_event(&event, snap, app.size), "{key:?}");
}

fn line(message: String) -> LogLine {
    LogLine {
        at: None,
        level: LogLevel::Info,
        message,
    }
}

fn module_log(lines: Vec<LogLine>, size: (u16, u16)) -> (App, Snapshot) {
    let mut snap = Snapshot::fixture_logs();
    snap.log_view.as_mut().unwrap().data.lines = lines;
    let mut app = App::new(Theme::test());
    app.tab = Tab::Modules;
    app.mod_sel = snap
        .modules
        .data
        .iter()
        .position(|m| m.id == "broca")
        .unwrap();
    app.size = size;
    press(&mut app, &snap, KeyCode::Char('l'));
    (app, snap)
}

fn render(app: &App, snap: &Snapshot) -> Buffer {
    let mut buf = Buffer::empty(Rect::new(0, 0, app.size.0, app.size.1));
    app.render(&mut buf, snap, Snapshot::fixture_now());
    buf
}

fn row(buf: &Buffer, y: u16) -> String {
    (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
}

fn footer(buf: &Buffer) -> String {
    row(buf, buf.area.height - 1)
}

#[test]
fn log_wrap_anchors_the_logical_line_in_both_directions() {
    let lines = (0..45)
        .map(|i| line(format!("entry-{i:02} {}", "continuation ".repeat(7))))
        .collect();
    let (mut app, snap) = module_log(lines, (80, 24));
    press(&mut app, &snap, KeyCode::PageUp);
    assert!(row(&render(&app, &snap), 5).contains("entry-13"));

    press(&mut app, &snap, KeyCode::Char('w'));
    let buf = render(&app, &snap);
    assert!(row(&buf, 5).contains("entry-13"));
    assert!(row(&buf, 6).starts_with("                       continuation"));
    assert!(row(&buf, 3).contains("paused"));
    press(&mut app, &snap, KeyCode::Down);
    assert!(row(&render(&app, &snap), 5).starts_with("                       continuation"));

    press(&mut app, &snap, KeyCode::Char('w'));
    assert!(row(&render(&app, &snap), 5).contains("entry-13"));
    press(&mut app, &snap, KeyCode::PageDown);
    assert!(row(&render(&app, &snap), 5).contains("entry-29"));
}

#[test]
fn log_wrap_follows_across_both_switches_and_remembers_the_choice() {
    let lines = (0..45).map(|i| line(format!("entry-{i:02}"))).collect();
    let (mut app, mut snap) = module_log(lines, (80, 24));
    assert!(footer(&render(&app, &snap)).contains("w  full lines"));
    press(&mut app, &snap, KeyCode::Char('w'));
    let buf = render(&app, &snap);
    assert!(row(&buf, 20).contains("entry-44"));
    assert!(row(&buf, 3).contains("following"));
    assert!(footer(&buf).contains("w  one row each"));

    snap.log_view
        .as_mut()
        .unwrap()
        .data
        .lines
        .push(line("new entry".into()));
    assert!(row(&render(&app, &snap), 20).contains("new entry"));
    press(&mut app, &snap, KeyCode::Char('w'));
    let buf = render(&app, &snap);
    assert!(row(&buf, 20).contains("new entry"));
    assert!(row(&buf, 3).contains("following"));

    press(&mut app, &snap, KeyCode::Char('w'));
    let module = app.mod_sel;
    press(&mut app, &snap, KeyCode::Char('m'));
    assert_ne!(app.mod_sel, module);
    assert!(footer(&render(&app, &snap)).contains("w  one row each"));
    press(&mut app, &snap, KeyCode::Esc);
    press(&mut app, &snap, KeyCode::Char('l'));
    assert!(footer(&render(&app, &snap)).contains("w  one row each"));
}

#[test]
fn log_wrap_search_jumps_to_later_rows_and_marks_both_halves_of_a_hit() {
    // At 120 columns there are 94 message columns. The hit starts two
    // columns before the end of row 18 (well below a page of log rows).
    let mut lines = vec![line(format!("{}word雪", "x".repeat(94 * 18 + 92)))];
    lines.extend((0..20).map(|i| line(format!("later entry {i}"))));
    let (mut app, snap) = module_log(lines, (120, 24));
    press(&mut app, &snap, KeyCode::Char('w'));
    press(&mut app, &snap, KeyCode::Char('g'));
    assert!(!row(&render(&app, &snap), 5).contains("wo"));
    press(&mut app, &snap, KeyCode::Char('/'));
    for ch in "word雪".chars() {
        press(&mut app, &snap, KeyCode::Char(ch));
    }
    press(&mut app, &snap, KeyCode::Enter);
    assert!(row(&render(&app, &snap), 3).contains("1 match"));
    press(&mut app, &snap, KeyCode::Char('n'));

    let buf = render(&app, &snap);
    assert!(row(&buf, 5).trim_end().ends_with("wo"));
    assert!(row(&buf, 6).starts_with("                       rd雪"));
    let hl = Theme::test().style(St::bg(Bg::Hl)).bg.unwrap();
    for (x, y) in [(115, 5), (116, 5), (23, 6), (24, 6), (25, 6), (26, 6)] {
        assert_eq!(buf[(x, y)].bg, hl, "search mark at ({x}, {y})");
    }
    assert_ne!(buf[(114, 5)].bg, hl);
    assert_ne!(buf[(27, 6)].bg, hl);
}

#[test]
fn log_wrap_the_service_log_can_page_through_a_single_tall_line() {
    let mut down = Snapshot::fixture_daemon_down();
    let Daemon::Down(service) = &mut down.daemon.data else {
        unreachable!()
    };
    let steps: String = (0..140).map(|i| format!("step-{i:03} ")).collect();
    service.log_tail = vec![line(format!("service stopped: {steps}final detail"))];
    let (mut app, module) = module_log(Vec::new(), (80, 24));
    press(&mut app, &down, KeyCode::Char('l'));
    let buf = render(&app, &down);
    assert!(row(&buf, 3).contains("Service · log"));
    assert!(footer(&buf).contains("w  full lines"));
    assert!(row(&buf, 5).contains('…'));

    press(&mut app, &down, KeyCode::Char('w'));
    assert!(footer(&render(&app, &down)).contains("w  one row each"));
    press(&mut app, &down, KeyCode::Char('g'));
    let buf = render(&app, &down);
    assert!(row(&buf, 5).contains("service stopped"));
    assert!(!(5..=20).any(|y| row(&buf, y).contains("final detail")));
    press(&mut app, &down, KeyCode::Down);
    assert!(!row(&render(&app, &down), 5).contains("service stopped"));
    press(&mut app, &down, KeyCode::PageDown);
    assert!(row(&render(&app, &down), 20).contains("final detail"));

    press(&mut app, &down, KeyCode::Esc);
    assert!(!app.down_log);
    assert!(footer(&render(&app, &module)).contains("w  one row each"));
}
