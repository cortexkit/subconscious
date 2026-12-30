use super::*;
use serde_json::{json, Value};

fn entry(version: &str, notes: &str) -> Value {
    json!({"version": version, "published_at": "2026-12-30T12:15:00Z", "notes": notes})
}

fn file(versions: Vec<Value>) -> Value {
    json!({"schema": 1, "component": "core", "versions": versions})
}

fn parse_file(file: &Value) -> Result<Changelog, ParseError> {
    parse(&serde_json::to_vec(file).unwrap(), "core")
}

#[test]
fn notes_require_matching_schema_component_and_strict_versions() {
    let first = entry(
        "2.0.0",
        "# New\n\n- **Preserve** [links](https://example.test).",
    );
    let mut valid = file(vec![first.clone(), entry("1.0.0", "- Earlier")]);
    valid["future"] = json!(true);
    valid["versions"][0]["new_card_field"] = json!({});
    let parsed = parse_file(&valid).unwrap();
    assert_eq!(parsed.0[0].notes, first["notes"].as_str().unwrap());
    assert_eq!(parsed.0[0].published_at, "2026-12-30T12:15:00Z");
    for (key, value, reason) in [
        ("schema", json!(2), "schema"),
        ("component", json!("insula"), "component"),
    ] {
        let mut bad = valid.clone();
        bad[key] = value;
        assert_eq!(parse_file(&bad).unwrap_err().reason, reason);
    }
    for (version, reason) in [
        ("2.0.0", "order"),
        ("2.0.1", "order"),
        ("1.0.0+build", "version"),
        ("1.0.01", "json"),
    ] {
        assert_eq!(
            parse_file(&file(vec![first.clone(), entry(version, "- Earlier")]))
                .unwrap_err()
                .reason,
            reason
        );
    }
    assert_eq!(
        parse(b"## 2.0.0\n- Old format\n", "core")
            .unwrap_err()
            .reason,
        "json"
    );
    assert_eq!(
        parse(&vec![b' '; MAX_BYTES + 1], "core")
            .unwrap_err()
            .reason,
        "too_large"
    );
}

#[test]
fn oversized_markdown_is_allowed_only_for_the_appended_closing_fence() {
    assert_eq!(
        parse_file(&file(vec![entry("1.0.0", " \n")]))
            .unwrap_err()
            .reason,
        "notes"
    );
    assert!(parse_file(&file(vec![entry("1.0.0", &"é".repeat(8192))])).is_ok());
    assert!(parse_file(&file(vec![entry("1.0.0", &"é".repeat(8193))])).is_err());

    let prefix = format!(
        "## New\n  ````sh\n```\n{}",
        "x".repeat(MAX_NOTES_BYTES - 20)
    );
    assert_eq!(prefix.len(), MAX_NOTES_BYTES);
    let mut cut = entry("1.0.0", &format!("{prefix}\n````"));
    assert!(parse_file(&file(vec![cut.clone()])).is_err());
    cut["truncated"] = json!(true);
    assert!(parse_file(&file(vec![cut.clone()])).unwrap().0[0].truncated);
    cut["notes"] = json!(format!("{prefix}\n```"));
    assert!(parse_file(&file(vec![cut.clone()])).is_err());
    cut["notes"] = json!(format!("{prefix}\nx\n````"));
    assert!(parse_file(&file(vec![cut])).is_err());
}

#[test]
fn selected_notes_include_skipped_versions_but_not_installed_or_newer_versions() {
    let notes = parse_file(&file(vec![
        entry("2.0.4", "Newer than the offered release."),
        entry("2.0.3", "Latest."),
        entry("2.0.2", "Earlier."),
        entry("2.0.0", "Installed."),
    ]))
    .unwrap();
    let installed = Version::new(2, 0, 0);
    let to = Version::new(2, 0, 3);
    let patches = |selection: Selection<'_>| {
        selection
            .entries
            .iter()
            .map(|entry| entry.version.patch)
            .collect::<Vec<_>>()
    };
    let selected = notes.select(Some(&installed), &to);
    assert!(!selected.earlier_missing);
    assert_eq!(patches(selected), [3, 2]);
    assert_eq!(patches(notes.select(None, &to)), [3]);
    assert!(notes
        .select(None, &Version::new(2, 0, 1))
        .entries
        .is_empty());
    let selected = notes.select(Some(&Version::new(1, 0, 0)), &Version::new(2, 0, 2));
    assert!(selected.earlier_missing);
    assert_eq!(patches(selected), [2, 0]);
}

#[test]
fn malformed_changelog_does_not_make_an_index_component_unreadable() {
    let url = "https://example.test/notes.json";
    let sha256 = "a".repeat(64);
    for (bytes, valid) in [
        (32 * 1024 + 1, true),
        (MAX_BYTES, true),
        (MAX_BYTES + 1, false),
        (0, false),
    ] {
        let entry: IndexComponent = serde_json::from_value(json!({"release": "v1.0.0", "changelog": {"url": url, "sha256": sha256, "bytes": bytes}})).unwrap();
        assert_eq!(entry.changelog_asset().is_some(), valid);
    }
    for malformed in [json!(false), json!({"url":url, "sha256":"bad", "bytes":10})] {
        let entry: IndexComponent =
            serde_json::from_value(json!({"release": "v1.0.0", "changelog": malformed})).unwrap();
        assert_eq!(entry.release, "v1.0.0");
        assert!(entry.changelog_asset().is_none());
    }
}
