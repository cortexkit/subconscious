use serde_json::json;
use subc_protocol::call_mode::CALL_MODES_CAPABILITY;
use subc_protocol::scope::{
    SCOPE_BILLED_TO_PARENT_CAPABILITY, SCOPE_ON_BEHALF_OF_CAPABILITY, SCOPE_WORKDIR_CAPABILITY,
};

const BILLING_CAPS: &[&str] = &[
    SCOPE_BILLED_TO_PARENT_CAPABILITY,
    SCOPE_ON_BEHALF_OF_CAPABILITY,
    SCOPE_WORKDIR_CAPABILITY,
    CALL_MODES_CAPABILITY,
];

fn billing_parent(scope_ref: &str, attributes: ScopeAttributes) -> ScopeRecord {
    head(scope_ref, 1)
        .with_child_owners(vec![billing_principal(MAGIC)])
        .with_attributes(attributes)
}

fn billing_principal(module_id: &str) -> Principal {
    Principal::Reserved {
        module_id: module_id.into(),
    }
}

fn billed(scope_ref: &str, parent_ref: &str) -> ScopeRecord {
    ScopeRecord::new(scope_ref, 1, ScopeKind::Ephemeral)
        .with_parent(Some(ScopeParent::new(
            billing_principal(OWNER),
            parent_ref,
            1,
        )))
        .with_billed_to_parent(true)
}

fn billed_selector(scope_ref: &str) -> Option<ScopeSelector> {
    Some(ScopeSelector::new(
        billing_principal(MAGIC),
        scope_ref,
        Some(1),
    ))
}

async fn billing_describe(rig: &Rig, scope_ref: &str) -> ScopeStamp {
    let response = describe(&rig.handler, &rig.modules[PLEXUS].0, MAGIC, scope_ref).await;
    let ModuleControlResponseToModule::ScopeDescribe {
        scope: Some(stamp), ..
    } = response
    else {
        panic!("expected a live scope: {response:?}");
    };
    stamp
}

fn check_billing_stamp(
    stamp: &ScopeStamp,
    parent_state: ParentState,
    agent: Option<&str>,
    project: Option<&str>,
) {
    assert!(stamp.billed_to_parent);
    assert_eq!(stamp.parent_state, Some(parent_state));
    assert_eq!(stamp.attributes.on_behalf_of_agent.as_deref(), agent);
    assert_eq!(stamp.project_id.as_deref(), project);
    assert_eq!(stamp.attributes.agent_id, None);
    assert!(!stamp.attributes.delegates);
    assert_eq!(stamp.attributes.run_id, None);
    assert_eq!(stamp.attributes.flow_id, None);
    assert!(!stamp.owner_authorized);
}

fn body(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap()
}

#[tokio::test]
async fn billed_scope_wire_samples_from_daemon() {
    let mut rig = rig_with_target_capabilities(BILLING_CAPS).await;
    let (child, _rx) = module(&rig.handler, 5, MAGIC, Some(&nonce(MAGIC))).await;
    sync(&rig.handler, &child, 1, vec![]).await.unwrap();
    let upsert = ModuleControlRequestFromModule::ScopeApply {
        generation: 2,
        upsert: vec![
            billed("summary", "chat"),
            billed("worker-summary", "worker"),
            billed("quick-summary", "quick"),
        ],
        end: vec![],
    };
    let reply = call(&rig.handler, &child, &upsert).await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(body(&reply)["results"][0]["parent_state"], "pending");
    let upsert = json!({ "request": upsert, "response": body(&reply) });
    let pending = rig
        .refusal_body(Some(MAGIC), PLEXUS, billed_selector("summary"))
        .await;
    assert_eq!(pending["code"], error_codes::SCOPE_PARENT_PENDING);
    assert!(error_codes::is_retryable_route_open_refusal(
        &serde_json::from_value(pending.clone()).unwrap()
    ));
    check_billing_stamp(
        &billing_describe(&rig, "summary").await,
        ParentState::Pending,
        None,
        None,
    );

    let chat = billing_parent(
        "chat",
        ScopeAttributes::new()
            .with_agent_id(Some("agent-1".into()))
            .with_delegates(true),
    )
    .with_project_id(Some("project-1".into()));
    let worker = ScopeRecord::new("worker", 1, ScopeKind::Ephemeral)
        .with_child_owners(vec![billing_principal(MAGIC)])
        .with_attributes(
            ScopeAttributes::new()
                .with_on_behalf_of_agent(Some("agent-2".into()))
                .with_run_id(Some("run-1".into())),
        );
    let quick = billing_parent("quick", ScopeAttributes::new());
    let same =
        billing_parent("same", chat.attributes.clone()).with_project_id(chat.project_id.clone());
    rig.sync(vec![chat, worker, quick, same]).await;
    check_billing_stamp(
        &billing_describe(&rig, "summary").await,
        ParentState::Linked,
        Some("agent-1"),
        Some("project-1"),
    );
    let mut binds = Vec::new();
    let mut routes = Vec::new();
    for (scope_ref, agent, project) in [
        ("summary", Some("agent-1"), Some("project-1")),
        ("worker-summary", Some("agent-2"), None),
        ("quick-summary", None, None),
    ] {
        let route = rig
            .bound(Some(MAGIC), PLEXUS, billed_selector(scope_ref))
            .await;
        check_billing_stamp(&route.stamp().unwrap(), ParentState::Linked, agent, project);
        let bind = body(&route.bind);
        assert_eq!(bind["call_mode"], "classic");
        binds.push(bind);
        routes.push(route);
    }

    let reparent = ModuleControlRequestFromModule::ScopeApply {
        generation: 3,
        upsert: vec![billed("summary", "worker")],
        end: vec![],
    };
    let reply = call(&rig.handler, &child, &reparent).await;
    assert_eq!(
        body(&reply)["results"][0]["code"],
        error_codes::SCOPE_BILLING_IDENTITY_CHANGED
    );
    let refused_reparent = json!({ "request": reparent, "response": body(&reply) });
    let reply = call(
        &rig.handler,
        &child,
        &ModuleControlRequestFromModule::ScopeApply {
            generation: 4,
            upsert: vec![billed("summary", "same")],
            end: vec![],
        },
    )
    .await;
    assert_eq!(body(&reply)["results"][0]["parent_state"], "linked");
    assert_eq!(body(&reply)["results"][0]["outcome"], "updated");
    assert!(routes
        .iter_mut()
        .all(|route| rig.live(route) && route.untouched()));

    rig.sync(vec![]).await;
    for route in &mut routes {
        assert!(!rig.live(route));
        assert_eq!(route.closed_reason(), RouteCloseReason::ScopeParentEnded);
        assert_eq!(
            rig.modules
                .get_mut(PLEXUS)
                .unwrap()
                .1
                .try_recv()
                .unwrap()
                .frame
                .header
                .ty,
            FrameType::Goodbye
        );
    }
    let ended = rig
        .refusal_body(Some(MAGIC), PLEXUS, billed_selector("summary"))
        .await;
    assert_eq!(ended["code"], error_codes::SCOPE_PARENT_ENDED);
    assert!(!error_codes::is_retryable_route_open_refusal(
        &serde_json::from_value(ended.clone()).unwrap()
    ));
    check_billing_stamp(
        &billing_describe(&rig, "summary").await,
        ParentState::Ended,
        None,
        None,
    );

    let mut fixture = json!({
        "upsert": upsert,
        "bind_linked_agent_and_project": binds[0],
        "bind_linked_worker_parent": binds[1],
        "bind_linked_unnamed_parent": binds[2],
        "open_parent_pending": pending,
        "open_parent_ended": ended,
        "refused_reparent": refused_reparent,
    });
    normalize_billing_fixture(&mut fixture);
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/scope-billed-to-parent-v1/control.json");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        let rendered = serde_json::to_string_pretty(&fixture).unwrap() + "\n";
        std::fs::write(&path, rendered).unwrap();
    }
    // The members' order depends on the crates in the same build (`preserve_order`).
    let kept: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(kept, fixture);
}

fn normalize_billing_fixture(value: &mut Value) {
    match value {
        Value::Object(object) => object.values_mut().for_each(normalize_billing_fixture),
        Value::Array(values) => values.iter_mut().for_each(normalize_billing_fixture),
        Value::String(text) => {
            let name = match text.as_str() {
                OWNER => "session-owner",
                MAGIC => "summary-owner",
                PLEXUS => "provider",
                _ => return,
            };
            *text = name.into();
        }
        _ => {}
    }
}

#[tokio::test]
async fn billed_scope_bind_members_follow_each_targets_capabilities() {
    for (caps, billing, agent, project) in [
        (BILLING_CAPS, true, Some("agent-1"), Some("project-1")),
        (&[SCOPE_BILLED_TO_PARENT_CAPABILITY][..], true, None, None),
        (
            &[SCOPE_ON_BEHALF_OF_CAPABILITY, SCOPE_WORKDIR_CAPABILITY][..],
            false,
            Some("agent-1"),
            Some("project-1"),
        ),
        (&[][..], false, None, None),
    ] {
        let mut rig = rig_with_target_capabilities(caps).await;
        let (child, _rx) = module(&rig.handler, 5, MAGIC, Some(&nonce(MAGIC))).await;
        rig.sync(vec![billing_parent(
            "chat",
            ScopeAttributes::new().with_agent_id(Some("agent-1".into())),
        )
        .with_project_id(Some("project-1".into()))])
            .await;
        sync(&rig.handler, &child, 1, vec![billed("summary", "chat")])
            .await
            .unwrap();
        let route = rig
            .bound(Some(MAGIC), PLEXUS, billed_selector("summary"))
            .await;
        let bind = body(&route.bind);
        assert_eq!(
            bind["scope"].get("billed_to_parent"),
            billing.then_some(&Value::Bool(true))
        );
        assert_eq!(
            bind["scope"]["attributes"]["on_behalf_of_agent"].as_str(),
            agent
        );
        assert_eq!(bind["scope"]["project_id"].as_str(), project);
        assert_eq!(
            route.stamp().unwrap().parent_state,
            Some(ParentState::Linked)
        );
    }
}

#[tokio::test]
async fn billed_scope_resync_with_an_ended_parent_epoch_never_reaches_a_target() {
    for parent_first in [false, true] {
        let mut rig = rig_with_target_capabilities(BILLING_CAPS).await;
        let (child, _rx) = module(&rig.handler, 5, MAGIC, Some(&nonce(MAGIC))).await;
        let mut replacement = billing_parent(
            "chat",
            ScopeAttributes::new().with_agent_id(Some("agent-2".into())),
        );
        replacement.scope_epoch = 2;
        if parent_first {
            rig.sync(vec![replacement.clone()]).await;
        }
        let reply = sync(&rig.handler, &child, 1, vec![billed("summary", "chat")])
            .await
            .unwrap();
        let ModuleControlResponseToModule::ScopeSync { results, .. } = reply else {
            panic!("expected scope.sync reply")
        };
        let error = if parent_first {
            assert_eq!(
                results[0].code.as_deref(),
                Some(error_codes::SCOPE_PARENT_NOT_PERMITTED)
            );
            error_codes::SCOPE_NOT_LIVE
        } else {
            assert_eq!(results[0].parent_state, Some(ParentState::Pending));
            rig.sync(vec![replacement]).await;
            check_billing_stamp(
                &billing_describe(&rig, "summary").await,
                ParentState::Ended,
                None,
                None,
            );
            error_codes::SCOPE_PARENT_ENDED
        };
        assert_eq!(
            rig.refused(Some(MAGIC), PLEXUS, billed_selector("summary"))
                .await,
            error
        );
    }
}

#[tokio::test]
async fn billed_scope_parent_ending_after_capture_refuses_before_relay() {
    let mut rig = rig_with_target_capabilities(BILLING_CAPS).await;
    let (child, _rx) = module(&rig.handler, 5, MAGIC, Some(&nonce(MAGIC))).await;
    rig.sync(vec![billing_parent(
        "chat",
        ScopeAttributes::new().with_agent_id(Some("agent-1".into())),
    )])
    .await;
    sync(&rig.handler, &child, 1, vec![billed("summary", "chat")])
        .await
        .unwrap();
    let hold = Arc::new(tokio::sync::Barrier::new(2));
    let mut handler = rig.handler.clone();
    handler.route_bind_before_reservation_hold = Some(Arc::clone(&hold));
    let (ctx, _rx, frame) = rig.open_frame(Some(MAGIC), PLEXUS, billed_selector("summary"));
    let (reply, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(handler.handle_control_frame(&ctx, frame), async {
            hold.wait().await;
            rig.sync(vec![]).await;
            hold.wait().await;
        })
    })
    .await
    .expect("both sides of the route admission barrier finish");
    let reply = reply.unwrap();
    assert_eq!(reply.len(), 1);
    assert_eq!(parse_error(&reply[0])["code"], error_codes::SCOPE_CHANGED);
    assert!(rig.modules.get_mut(PLEXUS).unwrap().1.try_recv().is_err());
    assert_eq!(rig.forwarding.reserved_route_count().unwrap(), (0, 0));
    assert_eq!(
        rig.refused(Some(MAGIC), PLEXUS, billed_selector("summary"))
            .await,
        error_codes::SCOPE_PARENT_ENDED
    );
}

#[tokio::test]
async fn billed_scope_parent_ending_after_relay_refuses_at_commit() {
    let mut rig = rig_with_target_capabilities(BILLING_CAPS).await;
    let (child, _rx) = module(&rig.handler, 5, MAGIC, Some(&nonce(MAGIC))).await;
    rig.sync(vec![billing_parent(
        "chat",
        ScopeAttributes::new().with_agent_id(Some("agent-1".into())),
    )])
    .await;
    sync(&rig.handler, &child, 1, vec![billed("summary", "chat")])
        .await
        .unwrap();
    let hold = Arc::new(tokio::sync::Barrier::new(2));
    rig.handler = rig
        .handler
        .clone()
        .with_route_bind_relay_sent_hold(Arc::clone(&hold));
    let open = rig
        .relayed(Some(MAGIC), PLEXUS, billed_selector("summary"))
        .await;
    assert_eq!(
        body(&open.bind)["scope"]["attributes"]["on_behalf_of_agent"],
        "agent-1"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        hold.wait().await;
        rig.sync(vec![]).await;
        hold.wait().await;
    })
    .await
    .expect("both sides of the route relay barrier finish");
    rig.ack(&open).await;
    let replies = tokio::time::timeout(Duration::from_secs(2), open.task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(parse_error(&replies[0])["code"], error_codes::SCOPE_CHANGED);
    assert_eq!(rig.forwarding.reserved_route_count().unwrap(), (0, 0));
}
