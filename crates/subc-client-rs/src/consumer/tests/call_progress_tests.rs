use super::*;
use futures_util::FutureExt;

fn push_frame(handle: RouteHandle, corr: u64, body: &[u8]) -> Frame {
    Frame::build(
        FrameType::Push,
        Flags(0),
        handle.channel,
        handle.epoch,
        corr,
        body.to_vec(),
    )
    .unwrap()
}

async fn push(shared: &Arc<Shared>, handle: RouteHandle, corr: u64, body: &[u8]) {
    assert!(
        dispatch_frame(
            shared,
            handle.connection_token(),
            push_frame(handle, corr, body),
        )
        .await
    );
}

async fn respond(shared: &Arc<Shared>, request: &Frame) {
    assert!(
        dispatch_frame(
            shared,
            1,
            response_frame(
                request.header.channel,
                request.header.epoch,
                request.header.corr,
                request.body.clone(),
            ),
        )
        .await
    );
}

#[tokio::test]
async fn isolates_progress_by_call_and_routes_late_pushes_to_the_route_receiver() {
    let (shared, consumer, mut writer, handle, _) = reservation_stand_in(3, 3);
    let mut route = consumer.push_events(&handle).unwrap();
    let (_, mut first, first_reply) = consumer.request_cancellable_with_progress(
        &handle,
        b"first".to_vec(),
        false,
        CallOptions::default(),
    );
    let (_, mut second, second_reply) = consumer.request_cancellable_with_progress(
        &handle,
        b"second".to_vec(),
        false,
        CallOptions::default(),
    );
    tokio::pin!(first_reply, second_reply);
    assert_pending(first_reply.as_mut()).await;
    assert_pending(second_reply.as_mut()).await;
    let a = writer.try_recv().unwrap().frame;
    let b = writer.try_recv().unwrap().frame;
    assert_ne!(a.header.corr, b.header.corr);
    assert_eq!(first.last_frame_at(), None);

    push(&shared, handle, a.header.corr, b"first update").await;
    push(&shared, handle, a.header.corr, b"second update").await;
    assert!(route.try_recv().is_err());
    assert!(second.next().now_or_never().is_none());
    assert_eq!(second.last_frame_at(), None);

    respond(&shared, &a).await;
    push(&shared, handle, a.header.corr, b"late").await;
    assert_eq!(route.try_recv().unwrap().body, b"late");
    assert!(second.next().now_or_never().is_none());
    assert_eq!(first_reply.await.unwrap().body(), b"first");
    assert_eq!(
        first.next().now_or_never(),
        Some(Some(b"first update".to_vec()))
    );
    assert_eq!(
        first.next().now_or_never(),
        Some(Some(b"second update".to_vec()))
    );
    assert_eq!(first.next().now_or_never(), Some(None));

    respond(&shared, &b).await;
    assert_eq!(second_reply.await.unwrap().body(), b"second");
    assert_eq!(second.next().now_or_never(), Some(None));
}

#[tokio::test(start_paused = true)]
async fn full_progress_buffer_keeps_the_latest_time_without_stalling_a_sibling() {
    let (shared, consumer, mut writer, handle, _) = reservation_stand_in(2, 2);
    let (_, mut progress, reply) = consumer.request_cancellable_with_progress(
        &handle,
        b"progress".to_vec(),
        false,
        CallOptions::default(),
    );
    let (_, sibling) = consumer.request_cancellable_with_reply(
        &handle,
        b"sibling".to_vec(),
        false,
        CallOptions::default(),
    );
    tokio::pin!(reply, sibling);
    assert_pending(reply.as_mut()).await;
    assert_pending(sibling.as_mut()).await;
    let request = writer.try_recv().unwrap().frame;
    let sibling_request = writer.try_recv().unwrap().frame;
    let corr = request.header.corr;
    for byte in 0..64 {
        push(&shared, handle, corr, &[byte]).await;
    }
    assert_eq!(progress.last_frame_at(), Some(Instant::now()));
    tokio::time::advance(Duration::from_secs(3)).await;
    push(&shared, handle, corr, b"dropped").await;
    assert_eq!(progress.last_frame_at(), Some(Instant::now()));
    assert_eq!(consumer.pushes_dropped_no_receiver(), 0);
    assert_eq!(consumer.pushes_dropped_receiver_full(), 0);

    respond(&shared, &sibling_request).await;
    assert_eq!(sibling.await.unwrap().body(), b"sibling");
    respond(&shared, &request).await;
    assert_eq!(reply.await.unwrap().body(), b"progress");
    for byte in 0..64 {
        assert_eq!(progress.next().now_or_never(), Some(Some(vec![byte])));
    }
    assert_eq!(progress.next().now_or_never(), Some(None));
}

#[tokio::test]
async fn unmatched_pushes_keep_existing_route_delivery_and_counters() {
    let (shared, consumer, mut writer, handle, _) = reservation_stand_in(3, 3);
    let mut route = consumer.push_events(&handle).unwrap();
    let (_, mut progress, opted_in) = consumer.request_cancellable_with_progress(
        &handle,
        b"progress".to_vec(),
        false,
        CallOptions::default(),
    );
    let (_, ordinary) = consumer.request_cancellable_with_reply(
        &handle,
        b"ordinary".to_vec(),
        false,
        CallOptions::default(),
    );
    tokio::pin!(opted_in, ordinary);
    assert_pending(opted_in.as_mut()).await;
    assert_pending(ordinary.as_mut()).await;
    let tracked = writer.try_recv().unwrap().frame;
    let untracked = writer.try_recv().unwrap().frame;

    push(&shared, handle, 0, b"no correlation").await;
    push(&shared, handle, untracked.header.corr, b"ordinary push").await;
    assert_eq!(route.try_recv().unwrap().body, b"no correlation");
    assert_eq!(route.try_recv().unwrap().body, b"ordinary push");

    let generation = handle.connection_token();
    let other = RouteHandle::new(handle.channel + 1, handle.epoch, generation);
    shared.install_ingress_handle(other);
    push(&shared, other, tracked.header.corr, b"no route receiver").await;
    let stale = RouteHandle::new(handle.channel, handle.epoch + 1, generation);
    push(&shared, stale, tracked.header.corr, b"wrong epoch").await;
    assert_eq!(consumer.pushes_dropped_no_receiver(), 1);
    assert_eq!(consumer.dropped_route_frames(), 1);
    assert!(progress.next().now_or_never().is_none());
    assert_eq!(progress.last_frame_at(), None);

    respond(&shared, &untracked).await;
    assert_eq!(ordinary.await.unwrap().body(), b"ordinary");
    respond(&shared, &tracked).await;
    assert_eq!(opted_in.await.unwrap().body(), b"progress");
}

#[tokio::test]
async fn cancel_does_not_close_progress_before_the_provider_error() {
    let (shared, consumer, mut writer, handle, _) = reservation_stand_in(2, 1);
    let (cancel, mut progress, reply) = consumer.request_cancellable_with_progress(
        &handle,
        b"work".to_vec(),
        false,
        CallOptions::default(),
    );
    tokio::pin!(reply);
    assert_pending(reply.as_mut()).await;
    let request = writer.try_recv().unwrap().frame;
    assert_eq!(cancel.cancel().await, CancelOutcome::Sent);
    let cancel_frame = writer.try_recv().unwrap().frame;
    assert_eq!(cancel_frame.header.ty, FrameType::Cancel);
    assert_eq!(cancel_frame.header.corr, request.header.corr);

    push(&shared, handle, request.header.corr, b"one more update").await;
    let error = Frame::build(
        FrameType::Error,
        Flags(0),
        handle.channel,
        handle.epoch,
        request.header.corr,
        serde_json::to_vec(&ErrorBody::new("cancelled", "provider stopped")).unwrap(),
    )
    .unwrap();
    assert!(dispatch_frame(&shared, handle.connection_token(), error).await);
    assert_eq!(reply.await.unwrap_err().code(), Some("cancelled"));
    assert_eq!(
        progress.next().now_or_never(),
        Some(Some(b"one more update".to_vec()))
    );
    assert_eq!(progress.next().now_or_never(), Some(None));
}

#[tokio::test]
async fn dropping_progress_leaves_the_call_live_and_dropping_the_reply_ends_progress() {
    let (shared, consumer, mut writer, handle, _) = reservation_stand_in(2, 2);
    let mut route = consumer.push_events(&handle).unwrap();
    let (_, abandoned, reply) = consumer.request_cancellable_with_progress(
        &handle,
        b"work".to_vec(),
        false,
        CallOptions::default(),
    );
    drop(abandoned);
    tokio::pin!(reply);
    assert_pending(reply.as_mut()).await;
    let request = writer.try_recv().unwrap().frame;
    assert!(writer.try_recv().is_err());
    push(&shared, handle, request.header.corr, b"ignored").await;
    assert!(route.try_recv().is_err());
    respond(&shared, &request).await;
    assert_eq!(reply.await.unwrap().body(), b"work");

    let (_, mut progress, unpolled) = consumer.request_cancellable_with_progress(
        &handle,
        Vec::new(),
        false,
        CallOptions::default(),
    );
    drop(unpolled);
    assert_eq!(progress.next().now_or_never(), Some(None));

    let (_, mut progress, reply) = consumer.request_cancellable_with_progress(
        &handle,
        Vec::new(),
        false,
        CallOptions::default(),
    );
    let mut reply = Box::pin(reply);
    assert_pending(reply.as_mut()).await;
    let request = writer.try_recv().unwrap().frame;
    push(&shared, handle, request.header.corr, b"buffered").await;
    drop(reply);
    assert_eq!(
        progress.next().now_or_never(),
        Some(Some(b"buffered".to_vec()))
    );
    assert_eq!(progress.next().now_or_never(), Some(None));
    assert!(writer.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn progress_does_not_extend_the_hard_deadline() {
    let (shared, consumer, mut writer, handle, _) = reservation_stand_in(2, 1);
    let timeout = Duration::from_secs(5);
    let opts = CallOptions {
        timeout,
        ..CallOptions::default()
    };
    let (_, mut progress, reply) =
        consumer.request_cancellable_with_progress(&handle, b"work".to_vec(), false, opts);
    tokio::pin!(reply);
    let start = Instant::now();
    assert_pending(reply.as_mut()).await;
    let written = writer.try_recv().unwrap();
    assert!(shared.mark_pending_accepted(written.pending.unwrap()));
    tokio::time::advance(Duration::from_secs(4)).await;
    push(&shared, handle, written.frame.header.corr, b"still working").await;
    assert_pending(reply.as_mut()).await;

    let error = reply.await.unwrap_err();
    assert_eq!(error.outcome_cause(), Some(OutcomeUnknownCause::Deadline));
    assert_eq!(Instant::now(), start + timeout);
    assert_eq!(
        progress.next().now_or_never(),
        Some(Some(b"still working".to_vec()))
    );
    assert_eq!(progress.next().now_or_never(), Some(None));
}

#[tokio::test]
async fn reconnect_cannot_deliver_old_generation_progress_to_a_reused_correlation() {
    let (shared, consumer, mut writer, old_handle, _) = reservation_stand_in(2, 1);
    let (_, mut old_progress, old_reply) = consumer.request_cancellable_with_progress(
        &old_handle,
        b"old".to_vec(),
        false,
        CallOptions::default(),
    );
    tokio::pin!(old_reply);
    assert_pending(old_reply.as_mut()).await;
    let old = writer.try_recv().unwrap().frame;
    push(&shared, old_handle, old.header.corr, b"old progress").await;

    let mut writer = drop_and_replace_test_transport(&shared);
    assert!(old_reply.await.is_err());
    assert_eq!(
        old_progress.next().now_or_never(),
        Some(Some(b"old progress".to_vec()))
    );
    assert_eq!(old_progress.next().now_or_never(), Some(None));
    let generation = shared.lock_inner().generation;
    let handle = RouteHandle::new(old_handle.channel, old_handle.epoch, generation);
    assert_ne!(handle.connection_token(), old_handle.connection_token());
    shared
        .install_one_shot_route(RouteState {
            handle,
            sem: Arc::new(Semaphore::new(1)),
            watch_sem: None,
            opted_in: false,
        })
        .unwrap();
    let (_, mut progress, reply) = consumer.request_cancellable_with_progress(
        &handle,
        b"new".to_vec(),
        false,
        CallOptions::default(),
    );
    tokio::pin!(reply);
    assert_pending(reply.as_mut()).await;
    let new = writer.try_recv().unwrap().frame;
    assert_eq!(old.header.corr, new.header.corr);
    assert!(
        !dispatch_frame(
            &shared,
            old_handle.connection_token(),
            push_frame(old_handle, old.header.corr, b"stale"),
        )
        .await
    );
    assert_eq!(progress.last_frame_at(), None);

    push(&shared, handle, new.header.corr, b"new progress").await;
    consumer.close().await;
    assert!(reply.await.is_err());
    assert_eq!(
        progress.next().now_or_never(),
        Some(Some(b"new progress".to_vec()))
    );
    assert_eq!(progress.next().now_or_never(), Some(None));
}
