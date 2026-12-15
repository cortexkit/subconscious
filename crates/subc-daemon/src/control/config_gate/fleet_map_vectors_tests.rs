use super::{call, edit_plan_handler, normalize_capture, normalized_view};
use crate::config_gate::fleet::{subject::FleetValue, test_support};
use crate::control::ControlHandler;
use crate::router::RouteCtx;
use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use subc_config::{ApplyKind, FieldChange, Layer, RecordedValue};
use subc_protocol::{config::ConfigReviewReply, fleet_settings::FleetRecordState};

const GROUP: &str = "/spend_limits";
const PROJECT: &str = "/spend_limits/project";
const AMOUNT: &str = "/spend_limits/project/team/amount";
const PERIOD: &str = "/spend_limits/project/team/period";
const MEDIA: &str = "/spend_limits/media";
const RECORD_IDS: std::ops::RangeInclusive<char> = '1'..='8';

fn shared_map() -> Value {
    json!({"team": {"amount": 10, "period": "week"}})
}

fn local_map() -> Value {
    json!({"team": {"amount": 4, "period": "day"}})
}

fn shared_units() -> [(&'static str, Value); 8] {
    [
        ("overall", json!(100)),
        ("alfonso_default", json!(20)),
        ("alfonso", json!({"a1": {"amount": 30, "period": "week"}})),
        ("project", shared_map()),
        ("sign_in", json!({"s1": {"amount": 40, "period": "week"}})),
        ("at_limit", json!("ask")),
        ("when_unreachable", json!("stop")),
        ("media", json!(["images"])),
    ]
}

fn spend_properties() -> Value {
    let map = |description| {
        json!({
            "type": "object", "description": description, "x-ck-fleet": true,
            "default": {}, "unevaluatedProperties": false,
            "patternProperties": {"^[a-z0-9]+$": {
                "type": "object", "description": "Limit", "unevaluatedProperties": false,
                "required": ["amount", "period"],
                "properties": {
                    "amount": {"type": "integer", "description": "Amount", "x-ck-required": true},
                    "period": {"type": "string", "description": "Period", "x-ck-required": true}
                }
            }}
        })
    };
    let leaf = |kind, description, default: Value| {
        json!({
            "type": kind, "description": description, "default": default, "x-ck-fleet": true
        })
    };
    json!({"spend_limits": {
        "type": "object", "description": "Spend limits", "unevaluatedProperties": false,
        "properties": {
            "overall": leaf("integer", "Overall limit", json!(50)),
            "alfonso_default": leaf("integer", "Default limit", json!(10)),
            "alfonso": map("Limits by group"),
            "project": map("Limits by project"),
            "sign_in": map("Limits by sign-in"),
            "at_limit": leaf("string", "At the limit", json!("refuse")),
            "when_unreachable": leaf("string", "When unreachable", json!("continue")),
            "media": {"type": "array", "description": "Media", "x-ck-fleet": true,
                "x-ck-kind": "json", "x-ck-required": false, "items": {"type": "string"}}
        }
    }})
}

fn deliver_shared_map(handler: &ControlHandler) {
    let device = test_support::TestDevice::new(1);
    let records = shared_units()
        .into_iter()
        .zip(RECORD_IDS)
        .map(|((key, value), id)| {
            let (record, payload) = test_support::setting(
                "demo",
                &format!("{GROUP}/{key}"),
                &FleetValue::Set(value),
                1,
                None,
                &test_support::id(id),
            );
            device.sign(&record, &payload)
        })
        .collect();
    let delivery = handler
        .config_runtime
        .as_ref()
        .unwrap()
        .fleet_deliver(
            Some(test_support::MACHINE),
            test_support::request(vec![device.row(1, None)], records),
        )
        .unwrap();
    assert_eq!(delivery.results.len(), shared_units().len());
    assert!(
        delivery.results.iter().all(|result| matches!(
            result.state,
            FleetRecordState::Applied | FleetRecordState::AppliedOverridden
        )),
        "{delivery:?}"
    );
}

fn change(path: &str, old: Value, new: Value, old_source: Layer, new_source: Layer) -> FieldChange {
    let mut field = FieldChange::new(
        "demo",
        path,
        RecordedValue::new(old),
        RecordedValue::new(new),
        ApplyKind::Live,
    );
    field.old_source = old_source;
    field.new_source = new_source;
    field
}

struct MapCase {
    name: &'static str,
    path: &'static str,
    action: Value,
    changes: Vec<FieldChange>,
    user: Value,
}

async fn map_replies(
    handler: &mut ControlHandler,
    ctx: &RouteCtx,
    root: &std::path::Path,
    case: MapCase,
) -> [(String, Value); 4] {
    handler.config_review_test_reply = Some(ConfigReviewReply::new(case.changes, vec![]));
    let mut edit = json!({"module_id": "demo", "layer": "user", "path": case.path});
    edit.as_object_mut()
        .unwrap()
        .extend(case.action.as_object().unwrap().clone());
    let plan_request =
        json!({"op": "config.plan", "base_generations": {"demo": 0}, "edits": [edit]});
    let mut plan = call(handler, ctx, plan_request.clone()).await;
    assert!(
        plan["view"].get("refusals").is_none(),
        "{}: {plan}",
        case.name
    );
    let bindings = plan["view"]["plan"]["changeset"]["apply_plan"]["fleet_records"]
        .as_array()
        .unwrap();
    if case.path == GROUP {
        assert_eq!(bindings.len(), shared_units().len());
    } else {
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["pointer"], case.path);
    }
    let applied = call(
        handler,
        ctx,
        json!({"op": "config.apply", "digest": plan["view"]["digest"]}),
    )
    .await;
    assert_eq!(applied["generation"], 0);
    let user_file = std::fs::read_to_string(root.join("cortexkit/demo.jsonc")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&user_file).unwrap(),
        case.user,
        "{}",
        case.name
    );
    let root = root.to_str().unwrap();
    plan["view"] = json!(normalized_view(
        serde_json::from_value(plan["view"].clone()).unwrap(),
        root,
    ));

    let show_request = json!({"op": "config.show", "module_id": "demo"});
    let show = call(handler, ctx, show_request.clone()).await;
    let (effective, sources) = expected_view(&case.user);
    assert_eq!(show["effective"], effective, "{}", case.name);
    assert_eq!(show["sources"], json!(sources), "{}", case.name);

    let through_request = json!({"op": "config.show", "module_id": "demo", "through": "fleet"});
    let through = call(handler, ctx, through_request.clone()).await;
    let (effective, fleet_sources) = expected_view(&json!({}));
    assert_eq!(through["effective"], effective);
    assert_eq!(through["sources"], json!(fleet_sources));

    let status_request = json!({"op": "config.fleet_status", "module_id": "demo"});
    let status = call(handler, ctx, status_request.clone()).await;
    let subjects = status["subjects"].as_array().unwrap();
    assert_eq!(subjects.len(), shared_units().len());
    for ((key, _), id) in shared_units().into_iter().zip(RECORD_IDS) {
        let pointer = format!("{GROUP}/{key}");
        let subject = subjects
            .iter()
            .find(|row| row["pointer"] == pointer)
            .unwrap();
        let overridden: Vec<_> = sources
            .iter()
            .filter_map(|(path, &layer)| {
                (layer == "user" && (path == &pointer || path.starts_with(&format!("{pointer}/"))))
                    .then_some(path)
            })
            .collect();
        assert_eq!(subject["record_id"], test_support::id(id));
        assert_eq!(
            subject["overridden"],
            json!(overridden),
            "{}: {pointer}",
            case.name
        );
        assert_eq!(
            subject["state"],
            if overridden.is_empty() {
                "applied"
            } else {
                "applied_overridden"
            }
        );
    }

    [
        (
            "plan",
            json!({"request": plan_request, "reply": plan, "user_file_after_apply": user_file}),
        ),
        ("show", json!({"request": show_request, "reply": show})),
        (
            "show-through-fleet",
            json!({"request": through_request, "reply": through}),
        ),
        (
            "status",
            json!({"request": status_request, "reply": status}),
        ),
    ]
    .map(|(op, sample)| {
        (
            format!("fleet-map-{}-{op}.json", case.name),
            normalize_capture(sample, root, false),
        )
    })
}

fn expected_view(user: &Value) -> (Value, std::collections::BTreeMap<String, &'static str>) {
    let mut sources = std::collections::BTreeMap::new();
    let mut effective = json!({"spend_limits": {}});
    for (key, fleet) in shared_units() {
        let pointer = format!("{GROUP}/{key}");
        let (value, layer) = user
            .pointer(&pointer)
            .map_or((&fleet, "fleet"), |local| (local, "user"));
        // The only nonempty objects in these units are maps of two-member entries.
        match value.as_object() {
            Some(entries) if !entries.is_empty() => {
                for entry in entries.keys() {
                    for member in ["amount", "period"] {
                        sources.insert(format!("{pointer}/{entry}/{member}"), layer);
                    }
                }
            }
            _ => {
                sources.insert(pointer, layer);
            }
        }
        effective["spend_limits"][key] = value.clone();
    }
    (effective, sources)
}

#[tokio::test]
async fn config_fleet_map_override_vectors_match_real_handler_bytes() {
    let root = ScratchDir::new("fleet-map-vectors");
    let local = json!({"spend_limits": {"project": local_map()}});
    let cleared = json!({"spend_limits": {"project": {}}});
    let empty_group = json!({"spend_limits": {}});
    let (mut handler, ctx, _rx) = edit_plan_handler(
        &root,
        &serde_json::to_vec(&local).unwrap(),
        spend_properties(),
    );
    deliver_shared_map(&handler);

    let cases = [
        MapCase {
            name: "a-absent",
            path: GROUP,
            action: json!({"remove": true}),
            changes: vec![
                change(AMOUNT, json!(4), json!(10), Layer::User, Layer::Fleet),
                change(
                    PERIOD,
                    json!("day"),
                    json!("week"),
                    Layer::User,
                    Layer::Fleet,
                ),
            ],
            user: json!({}),
        },
        MapCase {
            name: "f-empty-parent",
            path: GROUP,
            action: json!({"set": {}}),
            changes: vec![],
            user: empty_group.clone(),
        },
        MapCase {
            name: "b-populated",
            path: PROJECT,
            action: json!({"set": local_map()}),
            changes: vec![
                change(AMOUNT, json!(10), json!(4), Layer::Fleet, Layer::User),
                change(
                    PERIOD,
                    json!("week"),
                    json!("day"),
                    Layer::Fleet,
                    Layer::User,
                ),
            ],
            user: local.clone(),
        },
        MapCase {
            name: "c-clear-project",
            path: PROJECT,
            action: json!({"set": {}}),
            changes: clear_project_fields(),
            user: cleared,
        },
        MapCase {
            name: "e-use-shared",
            path: PROJECT,
            action: json!({"remove": true}),
            changes: vec![
                change(
                    PROJECT,
                    json!({}),
                    shared_map(),
                    Layer::Default,
                    Layer::Fleet,
                ),
                change(AMOUNT, Value::Null, json!(10), Layer::Default, Layer::Fleet),
                change(
                    PERIOD,
                    Value::Null,
                    json!("week"),
                    Layer::Default,
                    Layer::Fleet,
                ),
            ],
            user: empty_group,
        },
        MapCase {
            name: "g-empty-media",
            path: MEDIA,
            action: json!({"set": []}),
            changes: vec![change(
                MEDIA,
                json!(["images"]),
                json!([]),
                Layer::Fleet,
                Layer::User,
            )],
            user: json!({"spend_limits": {"media": []}}),
        },
    ];
    let mut samples = Vec::new();
    for case in cases {
        samples.extend(Box::pin(map_replies(&mut handler, &ctx, &root, case)).await);
    }

    let sibling_root = ScratchDir::new("fleet-map-vectors-sibling");
    let mut user = local;
    user["spend_limits"]["alfonso"] = json!({"a1": {"amount": 6, "period": "day"}});
    let (mut handler, ctx, _rx) = edit_plan_handler(
        &sibling_root,
        &serde_json::to_vec(&user).unwrap(),
        spend_properties(),
    );
    deliver_shared_map(&handler);
    user["spend_limits"]["project"] = json!({});
    let case = MapCase {
        name: "d-clear-with-sibling",
        path: PROJECT,
        action: json!({"set": {}}),
        changes: clear_project_fields(),
        user,
    };
    samples.extend(Box::pin(map_replies(&mut handler, &ctx, &sibling_root, case)).await);

    for (name, sample) in samples {
        test_support::vector(&name, &sample);
    }
}

fn clear_project_fields() -> Vec<FieldChange> {
    vec![
        change(PROJECT, local_map(), json!({}), Layer::User, Layer::Default),
        change(AMOUNT, json!(4), Value::Null, Layer::User, Layer::Default),
        change(
            PERIOD,
            json!("day"),
            Value::Null,
            Layer::User,
            Layer::Default,
        ),
    ]
}
