use super::*;
use crate::consumer::reverse_requests::test_hook;
use futures_util::FutureExt;

fn answering(answer: &'static [u8]) -> ReverseRequestRegistry {
    let registry = ReverseRequestRegistry::new();
    registry
        .on_request(
            "elicitation",
            move |_body, _ctx| async move { answer.to_vec() },
        )
        .unwrap();
    registry
}

fn call_options(registry: &ReverseRequestRegistry) -> CallOptions {
    CallOptions {
        reverse_requests: registry.clone(),
        ..CallOptions::default()
    }
}

async fn close_with(consumer: &SubcConsumer, registry: &ReverseRequestRegistry) {
    let opts = CloseRouteOptions {
        reverse_requests: registry.clone(),
        ..CloseRouteOptions::default()
    };
    consumer
        .close_route(restart_target("plexus"), restart_identity(), opts)
        .await;
}

fn closed_channel(receiver: &mut mpsc::Receiver<WriteCommand>) -> Option<u16> {
    let frame = receiver.try_recv().ok()?.frame;
    assert_eq!(frame.header.ty, FrameType::Goodbye);
    Some(frame.header.channel)
}

#[tokio::test(start_paused = true)]
async fn overlapping_calls_are_answered_by_their_own_handlers() {
    let (shared, consumer, mut receiver) = route_open_stand_in(seeded_random(1));
    let answers: [&'static [u8]; 2] = [b"first", b"second"];
    let mut calls = Vec::new();
    for (answer, channel) in answers.into_iter().zip([41u16, 42]) {
        let mut call = Box::pin(consumer.call(
            restart_target("plexus"),
            restart_identity(),
            b"work".to_vec(),
            call_options(&answering(answer)),
        ));
        assert_pending(call.as_mut()).await;
        let (corr, _) = next_route_open(&mut receiver, "other handlers need another route").await;
        assert!(dispatch_frame(&shared, 1, route_open_answer(corr, channel, None)).await);
        assert_pending(call.as_mut()).await;
        let request = receiver.recv().await.unwrap().frame;
        assert_eq!(request.header.channel, channel);
        calls.push((answer, call, request));
    }
    for (answer, call, request) in calls {
        let handle = shared
            .ingress_handle(1, request.header.channel, request.header.epoch)
            .unwrap();
        let question = br#"{"method":"elicitation/create"}"#.to_vec();
        assert!(dispatch_frame(&shared, 1, reverse_request_frame(handle, 900, question)).await);
        let reply = receiver.recv().await.unwrap().frame;
        assert_eq!(reply.header.ty, FrameType::Response);
        assert_eq!(reply.body, answer);
        reply_to_drain_call(&shared, request).await;
        assert_eq!(call.await.unwrap(), b"work");
    }
    shared.close_sync("test complete");
}

#[tokio::test(start_paused = true)]
async fn a_shared_registry_shares_its_route_and_closes_no_other() {
    let (shared, consumer, mut receiver) = route_open_stand_in(seeded_random(1));
    let first = answering(b"first");
    let second = answering(b"second");
    let mut handles = Vec::new();
    for (registry, channel) in [(&first, 41), (&second, 42)] {
        let (_, handle) = open_answered_with(
            &shared,
            &consumer,
            &mut receiver,
            call_options(registry),
            channel,
            "each registry has a route of its own",
        )
        .await;
        handles.push(handle);
    }
    let again = consumer
        .open_route(
            restart_target("plexus"),
            restart_identity(),
            call_options(&first),
        )
        .await
        .unwrap();
    assert_eq!(again, handles[0]);
    assert!(receiver.try_recv().is_err(), "the route is reused");

    close_with(&consumer, &first).await;
    assert_eq!(closed_channel(&mut receiver), Some(41));
    close_with(&consumer, &first).await;
    assert_eq!(closed_channel(&mut receiver), None);

    // A registry built only to name the route closes it, as it always has.
    close_with(&consumer, &answering(b"unused")).await;
    assert_eq!(closed_channel(&mut receiver), Some(42));
    shared.close_sync("test complete");
}

#[tokio::test(start_paused = true)]
async fn a_registry_that_opened_no_route_closes_all_with_its_names() {
    let (shared, consumer, mut receiver) = route_open_stand_in(seeded_random(1));
    let registries = [answering(b"first"), answering(b"second")];
    for (registry, channel) in registries.iter().zip([41, 42]) {
        open_answered_with(
            &shared,
            &consumer,
            &mut receiver,
            call_options(registry),
            channel,
            "each registry has a route of its own",
        )
        .await;
    }
    close_with(&consumer, &answering(b"unused")).await;
    let mut closed = [
        closed_channel(&mut receiver),
        closed_channel(&mut receiver),
        closed_channel(&mut receiver),
    ];
    closed.sort();
    assert_eq!(closed, [None, Some(41), Some(42)]);
    shared.close_sync("test complete");
}

/// A handler that answers only when its question no longer counts, and says that it heard of it.
fn waits_for_withdrawal() -> (ReverseRequestRegistry, mpsc::UnboundedReceiver<u64>) {
    let registry = ReverseRequestRegistry::new();
    let (tell, heard) = mpsc::unbounded_channel();
    registry
        .on_request_cancellable("elicitation", move |_body, ctx, withdrawn| {
            let tell = tell.clone();
            async move {
                withdrawn.cancelled().await;
                let _ = tell.send(ctx.corr);
                Ok(b"too late".to_vec())
            }
        })
        .unwrap();
    (registry, heard)
}

async fn next_heard(heard: &mut mpsc::UnboundedReceiver<u64>) -> u64 {
    tokio::time::timeout(Duration::from_secs(1), heard.recv())
        .await
        .expect("the handler hears that its question is over")
        .unwrap()
}

fn header_only(ty: FrameType, handle: RouteHandle, corr: u64) -> Frame {
    let flags = Flags::new(false, Priority::Interactive, false);
    Frame::build(ty, flags, handle.channel, handle.epoch, corr, Vec::new()).unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_withdrawn_question_ends_its_handler_and_not_the_call_with_the_same_number() {
    let (shared, consumer, mut receiver) = route_open_stand_in(seeded_random(1));
    let (registry, mut heard) = waits_for_withdrawal();
    let mut call = Box::pin(consumer.call(
        restart_target("plexus"),
        restart_identity(),
        b"work".to_vec(),
        call_options(&registry),
    ));
    assert_pending(call.as_mut()).await;
    let (corr, _) = next_route_open(&mut receiver, "the call opens its route").await;
    assert!(dispatch_frame(&shared, 1, route_open_answer(corr, 41, None)).await);
    assert_pending(call.as_mut()).await;
    let request = receiver.recv().await.unwrap().frame;
    let number = request.header.corr;
    let handle = shared
        .ingress_handle(1, request.header.channel, request.header.epoch)
        .unwrap();

    let question = br#"{"method":"elicitation/create"}"#.to_vec();
    assert!(dispatch_frame(&shared, 1, reverse_request_frame(handle, number, question)).await);
    let cancel = header_only(FrameType::Cancel, handle, number);
    assert!(dispatch_frame(&shared, 1, cancel).await);
    let reply = receiver.recv().await.unwrap().frame;
    assert_eq!(reply.header.ty, FrameType::Error);
    assert_eq!(reply.header.corr, number);
    let error: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error.code, "cancelled");
    assert_eq!(next_heard(&mut heard).await, number);
    tokio::task::yield_now().await;
    assert!(
        receiver.try_recv().is_err(),
        "the late answer isn't sent as a second one"
    );

    reply_to_drain_call(&shared, request).await;
    assert_eq!(call.await.unwrap(), b"work");
    shared.close_sync("test complete");
}

#[tokio::test(start_paused = true)]
async fn the_end_of_a_route_ends_a_handler_that_is_still_answering() {
    let (shared, consumer, mut receiver) = route_open_stand_in(seeded_random(1));
    let (registry, mut heard) = waits_for_withdrawal();
    let (_, handle) = open_answered_with(
        &shared,
        &consumer,
        &mut receiver,
        call_options(&registry),
        41,
        "the route is opened",
    )
    .await;
    let question = br#"{"method":"elicitation/create"}"#.to_vec();
    assert!(dispatch_frame(&shared, 1, reverse_request_frame(handle, 900, question)).await);
    tokio::task::yield_now().await;
    let goodbye = header_only(FrameType::Goodbye, handle, 0);
    assert!(dispatch_frame(&shared, 1, goodbye).await);
    assert_eq!(next_heard(&mut heard).await, 900);
    tokio::task::yield_now().await;
    assert!(
        receiver.try_recv().is_err(),
        "nothing is sent on an ended route"
    );
    shared.close_sync("test complete");
}

#[tokio::test(start_paused = true)]
async fn a_question_withdrawn_after_its_handler_finished_gets_the_cancellation() {
    let (shared, consumer, mut receiver) = route_open_stand_in(seeded_random(1));
    let (_, handle) = open_answered_with(
        &shared,
        &consumer,
        &mut receiver,
        call_options(&answering(b"answer")),
        41,
        "the route is opened",
    )
    .await;
    let question =
        || reverse_request_frame(handle, 900, br#"{"method":"elicitation/create"}"#.to_vec());
    let reader = Arc::clone(&shared);
    let next_question = question();
    test_hook::set(test_hook::Step::Answered, move || {
        // The module takes the question back and at once asks another with its number.
        for frame in [header_only(FrameType::Cancel, handle, 900), next_question] {
            assert_eq!(dispatch_frame(&reader, 1, frame).now_or_never(), Some(true));
        }
    });
    assert!(dispatch_frame(&shared, 1, question()).await);

    let withdrawn = receiver.recv().await.unwrap().frame;
    assert_eq!(withdrawn.header.ty, FrameType::Error);
    let error: ErrorBody = serde_json::from_slice(&withdrawn.body).unwrap();
    assert_eq!(error.code, "cancelled");
    let answered = receiver.recv().await.unwrap().frame;
    assert_eq!(answered.header.ty, FrameType::Response);
    assert_eq!(answered.body, b"answer");
    shared.close_sync("test complete");
}

#[tokio::test(start_paused = true)]
async fn an_answer_never_moves_to_the_connection_that_replaced_its_own() {
    let (shared, consumer, mut receiver) = route_open_stand_in(seeded_random(1));
    let (_, handle) = open_answered_with(
        &shared,
        &consumer,
        &mut receiver,
        call_options(&answering(b"answer")),
        41,
        "the route is opened",
    )
    .await;
    let reconnecting = Arc::clone(&shared);
    let (tell, replaced) = tokio::sync::oneshot::channel();
    test_hook::set(test_hook::Step::RouteChecked, move || {
        let wire = target_pin_tests::install_scripted_connection(&reconnecting);
        assert!(tell.send(wire).is_ok());
    });
    let question = br#"{"method":"elicitation/create"}"#.to_vec();
    assert!(dispatch_frame(&shared, 1, reverse_request_frame(handle, 900, question)).await);

    let mut new_wire = replaced.await.unwrap();
    // The old writer ends when the last sender is gone, so nothing is still on its way then.
    let mut old_wire = Vec::new();
    while let Some(command) = receiver.recv().await {
        old_wire.push(command.frame.body);
    }
    assert!(
        new_wire.try_recv().is_err(),
        "the new connection got an answer to a question of the old one"
    );
    assert_eq!(old_wire, [b"answer".to_vec()]);
    shared.close_sync("test complete");
}
