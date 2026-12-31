use super::*;
use crate::config_gate::{
    capture::{ConfigCapturer, OfflineProjectRegistry},
    runtime::RuntimeOwner,
};
use subc_config::{ApplyKind, FieldChange, Layer, RecordedValue};
use subc_control::config::ConfigPlanView;
use subc_protocol::config::{ConfigDeclareRequest, ConfigReviewReply};

const MODULES: [&str; 2] = ["sample-reports", "sample-sync"];

fn fixture(project_settings: bool) -> (SettingsRig, ControlHandler) {
    fixture_with_defaults(project_settings, false)
}

fn fixture_with_defaults(
    project_settings: bool,
    matching_sync: bool,
) -> (SettingsRig, ControlHandler) {
    let root = cortexkit_test_support::ScratchDir::new("settings-safety");
    std::fs::create_dir_all(root.join("store")).unwrap();
    std::fs::create_dir_all(root.join("cortexkit")).unwrap();
    std::fs::write(root.join("subc.jsonc"), br#"{"version":1,"modules":{}}"#).unwrap();
    let owner = RuntimeOwner::new(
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
    );
    let rig = SettingsRig {
        root,
        owner: Arc::new(if project_settings {
            owner.enable_project_settings()
        } else {
            owner
        }),
    };
    let mut handler = handler(&rig);
    for (connection, module) in (10..).zip(MODULES) {
        let matches = matching_sync && module == "sample-sync";
        let mut levels = json!({"locked":{"value":true,"line":"Ask before publishing"}});
        if matches {
            levels["balanced"] = levels["locked"].clone();
        }
        rig.owner
            .declare(
                ConnectionId::new(connection),
                module,
                ConfigDeclareRequest::new(
                    json!({
                        "$schema":"https://json-schema.org/draft/2020-12/schema",
                        "type":"object", "unevaluatedProperties":false,
                        "x-ck-layers":["user"], "x-ck-apply":"live",
                        "properties":{"confirm":{
                            "type":"boolean", "description":"Ask before publishing.",
                            "default":matches, "x-ck-bound":"raise_only",
                            "x-ck-ordering":[false,true],
                            "x-ck-safety":levels
                        }}
                    }),
                    rig.root
                        .join(format!("cortexkit/{module}.jsonc"))
                        .to_string_lossy(),
                    vec![],
                ),
                true,
            )
            .unwrap();
        let mut field = FieldChange::new(
            module,
            "/confirm",
            RecordedValue::new(json!(matches)),
            RecordedValue::new(json!(true)),
            ApplyKind::Live,
        );
        field.new_source = Layer::User;
        handler
            .config_review_test_replies
            .insert(module.into(), ConfigReviewReply::new(vec![field], vec![]));
    }
    (rig, handler)
}

async fn call(handler: &ControlHandler, ctx: &RouteCtx, body: Value, ty: FrameType) -> Value {
    let replies = Box::pin(handler.handle_control_frame(ctx, request(body)))
        .await
        .unwrap();
    assert_eq!(replies.len(), 1);
    let reply: Value = serde_json::from_slice(&replies[0].body).unwrap();
    assert_eq!(replies[0].header.ty, ty, "{reply}");
    reply
}

fn views(reply: &Value) -> Vec<ConfigPlanView> {
    serde_json::from_value(reply["plans"].clone()).unwrap()
}

fn locked() -> Value {
    json!({"op":"config.plan_level","level":"locked"})
}

fn sample_reply(reply: Value, rig: &SettingsRig) -> Value {
    // Replace temporary paths and fingerprints of captured inputs, then
    // recompute each view's digest from the normalized plan it actually shows.
    fn normalize(value: Value, root: &str, escaped: &str, capture: bool) -> Value {
        let path = |value: String| {
            if value.contains(root) || value.contains(escaped) {
                value
                    .replace(root, "/config")
                    .replace(escaped, "/config")
                    .replace("\\\\", "/")
                    .replace('\\', "/")
            } else {
                value
            }
        };
        match value {
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(key, value)| {
                        let captured = capture
                            || matches!(key.as_str(), "state" | "expected" | "input_vector");
                        (path(key), normalize(value, root, escaped, captured))
                    })
                    .collect(),
            ),
            Value::Array(values) => Value::Array(
                values
                    .into_iter()
                    .map(|value| normalize(value, root, escaped, capture))
                    .collect(),
            ),
            Value::String(value) if capture && value.starts_with("sha256:") => {
                json!(format!("sha256:{}", "a".repeat(64)))
            }
            Value::String(value) => Value::String(path(value)),
            other => other,
        }
    }
    let root = rig.root.to_string_lossy();
    let escaped = serde_json::to_string(&root).unwrap();
    let mut normalized = normalize(reply, &root, escaped.trim_matches('"'), false);
    let legacy = normalized["op"] == "config.plan_level";
    for view in normalized["plans"].as_array_mut().unwrap() {
        let plan: subc_config::Plan = serde_json::from_value(view["plan"].clone()).unwrap();
        view["digest"] = json!(plan.digest().unwrap());
        // The level-plan samples predate the display rows for each field.
        if legacy {
            let view = view.as_object_mut().unwrap();
            view.remove("field_directions");
            view.remove("field_texts");
        }
    }
    normalized
}

pub(super) async fn samples(ctx: &RouteCtx) -> Vec<(String, Value)> {
    let (rig, stamped) = fixture(false);
    rig.stamp();
    let read = json!({"op":"config.safety_levels"});
    let mut reply = call(&stamped, ctx, read.clone(), FrameType::Response).await;
    assert_eq!(reply["stamped"], true);
    assert_eq!(reply["matches"], "balanced");
    assert_eq!(reply["nearest"], Value::Null);
    assert_eq!(reply["entries"][0]["module_id"], "daemon");
    assert_eq!(
        reply["entries"][0]["matched_levels"],
        json!(["open", "balanced", "careful"])
    );
    assert_eq!(reply["entries"][6]["display_name"], MODULES[0]);
    let screen_reader = reply["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == "/screen_reader_actions")
        .unwrap();
    for level in ["open", "balanced", "careful"] {
        assert_eq!(
            screen_reader["levels"][level]["value"],
            "one_check_per_window"
        );
        assert_eq!(screen_reader["levels"][level]["direction"], "same");
    }
    assert_eq!(
        screen_reader["levels"]["locked"]["value"],
        "check_each_action"
    );
    assert_eq!(screen_reader["levels"]["locked"]["direction"], "tightens");
    let settings = reply["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == "/settings_changes")
        .unwrap();
    assert_eq!(settings["levels"]["open"]["direction"], "loosens");
    assert_eq!(settings["levels"]["balanced"]["direction"], "same");
    assert_eq!(settings["levels"]["locked"]["direction"], "tightens");
    let directions = reply.clone();
    // Keep the original reply as an example from before direction was added.
    for entry in reply["entries"].as_array_mut().unwrap() {
        for cell in entry["levels"].as_object_mut().unwrap().values_mut() {
            cell.as_object_mut().unwrap().remove("direction");
        }
    }
    let mut samples = vec![
        ("safety-levels.request.json".into(), read.clone()),
        ("safety-levels.reply.json".into(), reply),
        ("safety-levels-directions.reply.json".into(), directions),
    ];
    let question = json!({"op":"config.safety_question"});
    let mut reply = call(&stamped, ctx, question.clone(), FrameType::Response).await;
    assert_eq!(reply["asked"], false);
    assert_eq!(reply["default"], "balanced");
    assert_eq!(reply["never_changes"], json!([
        "Deleting backups, retiring a Fonso, a secret's first use, a bot's permissions, adding a device or a computer, and moving keys always ask you to verify it's you.",
        "Secrets and keys live only in the vault, never in a file.",
        "Only you answer an approval, and silence never approves anything.",
        "Backups are encrypted before they leave your computer.",
        "Fonsos post on GitHub as their own bot, never as you.",
        "Fonsos can't change CortexKit's settings with their file tools.",
        "A project can only tighten its own rules, never loosen them."
    ]));
    samples.push(("safety-question.request.json".into(), question));
    samples.push(("safety-question-defaults.reply.json".into(), reply.clone()));
    let legacy = reply.as_object_mut().unwrap();
    legacy.remove("default");
    legacy.remove("never_changes");
    samples.push(("safety-question.reply.json".into(), reply));
    let mark = json!({"op":"config.safety_asked"});
    let reply = call(&stamped, ctx, mark.clone(), FrameType::Response).await;
    assert_eq!(reply, json!({"op":"config.safety_asked","asked":true}));
    samples.push(("safety-asked.request.json".into(), mark));
    samples.push(("safety-asked.reply.json".into(), reply));
    let schema = json!({"op":"config.schema","module_id":"daemon"});
    let reply = call(&stamped, ctx, schema.clone(), FrameType::Response).await;
    assert_eq!(
        reply["schema"]["properties"]["settings_changes"]["x-ck-safety"]["balanced"]["line"],
        "A settings change that loosens a rule asks you"
    );
    samples.push(("schema-safety-marks.request.json".into(), schema));
    samples.push(("schema-safety-marks.reply.json".into(), reply));

    assert!(stamped.config_desktop_review_request(&request(locked())));
    let reply = call(&stamped, ctx, locked(), FrameType::Response).await;
    let [plan]: [ConfigPlanView; 1] = views(&reply).try_into().unwrap();
    assert!(plan.refusals.is_empty());
    assert!(!plan.unstamped);
    assert_eq!(plan.plan.changeset.fields.len(), 8);
    assert_eq!(
        plan.field_directions.len(),
        plan.plan.changeset.fields.len()
    );
    for (direction, field) in plan
        .field_directions
        .iter()
        .zip(&plan.plan.changeset.fields)
    {
        assert_eq!(direction.module_id, field.module_id);
        assert_eq!(direction.project_id, field.project_id);
        assert_eq!(direction.path, field.path);
        if matches!(field.path.as_str(), "/confirm" | "/screen_reader_actions") {
            assert_eq!(
                direction.direction,
                subc_control::config::FieldDirection::Tightens
            );
        }
    }
    assert_eq!(plan.plan.changeset.apply_plan["level_plan"], "locked");
    // The settings matched Balanced before this plan.
    assert_eq!(
        plan.plan.changeset.apply_plan["level_before"],
        json!({"matches": "balanced", "nearest": null})
    );
    let get = json!({"op":"config.plan_get","digest":plan.digest});
    assert_eq!(
        call(&stamped, ctx, get, FrameType::Response).await["view"],
        reply["plans"][0]
    );
    samples.push((
        "plan-level-stamped.json".into(),
        json!({"request":locked(),"reply":sample_reply(reply, &rig)}),
    ));

    let (rig, mut unstamped) = fixture(true);
    let (tx, mut reviewed) = tokio::sync::mpsc::unbounded_channel();
    unstamped.config_review_test_seen = Some(tx);
    let reply = call(&unstamped, ctx, locked(), FrameType::Response).await;
    let plans = views(&reply);
    assert_eq!(plans.len(), 3);
    for (plan, (module, count)) in
        plans
            .iter()
            .zip([("daemon", 6), (MODULES[0], 1), (MODULES[1], 1)])
    {
        assert!(plan.unstamped);
        assert!(plan.refusals.is_empty());
        assert_eq!(plan.plan.changeset.apply_plan["level_plan"], "locked");
        assert_eq!(
            plan.plan.changeset.apply_plan["level_before"],
            json!({"matches": "balanced", "nearest": null})
        );
        assert_eq!(plan.plan.changeset.fields.len(), count);
        for field in &plan.plan.changeset.fields {
            assert_eq!(field.module_id, module);
            assert_eq!(field.apply, ApplyKind::Live);
            assert_eq!(field.old_source, Layer::Default);
            assert_eq!(field.new_source, Layer::User);
        }
        call(
            &unstamped,
            ctx,
            json!({"op":"config.apply","digest":plan.digest}),
            FrameType::Response,
        )
        .await;
    }
    for module in MODULES {
        assert_eq!(reviewed.try_recv().unwrap(), module);
    }
    assert!(reviewed.try_recv().is_err());
    assert_eq!(
        rig.owner.active_screen_reader_actions(),
        crate::daemon_config::ScreenReaderActions::CheckEachAction
    );
    samples.push((
        "plan-level-unstamped.json".into(),
        json!({"request":locked(),"reply":sample_reply(reply, &rig)}),
    ));

    let reply = call(&unstamped, ctx, read, FrameType::Response).await;
    assert_eq!(reply["matches"], "locked");
    assert_eq!(reply["nearest"], Value::Null);
    assert_eq!(reply["differs"], json!([]));
    let reply = call(&unstamped, ctx, locked(), FrameType::Response).await;
    assert_eq!(reply["plans"], json!([]));
    samples.push((
        "plan-level-empty.json".into(),
        json!({"request":locked(),"reply":reply}),
    ));
    samples.extend(all_level_samples(ctx).await);
    samples.extend(refused_level_samples(ctx).await);
    samples
}

async fn all_level_samples(ctx: &RouteCtx) -> Vec<(String, Value)> {
    let mut samples = Vec::new();
    for (name, level, stamped) in [
        ("plan-level-all-stamped.json", "locked", true),
        ("plan-level-all-only-written.json", "balanced", true),
        ("plan-level-all-unstamped.json", "locked", false),
    ] {
        let (rig, handler) = fixture_with_defaults(false, true);
        if stamped {
            rig.stamp();
        }
        let request = json!({"op":"config.plan_level_all","level":level});
        let reply = call(&handler, ctx, request.clone(), FrameType::Response).await;
        let plans = views(&reply);
        assert_eq!(plans.len(), if stamped { 1 } else { 3 });
        let mut changed = false;
        let mut saved_sync_default = false;
        for plan in &plans {
            assert!(plan.refusals.is_empty(), "{:?}", plan.refusals);
            assert_eq!(json!(plan.level_written), level);
            assert_eq!(plan.unstamped, !stamped);
            assert_eq!(plan.field_texts.len(), plan.plan.changeset.fields.len());
            for (field, text) in plan.plan.changeset.fields.iter().zip(&plan.field_texts) {
                assert_eq!(field.path, text.path);
                if field.old != field.new {
                    changed = true;
                } else {
                    assert_eq!(
                        (field.old_source, field.new_source),
                        (Layer::Default, Layer::User)
                    );
                    assert_eq!(text.to, "stays as it is, also after updates");
                    saved_sync_default |=
                        field.module_id == "sample-sync" && field.path == "/confirm";
                }
            }
        }
        assert!(saved_sync_default);
        assert_eq!(changed, level == "locked");
        samples.push((
            name.into(),
            json!({"request": request, "reply": sample_reply(reply, &rig)}),
        ));
    }
    samples
}

async fn refused_level_samples(ctx: &RouteCtx) -> [(String, Value); 2] {
    let (rig, handler) = fixture(false);
    rig.stamp();
    *handler.config_review_test_refuse.lock().unwrap() = [MODULES[0].to_owned()].into();
    let request = json!({"op":"config.plan_level_all","level":"locked"});
    let reply = call(&handler, ctx, request.clone(), FrameType::Response).await;
    let mut plans = views(&reply);
    assert_eq!(plans.len(), 2);
    let applicable = plans.remove(
        plans
            .iter()
            .position(|plan| plan.refusals.is_empty())
            .unwrap(),
    );
    let assert_refused = |view: &ConfigPlanView| {
        assert!(!view.unstamped);
        assert!(view.plan.changeset.fields.is_empty());
        assert_eq!(view.refusals.len(), 1);
        assert_eq!(view.refusals[0].module_id, MODULES[0]);
        assert_eq!(view.refusals[0].code, "module_review_refused");
    };
    assert_refused(&plans[0]);
    assert!(applicable
        .plan
        .changeset
        .fields
        .iter()
        .any(|field| field.module_id == MODULES[1] && field.old != field.new));
    let split = sample_reply(reply, &rig);

    rig.approve(&applicable);
    let status = call(
        &handler,
        ctx,
        json!({"op":"config.safety_levels"}),
        FrameType::Response,
    )
    .await;
    assert_eq!(status["nearest"], "locked");
    assert_eq!(
        status["differs"],
        json!([{"module_id":MODULES[0],"path":"/confirm"}])
    );

    let reply = call(&handler, ctx, request.clone(), FrameType::Response).await;
    let [refused]: [ConfigPlanView; 1] = views(&reply).try_into().unwrap();
    assert_refused(&refused);
    [
        (
            "plan-level-all-stamped-partial-refusal.json".into(),
            json!({"request":request,"reply":split}),
        ),
        (
            "plan-level-all-stamped-only-refusals.json".into(),
            json!({"request":request,"reply":sample_reply(reply, &rig)}),
        ),
    ]
}

#[tokio::test]
async fn config_plan_level_all_writes_a_matching_default_but_legacy_plan_level_does_not() {
    let (rig, handler) = fixture_with_defaults(false, true);
    let (ctx, _rx) = context();
    let legacy = call(&handler, &ctx, locked(), FrameType::Response).await;
    assert!(legacy["plans"]
        .as_array()
        .unwrap()
        .iter()
        .all(|plan| plan.get("level_written").is_none()));
    assert_eq!(views(&legacy).len(), 2);
    assert!(views(&legacy)
        .iter()
        .flat_map(|plan| &plan.plan.changeset.fields)
        .all(|field| field.module_id != "sample-sync"));

    let reply = call(
        &handler,
        &ctx,
        json!({"op":"config.plan_level_all","level":"locked"}),
        FrameType::Response,
    )
    .await;
    let plans = views(&reply);
    let saved = plans
        .iter()
        .find(|view| {
            view.plan
                .changeset
                .fields
                .iter()
                .any(|field| field.module_id == "sample-sync")
        })
        .expect("matching default must be written");
    let [field] = saved.plan.changeset.fields.as_slice() else {
        panic!("expected one saved default")
    };
    assert_eq!(field.old, field.new);
    assert_eq!(
        (field.old_source, field.new_source),
        (Layer::Default, Layer::User)
    );
    call(
        &handler,
        &ctx,
        json!({"op":"config.apply","digest":saved.digest}),
        FrameType::Response,
    )
    .await;
    let file = std::fs::read(rig.root.join("cortexkit/sample-sync.jsonc")).unwrap();
    assert_eq!(
        subc_config::parse_layer(&file).unwrap(),
        json!({"confirm":true})
    );
}

#[tokio::test]
async fn config_safety_asked_records_an_owner_only_marker_without_replacing_it() {
    let (rig, handler) = fixture(false);
    let (ctx, _rx) = context();
    let read = json!({"op":"config.safety_question"});
    let mark = json!({"op":"config.safety_asked"});
    let marker = rig.root.join("data/safety-level-asked");
    assert_eq!(
        call(&handler, &ctx, read.clone(), FrameType::Response).await["asked"],
        false
    );
    let expected = json!({"op":"config.safety_asked","asked":true});
    assert_eq!(
        call(&handler, &ctx, mark.clone(), FrameType::Response).await,
        expected
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    std::fs::write(&marker, "existing marker").unwrap();
    assert_eq!(
        call(&handler, &ctx, mark, FrameType::Response).await,
        expected
    );
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "existing marker");
    assert_eq!(
        call(&handler, &ctx, read, FrameType::Response).await["asked"],
        true
    );
}

#[tokio::test]
async fn config_plan_level_refuses_dirty_stamped_and_invalid_unstamped_files() {
    let (ctx, _rx) = context();
    let (rig, stamped) = fixture(false);
    rig.stamp();
    let path = rig.root.join("cortexkit/sample-reports.jsonc");
    let pending = br#"{"confirm":false}"#;
    std::fs::write(&path, pending).unwrap();
    let reply = call(&stamped, &ctx, locked(), FrameType::Response).await;
    let [applicable, refused]: [ConfigPlanView; 2] = views(&reply).try_into().unwrap();
    assert!(applicable.refusals.is_empty());
    assert!(applicable
        .plan
        .changeset
        .fields
        .iter()
        .any(|field| field.module_id == MODULES[1]));
    assert!(applicable
        .plan
        .changeset
        .fields
        .iter()
        .all(|field| field.module_id != MODULES[0]));
    assert!(refused.plan.changeset.fields.is_empty());
    assert_eq!(refused.refusals.len(), 1);
    assert_eq!(refused.refusals[0].module_id, MODULES[0]);
    assert_eq!(refused.refusals[0].code, "file_has_unapplied_edits");
    assert_eq!(std::fs::read(path).unwrap(), pending);

    let (rig, unstamped) = fixture(true);
    let path = rig.root.join("cortexkit/sample-sync.jsonc");
    std::fs::write(&path, b"{").unwrap();
    let reply = call(&unstamped, &ctx, locked(), FrameType::Response).await;
    let [daemon, reports, sync]: [ConfigPlanView; 3] = views(&reply).try_into().unwrap();
    assert!(daemon.refusals.is_empty() && reports.refusals.is_empty());
    assert_eq!(sync.refusals.len(), 1);
    assert_eq!(sync.refusals[0].module_id, MODULES[1]);
    assert_eq!(sync.refusals[0].code, "value_invalid");
    let reply = call(
        &unstamped,
        &ctx,
        json!({"op":"config.apply","digest":sync.digest}),
        FrameType::Error,
    )
    .await;
    assert_eq!(reply["code"], "plan_refused");
    assert_eq!(std::fs::read(path).unwrap(), b"{");
}

#[tokio::test]
async fn config_plan_level_review_failure_does_not_register_any_plan() {
    let (ctx, _rx) = context();
    let (_rig, mut handler) = fixture(true);
    let reply = call(&handler, &ctx, locked(), FrameType::Response).await;
    let plans = views(&reply);
    for plan in &plans {
        call(
            &handler,
            &ctx,
            json!({"op":"config.plan_discard","digest":plan.digest}),
            FrameType::Response,
        )
        .await;
    }
    handler.config_review_test_replies.remove(MODULES[1]);
    let reply = call(&handler, &ctx, locked(), FrameType::Error).await;
    assert_eq!(reply["code"], "module_review_unavailable");
    for plan in plans {
        let reply = call(
            &handler,
            &ctx,
            json!({"op":"config.plan_get","digest":plan.digest}),
            FrameType::Error,
        )
        .await;
        assert_eq!(reply["code"], "unknown_plan");
    }
}

#[cfg(all(target_os = "linux", not(feature = "dev-desktop-approval")))]
#[tokio::test]
async fn config_plan_level_desktop_review_identifies_the_stamped_view() {
    let (ctx, _rx) = context();
    let (rig, handler) = fixture(false);
    handler.record_config_desktop_for_test(ctx.connection_id, true);
    for stamped in [false, true] {
        if stamped {
            rig.stamp();
        }
        // Only the daemon has a Careful mark. A one-file unstamped reply
        // still needs no desktop receipt.
        for op in ["config.plan_level", "config.plan_level_all"] {
            let frame = request(json!({"op":op,"level":"careful"}));
            assert!(handler.config_desktop_review_request(&frame));
            let replies = Box::pin(handler.handle_control_frame(&ctx, frame))
                .await
                .unwrap();
            assert_eq!(replies.len(), 1);
            assert_eq!(replies[0].header.ty, FrameType::Response);
            let [view]: [ConfigPlanView; 1] =
                views(&serde_json::from_slice(&replies[0].body).unwrap())
                    .try_into()
                    .unwrap();
            assert_eq!(
                handler
                    .config_desktop_review_response(ctx.connection_id, &replies[0])
                    .await,
                stamped.then_some(view)
            );
        }
    }

    *handler.config_review_test_refuse.lock().unwrap() = [MODULES[0].to_owned()].into();
    for op in ["config.plan_level", "config.plan_level_all"] {
        let frame = request(json!({"op":op,"level":"locked"}));
        let replies = Box::pin(handler.handle_control_frame(&ctx, frame))
            .await
            .unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].header.ty, FrameType::Response);
        let [applicable, refused]: [ConfigPlanView; 2] =
            views(&serde_json::from_slice(&replies[0].body).unwrap())
                .try_into()
                .unwrap();
        assert!(applicable.refusals.is_empty());
        assert_eq!(refused.refusals[0].code, "module_review_refused");
        assert_eq!(
            handler
                .config_desktop_review_response(ctx.connection_id, &replies[0])
                .await,
            Some(applicable)
        );
    }
}

/// What `ck safety set` needs in a terminal, where nobody sees the review.
#[tokio::test]
async fn config_plan_level_of_several_modules_fits_one_question() {
    let (ctx, _rx) = context();
    let (rig, handler) = fixture(false);
    rig.stamp();
    let reply = call(&handler, &ctx, locked(), FrameType::Response).await;
    let [plan]: [ConfigPlanView; 1] = views(&reply).try_into().unwrap();
    let fields = &plan.plan.changeset.fields;
    for module in MODULES {
        assert!(fields.iter().any(|field| field.module_id == module));
    }

    let mut facts = handler.config_approval_facts(&ctx).await;
    facts.desktop_app = false;
    facts.attested_operator_app = false;
    facts.phone = None;
    facts.os_prompt_available = true;
    let challenge = rig
        .owner
        .begin_settings_apply_for_request(
            &plan.digest,
            &facts,
            &crate::config_gate::runtime::ApprovalRequest::for_attempt(0),
            rig.owner.next_settings_request_order(),
            crate::config_gate::ApplyPresence::Local,
        )
        .unwrap();
    let crate::config_gate::ApplyChallenge::Interactive(challenge) = challenge else {
        panic!("a person has to answer")
    };
    let question = challenge.question().unwrap();
    let text = format!(
        "Change the safety level from Balanced to Locked. {} settings change.",
        fields.len()
    );
    assert!(question.shown.starts_with(&text), "{}", question.shown);
    assert_eq!(
        question.record,
        format!("{text} — requested by an unidentified local process")
    );
    let words = rig
        .owner
        .approval_words(challenge.attempt(), facts.connection, &question)
        .unwrap()
        .phrase
        .unwrap();
    assert_eq!(words.code, "ask_change_level");
    assert_eq!(
        words.values["from"],
        cortexkit_causes::Value::choice("balanced")
    );
    assert_eq!(
        words.values["to"],
        cortexkit_causes::Value::choice("locked")
    );
    assert_eq!(
        words.values["count"],
        cortexkit_causes::Value::count(fields.len() as u64)
    );
}

/// Counts the questions about settings and declines each.
#[cfg(all(target_os = "linux", not(feature = "dev-desktop-approval")))]
#[derive(Default)]
struct Declines(std::sync::atomic::AtomicUsize);

#[cfg(all(target_os = "linux", not(feature = "dev-desktop-approval")))]
impl crate::operator_confirm::OperatorProvider for Declines {
    fn config_gate_ready(&self) -> bool {
        true
    }

    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn crate::operator_confirm::OperatorWithdraw>) + Send>,
    ) -> crate::operator_confirm::ProviderResult {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        crate::operator_confirm::ProviderResult::Declined
    }
}

/// A released Alfonso that the service opened applies stricter settings without
/// a question, as on macOS and Windows. For anybody else, a test build included,
/// a person has to confirm the question that names every changed setting.
#[cfg(all(target_os = "linux", not(feature = "dev-desktop-approval")))]
#[tokio::test]
async fn config_apply_takes_a_tightening_only_from_a_released_alfonso_on_linux() {
    use crate::app_open::tests::linux_app::{Build, LinuxApp};

    for case in ["release", "test build", "ended", "other program"] {
        let (rig, mut handler) = fixture(false);
        rig.stamp();
        rig.owner.set_os_prompt_policy_for_tests();
        let build = if case == "test build" {
            Build::Test
        } else {
            Build::Release
        };
        let owner = crate::SupervisorHandle::new();
        let supervisor = crate::supervise::Supervisor::new_for_test(
            handler.registry.clone(),
            Default::default(),
        )
        .with_handle(owner.clone());
        handler = handler.with_supervisor(owner).with_supervisor_rescan(
            supervisor,
            rig.root.join("subc.jsonc"),
            None,
        );
        let app = LinuxApp::open(&mut handler, build).await;
        let (ctx, _rx) = context();
        let mut _program = None;
        if case == "other program" {
            _program = Some(app.connect_other_program(&handler, ctx.connection_id).await);
        } else {
            app.connect(&handler, ctx.connection_id);
        }
        let provider = Arc::new(Declines::default());
        handler
            .forwarding()
            .operator_confirms()
            .configure(provider.clone(), Default::default());
        // This level changes only settings of the service, all to stricter ones.
        let careful = json!({"op":"config.plan_level","level":"careful"});
        let reply = call(&handler, &ctx, careful, FrameType::Response).await;
        let plan = views(&reply).remove(0);
        assert!(plan.tightening_only, "{plan:?}");
        handler
            .config_desktop_review_delivered(ctx.connection_id, plan.clone())
            .await;
        if case == "ended" {
            app.end(&handler).await;
        }

        let trusted = case == "release";
        let facts = handler.config_approval_facts(&ctx).await;
        assert_eq!(facts.attested_operator_app, trusted, "{case}");
        let status = json!({"op":"config.status"});
        let status = call(&handler, &ctx, status, FrameType::Response).await;
        let missing = &status["status"]["missing_approval_surfaces"];
        let missing = missing.as_array().unwrap();
        let desktop = json!("desktop (required for stamp)");
        assert_eq!(!missing.contains(&desktop), trusted, "{case}");

        let apply = request(json!({"op":"config.apply", "digest":plan.digest}));
        let replies = Box::pin(handler.handle_control_frame(&ctx, apply))
            .await
            .unwrap();
        let reply: Value = serde_json::from_slice(&replies[0].body).unwrap();
        let refused = (!trusted).then(|| json!("approval_declined"));
        assert_eq!(reply.get("code"), refused.as_ref(), "{case}: {reply}");
        let asked = provider.0.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(asked, usize::from(!trusted), "{case}: {reply}");
    }
}

const LOWERING_ASKS: &str =
    "You can change the level later in Settings. Lowering it asks you to verify it's you.";
const ANY_PROGRAM: &str = "You can change the level later in Settings. Without settings protection, any program of yours can change it, too.";

/// The texts of the levels, and the lines about changing settings.
async fn level_texts(handler: &ControlHandler) -> (Value, Vec<String>) {
    let (ctx, _rx) = context();
    let question = json!({"op":"config.safety_question"});
    let question = call(handler, &ctx, question, FrameType::Response).await;
    let levels = json!({"op":"config.safety_levels"});
    let levels = call(handler, &ctx, levels, FrameType::Response).await;
    let entries = levels["entries"].as_array().unwrap();
    let changes = entries
        .iter()
        .find(|entry| entry["path"] == "/settings_changes")
        .unwrap();
    let lines = ["open", "balanced", "careful", "locked"].map(|level| {
        changes["levels"][level]["line"]
            .as_str()
            .unwrap()
            .to_owned()
    });
    (question["texts"].clone(), lines.into())
}

#[tokio::test]
async fn level_texts_promise_a_question_with_settings_protection() {
    let (rig, handler) = fixture(false);
    rig.stamp();
    let (texts, lines) = level_texts(&handler).await;
    for level in ["balanced", "careful", "locked"] {
        assert_eq!(texts[level]["nutshell"][4], LOWERING_ASKS, "{level}");
    }
    assert_eq!(
        texts["careful"]["nutshell"][2],
        "Every settings change and every new project folder asks you."
    );
    assert_eq!(
        lines,
        [
            "Settings changes apply without asking",
            "A settings change that loosens a rule asks you",
            "Every settings change asks you",
            "Every settings change asks you",
        ]
    );
}

#[tokio::test]
async fn level_texts_promise_no_question_without_settings_protection() {
    let (_rig, handler) = fixture(false);
    let (texts, lines) = level_texts(&handler).await;
    for level in ["balanced", "careful", "locked"] {
        assert_eq!(texts[level]["nutshell"][4], ANY_PROGRAM, "{level}");
    }
    let all = texts.to_string();
    for promise in ["ettings change", "Anything that widens", "every change"] {
        let allowed = usize::from(promise == "ettings change");
        // Open's own line says that settings changes apply at once.
        assert_eq!(all.matches(promise).count(), allowed, "{promise}: {all}");
    }
    assert_eq!(
        lines,
        [
            "Settings changes apply without asking",
            "With settings protection on, a settings change that loosens a rule asks you",
            "With settings protection on, every settings change asks you",
            "With settings protection on, every settings change asks you",
        ]
    );
}
