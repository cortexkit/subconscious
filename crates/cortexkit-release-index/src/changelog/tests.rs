use super::*;
use serde_json::{json, Value};

const CASES: &str = include_str!("../../../../vectors/updates-v1/changelog-parse.json");

fn text(part: &Value) -> String {
    part.as_str().map_or_else(
        || {
            part["repeat"]
                .as_str()
                .unwrap()
                .repeat(part["count"].as_u64().unwrap() as usize)
        },
        str::to_owned,
    )
}

#[test]
fn recorded_parse_cases() {
    let vectors: Value = serde_json::from_str(CASES).unwrap();
    for case in vectors["parse"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let input = &case["input"];
        let mut bytes = Vec::new();
        for part in input
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(input))
        {
            if let Some(hex) = part["hex"].as_str() {
                bytes.extend(
                    (0..hex.len())
                        .step_by(2)
                        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()),
                );
            } else {
                bytes.extend(text(part).into_bytes());
            }
        }
        if let Some(length) = case["input_bytes"].as_u64() {
            assert_eq!(bytes.len(), length as usize, "{name}");
        }
        let result = parse(&bytes, "1.0.3");
        if let Some(reason) = case["refusal"]["reason"].as_str() {
            let error = result.expect_err(name);
            assert_eq!(error.reason, reason, "{name}");
            assert_eq!(
                error.line,
                case["refusal"]["field"].as_str().unwrap().parse().ok(),
                "{name}"
            );
        } else {
            let entries: Vec<_> = result
                .unwrap_or_else(|error| panic!("{name}: {error:?}"))
                .0
                .iter()
                .map(|section| (section.version.to_string(), section.changes.clone()))
                .collect();
            let expected: Vec<_> = case["sections"]
                .as_array()
                .unwrap()
                .iter()
                .map(|section| {
                    let changes = &section["changes"];
                    let changes = changes.as_array().map_or_else(
                        || {
                            vec![
                                text(&changes["repeat_items"]);
                                changes["count"].as_u64().unwrap() as usize
                            ]
                        },
                        |changes| changes.iter().map(text).collect(),
                    );
                    (section["version"].as_str().unwrap().to_string(), changes)
                })
                .collect();
            assert_eq!(entries, expected, "{name}");
        }
    }
}

#[test]
fn selected_notes_include_skipped_versions_but_not_installed_version() {
    let notes = parse(
        b"## 2.0.3\n- Latest.\n## 2.0.2\n- Earlier.\n## 2.0.0\n- Installed.\n",
        "2.0.3",
    )
    .unwrap();
    let installed = Version::new(2, 0, 0);
    let to = Version::new(2, 0, 3);
    let selected = notes.select(Some(&installed), &to);
    assert_eq!(
        selected
            .entries
            .iter()
            .map(|entry| entry.version.patch)
            .collect::<Vec<_>>(),
        [3, 2]
    );
    assert!(!selected.earlier_missing);
    assert_eq!(notes.select(None, &to).entries.len(), 1);
    assert_eq!(notes.select(None, &to).entries[0].version, to);
    let selected = notes.select(Some(&Version::new(1, 0, 0)), &Version::new(2, 0, 2));
    assert_eq!(
        selected
            .entries
            .iter()
            .map(|entry| entry.version.patch)
            .collect::<Vec<_>>(),
        [2, 0]
    );
    assert!(selected.earlier_missing);
}

#[test]
fn malformed_changelog_does_not_make_an_index_component_unreadable() {
    for malformed in [
        json!(false),
        json!({"url": "https://example.test/notes", "sha256": "a".repeat(64), "bytes": 33792}),
        json!({"url":"https://example.test/notes", "sha256":"bad", "bytes":10}),
    ] {
        let entry: IndexComponent =
            serde_json::from_value(json!({"release": "v1.0.0", "changelog": malformed})).unwrap();
        assert_eq!(entry.release, "v1.0.0");
        assert!(entry.changelog_asset().is_none());
    }
}
