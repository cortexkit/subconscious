//! Plans on an unstamped install with project settings on, as the live daemon
//! runs: the module is not asked to review, yet the plan must list every
//! changed field, and a schema refusal must name the rule it failed.

use super::*;
use crate::config_gate::{
    capture::{ConfigCapturer, OfflineProjectRegistry},
    runtime::RuntimeOwner,
    GateError,
};
use subc_control::config::ConfigPlanView;
use subc_protocol::config::ConfigDeclareRequest;

struct Fixture {
    handler: ControlHandler,
    ctx: RouteCtx,
    root: cortexkit_test_support::ScratchDir,
}

fn fixture(document: &[u8]) -> Fixture {
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object", "unevaluatedProperties": false,
        "x-ck-layers": ["user"], "x-ck-apply": "live",
        "properties": {
            "min_chars": {"type": "integer", "description": "Minimum characters", "default": 250},
            "rules": {
                "type": "object", "description": "Rules by name",
                "unevaluatedProperties": false,
                "patternProperties": {"^.+$": {
                    "type": "object", "unevaluatedProperties": false,
                    "properties": {
                        "hosts": {
                            "type": "array", "description": "Hosts in priority order",
                            "x-ck-required": false,
                            "items": {
                                "type": "string", "description": "Host name",
                                "x-ck-required": false
                            }
                        }
                    }
                }}
            },
            "threshold": {
                "type": "object", "description": "Threshold per model",
                "unevaluatedProperties": false,
                "patternProperties": {"^.+$": {
                    "type": "integer", "description": "Threshold percentage",
                    "default": 50, "minimum": 20, "maximum": 90
                }}
            }
        }
    });
    fixture_with_schema(document, schema).unwrap()
}

fn fixture_with_schema(document: &[u8], schema: Value) -> Result<Fixture, GateError> {
    let root = cortexkit_test_support::ScratchDir::new("config-plan-fields");
    std::fs::create_dir_all(root.join("store")).unwrap();
    std::fs::create_dir_all(root.join("cortexkit")).unwrap();
    std::fs::write(root.join("program"), b"example program").unwrap();
    std::fs::write(root.join("cortexkit/demo.jsonc"), document).unwrap();
    std::fs::write(
        root.join("subc.jsonc"),
        serde_json::to_vec(&json!({"version":1,"modules":{"demo":{"program":root.join("program"),"registration_channel":true}}})).unwrap(),
    )
    .unwrap();
    let owner = RuntimeOwner::new(
        "fields-daemon".into(),
        crate::config_store::ConfigStore::open_digest_only_for_tests(
            crate::config_store::StoreRoot::from_service_definition(root.join("store")).unwrap(),
        ),
        ConfigCapturer {
            fleet: Default::default(),
            daemon_path: root.join("subc.jsonc"),
            config_home: root.to_path_buf(),
            projects: Arc::new(OfflineProjectRegistry),
        },
    )
    .enable_project_settings();
    owner.declare(
        ConnectionId::new(10),
        "demo",
        ConfigDeclareRequest::new(
            schema,
            root.join("cortexkit/demo.jsonc").to_string_lossy(),
            vec![],
        ),
        true,
    )?;
    // No review reply is configured: a plan that asked the module to review
    // would fail, so a passing plan proves the review was skipped.
    let handler =
        ControlHandler::new(Arc::new(Registry::default())).with_config_runtime(Arc::new(owner));
    handler.observed_peers.lock().unwrap().insert(
        ConnectionId::new(11),
        subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid()),
    );
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    Ok(Fixture {
        handler,
        ctx: RouteCtx {
            connection_id: ConnectionId::new(11),
            egress: crate::FrameSink::new(tx),
        },
        root,
    })
}

async fn plan(fixture: &Fixture, path: &str, action: Value) -> ConfigPlanView {
    let mut edit = json!({"module_id":"demo","layer":"user","path":path});
    edit.as_object_mut()
        .unwrap()
        .extend(action.as_object().unwrap().clone());
    let replies = fixture
        .handler
        .handle_control_frame(
            &fixture.ctx,
            frame(json!({"op":"config.plan","base_generations":{"demo":0},"edits":[edit]})),
        )
        .await
        .unwrap();
    let reply: Value = serde_json::from_slice(&replies[0].body).unwrap();
    assert_eq!(replies[0].header.ty, FrameType::Response, "{reply}");
    let view: ConfigPlanView = serde_json::from_value(reply["view"].clone()).unwrap();
    let discarded = fixture
        .handler
        .handle_control_frame(
            &fixture.ctx,
            frame(json!({"op":"config.plan_discard","digest":view.digest})),
        )
        .await
        .unwrap();
    assert_eq!(discarded[0].header.ty, FrameType::Response);
    view
}

/// The one changed field's path, old value and new value.
fn only_field(view: &ConfigPlanView) -> (String, Value, Value) {
    assert!(view.refusals.is_empty(), "{:?}", view.refusals);
    let fields = &view.plan.changeset.fields;
    assert_eq!(fields.len(), 1, "{fields:?}");
    let value = |recorded: &subc_config::RecordedValue| match recorded {
        subc_config::RecordedValue::Value { value } => value.clone(),
        other => panic!("unexpected redaction {other:?}"),
    };
    (
        fields[0].path.clone(),
        value(&fields[0].old),
        value(&fields[0].new),
    )
}

#[tokio::test]
async fn config_plan_unstamped_number_edit_lists_its_field_with_old_and_new() {
    let fixture = fixture(b"{\"min_chars\":250}\n");
    let view = plan(&fixture, "/min_chars", json!({"set":777})).await;
    assert_eq!(
        only_field(&view),
        ("/min_chars".into(), json!(250), json!(777))
    );
    let field = &view.plan.changeset.fields[0];
    assert_eq!(field.module_id, "demo");
    assert_eq!(field.old_source, subc_config::Layer::User);
    assert_eq!(field.new_source, subc_config::Layer::User);
    assert_eq!(field.apply, subc_config::ApplyKind::Live);
}

#[tokio::test]
async fn config_module_caller_applies_at_once_while_approval_is_off() {
    let fixture = fixture(b"{\"min_chars\":250}\n");
    fixture
        .handler
        .config_runtime
        .as_ref()
        .unwrap()
        .set_caller_is_a_modules_for_tests(true);
    let call = |body: Value| {
        let fixture = &fixture;
        async move {
            let replies = fixture
                .handler
                .handle_control_frame(&fixture.ctx, frame(body))
                .await
                .unwrap();
            let reply: Value = serde_json::from_slice(&replies[0].body).unwrap();
            assert_eq!(replies[0].header.ty, FrameType::Response, "{reply}");
            reply
        }
    };
    let planned = call(
        json!({"op":"config.plan","base_generations":{"demo":0},"edits":[
            {"module_id":"demo","layer":"user","path":"/min_chars","set":777}
        ]}),
    )
    .await;
    let applied = call(json!({"op":"config.apply","digest":planned["view"]["digest"]})).await;
    assert_eq!(
        applied,
        json!({"op":"config.apply","generation":0,"restart_required":false})
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("cortexkit/demo.jsonc")).unwrap(),
        "{\"min_chars\":777}\n"
    );
}

#[tokio::test]
async fn optional_panel_member_defaults_are_shown_and_restored_by_remove() {
    let panel_ref = json!({
        "$ref":"#/$defs/PanelPolicy", "x-ck-required":false, "x-ck-layers":["user"]
    });
    let mut schema = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object", "unevaluatedProperties":false,
        "x-ck-layers":["user"], "x-ck-apply":"live",
        "properties":{"panels":{
            "$ref":"#/$defs/PanelPolicies", "default":{}, "x-ck-layers":["user"], "x-ck-apply":"live"
        }},
        "$defs":{
            "PanelPolicies":{"type":"object", "additionalProperties":false, "properties":{
                "audit":panel_ref, "design_review":panel_ref
            }},
            "PanelPolicy":{"type":"object", "additionalProperties":false, "properties":{
                "by":{"type":"string", "description":"Ranking", "enum":["iq","eq","cost"], "x-ck-required":true},
                "count":{"type":"integer", "description":"Number of results", "x-ck-required":true},
                "extra":{"type":"integer", "description":"Extra results", "default":0, "minimum":0, "maximum":7},
                "extra_by":{"type":"string", "description":"Ranking for extras", "enum":["random","iq","eq","cost"], "x-ck-required":false}
            }}
        }
    });
    let document = br#"{"panels":{"audit":{"by":"iq","count":2}}}"#;
    let error = fixture_with_schema(document, schema.clone())
        .err()
        .expect("additionalProperties alone does not close a managed object");
    assert_eq!(error.code, "schema_invalid");
    assert!(error.detail.contains("/panels"), "{}", error.detail);
    for def in ["PanelPolicies", "PanelPolicy"] {
        schema["$defs"][def]["unevaluatedProperties"] = json!(false);
    }
    let fixture = fixture_with_schema(document, schema).unwrap();

    let show = async |through_default| {
        let mut body = json!({"op":"config.show","module_id":"demo"});
        if through_default {
            body["through"] = json!("default");
        }
        let frames = fixture
            .handler
            .handle_control_frame(&fixture.ctx, frame(body))
            .await
            .unwrap();
        assert_eq!(frames.len(), 1);
        let reply: Value = serde_json::from_slice(&frames[0].body).unwrap();
        assert_eq!(frames[0].header.ty, FrameType::Response, "{reply}");
        assert_eq!(reply["stamped"], false);
        reply
    };
    let defaults = show(true).await;
    assert_eq!(defaults["effective"], json!({"panels":{}}));
    let effective = show(false).await;
    assert_eq!(
        effective["effective"],
        json!({"panels":{"audit":{"by":"iq","count":2,"extra":0}}})
    );
    assert_eq!(
        effective["sources"],
        json!({
            "/panels/audit/by":"user", "/panels/audit/count":"user", "/panels/audit/extra":"default"
        })
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let watch_ctx = RouteCtx {
        connection_id: fixture.ctx.connection_id,
        egress: crate::FrameSink::new(tx),
    };
    let watch = frame(json!({"op":"config.watch","modules":["demo"]}));
    assert!(fixture
        .handler
        .handle_control_frame(&watch_ctx, watch)
        .await
        .unwrap()
        .is_empty());
    let watch_frame = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(watch_frame.header.ty, FrameType::StreamData);
    let resync: Value = serde_json::from_slice(&watch_frame.body).unwrap();
    assert_eq!(resync["event"], "resync");
    let row = &resync["modules"][0];
    assert_eq!(row["module_id"], "demo");
    assert_eq!(row["status"], "adopted");
    assert!(row.get("file_error").is_none());
    assert!(row.get("effective").is_none());
    assert!(row.get("sources").is_none());
    assert!(fixture
        .handler
        .cancel_config_settings_subscription(watch_ctx.connection_id, 91));

    std::fs::write(
        fixture.root.join("cortexkit/demo.jsonc"),
        br#"{"panels":{"audit":{"by":"iq","count":2,"extra":3}}}"#,
    )
    .unwrap();
    let overridden = show(false).await;
    let path = "/panels/audit/extra";
    assert_eq!(overridden["effective"].pointer(path), Some(&json!(3)));
    assert_eq!(overridden["sources"][path], "user");
    let view = plan(&fixture, path, json!({"remove":true})).await;
    assert_eq!(only_field(&view), (path.into(), json!(3), json!(0)));
    assert_eq!(
        view.plan.changeset.fields[0].old_source,
        subc_config::Layer::User
    );
    assert_eq!(
        view.plan.changeset.fields[0].new_source,
        subc_config::Layer::Default
    );
}

#[tokio::test]
async fn config_plan_unstamped_map_entry_change_add_and_remove_list_their_field() {
    let fixture = fixture(b"{\"threshold\":{\"model-a\":50,\"model-b\":60}}\n");
    assert_eq!(
        only_field(&plan(&fixture, "/threshold/model-a", json!({"set":70})).await),
        ("/threshold/model-a".into(), json!(50), json!(70))
    );
    assert_eq!(
        only_field(&plan(&fixture, "/threshold/model-c", json!({"set":40})).await),
        ("/threshold/model-c".into(), Value::Null, json!(40))
    );
    assert_eq!(
        only_field(&plan(&fixture, "/threshold/model-b", json!({"remove":true})).await),
        ("/threshold/model-b".into(), json!(60), Value::Null)
    );
}

#[tokio::test]
async fn config_plan_value_above_maximum_names_the_bound() {
    let fixture = fixture(b"{\"threshold\":{\"model-a\":50}}\n");
    let view = plan(&fixture, "/threshold/model-a", json!({"set":95})).await;
    assert_eq!(view.refusals.len(), 1);
    assert_eq!(view.refusals[0].code, "value_invalid");
    assert_eq!(view.refusals[0].path, "/threshold/model-a");
    assert_eq!(view.refusals[0].message, "must be at most 90");
}

fn assert_fields(view: &ConfigPlanView, expected: Value) {
    assert!(view.refusals.is_empty(), "{:?}", view.refusals);
    assert_eq!(
        serde_json::to_value(&view.plan.changeset.fields).unwrap(),
        expected
    );
}

#[tokio::test]
async fn config_plan_nested_array_reorder_reports_whole_array_at_escaped_path() {
    let fixture = fixture(br#"{"rules":{"a/b~c":{"hosts":["x","y"]}}}"#);
    let view = plan(&fixture, "/rules/a~1b~0c/hosts", json!({"set":["y","x"]})).await;
    assert_fields(
        &view,
        json!([{
            "module_id": "demo", "project_id": null, "path": "/rules/a~1b~0c/hosts",
            "old": {"kind":"value","value":["x","y"]}, "old_source": "user",
            "new": {"kind":"value","value":["y","x"]}, "new_source": "user",
            "apply": "live", "reasons": []
        }]),
    );
}

#[tokio::test]
async fn config_plan_populating_empty_object_reports_section_and_new_leaf() {
    let fixture = fixture(br#"{"rules":{"k":{}}}"#);
    let view = plan(&fixture, "/rules/k/hosts", json!({"set":["x"]})).await;
    // The old empty section contributes its path, but the new object still
    // exists at that pointer. Only the new child was absent before the edit.
    assert_fields(
        &view,
        json!([{
            "module_id": "demo", "project_id": null, "path": "/rules/k",
            "old": {"kind":"value","value":{}}, "old_source": "default",
            "new": {"kind":"value","value":{"hosts":["x"]}}, "new_source": "user",
            "apply": "live", "reasons": []
        }, {
            "module_id": "demo", "project_id": null, "path": "/rules/k/hosts",
            "old": {"kind":"value","value":null}, "old_source": "default",
            "new": {"kind":"value","value":["x"]}, "new_source": "user",
            "apply": "live", "reasons": []
        }]),
    );
}

#[tokio::test]
async fn config_plan_explicit_default_value_reports_source_only_change() {
    let fixture = fixture(br#"{}"#);
    let view = plan(&fixture, "/min_chars", json!({"set":250})).await;
    assert_fields(
        &view,
        json!([{
            "module_id": "demo", "project_id": null, "path": "/min_chars",
            "old": {"kind":"value","value":250}, "old_source": "default",
            "new": {"kind":"value","value":250}, "new_source": "user",
            "apply": "live", "reasons": []
        }]),
    );
}
