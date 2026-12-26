//! Workspace and project edits inside a fleet setting bind the fleet record
//! they were planned against, on both commit paths.

use super::*;
use crate::config_gate::fleet::{
    subject::FleetValue,
    test_support::{id, request, setting, TestDevice, MACHINE},
};
use subc_control::config::ConfigEdit;
use subc_protocol::fleet_settings::FleetRecordState;

/// A capture rig whose `limit` is marked for fleet values.
fn fleet_rig(stamped: bool) -> CaptureRig {
    CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), stamped, |declaration| {
        let limit = &mut declaration.schema["properties"]["limit"];
        limit.as_object_mut().unwrap().remove("x-ck-bound");
        limit["x-ck-fleet"] = json!(true);
    })
}

/// Deliver one signed `limit` record and return its answer.
fn deliver(
    rig: &CaptureRig,
    value: u64,
    generation: u64,
    supersedes: Option<char>,
    record: char,
) -> FleetRecordState {
    let device = TestDevice::new(1);
    let supersedes = supersedes.map(id);
    let (setting, payload) = setting(
        "a",
        "/limit",
        &FleetValue::Set(json!(value)),
        generation,
        supersedes.as_deref(),
        &id(record),
    );
    let response = rig
        .owner
        .fleet_deliver(
            Some(MACHINE),
            request(
                vec![device.row(1, None)],
                vec![device.sign(&setting, &payload)],
            ),
        )
        .unwrap();
    response.results[0].state
}

fn project_edit(value: u64) -> ConfigEdit {
    serde_json::from_value(json!({
        "module_id": "a", "layer": "project", "project_id": "P", "path": "/limit", "set": value
    }))
    .unwrap()
}

async fn plan_project_edit(rig: &CaptureRig, value: u64) -> ConfigPlanView {
    let base = {
        let mut state = rig.owner.lock().unwrap();
        state
            .store
            .body()
            .map(|body| crate::config_gate::module_base_generation(body, "a"))
            .unwrap_or(0)
    };
    let prepared = rig
        .owner
        .prepare_control_edits(
            BTreeMap::from([("a".into(), base)]),
            vec![project_edit(value)],
        )
        .await
        .unwrap();
    finish(&rig.owner, prepared)
}

/// The fleet records a plan's apply plan binds, each with its record digest
/// checked for shape and taken out.
fn bound(view: &ConfigPlanView) -> serde_json::Value {
    let mut bound = view.plan.changeset.apply_plan["fleet_records"].clone();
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

/// Replace a settings file that was last changed `age` seconds ago. The poll
/// reads a file that changed just now again for safety.
fn write_aged(path: &Path, text: &str, age: u64) {
    std::fs::write(path, text).unwrap();
    let modified = std::time::SystemTime::now() - Duration::from_secs(age);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
}

/// The fleet layer comes before the user's layer, so a look at the first one
/// alone misses a change of the user's file.
#[tokio::test]
async fn fleet_value_does_not_hide_a_user_change_from_the_project_check() {
    let rig =
        CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), false, |declaration| {
            declaration.schema["properties"]["other"] = json!({
                "type": "integer", "description": "Other", "default": 1, "x-ck-fleet": true
            });
        });
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", None, &[&project])]);
    write_aged(&write_layer(&project, 6), r#"{"limit":6}"#, 40);
    let device = TestDevice::new(1);
    let value = FleetValue::Set(json!(2));
    let (setting, payload) = setting("a", "/other", &value, 1, None, &id('a'));
    let response = rig
        .owner
        .fleet_deliver(
            Some(MACHINE),
            request(
                vec![device.row(1, None)],
                vec![device.sign(&setting, &payload)],
            ),
        )
        .unwrap();
    assert_eq!(response.results[0].state, FleetRecordState::Applied);

    // The project may only raise the limit.
    for (limit, age, problem) in [
        (4, 30, json!(null)),
        (7, 20, json!("bound_violated")),
        (4, 10, json!(null)),
    ] {
        let user = Path::new(&rig.rig.declaration.user_file);
        write_aged(user, &json!({"limit": limit}).to_string(), age);
        rig.owner
            .refresh_settings_projects_inner(true, false)
            .await
            .unwrap();
        let rows = rig
            .owner
            .observe_settings_rows(BTreeSet::new(), true, true)
            .unwrap()
            .unwrap()
            .response;
        let rows = serde_json::to_value(rows).unwrap();
        assert_eq!(rows["modules"][0]["module_id"], "a", "{rows}");
        let found = &rows["modules"][0]["view_problems"][0]["code"];
        assert_eq!(*found, problem, "the user's limit is {limit}: {rows}");
    }
}

#[tokio::test]
async fn fleet_project_edit_binds_the_record_and_goes_stale_on_a_stamped_install() {
    let rig = fleet_rig(true);
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", Some("W"), &[&project])]);
    assert_eq!(deliver(&rig, 7, 1, None, 'a'), FleetRecordState::Applied);
    let view = plan_project_edit(&rig, 9).await;
    assert_eq!(
        bound(&view),
        json!([{"module_id": "a", "pointer": "/limit", "record_id": id('a'),
            "generation": 1, "applies": true,
            "fleet_id": crate::config_gate::fleet::test_support::FLEET}])
    );
    // A newer record with the same value: no new generation, but the plan
    // was made against the older record.
    assert_eq!(
        deliver(&rig, 7, 2, Some('a'), 'b'),
        FleetRecordState::Applied
    );
    let error = rig.apply(&view).await.unwrap_err();
    assert_eq!(error.code, "plan_stale", "{error}");
    assert!(!project.join(".cortexkit").join("a.jsonc").exists());
}

#[tokio::test]
async fn fleet_project_edit_binds_the_record_and_goes_stale_on_an_unstamped_install() {
    let rig = fleet_rig(false);
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", Some("W"), &[&project])]);
    assert_eq!(deliver(&rig, 7, 1, None, 'a'), FleetRecordState::Applied);
    let view = plan_project_edit(&rig, 9).await;
    assert_eq!(bound(&view)[0]["record_id"], json!(id('a')));
    assert_eq!(
        deliver(&rig, 8, 2, Some('a'), 'b'),
        FleetRecordState::Applied
    );
    let error = rig
        .owner
        .apply_control_edits(view.digest.clone(), None)
        .await
        .unwrap_err();
    assert_eq!(error.code, "plan_stale", "{error}");
    assert!(!project.join(".cortexkit").join("a.jsonc").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_project_write_in_flight_holds_its_subject_until_it_ends() {
    let rig = fleet_rig(false);
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", Some("W"), &[&project])]);
    assert_eq!(deliver(&rig, 7, 1, None, 'a'), FleetRecordState::Applied);
    let view = plan_project_edit(&rig, 9).await;
    // Hold the write in flight, after its binding was checked.
    let (started, wait_started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Arc::new(std::sync::Mutex::new(released));
    *rig.owner.project_write_hook.lock().unwrap() = Some(Arc::new(move |published| {
        if !published {
            let _ = started.send(());
            let _ = released.lock().unwrap().recv();
        }
        Ok(())
    }));
    let write = tokio::spawn({
        let owner = rig.owner.clone();
        let digest = view.digest.clone();
        async move { owner.apply_control_edits(digest, None).await }
    });
    tokio::task::spawn_blocking(move || wait_started.recv().unwrap())
        .await
        .unwrap();
    // A newer record for the bound subject waits; nothing changes.
    let device = TestDevice::new(1);
    let (setting_b, payload_b) = setting(
        "a",
        "/limit",
        &FleetValue::Set(json!(8)),
        2,
        Some(&id('a')),
        &id('b'),
    );
    let signed = device.sign(&setting_b, &payload_b);
    let deliver_b = || {
        rig.owner
            .fleet_deliver(
                Some(MACHINE),
                request(vec![device.row(1, None)], vec![signed.clone()]),
            )
            .unwrap()
            .results[0]
            .clone()
    };
    let during = deliver_b();
    assert_eq!(
        (during.state, during.reason.as_deref()),
        (FleetRecordState::Waiting, Some("guard_unavailable"))
    );
    assert_eq!(
        rig.owner.fleet_status(Some("a".into())).unwrap()[0].record_id,
        id('a')
    );
    // A fleet switch would change every record, so it waits as a whole.
    let mut switch = request(vec![device.row(1, None)], Vec::new());
    switch.fleet_id = "other-fleet".into();
    assert_eq!(
        rig.owner
            .fleet_deliver(Some(MACHINE), switch)
            .unwrap_err()
            .code,
        "config_busy"
    );
    release.send(()).unwrap();
    write.await.unwrap().unwrap();
    // The write landed against the record it was checked against; the next
    // delivery applies.
    assert!(project.join(".cortexkit").join("a.jsonc").exists());
    assert_eq!(deliver_b().state, FleetRecordState::Applied);
}

/// A capture rig whose fleet-marked `limit` is at most `maximum`.
fn capped_fleet_rig(maximum: u64) -> CaptureRig {
    CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), false, |declaration| {
        let limit = &mut declaration.schema["properties"]["limit"];
        limit.as_object_mut().unwrap().remove("x-ck-bound");
        limit["x-ck-fleet"] = json!(true);
        limit["maximum"] = json!(maximum);
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_project_write_in_flight_holds_a_recheck_and_its_end_settles_again() {
    let rig = capped_fleet_rig(10);
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", Some("W"), &[&project])]);
    assert_eq!(deliver(&rig, 7, 1, None, 'a'), FleetRecordState::Applied);
    // A newer value this schema refuses waits as pending.
    assert_eq!(
        deliver(&rig, 20, 2, Some('a'), 'b'),
        FleetRecordState::Refused
    );
    let view = plan_project_edit(&rig, 9).await;
    let (started, wait_started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Arc::new(std::sync::Mutex::new(released));
    *rig.owner.project_write_hook.lock().unwrap() = Some(Arc::new(move |published| {
        if !published {
            let _ = started.send(());
            let _ = released.lock().unwrap().recv();
        }
        Ok(())
    }));
    let write = tokio::spawn({
        let owner = rig.owner.clone();
        let digest = view.digest.clone();
        async move { owner.apply_control_edits(digest, None).await }
    });
    tokio::task::spawn_blocking(move || wait_started.recv().unwrap())
        .await
        .unwrap();
    // The module now accepts the newer value; its check leaves the bound
    // subject as it was while the write runs.
    let mut accepting = rig.rig.declaration.clone();
    accepting.schema["properties"]["limit"]
        .as_object_mut()
        .unwrap()
        .remove("maximum");
    rig.owner
        .declare(ConnectionId::new(11), "a", accepting, true)
        .unwrap();
    let held = |owner: &RuntimeOwner| {
        owner.fleet_status(Some("a".into())).unwrap()[0]
            .record_id
            .clone()
    };
    assert_eq!(held(&rig.owner), id('a'));
    release.send(()).unwrap();
    let _ = write.await;
    // The write's end checks the module again, without a delivery.
    let mut promoted = false;
    for _ in 0..200 {
        if held(&rig.owner) == id('b') {
            promoted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        promoted,
        "the pending record was not promoted after the write ended"
    );
}
