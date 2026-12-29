use super::*;
use crate::config_gate::runtime::mark::MarkPublisher;
use crate::control::caller_attestation::ControlMarkPublisher;
use crate::spawn_authority::{entry_digest, MarkStatus, SpawnAuthorityRecord};
use subc_control::{ClaimMintReply, ClaimMintRequest};
use subc_protocol::peer::CallerOrigin;
use tokio::time::timeout;

const OPENER: &str = "opening-module";
const TARGET: &str = "attestation-target";

fn eligible(spawn: &SpawnAuthorityRecord) -> ModuleManifest {
    let entries: subc_protocol::provider_declarations::ProviderDeclarations =
        serde_json::from_value(json!({(TARGET): {"items": ["test"]}})).unwrap();
    spawn.set_development_daemon_for_test(true);
    spawn.initialize_origin(
        CallerOrigin::Development,
        [(
            TARGET.to_owned(),
            entry_digest(TARGET, &entries[TARGET]).unwrap(),
        )]
        .into(),
        Some(false),
    );
    let mut manifest = tool_manifest(OPENER, &[], &[]);
    manifest.hosts_third_party_code = Some(false);
    manifest.provider_declarations = Some(entries);
    manifest
}

fn nonce_for(rig: &Rig) -> subc_control::ConsumerIdentity {
    subc_control::ConsumerIdentity {
        module_id: OPENER.into(),
        launch_nonce: rig.handler.supervisor.spawn_nonce(OPENER).unwrap(),
    }
}

async fn waiters(record: &SpawnAuthorityRecord, count: usize) {
    timeout(Duration::from_secs(2), async {
        while record.attestation_waiter_count() != count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the opens must wait without reserving a bind");
}

#[tokio::test]
async fn caller_attestation_waits_for_delayed_hello_and_mark() {
    let rig = rig().await;
    let mut target = unsupervised_target(&rig, TARGET, &[CALLER_ATTESTATION_CAPABILITY]).await;
    let (mut primary, spawn, _module, _) = network_primary_with_hello(&rig, OPENER, false).await;
    let manifest = eligible(&spawn.authority);
    let before_hello = spawn.authority.mark_facts();
    let mut nonce_opener = Net::new(rig.router.clone()).await;
    nonce_opener
        .send(open_frame(TARGET, false, Some(nonce_for(&rig))))
        .await;
    waiters(&spawn.authority, 1).await;
    assert!(timeout(Duration::from_millis(300), next_bind(&mut target))
        .await
        .is_err());

    let hello = Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        3,
        serde_json::to_vec(&subc_protocol::ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest,
            protocol_ver: PROTOCOL_VERSION,
            control_ops: Some(vec![MODULE_CONTROL_OP_HEALTH_CHECK.into()]),
            launch_nonce: None,
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(primary.call(hello).await.header.ty, FrameType::HelloAck);
    // Image proof can evaluate the mark before HELLO freezes the hosting flag.
    // Finishing that check late must not decide the caller's mark.
    spawn
        .authority
        .set_unmarked_status(MarkStatus::NotEligible, before_hello);

    // Own claims require HELLO. Open one while the readiness mark is still due.
    primary
        .send(request(ClaimMintRequest::new(ClaimPurpose::SelfConnection)))
        .await;
    let reply = loop {
        let next = primary.recv().await.unwrap();
        if next.header.ty != FrameType::Request {
            break next;
        }
        // The supervisor can probe before claim.mint answers. Leave readiness
        // pending until both opens have reached the wait.
        assert_eq!(body(&next)["op"], "health.check");
    };
    assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
    let token = serde_json::from_slice::<ClaimMintReply>(&reply.body)
        .unwrap()
        .claim;
    let mut own = Net::new(rig.router.clone()).await;
    assert_eq!(
        own.call(request(ClaimPresentRequest::new(token)))
            .await
            .header
            .ty,
        FrameType::Response
    );
    own.send(open_frame(TARGET, false, None)).await;
    waiters(&spawn.authority, 2).await;
    assert!(timeout(Duration::from_millis(300), next_bind(&mut target))
        .await
        .is_err());
    assert!(ControlMarkPublisher((*rig.handler).clone()).activate(&spawn.authority));

    let mut own_seen = false;
    for _ in 0..2 {
        let bind = next_bind(&mut target).await;
        let caller = &body(&bind)["caller"];
        assert_eq!(caller["origin"], "development");
        if caller["claim"] == "own" {
            own_seen = true;
            assert_eq!(caller["first_party"], true);
            assert_eq!(caller["declaration"], json!({"items": ["test"]}));
        } else {
            assert_eq!(caller["claim"], "legacy");
            assert_eq!(caller["first_party"], false);
            assert!(caller.get("declaration").is_none());
        }
        ack(&mut target, &bind).await;
    }
    assert!(own_seen);
    assert_eq!(open_reply(&mut own).await.header.ty, FrameType::Response);
    assert_eq!(
        open_reply(&mut nonce_opener).await.header.ty,
        FrameType::Response
    );
}

#[tokio::test]
async fn caller_attestation_wait_expires_without_hello() {
    let rig = rig().await;
    let mut target = unsupervised_target(&rig, TARGET, &[CALLER_ATTESTATION_CAPABILITY]).await;
    let (_primary, spawn, _module, _) = network_primary_with_hello(&rig, OPENER, false).await;
    eligible(&spawn.authority);
    let mut opener = Net::new(rig.router.clone()).await;
    let start = tokio::time::Instant::now();
    opener
        .send(open_frame(TARGET, false, Some(nonce_for(&rig))))
        .await;
    waiters(&spawn.authority, 1).await;
    let bind = timeout(Duration::from_secs(6), next_bind(&mut target))
        .await
        .unwrap();
    assert!(start.elapsed() >= Duration::from_secs(5));
    let caller = &body(&bind)["caller"];
    assert_eq!(caller["origin"], "development");
    assert_eq!(caller["first_party"], false);
    assert!(caller.get("declaration").is_none());
    ack(&mut target, &bind).await;
    assert_eq!(open_reply(&mut opener).await.header.ty, FrameType::Response);
}

#[tokio::test]
async fn caller_attestation_wait_ends_on_refused_hello() {
    let rig = rig().await;
    let mut target = unsupervised_target(&rig, TARGET, &[CALLER_ATTESTATION_CAPABILITY]).await;
    let (mut primary, spawn, _module, _) = network_primary_with_hello(&rig, OPENER, false).await;
    let mut manifest = eligible(&spawn.authority);
    manifest.module_id = "wrong-module".into();
    let mut opener = Net::new(rig.router.clone()).await;
    opener
        .send(open_frame(TARGET, false, Some(nonce_for(&rig))))
        .await;
    waiters(&spawn.authority, 1).await;
    primary.send(hello_frame(manifest)).await;
    let bind = timeout(Duration::from_secs(2), next_bind(&mut target))
        .await
        .unwrap();
    assert_eq!(body(&bind)["caller"]["first_party"], false);
    ack(&mut target, &bind).await;
    assert_eq!(open_reply(&mut opener).await.header.ty, FrameType::Response);
}

#[tokio::test]
async fn caller_attestation_held_opens_leave_bind_capacity_free_and_refuse_on_exit() {
    let rig = rig().await;
    let mut target = unsupervised_target(&rig, TARGET, &[CALLER_ATTESTATION_CAPABILITY]).await;
    let (_primary, spawn, _module, _) = network_primary_with_hello(&rig, OPENER, false).await;
    eligible(&spawn.authority);
    let mut openers = Vec::new();
    for _ in 0..50 {
        openers.push(Net::new(rig.router.clone()).await);
    }
    for opener in &mut openers {
        opener
            .send(open_frame(TARGET, false, Some(nonce_for(&rig))))
            .await;
    }
    waiters(&spawn.authority, 50).await;

    let ping = Frame::build(FrameType::Ping, control_flags(), 0, 0, 2, Vec::new()).unwrap();
    let pong = timeout(Duration::from_secs(2), openers[0].call(ping))
        .await
        .unwrap();
    assert_eq!(pong.header.ty, FrameType::Pong);
    let mut direct = Net::new(rig.router.clone()).await;
    let (bind, reply) = timeout(
        Duration::from_secs(2),
        open(&mut direct, &mut target, TARGET, false),
    )
    .await
    .unwrap();
    assert!(bind.get("caller").is_none());
    assert_eq!(reply.header.ty, FrameType::Response);

    spawn.retire();
    timeout(Duration::from_secs(2), async {
        for opener in &mut openers {
            let reply = open_reply(opener).await;
            assert_eq!(reply.header.ty, FrameType::Error, "{}", text(&reply));
            assert_eq!(body(&reply)["code"], "registration_channel_closed");
            assert!(rig
                .handler
                .forwarding
                .route_authority_for_test(connection_of(&rig, opener))
                .is_empty());
        }
    })
    .await
    .unwrap();
    assert_eq!(spawn.authority.attestation_waiter_count(), 0);
    let (bind, reply) = timeout(
        Duration::from_secs(2),
        open(&mut direct, &mut target, TARGET, false),
    )
    .await
    .unwrap();
    assert!(bind.get("caller").is_none());
    assert_eq!(reply.header.ty, FrameType::Response);
}
