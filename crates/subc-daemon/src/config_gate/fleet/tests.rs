//! Fleet settings tests: record verification and the delivery decision.

use std::collections::BTreeMap;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};
use subc_config::{Layer, Schema};
use subc_protocol::fleet_settings::{FleetDeliverResult, FleetRecordState};

use super::decide::{ModuleFacts, Modules};
use super::records::record_digest;
use super::subject::FleetValue;
use super::test_support::{id, request, setting, TestDevice, MACHINE, NOW_MS};
use crate::config_store::FleetSettings;

/// [`super::decide::decide`] with nothing frozen.
fn decide(
    request: &subc_protocol::fleet_settings::FleetDeliverRequest,
    held: Option<&FleetSettings>,
    machine_id: &str,
    now_ms: u64,
    modules: &Modules,
    reserved: &dyn Fn(&str) -> bool,
) -> Result<super::decide::Decision, crate::config_gate::GateError> {
    super::decide::decide(
        request,
        held,
        machine_id,
        now_ms,
        modules,
        reserved,
        &std::collections::BTreeSet::new(),
    )
}

/// [`super::decide::recheck_module`] with nothing frozen.
fn recheck_module(
    held: &FleetSettings,
    module: &str,
    modules: &Modules,
    reserved: &dyn Fn(&str) -> bool,
) -> FleetSettings {
    recheck_frozen(
        held,
        module,
        modules,
        reserved,
        &std::collections::BTreeSet::new(),
    )
}

/// The rows after [`super::decide::recheck_module`], changed or not.
fn recheck_frozen(
    held: &FleetSettings,
    module: &str,
    modules: &Modules,
    reserved: &dyn Fn(&str) -> bool,
    frozen: &std::collections::BTreeSet<String>,
) -> FleetSettings {
    super::decide::recheck_module(held, module, modules, reserved, frozen, &mut false)
        .unwrap_or_else(|| held.clone())
}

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
    Modules::from(BTreeMap::from([(
        "spend".to_owned(),
        ModuleFacts {
            schema: schema(),
            user,
        },
    )]))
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

/// As many settings as one signature may cover, the longest containers that a device sends.
#[test]
fn fleet_deliver_applies_settings_that_one_signature_covers() {
    let device = TestDevice::new(1);
    let one = |number: usize| {
        let record_id = format!("{number:032x}");
        let value = FleetValue::Set(json!(number % 10));
        setting("spend", "/limit", &value, 1, None, &record_id)
    };
    let settings: Vec<_> = (1..=cortexkit_fleet_records::MAX_DIGESTS)
        .map(one)
        .collect();
    let together = device.sign_together(&settings);
    let decision = deliver(
        &device,
        None,
        vec![together[8].clone()],
        None,
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &settings[8].0.id),
        (FleetRecordState::Applied, None)
    );
    let row = decision.rows.rows.values().next().unwrap();
    assert_eq!(row.value, Some(json!(9)));

    let refused = |edit: &dyn Fn(&mut Value)| {
        let mut delivered = together[8].clone();
        let bytes = URL_SAFE_NO_PAD.decode(&delivered.container_b64url).unwrap();
        let mut container: Value = serde_json::from_slice(&bytes).unwrap();
        edit(&mut container);
        delivered.container_b64url = URL_SAFE_NO_PAD.encode(container.to_string());
        let decision = deliver(&device, None, vec![delivered], None, &modules(None));
        result(&decision.results, &settings[8].0.id)
    };
    // A signature over other settings doesn't cover this one, and a list that isn't one
    // is no single signature either.
    let own = format!("{:x}", record_digest(&settings[8].0).ok().unwrap());
    let without = |container: &mut Value| {
        let digests = container["digests"].as_array_mut().unwrap();
        digests.retain(|digest| *digest != own);
    };
    assert_eq!(
        refused(&without),
        (FleetRecordState::Refused, Some("signature_invalid".into()))
    );
    assert_eq!(
        refused(&|container| container["digests"] = Value::Null),
        (FleetRecordState::Refused, Some("record_invalid".into()))
    );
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
    assert_eq!(again.rows.rows, held.rows);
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
    // Once the module is installed, the held record applies, verified again
    // with the device keys of that delivery.
    let mut installed = modules(None);
    let facts = installed.facts.remove("spend").unwrap();
    installed.facts.insert("absent".into(), facts);
    let later = deliver(
        &device,
        None,
        vec![signed.clone()],
        Some(&decision.rows),
        &installed,
    );
    assert_eq!(
        result(&later.results, &id('a')),
        (FleetRecordState::Applied, None)
    );
    // Had its device been removed meanwhile, it would never apply.
    let removed = deliver(
        &device,
        Some(NOW_MS),
        vec![signed],
        Some(&decision.rows),
        &installed,
    );
    assert_eq!(
        result(&removed.results, &id('a')),
        (FleetRecordState::Refused, Some("signer_removed".into()))
    );
    assert!(removed.rows.rows.is_empty());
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
    let facts = installed.facts.remove("spend").unwrap();
    installed.facts.insert("absent".into(), facts);
    let rechecked = recheck_module(&held, "absent", &installed, &never);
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
        recheck_module(&rechecked, "absent", &installed, &never),
        rechecked
    );
}

/// The `spend` module with `/limit` capped at `maximum`.
fn capped(maximum: i64) -> Modules {
    let mut modules = modules(None);
    let mut schema = schema().normalized().clone();
    schema["properties"]["limit"]["maximum"] = json!(maximum);
    modules.facts.get_mut("spend").unwrap().schema = Schema::new(schema).unwrap();
    modules
}

#[test]
fn fleet_deliver_refused_redelivery_of_a_held_record_stops_applying() {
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
    // The module's schema now caps the value below the held one.
    let again = deliver(&device, None, vec![signed], Some(&held), &capped(5));
    assert_eq!(
        result(&again.results, &id('a')),
        (FleetRecordState::Refused, Some("value_invalid".into()))
    );
    let row = again.rows.rows.values().next().unwrap();
    assert_eq!(
        (row.state, row.record_id.clone()),
        (FleetRecordState::Refused, id('a'))
    );
    assert!(!row.applies());
}

#[test]
fn fleet_deliver_a_refused_newer_record_keeps_an_older_one_from_coming_back() {
    let device = TestDevice::new(1);
    let (first, first_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(10)),
        1,
        None,
        &id('a'),
    );
    let (second, second_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(50)),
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
    // With a cap of 20 the newer value is refused; the older one must not return.
    let decision = deliver(
        &device,
        None,
        vec![
            device.sign(&first, &first_payload),
            device.sign(&second, &second_payload),
        ],
        Some(&held),
        &capped(20),
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Superseded, None)
    );
    assert_eq!(
        result(&decision.results, &id('b')),
        (FleetRecordState::Refused, Some("value_invalid".into()))
    );
    let row = decision.rows.rows.values().next().unwrap();
    assert_eq!((row.record_id.clone(), row.generation), (id('b'), 2));
    assert_eq!(row.state, FleetRecordState::Refused);
}

#[test]
fn fleet_deliver_caps_payload_size_and_held_rows() {
    use base64::Engine as _;
    let device = TestDevice::new(1);
    let big = FleetValue::Set(json!("x".repeat(super::decide::MAX_PAYLOAD_BYTES)));
    let (record, payload) = setting("spend", "/limit", &big, 1, None, &id('a'));
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Refused, Some("payload_too_large".into()))
    );
    assert!(decision.rows.rows.is_empty());

    // A full fleet makes room for a subject whose value applies by dropping
    // the oldest row that doesn't apply; a subject that wouldn't apply is
    // refused instead.
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('b'),
    );
    let template = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    )
    .rows
    .rows
    .into_values()
    .next()
    .unwrap();
    let mut full = FleetSettings {
        fleet_id: super::test_support::FLEET.into(),
        rows: BTreeMap::new(),
        ..FleetSettings::default()
    };
    for index in 0..super::decide::MAX_HELD_ROWS {
        let mut row = template.clone();
        row.module_id = format!("absent-{index}");
        row.container_b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}");
        row.received_at_ms = 10 + index as u64;
        // Rows of modules not installed here wait.
        row.state = FleetRecordState::Waiting;
        row.reason = Some("guard_unavailable".into());
        full.rows.insert(format!("{index:032x}"), row);
    }
    let (waiting, waiting_payload) = setting(
        "elsewhere",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('c'),
    );
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&waiting, &waiting_payload)],
        Some(&full),
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('c')),
        (FleetRecordState::Refused, Some("fleet_rows_full".into()))
    );
    assert_eq!(decision.rows.rows.len(), super::decide::MAX_HELD_ROWS);
    assert!(decision
        .rows
        .rows
        .values()
        .all(|row| row.module_id != "elsewhere"));

    let decision = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        Some(&full),
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('b')),
        (FleetRecordState::Applied, None)
    );
    assert_eq!(decision.rows.rows.len(), super::decide::MAX_HELD_ROWS);
    assert!(!decision.rows.rows.contains_key(&format!("{:032x}", 0)));
    // The evicted row leaves a tombstone.
    assert!(decision
        .rows
        .tombstone(super::test_support::FLEET, &format!("{:032x}", 0))
        .is_some());
    assert!(decision.rows.rows.contains_key(&format!("{:032x}", 1)));
}

#[test]
fn fleet_deliver_caps_rows_per_module() {
    use base64::Engine as _;
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "absent",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let template = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    )
    .rows
    .rows
    .into_values()
    .next()
    .unwrap();
    let mut held = FleetSettings {
        fleet_id: super::test_support::FLEET.into(),
        rows: BTreeMap::new(),
        ..FleetSettings::default()
    };
    for index in 0..super::decide::MAX_MODULE_ROWS {
        let mut row = template.clone();
        row.pointer = format!("/setting{index}");
        row.container_b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}");
        held.rows.insert(format!("{index:032x}"), row);
    }
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        Some(&held),
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Refused, Some("fleet_rows_full".into()))
    );
    assert_eq!(decision.rows.rows.len(), super::decide::MAX_MODULE_ROWS);
}

#[test]
fn fleet_deliver_refuses_an_oversized_container() {
    use base64::Engine as _;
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
    // Whitespace keeps the container valid JSON and the signature intact.
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let mut container = engine.decode(&signed.container_b64url).unwrap();
    container.extend(std::iter::repeat_n(
        b' ',
        super::decide::MAX_CONTAINER_B64URL_BYTES,
    ));
    signed.container_b64url = engine.encode(container);
    let decision = deliver(&device, None, vec![signed], None, &modules(None));
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Refused, Some("record_too_large".into()))
    );
    assert!(decision.rows.rows.is_empty());
}

#[test]
fn fleet_deliver_refuses_a_generation_far_past_the_held_one() {
    let device = TestDevice::new(1);
    let far = super::decide::MAX_GENERATION_STEP + 1;
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        far,
        Some(&id('a')),
        &id('b'),
    );
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('b')),
        (
            FleetRecordState::Refused,
            Some("generation_out_of_range".into())
        )
    );
    assert!(decision.rows.rows.is_empty());
    // Just inside the bound is accepted.
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        far - 1,
        Some(&id('a')),
        &id('c'),
    );
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('c')),
        (FleetRecordState::Applied, None)
    );
}

#[test]
fn fleet_deliver_validates_the_fleet_id_even_without_records() {
    for fleet_id in ["", "has space", &"f".repeat(129)] {
        let mut request = request(Vec::new(), Vec::new());
        request.fleet_id = fleet_id.to_owned();
        let error = decide(&request, None, MACHINE, NOW_MS, &modules(None), &never)
            .err()
            .unwrap();
        assert_eq!(error.code, "invalid_control_body", "{fleet_id:?}");
    }
}

#[test]
fn fleet_deliver_payload_with_duplicate_keys_is_not_canonical() {
    use base64::Engine as _;
    use sha2::Digest as _;
    let device = TestDevice::new(1);
    let payload = br#"{"set":1,"set":2}"#.to_vec();
    let (mut record, _) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(2)),
        1,
        None,
        &id('a'),
    );
    record.value_digest = format!("{:x}", sha2::Sha256::digest(&payload));
    let mut signed = device.sign(&record, &payload);
    signed.payload_b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&payload);
    let decision = deliver(&device, None, vec![signed], None, &modules(None));
    assert_eq!(
        result(&decision.results, &id('a')),
        (
            FleetRecordState::Refused,
            Some("payload_not_canonical".into())
        )
    );
}

/// A module with a fleet-marked union `choice` (variants `a` and `b`) and a
/// fleet-marked `limit`, with this computer's user settings `user`.
fn union_modules(user: Option<Value>) -> Modules {
    let branch = |tag: &str, member: &str| {
        json!({
            "type": "object", "unevaluatedProperties": false, "required": ["kind"],
            "properties": {
                "kind": {"type": "string", "const": tag, "description": "Kind", "default": tag},
                member: {"type": "integer", "description": "Member", "default": 1}
            }
        })
    };
    let schema = Schema::new(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object", "unevaluatedProperties": false,
        "x-ck-layers": ["user", "workspace", "project"], "x-ck-apply": "live",
        "properties": {
            "choice": {
                "description": "Choice", "x-ck-fleet": true,
                "oneOf": [branch("a", "left"), branch("b", "right")],
                "default": {"kind": "a", "left": 1}
            },
            "limit": {"type": "integer", "description": "Limit", "default": 5, "x-ck-fleet": true}
        }
    }))
    .unwrap();
    Modules::from(BTreeMap::from([(
        "spend".to_owned(),
        ModuleFacts { schema, user },
    )]))
}

/// Held rows for `spend`: `choice` set to variant `b` and `limit` set to 9,
/// both applying.
fn union_held(device: &TestDevice) -> FleetSettings {
    let (choice, choice_payload) = setting(
        "spend",
        "/choice",
        &FleetValue::Set(json!({"kind": "b", "right": 2})),
        1,
        None,
        &id('a'),
    );
    let (limit, limit_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('b'),
    );
    let held = deliver(
        device,
        None,
        vec![
            device.sign(&choice, &choice_payload),
            device.sign(&limit, &limit_payload),
        ],
        None,
        &union_modules(None),
    )
    .rows;
    assert!(held.rows.values().all(|row| row.applies()));
    held
}

fn held_state(rows: &FleetSettings, pointer: &str) -> (FleetRecordState, Option<String>) {
    let row = rows
        .rows
        .values()
        .find(|row| row.pointer == pointer)
        .unwrap();
    (row.state, row.reason.clone())
}

#[test]
fn fleet_deliver_keeps_an_undecodable_held_row_that_ranks_higher() {
    use base64::Engine as _;
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        5,
        Some(&id('f')),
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
    // A container this release can no longer decode.
    for row in held.rows.values_mut() {
        row.container_b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}");
    }
    let (older, older_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(3)),
        2,
        Some(&id('e')),
        &id('b'),
    );
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&older, &older_payload)],
        Some(&held),
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('b')),
        (FleetRecordState::Superseded, None)
    );
    let row = decision.rows.rows.values().next().unwrap();
    assert_eq!((row.record_id.clone(), row.generation), (id('a'), 5));
}

#[test]
fn fleet_deliver_accepts_a_value_when_this_computer_supplies_a_required_field() {
    let schema = Schema::new(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object", "unevaluatedProperties": false,
        "x-ck-layers": ["user"], "x-ck-apply": "live",
        "properties": {
            "limit": {"type": "integer", "description": "Limit", "default": 5, "x-ck-fleet": true},
            "needed": {"type": "integer", "description": "Needed", "x-ck-required": true}
        }
    }))
    .unwrap();
    let modules = Modules::from(BTreeMap::from([(
        "spend".to_owned(),
        ModuleFacts {
            schema,
            user: Some(json!({"needed": 3})),
        },
    )]));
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
        &modules,
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Applied, None)
    );
}

#[test]
fn fleet_recheck_drops_the_rows_of_a_module_that_became_reserved() {
    let device = TestDevice::new(1);
    let held = union_held(&device);
    let rows = recheck_module(&held, "spend", &union_modules(None), &|module| {
        module == "spend"
    });
    assert!(rows.rows.is_empty());
    // Each dropped row leaves a tombstone at its rank.
    for (key, row) in &held.rows {
        let tomb = rows.tombstone(super::test_support::FLEET, key).unwrap();
        assert_eq!((tomb.generation, tomb.record_id.as_str()), row.rank());
    }
}

/// Every answer given to records with id `record`.
fn answer_at(
    decision: &super::decide::Decision,
    record: &str,
) -> Vec<(FleetRecordState, Option<String>)> {
    decision
        .results
        .iter()
        .filter(|result| result.record_id == record)
        .map(|result| (result.state, result.reason.clone()))
        .collect()
}

#[test]
fn fleet_deliver_a_newer_variant_never_meets_the_user_s_partial_edit() {
    // One-unit rule: the user's copy of the fleet's variant `b` with an edit
    // makes the setting theirs. A newer record choosing variant `a` is valid
    // on its own and is kept; it can't make the user's copy invalid, because
    // the two are never merged.
    let device = TestDevice::new(1);
    let held = union_held(&device);
    let (newer, payload) = setting(
        "spend",
        "/choice",
        &FleetValue::Set(json!({"kind": "a", "left": 3})),
        2,
        Some(&id('a')),
        &id('c'),
    );
    let modules = union_modules(Some(json!({"choice": {"kind": "b", "right": 5}})));
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&newer, &payload)],
        Some(&held),
        &modules,
    );
    assert_eq!(
        result(&decision.results, &id('c')),
        (FleetRecordState::AppliedOverridden, None)
    );
    assert_eq!(
        held_state(&decision.rows, "/choice"),
        (FleetRecordState::Applied, None)
    );
    // The module's user tuple still reviews: the fleet value is left out.
    let fleet = super::layers::module_document(
        Some(&decision.rows),
        "spend",
        &modules.facts["spend"].schema,
    );
    let facts = &modules.facts["spend"];
    let reviewed = facts
        .schema
        .review_tuple(
            &[
                subc_config::LayerValue::new(Layer::Fleet, fleet.unwrap()),
                subc_config::LayerValue::new(Layer::User, facts.user.clone().unwrap()),
            ],
            &subc_config::ValidationContext::new("spend", None),
        )
        .unwrap();
    assert_eq!(
        reviewed.effective["choice"],
        json!({"kind": "b", "right": 5})
    );
}

#[test]
fn fleet_deliver_answers_come_from_the_final_rows() {
    let device = TestDevice::new(1);
    let held = union_held(&device);
    let (choice, choice_payload) = setting(
        "spend",
        "/choice",
        &FleetValue::Set(json!({"kind": "b", "right": 2})),
        1,
        None,
        &id('a'),
    );
    let (clear, clear_payload) = setting(
        "spend",
        "/choice",
        &FleetValue::Clear,
        2,
        Some(&id('a')),
        &id('c'),
    );
    // The held record delivered again next to a newer clear: the clear is
    // kept whatever this computer's own settings are, and the held record is
    // answered superseded.
    let decision = deliver(
        &device,
        None,
        vec![
            device.sign(&choice, &choice_payload),
            device.sign(&clear, &clear_payload),
        ],
        Some(&held),
        &union_modules(Some(json!({"choice": {"kind": "b", "right": 5}}))),
    );
    assert_eq!(
        answer_at(&decision, &id('a')),
        [(FleetRecordState::Superseded, None)]
    );
    assert_eq!(
        answer_at(&decision, &id('c')),
        [(FleetRecordState::Applied, None)]
    );
}

/// A row held for `module` at `pointer`, as stored, with value `value`.
fn stored_row(
    module: &str,
    pointer: &str,
    value: Value,
    state: FleetRecordState,
    at: u64,
) -> crate::config_store::FleetSettingRow {
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    crate::config_store::FleetSettingRow {
        module_id: module.into(),
        pointer: pointer.into(),
        record_id: format!("{at:032x}"),
        generation: 1,
        container_b64url: engine.encode(b"{}"),
        payload_b64url: engine.encode(serde_json::to_vec(&json!({"set": value})).unwrap()),
        value: Some(value),
        state,
        reason: (state == FleetRecordState::Refused).then(|| "not_fleet_setting".to_owned()),
        received_at_ms: at,
        pending: None,
        verified: true,
        signer_removed: false,
    }
}

fn subject_key(module: &str, pointer: &str) -> String {
    cortexkit_fleet_records::setting_subject_key(&cortexkit_fleet_records::SettingSubject {
        guard: module.into(),
        key: pointer.into(),
    })
}

#[test]
fn fleet_deliver_evicts_refused_rows_for_a_value_that_applies() {
    let device = TestDevice::new(1);
    let mut held = FleetSettings {
        fleet_id: super::test_support::FLEET.into(),
        rows: BTreeMap::new(),
        ..FleetSettings::default()
    };
    // An installed module full of refused rows for pointers it doesn't mark.
    for index in 0..super::decide::MAX_MODULE_ROWS {
        let pointer = format!("/junk{index}");
        held.rows.insert(
            subject_key("spend", &pointer),
            stored_row(
                "spend",
                &pointer,
                json!(1),
                FleetRecordState::Refused,
                index as u64,
            ),
        );
    }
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
        Some(&held),
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Applied, None)
    );
    assert_eq!(decision.rows.rows.len(), super::decide::MAX_MODULE_ROWS);
    assert!(!decision
        .rows
        .rows
        .contains_key(&subject_key("spend", "/junk0")));
}

#[test]
fn fleet_deliver_a_record_that_does_not_apply_never_crowds_out_one_that_does() {
    let device = TestDevice::new(1);
    let marked: serde_json::Map<String, Value> = (0..=super::decide::MAX_MODULE_ROWS)
        .map(|index| {
            (
                format!("p{index}"),
                json!({"type": "integer", "description": "Setting", "default": 0, "x-ck-fleet": true}),
            )
        })
        .collect();
    let schema = Schema::new(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object", "unevaluatedProperties": false,
        "x-ck-layers": ["user"], "x-ck-apply": "live",
        "properties": marked
    }))
    .unwrap();
    let modules = Modules::from(BTreeMap::from([(
        "spend".to_owned(),
        ModuleFacts { schema, user: None },
    )]));
    let mut held = FleetSettings {
        fleet_id: super::test_support::FLEET.into(),
        rows: BTreeMap::new(),
        ..FleetSettings::default()
    };
    let last = super::decide::MAX_MODULE_ROWS;
    for index in 0..last - 1 {
        let pointer = format!("/p{index}");
        held.rows.insert(
            subject_key("spend", &pointer),
            stored_row(
                "spend",
                &pointer,
                json!(1),
                FleetRecordState::Applied,
                index as u64,
            ),
        );
    }
    // One applying arrival and one that this computer refuses, the refused
    // one with the later subject key. If the caps were checked one subject at
    // a time in key order, the refused one would take the last place.
    let applying = format!("/p{last}");
    let junk = (0..)
        .map(|index| format!("/junk{index}"))
        .find(|pointer| subject_key("spend", pointer) > subject_key("spend", &applying))
        .unwrap();
    let (good, good_payload) = setting(
        "spend",
        &applying,
        &FleetValue::Set(json!(2)),
        1,
        None,
        &id('a'),
    );
    let (bad, bad_payload) = setting(
        "spend",
        &junk,
        &FleetValue::Set(json!(2)),
        1,
        None,
        &id('b'),
    );
    let decision = deliver(
        &device,
        None,
        vec![
            device.sign(&good, &good_payload),
            device.sign(&bad, &bad_payload),
        ],
        Some(&held),
        &modules,
    );
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Applied, None)
    );
    assert_eq!(
        result(&decision.results, &id('b')),
        (FleetRecordState::Refused, Some("fleet_rows_full".into()))
    );
    assert_eq!(decision.rows.rows.len(), super::decide::MAX_MODULE_ROWS);
}

#[test]
fn fleet_rows_stay_within_their_byte_limit_by_encoded_size() {
    let device = TestDevice::new(1);
    let mut held = FleetSettings {
        fleet_id: super::test_support::FLEET.into(),
        rows: BTreeMap::new(),
        ..FleetSettings::default()
    };
    // Rows from before the limit whose pointers each take six bytes per
    // character once encoded: their raw length stays far under the limit.
    let escaped = "\u{1}".repeat(4_000);
    for index in 0..400u64 {
        let module = format!("absent-{}", index % 4);
        let pointer = format!("/{escaped}{index}");
        held.rows.insert(
            subject_key(&module, &pointer),
            stored_row(
                &module,
                &pointer,
                json!(1),
                FleetRecordState::Waiting,
                index,
            ),
        );
    }
    assert!(super::decide::encoded_bytes(&held) > super::decide::MAX_FLEET_BYTES);
    // A delivery with no records still brings the rows within the limit.
    let decision = deliver(&device, None, Vec::new(), Some(&held), &modules(None));
    assert!(super::decide::encoded_bytes(&decision.rows) <= super::decide::MAX_FLEET_BYTES);
    assert!(!decision.rows.rows.is_empty());
}

#[test]
fn fleet_deliver_a_missing_module_keeps_its_held_value_and_waits_newer_records() {
    let device = TestDevice::new(1);
    let (first, first_payload) = setting(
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
        vec![device.sign(&first, &first_payload)],
        None,
        &modules(None),
    )
    .rows;
    // The module disconnects or can't be read; a newer record arrives.
    let (newer, newer_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(-1)),
        2,
        Some(&id('a')),
        &id('b'),
    );
    for absent in [Modules::default(), {
        let mut unreadable = Modules::default();
        unreadable.unreadable.insert("spend".into());
        unreadable
    }] {
        let decision = deliver(
            &device,
            None,
            vec![device.sign(&newer, &newer_payload)],
            Some(&held),
            &absent,
        );
        assert_eq!(
            result(&decision.results, &id('b')),
            (FleetRecordState::Waiting, Some("guard_unavailable".into()))
        );
        // The applying value stays; the newer record waits as pending.
        let (rows, pending) = without_pending(&decision.rows);
        assert_eq!(rows, held);
        assert_eq!(
            pending,
            [(
                id('b'),
                2,
                FleetRecordState::Waiting,
                Some("guard_unavailable".into())
            )]
        );
    }
}

/// `rows` with every pending record taken out, and those records' ids,
/// generations, states and reasons.
#[allow(clippy::type_complexity)]
fn without_pending(
    rows: &FleetSettings,
) -> (
    FleetSettings,
    Vec<(String, u64, FleetRecordState, Option<String>)>,
) {
    let mut rows = rows.clone();
    let pending = rows
        .rows
        .values_mut()
        .filter_map(|row| row.pending.take())
        .map(|pending| {
            (
                pending.record_id,
                pending.generation,
                pending.state,
                pending.reason,
            )
        })
        .collect();
    (rows, pending)
}

#[test]
fn fleet_deliver_an_invalid_newer_value_is_refused_and_the_held_value_stays() {
    let device = TestDevice::new(1);
    let (first, first_payload) = setting(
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
        vec![device.sign(&first, &first_payload)],
        None,
        &modules(None),
    )
    .rows;
    let (newer, newer_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(-1)),
        2,
        Some(&id('a')),
        &id('b'),
    );
    // Whatever this computer's own settings are, the answer is the same.
    for user in [None, Some(json!({"limit": 2})), Some(json!({"local": 3}))] {
        let decision = deliver(
            &device,
            None,
            vec![device.sign(&newer, &newer_payload)],
            Some(&held),
            &modules(user),
        );
        assert_eq!(
            result(&decision.results, &id('b')),
            (FleetRecordState::Refused, Some("value_invalid".into()))
        );
        let (rows, pending) = without_pending(&decision.rows);
        assert_eq!(rows, held);
        assert_eq!(
            pending,
            [(
                id('b'),
                2,
                FleetRecordState::Refused,
                Some("value_invalid".into())
            )]
        );
    }
}

/// Held rows for `spend` at `/limit`: generation 1 (value 9, id `a`) applied,
/// then generation 2 (value `newer`, id `b`) delivered while `modules` holds.
fn held_with_newer(device: &TestDevice, newer: Value, modules: &Modules) -> FleetSettings {
    let (first, first_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let held = deliver(
        device,
        None,
        vec![device.sign(&first, &first_payload)],
        None,
        &super::decide::Modules::from(BTreeMap::from([(
            "spend".to_owned(),
            ModuleFacts {
                schema: schema(),
                user: None,
            },
        )])),
    )
    .rows;
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(newer),
        2,
        Some(&id('a')),
        &id('b'),
    );
    deliver(
        device,
        None,
        vec![device.sign(&record, &payload)],
        Some(&held),
        modules,
    )
    .rows
}

#[test]
fn fleet_recheck_promotes_a_pending_record_once_its_module_is_known() {
    let device = TestDevice::new(1);
    let held = held_with_newer(&device, json!(10), &Modules::default());
    let row = held.rows.values().next().unwrap();
    assert_eq!(
        (row.record_id.clone(), row.state),
        (id('a'), FleetRecordState::Applied)
    );
    assert_eq!(row.pending.as_ref().unwrap().record_id, id('b'));
    // The module declares its settings: the pending record passes and holds.
    let rows = recheck_module(&held, "spend", &modules(None), &never);
    let row = rows.rows.values().next().unwrap();
    assert_eq!(
        (
            row.record_id.clone(),
            row.generation,
            row.state,
            row.pending.is_none()
        ),
        (id('b'), 2, FleetRecordState::Applied, true)
    );
}

#[test]
fn fleet_plan_chains_past_a_pending_record_and_a_tombstone() {
    use super::plan::{plan, PlannedSetting};
    let device = TestDevice::new(1);
    let planned = |held: &FleetSettings| {
        plan(
            PlannedSetting {
                fleet_id: super::test_support::FLEET,
                module: "spend",
                pointer: "/limit",
                value: FleetValue::Set(json!(11)),
                issued_at_ms: NOW_MS,
                id: id('c'),
            },
            Some(held),
        )
        .unwrap()
    };
    // A newer record refused here waits as pending: a plan follows it.
    let held = held_with_newer(&device, json!(-1), &modules(None));
    let record = planned(&held).record;
    assert_eq!(
        (record["generation"].clone(), record["supersedes"].clone()),
        (json!(3), json!(id('b')))
    );
    // With the row gone, its tombstone still orders the next record.
    let mut dropped = held.clone();
    let key = subject_key("spend", "/limit");
    let row = dropped.rows.remove(&key).unwrap();
    dropped.bury(super::test_support::FLEET, &key, &row);
    let record = planned(&dropped).record;
    assert_eq!(
        (record["generation"].clone(), record["supersedes"].clone()),
        (json!(3), json!(id('b')))
    );
}

#[test]
fn fleet_deliver_refuses_a_record_at_or_below_a_tombstone() {
    let device = TestDevice::new(1);
    let mut held = FleetSettings {
        fleet_id: super::test_support::FLEET.into(),
        ..FleetSettings::default()
    };
    let key = subject_key("spend", "/limit");
    let mut buried = stored_row("spend", "/limit", json!(1), FleetRecordState::Applied, 0);
    buried.generation = 2;
    buried.record_id = id('b');
    held.bury(super::test_support::FLEET, &key, &buried);
    let records: Vec<_> = [(1, 'a'), (2, 'a'), (2, 'b'), (3, 'c')]
        .iter()
        .map(|(generation, record)| {
            let supersedes = (*generation > 1).then(|| id('9'));
            let (setting, payload) = setting(
                "spend",
                "/limit",
                &FleetValue::Set(json!(9)),
                *generation,
                supersedes.as_deref(),
                &id(*record),
            );
            device.sign(&setting, &payload)
        })
        .collect();
    let decision = deliver(&device, None, records, Some(&held), &modules(None));
    let answers: Vec<_> = decision
        .results
        .iter()
        .map(|result| (result.state, result.reason.clone()))
        .collect();
    assert_eq!(
        answers,
        [
            (FleetRecordState::Superseded, None),
            (
                FleetRecordState::Superseded,
                Some("generation_conflict".into())
            ),
            (
                FleetRecordState::Superseded,
                Some("generation_conflict".into())
            ),
            (FleetRecordState::Applied, None),
        ]
    );
}

#[test]
fn fleet_deliver_a_fleet_switch_leaves_tombstones_that_keep_old_records_out() {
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
    let first = deliver(&device, None, vec![signed.clone()], None, &modules(None)).rows;
    let mut other = request(vec![device.row(1, None)], Vec::new());
    other.fleet_id = "other-fleet".into();
    let switched = decide(
        &other,
        Some(&first),
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
    )
    .unwrap()
    .rows;
    assert!(switched.rows.is_empty());
    // Back to the first fleet: its old record doesn't apply again.
    let back = deliver(&device, None, vec![signed], Some(&switched), &modules(None));
    assert_eq!(
        result(&back.results, &id('a')),
        (
            FleetRecordState::Superseded,
            Some("generation_conflict".into())
        )
    );
    assert!(back.rows.rows.is_empty());
}

#[test]
fn fleet_deliver_an_undecodable_held_row_keeps_older_records_out() {
    use base64::Engine as _;
    let device = TestDevice::new(1);
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        5,
        Some(&id('d')),
        &id('e'),
    );
    let mut held = deliver(
        &device,
        None,
        vec![device.sign(&record, &payload)],
        None,
        &modules(None),
    )
    .rows;
    for row in held.rows.values_mut() {
        row.container_b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}");
    }
    let sign = |generation, value: i64, record| {
        let (setting, payload) = setting(
            "spend",
            "/limit",
            &FleetValue::Set(json!(value)),
            generation,
            Some(&id('9')),
            &id(record),
        );
        device.sign(&setting, &payload)
    };
    let decision = deliver(
        &device,
        None,
        vec![sign(6, -1, 'f'), sign(3, 4, 'c')],
        Some(&held),
        &modules(None),
    );
    assert_eq!(
        result(&decision.results, &id('c')),
        (FleetRecordState::Superseded, None)
    );
    let row = decision.rows.rows.values().next().unwrap();
    assert_eq!((row.generation, row.state), (6, FleetRecordState::Refused));
}

#[test]
fn fleet_record_verification_compares_the_verified_record_with_the_decoded_one() {
    use super::records::{Delivered, DeviceBook};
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
    let keys = DeviceBook::new(&[device.row(1, None)]).unwrap();
    let verify = |delivered: &Delivered| {
        delivered.verify(super::test_support::FLEET, MACHINE, NOW_MS, &keys)
    };
    let Ok(mut delivered) = Delivered::decode(&signed.container_b64url, &signed.payload_b64url)
    else {
        panic!("the signed record decodes");
    };
    assert!(verify(&delivered).is_ok());
    // The record the daemon acts on must be the one that was verified.
    delivered.record.subject.key = "/other".into();
    assert_eq!(
        verify(&delivered).unwrap_err(),
        cortexkit_fleet_records::Refusal::RecordInvalid
    );
}

/// `spend` at `/limit`: generation 1 (value 9, id `a`) applied, and
/// generation 2 (value 10, id `b`) delivered while the module was unknown, so
/// it waits as pending. Both signed by `device`.
fn pending_behind_applied(
    device: &TestDevice,
) -> (
    FleetSettings,
    subc_protocol::fleet_settings::FleetDeliverRecord,
) {
    let (first, first_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let held = deliver(
        device,
        None,
        vec![device.sign(&first, &first_payload)],
        None,
        &modules(None),
    )
    .rows;
    let (newer, newer_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(10)),
        2,
        Some(&id('a')),
        &id('b'),
    );
    let signed = device.sign(&newer, &newer_payload);
    let held = deliver(
        device,
        None,
        vec![signed.clone()],
        Some(&held),
        &Modules::default(),
    )
    .rows;
    let row = &held.rows[&subject_key("spend", "/limit")];
    assert_eq!(row.pending.as_ref().unwrap().record_id, id('b'));
    (held, signed)
}

#[test]
fn fleet_deliver_drops_a_pending_record_whose_signer_was_removed() {
    let device = TestDevice::new(1);
    let (held, signed) = pending_behind_applied(&device);
    let key = subject_key("spend", "/limit");
    // The registry now lists the device as removed. Delivering the waiting
    // record again, byte for byte, with the module known: it is verified
    // again, refused and dropped, and the value that applied stays.
    let removed = deliver(
        &device,
        Some(NOW_MS),
        vec![signed.clone()],
        Some(&held),
        &modules(None),
    );
    assert_eq!(
        result(&removed.results, &id('b')),
        (FleetRecordState::Refused, Some("signer_removed".into()))
    );
    let row = &removed.rows.rows[&key];
    assert_eq!(
        (row.record_id.clone(), row.state, row.pending.is_none()),
        (id('a'), FleetRecordState::Applied, true)
    );
    let tomb = removed
        .rows
        .tombstone(super::test_support::FLEET, &key)
        .unwrap();
    assert_eq!((tomb.generation, tomb.record_id.clone()), (2, id('b')));
    // A delivery with no records drops it as well.
    let empty = deliver(
        &device,
        Some(NOW_MS),
        Vec::new(),
        Some(&held),
        &modules(None),
    );
    let row = &empty.rows.rows[&key];
    assert_eq!(
        (row.record_id.clone(), row.pending.is_none()),
        (id('a'), true)
    );
    // And a check without a delivery, after that delivery's removed devices
    // were recorded, promotes nothing.
    let rows = recheck_module(&removed.rows, "spend", &modules(None), &never);
    assert_eq!(rows.rows[&key].record_id, id('a'));
}

#[test]
fn fleet_recheck_promotes_only_a_record_the_last_delivery_verified() {
    let device = TestDevice::new(1);
    let key = subject_key("spend", "/limit");
    // Each book leaves the pending record unverified: one listing its device
    // as removed at the record's issue time (the record format answers
    // `signer_unknown`), an empty one, and one listing only another device.
    let issued = NOW_MS - 1_000;
    let other = TestDevice::new(2);
    let books = [
        vec![device.row(1, Some(issued))],
        Vec::new(),
        vec![other.row(1, None)],
    ];
    for book in books {
        let (held, signed) = pending_behind_applied(&device);
        let delivered = decide(
            &request(book.clone(), vec![signed]),
            Some(&held),
            MACHINE,
            NOW_MS,
            &modules(None),
            &never,
        )
        .unwrap();
        // The delivery itself doesn't promote it.
        assert_eq!(
            result(&delivered.results, &id('b')),
            (FleetRecordState::Waiting, Some("signer_unknown".into()))
        );
        let row = &delivered.rows.rows[&key];
        assert_eq!(row.record_id, id('a'));
        assert!(!row.pending.as_ref().unwrap().verified);
        // Nor does a check without a delivery afterwards.
        let rows = recheck_module(&delivered.rows, "spend", &modules(None), &never);
        assert_eq!(rows.rows[&key].record_id, id('a'), "{book:?}");
    }
    // After a delivery whose book verifies it, a check promotes it.
    let (held, _) = pending_behind_applied(&device);
    let delivered = decide(
        &request(vec![device.row(1, None)], Vec::new()),
        Some(&held),
        MACHINE,
        NOW_MS,
        &Modules::default(),
        &never,
    )
    .unwrap();
    assert!(delivered.rows.rows[&key].pending.as_ref().unwrap().verified);
    let rows = recheck_module(&delivered.rows, "spend", &modules(None), &never);
    assert_eq!(rows.rows[&key].record_id, id('b'));
}

/// A setting record of `fleet` (the helper's records belong to the test fleet).
fn setting_in(fleet: &str, record: char) -> (cortexkit_fleet_records::Setting, Vec<u8>) {
    let (mut setting, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id(record),
    );
    setting.fleet_id = fleet.to_owned();
    (setting, payload)
}

#[test]
fn fleet_tombstones_keep_only_the_current_and_previous_fleet() {
    let device = TestDevice::new(1);
    let in_fleet = |fleet: &str, record: char, held: Option<&FleetSettings>| {
        let (setting, payload) = setting_in(fleet, record);
        let mut request = request(
            vec![device.row(1, None)],
            vec![device.sign(&setting, &payload)],
        );
        request.fleet_id = fleet.to_owned();
        decide(&request, held, MACHINE, NOW_MS, &modules(None), &never)
            .unwrap()
            .rows
    };
    let first = in_fleet("fleet-a", 'a', None);
    let second = in_fleet("fleet-b", 'b', Some(&first));
    let key = subject_key("spend", "/limit");
    assert!(second.tombstone("fleet-a", &key).is_some());
    let third = in_fleet("fleet-c", 'c', Some(&second));
    assert!(third.tombstone("fleet-a", &key).is_none());
    assert!(third.tombstone("fleet-b", &key).is_some());
}

#[test]
fn fleet_tombstones_stay_within_their_byte_bound_oldest_first() {
    let fleet = "f".repeat(128);
    let subject = |index: usize| format!("{index:032x}");
    let size =
        |tomb: &crate::config_store::FleetTombstone| serde_json::to_vec(tomb).unwrap().len() + 1;
    let mut rows = FleetSettings::default();
    rows.bury_rank(&fleet, &subject(0), u64::MAX, &id('f'));
    // Every tombstone here is as large as this one. Fill the list to its bound
    // at once: burying each of them reads the whole list again.
    let full = crate::config_store::MAX_TOMBSTONE_BYTES / size(&rows.tombstones[0]);
    let first = rows.tombstones[0].clone();
    rows.tombstones
        .extend((1..full).map(|index| crate::config_store::FleetTombstone {
            subject_key: subject(index),
            ..first.clone()
        }));
    for index in full..full + 3 {
        rows.bury_rank(&fleet, &subject(index), u64::MAX, &id('f'));
    }
    let bytes: usize = rows.tombstones.iter().map(size).sum();
    assert!(bytes <= crate::config_store::MAX_TOMBSTONE_BYTES, "{bytes}");
    let kept: Vec<_> = rows
        .tombstones
        .iter()
        .map(|tomb| tomb.subject_key.clone())
        .collect();
    assert_eq!(kept, (3..full + 3).map(subject).collect::<Vec<_>>());
}

#[test]
fn fleet_deliver_buries_the_row_of_a_module_that_became_reserved() {
    let device = TestDevice::new(1);
    let (first, first_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let old = device.sign(&first, &first_payload);
    let held = deliver(&device, None, vec![old.clone()], None, &modules(None)).rows;
    let (newer, newer_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(10)),
        2,
        Some(&id('a')),
        &id('b'),
    );
    let reserved = decide(
        &request(
            vec![device.row(1, None)],
            vec![device.sign(&newer, &newer_payload)],
        ),
        Some(&held),
        MACHINE,
        NOW_MS,
        &modules(None),
        &|module: &str| module == "spend",
    )
    .unwrap();
    assert_eq!(
        result(&reserved.results, &id('b')),
        (FleetRecordState::Refused, Some("not_fleet_setting".into()))
    );
    assert!(reserved.rows.rows.is_empty());
    // Once the module is no longer reserved, the old record stays out.
    let again = deliver(
        &device,
        None,
        vec![old],
        Some(&reserved.rows),
        &modules(None),
    );
    assert_eq!(
        result(&again.results, &id('a')),
        (
            FleetRecordState::Superseded,
            Some("generation_conflict".into())
        )
    );
    assert!(again.rows.rows.is_empty());
}

#[test]
fn fleet_deliver_a_pending_record_dropped_for_space_leaves_a_tombstone() {
    use super::plan::{plan, PlannedSetting};
    let device = TestDevice::new(1);
    let (first, first_payload) = setting(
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
        vec![device.sign(&first, &first_payload)],
        None,
        &modules(None),
    )
    .rows;
    // Rows of other modules fill the fleet's bytes nearly to the limit.
    for index in 0..125u64 {
        let mut row = stored_row(
            &format!("absent-{index}"),
            "/limit",
            json!(1),
            FleetRecordState::Applied,
            index,
        );
        row.payload_b64url = "x".repeat(62_000);
        held.rows.insert(format!("{index:032x}"), row);
    }
    // A newer value this module refuses would wait as pending, but there is
    // no room for its bytes.
    let (newer, newer_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!("y".repeat(64_000))),
        2,
        Some(&id('a')),
        &id('b'),
    );
    let decision = deliver(
        &device,
        None,
        vec![device.sign(&newer, &newer_payload)],
        Some(&held),
        &modules(None),
    );
    let key = subject_key("spend", "/limit");
    let row = &decision.rows.rows[&key];
    assert_eq!(
        (row.record_id.clone(), row.pending.is_none()),
        (id('a'), true)
    );
    let tomb = decision
        .rows
        .tombstone(super::test_support::FLEET, &key)
        .unwrap();
    assert_eq!((tomb.generation, tomb.record_id.clone()), (2, id('b')));
    // A plan still chains past the dropped record.
    let planned = plan(
        PlannedSetting {
            fleet_id: super::test_support::FLEET,
            module: "spend",
            pointer: "/limit",
            value: FleetValue::Set(json!(11)),
            issued_at_ms: NOW_MS,
            id: id('c'),
        },
        Some(&decision.rows),
    )
    .unwrap();
    assert_eq!(planned.record["generation"], json!(3));
}

#[test]
fn fleet_deliver_space_pressure_never_puts_back_a_record_whose_signer_was_removed() {
    let removed_device = TestDevice::new(1);
    let other = TestDevice::new(2);
    // Generation 2 waits as pending behind applied 1, both signed by the
    // device that is removed next.
    let (held, _) = pending_behind_applied(&removed_device);
    // Generation 3, signed by another device, is refused here and would wait
    // as pending too, but its bytes don't fit.
    let (newer, newer_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!("y".repeat(60_000))),
        3,
        Some(&id('b')),
        &id('c'),
    );
    super::decide::FLEET_BYTES_FOR_TEST
        .with(|limit| limit.set(Some(crate::config_store::MAX_TOMBSTONE_BYTES + 20_000)));
    let decision = decide(
        &request(
            vec![removed_device.row(1, Some(NOW_MS)), other.row(1, None)],
            vec![other.sign(&newer, &newer_payload)],
        ),
        Some(&held),
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
    );
    super::decide::FLEET_BYTES_FOR_TEST.with(|limit| limit.set(None));
    let decision = decision.unwrap();
    let key = subject_key("spend", "/limit");
    let row = &decision.rows.rows[&key];
    // Neither the dropped generation 3 nor the removed generation 2 is back.
    assert_eq!(
        (row.record_id.clone(), row.pending.is_none()),
        (id('a'), true)
    );
    let tomb = decision
        .rows
        .tombstone(super::test_support::FLEET, &key)
        .unwrap();
    assert_eq!((tomb.generation, tomb.record_id.clone()), (3, id('c')));
}

#[test]
fn fleet_deliver_leaves_frozen_subjects_as_held() {
    let device = TestDevice::new(1);
    let (held, signed) = pending_behind_applied(&device);
    let key = subject_key("spend", "/limit");
    // The device is removed and the module known: unfrozen, generation 2
    // would be dropped. Frozen, nothing about the subject changes.
    let decision = super::decide::decide(
        &request(vec![device.row(1, Some(NOW_MS))], vec![signed]),
        Some(&held),
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
        &std::collections::BTreeSet::from([key.clone()]),
    )
    .unwrap();
    assert_eq!(
        result(&decision.results, &id('b')),
        (FleetRecordState::Waiting, Some("guard_unavailable".into()))
    );
    // It holds and applies the same records; only the verdict on the
    // pending record changes, so it can't be promoted later.
    let mut expected = held.rows[&key].clone();
    let pending = expected.pending.as_mut().unwrap();
    pending.verified = false;
    pending.signer_removed = true;
    assert_eq!(decision.rows.rows[&key], expected);
    // A check without a delivery leaves it as well.
    let rows = recheck_frozen(
        &held,
        "spend",
        &modules(None),
        &never,
        &std::collections::BTreeSet::from([key.clone()]),
    );
    assert_eq!(rows.rows[&key], held.rows[&key]);
}

/// A delivery of `records` with `book` while `key` is frozen.
fn deliver_frozen(
    book: Vec<subc_protocol::fleet_settings::FleetDeliverDevice>,
    records: Vec<subc_protocol::fleet_settings::FleetDeliverRecord>,
    held: &FleetSettings,
    key: &str,
) -> super::decide::Decision {
    super::decide::decide(
        &request(book, records),
        Some(held),
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
        &std::collections::BTreeSet::from([key.to_owned()]),
    )
    .unwrap()
}

#[test]
fn fleet_frozen_subject_keeps_a_removed_signer_from_applying_after_release() {
    let device = TestDevice::new(1);
    let key = subject_key("spend", "/limit");
    // Delivery 1 verified generation 2, which waits behind applied 1.
    let (held, signed) = pending_behind_applied(&device);
    assert!(held.rows[&key].pending.as_ref().unwrap().verified);
    // A project write freezes the subject; delivery 2's book removes the signer.
    let frozen = deliver_frozen(vec![device.row(1, Some(NOW_MS))], Vec::new(), &held, &key).rows;
    let row = &frozen.rows[&key];
    assert_eq!(row.record_id, id('a'));
    let pending = row.pending.as_ref().unwrap();
    assert_eq!(
        (
            pending.record_id.clone(),
            pending.verified,
            pending.signer_removed
        ),
        (id('b'), false, true)
    );
    // The write ends: the release check must not promote it; it drops it.
    let released = recheck_module(&frozen, "spend", &modules(None), &never);
    let row = &released.rows[&key];
    assert_eq!(
        (row.record_id.clone(), row.pending.is_none()),
        (id('a'), true)
    );
    // Delivery 3, whose book doesn't list the signer, keeps it out.
    let third = decide(
        &request(Vec::new(), vec![signed]),
        Some(&released),
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
    )
    .unwrap();
    let row = &third.rows.rows[&key];
    assert_eq!(
        (row.record_id.clone(), row.pending.is_none()),
        (id('a'), true)
    );
    let tomb = third
        .rows
        .tombstone(super::test_support::FLEET, &key)
        .unwrap();
    assert_eq!((tomb.generation, tomb.record_id.clone()), (2, id('b')));
    // Had no check run at release, delivery 3 itself drops it.
    let direct = decide(
        &request(Vec::new(), Vec::new()),
        Some(&frozen),
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
    )
    .unwrap();
    let row = &direct.rows.rows[&key];
    assert_eq!(
        (row.record_id.clone(), row.pending.is_none()),
        (id('a'), true)
    );
    assert!(direct
        .rows
        .tombstone(super::test_support::FLEET, &key)
        .is_some());
}

#[test]
fn fleet_frozen_subject_keeps_an_unlisted_signer_from_applying_after_release() {
    let device = TestDevice::new(1);
    let key = subject_key("spend", "/limit");
    let (held, _) = pending_behind_applied(&device);
    // Delivery 2's book leaves the signer out while the subject is frozen.
    let frozen = deliver_frozen(Vec::new(), Vec::new(), &held, &key).rows;
    let pending = frozen.rows[&key].pending.as_ref().unwrap();
    assert_eq!((pending.verified, pending.signer_removed), (false, false));
    let released = recheck_module(&frozen, "spend", &modules(None), &never);
    let row = &released.rows[&key];
    assert_eq!(row.record_id, id('a'));
    assert_eq!(row.pending.as_ref().unwrap().record_id, id('b'));
    // A book that verifies it again lets it apply.
    let listed = decide(
        &request(vec![device.row(1, None)], Vec::new()),
        Some(&released),
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
    )
    .unwrap();
    assert_eq!(listed.rows.rows[&key].record_id, id('b'));
}

/// Run `f` with the fleet's row bytes limited to the tombstone allowance plus
/// `room`, so a 60 KB value doesn't fit.
fn with_tight_bytes<T>(room: usize, f: impl FnOnce() -> T) -> T {
    super::decide::FLEET_BYTES_FOR_TEST
        .with(|limit| limit.set(Some(crate::config_store::MAX_TOMBSTONE_BYTES + room)));
    let result = f();
    super::decide::FLEET_BYTES_FOR_TEST.with(|limit| limit.set(None));
    result
}

#[test]
fn fleet_space_rollback_keeps_this_delivery_s_verdict_on_a_pending_record() {
    let signer = TestDevice::new(1);
    let other = TestDevice::new(2);
    let (held, _) = pending_behind_applied(&signer);
    let key = subject_key("spend", "/limit");
    assert!(held.rows[&key].pending.as_ref().unwrap().verified);
    let (newer, newer_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!("y".repeat(60_000))),
        3,
        Some(&id('b')),
        &id('c'),
    );
    // The book lists only the other device: generation 2's signer is left out,
    // and the refused generation 3 doesn't fit, so the caps put back the held
    // pending record.
    let decision = with_tight_bytes(20_000, || {
        decide(
            &request(
                vec![other.row(1, None)],
                vec![other.sign(&newer, &newer_payload)],
            ),
            Some(&held),
            MACHINE,
            NOW_MS,
            &modules(None),
            &never,
        )
    })
    .unwrap();
    let pending = decision.rows.rows[&key].pending.as_ref().unwrap();
    assert_eq!(
        (pending.record_id.clone(), pending.verified),
        (id('b'), false)
    );
    let rows = recheck_module(&decision.rows, "spend", &modules(None), &never);
    assert_eq!(rows.rows[&key].record_id, id('a'));
}

#[test]
fn fleet_turn_away_keeps_this_delivery_s_verdict_on_a_waiting_row() {
    let signer = TestDevice::new(1);
    let other = TestDevice::new(2);
    let (first, first_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let held = deliver(
        &signer,
        None,
        vec![signer.sign(&first, &first_payload)],
        None,
        &Modules::default(),
    )
    .rows;
    let key = subject_key("spend", "/limit");
    assert!(held.rows[&key].verified);
    let (newer, newer_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!("y".repeat(60_000))),
        2,
        Some(&id('a')),
        &id('b'),
    );
    // Generation 2 doesn't fit and is turned away; the held waiting row is put
    // back, with this delivery's verdict (its signer isn't listed).
    let decision = with_tight_bytes(20_000, || {
        decide(
            &request(
                vec![other.row(1, None)],
                vec![other.sign(&newer, &newer_payload)],
            ),
            Some(&held),
            MACHINE,
            NOW_MS,
            &Modules::default(),
            &never,
        )
    })
    .unwrap();
    assert_eq!(
        result(&decision.results, &id('b')),
        (FleetRecordState::Refused, Some("fleet_rows_full".into()))
    );
    let row = &decision.rows.rows[&key];
    assert_eq!((row.record_id.clone(), row.verified), (id('a'), false));
    // The module declares: the check without a delivery applies nothing.
    let rows = recheck_module(&decision.rows, "spend", &modules(None), &never);
    assert_eq!(rows.rows[&key].state, FleetRecordState::Waiting);
}

#[test]
fn fleet_turn_away_never_puts_back_a_row_whose_signer_was_removed() {
    let signer = TestDevice::new(1);
    let other = TestDevice::new(2);
    let (first, first_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let held = deliver(
        &signer,
        None,
        vec![signer.sign(&first, &first_payload)],
        None,
        &Modules::default(),
    )
    .rows;
    let key = subject_key("spend", "/limit");
    let (newer, newer_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!("y".repeat(60_000))),
        2,
        Some(&id('a')),
        &id('b'),
    );
    // The waiting row's signer is removed, and generation 2 doesn't fit.
    let decision = with_tight_bytes(20_000, || {
        decide(
            &request(
                vec![signer.row(1, Some(NOW_MS)), other.row(1, None)],
                vec![other.sign(&newer, &newer_payload)],
            ),
            Some(&held),
            MACHINE,
            NOW_MS,
            &Modules::default(),
            &never,
        )
    })
    .unwrap();
    assert_eq!(
        result(&decision.results, &id('b')),
        (FleetRecordState::Refused, Some("fleet_rows_full".into()))
    );
    assert!(!decision.rows.rows.contains_key(&key));
    let tomb = decision
        .rows
        .tombstone(super::test_support::FLEET, &key)
        .unwrap();
    assert_eq!((tomb.generation, tomb.record_id.clone()), (1, id('a')));
}

#[test]
fn fleet_frozen_waiting_row_takes_this_delivery_s_verdict() {
    let signer = TestDevice::new(1);
    let (first, first_payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let held = deliver(
        &signer,
        None,
        vec![signer.sign(&first, &first_payload)],
        None,
        &Modules::default(),
    )
    .rows;
    let key = subject_key("spend", "/limit");
    assert!(held.rows[&key].verified);
    // Frozen while the book leaves its signer out; the module still unknown.
    let frozen = deliver_frozen(Vec::new(), Vec::new(), &held, &key).rows;
    assert!(!frozen.rows[&key].verified);
    // Released, the module declares: the waiting row isn't applied.
    let rows = recheck_module(&frozen, "spend", &modules(None), &never);
    assert_eq!(rows.rows[&key].state, FleetRecordState::Waiting);
}

#[test]
fn fleet_caps_never_drop_a_frozen_subject() {
    let device = TestDevice::new(1);
    // 128 refused rows fill module `spend`; the oldest is frozen.
    let mut held = FleetSettings {
        fleet_id: super::test_support::FLEET.into(),
        ..FleetSettings::default()
    };
    for index in 0..super::decide::MAX_MODULE_ROWS as u64 {
        let row = stored_row(
            "spend",
            &format!("/other{index}"),
            json!(1),
            FleetRecordState::Refused,
            index,
        );
        held.rows
            .insert(subject_key("spend", &format!("/other{index}")), row);
    }
    let frozen_key = subject_key("spend", "/other0");
    let frozen = std::collections::BTreeSet::from([frozen_key.clone()]);
    // A value that applies arrives: an old refused row makes room, never the
    // frozen one.
    let (record, payload) = setting(
        "spend",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &id('a'),
    );
    let decision = super::decide::decide(
        &request(
            vec![device.row(1, None)],
            vec![device.sign(&record, &payload)],
        ),
        Some(&held),
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
        &frozen,
    )
    .unwrap();
    assert_eq!(
        result(&decision.results, &id('a')),
        (FleetRecordState::Applied, None)
    );
    assert!(decision.rows.rows.contains_key(&frozen_key));
    assert!(!decision
        .rows
        .rows
        .contains_key(&subject_key("spend", "/other1")));
    // A check over the byte limit trims old rows, never the frozen one.
    let checked = with_tight_bytes(4_000, || {
        recheck_frozen(&held, "spend", &modules(None), &never, &frozen)
    });
    assert!(checked.rows.contains_key(&frozen_key));
    assert!(checked.rows.len() < held.rows.len());
}

#[test]
fn fleet_signer_removed_mark_survives_the_store() {
    let mut row = stored_row("spend", "/limit", json!(1), FleetRecordState::Waiting, 0);
    row.signer_removed = true;
    let bytes = serde_json::to_vec(&row).unwrap();
    let read: crate::config_store::FleetSettingRow = serde_json::from_slice(&bytes).unwrap();
    assert!(read.signer_removed);
}

/// A waiting row `a` (generation 1, signed by the first device) with a pending
/// record `b` (generation 2, signed by the second), for a module not installed
/// here, and `b` as delivered.
fn waiting_row_with_pending_by_another_device(
    first: &TestDevice,
    second: &TestDevice,
) -> (
    FleetSettings,
    subc_protocol::fleet_settings::FleetDeliverRecord,
) {
    let key = subject_key("spend", "/limit");
    let waiting = |device: &TestDevice, generation: u64, record: char| {
        let supersedes = (generation > 1).then(|| id('9'));
        let (setting, payload) = setting(
            "spend",
            "/limit",
            &FleetValue::Set(json!(9)),
            generation,
            supersedes.as_deref(),
            &id(record),
        );
        deliver(
            device,
            None,
            vec![device.sign(&setting, &payload)],
            None,
            &Modules::default(),
        )
        .rows
        .rows
        .remove(&key)
        .unwrap()
    };
    let mut row = waiting(first, 1, 'a');
    let pending = waiting(second, 2, 'b');
    let delivered = subc_protocol::fleet_settings::FleetDeliverRecord {
        container_b64url: pending.container_b64url.clone(),
        payload_b64url: pending.payload_b64url.clone(),
    };
    row.pending = Some(Box::new(pending));
    let held = FleetSettings {
        fleet_id: super::test_support::FLEET.into(),
        rows: BTreeMap::from([(key, row)]),
        ..FleetSettings::default()
    };
    (held, delivered)
}

/// Deliver `b` with its signer listed and the module known: it applies.
fn b_applies_once_its_signer_is_listed(
    second: &TestDevice,
    rows: &FleetSettings,
    b: subc_protocol::fleet_settings::FleetDeliverRecord,
) {
    let later = decide(
        &request(vec![second.row(1, None)], vec![b]),
        Some(rows),
        MACHINE,
        NOW_MS,
        &modules(None),
        &never,
    )
    .unwrap();
    assert_eq!(
        result(&later.results, &id('b')),
        (FleetRecordState::Applied, None)
    );
    assert_eq!(
        later.rows.rows[&subject_key("spend", "/limit")].record_id,
        id('b')
    );
}

#[test]
fn fleet_a_pending_record_whose_signer_was_only_left_out_can_return() {
    let first = TestDevice::new(1);
    let second = TestDevice::new(2);
    let key = subject_key("spend", "/limit");
    let (held, b) = waiting_row_with_pending_by_another_device(&first, &second);
    // Delivery 1 removes the row's signer and leaves out the pending record's.
    let decision = decide(
        &request(vec![first.row(1, Some(NOW_MS))], Vec::new()),
        Some(&held),
        MACHINE,
        NOW_MS,
        &Modules::default(),
        &never,
    )
    .unwrap();
    assert!(!decision.rows.rows.contains_key(&key));
    // Only the removed row is buried.
    let tomb = decision
        .rows
        .tombstone(super::test_support::FLEET, &key)
        .unwrap();
    assert_eq!((tomb.generation, tomb.record_id.clone()), (1, id('a')));
    // Delivery 2 lists `b`'s signer: it applies.
    b_applies_once_its_signer_is_listed(&second, &decision.rows, b);
}

#[test]
fn fleet_a_frozen_pending_record_whose_signer_was_only_left_out_can_return() {
    let first = TestDevice::new(1);
    let second = TestDevice::new(2);
    let key = subject_key("spend", "/limit");
    let (held, b) = waiting_row_with_pending_by_another_device(&first, &second);
    // The same delivery while a write freezes the subject: only the verdicts change.
    let frozen = deliver_frozen(vec![first.row(1, Some(NOW_MS))], Vec::new(), &held, &key).rows;
    assert!(frozen.tombstone(super::test_support::FLEET, &key).is_none());
    // The release check drops the row, burying only it.
    let released = recheck_module(&frozen, "spend", &modules(None), &never);
    assert!(!released.rows.contains_key(&key));
    let tomb = released
        .tombstone(super::test_support::FLEET, &key)
        .unwrap();
    assert_eq!((tomb.generation, tomb.record_id.clone()), (1, id('a')));
    b_applies_once_its_signer_is_listed(&second, &released, b);
}
