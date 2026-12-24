//! The words for changed settings as the real operations return them.

use super::super::*;
use crate::config_gate::{
    capture::{ConfigCapturer, OfflineProjectRegistry},
    runtime::RuntimeOwner,
};
use serde_json::{json, Value};
use subc_protocol::config::ConfigDeclareRequest;

struct Fixture {
    handler: ControlHandler,
    ctx: RouteCtx,
    _root: cortexkit_test_support::ScratchDir,
}

fn fixture(document: &[u8], properties: Value) -> Fixture {
    let root = cortexkit_test_support::ScratchDir::new("config-plan-texts");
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
        "texts-daemon".into(),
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
    owner
        .declare(
            ConnectionId::new(10),
            "demo",
            ConfigDeclareRequest::new(
                json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object", "unevaluatedProperties": false,
                    "x-ck-layers": ["user"], "x-ck-apply": "live",
                    "properties": properties
                }),
                root.join("cortexkit/demo.jsonc").to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    let handler =
        ControlHandler::new(Arc::new(Registry::default())).with_config_runtime(Arc::new(owner));
    handler.observed_peers.lock().unwrap().insert(
        ConnectionId::new(11),
        subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid()),
    );
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    Fixture {
        handler,
        ctx: RouteCtx {
            connection_id: ConnectionId::new(11),
            egress: crate::FrameSink::new(tx),
        },
        _root: root,
    }
}

impl Fixture {
    async fn call(&self, body: Value) -> Value {
        let request = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            1,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        // The handler's future is large, and a test thread's stack is small.
        let replies = Box::pin(self.handler.handle_control_frame(&self.ctx, request))
            .await
            .unwrap();
        let reply: Value = serde_json::from_slice(&replies[0].body).unwrap();
        assert_eq!(replies[0].header.ty, FrameType::Response, "{reply}");
        reply
    }

    fn register(&self, display_name: Option<&str>) {
        self.handler
            .registry
            .register_with_control_ops(
                subc_protocol::manifest::ModuleManifest::builder("demo", "0.1.0")
                    .display_name(display_name.map(str::to_owned))
                    .unwrap()
                    .build(),
                subc_protocol::PROTOCOL_VERSION,
                ConnectionId::new(10),
                vec![],
            )
            .unwrap();
    }

    async fn plan(&self, edits: &[(&str, Value)]) -> Value {
        let edits: Vec<_> = edits
            .iter()
            .map(|(path, value)| json!({"module_id":"demo","layer":"user","path":path,"set":value}))
            .collect();
        self.call(json!({"op":"config.plan","base_generations":{"demo":0},"edits":edits}))
            .await["view"]
            .clone()
    }
}

fn wait_and_limit() -> Value {
    json!({
        "wait": {"type":"integer","title":"Waiting time","description":"Wait","default":30,
            "x-ck-kind":"duration","x-ck-unit":"min"},
        "limit": {"type":"integer","description":"Limit","default":5,"x-ck-bound":"lower_only"}
    })
}

#[tokio::test]
async fn plan_texts_come_with_plan_and_plan_get_in_the_order_of_the_fields() {
    let fixture = fixture(b"{}", wait_and_limit());
    fixture.register(Some("Example Tools"));
    let view = fixture
        .plan(&[("/wait", json!(135)), ("/limit", json!(6))])
        .await;
    assert_eq!(
        view["field_texts"],
        json!([
            {"module_id":"demo","path":"/limit","module_name":"Example Tools",
                "title":"limit","from":"5","to":"6"},
            {"module_id":"demo","path":"/wait","module_name":"Example Tools",
                "title":"Waiting time","from":"30 min","to":"2 h 15 min"}
        ])
    );
    // The words stand beside the plan, so the digest doesn't cover them.
    let digest = subc_config::digest(subc_config::PURPOSE_PLAN, &view["plan"]).unwrap();
    assert_eq!(view["digest"], json!(digest));
    let get = fixture
        .call(json!({"op":"config.plan_get","digest":digest}))
        .await;
    assert_eq!(get["view"], view);
}

#[tokio::test]
async fn plan_texts_with_other_names_keep_the_digest() {
    let mut digests = Vec::new();
    let mut names = Vec::new();
    for name in [None, Some("Example Tools")] {
        let fixture = fixture(b"{}", wait_and_limit());
        fixture.register(name);
        let view = fixture.plan(&[("/limit", json!(6))]).await;
        names.push(view["field_texts"][0]["module_name"].clone());
        // The rest of the plan names this fixture's own folder and files.
        digests.push(
            subc_config::digest(
                subc_config::PURPOSE_VALUE,
                &view["plan"]["changeset"]["fields"],
            )
            .unwrap(),
        );
        assert!(!view["plan"].to_string().contains("Example Tools"));
    }
    assert_eq!(names, [json!("demo"), json!("Example Tools")]);
    assert_eq!(digests[0], digests[1]);
}

#[tokio::test]
async fn plan_texts_come_with_a_level_plan_and_name_the_service() {
    let fixture = fixture(b"{}", wait_and_limit());
    let reply = fixture
        .call(json!({"op":"config.plan_level","level":"locked"}))
        .await;
    let view = &reply["plans"][0];
    let fields = view["plan"]["changeset"]["fields"].as_array().unwrap();
    let texts = view["field_texts"].as_array().unwrap();
    assert!(!fields.is_empty());
    assert_eq!(texts.len(), fields.len());
    let row = texts
        .iter()
        .find(|row| row["path"] == "/settings_changes")
        .unwrap();
    assert_eq!(
        *row,
        json!({"module_id":"daemon","path":"/settings_changes",
            "module_name":"CortexKit service","title":"Settings changes",
            "from":"Ask when a change loosens a rule","to":"Always ask"})
    );
}
