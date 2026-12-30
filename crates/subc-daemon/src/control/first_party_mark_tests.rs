//! What the first-party mark's activation and lowering publish, driven
//! through real server connections: the epoch fence, route closes, the
//! catalog, and the `caller` and `target` attestations. The gate's decision
//! of when to activate or lower is tested beside the gate.

use super::*;
use crate::config_gate::runtime::mark::MarkPublisher;
use crate::config_gate::runtime::{DeliverySpawn, RuntimeOwner};
use crate::control::caller_attestation::ControlMarkPublisher;
use crate::spawn_authority::SpawnAuthorityRecord;
use subc_protocol::peer::CallerOrigin;

fn publisher(rig: &Rig) -> ControlMarkPublisher {
    ControlMarkPublisher((*rig.handler).clone())
}

fn reserve_unstamped(
    owner: &RuntimeOwner,
    record: &Arc<SpawnAuthorityRecord>,
    origin: CallerOrigin,
    active: bool,
) -> DeliverySpawn {
    record.record_launch_origin(
        &owner.origin_rechecks,
        None,
        true,
        None,
        #[cfg(feature = "dev-placement")]
        None,
        Some(origin),
    );
    reserve_unstamped_delivery(owner, record, active)
}

fn reserve_unstamped_delivery(
    owner: &RuntimeOwner,
    record: &Arc<SpawnAuthorityRecord>,
    active: bool,
) -> DeliverySpawn {
    let spec = crate::supervise::ModuleSpec {
        module_id: record.module_id().into(),
        program: crate::config_gate::program::native_fixture_for_test(),
        script: None,
        args: vec![],
        env: vec![],
        reserved: false,
        reserved_prefixes: vec![],
        protocol: subc_control::ModuleProtocol::Subc,
        overlap: Default::default(),
        carry_containment: false,
    };
    let admission = owner.prepare_spawn(&spec).unwrap();
    owner
        .delivery_spawned_for_admission_in_slot(
            &spec.module_id,
            &admission,
            tokio::time::Instant::now(),
            Duration::from_secs(5),
            Duration::from_secs(5),
            active,
            Some(record.clone()),
        )
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn caller_attestation_not_ready_releases_held_and_later_opens() {
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    let rig = rig().await;
    owner.install_mark_publisher(Arc::new(publisher(&rig)));
    let (mut primary, spawn, _module, _) =
        network_primary_with_hello(&rig, "opening-module", false).await;
    let delivery = reserve_unstamped(&owner, &spawn.authority, CallerOrigin::Release, true);
    let mut target = unsupervised_target(&rig, "provider", &[CALLER_ATTESTATION_CAPABILITY]).await;
    let declaration = json!({"items": ["test"]});
    let mut manifest = tool_manifest("opening-module", &[], &[]);
    manifest.hosts_third_party_code = Some(false);
    manifest.provider_declarations =
        Some(serde_json::from_value(json!({"provider": declaration})).unwrap());
    let hello = subc_protocol::ModuleHelloBody {
        module_capabilities: None,
        resume_token: None,
        manifest,
        protocol_ver: PROTOCOL_VERSION,
        control_ops: Some(vec![MODULE_CONTROL_OP_HEALTH_CHECK.into()]),
        launch_nonce: None,
    };
    let hello = Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        3,
        serde_json::to_vec(&hello).unwrap(),
    )
    .unwrap();
    assert_eq!(primary.call(hello).await.header.ty, FrameType::HelloAck);
    owner.publish_image_proof(&delivery, true);

    let mint = request(subc_control::ClaimMintRequest::new(
        ClaimPurpose::SelfConnection,
    ));
    let corr = mint.header.corr;
    primary.send(mint).await;
    let claim = loop {
        let frame = primary.recv().await.unwrap();
        if frame.header.corr == corr
            && matches!(frame.header.ty, FrameType::Response | FrameType::Error)
        {
            assert_eq!(frame.header.ty, FrameType::Response, "{}", text(&frame));
            break serde_json::from_slice::<subc_control::ClaimMintReply>(&frame.body)
                .unwrap()
                .claim;
        }
    };
    let mut own = Net::new(rig.router.clone()).await;
    assert_eq!(
        own.call(request(ClaimPresentRequest::new(claim)))
            .await
            .header
            .ty,
        FrameType::Response
    );
    own.send(open_frame("provider", false, None)).await;
    let quick = Duration::from_millis(750);
    tokio::time::timeout(quick, async {
        while spawn.authority.attestation_waiter_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the open must wait before the first probe answer");

    // Deliver the probe result through the same gate path as the supervisor.
    owner.mark_not_ready(&delivery).unwrap();
    let first = tokio::time::timeout(quick, async {
        let bind = next_bind(&mut target).await;
        ack(&mut target, &bind).await;
        assert_eq!(open_reply(&mut own).await.header.ty, FrameType::Response);
        body(&bind)
    })
    .await
    .expect("a not-ready reply must release a held open");
    let (second, reply) =
        tokio::time::timeout(quick, open(&mut own, &mut target, "provider", false))
            .await
            .expect("a later open must not wait while the latest reply is not ready");
    assert_eq!(reply.header.ty, FrameType::Response);
    for bind in [first, second] {
        assert_eq!(bind["caller"]["first_party"], false, "{bind}");
        assert!(bind["caller"].get("declaration").is_none(), "{bind}");
    }

    owner.mark_ready(&delivery).unwrap();
    let (third, reply) =
        tokio::time::timeout(quick, open(&mut own, &mut target, "provider", false))
            .await
            .expect("an open after readiness must use the mark");
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(third["caller"]["first_party"], true, "{third}");
    assert_eq!(third["caller"]["declaration"], declaration);
}

#[tokio::test]
async fn origin_recheck_settings_poll_lowers_only_withdrawn_spawns_on_the_wire() {
    use crate::program_origin::unstamped::{
        self,
        tests::{component, release_test_sandbox, write_generation},
    };
    use crate::spawn_authority::CapturedProgram;
    use cortexkit_release_index::kept;
    use sha2::{Digest, Sha256};

    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::origin_recheck_settings_poll_lowers_only_withdrawn_spawns_on_the_wire"
    )) else {
        return;
    };
    let root = unstamped::release_index_root().unwrap();
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    let rig =
        super::super::claims::tests::rig_with(|handler| handler.with_config_runtime(owner.clone()))
            .await;
    let mut manifests = serde_json::Map::new();
    let mut programs = Vec::new();
    for id in ["withdrawn", "survivor"] {
        let path = sandbox.join(id);
        std::fs::write(&path, id).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let identity = subc_os::retained_file_identity(&file).unwrap();
        programs.push((
            id,
            CapturedProgram::read(&path, &path, &file, identity).unwrap(),
        ));
        manifests.insert(
            id.into(),
            component(json!("1.0.0"), id, &format!("{:x}", Sha256::digest(id))),
        );
    }
    let (generation, _) = write_generation(&root, &json!(manifests), true);
    kept::swap_current(&root, &generation).unwrap();
    let mut spawns = Vec::new();
    for (id, program) in programs {
        let (mut primary, registration, module, _) =
            network_primary_with_hello(&rig, id, false).await;
        let record = &registration.authority;
        let evidence = unstamped::derive_release(&root, &program).unwrap();
        record.record_launch_origin(
            &owner.origin_rechecks,
            Some(program),
            true,
            Some(evidence),
            #[cfg(feature = "dev-placement")]
            None,
            Some(CallerOrigin::Release),
        );
        let delivery = reserve_unstamped_delivery(&owner, record, true);
        let mut manifest = tool_manifest(id, &[CALLER_ATTESTATION_CAPABILITY], &[]);
        manifest.hosts_third_party_code = Some(false);
        manifest.provider_declarations =
            Some(serde_json::from_value(json!({"survivor":{"items":["one"]}})).unwrap());
        hello(&mut primary, manifest).await;
        owner.publish_image_proof(&delivery, true);
        owner.mark_ready(&delivery).unwrap();
        assert!(record.first_party());
        spawns.push((primary, registration, module));
    }
    let [(mut withdrawn, withdrawn_spawn, _withdrawn_module), (mut survivor, survivor_spawn, _survivor_module)] =
        spawns.try_into().ok().unwrap();
    let mut own = Net::new(rig.router.clone()).await;
    let claim =
        super::super::claims::tests::net_mint(&mut withdrawn, ClaimPurpose::SelfConnection).await;
    assert_eq!(
        own.call(request(ClaimPresentRequest::new(claim.claim)))
            .await
            .header
            .ty,
        FrameType::Response
    );
    let (before, _) = open(&mut own, &mut survivor, "survivor", false).await;
    assert_eq!(before["caller"]["first_party"], true);
    assert_eq!(before["caller"]["authority_epoch"], 0);
    assert_eq!(before["caller"]["declaration"], json!({"items":["one"]}));
    let mut modern = Net::new(rig.router.clone()).await;
    let mut legacy = Net::new(rig.router.clone()).await;
    for (opener, accepts) in [(&mut modern, true), (&mut legacy, false)] {
        let reply = open_declaring(opener, &mut withdrawn, "withdrawn", accepts).await;
        assert_eq!(body(&reply)["target"]["authority_epoch"], 0);
    }
    let mut unaffected = Net::new(rig.router.clone()).await;
    let (_, reply) = open(&mut unaffected, &mut survivor, "survivor", false).await;
    assert_eq!(body(&reply)["target"]["first_party"], true);

    let before_first_poll = unstamped::next_origin_read_sequence();
    let worker = rig.handler.spawn_config_delivery_worker().unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while survivor_spawn
            .authority
            .origin_recheck_input(before_first_poll, false, false)
            .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first settings poll must observe the original current");
    manifests.remove("withdrawn");
    let (withdrawal, _) = write_generation(&root, &json!(manifests), true);
    let before_swap = unstamped::next_origin_read_sequence();
    kept::swap_current(&root, &withdrawal).unwrap();
    for (opener, expected) in [
        (&mut modern, RouteCloseReason::AuthorityChanged),
        (&mut legacy, RouteCloseReason::Reload),
        (&mut own, RouteCloseReason::Reload),
    ] {
        let closed = tokio::time::timeout(Duration::from_secs(3), route_closed(opener))
            .await
            .expect("withdrawal must reach routes on the settings tick");
        assert_eq!(
            serde_json::from_value::<RouteCloseReason>(closed["reason"].clone()).unwrap(),
            expected
        );
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while survivor_spawn
            .authority
            .origin_recheck_input(before_swap, false, false)
            .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the same recheck must evaluate the survivor independently");
    assert_eq!(withdrawn_spawn.authority.epoch_for_test(), 1);
    assert_eq!(survivor_spawn.authority.epoch_for_test(), 0);
    assert_eq!(
        rig.handler
            .forwarding
            .route_authority_for_test(connection_of(&rig, &unaffected))
            .len(),
        1
    );
    let catalog = catalog_entry(&rig, "withdrawn").await;
    assert_eq!(catalog["origin"], "other");
    assert_eq!(catalog["first_party"], false);
    assert_eq!(catalog["approved_declarations"], json!({}));
    let (bind, reply) = open(&mut own, &mut survivor, "survivor", false).await;
    assert_eq!(bind["caller"]["origin"], "other");
    assert_eq!(bind["caller"]["authority_epoch"], 1);
    assert!(bind["caller"].get("declaration").is_none());
    assert_eq!(body(&reply)["target"]["first_party"], true);
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
}

/// When a spawn's origin becomes known.
#[derive(Clone, Copy, PartialEq)]
enum OriginFrom {
    /// From the image proof of its start.
    ImageProof,
    /// From the first kept release list, which appeared after its start.
    FirstList,
}

async fn assert_unstamped_image_wire(origin: CallerOrigin, proven: bool, ready_first: bool) {
    assert_unstamped_origin_wire(origin, proven, ready_first, OriginFrom::ImageProof).await;
}

async fn assert_unstamped_origin_wire(
    origin: CallerOrigin,
    proven: bool,
    ready_first: bool,
    from: OriginFrom,
) {
    use crate::spawn_authority::{declarations_digest, entry_digest, ApprovedDeclarations};

    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    let rig = rig().await;
    owner.install_mark_publisher(Arc::new(publisher(&rig)));
    let module_id = "pending-proof";
    let (mut caller, registration, _module, _) =
        network_primary_with_hello(&rig, module_id, false).await;
    let (mut target, _target_spawn, _target_module) =
        supervised_target(&rig, "proof-provider", &[CALLER_ATTESTATION_CAPABILITY]).await;
    let delivery = match from {
        OriginFrom::ImageProof => reserve_unstamped(&owner, &registration.authority, origin, true),
        OriginFrom::FirstList => {
            let record = &registration.authority;
            record.record_launch_origin(
                &owner.origin_rechecks,
                None,
                true,
                None,
                #[cfg(feature = "dev-placement")]
                None,
                None,
            );
            record.await_first_release_list();
            let delivery = reserve_unstamped_delivery(&owner, record, true);
            owner.publish_image_proof(&delivery, true);
            delivery
        }
    };
    let entries = json!({"proof-provider":{"items":["one"]}});
    let requested: subc_protocol::provider_declarations::ProviderDeclarations =
        serde_json::from_value(entries.clone()).unwrap();
    let mut manifest = tool_manifest(module_id, &[], &[]);
    manifest.hosts_third_party_code = Some(false);
    manifest.provider_declarations = Some(requested.clone());
    hello(&mut caller, manifest).await;
    let mint = caller
        .call(request(subc_control::ClaimMintRequest::new(
            ClaimPurpose::SelfConnection,
        )))
        .await;
    assert_eq!(mint.header.ty, FrameType::Response, "{}", text(&mint));
    let claim: subc_control::ClaimMintReply = serde_json::from_slice(&mint.body).unwrap();
    let mut own = Net::new(rig.router.clone()).await;
    let present = own
        .call(request(subc_control::ClaimPresentRequest::new(claim.claim)))
        .await;
    assert_eq!(present.header.ty, FrameType::Response, "{}", text(&present));
    if ready_first {
        owner.mark_ready(&delivery).unwrap();
    } else {
        owner.publish_image_proof(&delivery, proven);
        owner.mark_not_ready(&delivery).unwrap();
    }
    let empty = ApprovedDeclarations::none_approved().digest;
    let origin = serde_json::to_value(origin).unwrap();
    let initial_origin = if ready_first || !proven {
        json!("other")
    } else {
        origin.clone()
    };

    let catalog = catalog_entry(&rig, module_id).await;
    assert_eq!(catalog["origin"], initial_origin);
    assert_eq!(catalog["first_party"], false);
    assert_eq!(catalog["approved_declarations"], json!({}));
    assert_eq!(catalog["approved_declarations_digest"], empty);
    let (before, reply) = open(&mut own, &mut target, "proof-provider", false).await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(before["caller"]["claim"], "own");
    assert_eq!(before["caller"]["origin"], initial_origin);
    assert_eq!(before["caller"]["first_party"], false);
    assert_eq!(before["caller"]["approved_declarations_digest"], empty);
    assert!(before["caller"].get("declaration").is_none());

    // Reserve a route before activation and finish binding it afterwards.
    own.send(open_frame("proof-provider", false, None)).await;
    let pending = next_bind(&mut target).await;
    let mut revision = rig.handler.registry.subscribe_catalog_changes().unwrap();
    revision.borrow_and_update();
    if from == OriginFrom::FirstList {
        use crate::program_origin::unstamped::{
            next_origin_read_sequence, ReleaseEvidence, ReleaseMatch,
        };
        let release = ReleaseEvidence {
            matched: ReleaseMatch {
                component: "widget".into(),
                binary: module_id.into(),
                version: Some("1.0.0".parse().unwrap()),
            },
            current_generation: "gen-first".into(),
            current_pair_sha256: [0; 32],
            read_sequence: next_origin_read_sequence(),
        };
        owner.publish_first_list(&delivery, Some(release));
    } else if ready_first {
        owner.publish_image_proof(&delivery, proven);
    } else {
        owner.mark_ready(&delivery).unwrap();
    }
    assert_eq!(body(&pending)["caller"]["first_party"], false);
    if proven {
        let closed = route_closed(&mut own).await;
        let early_handle = bind_handle(&body(&reply), "route_epoch");
        assert_eq!(closed["channels"], json!([early_handle.0]));
        expect_route_goodbye(&mut own, early_handle).await;
        expect_route_goodbye(&mut target, bind_handle(&before, "epoch")).await;
    }
    ack(&mut target, &pending).await;
    let reply = open_reply(&mut own).await;
    if proven {
        assert_eq!(reply.header.ty, FrameType::Error, "{}", text(&reply));
        assert_eq!(
            body(&reply)["code"],
            subc_protocol::error_codes::STALE_AUTHORITY_EPOCH
        );
        expect_route_goodbye(&mut target, bind_handle(&body(&pending), "epoch")).await;
    } else {
        assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
    }
    assert_eq!(
        rig.handler
            .forwarding
            .route_authority_for_test(connection_of(&rig, &own))
            .len(),
        if proven { 0 } else { 2 },
        "only a successful activation retires the unmarked declared binds"
    );

    if proven {
        tokio::time::timeout(Duration::from_secs(5), revision.changed())
            .await
            .expect("a verified origin must refresh the catalog")
            .unwrap();
    }
    let before_catalog = catalog;
    let catalog = catalog_entry(&rig, module_id).await;
    let origin = if proven { origin } else { json!("other") };
    assert_eq!(catalog["origin"], origin);
    assert_eq!(catalog["first_party"], proven);
    assert_declarations_unchanged(&before_catalog, &catalog);
    let (after, reply) = open(&mut own, &mut target, "proof-provider", false).await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(after["caller"]["origin"], origin);
    assert_eq!(after["caller"]["first_party"], proven);
    assert_eq!(
        after["caller"]["authority_epoch"],
        before["caller"]["authority_epoch"]
    );
    if !proven {
        assert_eq!(catalog["approved_declarations_digest"], empty);
        assert!(after["caller"].get("declaration").is_none());
        return;
    }

    let digest = declarations_digest(&requested).unwrap();
    assert_eq!(catalog["approved_declarations_digest"], digest);
    assert_eq!(catalog["approved_declarations"], entries);
    assert_eq!(after["caller"]["approved_declarations_digest"], digest);
    assert_eq!(after["caller"]["declaration"], entries["proof-provider"]);
    assert_eq!(
        after["caller"]["declaration_digest"],
        entry_digest("proof-provider", &requested["proof-provider"]).unwrap()
    );

    for (purpose, expected) in [
        (ClaimPurpose::Helper, "brokered"),
        (ClaimPurpose::Relay, "relay"),
    ] {
        let claim = super::super::claims::tests::net_mint(&mut caller, purpose).await;
        let mut connection = Net::new(rig.router.clone()).await;
        let present = connection
            .call(request(ClaimPresentRequest::new(claim.claim)))
            .await;
        assert_eq!(present.header.ty, FrameType::Response, "{}", text(&present));
        let (bind, _) = open(&mut connection, &mut target, "proof-provider", false).await;
        assert_eq!(bind["caller"]["claim"], expected);
        assert_eq!(bind["caller"]["first_party"], false);
        assert!(bind["caller"].get("declaration").is_none());
    }
    let mut opener = Net::new(rig.router.clone()).await;
    let (_, reply) = open(&mut opener, &mut caller, module_id, false).await;
    let target_facts = &body(&reply)["target"];
    assert_eq!(target_facts["first_party"], true);
    assert_eq!(target_facts["approved_declarations_digest"], digest);
    assert_eq!(
        target_facts["effective_declarations_digest"],
        catalog["effective_declarations_digest"]
    );

    revision.borrow_and_update();
    publisher(&rig).lower(&registration.authority);
    assert_eq!(
        rig.handler
            .forwarding
            .route_authority_for_test(connection_of(&rig, &own))
            .len(),
        0
    );
    tokio::time::timeout(Duration::from_secs(5), revision.changed())
        .await
        .expect("lowering must refresh the catalog")
        .unwrap();
    let lowered = catalog_entry(&rig, module_id).await;
    assert_eq!(lowered["origin"], "other");
    assert_eq!(lowered["first_party"], false);
    assert_eq!(lowered["approved_declarations_digest"], empty);
    assert_eq!(lowered["approved_declarations"], json!({}));
    assert_declarations_unchanged(&before_catalog, &lowered);
    let (bind, reply) = open(&mut own, &mut target, "proof-provider", false).await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(bind["caller"]["first_party"], false);
    assert_eq!(bind["caller"]["origin"], "other");
    assert_eq!(bind["caller"]["authority_epoch"], 1);
    assert_eq!(bind["caller"]["approved_declarations_digest"], empty);
    assert!(bind["caller"].get("declaration").is_none());
    let (_, reply) = open(&mut opener, &mut caller, module_id, false).await;
    assert_eq!(
        body(&reply)["target"]["approved_declarations_digest"],
        empty
    );
    assert_eq!(body(&reply)["target"]["first_party"], false);
}

fn assert_declarations_unchanged(before: &Value, after: &Value) {
    for field in [
        "requested_declarations",
        "requested_declarations_digest",
        "effective_declarations",
        "effective_declarations_digest",
    ] {
        assert_eq!(before[field], after[field], "{field}");
    }
}

#[tokio::test]
async fn unstamped_image_pending_and_failure_stay_other_on_the_wire() {
    assert_unstamped_image_wire(CallerOrigin::Release, false, true).await;
}

#[tokio::test]
async fn unstamped_image_late_success_activates_without_second_ready() {
    assert_unstamped_image_wire(CallerOrigin::Release, true, true).await;
}

#[tokio::test]
async fn first_list_mark_closes_the_unmarked_declared_routes_like_any_late_mark() {
    assert_unstamped_origin_wire(CallerOrigin::Release, true, true, OriginFrom::FirstList).await;
}

#[cfg(feature = "dev-placement")]
#[tokio::test]
async fn first_party_mark_unstamped_development_approves_hello_only_after_ready() {
    assert_unstamped_image_wire(CallerOrigin::Development, true, false).await;
}

#[tokio::test]
async fn first_party_mark_unstamped_requires_non_hosting_hello_from_each_spawn() {
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    let rig = rig().await;
    owner.install_mark_publisher(Arc::new(publisher(&rig)));
    for (module_id, hosts) in [("no-hosting-flag", None), ("code-host", Some(true))] {
        let (mut net, spawn, _module, _) = network_primary_with_hello(&rig, module_id, false).await;
        let mut manifest = tool_manifest(module_id, &[], &[]);
        manifest.hosts_third_party_code = hosts;
        hello(&mut net, manifest).await;
        let delivery = reserve_unstamped(&owner, &spawn.authority, CallerOrigin::Release, true);
        assert_eq!(catalog_entry(&rig, module_id).await["origin"], "other");
        let mut revision = rig.handler.registry.subscribe_catalog_changes().unwrap();
        revision.borrow_and_update();
        owner.publish_image_proof(&delivery, true);
        owner.mark_ready(&delivery).unwrap();
        tokio::time::timeout(Duration::from_secs(5), revision.changed())
            .await
            .expect("new origin refreshes discovery even without a mark")
            .unwrap();
        let catalog = catalog_entry(&rig, module_id).await;
        assert_eq!(catalog["origin"], "release");
        assert_eq!(catalog["first_party"], false);

        revision.borrow_and_update();
        publisher(&rig).lower(&spawn.authority);
        tokio::time::timeout(Duration::from_secs(5), revision.changed())
            .await
            .expect("the catalog drops a lowered origin even without a mark")
            .unwrap();
        assert_eq!(catalog_entry(&rig, module_id).await["origin"], "other");
        assert_eq!(spawn.authority.epoch_for_test(), 0);
    }

    let module_id = "hosting-swap";
    let (mut net, spawn, module, _) = network_primary_with_hello(&rig, module_id, false).await;
    let mut manifest = tool_manifest(module_id, &[], &[]);
    manifest.hosts_third_party_code = Some(false);
    hello(&mut net, manifest).await;
    let delivery = reserve_unstamped(&owner, &spawn.authority, CallerOrigin::Release, true);
    owner.publish_image_proof(&delivery, true);
    owner.mark_ready(&delivery).unwrap();
    assert!(spawn.authority.first_party());

    // The swap candidate has its own HELLO, without a hosting flag.
    let candidate = register_candidate(&rig, module_id, &module, &spawn).await;
    let delivery = reserve_unstamped(&owner, &candidate.record, CallerOrigin::Release, false);
    owner.mark_ready(&delivery).unwrap();
    owner.publish_image_proof(&delivery, true);
    assert_eq!(
        candidate.record.capture().unwrap().origin,
        CallerOrigin::Release
    );
    assert!(
        !candidate.record.first_party(),
        "the incumbent's flag is not the candidate's"
    );
    candidate_dies(&rig, candidate).await;
    assert!(spawn.authority.first_party());
}

#[tokio::test]
async fn first_party_mark_unstamped_legacy_nonce_never_marks_even_after_reconnect() {
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    let rig = rig().await;
    owner.install_mark_publisher(Arc::new(publisher(&rig)));
    let module_id = "legacy-release";
    let (_unused_channel, spawn, _module, _) =
        network_primary_with_hello(&rig, module_id, false).await;
    let nonce = rig.handler.supervisor.spawn_nonce(module_id).unwrap();
    let delivery = reserve_unstamped(&owner, &spawn.authority, CallerOrigin::Release, true);
    let mut opener = Net::new(rig.router.clone()).await;
    for hosts in [Some(false), None] {
        let (mut legacy, reply) = nonce_hello_with_hosting(
            &rig,
            module_id,
            json!({"provider":{"items":["one"]}}),
            hosts,
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::HelloAck, "{}", text(&reply));
        owner.mark_ready(&delivery).unwrap();
        owner.publish_image_proof(&delivery, true);
        assert_eq!(
            spawn.authority.launch_evidence().verified_origin(),
            CallerOrigin::Release
        );
        let catalog = catalog_entry(&rig, module_id).await;
        assert_eq!(catalog["origin"], "other");
        assert_eq!(catalog["first_party"], false);
        assert_eq!(catalog["spawn"], spawn.authority.spawn_number());
        assert_eq!(catalog["approved_declarations"], json!({}));
        let (_, reply) = open(&mut opener, &mut legacy, module_id, false).await;
        assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
        assert_eq!(body(&reply)["target"]["first_party"], false);
        close_and_settle(&rig, legacy).await;
        assert_eq!(
            rig.handler.supervisor.spawn_nonce(module_id).as_deref(),
            Some(nonce.as_str())
        );
    }
}

/// Open a route, declaring whether the opener decodes `authority_changed`.
async fn open_declaring(
    opener: &mut Net,
    target: &mut Net,
    module_id: &str,
    accepts: bool,
) -> Frame {
    let mut value = body(&open_frame(module_id, false, None));
    subc_control::RouteOpenRequestExt::new()
        .with_accepts_close_reasons(accepts.then(|| vec!["authority_changed".into()]))
        .write_to(&mut value)
        .unwrap();
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        OPEN_CORR,
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
    opener.send(frame).await;
    let bind = next_bind(target).await;
    ack(target, &bind).await;
    let reply = open_reply(opener).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
    reply
}

async fn route_closed(opener: &mut Net) -> Value {
    loop {
        let frame = opener.recv().await.expect("route.closed push");
        if frame.header.ty == FrameType::Push && body(&frame)["op"] == "route.closed" {
            return body(&frame);
        }
    }
}

/// A blue/green swap candidate registered beside `incumbent`, numbered
/// above it as every newer spawn of a module is.
struct Candidate {
    net: Net,
    record: Arc<crate::spawn_authority::SpawnAuthorityRecord>,
    _swap: tokio::task::JoinHandle<
        Result<crate::supervise::SwapOutcome, crate::supervise::SuperviseError>,
    >,
}

async fn register_candidate(
    rig: &Rig,
    module_id: &str,
    module: &crate::supervise::SupervisedModule,
    incumbent: &crate::supervise::RegistrationSpawn,
) -> Candidate {
    let (net, _, swap) =
        crate::control::claims::tests::start_swap_candidate(rig, module_id, module).await;
    let record = rig
        .handler
        .supervisor
        .registration_for_test(module_id)
        .unwrap()
        .authority
        .clone();
    assert!(
        record.spawn_number() > incumbent.authority.spawn_number(),
        "a swap candidate is numbered above its incumbent"
    );
    Candidate {
        net,
        record,
        _swap: swap,
    }
}

/// End the candidate's registration before cutover and wait until its
/// death is published.
async fn candidate_dies(rig: &Rig, candidate: Candidate) {
    let Candidate { net, record, _swap } = candidate;
    drop(net);
    tokio::time::timeout(Duration::from_secs(5), async {
        while record.alive() || rig.handler.forwarding.published_spawn_epoch(&record.key()) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the candidate's death must be published");
}

#[tokio::test]
async fn first_party_mark_incumbent_keeps_its_published_authority_when_a_newer_candidate_dies() {
    let rig = rig().await;
    let (mut target, spawn, module, _) =
        network_primary_with_hello(&rig, "swap-marked", false).await;
    spawn
        .authority
        .initialize_origin(CallerOrigin::Development, Default::default(), Some(false));
    spawn.authority.set_development_daemon_for_test(true);
    let entries = serde_json::from_value(json!({"provider": {"items": ["one"]}})).unwrap();
    let mut manifest = tool_manifest("swap-marked", &[], &[]);
    manifest.provider_declarations = Some(entries);
    hello(&mut target, manifest).await;
    let entries = serde_json::from_value(json!({"provider": {"items": ["one"]}})).unwrap();
    rig.handler
        .approve_spawn_declarations(&spawn.authority, &entries);
    assert!(publisher(&rig).activate(&spawn.authority));
    let approved = spawn.authority.approved();
    assert_eq!(approved.entries, entries);
    let key = spawn.authority.key();
    assert_eq!(rig.handler.forwarding.published_spawn_epoch(&key), 1);

    let candidate = register_candidate(&rig, "swap-marked", &module, &spawn).await;
    candidate_dies(&rig, candidate).await;

    assert!(
        spawn.authority.first_party(),
        "the incumbent's record is untouched"
    );
    let mut opener = Net::new(rig.router.clone()).await;
    let (_, reply) = open(&mut opener, &mut target, "swap-marked", false).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
    let target_facts = &body(&reply)["target"];
    assert_eq!(target_facts["first_party"], true, "{target_facts}");
    assert_eq!(target_facts["authority_epoch"], 1, "{target_facts}");
    assert_eq!(
        target_facts["approved_declarations_digest"], approved.digest,
        "{target_facts}"
    );
    assert_eq!(rig.handler.forwarding.published_spawn_epoch(&key), 1);
}

#[tokio::test]
async fn first_party_mark_lowered_incumbent_bind_stays_stale_when_a_newer_candidate_dies() {
    let rig = rig().await;
    let (mut target, spawn, module) = supervised_target(&rig, "swap-lowered", &[]).await;
    spawn.authority.set_origin_for_test(CallerOrigin::Release);
    let publisher = publisher(&rig);
    assert!(publisher.activate(&spawn.authority));
    let candidate = register_candidate(&rig, "swap-lowered", &module, &spawn).await;

    // A bind to the marked incumbent is captured at epoch 0, then the
    // incumbent is lowered to epoch 1 while the bind waits for its ack.
    let mut opener = Net::new(rig.router.clone()).await;
    opener.send(open_frame("swap-lowered", false, None)).await;
    let pending = next_bind(&mut target).await;
    publisher.lower(&spawn.authority);
    let key = spawn.authority.key();
    assert_eq!(rig.handler.forwarding.published_spawn_epoch(&key), 1);

    candidate_dies(&rig, candidate).await;
    ack(&mut target, &pending).await;
    let reply = open_reply(&mut opener).await;
    assert_eq!(reply.header.ty, FrameType::Error, "{}", text(&reply));
    assert_eq!(
        body(&reply)["code"],
        subc_protocol::error_codes::STALE_AUTHORITY_EPOCH
    );
    assert_eq!(rig.handler.forwarding.published_spawn_epoch(&key), 1);
}

#[tokio::test]
async fn first_party_mark_activation_keeps_undeclared_caller_and_target_binds_and_epochs() {
    let mut rig = rig().await;
    rig.spawn
        .authority
        .set_origin_for_test(CallerOrigin::Release);
    let (mut target, target_spawn, _module) =
        supervised_target(&rig, "mark-target", &[CALLER_ATTESTATION_CAPABILITY]).await;
    target_spawn
        .authority
        .set_origin_for_test(CallerOrigin::Release);
    let mut own = claimed(&mut rig, ClaimPurpose::SelfConnection).await;
    let (early, reply) = open(&mut own, &mut target, "mark-target", false).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
    assert_eq!(early["caller"]["first_party"], false, "{early}");
    // A second open is attested now and is still waiting at the target when
    // both spawns are activated.
    own.send(open_frame("mark-target", false, None)).await;
    let pending = next_bind(&mut target).await;
    let mut catalog = rig.handler.registry.subscribe_catalog_changes().unwrap();
    catalog.borrow_and_update();

    let publisher = publisher(&rig);
    assert!(publisher.activate(&rig.spawn.authority));
    assert!(publisher.activate(&target_spawn.authority));
    for key in [rig.spawn.authority.key(), target_spawn.authority.key()] {
        assert_eq!(
            rig.handler.forwarding.published_spawn_epoch(&key),
            crate::spawn_authority::INITIAL_AUTHORITY_EPOCH,
            "activation does not bump the epoch"
        );
    }
    tokio::time::timeout(Duration::from_secs(5), catalog.changed())
        .await
        .expect("activation advances the catalog")
        .unwrap();

    // Neither bind has a declaration to pick up. The earlier route stays bound
    // and the pending bind keeps the caller and target facts it captured.
    ack(&mut target, &pending).await;
    let reply = open_reply(&mut own).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
    assert_eq!(body(&pending)["caller"]["first_party"], false);
    assert_eq!(body(&reply)["target"]["first_party"], false);
    assert_eq!(
        rig.handler
            .forwarding
            .route_authority_for_test(connection_of(&rig, &own))
            .len(),
        2,
        "activation leaves undeclared caller routes and routes to the marked target alone"
    );

    // Routes opened from now on carry the mark on both sides.
    let (bind, reply) = open(&mut own, &mut target, "mark-target", false).await;
    assert_eq!(bind["caller"]["first_party"], true, "{bind}");
    assert_eq!(bind["caller"]["claim"], "own");
    assert_eq!(bind["caller"]["authority_epoch"], 0);
    let target_facts = &body(&reply)["target"];
    assert_eq!(target_facts["first_party"], true, "{target_facts}");
    assert_eq!(target_facts["authority_epoch"], 0);
    assert_eq!(
        catalog_entry(&rig, "mark-target").await["first_party"],
        true
    );
}

fn approve_mark_provider(rig: &Rig) -> Value {
    let declaration = json!({"items": ["one"]});
    let entries = serde_json::from_value(json!({"provider": declaration})).unwrap();
    rig.spawn.authority.set_approved_for_test(entries);
    declaration
}

fn bind_handle(value: &Value, epoch_key: &str) -> (u16, u32) {
    (
        u16::try_from(value["route_channel"].as_u64().unwrap()).unwrap(),
        u32::try_from(value[epoch_key].as_u64().unwrap()).unwrap(),
    )
}

async fn expect_route_goodbye(net: &mut Net, handle: (u16, u32)) {
    let goodbye = net.recv_for("per-route GOODBYE").await.unwrap();
    assert_eq!(goodbye.header.ty, FrameType::Goodbye, "{}", text(&goodbye));
    assert_eq!((goodbye.header.channel, goodbye.header.epoch), handle);
}

#[tokio::test]
async fn first_party_mark_activation_drains_only_declared_own_routes_and_reopens_marked() {
    check_mark_drain(false).await;
    check_mark_drain(true).await;
}

async fn check_mark_drain(busy_refusals: bool) {
    let mut rig = rig().await;
    let declaration = approve_mark_provider(&rig);
    let mut provider =
        unsupervised_target(&rig, "provider", &[CALLER_ATTESTATION_CAPABILITY]).await;
    let mut other = unsupervised_target(&rig, "other", &[CALLER_ATTESTATION_CAPABILITY]).await;
    let mut own = claimed(&mut rig, ClaimPurpose::SelfConnection).await;
    let mut helper = claimed(&mut rig, ClaimPurpose::Helper).await;
    let mut relay = claimed(&mut rig, ClaimPurpose::Relay).await;
    for (opener, claim) in [(&mut helper, "brokered"), (&mut relay, "relay")] {
        let (bind, reply) = open(opener, &mut provider, "provider", false).await;
        assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
        assert_eq!(bind["caller"]["claim"], claim);
    }
    let (_, unaffected) = open(&mut own, &mut other, "other", false).await;
    assert_eq!(
        unaffected.header.ty,
        FrameType::Response,
        "{}",
        text(&unaffected)
    );
    let (early, reply) = open(&mut own, &mut provider, "provider", busy_refusals).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
    assert_eq!(early["caller"]["first_party"], false, "{early}");
    assert!(early["caller"].get("declaration").is_none(), "{early}");
    let client_handle = bind_handle(&body(&reply), "route_epoch");
    let module_handle = bind_handle(&early, "epoch");

    // Hold a real request open so the test observes the drain before the old
    // route is removed. Reopen immediately on the first wire notice.
    let corr = 17;
    own.send(
        Frame::build(
            FrameType::Request,
            control_flags(),
            client_handle.0,
            client_handle.1,
            corr,
            b"{}".to_vec(),
        )
        .unwrap(),
    )
    .await;
    let request = provider.recv_for("the in-flight request").await.unwrap();
    assert_eq!(
        (request.header.channel, request.header.epoch),
        module_handle
    );
    assert_eq!(request.header.corr, corr);
    let publisher = publisher(&rig);
    assert!(publisher.activate(&rig.spawn.authority));
    let closing = own.recv_for("route.closing").await.unwrap();
    assert_eq!(closing.header.ty, FrameType::Push);
    let closing = body(&closing);
    assert_eq!(closing["op"], "route.closing", "{closing}");
    assert_eq!(closing["module_id"], "provider", "{closing}");
    assert_eq!(closing["channels"], json!([client_handle.0]));

    // The first request already reached the provider. Only a new request on
    // the draining route can get a proof of non-delivery.
    own.send(
        Frame::build(
            FrameType::Request,
            control_flags(),
            client_handle.0,
            client_handle.1,
            corr + 1,
            b"{}".to_vec(),
        )
        .unwrap(),
    )
    .await;
    let refused = own.recv_for("pre-forward refusal").await.unwrap();
    assert_eq!(refused.header.ty, FrameType::Error);
    assert!(refused.header.flags.is_daemon_origin());
    assert_eq!(
        (refused.header.channel, refused.header.epoch),
        client_handle
    );
    assert_eq!(refused.header.corr, corr + 1);
    assert_eq!(body(&refused)["code"], "module_reloading");

    let (reopened, reply) = open(&mut own, &mut provider, "provider", false).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
    assert_eq!(reopened["caller"]["claim"], "own");
    assert_eq!(reopened["caller"]["first_party"], true, "{reopened}");
    assert_eq!(reopened["caller"]["declaration"], declaration);
    assert_eq!(
        reopened["caller"]["authority_epoch"],
        early["caller"]["authority_epoch"]
    );
    let reopened_handle = bind_handle(&body(&reply), "route_epoch");
    assert!(!publisher.activate(&rig.spawn.authority));

    provider
        .send(
            Frame::build(
                FrameType::Response,
                control_flags(),
                module_handle.0,
                module_handle.1,
                corr,
                b"{}".to_vec(),
            )
            .unwrap(),
        )
        .await;
    let response = own.recv_for("the drained reply").await.unwrap();
    assert_eq!(
        response.header.ty,
        FrameType::Response,
        "{}",
        text(&response)
    );
    assert_eq!(response.header.corr, corr);
    let closed = own.recv_for("route.closed").await.unwrap();
    assert_eq!(closed.header.ty, FrameType::Push);
    let closed = body(&closed);
    assert_eq!(closed["op"], "route.closed", "{closed}");
    assert_eq!(closed["channels"], json!([client_handle.0]));
    assert_eq!(closed["drained"], true, "{closed}");
    expect_route_goodbye(&mut own, client_handle).await;
    expect_route_goodbye(&mut provider, module_handle).await;

    use crate::forwarding::{DataRoute::Client, DataRouteState::Bound};
    let forwarding = &rig.handler.forwarding;
    for handle in [
        reopened_handle,
        bind_handle(&body(&unaffected), "route_epoch"),
    ] {
        assert!(matches!(
            forwarding
                .lookup_data_route(connection_of(&rig, &own), handle.0, handle.1)
                .unwrap(),
            Client(Bound(_))
        ));
    }
    for opener in [&helper, &relay] {
        assert_eq!(
            forwarding
                .route_authority_for_test(connection_of(&rig, opener))
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn first_party_mark_activation_refuses_a_late_ack_for_an_unmarked_declared_bind() {
    let mut rig = rig().await;
    approve_mark_provider(&rig);
    let mut provider =
        unsupervised_target(&rig, "provider", &[CALLER_ATTESTATION_CAPABILITY]).await;
    let mut own = claimed(&mut rig, ClaimPurpose::SelfConnection).await;
    own.send(open_frame("provider", false, None)).await;
    let pending = next_bind(&mut provider).await;
    let bind = body(&pending);
    assert_eq!(bind["caller"]["first_party"], false);

    assert!(publisher(&rig).activate(&rig.spawn.authority));
    ack(&mut provider, &pending).await;
    let refused = open_reply(&mut own).await;
    assert_eq!(refused.header.ty, FrameType::Error, "{}", text(&refused));
    assert_eq!(
        body(&refused)["code"],
        subc_protocol::error_codes::STALE_AUTHORITY_EPOCH
    );
    expect_route_goodbye(&mut provider, bind_handle(&bind, "epoch")).await;
}

#[tokio::test]
async fn first_party_mark_config_applied_on_reader_precedes_pending_bind_ack() {
    use crate::server::{config_test_connection_loop, config_test_module_connection_loop};

    async fn recv(stream: &mut tokio::io::DuplexStream) -> Frame {
        tokio::time::timeout(Duration::from_secs(1), crate::read_frame(stream))
            .await
            .expect("the reader must dispatch the frame before the relay deadline")
            .unwrap()
            .unwrap()
    }

    let (_store, owner, prepare_nack) = RuntimeOwner::marked_apply_fixture_for_test();
    let rig =
        super::super::claims::tests::rig_with(|handler| handler.with_config_runtime(owner)).await;
    let (spawn, _module) = super::super::claims::tests::launch_claim_module(&rig, "a").await;
    // Let both child launches settle on the real clock. Otherwise Tokio can
    // advance to the exec deadline before the macOS launch helper replies.
    // The duplex wire exchange below can use paused time.
    tokio::time::pause();
    let (target_id, mut target, target_task) =
        config_test_module_connection_loop(rig.router.clone());
    spawn.bind(target_id);
    crate::write_frame(&mut target, &hello_frame(tool_manifest("a", &[], &[])))
        .await
        .unwrap();
    let hello = recv(&mut target).await;
    assert_eq!(hello.header.ty, FrameType::HelloAck, "{}", text(&hello));
    let nack = prepare_nack(target_id, &spawn.authority);
    let (_, mut opener, opener_task) = config_test_connection_loop(rig.router.clone());
    crate::write_frame(&mut opener, &open_frame("a", false, None))
        .await
        .unwrap();
    let bind = recv(&mut target).await;
    assert_eq!(body(&bind)["op"], "route.bind", "{}", text(&bind));
    assert!(spawn.authority.first_party());

    // Do not wait for the applied reply before sending the ACK: the reader's
    // frame order alone must make the pending bind see the lowered authority.
    crate::write_frame(&mut target, &request(nack))
        .await
        .unwrap();
    crate::write_frame(&mut target, &bind_ack_frame(&bind))
        .await
        .unwrap();
    let reply = recv(&mut opener).await;
    assert_eq!(reply.header.corr, OPEN_CORR);
    assert_eq!(reply.header.ty, FrameType::Error, "{}", text(&reply));
    assert_eq!(
        body(&reply)["code"],
        subc_protocol::error_codes::STALE_AUTHORITY_EPOCH
    );
    assert!(!spawn.authority.first_party());
    assert_eq!(body(&recv(&mut target).await)["op"], "config.applied");
    drop(target);
    drop(opener);
    target_task.await.unwrap().unwrap();
    opener_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn first_party_mark_lowering_bumps_the_epoch_and_closes_routes_per_recipient() {
    let mut rig = rig().await;
    let (mut target, spawn, _module) = supervised_target(&rig, "lowered-target", &[]).await;
    spawn.authority.set_origin_for_test(CallerOrigin::Release);
    let publisher = publisher(&rig);
    assert!(publisher.activate(&spawn.authority));
    let mut modern = claimed(&mut rig, ClaimPurpose::SelfConnection).await;
    let mut legacy = claimed(&mut rig, ClaimPurpose::Helper).await;
    for (opener, accepts) in [(&mut modern, true), (&mut legacy, false)] {
        let reply = open_declaring(opener, &mut target, "lowered-target", accepts).await;
        assert_eq!(body(&reply)["target"]["first_party"], true);
    }

    publisher.lower(&spawn.authority);
    assert_eq!(
        rig.handler
            .forwarding
            .published_spawn_epoch(&spawn.authority.key()),
        1,
        "lowering bumps the epoch"
    );
    for (opener, expected) in [
        (&mut modern, RouteCloseReason::AuthorityChanged),
        (&mut legacy, RouteCloseReason::Reload),
    ] {
        let closed = route_closed(opener).await;
        let reason: RouteCloseReason = serde_json::from_value(closed["reason"].clone()).unwrap();
        assert_eq!(reason, expected, "{closed}");
        assert!(reason.may_reopen());
    }
    // Reopening binds at the new epoch, unmarked.
    let (_, reply) = open(&mut modern, &mut target, "lowered-target", false).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{}", text(&reply));
    assert_eq!(body(&reply)["target"]["first_party"], false);
    assert_eq!(body(&reply)["target"]["authority_epoch"], 1);
    assert_eq!(
        catalog_entry(&rig, "lowered-target").await["first_party"],
        false
    );
}

#[tokio::test]
async fn first_party_mark_development_spawn_carries_the_entries_approved_for_it() {
    let mut rig = rig().await;
    let record = rig.spawn.authority.clone();
    record.set_origin_for_test(CallerOrigin::Development);
    record.set_development_daemon_for_test(true);
    let entry: serde_json::Map<String, Value> =
        serde_json::from_value(json!({"grants": ["read"]})).unwrap();
    record.set_approved_for_test(std::collections::BTreeMap::from([(
        "grant-provider".to_owned(),
        entry.clone(),
    )]));
    let mut provider =
        unsupervised_target(&rig, "grant-provider", &[CALLER_ATTESTATION_CAPABILITY]).await;
    let mut other =
        unsupervised_target(&rig, "other-provider", &[CALLER_ATTESTATION_CAPABILITY]).await;
    let mut own = claimed(&mut rig, ClaimPurpose::SelfConnection).await;
    let mut helper = claimed(&mut rig, ClaimPurpose::Helper).await;
    assert!(publisher(&rig).activate(&record));

    let (bind, _) = open(&mut own, &mut provider, "grant-provider", false).await;
    let caller = &bind["caller"];
    assert_eq!(caller["first_party"], true, "{bind}");
    assert_eq!(caller["origin"], "development");
    assert_eq!(caller["declaration"], Value::Object(entry.clone()));
    assert_eq!(
        caller["declaration_digest"],
        crate::spawn_authority::declaration_digest("grant-provider", &entry).unwrap()
    );
    assert_eq!(
        caller["approved_declarations_digest"],
        record.approved().digest
    );

    // No entry is approved for this provider, so none is sent.
    let (bind, _) = open(&mut own, &mut other, "other-provider", false).await;
    assert_eq!(bind["caller"]["first_party"], true, "{bind}");
    assert!(bind["caller"].get("declaration").is_none(), "{bind}");
    assert!(bind["caller"].get("declaration_digest").is_none(), "{bind}");

    // A helper of the same spawn is never first-party and carries no entry.
    let (bind, _) = open(&mut helper, &mut provider, "grant-provider", false).await;
    assert_eq!(bind["caller"]["first_party"], false, "{bind}");
    assert!(bind["caller"].get("declaration").is_none(), "{bind}");
}
