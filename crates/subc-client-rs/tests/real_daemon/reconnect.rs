//! `SubcConsumer::reconnect` against a real daemon.

use super::*;
use subc_client_rs::ConnectionState;
use tokio::sync::mpsc;

fn daemon_binary() -> PathBuf {
    ensure_binary(
        &workspace_root(),
        &[
            "build",
            "--locked",
            "-p",
            "subc-core",
            "--bin",
            "ck-subc",
            "--message-format=json",
        ],
    )
}

fn echo_module_binary() -> PathBuf {
    ensure_binary(
        &workspace_root(),
        &[
            "build",
            "--locked",
            "-p",
            "subc-client-rs",
            "--example",
            "echo-module",
            "--message-format=json",
        ],
    )
}

fn watch_states(consumer: &SubcConsumer) -> mpsc::UnboundedReceiver<ConnectionState> {
    let (tx, states) = mpsc::unbounded_channel();
    consumer.on_connection_state(move |state| {
        let _ = tx.send(state);
    });
    states
}

async fn next_state(states: &mut mpsc::UnboundedReceiver<ConnectionState>) -> ConnectionState {
    timeout(EVENT_TIMEOUT, states.recv())
        .await
        .expect("connection state")
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_on_request_ends_calls_feeds_and_routes_like_a_lost_connection() {
    let daemon_bin = daemon_binary();
    let module_bin = echo_module_binary();
    let temp_dir = unique_temp_dir("subc-client-rs-reconnect-request");
    let runtime_dir = temp_dir.join("runtime");
    let config_dir = temp_dir.join("config");
    fs::create_dir_all(&runtime_dir).unwrap();
    write_empty_config(&config_dir);
    let mut daemon = spawn_daemon(&daemon_bin, &runtime_dir, &config_dir);
    wait_for_connection_file(&daemon.connection_file, START_TIMEOUT).await;
    let events = temp_dir.join("provider.jsonl");
    let _provider = spawn_provider(
        &module_bin,
        &daemon.connection_file,
        CONSUMER_MODULE_A,
        &events,
    );
    wait_for_catalog_module(&daemon.connection_file, CONSUMER_MODULE_A, START_TIMEOUT).await;

    let consumer = Arc::new(
        SubcConsumer::connect(&daemon.connection_file, fast_consumer_options())
            .await
            .unwrap(),
    );
    let mut states = watch_states(&consumer);
    let target = tool_target(CONSUMER_MODULE_A);
    let identity = consumer_identity("reconnect-request");
    let old_route = consumer
        .open_route(target.clone(), identity.clone(), fast_call_options())
        .await
        .unwrap();
    let mut feed = consumer.catalog_watch().await.unwrap();
    timeout(EVENT_TIMEOUT, feed.next()).await.unwrap().unwrap();
    let in_flight = {
        let (consumer, target, identity) = (consumer.clone(), target.clone(), identity.clone());
        tokio::spawn(async move {
            let body = br#"{"kind":"sleep","ms":5000}"#.to_vec();
            consumer
                .call(target, identity, body, fast_call_options())
                .await
        })
    };
    wait_for_event(&events, EVENT_TIMEOUT, |event| {
        event["kind"] == "sleep_started"
    })
    .await;

    let (first, second) = tokio::join!(consumer.reconnect(), consumer.reconnect());
    first.unwrap();
    second.unwrap();

    assert_eq!(consumer.current_epoch(), 2, "both callers share one");
    assert_eq!(next_state(&mut states).await, ConnectionState::Dropped);
    assert_eq!(
        next_state(&mut states).await,
        ConnectionState::Restored { epoch: 2 }
    );
    let error = timeout(EVENT_TIMEOUT, in_flight)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.outcome_cause(),
        Some(OutcomeUnknownCause::ConnectionFailed),
        "the module had already started the call: {error:?}"
    );
    assert_eq!(error.close_reason(), Some(&RouteEndReason::ConnectionLost));
    assert!(
        timeout(EVENT_TIMEOUT, feed.next()).await.unwrap().is_err(),
        "a feed ends and has to be opened again"
    );
    let mut feed = consumer.catalog_watch().await.unwrap();
    timeout(EVENT_TIMEOUT, feed.next()).await.unwrap().unwrap();
    assert!(matches!(
        consumer
            .poll_route(&old_route, PollKind::Liveness, EVENT_TIMEOUT)
            .await
            .unwrap_err(),
        CallError::StaleRouteHandle(_)
    ));
    let echoed = consumer
        .call(
            target,
            identity,
            br#"{"kind":"unary","value":7}"#.to_vec(),
            fast_call_options(),
        )
        .await
        .unwrap();
    assert_eq!(json_body(&echoed)["echo"]["value"], 7);
    assert_eq!(
        read_events(&events)
            .iter()
            .filter(|event| event["kind"] == "sleep_started")
            .count(),
        1,
        "the interrupted call must not be sent again"
    );
    consumer.close().await;
    daemon.kill_and_wait();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_on_request_waits_for_a_daemon_that_is_away_for_a_moment() {
    let daemon_bin = daemon_binary();
    let temp_dir = unique_temp_dir("subc-client-rs-reconnect-away");
    let runtime_dir = temp_dir.join("runtime");
    let config_dir = temp_dir.join("config");
    fs::create_dir_all(&runtime_dir).unwrap();
    write_empty_config(&config_dir);
    let mut daemon = spawn_daemon(&daemon_bin, &runtime_dir, &config_dir);
    wait_for_connection_file(&daemon.connection_file, START_TIMEOUT).await;
    let mut options = fast_consumer_options();
    // Enough attempts to outlast a slow daemon start on a busy machine.
    options.reconnect_backoff.max_attempts = 600;
    let consumer = Arc::new(
        SubcConsumer::connect(&daemon.connection_file, options)
            .await
            .unwrap(),
    );
    let mut states = watch_states(&consumer);
    daemon.kill_and_wait();
    let waiting = {
        let consumer = consumer.clone();
        tokio::spawn(async move { consumer.reconnect().await })
    };
    sleep(Duration::from_millis(150)).await;
    assert!(!waiting.is_finished(), "there is no daemon to connect to");

    daemon.restart(&daemon_bin);
    timeout(START_TIMEOUT, waiting)
        .await
        .expect("the daemon is back")
        .unwrap()
        .unwrap();
    assert!(consumer.describe_connection().await.unwrap().is_some());
    assert_eq!(consumer.current_epoch(), 2);
    assert_eq!(next_state(&mut states).await, ConnectionState::Dropped);
    assert_eq!(
        next_state(&mut states).await,
        ConnectionState::Restored { epoch: 2 }
    );
    consumer.close().await;
    daemon.kill_and_wait();
}
