use super::*;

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
