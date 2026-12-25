use super::*;
use subc_protocol::scope::ScopeAttributes;

fn run_scope(delegates: bool) -> ScopeRecord {
    ScopeRecord::new("s", 1, ScopeKind::Ephemeral)
        .with_carriers(vec![carrier(AFT, None)])
        .with_attributes(
            ScopeAttributes::new()
                .with_agent_id(Some("agent-1".into()))
                .with_run_id(Some("run:7".into()))
                .with_delegates(delegates),
        )
        .with_expires_at_ms(Some(2_000))
}

fn flow_scope() -> ScopeRecord {
    ScopeRecord::new("s", 1, ScopeKind::Ephemeral)
        .with_carriers(vec![carrier(AFT, None)])
        .with_attributes(ScopeAttributes::new().with_flow_id(Some("flow:7".into())))
        .with_expires_at_ms(Some(2_000))
}

async fn call_mode_rig(provides: &[&str]) -> Rig {
    let mut rig = rig_with_target_capabilities(provides).await;
    rig.handler = rig.handler.clone().with_wall_clock(|| 1_000);
    rig
}

fn bind_snapshot(bind: &Frame) -> Value {
    let mut body: Value = serde_json::from_slice(&bind.body).unwrap();
    // Route allocation and temporary directory names vary between opens; the
    // remaining wire fields must match the fixture, including omitted fields.
    body["route_channel"] = serde_json::json!(1);
    body["epoch"] = serde_json::json!(1);
    body["identity"]["project_root"] = serde_json::json!("/project");
    body
}

fn assert_golden(bind: &Frame, golden: &str) {
    let expected: Value = serde_json::from_str(golden).unwrap();
    assert_eq!(bind_snapshot(bind), expected);
}

fn installed_flow_scope() -> ScopeRecord {
    flow_scope().with_attributes(
        ScopeAttributes::new()
            .with_flow_id(Some("flow:7".into()))
            .with_flow_version(Some(3))
            .with_flow_code_hash(Some("a".repeat(64)))
            .with_flow_install_id(Some("install:7".into())),
    )
}

fn expected_flow_attributes(supported: bool) -> Value {
    if supported {
        serde_json::json!({
            "flow_id": "flow:7", "flow_version": 3,
            "flow_code_hash": "a".repeat(64), "flow_install_id": "install:7"
        })
    } else {
        serde_json::json!({"flow_id": "flow:7"})
    }
}

#[tokio::test]
async fn flow_identity_bind_stamp_is_gated_by_target_capability() {
    for provides in [
        vec![subc_protocol::scope::FLOW_SCOPES_CAPABILITY],
        vec![CALL_MODES_CAPABILITY],
        vec![
            CALL_MODES_CAPABILITY,
            subc_protocol::scope::FLOW_IDENTITY_SCOPES_CAPABILITY,
        ],
    ] {
        let mut rig = call_mode_rig(&provides).await;
        rig.sync(vec![installed_flow_scope()]).await;
        let route = rig
            .bound(Some(AFT), PLEXUS, Some(rig_selector("s", Some(1))))
            .await;
        assert!(rig.live(&route));
        let body: Value = serde_json::from_slice(&route.bind.body).unwrap();
        assert_eq!(
            body["scope"]["attributes"],
            expected_flow_attributes(
                provides.contains(&subc_protocol::scope::FLOW_IDENTITY_SCOPES_CAPABILITY)
            )
        );
    }
}

#[tokio::test]
async fn flow_identity_describe_reply_is_gated_by_caller_capability() {
    for provides in [
        vec![],
        vec![CALL_MODES_CAPABILITY],
        vec![subc_protocol::scope::FLOW_IDENTITY_SCOPES_CAPABILITY],
    ] {
        let mut rig = call_mode_rig(&provides).await;
        rig.sync(vec![installed_flow_scope()]).await;
        let request = ModuleControlRequestFromModule::ScopeDescribe {
            owner: Principal::Reserved {
                module_id: OWNER.into(),
            },
            scope_ref: "s".into(),
        };
        let reply = call(&rig.handler, &rig.modules[PLEXUS].0, &request).await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(
            body["scope"]["attributes"],
            expected_flow_attributes(
                provides.contains(&subc_protocol::scope::FLOW_IDENTITY_SCOPES_CAPABILITY)
            )
        );
        let legacy = call(&rig.handler, &rig.owner, &request).await;
        let body: Value = serde_json::from_slice(&legacy.body).unwrap();
        assert_eq!(body["scope"]["attributes"], expected_flow_attributes(false));
    }
}

#[tokio::test]
async fn on_behalf_of_agent_bind_stamp_bytes_are_gated_by_target_capability() {
    for provides in [
        vec![],
        vec![CALL_MODES_CAPABILITY],
        vec![subc_protocol::scope::SCOPE_ON_BEHALF_OF_CAPABILITY],
    ] {
        let mut rig = call_mode_rig(&provides).await;
        rig.sync(vec![session(1).with_attributes(
            ScopeAttributes::new().with_on_behalf_of_agent(Some("head-agent".into())),
        )])
        .await;
        let route = rig
            .bound(Some(AFT), PLEXUS, Some(rig_selector("s", Some(1))))
            .await;
        assert!(rig.live(&route));
        let body: Value = serde_json::from_slice(&route.bind.body).unwrap();
        let expected = if provides.contains(&subc_protocol::scope::SCOPE_ON_BEHALF_OF_CAPABILITY) {
            serde_json::json!({"on_behalf_of_agent": "head-agent"})
        } else {
            serde_json::json!({})
        };
        assert_eq!(
            body["scope"]
                .get("attributes")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
            expected
        );
        assert_eq!(
            std::str::from_utf8(&route.bind.body)
                .unwrap()
                .contains(r#""on_behalf_of_agent":"head-agent""#),
            provides.contains(&subc_protocol::scope::SCOPE_ON_BEHALF_OF_CAPABILITY),
        );
        assert!(body["scope"]["attributes"].get("agent_id").is_none());
        assert!(body["scope"]["attributes"].get("delegates").is_none());
    }
}

#[tokio::test]
async fn on_behalf_of_agent_describe_reply_bytes_are_gated_by_caller_capability() {
    for provides in [
        vec![],
        vec![CALL_MODES_CAPABILITY],
        vec![subc_protocol::scope::SCOPE_ON_BEHALF_OF_CAPABILITY],
    ] {
        let mut rig = call_mode_rig(&provides).await;
        rig.sync(vec![ScopeRecord::new("s", 1, ScopeKind::Worker)
            .with_attributes(
                ScopeAttributes::new().with_on_behalf_of_agent(Some("head-agent".into())),
            )])
        .await;
        let request = ModuleControlRequestFromModule::ScopeDescribe {
            owner: Principal::Reserved {
                module_id: OWNER.into(),
            },
            scope_ref: "s".into(),
        };
        let reply = call(&rig.handler, &rig.modules[PLEXUS].0, &request).await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        let supported = provides.contains(&subc_protocol::scope::SCOPE_ON_BEHALF_OF_CAPABILITY);
        let expected = if supported {
            serde_json::json!({"on_behalf_of_agent": "head-agent"})
        } else {
            serde_json::json!({})
        };
        assert_eq!(body["scope"]["kind"], "worker");
        assert_eq!(
            body["scope"]
                .get("attributes")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
            expected
        );
        assert_eq!(
            std::str::from_utf8(&reply.body)
                .unwrap()
                .contains(r#""on_behalf_of_agent":"head-agent""#),
            supported
        );
        let decoded: ModuleControlResponseToModule = serde_json::from_slice(&reply.body).unwrap();
        let ModuleControlResponseToModule::ScopeDescribe {
            scope: Some(stamp), ..
        } = decoded
        else {
            panic!("live scope.describe reply");
        };
        assert_eq!(
            stamp.attributes.on_behalf_of_agent.as_deref(),
            supported.then_some("head-agent")
        );

        // Even the scope owner must declare reader support; ownership is not a capability.
        let legacy = call(&rig.handler, &rig.owner, &request).await;
        assert_eq!(legacy.header.ty, FrameType::Response);
        assert!(!std::str::from_utf8(&legacy.body)
            .unwrap()
            .contains("on_behalf_of_agent"));
        let (direct, _rx) = wide_ctx(999);
        let refused = call(&rig.handler, &direct, &request).await;
        assert_eq!(refused.header.ty, FrameType::Error);
        assert_eq!(parse_error(&refused)["code"], "not_registered");
        assert!(!std::str::from_utf8(&refused.body)
            .unwrap()
            .contains("on_behalf_of_agent"));
    }
}

#[tokio::test]
async fn on_behalf_of_agent_changes_close_live_routes() {
    for delta in [false, true] {
        let mut rig = call_mode_rig(&[subc_protocol::scope::SCOPE_ON_BEHALF_OF_CAPABILITY]).await;
        rig.sync(vec![session(1)]).await;
        for (generation, agent) in [(2, Some("head")), (3, Some("other-head")), (4, None)] {
            let mut route = rig
                .bound(Some(AFT), PLEXUS, Some(rig_selector("s", Some(1))))
                .await;
            let changed = session(1).with_attributes(
                ScopeAttributes::new().with_on_behalf_of_agent(agent.map(str::to_string)),
            );
            if delta {
                let reply = call(
                    &rig.handler,
                    &rig.owner,
                    &ModuleControlRequestFromModule::ScopeApply {
                        generation,
                        upsert: vec![changed],
                        end: vec![],
                    },
                )
                .await;
                assert_eq!(reply.header.ty, FrameType::Response);
            } else {
                rig.sync(vec![changed]).await;
            }
            assert_eq!(
                route.closed_reason(),
                RouteCloseReason::ScopeDelegationChanged
            );
            assert!(!rig.live(&route));
            let goodbye = rig.modules.get_mut(PLEXUS).unwrap().1.try_recv().unwrap();
            assert_eq!(goodbye.frame.header.ty, FrameType::Goodbye);
        }
    }
}

#[tokio::test]
async fn call_modes_declarer_stamps_classic_codemode_flow_and_deadlines() {
    for (record, mode) in [
        (None, "classic"),
        (Some(session(1).with_expires_at_ms(Some(2_000))), "classic"),
        (Some(run_scope(false)), "codemode"),
        (Some(flow_scope()), "flow"),
    ] {
        let mut rig = call_mode_rig(&[CALL_MODES_CAPABILITY]).await;
        let scoped = record.is_some();
        if let Some(record) = record {
            rig.sync(vec![record]).await;
        }
        let route = rig
            .bound(
                Some(AFT),
                PLEXUS,
                scoped.then(|| rig_selector("s", Some(1))),
            )
            .await;
        assert!(rig.live(&route));
        let body: Value = serde_json::from_slice(&route.bind.body).unwrap();
        assert_eq!(body["call_mode"], mode);
        if scoped {
            assert_eq!(body["scope"]["expires_at_ms"], 2_000);
            assert_eq!(route.stamp().unwrap().expires_at_ms, Some(2_000));
        } else {
            assert!(body.get("scope").is_none());
        }
    }
}

#[tokio::test]
async fn call_modes_legacy_scoped_binds_match_golden_without_new_fields() {
    for (provides, record, golden) in [
        (
            vec![],
            None,
            include_str!("../tests/golden/route_bind_legacy_unscoped.json"),
        ),
        (
            vec!["agent-run-scopes/v1"],
            Some(run_scope(false)),
            include_str!("../tests/golden/route_bind_legacy_run.json"),
        ),
        (
            vec!["flow-scopes/v1"],
            Some(flow_scope()),
            include_str!("../tests/golden/route_bind_legacy_flow.json"),
        ),
    ] {
        let mut rig = call_mode_rig(&provides).await;
        let scoped = record.is_some();
        if let Some(record) = record {
            rig.sync(vec![record]).await;
        }
        let route = rig
            .bound(
                Some(AFT),
                PLEXUS,
                scoped.then(|| rig_selector("s", Some(1))),
            )
            .await;
        assert!(rig.live(&route));
        assert_golden(&route.bind, golden);
    }
}

#[tokio::test]
async fn call_modes_declarer_run_bind_matches_golden_and_describe_returns_deadline() {
    let mut rig = call_mode_rig(&[CALL_MODES_CAPABILITY]).await;
    rig.sync(vec![run_scope(false)]).await;
    let route = rig
        .bound(Some(AFT), PLEXUS, Some(rig_selector("s", Some(1))))
        .await;
    assert_golden(
        &route.bind,
        include_str!("../tests/golden/route_bind_declarer_run.json"),
    );
    let reply = call(
        &rig.handler,
        &rig.owner,
        &ModuleControlRequestFromModule::ScopeDescribe {
            owner: Principal::Reserved {
                module_id: OWNER.into(),
            },
            scope_ref: "s".into(),
        },
    )
    .await;
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["scope"]["expires_at_ms"], 2_000);
    assert_eq!(body["scope"]["attributes"]["run_id"], "run:7");
}

#[tokio::test]
async fn call_modes_delegating_run_admitted_to_declarer() {
    let mut rig = call_mode_rig(&[CALL_MODES_CAPABILITY]).await;
    rig.sync(vec![run_scope(true)]).await;
    let route = rig
        .bound(Some(AFT), PLEXUS, Some(rig_selector("s", Some(1))))
        .await;
    assert!(rig.live(&route));
    let body: Value = serde_json::from_slice(&route.bind.body).unwrap();
    assert_eq!(body["call_mode"], "codemode");
    assert_eq!(body["scope"]["attributes"]["delegates"], true);
}

#[tokio::test]
async fn call_modes_delegating_run_refused_at_admission_before_reservation() {
    let mut rig = call_mode_rig(&["agent-run-scopes/v1"]).await;
    rig.sync(vec![run_scope(true)]).await;
    let (client, _client_rx, frame) =
        rig.open_frame(Some(AFT), PLEXUS, Some(rig_selector("s", Some(1))));
    // Filling the response queue proves that refusal occurs before reservation,
    // rather than merely observing the same refusal from the relay re-check.
    for _ in 0..64 {
        client.egress.try_send(route_bind_ack(1)).unwrap();
    }
    let replies = tokio::time::timeout(
        Duration::from_millis(100),
        rig.handler.handle_control_frame(&client, frame),
    )
    .await
    .expect("delegating runs must be refused at admission")
    .unwrap();
    let body = parse_error(&replies[0]);
    assert_eq!(body["code"], error_codes::TARGET_AGENT_RUN_UNSUPPORTED);
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("delegating Fonso authority"));
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains(CALL_MODES_CAPABILITY));
    assert!(rig.modules.get_mut(PLEXUS).unwrap().1.try_recv().is_err());
    assert_eq!(rig.forwarding.reserved_route_count().unwrap(), (0, 0));
}

async fn relay_to_legacy_replacement(delegates: bool) {
    use std::future::Future;

    let mut rig = call_mode_rig(&[CALL_MODES_CAPABILITY]).await;
    rig.sync(vec![run_scope(delegates)]).await;
    let (client, mut client_rx, frame) =
        rig.open_frame(Some(AFT), PLEXUS, Some(rig_selector("s", Some(1))));
    // Pause after admission by exhausting response permits. The relay must use
    // the replacement's legacy declaration, not the admitted module's modes.
    for _ in 0..64 {
        client.egress.try_send(route_bind_ack(1)).unwrap();
    }
    let handler = rig.handler.clone();
    let mut open = Box::pin(handler.handle_control_frame(&client, frame));
    std::future::poll_fn(|cx| {
        assert!(open.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(rig.forwarding.reserved_route_count().unwrap(), (0, 0));
    rig.handler
        .cleanup_connection(rig.modules[PLEXUS].0.connection_id)
        .unwrap();
    let (replacement, mut replacement_rx) = wide_ctx(200);
    hello_via_sink(
        &rig.handler,
        &replacement,
        &mut replacement_rx,
        hello_with_capabilities(PLEXUS, 200, &["agent-run-scopes/v1"]),
    )
    .await;
    while client_rx.try_recv().is_ok() {}
    if delegates {
        let replies = tokio::time::timeout(Duration::from_secs(2), open)
            .await
            .expect("the delegating run is refused without awaiting an ack")
            .unwrap();
        let body = parse_error(&replies[0]);
        assert_eq!(body["code"], error_codes::TARGET_AGENT_RUN_UNSUPPORTED);
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("delegating Fonso authority"));
        assert!(
            replacement_rx.try_recv().is_err(),
            "no delegating bind reaches the legacy replacement"
        );
        assert_eq!(rig.forwarding.reserved_route_count().unwrap(), (0, 0));
    } else {
        let bind = tokio::select! {
            result = &mut open => panic!("non-delegating legacy bind refused: {result:?}"),
            outbound = tokio::time::timeout(Duration::from_secs(2), replacement_rx.recv()) => {
                outbound.expect("the replacement receives a bind").unwrap().frame
            }
        };
        assert_golden(
            &bind,
            include_str!("../tests/golden/route_bind_legacy_run.json"),
        );
        rig.handler
            .handle_control_frame(&replacement, route_bind_ack(bind.header.corr))
            .await
            .unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(2), open)
            .await
            .unwrap()
            .unwrap()
            .is_empty());
        let (channel, epoch) = published_route(&client_rx.recv().await.unwrap().frame);
        assert!(matches!(
            rig.forwarding
                .lookup_data_route(client.connection_id, channel, epoch)
                .unwrap(),
            DataRoute::Client(DataRouteState::Bound(_))
        ));
        assert_eq!(rig.forwarding.reserved_route_count().unwrap(), (0, 0));
    }
    assert!(rig.modules.get_mut(PLEXUS).unwrap().1.try_recv().is_err());
}

#[tokio::test]
async fn call_modes_relay_legacy_run_omits_new_fields_from_admission_declarer() {
    relay_to_legacy_replacement(false).await;
}

#[tokio::test]
async fn call_modes_relay_delegating_run_refused_and_reservation_released() {
    relay_to_legacy_replacement(true).await;
}

/// A codemode run registered for a worker: attributed to its head Fonso, but
/// carrying no agent_id and so none of that Fonso's authority.
fn worker_run_scope() -> ScopeRecord {
    ScopeRecord::new("s", 1, ScopeKind::Ephemeral)
        .with_carriers(vec![carrier(AFT, None)])
        .with_attributes(
            ScopeAttributes::new()
                .with_on_behalf_of_agent(Some("head-agent".into()))
                .with_run_id(Some("run:7".into())),
        )
        .with_expires_at_ms(Some(2_000))
}

#[tokio::test]
async fn worker_run_bind_refused_unless_target_declares_worker_runs() {
    for provides in [
        vec![],
        vec![CALL_MODES_CAPABILITY],
        vec![subc_protocol::scope::AGENT_RUN_SCOPES_CAPABILITY],
        vec![
            CALL_MODES_CAPABILITY,
            subc_protocol::scope::AGENT_RUN_SCOPES_CAPABILITY,
            subc_protocol::scope::SCOPE_ON_BEHALF_OF_CAPABILITY,
        ],
    ] {
        let mut rig = call_mode_rig(&provides).await;
        rig.sync(vec![worker_run_scope()]).await;
        let (client, _client_rx, frame) =
            rig.open_frame(Some(AFT), PLEXUS, Some(rig_selector("s", Some(1))));
        let replies = tokio::time::timeout(
            Duration::from_secs(2),
            rig.handler.handle_control_frame(&client, frame),
        )
        .await
        .expect("a worker run is refused without awaiting an ack")
        .unwrap();
        let body = parse_error(&replies[0]);
        assert_eq!(
            body["code"],
            error_codes::TARGET_AGENT_RUN_UNSUPPORTED,
            "provides={provides:?}"
        );
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("worker-runs/v1"));
        assert!(
            rig.modules.get_mut(PLEXUS).unwrap().1.try_recv().is_err(),
            "no worker-run bind reaches a target that did not declare worker-runs/v1"
        );
        assert_eq!(rig.forwarding.reserved_route_count().unwrap(), (0, 0));
    }
}

#[tokio::test]
async fn worker_run_bind_admitted_to_worker_runs_declarer_with_attribution_only() {
    // Neither call-modes/v1 nor scope-on-behalf-of/v1: the declaration alone
    // must deliver the mode and the run's only attribution.
    for provides in [
        vec![subc_protocol::scope::WORKER_RUNS_CAPABILITY],
        vec![CALL_MODES_CAPABILITY, subc_protocol::scope::WORKER_RUNS_CAPABILITY],
    ] {
        let mut rig = call_mode_rig(&provides).await;
        rig.sync(vec![worker_run_scope()]).await;
        let route = rig
            .bound(Some(AFT), PLEXUS, Some(rig_selector("s", Some(1))))
            .await;
        assert!(rig.live(&route));
        let body: Value = serde_json::from_slice(&route.bind.body).unwrap();
        assert_eq!(body["call_mode"], "codemode", "provides={provides:?}");
        assert_eq!(
            body["scope"]["attributes"],
            serde_json::json!({"on_behalf_of_agent": "head-agent", "run_id": "run:7"})
        );
        assert!(body["scope"]["attributes"].get("agent_id").is_none());
        assert!(body["scope"]["attributes"].get("delegates").is_none());
        let stamp = route.stamp().unwrap();
        assert!(stamp.attributes.agent_id.is_none());
        assert_eq!(
            stamp.attributes.on_behalf_of_agent.as_deref(),
            Some("head-agent")
        );
    }
}

const HOOKS: &str = "step-transform-provider/v2";

/// The rig's ordinary open, with a selection of roles.
fn open_with_roles(
    rig: &mut Rig,
    roles: &[(&str, &str)],
) -> (RouteCtx, mpsc::Receiver<crate::router::OutboundFrame>, Frame) {
    let (client, client_rx, frame) =
        rig.open_frame(Some(AFT), PLEXUS, Some(rig_selector("s", Some(1))));
    let mut body: Value = serde_json::from_slice(&frame.body).unwrap();
    body["role_versions"] = roles.iter().copied().collect();
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        frame.header.corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    (client, client_rx, frame)
}

#[tokio::test]
async fn a_programs_run_reaches_the_hooks_of_a_module_that_knows_no_runs() {
    for (record, attributes) in [
        (
            run_scope(false),
            serde_json::json!({"agent_id": "agent-1", "run_id": "run:7"}),
        ),
        (
            run_scope(true),
            serde_json::json!({"agent_id": "agent-1", "run_id": "run:7", "delegates": true}),
        ),
        // A module that doesn't read `on_behalf_of_agent` doesn't get it, on this route either.
        (worker_run_scope(), serde_json::json!({"run_id": "run:7"})),
    ] {
        let mut rig = call_mode_rig(&[HOOKS]).await;
        rig.sync(vec![record]).await;
        let (client, mut client_rx, frame) =
            open_with_roles(&mut rig, &[("step-transform-provider", "v2")]);
        let handler = rig.handler.clone();
        let mut open = Box::pin(handler.handle_control_frame(&client, frame));
        let module = rig.modules.get_mut(PLEXUS).unwrap();
        let bind = tokio::select! {
            result = &mut open => panic!("a hook route was refused: {:?}", parse_error(&result.unwrap()[0])),
            outbound = tokio::time::timeout(Duration::from_secs(2), module.1.recv()) => {
                outbound.expect("the hooks' module receives a bind").unwrap().frame
            }
        };
        let body: Value = serde_json::from_slice(&bind.body).unwrap();
        assert_eq!(
            body["role_versions"],
            serde_json::json!({"step-transform-provider": "v2"})
        );
        assert_eq!(body["scope"]["attributes"], attributes);
        assert!(body.get("call_mode").is_none(), "{body}");
        rig.handler
            .handle_control_frame(&module.0, route_bind_ack(bind.header.corr))
            .await
            .unwrap();
        assert!(open.await.unwrap().is_empty(), "the bind's ack answers the open");
        published_route(&client_rx.recv().await.unwrap().frame);
    }
}

#[tokio::test]
async fn a_route_that_can_carry_a_programs_tool_calls_still_needs_the_run_capabilities() {
    for (provides, roles) in [
        // The module has hooks, but the route is for more than them, or for something else.
        (vec![HOOKS], vec![]),
        (vec![HOOKS], vec![("tool-provider", "v1")]),
        (
            vec![HOOKS],
            vec![("step-transform-provider", "v2"), ("tool-provider", "v1")],
        ),
        (vec![HOOKS], vec![("step-transform-provider", "v1")]),
        // The route is for hooks, but the module doesn't say that it has any of this version.
        (vec![], vec![("step-transform-provider", "v2")]),
        (
            vec!["step-transform-provider/v1"],
            vec![("step-transform-provider", "v2")],
        ),
    ] {
        for record in [run_scope(false), run_scope(true), worker_run_scope()] {
            let mut rig = call_mode_rig(&provides).await;
            rig.sync(vec![record]).await;
            let (client, _client_rx, frame) = open_with_roles(&mut rig, &roles);
            let replies = tokio::time::timeout(
                Duration::from_secs(2),
                rig.handler.handle_control_frame(&client, frame),
            )
            .await
            .expect("refused without awaiting an ack")
            .unwrap();
            assert_eq!(
                parse_error(&replies[0])["code"],
                error_codes::TARGET_AGENT_RUN_UNSUPPORTED,
                "{provides:?} {roles:?}"
            );
            assert!(rig.modules.get_mut(PLEXUS).unwrap().1.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn a_hook_route_is_checked_again_against_the_module_that_gets_the_bind() {
    use std::future::Future;

    let mut rig = call_mode_rig(&[HOOKS]).await;
    rig.sync(vec![run_scope(false)]).await;
    let (client, mut client_rx, frame) =
        open_with_roles(&mut rig, &[("step-transform-provider", "v2")]);
    // The open is admitted and then waits for a place in the response queue. Meanwhile
    // the module comes back without hooks.
    for _ in 0..64 {
        client.egress.try_send(route_bind_ack(1)).unwrap();
    }
    let handler = rig.handler.clone();
    let mut open = Box::pin(handler.handle_control_frame(&client, frame));
    std::future::poll_fn(|cx| {
        assert!(open.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    rig.handler
        .cleanup_connection(rig.modules[PLEXUS].0.connection_id)
        .unwrap();
    let (replacement, mut replacement_rx) = wide_ctx(200);
    hello_via_sink(
        &rig.handler,
        &replacement,
        &mut replacement_rx,
        hello_with_capabilities(PLEXUS, 200, &[]),
    )
    .await;
    while client_rx.try_recv().is_ok() {}
    let replies = tokio::time::timeout(Duration::from_secs(2), open)
        .await
        .expect("refused without awaiting an ack")
        .unwrap();
    assert_eq!(
        parse_error(&replies[0])["code"],
        error_codes::TARGET_AGENT_RUN_UNSUPPORTED
    );
    assert!(replacement_rx.try_recv().is_err());
    assert_eq!(rig.forwarding.reserved_route_count().unwrap(), (0, 0));
}
