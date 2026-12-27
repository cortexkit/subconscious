use super::*;

use std::{sync::mpsc as blocking, time::Duration};

use serde_json::{json, Value};
use subc_protocol::{
    manifest::{CapabilityDeclarations, Concurrency, ModuleManifest},
    session::PRESENCE_REQUEST_REVIEW_CAPABILITY,
    Flags, FrameType, ModuleHelloBody, Principal, FLAG_SUBSCRIPTION, PROTOCOL_VERSION,
};
use tokio::sync::mpsc;

use crate::{
    forwarding::{ModuleRouteKey, RouteBindRelayOutcome},
    operator_confirm::{
        review::SensitiveReview, OperatorLimits, OperatorProvider, OperatorWithdraw, PromptNames,
        ProviderResult,
    },
    router::{FrameSink, OutboundFrame},
};

fn connection(id: u64) -> (RouteCtx, mpsc::Receiver<OutboundFrame>) {
    let (tx, rx) = mpsc::channel(16);
    (
        RouteCtx {
            connection_id: ConnectionId::new(id),
            egress: FrameSink::new(tx),
        },
        rx,
    )
}

fn mark(handler: &ControlHandler, ctx: &RouteCtx) {
    handler.operator_apps.lock().unwrap().insert(
        ctx.connection_id,
        OperatorAppStamp::fixture("alfonso-desktop", 4242),
    );
}

fn frame(ty: FrameType, corr: u64, subscription: bool, body: Value) -> Frame {
    let flags = crate::control::control_flags().0;
    let flags = Flags(flags | if subscription { FLAG_SUBSCRIPTION } else { 0 });
    Frame::build(ty, flags, 0, 0, corr, serde_json::to_vec(&body).unwrap()).unwrap()
}

async fn request(handler: &ControlHandler, ctx: &RouteCtx, corr: u64, body: Value) -> Vec<Frame> {
    handler
        .handle_control_frame(ctx, frame(FrameType::Request, corr, false, body))
        .await
        .unwrap()
}

async fn watch(handler: &ControlHandler, ctx: &RouteCtx, corr: u64) -> Vec<Frame> {
    handler
        .handle_control_frame(
            ctx,
            frame(
                FrameType::Request,
                corr,
                true,
                json!({"op":"operator.review_watch"}),
            ),
        )
        .await
        .unwrap()
}

async fn cancel(handler: &ControlHandler, ctx: &RouteCtx, corr: u64) {
    assert!(handler
        .handle_control_frame(ctx, frame(FrameType::Cancel, corr, false, json!({})))
        .await
        .unwrap()
        .is_empty());
}

fn body(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap()
}

fn reply(frames: Vec<Frame>, ty: FrameType, corr: u64) -> Value {
    let [frame]: [Frame; 1] = frames.try_into().expect("one reply");
    assert_eq!(
        (frame.header.ty, frame.header.corr, frame.header.channel),
        (ty, corr, 0)
    );
    body(&frame)
}

async fn recv(rx: &mut mpsc::Receiver<OutboundFrame>) -> Frame {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("frame deadline")
        .expect("frame")
        .frame
}

async fn push(rx: &mut mpsc::Receiver<OutboundFrame>, corr: u64) -> Value {
    reply(vec![recv(rx).await], FrameType::Push, corr)
}

async fn snapshot(
    handler: &ControlHandler,
    ctx: &RouteCtx,
    rx: &mut mpsc::Receiver<OutboundFrame>,
    corr: u64,
) -> u64 {
    assert!(watch(handler, ctx, corr).await.is_empty());
    let begin = push(rx, corr).await;
    let generation = begin["watch"].as_u64().unwrap();
    assert_eq!(
        begin,
        json!({"event":"snapshot_begin", "watch": generation, "count":0})
    );
    assert_eq!(
        push(rx, corr).await,
        json!({"event":"snapshot_end", "watch":generation})
    );
    generation
}

fn answer(generation: u64, id: &str, digest: &str) -> Value {
    json!({"op":"operator.review_answer", "watch":generation, "request_id":id, "review_digest":digest, "decision":"approve"})
}

#[tokio::test]
async fn operator_review_control_checks_carrier_before_body_on_every_request() {
    let handler = ControlHandler::default();
    let (desktop, mut pushes) = connection(41);
    let (module, _rx) = connection(42);
    handler
        .forwarding
        .register_module_connection(
            module.connection_id,
            "fixture".into(),
            PROTOCOL_VERSION,
            Concurrency::ModuleManaged,
            module.egress.clone(),
        )
        .unwrap();
    mark(&handler, &module);
    let check = |frames| {
        assert_eq!(
            reply(frames, FrameType::Error, 21)["code"],
            "operator_carrier_required"
        )
    };
    for ctx in [&desktop, &module] {
        check(watch(&handler, ctx, 21).await);
        check(request(&handler, ctx, 21, json!({"op":"operator.review_answer"})).await);
    }
    mark(&handler, &desktop);
    let generation = snapshot(&handler, &desktop, &mut pushes, 11).await;
    {
        let mut stamps = handler.operator_apps.lock().unwrap();
        handler.revoke_review_watch(desktop.connection_id);
        stamps.remove(&desktop.connection_id);
    }
    check(watch(&handler, &desktop, 21).await);
    check(request(&handler, &desktop, 21, answer(generation, "none", "none")).await);
}

#[tokio::test]
async fn operator_review_watch_and_readiness_follow_live_connections() {
    let handler = ControlHandler::default();
    let (desktop, mut pushes) = connection(41);
    let (module, mut module_rx) = connection(42);
    let ready = json!({"op":"operator.review_ready"});
    assert_eq!(
        reply(
            request(&handler, &desktop, 12, ready.clone()).await,
            FrameType::Error,
            12
        )["code"],
        "not_registered"
    );
    register(
        &handler,
        &module,
        &mut module_rx,
        "fixture-tools",
        &[],
        true,
    )
    .await;
    assert_readiness(&handler, &module, false, false).await;

    mark(&handler, &desktop);
    let no_flag = request(
        &handler,
        &desktop,
        21,
        json!({"op":"operator.review_watch"}),
    )
    .await;
    assert_eq!(
        reply(no_flag, FrameType::Error, 21)["code"],
        "invalid_control_body"
    );
    let first = snapshot(&handler, &desktop, &mut pushes, 11).await;
    let duplicate = watch(&handler, &desktop, 12).await;
    assert_eq!(
        reply(duplicate, FrameType::Error, 12)["code"],
        "already_watching"
    );
    assert_readiness(&handler, &module, true, false).await;
    cancel(&handler, &desktop, 11).await;
    assert_readiness(&handler, &module, false, false).await;

    let second = snapshot(&handler, &desktop, &mut pushes, 12).await;
    assert_ne!(first, second);
    let stale = request(&handler, &desktop, 21, answer(first, "none", "none")).await;
    assert_eq!(reply(stale, FrameType::Response, 21)["outcome"], "not_open");
    handler.cleanup_connection(desktop.connection_id).unwrap();
    assert_readiness(&handler, &module, false, false).await;
}

async fn assert_readiness(
    handler: &ControlHandler,
    module: &RouteCtx,
    desktop: bool,
    paired_devices: bool,
) {
    let frames = request(handler, module, 13, json!({"op":"operator.review_ready"})).await;
    assert_eq!(
        reply(frames, FrameType::Response, 13),
        json!({"op":"operator.review_ready", "desktop": desktop, "paired_devices":paired_devices})
    );
}

async fn register(
    handler: &ControlHandler,
    module: &RouteCtx,
    rx: &mut mpsc::Receiver<OutboundFrame>,
    id: &str,
    capabilities: &[&str],
    ready: bool,
) {
    let nonce = "fixture-module-nonce";
    if id == "callosum" {
        handler.supervisor.set_reserved_nonce(id, nonce.into());
    } else {
        handler.supervisor.set_spawn_nonce(id, nonce.into());
    }
    let mut manifest = ModuleManifest::builder(id, "0.1.0")
        .protocol_ver(PROTOCOL_VERSION)
        .capabilities(Some(CapabilityDeclarations {
            provides: capabilities.iter().map(|name| (*name).to_owned()).collect(),
            requires: vec![],
            must_never_reach: vec![],
        }))
        .build();
    manifest.ready = Some(ready);
    let hello = ModuleHelloBody {
        manifest,
        protocol_ver: PROTOCOL_VERSION,
        launch_nonce: Some(nonce.into()),
        module_capabilities: None,
        control_ops: None,
        resume_token: None,
    };
    let immediate = handler
        .handle_control_frame(module, frame(FrameType::Hello, 1, false, json!(hello)))
        .await
        .unwrap();
    assert!(immediate.is_empty(), "{immediate:?}");
    let ack = recv(rx).await;
    assert_eq!(ack.header.ty, FrameType::HelloAck);
    let ops = body(&ack)["subc_ops"].as_array().unwrap().clone();
    for name in [
        "operator.confirm.review/v1",
        "operator.review_watch",
        "operator.review_answer",
        "operator.review_ready",
        "app.confirm.approve_review",
    ] {
        assert!(ops.contains(&json!(name)), "HELLO_ACK lacks {name}");
    }
    handler.forwarding.cutover_candidate(id).unwrap();
}

#[tokio::test]
async fn operator_review_ready_requires_both_paired_capabilities_and_readiness() {
    let handler = ControlHandler::default();
    let (module, mut module_rx) = connection(42);
    register(
        &handler,
        &module,
        &mut module_rx,
        "fixture-tools",
        &[],
        true,
    )
    .await;
    let any = ANY_DEVICE_PRESENCE_CAPABILITY;
    let review = PRESENCE_REQUEST_REVIEW_CAPABILITY;
    for (n, capabilities, ready, offered) in [
        (43, &[any][..], true, false),
        (44, &[review][..], true, false),
        (45, &[any, review][..], false, false),
        (46, &[any, review][..], true, true),
    ] {
        let (relay, mut relay_rx) = connection(n);
        register(
            &handler,
            &relay,
            &mut relay_rx,
            "callosum",
            capabilities,
            ready,
        )
        .await;
        assert_readiness(&handler, &module, false, offered).await;
        handler.cleanup_connection(relay.connection_id).unwrap();
        assert_readiness(&handler, &module, false, false).await;
    }
}

#[tokio::test]
async fn operator_review_describe_capability_is_only_for_marked_desktop() {
    let handler = ControlHandler::default();
    let (ctx, _rx) = connection(41);
    let unmarked = request(&handler, &ctx, 11, json!({"op":"connection.describe"})).await;
    assert!(reply(unmarked, FrameType::Response, 11)
        .get("operator_review")
        .is_none());
    let mut marked =
        ConnectionDescribeReply::new(true, Some(OperatorApp::new("alfonso-desktop", 4242)));
    describe_review_capability(&mut marked);
    assert_eq!(
        json!(marked)["operator_review"],
        json!({"watch":true,"answer":true})
    );
}

struct Provider(mpsc::UnboundedSender<(String, blocking::Sender<ProviderResult>)>);

impl OperatorProvider for Provider {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        panic!("a review requires the interactive presence gate");
    }

    fn prompt_gate(
        &self,
        text: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        let (reply, result) = blocking::channel();
        self.0.send((text.into(), reply)).unwrap();
        result.recv_timeout(Duration::from_secs(5)).unwrap()
    }
}

fn with_provider(
    handler: &ControlHandler,
) -> mpsc::UnboundedReceiver<(String, blocking::Sender<ProviderResult>)> {
    let (tx, rx) = mpsc::unbounded_channel();
    handler
        .forwarding
        .operator_confirms()
        .configure(Arc::new(Provider(tx)), OperatorLimits::default());
    rx
}

fn admit_local_review(handler: &ControlHandler, module: &RouteCtx, client: &RouteCtx) {
    let forwarding = &handler.forwarding;
    let bound = forwarding
        .begin_route_bind_relay_for_test(
            client.connection_id,
            client.egress.clone(),
            1,
            "fixture-tools",
        )
        .unwrap();
    forwarding
        .complete_pending_relay(
            module.connection_id,
            bound.corr,
            RouteBindRelayOutcome::Accepted,
        )
        .unwrap();
    forwarding.inject_operator_principal(
        ModuleRouteKey {
            endpoint: bound.endpoint,
            channel: bound.module_channel,
        },
        Principal::Direct,
    );
    let request = frame(
        FrameType::Request,
        51,
        false,
        json!({
            "op":"operator.confirm", "summary":"Review fixture settings", "review": {
                "format":"operator-review/v1", "title":"Review fixture settings",
                "sections":[{"heading":"Changes", "entries":[{"label":"Fixture setting"}]}],
            },
        }),
    );
    forwarding
        .with_operator_route(
            module.connection_id,
            bound.module_channel,
            bound.module_epoch,
            |binding| {
                assert!(forwarding
                    .operator_confirms()
                    .admit_review(
                        module,
                        &request,
                        SensitiveReview::classify(&request.body).unwrap(),
                        "fixture-tools",
                        true,
                        binding,
                        false,
                        PromptNames::new("fixture-tools", None, None),
                        forwarding,
                        &handler.registry,
                        None,
                    )
                    .is_empty());
            },
        )
        .unwrap();
}

#[tokio::test]
async fn operator_review_answer_rechecks_mark_at_commit() {
    let handler = ControlHandler::default();
    let mut prompts = with_provider(&handler);
    let (desktop, mut pushes) = connection(41);
    let (module, mut module_rx) = connection(42);
    let (client, _client_rx) = connection(43);
    mark(&handler, &desktop);
    let generation = snapshot(&handler, &desktop, &mut pushes, 11).await;
    register(
        &handler,
        &module,
        &mut module_rx,
        "fixture-tools",
        &[],
        true,
    )
    .await;
    admit_local_review(&handler, &module, &client);
    let open = push(&mut pushes, 11).await;
    assert_eq!(open["event"], "open");
    let id = open["request_id"].as_str().unwrap();
    let digest = open["review_digest"].as_str().unwrap();
    assert!(
        request(&handler, &desktop, 21, answer(generation, id, digest))
            .await
            .is_empty()
    );
    let (line, result) = tokio::time::timeout(Duration::from_secs(5), prompts.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(line.starts_with("Approve the review shown in Alfonso. Check code "));

    let busy = request(
        &handler,
        &desktop,
        22,
        approve_review("Fixture PC", "4F2-9AC"),
    )
    .await;
    let busy = reply(busy, FrameType::Error, 22);
    assert_eq!(busy["detail"]["reason"], "busy");
    assert_eq!(busy["detail"]["causes"][0]["code"], "verify_another_open");
    assert!(prompts.try_recv().is_err());

    // Remove only the mark so the OS success reaches the commit-time authority
    // check without depending on the separate revocation path to end the attempt.
    handler
        .operator_apps
        .lock()
        .unwrap()
        .remove(&desktop.connection_id);
    result.send(ProviderResult::Approved).unwrap();
    let mut frames = [recv(&mut pushes).await, recv(&mut pushes).await];
    frames.sort_by_key(|frame| frame.header.corr);
    let [ended, response] = frames;
    assert_eq!(
        reply(vec![response], FrameType::Response, 21),
        json!({"op":"operator.review_answer","outcome":"not_open"})
    );
    assert_eq!(
        reply(vec![ended], FrameType::Push, 11),
        json!({"event":"ended","watch":generation,"request_id":id,"reason":"withdrawn_here"})
    );
    assert!(
        module_rx.try_recv().is_err(),
        "late approval answered the module"
    );
}

fn approve_review(computer: &str, code: &str) -> Value {
    json!({"op":"app.confirm", "action":"approve_review", "computer":computer, "check_code":code})
}

#[tokio::test]
async fn operator_review_app_confirm_rejects_bad_values_without_a_prompt() {
    let handler = ControlHandler::default();
    let mut prompts = with_provider(&handler);
    let (desktop, _rx) = connection(41);
    let unmarked = request(
        &handler,
        &desktop,
        21,
        approve_review("Fixture PC", "4F2-9AC"),
    )
    .await;
    assert_eq!(
        reply(unmarked, FrameType::Error, 21)["code"],
        "operator_carrier_required"
    );
    mark(&handler, &desktop);
    for (computer, code) in [
        ("", "4F2-9AC"),
        (" Leading", "4F2-9AC"),
        ("Fixture\nPC", "4F2-9AC"),
        ("Fixture PC", "4f2-9AC"),
        ("Fixture PC", "4F2_9AC"),
        ("Fixture PC", "4F2-9AC\n"),
        ("Fixture PC", "4F2-9A"),
        ("Fixture PC", "4G2-9AC"),
        ("Fixture PC", "４F2-9AC"),
    ] {
        let invalid = request(&handler, &desktop, 21, approve_review(computer, code)).await;
        assert_eq!(
            reply(invalid, FrameType::Error, 21)["code"],
            "invalid_control_body"
        );
    }
    let invalid = request(
        &handler,
        &desktop,
        21,
        approve_review(&"é".repeat(65), "4F2-9AC"),
    )
    .await;
    assert_eq!(
        reply(invalid, FrameType::Error, 21)["code"],
        "invalid_control_body"
    );
    assert!(prompts.try_recv().is_err());
}

#[tokio::test]
async fn operator_review_app_confirm_maps_provider_results_without_backoff() {
    let handler = ControlHandler::default();
    let mut prompts = with_provider(&handler);
    let (desktop, _rx) = connection(41);
    mark(&handler, &desktop);
    for (result, reason) in [
        (ProviderResult::Declined, Some("check_failed")),
        (ProviderResult::Declined, Some("check_failed")),
        (ProviderResult::Declined, Some("check_failed")),
        (ProviderResult::NoPresence, Some("no_presence")),
        (
            ProviderResult::ProviderError {
                reason: "unsafe_to_echo",
            },
            Some("provider_error"),
        ),
        (
            ProviderResult::UnsupportedPlatform,
            Some("unsupported_platform"),
        ),
        (ProviderResult::Approved, None),
    ] {
        let request = request(&handler, &desktop, 21, approve_review("Büro PC", "4F2-9AC"));
        let provider = async {
            let (line, send) = tokio::time::timeout(Duration::from_secs(5), prompts.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                line,
                "Approve the review from Büro PC. Check code 4F2-9AC.\nRequested by: Alfonso"
            );
            send.send(result).unwrap();
        };
        let (frames, ()) = tokio::join!(request, provider);
        match reason {
            Some(reason) => {
                let error = reply(frames, FrameType::Error, 21);
                assert_eq!(error["code"], "operator_presence_unavailable");
                let (cause, group) = match reason {
                    "check_failed" | "provider_error" => ("verify_failed", "defect"),
                    "no_presence" => ("verify_nobody_here", "permission"),
                    "unsupported_platform" => ("verify_not_possible", "other"),
                    _ => panic!("no cause expectation for {reason}"),
                };
                assert_eq!(
                    error["detail"],
                    json!({"reason": reason, "causes": [{
                        "code": cause, "group": group, "module": "subc"
                    }]})
                );
                assert!(!error.to_string().contains("Büro PC"));
                assert!(!error.to_string().contains("4F2-9AC"));
            }
            None => assert_eq!(
                reply(frames, FrameType::Response, 21),
                json!({"op":"app.confirm","outcome":"confirmed"})
            ),
        }
    }
}
