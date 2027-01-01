use super::*;

async fn accepted_request(
    shared: &Arc<Shared>,
    rx: &mut mpsc::Receiver<WriteCommand>,
    request: Pin<&mut (impl Future + ?Sized)>,
) -> Frame {
    let command = tokio::select! {
        _ = request => panic!("request settled before it reached the writer"),
        command = tokio::time::timeout(Duration::from_secs(2), rx.recv()) => {
            command.expect("request was sent to the writer").expect("writer channel is open")
        }
    };
    assert_eq!(command.frame.header.ty, FrameType::Request);
    assert!(shared.mark_pending_accepted(command.pending.unwrap()));
    command.frame
}

async fn incoming_goodbye(shared: &Arc<Shared>, handle: RouteHandle) {
    let goodbye = Frame::build(
        FrameType::Goodbye,
        Flags::new(false, Priority::Passive, false),
        handle.channel,
        handle.epoch,
        0,
        Vec::new(),
    )
    .unwrap();
    assert!(dispatch_frame(shared, handle.connection_token(), goodbye).await);
    assert!(shared
        .ingress_handle(handle.connection_token(), handle.channel, handle.epoch)
        .is_none());
}

async fn finished<F: Future>(mut future: Pin<&mut F>) -> F::Output {
    std::future::poll_fn(|cx| {
        let Poll::Ready(output) = future.as_mut().poll(cx) else {
            panic!("the request must settle without advancing time");
        };
        Poll::Ready(output)
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn goodbye_router_refusal_reopens_and_resends_once() {
    for code in [
        error_codes::UNKNOWN_CHANNEL,
        error_codes::STALE_ROUTE_EPOCH,
        error_codes::MODULE_RELOADING,
    ] {
        let (shared, consumer, mut rx, _peer, _, route) = route_teardown_stand_in();
        rx.try_recv().unwrap();
        let mut call = Box::pin(consumer.call(
            restart_target("teardown"),
            restart_identity(),
            b"work".to_vec(),
            CallOptions::default(),
        ));
        let request = accepted_request(&shared, &mut rx, call.as_mut()).await;
        assert_eq!(request.header.channel, route.handle.channel);
        incoming_goodbye(&shared, route.handle).await;
        assert_pending(call.as_mut()).await;
        let refused = ErrorBody::new(code, "never forwarded");
        assert!(dispatch_frame(&shared, 1, route_error(&request, &refused, true)).await);
        assert_pending(call.as_mut()).await;
        tokio::time::timeout(
            Duration::from_secs(2),
            reader_skew_tests::describe(&consumer, &mut rx, serde_json::json!([])),
        )
        .await
        .expect("the reopened route probes capabilities");
        let (corr, _) = tokio::select! {
            result = call.as_mut() => panic!("managed call settled before reopening: {result:?}"),
            open = next_route_open(&mut rx, "replacement") => open,
        };
        assert!(dispatch_frame(&shared, 1, route_open_answer(corr, 41, None)).await);
        let resend = accepted_request(&shared, &mut rx, call.as_mut()).await;
        assert_eq!(resend.header.channel, 41);
        assert_eq!(resend.body, request.body);
        // Even a second proven refusal cannot produce a third attempt.
        assert!(dispatch_frame(&shared, 1, route_error(&resend, &refused, true)).await);
        let error = finished(call.as_mut()).await.unwrap_err();
        assert_eq!(error.never_forwarded(), Some(true), "{error:?}");
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn goodbye_unanswered_expires_with_original_error() {
    let (shared, consumer, mut rx, _peer, _, route) = route_teardown_stand_in();
    rx.try_recv().unwrap();
    let mut call = Box::pin(consumer.request(&route.handle, vec![], CallOptions::default()));
    let request = accepted_request(&shared, &mut rx, call.as_mut()).await;
    incoming_goodbye(&shared, route.handle).await;
    let forged = route_error(
        &request,
        &ErrorBody::new(error_codes::UNKNOWN_CHANNEL, "unmarked"),
        false,
    );
    assert!(dispatch_frame(&shared, 1, forged).await);
    tokio::time::advance(Duration::from_millis(249)).await;
    assert_pending(call.as_mut()).await;
    assert!(!shared.lock_inner().pending.is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    let error = finished(call.as_mut()).await.unwrap_err();
    assert_eq!(error.outcome_cause(), Some(OutcomeUnknownCause::RouteEnded));
    assert!(error.to_string().contains("route closed by subc"));
}

#[tokio::test(start_paused = true)]
async fn goodbye_wait_is_fenced_from_reopened_epoch_and_other_corr() {
    let (shared, consumer, mut rx, _peer, _, route) = route_teardown_stand_in();
    rx.try_recv().unwrap();
    let mut old = Box::pin(consumer.request(&route.handle, vec![], CallOptions::default()));
    let old_wire = accepted_request(&shared, &mut rx, old.as_mut()).await;
    incoming_goodbye(&shared, route.handle).await;

    let successor = RouteHandle::new(route.handle.channel, route.handle.epoch + 1, 1);
    shared
        .install_one_shot_route(RouteState {
            handle: successor,
            sem: Arc::new(Semaphore::new(1)),
            watch_sem: None,
            opted_in: false,
        })
        .unwrap();
    let mut new = Box::pin(consumer.request(&successor, vec![], CallOptions::default()));
    let new_wire = accepted_request(&shared, &mut rx, new.as_mut()).await;
    for (epoch, corr) in [
        (successor.epoch, old_wire.header.corr),
        (route.handle.epoch, new_wire.header.corr),
    ] {
        assert!(
            dispatch_frame(
                &shared,
                1,
                response_frame(successor.channel, epoch, corr, b"wrong".to_vec())
            )
            .await
        );
    }
    assert_pending(old.as_mut()).await;
    assert_pending(new.as_mut()).await;
    reply_to_drain_call(
        &shared,
        Frame {
            body: b"new".to_vec(),
            ..new_wire
        },
    )
    .await;
    assert_eq!(finished(new.as_mut()).await.unwrap(), b"new");
    assert_pending(old.as_mut()).await;
    assert!(
        dispatch_frame(
            &shared,
            1,
            response_frame(
                route.handle.channel,
                route.handle.epoch,
                old_wire.header.corr,
                b"old".to_vec()
            )
        )
        .await
    );
    assert_eq!(finished(old.as_mut()).await.unwrap(), b"old");
}

#[tokio::test(start_paused = true)]
async fn goodbye_after_progress_settles_without_waiting() {
    let (shared, consumer, mut rx, _peer, _, route) = route_teardown_stand_in();
    rx.try_recv().unwrap();
    let mut call = Box::pin(consumer.request(&route.handle, vec![], CallOptions::default()));
    let frame = accepted_request(&shared, &mut rx, call.as_mut()).await;
    let progress = Frame::build(
        FrameType::StreamData,
        frame.header.flags,
        frame.header.channel,
        frame.header.epoch,
        frame.header.corr,
        b"progress".to_vec(),
    )
    .unwrap();
    assert!(dispatch_frame(&shared, 1, progress).await);
    incoming_goodbye(&shared, route.handle).await;
    let error = finished(call.as_mut()).await.unwrap_err();
    assert_eq!(error.outcome_cause(), Some(OutcomeUnknownCause::RouteEnded));
}

#[tokio::test(start_paused = true)]
async fn goodbye_wait_ends_on_socket_drop_without_advancing_time() {
    let (shared, consumer, mut rx, peer, _, route) = route_teardown_stand_in();
    rx.try_recv().unwrap();
    let mut call = Box::pin(consumer.request(&route.handle, vec![], CallOptions::default()));
    accepted_request(&shared, &mut rx, call.as_mut()).await;
    incoming_goodbye(&shared, route.handle).await;
    assert_pending(call.as_mut()).await;
    let before = Instant::now();
    shared.lock_inner().reconnect = ReconnectState::Inline { generation: 1 };
    drop(peer);
    let error = tokio::time::timeout(Duration::from_millis(1), call.as_mut())
        .await
        .expect("the reader settles the request before time advances")
        .unwrap_err();
    assert_eq!(
        error.outcome_cause(),
        Some(OutcomeUnknownCause::ConnectionFailed)
    );
    assert_eq!(Instant::now(), before);
}

#[tokio::test(start_paused = true)]
async fn goodbye_wait_ends_at_request_deadline() {
    let (shared, consumer, mut rx, _peer, _, route) = route_teardown_stand_in();
    rx.try_recv().unwrap();
    let mut call = Box::pin(consumer.request(
        &route.handle,
        vec![],
        CallOptions {
            timeout: Duration::from_millis(50),
            ..CallOptions::default()
        },
    ));
    accepted_request(&shared, &mut rx, call.as_mut()).await;
    incoming_goodbye(&shared, route.handle).await;
    assert_pending(call.as_mut()).await;
    tokio::time::advance(Duration::from_millis(50)).await;
    let error = finished(call.as_mut()).await.unwrap_err();
    assert_eq!(error.outcome_cause(), Some(OutcomeUnknownCause::Deadline));
}

#[tokio::test(start_paused = true)]
async fn goodbye_wait_ends_when_the_caller_cancels() {
    let (shared, consumer, mut rx, _peer, _, route) = route_teardown_stand_in();
    rx.try_recv().unwrap();
    let (cancel, call) =
        consumer.request_cancellable(&route.handle, vec![], CallOptions::default());
    let mut call = Box::pin(call);
    accepted_request(&shared, &mut rx, call.as_mut()).await;
    incoming_goodbye(&shared, route.handle).await;
    assert_pending(call.as_mut()).await;
    assert_eq!(cancel.cancel().await, CancelOutcome::RouteClosed);
    let error = finished(call.as_mut()).await.unwrap_err();
    assert_eq!(error.outcome_cause(), Some(OutcomeUnknownCause::RouteEnded));
    assert!(rx.try_recv().is_err(), "closed route cannot relay a cancel");
}

async fn close(
    consumer: &SubcConsumer,
    handle: RouteHandle,
    by_handle: bool,
    opts: CloseRouteOptions,
) {
    if by_handle {
        consumer.close_handle(&handle, opts).await.unwrap();
    } else {
        consumer
            .close_route(restart_target("teardown"), restart_identity(), opts)
            .await;
    }
}

async fn assert_closed_once(
    shared: &Arc<Shared>,
    consumer: &SubcConsumer,
    rx: &mut mpsc::Receiver<WriteCommand>,
    route: &RouteState,
) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while shared
            .lock_inner()
            .route_epochs
            .contains_key(&route.handle.channel)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled close must queue GOODBYE and uninstall the handle");
    assert!(route.sem.is_closed());
    {
        let inner = shared.lock_inner();
        assert!(!inner.retired_routes.contains(&route.handle));
        assert!(!inner.retirement_goodbyes.contains(&route.handle));
        assert!(!inner.retirement_queue.contains(&route.handle));
    }
    // The fake daemon must receive exactly one old GOODBYE before a request on
    // the reused channel, even when dropping the close handed work to the flusher.
    tokio::time::timeout(
        Duration::from_secs(1),
        assert_reopened_request_after_goodbye(shared, consumer, rx, route.handle),
    )
    .await
    .expect("GOODBYE must precede the reopened request");
    assert!(
        rx.try_recv().is_err(),
        "close must not queue a second GOODBYE"
    );
}

async fn cancel_during_writer_wait(by_handle: bool) {
    let (shared, consumer, mut rx, _peer, key, route) = route_teardown_stand_in();
    let mut preceding = route.clone();
    preceding.handle = RouteHandle::new(route.handle.channel + 1, 31, 1);
    let preceding_key = RouteKey::new(
        &restart_target("preceding"),
        &restart_identity(),
        None,
        None,
    );
    shared
        .lock_inner()
        .cache_route(preceding_key.clone(), preceding.clone());
    shared.invalidate_route_with_deadline(&preceding_key, Some(preceding.handle), true);

    let mut closing = Box::pin(close(
        &consumer,
        route.handle,
        by_handle,
        CloseRouteOptions::default(),
    ));
    assert_pending(closing.as_mut()).await;
    assert!(!shared.lock_inner().routes.contains_key(&key));
    drop(closing);
    assert_eq!(
        shared.lock_inner().route_epochs.get(&route.handle.channel),
        Some(&route.handle),
        "the channel stays occupied while GOODBYE waits for writer capacity"
    );
    assert_eq!(rx.recv().await.unwrap().frame.body, b"filler");
    let goodbye = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(goodbye.header.ty, FrameType::Goodbye);
    assert_eq!(
        (goodbye.header.channel, goodbye.header.epoch),
        (preceding.handle.channel, preceding.handle.epoch),
        "cancelled closes must not overtake earlier retirement GOODBYEs"
    );
    assert_closed_once(&shared, &consumer, &mut rx, &route).await;
    consumer.close().await;
}

async fn cancel_during_drain(by_handle: bool) {
    let (shared, consumer, mut rx, _peer, key, route) = route_teardown_stand_in();
    assert_eq!(rx.recv().await.unwrap().frame.body, b"filler");
    let mut request = Box::pin(consumer.request(
        &route.handle,
        b"unanswered".to_vec(),
        CallOptions::default(),
    ));
    assert_pending(request.as_mut()).await;
    let command = rx.recv().await.unwrap();
    assert_eq!(command.frame.header.ty, FrameType::Request);
    assert!(shared.mark_pending_accepted(command.pending.unwrap()));
    let mut closing = Box::pin(close(
        &consumer,
        route.handle,
        by_handle,
        CloseRouteOptions {
            drain: true,
            ..CloseRouteOptions::default()
        },
    ));
    assert_pending(closing.as_mut()).await;
    assert!(!shared.lock_inner().routes.contains_key(&key));
    assert!(!route.sem.is_closed(), "drain has not finished yet");
    drop(closing);
    assert!(route.sem.is_closed(), "cancellation must give up the drain");
    let error = request.await.unwrap_err();
    assert_eq!(error.close_reason(), Some(&RouteEndReason::ClosedByCaller));
    assert_eq!(error.outcome_cause(), Some(OutcomeUnknownCause::RouteEnded));
    assert!(shared.lock_inner().pending.is_empty());
    assert!(shared.lock_inner().wire_slots.is_empty());
    assert_closed_once(&shared, &consumer, &mut rx, &route).await;
    consumer.close().await;
}

async fn cancel_when_writer_becomes_ready(by_handle: bool) {
    // Exercise both sides of the readiness boundary deterministically: drop before
    // polling the ready close, or poll it to completion and then drop its future.
    for complete in [false, true] {
        let (shared, consumer, mut rx, _peer, _key, route) = route_teardown_stand_in();
        let mut closing = Box::pin(close(
            &consumer,
            route.handle,
            by_handle,
            CloseRouteOptions::default(),
        ));
        assert_pending(closing.as_mut()).await;
        assert_eq!(rx.recv().await.unwrap().frame.body, b"filler");
        if complete {
            closing.as_mut().await;
        }
        drop(closing);
        assert_closed_once(&shared, &consumer, &mut rx, &route).await;
        consumer.close().await;
    }
}

#[tokio::test]
async fn route_close_cancel_route_during_writer_wait() {
    cancel_during_writer_wait(false).await;
}

#[tokio::test]
async fn route_close_cancel_handle_during_writer_wait() {
    cancel_during_writer_wait(true).await;
}

#[tokio::test]
async fn route_close_cancel_route_during_drain() {
    cancel_during_drain(false).await;
}

#[tokio::test]
async fn route_close_cancel_handle_during_drain() {
    cancel_during_drain(true).await;
}

#[tokio::test]
async fn route_close_cancel_route_when_writer_becomes_ready() {
    cancel_when_writer_becomes_ready(false).await;
}

#[tokio::test]
async fn route_close_cancel_handle_when_writer_becomes_ready() {
    cancel_when_writer_becomes_ready(true).await;
}
#[tokio::test(start_paused = true)]
async fn route_closed_terminal_survives_goodbye_for_sent_and_unsent_calls() {
    for terminal in [Some(true), Some(false), None] {
        for accepted in [false, true] {
            for channels in [true, false] {
                for reason in [RouteCloseReason::Restart, RouteCloseReason::Reload] {
                    let (shared, consumer, mut rx, _peer, _key, route) = route_teardown_stand_in();
                    rx.recv().await.unwrap();
                    shared
                        .lock_inner()
                        .route_modules
                        .insert(route.handle.channel, "provider".into());
                    let mut request = Box::pin(consumer.request(
                        &route.handle,
                        b"unanswered".to_vec(),
                        CallOptions::default(),
                    ));
                    assert_pending(request.as_mut()).await;
                    let command = rx.recv().await.unwrap();
                    if accepted {
                        assert!(shared.mark_pending_accepted(command.pending.unwrap()));
                    }
                    let wire_reason = match reason {
                        RouteCloseReason::Restart => "restart",
                        RouteCloseReason::Reload => "reload",
                        _ => unreachable!(),
                    };
                    let mut body = serde_json::json!({
                        "op": "route.closed",
                        "module_id": "provider",
                        "reason": wire_reason,
                    });
                    if let Some(terminal) = terminal {
                        body["terminal"] = serde_json::json!(terminal);
                    }
                    if channels {
                        body["channels"] = serde_json::json!([route.handle.channel]);
                    }
                    let push = Frame::build(
                        FrameType::Push,
                        Flags(0),
                        0,
                        0,
                        0,
                        serde_json::to_vec(&body).unwrap(),
                    )
                    .unwrap();
                    dispatch_frame(&shared, 1, push).await;
                    let goodbye = Frame::build(
                        FrameType::Goodbye,
                        Flags(0),
                        route.handle.channel,
                        route.handle.epoch,
                        0,
                        vec![],
                    )
                    .unwrap();
                    dispatch_frame(&shared, 1, goodbye).await;
                    let error = request.await.unwrap_err();
                    assert_eq!(error.terminal(), terminal);
                    assert_eq!(
                        error.close_reason(),
                        Some(&RouteEndReason::Daemon(reason.clone()))
                    );
                    assert_eq!(
                        error.outcome_cause(),
                        accepted.then_some(OutcomeUnknownCause::RouteEnded)
                    );
                    assert_eq!(
                        error.not_sent_cause(),
                        (!accepted).then_some(NotSentCause::WriterRejected)
                    );
                    assert_eq!(reason.disposition(), RouteCloseDisposition::MayReopen);
                    consumer.close().await;
                }
            }
        }
    }
}
