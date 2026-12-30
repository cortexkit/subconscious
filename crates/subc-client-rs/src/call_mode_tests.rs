use super::*;
use serde_json::json;

#[derive(Clone, Default)]
struct BindRecorder(Arc<Mutex<Option<RouteBindRequest>>>);

#[async_trait]
impl ModuleHandler for BindRecorder {
    async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }

    async fn on_bind(&self, request: &RouteBindRequest) -> BindDecision {
        *self.0.lock().unwrap() = Some(request.clone());
        BindDecision::accept()
    }
}

fn scope(attributes: serde_json::Value) -> serde_json::Value {
    json!({
        "owner": { "kind": "reserved", "module_id": "scope-owner" },
        "ref": "scope-a",
        "scope_epoch": 1,
        "kind": "ephemeral",
        "attributes": attributes,
        "owner_authorized": true,
    })
}

async fn decoded_bind(scope: Option<serde_json::Value>, mode: Option<&str>) -> RouteBindRequest {
    decoded_bind_with(scope, mode, json!({})).await
}

/// A bind carrying synthetic `extra` keys beside its members, where the
/// daemon writes the peer keys.
async fn decoded_bind_with(
    scope: Option<serde_json::Value>,
    mode: Option<&str>,
    extra: serde_json::Value,
) -> RouteBindRequest {
    let recorder = BindRecorder::default();
    let handler = recorder.clone();
    let mut served = stand_in::serve_against_stand_in_with_ops(|_| handler, &[]).await;
    let mut body = json!({
        "op": "route.bind",
        "route_channel": 7,
        "epoch": 1,
        "target": RouteTarget::ToolProvider { module_id: "provider".to_string() },
        "identity": BindIdentity::new("test", "mode"),
    });
    if let Some(scope) = scope {
        body["scope"] = scope;
    }
    if let Some(mode) = mode {
        body["call_mode"] = json!(mode);
    }
    for (key, value) in extra.as_object().expect("extra keys are an object") {
        body[key] = value.clone();
    }
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        2,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    write_frame(&mut served.daemon, &frame).await.unwrap();
    served.daemon.flush().await.unwrap();
    let ack = timeout(Duration::from_secs(2), read_frame(&mut served.daemon))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        ack.header.ty,
        FrameType::Response,
        "{}",
        String::from_utf8_lossy(&ack.body)
    );
    assert_eq!(ack.header.corr, 2);
    let request = recorder.0.lock().unwrap().clone().expect("on_bind ran");
    served.handle.close_connection();
    // Close the stand-in daemon's side as a real daemon does once it reads the
    // module's EOF. A module that closes its connection keeps reading until
    // the daemon closes, bounded by the drain budget, so a daemon end left
    // open would hold serve for the whole budget.
    drop(served.daemon);
    assert!(timeout(Duration::from_secs(2), served.serve)
        .await
        .unwrap()
        .unwrap()
        .is_ok());
    request
}

#[tokio::test]
async fn on_behalf_of_agent_is_exposed_to_bind_handlers_without_agent_authority() {
    let request = decoded_bind(
        Some(scope(json!({"on_behalf_of_agent": "head-agent"}))),
        None,
    )
    .await;
    assert_eq!(request.call_mode, CallMode::Classic);
    let attributes = request.scope.unwrap().attributes;
    assert_eq!(attributes.on_behalf_of_agent.as_deref(), Some("head-agent"));
    assert_eq!(attributes.agent_id, None);
    assert!(!attributes.delegates);
}

#[tokio::test]
async fn the_operator_app_stamp_reaches_bind_handlers() {
    let request = decoded_bind_with(
        None,
        None,
        json!({"operator_app": {"app": "alfonso-desktop", "pid": 4242}}),
    )
    .await;
    assert_eq!(
        request.peer.operator_app,
        Some(subc_protocol::peer::OperatorApp::new(
            "alfonso-desktop",
            4242
        ))
    );
}

#[tokio::test]
async fn a_bind_without_peer_keys_or_with_malformed_ones_has_none() {
    assert!(decoded_bind(None, None).await.peer.is_empty());
    // An invalid `operator_app` wire shape yields no peer facts.
    let request = decoded_bind_with(None, None, json!({"operator_app": "alfonso-desktop"})).await;
    assert!(request.peer.is_empty());
}

#[tokio::test]
async fn peer_build_reaches_bind_handlers_and_is_absent_on_legacy_binds() {
    let request = decoded_bind_with(None, None, json!({"peer_build": "production"})).await;
    assert_eq!(request.peer_build(), Some("production"));
    assert_eq!(request.peer.peer_build.as_deref(), Some("production"));
    assert_eq!(decoded_bind(None, None).await.peer_build(), None);
    let synthetic = request.with_peer(
        subc_protocol::peer::RouteBindPeer::new().with_peer_build(Some("production".into())),
    );
    assert_eq!(synthetic.peer_build(), Some("production"));
    let malformed = decoded_bind_with(None, None, json!({"peer_build": 42})).await;
    assert!(malformed.peer.is_empty());
    assert_eq!(malformed.peer_build(), None);
}

#[tokio::test]
async fn peer_confined_reaches_bind_handlers_and_is_absent_on_legacy_binds() {
    use subc_protocol::peer::PeerConfinement;

    let request = decoded_bind_with(None, None, json!({"confined": "yes"})).await;
    assert_eq!(request.peer.confined, Some(PeerConfinement::Yes));
    let future = decoded_bind_with(None, None, json!({"confined": "future-status"})).await;
    assert_eq!(
        future.peer.confined,
        Some(PeerConfinement::Other("future-status".into()))
    );
    assert_eq!(decoded_bind(None, None).await.peer.confined, None);
    let malformed = decoded_bind_with(None, None, json!({"confined": true})).await;
    assert!(malformed.peer.is_empty());
}

#[tokio::test]
async fn absent_call_mode_on_a_run_bind_reads_codemode() {
    let request = decoded_bind(Some(scope(json!({ "run_id": "run-a" }))), None).await;
    assert_eq!(request.call_mode, CallMode::Codemode);
    assert_eq!(
        request.scope.unwrap().attributes.run_id.as_deref(),
        Some("run-a")
    );
}

#[tokio::test]
async fn absent_call_mode_on_a_flow_bind_reads_flow() {
    let request = decoded_bind(Some(scope(json!({ "flow_id": "flow-a" }))), None).await;
    assert_eq!(request.call_mode, CallMode::Flow);
}

#[tokio::test]
async fn absent_call_mode_on_plain_and_unscoped_binds_reads_classic() {
    assert_eq!(decoded_bind(None, None).await.call_mode, CallMode::Classic);
    assert_eq!(
        decoded_bind(Some(scope(json!({}))), None).await.call_mode,
        CallMode::Classic
    );
}

#[tokio::test]
async fn explicit_call_modes_are_preserved_including_unknown() {
    for (wire, expected) in [
        ("classic", CallMode::Classic),
        ("codemode", CallMode::Codemode),
        ("flow", CallMode::Flow),
        ("future-mode", CallMode::Unknown("future-mode".to_string())),
    ] {
        let request = decoded_bind(Some(scope(json!({ "run_id": "run-a" }))), Some(wire)).await;
        assert_eq!(request.call_mode, expected);
    }
}

#[test]
fn bind_builders_derive_scope_modes_and_allow_explicit_override() {
    let bind = || {
        RouteBindRequest::new(
            RouteHandle::detached(7, 1),
            RouteTarget::ToolProvider {
                module_id: "provider".to_string(),
            },
            BindIdentity::new("test", "mode"),
        )
    };
    assert_eq!(bind().call_mode, CallMode::Classic);
    for (attributes, expected) in [
        (json!({}), CallMode::Classic),
        (json!({ "run_id": "run-a" }), CallMode::Codemode),
        (json!({ "flow_id": "flow-a" }), CallMode::Flow),
    ] {
        let stamp = serde_json::from_value(scope(attributes)).unwrap();
        let scoped = bind().with_scope(stamp);
        assert_eq!(scoped.call_mode, expected);
        assert_eq!(
            scoped.with_call_mode(CallMode::Classic).call_mode,
            CallMode::Classic
        );
    }
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn module_harness_preserves_explicit_call_mode() {
    let recorder = BindRecorder::default();
    let handler = recorder.clone();
    let mut harness = test_support::ModuleHarness::start(|_| handler, []).await;
    let request = RouteBindRequest::new(
        RouteHandle::detached(7, 1),
        RouteTarget::ToolProvider {
            module_id: "provider".to_string(),
        },
        BindIdentity::new("test", "mode"),
    )
    .with_scope(serde_json::from_value(scope(json!({ "run_id": "run-a" }))).unwrap())
    .with_call_mode(CallMode::Flow);
    harness.bind_route(request).await;
    assert_eq!(
        recorder.0.lock().unwrap().as_ref().unwrap().call_mode,
        CallMode::Flow
    );
    harness.shutdown().await;
}

fn caller_attestation() -> serde_json::Value {
    json!({"incarnation":"daemon-1", "spawn":7, "authority_epoch":3,
        "claim":"own", "first_party":true, "origin":"release",
        "approved_declarations_digest":"approved",
        "declaration":{"future":true}, "declaration_digest":"entry"})
}

#[tokio::test]
async fn reader_skew_caller_reaches_bind_and_missing_fields_are_unmarked() {
    assert_route_bind_remains_exhaustively_destructurable();
    let caller = caller_attestation();
    let request = decoded_bind_with(None, None, json!({"caller":caller})).await;
    let observed = request.peer.caller.unwrap();
    assert_eq!(observed.incarnation, "daemon-1");
    assert_eq!(observed.spawn, 7);
    assert_eq!(observed.authority_epoch, 3);
    assert_eq!(observed.claim, subc_protocol::peer::CallerClaim::Own);
    assert!(observed.first_party);
    assert_eq!(observed.origin, subc_protocol::peer::CallerOrigin::Release);
    assert_eq!(observed.declaration.unwrap()["future"], true);
    assert_eq!(observed.declaration_digest.as_deref(), Some("entry"));
    assert_eq!(observed.approved_declarations_digest, "approved");
    assert!(decoded_bind(None, None).await.peer.caller.is_none());
    for field in [
        "incarnation",
        "spawn",
        "authority_epoch",
        "claim",
        "first_party",
        "origin",
        "approved_declarations_digest",
    ] {
        let mut incomplete = caller_attestation();
        incomplete.as_object_mut().unwrap().remove(field);
        let request = decoded_bind_with(None, None, json!({"caller":incomplete})).await;
        assert!(
            request.peer.caller.is_none(),
            "missing {field} must be unmarked"
        );
    }
}

#[tokio::test]
async fn reader_skew_caller_unknown_values_and_malformed_integers_never_grant() {
    let mut caller = caller_attestation();
    caller["claim"] = json!("future");
    caller["origin"] = json!("future");
    let request = decoded_bind_with(None, None, json!({"caller":caller})).await;
    let caller = request.peer.caller.unwrap();
    assert_eq!(caller.claim, subc_protocol::peer::CallerClaim::Unknown);
    assert_eq!(caller.origin, subc_protocol::peer::CallerOrigin::Other);
    for field in ["spawn", "authority_epoch"] {
        let mut malformed = caller_attestation();
        malformed[field] = json!(1_u64 << 53);
        let request = decoded_bind_with(None, None, json!({"caller":malformed})).await;
        assert!(
            request.peer.caller.is_none(),
            "unsafe {field} must be unmarked"
        );
    }
    let request = decoded_bind_with(None, None, json!({"caller":"malformed"})).await;
    assert!(request.peer.caller.is_none());
}

fn assert_route_bind_remains_exhaustively_destructurable() {
    // No catch-all is needed: caller remains a flattened companion key.
    let bind: ModuleControlRequest = serde_json::from_value(json!({
        "op":"route.bind", "route_channel":7, "epoch":1,
        "target":RouteTarget::ToolProvider { module_id:"provider".into() },
        "identity":BindIdentity::new("test", "reader"), "caller":caller_attestation()
    }))
    .unwrap();
    let ModuleControlRequest::RouteBind {
        route_channel,
        epoch,
        target: _,
        identity: _,
        principal: _,
        consumer_capabilities: _,
        role_versions: _,
        admission_facts: _,
        scope: _,
        call_mode: _,
    } = bind
    else {
        panic!("expected bind")
    };
    assert_eq!((route_channel, epoch), (7, 1));
}
