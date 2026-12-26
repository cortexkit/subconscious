use super::*;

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
