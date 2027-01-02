use super::*;
use crate::config_gate::runtime::settings::tests::SettingsRig;
use serde_json::{json, Value};

#[path = "settings_reader_tests.rs"]
mod reader;
#[path = "settings_safety_tests.rs"]
mod safety;
#[path = "waiting_change_by_agent_sample.rs"]
mod waiting_change_by_agent;

fn request(body: Value) -> Frame {
    request_with_corr(body, 91)
}

#[tokio::test]
async fn update_consent_config_show_returns_the_service_policy_for_remote_updates() {
    let rig = SettingsRig::new();
    let handler = handler(&rig);
    let (ctx, _rx) = context();
    let show = |handler: ControlHandler| {
        let ctx = ctx.clone();
        async move {
            let result = handler
                .handle_control_frame(
                    &ctx,
                    request(json!({"op":"config.show","module_id":"daemon","through":"user"})),
                )
                .await
                .unwrap();
            assert_eq!(result[0].header.ty, FrameType::Response);
            serde_json::from_slice::<Value>(&result[0].body).unwrap()
        }
    };
    let policy = subc_protocol::update_consent::MAY_UPDATE_FROM_ELSEWHERE;
    assert_eq!(show(handler.clone()).await[policy], true);
    assert_eq!(
        show(handler.with_privileged_operator_prompt(PrivilegedOperatorPrompt::Enforce)).await
            [policy],
        false
    );
}

fn request_with_corr(body: Value, corr: u64) -> Frame {
    Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn config_settings_watch_caps_open_subscriptions_per_connection() {
    let rig = SettingsRig::new();
    let handler = handler(&rig);
    let (ctx, _rx) = context();
    let watch = |corr| request_with_corr(json!({"op":"config.watch"}), corr);
    for corr in 1..=4 {
        assert!(handler
            .handle_control_frame(&ctx, watch(corr))
            .await
            .unwrap()
            .is_empty());
    }
    let fifth = handler.handle_control_frame(&ctx, watch(5)).await.unwrap();
    assert_eq!(fifth.len(), 1);
    assert_eq!(fifth[0].header.ty, FrameType::Error);
    let body: Value = serde_json::from_slice(&fifth[0].body).unwrap();
    assert_eq!(body["code"], "too_many_watches");
    assert!(body["message"].as_str().unwrap().contains("at most 4"));
    assert!(handler.cancel_config_settings_subscription(ctx.connection_id, 1));
    assert!(handler
        .handle_control_frame(&ctx, watch(5))
        .await
        .unwrap()
        .is_empty());
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

fn handler(rig: &SettingsRig) -> ControlHandler {
    let mut handler =
        ControlHandler::new(Arc::new(Registry::default())).with_config_runtime(rig.owner.clone());
    handler.safety_data_directory = rig.root.join("data");
    #[cfg(unix)]
    let observed = subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid());
    #[cfg(windows)]
    let observed = subc_protocol::peer::ObservedPeer::observed_sid(
        subc_os::named_pipe::current_user_sid_string().unwrap(),
    );
    #[cfg(any(unix, windows))]
    handler
        .observed_peers
        .lock()
        .unwrap()
        .insert(ConnectionId::new(77), observed);
    handler
}

fn context() -> (
    RouteCtx,
    tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    (
        RouteCtx {
            connection_id: ConnectionId::new(77),
            egress: crate::FrameSink::new(tx),
        },
        rx,
    )
}

async fn event(rx: &mut tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>) -> Value {
    // A loaded Windows runner can take several seconds to deliver a watch
    // event; the wait is a ceiling, not a timing assertion.
    let frame = tokio::time::timeout(Duration::from_secs(30), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(
        frame.header.ty,
        FrameType::StreamData,
        "unexpected settings watch frame body: {}",
        String::from_utf8_lossy(&frame.body)
    );
    assert_eq!(frame.header.corr, 91);
    serde_json::from_slice(&frame.body).unwrap()
}

fn normalize_pending_capture(
    value: serde_json::Value,
    root: &str,
    fingerprints: bool,
) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let file_id = map.get("platform").and_then(serde_json::Value::as_str) == Some("unix");
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| {
                        let value = if fingerprints && key == "digest" {
                            json!(format!("sha256:{}", "a".repeat(64)))
                        } else if file_id && matches!(key.as_str(), "device" | "inode") {
                            json!("1")
                        } else {
                            normalize_pending_capture(
                                value,
                                root,
                                fingerprints
                                    || matches!(
                                        key.as_str(),
                                        "state" | "expected" | "input_vector" | "reviewed_programs"
                                    ),
                            )
                        };
                        (key.replace(root, "/home/example"), value)
                    })
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .into_iter()
                .map(|value| normalize_pending_capture(value, root, fingerprints))
                .collect(),
        ),
        serde_json::Value::String(value) if fingerprints && value.starts_with("sha256:") => {
            json!(format!("sha256:{}", "a".repeat(64)))
        }
        serde_json::Value::String(value) => {
            serde_json::Value::String(value.replace(root, "/home/example"))
        }
        other => other,
    }
}

fn normalized_pending_view(
    view: subc_control::config::ConfigPlanView,
    root: &str,
) -> subc_control::config::ConfigPlanView {
    let mut plan: subc_config::Plan = serde_json::from_value(normalize_pending_capture(
        serde_json::to_value(view.plan).unwrap(),
        root,
        false,
    ))
    .unwrap();
    plan.daemon_incarnation = "example-daemon".into();
    let mut normalized = subc_control::config::ConfigPlanView::new(plan).unwrap();
    normalized.unstamped = view.unstamped;
    normalized.tightening_only = view.tightening_only;
    normalized.field_directions = Vec::new();
    normalized.refusals = view.refusals;
    normalized.settings_file_change = view.settings_file_change.map(|change| {
        serde_json::from_value(normalize_pending_capture(
            serde_json::to_value(change).unwrap(),
            root,
            false,
        ))
        .unwrap()
    });
    normalized
}

async fn pending_plan_samples(ctx: &RouteCtx) -> Vec<(String, Value)> {
    use subc_config::{ApplyKind, FieldChange, Layer, RecordedValue};
    use subc_protocol::config::ConfigReviewReply;

    async fn call(handler: &ControlHandler, ctx: &RouteCtx, body: Value) -> Value {
        let replies = Box::pin(handler.handle_control_frame(ctx, request(body)))
            .await
            .unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].header.ty, FrameType::Response);
        serde_json::from_slice(&replies[0].body).unwrap()
    }

    let mut samples = Vec::new();

    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    rig.write(
        br#"{"limit":5,"group":{"enabled":true},"credential":{"vault_ref":"sample-reference"}}"#,
    );
    let mut capture_handler = handler(&rig);
    let mut field = FieldChange::new(
        "sample-reader",
        "/limit",
        RecordedValue::new(json!(4)),
        RecordedValue::new(json!(5)),
        ApplyKind::Live,
    );
    field.old_source = Layer::User;
    field.new_source = Layer::User;
    capture_handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![field], vec![]));
    let plan_request = json!({"op":"config.plan"});
    let plan_reply = call(&capture_handler, ctx, plan_request.clone()).await;
    assert!(plan_reply["view"]["plan"]["changeset"]["apply_plan"]
        .get("edit_plan")
        .is_none());
    let raw_capture: subc_control::config::ConfigPlanView =
        serde_json::from_value(plan_reply["view"].clone()).unwrap();
    assert!(!raw_capture.unstamped);
    let root = rig.root.to_string_lossy().to_string();
    let capture = normalized_pending_view(raw_capture.clone(), &root);
    let capture_digest = serde_json::to_value(&capture.digest).unwrap();
    let capture_view = serde_json::to_value(&capture).unwrap();
    assert!(capture_view.get("field_directions").is_none());
    samples.push((
        "pending-capture-plan.json".to_string(),
        json!({"request": plan_request, "reply": {"op": "config.plan", "view": capture_view}}),
    ));

    let modules_request = json!({"op":"config.modules"});
    let mut modules_reply = call(&capture_handler, ctx, modules_request.clone()).await;
    let row = modules_reply["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module_id"] == "sample-reader")
        .unwrap()
        .clone();
    assert_eq!(
        row["pending_plan"],
        serde_json::to_value(&raw_capture.digest).unwrap()
    );
    assert_eq!(row["status"], "pending_proposal");
    for row in modules_reply["modules"].as_array_mut().unwrap() {
        if row["module_id"] == "sample-reader" {
            row["pending_plan"] = capture_digest.clone();
        }
    }
    samples.push((
        "pending-capture-modules.request.json".to_string(),
        modules_request,
    ));
    samples.push((
        "pending-capture-modules.reply.json".to_string(),
        modules_reply,
    ));

    let show_request = json!({"op":"config.show","module_id":"sample-reader"});
    let mut show_reply = call(&capture_handler, ctx, show_request.clone()).await;
    assert_eq!(
        show_reply["pending_plan"],
        serde_json::to_value(&raw_capture.digest).unwrap()
    );
    show_reply["pending_plan"] = capture_digest.clone();
    samples.push((
        "pending-capture-show.request.json".to_string(),
        show_request,
    ));
    samples.push(("pending-capture-show.reply.json".to_string(), show_reply));

    let (watch_ctx, mut watch_rx) = context();
    let watch_request = json!({"op":"config.watch","modules":["sample-reader"]});
    assert!(capture_handler
        .handle_control_frame(&watch_ctx, request_with_corr(watch_request.clone(), 92))
        .await
        .unwrap()
        .is_empty());
    let frame = tokio::time::timeout(Duration::from_secs(5), watch_rx.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(frame.header.ty, FrameType::StreamData);
    assert_eq!(frame.header.corr, 92);
    let mut resync: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(resync["event"], "resync");
    let row = resync["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module_id"] == "sample-reader")
        .unwrap()
        .clone();
    assert_eq!(
        row["pending_plan"],
        serde_json::to_value(&raw_capture.digest).unwrap()
    );
    for row in resync["modules"].as_array_mut().unwrap() {
        if row["module_id"] == "sample-reader" {
            row["pending_plan"] = capture_digest.clone();
        }
    }
    samples.push((
        "pending-capture-watch.request.json".to_string(),
        watch_request,
    ));
    samples.push(("pending-capture-watch.resync.json".to_string(), resync));
    assert!(capture_handler.cancel_config_settings_subscription(watch_ctx.connection_id, 92));

    let edit_rig = SettingsRig::new();
    edit_rig.stamp();
    edit_rig.activate();
    let mut edit_handler = handler(&edit_rig);
    let mut edit_field = FieldChange::new(
        "sample-reader",
        "/limit",
        RecordedValue::new(json!(4)),
        RecordedValue::new(json!(8)),
        ApplyKind::Live,
    );
    edit_field.old_source = Layer::User;
    edit_field.new_source = Layer::User;
    edit_handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![edit_field], vec![]));
    let edit_request = json!({"op":"config.plan","base_generations":{"sample-reader":1},"edits":[{"module_id":"sample-reader","layer":"user","path":"/limit","set":8}]});
    let edit_reply = call(&edit_handler, ctx, edit_request.clone()).await;
    assert!(edit_reply["view"]["plan"]["changeset"]["apply_plan"]["edit_plan"].is_object());
    let raw_edit: subc_control::config::ConfigPlanView =
        serde_json::from_value(edit_reply["view"].clone()).unwrap();
    assert_ne!(raw_edit.digest, raw_capture.digest);
    let edit_root = edit_rig.root.to_string_lossy().to_string();
    let edit = normalized_pending_view(raw_edit.clone(), &edit_root);
    let edit_view = serde_json::to_value(&edit).unwrap();
    samples.push((
        "pending-edit-plan.json".to_string(),
        json!({"request": edit_request, "reply": {"op": "config.plan", "view": edit_view}}),
    ));
    let edit_modules_request = json!({"op":"config.modules"});
    let edit_modules = call(&edit_handler, ctx, edit_modules_request.clone()).await;
    let edit_row = edit_modules["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module_id"] == "sample-reader")
        .unwrap();
    assert!(edit_row.get("pending_plan").is_none());
    assert_eq!(edit_row["status"], "adopted");
    samples.push((
        "pending-edit-modules.request.json".to_string(),
        edit_modules_request,
    ));
    samples.push(("pending-edit-modules.reply.json".to_string(), edit_modules));
    let edit_show_request = json!({"op":"config.show","module_id":"sample-reader"});
    let edit_show = call(&edit_handler, ctx, edit_show_request.clone()).await;
    assert!(edit_show.get("pending_plan").is_none());
    samples.push((
        "pending-edit-show.request.json".to_string(),
        edit_show_request,
    ));
    samples.push(("pending-edit-show.reply.json".to_string(), edit_show));
    edit_handler.cleanup_connection(ctx.connection_id).unwrap();

    let mut both_field = FieldChange::new(
        "sample-reader",
        "/limit",
        RecordedValue::new(json!(4)),
        RecordedValue::new(json!(8)),
        ApplyKind::Live,
    );
    both_field.old_source = Layer::User;
    both_field.new_source = Layer::User;
    capture_handler.config_review_test_reply =
        Some(ConfigReviewReply::new(vec![both_field], vec![]));
    let both_request = json!({"op":"config.plan","base_generations":{"sample-reader":1},"edits":[{"module_id":"sample-reader","layer":"user","path":"/limit","set":8}]});
    let both_reply = call(&capture_handler, ctx, both_request.clone()).await;
    assert!(both_reply["view"]["plan"]["changeset"]["apply_plan"]["edit_plan"].is_object());
    let both_edit: subc_control::config::ConfigPlanView =
        serde_json::from_value(both_reply["view"].clone()).unwrap();
    assert_ne!(both_edit.digest, raw_capture.digest);
    let mut both_modules = call(&capture_handler, ctx, json!({"op":"config.modules"})).await;
    let both_row = both_modules["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module_id"] == "sample-reader")
        .unwrap()
        .clone();
    assert_eq!(
        both_row["pending_plan"],
        serde_json::to_value(&raw_capture.digest).unwrap()
    );
    for row in both_modules["modules"].as_array_mut().unwrap() {
        if row["module_id"] == "sample-reader" {
            row["pending_plan"] = capture_digest.clone();
        }
    }
    samples.push((
        "pending-both-modules.request.json".to_string(),
        json!({"op":"config.modules"}),
    ));
    samples.push(("pending-both-modules.reply.json".to_string(), both_modules));
    let mut both_show = call(
        &capture_handler,
        ctx,
        json!({"op":"config.show","module_id":"sample-reader"}),
    )
    .await;
    assert_eq!(
        both_show["pending_plan"],
        serde_json::to_value(&raw_capture.digest).unwrap()
    );
    both_show["pending_plan"] = capture_digest.clone();
    samples.push((
        "pending-both-show.request.json".to_string(),
        json!({"op":"config.show","module_id":"sample-reader"}),
    ));
    samples.push(("pending-both-show.reply.json".to_string(), both_show));
    capture_handler
        .cleanup_connection(ctx.connection_id)
        .unwrap();
    capture_handler
        .cleanup_connection(watch_ctx.connection_id)
        .unwrap();
    samples
}

#[tokio::test]
async fn config_bad_number_watch_keeps_healthy_modules() {
    bad_number_rows().await;
}

#[tokio::test]
async fn config_modules_ignores_registration_only_prefix_children() {
    let rig = SettingsRig::new();
    let supervisor = SupervisorHandle::new();
    supervisor.set_reserved_nonce("federation", "owner-nonce".into());
    supervisor.set_spawn_nonce("federation", "owner-nonce".into());
    supervisor.set_reserved_prefixes("federation", &["fed:".into()]);
    let handler = handler(&rig).with_supervisor(supervisor);
    let (ctx, _owner_rx) = context();
    let (mut module_ctx, mut module_rx) = context();
    for (connection, module_id) in [
        (1, "federation"),
        (2, "fed:abc:ckbus"),
        (3, "fed:abc:settings"),
    ] {
        module_ctx.connection_id = ConnectionId::new(connection);
        let hello = ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest: ModuleManifest::builder(module_id, "1.0.0").build(),
            protocol_ver: PROTOCOL_VERSION,
            control_ops: None,
            launch_nonce: Some("owner-nonce".into()),
        };
        let frame = Frame::build(
            FrameType::Hello,
            control_flags(),
            0,
            0,
            1,
            serde_json::to_vec(&hello).unwrap(),
        )
        .unwrap();
        let reply = handler
            .handle_control_frame(&module_ctx, frame)
            .await
            .unwrap();
        assert!(reply.is_empty(), "{module_id}: {reply:?}");
        assert_eq!(
            module_rx.try_recv().unwrap().frame.header.ty,
            FrameType::HelloAck
        );
    }

    let declaration = json!({
        "op":"config.declare",
        "schema":{
            "$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"object", "unevaluatedProperties":false,
            "x-ck-layers":["user"], "x-ck-apply":"live",
            "properties":{"limit":{"type":"integer", "description":"Limit", "default":1}}
        },
        "user_file":rig.root.join("cortexkit/fed:abc:settings.jsonc"),
        "project_dirs":[]
    });
    let reply = handler
        .handle_control_frame(&module_ctx, request(declaration))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response, "{reply:?}");

    let reply = handler
        .handle_control_frame(&ctx, request(json!({"op":"config.modules"})))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response, "{reply:?}");
    let body: Value = serde_json::from_slice(&reply[0].body).unwrap();
    let rows = body["modules"].as_array().unwrap();
    let row = |id| rows.iter().find(|row| row["module_id"] == id);
    assert!(
        row("federation").is_some(),
        "the prefix owner must remain visible"
    );
    assert_eq!(row("fed:abc:settings").unwrap()["gated"], true);
    assert!(
        row("fed:abc:ckbus").is_none(),
        "registration alone must not list a prefix child"
    );
}

async fn bad_number_rows() -> (Value, Value) {
    let rig = SettingsRig::new();
    rig.inject_bad_number_declaration();
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    let reply = handler
        .handle_control_frame(&ctx, request(json!({"op":"config.watch"})))
        .await
        .unwrap();
    assert!(reply.is_empty(), "watch failed to open: {reply:?}");
    let resync = event(&mut rx).await;
    assert_eq!(resync["event"], "resync");
    let rows = resync["modules"].as_array().unwrap();
    let row = |module: &str| rows.iter().find(|row| row["module_id"] == module).unwrap();
    assert!(row("sample-reader")["schema_digest"].is_string());
    let bad = row("sample-extra");
    assert_eq!(bad["status"], "value_invalid");
    assert!(bad["status_reason"]
        .as_str()
        .unwrap()
        .contains("/schema/properties/limit/maximum"));
    assert!(handler.cancel_config_settings_subscription(ctx.connection_id, 91));
    let reply = handler
        .handle_control_frame(&ctx, request(json!({"op":"config.modules"})))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let modules: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(modules["modules"], resync["modules"]);
    (modules, resync)
}

#[tokio::test]
async fn config_settings_handler_refusals_and_capability_gate() {
    let rig = SettingsRig::new();
    let handler = handler(&rig);
    let (mut ctx, _rx) = context();
    assert!(handler
        .describe_capabilities()
        .contains(&subc_control::config::CONFIG_SETTINGS_CAPABILITY.to_owned()));
    let described = handler
        .handle_control_frame(&ctx, request(json!({"op":"server.describe"})))
        .await
        .unwrap();
    let described: Value = serde_json::from_slice(&described[0].body).unwrap();
    assert!(described["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|capability| capability == "config.settings/v1"));
    assert!(!subc_ops().iter().any(|op| op == "config.modules"));
    for (body, code) in [
        (
            json!({"op":"config.schema","module_id":"unknown"}),
            "unknown_module",
        ),
        (
            json!({"op":"config.show","module_id":"unknown"}),
            "unknown_module",
        ),
        (
            json!({"op":"config.show","module_id":"sample-reader","project_id":"unknown"}),
            "invalid_params",
        ),
        (
            json!({"op":"config.show","module_id":"sample-reader","through":"project"}),
            "invalid_control_body",
        ),
        (json!({"op":"config.schema"}), "invalid_control_body"),
        (
            json!({"op":"config.modules","extra":true}),
            "invalid_control_body",
        ),
        (
            json!({"op":"config.watch","modules":"sample-reader"}),
            "invalid_control_body",
        ),
        (
            json!({"op":"config.plan","base_generations":{"sample-reader":0},"edits":[{"module_id":"sample-reader","layer":"project","project_id":5,"path":"/limit","set":6}]}),
            "invalid_control_body",
        ),
    ] {
        let reply = handler
            .handle_control_frame(&ctx, request(body))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&reply[0].body).unwrap()["code"],
            code
        );
    }
    ctx.connection_id = ConnectionId::new(78);
    for body in [
        json!({"op":"config.modules"}),
        json!({"op":"config.schema","module_id":"sample-reader"}),
        json!({"op":"config.show","module_id":"sample-reader"}),
        json!({"op":"config.watch"}),
    ] {
        let reply = handler
            .handle_control_frame(&ctx, request(body))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&reply[0].body).unwrap()["code"],
            "owner_required"
        );
    }
}

/// On a kernel that can't give out a handle for the peer's process, the socket's
/// credentials tell whose connection it is: for settings and app trust.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn only_the_owners_credentials_count_without_a_peer_handle() {
    use subc_os::local_peer::CapturedPeer;

    let rig = SettingsRig::new();
    let handler = handler(&rig);
    let own = subc_os::effective_uid();
    let own_pid = std::process::id();
    for (connection, uid, handle_unsupported, permitted) in [
        (80, own, true, true),
        // Another account, even with a PID of this one.
        (81, own + 1, true, false),
        (82, 0, true, own == 0),
        // The kernel supports process handles, and couldn't give one out here.
        (83, own, false, false),
    ] {
        let (mut ctx, _rx) = context();
        ctx.connection_id = ConnectionId::new(connection);
        handler.record_local_connection(ctx.connection_id);
        let peer = CapturedPeer::with_linux_credentials(own_pid, uid, handle_unsupported);
        handler.record_captured_peer(ctx.connection_id, peer);
        for (op, refusal) in [
            ("config.modules", "owner_required"),
            ("app.trusted", "caller_not_authorized"),
        ] {
            let reply = handler
                .handle_control_frame_ingress(&ctx, request(json!({"op": op})), None, false)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&reply[0].body).unwrap();
            let expected = if permitted {
                Value::Null
            } else {
                json!(refusal)
            };
            assert_eq!(body["code"], expected, "connection {connection}: {body}");
        }
    }
}

#[test]
fn config_settings_watch_resync_replaces_added_removed_and_stamp_state() {
    let mut row = ConfigModule::default();
    row.module_id = "sample-reader".into();
    row.status = "adopted".into();
    for (before, stamped, after, next_stamped) in [
        (vec![], false, vec![row.clone()], false),
        (vec![row.clone()], false, vec![], false),
        (vec![row.clone()], false, vec![row.clone()], true),
    ] {
        assert_eq!(
            settings_events(&before, stamped, &after, next_stamped),
            vec![ConfigWatchEvent::Resync {
                modules: after,
                stamped: next_stamped
            }]
        );
    }
    assert!(settings_events(&[row.clone()], true, &[row.clone()], true).is_empty());
    let mut renamed = row.clone();
    renamed.display_name = Some("A new title".into());
    assert!(settings_events(&[row.clone()], true, &[renamed], true).is_empty());
    let mut changed = row.clone();
    changed.pending_plan = Some(subc_config::raw_digest(b"plan"));
    assert_eq!(
        settings_events(&[row], true, &[changed.clone()], true),
        vec![ConfigWatchEvent::change(&changed)]
    );
}

#[tokio::test]
async fn config_settings_watch_filters_reopens_cancels_and_cleans_up() {
    fn modules(event: &Value) -> BTreeSet<&str> {
        event["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["module_id"].as_str().unwrap())
            .collect()
    }

    let rig = SettingsRig::new();
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    let watch = json!({"op":"config.watch","modules":["missing"]});
    assert!(handler
        .handle_control_frame(&ctx, request(watch.clone()))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(event(&mut rx).await["modules"], json!([]));
    let duplicate = handler
        .handle_control_frame(&ctx, request(watch))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&duplicate[0].body).unwrap()["code"],
        "duplicate_subscription"
    );
    let cancel = Frame::build(FrameType::Cancel, control_flags(), 0, 0, 91, vec![]).unwrap();
    assert!(handler
        .handle_control_frame(&ctx, cancel)
        .await
        .unwrap()
        .is_empty());
    assert!(handler
        .handle_control_frame(&ctx, request(json!({"op":"config.watch"})))
        .await
        .unwrap()
        .is_empty());
    let initial = event(&mut rx).await;
    assert_eq!(initial["event"], "resync");
    assert_eq!(
        modules(&initial),
        BTreeSet::from(["daemon", "sample-reader"])
    );
    rig.declare("sample-extra", 11, false);
    let added = event(&mut rx).await;
    assert_eq!(added["event"], "resync");
    assert_eq!(
        modules(&added),
        BTreeSet::from(["daemon", "sample-extra", "sample-reader"])
    );
    rig.owner.disconnected(ConnectionId::new(11));
    let removed = event(&mut rx).await;
    assert_eq!(removed["event"], "resync");
    assert_eq!(modules(&removed), modules(&initial));
    rig.stamp();
    // Planning the stamp can announce a pending plan before the stamp flips.
    // Those changes are valid until the replacement resync arrives.
    let stamped = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let next = event(&mut rx).await;
            match serde_json::from_value::<ConfigWatchEvent>(next.clone()).unwrap() {
                ConfigWatchEvent::Resync { .. } => break next,
                ConfigWatchEvent::Change {
                    module_id, status, ..
                } => {
                    assert!(removed["modules"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|module| module["module_id"] == module_id));
                    assert!(!status.is_empty());
                }
                other => panic!("unexpected watch event: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(stamped["event"], "resync");
    assert_eq!(stamped["stamped"], true);
    assert_eq!(modules(&stamped), modules(&initial));
    rig.activate();
    let change = event(&mut rx).await;
    assert_eq!(change["event"], "change");
    assert_eq!(change["active_generation"], 1);
    assert!(handler.cancel_config_settings_subscription(ctx.connection_id, 91));
    assert!(handler
        .handle_control_frame(&ctx, request(json!({"op":"config.watch"})))
        .await
        .unwrap()
        .is_empty());
    let reopened = event(&mut rx).await;
    assert_eq!(reopened["event"], "resync");
    assert_eq!(modules(&reopened), modules(&initial));
    let sample = reopened["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module_id"] == "sample-reader")
        .unwrap();
    assert_eq!(sample["active_generation"], 1);
    handler.cleanup_connection(ctx.connection_id).unwrap();
    assert!(!handler.cancel_config_settings_subscription(ctx.connection_id, 91));
}

#[tokio::test]
async fn config_cpu_watch_ignores_unchanged_owner_releases() {
    let rig = SettingsRig::new();
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    let (captured, mut captures) = tokio::sync::mpsc::unbounded_channel();
    *rig.owner.settings_observation_hook.lock().unwrap() = Some(Box::new(move || {
        let _ = captured.send(());
    }));
    handler
        .handle_control_frame(&ctx, request(json!({"op":"config.watch"})))
        .await
        .unwrap();
    assert_eq!(event(&mut rx).await["event"], "resync");
    assert_eq!(captures.try_recv(), Ok(()));

    for _ in 0..32 {
        assert!(rig.owner.poll_anchor_retry().unwrap().is_none());
        tokio::task::yield_now().await;
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(500), captures.recv())
            .await
            .is_err(),
        "an unchanged owner release triggered an extra settings capture"
    );
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn config_cpu_coordinator_coalesces_busy_disconnect_bursts() {
    let rig = SettingsRig::new();
    let (woke, mut wakes) = tokio::sync::mpsc::unbounded_channel();
    let (idle, mut passes) = tokio::sync::mpsc::unbounded_channel();
    let handler = Arc::new(
        handler(&rig)
            .with_delivery_wakes_for_test(woke)
            .with_delivery_idle_for_test(idle),
    );
    let worker = handler.spawn_config_delivery_worker().unwrap();
    // Pause after consuming the notification from the fixture's declaration.
    let resume = tokio::time::timeout(Duration::from_secs(2), async {
        passes.recv().await.unwrap().send(()).unwrap();
        assert_eq!(wakes.recv().await.unwrap().0, "notification");
        passes.recv().await.unwrap()
    })
    .await
    .unwrap();
    let (ctx, mut rx) = context();
    handler
        .handle_control_frame(&ctx, request(json!({"op":"config.watch"})))
        .await
        .unwrap();
    assert_eq!(event(&mut rx).await["event"], "resync");

    rig.owner.with_owner_lock_for_test(|| {
        for id in 100..132 {
            let connection = ConnectionId::new(id);
            handler.record_local_connection(connection);
            handler.cleanup_connection(connection).unwrap();
        }
    });
    resume.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        assert_eq!(wakes.recv().await.unwrap().0, "notification");
        passes.recv().await.unwrap().send(()).unwrap();
    })
    .await
    .expect("busy closes must wake the coordinator for a delivery pass");
    let unexpected = tokio::time::timeout(Duration::from_millis(250), wakes.recv()).await;
    worker.abort();
    let _ = worker.await;
    handler.cleanup_connection(ctx.connection_id).unwrap();
    assert!(
        unexpected.is_err(),
        "busy disconnects queued together must cause only one delivery pass: {unexpected:?}"
    );
    assert!(passes.try_recv().is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn config_cpu_coordinator_drains_busy_disconnect_with_config_state() {
    let rig = SettingsRig::new();
    let (woke, mut wakes) = tokio::sync::mpsc::unbounded_channel();
    let (idle, mut passes) = tokio::sync::mpsc::unbounded_channel();
    let handler = Arc::new(
        handler(&rig)
            .with_delivery_wakes_for_test(woke)
            .with_delivery_idle_for_test(idle),
    );
    let worker = handler.spawn_config_delivery_worker().unwrap();
    let mut changes = rig.owner.subscribe_settings();

    tokio::time::timeout(Duration::from_secs(1), async {
        passes.recv().await.unwrap().send(()).unwrap();
        assert_eq!(wakes.recv().await.unwrap().0, "notification");
        let resume = passes.recv().await.unwrap();
        // The declaration is owned by a connection with no running delivery
        // worker. The queued cleanup is the only way to discover it is gone.
        rig.owner.with_owner_lock_for_test(|| {
            handler.cleanup_connection(ConnectionId::new(10)).unwrap();
            assert!(!changes.has_changed().unwrap());
        });
        resume.send(()).unwrap();
        assert_eq!(wakes.recv().await.unwrap().0, "notification");
        changes.changed().await.unwrap();
        // Wait for the real delivery pass, without any other owner calls
        // that could inadvertently drain the queued disconnect.
        let _resume = passes.recv().await.unwrap();
        let ConfigControlResponse::Modules { modules, .. } =
            rig.owner.settings_modules(BTreeSet::new()).unwrap()
        else {
            panic!("expected settings rows");
        };
        let module_ids: Vec<_> = modules.iter().map(|row| row.module_id.as_str()).collect();
        assert_eq!(
            module_ids,
            ["daemon"],
            "only the built-in declaration survives the disconnect"
        );
    })
    .await
    .expect("the coordinator must promptly drain a queued config disconnect");
    worker.abort();
    let _ = worker.await;
}

#[tokio::test]
async fn config_settings_watch_retries_initial_capture_race() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let raced = race_settings_captures(&rig, 1);
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    assert!(handler
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.watch","modules":["sample-reader"]})),
        )
        .await
        .unwrap()
        .is_empty());
    let initial = event(&mut rx).await;
    assert_eq!(initial["event"], "resync");
    assert_eq!(initial["modules"][0]["status"], "formatting_only");
    assert_eq!(raced.load(std::sync::atomic::Ordering::SeqCst), 1);
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn config_settings_watch_retries_ongoing_capture_race() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    handler
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.watch","modules":["sample-reader"]})),
        )
        .await
        .unwrap();
    assert_eq!(event(&mut rx).await["modules"][0]["status"], "adopted");
    let raced = race_settings_captures(&rig, 1);
    replace_settings_with_same_bytes(&rig);
    let changed = event(&mut rx).await;
    assert_eq!(changed["event"], "change");
    assert_eq!(changed["status"], "formatting_only");
    assert_eq!(raced.load(std::sync::atomic::Ordering::SeqCst), 1);
    rig.write(br#"{"limit":99,"credential":{"vault_ref":"sample-reference"}}"#);
    assert_eq!(event(&mut rx).await["status"], "pending_proposal");
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

fn race_settings_captures(
    rig: &SettingsRig,
    mut remaining: usize,
) -> Arc<std::sync::atomic::AtomicUsize> {
    let path = rig.root.join("cortexkit/sample-reader.jsonc");
    let raced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = raced.clone();
    *rig.owner.settings_projection_hook.lock().unwrap() = Some(Box::new(move || {
        if remaining == 0 {
            return Ok(());
        }
        remaining -= 1;
        // Return an actual capture refusal caused by a rewrite between the read
        // and its consistency check, at the settings projection boundary.
        let error = crate::config_gate::capture::CapturedFile::open_with_read_hook(&path, || {
            let mut bytes = std::fs::read(&path).unwrap();
            bytes.push(b' ');
            std::fs::write(&path, bytes).unwrap();
        })
        .err()
        .expect("the injected same-file rewrite must invalidate capture");
        assert_eq!(error.code, "plan_stale");
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(error)
    }));
    raced
}

#[tokio::test]
async fn config_settings_watch_refuses_persistent_initial_capture_race() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let raced = race_settings_captures(&rig, usize::MAX);
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    assert!(handler
        .handle_control_frame(&ctx, request(json!({"op":"config.watch"})))
        .await
        .unwrap()
        .is_empty());
    let refused = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(refused.header.ty, FrameType::Error);
    let body: Value = serde_json::from_slice(&refused.body).unwrap();
    assert_eq!(body["code"], "plan_stale");
    assert_eq!(
        body["message"],
        "reviewed inputs or generation changed; plan again"
    );
    assert_eq!(raced.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn config_settings_watch_does_not_retry_other_refusals() {
    for error in [
        GateError::new(
            "plan_stale",
            "reviewed inputs or generation changed; plan again",
        ),
        GateError::new("config_unavailable", "configuration is unavailable"),
    ] {
        let rig = SettingsRig::new();
        rig.stamp();
        rig.activate();
        let handler = handler(&rig);
        let (ctx, mut rx) = context();
        let fault = error.clone();
        *rig.owner.settings_projection_hook.lock().unwrap() =
            Some(Box::new(move || Err(fault.clone())));
        assert!(handler
            .handle_control_frame(&ctx, request(json!({"op":"config.watch"})))
            .await
            .unwrap()
            .is_empty());
        let refused = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .frame;
        assert_eq!(refused.header.ty, FrameType::Error);
        assert_eq!(
            serde_json::from_slice::<Value>(&refused.body).unwrap()["code"],
            error.code
        );
        *rig.owner.settings_projection_hook.lock().unwrap() = None;
        handler
            .handle_control_frame(&ctx, request(json!({"op":"config.watch"})))
            .await
            .unwrap();
        assert_eq!(event(&mut rx).await["event"], "resync");
        let fault = error.clone();
        *rig.owner.settings_projection_hook.lock().unwrap() =
            Some(Box::new(move || Err(fault.clone())));
        replace_settings_with_same_bytes(&rig);
        let terminal = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .frame;
        assert_eq!(terminal.header.ty, FrameType::Error);
        assert_eq!(
            serde_json::from_slice::<Value>(&terminal.body).unwrap()["code"],
            error.code
        );
        handler.cleanup_connection(ctx.connection_id).unwrap();
    }
}

#[tokio::test]
async fn config_settings_watch_survives_truncated_save() {
    probe_save_window(false).await;
}

#[test]
fn config_settings_watch_file_error_grace_uses_matching_spaced_observations() {
    let mut good = ConfigModule::default();
    good.module_id = "sample".into();
    good.status = "adopted".into();
    let mut bad = good.clone();
    bad.file_error = Some(ConfigFileError::new("value_invalid", "invalid JSON"));
    let start = tokio::time::Instant::now();
    let mut grace = SettingsFileGrace::default();
    for age in [0, 1] {
        let mut rows = vec![bad.clone()];
        grace.settle(&[good.clone()], &mut rows, start + Duration::from_secs(age));
        assert_eq!(rows, vec![good.clone()]);
    }
    let mut rows = vec![bad.clone()];
    grace.settle(&[good.clone()], &mut rows, start + Duration::from_secs(2));
    assert_eq!(rows, vec![bad.clone()]);
    let mut changed_error = bad.clone();
    changed_error.file_error = Some(ConfigFileError::new(
        "input_unavailable",
        "unreadable JSONC",
    ));
    let mut rows = vec![changed_error.clone()];
    grace.settle(&[bad.clone()], &mut rows, start + Duration::from_secs(3));
    assert_eq!(rows, vec![bad.clone()]);
    let mut rows = vec![changed_error.clone()];
    grace.settle(&[bad], &mut rows, start + Duration::from_secs(5));
    assert_eq!(rows, vec![changed_error]);
    let mut rows = vec![good.clone()];
    grace.settle(&[], &mut rows, start + Duration::from_secs(6));
    assert_eq!(rows, vec![good]);
    assert!(grace.pending.is_empty());
}

#[tokio::test]
async fn config_settings_watch_unstamped_file_error_does_not_invent_values() {
    let rig = SettingsRig::new();
    rig.write(b"{");
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    assert!(handler
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.watch","modules":["sample-reader"]})),
        )
        .await
        .unwrap()
        .is_empty());
    let initial = event(&mut rx).await;
    assert_eq!(initial["stamped"], false);
    let row = &initial["modules"][0];
    assert_eq!(row["file_error"]["code"], "value_invalid");
    assert!(row.get("effective").is_none());
    assert!(row.get("layers").is_none());
    let show = handler
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.show","module_id":"sample-reader"})),
        )
        .await
        .unwrap();
    assert_eq!(show[0].header.ty, FrameType::Error);
    let mut refused: Value = serde_json::from_slice(&show[0].body).unwrap();
    assert!(refused.get("path").is_none());
    refused["path"] = json!(rig.root.join("cortexkit").join("sample-reader.jsonc"));
    assert_eq!(refused, row["file_error"]);
    rig.write(br#"{"limit":9,"credential":{"vault_ref":"sample-reference"}}"#);
    let recovered = event(&mut rx).await;
    assert!(recovered.get("file_error").is_none());
    let show = handler
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.show","module_id":"sample-reader"})),
        )
        .await
        .unwrap();
    let show: Value = serde_json::from_slice(&show[0].body).unwrap();
    assert_eq!(show["effective"]["limit"], 9);
    assert_eq!(show["base_generation"], 0);
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn config_settings_watch_survives_partial_save() {
    probe_save_window(true).await;
}

async fn probe_save_window(partial: bool) {
    use std::io::Write;
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    rig.edit_limit(8);
    rig.activate_generation(2);
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    handler
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.watch","modules":["sample-reader"]})),
        )
        .await
        .unwrap();
    assert_eq!(event(&mut rx).await["modules"][0]["status"], "adopted");
    let target = br#"{"limit":99,"credential":{"vault_ref":"sample-reference"}}"#.to_vec();
    let path = rig.root.join("cortexkit/sample-reader.jsonc");
    let writer = Arc::new(std::sync::Mutex::new(None));
    let held = writer.clone();
    let prefix_len = if partial { target.len() / 2 } else { 0 };
    let bytes = target.clone();
    let mut injected = false;
    *rig.owner.settings_projection_hook.lock().unwrap() = Some(Box::new(move || {
        if !injected {
            injected = true;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            file.write_all(&bytes[..prefix_len]).unwrap();
            *held.lock().unwrap() = Some(file);
        }
        Ok(())
    }));
    let held = writer.clone();
    let suffix = target[prefix_len..].to_vec();
    let mut finished = false;
    *rig.owner.settings_observation_hook.lock().unwrap() = Some(Box::new(move || {
        if !finished {
            if let Some(file) = held.lock().unwrap().as_mut() {
                // Finish the save only after the observation has copied and
                // rejected the incomplete bytes, not before its capture read.
                file.write_all(&suffix).unwrap();
                finished = true;
            }
        }
    }));
    replace_settings_with_same_bytes(&rig);
    let changed = event(&mut rx).await;
    assert_eq!(changed["event"], "change");
    assert_eq!(changed["status"], "write_back_behind");
    assert!(changed.get("file_error").is_none());
    assert_eq!(
        std::fs::read(rig.root.join("cortexkit/sample-reader.jsonc")).unwrap(),
        target
    );
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn config_settings_watch_reports_persistent_file_error_and_recovers() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let approved = rig.edit_limit(8);
    rig.activate_generation(2);
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    let watch = || request(json!({"op":"config.watch","modules":["sample-reader"]}));
    handler.handle_control_frame(&ctx, watch()).await.unwrap();
    assert_eq!(event(&mut rx).await["modules"][0]["status"], "adopted");
    let since = tokio::time::Instant::now();
    rig.write(b"{");
    let failed = event(&mut rx).await;
    assert_eq!(failed["event"], "change");
    assert_eq!(failed["file_error"]["code"], "value_invalid");
    assert_eq!(
        failed["file_error"]["message"],
        "configuration must be JSON with unique keys and lossless finite numbers"
    );
    assert!(since.elapsed() >= Duration::from_secs(2));
    let show = handler
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.show","module_id":"sample-reader"})),
        )
        .await
        .unwrap();
    let show: Value = serde_json::from_slice(&show[0].body).unwrap();
    assert_eq!(show["effective"]["limit"], 8);
    assert_eq!(show["base_generation"], 2);
    assert_eq!(show["file_error"], failed["file_error"]);
    rig.write(&approved);
    let recovered = event(&mut rx).await;
    assert_eq!(recovered["event"], "change");
    assert!(recovered.get("file_error").is_none());
    assert_eq!(recovered["status"], "adopted");
    assert!(handler.cancel_config_settings_subscription(ctx.connection_id, 91));
    rig.write(b"{");
    assert!(handler
        .handle_control_frame(&ctx, watch())
        .await
        .unwrap()
        .is_empty());
    let opened = event(&mut rx).await;
    assert_eq!(opened["event"], "resync");
    assert_eq!(opened["modules"][0]["file_error"]["code"], "value_invalid");
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test(start_paused = true)]
async fn config_settings_watch_skips_unstable_status_without_aging_file_error() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let approved = rig.edit_limit(8);
    rig.activate_generation(2);
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    handler
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.watch","modules":["sample-reader"]})),
        )
        .await
        .unwrap();
    assert_eq!(event(&mut rx).await["modules"][0]["status"], "adopted");
    let path = rig.root.join("cortexkit/sample-reader.jsonc");
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = attempts.clone();
    *rig.owner.settings_status_hook.lock().unwrap() = Some(Box::new(move || {
        let attempt = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::fs::write(
            &path,
            if attempt.is_multiple_of(2) {
                b"{"
            } else {
                &approved[..]
            },
        )
        .unwrap();
        Ok(())
    }));
    let (observed, mut observations) = tokio::sync::mpsc::unbounded_channel();
    *rig.owner.settings_observation_hook.lock().unwrap() = Some(Box::new(move || {
        let _ = observed.send(());
    }));
    replace_settings_with_same_bytes(&rig);
    // Let the watch run two inconsistent captures on the paused clock, so the
    // five-second ceiling measures poll/retry time, not blocking-worker latency.
    // The captures must neither publish a warning nor age a later file error.
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(5), observations.recv())
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 6);
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    *rig.owner.settings_status_hook.lock().unwrap() = None;
    rig.write(b"{");
    let since = tokio::time::Instant::now();
    let failed = event(&mut rx).await;
    assert_eq!(failed["file_error"]["code"], "value_invalid");
    assert!(since.elapsed() >= Duration::from_secs(2));
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

fn replace_settings_with_same_bytes(rig: &SettingsRig) {
    // Give the watch a different file identity to detect without changing
    // the contents that the test hook will edit during observation.
    let path = rig.root.join("cortexkit/sample-reader.jsonc");
    let replacement = path.with_extension("replacement");
    std::fs::copy(&path, &replacement).unwrap();
    std::fs::rename(replacement, path).unwrap();
}

#[tokio::test]
async fn config_settings_watch_reports_write_back_status_and_reason_changes() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let approved = rig.edit_limit(8);
    rig.activate_generation(2);
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    handler
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.watch","modules":["sample-reader"]})),
        )
        .await
        .unwrap();
    assert_eq!(event(&mut rx).await["modules"][0]["status"], "adopted");
    rig.write(br#"{"limit":99,"credential":{"vault_ref":"sample-reference"}}"#);
    let behind = event(&mut rx).await;
    assert_eq!(behind["event"], "change");
    assert_eq!(behind["status"], "write_back_behind");
    assert_eq!(
        behind["status_reason"],
        "the file changed after this was approved"
    );
    rig.write(&approved);
    let adopted = event(&mut rx).await;
    assert_eq!(adopted["event"], "change");
    assert_eq!(adopted["status"], "adopted");
    assert!(adopted.get("status_reason").is_none());
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn handle_control_frame_future_stays_small() {
    // A Windows CI run overflowed its stack in the vector test below, which
    // awaits this future many times in one async fn.
    let rig = SettingsRig::new();
    let handler = handler(&rig);
    let (ctx, _rx) = context();
    let future = handler.handle_control_frame(&ctx, request(json!({"op":"config.modules"})));
    let size = std::mem::size_of_val(&future);
    drop(future);
    assert!(size <= 512, "handle_control_frame future is {size} bytes");
}

#[tokio::test]
async fn config_settings_vectors_match_real_handler_bytes() {
    use sha2::{Digest, Sha256};
    let rig = SettingsRig::new();
    rig.stamp();
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    let mut samples = Vec::new();
    for (name, body) in [
        ("modules", json!({"op":"config.modules"})),
        (
            "schema",
            json!({"op":"config.schema","module_id":"sample-reader"}),
        ),
        (
            "show",
            json!({"op":"config.show","module_id":"sample-reader"}),
        ),
        (
            "show-default",
            json!({"op":"config.show","module_id":"sample-reader","through":"default"}),
        ),
    ] {
        let reply = handler
            .handle_control_frame(&ctx, request(body.clone()))
            .await
            .unwrap();
        assert_eq!(reply[0].header.ty, FrameType::Response);
        samples.push((format!("{name}.request.json"), body));
        samples.push((
            format!("{name}.reply.json"),
            serde_json::from_slice::<Value>(&reply[0].body).unwrap(),
        ));
    }
    let watch = json!({"op":"config.watch","modules":["sample-reader"]});
    assert!(handler
        .handle_control_frame(&ctx, request(watch.clone()))
        .await
        .unwrap()
        .is_empty());
    samples.push(("watch.request.json".into(), watch));
    samples.push(("watch.resync.json".into(), event(&mut rx).await));
    rig.activate();
    let change = event(&mut rx).await;
    assert_eq!(change["event"], "change");
    samples.push(("watch.change.json".into(), change));
    rig.write(b"{");
    let mut failed = event(&mut rx).await;
    assert_eq!(failed["file_error"]["code"], "value_invalid");
    let user_path = json!(rig.root.join("cortexkit").join("sample-reader.jsonc"));
    let sample_path = json!("/config/cortexkit/sample-reader.jsonc");
    assert_eq!(failed["file_error"]["path"], user_path);
    failed["file_error"]["path"] = sample_path.clone();
    samples.push(("watch.file-error.json".into(), failed));
    let shown = handler
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.show","module_id":"sample-reader"})),
        )
        .await
        .unwrap();
    assert_eq!(shown[0].header.ty, FrameType::Response);
    let mut shown: Value = serde_json::from_slice(&shown[0].body).unwrap();
    assert_eq!(shown["effective"]["limit"], 4);
    assert_eq!(shown["file_error"]["path"], user_path);
    shown["file_error"]["path"] = sample_path;
    samples.push(("show.file-error.reply.json".into(), shown));
    handler.cleanup_connection(ctx.connection_id).unwrap();

    let setup_rig = SettingsRig::new();
    let setup_schema = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object","unevaluatedProperties":false,
        "x-ck-layers":["user"],"x-ck-apply":"live",
        "properties":{
            "journal":{
                "type":"object","title":"Journal reads",
                "description":"Read entries from a journal.","unevaluatedProperties":false,
                "x-ck-setup":{"feature":"journal_reads","order":10,
                    "recommended":{"/journal/read":true}},
                "properties":{"read":{"type":"boolean","description":"Read entries","default":false}}
            },
            "archive":{
                "type":"object","title":"Archive writes",
                "description":"Write entries to an archive.","unevaluatedProperties":false,
                "x-ck-setup":{"feature":"archive_writes","order":20,"recommended":{}},
                "properties":{"write":{"type":"boolean","description":"Write entries","default":false}}
            }
        }
    });
    let declare = |schema| {
        setup_rig.owner.declare(
            ConnectionId::new(12),
            "sample-setup",
            subc_protocol::config::ConfigDeclareRequest::new(
                schema,
                setup_rig
                    .root
                    .join("cortexkit/sample-setup.jsonc")
                    .to_string_lossy(),
                vec![],
            ),
            true,
        )
    };
    let mut invalid = setup_schema.clone();
    invalid["properties"]["journal"]["x-ck-setup"]["feature"] = json!("archive_writes");
    let refusal = declare(invalid).unwrap_err();
    assert_eq!(refusal.code, "schema_invalid");
    assert!(refusal.detail.contains("/journal"));
    declare(setup_schema.clone()).unwrap();
    let setup_handler = self::handler(&setup_rig);
    let body = json!({"op":"config.schema","module_id":"sample-setup"});
    let reply = setup_handler
        .handle_control_frame(&ctx, request(body.clone()))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    for section in ["journal", "archive"] {
        assert_eq!(
            reply["schema"]["properties"][section]["x-ck-setup"],
            setup_schema["properties"][section]["x-ck-setup"]
        );
    }
    samples.push(("schema-setup.request.json".into(), body));
    samples.push(("schema-setup.reply.json".into(), reply));
    // Fields that keep a module's existing shapes: an opaque JSON value (true or
    // an object), a scalar type list, and an optional field with no default.
    let flexible_schema = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object","unevaluatedProperties":false,
        "x-ck-layers":["user"],"x-ck-apply":"live",
        "properties":{
            "language_server":{
                "x-ck-kind":"json","type":["boolean","object"],
                "description":"true for built-in options, or an options object.",
                "default":true
            },
            "max_runs":{
                "type":["integer","string"],
                "description":"A run count, or \"none\" for no limit.",
                "default":4
            },
            "rating_override":{
                "type":"number",
                "description":"Absent uses the catalog rating.",
                "x-ck-required":false
            },
            "projects":{
                "type":"object","unevaluatedProperties":false,"default":{},
                "patternProperties":{"^[a-z-]+$":{
                    "type":"boolean","description":"Enable this project.","default":false
                }}
            }
        }
    });
    let flexible_rig = SettingsRig::new();
    flexible_rig
        .owner
        .declare(
            ConnectionId::new(13),
            "sample-flexible",
            subc_protocol::config::ConfigDeclareRequest::new(
                flexible_schema,
                flexible_rig
                    .root
                    .join("cortexkit/sample-flexible.jsonc")
                    .to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    let flexible_handler = self::handler(&flexible_rig);
    let body = json!({"op":"config.schema","module_id":"sample-flexible"});
    let reply = flexible_handler
        .handle_control_frame(&ctx, request(body.clone()))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(
        reply["schema"]["properties"]["language_server"]["x-ck-kind"],
        "json"
    );
    samples.push(("schema-flexible.request.json".into(), body));
    samples.push(("schema-flexible.reply.json".into(), reply));
    std::fs::write(
        flexible_rig.root.join("cortexkit/sample-flexible.jsonc"),
        br#"{"projects":{},"language_server":{"telemetry":false}}"#,
    )
    .unwrap();
    flexible_rig.stamp();
    for (name, through, source) in [
        ("show-empty-objects", None, "user"),
        ("show-empty-objects-default", Some("default"), "default"),
    ] {
        let mut body = json!({"op":"config.show","module_id":"sample-flexible"});
        if let Some(through) = through {
            body["through"] = json!(through);
        }
        let reply = flexible_handler
            .handle_control_frame(&ctx, request(body.clone()))
            .await
            .unwrap();
        assert_eq!(reply[0].header.ty, FrameType::Response);
        let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
        assert_eq!(reply["effective"]["projects"], json!({}));
        assert_eq!(
            reply["sources"],
            json!({"/language_server":source,"/max_runs":"default","/projects":source})
        );
        samples.push((format!("{name}.request.json"), body));
        samples.push((format!("{name}.reply.json"), reply));
    }
    let (body, reply) = crate::config_gate::runtime::show_map_keys_sample().await;
    samples.push(("show-map-keys.request.json".into(), body));
    samples.push(("show-map-keys.reply.json".into(), reply));
    let empty_rig = SettingsRig::new();
    empty_rig
        .owner
        .declare(
            ConnectionId::new(14),
            "sample-empty",
            subc_protocol::config::ConfigDeclareRequest::new(
                json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "title": "Sample module without settings",
                    "type": "object",
                    "properties": {},
                    "unevaluatedProperties": false,
                }),
                empty_rig
                    .root
                    .join("cortexkit/sample-empty.jsonc")
                    .to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    let reply = self::handler(&empty_rig)
        .handle_control_frame(
            &ctx,
            request(json!({"op":"config.schema","module_id":"sample-empty"})),
        )
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(reply["schema"]["properties"], json!({}));
    samples.push(("schema-empty.reply.json".into(), reply));
    // A field whose change reaches the module at once but applies only to
    // sessions that start afterwards.
    let new_sessions_rig = SettingsRig::new();
    new_sessions_rig
        .owner
        .declare(
            ConnectionId::new(15),
            "sample-new-sessions",
            subc_protocol::config::ConfigDeclareRequest::new(
                json!({
                    "$schema":"https://json-schema.org/draft/2020-12/schema",
                    "type":"object","unevaluatedProperties":false,
                    "x-ck-layers":["user"],"x-ck-apply":"live",
                    "properties":{
                        "default_model":{
                            "type":"string",
                            "description":"Model a new session starts with.",
                            "default":"standard",
                            "x-ck-apply":"new_sessions"
                        }
                    }
                }),
                new_sessions_rig
                    .root
                    .join("cortexkit/sample-new-sessions.jsonc")
                    .to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    let body = json!({"op":"config.schema","module_id":"sample-new-sessions"});
    let reply = self::handler(&new_sessions_rig)
        .handle_control_frame(&ctx, request(body.clone()))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(
        reply["schema"]["properties"]["default_model"]["x-ck-apply"],
        "new_sessions"
    );
    samples.push(("schema-new-sessions.request.json".into(), body));
    samples.push(("schema-new-sessions.reply.json".into(), reply));

    let display_rig = SettingsRig::new();
    let model_pattern = "^[a-z][a-z0-9_/-]*$";
    display_rig
        .owner
        .declare(
            ConnectionId::new(16),
            "sample-display-hints",
            subc_protocol::config::ConfigDeclareRequest::new(
                json!({
                    "$schema":"https://json-schema.org/draft/2020-12/schema",
                    "type":"object","unevaluatedProperties":false,
                    "x-ck-layers":["user","workspace"],"x-ck-apply":"live",
                    "properties":{
                        "output_limits":{
                            "title":"Output limit","type":"object","unevaluatedProperties":false,
                            "x-ck-table":"model_settings","x-ck-key-kind":"model_ref",
                            "x-ck-layers":["user"],"x-ck-apply":"new_sessions",
                            "patternProperties":{model_pattern:{
                                "type":"integer","description":"Maximum output tokens.","default":4096
                            }}
                        },
                        "streaming":{
                            "title":"Streaming","type":"object","unevaluatedProperties":false,
                            "x-ck-table":"model_settings","x-ck-key-kind":"model_ref",
                            "patternProperties":{model_pattern:{
                                "type":"boolean","description":"Show output as it arrives.","default":true
                            }}
                        },
                        "default_model":{
                            "type":"string","description":"Model for new sessions.",
                            "default":"sample/standard","x-ck-kind":"model_ref"
                        },
                        "workspace_folders":{
                            "type":"array","description":"Folders to search for notes.",
                            "default":["/workspace/notes"],
                            "items":{
                                "type":"string","description":"A folder to search.",
                                "x-ck-required":false,"x-ck-kind":"path","x-ck-path":"folder"
                            }
                        },
                        "model_ladder":{
                            "type":"array","description":"Models to try in order.",
                            "default":["sample/standard"],"x-ck-ordered":true,
                            "items":{
                                "type":"string","description":"A model to try.",
                                "x-ck-required":false,"x-ck-kind":"model_ref"
                            }
                        },
                        "idle_timeout":{
                            "type":"integer","description":"Close an idle session after this long.",
                            "default":600000,"x-ck-kind":"duration","x-ck-unit":"ms"
                        },
                        "maintenance":{
                            "title":"Project maintenance","type":"object","unevaluatedProperties":false,
                            "x-ck-key-kind":"project_ref","x-ck-layers":["user"],
                            "patternProperties":{"^pj-[0-9a-f]{16}$":{
                                "title":"Maintenance settings","type":"object","unevaluatedProperties":false,
                                "properties":{"enabled":{
                                    "title":"Enable maintenance","type":"boolean",
                                    "description":"Run automatic maintenance for this project.","default":false
                                }}
                            }}
                        }
                    }
                }),
                display_rig
                    .root
                    .join("cortexkit/sample-display-hints.jsonc")
                    .to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    let body = json!({"op":"config.schema","module_id":"sample-display-hints"});
    let reply = self::handler(&display_rig)
        .handle_control_frame(&ctx, request(body.clone()))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    let fields = &reply["schema"]["properties"];
    for column in ["output_limits", "streaming"] {
        assert_eq!(fields[column]["x-ck-table"], "model_settings");
        assert_eq!(fields[column]["x-ck-key-kind"], "model_ref");
        assert!(fields[column]["patternProperties"]
            .get(model_pattern)
            .is_some());
    }
    assert_eq!(fields["default_model"]["x-ck-kind"], "model_ref");
    assert_eq!(fields["workspace_folders"]["items"]["x-ck-path"], "folder");
    assert_eq!(fields["model_ladder"]["x-ck-ordered"], true);
    assert_eq!(fields["idle_timeout"]["x-ck-unit"], "ms");
    assert_eq!(fields["maintenance"]["x-ck-key-kind"], "project_ref");
    samples.push(("schema-display-hints.request.json".into(), body));
    samples.push(("schema-display-hints.reply.json".into(), reply));

    // A unit is admitted only beside a numeric duration or byte count, so a
    // duration written as text is refused at the setting that carries it.
    let unit_rig = SettingsRig::new();
    let unit_on_text = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object","unevaluatedProperties":false,
        "x-ck-layers":["user"],"x-ck-apply":"live",
        "properties":{"idle_timeout":{
            "type":"string","description":"Close an idle session after this long.",
            "default":"10m","x-ck-kind":"duration","x-ck-unit":"min"
        }}
    });
    let error = unit_rig
        .owner
        .declare(
            ConnectionId::new(16),
            "sample-display-hints",
            subc_protocol::config::ConfigDeclareRequest::new(
                unit_on_text.clone(),
                unit_rig
                    .root
                    .join("cortexkit/sample-display-hints.jsonc")
                    .to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap_err();
    assert_eq!(error.code, "schema_invalid");
    assert_eq!(error.detail, "sample-display-hints: /idle_timeout");
    samples.push((
        "schema-display-hints-refusals.json".into(),
        json!({"unit_on_text":{
            "schema":unit_on_text,
            "refusal":{"code":error.code,"detail":error.detail}
        }}),
    ));

    let levels_rig = SettingsRig::new();
    let backends = [("local", "directory"), ("remote", "endpoint")].map(|(mode, key)| {
        json!({
            "type":"object","unevaluatedProperties":false,"required":["mode"],
            "properties":{
                "mode":{"type":"string","description":"Storage mode.","const":mode,"default":mode},
                key:{"type":"string","description":"Storage location.","x-ck-required":false}
            }
        })
    });
    levels_rig
        .owner
        .declare(
            ConnectionId::new(18),
            "sample-setting-levels",
            subc_protocol::config::ConfigDeclareRequest::new(
                json!({
                    "$schema":"https://json-schema.org/draft/2020-12/schema",
                    "type":"object","unevaluatedProperties":false,
                    "x-ck-layers":["user"],"x-ck-apply":"live",
                    "properties":{
                        "enabled":{
                            "type":"boolean","description":"Keep a history of recent notes.",
                            "default":true,"x-ck-level":"simple"
                        },
                        "history":{
                            "type":"object","title":"History","unevaluatedProperties":false,
                            "x-ck-level":"advanced",
                            "properties":{
                                "days":{"type":"integer","description":"Days to keep notes.","default":30},
                                "cache_limit":{
                                    "type":"integer","description":"Maximum cached notes.",
                                    "default":1000,"x-ck-level":"expert"
                                }
                            }
                        },
                        "backend":{
                            "description":"Where to store notes.","oneOf":backends,
                            "default":{"mode":"local"},"x-ck-level":"advanced"
                        },
                        "search_paths":{
                            "type":"array","description":"Extra paths to search for notes.",
                            "default":[],"x-ck-level":"expert",
                            "items":{"type":"string","description":"A search path.","x-ck-required":false}
                        }
                    }
                }),
                levels_rig
                    .root
                    .join("cortexkit/sample-setting-levels.jsonc")
                    .to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    let body = json!({"op":"config.schema","module_id":"sample-setting-levels"});
    let reply = self::handler(&levels_rig)
        .handle_control_frame(&ctx, request(body.clone()))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    let fields = &reply["schema"]["properties"];
    assert_eq!(fields["enabled"]["x-ck-level"], "simple");
    assert_eq!(fields["history"]["x-ck-level"], "advanced");
    let history = &fields["history"]["properties"];
    assert_eq!(history["cache_limit"]["x-ck-level"], "expert");
    assert!(history["days"].get("x-ck-level").is_none());
    assert_eq!(fields["backend"]["x-ck-level"], "advanced");
    assert_eq!(fields["search_paths"]["x-ck-level"], "expert");
    assert_eq!(
        reply["schema_digest"],
        json!(subc_config::digest(subc_config::PURPOSE_SCHEMA, &reply["schema"]).unwrap())
    );
    samples.push(("schema-setting-levels.request.json".into(), body));
    samples.push(("schema-setting-levels.reply.json".into(), reply));

    let titled_rig = SettingsRig::new();
    let properties = super::super::tests::titled_values_properties();
    let mut declaration = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object", "unevaluatedProperties": false,
        "x-ck-layers": ["user"], "x-ck-apply": "live",
        "properties": properties
    });
    let path = titled_rig.root.join("cortexkit/sample-titled-values.jsonc");
    let request_for = |schema| {
        subc_protocol::config::ConfigDeclareRequest::new(schema, path.to_string_lossy(), vec![])
    };
    let field = &mut declaration["properties"]["flow_install"]["properties"]["self"];
    let choice_type = field.as_object_mut().unwrap().remove("type").unwrap();
    let error = titled_rig
        .owner
        .declare(
            ConnectionId::new(17),
            "sample-titled-values",
            request_for(declaration.clone()),
            true,
        )
        .unwrap_err();
    assert_eq!(error.code, "schema_invalid");
    assert_eq!(
        error.detail,
        "sample-titled-values: /flow_install/self: titled oneOf values require type: \"string\""
    );

    declaration["properties"]["flow_install"]["properties"]["self"]["type"] = choice_type;
    titled_rig
        .owner
        .declare(
            ConnectionId::new(17),
            "sample-titled-values",
            request_for(declaration),
            true,
        )
        .unwrap();
    let body = json!({"op":"config.schema","module_id":"sample-titled-values"});
    let reply = self::handler(&titled_rig)
        .handle_control_frame(&ctx, request(body.clone()))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(
        reply["schema"]["properties"]["flow_install"]["properties"]["self"]["oneOf"],
        properties["flow_install"]["properties"]["self"]["oneOf"]
    );
    samples.push(("schema-titled-values.request.json".into(), body));
    samples.push(("schema-titled-values.reply.json".into(), reply));

    let schedule_rig = SettingsRig::new();
    let properties = super::super::tests::schedule_properties();
    let declaration = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object", "unevaluatedProperties": false,
        "x-ck-layers": ["user"], "x-ck-apply": "live",
        "properties": properties
    });
    let path = schedule_rig.root.join("cortexkit/sample-schedule.jsonc");
    schedule_rig
        .owner
        .declare(
            ConnectionId::new(17),
            "sample-schedule",
            subc_protocol::config::ConfigDeclareRequest::new(
                declaration,
                path.to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    let body = json!({"op":"config.schema","module_id":"sample-schedule"});
    let reply = self::handler(&schedule_rig)
        .handle_control_frame(&ctx, request(body.clone()))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    let cleanup = &reply["schema"]["properties"]["cleanup"];
    assert_eq!(cleanup["x-ck-kind"], "schedule");
    assert_eq!(cleanup["default"], "0 3 * * *");
    samples.push(("schema-schedule.request.json".into(), body));
    samples.push(("schema-schedule.reply.json".into(), reply));

    samples.extend(settings_dependency_samples(&ctx).await);
    samples.extend(settings_inherits_samples(&ctx).await);
    samples.extend(settings_fleet_samples(&ctx).await);
    samples.extend(safety::samples(&ctx).await);
    // The pending-plan captures record file identities and paths that the
    // sample normalizer maps only in their Unix form. The samples are
    // platform-neutral fixtures generated on Linux, so Windows skips them.
    if cfg!(unix) {
        samples.extend(pending_plan_samples(&ctx).await);
        samples.push((
            "waiting-change-by-agent.jsonl".into(),
            waiting_change_by_agent::sample(&ctx).await,
        ));
    }

    let (modules, watch) = bad_number_rows().await;
    samples.push(("modules.declaration-error.reply.json".into(), modules));
    samples.push(("watch.declaration-error.resync.json".into(), watch));
    samples.extend(user_view_problem_samples().await);
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let update_only = std::env::var("UPDATE_GOLDEN_ONLY").ok();
    let directory = if update {
        std::env::var_os("CONFIG_SETTINGS_VECTOR_OUTPUT").map(std::path::PathBuf::from)
    } else {
        None
    }
    .unwrap_or_else(|| {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/config-settings-v1")
    });
    let mut sums = Vec::new();
    for (name, value) in samples {
        let canonical = subc_config::canonical_json(&value).unwrap();
        let value: Value = serde_json::from_slice(&canonical).unwrap();
        let bytes = if name.ends_with(".jsonl") {
            let mut bytes = Vec::new();
            for record in value.as_array().unwrap() {
                serde_json::to_writer(&mut bytes, record).unwrap();
                bytes.push(b'\n');
            }
            bytes
        } else {
            let mut bytes = serde_json::to_vec_pretty(&value).unwrap();
            bytes.push(b'\n');
            bytes
        };
        if update
            && update_only
                .as_ref()
                .is_none_or(|names| names.split(',').any(|allowed| allowed == name))
        {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join(&name), &bytes).unwrap();
        }
        assert_eq!(
            std::fs::read(directory.join(&name)).unwrap(),
            bytes,
            "{name}; regenerate with UPDATE_GOLDEN=1"
        );
        sums.push(format!("{:x}  {name}", Sha256::digest(&bytes)));
    }
    if update {
        let names: Vec<_> = sums
            .iter()
            .map(|row| row.split_once("  ").unwrap().1)
            .collect();
        let mut combined: Vec<String> = std::fs::read_to_string(directory.join("SHA256SUMS"))
            .unwrap_or_default()
            .lines()
            .filter(|row| {
                row.split_once("  ")
                    .is_some_and(|(_, name)| !names.contains(&name))
            })
            .map(str::to_owned)
            .collect();
        combined.extend(sums.clone());
        combined.sort_by(|a, b| {
            a.split_once("  ")
                .unwrap()
                .1
                .cmp(b.split_once("  ").unwrap().1)
        });
        std::fs::write(directory.join("SHA256SUMS"), combined.join("\n") + "\n").unwrap();
    }
    let saved = std::fs::read_to_string(directory.join("SHA256SUMS")).unwrap();
    for row in sums {
        assert!(saved.lines().any(|saved| saved == row), "{row}");
    }
}

async fn settings_inherits_samples(ctx: &RouteCtx) -> Vec<(String, Value)> {
    let rig = SettingsRig::new();
    let module = "sample-inherits";
    let pattern = "^[a-z]+$";
    let schema = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object","unevaluatedProperties":false,
        "x-ck-layers":["user"],"x-ck-apply":"live",
        "properties":{
            "strategy":{"type":"string","description":"Default strategy","default":"ordered"},
            "providers":{
                "type":"object","unevaluatedProperties":false,
                "patternProperties":{pattern:{
                    "type":"object","unevaluatedProperties":false,
                    "properties":{
                        "strategy":{"type":"string","description":"Provider strategy",
                            "x-ck-required":false,"x-ck-inherits":"/strategy"},
                    },
                }},
            },
        },
    });
    let path = rig.root.join("cortexkit/sample-inherits.jsonc");
    let declare = |schema| {
        rig.owner.declare(
            ConnectionId::new(19),
            module,
            subc_protocol::config::ConfigDeclareRequest::new(
                schema,
                path.to_string_lossy(),
                vec![],
            ),
            true,
        )
    };

    let mut refusals = serde_json::Map::new();
    for (name, pointer) in [
        ("bad_pointer", "/strat~2egy"),
        ("through_map", "/providers/example/other"),
        ("type_mismatch", "/strategy"),
        ("chain", "/strategy"),
        ("with_default", "/strategy"),
    ] {
        let mut bad = schema.clone();
        let entry = &mut bad["properties"]["providers"]["patternProperties"][pattern]["properties"];
        entry["strategy"]["x-ck-inherits"] = json!(pointer);
        match name {
            "through_map" => {
                entry["other"] =
                    json!({"type":"string","description":"Another strategy","x-ck-required":false})
            }
            "type_mismatch" => {
                bad["properties"]["strategy"]["type"] = json!("integer");
                bad["properties"]["strategy"]["default"] = json!(1);
            }
            "chain" => {
                bad["properties"]["other"] = bad["properties"]["strategy"].clone();
                bad["properties"]["strategy"] = json!({"type":"string","description":"Default strategy","x-ck-required":false,"x-ck-inherits":"/other"});
            }
            "with_default" => entry["strategy"]["default"] = json!("ordered"),
            _ => {}
        }
        let error = declare(bad.clone()).unwrap_err();
        assert_eq!(error.code, "schema_invalid", "{name}");
        let path = if name == "bad_pointer" {
            "/providers/*/strategy".into()
        } else {
            format!("/providers/patternProperties/{pattern}/properties/strategy")
        };
        assert_eq!(error.detail, format!("{module}: {path}"), "{name}");
        refusals.insert(
            name.into(),
            json!({"schema":bad,"refusal":{"code":error.code,"detail":error.detail}}),
        );
    }
    declare(schema).unwrap();
    let body = json!({"op":"config.schema","module_id":module});
    let reply = handler(&rig)
        .handle_control_frame(ctx, request(body.clone()))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(
        reply["schema"]["properties"]["providers"]["patternProperties"][pattern]["properties"]
            ["strategy"]["x-ck-inherits"],
        "/strategy"
    );
    vec![
        ("schema-inherits.request.json".into(), body),
        ("schema-inherits.reply.json".into(), reply),
        (
            "schema-inherits-refusals.json".into(),
            Value::Object(refusals),
        ),
    ]
}

async fn settings_fleet_samples(ctx: &RouteCtx) -> Vec<(String, Value)> {
    let rig = SettingsRig::new();
    let module = "sample-fleet";
    let declaration = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object","unevaluatedProperties":false,
        "x-ck-layers":["user"],"x-ck-apply":"live",
        "properties":{"limits":{
            "type":"object","unevaluatedProperties":false,"x-ck-fleet":true,
            "properties":{"daily":{"type":"integer","description":"Daily limit","default":10}}
        }}
    });
    let path = rig.root.join("cortexkit/sample-fleet.jsonc");
    let declare = |schema| {
        rig.owner.declare(
            ConnectionId::new(19),
            module,
            subc_protocol::config::ConfigDeclareRequest::new(
                schema,
                path.to_string_lossy(),
                vec![],
            ),
            true,
        )
    };

    let mut refusals = serde_json::Map::new();
    for (name, path) in [
        ("false_mark", "/limits"),
        ("nested_mark", "/limits/daily"),
        ("path_below_mark", "/limits"),
    ] {
        let mut bad = declaration.clone();
        let limits = &mut bad["properties"]["limits"];
        match name {
            "false_mark" => limits["x-ck-fleet"] = json!(false),
            "nested_mark" => limits["properties"]["daily"]["x-ck-fleet"] = json!(true),
            // Fleet values may carry directional bounds, but never a path on this computer's disk.
            _ => {
                limits["properties"]["daily"] = json!({"type":"string","description":"Daily log folder","x-ck-kind":"path","default":"/tmp"})
            }
        }
        let error = declare(bad.clone()).unwrap_err();
        assert_eq!(error.code, "schema_invalid", "{name}");
        assert_eq!(error.detail, format!("{module}: {path}"), "{name}");
        refusals.insert(
            name.into(),
            json!({"schema":bad,"refusal":{"code":error.code,"detail":error.detail}}),
        );
    }
    declare(declaration).unwrap();
    let body = json!({"op":"config.schema","module_id":module});
    let reply = handler(&rig)
        .handle_control_frame(ctx, request(body.clone()))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(reply["schema"]["properties"]["limits"]["x-ck-fleet"], true);
    vec![
        ("schema-fleet.request.json".into(), body),
        ("schema-fleet.reply.json".into(), reply),
        ("schema-fleet-refusals.json".into(), Value::Object(refusals)),
    ]
}

async fn settings_dependency_samples(ctx: &RouteCtx) -> Vec<(String, Value)> {
    let rig = SettingsRig::new();
    let schema = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object", "unevaluatedProperties":false,
        "x-ck-layers":["user"], "x-ck-apply":"live",
        "properties":{
            "enabled":{"type":"boolean","description":"Enable shortcuts.","default":false},
            "extension_flag":{"type":"boolean","description":"Enable the extension.","default":true,"x-ck-hidden":true},
            "archive/sync":{
                "type":"object", "unevaluatedProperties":false,
                "x-ck-requires":["archive/v1"],
                "x-ck-needs-fleet":true,
                "properties":{"enabled":{"type":"boolean","description":"Sync the archive.","default":true}}
            },
            "mode":{
                "type":"string","description":"How to play audio.","default":"spoken",
                "oneOf":[{"const":"silent","title":"Silent"},
                    {"const":"spoken","title":"Spoken","x-ck-requires":["speech/v1"]}]
            },
            "publish":{
                "type":"boolean","description":"Publish reports to the message bus.","default":false,
                "x-ck-requires":["message-bus/v1"]
            },
            "shortcut":{
                "type":"string","description":"Keyboard shortcut.","default":"Alt+R",
                "x-ck-shown-when":{"setting":"/enabled","equals":true},
                "x-ck-platforms":["windows"]
            }
        }
    });
    let path = rig.root.join("cortexkit/sample-setting-dependencies.jsonc");
    rig.owner
        .declare(
            ConnectionId::new(17),
            "sample-setting-dependencies",
            subc_protocol::config::ConfigDeclareRequest::new(
                schema,
                path.to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    let mut handler =
        handler(&rig).with_capability_config([("sample-provider".into(), true)], BTreeMap::new());
    handler.settings_test_platform = Some("linux");
    let expected = json!([
        {"path":"/archive~1sync","unmet_requires":["archive/v1"]},
        {"path":"/mode","value":"spoken","unmet_requires":["speech/v1"]},
        {"path":"/publish","unmet_requires":["message-bus/v1"],
            "provided_by":[{"module_id":"ckbus","name":"Message Bus"}]},
        {"path":"/shortcut","not_on_this_system":true}
    ]);
    let mut samples = Vec::new();
    for (name, op) in [
        ("schema-dependencies", "config.schema"),
        ("show-dependencies", "config.show"),
    ] {
        let body = json!({"op":op,"module_id":"sample-setting-dependencies"});
        let reply = handler
            .handle_control_frame(ctx, request(body.clone()))
            .await
            .unwrap();
        assert_eq!(reply[0].header.ty, FrameType::Response);
        let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
        assert_eq!(reply["dependencies"], expected);
        if op == "config.show" {
            assert_eq!(reply["effective"]["mode"], "spoken");
            assert_eq!(reply["effective"]["shortcut"], "Alt+R");
            assert_eq!(reply["effective"]["extension_flag"], true);
        } else {
            assert_eq!(
                reply["schema"]["properties"]["archive/sync"]["x-ck-needs-fleet"],
                true
            );
        }
        samples.push((format!("{name}.request.json"), body));
        samples.push((format!("{name}.reply.json"), reply));
    }

    handler
        .capability_evaluator
        .record_hello(&crate::capability_requirements::RegisteredModule {
            module_id: "sample-provider".into(),
            module_version: "1.0.0".into(),
            capabilities: Some(subc_protocol::manifest::CapabilityDeclarations {
                provides: vec![
                    "archive/v1".into(),
                    "speech/v1".into(),
                    "message-bus/v1".into(),
                ],
                requires: vec![],
                must_never_reach: vec![],
            }),
        });
    handler.settings_test_platform = Some("windows");
    let body = json!({"op":"config.show","module_id":"sample-setting-dependencies"});
    let reply = handler
        .handle_control_frame(ctx, request(body.clone()))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert!(reply.get("dependencies").is_none());
    samples.push(("show-dependencies-satisfied.request.json".into(), body));
    samples.push(("show-dependencies-satisfied.reply.json".into(), reply));
    samples
}

#[tokio::test]
async fn module_config_declare_refusal_logs_warn_with_code() {
    use crate::router::test_log::{captured_logs, log_capture};

    let rig = SettingsRig::new();
    let handler = handler(&rig);
    // Connection 77 is observed but never registered as a module, so the
    // declare is refused before the body is even parsed.
    let (ctx, _rx) = context();
    let (output, _guard) = log_capture(tracing::Level::INFO);
    let reply = handler
        .handle_control_frame(&ctx, request(json!({"op": "config.declare"})))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Error);
    let body: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(body["code"], "not_registered");
    let logs = captured_logs(&output);
    let line = logs
        .lines()
        .find(|line| line.contains("module config op refused"))
        .unwrap_or_else(|| panic!("a refused declare logs one WARN line: {logs}"));
    for field in [
        "WARN",
        "op=\"config.declare\"",
        "module_id=\"unknown\"",
        "code=\"not_registered\"",
    ] {
        assert!(line.contains(field), "missing {field} in {line}");
    }
    let outcomes: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("module config op completed"))
        .collect();
    assert_eq!(outcomes.len(), 1, "{logs}");
    for field in [
        "INFO",
        "connection_id=77",
        "correlation_id=91",
        "scope=\"user\"",
        "elapsed_ms=",
        "result=\"not_registered\"",
    ] {
        assert!(outcomes[0].contains(field), "missing {field} in {logs}");
    }
}

#[tokio::test]
async fn declared_user_view_problem_reaches_get_log_and_settings() {
    user_view_problem_samples().await;
}

async fn user_view_problem_samples() -> Vec<(String, Value)> {
    use crate::router::test_log::{captured_logs, log_capture};

    let rig = SettingsRig::new();
    let handler = handler(&rig);
    let (owner, mut watch_rx) = context();
    let (mut module, mut module_rx) = context();
    module.connection_id = ConnectionId::new(78);
    let hello = ModuleHelloBody {
        module_capabilities: None,
        resume_token: None,
        manifest: ModuleManifest::builder("sample-rename", "2.0.0").build(),
        protocol_ver: PROTOCOL_VERSION,
        control_ops: None,
        launch_nonce: None,
    };
    let hello = Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(&hello).unwrap(),
    )
    .unwrap();
    assert!(handler
        .handle_control_frame(&module, hello)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        module_rx.try_recv().unwrap().frame.header.ty,
        FrameType::HelloAck
    );
    let file = rig.root.join("cortexkit").join("sample-rename.jsonc");
    std::fs::write(&file, br#"{"old_key":"sample-value-not-in-diagnostics"}"#).unwrap();
    let (output, _guard) = log_capture(tracing::Level::INFO);
    let declaration = json!({
        "op":"config.declare", "user_file":file, "project_dirs":[],
        "schema":{"$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object",
                  "unevaluatedProperties":false, "x-ck-layers":["user"], "x-ck-apply":"live",
                  "properties":{"old_key":{"type":"boolean","description":"A flag","default":false}}}
    });
    let reply = handler
        .handle_control_frame(&module, request(declaration))
        .await
        .unwrap();
    let receipt: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response, "{receipt}");
    let expected = json!([{"scope":"user","code":"value_invalid","pointer":"/old_key","rule":"type","file":file}]);
    assert_eq!(receipt["view_problems"], expected);
    let reply = handler
        .handle_control_frame(&module, request(json!({"op":"config.get"})))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Error);
    let get: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(get["code"], "value_invalid");
    assert_eq!(get["message"], "sample-rename: /old_key");
    let logs = captured_logs(&output);
    for event in [
        "module settings declaration found a view problem",
        "module config op refused",
    ] {
        let line = logs
            .lines()
            .find(|line| line.contains(event))
            .unwrap_or_else(|| panic!("missing {event}: {logs}"));
        for field in [
            "module_id=\"sample-rename\"",
            "scope=\"user\"",
            "pointer=\"/old_key\"",
            "rule=\"type\"",
            "code=\"value_invalid\"",
        ] {
            assert!(line.contains(field), "missing {field}: {line}");
        }
    }
    assert!(!logs.contains("sample-value-not-in-diagnostics"));
    drop(_guard);
    let reply = handler
        .handle_control_frame(&owner, request(json!({"op":"config.modules"})))
        .await
        .unwrap();
    let mut list: Value = serde_json::from_slice(&reply[0].body).unwrap();
    let row = list["modules"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["module_id"] == "sample-rename")
        .unwrap();
    assert_eq!(row["view_problems"], expected);
    let watch = json!({"op":"config.watch","modules":["sample-rename"]});
    assert!(handler
        .handle_control_frame(&owner, request(watch))
        .await
        .unwrap()
        .is_empty());
    let mut resync = event(&mut watch_rx).await;
    assert_eq!(resync["modules"][0]["view_problems"], expected);
    assert!(handler.cancel_config_settings_subscription(owner.connection_id, 91));
    // Keep the native path checks above, but use the same portable file name
    // in both Settings vectors regardless of the temp root or OS separator.
    let sample_path = json!("/config/cortexkit/sample-rename.jsonc");
    for row in [row, &mut resync["modules"][0]] {
        assert_eq!(row["file_error"]["path"], json!(file));
        row["view_problems"][0]["file"] = sample_path.clone();
        row["file_error"]["path"] = sample_path.clone();
    }
    vec![
        ("modules.invalid-value.reply.json".into(), list),
        ("watch.invalid-value.resync.json".into(), resync),
    ]
}
