//! Samples of a plan's settings in words, and of the phone card with them.

use super::*;
use subc_config::{ApplyKind, FieldChange, RecordedValue};

fn setting(mut node: Value, title: &str, default: Value) -> Value {
    if !title.is_empty() {
        node["title"] = json!(title);
    }
    node["description"] = json!("An invented setting.");
    if default.is_null() {
        node["x-ck-required"] = json!(false);
    } else {
        node["default"] = default;
    }
    node
}

/// One setting of each kind.
fn properties() -> Value {
    let group = |title: &str, properties: Value| json!({"type":"object","title":title,"unevaluatedProperties":false,"properties":properties});
    let enabled = setting(json!({"type":"boolean"}), "Enabled", json!(false));
    json!({
        "background": setting(json!({"type":"boolean"}), "Work in the background", json!(false)),
        "cache": setting(json!({"type":"integer","x-ck-kind":"bytes","x-ck-unit":"MiB"}), "Cache size", json!(512)),
        "cleanup": setting(json!({"type":"string","x-ck-kind":"schedule"}), "Cleanup", json!("")),
        "engine": setting(json!({"type":"string","enum":["fast","thorough"]}), "Engine", json!("fast")),
        "folder": setting(json!({"type":"string","x-ck-kind":"path","x-ck-path":"folder","x-ck-layers":["user"]}), "Notes folder", Value::Null),
        "greeting": setting(json!({"type":"string"}), "Greeting", json!("Hello")),
        "hosts": setting(json!({"type":"array","items":setting(json!({"type":"string"}), "", Value::Null)}), "Allowed websites", json!([])),
        "key": {"type":"object","title":"Search key","description":"An invented setting.",
            "x-ck-kind":"credential_ref","x-ck-required":false,"x-ck-layers":["user"]},
        "limits": {"type":"object","title":"Limits","unevaluatedProperties":false,"default":{},
            "patternProperties":{"^.+$":setting(json!({"type":"integer"}), "Limit", Value::Null)}},
        "model": setting(json!({"type":"string","x-ck-kind":"model_ref"}), "Model", json!("example/small")),
        "rules": setting(json!({"x-ck-kind":"json","type":"array","x-ck-layers":["user"]}), "Rules", json!([])),
        "search": group("Search", json!({
            "enabled": enabled,
            "rerank_candidates": setting(json!({"type":"integer"}), "", json!(50))
        })),
        "sending": setting(json!({"type":"string","oneOf":[
            {"const":"ask","title":"Ask me first"}, {"const":"allow","title":"Don't ask"}
        ],"x-ck-bound":"lower_only","x-ck-ordering":["ask","allow"]}), "Sending messages", json!("ask")),
        "share": setting(json!({"type":"number","x-ck-kind":"percent","x-ck-bound":"lower_only"}), "Share of the day's budget", json!(50)),
        "threads": setting(json!({"type":"integer","x-ck-bound":"lower_only"}), "Threads", json!(8)),
        "voice": group("Voice", json!({"enabled": enabled})),
        "wait": setting(json!({"type":"integer","x-ck-kind":"duration","x-ck-unit":"ms"}), "Waiting time", json!(1_800_000)),
    })
}

#[tokio::test]
async fn plan_texts_samples_match_the_daemons_bytes() {
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        declaration.schema["properties"] = properties();
    });
    let project = root(&rig.project_scratch, "project");
    let project_file = root(&project, ".cortexkit").join("a.jsonc");
    rig.set_projects(vec![member("A", None, &[&project])]);
    let user = &rig.rig.declaration.user_file;
    std::fs::write(user, json!({"limits":{"Fable":20}}).to_string()).unwrap();
    std::fs::write(&project_file, br#"{"threads":4}"#).unwrap();
    let first = finish(&rig.owner, rig.prepare().await.unwrap());
    let generation = rig.apply(&first).await.unwrap();
    rig.ack("A", generation);
    rig.owner
        .lock()
        .unwrap()
        .store
        .record_delivery(&tuple(None), generation, true)
        .unwrap();

    std::fs::write(
        user,
        json!({
            "background": true, "cache": 4096, "cleanup": "0 3 * * *",
            "engine": "thorough", "folder": "/home/example/notes",
            "greeting": "Good morning", "hosts": ["example.com", "example.org", "example.net"],
            "key": {"vault_ref": "example-search"}, "limits": {"Fable": 40},
            "model": "example/large", "rules": [{"allow": "read"}],
            "search": {"enabled": true, "rerank_candidates": 80}, "sending": "allow",
            "share": 80, "voice": {"enabled": true}, "wait": 8_100_000
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(&project_file, br#"{"threads":6}"#).unwrap();
    let mut prepared = rig.prepare().await.unwrap();
    prepared
        .module_names
        .insert("a".into(), "Example Tools".into());
    let captured = &prepared.candidate.modules["a"];
    let mut fields: Vec<_> = crate::config_gate::review::expected_fields(
        "a",
        &captured.schema,
        prepared.bases.get("a"),
        prepared.base_schemas.get("a"),
        &captured.view,
    )
    .unwrap()
    .into_values()
    .collect();
    let (project_tuple, answer) = {
        let (project_tuple, review) = prepared.project_reviews().next().unwrap();
        (project_tuple.clone(), reply(review))
    };
    // The project inherits every changed user setting and lists it again. The
    // sample keeps only the row of the project's own file.
    fields.extend(
        prepared
            .accept_project_review(&project_tuple, answer)
            .unwrap()
            .into_iter()
            .filter(|field| field.path == "/threads"),
    );
    // No schema has this setting. The daemon refuses such a value today, so
    // the row shows only what a reader gets if one ever stands in a plan.
    fields.push(FieldChange::new(
        "a",
        "/former_group/old_part",
        RecordedValue::new(json!(3)),
        RecordedValue::new(Value::Null),
        ApplyKind::Live,
    ));
    let view = rig
        .owner
        .finish_plan(prepared, |old, new| {
            let mut changeset = daemon_review(old, new)?;
            changeset.fields = fields;
            Ok(changeset)
        })
        .unwrap();
    assert_eq!(rig.owner.plan_get(&view.digest).unwrap(), view);
    let mut view = normalize(serde_json::to_value(view).unwrap(), &rig, false);
    view["plan"]["daemon_incarnation"] = json!("example-daemon");
    let plan: subc_config::Plan = serde_json::from_value(view["plan"].clone()).unwrap();
    view["digest"] = json!(plan.digest().unwrap());
    let card = crate::config_gate::plan_texts::consent_request(
        &serde_json::from_value(view.clone()).unwrap(),
    )
    .unwrap();
    assert!(card.is_consistent());
    let card = serde_json::to_value(card).unwrap();

    let fields = view["plan"]["changeset"]["fields"].as_array().unwrap();
    for rows in [
        &view["field_texts"],
        &view["field_directions"],
        &card["field_texts"],
        &card["field_directions"],
    ] {
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), fields.len());
        for (row, field) in rows.iter().zip(fields) {
            assert_eq!(row["module_id"], field["module_id"]);
            assert_eq!(row["path"], field["path"]);
            assert_eq!(row["project_id"], field["project_id"]);
        }
    }
    let read: Vec<_> = view["field_texts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let text = |member: &str| row[member].as_str().unwrap();
            (text("title"), text("from"), text("to"))
        })
        .collect();
    assert_eq!(
        read,
        [
            ("Work in the background", "Off", "On"),
            ("Cache size", "512 MB", "4 GB"),
            ("Cleanup", "Off", "Every day at 03:00"),
            ("Engine", "fast", "thorough"),
            ("Notes folder", "not set", "/home/example/notes"),
            ("Greeting", "Hello", "Good morning"),
            (
                "Allowed websites",
                "no entries",
                "example.com, example.org, example.net",
            ),
            ("Search key", "not set", "a saved key"),
            ("Fable's limit", "20", "40"),
            ("Model", "example/small", "example/large"),
            ("Rules", "no entries", "1 entry"),
            ("Search: Enabled", "Off", "On"),
            ("rerank candidates", "50", "80"),
            ("Sending messages", "Ask me first", "Don't ask"),
            ("Share of the day's budget", "50 %", "80 %"),
            ("Voice: Enabled", "Off", "On"),
            ("Waiting time", "30 min", "2 h 15 min"),
            ("Threads", "4", "6"),
            ("old part", "3", "not set"),
        ]
    );
    assert!(!view["field_texts"].to_string().contains("example-search"));
    assert_samples([
        (
            "plan-field-texts.json",
            json!({"request":{"op":"config.plan"},"reply":{"op":"config.plan","view":view}}),
        ),
        ("consent-request-field-texts.json", card),
    ]);
}
