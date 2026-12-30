use super::*;
use crate::config_gate::{
    capture::{ConfigCapturer, OfflineProjectRegistry},
    runtime::RuntimeOwner,
};
use subc_control::config::ConfigPlanView;
use subc_protocol::config::{ConfigDeclareRequest, ConfigReviewReply};

#[path = "fleet_layer_vectors_tests.rs"]
mod fleet_layer_vectors;
#[path = "fleet_map_vectors_tests.rs"]
mod fleet_map_vectors;

fn normalize_capture(value: Value, root: &str, fingerprints: bool) -> Value {
    match value {
        Value::Object(map) => {
            let file_id = map.get("platform").and_then(Value::as_str) == Some("unix");
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| {
                        let value = if fingerprints && key == "digest" {
                            json!(format!("sha256:{}", "a".repeat(64)))
                        } else if file_id && matches!(key.as_str(), "device" | "inode") {
                            json!("1")
                        } else {
                            normalize_capture(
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
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|value| normalize_capture(value, root, fingerprints))
                .collect(),
        ),
        Value::String(value) if fingerprints && value.starts_with("sha256:") => {
            json!(format!("sha256:{}", "a".repeat(64)))
        }
        Value::String(value) => Value::String(value.replace(root, "/home/example")),
        other => other,
    }
}

fn normalized_view(view: ConfigPlanView, root: &str) -> ConfigPlanView {
    let mut plan: subc_config::Plan = serde_json::from_value(normalize_capture(
        serde_json::to_value(view.plan).unwrap(),
        root,
        false,
    ))
    .unwrap();
    plan.daemon_incarnation = "example-daemon".into();
    let mut normalized = ConfigPlanView::new(plan).unwrap();
    normalized.unstamped = view.unstamped;
    normalized.tightening_only = view.tightening_only;
    normalized.field_directions = view.field_directions;
    normalized.refusals = view.refusals;
    normalized.waiting_modules = view.waiting_modules;
    normalized.nothing_to_approve = view.nothing_to_approve;
    normalized.settings_file_change = view.settings_file_change.map(|change| {
        serde_json::from_value(normalize_capture(
            serde_json::to_value(change).unwrap(),
            root,
            false,
        ))
        .unwrap()
    });
    normalized
}

// `#[tokio::test]` runs the test future on the test thread's own 2 MiB stack,
// and in an unoptimized build the control handler's future is large enough to
// leave this test near that limit. Boxing each handler call puts its state on
// the heap, as `tokio::spawn` does for the daemon's real connection tasks.
async fn call(handler: &ControlHandler, ctx: &RouteCtx, body: Value) -> Value {
    let replies = Box::pin(handler.handle_control_frame(ctx, frame(body)))
        .await
        .unwrap();
    assert_eq!(replies.len(), 1);
    let reply: Value = serde_json::from_slice(&replies[0].body).unwrap();
    assert_eq!(replies[0].header.ty, FrameType::Response, "{reply}");
    reply
}

async fn refused_call(handler: &ControlHandler, ctx: &RouteCtx, body: Value, code: &str) -> Value {
    let replies = Box::pin(handler.handle_control_frame(ctx, frame(body)))
        .await
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].header.ty, FrameType::Error);
    let reply: Value = serde_json::from_slice(&replies[0].body).unwrap();
    assert_eq!(reply["code"], code);
    reply
}

fn edit_plan_handler(
    root: &std::path::Path,
    user_config: &[u8],
    properties: Value,
) -> (
    ControlHandler,
    RouteCtx,
    tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>,
) {
    std::fs::create_dir_all(root.join("store")).unwrap();
    std::fs::create_dir_all(root.join("cortexkit")).unwrap();
    std::fs::write(root.join("program"), b"example program").unwrap();
    let user_file = root.join("cortexkit/demo.jsonc");
    std::fs::write(&user_file, user_config).unwrap();
    std::fs::write(root.join("subc.jsonc"), serde_json::to_vec(&json!({"version":1,"modules":{"demo":{"program":root.join("program"),"registration_channel":true}}})).unwrap()).unwrap();
    let owner = Arc::new(RuntimeOwner::new_with_startup_env(
        "vector-daemon".into(),
        crate::config_store::ConfigStore::open_digest_only_for_tests(
            crate::config_store::StoreRoot::from_service_definition(root.join("store")).unwrap(),
        ),
        ConfigCapturer {
            fleet: Default::default(),
            daemon_path: root.join("subc.jsonc"),
            config_home: root.to_path_buf(),
            projects: Arc::new(OfflineProjectRegistry),
        },
        // The status sample includes a startup override even outside systemd.
        |name| name == "INVOCATION_ID",
    ));
    owner
        .declare(
            ConnectionId::new(10),
            "demo",
            ConfigDeclareRequest::new(
                json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "unevaluatedProperties": false,
                    "x-ck-layers": ["user"],
                    "x-ck-apply": "live",
                    "properties": properties,
                }),
                user_file.to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    let handler = ControlHandler::new(Arc::new(Registry::default())).with_config_runtime(owner);
    handler.observed_peers.lock().unwrap().insert(
        ConnectionId::new(11),
        subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid()),
    );
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(11),
        egress: crate::FrameSink::new(tx),
    };
    (handler, ctx, rx)
}

#[tokio::test]
async fn config_plan_silent_reviewer_is_refused_before_cli_deadline() {
    use subc_protocol::manifest::{Concurrency, ModuleManifest};

    struct Admitted;
    impl crate::config_gate::ReviewAdmission for Admitted {
        fn check(&self, _: &crate::registry::ModuleRegistration) -> Result<(), GateError> {
            Ok(())
        }
    }

    let root = cortexkit_test_support::ScratchDir::new("config-plan-silent-reviewer");
    let (handler, ctx, _owner_outbound) = edit_plan_handler(
        &root,
        b"{\"limit\":7}",
        json!({"limit":{"type":"integer","description":"Limit","default":1}}),
    );
    let handler = handler.with_config_review_admission(Arc::new(Admitted));
    let reviewer = ConnectionId::new(10);
    handler
        .registry
        .register_with_control_ops(
            ModuleManifest::builder("demo", "0.1.0").build(),
            subc_protocol::PROTOCOL_VERSION,
            reviewer,
            vec!["config.review".into()],
        )
        .unwrap();
    let (tx, mut outbound) = tokio::sync::mpsc::channel(8);
    handler
        .forwarding
        .register_module_connection(
            reviewer,
            "demo".into(),
            subc_protocol::PROTOCOL_VERSION,
            Concurrency::ModuleManaged,
            crate::FrameSink::new(tx),
        )
        .unwrap();

    // Pause after the blocking preparation so we can exercise the real RPC
    // deadline without sleeping for 25 seconds.
    let request = frame(json!({"op":"config.plan"}));
    let corr = request.header.corr;
    let mut plan = Box::pin(handler.handle_control_frame(&ctx, request));
    let review = tokio::select! {
        reply = &mut plan => panic!("plan returned before review: {reply:?}"),
        review = outbound.recv() => review.unwrap().frame,
    };
    assert_eq!(review.header.ty, FrameType::Request);
    assert_eq!(
        serde_json::from_slice::<Value>(&review.body).unwrap()["op"],
        "config.review"
    );
    tokio::time::pause();
    let [reply] = <[Frame; 1]>::try_from(
        tokio::time::timeout(Duration::from_secs(29), plan)
            .await
            .expect("daemon must reply before the CLI's 30-second deadline")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reply.header.corr, corr);
    assert_eq!(reply.header.ty, FrameType::Error);
    let error: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error.code, "config_review_timeout");
}

#[tokio::test]
async fn config_plan_vectors_match_real_handler_bytes() {
    use sha2::{Digest as _, Sha256};
    let directions = plan_with_field_directions().await;
    let root = cortexkit_test_support::ScratchDir::new("config-plan-vectors");
    let (mut handler, ctx, _rx) = edit_plan_handler(
        &root,
        b"{ // Keep this comment.\n \"limit\":1}\n",
        json!({"limit":{"type":"integer","description":"Limit","default":1}}),
    );
    let mut field = subc_config::FieldChange::new(
        "demo",
        "/limit",
        subc_config::RecordedValue::new(json!(1)),
        subc_config::RecordedValue::new(json!(4)),
        subc_config::ApplyKind::Live,
    );
    field.old_source = subc_config::Layer::User;
    field.new_source = subc_config::Layer::User;
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![field], vec![]));
    let request = json!({"op":"config.plan","base_generations":{"demo":0},"edits":[{"module_id":"demo","layer":"user","path":"/limit","set":4}]});
    let reply = call(&handler, &ctx, request.clone()).await;
    assert_eq!(reply["view"]["unstamped"], true);
    let actual: ConfigPlanView = serde_json::from_value(reply["view"].clone()).unwrap();
    assert!(
        reply["view"].get("refusals").is_none(),
        "empty refusals must be absent"
    );
    let normalized = normalized_view(actual.clone(), root.to_str().unwrap());
    assert!(normalized.refusals.is_empty());
    assert_eq!(normalized.digest, normalized.plan.digest().unwrap());
    let mut cases = BTreeMap::new();
    cases.insert(
        "plan-edit.json",
        json!({"request":request,"reply":{"op":"config.plan","view":normalized}}),
    );
    let get = call(
        &handler,
        &ctx,
        json!({"op":"config.plan_get","digest":actual.digest}),
    )
    .await;
    assert_eq!(get["view"]["unstamped"], reply["view"]["unstamped"]);
    let fetched: ConfigPlanView = serde_json::from_value(get["view"].clone()).unwrap();
    assert_eq!(fetched, actual);
    cases.insert("plan-get.json", json!({"request":{"op":"config.plan_get","digest":normalized.digest},"reply":{"op":"config.plan_get","view":normalized}}));
    let discard = call(
        &handler,
        &ctx,
        json!({"op":"config.plan_discard","digest":actual.digest}),
    )
    .await;
    cases.insert(
        "plan-discard.json",
        json!({"request":{"op":"config.plan_discard","digest":normalized.digest},"reply":discard}),
    );
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![], vec![]));
    let request = json!({"op":"config.plan","base_generations":{"demo":0},"edits":[{"module_id":"demo","layer":"user","path":"/limit","set":null}]});
    let refused = call(&handler, &ctx, request.clone()).await;
    assert_eq!(
        refused["view"]["refusals"],
        json!([{
            "module_id":"demo", "path":"/limit", "code":"value_invalid",
            "message":"must be a whole number"
        }])
    );
    let refused_get = call(
        &handler,
        &ctx,
        json!({"op":"config.plan_get","digest":refused["view"]["digest"]}),
    )
    .await;
    assert_eq!(refused_get["view"], refused["view"]);
    let refused = normalized_view(
        serde_json::from_value(refused["view"].clone()).unwrap(),
        root.to_str().unwrap(),
    );
    assert_eq!(refused.refusals.len(), 1);
    cases.insert(
        "plan-refused.json",
        json!({"request":request,"reply":{"op":"config.plan","view":refused}}),
    );
    handler.config_review_test_reply = Some(ConfigReviewReply::new(
        vec![],
        vec![subc_protocol::config::ConfigReviewRefusal::new(
            "out_of_bounds",
            vec!["/limit".into()],
            vec!["untrusted reviewer text".into()],
        )],
    ));
    let reviewed = call(&handler, &ctx, json!({"op":"config.plan","base_generations":{"demo":0},"edits":[{"module_id":"demo","layer":"user","path":"/limit","set":4}]})).await;
    assert_eq!(
        reviewed["view"]["refusals"][0]["code"],
        "module_review_refused"
    );
    assert!(!reviewed.to_string().contains("untrusted reviewer text"));
    for body in [
        json!({"op":"config.plan","base_generations":{"demo":0}}),
        json!({"op":"config.plan","edits":[]}),
    ] {
        let replies = Box::pin(handler.handle_control_frame(&ctx, frame(body)))
            .await
            .unwrap();
        assert_eq!(replies[0].header.ty, FrameType::Error);
        let error: Value = serde_json::from_slice(&replies[0].body).unwrap();
        assert_eq!(error["code"], "invalid_params");
    }

    let request = json!({"op":"config.plan","base_generations":{"demo":1},"edits":[{"module_id":"demo","layer":"user","path":"/limit","set":4}]});
    let reply = refused_call(
        &handler,
        &ctx,
        request.clone(),
        "config_changed_since_review",
    )
    .await;
    cases.insert(
        "plan-base-changed.json",
        json!({"request":request,"reply":reply}),
    );

    let mut field = subc_config::FieldChange::new(
        "demo",
        "/limit",
        subc_config::RecordedValue::new(json!(1)),
        subc_config::RecordedValue::new(json!(4)),
        subc_config::ApplyKind::Live,
    );
    field.old_source = subc_config::Layer::User;
    field.new_source = subc_config::Layer::User;
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![field], vec![]));
    let edit_request = json!({"op":"config.plan","base_generations":{"demo":0},"edits":[{"module_id":"demo","layer":"user","path":"/limit","set":4}]});
    let planned = call(&handler, &ctx, edit_request.clone()).await;
    let view = normalized_view(
        serde_json::from_value(planned["view"].clone()).unwrap(),
        root.to_str().unwrap(),
    );
    std::fs::write(root.join("cortexkit/demo.jsonc"), b"{\"limit\":2}").unwrap();
    let reply = refused_call(
        &handler,
        &ctx,
        json!({"op":"config.apply","digest":planned["view"]["digest"]}),
        "config_changed_since_review",
    )
    .await;
    cases.insert(
        "apply-changed.json",
        json!({"request":{"op":"config.apply","digest":view.digest},"reply":reply}),
    );

    std::fs::write(
        root.join("cortexkit/demo.jsonc"),
        b"{ // Keep this comment.\n \"limit\":1}\n",
    )
    .unwrap();
    let planned = call(&handler, &ctx, edit_request).await;
    let view = normalized_view(
        serde_json::from_value(planned["view"].clone()).unwrap(),
        root.to_str().unwrap(),
    );
    let reply = call(
        &handler,
        &ctx,
        json!({"op":"config.apply","digest":planned["view"]["digest"]}),
    )
    .await;
    assert_eq!(
        reply,
        json!({"op":"config.apply","generation":0,"restart_required":false})
    );
    let written = std::fs::read_to_string(root.join("cortexkit/demo.jsonc")).unwrap();
    assert!(written.contains("// Keep this comment."));
    assert!(written.contains("\"limit\":4"));
    cases.insert(
        "apply-unstamped.json",
        json!({"request":{"op":"config.apply","digest":view.digest},"reply":reply}),
    );
    let runtime = handler.config_runtime.clone().unwrap();
    let path = root.join("cortexkit/demo.jsonc");
    let approved = b"{ // Approved comment.\n \"limit\":1}\n";
    std::fs::write(&path, approved).unwrap();
    let facts = ApprovalFacts {
        connection: ctx.connection_id.get(),
        owner_uid: true,
        desktop_app: true,
        attested_operator_app: true,
        os_prompt_available: true,
        phone: None,
        caller: Default::default(),
    };
    let stamp = runtime
        .finish_plan(
            runtime.prepare(PlanKind::Stamp).unwrap(),
            crate::config_gate::runtime::daemon_review,
        )
        .unwrap();
    runtime
        .desktop_view_delivered(ctx.connection_id, &stamp)
        .unwrap();
    let attempt = runtime
        .begin_approval(&stamp.digest, &facts)
        .unwrap()
        .attempt();
    runtime
        .finish_approval(
            attempt,
            &facts,
            ApprovalReply::Presence(PresenceDecision::InteractiveApproval),
            1,
        )
        .unwrap();
    for (sample, edit_again) in [
        ("revert-success.json", false),
        ("revert-changed.json", true),
    ] {
        std::fs::write(&path, b"{\"limit\":4}").unwrap();
        let prepared = runtime.prepare_pending_settings().await.unwrap().unwrap();
        let actual = handler
            .review_config_plan(runtime.clone(), prepared)
            .await
            .unwrap();
        assert!(!actual.unstamped);
        assert!(actual.plan.changeset.apply_plan.get("edit_plan").is_none());
        let normalized = normalized_view(actual.clone(), root.to_str().unwrap());
        if !edit_again {
            runtime
                .desktop_view_delivered(ctx.connection_id, &actual)
                .unwrap();
            let attempt = runtime
                .begin_approval(&actual.digest, &facts)
                .unwrap()
                .attempt();
            runtime
                .mark_settings_card_open(&actual.digest, attempt)
                .unwrap();
            let mut status = call(&handler, &ctx, json!({"op":"config.status"})).await;
            assert_eq!(
                status["status"]["pending_settings_card"],
                json!(actual.digest)
            );
            status["status"]["pending_settings_card"] = json!(normalized.digest);
            // A `dev-desktop-approval` build lists that switch; the sample
            // shows a release daemon either way.
            status["status"]["development_switches"] = json!([]);
            // The sample is older than this member and keeps its bytes.
            assert!(status["status"]
                .as_object_mut()
                .unwrap()
                .remove("approval")
                .is_some());
            let stamp_digest = normalized_view(stamp.clone(), root.to_str().unwrap()).digest;
            for pending in status["status"]["approved_but_inactive"]
                .as_array_mut()
                .unwrap()
            {
                if pending["digest"] == json!(stamp.digest) {
                    pending["digest"] = json!(stamp_digest);
                }
            }
            let fetched = call(
                &handler,
                &ctx,
                json!({"op":"config.plan_get","digest":actual.digest}),
            )
            .await;
            assert_eq!(fetched["view"]["unstamped"], false);
            assert_eq!(
                fetched["view"]["settings_file_change"],
                json!(actual.settings_file_change)
            );
            cases.insert(
                "settings-card-open.json",
                json!({
                    "request": {"op":"config.status"},
                    "reply": status,
                    "plan_get_view": normalized,
                }),
            );
        }
        let request = json!({"op":"config.revert","digest":actual.digest});
        let reply = if edit_again {
            std::fs::write(&path, b"{\"limit\":5}").unwrap();
            let reply = refused_call(
                &handler,
                &ctx,
                request.clone(),
                "config_changed_since_review",
            )
            .await;
            assert_eq!(std::fs::read(&path).unwrap(), b"{\"limit\":5}");
            reply
        } else {
            let reply = call(&handler, &ctx, request.clone()).await;
            assert_eq!(std::fs::read(&path).unwrap(), approved);
            let unknown = refused_call(&handler, &ctx, request, "unknown_plan").await;
            cases.insert("revert-unknown.json", json!({"request":{"op":"config.revert","digest":normalized.digest},"reply":unknown}));
            reply
        };
        cases.insert(
            sample,
            json!({"request":{"op":"config.revert","digest":normalized.digest},"reply":reply}),
        );
    }
    cases.insert("plan-edit-new-sessions.json", new_sessions_edit().await);
    cases.insert("plan-edit-field-directions.json", directions);
    cases.insert(
        "plan-edit-ordinary.json",
        plan_with_an_ordinary_setting().await,
    );
    cases.extend(titled_value_edits().await);
    cases.insert("plan-refused-schedule.json", schedule_refusal().await);
    cases.extend(opaque_json_edits().await);
    cases.extend(tightening_edits().await);
    cases.insert(
        "plan-edit-tightening-map-entry.json",
        tightening_map_entry_edit().await,
    );
    cases.extend(plans_without_a_module_that_is_off().await);
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let directory = if update {
        std::env::var_os("CONFIG_SETTINGS_VECTOR_OUTPUT").map(std::path::PathBuf::from)
    } else {
        None
    }
    .unwrap_or_else(|| {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/config-settings-v1")
    });
    let mut sums = String::new();
    for (name, mut sample) in cases {
        // Keep the original reply samples as examples for pre-direction readers.
        if !["plan-edit-field-directions.json", "plan-edit-ordinary.json"].contains(&name) {
            for pointer in ["/reply/view", "/plan_get_view"] {
                if let Some(view) = sample.pointer_mut(pointer).and_then(Value::as_object_mut) {
                    view.remove("field_directions");
                }
            }
        }
        let sample = normalize_capture(sample, root.to_str().unwrap(), false);
        let mut bytes = serde_json::to_vec_pretty(&sample).unwrap();
        bytes.push(b'\n');
        if update && std::fs::read(directory.join(name)).as_deref().ok() != Some(bytes.as_slice()) {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join(name), &bytes).unwrap();
        }
        assert_eq!(
            std::fs::read(directory.join(name)).unwrap(),
            bytes,
            "{name}; regenerate with UPDATE_GOLDEN=1"
        );
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(&bytes)));
    }
    if update {
        let mut combined: Vec<String> = std::fs::read_to_string(directory.join("SHA256SUMS"))
            .unwrap_or_default()
            .lines()
            .filter(|line| {
                !line
                    .split_once("  ")
                    .is_some_and(|(_, name)| plan_vector(name))
            })
            .map(str::to_owned)
            .collect();
        combined.extend(sums.lines().map(str::to_owned));
        combined.sort_by(|left, right| {
            left.split_once("  ")
                .map(|(_, name)| name)
                .cmp(&right.split_once("  ").map(|(_, name)| name))
        });
        std::fs::write(
            directory.join("SHA256SUMS"),
            format!("{}\n", combined.join("\n")),
        )
        .unwrap();
    }
    let saved = std::fs::read_to_string(directory.join("SHA256SUMS")).unwrap();
    let own_rows: Vec<_> = saved
        .lines()
        .filter(|line| {
            line.split_once("  ")
                .is_some_and(|(_, name)| plan_vector(name))
        })
        .collect();
    assert_eq!(format!("{}\n", own_rows.join("\n")), sums);
}

async fn plan_with_field_directions() -> Value {
    let root = cortexkit_test_support::ScratchDir::new("config-plan-vectors-directions");
    let (mut handler, ctx, _rx) = edit_plan_handler(
        &root,
        br#"{"falling": 5, "rising": 5, "label": "before"}"#,
        json!({
            "falling": {"type":"integer", "description":"Falling limit", "default":5, "x-ck-bound":"lower_only"},
            "rising": {"type":"integer", "description":"Rising limit", "default":5, "x-ck-bound":"lower_only"},
            "label": {"type":"string", "description":"Free label", "default":"before"}
        }),
    );
    let fields = [
        ("/falling", json!(5), json!(4)),
        ("/label", json!("before"), json!("after")),
        ("/rising", json!(5), json!(6)),
    ]
    .into_iter()
    .map(|(path, old, new)| {
        let mut field = subc_config::FieldChange::new(
            "demo",
            path,
            subc_config::RecordedValue::new(old),
            subc_config::RecordedValue::new(new),
            subc_config::ApplyKind::Live,
        );
        field.old_source = subc_config::Layer::User;
        field.new_source = subc_config::Layer::User;
        field
    })
    .collect();
    handler.config_review_test_reply = Some(ConfigReviewReply::new(fields, vec![]));
    let request = json!({
        "op": "config.plan", "base_generations": {"demo": 0}, "edits": [
            {"module_id":"demo", "layer":"user", "path":"/falling", "set":4},
            {"module_id":"demo", "layer":"user", "path":"/rising", "set":6},
            {"module_id":"demo", "layer":"user", "path":"/label", "set":"after"}
        ]
    });
    let reply = call(&handler, &ctx, request.clone()).await;
    let view = &reply["view"];
    assert_eq!(
        view["field_directions"],
        json!([
            {"module_id":"demo", "path":"/falling", "direction":"tightens"},
            {"module_id":"demo", "path":"/label", "direction":"unknown"},
            {"module_id":"demo", "path":"/rising", "direction":"loosens"}
        ])
    );
    let digest = subc_config::digest(subc_config::PURPOSE_PLAN, &view["plan"]).unwrap();
    assert_eq!(view["digest"], json!(digest));
    for field in view["plan"]["changeset"]["fields"].as_array().unwrap() {
        assert!(field.get("direction").is_none());
    }
    let get = call(
        &handler,
        &ctx,
        json!({"op":"config.plan_get", "digest":digest}),
    )
    .await;
    assert_eq!(get["view"], *view);
    let normalized = normalized_view(
        serde_json::from_value(view.clone()).unwrap(),
        root.to_str().unwrap(),
    );
    json!({"request":request, "reply":{"op":"config.plan", "view":normalized}})
}

/// A setting that the module calls ordinary (`x-ck-guards: false`).
async fn plan_with_an_ordinary_setting() -> Value {
    let root = cortexkit_test_support::ScratchDir::new("config-plan-vectors-ordinary");
    let (mut handler, ctx, _rx) = edit_plan_handler(
        &root,
        br#"{"color": "blue"}"#,
        json!({
            "color": {"type":"string", "description":"Color of the list", "default":"blue",
                "x-ck-guards": false}
        }),
    );
    let mut field = subc_config::FieldChange::new(
        "demo",
        "/color",
        subc_config::RecordedValue::new(json!("blue")),
        subc_config::RecordedValue::new(json!("green")),
        subc_config::ApplyKind::Live,
    );
    field.old_source = subc_config::Layer::User;
    field.new_source = subc_config::Layer::User;
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![field], vec![]));
    let request = json!({
        "op": "config.plan", "base_generations": {"demo": 0}, "edits": [
            {"module_id":"demo", "layer":"user", "path":"/color", "set":"green"}
        ]
    });
    let reply = call(&handler, &ctx, request.clone()).await;
    assert_eq!(
        reply["view"]["field_directions"],
        json!([{"module_id":"demo", "path":"/color", "direction":"ordinary"}])
    );
    let normalized = normalized_view(
        serde_json::from_value(reply["view"].clone()).unwrap(),
        root.to_str().unwrap(),
    );
    json!({"request":request, "reply":{"op":"config.plan", "view":normalized}})
}

async fn new_sessions_edit() -> Value {
    let root = cortexkit_test_support::ScratchDir::new("config-plan-vectors-new-sessions");
    let (mut handler, ctx, _rx) = edit_plan_handler(
        &root,
        b"{\"default_model\":\"standard\"}\n",
        json!({
            "default_model": {
                "type": "string",
                "description": "Model a new session starts with.",
                "default": "standard",
                "x-ck-apply": "new_sessions",
            },
        }),
    );
    let mut field = subc_config::FieldChange::new(
        "demo",
        "/default_model",
        subc_config::RecordedValue::new(json!("standard")),
        subc_config::RecordedValue::new(json!("compact")),
        subc_config::ApplyKind::NewSessions,
    );
    field.old_source = subc_config::Layer::User;
    field.new_source = subc_config::Layer::User;
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![field], vec![]));
    let request = json!({
        "op": "config.plan",
        "base_generations": {"demo": 0},
        "edits": [{"module_id": "demo", "layer": "user", "path": "/default_model", "set": "compact"}],
    });
    let reply = call(&handler, &ctx, request.clone()).await;
    let view = &reply["view"];
    assert_eq!(view["unstamped"], true);
    assert!(view.get("refusals").is_none());
    let changeset = &view["plan"]["changeset"];
    let fields = changeset["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0]["apply"], "new_sessions");
    let transition = &changeset["apply_plan"]["module_transitions"]["demo"];
    assert_eq!(transition["transition"], "live");
    assert_eq!(transition["waits_for_next_start"], false);
    assert_eq!(transition["waits_for_daemon_restart"], false);
    let normalized = normalized_view(
        serde_json::from_value(view.clone()).unwrap(),
        root.to_str().unwrap(),
    );
    assert_eq!(normalized.digest, normalized.plan.digest().unwrap());
    json!({"request":request,"reply":{"op":"config.plan","view":normalized}})
}

async fn titled_value_edits() -> [(&'static str, Value); 2] {
    let root = cortexkit_test_support::ScratchDir::new("config-plan-vectors-titled-values");
    let (mut handler, ctx, _rx) = edit_plan_handler(
        &root,
        b"{\"flow_install\":{\"self\":\"ask\"}}\n",
        titled_values_properties(),
    );
    let path = "/flow_install/self";
    let mut field = subc_config::FieldChange::new(
        "demo",
        path,
        subc_config::RecordedValue::new(json!("ask")),
        subc_config::RecordedValue::new(json!("allow")),
        subc_config::ApplyKind::Live,
    );
    field.old_source = subc_config::Layer::User;
    field.new_source = subc_config::Layer::User;
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![field.clone()], vec![]));
    let request = |value| {
        json!({
            "op": "config.plan",
            "base_generations": {"demo": 0},
            "edits": [{"module_id": "demo", "layer": "user", "path": path, "set": value}],
        })
    };
    let valid_request = request("allow");
    let valid = call(&handler, &ctx, valid_request.clone()).await;
    assert!(valid["view"].get("refusals").is_none());
    assert_eq!(valid["view"]["plan"]["changeset"]["fields"], json!([field]));

    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![], vec![]));
    let invalid_request = request("outside");
    let invalid = call(&handler, &ctx, invalid_request.clone()).await;
    assert_eq!(
        invalid["view"]["refusals"],
        json!([{
            "module_id": "demo", "path": path, "code": "value_invalid",
            "message": "must be one of \"allow\", \"ask\""
        }])
    );

    let sample = |request, view: &Value| {
        let normalized = normalized_view(
            serde_json::from_value(view.clone()).unwrap(),
            root.to_str().unwrap(),
        );
        json!({"request":request,"reply":{"op":"config.plan","view":normalized}})
    };
    [
        (
            "plan-edit-titled-values.json",
            sample(valid_request, &valid["view"]),
        ),
        (
            "plan-refused-titled-values.json",
            sample(invalid_request, &invalid["view"]),
        ),
    ]
}

/// A user edit setting a schedule to a day-of-week past 7. The daemon refuses
/// it at review with the plain-words problem the apps show under the setting.
/// Plans while a module that is switched off has changed settings: beside a
/// change of a module that runs, and alone.
async fn plans_without_a_module_that_is_off() -> [(&'static str, Value); 2] {
    let root = cortexkit_test_support::ScratchDir::new("config-plan-waiting-vector");
    let settings = json!({"limit":{"type":"integer","description":"Limit","default":1}});
    let (handler, ctx, _rx) = edit_plan_handler(&root, b"{\"limit\":1}", settings.clone());
    let daemon = json!({"version":1,"modules":{
        "demo":{"program":root.join("program"),"registration_channel":true},
        "occipital":{"program":root.join("program"),"registration_channel":true,"enabled":false},
    }});
    let daemon_path = root.join("subc.jsonc");
    std::fs::write(&daemon_path, daemon.to_string()).unwrap();
    let runtime = handler.config_runtime.clone().unwrap();
    let off = root.join("cortexkit/occipital.jsonc");
    std::fs::write(&off, b"{\"limit\":1}").unwrap();
    runtime
        .declare(
            ConnectionId::new(12),
            "occipital",
            ConfigDeclareRequest::new(
                json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object", "unevaluatedProperties": false,
                    "x-ck-layers": ["user"], "x-ck-apply": "live", "properties": settings,
                }),
                off.to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    stamp_and_activate(&handler, &ctx);
    runtime.disconnected(ConnectionId::new(12));

    let registry = Arc::new(Registry::default());
    let supervisors = crate::supervise::SupervisorHandle::new();
    let supervisor = crate::supervise::Supervisor::new_for_test(
        registry.clone(),
        crate::supervise::RestartPolicy::default(),
    )
    .with_handle(supervisors.clone());
    let (config, _) =
        crate::daemon_config::parse_with_activity(&daemon.to_string(), &daemon_path).unwrap();
    let entry = config
        .modules
        .iter()
        .find(|entry| entry.module_id == "occipital")
        .unwrap();
    let _module = supervisor
        .supervise_configured(entry.module_spec(), entry.enabled)
        .unwrap();
    let mut handler = handler.with_supervisor(supervisors);
    handler
        .config_review_test_replies
        .insert("demo".into(), ConfigReviewReply::new(vec![], vec![]));

    let request = json!({"op":"config.plan"});
    let plan = || async {
        let reply = call(&handler, &ctx, request.clone()).await;
        let view = serde_json::from_value(reply["view"].clone()).unwrap();
        let view = normalized_view(view, root.to_str().unwrap());
        let sample = json!({"request":request,"reply":{"op":"config.plan","view":view}});
        normalize_capture(sample, root.to_str().unwrap(), false)
    };
    std::fs::write(&off, b"{\"limit\":5}").unwrap();
    let alone = plan().await;
    std::fs::write(root.join("cortexkit/demo.jsonc"), b"{\"limit\":4}").unwrap();
    let beside = plan().await;
    for sample in [&alone, &beside] {
        assert_eq!(
            sample["reply"]["view"]["waiting_modules"],
            json!([{
                "module_id": "occipital", "name": "Chat Views", "state": "off",
                "files": ["/home/example/cortexkit/occipital.jsonc"],
                "message": "Chat Views is off, so its changed settings wait until it runs again.",
            }])
        );
    }
    let changes = &beside["reply"]["view"]["plan"]["changeset"]["fields"];
    assert_eq!(changes.as_array().unwrap().len(), 1);
    assert_eq!(changes[0]["module_id"], "demo");
    assert_eq!(alone["reply"]["view"]["nothing_to_approve"], true);
    assert!(beside["reply"]["view"].get("nothing_to_approve").is_none());
    [
        ("plan-waiting-module.json", beside),
        ("plan-nothing-to-approve.json", alone),
    ]
}

async fn schedule_refusal() -> Value {
    let root = cortexkit_test_support::ScratchDir::new("config-plan-vectors-schedule");
    let (mut handler, ctx, _rx) = edit_plan_handler(
        &root,
        b"{\"cleanup\":\"0 3 * * *\"}\n",
        super::schedule_properties(),
    );
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![], vec![]));
    let request = json!({
        "op": "config.plan",
        "base_generations": {"demo": 0},
        "edits": [{"module_id": "demo", "layer": "user", "path": "/cleanup", "set": "0 3 * * 8"}],
    });
    let reply = call(&handler, &ctx, request.clone()).await;
    let view = &reply["view"];
    assert_eq!(
        view["refusals"],
        json!([{
            "module_id": "demo", "path": "/cleanup", "code": "value_invalid",
            "message": "must be a valid schedule: day-of-week must be between 0 and 7"
        }])
    );
    let normalized = normalized_view(
        serde_json::from_value(view.clone()).unwrap(),
        root.to_str().unwrap(),
    );
    json!({"request":request,"reply":{"op":"config.plan","view":normalized}})
}

fn stamp_and_activate(handler: &ControlHandler, ctx: &RouteCtx) -> u64 {
    let runtime = handler.config_runtime.as_ref().expect("config runtime");
    let stamp = runtime
        .finish_plan(
            runtime.prepare(PlanKind::Stamp).unwrap(),
            crate::config_gate::runtime::daemon_review,
        )
        .unwrap();
    let generation = approve_vector_plan(runtime, ctx, &stamp);
    activate_pending(runtime, generation);
    generation
}

fn approve_vector_plan(runtime: &RuntimeOwner, ctx: &RouteCtx, view: &ConfigPlanView) -> u64 {
    let facts = ApprovalFacts {
        connection: ctx.connection_id.get(),
        owner_uid: true,
        desktop_app: true,
        attested_operator_app: true,
        os_prompt_available: true,
        phone: None,
        caller: Default::default(),
    };
    runtime
        .desktop_view_delivered(ctx.connection_id, view)
        .unwrap();
    let attempt = runtime
        .begin_approval(&view.digest, &facts)
        .unwrap()
        .attempt();
    runtime
        .finish_approval(
            attempt,
            &facts,
            ApprovalReply::Presence(PresenceDecision::InteractiveApproval),
            1,
        )
        .unwrap()
}

fn activate_pending(runtime: &RuntimeOwner, generation: u64) {
    // The module fetches and acknowledges its pending generation to make it active.
    let delivery = runtime
        .module_get(
            ConnectionId::new(10),
            "demo",
            subc_protocol::config::ConfigGetRequest::new(),
        )
        .unwrap();
    runtime
        .module_view_delivered(
            ConnectionId::new(10),
            "demo",
            &delivery,
            tokio::time::Instant::now(),
            true,
        )
        .unwrap();
    let pending = delivery.pending.expect("module delivery pending");
    assert_eq!(pending.generation, generation);
    runtime
        .module_applied(
            ConnectionId::new(10),
            "demo",
            subc_protocol::config::ConfigAppliedRequest::new(
                pending.generation,
                pending.attempt.expect("delivery attempt"),
                subc_protocol::config::ConfigApplyResult::Ack,
                vec![],
            ),
        )
        .unwrap();
}

async fn opaque_json_edits() -> [(&'static str, Value); 3] {
    let rules = |amount_nanos: u64| json!([{"id": "preview-1", "category": "illustration", "amount_nanos": amount_nanos}]);
    let sample = |user_rules: Option<Value>, new_rules: Value| async move {
        let root = cortexkit_test_support::ScratchDir::new("config-plan-vectors-opaque-json");
        let user_config = match &user_rules {
            Some(rules) => json!({"preview_rules": rules}),
            None => json!({}),
        };
        let (mut handler, ctx, _rx) = edit_plan_handler(
            &root,
            &serde_json::to_vec(&user_config).unwrap(),
            json!({"preview_rules": {
                "type": "array",
                "description": "Rules for illustration previews.",
                "x-ck-kind": "json",
                "default": [],
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "category", "amount_nanos"],
                    "properties": {
                        "id": {"type": "string"},
                        "category": {"type": "string"},
                        "amount_nanos": {"type": "integer", "minimum": 0}
                    }
                }
            }}),
        );
        let path = "/preview_rules";
        let old_source = if user_rules.is_some() {
            subc_config::Layer::User
        } else {
            subc_config::Layer::Default
        };
        let mut field = subc_config::FieldChange::new(
            "demo",
            path,
            subc_config::RecordedValue::new(user_rules.unwrap_or_else(|| json!([]))),
            subc_config::RecordedValue::new(new_rules.clone()),
            subc_config::ApplyKind::Live,
        );
        field.old_source = old_source;
        field.new_source = subc_config::Layer::User;
        handler.config_review_test_reply =
            Some(ConfigReviewReply::new(vec![field.clone()], vec![]));
        let request = json!({
            "op": "config.plan",
            "base_generations": {"demo": 0},
            "edits": [{"module_id": "demo", "layer": "user", "path": path, "set": new_rules}],
        });
        let reply = call(&handler, &ctx, request.clone()).await;
        let view = &reply["view"];
        assert!(view.get("refusals").is_none(), "{reply}");
        assert_eq!(view["plan"]["changeset"]["fields"], json!([field]));
        let normalized = normalized_view(
            serde_json::from_value(view.clone()).unwrap(),
            root.to_str().unwrap(),
        );
        json!({"request":request,"reply":{"op":"config.plan","view":normalized}})
    };
    let no_default = {
        let root =
            cortexkit_test_support::ScratchDir::new("config-plan-vectors-opaque-json-nested");
        let (mut handler, ctx, _rx) = edit_plan_handler(
            &root,
            b"{}",
            json!({"budget": {
                "type": "object",
                "unevaluatedProperties": false,
                "properties": {
                    "when_unreachable": {
                        "type": "string",
                        "description": "What to do when the budget is unreachable.",
                        "default": "keep_going"
                    },
                    "rules": {
                        "type": "array",
                        "description": "Rules for the preview budget.",
                        "x-ck-kind": "json",
                        "x-ck-required": false,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["category", "limit"],
                            "properties": {
                                "category": {"type": "string"},
                                "limit": {"type": "integer", "minimum": 0}
                            }
                        }
                    }
                }
            }}),
        );
        let path = "/budget/rules";
        let new_rules = json!([{"category": "illustration", "limit": 2}]);
        let mut field = subc_config::FieldChange::new(
            "demo",
            path,
            subc_config::RecordedValue::new(Value::Null),
            subc_config::RecordedValue::new(new_rules.clone()),
            subc_config::ApplyKind::Live,
        );
        field.old_source = subc_config::Layer::Default;
        field.new_source = subc_config::Layer::User;
        handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![field], vec![]));
        let request = json!({
            "op": "config.plan",
            "base_generations": {"demo": 0},
            "edits": [{"module_id": "demo", "layer": "user", "path": path, "set": new_rules}],
        });
        let reply = call(&handler, &ctx, request.clone()).await;
        let view = &reply["view"];
        assert!(view.get("refusals").is_none(), "{reply}");
        let fields = &view["plan"]["changeset"]["fields"];
        let Some([row]) = fields.as_array().map(Vec::as_slice) else {
            panic!("expected one field row, got {fields}");
        };
        assert_eq!(row["path"], path);
        assert_eq!(row["old"], json!({"kind": "value", "value": null}));
        assert_eq!(row["old_source"], "default");
        assert_eq!(row["new"], json!({"kind": "value", "value": new_rules}));
        assert_eq!(row["new_source"], "user");
        let normalized = normalized_view(
            serde_json::from_value(view.clone()).unwrap(),
            root.to_str().unwrap(),
        );
        json!({"request":request,"reply":{"op":"config.plan","view":normalized}})
    };
    let first = rules(2_000_000_000);
    [
        (
            "plan-edit-opaque-json-first.json",
            sample(None, first.clone()).await,
        ),
        (
            "plan-edit-opaque-json-amount.json",
            sample(Some(first), rules(3_000_000_000)).await,
        ),
        ("plan-edit-opaque-json-no-default.json", no_default),
    ]
}

async fn tightening_edits() -> [(&'static str, Value); 2] {
    // A stamped user edit that only tightens a `raise_only` bound. The
    // unstamped `plan-edit.json` sample omits `tightening_only`, so it is
    // the non-tightening case for readers comparing the two shapes.
    let root = cortexkit_test_support::ScratchDir::new("config-plan-vectors-tightening");
    let (mut handler, ctx, _rx) = edit_plan_handler(
        &root,
        b"{ // Keep this comment.\n \"limit\":1}\n",
        json!({"limit":{"type":"integer","description":"Limit","default":1,"x-ck-bound":"raise_only"}}),
    );
    let generation = stamp_and_activate(&handler, &ctx);
    let mut field = subc_config::FieldChange::new(
        "demo",
        "/limit",
        subc_config::RecordedValue::new(json!(1)),
        subc_config::RecordedValue::new(json!(4)),
        subc_config::ApplyKind::Live,
    );
    field.old_source = subc_config::Layer::User;
    field.new_source = subc_config::Layer::User;
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![field.clone()], vec![]));
    let request = json!({
        "op": "config.plan",
        "base_generations": {"demo": generation},
        "edits": [{"module_id": "demo", "layer": "user", "path": "/limit", "set": 4}],
    });
    let reply = call(&handler, &ctx, request.clone()).await;
    assert!(reply["view"].get("refusals").is_none(), "{reply}");
    assert_eq!(reply["view"]["tightening_only"], true, "{reply}");
    assert_eq!(reply["view"]["unstamped"], false, "{reply}");
    assert_eq!(reply["view"]["plan"]["changeset"]["fields"], json!([field]));
    let normalized = normalized_view(
        serde_json::from_value(reply["view"].clone()).unwrap(),
        root.to_str().unwrap(),
    );
    assert!(normalized.tightening_only);
    assert!(!normalized.unstamped);
    assert_eq!(normalized.digest, normalized.plan.digest().unwrap());
    let get = call(
        &handler,
        &ctx,
        json!({"op":"config.plan_get","digest":reply["view"]["digest"]}),
    )
    .await;
    assert_eq!(get["view"]["tightening_only"], true, "{get}");
    assert_eq!(get["view"], reply["view"]);
    let fetched: ConfigPlanView = serde_json::from_value(get["view"].clone()).unwrap();
    let normalized_get = normalized_view(fetched, root.to_str().unwrap());
    assert_eq!(normalized, normalized_get);
    [
        (
            "plan-edit-tightening-only.json",
            json!({"request":request,"reply":{"op":"config.plan","view":normalized}}),
        ),
        (
            "plan-get-tightening-only.json",
            json!({"request":{"op":"config.plan_get","digest":normalized.digest},"reply":{"op":"config.plan_get","view":normalized_get}}),
        ),
    ]
}

async fn tightening_map_entry_edit() -> Value {
    let root = cortexkit_test_support::ScratchDir::new("config-plan-vectors-tightening-map");
    let (mut handler, ctx, _rx) = edit_plan_handler(
        &root,
        br#"{"limits":{"team":20}}"#,
        json!({"limits": {
            "type": "object", "unevaluatedProperties": false, "x-ck-absent": "loosest",
            "patternProperties": {"^[a-z]+$": {
                "type": "integer", "description": "Limit", "minimum": 0,
                "x-ck-required": false, "x-ck-bound": "lower_only"
            }}
        }}),
    );
    let generation = stamp_and_activate(&handler, &ctx);
    let mut field = subc_config::FieldChange::new(
        "demo",
        "/limits/tools",
        subc_config::RecordedValue::new(Value::Null),
        subc_config::RecordedValue::new(json!(8)),
        subc_config::ApplyKind::Live,
    );
    field.new_source = subc_config::Layer::User;
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![field.clone()], vec![]));
    let request = json!({
        "op": "config.plan",
        "base_generations": {"demo": generation},
        "edits": [{"module_id": "demo", "layer": "user", "path": "/limits/tools", "set": 8}],
    });
    let reply = call(&handler, &ctx, request.clone()).await;
    assert!(reply["view"].get("refusals").is_none(), "{reply}");
    assert_eq!(reply["view"]["plan"]["changeset"]["fields"], json!([field]));
    let view = normalized_view(
        serde_json::from_value(reply["view"].clone()).unwrap(),
        root.to_str().unwrap(),
    );
    assert!(view.tightening_only, "{reply}");
    assert!(!view.unstamped, "{reply}");
    json!({"request":request,"reply":{"op":"config.plan","view":view}})
}

/// Samples this test writes. `plan-level-*` samples share the prefix but are
/// written and checked by the safety-level tests in `settings_safety_tests.rs`.
fn plan_vector(name: &str) -> bool {
    // Other tests record the samples of `config.plan_level`,
    // `config.plan_program`, of a plan in words and of one with its authors. The reply
    // for a change that waits is `subc-control`'s, which has a test with its sample; the
    // status without a card is recorded beside its reasons, in `no_card.rs`.
    (name.starts_with("plan-")
        && !name.starts_with("plan-level-")
        && !name.starts_with("plan-program.")
        && ![
            "plan-authors.json",
            "plan-field-texts.json",
            "plan-service-file-authors.json",
        ]
        .contains(&name))
        || (name.starts_with("apply-") && name != "apply-waiting.json")
        || name.starts_with("revert-")
        || name.starts_with("settings-card-") && name != "settings-card-not-sent.json"
}
