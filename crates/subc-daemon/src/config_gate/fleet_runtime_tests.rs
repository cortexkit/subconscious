//! Fleet settings through the runtime owner: plan, sign, deliver, the
//! module's merged view, a local override, and a clear.

use super::*;
use crate::config_gate::fleet::test_support::{request, TestDevice, MACHINE};
use subc_control::config::{ConfigControlRequest, ConfigEdit, ConfigFleetPlan, ConfigPlanView};
use subc_protocol::config::ConfigLayer;
use subc_protocol::fleet_settings::{FleetDeliverResponse, FleetRecordState};

#[path = "fleet/renew_tests.rs"]
mod renew;

fn rig() -> Rig {
    let mut rig = Rig::new();
    let properties = rig.declaration.schema["properties"]
        .as_object_mut()
        .unwrap();
    properties.remove("credential");
    properties.insert(
        "limit".into(),
        json!({"type":"integer","description":"Limit","default":1,"minimum":0,"x-ck-fleet":true}),
    );
    properties.insert(
        "local".into(),
        json!({"type":"integer","description":"Local","default":1}),
    );
    rig
}

fn user_file(rig: &Rig) -> std::path::PathBuf {
    rig.path.join("cortexkit/a.jsonc")
}

fn edit(layer: &str, path: &str, action: serde_json::Value) -> ConfigEdit {
    let mut body = json!({"module_id":"a", "layer":layer, "path":path});
    body.as_object_mut()
        .unwrap()
        .extend(action.as_object().unwrap().clone());
    serde_json::from_value(body).unwrap()
}

fn fleet_plan(owner: &RuntimeOwner, action: serde_json::Value) -> ConfigFleetPlan {
    owner
        .fleet_plan(Some(MACHINE), vec![edit("fleet", "/limit", action)])
        .unwrap()
}

fn deliver(
    owner: &RuntimeOwner,
    device: &TestDevice,
    plans: &[&ConfigFleetPlan],
) -> FleetDeliverResponse {
    owner
        .fleet_deliver(
            Some(MACHINE),
            request(
                vec![device.row(1, None)],
                plans.iter().map(|plan| device.sign_plan(plan)).collect(),
            ),
        )
        .unwrap()
}

fn state(response: &FleetDeliverResponse) -> (FleetRecordState, Option<String>) {
    let [result] = response.results.as_slice() else {
        panic!("expected one result: {:?}", response.results);
    };
    (result.state, result.reason.clone())
}

fn user_plan(owner: &RuntimeOwner, generation: u64, value: i64) -> ConfigPlanView {
    let prepared = owner
        .prepare_edits(
            BTreeMap::from([("a".into(), generation)]),
            vec![edit("user", "/limit", json!({"set": value}))],
        )
        .unwrap();
    let mut changeset = Changeset::new();
    for (module, captured) in &prepared.candidate.modules {
        if prepared.review_modules.contains(module) {
            changeset.fields.extend(
                crate::config_gate::review::expected_fields(
                    module,
                    &captured.schema,
                    prepared.bases.get(module),
                    prepared.base_schemas.get(module),
                    &captured.view,
                )
                .unwrap()
                .into_values(),
            );
        }
    }
    owner
        .finish_plan(prepared, |old, new| {
            let mut reviewed = daemon_review(old, new)?;
            reviewed.fields = changeset.fields;
            Ok(reviewed)
        })
        .unwrap()
}

fn approve(owner: &RuntimeOwner, view: &ConfigPlanView) -> u64 {
    owner
        .desktop_view_delivered(ConnectionId::new(7), view)
        .unwrap();
    let challenge = owner.begin_approval(&view.digest, &Rig::facts()).unwrap();
    owner
        .finish_approval(
            challenge.attempt(),
            &Rig::facts(),
            ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
            2,
        )
        .unwrap()
}

fn module_view(owner: &RuntimeOwner) -> ConfigView {
    let reply = owner
        .module_get(ConnectionId::new(10), "a", ConfigGetRequest::new())
        .unwrap();
    reply.pending.or(reply.active).unwrap()
}

#[test]
fn config_fleet_stamped_plan_deliver_override_and_clear() {
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-stamped");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let device = TestDevice::new(1);

    // Nothing can be planned before the fleet is known.
    assert_eq!(
        owner
            .fleet_plan(
                Some(MACHINE),
                vec![edit("fleet", "/limit", json!({"set": 7}))]
            )
            .unwrap_err()
            .code,
        "fleet_unavailable"
    );
    assert!(deliver(&owner, &device, &[]).results.is_empty());
    assert_eq!(
        owner
            .fleet_plan(
                Some(MACHINE),
                vec![edit("fleet", "/local", json!({"set": 7}))]
            )
            .unwrap_err()
            .code,
        "layer_forbidden"
    );
    assert_eq!(
        owner
            .fleet_plan(
                Some(MACHINE),
                vec![edit("fleet", "/limit", json!({"set": -1}))]
            )
            .unwrap_err()
            .code,
        "value_invalid"
    );

    let set = fleet_plan(&owner, json!({"set": 7}));
    assert_eq!(set.record["generation"], 1);
    assert_eq!(set.record["supersedes"], serde_json::Value::Null);
    assert_eq!(set.record["issuer"], "subc");
    assert_eq!(set.record["subject"], json!({"guard":"a","key":"/limit"}));
    // Planning stores nothing.
    assert!(owner.fleet_status(None).unwrap().is_empty());

    // A pending, unapproved edit of the user file is not swept into the fleet commit.
    std::fs::write(user_file(&rig), br#"{"local":3,"limit":4}"#).unwrap();
    let before = owner.history().unwrap().0.len();
    assert_eq!(
        state(&deliver(&owner, &device, &[&set])),
        (FleetRecordState::Applied, None)
    );
    let history = owner.history().unwrap().0;
    assert_eq!(history.len(), before + 1);
    let fleet_generation = history.last().unwrap();
    // A store holding fleet generations refuses a downgrade below this release.
    assert_eq!(
        owner
            .inner
            .lock()
            .unwrap()
            .store
            .loaded_admission_state()
            .1
            .min_daemon_version
            .as_deref(),
        Some("0.66.0")
    );
    assert_eq!(
        fleet_generation.approval_channel,
        subc_config::ApprovalChannel::FleetRecord
    );
    let view = module_view(&owner);
    assert_eq!(view.generation, fleet_generation.id);
    assert_eq!(view.effective["limit"], 7);
    assert_eq!(view.effective["local"], 2);
    assert_eq!(view.sources["/limit"], subc_config::Layer::Fleet);
    assert_eq!(view.layers[0].layer, ConfigLayer::Fleet);
    assert_eq!(
        view.layers[0].bytes.as_deref(),
        Some(&br#"{"limit":7}"#[..])
    );
    assert_eq!(
        view.layers[1].bytes.as_deref(),
        Some(&br#"{"local":2}"#[..])
    );

    // Delivering the same record again changes nothing.
    assert_eq!(
        state(&deliver(&owner, &device, &[&set])),
        (FleetRecordState::Applied, None)
    );
    assert_eq!(owner.history().unwrap().0.len(), before + 1);

    // This computer's own setting wins over the fleet value.
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let local = user_plan(&owner, fleet_generation.id, 2);
    approve(&owner, &local);
    let view = module_view(&owner);
    assert_eq!(view.effective["limit"], 2);
    assert_eq!(view.layers[0].layer, ConfigLayer::Fleet);
    assert_eq!(
        state(&deliver(&owner, &device, &[&set])),
        (FleetRecordState::AppliedOverridden, None)
    );
    let status = owner.fleet_status(Some("a".into())).unwrap();
    assert_eq!(status.len(), 1);
    assert_eq!(status[0].state, FleetRecordState::AppliedOverridden);
    assert_eq!(status[0].overridden, vec!["/limit".to_owned()]);
    assert_eq!(status[0].record_id, set.record["id"]);

    // Clearing chains to the held record and removes the fleet layer.
    let clear = fleet_plan(&owner, json!({"remove": true}));
    assert_eq!(clear.record["generation"], 2);
    assert_eq!(clear.record["supersedes"], set.record["id"]);
    assert_eq!(
        state(&deliver(&owner, &device, &[&clear])),
        (FleetRecordState::Applied, None)
    );
    let view = module_view(&owner);
    assert_eq!(view.effective["limit"], 2);
    assert!(view
        .layers
        .iter()
        .all(|layer| layer.layer != ConfigLayer::Fleet));
    let status = owner.fleet_status(None).unwrap();
    assert_eq!(
        (
            status[0].state,
            status[0].generation,
            status[0].overridden.len()
        ),
        (FleetRecordState::Applied, 2, 0)
    );
}

#[test]
fn config_fleet_unstamped_applies_live_and_hints_the_module() {
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-unstamped");
    rig.declare(&owner, 10);
    let device = TestDevice::new(1);
    assert!(deliver(&owner, &device, &[]).results.is_empty());
    let set = fleet_plan(&owner, json!({"set": 6}));
    assert_eq!(
        state(&deliver(&owner, &device, &[&set])),
        (FleetRecordState::Applied, None)
    );
    assert!(owner.take_unstamp_hint(ConnectionId::new(10)).unwrap());
    let view = module_view(&owner);
    assert_eq!(view.effective["limit"], 6);
    assert_eq!(view.sources["/limit"], subc_config::Layer::Fleet);
    assert!(owner.history().unwrap().0.is_empty());
}

#[test]
fn config_fleet_views_without_fleet_values_are_unchanged() {
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-absent");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let before = serde_json::to_vec(&module_view(&owner)).unwrap();
    let device = TestDevice::new(1);
    assert!(deliver(&owner, &device, &[]).results.is_empty());
    assert_eq!(serde_json::to_vec(&module_view(&owner)).unwrap(), before);
}

fn show_through_fleet_sample(owner: &RuntimeOwner) -> serde_json::Value {
    let request = json!({"op":"config.show", "module_id":"a", "through":"fleet"});
    let ConfigControlRequest::Show {
        module_id,
        project_id: None,
        through,
    } = serde_json::from_value(request.clone()).unwrap()
    else {
        panic!("expected a module settings request");
    };
    let reply = owner
        .settings_show(
            BTreeSet::from([module_id.clone()]),
            module_id,
            through,
            &BTreeSet::new(),
            "linux",
        )
        .unwrap();
    json!({"request": request, "reply": reply})
}

#[test]
fn config_show_through_fleet_includes_applied_value_over_defaults() {
    use crate::config_gate::fleet::{subject::FleetValue, test_support::vector};
    let mut rig = rig();
    rig.declaration.schema["properties"]["limits"] = json!({
        "type":"object", "description":"Limits", "x-ck-fleet":true,
        "unevaluatedProperties":false,
        "properties":{
            "soft":{"type":"integer", "description":"Soft limit", "default":1},
            "hard":{"type":"integer", "description":"Hard limit", "default":10}
        }
    });
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("show-through-fleet-applied");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    assert_eq!(
        deliver_one(
            &owner,
            "/limits",
            FleetValue::Set(json!({"soft":7})),
            1,
            None,
            'a'
        )
        .unwrap(),
        (FleetRecordState::Applied, None)
    );

    let sample = show_through_fleet_sample(&owner);
    let reply = &sample["reply"];
    assert_eq!(reply["effective"]["limits"], json!({"soft":7,"hard":10}));
    assert_eq!(
        reply["effective"]["limits"],
        module_view(&owner).effective["limits"]
    );
    assert_eq!(reply["effective"]["local"], 1);
    assert_eq!(reply["sources"]["/limits/soft"], "fleet");
    assert_eq!(reply["sources"]["/limits/hard"], "default");
    assert_eq!(reply["layers"].as_array().unwrap().len(), 2);
    assert_eq!(reply["layers"][0]["layer"], "default");
    assert_eq!(
        reply["layers"][1],
        json!({"layer":"fleet", "document":{"limits":{"soft":7}}})
    );
    vector("fleet-show-through-fleet.json", &sample);
}

#[test]
fn config_show_through_fleet_without_applied_value_shows_default() {
    use crate::config_gate::fleet::test_support::vector;
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"limit":9}"#).unwrap();
    let owner = rig.owner("show-through-fleet-default");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    assert_eq!(module_view(&owner).effective["limit"], 9);

    let sample = show_through_fleet_sample(&owner);
    let reply = &sample["reply"];
    assert_eq!(reply["effective"]["limit"], 1);
    assert_eq!(reply["sources"]["/limit"], "default");
    assert_eq!(reply["layers"].as_array().unwrap().len(), 1);
    assert_eq!(reply["layers"][0]["layer"], "default");
    vector("fleet-show-through-fleet-default.json", &sample);
}

#[test]
fn config_fleet_show_and_status_vectors_match_the_samples() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use cortexkit_fleet_records::Record;
    use sha2::{Digest as _, Sha256};

    use crate::config_gate::fleet::{plan, subject::FleetValue, test_support};
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-vectors");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let device = TestDevice::new(1);
    let planned = plan::plan(
        plan::PlannedSetting {
            fleet_id: test_support::FLEET,
            module: "a",
            pointer: "/limit",
            value: FleetValue::Set(json!(9)),
            issued_at_ms: test_support::NOW_MS,
            id: test_support::id('a'),
        },
        None,
    )
    .unwrap();
    let planned_bytes = URL_SAFE_NO_PAD.decode(&planned.record_b64url).unwrap();
    let held_digest = format!("{:x}", Sha256::digest(planned_bytes));
    let response = deliver(&owner, &device, &[&planned]);
    assert_eq!(state(&response), (FleetRecordState::Applied, None));
    let show = owner
        .settings_show(
            BTreeSet::from(["a".to_owned()]),
            "a".into(),
            None,
            &BTreeSet::new(),
            "linux",
        )
        .unwrap();
    test_support::vector(
        "fleet-show.json",
        &json!({"request": {"op": "config.show", "module_id": "a"}, "reply": show}),
    );
    // A newer value this module refuses waits behind the applied one.
    let (newer, newer_payload) = test_support::setting(
        "a",
        "/limit",
        &FleetValue::Set(json!(-1)),
        2,
        Some(&test_support::id('a')),
        &test_support::id('b'),
    );
    let signed = device.sign(&newer, &newer_payload);
    let pending_bytes = Record::Setting(newer).canonical_bytes().unwrap();
    let pending_digest = format!("{:x}", Sha256::digest(pending_bytes));
    let response = owner
        .fleet_deliver(
            Some(MACHINE),
            request(vec![device.row(1, None)], vec![signed]),
        )
        .unwrap();
    assert_eq!(
        state(&response),
        (FleetRecordState::Refused, Some("value_invalid".into()))
    );
    let subjects = owner.fleet_status(Some("a".into())).unwrap();
    let [held] = subjects.as_slice() else {
        panic!("expected one held fleet subject");
    };
    assert_eq!(held.record_digest, Some(held_digest));
    assert_eq!(
        held.pending.as_ref().unwrap().record_digest,
        Some(pending_digest)
    );
    test_support::vector(
        "fleet-status.json",
        &json!({
            "request": {"op": "config.fleet_status", "module_id": "a"},
            "reply": subc_control::config::ConfigControlResponse::FleetStatus { subjects },
        }),
    );
}

/// Deliver one fixed `limit = 9` record for module `a`.
fn deliver_fixed(owner: &RuntimeOwner, device: &TestDevice) -> FleetDeliverResponse {
    use crate::config_gate::fleet::{subject::FleetValue, test_support};
    let (record, payload) = test_support::setting(
        "a",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &test_support::id('a'),
    );
    owner
        .fleet_deliver(
            Some(MACHINE),
            request(
                vec![device.row(1, None)],
                vec![device.sign(&record, &payload)],
            ),
        )
        .unwrap()
}

fn status_state(owner: &RuntimeOwner) -> (FleetRecordState, Option<String>) {
    let status = owner.fleet_status(Some("a".into())).unwrap();
    (status[0].state, status[0].reason.clone())
}

fn store_revision(owner: &RuntimeOwner) -> u64 {
    owner.inner.lock().unwrap().store.loaded_status().revision
}

#[test]
fn config_fleet_unstamped_waiting_setting_applies_when_the_module_declares() {
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-recheck-unstamped");
    let device = TestDevice::new(1);
    assert_eq!(
        state(&deliver_fixed(&owner, &device)),
        (FleetRecordState::Waiting, Some("guard_unavailable".into()))
    );
    // The module declares; no further delivery arrives.
    rig.declare(&owner, 10);
    assert_eq!(status_state(&owner), (FleetRecordState::Applied, None));
    assert!(owner.take_unstamp_hint(ConnectionId::new(10)).unwrap());
    let view = module_view(&owner);
    assert_eq!(view.effective["limit"], 9);
    assert_eq!(view.sources["/limit"], subc_config::Layer::Fleet);
}

#[test]
fn config_fleet_stamped_waiting_setting_applies_when_its_declaration_is_approved() {
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-recheck-stamped");
    rig.stamp(&owner);
    let device = TestDevice::new(1);
    assert_eq!(
        state(&deliver_fixed(&owner, &device)),
        (FleetRecordState::Waiting, Some("guard_unavailable".into()))
    );
    // Declaring alone approves nothing on a stamped install: nothing changes.
    let generations = owner.history().unwrap().0.len();
    let revision = store_revision(&owner);
    rig.declare(&owner, 10);
    assert_eq!(
        status_state(&owner),
        (FleetRecordState::Waiting, Some("guard_unavailable".into()))
    );
    assert_eq!(owner.history().unwrap().0.len(), generations);
    assert_eq!(store_revision(&owner), revision);

    // Approving the module's declaration lets the waiting setting apply.
    let prepared = owner.prepare(PlanKind::Change).unwrap();
    let plan = owner.finish_plan(prepared, daemon_review).unwrap();
    approve(&owner, &plan);
    assert_eq!(status_state(&owner), (FleetRecordState::Applied, None));
    let history = owner.history().unwrap().0;
    assert_eq!(
        history.last().unwrap().approval_channel,
        subc_config::ApprovalChannel::FleetRecord
    );
    let view = module_view(&owner);
    assert_eq!(view.effective["limit"], 9);
    assert_eq!(view.layers[0].layer, ConfigLayer::Fleet);
}

#[test]
fn config_fleet_declare_that_changes_nothing_commits_nothing() {
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-recheck-unchanged");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let device = TestDevice::new(1);
    assert_eq!(
        state(&deliver_fixed(&owner, &device)),
        (FleetRecordState::Applied, None)
    );
    let generations = owner.history().unwrap().0.len();
    let revision = store_revision(&owner);
    owner
        .declare(ConnectionId::new(11), "a", rig.declaration.clone(), true)
        .unwrap();
    assert_eq!(status_state(&owner), (FleetRecordState::Applied, None));
    assert_eq!(owner.history().unwrap().0.len(), generations);
    assert_eq!(store_revision(&owner), revision);
}

fn held_state(owner: &RuntimeOwner) -> FleetRecordState {
    owner
        .inner
        .lock()
        .unwrap()
        .store
        .loaded_fleet_settings()
        .unwrap()
        .rows
        .values()
        .next()
        .unwrap()
        .state
}

/// Setup reserves the name of every module it installs, so a reserved module
/// must take the settings that it marks itself.
#[test]
fn config_fleet_a_reserved_module_takes_the_settings_it_marks() {
    let rig = rig();
    let program = rig.path.join("program");
    std::fs::write(
        rig.path.join("subc.jsonc"),
        serde_json::to_vec(&json!({"version":1,"modules":{
            "a":{"program":program,"registration_channel":true,"reserved":true}
        }}))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(user_file(&rig), b"{}").unwrap();
    let owner = rig.owner("fleet-reserved-marked");
    rig.declare(&owner, 10);
    let device = TestDevice::new(1);
    assert_eq!(
        state(&deliver_fixed(&owner, &device)),
        (FleetRecordState::Applied, None)
    );
    fleet_plan(&owner, json!({"set": 7}));
    rig.stamp(&owner);
    assert_eq!(status_state(&owner), (FleetRecordState::Applied, None));
}

#[test]
fn config_fleet_connected_devices_and_the_service_take_no_fleet_settings() {
    use crate::config_gate::fleet::{subject::FleetValue, test_support};
    let rig = rig();
    let owner = rig.owner("fleet-excluded");
    for module in ["callosum", "daemon", "subc"] {
        let device = TestDevice::new(1);
        let value = FleetValue::Set(json!(9));
        let id = test_support::id('a');
        let (record, payload) = test_support::setting(module, "/limit", &value, 1, None, &id);
        let delivered = request(
            vec![device.row(1, None)],
            vec![device.sign(&record, &payload)],
        );
        let response = owner.fleet_deliver(Some(MACHINE), delivered).unwrap();
        assert_eq!(
            state(&response),
            (FleetRecordState::Refused, Some("not_fleet_setting".into())),
            "{module}"
        );
    }
    assert!(owner.fleet_status(None).unwrap().is_empty());
}

#[test]
fn config_fleet_unstamped_settings_edit_changes_the_report_not_the_row() {
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-edit-report");
    rig.declare(&owner, 10);
    let device = TestDevice::new(1);
    assert_eq!(
        state(&deliver_fixed(&owner, &device)),
        (FleetRecordState::Applied, None)
    );
    let revision = store_revision(&owner);
    // A settings edit on this computer now sets the fleet setting: no fleet
    // row is checked again or rewritten, only the report changes.
    let plan = user_plan(&owner, 0, 2);
    assert!(owner.apply_unstamped_edits(&plan.digest).unwrap().is_some());
    assert_eq!(held_state(&owner), FleetRecordState::Applied);
    assert_eq!(store_revision(&owner), revision);
    assert_eq!(
        status_state(&owner),
        (FleetRecordState::AppliedOverridden, None)
    );
    assert_eq!(module_view(&owner).effective["limit"], 2);
}

#[test]
fn config_fleet_rows_alone_raise_the_store_floor_and_need_a_machine_id() {
    let rig = rig();
    let owner = rig.owner("fleet-floor");
    let device = TestDevice::new(1);
    assert_eq!(
        owner
            .fleet_deliver(None, request(vec![device.row(1, None)], Vec::new()))
            .unwrap_err()
            .code,
        "config_unavailable"
    );
    // A waiting row and no generation: the floor still rises.
    assert_eq!(
        state(&deliver_fixed(&owner, &device)),
        (FleetRecordState::Waiting, Some("guard_unavailable".into()))
    );
    assert_eq!(
        owner
            .inner
            .lock()
            .unwrap()
            .store
            .loaded_admission_state()
            .1
            .min_daemon_version
            .as_deref(),
        Some("0.66.0")
    );
}

#[test]
fn config_fleet_store_holds_each_value_once_and_within_its_budget() {
    use crate::config_gate::fleet::{decide::MAX_FLEET_BYTES, subject::FleetValue, test_support};
    let rig = rig();
    let owner = rig.owner("fleet-budget");
    let device = TestDevice::new(1);
    // Large values for modules not installed here: rows that wait, unchecked.
    let large = FleetValue::Set(json!("x".repeat(60_000)));
    let mut full = 0;
    for batch in 0..2 {
        let records = (0..64)
            .map(|index| {
                let number = batch * 64 + index;
                let (record, payload) = test_support::setting(
                    &format!("absent-{}", number % 4),
                    &format!("/setting{number}"),
                    &large,
                    1,
                    None,
                    &format!("{number:032x}"),
                );
                device.sign(&record, &payload)
            })
            .collect();
        let response = owner
            .fleet_deliver(Some(MACHINE), request(vec![device.row(1, None)], records))
            .unwrap();
        full += response
            .results
            .iter()
            .filter(|result| result.reason.as_deref() == Some("fleet_rows_full"))
            .count();
    }
    assert!(full > 0, "the budget refused nothing");
    let stored = {
        let state = owner.inner.lock().unwrap();
        serde_json::to_vec(state.store.loaded_fleet_settings().unwrap()).unwrap()
    };
    assert!(
        stored.len() <= MAX_FLEET_BYTES,
        "{} bytes stored",
        stored.len()
    );
    assert!(
        !String::from_utf8_lossy(&stored).contains("\"value\""),
        "rows store the decoded value as well as the payload"
    );
}

#[test]
fn config_fleet_unstamped_delivery_answers_busy_when_its_facts_keep_moving() {
    let rig = rig();
    let owner = rig.owner("fleet-busy");
    rig.declare(&owner, 10);
    let device = TestDevice::new(1);
    let moves = std::cell::Cell::new(100);
    super::runtime_fleet::AFTER_FLEET_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |owner: &RuntimeOwner| {
            // A declaration changes while the files are read.
            moves.set(moves.get() + 1);
            let mut state = owner.lock().unwrap();
            state
                .active_declarations
                .insert("moving".into(), ConnectionId::new(moves.get()));
        }));
    });
    let error = owner
        .fleet_deliver(
            Some(MACHINE),
            request(vec![device.row(1, None)], Vec::new()),
        )
        .unwrap_err();
    super::runtime_fleet::AFTER_FLEET_READ.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(error.code, "config_busy");
}

#[test]
fn config_fleet_status_lists_subjects_of_modules_not_installed() {
    use crate::config_gate::fleet::{subject::FleetValue, test_support};
    let rig = rig();
    let owner = rig.owner("fleet-status-uninstalled");
    rig.declare(&owner, 10);
    let device = TestDevice::new(1);
    let (record, payload) = test_support::setting(
        "uninstalled",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &test_support::id('a'),
    );
    owner
        .fleet_deliver(
            Some(MACHINE),
            request(
                vec![device.row(1, None)],
                vec![device.sign(&record, &payload)],
            ),
        )
        .unwrap();
    for scope in [None, Some("uninstalled".to_owned())] {
        let status = owner.fleet_status(scope).unwrap();
        let [subject] = status.as_slice() else {
            panic!("expected one subject: {status:?}");
        };
        assert_eq!(subject.module_id, "uninstalled");
        assert_eq!(
            (subject.state, subject.reason.as_deref()),
            (FleetRecordState::Waiting, Some("guard_unavailable"))
        );
    }
}

/// `rig()` with a fleet-marked union `choice` (variants `a` and `b`).
fn union_rig() -> Rig {
    let mut rig = rig();
    let branch = |tag: &str, member: &str| {
        json!({
            "type": "object", "unevaluatedProperties": false, "required": ["kind"],
            "properties": {
                "kind": {"type": "string", "const": tag, "description": "Kind", "default": tag},
                member: {"type": "integer", "description": "Member", "default": 1}
            }
        })
    };
    rig.declaration.schema["properties"]["choice"] = json!({
        "description": "Choice", "x-ck-fleet": true,
        "oneOf": [branch("a", "left"), branch("b", "right")],
        "default": {"kind": "a", "left": 1}
    });
    rig
}

/// Deliver one signed record for module `a` and return its answer.
fn deliver_one(
    owner: &RuntimeOwner,
    pointer: &str,
    value: crate::config_gate::fleet::subject::FleetValue,
    generation: u64,
    supersedes: Option<char>,
    record: char,
) -> Result<(FleetRecordState, Option<String>)> {
    use crate::config_gate::fleet::test_support;
    let device = TestDevice::new(1);
    let supersedes = supersedes.map(test_support::id);
    let (setting, payload) = test_support::setting(
        "a",
        pointer,
        &value,
        generation,
        supersedes.as_deref(),
        &test_support::id(record),
    );
    let response = owner.fleet_deliver(
        Some(MACHINE),
        request(
            vec![device.row(1, None)],
            vec![device.sign(&setting, &payload)],
        ),
    )?;
    Ok(state(&response))
}

fn subject_status(
    owner: &RuntimeOwner,
    pointer: &str,
) -> (String, FleetRecordState, Option<String>) {
    let status = owner.fleet_status(Some("a".into())).unwrap();
    let subject = status
        .iter()
        .find(|subject| subject.pointer == pointer)
        .unwrap();
    (
        subject.record_id.clone(),
        subject.state,
        subject.reason.clone(),
    )
}

#[test]
fn config_fleet_unstamped_clear_leaves_the_person_s_copy_in_place() {
    use crate::config_gate::fleet::{subject::FleetValue, test_support::id};
    let rig = union_rig();
    std::fs::write(user_file(&rig), b"{}").unwrap();
    let owner = rig.owner("fleet-clear-copy");
    rig.declare(&owner, 10);
    let choice = FleetValue::Set(json!({"kind": "b", "right": 2}));
    assert_eq!(
        deliver_one(&owner, "/choice", choice, 1, None, 'a').unwrap(),
        (FleetRecordState::Applied, None)
    );
    // The person's first edit writes a copy of the shared value with the
    // edit, as the app does: the whole setting is now theirs.
    std::fs::write(user_file(&rig), br#"{"choice":{"kind":"b","right":5}}"#).unwrap();
    assert_eq!(
        subject_status(&owner, "/choice"),
        (id('a'), FleetRecordState::AppliedOverridden, None)
    );
    // A clear is never refused for what this computer has, and it leaves
    // the person's copy as it is.
    assert_eq!(
        deliver_one(&owner, "/choice", FleetValue::Clear, 2, Some('a'), 'c').unwrap(),
        (FleetRecordState::Applied, None)
    );
    let view = module_view(&owner);
    assert_eq!(view.effective["choice"], json!({"kind": "b", "right": 5}));
}

#[test]
fn config_fleet_stamped_publication_commits_rows_and_views_together_or_not_at_all() {
    use crate::config_gate::fleet::subject::FleetValue;
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-atomic");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let generations = owner.history().unwrap().0.len();
    super::runtime_fleet::FAIL_FLEET_GENERATION.with(|fail| fail.set(true));
    let error = deliver_one(&owner, "/limit", FleetValue::Set(json!(9)), 1, None, 'a').unwrap_err();
    super::runtime_fleet::FAIL_FLEET_GENERATION.with(|fail| fail.set(false));
    assert_eq!(error.code, "config_unavailable");
    let state = owner.inner.lock().unwrap();
    assert!(state.store.loaded_fleet_settings().is_none());
    drop(state);
    assert_eq!(owner.history().unwrap().0.len(), generations);
}

#[test]
fn config_fleet_unstamped_hand_edit_inside_the_setting_takes_it_and_removing_it_gives_it_back() {
    use crate::config_gate::fleet::{subject::FleetValue, test_support::id};
    use crate::config_gate::runtime::unstamped::UserFileWatch;
    let rig = union_rig();
    std::fs::write(user_file(&rig), b"{}").unwrap();
    let owner = rig.owner("fleet-hand-edit");
    rig.declare(&owner, 10);
    let mut watch = UserFileWatch::default();
    owner
        .poll_user_file(ConnectionId::new(10), "a", &mut watch)
        .unwrap();
    let choice = FleetValue::Set(json!({"kind": "b", "right": 2}));
    assert_eq!(
        deliver_one(&owner, "/choice", choice, 1, None, 'a').unwrap(),
        (FleetRecordState::Applied, None)
    );
    // A hand edit of a member of the default variant: the fleet's variant is
    // left out, so the edit is valid and is the person's value.
    std::fs::write(user_file(&rig), br#"{"choice":{"left":5}}"#).unwrap();
    owner
        .poll_user_file(ConnectionId::new(10), "a", &mut watch)
        .unwrap();
    assert_eq!(
        subject_status(&owner, "/choice"),
        (id('a'), FleetRecordState::AppliedOverridden, None)
    );
    assert_eq!(
        module_view(&owner).effective["choice"],
        json!({"kind": "a", "left": 5})
    );
    // Removing the last local value inside the setting gives the fleet value
    // back, without any new record.
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    owner
        .poll_user_file(ConnectionId::new(10), "a", &mut watch)
        .unwrap();
    assert_eq!(
        subject_status(&owner, "/choice"),
        (id('a'), FleetRecordState::Applied, None)
    );
    assert_eq!(
        module_view(&owner).effective["choice"],
        json!({"kind": "b", "right": 2})
    );
}

#[test]
fn config_fleet_share_of_the_store_is_counted_with_its_generations() {
    use crate::config_gate::fleet::subject::FleetValue;
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-share");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let generations = owner.history().unwrap().0.len();
    // A share too small for the generation the delivery would add.
    crate::config_store::FLEET_STORE_BYTES_FOR_TEST.with(|limit| limit.set(Some(1_024)));
    let refused = deliver_one(&owner, "/limit", FleetValue::Set(json!(9)), 1, None, 'a');
    crate::config_store::FLEET_STORE_BYTES_FOR_TEST.with(|limit| limit.set(None));
    assert!(refused.is_err());
    assert!(owner
        .inner
        .lock()
        .unwrap()
        .store
        .loaded_fleet_settings()
        .is_none());
    assert_eq!(owner.history().unwrap().0.len(), generations);
}

#[test]
fn config_fleet_plan_refuses_a_value_too_large_to_deliver() {
    let mut rig = rig();
    rig.declaration.schema["properties"]["note"] =
        json!({"type": "string", "description": "Note", "default": "", "x-ck-fleet": true});
    std::fs::write(user_file(&rig), b"{}").unwrap();
    let owner = rig.owner("fleet-plan-size");
    rig.declare(&owner, 10);
    // The fleet becomes known with a first delivery.
    let device = TestDevice::new(1);
    owner
        .fleet_deliver(
            Some(MACHINE),
            request(vec![device.row(1, None)], Vec::new()),
        )
        .unwrap();
    let large = "x".repeat(crate::config_gate::fleet::decide::MAX_PAYLOAD_BYTES);
    let error = owner
        .fleet_plan(
            Some(MACHINE),
            vec![edit("fleet", "/note", json!({ "set": large }))],
        )
        .unwrap_err();
    assert_eq!(error.code, "value_invalid");
}

#[test]
fn config_fleet_local_value_saved_before_the_first_record_reports_overridden_until_removed() {
    let rig = rig();
    // The person set the value before the fleet had any record for it.
    std::fs::write(user_file(&rig), br#"{"limit":2}"#).unwrap();
    let owner = rig.owner("fleet-local-first");
    rig.declare(&owner, 10);
    let device = TestDevice::new(1);
    assert_eq!(
        state(&deliver_fixed(&owner, &device)),
        (FleetRecordState::AppliedOverridden, None)
    );
    let status = owner.fleet_status(Some("a".into())).unwrap();
    assert_eq!(
        (status[0].pointer.as_str(), status[0].overridden.clone()),
        ("/limit", vec!["/limit".to_owned()])
    );
    assert_eq!(module_view(&owner).effective["limit"], 2);
    // Removing the last local value flips the result, with no new record.
    std::fs::write(user_file(&rig), b"{}").unwrap();
    assert_eq!(status_state(&owner), (FleetRecordState::Applied, None));
    assert_eq!(module_view(&owner).effective["limit"], 9);
}

#[test]
fn config_fleet_a_map_marked_as_one_unit_is_named_by_its_pointer() {
    use crate::config_gate::fleet::{subject::FleetValue, test_support::id};
    let mut rig = rig();
    rig.declaration.schema["properties"]["scopes"] = json!({
        "type": "object", "description": "Limits by scope", "unevaluatedProperties": false,
        "default": {}, "x-ck-fleet": true,
        "patternProperties": {".*": {"type": "integer", "description": "Limit", "x-ck-required": false}}
    });
    std::fs::write(user_file(&rig), b"{}").unwrap();
    let owner = rig.owner("fleet-map");
    rig.declare(&owner, 10);
    let shared = FleetValue::Set(json!({"p1": 3}));
    assert_eq!(
        deliver_one(&owner, "/scopes", shared, 1, None, 'a').unwrap(),
        (FleetRecordState::Applied, None)
    );
    assert_eq!(module_view(&owner).effective["scopes"], json!({"p1": 3}));
    // A local entry takes the whole map: the fleet's entries aren't mixed in.
    std::fs::write(user_file(&rig), br#"{"scopes":{"p2":1}}"#).unwrap();
    let status = owner.fleet_status(Some("a".into())).unwrap();
    let [subject] = status.as_slice() else {
        panic!("expected one subject: {status:?}");
    };
    assert_eq!(subject.pointer, "/scopes");
    assert_eq!(subject.record_id, id('a'));
    assert_eq!(subject.state, FleetRecordState::AppliedOverridden);
    assert_eq!(subject.overridden, vec!["/scopes/p2".to_owned()]);
    assert_eq!(module_view(&owner).effective["scopes"], json!({"p2": 1}));
}

#[test]
fn config_fleet_stamped_hand_edit_inside_a_fleet_variant_still_captures() {
    use crate::config_gate::fleet::subject::FleetValue;
    let rig = union_rig();
    std::fs::write(user_file(&rig), b"{}").unwrap();
    let owner = rig.owner("fleet-stamped-hand-edit");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let choice = FleetValue::Set(json!({"kind": "b", "right": 2}));
    assert_eq!(
        deliver_one(&owner, "/choice", choice, 1, None, 'a').unwrap(),
        (FleetRecordState::Applied, None)
    );
    // A hand edit of the default variant's member, captured for approval.
    std::fs::write(user_file(&rig), br#"{"choice":{"left":5}}"#).unwrap();
    let prepared = owner.prepare(PlanKind::Change).unwrap();
    assert_eq!(
        prepared.candidate.modules["a"].view.effective["choice"],
        json!({"kind": "a", "left": 5})
    );
}

/// The fleet records a plan's apply plan binds.
fn bound_records(plan: &ConfigPlanView) -> serde_json::Value {
    let mut bound = plan.plan.changeset.apply_plan["fleet_records"].clone();
    // The record digest is checked for shape and taken out.
    for binding in bound.as_array_mut().unwrap() {
        let digest = binding
            .as_object_mut()
            .unwrap()
            .remove("record_digest")
            .unwrap();
        assert_eq!(digest.as_str().map(str::len), Some(64), "{digest}");
    }
    bound
}

#[test]
fn config_fleet_stamped_plan_inside_a_fleet_setting_goes_stale_when_the_record_changes() {
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-plan-stale-stamped");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let device = TestDevice::new(1);
    assert!(deliver(&owner, &device, &[]).results.is_empty());
    let set = fleet_plan(&owner, json!({"set": 7}));
    deliver(&owner, &device, &[&set]);
    let generation = owner.history().unwrap().0.last().unwrap().id;
    // The app copies the shared value with the person's edit.
    let local = user_plan(&owner, generation, 2);
    assert_eq!(
        bound_records(&local),
        json!([{"module_id": "a", "pointer": "/limit", "record_id": set.record["id"],
            "generation": 1, "applies": true,
            "fleet_id": crate::config_gate::fleet::test_support::FLEET}])
    );
    // A newer shared value arrives while the plan waits.
    let newer = fleet_plan(&owner, json!({"set": 8}));
    deliver(&owner, &device, &[&newer]);
    let history = owner.history().unwrap().0.len();
    let error = (|| -> Result<u64> {
        owner.desktop_view_delivered(ConnectionId::new(7), &local)?;
        let challenge = owner.begin_approval(&local.digest, &Rig::facts())?;
        owner.finish_approval(
            challenge.attempt(),
            &Rig::facts(),
            ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
            2,
        )
    })()
    .unwrap_err();
    assert_eq!(error.code, "plan_stale", "{error}");
    assert_eq!(owner.history().unwrap().0.len(), history);
    assert_eq!(module_view(&owner).effective["limit"], 8);
}

#[test]
fn config_fleet_unstamped_plan_inside_a_fleet_setting_goes_stale_when_the_record_changes() {
    use crate::config_gate::fleet::{subject::FleetValue, test_support::id};
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-plan-stale-unstamped");
    rig.declare(&owner, 10);
    let device = TestDevice::new(1);
    assert_eq!(
        state(&deliver_fixed(&owner, &device)),
        (FleetRecordState::Applied, None)
    );
    let local = user_plan(&owner, 0, 2);
    assert_eq!(
        bound_records(&local),
        json!([{"module_id": "a", "pointer": "/limit", "record_id": id('a'),
            "generation": 1, "applies": true,
            "fleet_id": crate::config_gate::fleet::test_support::FLEET}])
    );
    assert_eq!(
        deliver_one(
            &owner,
            "/limit",
            FleetValue::Set(json!(8)),
            2,
            Some('a'),
            'b'
        )
        .unwrap(),
        (FleetRecordState::Applied, None)
    );
    let error = owner.apply_unstamped_edits(&local.digest).unwrap_err();
    assert_eq!(error.code, "plan_stale", "{error}");
    assert_eq!(
        std::fs::read(user_file(&rig)).unwrap(),
        br#"{"local":2}"#.to_vec()
    );
    // A plan made now binds the newer record and applies.
    let again = user_plan(&owner, 0, 2);
    assert!(owner
        .apply_unstamped_edits(&again.digest)
        .unwrap()
        .is_some());
}

#[test]
fn config_fleet_an_empty_local_map_entry_takes_the_marked_map() {
    use crate::config_gate::fleet::subject::FleetValue;
    let mut rig = rig();
    rig.declaration.schema["properties"]["models"] = json!({
        "type": "object", "description": "Models", "unevaluatedProperties": false,
        "default": {}, "x-ck-fleet": true,
        "patternProperties": {".*": {
            "type": "object", "description": "Model", "unevaluatedProperties": false,
            "properties": {"cap": {"type": "integer", "description": "Cap", "default": 1}}
        }}
    });
    std::fs::write(user_file(&rig), b"{}").unwrap();
    let owner = rig.owner("fleet-empty-entry");
    rig.declare(&owner, 10);
    let shared = FleetValue::Set(json!({"gpt": {"cap": 9}}));
    assert_eq!(
        deliver_one(&owner, "/models", shared, 1, None, 'a').unwrap(),
        (FleetRecordState::Applied, None)
    );
    // An empty entry is created by the merge: the map is the person's.
    std::fs::write(user_file(&rig), br#"{"models":{"local":{}}}"#).unwrap();
    let status = owner.fleet_status(Some("a".into())).unwrap();
    assert_eq!(
        (status[0].state, status[0].overridden.clone()),
        (
            FleetRecordState::AppliedOverridden,
            vec!["/models/local".to_owned()]
        )
    );
    assert_eq!(
        module_view(&owner).effective["models"],
        json!({"local": {"cap": 1}})
    );
}

#[test]
fn config_fleet_status_shows_a_newer_record_waiting_behind_the_held_one() {
    use crate::config_gate::fleet::{subject::FleetValue, test_support::id};
    let rig = rig();
    std::fs::write(user_file(&rig), b"{}").unwrap();
    let owner = rig.owner("fleet-pending-status");
    rig.declare(&owner, 10);
    assert_eq!(
        deliver_one(&owner, "/limit", FleetValue::Set(json!(9)), 1, None, 'a').unwrap(),
        (FleetRecordState::Applied, None)
    );
    // This module refuses the newer value (the schema has minimum 0).
    assert_eq!(
        deliver_one(
            &owner,
            "/limit",
            FleetValue::Set(json!(-1)),
            2,
            Some('a'),
            'b'
        )
        .unwrap(),
        (FleetRecordState::Refused, Some("value_invalid".into()))
    );
    let status = owner.fleet_status(Some("a".into())).unwrap();
    assert_eq!(
        (status[0].record_id.clone(), status[0].state),
        (id('a'), FleetRecordState::Applied)
    );
    let pending = status[0]
        .pending
        .as_ref()
        .expect("the newer record is shown");
    assert_eq!(
        (
            pending.record_id.clone(),
            pending.generation,
            pending.state,
            pending.reason.clone()
        ),
        (
            id('b'),
            2,
            FleetRecordState::Refused,
            Some("value_invalid".into())
        )
    );
    // A plan made here chains past it.
    let plan = fleet_plan(&owner, json!({"set": 3}));
    assert_eq!(
        (
            plan.record["generation"].clone(),
            plan.record["supersedes"].clone()
        ),
        (json!(3), json!(id('b')))
    );
}

#[test]
fn config_fleet_recheck_retries_a_busy_read() {
    let rig = rig();
    std::fs::write(user_file(&rig), b"{}").unwrap();
    let owner = rig.owner("fleet-recheck-retry");
    let device = TestDevice::new(1);
    assert_eq!(
        state(&deliver_fixed(&owner, &device)),
        (FleetRecordState::Waiting, Some("guard_unavailable".into()))
    );
    // The first read of the recheck races two declaration changes.
    let moves = std::cell::Cell::new(0u64);
    super::runtime_fleet::AFTER_FLEET_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |owner: &RuntimeOwner| {
            if moves.get() < 2 {
                moves.set(moves.get() + 1);
                let mut state = owner.lock().unwrap();
                state
                    .active_declarations
                    .insert("moving".into(), ConnectionId::new(100 + moves.get()));
            }
        }));
    });
    rig.declare(&owner, 10);
    super::runtime_fleet::AFTER_FLEET_READ.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(status_state(&owner), (FleetRecordState::Applied, None));
}

#[test]
fn config_fleet_an_approval_counts_the_size_of_unchanged_rows_once() {
    use crate::config_gate::fleet::decide::ROW_BOUNDS_FOR_TEST;

    let rig = rig();
    std::fs::write(user_file(&rig), b"{}").unwrap();
    let owner = rig.owner("fleet-recheck-count");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let device = TestDevice::new(1);
    deliver(&owner, &device, &[]);
    let set = fleet_plan(&owner, json!({"set": 7}));
    deliver(&owner, &device, &[&set]);
    // Rows of modules that aren't installed here wait for them.
    let held = {
        let mut state = owner.lock().unwrap();
        let mut rows = state.store.loaded_fleet_settings().unwrap().clone();
        let applied = rows.rows.values().next().unwrap().clone();
        for index in 0..100 {
            let mut row = applied.clone();
            row.module_id = format!("absent-{}", index % 50);
            row.state = FleetRecordState::Waiting;
            row.reason = Some("guard_unavailable".into());
            rows.rows.insert(format!("{index:032x}"), row);
        }
        state
            .store
            .commit_fleet_settings(Some(rows.clone()), vec![], 2)
            .unwrap();
        rows
    };

    let generation = owner.history().unwrap().0.last().unwrap().id;
    let plan = user_plan(&owner, generation, 2);
    ROW_BOUNDS_FOR_TEST.with(|count| count.set(0));
    approve(&owner, &plan);

    assert_eq!(ROW_BOUNDS_FOR_TEST.with(std::cell::Cell::get), 101);
    let state = owner.lock().unwrap();
    assert_eq!(state.store.loaded_fleet_settings(), Some(&held));
}

#[test]
fn config_fleet_tombstones_alone_raise_the_store_floor() {
    use crate::config_gate::fleet::test_support::{id, FLEET};
    let rig = rig();
    let owner = rig.owner("fleet-tombstone-floor");
    let mut rows = crate::config_store::FleetSettings {
        fleet_id: FLEET.into(),
        ..Default::default()
    };
    rows.bury_rank(FLEET, "subject", 1, &id('a'));
    let mut state = owner.inner.lock().unwrap();
    state
        .store
        .commit_fleet_settings(Some(rows), Vec::new(), 0)
        .unwrap();
    assert_eq!(
        state
            .store
            .loaded_admission_state()
            .1
            .min_daemon_version
            .as_deref(),
        Some("0.66.0")
    );
}
