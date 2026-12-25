use ck_ui::{
    glyphs::{use_on_this_thread, Glyphs},
    setup::{
        ask_safety_on_terminal, KeyOutcome, Question, SafetyChoice, SafetyHighlight, SafetyStatus,
        SetupView,
    },
    Theme,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect};

const CUSTOM: SafetyStatus = SafetyStatus::Custom { nearest: Some(2) };

fn highlight(id: &str, heading: &str, line: &str) -> SafetyHighlight {
    SafetyHighlight {
        module_id: id.into(),
        heading: heading.into(),
        line: line.into(),
    }
}

fn choices() -> Vec<SafetyChoice> {
    let previews = [
        highlight(
            "daemon",
            "CortexKit service",
            "Restarting or stopping a module doesn't ask",
        ),
        highlight(
            "daemon",
            "CortexKit service",
            "Undoing an update doesn't ask",
        ),
        highlight(
            "basal",
            "Automations",
            "Personality automations can start without asking you, up to a limit",
        ),
        highlight(
            "basal",
            "Automations",
            "Automations that report only to their creator can start without asking you",
        ),
        highlight(
            "colliculus",
            "Voice and Media",
            "Fonso names go with the audio for better transcripts",
        ),
        highlight(
            "colliculus",
            "Voice and Media",
            "Voice messages and dictation use cloud speech engines",
        ),
    ];
    [
        ("Open", "You watch your Fonsos yourself and want almost no questions."),
        ("Balanced", "Fonsos work freely in their own projects. Anything that widens what they can do asks you."),
        ("Careful", "You approve more of what Fonsos start."),
        ("Locked", "Fonsos stay inside the project folder. Almost every change asks you."),
    ]
    .into_iter()
    .map(|(label, sentence)| SafetyChoice {
        label: label.into(),
        sentence: sentence.into(),
        recommended: label == "Balanced",
        highlights: if label == "Locked" {
            vec![
                highlight("daemon", "CortexKit service", "Restarting or stopping a module asks you first"),
                highlight("basal", "Automations", "You approve every new automation"),
                highlight("colliculus", "Voice and Media", "Fonso names stay on this computer"),
            ]
        } else {
            previews.to_vec()
        },
        changed_settings: if label == "Locked" { 0 } else { 6 },
        details: vec![
            r#"Settings\u202E /key\u202E: "a\u000A\u202E" → "b" — Text setting"#.into(),
            r#"Files /allow: ["b","a"] → ["a","b"] (unchanged) — Files allowed"#.into(),
        ],
    })
    .collect()
}

fn view(choices: &[SafetyChoice], status: SafetyStatus) -> SetupView {
    SetupView {
        question: Some(Question::safety(choices, 1, status)),
        ..SetupView::default()
    }
}

fn frame(view: &SetupView, columns: u16, rows: u16, theme: Theme) -> String {
    let mut buffer = Buffer::empty(Rect::new(0, 0, columns, rows));
    ck_ui::screens::setup::render(&mut buffer, view, theme);
    (0..rows)
        .map(|y| {
            let row: String = (0..columns).map(|x| buffer[(x, y)].symbol()).collect();
            format!("{}\n", row.trim_end())
        })
        .collect()
}

fn compare(view: &SetupView, columns: u16, rows: u16, name: &str) {
    let actual = frame(view, columns, rows, Theme::light());
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    assert_eq!(actual, std::fs::read_to_string(path).unwrap(), "{name}");
    assert_eq!(frame(view, columns, rows, Theme::dark()), actual, "{name}");
}

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn safety_level_two_pane_and_fallback_golden_frames() {
    let balanced = view(&choices(), CUSTOM);
    compare(&balanced, 120, 32, "safety-balanced-120x32.txt");
    compare(&balanced, 260, 40, "safety-balanced-260x40.txt");
    compare(&balanced, 70, 30, "safety-fallback-70x30.txt");
    let short = frame(&balanced, 120, 19, Theme::light());
    assert!(short.contains("╭─ How careful should CortexKit be on this computer?"));
    let narrow = frame(&balanced, 72, 20, Theme::light());
    assert!(narrow.contains("You can change this later with ck\n  safety."));
    let mut locked = view(&choices(), SafetyStatus::Current(3));
    for _ in 0..2 {
        assert_eq!(locked.key(press(KeyCode::Down)), KeyOutcome::Moved);
    }
    compare(&locked, 120, 32, "safety-locked-120x32.txt");
}

/// The page as the older Windows console shows it. At 80 columns the hints
/// take two rows, because "Enter" needs more room than its sign.
#[test]
fn safety_level_golden_frames_in_the_plain_set() {
    let balanced = view(&choices(), CUSTOM);
    let _plain = use_on_this_thread(Glyphs::Plain);
    compare(&balanced, 120, 32, "plain-safety-120x32.txt");
    compare(&balanced, 80, 30, "plain-safety-80x30.txt");
    // Too narrow for two panes, the page stacks them.
    compare(&balanced, 70, 30, "plain-safety-70x30.txt");
}

#[test]
fn before_the_first_answer_nothing_is_called_the_persons_own_choice() {
    let first = view(&choices(), SafetyStatus::Unanswered);
    let screen = frame(&first, 120, 32, Theme::light());
    assert!(screen.contains("Nothing is chosen yet. You can change this later with ck safety."));
    assert!(!screen.contains("Custom"));
    assert!(!screen.contains("closest"));
    assert!(screen.contains("esc/q  decide later"));
}

#[test]
fn safety_level_panes_fit_the_taller_content_before_paging() {
    let mut balanced = view(&choices(), CUSTOM);
    assert_eq!(
        balanced.key_in_viewport(press(KeyCode::PageDown), 120, 24),
        KeyOutcome::Ignored
    );
    assert_eq!(
        balanced.key_in_viewport(press(KeyCode::PageDown), 120, 23),
        KeyOutcome::Moved
    );

    let mut choices = choices();
    choices[1].sentence.clear();
    choices[1].highlights.clear();
    let text = frame(&view(&choices, CUSTOM), 120, 32, Theme::light());
    let rows: Vec<_> = text.lines().collect();
    let last_level = rows.iter().position(|row| row.contains("Locked")).unwrap();
    let padding = rows[last_level + 1];
    assert_eq!(padding.matches('│').count(), 4);
    assert!(padding.chars().all(|ch| matches!(ch, ' ' | '│')));
    assert_eq!(rows[last_level + 2].matches('╰').count(), 2);
}

#[test]
fn safety_level_selection_paints_the_whole_option_in_both_themes() {
    let view = view(&choices(), CUSTOM);
    for theme in [Theme::light(), Theme::dark()] {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 120, 32));
        ck_ui::screens::setup::render(&mut buffer, &view, theme);
        let selected = buffer[(7, 8)].bg;
        assert_eq!(buffer[(6, 8)].symbol(), "❯");
        assert_ne!(selected, buffer[(7, 7)].bg);
        assert_eq!(selected, buffer[(4, 8)].bg);
        assert_eq!(selected, buffer[(25, 8)].bg);
    }
}

#[test]
fn safety_level_preview_pages_and_resets_on_selection_change() {
    let mut choices = choices();
    choices[1].highlights.extend([
        highlight("daemon", "CortexKit service", "Settings changes ask only when they would let Fonsos do more than the computer has already approved"),
        highlight("basal", "Automations", "External destinations require your approval"),
        highlight("colliculus", "Voice and Media", "Transcripts can be edited before sending"),
        highlight("colliculus", "Voice and Media", "Microphone access uses your system permission"),
        highlight("colliculus", "Voice and Media", "Local voice output stays on this computer"),
    ]);
    let mut view = view(&choices, CUSTOM);
    let key = |view: &mut SetupView, code| view.key_in_viewport(press(code), 120, 20);
    compare(&view, 120, 20, "safety-overflow-120x20.txt");
    assert_eq!(key(&mut view, KeyCode::PageDown), KeyOutcome::Moved);
    compare(&view, 120, 20, "safety-paged-120x20.txt");
    assert_eq!(key(&mut view, KeyCode::PageDown), KeyOutcome::Ignored);
    assert_eq!(key(&mut view, KeyCode::PageUp), KeyOutcome::Moved);
    compare(&view, 120, 20, "safety-overflow-120x20.txt");
    assert_eq!(key(&mut view, KeyCode::PageDown), KeyOutcome::Moved);
    assert_eq!(key(&mut view, KeyCode::Down), KeyOutcome::Moved);
    assert_eq!(key(&mut view, KeyCode::Up), KeyOutcome::Moved);
    compare(&view, 120, 20, "safety-overflow-120x20.txt");
}

#[test]
fn safety_level_details_golden_frame_and_keys_at_100x30() {
    let mut view = view(&choices(), CUSTOM);
    assert_eq!(view.key(press(KeyCode::Down)), KeyOutcome::Moved);
    assert_eq!(view.key(press(KeyCode::Char('?'))), KeyOutcome::Moved);
    compare(&view, 100, 30, "safety-details-100x30.txt");
    assert_eq!(view.key(press(KeyCode::Enter)), KeyOutcome::Answer(2));
    assert_eq!(view.key(press(KeyCode::Esc)), KeyOutcome::Moved);
    assert!(!frame(&view, 100, 30, Theme::light()).contains("all settings"));
    assert_eq!(view.key(press(KeyCode::Esc)), KeyOutcome::Dismissed);
    assert_eq!(view.key(press(KeyCode::Char('?'))), KeyOutcome::Moved);
    assert_eq!(view.key(press(KeyCode::Char('q'))), KeyOutcome::Dismissed);
}

#[test]
fn safety_level_numbered_prompt_golden_transcript_and_dismissal() {
    let mut choices = choices();
    choices[1].highlights.extend([
        highlight("daemon", "CortexKit service", "Hidden seventh highlight"),
        highlight("daemon", "CortexKit service", "Hidden eighth highlight"),
    ]);
    let mut out = Vec::new();
    assert_eq!(
        ask_safety_on_terminal(&mut &b"? 3\n3\n"[..], &mut out, &choices, 1).unwrap(),
        Some(2)
    );
    assert_eq!(
        String::from_utf8(out).unwrap(),
        concat!(
            "How careful should CortexKit be on this computer?\n",
            "  1  Open       You watch your Fonsos yourself and want almost no questions.\n",
            "› 2  Balanced   Fonsos work freely in their own projects. Anything that widens\n",
            "                what they can do asks you.  (recommended)\n",
            "  3  Careful    You approve more of what Fonsos start.\n",
            "  4  Locked     Fonsos stay inside the project folder. Almost every change asks\n",
            "                you.\n",
            "\nBalanced:\n",
            "  CortexKit service\n",
            "    Restarting or stopping a module doesn't ask\n",
            "    Undoing an update doesn't ask\n",
            "  Automations\n",
            "    Personality automations can start without asking you, up to a limit\n",
            "    Automations that report only to their creator can start without asking you\n",
            "  Voice and Media\n",
            "    Fonso names go with the audio for better transcripts\n",
            "    Voice messages and dictation use cloud speech engines\n",
            "  + 2 more (press ?)\n",
            "Choose a level [1-4], ? <number> for details, or Enter to decide later: Careful details:\n",
            "  Settings\\u202E /key\\u202E: \"a\\u000A\\u202E\" → \"b\" — Text setting\n",
            "  Files /allow: [\"b\",\"a\"] → [\"a\",\"b\"] (unchanged) — Files allowed\n",
            "Choose a level [1-4], ? <number> for details, or Enter to decide later: ",
        )
    );
    for mut skipped in [&b"\n"[..], &b"q\n"[..], &b"\x1b\n"[..]] {
        assert_eq!(
            ask_safety_on_terminal(&mut skipped, &mut Vec::new(), &choices, 1).unwrap(),
            None
        );
    }
    let eof = ask_safety_on_terminal(&mut &b""[..], &mut Vec::new(), &choices, 1).unwrap_err();
    assert_eq!(eof.kind(), std::io::ErrorKind::UnexpectedEof);
}
