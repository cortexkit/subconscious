use std::fs;

use super::*;

#[test]
fn projects_join_only_when_approved_and_explicit_empty_orders_survive() {
    let report = json!({
        "choices": {
            "apps": [{"app": "opencode2", "choices": [{"consumer": "magic-context.summary", "order": [{"chat_model": true}]}]}],
            "projects": [
                {"app": "opencode2", "project_id": "example", "set_by": "person", "choices": [{"consumer": "magic-context.summary", "order": []}]},
                {"app": "opencode2", "project_id": "example", "set_by": "project_file", "choices": [{"consumer": "magic-context.dream", "order": []}]}
            ]
        },
        "nightly": [{"app": "opencode2", "on": true, "model": "chat_model"}]
    });
    let profiles = [Profile {
        app: App::OpenCode,
        id: "daily",
        default_model: Some("local/example"),
    }];
    let rows = model_profiles(&report, &profiles, &BTreeSet::new()).unwrap();
    assert_eq!(
        rows,
        [
            json!({"harness": "opencode2", "profile_id": "daily", "choices": [
        {"consumer": "magic-context.summary", "order": [{"chat_model": true}]},
        {"consumer": "magic-context.dream", "order": [{"model": "local/example"}]}
    ], "projects": [{"project_id": "example", "choices": [{"consumer": "magic-context.summary", "order": []}]}]})
        ]
    );
    let rows = model_profiles(
        &report,
        &profiles,
        &BTreeSet::from([(App::OpenCode, "example".into())]),
    )
    .unwrap();
    assert_eq!(
        rows[0]["projects"],
        json!([{"project_id": "example", "choices": [
            {"consumer": "magic-context.summary", "order": []},
            {"consumer": "magic-context.dream", "order": []}
        ]}])
    );
    let other = json!({"harness": "pi", "profile_id": "daily", "choices": []});
    assert_eq!(
        merge_models(
            Some(&json!([other, {"harness": "opencode2", "profile_id": "daily", "choices": []}])),
            rows.clone()
        )
        .unwrap(),
        json!([other, rows[0]])
    );
}

#[test]
fn settings_undo_restores_exact_bytes_or_leaves_a_later_edit_intact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonc");
    let before = b"{\r\n  // Keep this.\r\n  \"unrelated\": 7,\r\n}\r\n";
    fs::write(&path, before).unwrap();
    let edit = FileEdit::setting(path.clone(), "personal_models", |_| Ok(json!([])))
        .unwrap()
        .unwrap();
    edit.publish().unwrap();
    edit.publish().unwrap();
    let approved = Approved {
        generation: 1,
        files: vec![edit.approved_file()],
    };
    assert!(approved.matches_files().unwrap());
    assert!(edit.restore_unapproved().unwrap());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(!approved.matches_files().unwrap());

    edit.publish().unwrap();
    let person = b"{\"unrelated\": 8}\n";
    fs::write(&path, person).unwrap();
    assert!(!edit.restore_unapproved().unwrap());
    assert_eq!(fs::read(&path).unwrap(), person);
    assert!(!approved.matches_files().unwrap());
}

#[test]
fn alternate_settings_never_touch_the_legacy_file() {
    let dir = tempfile::tempdir().unwrap();
    let before = b"{\n\"semantic\":{\"api_key\":\"secret\"}\n}\n";
    let legacy = dir.path().join("aft.jsonc");
    fs::write(&legacy, before).unwrap();
    let path = dir.path().join("aft.module.jsonc");
    let alternate = FileEdit::alternate(
        path.clone(),
        &json!({"semantic": {"api_key": "{vault:apikey:aft-embedding}"}}),
    )
    .unwrap()
    .unwrap();
    assert!(!serde_json::to_string(&alternate)
        .unwrap()
        .contains("secret"));
    alternate.publish().unwrap();
    assert!(FileEdit::alternate(path.clone(), &json!({}))
        .unwrap()
        .is_none());
    assert!(alternate.restore_unapproved().unwrap());
    assert!(!path.exists());
    assert_eq!(fs::read(legacy).unwrap(), before);
}
