use super::{route_open::UNANSWERED_DESCRIPTION_PAUSE, *};
use serde_json::{json, Value};

/// Reasons [`RouteCloseReason::from_wire`] decodes that the daemon sends only in a
/// module's `module.draining` notice, never on a client route. They stay out of
/// [`ACCEPTED_CLOSE_REASONS`] so a client's `route.open` doesn't claim it handles them.
const MODULE_DRAIN_ONLY_CLOSE_REASONS: &[&str] = &["daemon_shutdown"];

fn fixture() -> (Arc<SubcConsumer>, mpsc::Receiver<WriteCommand>) {
    let shared = Arc::new(Shared::new(
        PathBuf::from("unused"),
        ConsumerOptions::default(),
    ));
    let (writer, wire) = mpsc::channel(32);
    {
        let mut inner = shared.lock_inner();
        inner.writer = Some(writer);
        inner.daemon_ver = "0.39.0".into();
    }
    (Arc::new(SubcConsumer { shared }), wire)
}

fn frame(corr: u64, ty: FrameType, body: Value) -> Frame {
    Frame::build(
        ty,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn restore_run_preserves_reported_step_history() {
    use subc_control::restore::{finished_steps, RestoreFinishedResult, RestoreRunReply};

    let (consumer, mut wire) = fixture();
    let recorded: Value =
        serde_json::from_str(include_str!("../../../../vectors/restore-run-v1/run.json")).unwrap();
    let run = recorded["request"]["run"].as_str().unwrap().to_owned();
    let call = tokio::spawn({
        let consumer = consumer.clone();
        async move { consumer.restore_run(&run, Duration::from_secs(5)).await }
    });
    let queued = wire.recv().await.unwrap().frame;
    assert_eq!((queued.header.channel, queued.header.epoch), (0, 0));
    assert_eq!(
        serde_json::from_slice::<Value>(&queued.body).unwrap(),
        recorded["request"]
    );
    reply(&consumer, queued.header.corr, recorded["response"].clone()).await;
    let run: RestoreRunReply = serde_json::from_value(call.await.unwrap().unwrap()).unwrap();
    let finished = finished_steps(&run).unwrap();
    assert_eq!(finished.len(), 5);
    assert!(!finished[2].counts);
    assert!(finished[3].counts);
    assert_eq!(
        finished[2].result,
        RestoreFinishedResult::Refused {
            code: "example_folder_unavailable".into()
        }
    );
}

pub(super) async fn reply(consumer: &SubcConsumer, corr: u64, body: Value) {
    let generation = consumer.shared.lock_inner().generation;
    assert!(
        dispatch_frame(
            &consumer.shared,
            generation,
            frame(corr, FrameType::Response, body)
        )
        .await
    );
}

fn target() -> Value {
    json!({"incarnation":"daemon-1", "kind":"spawn", "spawn":7,
        "authority_epoch":3, "first_party":true, "approved_declarations_digest":"approved"})
}

fn open(
    consumer: Arc<SubcConsumer>,
    id: usize,
    admitted: bool,
) -> JoinHandle<Result<RouteHandle, CallError>> {
    tokio::spawn(async move {
        let target = RouteTarget::ToolProvider {
            module_id: format!("provider-{id}"),
        };
        let identity = BindIdentity::new("test", "reader");
        if admitted {
            consumer
                .open_route_with_admission_facts(target, identity, json!({}))
                .await
        } else {
            consumer
                .open_route(target, identity, CallOptions::default())
                .await
        }
    })
}

pub(super) async fn describe(
    consumer: &SubcConsumer,
    wire: &mut mpsc::Receiver<WriteCommand>,
    capabilities: Value,
) {
    let request = wire.recv().await.unwrap().frame;
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap()["op"],
        "server.describe"
    );
    reply(
        consumer,
        request.header.corr,
        json!({"op":"server.describe", "protocol_ver":1,
        "subc_ops":[], "capabilities":capabilities, "connected_clients":1}),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn reader_skew_target_pin_without_advertisement_does_not_open_a_route() {
    let (consumer, mut wire) = fixture();
    let task = tokio::spawn({
        let consumer = Arc::clone(&consumer);
        async move {
            consumer
                .call_with_target_pin(
                    RouteTarget::ToolProvider {
                        module_id: "provider".into(),
                    },
                    BindIdentity::new("test", "reader"),
                    RouteTargetPin {
                        incarnation: "daemon-1".into(),
                        spawn: 7,
                    },
                    b"call".to_vec(),
                    CallOptions::default(),
                )
                .await
        }
    });
    describe(
        &consumer,
        &mut wire,
        json!([ROUTE_CLOSE_REASONS_CAPABILITY]),
    )
    .await;
    let err = task
        .await
        .unwrap()
        .expect_err("daemon did not advertise pinning");
    assert_eq!(
        err.not_sent_cause(),
        Some(NotSentCause::RouteTargetPinUnsupported)
    );
    assert_eq!(err.never_forwarded(), Some(true));
    assert!(err
        .to_string()
        .contains(ROUTE_OPEN_EXPECT_TARGET_CAPABILITY));
    assert!(wire.try_recv().is_err(), "no route.open may be sent");
}

#[tokio::test(start_paused = true)]
async fn target_pin_variants_fail_closed_without_advertisement() {
    let (consumer, mut wire) = fixture();
    let describe_task = tokio::spawn({
        let consumer = Arc::clone(&consumer);
        async move {
            describe(
                &consumer,
                &mut wire,
                json!([ROUTE_CLOSE_REASONS_CAPABILITY]),
            )
            .await;
            wire
        }
    });
    let target = RouteTarget::ToolProvider {
        module_id: "provider".into(),
    };
    let identity = BindIdentity::new("test", "reader");
    let pin = RouteTargetPin {
        incarnation: "daemon-1".into(),
        spawn: 7,
    };
    let opts = CallOptions::default();
    let open = consumer
        .open_route_with_target_pin(target.clone(), identity.clone(), pin.clone(), opts.clone())
        .await;
    let mut wire = describe_task.await.unwrap();
    let (_, unframed) = consumer.call_cancellable_with_reply_with_target_pin(
        target.clone(),
        identity.clone(),
        pin.clone(),
        b"call".to_vec(),
        opts.clone(),
    );
    let (_, framed) = consumer.call_framed_cancellable_with_reply_with_target_pin(
        target,
        identity,
        pin,
        json!({}),
        b"call".to_vec(),
        opts,
    );

    for err in [
        open.expect_err("explicit open must fail closed"),
        unframed.await.expect_err("unframed call must fail closed"),
        framed.await.expect_err("framed call must fail closed"),
    ] {
        assert!(err.is_not_sent(), "{err:?}");
        assert_eq!(
            err.not_sent_cause(),
            Some(NotSentCause::RouteTargetPinUnsupported)
        );
        assert_eq!(err.never_forwarded(), Some(true));
    }
    assert!(wire.try_recv().is_err(), "no route.open may be sent");
}

async fn accept(consumer: &SubcConsumer, request: &Frame, channel: u16, target: Option<Value>) {
    let mut body = json!({"op":"route.open", "route_channel":channel, "route_epoch":1});
    if let Some(target) = target {
        body["target"] = target;
    }
    reply(consumer, request.header.corr, body).await;
}

#[tokio::test]
async fn reader_skew_close_reason_declaration_is_gated_on_each_connection_and_every_open() {
    let (consumer, mut wire) = fixture();
    for (generation, advertised) in [(1, false), (2, true), (3, false)] {
        if generation > 1 {
            let writer = consumer.shared.lock_inner().writer.clone();
            let (client, _daemon) = tokio::io::duplex(1024);
            consumer
                .shared
                .install_reconnected(OpenedConnection {
                    claim_bound: false,
                    stream: Box::new(client),
                    daemon_origin_trusted: true,
                    daemon_ver: "0.39.0".into(),
                })
                .unwrap();
            // Exercise the production reset, then use the same scripted writer
            // to inspect requests on the newly installed connection generation.
            let mut inner = consumer.shared.lock_inner();
            inner.reader_task.take().unwrap().abort();
            inner.writer_task.take().unwrap().abort();
            inner.writer = writer;
            assert_eq!(inner.generation, generation);
        }
        for (id, admitted) in [(1, false), (2, true)] {
            let call = open(Arc::clone(&consumer), id, admitted);
            if id == 1 {
                describe(
                    &consumer,
                    &mut wire,
                    if advertised {
                        json!([ROUTE_CLOSE_REASONS_CAPABILITY])
                    } else {
                        json!([])
                    },
                )
                .await;
            }
            let request = wire.recv().await.unwrap().frame;
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(
                body["op"], "route.open",
                "description must be cached for this generation"
            );
            if advertised {
                assert_eq!(
                    body["accepts_close_reasons"],
                    json!([
                        "reload",
                        "restart",
                        "authority_changed",
                        "disable",
                        "crash",
                        "capability_denied",
                        "scope_ended",
                        "scope_carrier_removed",
                        "scope_delegation_changed",
                        "scope_parent_ended"
                    ])
                );
            } else {
                assert!(body.get("accepts_close_reasons").is_none());
            }
            accept(&consumer, &request, id as u16, None).await;
            call.await.unwrap().unwrap();
        }
    }
}

/// The next frame, which must be a request for `op`, and its body.
async fn expect_op(wire: &mut mpsc::Receiver<WriteCommand>, op: &str) -> (Frame, Value) {
    let request = tokio::time::timeout(CAPABILITY_PROBE_TIMEOUT * 2, wire.recv())
        .await
        .unwrap_or_else(|_| panic!("the client did not send {op}"))
        .unwrap()
        .frame;
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["op"], op);
    (request, body)
}

#[tokio::test(start_paused = true)]
async fn reader_skew_refused_or_malformed_describe_is_cached_and_never_costs_a_route() {
    for failure in ["refused", "malformed"] {
        let (consumer, mut wire) = fixture();
        for id in 1..=3 {
            let started = Instant::now();
            let call = open(Arc::clone(&consumer), id, id == 2);
            if id == 1 {
                let (request, _) = expect_op(&mut wire, "server.describe").await;
                if failure == "refused" {
                    dispatch_frame(
                        &consumer.shared,
                        1,
                        frame(
                            request.header.corr,
                            FrameType::Error,
                            json!({"code":"unknown_op", "message":"old daemon"}),
                        ),
                    )
                    .await;
                } else {
                    reply(
                        &consumer,
                        request.header.corr,
                        json!({"op":"server.describe"}),
                    )
                    .await;
                }
            }
            let (request, body) = expect_op(&mut wire, "route.open").await;
            assert!(body.get("accepts_close_reasons").is_none());
            accept(&consumer, &request, id as u16, None).await;
            call.await.unwrap().unwrap();
            assert_eq!(started.elapsed(), Duration::ZERO, "{failure}");
            // Unlike silence, an unusable answer is not asked for again later.
            tokio::time::advance(UNANSWERED_DESCRIPTION_PAUSE).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn reader_skew_unanswered_describe_is_asked_again_only_after_a_pause() {
    let (consumer, mut wire) = fixture();
    // What each open finds: the wait it pays and whether it declares close
    // reasons. Both an ordinary and an admitted open follow the same rule.
    let almost = UNANSWERED_DESCRIPTION_PAUSE - Duration::from_millis(1);
    for (id, (idle, asks, answered)) in [
        (Duration::ZERO, true, false),
        (Duration::ZERO, false, false),
        (almost, false, false),
        (Duration::from_millis(1), true, false),
        (almost, false, false),
        (Duration::from_millis(1), true, true),
        (UNANSWERED_DESCRIPTION_PAUSE, false, true),
    ]
    .into_iter()
    .enumerate()
    {
        tokio::time::advance(idle).await;
        let started = Instant::now();
        let call = open(Arc::clone(&consumer), id, id % 2 == 1);
        if asks && answered {
            describe(
                &consumer,
                &mut wire,
                json!([ROUTE_CLOSE_REASONS_CAPABILITY]),
            )
            .await;
        } else if asks {
            expect_op(&mut wire, "server.describe").await;
        }
        let (request, body) = expect_op(&mut wire, "route.open").await;
        assert_eq!(
            body.get("accepts_close_reasons").is_some(),
            answered,
            "open {id}"
        );
        accept(&consumer, &request, id as u16 + 1, None).await;
        call.await.unwrap().unwrap();
        let expected = if asks && !answered {
            CAPABILITY_PROBE_TIMEOUT
        } else {
            Duration::ZERO
        };
        assert_eq!(started.elapsed(), expected, "open {id}");
    }
}

#[tokio::test]
async fn reader_skew_target_is_captured_and_absent_or_incomplete_targets_are_unmarked() {
    let (consumer, mut wire) = fixture();
    consumer.shared.lock_inner().route_open_capabilities = Some(RouteOpenCapabilities::default());
    for admitted in [false, true] {
        for (id, authority) in [
            Some(target()),
            None,
            Some(json!({"kind":"spawn", "first_party":true})),
        ]
        .into_iter()
        .enumerate()
        {
            let call = open(
                Arc::clone(&consumer),
                id + usize::from(admitted) * 10,
                admitted,
            );
            let request = wire.recv().await.unwrap().frame;
            accept(&consumer, &request, (id + 1) as u16, authority).await;
            let handle = call.await.unwrap().unwrap();
            let observed = consumer.route_target(&handle);
            if id == 0 {
                let observed = observed.unwrap();
                assert_eq!(observed.spawn, Some(7));
                assert_eq!(observed.authority_epoch, Some(3));
                assert!(observed.first_party);
                assert_eq!(
                    observed.approved_declarations_digest.as_deref(),
                    Some("approved")
                );
            } else {
                assert!(observed.is_none());
            }
            consumer
                .close_handle(&handle, CloseRouteOptions::default())
                .await
                .unwrap();
            assert!(consumer.route_target(&handle).is_none());
            // Closing a handle may queue its GOODBYE before the next open.
            while wire.try_recv().is_ok() {}
        }
    }
}

#[tokio::test]
async fn reader_skew_target_unknown_kind_never_establishes_spawn_authority() {
    let (consumer, mut wire) = fixture();
    consumer.shared.lock_inner().route_open_capabilities = Some(RouteOpenCapabilities::default());
    let mut authority = target();
    authority["kind"] = json!("future");
    let call = open(Arc::clone(&consumer), 0, true);
    let request = wire.recv().await.unwrap().frame;
    accept(&consumer, &request, 10, Some(authority)).await;
    let handle = call.await.unwrap().unwrap();
    let target = consumer.route_target(&handle).unwrap();
    assert_eq!(target.kind, RouteOpenTargetKind::Unknown);
    assert!(!target.first_party);
    assert_eq!(target.spawn, None);
    assert_eq!(target.authority_epoch, None);
    assert_eq!(target.approved_declarations_digest, None);
}

#[tokio::test]
async fn reader_skew_target_unsafe_integers_are_malformed() {
    let (consumer, mut wire) = fixture();
    consumer.shared.lock_inner().route_open_capabilities = Some(RouteOpenCapabilities::default());
    for (id, field) in ["spawn", "authority_epoch"].into_iter().enumerate() {
        let mut authority = target();
        authority[field] = json!(1_u64 << 53);
        let call = open(Arc::clone(&consumer), id, true);
        let request = wire.recv().await.unwrap().frame;
        accept(&consumer, &request, (id + 10) as u16, Some(authority)).await;
        assert!(
            call.await.unwrap().is_err(),
            "unsafe {field} must be malformed, not rounded"
        );
    }
}

#[tokio::test]
async fn reader_skew_catalog_watch_decodes_initial_and_coalesced_pushes_and_keeps_errors() {
    let (consumer, mut wire) = fixture();
    let mut stream = consumer.catalog_watch().await.unwrap();
    let request = wire.recv().await.unwrap().frame;
    assert_eq!(request.header.channel, 0);
    assert_ne!(request.header.encode()[6] & FLAG_SUBSCRIPTION, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap(),
        json!({"op":"catalog.watch"})
    );
    for generation in [4, 19] {
        dispatch_frame(
            &consumer.shared,
            1,
            frame(
                request.header.corr,
                FrameType::StreamData,
                json!({"op":"catalog.watch", "generation":generation, "future":true}),
            ),
        )
        .await;
    }
    dispatch_frame(
        &consumer.shared,
        1,
        frame(
            request.header.corr,
            FrameType::Error,
            json!({"code":"future_watch_error", "message":"terminal"}),
        ),
    )
    .await;
    assert_eq!(stream.next().await.unwrap().unwrap().generation, 4);
    assert_eq!(stream.next().await.unwrap().unwrap().generation, 19);
    assert_eq!(
        stream.next().await.unwrap_err().code(),
        Some("future_watch_error")
    );
    assert!(stream.next().await.unwrap().is_none());
}

const UPDATES_WATCH_VECTORS: &str =
    include_str!("../../../../vectors/updates-v1/daemon-watch.jsonl");

fn updates_watch_samples() -> impl Iterator<Item = Value> {
    UPDATES_WATCH_VECTORS
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
}

#[tokio::test]
async fn updates_status_decodes_both_refresh_modes_and_preserves_refusal_code() {
    let (consumer, mut wire) = fixture();
    let pending = serde_json::from_str(include_str!(
        "../../../../vectors/updates-v1/daemon-pending.json"
    ))
    .unwrap();
    let opening = updates_watch_samples().next().unwrap();

    for (refresh, request_body, response_body, outcome) in [
        (
            false,
            json!({"op":"updates.status"}),
            opening["body"]["status"].clone(),
            None,
        ),
        (
            true,
            json!({"op":"updates.status", "refresh":true}),
            pending,
            Some(crate::UpdatesRefresh::Pending),
        ),
    ] {
        let caller = Arc::clone(&consumer);
        let call = tokio::spawn(async move { caller.updates_status(refresh).await });
        let request = wire.recv().await.unwrap().frame;
        assert_eq!(request.header.ty, FrameType::Request);
        assert_eq!(request.header.channel, 0);
        assert_eq!(request.header.epoch, 0);
        assert_eq!(
            serde_json::from_slice::<Value>(&request.body).unwrap(),
            request_body
        );
        reply(&consumer, request.header.corr, response_body).await;
        let reply: crate::UpdatesStatusReply = call.await.unwrap().unwrap();
        assert_eq!(reply.status, crate::UpdatesStatus::new(None, true));
        assert_eq!(reply.refresh, outcome);
    }

    let caller = Arc::clone(&consumer);
    let call = tokio::spawn(async move { caller.updates_status(false).await });
    let request = wire.recv().await.unwrap().frame;
    assert!(
        dispatch_frame(
            &consumer.shared,
            1,
            frame(
                request.header.corr,
                FrameType::Error,
                json!({"code":"unknown_control_op", "message":"fixture refusal"}),
            ),
        )
        .await
    );
    assert_eq!(
        call.await.unwrap().unwrap_err().code(),
        Some("unknown_control_op")
    );
}

#[tokio::test]
async fn updates_watch_delivers_initial_and_changed_snapshots_then_clean_end() {
    let (consumer, mut wire) = fixture();
    let mut watch: crate::UpdatesSubscription = consumer.updates_watch().await.unwrap();
    let request = wire.recv().await.unwrap().frame;
    assert_eq!(request.header.ty, FrameType::Request);
    assert_eq!(request.header.channel, 0);
    assert_eq!(request.header.epoch, 0);
    assert_ne!(request.header.encode()[6] & FLAG_SUBSCRIPTION, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap(),
        json!({"op":"updates.watch"})
    );

    let corr = request.header.corr;
    for sample in updates_watch_samples().take(2) {
        assert!(
            dispatch_frame(
                &consumer.shared,
                1,
                frame(corr, FrameType::StreamData, sample["body"].clone()),
            )
            .await
        );
    }
    let end = Frame::build(
        FrameType::StreamEnd,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        Vec::new(),
    )
    .unwrap();
    assert!(dispatch_frame(&consumer.shared, 1, end).await);

    assert_eq!(
        watch.next().await.unwrap().unwrap(),
        crate::UpdatesStatus::new(None, true)
    );
    let changed = watch.next().await.unwrap().unwrap();
    assert!(!changed.refreshing);
    let report = changed.report.unwrap();
    assert_eq!(report.checked_at_ms, 1_000_000_000);
    assert_eq!(report.updates[0].id, "aft");
    assert!(watch.next().await.unwrap().is_none());
}

#[tokio::test]
async fn updates_watch_surfaces_lag_after_queued_snapshots() {
    let (consumer, mut wire) = fixture();
    let mut watch = consumer.updates_watch().await.unwrap();
    let corr = wire.recv().await.unwrap().frame.header.corr;
    for sample in updates_watch_samples().take(6) {
        let kind = match sample["type"].as_str().unwrap() {
            "STREAM_DATA" => FrameType::StreamData,
            "ERROR" => FrameType::Error,
            other => panic!("unexpected watch sample frame type: {other}"),
        };
        assert!(
            dispatch_frame(
                &consumer.shared,
                1,
                frame(corr, kind, sample["body"].clone()),
            )
            .await
        );
    }
    for refreshing in [true, false, true, false, true] {
        assert_eq!(watch.next().await.unwrap().unwrap().refreshing, refreshing);
    }
    assert_eq!(
        watch.next().await.unwrap_err().code(),
        Some(crate::UPDATES_WATCH_LAGGED)
    );
    assert!(watch.next().await.unwrap().is_none());
}

#[tokio::test]
async fn reader_skew_catalog_authority_fields_are_optional_discovery_facts() {
    let (consumer, mut wire) = fixture();
    for enriched in [true, false] {
        let caller = Arc::clone(&consumer);
        let call = tokio::spawn(async move { caller.catalog_list().await });
        let request = wire.recv().await.unwrap().frame;
        let mut entry = json!({"module_id":"provider", "roles":[], "control_ops":[]});
        if enriched {
            entry.as_object_mut().unwrap().extend(json!({
                "incarnation":"daemon-1", "spawn":7, "first_party":true, "origin":"future",
                "requested_declarations_digest":"requested", "approved_declarations_digest":"approved",
                "approved_declarations":{"provider":{"future":true}},
                "requested_declarations":{"provider":{"future":false}}
            }).as_object().unwrap().clone());
        }
        reply(
            &consumer,
            request.header.corr,
            json!({"op":"catalog.list", "generation":1, "modules":[entry], "subc_ops":[]}),
        )
        .await;
        let result = call.await.unwrap().unwrap();
        let entry = &result.modules[0];
        if enriched {
            assert_eq!(entry.incarnation.as_deref(), Some("daemon-1"));
            assert_eq!(entry.spawn, Some(7));
            assert_eq!(entry.first_party, Some(true));
            assert_eq!(entry.origin, Some(crate::CatalogOrigin::Other));
            assert_eq!(
                entry.requested_declarations_digest.as_deref(),
                Some("requested")
            );
            assert_eq!(
                entry.approved_declarations_digest.as_deref(),
                Some("approved")
            );
            assert!(
                entry.approved_declarations.as_ref().unwrap()["provider"]["future"]
                    .as_bool()
                    .unwrap()
            );
            assert!(
                !entry.requested_declarations.as_ref().unwrap()["provider"]["future"]
                    .as_bool()
                    .unwrap()
            );
        } else {
            assert_eq!(entry.incarnation, None);
            assert_eq!(entry.spawn, None);
            assert_eq!(entry.first_party, None);
            assert_eq!(entry.origin, None);
            assert_eq!(entry.requested_declarations_digest, None);
            assert_eq!(entry.approved_declarations_digest, None);
            assert_eq!(entry.approved_declarations, None);
            assert_eq!(entry.requested_declarations, None);
        }
    }
}

#[tokio::test]
async fn reader_skew_catalog_list_keeps_not_running_modules() {
    let (consumer, mut wire) = fixture();
    let caller = Arc::clone(&consumer);
    let call = tokio::spawn(async move { caller.catalog_list().await });
    let request = wire.recv().await.unwrap().frame;
    reply(
        &consumer,
        request.header.corr,
        json!({
            "op": "catalog.list", "generation": 7, "subc_ops": [],
            "modules": [{
                "module_id": "provider", "state": "stopped", "ready": false,
                "roles": [], "control_ops": ["inspect"]
            }]
        }),
    )
    .await;
    let result = call.await.unwrap().unwrap();
    let [entry] = result.modules.as_slice() else {
        panic!("expected one installed module, got {:?}", result.modules);
    };
    assert_eq!(entry.state, Some(crate::CatalogState::Stopped));
    assert!(!entry.is_running());
    assert_eq!(entry.control_ops, ["inspect"]);
    assert_eq!(entry.incarnation, None);
}

#[tokio::test]
async fn reader_skew_catalog_configured_enabled_is_optional() {
    let (consumer, mut wire) = fixture();
    let caller = Arc::clone(&consumer);
    let call = tokio::spawn(async move { caller.catalog_list().await });
    let request = wire.recv().await.unwrap().frame;
    reply(
        &consumer,
        request.header.corr,
        json!({
            "op": "catalog.list", "generation": 7, "subc_ops": [],
            "modules": [
                {"module_id": "runtime-stopped", "state": "disabled", "configured_enabled": true,
                 "roles": [], "control_ops": []},
                {"module_id": "settings-disabled", "state": "disabled", "configured_enabled": false,
                 "roles": [], "control_ops": []},
                {"module_id": "legacy", "roles": [], "control_ops": []}
            ]
        }),
    )
    .await;
    let result = call.await.unwrap().unwrap();
    assert_eq!(
        result
            .modules
            .iter()
            .map(|entry| entry.configured_enabled)
            .collect::<Vec<_>>(),
        [Some(true), Some(false), None]
    );
}

#[tokio::test]
async fn reader_skew_catalog_capability_resolution_ignores_stopped_claimants() {
    let (consumer, mut wire) = fixture();
    let response = json!({
        "op": "catalog.list", "generation": 7, "subc_ops": [],
        "modules": [
            {"module_id": "stopped", "state": "stopped", "ready": false,
             "roles": [], "control_ops": [],
             "capabilities": {"provides": ["stopped/v1", "mixed/v1"]}},
            {"module_id": "running", "state": "running", "ready": false,
             "roles": [], "control_ops": [],
             "capabilities": {"provides": ["mixed/v1", "many/v1"]}},
            {"module_id": "second", "state": "running", "ready": true,
             "roles": [], "control_ops": [],
             "capabilities": {"provides": ["many/v1"]}},
            {"module_id": "legacy", "ready": false,
             "roles": [], "control_ops": [],
             "capabilities": {"provides": ["legacy/v1"]}},
        ]
    });
    for (capability, expected) in [
        ("stopped/v1", Err("capability_unprovided")),
        ("mixed/v1", Ok("running")),
        ("many/v1", Err("capability_ambiguous")),
        ("legacy/v1", Ok("legacy")),
    ] {
        let caller = Arc::clone(&consumer);
        let call = tokio::spawn(async move { caller.resolve_provider(capability).await });
        let request = wire.recv().await.unwrap().frame;
        reply(&consumer, request.header.corr, response.clone()).await;
        match (call.await.unwrap(), expected) {
            (Ok(provider), Ok(expected)) => assert_eq!(provider, expected),
            (Err(err), Err(code)) => assert_eq!(err.code(), Some(code)),
            (actual, expected) => panic!("{capability}: expected {expected:?}, got {actual:?}"),
        }
    }
}

#[tokio::test]
async fn find_provider_asks_for_the_whole_list_before_it_says_nobody() {
    let (consumer, mut wire) = fixture();
    let list = |modules: Value| {
        json!({
            "op": "catalog.list", "generation": 7, "subc_ops": [],
            "catalog_complete": true, "modules": modules,
        })
    };
    let router = json!({"module_id": "router", "state": "restarting", "ready": false,
        "configured_enabled": true, "roles": [], "control_ops": [],
        "capabilities": {"provides": ["routing/v1"]}});
    let undeclared = json!({"module_id": "new", "state": "starting", "ready": false,
        "configured_enabled": true, "roles": [], "control_ops": []});
    for (replies, expected) in [
        (
            vec![list(json!([router]))],
            CapabilityProvider::Away(vec![(
                "router".into(),
                subc_control::CatalogState::Restarting,
            )]),
        ),
        (
            vec![list(json!([])), list(json!([]))],
            CapabilityProvider::NotOffered,
        ),
        (
            vec![list(json!([])), list(json!([undeclared]))],
            CapabilityProvider::Unknown,
        ),
    ] {
        let caller = Arc::clone(&consumer);
        let call = tokio::spawn(async move { caller.find_provider("routing/v1").await });
        for (nth, response) in replies.into_iter().enumerate() {
            let request = wire.recv().await.unwrap().frame;
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body.get("provides").is_some(), nth == 0, "{body}");
            reply(&consumer, request.header.corr, response).await;
        }
        assert_eq!(call.await.unwrap().unwrap(), expected);
    }
}

#[tokio::test]
async fn find_provider_reports_ambiguity_when_two_start_between_looks() {
    let (consumer, mut wire) = fixture();
    let caller = Arc::clone(&consumer);
    let call = tokio::spawn(async move { caller.find_provider("routing/v1").await });
    let running = |id| {
        json!({"module_id": id, "state": "running", "ready": true,
            "roles": [], "control_ops": [], "capabilities": {"provides": ["routing/v1"]}})
    };
    for (generation, modules) in [(7, json!([])), (8, json!([running("z"), running("a")]))] {
        let request = wire.recv().await.unwrap().frame;
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body.get("provides").is_some(), generation == 7, "{body}");
        reply(
            &consumer,
            request.header.corr,
            json!({"op": "catalog.list", "generation": generation, "modules": modules,
                "catalog_complete": true, "subc_ops": []}),
        )
        .await;
    }
    match call.await.unwrap() {
        Err(CallError::CapabilityAmbiguous {
            capability,
            claimants,
        }) => {
            assert_eq!(capability, "routing/v1");
            assert_eq!(claimants, ["a", "z"]);
        }
        other => panic!("expected two running providers, got {other:?}"),
    }
}

#[test]
fn reader_skew_authority_changed_reopens_and_stale_epoch_is_retryable_not_never_forwarded() {
    let push = ControlPush {
        op: "route.closed".into(),
        body: json!({"reason":"authority_changed"}),
    };
    assert_eq!(
        push.route_close_reason(),
        Some(RouteCloseReason::AuthorityChanged)
    );
    assert_eq!(
        push.route_close_reason().unwrap().disposition(),
        RouteCloseDisposition::MayReopen
    );
    assert_eq!(
        RouteCloseReason::from_wire("future").disposition(),
        RouteCloseDisposition::MustNotReopen
    );
    let refusal: ErrorBody =
        serde_json::from_value(json!({"code":"stale_authority_epoch", "message":"changed"}))
            .unwrap();
    assert!(is_retryable_route_open_code(&refusal.code));
    assert!(!is_daemon_refusal_before_forward(
        true,
        Flags::new(false, Priority::Interactive, false).with_daemon_origin(),
        &refusal.code
    ));
}

#[test]
fn reader_skew_declared_close_reasons_cover_every_mapped_variant() {
    let source = syn::parse_file(include_str!("../consumer.rs")).unwrap();
    let implementation = source
        .items
        .iter()
        .find_map(|item| {
            let syn::Item::Impl(implementation) = item else {
                return None;
            };
            let syn::Type::Path(path) = implementation.self_ty.as_ref() else {
                return None;
            };
            (path.path.is_ident("RouteCloseReason")).then_some(implementation)
        })
        .unwrap();
    let decoder = implementation
        .items
        .iter()
        .find_map(|item| {
            let syn::ImplItem::Fn(method) = item else {
                return None;
            };
            (method.sig.ident == "from_wire").then_some(method)
        })
        .unwrap();
    let syn::Stmt::Expr(syn::Expr::Match(mapping), _) = &decoder.block.stmts[0] else {
        panic!("inspect the wire mappings when the decoder structure changes")
    };
    let mapped: BTreeSet<_> = mapping
        .arms
        .iter()
        .filter_map(|arm| {
            let syn::Pat::Lit(literal) = &arm.pat else {
                return None;
            };
            let syn::Lit::Str(name) = &literal.lit else {
                return None;
            };
            Some(name.value())
        })
        .collect();
    assert!(mapped.contains("authority_changed"));
    let declared: BTreeSet<_> = ACCEPTED_CLOSE_REASONS
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    let drain_only: BTreeSet<_> = MODULE_DRAIN_ONLY_CLOSE_REASONS
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    assert!(
        declared.is_disjoint(&drain_only),
        "a module-drain-only reason must not be declared on client routes"
    );
    assert_eq!(
        mapped,
        declared.union(&drain_only).cloned().collect(),
        "every handled wire reason must be declared or listed as module-drain-only"
    );
}

// Older scripted daemons have no capability exchange in their transcripts.
// Treat in-memory fixtures as if server.describe advertised no close-reason support.
// New connection installs still reset the cache and exercise discovery.
pub(super) fn legacy_shared(path: PathBuf, opts: ConsumerOptions) -> Shared {
    let shared = Shared::new(path, opts);
    shared.lock_inner().route_open_capabilities = Some(RouteOpenCapabilities::default());
    shared
}

// Socket fixtures keep their existing transcript while answering the new,
// advisory capability probe like an older daemon. Production readers never use
// this adapter; discovery tests above inspect the probe without it.
pub(super) async fn legacy_read_frame<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
) -> Result<Option<Frame>, FrameIoError> {
    loop {
        let Some(request) = subc_transport::read_frame(stream).await? else {
            return Ok(None);
        };
        if request.header.ty != FrameType::Request || request.body != br#"{"op":"server.describe"}"# {
            return Ok(Some(request));
        }
        let response = frame(
            request.header.corr,
            FrameType::Response,
            json!({"op":"server.describe", "protocol_ver":1, "subc_ops":[], "capabilities":[], "connected_clients":1}),
        );
        write_frame(stream, &response).await?;
        stream.flush().await.map_err(FrameIoError::Io)?;
    }
}
