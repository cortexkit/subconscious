use super::*;
use crate::consumer::route_open::{DAEMON_NOT_DESCRIBED, UNANSWERED_DESCRIPTION_PAUSE};

const CALL_BODY: &[u8] = b"\x00request\xff";
const REPLY_BODY: &[u8] = b"\x00reply\xfe";
type ReplyFuture<'a> = Pin<Box<dyn Future<Output = Result<CallReply, CallError>> + Send + 'a>>;

fn pin(spawn: u64) -> RouteTargetPin {
    RouteTargetPin {
        incarnation: "test-daemon".into(),
        spawn,
    }
}

fn head() -> serde_json::Value {
    serde_json::json!({"method": "chunk"})
}

fn managed_call(
    consumer: &SubcConsumer,
    pin: RouteTargetPin,
    opts: CallOptions,
    framed: bool,
) -> (CancelHandle, ReplyFuture<'_>) {
    let target = restart_target("plexus");
    let identity = restart_identity();
    if framed {
        let (cancel, reply) = consumer.call_framed_cancellable_with_reply_with_target_pin(
            target,
            identity,
            pin,
            head(),
            CALL_BODY.to_vec(),
            opts,
        );
        (cancel, Box::pin(reply))
    } else {
        let (cancel, reply) = consumer.call_cancellable_with_reply_with_target_pin(
            target,
            identity,
            pin,
            CALL_BODY.to_vec(),
            opts,
        );
        (cancel, Box::pin(reply))
    }
}

async fn assert_open(
    wire: &mut mpsc::Receiver<WriteCommand>,
    pin: &RouteTargetPin,
    scope: Option<&ScopeSelector>,
) -> u64 {
    let (corr, open) = next_route_open(wire, "expected a separate pinned open").await;
    assert_eq!(open["expect_target"], serde_json::to_value(pin).unwrap());
    assert_eq!(
        open.get("scope").cloned(),
        scope.map(|scope| serde_json::to_value(scope).unwrap())
    );
    corr
}

fn assert_request(frame: &Frame, channel: u16, framed: bool) {
    assert_eq!(frame.header.ty, FrameType::Request);
    assert_eq!(frame.header.channel, channel);
    assert_eq!(frame.header.flags.is_binary(), framed);
    let expected = if framed {
        subc_protocol::framed_body::encode(&head(), CALL_BODY).unwrap()
    } else {
        CALL_BODY.to_vec()
    };
    assert_eq!(frame.body, expected);
}

async fn send_reply(shared: &Arc<Shared>, frame: &Frame, binary: bool) {
    let reply = Frame::build(
        FrameType::Response,
        Flags::new(binary, Priority::Interactive, false),
        frame.header.channel,
        frame.header.epoch,
        frame.header.corr,
        REPLY_BODY.to_vec(),
    )
    .unwrap();
    assert!(dispatch_frame(shared, 1, reply).await);
}

async fn send_reload_refusal(shared: &Arc<Shared>, request: &Frame) {
    let header = request.header;
    let refusal = Frame::build(
        FrameType::Error,
        Flags::new(false, Priority::Interactive, false).with_daemon_origin(),
        header.channel,
        header.epoch,
        header.corr,
        serde_json::to_vec(&reloading()).unwrap(),
    )
    .unwrap();
    assert!(dispatch_frame(shared, 1, refusal).await);
}

#[tokio::test(start_paused = true)]
async fn target_pin_cancellable_reopens_with_original_pin_before_resend() {
    for framed in [false, true] {
        let (shared, consumer, mut wire) = route_open_stand_in(seeded_random(1));
        {
            let mut inner = shared.lock_inner();
            inner.route_open_capabilities = None;
            inner.daemon_origin_trusted = true;
        }
        let pin = pin(4);
        let (_cancel, mut reply) =
            managed_call(&consumer, pin.clone(), CallOptions::default(), framed);
        assert_pending(reply.as_mut()).await;
        reader_skew_tests::describe(
            &consumer,
            &mut wire,
            serde_json::json!([ROUTE_OPEN_EXPECT_TARGET_CAPABILITY]),
        )
        .await;
        assert_pending(reply.as_mut()).await;
        let corr = assert_open(&mut wire, &pin, None).await;
        assert!(dispatch_frame(&shared, 1, route_open_answer(corr, 41, None)).await);

        assert_pending(reply.as_mut()).await;
        let command = wire.try_recv().expect("initial request");
        assert!(shared.mark_pending_accepted(command.pending.unwrap()));
        assert_request(&command.frame, 41, framed);
        send_reload_refusal(&shared, &command.frame).await;

        assert_pending(reply.as_mut()).await;
        let corr = assert_open(&mut wire, &pin, None).await;
        assert!(dispatch_frame(&shared, 1, route_open_answer(corr, 42, None)).await);
        assert_pending(reply.as_mut()).await;
        let resend = wire.try_recv().expect("resend on the reopened route").frame;
        assert_request(&resend, 42, framed);
        send_reply(&shared, &resend, framed).await;
        let reply = reply.await.unwrap();
        assert_eq!(reply.is_binary(), framed);
        assert_eq!(reply.body(), REPLY_BODY);
        assert!(wire.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn target_pin_explicit_handle_shares_only_the_matching_pin_and_scope() {
    let (shared, consumer, mut wire) = route_open_stand_in(seeded_random(1));
    {
        let mut inner = shared.lock_inner();
        inner.route_open_capabilities = None;
        inner.daemon_origin_trusted = true;
    }
    let scope = scope_selector("owner", "session", 1);
    let scoped_opts = CallOptions {
        scope: Some(scope.clone()),
        ..CallOptions::default()
    };
    let target = restart_target("plexus");
    let identity = restart_identity();
    let mut routes = Vec::new();
    for (channel, pin, opts) in [
        (41, pin(1), CallOptions::default()),
        (42, pin(1), scoped_opts.clone()),
        (43, pin(2), scoped_opts.clone()),
    ] {
        let mut open = Box::pin(consumer.open_route_with_target_pin(
            target.clone(),
            identity.clone(),
            pin.clone(),
            opts.clone(),
        ));
        assert_pending(open.as_mut()).await;
        if channel == 41 {
            reader_skew_tests::describe(
                &consumer,
                &mut wire,
                serde_json::json!([ROUTE_OPEN_EXPECT_TARGET_CAPABILITY]),
            )
            .await;
            assert_pending(open.as_mut()).await;
        }
        let corr = assert_open(&mut wire, &pin, opts.scope.as_ref()).await;
        assert!(dispatch_frame(&shared, 1, route_open_answer(corr, channel, None)).await);
        routes.push(open.await.unwrap());
    }
    let [unscoped, scoped, other_pin] = routes.try_into().unwrap();

    for framed in [false, true] {
        let (cancel, unpolled) = managed_call(&consumer, pin(1), scoped_opts.clone(), framed);
        drop(unpolled);
        assert_eq!(cancel.cancel().await, crate::CancelOutcome::Settled);
        assert!(
            wire.try_recv().is_err(),
            "dropping an unpolled call sends nothing"
        );

        let (cancel, mut reply) = managed_call(&consumer, pin(1), scoped_opts.clone(), framed);
        assert_eq!(cancel.cancel().await, crate::CancelOutcome::Requested);
        assert!(wire.try_recv().is_err(), "the unpolled call must be lazy");
        assert_pending(reply.as_mut()).await;
        let request = wire.try_recv().expect("request on the cached route").frame;
        assert_request(&request, scoped.channel, framed);
        let cancel_frame = wire.try_recv().expect("recorded cancellation").frame;
        assert_eq!(cancel_frame.header.ty, FrameType::Cancel);
        assert_eq!(cancel_frame.header.channel, request.header.channel);
        assert_eq!(cancel_frame.header.epoch, request.header.epoch);
        assert_eq!(cancel_frame.header.corr, request.header.corr);
        assert!(cancel_frame.body.is_empty());
        assert_eq!(
            cancel.cancel().await,
            crate::CancelOutcome::AlreadyCancelled
        );
        send_reply(&shared, &request, !framed).await;
        let reply = reply.await.unwrap();
        assert_eq!(reply.is_binary(), !framed);
        assert_eq!(reply.body(), REPLY_BODY);
        assert_eq!(
            cancel.cancel().await,
            crate::CancelOutcome::AlreadyCancelled
        );
        assert!(wire.try_recv().is_err());
    }

    let mut sub = consumer
        .subscribe_route(&scoped, b"watch".to_vec(), SubscribeOptions::default())
        .await
        .unwrap();
    let watch = wire.try_recv().expect("watch on the pinned handle").frame;
    assert_eq!(watch.header.ty, FrameType::Request);
    assert_eq!(watch.header.channel, scoped.channel);
    assert_eq!(watch.body, b"watch");
    sub.unsubscribe().unwrap();
    assert_eq!(sub.ended().await, SubscriptionEnd::Cancelled);
    assert_eq!(wire.try_recv().unwrap().frame.header.ty, FrameType::Cancel);

    consumer
        .close_route_with_target_pin(
            target.clone(),
            identity.clone(),
            pin(1),
            CloseRouteOptions {
                scope: Some(scope),
                ..CloseRouteOptions::default()
            },
        )
        .await;
    let goodbye = wire.try_recv().expect("close matching pin and scope").frame;
    assert_eq!(goodbye.header.ty, FrameType::Goodbye);
    assert_eq!(goodbye.header.channel, scoped.channel);
    assert!(matches!(
        shared.route_state(scoped),
        Err(CallError::StaleRouteHandle(_))
    ));
    for (pin, opts, expected) in [
        (pin(1), CallOptions::default(), unscoped),
        (pin(2), scoped_opts, other_pin),
    ] {
        assert_eq!(
            consumer
                .open_route_with_target_pin(target.clone(), identity.clone(), pin, opts)
                .await
                .unwrap(),
            expected
        );
    }
    assert!(
        wire.try_recv().is_err(),
        "nonmatching entries remain cached"
    );

    let (_, reply) = consumer.request_cancellable_with_reply(
        &unscoped,
        CALL_BODY.to_vec(),
        false,
        CallOptions::default(),
    );
    let mut reply = Box::pin(reply);
    assert_pending(reply.as_mut()).await;
    let command = wire.try_recv().expect("request on an explicit handle");
    assert_request(&command.frame, unscoped.channel, false);
    assert!(shared.mark_pending_accepted(command.pending.unwrap()));
    send_reload_refusal(&shared, &command.frame).await;
    assert_eq!(
        reply.await.unwrap_err().code(),
        Some(error_codes::MODULE_RELOADING)
    );
    assert!(
        wire.try_recv().is_err(),
        "no reopen or resend on an explicit handle"
    );
}

/// A connection whose daemon has not been asked yet what it supports.
fn undescribed_stand_in() -> (Arc<Shared>, Arc<SubcConsumer>, mpsc::Receiver<WriteCommand>) {
    let (shared, consumer, wire) = route_open_stand_in(seeded_random(1));
    shared.lock_inner().route_open_capabilities = None;
    (shared, consumer, wire)
}

/// Install a new connection the way a reconnect does, with a scripted wire.
pub(super) fn install_scripted_connection(shared: &Arc<Shared>) -> mpsc::Receiver<WriteCommand> {
    let (client, _daemon) = tokio::io::duplex(1024);
    shared
        .install_reconnected(OpenedConnection {
            claim_bound: false,
            stream: Box::new(client),
            daemon_origin_trusted: true,
            daemon_ver: "0.39.0".into(),
        })
        .unwrap();
    let (writer, wire) = mpsc::channel(64);
    {
        // Keep the state the install left, but script the new connection's wire.
        let mut inner = shared.lock_inner();
        inner.reader_task.take().unwrap().abort();
        inner.writer_task.take().unwrap().abort();
        inner.writer = Some(writer);
    }
    wire
}

/// The next request on the wire. A request that is written but not answered
/// also makes the client send a Ping, which is skipped. Fails rather than hangs
/// when no request comes, even after a description's whole wait.
async fn next_request(
    shared: &Arc<Shared>,
    wire: &mut mpsc::Receiver<WriteCommand>,
) -> (u64, serde_json::Value) {
    loop {
        let command = tokio::time::timeout(CAPABILITY_PROBE_TIMEOUT * 2, wire.recv())
            .await
            .expect("the client sent no request")
            .unwrap();
        if command.frame.header.ty == FrameType::Request {
            assert!(shared.mark_pending_accepted(command.pending.unwrap()));
            let body = serde_json::from_slice(&command.frame.body).unwrap();
            return (command.frame.header.corr, body);
        }
    }
}

/// Take a server.describe request and return its correlation id, unanswered.
async fn next_describe(shared: &Arc<Shared>, wire: &mut mpsc::Receiver<WriteCommand>) -> u64 {
    let (corr, body) = next_request(shared, wire).await;
    assert_eq!(body["op"], "server.describe");
    corr
}

async fn answer_describe(consumer: &SubcConsumer, corr: u64, capabilities: &[&str]) {
    let body = serde_json::json!({"op": "server.describe", "protocol_ver": 1, "subc_ops": [],
        "capabilities": capabilities, "connected_clients": 1});
    reader_skew_tests::reply(consumer, corr, body).await;
}

/// Open one route without a pin while the daemon stays silent about itself.
async fn open_with_unanswered_description(
    shared: &Arc<Shared>,
    consumer: &Arc<SubcConsumer>,
    wire: &mut mpsc::Receiver<WriteCommand>,
) {
    let open = tokio::spawn({
        let consumer = Arc::clone(consumer);
        async move {
            consumer
                .open_route(
                    restart_target("unpinned"),
                    restart_identity(),
                    CallOptions::default(),
                )
                .await
        }
    });
    next_describe(shared, wire).await;
    let (corr, body) = next_request(shared, wire).await;
    assert_eq!(body["op"], "route.open");
    let answer = route_open_answer(corr, 40, None);
    let generation = shared.lock_inner().generation;
    assert!(dispatch_frame(shared, generation, answer).await);
    open.await.unwrap().unwrap();
}

fn spawn_pinned_call(
    consumer: &Arc<SubcConsumer>,
    module_id: &'static str,
) -> JoinHandle<Result<Vec<u8>, CallError>> {
    let consumer = Arc::clone(consumer);
    tokio::spawn(async move {
        consumer
            .call_with_target_pin(
                restart_target(module_id),
                restart_identity(),
                pin(4),
                CALL_BODY.to_vec(),
                CallOptions::default(),
            )
            .await
    })
}

/// Serve a pinned call whose description was just answered.
async fn serve_pinned_call(
    shared: &Arc<Shared>,
    wire: &mut mpsc::Receiver<WriteCommand>,
    call: JoinHandle<Result<Vec<u8>, CallError>>,
) {
    let generation = shared.lock_inner().generation;
    let (corr, body) = next_request(shared, wire).await;
    assert_eq!(body["op"], "route.open");
    assert_eq!(body["expect_target"], serde_json::to_value(pin(4)).unwrap());
    assert!(dispatch_frame(shared, generation, route_open_answer(corr, 41, None)).await);
    let request = wire.recv().await.unwrap().frame;
    assert_request(&request, 41, false);
    let header = request.header;
    let reply = response_frame(
        header.channel,
        header.epoch,
        header.corr,
        REPLY_BODY.to_vec(),
    );
    assert!(dispatch_frame(shared, generation, reply).await);
    assert_eq!(call.await.unwrap().unwrap(), REPLY_BODY);
}

fn assert_daemon_not_described(err: &CallError) {
    assert!(err.is_not_sent(), "{err:?}");
    assert_eq!(err.not_sent_cause(), Some(NotSentCause::BeforeQueue));
    assert_eq!(err.never_forwarded(), Some(true));
    assert!(err.to_string().contains(DAEMON_NOT_DESCRIBED), "{err}");
}

fn assert_no_request(wire: &mut mpsc::Receiver<WriteCommand>) {
    while let Ok(command) = wire.try_recv() {
        assert_eq!(command.frame.header.ty, FrameType::Ping);
    }
}

#[tokio::test(start_paused = true)]
async fn target_pin_after_an_unanswered_description_asks_again_and_opens() {
    let (shared, consumer, mut wire) = undescribed_stand_in();
    open_with_unanswered_description(&shared, &consumer, &mut wire).await;

    let call = spawn_pinned_call(&consumer, "pinned");
    let corr = next_describe(&shared, &mut wire).await;
    answer_describe(&consumer, corr, &[ROUTE_OPEN_EXPECT_TARGET_CAPABILITY]).await;
    serve_pinned_call(&shared, &mut wire, call).await;
}

#[tokio::test(start_paused = true)]
async fn target_pin_with_a_second_unanswered_description_is_safe_to_repeat() {
    let (shared, consumer, mut wire) = undescribed_stand_in();
    open_with_unanswered_description(&shared, &consumer, &mut wire).await;

    let started = Instant::now();
    let call = spawn_pinned_call(&consumer, "pinned");
    next_describe(&shared, &mut wire).await;
    // An open without a pin already knows to go on without extensions, so it
    // must not wait for the description that the pinned call is waiting for.
    let mut unpinned = Box::pin(consumer.open_route(
        restart_target("bystander"),
        restart_identity(),
        CallOptions::default(),
    ));
    assert_pending(unpinned.as_mut()).await;
    let corr = next_request(&shared, &mut wire).await.0;
    assert!(dispatch_frame(&shared, 1, route_open_answer(corr, 42, None)).await);
    unpinned.await.unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);

    assert_daemon_not_described(&call.await.unwrap().unwrap_err());
    assert_eq!(started.elapsed(), CAPABILITY_PROBE_TIMEOUT);
    assert_no_request(&mut wire);

    let call = spawn_pinned_call(&consumer, "pinned");
    let corr = next_describe(&shared, &mut wire).await;
    answer_describe(&consumer, corr, &[ROUTE_OPEN_EXPECT_TARGET_CAPABILITY]).await;
    serve_pinned_call(&shared, &mut wire, call).await;
}

#[tokio::test(start_paused = true)]
async fn target_pin_opens_waiting_together_share_one_unanswered_description() {
    let (shared, consumer, mut wire) = undescribed_stand_in();
    let started = Instant::now();
    let first = spawn_pinned_call(&consumer, "first");
    let second = spawn_pinned_call(&consumer, "second");
    next_describe(&shared, &mut wire).await;
    assert_daemon_not_described(&first.await.unwrap().unwrap_err());
    assert_daemon_not_described(&second.await.unwrap().unwrap_err());
    assert_eq!(started.elapsed(), CAPABILITY_PROBE_TIMEOUT);
    assert_no_request(&mut wire);
}

#[tokio::test(start_paused = true)]
async fn target_pin_answer_without_the_capability_after_silence_is_final() {
    let (shared, consumer, mut wire) = undescribed_stand_in();
    open_with_unanswered_description(&shared, &consumer, &mut wire).await;

    for asks in [true, false] {
        let call = spawn_pinned_call(&consumer, "pinned");
        if asks {
            let corr = next_describe(&shared, &mut wire).await;
            answer_describe(&consumer, corr, &[ROUTE_CLOSE_REASONS_CAPABILITY]).await;
        }
        let err = call.await.unwrap().unwrap_err();
        assert_eq!(
            err.not_sent_cause(),
            Some(NotSentCause::RouteTargetPinUnsupported)
        );
        assert_no_request(&mut wire);
        tokio::time::advance(UNANSWERED_DESCRIPTION_PAUSE).await;
    }
}

#[tokio::test(start_paused = true)]
async fn new_connection_is_asked_even_if_the_last_one_left_the_description_unanswered() {
    let (shared, consumer, mut wire) = undescribed_stand_in();
    open_with_unanswered_description(&shared, &consumer, &mut wire).await;
    let mut wire = install_scripted_connection(&shared);
    // Within the pause after the unanswered question, only a new connection
    // makes an open without a pin ask.
    let _open = tokio::spawn({
        let consumer = Arc::clone(&consumer);
        async move {
            consumer
                .open_route(
                    restart_target("unpinned"),
                    restart_identity(),
                    CallOptions::default(),
                )
                .await
        }
    });
    next_describe(&shared, &mut wire).await;
}

#[tokio::test(start_paused = true)]
async fn target_pin_open_asks_the_next_connection_when_its_connection_ends_unanswered() {
    let (shared, consumer, mut wire) = undescribed_stand_in();
    let call = spawn_pinned_call(&consumer, "pinned");
    next_describe(&shared, &mut wire).await;
    let generation = shared.lock_inner().generation;
    // Hold the reconnect here, so that the open sees the connection end first.
    shared.lock_inner().reconnect = ReconnectState::Inline { generation };
    shared.handle_generation_drop(generation, "test connection drop".into());
    tokio::task::yield_now().await;
    let (writer, mut wire) = mpsc::channel(64);
    {
        let mut inner = shared.lock_inner();
        inner.generation += 1;
        inner.next_corr = Some(1);
        inner.writer = Some(writer);
        inner.route_open_capabilities = None;
        inner.reconnect = ReconnectState::Idle;
    }
    shared.notify.notify_waiters();
    let corr = next_describe(&shared, &mut wire).await;
    answer_describe(&consumer, corr, &[ROUTE_OPEN_EXPECT_TARGET_CAPABILITY]).await;
    serve_pinned_call(&shared, &mut wire, call).await;
}

#[tokio::test(start_paused = true)]
async fn description_from_a_replaced_connection_does_not_describe_the_new_one() {
    for (old_pins, new_pins) in [(false, true), (true, false)] {
        let capabilities = |pins| -> &[&str] {
            if pins {
                &[ROUTE_OPEN_EXPECT_TARGET_CAPABILITY]
            } else {
                &[]
            }
        };
        let (shared, consumer, mut old_wire) = undescribed_stand_in();
        // Polled by hand, so that the old answer has arrived but is not yet
        // processed when the new connection replaces the old one.
        let mut call = Box::pin(consumer.open_route_with_target_pin(
            restart_target("pinned"),
            restart_identity(),
            pin(4),
            CallOptions::default(),
        ));
        assert_pending(call.as_mut()).await;
        let corr = next_describe(&shared, &mut old_wire).await;
        answer_describe(&consumer, corr, capabilities(old_pins)).await;
        let mut wire = install_scripted_connection(&shared);

        assert_pending(call.as_mut()).await;
        let corr = next_describe(&shared, &mut wire).await;
        answer_describe(&consumer, corr, capabilities(new_pins)).await;
        if new_pins {
            assert_pending(call.as_mut()).await;
            let (corr, body) = next_request(&shared, &mut wire).await;
            assert_eq!(body["op"], "route.open");
            assert_eq!(body["expect_target"], serde_json::to_value(pin(4)).unwrap());
            let generation = shared.lock_inner().generation;
            assert!(dispatch_frame(&shared, generation, route_open_answer(corr, 41, None)).await);
            call.await.unwrap();
        } else {
            assert_eq!(
                call.await.unwrap_err().not_sent_cause(),
                Some(NotSentCause::RouteTargetPinUnsupported)
            );
            assert_no_request(&mut wire);
        }
    }
}

/// A pinned open learns that its daemon can pin, and then queues its request in
/// a separate step. Another thread can replace the connection in between, and
/// the new daemon can already have left another open's description unanswered.
/// This test starts the second step in that state, because no wait separates
/// the two steps for a test to interrupt.
#[tokio::test(start_paused = true)]
async fn target_pin_meeting_silence_of_a_newer_connection_when_sending_is_retried() {
    let (shared, consumer, mut wire) = undescribed_stand_in();
    open_with_unanswered_description(&shared, &consumer, &mut wire).await;

    let body = serde_json::to_vec(&ClientControlRequest::RouteOpen {
        busy_refusals: Some(true),
        target: restart_target("pinned"),
        identity: restart_identity(),
        consumer_identity: None,
        consumer_capabilities: None,
        role_versions: None,
        admission_facts: None,
        scope: None,
    })
    .unwrap();
    let mut request = RequestSend::control(body, Instant::now() + Duration::from_secs(5));
    request.retain_late_route_open = true;
    let err = shared
        .send_request_with_slot_and_identity(
            request,
            None,
            None,
            ControlRequestKind::Ordinary,
            Some(&pin(4)),
        )
        .await
        .expect_err("a pin must not be sent to a daemon that has not described itself");

    assert_eq!(err.not_sent_cause(), Some(NotSentCause::BeforeQueue));
    assert_eq!(err.never_forwarded(), Some(true));
    let CallError::NotSent(source) = &err else {
        panic!("{err:?}");
    };
    assert!(
        !ends_route_open_retries(source.downcast_ref().unwrap()),
        "the open must try again, which asks the new connection: {err}"
    );
    assert_no_request(&mut wire);
}
