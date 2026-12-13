//! Fleet settings tests: record verification and the delivery decision.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use subc_config::{Layer, Schema};
use subc_protocol::fleet_settings::{FleetDeliverResult, FleetRecordState};

use super::decide::{decide, ModuleFacts, Modules};
use super::subject::FleetValue;
use super::test_support::{id, request, setting, TestDevice, MACHINE, NOW_MS};
use crate::config_store::FleetSettings;

fn schema() -> Schema {
    Schema::new(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "x-ck-layers": ["user"],
            "x-ck-apply": "live",
        "unevaluatedProperties": false,
        "properties": {
            "limit": {"type": "integer", "minimum": 0, "description": "Limit", "default": 5, "x-ck-fleet": true},
            "local": {"type": "integer", "description": "Local", "default": 1}
        }
    }))
    .unwrap()
}

fn modules(user: Option<Value>) -> Modules {
    let sources = match &user {
        Some(user) if user.get("limit").is_some() => {
            BTreeMap::from([("/limit".to_owned(), Layer::User)])
        }
        _ => BTreeMap::new(),
    };
    BTreeMap::from([(
        "spend".to_owned(),
        ModuleFacts {
            schema: schema(),
            user,
            sources,
        },
    )])
}

fn never(_: &str) -> bool {
    false
}

fn result(results: &[FleetDeliverResult], record: &str) -> (FleetRecordState, Option<String>) {
    let found = results
        .iter()
        .find(|result| result.record_id == record)
        .unwrap_or_else(|| panic!("{record} was not answered"));
    (found.state, found.reason.clone())
}

fn deliver(
    device: &TestDevice,
    removed: Option<u64>,
    records: Vec<subc_protocol::fleet_settings::FleetDeliverRecord>,
    held: Option<&FleetSettings>,
    modules: &Modules,
) -> super::decide::Decision {
    decide(
        &request(vec![device.row(1, removed)], records),
        held,
        MACHINE,
        NOW_MS,
        modules,
        &never,
    )
    .unwrap()
}

#[test]
fn fleet_deliver_applies_a_valid_setting_and_keeps_its_row() {
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Applied, None)
    );
    let row = decision.rows.rows.values().next().unwrap();
    assert_eq!((row.value.clone(), row.generation), (Some(json!(9)), 1));
}

#[test]
fn fleet_deliver_answers_superseded_for_a_stale_generation() {
    let device = TestDevice::new(1);
    let (first, first_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(1)),
        1,
        None,
        &id('a'),
    );
    let (second, second_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(2)),
        2,
        Some(&id('a')),
        &id('b'),
    );
    let held = deliver(
        &device,
        None,
        vec![device.sign(&second, &second_payload)],
        None,
        &modules(None),
    )
    .rows;
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&first, &first_payload)],
        Some(&held),
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Superseded, None)
    );
    assert_eq!(decision.rows, held);
}

#[test]
fn fleet_deliver_equal_generations_keep_the_greater_id() {
    let device = TestDevice::new(1);
    let (low, low_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(1)),
        1,
        None,
        &id('a'),
    );
    let (high, high_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(2)),
        1,
        None,
        &id('b'),
    );
    let decision = deliver(
        &device,
        None,
        vec![
            device.sign(&low, &low_payload),
            device.sign(&high, &high_payload),
        ],
        None,
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (
            FleetRecordState::Superseded,
            Some("generation_conflict".into())
        )
    );
    assert_eq!(
        result(&decision.results, &id('b')),
        (FleetRecordState::Applied, None)
    );
}

#[test]
fn fleet_deliver_refuses_a_removed_signer_and_waits_for_an_unknown_one() {
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let signed = device.sign(&record, &payload);
    // Removed after the record was issued and never registered again.
    let removed = deliver(
        &device,
        Some(NOW_MS),
        vec![signed.clone()],
        None,
        &modules(None),
    );
    assert_eq!(
        result(&removed.results, &id('a')),
        (FleetRecordState::Refused, Some("signer_removed".into()))
    );
    assert!(removed.rows.rows.is_empty());
    let other = TestDevice::new(2);
    let unknown = deliver(&other, None, vec![signed], None, &modules(None));
    assert_eq!(
        result(&unknown.results, &id('a')),
        (FleetRecordState::Waiting, Some("signer_unknown".into()))
    );
}

#[test]
fn fleet_deliver_held_record_keeps_its_state_after_its_signer_is_removed() {
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let signed = device.sign(&record, &payload);
    let held = deliver(&device, None, vec![signed.clone()], None, &modules(None)).rows;
    let again = deliver(
        &device,
        Some(NOW_MS),
        vec![signed],
        Some(&held),
        &modules(None),
    );
    assert_eq!(
        result(&again.results, &id('a')),
        (FleetRecordState::Applied, None)
    );
    assert_eq!(again.rows, held);
}

#[test]
fn fleet_deliver_refuses_an_unmarked_subject_and_a_reserved_module() {
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/local",
        &FleetValue::Set(json!(3)),
        1,
        None,
        &id('a'),
    );
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Refused, Some("not_fleet_setting".into()))
    );
    let (record, payload) = setting(
        "daemon",
        "/limit",
        &FleetValue::Set(json!(3)),
        1,
        None,
        &id('b'),
    );
    let reserved = decide(
        &request(
            vec![device.row(1, None)],
            vec![device.sign(&record, &payload)],
        ),
        None,
        MACHINE,
        NOW_MS,
        &modules(None),
        &|module| module == "daemon",
    )
    .unwrap();
    assert_eq!(
        result(&reserved.results, &id('b')),
        (FleetRecordState::Refused, Some("not_fleet_setting".into()))
    );
}

#[test]
fn fleet_deliver_refuses_an_invalid_value() {
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(-1)),
        1,
        None,
        &id('a'),
    );
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Refused, Some("value_invalid".into()))
    );
}

#[test]
fn fleet_deliver_keeps_a_setting_for_a_missing_module_waiting() {
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "absent",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let signed = device.sign(&record, &payload);
    let decision = deliver(&device, None, vec![signed.clone()], None, &modules(None));
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Waiting, Some("guard_unavailable".into()))
    );
    assert_eq!(decision.rows.rows.len(), 1);
    assert!(!decision.rows.rows.values().next().unwrap().applies());
    // Once the module is installed, the held record applies without new signatures.
    let mut installed = modules(None);
    let facts = installed.remove("spend").unwrap();
    installed.insert("absent".into(), facts);
    let later = deliver(
        &device,
        Some(NOW_MS),
        vec![signed],
        Some(&decision.rows),
        &installed,
    );
    assert_eq!(
        result(&later.results, &id('a')),
        (FleetRecordState::Applied, None)
    );
}

#[test]
fn fleet_deliver_reports_a_local_override() {
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(Some(json!({"limit": 2}))),
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::AppliedOverridden, None)
    );
}

#[test]
fn fleet_deliver_clear_applies_without_a_value() {
    let device = TestDevice::new(1);
    let (set, set_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let held = deliver(
        &device,
        None,
        vec![device.sign(&set, &set_payload)],
        None,
        &modules(None),
    )
    .rows;
    let (clear, clear_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Clear,
        2,
        Some(&id('a')),
        &id('b'),
    );
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&clear, &clear_payload)],
        Some(&held),
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('b')),
        (FleetRecordState::Applied, None)
    );
    let row = decision.rows.rows.values().next().unwrap();
    assert_eq!((row.value.clone(), row.record_id.clone()), (None, id('b')));
}

#[test]
fn fleet_deliver_a_new_fleet_drops_the_old_rows() {
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let mut held = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    )
    .rows;
    held.fleet_id = "earlier-fleet".into();
    let decision = deliver(&device, None, Vec::new(), Some(&held), &modules(None));
    assert!(decision.rows.rows.is_empty());
    assert_eq!(decision.rows.fleet_id, super::test_support::FLEET);
}

#[test]
fn fleet_deliver_refuses_a_mismatched_payload_and_a_bad_key_book() {
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let mut signed = device.sign(&record, &payload);
    let (_, other) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(8)),
        1,
        None,
        &id('a'),
    );
    signed.payload_b64url = {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(other)
    };
    let decision = deliver(&device, None, vec![signed.clone()], None, &modules(None));
    assert_eq!(
        result(&decision.results, &id('a')),
        (
            FleetRecordState::Refused,
            Some("payload_digest_mismatch".into())
        )
    );

    let mut row = device.row(1, None);
    row.fingerprint = "00".repeat(32);
    let error = decide(
        &request(vec![row], vec![signed]),
        None,
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
    )
    .err()
    .unwrap();
    assert_eq!(error.code, "invalid_control_body");

    let too_many = vec![device.sign(&record, &payload); 65];
    let error = decide(
        &request(vec![device.row(1, None)], too_many),
        None,
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
    )
    .err()
    .unwrap();
    assert_eq!(error.code, "invalid_control_body");
}

/// One `config.fleet_deliver` sample: the module request and the daemon's reply.
fn deliver_vector(
    name: &str,
    request: &subc_protocol::fleet_settings::FleetDeliverRequest,
    held: Option<&FleetSettings>,
    modules: &Modules,
) -> super::decide::Decision {
    let decision = decide(request, held, MACHINE, NOW_MS, modules, &never).unwrap();
    let mut body = serde_json::to_value(
        subc_protocol::session::ModuleControlRequestFromModule::FleetDeliver(request.clone()),
    )
    .unwrap();
    let reply = subc_protocol::fleet_settings::FleetDeliverResponse::new(decision.results.clone());
    if let Some(held) = held {
        body = json!({
            "held_records": held.rows.values().map(|row| &row.record_id).collect::<Vec<_>>(),
            "request": body,
        });
        let mut sample = body;
        sample["reply"] = serde_json::to_value(&reply).unwrap();
        super::test_support::vector(name, &sample);
    } else {
        super::test_support::vector(
            name,
            &json!({"request": body, "reply": serde_json::to_value(&reply).unwrap()}),
        );
    }
    decision
}

#[test]
fn fleet_deliver_vectors_match_the_samples() {
    let device = TestDevice::new(1);
    let removed_device = TestDevice::new(2);
    let devices = vec![device.row(1, None), removed_device.row(1, Some(NOW_MS))];
    let signed = |value: FleetValue, generation, supersedes: Option<&str>, digit| {
        let (record, payload) = setting(
            "spend",
            "/limit",
            &value,
            generation,
            supersedes,
            &id(digit),
        );
        device.sign(&record, &payload)
    };
    let request = |records| super::test_support::request(devices.clone(), records);

    let applied = deliver_vector(
        "fleet-deliver-applied.json",
        &request(vec![signed(FleetValue::Set(json!(9)), 1, None, 'a')]),
        None,
        &modules(None),
    );
    let second = decide(
        &request(vec![signed(
            FleetValue::Set(json!(10)),
            2,
            Some(&id('a')),
            'b',
        )]),
        Some(&applied.rows),
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
    )
    .unwrap();
    // A first-generation record arriving after the second one holds the subject.
    deliver_vector(
        "fleet-deliver-stale-generation.json",
        &request(vec![signed(FleetValue::Set(json!(8)), 1, None, '0')]),
        Some(&second.rows),
        &modules(None),
    );
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('b'),
    );
    deliver_vector(
        "fleet-deliver-removed-signer.json",
        &request(vec![removed_device.sign(&record, &payload)]),
        None,
        &modules(None),
    );
    let (record, payload) = setting(
        "spend",
        "/local",
        &FleetValue::Set(json!(3)),
        1,
        None,
        &id('c'),
    );
    deliver_vector(
        "fleet-deliver-unmarked-subject.json",
        &request(vec![device.sign(&record, &payload)]),
        None,
        &modules(None),
    );
    let (record, payload) = setting(
        "absent",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('d'),
    );
    deliver_vector(
        "fleet-deliver-module-missing.json",
        &request(vec![device.sign(&record, &payload)]),
        None,
        &modules(None),
    );
    deliver_vector(
        "fleet-deliver-overridden.json",
        &request(vec![signed(FleetValue::Set(json!(9)), 1, None, 'a')]),
        None,
        &modules(Some(json!({"limit": 2}))),
    );
    deliver_vector(
        "fleet-deliver-clear.json",
        &request(vec![signed(FleetValue::Clear, 2, Some(&id('a')), 'e')]),
        Some(&applied.rows),
        &modules(None),
    );
}

#[test]
fn fleet_plan_vector_matches_the_sample() {
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let held = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    )
    .rows;
    let plan = super::plan::plan(
        super::plan::PlannedSetting {
            fleet_id: super::test_support::FLEET,
            machine_id: MACHINE,
            module: "spend",
            pointer: "/limit",
            value: FleetValue::Set(json!(12)),
            issued_at_ms: NOW_MS,
            id: id('f'),
        },
        Some(&held),
    )
    .unwrap();
    assert_eq!(plan.record["generation"], 2);
    assert_eq!(plan.record["supersedes"], json!(id('a')));
    // The signed plan is accepted as the next generation.
    let next = deliver(
        &device,
        None,
        vec![device.sign_plan(&plan)],
        Some(&held),
        &modules(None),
    );
    assert_eq!(
        result(&next.results, &id('f')),
        (FleetRecordState::Applied, None)
    );
    super::test_support::vector(
        "fleet-plan.json",
        &json!({
            "request": {
                "op": "config.plan",
                "base_generations": {"spend": 3},
                "edits": [{"module_id": "spend", "layer": "fleet", "path": "/limit", "set": 12}]
            },
            "reply": subc_control::config::ConfigControlResponse::FleetPlan(plan),
        }),
    );
}

#[test]
fn fleet_recheck_moves_only_the_named_modules_rows() {
    let device = TestDevice::new(1);
    let (absent, absent_payload) = setting(
        "absent",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let (other, other_payload) = setting(
        "other",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('b'),
    );
    let held = deliver(
        &device,
        None,
        vec![
            device.sign(&absent, &absent_payload),
            device.sign(&other, &other_payload),
        ],
        None,
        &modules(None),
    )
    .rows;
    let mut installed = modules(None);
    let facts = installed.remove("spend").unwrap();
    installed.insert("absent".into(), facts);
    let rechecked = super::decide::recheck_module(&held, "absent", &installed, &never);
    let state = |module: &str| {
        let row = rechecked
            .rows
            .values()
            .find(|row| row.module_id == module)
            .unwrap();
        (row.state, row.reason.clone())
    };
    assert_eq!(state("absent"), (FleetRecordState::Applied, None));
    assert_eq!(
        state("other"),
        (FleetRecordState::Waiting, Some("guard_unavailable".into()))
    );
    // Nothing to learn: the same facts leave the rows as they are.
    assert_eq!(
        super::decide::recheck_module(&rechecked, "absent", &installed, &never),
        rechecked
    );
}
