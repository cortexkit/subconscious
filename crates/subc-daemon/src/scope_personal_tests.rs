use super::*;
use subc_protocol::scope::SCOPE_PERSONAL_CAPABILITY;

#[test]
fn personal_scope_is_advertised_in_hello_ack_and_server_describe() {
    let handler = ControlHandler::default();
    let hello = Frame::build(FrameType::Hello, control_flags(), 0, 0, 77, vec![]).unwrap();
    let ack = handler
        .build_hello_ack(&hello, PROTOCOL_VERSION, "probe")
        .unwrap();
    assert!(parse_ack(&ack)
        .subc_capabilities
        .iter()
        .any(|cap| cap == SCOPE_PERSONAL_CAPABILITY));

    let request = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        77,
        serde_json::to_vec(&ClientControlRequest::ServerDescribe {}).unwrap(),
    )
    .unwrap();
    let replies = handler.handle_server_describe(request).unwrap();
    let body: Value = serde_json::from_slice(&replies[0].body).unwrap();
    assert!(body["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|cap| cap == SCOPE_PERSONAL_CAPABILITY));
}

fn personal_chat() -> ScopeRecord {
    head("chat", 1)
        .with_attributes(ScopeAttributes::new().with_personal(true))
        .with_carriers(vec![carrier(AFT, Some(&[PLEXUS]))])
}

async fn personal_rig(provides: &[&str]) -> Rig {
    let mut rig = rig_with_target_capabilities(provides).await;
    rig.handler = rig
        .handler
        .clone()
        .with_scope_authority_owners(vec![])
        .with_personal_scope_owners(vec![OWNER.into()]);
    rig.sync(vec![
        personal_chat(),
        head("managed", 1).with_carriers(vec![carrier(AFT, Some(&[PLEXUS]))]),
    ])
    .await;
    rig
}

#[tokio::test]
async fn personal_scope_false_refuses_the_whole_sync_or_apply() {
    let rig = personal_rig(&[]).await;
    let record =
        json!({"ref": "chat", "scope_epoch": 2, "kind": "head", "attributes": {"personal": false}});
    for request in [
        json!({"op": "scope.sync", "generation": 2, "scopes": [record.clone()]}),
        json!({"op": "scope.apply", "generation": 2, "upsert": [record], "end": []}),
    ] {
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            77,
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        let replies = rig
            .handler
            .handle_control_frame(&rig.owner, frame)
            .await
            .unwrap();
        assert_eq!(parse_error(&replies[0])["code"], "invalid_control_body");
    }
    let stamp = rig
        .handler
        .scopes
        .read()
        .unwrap()
        .describe(
            &Principal::Reserved {
                module_id: OWNER.into(),
            },
            "chat",
        )
        .stamp
        .unwrap();
    assert_eq!(stamp.scope_epoch, 1);
    assert_eq!(stamp.attributes.personal, Some(true));
}

#[tokio::test]
async fn personal_scope_refuses_older_targets_and_readers_without_hiding_managed_scopes() {
    for opts_in in [false, true] {
        let caps: &[&str] = if opts_in {
            &[SCOPE_PERSONAL_CAPABILITY]
        } else {
            &[]
        };
        let mut rig = personal_rig(caps).await;
        let selector = rig.selector("chat", Some(1));
        if opts_in {
            let bound = rig.bound(Some(AFT), PLEXUS, Some(selector)).await;
            let stamp = bound.stamp().unwrap();
            assert_eq!(stamp.attributes.personal, Some(true));
            assert!(!stamp.owner_authorized);
        } else {
            assert_eq!(
                rig.refused(Some(AFT), PLEXUS, Some(selector)).await,
                error_codes::TARGET_PERSONAL_UNSUPPORTED
            );
            assert!(rig.modules.get_mut(PLEXUS).unwrap().1.try_recv().is_err());
        }
        let reply = call(
            &rig.handler,
            &rig.modules[PLEXUS].0,
            &ModuleControlRequestFromModule::ScopeDescribe {
                owner: Principal::Reserved {
                    module_id: OWNER.into(),
                },
                scope_ref: "chat".into(),
            },
        )
        .await;
        if opts_in {
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(body["scope"]["attributes"]["personal"], true);
        } else {
            assert_eq!(
                parse_error(&reply)["code"],
                error_codes::SCOPE_PERSONAL_UNSUPPORTED
            );
        }
        let selector = rig.selector("managed", Some(1));
        let managed = rig.bound(Some(AFT), PLEXUS, Some(selector)).await;
        let body: Value = serde_json::from_slice(&managed.bind.body).unwrap();
        assert!(body["scope"].get("attributes").is_none());
    }
}

#[tokio::test]
async fn personal_scope_rechecks_the_replacement_relay_endpoint() {
    use std::future::Future;
    let mut rig = personal_rig(&[SCOPE_PERSONAL_CAPABILITY]).await;
    let (client, mut client_rx, frame) =
        rig.open_frame(Some(AFT), PLEXUS, Some(rig.selector("chat", Some(1))));
    // Hold the open between admission and the relay's endpoint capture.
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
        .unwrap()
        .unwrap();
    assert_eq!(
        parse_error(&replies[0])["code"],
        error_codes::TARGET_PERSONAL_UNSUPPORTED
    );
    assert!(replacement_rx.try_recv().is_err());
    assert_eq!(rig.forwarding.reserved_route_count().unwrap(), (0, 0));
}

#[tokio::test]
async fn personal_scope_catalog_capability_cannot_be_added_or_removed_in_place() {
    for opts_in in [false, true] {
        let caps: &[&str] = if opts_in {
            &[SCOPE_PERSONAL_CAPABILITY]
        } else {
            &[]
        };
        let other_caps: &[&str] = if opts_in {
            &[]
        } else {
            &[SCOPE_PERSONAL_CAPABILITY]
        };
        let rig = personal_rig(caps).await;
        let updated = capability_manifest(PLEXUS, other_caps, &[]);
        let reply = call(
            &rig.handler,
            &rig.modules[PLEXUS].0,
            &ModuleControlRequestFromModule::CatalogUpdate {
                provides: updated.provides,
                capabilities: updated.capabilities,
                ready: None,
            },
        )
        .await;
        assert_eq!(
            parse_error(&reply)["code"],
            error_codes::CATALOG_UPDATE_FROZEN_CAPABILITY
        );
    }
}
