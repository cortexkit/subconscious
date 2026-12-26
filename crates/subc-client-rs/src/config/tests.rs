use super::*;
use crate::{HandlerOutcome, ModuleStopHandle, RequestCtx, ServeOptions};
use async_trait::async_trait;
use serde_json::{json, Value};
use subc_protocol::{
    manifest::ModuleManifest, ModuleHelloAckBody, ModuleHelloBody, PROTOCOL_VERSION,
};
use subc_transport::{read_frame, write_frame};
use tokio::{
    io::DuplexStream,
    sync::mpsc,
    task::JoinHandle,
    time::{timeout, Duration},
};

#[derive(Debug)]
enum Seen {
    Applied(ConfigView),
    State(ConfigState),
    ProjectState(String, ConfigState),
    Files,
    Error(String),
    ProjectError(String, ConfigError),
    Draining,
}
struct Sample {
    seen: mpsc::UnboundedSender<Seen>,
    blocked: Option<Arc<Notify>>,
}
#[async_trait]
impl ModuleHandler for Sample {
    async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }
    fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        Some(ConfigDeclareRequest::new(
            json!({"type":"object"}),
            "/isolated/sample.json",
            vec![],
        ))
    }
    async fn config_apply(&self, view: ConfigView) -> Result<(), Vec<String>> {
        self.seen.send(Seen::Applied(view.clone())).unwrap();
        if let Some(blocked) = &self.blocked {
            blocked.notified().await;
        }
        match view.effective["value"].as_i64() {
            Some(-1) => Err(vec!["negative value".into()]),
            Some(-2) => Err(vec!["recovery refused".into()]),
            _ => Ok(()),
        }
    }
    async fn config_review(&self, _: ConfigReviewRequest) -> ConfigReviewReply {
        serde_json::from_str(include_str!(
            "../../../subc-protocol/tests/golden/config_gate/config_review_reply.json"
        ))
        .unwrap()
    }
    async fn config_files(&self) {
        self.seen.send(Seen::Files).unwrap();
    }
    async fn on_config_state(&self, state: ConfigState) {
        self.seen.send(Seen::State(state)).unwrap();
    }
    async fn on_config_error(&self, error: ConfigError) {
        self.seen.send(Seen::Error(error.to_string())).unwrap();
    }
    async fn on_draining(&self, _: crate::RouteCloseReason, _: std::time::SystemTime) {
        self.seen.send(Seen::Draining).unwrap();
    }
}

/// The daemon has checked the settings against the schema before it asks, so a module
/// that only declares its settings has nothing to refuse. A refusal here would keep
/// settings protection off on every computer with such a module.
#[tokio::test]
async fn the_default_review_refuses_nothing() {
    struct OnlyDeclares;
    #[async_trait]
    impl ModuleHandler for OnlyDeclares {
        async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
            HandlerOutcome::Response(body)
        }
    }
    let request = serde_json::from_str(include_str!(
        "../../../subc-protocol/tests/golden/config_gate/config_review_request.json"
    ))
    .unwrap();
    let reply = OnlyDeclares.config_review(request).await;
    assert_eq!(reply, ConfigReviewReply::new(vec![], vec![]));
}

struct ProjectErrors(Sample);

#[async_trait]
impl ModuleHandler for ProjectErrors {
    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        self.0.handle(ctx, body).await
    }
    fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        self.0.config_declaration()
    }
    async fn config_apply(&self, view: ConfigView) -> Result<(), Vec<String>> {
        self.0.config_apply(view).await
    }
    async fn on_config_state(&self, state: ConfigState) {
        self.0.on_config_state(state).await;
    }
    async fn on_project_config_state(&self, project_id: String, state: ConfigState) {
        self.0
            .seen
            .send(Seen::ProjectState(project_id, state))
            .unwrap();
    }
    async fn on_config_error(&self, error: ConfigError) {
        self.0.on_config_error(error).await;
    }
    async fn on_project_config_error(&self, project_id: String, error: ConfigError) {
        self.0
            .seen
            .send(Seen::ProjectError(project_id, error))
            .unwrap();
    }
}

struct Rig {
    handle: ModuleHandle,
    wire: DuplexStream,
    task: JoinHandle<Result<(), crate::SubcModuleError>>,
    stop: ModuleStopHandle,
}
impl Rig {
    async fn new<H: ModuleHandler>(handler: H, gate: bool) -> (Self, Frame) {
        let (module, mut wire) = tokio::io::duplex(65536);
        let stop = ModuleStopHandle::new();
        let options = ServeOptions::default().with_stop_handle(stop.clone());
        let register = tokio::spawn(crate::register_connection(
            module,
            ModuleManifest::builder("sample", "1").build(),
            handler,
            options,
        ));
        let hello = recv(&mut wire).await;
        send(
            &mut wire,
            FrameType::HelloAck,
            hello.header.corr,
            serde_json::to_value(ModuleHelloAckBody {
                resume_token: None,
                negotiated_ver: PROTOCOL_VERSION,
                subc_ops: vec![],
                subc_capabilities: if gate {
                    vec![CONFIG_GATE_CAPABILITY.into()]
                } else {
                    vec![]
                },
                storage: None,
                machine_id: None,
            })
            .unwrap(),
        )
        .await;
        let (handle, serve) = register.await.unwrap().unwrap().unwrap();
        (
            Self {
                handle,
                wire,
                task: tokio::spawn(serve),
                stop,
            },
            hello,
        )
    }
    async fn request(&mut self, op: &str) -> Frame {
        let frame = recv(&mut self.wire).await;
        assert_eq!(frame.header.ty, FrameType::Request);
        assert_eq!(body(&frame)["op"], op);
        frame
    }
    async fn ok(&mut self, request: Frame, value: Value) {
        send(
            &mut self.wire,
            FrameType::Response,
            request.header.corr,
            value,
        )
        .await;
    }
    async fn refuse(&mut self, request: Frame, code: &str) {
        send(
            &mut self.wire,
            FrameType::Error,
            request.header.corr,
            json!({"code":code,"message":"isolated refusal","detail":{"retained":true}}),
        )
        .await;
    }
    async fn hint(&mut self, generation: u64) {
        send(
            &mut self.wire,
            FrameType::Push,
            0,
            json!({"op":"config.changed","generation":generation,"fields":[]}),
        )
        .await;
    }
    async fn ping(&mut self) {
        send(&mut self.wire, FrameType::Ping, 800, Value::Null).await;
        let frame = recv(&mut self.wire).await;
        assert_eq!((frame.header.ty, frame.header.corr), (FrameType::Pong, 800));
    }
    async fn finish(mut self) {
        send(&mut self.wire, FrameType::Goodbye, 0, Value::Null).await;
        self.wire = tokio::io::duplex(1).0;
        timeout(Duration::from_secs(2), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
async fn recv(wire: &mut DuplexStream) -> Frame {
    timeout(Duration::from_secs(2), read_frame(wire))
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}
async fn send(wire: &mut DuplexStream, ty: FrameType, corr: u64, body: Value) {
    let bytes = if matches!(ty, FrameType::Ping | FrameType::Goodbye) {
        vec![]
    } else {
        serde_json::to_vec(&body).unwrap()
    };
    write_frame(
        wire,
        &Frame::build(ty, crate::control_flags(), 0, 0, corr, bytes).unwrap(),
    )
    .await
    .unwrap();
}
fn body(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap()
}
async fn seen(rx: &mut mpsc::UnboundedReceiver<Seen>) -> Seen {
    timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap()
}
fn sample() -> (Sample, mpsc::UnboundedReceiver<Seen>) {
    let (seen, rx) = mpsc::unbounded_channel();
    (
        Sample {
            seen,
            blocked: None,
        },
        rx,
    )
}
fn view(generation: u64, status: ConfigStatus, value: i32) -> ConfigView {
    let mut view = ConfigView::new(
        generation,
        json!({"value":value}),
        Default::default(),
        vec![ConfigLayerSnapshot::file(
            "sample",
            ConfigLayer::User,
            "/isolated/sample.json",
            Some(format!("{{\"value\":{value}}}").into_bytes()),
        )],
        status,
    );
    view.attempt = (generation != 0).then_some(generation + 100);
    view
}
async fn declared(rig: &mut Rig) {
    let request = rig.request(CONFIG_DECLARE_OP).await;
    rig.ok(request, json!({"op":"config.declare"})).await;
}

#[tokio::test]
async fn config_sdk_decodes_but_does_not_apply_an_unknown_source() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    let request = rig.request(CONFIG_GET_OP).await;
    rig.ok(
        request,
        json!({"op":"config.get", "active": {
            "generation":3, "effective":{"limit":10}, "sources":{"/limit":"future_site"},
            "layers":[], "status":"active"
        }}),
    )
    .await;
    assert!(matches!(seen(&mut rx).await, Seen::Error(message)
        if message == "config.get returned an unknown status or layer"));
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_declared_problems_survive_refused_get() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    let request = rig.request(CONFIG_DECLARE_OP).await;
    rig.ok(request, json!({
        "op":"config.declare", "project_scan_incomplete":true,
        "view_problems":[{"scope":"user","code":"value_invalid","pointer":"/old_key","rule":"undeclared"}]
    })).await;
    let request = rig.request(CONFIG_GET_OP).await;
    rig.refuse(request, "value_invalid").await;
    assert!(matches!(seen(&mut rx).await, Seen::Error(_)));
    let problems = rig.handle.config_declaration_problems().unwrap();
    assert!(problems.project_scan_incomplete);
    assert_eq!(
        problems.view_problems[0].pointer.as_deref(),
        Some("/old_key")
    );
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_declaration_pending_keeps_approved_digest_and_ack() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    let approved = view(3, ConfigStatus::Active, 2);
    let mut reply = ConfigGetReply::new(Some(approved.clone()), None);
    reply.declaration_pending = Some(ConfigDeclarationPending::default());
    let request = rig.request(CONFIG_GET_OP).await;
    rig.ok(request, serde_json::to_value(reply).unwrap()).await;
    let marked = match seen(&mut rx).await {
        Seen::Applied(view) => view,
        other => panic!("expected apply, got {other:?}"),
    };
    assert!(marked.declaration_pending.is_some());
    let digest = |view: &ConfigView| {
        subc_config::raw_digest(
            &subc_config::canonical_json(&serde_json::to_value(view).unwrap()).unwrap(),
        )
    };
    assert_eq!(digest(&marked), digest(&approved));
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    assert_eq!(
        body(&ack),
        serde_json::to_value(ConfigAppliedRequest::new(
            approved.generation,
            approved.attempt.unwrap(),
            ConfigApplyResult::Ack,
            vec![]
        ))
        .unwrap()
    );
    rig.ok(ack, json!({"op":"config.applied"})).await;
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::Active(view)) if view.declaration_pending.is_some())
    );
    rig.finish().await;
}
async fn get(rig: &mut Rig, active: Option<ConfigView>, pending: Option<ConfigView>) {
    let request = rig.request(CONFIG_GET_OP).await;
    rig.ok(
        request,
        serde_json::to_value(ConfigGetReply::new(active, pending)).unwrap(),
    )
    .await;
}
async fn active(rx: &mut mpsc::UnboundedReceiver<Seen>, generation: u64) {
    loop {
        match seen(rx).await {
            Seen::State(ConfigState::Active(view)) => {
                assert_eq!(view.generation, generation);
                return;
            }
            Seen::Applied(_) | Seen::State(ConfigState::Pending(_)) => {}
            other => panic!("unexpected event: {other:?}"),
        }
    }
}

#[tokio::test]
async fn config_sdk_declares_fetches_applies_next_generation_and_nacks_without_losing_view() {
    let (handler, mut rx) = sample();
    let (mut rig, hello) = Rig::new(handler, true).await;
    let hello: ModuleHelloBody = serde_json::from_slice(&hello.body).unwrap();
    assert_eq!(
        hello.control_ops.unwrap(),
        vec!["health.check", "config.review"]
    );
    declared(&mut rig).await;
    let files = view(0, ConfigStatus::Unstamped, 1);
    get(&mut rig, Some(files.clone()), None).await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view == files));
    assert!(matches!(
        seen(&mut rx).await,
        Seen::State(ConfigState::Unstamped(_))
    ));
    let one = view(1, ConfigStatus::Pending, 2);
    rig.hint(1).await;
    get(&mut rig, None, Some(one.clone())).await;
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    assert_eq!(
        body(&ack),
        json!({"op":"config.applied","generation":1,"attempt":101,"result":"ack","reasons":[]})
    );
    rig.ok(ack, json!({"op":"config.applied"})).await;
    active(&mut rx, 1).await;
    let mut one = one;
    one.status = ConfigStatus::Active;
    rig.hint(2).await;
    get(
        &mut rig,
        Some(one.clone()),
        Some(view(2, ConfigStatus::Pending, 3)),
    )
    .await;
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    assert_eq!(body(&ack)["generation"], 2);
    rig.ok(ack, json!({"op":"config.applied"})).await;
    active(&mut rx, 2).await;
    rig.hint(3).await;
    get(
        &mut rig,
        Some(view(2, ConfigStatus::Active, 3)),
        Some(view(3, ConfigStatus::Pending, -1)),
    )
    .await;
    let nack = rig.request(CONFIG_APPLIED_OP).await;
    assert_eq!(body(&nack)["result"], "nack");
    assert_eq!(body(&nack)["reasons"], json!(["negative value"]));
    rig.ok(nack, json!({"op":"config.applied"})).await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view.generation == 3));
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::Failed { view: ConfigAvailability::LastView(view), .. }) if view.generation == 2)
    );
    rig.ping().await;
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_gated_declare_and_first_get_have_typed_no_approved_config_and_never_read_files()
{
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    let declare = rig.request(CONFIG_DECLARE_OP).await;
    rig.refuse(declare, "config_gated").await;
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::ConfigGated { view: ConfigAvailability::NoApprovedConfig, refusal }) if refusal.code == "config_gated")
    );
    rig.hint(1).await;
    let get = rig.request(CONFIG_GET_OP).await;
    rig.refuse(get, "config_gated").await;
    assert!(matches!(
        seen(&mut rx).await,
        Seen::State(ConfigState::ConfigGated {
            view: ConfigAvailability::NoApprovedConfig,
            ..
        })
    ));
    rig.ping().await;
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_retains_views_on_gated_and_not_delivery_target_and_retries_anchor_report_on_hint(
) {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    get(&mut rig, None, Some(view(1, ConfigStatus::Pending, 1))).await;
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    let original_report = body(&ack);
    rig.refuse(ack, "anchor_pending").await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(_)));
    assert!(matches!(
        seen(&mut rx).await,
        Seen::State(ConfigState::Pending(_))
    ));
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::AnchorPending { view: ConfigAvailability::LastView(view), .. }) if view.generation == 1)
    );
    rig.hint(1).await;
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    assert_eq!(body(&ack), original_report);
    rig.ok(ack, json!({"op":"config.applied"})).await;
    active(&mut rx, 1).await;
    let request = rig.request(CONFIG_GET_OP).await;
    rig.refuse(request, "config_gated").await;
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::ConfigGated { view: ConfigAvailability::LastView(view), .. }) if view.generation == 1)
    );
    rig.hint(2).await;
    get(
        &mut rig,
        Some(view(1, ConfigStatus::Active, 1)),
        Some(view(2, ConfigStatus::Pending, 2)),
    )
    .await;
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    rig.refuse(ack, "config_gated").await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(_)));
    assert!(matches!(
        seen(&mut rx).await,
        Seen::State(ConfigState::Pending(_))
    ));
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::ConfigGated { view: ConfigAvailability::LastView(view), .. }) if view.generation == 2)
    );
    rig.hint(2).await;
    get(
        &mut rig,
        Some(view(1, ConfigStatus::Active, 1)),
        Some(view(2, ConfigStatus::Pending, 2)),
    )
    .await;
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    rig.refuse(ack, "not_delivery_target").await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(_)));
    assert!(matches!(
        seen(&mut rx).await,
        Seen::State(ConfigState::Pending(_))
    ));
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::NotDeliveryTarget { view: ConfigAvailability::LastView(view), .. }) if view.generation == 2)
    );
    rig.ping().await;
    rig.hint(2).await;
    get(
        &mut rig,
        Some(view(1, ConfigStatus::Active, 1)),
        Some(view(2, ConfigStatus::Pending, 2)),
    )
    .await;
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    rig.ok(ack, json!({"op":"config.applied"})).await;
    active(&mut rx, 2).await;
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_missing_capability_only_calls_existing_file_reader() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, false).await;
    assert!(matches!(seen(&mut rx).await, Seen::Files));
    assert!(!rig.handle.refresh_project_config("p"));
    rig.ping().await;
    rig.finish().await;
}

struct Unchanged;
#[async_trait]
impl ModuleHandler for Unchanged {
    async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }
}
#[tokio::test]
async fn config_sdk_unopted_handler_keeps_original_hello_bytes_and_sends_no_config_calls() {
    let (mut rig, hello) = Rig::new(Unchanged, true).await;
    let decoded: ModuleHelloBody = serde_json::from_slice(&hello.body).unwrap();
    let original = ModuleHelloBody {
        module_capabilities: None,
        resume_token: None,
        manifest: decoded.manifest,
        protocol_ver: PROTOCOL_VERSION,
        control_ops: Some(vec!["health.check".into()]),
        launch_nonce: decoded.launch_nonce,
    };
    assert_eq!(hello.body, serde_json::to_vec(&original).unwrap());
    assert!(!rig.handle.refresh_project_config("p"));
    rig.ping().await;
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_slow_apply_does_not_block_health_review_drain_or_stop() {
    let (mut handler, mut rx) = sample();
    let blocked = Arc::new(Notify::new());
    handler.blocked = Some(blocked);
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    get(&mut rig, Some(view(0, ConfigStatus::Unstamped, 1)), None).await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(_)));
    send(
        &mut rig.wire,
        FrameType::Request,
        900,
        json!({"op":"health.check"}),
    )
    .await;
    let health = recv(&mut rig.wire).await;
    assert_eq!(health.header.corr, 900);
    assert_eq!(health.header.ty, FrameType::Response);
    send(
        &mut rig.wire,
        FrameType::Request,
        901,
        serde_json::to_value(ConfigReviewRequest::new(0, vec![], None)).unwrap(),
    )
    .await;
    let review = recv(&mut rig.wire).await;
    assert_eq!(review.header.corr, 901);
    assert_eq!(
        serde_json::from_slice::<ConfigReviewReply>(&review.body)
            .unwrap()
            .refusals[0]
            .code,
        "bound_violated"
    );
    send(
        &mut rig.wire,
        FrameType::Push,
        0,
        json!({"op":"module.draining","reason":"restart","deadline_ms":0}),
    )
    .await;
    assert!(matches!(seen(&mut rx).await, Seen::Draining));
    rig.stop.stop();
    assert_eq!(recv(&mut rig.wire).await.header.ty, FrameType::Goodbye);
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_unknown_status_is_not_applied_or_acknowledged() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    get(
        &mut rig,
        Some(view(1, ConfigStatus::Unknown("future".into()), 2)),
        None,
    )
    .await;
    assert!(
        matches!(seen(&mut rx).await, Seen::Error(message) if message.contains("unknown status"))
    );
    rig.ping().await;
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_committed_wire_goldens_drive_pending_ack_and_gated_refusal() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    let declare = rig.request(CONFIG_DECLARE_OP).await;
    rig.ok(
        declare,
        serde_json::from_str(include_str!(
            "../../../subc-protocol/tests/golden/config_gate/config_declare_reply.json"
        ))
        .unwrap(),
    )
    .await;
    let get = rig.request(CONFIG_GET_OP).await;
    rig.ok(
        get,
        serde_json::from_str(include_str!(
            "../../../subc-protocol/tests/golden/config_gate/config_get_reply_pending.json"
        ))
        .unwrap(),
    )
    .await;
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    let expected: Value = serde_json::from_str(include_str!(
        "../../../subc-protocol/tests/golden/config_gate/config_applied_request_ack.json"
    ))
    .unwrap();
    assert_eq!(body(&ack), expected);
    rig.ok(
        ack,
        serde_json::from_str(include_str!(
            "../../../subc-protocol/tests/golden/config_gate/config_applied_reply.json"
        ))
        .unwrap(),
    )
    .await;
    // The accepted pending generation replaces the need to apply recovery generation 3.
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view.generation == 4));
    active(&mut rx, 4).await;
    let review: Value = serde_json::from_str(include_str!(
        "../../../subc-protocol/tests/golden/config_gate/config_review_request.json"
    ))
    .unwrap();
    send(&mut rig.wire, FrameType::Request, 950, review).await;
    let reviewed = recv(&mut rig.wire).await;
    assert_eq!(reviewed.header.corr, 950);
    let expected: Value = serde_json::from_str(include_str!(
        "../../../subc-protocol/tests/golden/config_gate/config_review_reply.json"
    ))
    .unwrap();
    assert_eq!(body(&reviewed), expected);
    rig.hint(5).await;
    let get = rig.request(CONFIG_GET_OP).await;
    send(
        &mut rig.wire,
        FrameType::Error,
        get.header.corr,
        serde_json::from_str(include_str!(
            "../../../subc-protocol/tests/golden/config_gate/config_get_error_gated.json"
        ))
        .unwrap(),
    )
    .await;
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::ConfigGated { view: ConfigAvailability::LastView(view), refusal }) if view.generation == 4 && refusal.code == "config_gated")
    );
    rig.ping().await;
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_first_pending_ack_skips_the_supplied_active_recovery_view() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    let mut pending = view(2, ConfigStatus::Pending, 2);
    get(
        &mut rig,
        Some(view(1, ConfigStatus::Active, 1)),
        Some(pending.clone()),
    )
    .await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view == pending));
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::Pending(view)) if view == pending)
    );
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    assert_eq!(
        body(&ack),
        json!({"op":"config.applied","generation":2,"attempt":102,"result":"ack","reasons":[]})
    );
    rig.ok(ack, json!({"op":"config.applied"})).await;
    pending.status = ConfigStatus::Active;
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::Active(view)) if view == pending)
    );
    rig.finish().await;
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
}

#[tokio::test]
async fn config_sdk_first_pending_nack_keeps_the_supplied_active_recovery_view() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    let recovery = view(1, ConfigStatus::Active, 1);
    let pending = view(2, ConfigStatus::Pending, -1);
    get(&mut rig, Some(recovery.clone()), Some(pending.clone())).await;
    // A restarted module tries the delivery before booting on the recovery view.
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view == pending));
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view == recovery));
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::Active(view)) if view == recovery)
    );
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::Failed { view: ConfigAvailability::LastView(view), reasons }) if view == recovery && reasons == ["negative value"])
    );
    let nack = rig.request(CONFIG_APPLIED_OP).await;
    assert_eq!(
        body(&nack),
        json!({"op":"config.applied","generation":2,"attempt":102,"result":"nack","reasons":["negative value"]})
    );
    rig.ok(nack, json!({"op":"config.applied"})).await;
    rig.finish().await;
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
}

#[tokio::test]
async fn config_sdk_first_pending_nack_reports_even_when_recovery_is_refused() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    let recovery = view(1, ConfigStatus::Active, -2);
    let pending = view(2, ConfigStatus::Pending, -1);
    get(&mut rig, Some(recovery.clone()), Some(pending.clone())).await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view == pending));
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view == recovery));
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::Failed { view: ConfigAvailability::NoApprovedConfig, reasons }) if reasons == ["recovery refused"])
    );
    let nack = rig.request(CONFIG_APPLIED_OP).await;
    assert_eq!(
        body(&nack),
        json!({"op":"config.applied","generation":2,"attempt":102,"result":"nack","reasons":["negative value"]})
    );
    rig.ok(nack, json!({"op":"config.applied"})).await;
    rig.finish().await;
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
}

#[tokio::test]
async fn config_sdk_project_hint_fetches_and_reports_only_that_project() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    get(&mut rig, Some(view(0, ConfigStatus::Unstamped, 1)), None).await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(_)));
    assert!(matches!(
        seen(&mut rx).await,
        Seen::State(ConfigState::Unstamped(_))
    ));
    send(
        &mut rig.wire,
        FrameType::Push,
        0,
        json!({"op":"config.changed", "generation":2,"project_id":"p","fields":[]}),
    )
    .await;
    let request = rig.request(CONFIG_GET_OP).await;
    assert_eq!(body(&request)["project_id"], "p");
    let mut pending = view(2, ConfigStatus::Pending, 2);
    pending.project_id = Some("p".into());
    rig.ok(
        request,
        serde_json::to_value(ConfigGetReply::new(None, Some(pending))).unwrap(),
    )
    .await;
    let ack = rig.request(CONFIG_APPLIED_OP).await;
    assert_eq!(body(&ack)["project_id"], "p");
    rig.ok(ack, json!({"op":"config.applied"})).await;
    active(&mut rx, 2).await;
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_project_refresh_returns_false_after_connection_closes() {
    let (handler, _rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    let handle = rig.handle.clone();
    rig.request(CONFIG_DECLARE_OP).await;
    rig.finish().await;
    assert!(handle.is_closed());
    assert!(!handle.refresh_project_config("p"));
}

async fn refuse_project_refresh_with(
    rig: &mut Rig,
    rx: &mut mpsc::UnboundedReceiver<Seen>,
    code: &str,
) {
    declared(rig).await;
    get(rig, Some(view(1, ConfigStatus::Active, 1)), None).await;
    active(rx, 1).await;
    assert!(rig.handle.refresh_project_config("p"));
    let request = rig.request(CONFIG_GET_OP).await;
    assert_eq!(body(&request), json!({"op":"config.get","project_id":"p"}));
    rig.refuse(request, code).await;
}

async fn refuse_project_refresh(rig: &mut Rig, rx: &mut mpsc::UnboundedReceiver<Seen>) {
    refuse_project_refresh_with(rig, rx, "layer_root_ambiguous").await;
}

fn is_gate_state(state: &ConfigState, code: &str) -> bool {
    match state {
        ConfigState::ConfigGated { refusal, .. } => code == "config_gated" && refusal.code == code,
        ConfigState::NotDeliveryTarget { refusal, .. } => {
            code == "not_delivery_target" && refusal.code == code
        }
        ConfigState::AnchorPending { refusal, .. } => {
            code == "anchor_pending" && refusal.code == code
        }
        _ => false,
    }
}

#[tokio::test]
async fn config_sdk_project_gate_state_includes_project_id() {
    for code in ["config_gated", "not_delivery_target", "anchor_pending"] {
        let (handler, mut rx) = sample();
        let (mut rig, _) = Rig::new(ProjectErrors(handler), true).await;
        refuse_project_refresh_with(&mut rig, &mut rx, code).await;
        let event = seen(&mut rx).await;
        assert!(
            matches!(&event, Seen::ProjectState(project, state) if project == "p" && is_gate_state(state, code)),
            "unexpected event: {event:?}"
        );
        rig.finish().await;
    }
}

#[tokio::test]
async fn config_sdk_user_gate_state_uses_user_callback() {
    for code in ["config_gated", "not_delivery_target", "anchor_pending"] {
        let (handler, mut rx) = sample();
        let (mut rig, _) = Rig::new(ProjectErrors(handler), true).await;
        declared(&mut rig).await;
        let request = rig.request(CONFIG_GET_OP).await;
        assert_eq!(body(&request), json!({"op":"config.get"}));
        rig.refuse(request, code).await;
        let event = seen(&mut rx).await;
        assert!(
            matches!(&event, Seen::State(state) if is_gate_state(state, code)),
            "unexpected event: {event:?}"
        );
        rig.finish().await;
    }
}

#[tokio::test]
async fn config_sdk_project_gate_state_defaults_to_user_callback() {
    for code in ["config_gated", "not_delivery_target", "anchor_pending"] {
        let (handler, mut rx) = sample();
        let (mut rig, _) = Rig::new(handler, true).await;
        refuse_project_refresh_with(&mut rig, &mut rx, code).await;
        let event = seen(&mut rx).await;
        assert!(
            matches!(&event, Seen::State(state) if is_gate_state(state, code)),
            "unexpected event: {event:?}"
        );
        rig.finish().await;
    }
}

#[tokio::test]
async fn config_sdk_project_refresh_refusal_includes_project_id() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(ProjectErrors(handler), true).await;
    refuse_project_refresh(&mut rig, &mut rx).await;
    let event = seen(&mut rx).await;
    assert!(
        matches!(&event, Seen::ProjectError(project, ConfigError::Refused(body))
            if project == "p" && body.code == "layer_root_ambiguous"),
        "expected layer_root_ambiguous on the project callback for p, got {event:?}"
    );
    rig.finish().await;
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
}

#[tokio::test]
async fn config_sdk_project_refresh_refusal_defaults_to_config_error() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    refuse_project_refresh(&mut rig, &mut rx).await;
    assert!(
        matches!(seen(&mut rx).await, Seen::Error(error) if error == "layer_root_ambiguous: isolated refusal")
    );
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_user_refresh_refusal_only_calls_config_error() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(ProjectErrors(handler), true).await;
    declared(&mut rig).await;
    let request = rig.request(CONFIG_GET_OP).await;
    assert_eq!(body(&request), json!({"op":"config.get"}));
    rig.refuse(request, "value_invalid").await;
    assert!(
        matches!(seen(&mut rx).await, Seen::Error(error) if error == "value_invalid: isolated refusal")
    );
    rig.finish().await;
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
}

#[tokio::test]
async fn config_sdk_project_refresh_coalesces_and_does_not_report_views_without_attempts() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    let user_get = rig.request(CONFIG_GET_OP).await;
    assert_eq!(body(&user_get), json!({"op":"config.get"}));
    assert!(rig.handle.refresh_project_config("p"));
    rig.ok(
        user_get,
        serde_json::to_value(ConfigGetReply::new(
            Some(view(1, ConfigStatus::Active, 1)),
            None,
        ))
        .unwrap(),
    )
    .await;
    active(&mut rx, 1).await;

    let first = rig.request(CONFIG_GET_OP).await;
    assert_eq!(body(&first), json!({"op":"config.get","project_id":"p"}));
    // Requests queued while a fetch is in flight collapse to one follow-up.
    assert!(rig.handle.refresh_project_config("p"));
    assert!(rig.handle.refresh_project_config("p"));
    send(
        &mut rig.wire,
        FrameType::Push,
        0,
        json!({"op":"config.changed","generation":2,"project_id":"p","fields":[]}),
    )
    .await;
    rig.ping().await;

    let mut fallback = view(2, ConfigStatus::Active, 2);
    fallback.project_id = Some("p".into());
    fallback.attempt = None;
    rig.ok(
        first,
        serde_json::to_value(ConfigGetReply::new(Some(fallback.clone()), None)).unwrap(),
    )
    .await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view == fallback));
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::Active(view)) if view == fallback)
    );

    let follow_up = rig.request(CONFIG_GET_OP).await;
    assert_eq!(
        body(&follow_up),
        json!({"op":"config.get","project_id":"p"})
    );
    assert!(rig.handle.refresh_project_config("q"));
    let mut unstamped = view(0, ConfigStatus::Unstamped, 3);
    unstamped.project_id = Some("p".into());
    rig.ok(
        follow_up,
        serde_json::to_value(ConfigGetReply::new(Some(unstamped.clone()), None)).unwrap(),
    )
    .await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view == unstamped));
    assert!(
        matches!(seen(&mut rx).await, Seen::State(ConfigState::Unstamped(view)) if view == unstamped)
    );

    // Another project must be next, with neither an ACK nor a duplicate get for p.
    let next = rig.request(CONFIG_GET_OP).await;
    assert_eq!(body(&next), json!({"op":"config.get","project_id":"q"}));
    rig.refuse(next, "invalid_params").await;
    assert!(
        matches!(seen(&mut rx).await, Seen::Error(error) if error == "invalid_params: isolated refusal")
    );
    rig.finish().await;
}

#[tokio::test]
async fn config_sdk_project_refresh_rejects_views_for_another_project() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    get(&mut rig, Some(view(1, ConfigStatus::Active, 1)), None).await;
    active(&mut rx, 1).await;

    let mut wrong_active = view(2, ConfigStatus::Active, 2);
    wrong_active.project_id = Some("q".into());
    let mut matching_pending = view(3, ConfigStatus::Pending, 3);
    matching_pending.project_id = Some("p".into());
    for pending in [None, Some(matching_pending)] {
        assert!(rig.handle.refresh_project_config("p"));
        let request = rig.request(CONFIG_GET_OP).await;
        assert_eq!(body(&request)["project_id"], "p");
        rig.ok(
            request,
            serde_json::to_value(ConfigGetReply::new(Some(wrong_active.clone()), pending)).unwrap(),
        )
        .await;
        assert!(
            matches!(seen(&mut rx).await, Seen::Error(error) if error == "config.get returned another project")
        );
    }
    rig.ping().await;
    rig.finish().await;
}

/// The clock of these tests stands still and jumps to the next moment that something
/// waits for, so the waits cost no time and are exact.
async fn next_get(rig: &mut Rig, since: tokio::time::Instant) -> (Frame, u64) {
    let frame = timeout(Duration::from_secs(120), read_frame(&mut rig.wire))
        .await
        .expect("no further request for settings")
        .unwrap()
        .unwrap();
    assert_eq!(body(&frame)["op"], CONFIG_GET_OP);
    (frame, since.elapsed().as_secs())
}

/// The daemon sends `config.changed` only when settings change, so nothing else
/// would ever bring the settings to a module whose first request got no answer.
#[tokio::test(start_paused = true)]
async fn unanswered_first_settings_are_asked_for_again_until_they_come() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    let _unanswered = rig.request(CONFIG_GET_OP).await;
    // Each request has 10 seconds; then the wait before the next one doubles.
    let mut gaps = Vec::new();
    let mut since = tokio::time::Instant::now();
    for _ in 0..6 {
        let (_, gap) = next_get(&mut rig, since).await;
        assert!(matches!(seen(&mut rx).await, Seen::Error(message)
            if message == "config request timed out"));
        gaps.push(gap - 10);
        since = tokio::time::Instant::now();
    }
    assert_eq!(gaps, [5, 10, 20, 40, 60, 60]);
    let (request, _) = next_get(&mut rig, since).await;
    rig.ok(
        request,
        json!({"op":"config.get","active":view(3, ConfigStatus::Active, 7)}),
    )
    .await;
    assert!(matches!(seen(&mut rx).await, Seen::Error(_)));
    assert!(matches!(seen(&mut rx).await, Seen::Applied(view) if view.generation == 3));
    assert!(matches!(
        seen(&mut rx).await,
        Seen::State(ConfigState::Active(_))
    ));
    // Nothing is asked for again once the answer is there.
    assert!(timeout(Duration::from_secs(600), read_frame(&mut rig.wire))
        .await
        .is_err());
    // The next request that gets no answer starts with the short wait again.
    rig.hint(4).await;
    let _unanswered = rig.request(CONFIG_GET_OP).await;
    let since = tokio::time::Instant::now();
    let (request, gap) = next_get(&mut rig, since).await;
    assert_eq!(gap, 15);
    rig.refuse(request, "config_gated").await;
    rig.finish().await;
}

/// The daemon may have read a declaration that it answered too late. A connection
/// declares only once, so the settings are asked for without declaring again.
#[tokio::test(start_paused = true)]
async fn an_unanswered_declaration_still_gets_its_settings() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    let _unanswered = rig.request(CONFIG_DECLARE_OP).await;
    let since = tokio::time::Instant::now();
    let (request, gap) = next_get(&mut rig, since).await;
    assert_eq!(gap, 15);
    rig.ok(
        request,
        json!({"op":"config.get","active":view(3, ConfigStatus::Active, 7)}),
    )
    .await;
    assert!(matches!(seen(&mut rx).await, Seen::Error(_)));
    assert!(matches!(seen(&mut rx).await, Seen::Applied(_)));
    rig.finish().await;
}

/// A refusal is an answer: asking again would only repeat it. The daemon hints when
/// something about it changes.
#[tokio::test(start_paused = true)]
async fn refused_settings_are_not_asked_for_again() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    let request = rig.request(CONFIG_GET_OP).await;
    rig.refuse(request, "config_gated").await;
    assert!(matches!(
        seen(&mut rx).await,
        Seen::State(ConfigState::ConfigGated { .. })
    ));
    assert!(timeout(Duration::from_secs(600), read_frame(&mut rig.wire))
        .await
        .is_err());
    rig.finish().await;
}

/// Each project's settings are waited for separately.
#[tokio::test(start_paused = true)]
async fn an_unanswered_project_is_asked_for_again_by_its_own_name() {
    let (handler, mut rx) = sample();
    let (mut rig, _) = Rig::new(handler, true).await;
    declared(&mut rig).await;
    let request = rig.request(CONFIG_GET_OP).await;
    rig.ok(
        request,
        json!({"op":"config.get","active":view(3, ConfigStatus::Active, 7)}),
    )
    .await;
    assert!(matches!(seen(&mut rx).await, Seen::Applied(_)));
    assert!(rig.handle.refresh_project_config("garden"));
    let _unanswered = rig.request(CONFIG_GET_OP).await;
    let since = tokio::time::Instant::now();
    let (request, gap) = next_get(&mut rig, since).await;
    assert_eq!((gap, &body(&request)["project_id"]), (15, &json!("garden")));
    rig.refuse(request, "project_not_found").await;
    rig.finish().await;
}
