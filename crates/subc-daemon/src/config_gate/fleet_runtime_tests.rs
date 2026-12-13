//! Fleet settings through the runtime owner: plan, sign, deliver, the
//! module's merged view, a local override, and a clear.

use super::*;
use crate::config_gate::fleet::test_support::{request, TestDevice, MACHINE};
use subc_control::config::{ConfigEdit, ConfigFleetPlan, ConfigPlanView};
use subc_protocol::config::ConfigLayer;
use subc_protocol::fleet_settings::{FleetDeliverResponse, FleetRecordState};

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
    assert_eq!(set.record["issuer"], MACHINE);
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
        Some("0.64.13")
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

#[test]
fn config_fleet_show_and_status_vectors_match_the_samples() {
    use crate::config_gate::fleet::{subject::FleetValue, test_support};
    let rig = rig();
    std::fs::write(user_file(&rig), br#"{"local":2}"#).unwrap();
    let owner = rig.owner("fleet-vectors");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let device = TestDevice::new(1);
    let (record, payload) = test_support::setting(
        "a",
        "/limit",
        &FleetValue::Set(json!(9)),
        1,
        None,
        &test_support::id('a'),
    );
    let response = owner
        .fleet_deliver(
            Some(MACHINE),
            request(
                vec![device.row(1, None)],
                vec![device.sign(&record, &payload)],
            ),
        )
        .unwrap();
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
    let subjects = owner.fleet_status(Some("a".into())).unwrap();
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
