use super::*;

use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};

fn row(module: &str, path: &str, old: Value, target: Value, matched: &[SafetyLevel]) -> Value {
    json!({
        "module_id": module,
        "display_name": module,
        "path": path,
        "levels": { "locked": { "value": target, "line": "The operator checks this action" } },
        "current": old,
        "matched_levels": matched,
    })
}

fn levels(entries: Vec<Value>, matches: Option<SafetyLevel>) -> Value {
    json!({"op":"config.safety_levels", "stamped":false, "matches":matches,
        "nearest": if matches.is_none() { Some("locked") } else { None },
        "differs":[], "entries":entries})
}

#[test]
fn safety_setup_and_set_options_and_json_schema() {
    let parse = |tokens: &[&str]| super::super::parse_args(tokens.iter().map(OsString::from));
    for flag in ["--uninstall", "--dry-run"] {
        assert!(matches!(
            parse(&["ck", "setup", flag, "--safety-level", "locked"]),
            Err(CkError::Usage(_))
        ));
    }
    let setup = parse(&["ck", "setup", "--yes", "--safety-level", "careful"]).unwrap();
    assert!(
        matches!(setup.command, Command::Setup(request, Some(SafetyLevel::Careful)) if request.yes)
    );
    let set = parse(&["ck", "safety", "set", "balanced", "--json"]).unwrap();
    assert!(matches!(
        set.command,
        Command::Safety(Action::Set(SafetyLevel::Balanced))
    ));
    assert_eq!(
        JsonOutput::for_command(&set.command, set.json, false)
            .unwrap()
            .value(&Outcome::applied(SafetyLevel::Balanced, false).json()),
        json!({
            "schema":"ck.safety.set/v1", "safety_level":"balanced", "safety_level_changed":false
        })
    );
    let show = parse(&["ck", "safety", "--json"]).unwrap();
    let value = JsonOutput::for_command(&show.command, show.json, false)
        .unwrap()
        .value(&levels(vec![], None));
    assert_eq!(value["schema"], "ck.safety.status/v1");
    assert_eq!(value["op"], "config.safety_levels");
}

#[test]
fn safety_marker_is_requested_only_for_answered_outcomes() {
    for reason in [
        None,
        Some(Reason::Declined),
        Some(Reason::Unavailable),
        Some(Reason::Failed),
    ] {
        let outcome = Outcome {
            level: SafetyLevel::Locked,
            reason,
            changed: Some(false),
            left_out: Vec::new(),
        };
        assert_eq!(outcome.answered(), reason != Some(Reason::Failed));
    }
}

#[test]
fn a_service_that_refuses_for_good_is_explained_and_not_tried_again() {
    let refused = CkError::Rejected {
        code: Some("owner_required".into()),
        message: "configuration control requires a kernel-observed owner-user connection".into(),
    };
    let printed = RefCell::new(Vec::new());
    let print = |line: &str| printed.borrow_mut().push(line.to_owned());
    let outcome = read_failed(SafetyLevel::Balanced, &refused, &print);
    outcome.finish(&print);
    let lines = printed.take();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("Safety level Balanced: not set."));
    assert!(lines[0].contains("Trying again won't help") && !lines[0].contains("ck safety set"));
    assert_eq!(outcome.json()["safety_level_reason"], "failed");
    assert!(!outcome.answered() && outcome.unfinished());

    // Another failure can end differently the next time.
    let busy = CkError::Rejected {
        code: Some("config_busy".into()),
        message: "busy".into(),
    };
    Outcome::from_error(SafetyLevel::Balanced, &busy, false).finish(&print);
    assert_eq!(
        printed.take().last().unwrap(),
        "To try again: ck safety set balanced"
    );
}

#[test]
fn setup_is_unfinished_unless_the_level_is_set_or_the_person_declined() {
    for (reason, unfinished) in [
        (None, false),
        (Some(Reason::Declined), false),
        (Some(Reason::Unavailable), true),
        (Some(Reason::Failed), true),
        (Some(Reason::Refused), true),
    ] {
        let outcome = Outcome {
            level: SafetyLevel::Balanced,
            changed: Some(false),
            reason,
            left_out: Vec::new(),
        };
        assert_eq!(outcome.unfinished(), unfinished, "{reason:?}");
    }
}

#[test]
fn safety_stream_closing_note_covers_every_outcome_without_repeating_warning_boxes() {
    for (outcome, text, lines) in [
        (
            Outcome::applied(SafetyLevel::Balanced, true),
            "Safety level: Balanced. You can change it later in Settings.",
            vec!["Fonsos work freely in their own projects.".into()],
        ),
        (
            Outcome::applied(SafetyLevel::Balanced, false),
            "Safety level: Balanced.",
            vec!["You can change the level later in Settings. Lowering it asks you to verify it's you.".into()],
        ),
        (
            Outcome::from_error(
                SafetyLevel::Careful,
                &CkError::Rejected {
                    code: Some("approval_declined".into()),
                    message: "declined".into(),
                },
                false,
            ),
            "The safety level wasn't set, because the check was declined. You can choose one later in Settings.",
            Vec::new(),
        ),
        (
            Outcome::from_error(
                SafetyLevel::Careful,
                &CkError::Rejected {
                    code: Some("approval_surface_unavailable".into()),
                    message: "unavailable".into(),
                },
                false,
            ),
            "The safety level couldn't be set. You can choose one later in Settings.",
            Vec::new(),
        ),
        (
            Outcome::failed(SafetyLevel::Careful, Some(false)),
            "The safety level couldn't be set. You can choose one later in Settings.",
            Vec::new(),
        ),
    ] {
        // What the service says about the level, and a line of that kind where none is shown.
        let said = if lines.is_empty() {
            vec!["Fonsos work freely in their own projects.".into()]
        } else {
            lines.clone()
        };
        let event = outcome.app_note(said);
        assert_eq!(
            event,
            SetupEvent::StreamNote {
                kind: "safety_level",
                line: text.into(),
                lines,
            }
        );
    }
}

#[derive(Clone, Default)]
struct StreamCapture(Arc<Mutex<Vec<u8>>>);

impl Write for StreamCapture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn safety_stream_reasks_with_one_plain_notice_when_settings_change() {
    let out = StreamCapture::default();
    let stream = setup::presentation::SetupStream::new(out.clone(), None, false, false);
    stream.start(None);
    stream.read_commands(io::empty(), false, |_| unreachable!());
    let session = SetupSession::Stream(stream.clone());
    let choices = [SafetyChoice {
        label: "Balanced".into(),
        sentence: "Widening what Fonsos can do asks you.".into(),
        recommended: true,
        highlights: Vec::new(),
        changed_settings: 0,
        details: Vec::new(),
    }];
    let mut asked = false;
    for _ in 0..2 {
        assert!(matches!(
            stream_safety_pick(
                &session,
                &stream,
                &mut asked,
                &choices,
                0,
                SafetyStatus::Custom { nearest: None },
            ),
            Pick::Unavailable
        ));
    }
    let events = String::from_utf8(out.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["start", "question", "notice", "question"]
    );
    assert_eq!(events[2]["text"], SAFETY_REASK);
    assert_eq!(events[1]["id"], 1);
    assert_eq!(events[3]["id"], 2);
    assert_eq!(events[1]["choices"], events[3]["choices"]);
}

#[test]
fn safety_highlights_put_daemon_headlines_first_without_reordering_details() {
    let rows = (0..8)
        .map(|i| {
            let mut entry = row("demo", &format!("/{i}"), json!(false), json!(true), &[]);
            entry["display_name"] = json!("Demo");
            entry["levels"]["locked"]["line"] = json!(format!("Setting {i}"));
            serde_json::from_value(entry).unwrap()
        })
        .collect();
    let status = Levels::new(rows, true, None, None, vec![]);
    let texts = serde_json::from_value(json!({"locked":{
        "sentence":"A level", "nutshell":[], "headline":[
            {"module_id":"demo","path":"/7"},
            {"module_id":"demo","path":"/4"}
        ]
    }}))
    .unwrap();
    let card = &text::choices(&status, &texts)[3];
    assert_eq!(
        card.highlights
            .iter()
            .map(|item| item.line.as_str())
            .collect::<Vec<_>>(),
        [
            "Setting 7",
            "Setting 4",
            "Setting 0",
            "Setting 1",
            "Setting 2",
            "Setting 3",
            "Setting 5",
            "Setting 6"
        ]
    );
    assert!(card.highlights.iter().all(|item| item.heading == "Demo"));
    assert_eq!(card.details.len(), 8);
    assert!(card.details[7].starts_with("Demo /7:"));
}

#[test]
fn safety_highlights_deduplicate_within_each_module_without_hiding_other_settings() {
    let rows = [
        (
            "daemon",
            "CortexKit service",
            "/restart",
            "Restart without asking",
        ),
        ("basal", "Basal", "/limit", "Limit automations"),
        (
            "colliculus",
            "Colliculus",
            "/privacy/transcribe/bias_remote",
            "Share Fonso names",
        ),
        (
            "colliculus",
            "Colliculus",
            "/privacy/stream_transcribe/bias_remote",
            "Share Fonso names",
        ),
        (
            "colliculus",
            "Colliculus",
            "/cloud",
            "Use cloud speech engines",
        ),
        ("basal", "Basal", "/creator", "Report only to the creator"),
        ("local", "Local", "/names", "Share Fonso names"),
        (
            "daemon",
            "CortexKit service",
            "/undo",
            "Undo without asking",
        ),
    ]
    .map(|(module, name, path, title)| {
        let mut entry = row(module, path, json!(false), json!(true), &[]);
        entry["display_name"] = json!(name);
        entry["levels"]["locked"]["line"] = json!(title);
        serde_json::from_value(entry).unwrap()
    });
    let status = Levels::new(rows.into(), true, None, None, vec![]);
    let card = &text::choices(&status, &text::Cards::new())[3];
    assert_eq!(
        card.highlights
            .iter()
            .map(|item| (item.heading.as_str(), item.line.as_str()))
            .collect::<Vec<_>>(),
        [
            ("CortexKit service", "Restart without asking"),
            ("Automations", "Limit automations"),
            ("Voice and Media", "Share Fonso names"),
            ("Voice and Media", "Use cloud speech engines"),
            ("Automations", "Report only to the creator"),
            ("Local", "Share Fonso names"),
            ("CortexKit service", "Undo without asking"),
        ]
    );
    assert_eq!(
        card.changed_settings, 8,
        "the two distinct settings with one title both count"
    );
    assert_eq!(card.details.len(), 8);
}

#[test]
fn safety_highlights_strip_one_trailing_period_without_changing_details() {
    let rows = [("daemon", "One sentence."), ("other", "Wait...")].map(|(module, title)| {
        let mut entry = row(module, "/setting", json!(false), json!(true), &[]);
        entry["levels"]["locked"]["line"] = json!(title);
        serde_json::from_value(entry).unwrap()
    });
    let status = Levels::new(rows.into(), true, None, None, vec![]);
    let card = &text::choices(&status, &text::Cards::new())[3];
    assert_eq!(
        card.highlights
            .iter()
            .map(|item| item.line.as_str())
            .collect::<Vec<_>>(),
        ["One sentence", "Wait.."]
    );
    assert!(card.details[0].ends_with("One sentence."));
    assert!(card.details[1].ends_with("Wait..."));
}

#[test]
fn safety_display_uses_matched_levels_and_escapes_all_untrusted_text() {
    let mut entry = row(
        "module",
        "/key\u{202e}",
        json!(["a\n\u{202e}", "b\u{0085}"]),
        json!(["b\u{0085}", "a\n\u{202e}"]),
        &[SafetyLevel::Locked],
    );
    entry["display_name"] = json!("Name\u{202e}");
    entry["delivery_pending"] = json!(true);
    let entry = serde_json::from_value(entry).unwrap();
    let mut bad = row("other", "/x", json!(null), json!(false), &[]);
    bad["file_error"] = json!({"code":"invalid_file", "message":"bad\u{202e}\nkey"});
    let status = Levels::new(
        vec![entry, serde_json::from_value(bad).unwrap()],
        true,
        None,
        Some(SafetyLevel::Careful),
        vec![],
    );
    let choices = text::choices(&status, &text::Cards::new());
    assert_eq!(choices[3].changed_settings, 1);
    assert_eq!(
        text::chooser_status(&status),
        SafetyStatus::Custom { nearest: Some(2) }
    );
    assert_eq!(
        choices[3].details[0],
        r#"Name\u202E /key\u202E: ["a\u000A\u202E","b\u0085"] → ["b\u0085","a\u000A\u202E"] (unchanged) — The operator checks this action"#
    );
    let shown = std::cell::RefCell::new(Vec::new());
    text::status(&status, &|line| shown.borrow_mut().push(line.to_owned()));
    let shown = shown.into_inner().join("\n");
    assert!(shown.contains("Settings protection: on"));
    assert!(shown.contains(r"Name\u202E doesn't use the newest approved settings yet."));
    assert!(shown.contains(r"CortexKit can't read the settings file of other: bad\u202E\u000Akey."));
    assert!(!shown.contains('\u{202e}'));
}

#[test]
fn safety_chooser_status_marks_an_exact_match_instead_of_the_nearest_level() {
    let status = Levels::new(
        vec![],
        true,
        Some(SafetyLevel::Balanced),
        Some(SafetyLevel::Careful),
        vec![],
    );
    assert_eq!(text::chooser_status(&status), SafetyStatus::Current(1));
    let unknown = Levels::new(vec![], true, None, None, vec![]);
    assert_eq!(
        text::chooser_status(&unknown),
        SafetyStatus::Custom { nearest: None }
    );
}

#[cfg(unix)]
mod wire;
