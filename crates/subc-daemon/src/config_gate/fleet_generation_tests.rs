//! Fleet generations when one module's views can't take its fleet values.

use super::*;
use crate::config_store::FleetSettingRow;
use serde_json::json;
use subc_protocol::config::{ConfigLayerSnapshot, ConfigStatus};
use subc_protocol::fleet_settings::FleetRecordState;

fn declaration() -> ConfigDeclareRequest {
    ConfigDeclareRequest::new(
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object", "unevaluatedProperties": false,
            "x-ck-layers": ["user"], "x-ck-apply": "live",
            "properties": {
                "limit": {"type": "integer", "description": "Limit", "default": 1, "x-ck-fleet": true}
            }
        }),
        "/config/module.jsonc",
        vec![],
    )
}

fn view(module: &str, user: &[u8]) -> ConfigView {
    ConfigView::new(
        1,
        json!({"limit": 1}),
        BTreeMap::new(),
        vec![ConfigLayerSnapshot::file(
            module,
            ConfigLayer::User,
            "/config/module.jsonc",
            Some(user.to_vec()),
        )],
        ConfigStatus::Active,
    )
}

fn row(module: &str, record: char) -> FleetSettingRow {
    FleetSettingRow {
        module_id: module.into(),
        pointer: "/limit".into(),
        record_id: std::iter::repeat_n(record, 32).collect(),
        generation: 1,
        container_b64url: String::new(),
        payload_b64url: String::new(),
        value: Some(json!(7)),
        state: FleetRecordState::Applied,
        reason: None,
        received_at_ms: 0,
        pending: None,
        verified: true,
        signer_removed: false,
    }
}

#[test]
fn fleet_generations_fail_whole_when_one_module_s_views_cant_take_its_values() {
    let mut delivery = DeliverySnapshot::default();
    for module in ["bad", "good"] {
        delivery.declarations.insert(module.into(), declaration());
    }
    // The stored user file of `bad` can't be read back, so its view can't be rebuilt.
    delivery
        .modules
        .insert("bad".into(), view("bad", b"not json"));
    delivery
        .modules
        .insert("good".into(), view("good", br#"{}"#));
    let body = body_with(delivery);
    let rows = FleetSettings {
        fleet_id: "fleet".into(),
        rows: BTreeMap::from([
            ("0".into(), row("bad", 'a')),
            ("1".into(), row("good", 'b')),
        ]),
        ..FleetSettings::default()
    };
    // Rows and views commit together or not at all: no generation for
    // `good` while `bad` can't be rebuilt.
    let error = fleet_generations(&body, None, &rows).unwrap_err();
    assert_eq!(error.code, "config_unavailable");
}

/// A store whose last approved generation delivers `delivery`.
fn body_with(delivery: DeliverySnapshot) -> StoreBody {
    let mut body = StoreBody::default();
    body.generations.insert(
        1,
        HistoryEntry {
            generation: Generation::new(
                1,
                ApprovalChannel::OsPrompt,
                subc_config::raw_digest(b"plan"),
                subc_config::InputVector::default(),
                subc_config::Changeset::new(),
            ),
            kind: CommitKind::Approved,
            approval_id: "plan".into(),
            outcome: "active".into(),
            tuples: BTreeSet::new(),
            project_outcomes: BTreeMap::new(),
            configuration: BTreeMap::new(),
            delivery: Some(delivery),
        },
    );
    body
}

/// Module `m` with a fleet-marked union `choice` and fleet-marked `limit`
/// and `cap`, its user file holding `user`.
fn union_delivery(user: &[u8]) -> DeliverySnapshot {
    let branch = |tag: &str, member: &str| {
        json!({
            "type": "object", "unevaluatedProperties": false, "required": ["kind"],
            "properties": {
                "kind": {"type": "string", "const": tag, "description": "Kind", "default": tag},
                member: {"type": "integer", "description": "Member", "default": 1}
            }
        })
    };
    let mut delivery = DeliverySnapshot::default();
    delivery.declarations.insert(
        "m".into(),
        ConfigDeclareRequest::new(
            json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object", "unevaluatedProperties": false,
                "x-ck-layers": ["user"], "x-ck-apply": "live",
                "properties": {
                    "choice": {
                        "description": "Choice", "x-ck-fleet": true,
                        "oneOf": [branch("a", "left"), branch("b", "right")],
                        "default": {"kind": "a", "left": 1}
                    },
                    "limit": {"type": "integer", "description": "Limit", "default": 1, "x-ck-fleet": true},
                    "cap": {"type": "integer", "description": "Cap", "default": 1, "x-ck-fleet": true}
                }
            }),
            "/config/module.jsonc",
            vec![],
        ),
    );
    delivery.modules.insert("m".into(), view("m", user));
    delivery
}

fn set_row(module: &str, pointer: &str, value: serde_json::Value, record: char) -> FleetSettingRow {
    FleetSettingRow {
        pointer: pointer.into(),
        value: Some(value),
        ..row(module, record)
    }
}

#[test]
fn fleet_generations_commit_one_generation_per_module() {
    let body = body_with(union_delivery(br#"{}"#));
    let rows = FleetSettings {
        fleet_id: "fleet".into(),
        rows: BTreeMap::from([
            ("0".into(), set_row("m", "/limit", json!(7), 'a')),
            ("1".into(), set_row("m", "/cap", json!(3), 'b')),
        ]),
        ..FleetSettings::default()
    };
    let entries = fleet_generations(&body, None, &rows).unwrap();
    let [entry] = entries.as_slice() else {
        panic!("expected one generation: {}", entries.len());
    };
    assert_eq!(
        entry.approval_id,
        format!("{},{}", "a".repeat(32), "b".repeat(32))
    );
    let view = &entry.delivery.as_ref().unwrap().modules["m"];
    assert_eq!(
        layers::view_document(view),
        Some(json!({"cap": 3, "limit": 7}))
    );
}

#[test]
fn fleet_generations_commit_a_removal() {
    let mut delivery = union_delivery(br#"{}"#);
    // The approved view already carries the held value.
    let view = delivery.modules.get_mut("m").unwrap();
    view.layers = layers::with_fleet("m", &view.layers, Some(&json!({"limit": 7})), None).unwrap();
    let body = body_with(delivery);
    let held = FleetSettings {
        fleet_id: "fleet".into(),
        rows: BTreeMap::from([("0".into(), set_row("m", "/limit", json!(7), 'a'))]),
        ..FleetSettings::default()
    };
    // The row is gone, as when its module became reserved.
    let rows = FleetSettings {
        fleet_id: "fleet".into(),
        rows: BTreeMap::new(),
        ..FleetSettings::default()
    };
    let entries = fleet_generations(&body, Some(&held), &rows).unwrap();
    let [entry] = entries.as_slice() else {
        panic!("expected one generation: {}", entries.len());
    };
    assert_eq!(entry.approval_id, "a".repeat(32));
    let view = &entry.delivery.as_ref().unwrap().modules["m"];
    assert_eq!(layers::view_document(view), None);
}

#[test]
fn fleet_modules_skip_a_module_that_cant_be_read() {
    let mut delivery = union_delivery(br#"{}"#);
    delivery.declarations.insert(
        "damaged".into(),
        ConfigDeclareRequest::new(json!({"type": "nope"}), "/config/damaged.jsonc", vec![]),
    );
    delivery
        .modules
        .insert("damaged".into(), view("damaged", br#"{}"#));
    let modules = stamped_modules(&body_with(delivery), &Reserved::default());
    assert_eq!(modules.facts.keys().collect::<Vec<_>>(), ["m"]);
    assert_eq!(modules.unreadable.iter().collect::<Vec<_>>(), ["damaged"]);
}

#[test]
fn fleet_generations_skip_a_damaged_module_whose_values_dont_change() {
    let mut delivery = union_delivery(br#"{}"#);
    delivery.declarations.insert(
        "damaged".into(),
        ConfigDeclareRequest::new(json!({"type": "nope"}), "/config/damaged.jsonc", vec![]),
    );
    delivery
        .modules
        .insert("damaged".into(), view("damaged", br#"{}"#));
    let body = body_with(delivery);
    // A record for the damaged module waits; one for `m` applies.
    let waiting = FleetSettingRow {
        state: FleetRecordState::Waiting,
        reason: Some("guard_unavailable".into()),
        ..row("damaged", 'a')
    };
    let rows = FleetSettings {
        fleet_id: "fleet".into(),
        rows: BTreeMap::from([
            ("0".into(), waiting),
            ("1".into(), set_row("m", "/limit", json!(7), 'b')),
        ]),
        ..FleetSettings::default()
    };
    let entries = fleet_generations(&body, None, &rows).unwrap();
    let [entry] = entries.as_slice() else {
        panic!("expected one generation: {}", entries.len());
    };
    assert_eq!(entry.approval_id, "b".repeat(32));
}

#[test]
fn fleet_generations_keep_the_views_of_a_module_they_cant_rebuild_on_a_fleet_switch() {
    let mut delivery = union_delivery(br#"{}"#);
    delivery.declarations.insert(
        "damaged".into(),
        ConfigDeclareRequest::new(json!({"type": "nope"}), "/config/damaged.jsonc", vec![]),
    );
    delivery
        .modules
        .insert("damaged".into(), view("damaged", br#"{}"#));
    // `m`'s approved view carries the first fleet's value.
    let view = delivery.modules.get_mut("m").unwrap();
    view.layers = layers::with_fleet("m", &view.layers, Some(&json!({"limit": 7})), None).unwrap();
    let body = body_with(delivery);
    let held = FleetSettings {
        fleet_id: "first".into(),
        rows: BTreeMap::from([
            ("0".into(), row("damaged", 'a')),
            ("1".into(), set_row("m", "/limit", json!(7), 'b')),
        ]),
        ..FleetSettings::default()
    };
    // The switch drops every value of the first fleet.
    let rows = FleetSettings {
        fleet_id: "second".into(),
        ..FleetSettings::default()
    };
    let entries = fleet_generations(&body, Some(&held), &rows).unwrap();
    let modules: Vec<_> = entries
        .iter()
        .flat_map(|entry| entry.tuples.iter().map(|tuple| tuple.module.clone()))
        .collect();
    assert_eq!(modules, ["m"]);
}

/// A schema with fleet-marked `limit` and a `folder` path setting, which is
/// marked too when `mark_path` is set: an earlier release accepted that mark,
/// this one refuses it, so the schema is damaged here.
fn path_declaration(mark_path: bool) -> ConfigDeclareRequest {
    let mut folder = json!({"type": "string", "description": "Folder", "default": "",
        "x-ck-kind": "path", "x-ck-path": "folder"});
    if mark_path {
        folder["x-ck-fleet"] = json!(true);
    }
    ConfigDeclareRequest::new(
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object", "unevaluatedProperties": false,
            "x-ck-layers": ["user"], "x-ck-apply": "live",
            "properties": {
                "limit": {"type": "integer", "description": "Limit", "default": 1, "x-ck-fleet": true},
                "cap": {"type": "integer", "description": "Cap", "default": 2},
                "folder": folder,
                // Data that happens to use the hint's name, which taking the
                // marks out must leave alone.
                "labels": {
                    "type": "object", "description": "Labels", "unevaluatedProperties": false,
                    "default": {"team": "a", "x-ck-fleet": "kept"},
                    "patternProperties": {".*": {"type": "string", "description": "Label", "x-ck-required": false}}
                }
            }
        }),
        "/config/module.jsonc",
        vec![],
    )
}

#[test]
fn fleet_switch_takes_an_earlier_fleet_s_values_out_of_a_damaged_module_as_a_healthy_one() {
    assert!(schema_of(&path_declaration(true)).is_err());
    let healthy_schema = schema_of(&path_declaration(false)).unwrap();
    let mut delivery = DeliverySnapshot::default();
    for (module, damaged) in [("healthy", false), ("damaged", true)] {
        delivery
            .declarations
            .insert(module.into(), path_declaration(damaged));
        // Both approved views carry the first fleet's value, merged as the
        // healthy schema merges it.
        let base = view(module, br#"{"cap": 5}"#);
        let fleet = json!({"limit": 7});
        let merged =
            layers::rebuild_user_view(module, &healthy_schema, &base, Some(&fleet)).unwrap();
        assert_eq!(merged.effective["limit"], 7);
        delivery.modules.insert(module.into(), merged);
    }
    let body = body_with(delivery);
    let held = FleetSettings {
        fleet_id: "first".into(),
        rows: BTreeMap::from([
            ("0".into(), set_row("damaged", "/limit", json!(7), 'a')),
            ("1".into(), set_row("healthy", "/limit", json!(7), 'b')),
        ]),
        ..FleetSettings::default()
    };
    let rows = FleetSettings {
        fleet_id: "second".into(),
        ..FleetSettings::default()
    };
    let entries = fleet_generations(&body, Some(&held), &rows).unwrap();
    let delivered = &entries.last().unwrap().delivery.as_ref().unwrap().modules;
    let (healthy, damaged) = (&delivered["healthy"], &delivered["damaged"]);
    assert_eq!(layers::view_document(damaged), None);
    assert_eq!(layers::view_document(healthy), None);
    assert_eq!(damaged.effective, healthy.effective);
    assert_eq!(damaged.sources, healthy.sources);
    assert_eq!(damaged.effective["limit"], 1);
    assert_eq!(
        damaged.effective["labels"],
        json!({"team": "a", "x-ck-fleet": "kept"})
    );
}

#[test]
fn fleet_status_names_a_damaged_schema_and_the_values_it_still_carries() {
    let mut delivery = union_delivery(br#"{}"#);
    delivery.declarations.insert(
        "damaged".into(),
        ConfigDeclareRequest::new(json!({"type": "nope"}), "/config/damaged.jsonc", vec![]),
    );
    // Its views still carry an earlier fleet's value, which no held row gives.
    let mut stale = view("damaged", br#"{}"#);
    stale
        .sources
        .insert("/limit".into(), subc_protocol::config::Layer::Fleet);
    delivery.modules.insert("damaged".into(), stale);
    let body = body_with(delivery);
    let modules = stamped_modules(&body, &Reserved::default());
    assert_eq!(modules.damaged.iter().collect::<Vec<_>>(), ["damaged"]);
    let waiting = FleetSettingRow {
        pointer: "/cap".into(),
        state: FleetRecordState::Waiting,
        reason: Some("guard_unavailable".into()),
        ..row("damaged", 'a')
    };
    let held = FleetSettings {
        fleet_id: "second".into(),
        rows: BTreeMap::from([("0".into(), waiting)]),
        ..FleetSettings::default()
    };
    let subjects = status_subjects(&body, &modules, Some(&held), Some("damaged"));
    let shown: Vec<_> = subjects
        .iter()
        .map(|subject| {
            (
                subject.pointer.as_str(),
                subject.record_id.as_str(),
                subject.state,
                subject.reason.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (
                "/limit",
                "",
                FleetRecordState::Applied,
                Some("schema_damaged")
            ),
            (
                "/cap",
                "a".repeat(32).as_str(),
                FleetRecordState::Waiting,
                Some("schema_damaged")
            ),
        ]
    );
}

#[test]
fn fleet_mark_stripping_visits_every_schema_position_and_no_value() {
    let mark = json!(true);
    let marked = |extra: serde_json::Value| {
        let mut schema = json!({"type": "string", "x-ck-fleet": mark});
        if let (Some(schema), Some(extra)) = (schema.as_object_mut(), extra.as_object()) {
            schema.extend(extra.clone());
        }
        schema
    };
    let mut schema = json!({
        "propertyNames": marked(json!({})),
        "contains": marked(json!({})),
        "additionalItems": marked(json!({})),
        "unevaluatedItems": marked(json!({})),
        "items": [marked(json!({})), marked(json!({}))],
        "dependencies": {"a": marked(json!({})), "b": ["a"]},
        "contentSchema": marked(json!({})),
        "prefixItems": [{"$ref": "#/components/x"}],
        "components": {"x": marked(json!({"$ref": "#/components/y"})), "y": marked(json!({}))},
        "unused": {"x-ck-fleet": true},
        "properties": {"p": marked(json!({"default": {"x-ck-fleet": "kept"}}))},
        "default": {"x-ck-fleet": "kept"},
        "const": {"x-ck-fleet": "kept"},
        "enum": [{"x-ck-fleet": "kept"}],
        "examples": [{"x-ck-fleet": "kept"}]
    });
    strip_marks(&mut schema);
    fn marks(value: &serde_json::Value, path: &str, found: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(object) => {
                for (key, child) in object {
                    let at = format!("{path}/{key}");
                    if key == "x-ck-fleet" && child == &json!(true) {
                        found.push(at.clone());
                    }
                    marks(child, &at, found);
                }
            }
            serde_json::Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    marks(child, &format!("{path}/{index}"), found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    marks(&schema, "", &mut found);
    // Every schema position and `$ref` target is stripped; a mark nothing
    // refers to stays (it is in no schema position).
    assert_eq!(found, ["/unused/x-ck-fleet"]);
    for pointer in [
        "/default/x-ck-fleet",
        "/const/x-ck-fleet",
        "/enum/0/x-ck-fleet",
        "/examples/0/x-ck-fleet",
        "/properties/p/default/x-ck-fleet",
    ] {
        assert_eq!(schema.pointer(pointer), Some(&json!("kept")), "{pointer}");
    }
    assert_eq!(schema["dependencies"]["b"], json!(["a"]));
}
