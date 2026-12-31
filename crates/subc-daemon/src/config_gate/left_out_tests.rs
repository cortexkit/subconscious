//! A project's file with a setting that doesn't fit, from the file to what
//! modules, pages and commands show.

use super::*;
use crate::config_store::DueSettings;
use subc_protocol::config::{ConfigGetReply, ConfigView};

const CONNECTION: ConnectionId = ConnectionId::new(10);

fn project_file(rig: &CaptureRig, text: &str) -> PathBuf {
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", None, &[&project])]);
    let file = root(&project, ".cortexkit").join("a.jsonc");
    std::fs::write(&file, text).unwrap();
    file
}

fn unstamped(text: &str) -> (CaptureRig, PathBuf) {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let file = project_file(&rig, text);
    (rig, file)
}

async fn get(rig: &CaptureRig) -> Result<ConfigView> {
    let mut request = ConfigGetRequest::new();
    request.project_id = Some("P".into());
    let read = rig
        .owner
        .prepare_unstamped_project_get(CONNECTION, "a".into(), request)?
        .unwrap();
    let reply = rig.owner.read_unstamped_project(read, None).await?;
    Ok(reply.active.unwrap())
}

async fn hints(rig: &CaptureRig) -> usize {
    let (sender, mut hints) = tokio::sync::mpsc::unbounded_channel();
    rig.owner.poll_unstamped_projects(sender).await.unwrap();
    std::iter::from_fn(|| hints.try_recv().ok()).count()
}

fn project_bytes(view: &ConfigView) -> Vec<u8> {
    let layer = view
        .layers
        .iter()
        .find(|layer| layer.layer == ConfigLayer::Project)
        .unwrap();
    let bytes = layer.bytes.clone().unwrap();
    assert_eq!(
        layer.digest.as_ref(),
        Some(&subc_config::raw_digest(&bytes)),
        "the digest belongs to the bytes"
    );
    bytes
}

/// The module gets the rest of the file, in `effective` and in the file's own
/// bytes, and the rows say what is missing. When somebody saves a fixed file,
/// the module is told and gets the file itself again.
#[tokio::test]
async fn left_out_a_module_gets_the_rest_of_the_file_and_the_whole_after_a_fix() {
    let (rig, file) = unstamped(r#"{"limit":9,"later":{"on":true}}"#);
    let view = get(&rig).await.unwrap();
    assert_eq!(view.effective["limit"], 9);
    assert_eq!(view.sources["/limit"], subc_config::Layer::Project);
    assert_eq!(project_bytes(&view), br#"{"limit":9}"#);
    assert_eq!(
        serde_json::to_value(&view.left_out).unwrap(),
        json!([{"path":"/later", "layer":"project", "code":"unknown",
            "message":"This version doesn't know this setting, so it isn't used. A newer version may know it."}])
    );
    // The reply crosses the wire with the changed bytes and the rows.
    let reply = ConfigGetReply::new(Some(view), None);
    let wire = serde_json::to_vec(&reply).unwrap();
    assert_eq!(
        serde_json::from_slice::<ConfigGetReply>(&wire).unwrap(),
        reply
    );

    assert_eq!(hints(&rig).await, 0);
    let fixed = b"{\"limit\":9} // fixed";
    std::fs::write(&file, fixed).unwrap();
    assert_eq!(hints(&rig).await, 1);
    let view = get(&rig).await.unwrap();
    assert!(view.left_out.is_empty());
    assert_eq!(project_bytes(&view), fixed);
}

/// `config.show` keeps the file as it is and names the line, and so does
/// `config.status`, which no longer calls the file refused. A limit that
/// doesn't count is a warning.
#[tokio::test]
async fn left_out_lines_are_named_by_show_and_status_with_a_warning_for_a_limit() {
    let (rig, _) = unstamped(r#"{"limit":"low","later":1}"#);
    let shown = show(&rig, "P", None).await.unwrap();
    let notes = shown["notes"].as_array().unwrap();
    let mut rows: Vec<_> = notes
        .iter()
        .map(|note| {
            (
                note["path"].as_str().unwrap(),
                note["code"].as_str().unwrap(),
            )
        })
        .collect();
    rows.sort_unstable();
    assert_eq!(rows, [("/later", "unknown"), ("/limit", "invalid")]);
    let limit = notes.iter().find(|note| note["path"] == "/limit").unwrap();
    assert_eq!(
        *limit,
        json!({"path":"/limit", "project_id":"P", "code":"invalid", "layer":"project",
            "warning":true,
            "message":"The value doesn't fit this version (it has to be a whole number), so it isn't used. Careful: the project expects a limit here that doesn't count on this computer."})
    );
    assert_eq!(shown["effective"]["limit"], 1);
    let file = shown["layers"].as_array().unwrap().last().unwrap();
    assert_eq!(file["document"], json!({"limit":"low","later":1}));

    let status = config_status(&status_handler(&rig)).await;
    assert_eq!(status["status"]["setting_notes"], json!({"a": notes}));
    assert!(status["status"].get("file_errors").is_none(), "{status}");
    #[cfg(target_os = "linux")]
    project_vectors::assert_left_out_samples(shown, status, &get(&rig).await.unwrap(), &rig);
}

/// A malformed file or an invalid known value still refuses the whole file.
#[tokio::test]
async fn left_out_changes_nothing_for_files_that_are_refused_as_a_whole() {
    let (rig, file) = unstamped("not jsonc");
    assert!(get(&rig).await.is_err());
    std::fs::write(&file, b"[1]").unwrap();
    assert_eq!(get(&rig).await.unwrap_err().code, "value_invalid");
    // The limit may only be raised, and the built-in one is 1.
    std::fs::write(&file, br#"{"limit":0,"later":1}"#).unwrap();
    assert_eq!(get(&rig).await.unwrap_err().code, "bound_violated");

    std::fs::write(&file, br#"{"limit":9}"#).unwrap();
    get(&rig).await.unwrap();
    let user = &rig.rig.declaration.user_file;
    std::fs::write(user, br#"{"limit":"wrong","later":1}"#).unwrap();
    assert_eq!(get(&rig).await.unwrap_err().code, "value_invalid");
    std::fs::write(user, br#"{"limit":2}"#).unwrap();
    get(&rig).await.unwrap();

    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", Some("W"), &[&project])]);
    let workspace = write_layer(&rig.workspace, 5);
    get(&rig).await.unwrap();
    std::fs::write(workspace, br#"{"limit":"wrong","later":1}"#).unwrap();
    assert_eq!(get(&rig).await.unwrap_err().code, "value_invalid");
}

fn user_get(rig: &CaptureRig, connection: u64) -> Result<ConfigGetReply> {
    rig.owner
        .module_get(ConnectionId::new(connection), "a", ConfigGetRequest::new())
}

fn user_show(rig: &CaptureRig) -> Value {
    let response = rig
        .owner
        .settings_show(
            BTreeSet::from(["a".into()]),
            "a".into(),
            None,
            &BTreeSet::new(),
            "linux",
        )
        .unwrap();
    serde_json::to_value(response).unwrap()
}

fn user_file(rig: &CaptureRig, text: &str) {
    std::fs::write(&rig.rig.declaration.user_file, text).unwrap();
}

#[tokio::test]
async fn left_out_only_the_module_gets_the_value_of_an_unknown_user_setting() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    user_file(&rig, r#"{"limit":8,"future":"never-display-this"}"#);
    let view = user_get(&rig, 10).unwrap().active.unwrap();
    assert_eq!(view.effective, json!({"limit":8}));
    assert_eq!(
        serde_json::to_value(&view.left_out).unwrap()[0]["value"],
        "never-display-this"
    );
    assert!(!format!("{:?}", view.left_out).contains("never-display-this"));
    let layer = crate::config_gate::fleet::layers::user_layer(&view).unwrap();
    assert_eq!(layer.bytes.as_deref(), Some(br#"{"limit":8}"#.as_slice()));
    assert_eq!(
        layer.digest,
        Some(subc_config::raw_digest(br#"{"limit":8}"#))
    );
    let shown = user_show(&rig);
    let status = config_status(&status_handler(&rig)).await;
    let notes = &shown["notes"];
    assert_eq!(
        notes,
        &json!([{"path":"/future", "layer":"user", "code":"unknown",
        "message":"This version doesn't know this setting, so it isn't used. A newer version may know it."}])
    );
    assert_eq!(&status["status"]["setting_notes"]["a"], notes);
    assert!(status["status"].get("file_errors").is_none());
    assert!(!shown.to_string().contains("never-display-this"));
    assert!(!status.to_string().contains("never-display-this"));
    #[cfg(target_os = "linux")]
    project_vectors::assert_local_left_out_samples("user", shown, status, &rig);
}

#[test]
fn left_out_a_large_unknown_user_value_is_only_named() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let text = json!({"limit":8,"old":false,"future":"x".repeat(5000)}).to_string();
    user_file(&rig, &text);
    let view = user_get(&rig, 10).unwrap().active.unwrap();
    let mut rows: Vec<_> = view
        .left_out
        .iter()
        .map(|row| {
            let value = row.value.as_ref().map(|value| value.0.clone());
            (row.path.as_str(), value)
        })
        .collect();
    rows.sort_by_key(|row| row.0);
    assert_eq!(rows, [("/future", None), ("/old", Some(json!(false)))]);
}

#[tokio::test]
async fn left_out_an_unknown_workspace_setting_is_named_once_with_the_workspace_id() {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let first = root(&rig.project_scratch, "first");
    let second = root(&rig.project_scratch, "second");
    rig.set_projects(vec![
        member("P", Some("W"), &[&first]),
        member("Q", Some("W"), &[&second]),
    ]);
    let file = write_layer(&rig.workspace, 6);
    std::fs::write(file, br#"{"limit":6,"future":"never-display-this"}"#).unwrap();
    let view = get(&rig).await.unwrap();
    assert_eq!(view.effective["limit"], 6);
    assert_eq!(
        view.left_out[0].value, None,
        "a workspace's line isn't the person's own"
    );
    let shown = show(&rig, "P", None).await.unwrap();
    let status = config_status(&status_handler(&rig)).await;
    let notes = shown["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 1);
    let note = &notes[0];
    assert_eq!(note["layer"], "workspace");
    assert_eq!(note["workspace_id"], "W");
    assert_eq!(note["path"], "/future");
    assert_eq!(note["code"], "unknown");
    assert!(note.get("project_id").is_none());
    assert!(note.get("warning").is_none());
    assert_eq!(status["status"]["setting_notes"]["a"], shown["notes"]);
    assert!(!shown.to_string().contains("never-display-this"));
    assert!(!status.to_string().contains("never-display-this"));
    #[cfg(target_os = "linux")]
    project_vectors::assert_local_left_out_samples("workspace", shown, status, &rig);
}

#[tokio::test]
async fn left_out_unknown_members_in_groups_map_entries_and_list_items_keep_their_known_siblings() {
    let rig = CaptureRig::with_declaration(
        true,
        RootIoPool::new().unwrap(),
        false,
        |declaration| {
            let group = json!({"type":"object", "unevaluatedProperties":false,"description":"A group","properties":{"known":number(1)}});
            declaration.schema["properties"]["group"] = group.clone();
            declaration.schema["properties"]["map"] = json!({"type":"object","unevaluatedProperties":false,"description":"A map", "patternProperties":{"^.+$":group.clone()}});
            declaration.schema["properties"]["list"] =
                json!({"type":"array","description":"A list","default":[], "items":group});
        },
    );
    user_file(
        &rig,
        r#"{"group":{"known":2,"later":5},"map":{"entry":{"known":3,"later":5}},"list":[{"known":4,"later":5}]}"#,
    );
    let view = user_get(&rig, 10).unwrap().active.unwrap();
    assert_eq!(
        view.effective,
        json!({"limit":1,"group":{"known":2},"map":{"entry":{"known":3}},"list":[{"known":4}]})
    );
    assert_eq!(
        view.left_out
            .iter()
            .map(|row| row.path.as_str())
            .collect::<Vec<_>>(),
        ["/group/later", "/list/0/later", "/map/entry/later"]
    );
    user_file(&rig, r#"{"list":[{"known":"wrong","later":5}]}"#);
    assert_eq!(user_get(&rig, 10).unwrap_err().code, "value_invalid");
}

#[tokio::test]
async fn left_out_a_group_replacement_keeps_its_unused_members_but_a_new_list_does_not() {
    let rig = CaptureRig::with_declaration(
        true,
        RootIoPool::new().unwrap(),
        false,
        |declaration| {
            let group = json!({"type":"object", "unevaluatedProperties":false,"description":"A group","properties":{"known":number(1)}});
            declaration.schema["properties"]["group"] = group.clone();
            declaration.schema["properties"]["list"] =
                json!({"type":"array","description":"A list","default":[], "items":group});
        },
    );
    user_file(
        &rig,
        r#"{"group":{"known":2,"later":"keep me"},"list":[{"known":2,"later":"discard me"}]}"#,
    );
    let edits = serde_json::from_value(json!([
        {"module_id":"a","layer":"user","path":"/group","set":{"known":3}},
        {"module_id":"a","layer":"user","path":"/list","set":[{"known":4}]}
    ]))
    .unwrap();
    let prepared = rig
        .owner
        .prepare_control_edits(BTreeMap::from([("a".into(), 0)]), edits)
        .await
        .unwrap();
    let accepted = finish(&rig.owner, prepared);
    assert!(accepted.refusals.is_empty());
    assert_eq!(
        rig.owner.apply_unstamped_edits(&accepted.digest).unwrap(),
        Some(0)
    );
    let raw = crate::config_gate::capture::parse_layer(
        &std::fs::read(&rig.rig.declaration.user_file).unwrap(),
    )
    .unwrap();
    assert_eq!(
        raw,
        json!({"group":{"known":3,"later":"keep me"},"list":[{"known":4}]})
    );
    assert_eq!(
        user_get(&rig, 10).unwrap().active.unwrap().effective,
        json!({"group":{"known":3},"list":[{"known":4}],"limit":1})
    );
}

#[tokio::test]
async fn left_out_existing_unknown_user_lines_survive_service_edits_but_new_unknown_edits_are_refused(
) {
    let rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    user_file(&rig, r#"{"limit":2,"future":"keep this exactly"}"#);
    let plan = |path: &str| {
        let edit =
            serde_json::from_value(json!({"module_id":"a","layer":"user","path":path,"set":4}))
                .unwrap();
        rig.owner
            .prepare_control_edits(BTreeMap::from([("a".into(), 0)]), vec![edit])
    };
    let refused = plan("/future").await.unwrap();
    let view = finish(&rig.owner, refused);
    assert_eq!(view.refusals[0].code, "value_invalid");
    assert_eq!(
        view.refusals[0].message,
        "the path is not declared by the admitted schema"
    );
    let prepared = plan("/limit").await.unwrap();
    let accepted = finish(&rig.owner, prepared);
    assert!(accepted.refusals.is_empty());
    assert_eq!(
        rig.owner.apply_unstamped_edits(&accepted.digest).unwrap(),
        Some(0)
    );
    assert_eq!(
        std::fs::read_to_string(&rig.rig.declaration.user_file).unwrap(),
        r#"{"limit":4,"future":"keep this exactly"}"#
    );
}

/// Somebody who sets a value in the app is told at once that it doesn't fit.
/// A line that was there before doesn't stop the change of another setting.
#[tokio::test]
async fn left_out_is_no_answer_to_an_edit_with_a_value_that_doesnt_fit() {
    let (rig, _) = unstamped(r#"{"later":1}"#);
    let plan = |value: Value| {
        let edit = serde_json::from_value(json!({"module_id":"a","layer":"project",
            "project_id":"P","path":"/limit","set":value}))
        .unwrap();
        rig.owner
            .prepare_control_edits(BTreeMap::from([("a".into(), 0)]), vec![edit])
    };
    let refused = plan(json!("low")).await.unwrap();
    let view = rig.owner.capture_refusal(&refused).unwrap().unwrap();
    assert_eq!(view.refusals.len(), 1);
    assert_eq!(view.refusals[0].project_id.as_deref(), Some("P"));
    assert!(view.refusals[0].message.contains("/limit"));
    assert_eq!(view.refusals[0].code, "value_invalid");
    let accepted = plan(json!(4)).await.unwrap();
    assert!(rig.owner.capture_refusal(&accepted).unwrap().is_none());
}

fn number(default: i64) -> Value {
    json!({"type": "integer", "description": "A setting", "default": default})
}

fn stored(rig: &CaptureRig) -> ConfigView {
    let state = rig.owner.lock().unwrap();
    let (_, body) = state.store.loaded_admission_state();
    body.generations[&body.last_generation]
        .delivery
        .as_ref()
        .unwrap()
        .project_views["a"]["P"]
        .clone()
}

/// Start another version of the module, and return whether its settings were
/// taken over without an approval.
fn update(rig: &CaptureRig, connection: u64, restored: bool, settings: Value) -> bool {
    let before = {
        let mut state = rig.owner.lock().unwrap();
        let body = state.store.body().unwrap();
        let mut releases = body.releases.clone();
        let generation = body.last_generation;
        releases.modules.entry("a".into()).or_default().settings_due = Some(DueSettings {
            source: "CortexKit release: a".into(),
            version: Some("1.1.0".into()),
            restored,
        });
        state.store.record_releases(releases).unwrap();
        generation
    };
    rig.owner
        .delivery_spawned_in_slot(
            "a",
            tokio::time::Instant::now(),
            Duration::ZERO,
            Duration::ZERO,
            true,
        )
        .unwrap()
        .unwrap();
    let mut declaration = rig.rig.declaration.clone();
    declaration.schema["properties"] = settings;
    rig.owner
        .declare(ConnectionId::new(connection), "a", declaration, true)
        .unwrap();
    let mut state = rig.owner.lock().unwrap();
    let generation = state.store.body().unwrap().last_generation;
    if generation != before {
        state
            .store
            .record_delivery(&tuple(None), generation, true)
            .unwrap();
    }
    generation != before
}

#[tokio::test]
async fn left_out_a_stamped_user_setting_counts_again_after_undo_without_another_approval() {
    let wide = json!({"limit":number(1), "extra":number(2)});
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        declaration.schema["properties"] = wide.clone();
    });
    rig.set_projects(vec![]);
    user_file(&rig, r#"{"limit":4,"extra":9}"#);
    let prepared = rig.owner.prepare_pending_settings().await.unwrap().unwrap();
    let plan = finish(&rig.owner, prepared);
    let generation = rig.apply(&plan).await.unwrap();
    rig.owner
        .lock()
        .unwrap()
        .store
        .record_delivery(&tuple(None), generation, true)
        .unwrap();

    assert!(update(&rig, 20, false, json!({"limit":number(1)})));
    let delivered = user_get(&rig, 20).unwrap().active.unwrap();
    assert_eq!(delivered.effective, json!({"limit":4}));
    assert_eq!(delivered.left_out[0].code, "unknown");
    assert!(update(&rig, 30, true, wide));
    let delivered = user_get(&rig, 30).unwrap().active.unwrap();
    assert_eq!(delivered.effective, json!({"limit":4,"extra":9}));
    assert!(delivered.left_out.is_empty());
    assert_eq!(
        std::fs::read_to_string(&rig.rig.declaration.user_file).unwrap(),
        r#"{"limit":4,"extra":9}"#
    );
}

#[tokio::test]
async fn left_out_a_user_line_without_approval_provenance_waits_after_an_older_service_rewrites_the_record(
) {
    let wide = json!({"limit":number(1), "extra":number(2)});
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        declaration.schema["properties"] = wide.clone();
    });
    rig.set_projects(vec![]);
    user_file(&rig, r#"{"limit":4,"extra":9}"#);
    let prepared = rig.owner.prepare_pending_settings().await.unwrap().unwrap();
    let plan = finish(&rig.owner, prepared);
    let generation = rig.apply(&plan).await.unwrap();
    rig.owner
        .lock()
        .unwrap()
        .store
        .record_delivery(&tuple(None), generation, true)
        .unwrap();
    assert!(update(&rig, 20, false, json!({"limit":number(1)})));
    {
        let mut state = rig.owner.lock().unwrap();
        let mut releases = state.store.body().unwrap().releases.clone();
        let settings = releases
            .modules
            .get_mut("a")
            .unwrap()
            .settings
            .as_mut()
            .unwrap();
        assert_eq!(settings.suspended_local.len(), 1);
        // An older reader can rewrite the record but does not keep this member.
        settings.suspended_local.clear();
        state.store.record_releases(releases).unwrap();
    }
    assert!(update(&rig, 30, true, wide));
    let delivered = user_get(&rig, 30).unwrap().active.unwrap();
    assert_eq!(delivered.effective, json!({"limit":4,"extra":2}));
    assert_eq!(delivered.left_out[0].code, "waiting");
}

#[tokio::test]
async fn left_out_an_unknown_user_file_change_gets_a_plan_and_waits_when_the_setting_becomes_known()
{
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        declaration.schema["properties"] = json!({"limit":number(1)});
    });
    rig.set_projects(vec![]);
    user_file(&rig, r#"{"limit":4,"later":"never-display-this"}"#);
    let prepared = rig.owner.prepare_pending_settings().await.unwrap().unwrap();
    let plan = finish(&rig.owner, prepared);
    assert!(plan.refusals.is_empty());
    assert!(plan
        .skipped
        .iter()
        .any(|row| row.path == "/later" && row.code == "unknown"));
    assert!(!serde_json::to_string(&plan)
        .unwrap()
        .contains("never-display-this"));
    let generation = rig.apply(&plan).await.unwrap();
    rig.owner
        .lock()
        .unwrap()
        .store
        .record_delivery(&tuple(None), generation, true)
        .unwrap();
    let schema = json!({"limit":number(1),"later":{"type":"string","description":"New text","default":"built in"}});
    assert!(update(&rig, 20, false, schema));
    let delivered = user_get(&rig, 20).unwrap().active.unwrap();
    assert_eq!(delivered.effective, json!({"limit":4,"later":"built in"}));
    assert_eq!(delivered.left_out[0].code, "waiting");
    let shown = user_show(&rig);
    let status = config_status(&status_handler(&rig)).await;
    for (body, notes) in [
        (&shown, &shown["notes"]),
        (&status, &status["status"]["setting_notes"]["a"]),
    ] {
        assert!(
            notes
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note["path"] == "/later"
                    && note["code"] == "waiting"
                    && note["layer"] == "user"),
            "{body}"
        );
        assert!(!body.to_string().contains("never-display-this"));
    }
}

#[tokio::test]
async fn left_out_an_approved_unknown_workspace_line_waits_when_the_setting_becomes_known() {
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declaration| {
        declaration.schema["properties"] = json!({"limit":number(1)});
    });
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", Some("W"), &[&project])]);
    let file = write_layer(&rig.workspace, 6);
    std::fs::write(&file, br#"{"limit":6,"later":42}"#).unwrap();
    let prepared = rig.owner.prepare_pending_settings().await.unwrap().unwrap();
    let plan = finish(&rig.owner, prepared);
    assert!(plan.refusals.is_empty());
    assert!(
        plan.skipped.iter().any(|row| row.path == "/later"
            && row.code == "unknown"
            && row.workspace_id.as_deref() == Some("W")),
        "{plan:?}"
    );
    let generation = rig.apply(&plan).await.unwrap();
    rig.ack("P", generation);
    assert!(update(
        &rig,
        20,
        false,
        json!({"limit":number(1), "later":number(2)})
    ));
    let delivered = rig.get("P", 20).pending.unwrap();
    assert_eq!(delivered.effective, json!({"limit":6,"later":2}));
    assert_eq!(delivered.left_out[0].code, "waiting");
    assert_eq!(delivered.left_out[0].layer, ConfigLayer::Workspace);
    assert_eq!(std::fs::read(&file).unwrap(), br#"{"limit":6,"later":42}"#);
}

async fn approve(rig: &CaptureRig) {
    let prepared = rig.prepare().await.unwrap();
    // A module that reviews the files itself gets the same rest of the file.
    for (_, review) in prepared.project_reviews() {
        let (_, candidate) = review.for_module("a");
        let seen = subc_config::parse_layer(&project_bytes(&candidate)).unwrap();
        for row in &candidate.left_out {
            assert!(seen.pointer(&row.path).is_none(), "{seen}");
        }
    }
    let plan = finish(&rig.owner, prepared);
    assert!(plan.refusals.is_empty(), "{:?}", plan.refusals);
    let generation = rig.apply(&plan).await.unwrap();
    rig.ack("P", generation);
}

/// Nobody saw the unknown line when the file was approved. So it stays unused
/// when an update brings the setting, until somebody changes the line and that
/// change is approved.
#[tokio::test]
async fn left_out_lines_of_an_approved_file_dont_start_to_work_with_an_update() {
    let old = json!({"limit": number(1), "old": number(2)});
    let new = json!({"limit": number(1), "later": number(4)});
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declared| {
        declared.schema["properties"] = old.clone();
    });
    let text = r#"{"limit":9,"old":3,"later":5}"#;
    let file = project_file(&rig, text);
    approve(&rig).await;
    let approved = stored(&rig);
    assert_eq!(approved.effective, json!({"limit": 9, "old": 3}));
    assert_eq!(
        project_bytes(&approved),
        text.as_bytes(),
        "the store keeps the file"
    );
    let delivered = rig.get("P", 10).active.unwrap();
    assert_eq!(delivered.effective, approved.effective);
    assert_eq!(
        subc_config::parse_layer(&project_bytes(&delivered)).unwrap(),
        json!({"limit":9,"old":3})
    );
    assert_eq!(delivered.left_out[0].code, "unknown");

    assert!(update(&rig, 20, false, new));
    let delivered = rig.get("P", 20).pending.unwrap();
    assert_eq!(delivered.effective, json!({"limit": 9, "later": 4}));
    let mut rows: Vec<_> = delivered
        .left_out
        .iter()
        .map(|row| (row.path.as_str(), row.code.as_str()))
        .collect();
    rows.sort_unstable();
    assert_eq!(rows, [("/later", "waiting"), ("/old", "unknown")]);
    rig.ack("P", delivered.generation);
    let shown = show(&rig, "P", None).await.unwrap();
    let codes_of = |path: &str| -> Vec<_> {
        shown["notes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|note| note["path"] == path)
            .map(|note| note["code"].as_str().unwrap())
            .collect()
    };
    assert_eq!(codes_of("/later"), ["new", "waiting"]);
    assert_eq!(codes_of("/old"), ["removed"], "one note is enough");

    std::fs::write(&file, r#"{"limit":9,"later":6}"#).unwrap();
    approve(&rig).await;
    assert_eq!(stored(&rig).effective, json!({"limit": 9, "later": 6}));
    // Now it's an ordinary setting, so the first value can come back, too.
    std::fs::write(&file, r#"{"limit":9,"later":5}"#).unwrap();
    approve(&rig).await;
    assert_eq!(stored(&rig).effective, json!({"limit": 9, "later": 5}));
    assert!(rig.get("P", 20).active.unwrap().left_out.is_empty());
}

/// The undo of an update brings back what the update stopped using, but not a
/// line that was approved without an effect in between.
#[tokio::test]
async fn left_out_lines_come_back_with_an_undo_only_if_they_were_in_force() {
    let old = json!({"limit": number(1), "old": number(2), "gone": number(3)});
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declared| {
        declared.schema["properties"] = old.clone();
    });
    let file = project_file(&rig, r#"{"limit":9,"old":7}"#);
    approve(&rig).await;
    assert!(update(&rig, 20, false, json!({"limit": number(1)})));
    assert_eq!(stored(&rig).effective, json!({"limit": 9}));

    std::fs::write(&file, r#"{"limit":9,"old":7,"gone":8}"#).unwrap();
    approve(&rig).await;
    assert_eq!(stored(&rig).effective, json!({"limit": 9}));
    assert!(update(&rig, 30, true, old));
    assert_eq!(
        stored(&rig).effective,
        json!({"limit": 9, "old": 7, "gone": 3})
    );
}
