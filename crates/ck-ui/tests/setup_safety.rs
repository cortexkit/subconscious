use ck_ui::{
    setup::{ask_safety_on_terminal, KeyOutcome, Question, SafetyChoice, SetupView},
    Theme,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect};

fn choices() -> Vec<SafetyChoice> {
    ["Open", "Balanced", "Careful", "Locked"]
        .into_iter()
        .map(|label| SafetyChoice {
            label: label.into(),
            highlights: vec![
                r"Settings\u202E".into(),
                "  A settings change that loosens a rule asks you".into(),
                "  Undoing an update doesn't ask".into(),
                "  Restarting or stopping a module doesn't ask".into(),
                "  + 2 more".into(),
            ],
            details: vec![
                r#"Settings\u202E /key\u202E: "a\u000A\u202E" → "b" — Text setting"#.into(),
                r#"Files /allow: ["b","a"] → ["a","b"] (unchanged) — Files allowed"#.into(),
            ],
        })
        .collect()
}

fn compare_frame(view: &SetupView, content: &[(usize, &str)], footer: &str) {
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
    ck_ui::screens::setup::render(&mut buffer, view, Theme::test());
    let mut expected = vec![String::new(); 30];
    expected[0] = " ◆ Safety level".into();
    for band in [1, 28] {
        expected[band] = "─".repeat(100);
    }
    expected[29] = footer.into();
    for &(y, row) in content {
        expected[y] = row.into();
    }
    for (y, expected) in expected.iter().enumerate() {
        let actual: String = (0..100).map(|x| buffer[(x, y as u16)].symbol()).collect();
        assert_eq!(actual.trim_end(), expected, "row {y}");
    }
}

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn safety_level_list_and_details_golden_frames_at_100x30() {
    let mut view = SetupView {
        question: Some(Question::safety(&choices(), 1)),
        ..SetupView::default()
    };
    compare_frame(
        &view,
        &[
            (3, "     Open"),
            (4, "   ❯ Balanced"),
            (5, "     Careful"),
            (6, "     Locked"),
            (8, r"   Settings\u202E"),
            (9, "     A settings change that loosens a rule asks you"),
            (10, "     Undoing an update doesn't ask"),
            (11, "     Restarting or stopping a module doesn't ask"),
            (12, "     + 2 more"),
        ],
        "  ↑↓  choose    ?  details    ⏎  apply    esc/q  skip",
    );
    assert_eq!(view.key(press(KeyCode::Down)), KeyOutcome::Moved);
    assert_eq!(view.key(press(KeyCode::Char('?'))), KeyOutcome::Moved);
    compare_frame(
        &view,
        &[
            (3, "   Careful — all settings"),
            (
                5,
                r#"   Settings\u202E /key\u202E: "a\u000A\u202E" → "b" — Text setting"#,
            ),
            (
                6,
                r#"   Files /allow: ["b","a"] → ["a","b"] (unchanged) — Files allowed"#,
            ),
        ],
        "  ↑↓  scroll    ?  levels    ⏎  apply    esc/q  skip",
    );
    assert_eq!(view.key(press(KeyCode::Enter)), KeyOutcome::Answer(2));
    for key in [KeyCode::Esc, KeyCode::Char('q')] {
        assert_eq!(view.key(press(key)), KeyOutcome::Dismissed);
    }
}

#[test]
fn safety_level_numbered_prompt_golden_transcript_and_dismissal() {
    let mut out = Vec::new();
    assert_eq!(
        ask_safety_on_terminal(&mut &b"? 3\n3\n"[..], &mut out, &choices(), 1).unwrap(),
        Some(2)
    );
    assert_eq!(
        String::from_utf8(out).unwrap(),
        concat!(
            "Safety level\n  1. Open\n  2. Balanced\n  3. Careful\n  4. Locked\n",
            "\nBalanced:\n  Settings\\u202E\n",
            "    A settings change that loosens a rule asks you\n",
            "    Undoing an update doesn't ask\n",
            "    Restarting or stopping a module doesn't ask\n    + 2 more\n",
            "Choose a level [1-4], ? <number> for details, or Enter to skip: Careful details:\n",
            "  Settings\\u202E /key\\u202E: \"a\\u000A\\u202E\" → \"b\" — Text setting\n",
            "  Files /allow: [\"b\",\"a\"] → [\"a\",\"b\"] (unchanged) — Files allowed\n",
            "Choose a level [1-4], ? <number> for details, or Enter to skip: ",
        )
    );
    for mut skipped in [&b""[..], &b"\n"[..]] {
        assert_eq!(
            ask_safety_on_terminal(&mut skipped, &mut Vec::new(), &choices(), 1).unwrap(),
            None
        );
    }
}
