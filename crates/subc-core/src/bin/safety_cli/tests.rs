use super::*;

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
        };
        assert_eq!(outcome.answered(), reason != Some(Reason::Failed));
    }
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
        ("daemon", "Daemon", "/restart", "Restart without asking"),
        ("basal", "Basal", "/limit", "Limit automations"),
        (
            "colliculus",
            "Colliculus",
            "/privacy/transcribe/bias_remote",
            "Share agent names",
        ),
        (
            "colliculus",
            "Colliculus",
            "/privacy/stream_transcribe/bias_remote",
            "Share agent names",
        ),
        (
            "colliculus",
            "Colliculus",
            "/cloud",
            "Use cloud speech engines",
        ),
        ("basal", "Basal", "/creator", "Report only to the creator"),
        ("local", "Local", "/names", "Share agent names"),
        ("daemon", "Daemon", "/undo", "Undo without asking"),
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
            ("Daemon", "Restart without asking"),
            ("Automations", "Limit automations"),
            ("Voice and Media", "Share agent names"),
            ("Voice and Media", "Use cloud speech engines"),
            ("Automations", "Report only to the creator"),
            ("Local", "Share agent names"),
            ("Daemon", "Undo without asking"),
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
    assert!(shown.contains("Settings approvals: sealed on this computer"));
    assert!(shown.contains("still runs the previous value"));
    assert!(shown.contains(r"invalid_file: bad\u202E\u000Akey"));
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
