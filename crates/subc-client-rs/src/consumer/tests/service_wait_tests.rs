//! Calls that find no connection, or lose it before they are sent.

use super::*;

fn patient() -> CallOptions {
    CallOptions {
        timeout: Duration::from_secs(600),
        ..CallOptions::default()
    }
}

async fn call(consumer: &SubcConsumer, opts: CallOptions) -> Result<Vec<u8>, CallError> {
    consumer
        .call(
            restart_target("plexus"),
            restart_identity(),
            b"ask".to_vec(),
            opts,
        )
        .await
}

fn assert_not_answered(err: &CallError, beginning: &str) {
    assert!(matches!(err, CallError::NotSent(_)), "{err:?}");
    assert_eq!(err.never_forwarded(), Some(true));
    let text = err.to_string();
    assert!(text.contains(beginning), "{text}");
    assert!(text.contains("This tool call was not sent. Try again once later"));
    assert!(text.contains("`ck doctor`"));
}

/// The wait ends with the pause between two attempts at the latest.
fn assert_a_minute(waited: Duration) {
    let limit = Duration::from_secs(60);
    assert!(
        (limit..=limit + RetryBackoff::default().cap).contains(&waited),
        "{waited:?}"
    );
}

/// Loses the connection for good. No new one can be made: the stand-in's
/// connection file doesn't exist.
fn lose_connection(shared: &Arc<Shared>) {
    let generation = shared.lock_inner().generation;
    shared.handle_generation_drop(generation, "test connection drop".into());
}

#[tokio::test(start_paused = true)]
async fn a_call_waits_a_minute_for_the_service_and_no_longer() {
    let (shared, consumer, _receiver) = route_open_stand_in(seeded_random(1));
    lose_connection(&shared);
    let started = Instant::now();
    let err = call(&consumer, patient()).await.unwrap_err();
    assert_a_minute(started.elapsed());
    assert_not_answered(
        &err,
        "CortexKit hasn't answered on this computer for a minute.",
    );
}

#[tokio::test(start_paused = true)]
async fn each_call_has_its_own_minute() {
    let (shared, consumer, _receiver) = route_open_stand_in(seeded_random(1));
    lose_connection(&shared);
    let first = call(&consumer, patient());
    let second = async {
        sleep(Duration::from_secs(50)).await;
        let started = Instant::now();
        let err = call(&consumer, patient()).await.unwrap_err();
        assert_a_minute(started.elapsed());
        err
    };
    let (first, second) = tokio::join!(first, second);
    for err in [first.unwrap_err(), second] {
        assert_not_answered(&err, "for a minute.");
    }
}

#[tokio::test(start_paused = true)]
async fn the_deadline_of_a_call_ends_its_wait_sooner() {
    let (shared, consumer, _receiver) = route_open_stand_in(seeded_random(1));
    lose_connection(&shared);
    let started = Instant::now();
    let opts = CallOptions {
        timeout: Duration::from_secs(5),
        ..CallOptions::default()
    };
    let err = call(&consumer, opts).await.unwrap_err();
    assert_eq!(started.elapsed().as_secs(), 5);
    assert_not_answered(&err, "CortexKit isn't answering on this computer.");
}

/// Which request has its route already when the connection is lost.
#[derive(Clone, Copy, Debug)]
enum Unsent {
    Call,
    Subscription,
}

/// Brings a request to the point where its route is open and it waits for room
/// in the writer, then loses the connection and hands the request to `then`.
async fn lose_connection_before_the_send<T>(
    unsent: Unsent,
    backoff: Option<RetryBackoff>,
    then: impl AsyncFnOnce(Arc<Shared>, Pin<&mut dyn Future<Output = Option<CallError>>>) -> T,
) -> T {
    let mut shared =
        reader_skew_tests::legacy_shared("/tmp/does-not-exist".into(), ConsumerOptions::default());
    if let Some(backoff) = backoff {
        shared.opts.reconnect_backoff = backoff;
    }
    shared.random_unit = seeded_random(1);
    let shared = Arc::new(shared);
    let (writer, mut receiver) = mpsc::channel(1);
    shared.lock_inner().writer = Some(writer.clone());
    shared.lock_inner().daemon_ver = "0.39.0".into();
    let consumer = SubcConsumer {
        shared: Arc::clone(&shared),
    };
    let request = async {
        match unsent {
            Unsent::Call => call(&consumer, patient()).await.err(),
            Unsent::Subscription => consumer
                .subscribe(
                    restart_target("plexus"),
                    restart_identity(),
                    b"ask".to_vec(),
                    SubscribeOptions {
                        route_open_timeout: Duration::from_secs(600),
                        ..SubscribeOptions::default()
                    },
                )
                .await
                .err(),
        }
    };
    let mut request = Box::pin(request);
    assert_pending(request.as_mut()).await;
    let (corr, _) = next_route_open(&mut receiver, "the first route").await;
    // Takes the only place, so the request itself can't be queued.
    writer
        .try_send(WriteCommand {
            frame: Frame::build(FrameType::Ping, Flags(0), 0, 0, 0, Vec::new()).unwrap(),
            pending: None,
        })
        .unwrap();
    assert!(dispatch_frame(&shared, 1, route_open_answer(corr, 41, None)).await);
    assert_pending(request.as_mut()).await;
    lose_connection(&shared);
    drop((receiver, writer));
    then(shared, request.as_mut()).await
}

#[tokio::test(start_paused = true)]
async fn a_request_that_had_its_route_already_waits_as_long() {
    for unsent in [Unsent::Call, Unsent::Subscription] {
        lose_connection_before_the_send(unsent, None, async |_shared, request| {
            let started = Instant::now();
            let err = request.await.expect("nothing answers");
            assert_a_minute(started.elapsed());
            assert_not_answered(&err, "for a minute.");
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_that_had_its_route_already_goes_out_when_the_service_is_back() {
    for unsent in [Unsent::Call, Unsent::Subscription] {
        lose_connection_before_the_send(unsent, None, async |shared, mut request| {
            tokio::select! {
                ended = &mut request => panic!("{unsent:?} ended while it could wait: {ended:?}"),
                () = sleep(Duration::from_secs(50)) => {}
            }
            let (writer, mut receiver) = mpsc::channel(64);
            {
                let mut inner = shared.lock_inner();
                inner.generation += 1;
                inner.writer = Some(writer);
                inner.route_open_capabilities = Some(RouteOpenCapabilities::default());
            }
            shared.notify.notify_waiters();
            let service = async {
                let (corr, _) = next_route_open(&mut receiver, "the new route").await;
                let generation = shared.lock_inner().generation;
                let answer = route_open_answer(corr, 42, None);
                assert!(dispatch_frame(&shared, generation, answer).await);
                receiver.recv().await.unwrap().frame
            };
            let sent = tokio::select! {
                ended = &mut request => match unsent {
                    // A subscription is open as soon as its request is queued.
                    Unsent::Subscription => {
                        assert!(ended.is_none(), "{ended:?}");
                        return;
                    }
                    Unsent::Call => panic!("the call ended before it was sent: {ended:?}"),
                },
                sent = service => sent,
            };
            assert_eq!(sent.header.channel, 42);
            assert_eq!(sent.body, b"ask");
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_chosen_backoff_keeps_its_own_limit() {
    let backoff = RetryBackoff {
        max_attempts: 2,
        ..RetryBackoff::default()
    };
    lose_connection_before_the_send(Unsent::Call, Some(backoff), async |_shared, request| {
        let started = Instant::now();
        let err = request.await.expect("nothing answers");
        assert!(started.elapsed() < Duration::from_secs(1), "{err}");
        assert_eq!(err.never_forwarded(), Some(true));
    })
    .await;
}
