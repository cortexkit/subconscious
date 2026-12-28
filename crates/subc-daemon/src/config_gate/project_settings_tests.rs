use super::*;
use crate::config_gate::PresenceDecision;
use crate::router::test_log::{captured_logs, log_capture};
use crate::{router::RouteCtx, ControlHandler, FrameSink};
use serde_json::Value;
use subc_control::config::{ConfigControlResponse, ConfigThrough};
use subc_os::local_peer::{ObservedPeer, PeerObservation, PeerUser};
use subc_protocol::{Frame, FrameType};
use tokio::sync::mpsc::error::TryRecvError;

#[path = "left_out_tests.rs"]
mod left_out_tests;
#[cfg(target_os = "linux")]
#[path = "project_vectors_tests.rs"]
mod project_vectors;

fn local_project_facts() -> ApprovalFacts {
    ApprovalFacts {
        desktop_app: false,
        attested_operator_app: false,
        ..Rig::facts()
    }
}

fn project_question_refused(rig: &CaptureRig, plan: &ConfigPlanView) {
    let error = rig
        .owner
        .begin_approval(&plan.digest, &local_project_facts())
        .unwrap_err();
    assert_eq!(error.code, "approval_surface_unavailable");
    assert_eq!(
        error.detail,
        "This computer can't ask you about this change. You can make the change on the part's page in Alfonso with the project selected, change fewer settings at a time, or take it back with ck config revert."
    );
}

fn assert_project_question(shown: &str, expected: &str) {
    let (change, requester) = shown.split_once(" — requested by ").unwrap();
    assert_eq!(change, expected);
    // The existing prompt uses the shorter requester name when the path takes more room.
    assert!(matches!(
        requester,
        "a program that CortexKit can't identify" | "an unidentified local process"
    ));
}

#[tokio::test]
async fn config_personal_question_covers_inherited_values_but_keeps_an_override() {
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        declaration.schema["properties"]["enabled"] =
            json!({"type":"boolean","description":"Enabled","default":false});
    });
    let a = root(&rig.project_scratch, "a");
    let b = root(&rig.project_scratch, "b");
    rig.set_projects(vec![member("A", None, &[&a]), member("B", None, &[&b])]);
    let file = write_layer(&a, 1);
    std::fs::write(&file, br#"{"enabled":true}"#).unwrap();
    write_layer(&b, 9);
    let initial = finish(&rig.owner, rig.prepare().await.unwrap());
    let generation = rig.apply(&initial).await.unwrap();
    rig.ack("A", generation);
    rig.ack("B", generation);

    std::fs::write(&rig.rig.declaration.user_file, br#"{"limit":2}"#).unwrap();
    let mut handler = status_handler(&rig);
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![], vec![]));
    let plan: ConfigPlanView =
        serde_json::from_value(successful_plan_view(&handler, json!({"op":"config.plan"})).await)
            .unwrap();
    let fields = &plan.plan.changeset.fields;
    assert_eq!(
        fields
            .iter()
            .map(|field| field.project_id.as_deref())
            .collect::<Vec<_>>(),
        [None, Some("A")]
    );
    let facts = local_project_facts();
    let question = rig.owner.begin_approval(&plan.digest, &facts).unwrap();
    assert_project_question(
        question.prompt().unwrap(),
        "Change a /limit from 1 to 2. It counts at once.",
    );
    let attempt = question.attempt();
    let witness = rig.owner.recheck_capture_apply(attempt).await.unwrap();
    let applied = rig
        .owner
        .finish_approval_with_commit_window(
            attempt,
            &facts,
            ApprovalReply::Presence(PresenceDecision::InteractiveApproval),
            2,
            None,
            ApprovalRequest::for_attempt(attempt),
            witness,
        )
        .unwrap();
    let user = rig
        .owner
        .module_get(ConnectionId::new(10), "a", ConfigGetRequest::new())
        .unwrap();
    let pending = user.pending.unwrap();
    assert_eq!(pending.generation, applied);
    assert_eq!(pending.effective["limit"], 2);
    rig.owner
        .lock()
        .unwrap()
        .store
        .record_delivery(&tuple(None), applied, true)
        .unwrap();
    let a = rig.get("A", 10);
    assert_eq!(a.pending.or(a.active).unwrap().effective["limit"], 2);
    let b = rig.get("B", 10);
    assert_eq!(b.pending.or(b.active).unwrap().effective["limit"], 9);
}

#[tokio::test]
async fn config_personal_question_covers_a_safety_level_with_an_inheriting_project() {
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        declaration.schema["properties"]["limit"]["x-ck-safety"] = json!({"balanced":{"value":1,"line":"Keep the limit at one"},
                   "careful":{"value":2,"line":"Raise the limit to two"}});
        declaration.schema["properties"]["enabled"] =
            json!({"type":"boolean","description":"Enabled","default":false});
    });
    let project = root(&rig.project_scratch, "a");
    rig.set_projects(vec![member("A", None, &[&project])]);
    let file = write_layer(&project, 1);
    std::fs::write(&file, br#"{"enabled":true}"#).unwrap();
    let initial = finish(&rig.owner, rig.prepare().await.unwrap());
    let generation = rig.apply(&initial).await.unwrap();
    rig.ack("A", generation);
    let mut handler = status_handler(&rig);
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![], vec![]));
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(80),
        egress: FrameSink::new(tx),
    };
    owner_connection(&handler, ctx.connection_id);
    for (level, expected) in [
        (
            "balanced",
            "Keep the safety level as it is, also after updates. No setting changes now.",
        ),
        (
            "careful",
            // `limit`, once although the project inherits it, and two of the
            // service's own settings.
            "Change the safety level from Balanced to Careful. 3 settings change.",
        ),
    ] {
        let frames = request(
            &handler,
            &ctx,
            91,
            json!({"op":"config.plan_level_all", "level":level}),
        )
        .await;
        let reply: Value = serde_json::from_slice(&frames[0].body).unwrap();
        let [plan]: [ConfigPlanView; 1] = serde_json::from_value(reply["plans"].clone()).unwrap();
        assert_eq!(plan.plan.changeset.affected_projects, ["A"]);
        assert!(plan
            .plan
            .changeset
            .fields
            .iter()
            .any(|field| field.project_id.as_deref() == Some("A") && field.path == "/limit"));
        let question = rig
            .owner
            .begin_approval(&plan.digest, &local_project_facts())
            .unwrap();
        assert_project_question(question.prompt().unwrap(), expected);
    }
}

#[tokio::test]
async fn config_project_question_names_the_file_and_approves_only_its_project() {
    let rig = CaptureRig::new();
    let a = root(&rig.project_scratch, "a");
    let b = root(&rig.project_scratch, "b");
    rig.set_projects(vec![member("A", None, &[&a]), member("B", None, &[&b])]);
    write_layer(&a, 2);
    write_layer(&b, 3);
    let initial = finish(&rig.owner, rig.prepare().await.unwrap());
    let generation = rig.apply(&initial).await.unwrap();
    rig.ack("A", generation);
    rig.ack("B", generation);

    let file = write_layer(&a, 4);
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    let facts = local_project_facts();
    let ask = || rig.owner.begin_approval(&plan.digest, &facts).unwrap();
    let answer = |attempt, decision, witness| {
        rig.owner.finish_approval_with_commit_window(
            attempt,
            &facts,
            ApprovalReply::Presence(decision),
            2,
            None,
            ApprovalRequest::for_attempt(attempt),
            witness,
        )
    };
    let question = ask();
    assert_project_question(
        question.prompt().unwrap(),
        &format!(
            "Change a /limit for {} from 2 to 4. It counts at once.",
            file.display()
        ),
    );
    let attempt = question.attempt();
    let witness = rig.owner.recheck_capture_apply(attempt).await.unwrap();
    let error = answer(attempt, PresenceDecision::Declined, witness).unwrap_err();
    assert_eq!(error.code, "approval_declined");
    assert_eq!(rig.get("A", 10).active.unwrap().effective["limit"], 2);
    assert!(rig.get("A", 10).pending.is_none());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), r#"{"limit":4}"#);

    let attempt = ask().attempt();
    let witness = rig.owner.recheck_capture_apply(attempt).await.unwrap();
    let generation = answer(attempt, PresenceDecision::InteractiveApproval, witness).unwrap();
    let pending = rig.get("A", 10).pending.unwrap();
    assert_eq!(pending.generation, generation);
    assert_eq!(pending.effective["limit"], 4);
    let other = rig.get("B", 10);
    assert!(other.pending.is_none());
    assert_eq!(other.active.unwrap().effective["limit"], 3);
    let state = rig.owner.lock().unwrap();
    let entry = &state.store.loaded_admission_state().1.generations[&generation];
    assert_eq!(entry.tuples, BTreeSet::from([tuple(Some("A"))]));
    assert_eq!(entry.generation.plan_digest, plan.digest);
}

#[tokio::test]
async fn config_project_approval_follows_a_moved_folder_and_ends_at_the_old_path() {
    let rig = CaptureRig::new();
    let old = root(&rig.project_scratch, "old");
    let new = root(&rig.project_scratch, "new");
    rig.set_projects(vec![member("A", None, &[&old])]);
    write_layer(&old, 2);
    let initial = finish(&rig.owner, rig.prepare().await.unwrap());
    let generation = rig.apply(&initial).await.unwrap();
    rig.ack("A", generation);

    // The person moved the project's folder, and another project took the old place
    // with a copy of the same settings file.
    write_layer(&new, 2);
    rig.set_projects(vec![member("A", None, &[&new]), member("B", None, &[&old])]);
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    let projects: BTreeSet<_> = plan
        .plan
        .changeset
        .fields
        .iter()
        .map(|field| field.project_id.as_deref())
        .collect();
    assert_eq!(projects, BTreeSet::from([Some("B")]), "{plan:?}");

    let a = rig.get("A", 10);
    assert_eq!(a.active.unwrap().effective["limit"], 2);
    let b = rig.get("B", 10);
    assert_eq!(b.pending.or(b.active).unwrap().effective["limit"], 1);
}

#[tokio::test]
async fn config_project_question_cannot_approve_a_file_changed_while_it_waits() {
    let rig = CaptureRig::new();
    let project = root(&rig.project_scratch, "a");
    rig.set_projects(vec![member("A", None, &[&project])]);
    write_layer(&project, 2);
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    let attempt = rig
        .owner
        .begin_approval(&plan.digest, &local_project_facts())
        .unwrap()
        .attempt();
    write_layer(&project, 3);
    let error = rig
        .owner
        .recheck_capture_apply(attempt)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "config_changed_since_review");
    assert_eq!(rig.owner.history().unwrap().0.len(), 1);
    assert!(rig.get("A", 10).pending.is_none());
}

#[tokio::test]
async fn config_project_question_refuses_one_file_read_by_two_projects() {
    let rig = CaptureRig::new();
    let shared = root(&rig.project_scratch, "shared");
    rig.set_projects(vec![
        member("A", None, &[&shared]),
        member("B", None, &[&shared]),
    ]);
    write_layer(&shared, 2);
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    assert_eq!(plan.plan.changeset.affected_projects, ["A", "B"]);
    project_question_refused(&rig, &plan);
}

#[tokio::test]
async fn config_project_question_refuses_two_files_of_one_project() {
    let rig = CaptureRig::with_declaration_and_sibling(
        true,
        RootIoPool::new().unwrap(),
        true,
        true,
        |_| {},
    );
    let project = root(&rig.project_scratch, "a");
    rig.set_projects(vec![member("A", None, &[&project])]);
    write_layer(&project, 2);
    std::fs::write(project.join(".cortexkit/b.jsonc"), br#"{"limit":3}"#).unwrap();
    let mut handler = status_handler(&rig);
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![], vec![]));
    let plan: ConfigPlanView =
        serde_json::from_value(successful_plan_view(&handler, json!({"op":"config.plan"})).await)
            .unwrap();
    assert_eq!(plan.plan.changeset.affected_projects, ["A"]);
    assert_eq!(plan.plan.changeset.fields.len(), 2);
    project_question_refused(&rig, &plan);
}

#[tokio::test]
async fn config_project_question_refuses_a_program_beside_the_file() {
    let rig = CaptureRig::new();
    let project = root(&rig.project_scratch, "a");
    rig.set_projects(vec![member("A", None, &[&project])]);
    write_layer(&project, 2);
    std::fs::write(rig.rig.path.join("program"), b"new program").unwrap();
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    assert!(rig.owner.lock().unwrap().gate.plans[&plan.digest]
        .changed
        .iter()
        .any(crate::config_gate::InputKey::is_program));
    project_question_refused(&rig, &plan);
}

#[tokio::test]
async fn config_project_question_refuses_a_callosum_file() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let manifest = rig.rig.path.join("subc.jsonc");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    doc["modules"]["callosum"] = doc["modules"]["a"].clone();
    std::fs::write(manifest, serde_json::to_vec(&doc).unwrap()).unwrap();
    rig.owner
        .declare(
            ConnectionId::new(11),
            "callosum",
            subc_protocol::config::ConfigDeclareRequest::new(
                rig.rig.declaration.schema.clone(),
                rig.rig
                    .path
                    .join("cortexkit/callosum.jsonc")
                    .to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    rig.rig.stamp(&rig.owner);
    let project = root(&rig.project_scratch, "a");
    rig.set_projects(vec![member("A", None, &[&project])]);
    std::fs::create_dir(project.join(".cortexkit")).unwrap();
    std::fs::write(project.join(".cortexkit/callosum.jsonc"), br#"{"limit":2}"#).unwrap();
    let mut handler = status_handler(&rig);
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![], vec![]));
    let plan: ConfigPlanView =
        serde_json::from_value(successful_plan_view(&handler, json!({"op":"config.plan"})).await)
            .unwrap();
    let [field] = plan.plan.changeset.fields.as_slice() else {
        panic!("expected one setting of the project");
    };
    assert_eq!(field.module_id, "callosum");
    assert_eq!(field.project_id.as_deref(), Some("A"));
    let error = rig
        .owner
        .begin_approval(&plan.digest, &local_project_facts())
        .unwrap_err();
    assert_eq!(error.code, "approval_surface_unavailable");
    assert_eq!(
        error.detail,
        "required trusted review surface is unavailable"
    );
}

#[tokio::test]
async fn config_project_question_lists_every_change_of_one_file() {
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        declaration.schema["properties"]["enabled"] =
            json!({"type":"boolean","description":"Enabled","default":false});
    });
    let project = root(&rig.project_scratch, "a");
    rig.set_projects(vec![member("A", None, &[&project])]);
    let file = write_layer(&project, 2);
    std::fs::write(&file, br#"{"limit":2,"enabled":true}"#).unwrap();
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    if cfg!(target_os = "linux") {
        let question = rig
            .owner
            .begin_approval(&plan.digest, &local_project_facts())
            .unwrap();
        assert_eq!(
            question.prompt().unwrap(),
            format!(
                "Change these 2 settings of a for {}:\n\
                 /enabled from false to true. It counts at once.\n\
                 /limit from 1 to 2. It counts at once.\n\
                 Requested by: a program that CortexKit can't identify",
                file.display()
            )
        );
    } else {
        project_question_refused(&rig, &plan);
    }
}

#[tokio::test]
async fn config_project_question_refuses_an_unshowable_file_path_or_value() {
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        declaration.schema["properties"]["name"] =
            json!({"type":"string","description":"Name","default":"before"});
    });
    for (folder, contents) in [
        ("a\u{200b}b", r#"{"limit":2}"#),
        ("a", r#"{"name":"two  spaces","limit":2}"#),
    ] {
        let project = root(&rig.project_scratch, folder);
        rig.set_projects(vec![member("A", None, &[&project])]);
        let file = write_layer(&project, 2);
        std::fs::write(file, contents).unwrap();
        let plan = finish(&rig.owner, rig.prepare().await.unwrap());
        assert_eq!(plan.plan.changeset.affected_projects, ["A"]);
        project_question_refused(&rig, &plan);
    }
}

#[tokio::test]
async fn config_project_question_can_be_answered_on_a_paired_device() {
    use crate::config_gate::{ApplyChallenge, ApplyPresence};

    let rig = CaptureRig::new();
    let project = root(&rig.project_scratch, "a");
    rig.set_projects(vec![member("A", None, &[&project])]);
    let file = write_layer(&project, 2);
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    let facts = ApprovalFacts {
        os_prompt_available: false,
        ..local_project_facts()
    };
    let challenge = rig
        .owner
        .begin_settings_apply_for_request(
            &plan.digest,
            &facts,
            &ApprovalRequest::for_attempt(0),
            rig.owner.next_settings_request_order(),
            ApplyPresence::AnyDevice,
        )
        .unwrap();
    let ApplyChallenge::SettingsPresence {
        question,
        local_available: false,
        ..
    } = challenge
    else {
        panic!("a short project question must be available to paired devices");
    };
    assert_project_question(
        &question.shown,
        &format!(
            "Change a /limit for {} from 1 to 2. It counts at once.",
            file.display()
        ),
    );
}

async fn show(
    rig: &CaptureRig,
    project: &str,
    through: Option<ConfigThrough>,
) -> Result<serde_json::Value> {
    let response = rig
        .owner
        .settings_show_project(
            BTreeSet::new(),
            "a".into(),
            project.into(),
            through,
            &BTreeSet::new(),
            "linux",
        )
        .await?;
    Ok(serde_json::to_value(response).unwrap())
}

pub(crate) async fn show_map_keys_sample() -> (Value, Value) {
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        let map = json!({
            "type":"object","unevaluatedProperties":false,"default":{"default":65},
            "patternProperties":{"^[a-z0-9./-]+$":{
                "type":"integer","description":"Execution threshold percentage.","default":65
            }}
        });
        declaration.schema["properties"] = json!({
            "execute_threshold_percentage":map,
            "optional":{
                "type":"object","unevaluatedProperties":false,"x-ck-required":false,
                "properties":{"execute_threshold_percentage":map}
            }
        });
    });
    let layer = |keys| {
        json!({
            "execute_threshold_percentage":keys,
            "optional":{"execute_threshold_percentage":keys}
        })
    };
    let user = layer(json!({"openai/gpt-5.5":70,"shared":1}));
    let project = layer(json!({"anthropic/claude-5":60,"shared":2}));
    std::fs::write(&rig.rig.declaration.user_file, user.to_string()).unwrap();
    let project_root = root(&rig.project_scratch, "map-keys");
    let project_file = root(&project_root, ".cortexkit").join("a.jsonc");
    std::fs::write(project_file, project.to_string()).unwrap();
    rig.set_projects(vec![member("sample-project", None, &[&project_root])]);
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    rig.apply(&plan).await.unwrap();

    let handler = status_handler(&rig);
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(80),
        egress: FrameSink::new(tx),
    };
    owner_connection(&handler, ctx.connection_id);
    let body = json!({"op":"config.show","module_id":"a","project_id":"sample-project"});
    let frames = request(&handler, &ctx, 91, body.clone()).await;
    assert_eq!(frames.len(), 1);
    let reply: Value = serde_json::from_slice(&frames[0].body).unwrap();
    assert_eq!(frames[0].header.ty, FrameType::Response, "{reply}");
    assert_eq!(
        reply["effective"],
        layer(json!({"default":65,"openai/gpt-5.5":70,"anthropic/claude-5":60,"shared":2}))
    );
    assert_eq!(
        reply["sources"],
        json!({
            "/execute_threshold_percentage/anthropic~1claude-5":"project",
            "/execute_threshold_percentage/default":"default",
            "/execute_threshold_percentage/openai~1gpt-5.5":"user",
            "/execute_threshold_percentage/shared":"project",
            "/optional/execute_threshold_percentage/anthropic~1claude-5":"project",
            "/optional/execute_threshold_percentage/default":"default",
            "/optional/execute_threshold_percentage/openai~1gpt-5.5":"user",
            "/optional/execute_threshold_percentage/shared":"project"
        })
    );
    (body, reply)
}

#[tokio::test]
async fn project_settings_stamped_show_retains_cutoffs_for_a_dropped_project() {
    let rig = CaptureRig::new();
    let private = root(&rig.project_scratch, "private");
    write_layer(&rig.workspace, 4);
    write_layer(&private, 9);
    std::fs::write(&rig.rig.declaration.user_file, br#"{"limit":2}"#).unwrap();
    rig.set_projects(vec![
        member("A", Some("W"), &[&private]),
        member("B", Some("W"), &[&rig.workspace]),
        member("C", None, &[]),
    ]);
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    assert_eq!(
        show(&rig, "A", None).await.unwrap()["pending_plan"],
        serde_json::to_value(&plan.digest).unwrap()
    );
    let g1 = rig.apply(&plan).await.unwrap();
    rig.owner
        .lock()
        .unwrap()
        .store
        .record_delivery(&tuple(None), g1, true)
        .unwrap();
    rig.ack("A", g1);
    rig.ack("B", g1);

    let full = show(&rig, "A", None).await.unwrap();
    assert_eq!(full["effective"]["limit"], 9);
    assert_eq!(full["sources"]["/limit"], "project");
    assert_eq!(
        full["layers"],
        json!([
            {"layer":"user", "document":{"limit":2}},
            {"layer":"workspace", "workspace_id":"W", "document":{"limit":4}},
            {"layer":"project", "project_id":"A", "document":{"limit":9}}
        ])
    );
    let same_root = show(&rig, "B", None).await.unwrap();
    assert_eq!(same_root["layers"].as_array().unwrap().len(), 2);
    assert_eq!(same_root["layers"][1]["layer"], "project");
    assert_eq!(
        show(&rig, "B", Some(ConfigThrough::Workspace))
            .await
            .unwrap()["effective"]["limit"],
        2
    );
    assert_eq!(
        show(&rig, "C", None).await.unwrap()["effective"]["limit"],
        2
    );
    assert_eq!(
        show(&rig, "unknown", None).await.unwrap_err().code,
        "unknown_project"
    );

    rig.set_projects(vec![
        member("B", Some("W"), &[&rig.workspace]),
        member("C", None, &[]),
    ]);
    std::fs::write(&rig.rig.declaration.user_file, br#"{"limit":3}"#).unwrap();
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    let g2 = rig.apply(&plan).await.unwrap();
    *rig.registry.reply.lock().unwrap() = None;
    let enumerations = rig.registry.enumerations.load(Ordering::Relaxed);
    for (cutoff, value, source, layers) in [
        (Some(ConfigThrough::Default), 1, "default", 0),
        (Some(ConfigThrough::Fleet), 1, "default", 0),
        (Some(ConfigThrough::User), 2, "user", 1),
        (Some(ConfigThrough::Workspace), 4, "workspace", 2),
        (None, 9, "project", 3),
    ] {
        let response = show(&rig, "A", cutoff).await.unwrap();
        assert_eq!(response["base_generation"], g2);
        assert_eq!(response["effective"]["limit"], value);
        assert_eq!(response["sources"]["/limit"], source);
        assert_eq!(response["layers"].as_array().unwrap().len(), layers);
    }
    assert_eq!(
        rig.registry.enumerations.load(Ordering::Relaxed),
        enumerations
    );
    assert_eq!(
        show(&rig, "C", None).await.unwrap_err().code,
        "project_registry_unavailable"
    );
}

#[tokio::test]
async fn project_settings_show_attributes_empty_objects_without_changing_approval() {
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        declaration.schema["properties"]["projects"] = json!({
            "type":"object","unevaluatedProperties":false,"default":{},
            "patternProperties":{"^[a-z]+$":{
                "type":"boolean","description":"Enable this project.","default":false
            }}
        });
    });
    let private = root(&rig.project_scratch, "private");
    let project_file = write_layer(&private, 9);
    std::fs::write(project_file, br#"{"limit":9,"projects":{}}"#).unwrap();
    rig.set_projects(vec![member("A", None, &[&private])]);
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    let generation = rig.apply(&plan).await.unwrap();

    let stored_digest = || {
        let state = rig.owner.lock().unwrap();
        let (_, body) = state.store.loaded_admission_state();
        let delivery = body.generations[&generation].delivery.as_ref().unwrap();
        let stored = &delivery.project_views["a"]["A"];
        assert_eq!(stored.effective["projects"], json!({}));
        assert_eq!(
            stored.sources,
            BTreeMap::from([("/limit".into(), subc_config::Layer::Project)])
        );
        serde_json::to_vec(&delivery.project_approval_digests["a"]["A"]).unwrap()
    };
    let before = stored_digest();
    for (cutoff, source) in [
        (Some(ConfigThrough::Default), "default"),
        (Some(ConfigThrough::User), "default"),
        (Some(ConfigThrough::Workspace), "default"),
        (None, "project"),
    ] {
        let reply = show(&rig, "A", cutoff).await.unwrap();
        assert_eq!(reply["effective"]["projects"], json!({}));
        assert_eq!(reply["sources"]["/projects"], source);
        assert!(reply["sources"].get("").is_none());
    }
    assert_eq!(stored_digest(), before);
}

#[tokio::test]
async fn project_settings_unstamped_show_reads_cutoffs_fresh() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let private = root(&rig.project_scratch, "private");
    let workspace = write_layer(&rig.workspace, 4);
    write_layer(&private, 9);
    rig.set_projects(vec![member("A", Some("W"), &[&private])]);
    assert_eq!(
        show(&rig, "A", Some(ConfigThrough::Workspace))
            .await
            .unwrap()["effective"]["limit"],
        4
    );
    std::fs::write(&workspace, br#"{"limit":5}"#).unwrap();
    let latest = show(&rig, "A", Some(ConfigThrough::Workspace))
        .await
        .unwrap();
    assert_eq!(latest["effective"]["limit"], 5);
    assert_eq!(latest["sources"]["/limit"], "workspace");
    assert_eq!(latest["base_generation"], 0);
    assert_eq!(latest["stamped"], false);
    let inherited = show(&rig, "A", Some(ConfigThrough::Fleet)).await.unwrap();
    assert_eq!(inherited["effective"]["limit"], 1);
    assert_eq!(inherited["sources"]["/limit"], "default");
    assert_eq!(inherited["layers"], json!([]));
    assert_eq!(
        show(&rig, "A", None).await.unwrap()["effective"]["limit"],
        9
    );
}

fn owner_connection(handler: &ControlHandler, connection: ConnectionId) {
    handler.record_local_connection(connection);
    #[cfg(unix)]
    let user = PeerUser::Uid(subc_os::effective_uid());
    #[cfg(windows)]
    let user = PeerUser::Sid(subc_os::named_pipe::current_user_sid_string().unwrap());
    handler.record_observed_peer(
        connection,
        ObservedPeer::Observed(PeerObservation {
            user,
            pid: std::process::id(),
            exe: None,
            signing_id: None,
        }),
    );
}

async fn request(
    handler: &ControlHandler,
    ctx: &RouteCtx,
    corr: u64,
    body: serde_json::Value,
) -> Vec<Frame> {
    handler
        .handle_control_frame(
            ctx,
            Frame::build(
                FrameType::Request,
                crate::control::control_flags(),
                0,
                0,
                corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap()
}

async fn event_frame(rx: &mut tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>) -> Frame {
    let frame = tokio::time::timeout(Duration::from_secs(7), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(frame.header.ty, FrameType::StreamData);
    frame
}

async fn event(
    rx: &mut tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>,
) -> serde_json::Value {
    serde_json::from_slice(&event_frame(rx).await.body).unwrap()
}

fn status_handler(rig: &CaptureRig) -> ControlHandler {
    ControlHandler::new(Arc::new(crate::Registry::default())).with_config_runtime(rig.owner.clone())
}

async fn successful_plan_view(handler: &ControlHandler, body: Value) -> Value {
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(80),
        egress: FrameSink::new(tx),
    };
    owner_connection(handler, ctx.connection_id);
    let frames = request(handler, &ctx, 91, body).await;
    assert_eq!(frames.len(), 1);
    let reply: Value = serde_json::from_slice(&frames[0].body).unwrap();
    assert_eq!(frames[0].header.ty, FrameType::Response, "{reply}");
    assert_eq!(reply["op"], "config.plan");
    let view = &reply["view"];
    assert!(view.get("refusals").is_none(), "{view}");
    assert!(view.get("skipped").is_none(), "{view}");
    view.clone()
}

#[tokio::test]
async fn config_plan_user_edit_shadowed_by_project_reports_only_global_field() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let project = root(&rig.project_scratch, "shadowing-project");
    write_layer(&project, 9);
    rig.set_projects(vec![member("A", None, &[&project])]);
    std::fs::write(&rig.rig.declaration.user_file, br#"{"limit":2}"#).unwrap();
    let project_view = show(&rig, "A", None).await.unwrap();
    assert_eq!(project_view["effective"]["limit"], 9);
    assert_eq!(project_view["sources"]["/limit"], "project");
    assert_eq!(project_view["base_generation"], 0);

    let view = successful_plan_view(
        &status_handler(&rig),
        json!({
            "op":"config.plan", "base_generations":{"a":0},
            "edits":[{"module_id":"a","layer":"user","path":"/limit","set":8}]
        }),
    )
    .await;
    // The global user view changes, but project A still gets 9 from its
    // project layer. No field in the plan is scoped to project A.
    assert_eq!(
        view["plan"]["changeset"]["fields"],
        json!([{
            "module_id": "a", "project_id": null, "path": "/limit",
            "old": {"kind":"value","value":2}, "old_source": "user",
            "new": {"kind":"value","value":8}, "new_source": "user",
            "apply": "live", "reasons": []
        }])
    );
}

#[tokio::test]
async fn config_plan_stamped_workspace_edit_shadowed_by_all_readers_binds_write_and_tuples() {
    let rig = CaptureRig::new();
    let a = root(&rig.project_scratch, "shadowing-a");
    let b = root(&rig.project_scratch, "shadowing-b");
    rig.set_projects(vec![
        member("A", Some("W"), &[&a]),
        member("B", Some("W"), &[&b]),
    ]);
    write_layer(&rig.workspace, 4);
    write_layer(&a, 9);
    write_layer(&b, 10);
    let initial = finish(&rig.owner, rig.prepare().await.unwrap());
    let generation = rig.apply(&initial).await.unwrap();
    assert_eq!(generation, 2);
    for (project, limit) in [("A", 9), ("B", 10)] {
        rig.ack(project, generation);
        let full = show(&rig, project, None).await.unwrap();
        assert_eq!(full["effective"]["limit"], limit);
        assert_eq!(full["sources"]["/limit"], "project");
        assert_eq!(full["base_generation"], generation);
        let through_workspace = show(&rig, project, Some(ConfigThrough::Workspace))
            .await
            .unwrap();
        assert_eq!(through_workspace["effective"]["limit"], 4);
        assert_eq!(through_workspace["sources"]["/limit"], "workspace");
    }

    let mut handler = status_handler(&rig);
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![], vec![]));
    let (review, mut reviews) = tokio::sync::mpsc::unbounded_channel();
    handler.config_review_test_seen = Some(review);
    let view = successful_plan_view(
        &handler,
        json!({
            "op":"config.plan", "base_generations":{"a":generation},
            "edits":[{"module_id":"a","layer":"workspace","workspace_id":"W","path":"/limit","set":8}]
        }),
    )
    .await;
    assert_eq!(reviews.try_recv().unwrap(), "a");
    assert_eq!(reviews.try_recv().unwrap(), "a");
    assert_eq!(reviews.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(view["unstamped"], false);

    // Neither project's final effective value changes, but the value through
    // the workspace layer changes for both. The plan binds both project tuples
    // and the one physical file write.
    let changeset = &view["plan"]["changeset"];
    assert_eq!(changeset["fields"], json!([]));
    assert_eq!(changeset["affected_projects"], json!(["A", "B"]));
    let apply_plan = &changeset["apply_plan"];
    assert_eq!(
        apply_plan["tuple_targets"],
        json!([{"module":"a","project":"A"}, {"module":"a","project":"B"}])
    );
    let writes = apply_plan["project_file_approvals"].as_array().unwrap();
    assert_eq!(writes.len(), 1, "{writes:?}");
    let write = &writes[0];
    assert_eq!(write["operation"], "write");
    assert_eq!(
        write["candidate_digest"],
        json!(subc_config::raw_digest(br#"{"limit":8}"#))
    );
    let target = &write["target"];
    assert_eq!(target["module"], "a");
    assert_eq!(target["layer"], "workspace");
    assert_eq!(target["workspace_id"], "W");
    assert_eq!(
        target["relative_path"],
        json!(std::path::Path::new(".cortexkit").join("a.jsonc"))
    );
}

/// A project's file waits for its module like the person's own file does.
#[tokio::test]
async fn config_waiting_module_keeps_its_project_files_out_of_the_plan() {
    let rig = CaptureRig::with_declaration_and_sibling(
        true,
        RootIoPool::new().unwrap(),
        true,
        true,
        |_| {},
    );
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", None, &[&project])]);
    write_layer(&project, 9);
    let left_out = project.join(".cortexkit").join("b.jsonc");
    std::fs::write(&left_out, br#"{"limit":8}"#).unwrap();
    let mut handler = status_handler(&rig);
    for module in ["a", "b"] {
        let accepts = ConfigReviewReply::new(vec![], vec![]);
        handler
            .config_review_test_replies
            .insert(module.into(), accepts);
    }
    let b = handler.config_review_test_replies.remove("b").unwrap();
    let ask = json!({"op":"config.plan"});
    let view = successful_plan_view(&handler, ask.clone()).await;
    let modules = |view: &Value| -> Vec<String> {
        let fields = view["plan"]["changeset"]["fields"].as_array().unwrap();
        let mut modules: Vec<_> = fields
            .iter()
            .map(|field| field["module_id"].as_str().unwrap().to_owned())
            .collect();
        modules.dedup();
        modules
    };
    assert_eq!(modules(&view), ["a"]);
    assert_eq!(view["waiting_modules"][0]["module_id"], "b");
    assert_eq!(view["waiting_modules"][0]["files"], json!([left_out]));
    let plan = serde_json::from_value(view).unwrap();
    rig.apply(&plan).await.unwrap();
    let stored = |module: &str| {
        let state = rig.owner.lock().unwrap();
        let (_, body) = state.store.loaded_admission_state();
        let delivery = body.generations[&body.last_generation].delivery.as_ref();
        let views = &delivery.unwrap().project_views;
        views.get(module).and_then(|views| views.get("P")).cloned()
    };
    assert_eq!(stored("a").unwrap().effective["limit"], 9);
    assert!(stored("b").is_none_or(|view| view.effective["limit"] == 1));

    let view = successful_plan_view(&handler, ask.clone()).await;
    assert_eq!(view["nothing_to_approve"], true);
    assert_eq!(view["waiting_modules"][0]["files"], json!([left_out]));
    handler.config_review_test_replies.insert("b".into(), b);
    let view = successful_plan_view(&handler, ask).await;
    assert_eq!(modules(&view), ["b"]);
    assert!(view.get("waiting_modules").is_none());
}

/// Two modules with approved settings and one project. Only `a` runs.
fn waiting_module_rig() -> (CaptureRig, ControlHandler, PathBuf) {
    let rig = CaptureRig::with_declaration_and_sibling(
        true,
        RootIoPool::new().unwrap(),
        true,
        true,
        |_| {},
    );
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", Some("W"), &[&project])]);
    let mut handler = status_handler(&rig);
    let accepts = ConfigReviewReply::new(vec![], vec![]);
    handler
        .config_review_test_replies
        .insert("a".into(), accepts);
    (rig, handler, project)
}

/// What the store recorded last of the person's own file for `b`. This isn't
/// what is approved.
fn recorded_user_settings_of_b(rig: &CaptureRig) -> Option<subc_config::RecordedValue> {
    let mut state = rig.owner.lock().unwrap();
    let observed = state.store.body().unwrap().observed.as_ref().unwrap();
    let observed = crate::config_gate::GateSnapshot::from_store(observed).unwrap();
    let key = crate::config_gate::InputKey::Layer {
        module: "b".into(),
        path: rig.rig.path.join("cortexkit/b.jsonc").to_str()?.into(),
    };
    observed.inputs.get(&key).map(|input| input.value.clone())
}

/// The yes to another module's project file and workspace file doesn't record
/// the waiting change as settled. No file was approved for `b` before.
#[tokio::test]
async fn config_waiting_module_change_stays_recorded_after_a_project_file_is_approved() {
    let (rig, mut handler, project) = waiting_module_rig();
    write_layer(&rig.workspace, 4);
    write_layer(&project, 9);
    std::fs::write(rig.rig.path.join("cortexkit/b.jsonc"), br#"{"limit":5}"#).unwrap();
    let changed = Some(subc_config::RecordedValue::new(json!({"limit":5})));

    let ask = json!({"op":"config.plan"});
    let view = successful_plan_view(&handler, ask.clone()).await;
    assert_eq!(view["waiting_modules"][0]["module_id"], "b");
    let approvals = &view["plan"]["changeset"]["apply_plan"]["project_file_approvals"];
    assert_eq!(approvals.as_array().unwrap().len(), 2, "{approvals}");
    assert_eq!(recorded_user_settings_of_b(&rig), changed);

    let plan = serde_json::from_value(view).unwrap();
    rig.apply(&plan).await.unwrap();
    assert_eq!(recorded_user_settings_of_b(&rig), changed);
    assert_eq!(rig.owner.status().unwrap().pending_proposals, 1);

    let accepts = ConfigReviewReply::new(vec![], vec![]);
    handler
        .config_review_test_replies
        .insert("b".into(), accepts);
    let view = successful_plan_view(&handler, ask).await;
    let fields = view["plan"]["changeset"]["fields"].as_array().unwrap();
    assert!(!fields.is_empty());
    assert!(fields.iter().all(|field| field["module_id"] == "b"));
    assert!(fields.iter().any(|field| field["new"]["value"] == 5));
}

/// A project that can't be read holds back the person's own file, too. For a
/// module that is off, one reason is enough.
#[tokio::test]
async fn config_waiting_module_is_named_once_when_a_project_of_it_is_unreadable() {
    let (rig, handler, project) = waiting_module_rig();
    std::fs::remove_dir_all(&project).unwrap();
    let own = rig.rig.path.join("cortexkit/b.jsonc");
    std::fs::write(&own, br#"{"limit":5}"#).unwrap();

    let (sender, _receiver) = tokio::sync::mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(80),
        egress: FrameSink::new(sender),
    };
    owner_connection(&handler, ctx.connection_id);
    let frames = request(&handler, &ctx, 92, json!({"op":"config.plan"})).await;
    let reply: Value = serde_json::from_slice(&frames[0].body).unwrap();
    assert_eq!(frames[0].header.ty, FrameType::Response, "{reply}");
    let view = &reply["view"];

    let waiting = view["waiting_modules"].as_array().unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0]["module_id"], "b");
    assert_eq!(waiting[0]["files"], json!([own]));
    let skipped = view["skipped"].as_array().unwrap();
    assert!(
        skipped
            .iter()
            .any(|row| row["module_id"] == "b" && row["project_id"] == "P"),
        "the project must be unreadable for b: {skipped:?}"
    );
    assert!(
        skipped.iter().all(|row| row["path"] != json!(own)),
        "{skipped:?}"
    );
    assert_eq!(
        recorded_user_settings_of_b(&rig),
        Some(subc_config::RecordedValue::new(json!({"limit":5})))
    );
}

async fn config_status(handler: &ControlHandler) -> serde_json::Value {
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(70),
        egress: FrameSink::new(tx),
    };
    owner_connection(handler, ctx.connection_id);
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        request(handler, &ctx, 1, json!({"op":"config.status"})),
    )
    .await
    .expect("status should not wait for the owner or a stalled root");
    assert_eq!(reply[0].header.ty, FrameType::Response);
    serde_json::from_slice(&reply[0].body).unwrap()
}

#[tokio::test]
async fn project_settings_status_reports_file_errors_without_owner_lock() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let private = root(&rig.project_scratch, "private");
    write_layer(&rig.workspace, 4);
    let file = write_layer(&private, 3);
    rig.set_projects(vec![member("A", Some("W"), &[&private])]);
    let handler = status_handler(&rig);

    let owner = rig.owner.clone();
    let (entered, held) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _guard = owner.lock().unwrap();
        entered.send(()).unwrap();
        let _ = wait.recv();
    });
    held.await.unwrap();
    let invalid = config_status(&handler).await;
    drop(release);
    holder.join().unwrap();
    assert_eq!(invalid["status"]["state"], "unstamped");
    assert_eq!(
        invalid["status"]["file_errors"],
        json!([{
            "module_id":"a", "project_id":"A", "workspace_id":"W",
            "code":"bound_violated", "message":"/limit is not valid here (bound_violated)",
            "layer":"project", "path":file, "pointer":"/limit"
        }])
    );
    assert!(invalid["status"].get("file_errors_incomplete").is_none());
    #[cfg(target_os = "linux")]
    project_vectors::assert_status_file_errors_sample(
        "project-status-file-errors.json",
        invalid,
        &rig,
    );

    std::fs::write(file, br#"{"limit":5}"#).unwrap();
    tokio::time::sleep(crate::config_gate::runtime::unstamped::USER_FILE_POLL_INTERVAL).await;
    let valid = config_status(&handler).await;
    assert!(valid["status"].get("file_errors").is_none());
    assert!(valid["status"].get("file_errors_incomplete").is_none());
}

#[tokio::test]
async fn project_settings_status_attributes_forbidden_workspace_field() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let private = root(&rig.project_scratch, "private");
    write_layer(&private, 9);
    let workspace = write_layer(&rig.workspace, 4);
    std::fs::write(&workspace, br#"{"limit":4,"consumers":2}"#).unwrap();
    let mut declaration = rig.rig.declaration.clone();
    declaration.schema["properties"]["consumers"] = json!({
        "type":"integer", "description":"Consumer count", "default":1, "x-ck-layers":["user"]
    });
    rig.owner
        .declare(ConnectionId::new(11), "a", declaration, true)
        .unwrap();
    rig.set_projects(vec![
        member("A", Some("W"), &[&private]),
        member("B", Some("W"), &[]),
    ]);
    let invalid = config_status(&status_handler(&rig)).await;
    let expected = ["A", "B"].map(|project| {
        json!({
            "module_id":"a", "project_id":project, "workspace_id":"W",
            "code":"layer_forbidden", "message":"/consumers can't be set in workspace files",
            "layer":"workspace", "path":workspace, "pointer":"/consumers"
        })
    });
    assert_eq!(invalid["status"]["file_errors"], json!(expected));
    assert!(invalid["status"].get("file_errors_incomplete").is_none());
    #[cfg(target_os = "linux")]
    project_vectors::assert_status_file_errors_sample(
        "project-status-workspace-file-error.json",
        invalid,
        &rig,
    );
}

#[tokio::test]
async fn project_settings_status_explains_forbidden_files_for_user_only_module() {
    let rig =
        CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), false, |declaration| {
            declaration.schema["x-ck-layers"] = json!(["user"]);
        });
    let private = root(&rig.project_scratch, "private");
    let project = write_layer(&private, 9);
    let workspace = write_layer(&rig.workspace, 4);
    rig.set_projects(vec![
        member("A", None, &[&private]),
        member("B", Some("W"), &[]),
    ]);

    let invalid = config_status(&status_handler(&rig)).await;
    assert_eq!(
        invalid["status"]["file_errors"],
        json!([
            {
                "module_id":"a", "project_id":"A", "code":"layer_forbidden",
                "message":"a takes no settings from project files (its settings are user-only)",
                "layer":"project", "path":project
            },
            {
                "module_id":"a", "project_id":"B", "workspace_id":"W", "code":"layer_forbidden",
                "message":"a takes no settings from workspace files (its settings are user-only)",
                "layer":"workspace", "path":workspace
            }
        ])
    );
}

#[tokio::test]
async fn project_settings_status_attributes_a_refused_file_open() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let private = root(&rig.project_scratch, "private");
    let file = write_layer(&private, 4);
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    rig.set_projects(vec![member("A", None, &[&private])]);
    let invalid = config_status(&status_handler(&rig)).await;
    let error = &invalid["status"]["file_errors"][0];
    assert_eq!(error["code"], "layer_not_regular");
    assert_eq!(error["layer"], "project");
    assert_eq!(error["path"], json!(file));
}

#[tokio::test]
async fn project_settings_status_reports_user_errors_when_registry_is_down() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    std::fs::write(&rig.rig.declaration.user_file, b"not jsonc").unwrap();
    let reply = config_status(&status_handler(&rig)).await;
    let status = &reply["status"];
    assert_eq!(
        status["file_errors_incomplete"],
        json!({"reason":"project_registry_unavailable"})
    );
    let errors = status["file_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["module_id"], "a");
    assert_eq!(errors[0]["code"], "value_invalid");
    assert!(errors[0].get("project_id").is_none());
    assert!(errors[0].get("workspace_id").is_none());
    assert!(errors[0].get("layer").is_none());
    assert_eq!(errors[0]["path"], rig.rig.declaration.user_file);
}

#[tokio::test]
async fn project_settings_stamped_user_file_refusal_logs_across_status_and_watch() {
    let rig = CaptureRig::new();
    let owner = &rig.owner;
    let path = &rig.rig.declaration.user_file;
    let handler = status_handler(&rig);
    let watch_row = || {
        let observation = owner
            .observe_settings_rows(BTreeSet::new(), true, true)
            .unwrap()
            .unwrap();
        let ConfigControlResponse::Modules { modules, stamped } = observation.response else {
            panic!("expected settings rows");
        };
        assert!(stamped);
        modules
            .into_iter()
            .find(|row| row.module_id == "a" && row.project_id.is_none())
            .unwrap()
    };

    let (logs, _guard) = log_capture(tracing::Level::INFO);
    std::fs::write(path, br#"{"limit":3,"not/declared":true}"#).unwrap();
    let expected = json!({
        "code":"value_invalid", "message":"a: /not~1declared", "path":path,
        "pointer":"/not~1declared"
    });
    assert_eq!(
        serde_json::to_value(watch_row().file_error).unwrap(),
        expected
    );
    for _ in 0..3 {
        assert_eq!(
            serde_json::to_value(&owner.polled_status().unwrap().file_errors[0].error).unwrap(),
            expected
        );
    }
    let status = config_status(&handler).await;
    assert_eq!(status["status"]["state"], "stamped");
    assert_eq!(
        status["status"]["file_errors"],
        json!([{
            "module_id":"a", "code":"value_invalid", "message":"a: /not~1declared", "path":path,
            "pointer":"/not~1declared"
        }])
    );
    let text = captured_logs(&logs);
    assert_eq!(
        text.matches("user settings file refused").count(),
        1,
        "{text}"
    );
    let shown = owner
        .settings_show(BTreeSet::new(), "a".into(), None, &BTreeSet::new(), "linux")
        .unwrap();
    assert_eq!(
        serde_json::to_value(shown).unwrap()["effective"]["limit"],
        1
    );

    std::fs::write(path, br#"{"limit":4,"not/declared":true}"#).unwrap();
    assert_eq!(owner.polled_status().unwrap().file_errors.len(), 1);
    assert!(watch_row().file_error.is_some());
    assert_eq!(
        captured_logs(&logs)
            .matches("user settings file refused")
            .count(),
        2
    );

    std::fs::write(path, br#"{"limit":4}"#).unwrap();
    assert!(watch_row().file_error.is_none());
    assert!(owner.polled_status().unwrap().file_errors.is_empty());
    assert_eq!(
        captured_logs(&logs)
            .matches("user settings file accepted after refusal")
            .count(),
        1
    );
    let shown = owner
        .settings_show(BTreeSet::new(), "a".into(), None, &BTreeSet::new(), "linux")
        .unwrap();
    assert_eq!(
        serde_json::to_value(shown).unwrap()["effective"]["limit"],
        1
    );
}

#[tokio::test]
async fn project_settings_status_keeps_completed_rows_when_a_root_stalls() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let fast = root(&rig.project_scratch, "fast");
    let slow = root(&rig.project_scratch, "slow");
    write_layer(&rig.workspace, 4);
    let fast_file = write_layer(&fast, 3);
    write_layer(&slow, 3);
    rig.set_projects(vec![
        member("fast", Some("W"), &[&fast]),
        member("slow", Some("W"), &[&slow]),
    ]);
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    let (entered, held) = std::sync::mpsc::channel();
    *rig.registry.pool.before_work.lock().unwrap() = Some(Arc::new(move |path| {
        if path == slow {
            entered.send(()).unwrap();
            let _ = wait.lock().unwrap().recv();
        }
    }));
    let reply = config_status(&status_handler(&rig)).await;
    drop(release);
    assert!(
        held.try_recv().is_ok(),
        "slow root must have reached the gate"
    );
    let status = &reply["status"];
    assert_eq!(
        status["file_errors_incomplete"],
        json!({"reason":"config_unavailable"})
    );
    assert_eq!(
        status["file_errors"],
        json!([{
            "module_id":"a", "project_id":"fast", "workspace_id":"W",
            "code":"bound_violated", "message":"/limit is not valid here (bound_violated)",
            "layer":"project", "path":fast_file, "pointer":"/limit"
        }])
    );
}

#[tokio::test]
async fn project_settings_watch_projects_isolate_validation_and_resync_on_drop() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let private = root(&rig.project_scratch, "private");
    rig.set_projects(vec![
        member("B", Some("W"), &[&private]),
        member("C", None, &[]),
        member("A", Some("W"), &[]),
    ]);
    let mut get = ConfigGetRequest::new();
    get.project_id = Some("C".into());
    let read = rig
        .owner
        .prepare_unstamped_project_get(ConnectionId::new(10), "a".into(), get)
        .unwrap()
        .unwrap();
    assert!(rig
        .owner
        .read_unstamped_project(read, None)
        .await
        .unwrap()
        .active
        .unwrap()
        .attempt
        .is_none());

    let handler = ControlHandler::new(Arc::new(crate::Registry::default()))
        .with_config_runtime(rig.owner.clone());
    let connect = |id| {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        (
            RouteCtx {
                connection_id: ConnectionId::new(id),
                egress: FrameSink::new(tx),
            },
            rx,
        )
    };
    let (legacy, mut legacy_rx) = connect(76);
    let (opted, mut opted_rx) = connect(77);
    let (baseline, mut baseline_rx) = connect(78);
    let legacy_request = json!({"op":"config.watch"});
    owner_connection(&handler, baseline.connection_id);
    assert!(request(&handler, &baseline, 1, legacy_request.clone())
        .await
        .is_empty());
    let baseline_resync = event_frame(&mut baseline_rx).await;
    handler.cleanup_connection(baseline.connection_id).unwrap();
    let workspace = write_layer(&rig.workspace, 4);
    let project_file = write_layer(&private, 6);

    owner_connection(&handler, legacy.connection_id);
    let refused = request(
        &handler,
        &opted,
        2,
        json!({"op":"config.watch", "projects":true}),
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&refused[0].body).unwrap()["code"],
        "owner_required"
    );
    owner_connection(&handler, opted.connection_id);
    let described = request(&handler, &opted, 3, json!({"op":"server.describe"})).await;
    let described: serde_json::Value = serde_json::from_slice(&described[0].body).unwrap();
    assert!(described["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("config.settings.projects/v1")));

    assert!(request(&handler, &legacy, 4, legacy_request)
        .await
        .is_empty());
    let legacy_resync = event_frame(&mut legacy_rx).await;
    assert_eq!(legacy_resync.body, baseline_resync.body);
    let user_only: serde_json::Value = serde_json::from_slice(&legacy_resync.body).unwrap();
    let watch = json!({"op":"config.watch", "projects":true});
    assert!(request(&handler, &opted, 5, watch.clone()).await.is_empty());
    let initial = event(&mut opted_rx).await;
    assert_eq!(initial["event"], "resync");
    let rows = initial["modules"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    let (users, projects): (Vec<_>, Vec<_>) =
        rows.iter().partition(|row| row["project_id"].is_null());
    let daemon = users
        .iter()
        .find(|row| row["module_id"] == "daemon")
        .unwrap();
    assert_eq!(daemon["display_name"], "CortexKit service");
    assert_eq!(user_only["modules"], json!(users));
    assert_eq!(projects[0]["project_id"], "A");
    assert_eq!(projects[1]["project_id"], "B");
    assert_eq!(projects[0]["workspace_id"], "W");
    assert_eq!(projects[1]["workspace_id"], "W");
    let modules = request(&handler, &opted, 6, json!({"op":"config.modules"})).await;
    let ConfigControlResponse::Modules { modules, .. } =
        serde_json::from_slice(&modules[0].body).unwrap()
    else {
        panic!("expected config.modules response")
    };
    assert_eq!(serde_json::to_value(modules).unwrap(), user_only["modules"]);

    let replace_workspace = |bytes: &[u8]| {
        // A watch may read this layer while the test updates it. Publish the
        // entire replacement at once so the scan sees either complete file.
        let replacement = workspace.with_extension("replacement");
        std::fs::write(&replacement, bytes).unwrap();
        std::fs::rename(replacement, &workspace).unwrap();
    };
    // The limit may only increase across layers. Raising W's limit to 7
    // invalidates B's override of 6, but A inherits 7 and remains valid.
    replace_workspace(br#"{"limit":7}"#);
    let user_change = complete_project_watch_user_change(&mut opted_rx).await;
    assert_eq!(
        user_change["view_problems"],
        json!([{
            "scope":"project", "project_id":"B", "code":"bound_violated", "pointer":"/limit",
            "rule":"bound", "file": project_file
        }])
    );
    assert_eq!(
        complete_project_watch_user_change(&mut legacy_rx).await,
        user_change
    );
    let invalid_b = event(&mut opted_rx).await;
    assert_eq!(invalid_b["event"], "change");
    assert_eq!(invalid_b["project_id"], "B");
    assert_eq!(invalid_b["workspace_id"], "W");
    assert!(invalid_b["file_error"].is_object());
    assert_eq!(invalid_b["file_error"]["layer"], "project");
    assert_eq!(invalid_b["file_error"]["path"], json!(project_file));
    assert_eq!(invalid_b["file_error"]["pointer"], "/limit");
    assert_eq!(invalid_b["status"], projects[1]["status"]);
    assert!(matches!(legacy_rx.try_recv(), Err(TryRecvError::Empty)));

    replace_workspace(b"not jsonc");
    let user_change = complete_project_watch_user_change(&mut opted_rx).await;
    assert_eq!(user_change["view_problems"].as_array().unwrap().len(), 2);
    assert_eq!(
        complete_project_watch_user_change(&mut legacy_rx).await,
        user_change
    );
    for project in ["A", "B"] {
        let invalid_file = event(&mut opted_rx).await;
        assert_eq!(invalid_file["event"], "change");
        assert_eq!(invalid_file["project_id"], project);
        assert_eq!(invalid_file["file_error"]["code"], "value_invalid");
        assert_eq!(invalid_file["file_error"]["layer"], "workspace");
        assert_eq!(invalid_file["file_error"]["path"], json!(workspace));
        assert!(invalid_file["file_error"].get("pointer").is_none());
    }
    assert!(matches!(legacy_rx.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(opted_rx.try_recv(), Err(TryRecvError::Empty)));

    rig.set_projects(vec![member("A", Some("W"), &[]), member("C", None, &[])]);
    let dropped = event(&mut opted_rx).await;
    assert_eq!(dropped["event"], "resync");
    assert_eq!(dropped["modules"].as_array().unwrap().len(), 3);
    assert_eq!(dropped["modules"][1]["project_id"], "A");
    assert_eq!(dropped["modules"][2]["module_id"], "daemon");
    let user_change = event(&mut legacy_rx).await;
    assert!(user_change.get("project_id").is_none());
    assert_eq!(
        user_change["view_problems"],
        dropped["modules"][0]["view_problems"]
    );
    assert_eq!(user_change["view_problems"][0]["project_id"], "A");
    assert_eq!(user_change["view_problems"].as_array().unwrap().len(), 1);
    assert!(matches!(legacy_rx.try_recv(), Err(TryRecvError::Empty)));
    handler.cleanup_connection(opted.connection_id).unwrap();
    handler.cleanup_connection(legacy.connection_id).unwrap();
    #[cfg(target_os = "linux")]
    project_vectors::assert_watch_samples(
        [
            ("project-watch.request.json", watch),
            ("project-watch.resync.json", initial),
            ("project-watch.change.json", invalid_b),
            ("project-watch.drop.resync.json", dropped),
        ],
        &rig,
    );
}

async fn complete_project_watch_user_change(
    rx: &mut tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>,
) -> Value {
    tokio::time::timeout(Duration::from_secs(7), async {
        loop {
            let change = event(rx).await;
            assert_eq!(change["event"], "change");
            assert_eq!(change["module_id"], "a");
            assert!(change.get("project_id").is_none());
            // A budget-limited scan can publish an incomplete result before the
            // next poll finishes validation. A complete result must have the
            // expected diagnostics, even if it is the first event we receive.
            if change["project_scan_incomplete"] != true {
                return change;
            }
        }
    })
    .await
    .expect("watch did not publish a complete project scan")
}

#[tokio::test]
async fn project_settings_stamped_proposal_and_activation_leave_legacy_reads_unchanged() {
    let rig = CaptureRig::new();
    let private = root(&rig.project_scratch, "private");
    rig.set_projects(vec![member("A", None, &[&private])]);
    rig.owner.refresh_project_membership().await.unwrap();
    let cutoffs = [
        None,
        Some(ConfigThrough::Default),
        Some(ConfigThrough::User),
        Some(ConfigThrough::Workspace),
    ];
    let legacy_show = |through| {
        serde_json::to_vec(
            &rig.owner
                .settings_show(
                    BTreeSet::new(),
                    "a".into(),
                    through,
                    &BTreeSet::new(),
                    "linux",
                )
                .unwrap(),
        )
        .unwrap()
    };
    let legacy_modules =
        || serde_json::to_vec(&rig.owner.settings_modules(BTreeSet::new()).unwrap()).unwrap();
    let before = cutoffs.map(legacy_show);
    let legacy = legacy_modules();
    let path = write_layer(&private, 9);
    rig.owner.refresh_settings_projects(true).await.unwrap();
    let rows = || {
        let response = rig
            .owner
            .observe_settings_rows(BTreeSet::new(), true, true)
            .unwrap()
            .unwrap()
            .response;
        let ConfigControlResponse::Modules { modules, .. } = response else {
            panic!("expected modules")
        };
        modules
    };
    assert_eq!(rows()[1].status, "pending_proposal");
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    assert_eq!(
        show(&rig, "A", None).await.unwrap()["pending_plan"],
        serde_json::to_value(&plan.digest).unwrap()
    );
    assert_eq!(cutoffs.map(legacy_show), before);
    assert_eq!(legacy_modules(), legacy);
    let generation = rig.apply(&plan).await.unwrap();
    assert_eq!(legacy_modules(), legacy);
    let pending = rows();
    assert_eq!(pending[1].status, "pending_activation");
    assert_eq!(pending[1].approved_generation, Some(generation));
    assert_eq!(pending[1].active_generation, None);
    std::fs::write(&path, b"not jsonc").unwrap();
    rig.owner
        .refresh_settings_projects_inner(true, false)
        .await
        .unwrap();
    let invalid = rows();
    assert_eq!(invalid[1].status, "pending_activation");
    assert_eq!(
        invalid[1].file_error.as_ref().unwrap().code,
        "value_invalid"
    );
    let shown = show(&rig, "A", None).await.unwrap();
    assert_eq!(shown["file_error"]["code"], "value_invalid");
    assert_eq!(shown["effective"]["limit"], 9);
    assert_eq!(legacy_modules(), legacy);
    for (through, before) in cutoffs.into_iter().zip(before) {
        let mut expected: serde_json::Value = serde_json::from_slice(&before).unwrap();
        expected["base_generation"] = generation.into();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&legacy_show(through)).unwrap(),
            expected
        );
    }
}

fn settings_test_file(path: &std::path::Path, value: &[u8], age: u64) {
    std::fs::write(path, value).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(age)),
        )
        .unwrap();
}

#[tokio::test]
async fn project_settings_poll_reuses_only_unchanged_nonracy_inputs() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let a = root(&rig.project_scratch, "a");
    let b = root(&rig.project_scratch, "b");
    let set = |workspace| {
        rig.set_projects(vec![
            member("A", workspace, &[&a]),
            member("B", None, &[&b]),
        ])
    };
    set(None);
    let a_file = root(&a, ".cortexkit").join("a.jsonc");
    let b_file = root(&b, ".cortexkit").join("a.jsonc");
    settings_test_file(&a_file, br#"{"limit":4}"#, 10);
    settings_test_file(
        &rig.rig.path.join("subc.jsonc"),
        &std::fs::read(rig.rig.path.join("subc.jsonc")).unwrap(),
        10,
    );
    settings_test_file(
        std::path::Path::new(&rig.rig.declaration.user_file),
        br#"{"limit":1}"#,
        10,
    );
    let scan = || rig.owner.refresh_settings_projects_inner(true, false);
    let counts = || rig.owner.settings_project_poll_counts();
    scan().await.unwrap();
    let first = counts();
    assert!(first.0 > 0);
    assert_eq!(first.1, 1);
    assert!(first.2 >= 2);
    let mut changes = rig.owner.subscribe_settings();
    scan().await.unwrap();
    assert_eq!(counts(), first, "idle tick must not read or parse inputs");
    assert!(!changes.has_changed().unwrap());

    settings_test_file(&a_file, br#"{"limit":5}"#, 20);
    scan().await.unwrap();
    assert_eq!(counts(), (first.0, first.1 + 1, first.2 + 1));
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();

    settings_test_file(&a_file, br#"{"limit":6}"#, 0);
    scan().await.unwrap();
    let recent = counts();
    changes.borrow_and_update();
    // Nothing changes in metadata between these reads. A version recorded
    // near the write must still be read again because an edit can leave its metadata unchanged.
    scan().await.unwrap();
    assert_eq!(counts(), (recent.0, recent.1 + 1, recent.2 + 1));
    assert!(!changes.has_changed().unwrap());
    let mtime = a_file.metadata().unwrap().modified().unwrap();
    std::fs::write(&a_file, br#"{"limit":7}"#).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&a_file)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    scan().await.unwrap();
    assert!(changes.has_changed().unwrap());

    settings_test_file(&a_file, br#"{"limit":7}"#, 20);
    scan().await.unwrap();
    changes.borrow_and_update();
    let before = counts();
    settings_test_file(&b_file, br#"{"limit":2}"#, 20);
    scan().await.unwrap();
    assert_eq!(counts(), (before.0, before.1 + 1, before.2 + 1));
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();
    std::fs::remove_file(b_file).unwrap();
    scan().await.unwrap();
    assert!(changes.has_changed().unwrap());

    changes.borrow_and_update();
    let before = counts();
    set(Some("W"));
    scan().await.unwrap();
    assert!(changes.has_changed().unwrap());
    assert_eq!(
        (counts().0, counts().1),
        (before.0, before.1),
        "registry edits need not reread unchanged bytes"
    );
    assert!(counts().2 > before.2);

    let mut declaration = rig.rig.declaration.clone();
    // With another schema the same file breaks a rule that refuses all of it.
    declaration.schema["properties"]["limit"]["x-ck-bound"] = json!("lower_only");
    rig.owner
        .declare(ConnectionId::new(44), "a", declaration, true)
        .unwrap();
    scan().await.unwrap();
    let response = rig
        .owner
        .observe_settings_rows(BTreeSet::new(), true, true)
        .unwrap()
        .unwrap()
        .response;
    let ConfigControlResponse::Modules { modules, .. } = response else {
        panic!("expected modules")
    };
    let row = modules
        .iter()
        .find(|row| row.module_id == "a" && row.project_id.as_deref() == Some("A"))
        .unwrap();
    assert_eq!(
        row.file_error.as_ref().unwrap().pointer.as_deref(),
        Some("/limit")
    );
}

#[tokio::test]
async fn project_settings_watch_both_scopes_are_silent_on_idle_ticks() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let project = root(&rig.project_scratch, "quiet");
    let layer = root(&project, ".cortexkit").join("a.jsonc");
    settings_test_file(&layer, br#"{"limit":4}"#, 10);
    rig.set_projects(vec![member("quiet", None, &[&project])]);
    let enumerations = || {
        rig.registry
            .enumerations
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let before = enumerations();
    let watch = rig.owner.begin_project_settings_watch();
    let (delivery, first, second) = tokio::join!(
        rig.owner.refresh_settings_projects(false),
        rig.owner.refresh_settings_projects(true),
        rig.owner.refresh_settings_projects(true),
    );
    for result in [delivery, first, second] {
        result.unwrap();
    }
    assert_eq!(
        enumerations() - before,
        1,
        "delivery and both watches must share a scan"
    );
    drop(watch);
    let handler = status_handler(&rig);
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(73),
        egress: FrameSink::new(tx),
    };
    owner_connection(&handler, ctx.connection_id);
    for (corr, projects) in [(31, true), (32, false)] {
        assert!(request(
            &handler,
            &ctx,
            corr,
            json!({"op":"config.watch", "projects": projects})
        )
        .await
        .is_empty());
        let frame = event_frame(&mut rx).await;
        assert_eq!(frame.header.corr, corr);
        let event: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(event["event"], "resync");
    }
    let before = rig
        .registry
        .enumerations
        .load(std::sync::atomic::Ordering::Relaxed);
    let changes = rig.owner.subscribe_settings();
    let extra = tokio::time::timeout(Duration::from_millis(6500), rx.recv()).await;
    assert!(
        extra.is_err(),
        "unexpected watch event: {:?}",
        extra.ok().flatten().map(|frame| frame.frame)
    );
    assert!(
        rig.registry
            .enumerations
            .load(std::sync::atomic::Ordering::Relaxed)
            >= before + 2
    );
    assert!(
        !changes.has_changed().unwrap(),
        "idle refresh published an owner change"
    );
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn project_settings_poll_cost_twenty_seven_by_fifty() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let template = rig.rig.declaration.clone();
    let mut modules = vec!["a".to_owned()];
    for i in 1..27 {
        let module = format!("mod-{i}");
        let mut declaration = template.clone();
        declaration.user_file = rig
            .rig
            .path
            .join("cortexkit")
            .join(format!("{module}.jsonc"))
            .to_string_lossy()
            .into_owned();
        rig.owner
            .declare(ConnectionId::new(100 + i), &module, declaration, true)
            .unwrap();
        modules.push(module);
    }
    for module in &modules {
        settings_test_file(
            &rig.rig
                .path
                .join("cortexkit")
                .join(format!("{module}.jsonc")),
            br#"{"limit":1}"#,
            10,
        );
    }
    let daemon = rig.rig.path.join("subc.jsonc");
    settings_test_file(&daemon, &std::fs::read(&daemon).unwrap(), 10);
    let mut projects = Vec::new();
    for i in 0..50 {
        let id = format!("project-{i}");
        let directory = root(&rig.project_scratch, &id);
        let layers = root(&directory, ".cortexkit");
        for module in &modules {
            settings_test_file(
                &layers.join(format!("{module}.jsonc")),
                br#"{"limit":4}"#,
                10,
            );
        }
        projects.push(member(&id, None, &[&directory]));
    }
    rig.set_projects(projects);

    let measure = std::time::Instant::now();
    rig.owner
        .refresh_settings_projects_inner(true, false)
        .await
        .unwrap();
    // One look has two seconds. On a busy computer the next one goes on where it stopped.
    for _ in 0..20 {
        let before = rig.owner.settings_project_poll_counts();
        rig.owner
            .refresh_settings_projects_inner(true, false)
            .await
            .unwrap();
        if rig.owner.settings_project_poll_counts() == before {
            break;
        }
    }
    let cold_tick = measure.elapsed();
    let first = rig.owner.settings_project_poll_counts();
    assert_eq!(first.1, 1350);
    let measure = std::time::Instant::now();
    rig.owner
        .refresh_settings_projects_inner(true, false)
        .await
        .unwrap();
    let warm_tick = measure.elapsed();
    assert_eq!(rig.owner.settings_project_poll_counts(), first);

    rig.owner.reset_settings_project_poll().await;
    let handler = status_handler(&rig);
    let measure = std::time::Instant::now();
    let mut cold = config_status(&handler).await;
    for _ in 0..20 {
        if cold["status"].get("file_errors_incomplete").is_none() {
            break;
        }
        cold = config_status(&handler).await;
    }
    let cold_status = measure.elapsed();
    let first = rig.owner.settings_project_poll_counts();
    let measure = std::time::Instant::now();
    let warm = config_status(&handler).await;
    let warm_status = measure.elapsed();
    assert_eq!(rig.owner.settings_project_poll_counts(), first);
    assert!(cold["status"].get("file_errors_incomplete").is_none());
    assert_eq!(cold["status"]["file_errors"], warm["status"]["file_errors"]);
    eprintln!("27 x 50: tick cold={cold_tick:?} warm={warm_tick:?}; status cold={cold_status:?} warm={warm_status:?}");
}
