#![forbid(unsafe_code)]

use cortexkit_test_support::ScratchDir;
use std::{
    io,
    path::PathBuf,
    process,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use subc_client_rs::{
    CallError, CallOptions, ConsumerOptions, NotSentCause, OutcomeUnknownCause, RetryBackoff,
    SubcConsumer,
};
use subc_control::{ClientControlRequest, ClientControlResponse};
use subc_protocol::{BindIdentity, Flags, Frame, FrameType, Priority, RouteTarget};
use subc_transport::{
    authenticate_server, generate_daemon_id, generate_key, read_frame, write_atomic, write_frame,
    ConnectionInfo, Endpoint, SCHEMA_VERSION,
};
use tokio::{
    io::AsyncWriteExt,
    net::{tcp::OwnedWriteHalf, TcpListener, TcpStream},
    sync::Mutex as AsyncMutex,
    task::JoinHandle,
    time::sleep,
};

const AUTH_DEADLINE: Duration = Duration::from_secs(2);
const PROBE_WINDOW: Duration = Duration::from_millis(75);

/// Longer than the check needs for its verdict.
const PAST_THE_VERDICT: Duration = Duration::from_millis(250);
/// A module whose first `route.open` the fake daemon doesn't answer in time.
const SLOW_MODULE: &str = "liveness-slow";
const FAILING_REFUSAL: &str =
    include_str!("../../../vectors/service-causes-v1/part_not_working.json");
const FIRST_CHANNEL: u16 = 41;
const NEXT_CHANNEL: u16 = 42;
const LATE_CHANNEL: u16 = 43;

/// How the fake daemon misbehaves.
#[derive(Clone, Copy, PartialEq)]
enum DaemonMode {
    /// Reads on but never writes again from the first data request on.
    HalfOpen,
    /// Answers no data request, but everything else.
    SilentHold,
    /// Like `HalfOpen`, but from the first open of `SLOW_MODULE` on.
    DeafAtOpen,
    /// Answers the first two opens of `SLOW_MODULE` together, long after the
    /// second one arrived.
    LateOpen,
    /// Never answers the first open of `SLOW_MODULE`, and `catalog.list` keeps it
    /// from reading for `PAST_THE_VERDICT`.
    BusyWithCatalog,
    FailingAtOpen,
}

/// What the fake daemon has seen on all its connections.
#[derive(Default)]
struct Seen {
    connections: AtomicU64,
    data: AtomicU64,
    slow_opens: AtomicU64,
    pings: AtomicU64,
    goodbyes: Mutex<Vec<u16>>,
}

struct FakeDaemon {
    connection_file: PathBuf,
    seen: Arc<Seen>,
    server_task: JoinHandle<()>,
    _temp_dir: ScratchDir,
}

impl FakeDaemon {
    fn connection_count(&self) -> u64 {
        self.seen.connections.load(Ordering::Relaxed)
    }

    fn ping_count(&self) -> u64 {
        self.seen.pings.load(Ordering::Relaxed)
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.server_task.abort();
    }
}

#[tokio::test]
async fn route_open_does_not_retry_module_warming_when_not_expected_back() {
    let daemon = start_fake_daemon(DaemonMode::FailingAtOpen).await;
    let consumer = SubcConsumer::connect(&daemon.connection_file, consumer_options())
        .await
        .expect("connect consumer");
    let refusal = consumer
        .open_route(target(), identity(), call_options(Duration::from_secs(3)))
        .await
        .unwrap_err();
    let expected = serde_json::from_str::<subc_protocol::ErrorBody>(FAILING_REFUSAL).unwrap();
    assert_eq!(expected.code, "module_warming");
    assert_eq!(refusal.route_open_refusal(), Some(&expected));
    assert_eq!(daemon.seen.slow_opens.load(Ordering::Relaxed), 1);
    consumer.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn liveness_probe_convicts_half_open_socket_and_next_call_recovers() {
    let daemon = start_fake_daemon(DaemonMode::HalfOpen).await;
    let consumer = SubcConsumer::connect(&daemon.connection_file, consumer_options())
        .await
        .expect("connect consumer");
    let target = target();
    let identity = identity();

    open_route_first(&consumer).await;
    let first = consumer
        .call(
            target.clone(),
            identity.clone(),
            b"first".to_vec(),
            call_options(Duration::from_millis(100)),
        )
        .await
        .expect_err("the deaf connection must time out after accepting the data frame");
    assert!(matches!(first, CallError::OutcomeUnknown(_)), "{first:?}");
    assert_eq!(first.outcome_cause(), Some(OutcomeUnknownCause::Deadline));
    assert_eq!(first.close_reason(), None);

    // The first connection remains open at the TCP layer but answers no Ping. Let the
    // probe convict it before the next call proves the regular reconnect path recovers.
    sleep(PROBE_WINDOW + PROBE_WINDOW + Duration::from_millis(100)).await;
    let reply = consumer
        .call(
            target,
            identity,
            b"second".to_vec(),
            call_options(Duration::from_secs(1)),
        )
        .await
        .expect("the next call must use the reconnect's serving connection");
    assert_eq!(reply, b"second");
    assert_eq!(daemon.connection_count(), 2);

    consumer.close().await;
}

/// A control request that the daemon handles in the loop reading the connection
/// keeps the check from starting: a Ping would wait behind it, so silence proves
/// nothing. The fake never answers catalog.list and goes deaf on data, so a Ping
/// would stay unanswered and end the connection. The second call must therefore
/// attempt route.open on the ORIGINAL connection (count stays 1), not a
/// reconnect's fresh one. The first deadline retired the data route, so the
/// unanswered replacement open makes the second call NotSent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn liveness_probe_withholds_conviction_while_a_control_request_is_pending() {
    let daemon = start_fake_daemon(DaemonMode::HalfOpen).await;
    let consumer = SubcConsumer::connect(&daemon.connection_file, consumer_options())
        .await
        .expect("connect consumer");
    let target = target();
    let identity = identity();

    // Parked forever server-side (the fake never answers CatalogList); this is
    // the channel-0 pending the gate consults. Polled just long enough to send,
    // then held pinned-but-unpolled: the pending registration lives in the
    // consumer's shared state, not in this future's polling.
    let held = consumer.catalog_list();
    tokio::pin!(held);
    tokio::select! {
        _ = &mut held => panic!("catalog_list must stay parked at the fake daemon"),
        () = sleep(Duration::from_millis(50)) => {}
    }

    open_route_first(&consumer).await;
    let first = consumer
        .call(
            target.clone(),
            identity.clone(),
            b"first".to_vec(),
            call_options(Duration::from_millis(100)),
        )
        .await
        .expect_err("the deaf connection must time out after accepting the data frame");
    assert!(matches!(first, CallError::OutcomeUnknown(_)), "{first:?}");

    assert_eq!(daemon.ping_count(), 0, "the check must not start");

    // Give a (wrong) conviction ample time to fire, then prove it did not: the
    // second call must try its replacement route on the SAME connection. The
    // deaf daemon cannot answer that open, so its data request is never sent.
    sleep(PROBE_WINDOW + PROBE_WINDOW + Duration::from_millis(100)).await;
    let second = consumer
        .call(
            target,
            identity,
            b"second".to_vec(),
            call_options(Duration::from_millis(100)),
        )
        .await
        .expect_err("the corpse is deliberately kept while the control op explains the silence");
    assert!(matches!(second, CallError::NotSent(_)), "{second:?}");
    assert_eq!(
        second.not_sent_cause(),
        Some(NotSentCause::RouteOpenAbandoned)
    );
    assert_eq!(
        daemon.connection_count(),
        1,
        "conviction must be withheld while a channel-0 request is in flight"
    );

    // `held` (pinned, never completed) is released by scope exit; close() then
    // settles its registration with the connection teardown.
    consumer.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn liveness_probe_keeps_silent_but_healthy_socket_for_next_call() {
    let daemon = start_fake_daemon(DaemonMode::SilentHold).await;
    let consumer = SubcConsumer::connect(&daemon.connection_file, consumer_options())
        .await
        .expect("connect consumer");
    let target = target();
    let identity = identity();

    open_route_first(&consumer).await;
    let first = consumer
        .call(
            target.clone(),
            identity.clone(),
            b"first".to_vec(),
            call_options(Duration::from_millis(100)),
        )
        .await
        .expect_err("the held request must settle as outcome_unknown");
    assert!(matches!(first, CallError::OutcomeUnknown(_)), "{first:?}");

    // This daemon answers the probe's Ping, proving the connection is healthy even
    // though the request has no reply. Waiting through the window gives a faulty
    // unconditional conviction time to open a replacement connection.
    sleep(PROBE_WINDOW + PROBE_WINDOW + Duration::from_millis(100)).await;
    assert_eq!(daemon.connection_count(), 1);

    // This second request is load-bearing: it proves the original socket still carries
    // calls, rather than merely observing that a teardown has not happened yet.
    let second = consumer
        .call(
            target,
            identity,
            b"second".to_vec(),
            call_options(Duration::from_millis(100)),
        )
        .await
        .expect_err("the second held request must remain on the same connection");
    assert!(matches!(second, CallError::OutcomeUnknown(_)), "{second:?}");
    assert_eq!(daemon.connection_count(), 1);

    consumer.close().await;
}

/// Requests that stay pending by design and must not keep the check from starting.
#[derive(Clone, Copy)]
enum Standing {
    Nothing,
    CatalogWatch,
    /// Gets no answer until a module starts, which never happens here.
    SpawnSubscription,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unanswered_route_open_on_dead_connection_lets_the_next_call_reconnect() {
    assert_next_call_reconnects_after_unanswered_open(Standing::Nothing).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_catalog_watch_does_not_hide_a_dead_connection() {
    assert_next_call_reconnects_after_unanswered_open(Standing::CatalogWatch).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_spawn_subscription_does_not_hide_a_dead_connection() {
    assert_next_call_reconnects_after_unanswered_open(Standing::SpawnSubscription).await;
}

async fn assert_next_call_reconnects_after_unanswered_open(standing: Standing) {
    let daemon = start_fake_daemon(DaemonMode::DeafAtOpen).await;
    let consumer = SubcConsumer::connect(&daemon.connection_file, consumer_options())
        .await
        .expect("connect consumer");
    open_route_first(&consumer).await;
    let mut catalog = None;
    let mut spawns = None;
    match standing {
        Standing::Nothing => {}
        Standing::CatalogWatch => {
            let mut watch = consumer.catalog_watch().await.expect("watch the catalog");
            watch.next().await.expect("read the first generation");
            catalog = Some(watch);
        }
        Standing::SpawnSubscription => {
            spawns = Some(consumer.spawn_subscribe(None).await.expect("follow spawns"));
        }
    }

    let first = call_slow_module(&consumer, b"first", Duration::from_millis(100))
        .await
        .expect_err("the deaf connection must time out at route.open");
    assert_eq!(
        first.not_sent_cause(),
        Some(NotSentCause::RouteOpenAbandoned),
        "{first:?}"
    );

    // Called at once, so its own route.open waits on the dead connection when the
    // check ends.
    let second = call_slow_module(&consumer, b"second", Duration::from_secs(2))
        .await
        .expect("the next call must run on a new connection");
    assert_eq!(second, b"second");
    assert_eq!(daemon.connection_count(), 2);
    drop((catalog, spawns));
    consumer.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_route_open_keeps_the_connection_and_its_route_is_closed() {
    let daemon = start_fake_daemon(DaemonMode::LateOpen).await;
    let consumer = SubcConsumer::connect(&daemon.connection_file, consumer_options())
        .await
        .expect("connect consumer");
    open_route_first(&consumer).await;
    call_slow_module(&consumer, b"first", Duration::from_millis(100))
        .await
        .expect_err("the first open must time out");

    // The daemon answers both opens only after the check has ended, so this one
    // waits through the whole check.
    let second = call_slow_module(&consumer, b"second", Duration::from_secs(2))
        .await
        .expect("the healthy connection must serve the next call");
    assert_eq!(second, b"second");
    assert_eq!(daemon.ping_count(), 1, "the check must have run");
    assert_eq!(daemon.connection_count(), 1);
    assert_eq!(*daemon.seen.goodbyes.lock().unwrap(), [LATE_CHANNEL]);
    consumer.close().await;
}

/// One thread, so that the request is sent before any task started by the
/// deadline runs. The Ping must be queued ahead of it all the same.
#[tokio::test]
async fn request_sent_right_after_the_deadline_does_not_hold_the_ping_up() {
    let daemon = start_fake_daemon(DaemonMode::BusyWithCatalog).await;
    let consumer = SubcConsumer::connect(&daemon.connection_file, consumer_options())
        .await
        .expect("connect consumer");
    open_route_first(&consumer).await;
    call_slow_module(&consumer, b"first", Duration::from_millis(100))
        .await
        .expect_err("the open must time out");
    consumer
        .catalog_list()
        .await
        .expect("the busy daemon still answers");
    assert_eq!(daemon.ping_count(), 1, "the check must have run");
    assert_eq!(daemon.connection_count(), 1);
    consumer.close().await;
}

async fn call_slow_module(
    consumer: &SubcConsumer,
    body: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, CallError> {
    let target = RouteTarget::ToolProvider {
        module_id: SLOW_MODULE.to_string(),
    };
    consumer
        .call(target, identity(), body.to_vec(), call_options(timeout))
        .await
}

/// Opens the route with a generous budget before the short call, so the call's
/// 100 ms is spent on the data request alone. Opening it inside the call also
/// spends, from that budget, the `server.describe` request that learns whether
/// the daemon accepts route close reasons and the route.open itself, and on a
/// loaded runner that can end the call before its data frame is sent.
async fn open_route_first(consumer: &SubcConsumer) {
    consumer
        .open_route(target(), identity(), call_options(Duration::from_secs(2)))
        .await
        .expect("open the route before the short call");
}

fn consumer_options() -> ConsumerOptions {
    ConsumerOptions {
        handshake_timeout: AUTH_DEADLINE,
        call_timeout: Duration::from_secs(1),
        reconnect_backoff: RetryBackoff {
            base: Duration::from_millis(5),
            cap: Duration::from_millis(10),
            max_attempts: 4,
        },
        restored_debounce: Duration::ZERO,
        liveness_probe_window: PROBE_WINDOW,
    }
}

fn call_options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout,
        route_retry_deadline: timeout,
        ..CallOptions::default()
    }
}

fn target() -> RouteTarget {
    RouteTarget::ToolProvider {
        module_id: "liveness-fake".to_string(),
    }
}

fn identity() -> BindIdentity {
    BindIdentity::new(
        "subc-client-rs-test".to_string(),
        "liveness-probe".to_string(),
    )
}

async fn start_fake_daemon(mode: DaemonMode) -> FakeDaemon {
    let temp_dir = unique_temp_dir("subc-client-rs-liveness-probe");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake daemon listener");
    let connection = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: None,
        endpoints: vec![Endpoint {
            host: "127.0.0.1".to_string(),
            port: listener.local_addr().expect("read listener address").port(),
        }],
        key: generate_key().expect("generate fake daemon key"),
        daemon_id: generate_daemon_id().expect("generate fake daemon id"),
        pid: process::id(),
        daemon_ver: "0.39.0".to_string(),
    };
    let connection_file = temp_dir.join("subc-conn.json");
    write_atomic(&connection_file, &connection).expect("write fake connection file");

    let seen = Arc::new(Seen::default());
    let server_seen = Arc::clone(&seen);
    let server_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            server_seen.connections.fetch_add(1, Ordering::Relaxed);
            let connection = connection.clone();
            let seen = Arc::clone(&server_seen);
            tokio::spawn(async move {
                let _ = serve_connection(stream, connection, mode, seen).await;
            });
        }
    });

    FakeDaemon {
        connection_file,
        seen,
        server_task,
        _temp_dir: temp_dir,
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    connection: ConnectionInfo,
    mode: DaemonMode,
    seen: Arc<Seen>,
) -> io::Result<()> {
    authenticate_server(
        &mut stream,
        &connection.key,
        &connection.daemon_id,
        &connection.daemon_ver,
        AUTH_DEADLINE,
    )
    .await
    .map_err(io::Error::other)?;

    let (mut reader, writer) = stream.into_split();
    let writer = Arc::new(AsyncMutex::new(writer));
    let mut late_open = None;
    let mut deaf = false;
    loop {
        let Some(frame) = read_frame(&mut reader).await.map_err(io::Error::other)? else {
            return Ok(());
        };
        if frame.header.ty == FrameType::Ping {
            seen.pings.fetch_add(1, Ordering::Relaxed);
        }
        if deaf {
            continue;
        }
        if frame.header.ty == FrameType::Goodbye {
            seen.goodbyes.lock().unwrap().push(frame.header.channel);
        }
        if frame.header.ty == FrameType::Ping && frame.header.channel == 0 {
            send_frame(
                &writer,
                Frame::build_with_version(
                    frame.header.ver,
                    FrameType::Pong,
                    Flags::new(false, Priority::Interactive, false),
                    0,
                    0,
                    frame.header.corr,
                    Vec::new(),
                )
                .map_err(io::Error::other)?,
            )
            .await?;
            continue;
        }
        if frame.header.ty != FrameType::Request {
            continue;
        }
        if frame.header.channel == 0 {
            let request: serde_json::Value =
                serde_json::from_slice(&frame.body).map_err(io::Error::other)?;
            if request["op"] == "catalog.watch" {
                let first = serde_json::json!({ "op": "catalog.watch", "generation": 1 });
                let body = serde_json::to_vec(&first).map_err(io::Error::other)?;
                send_control(&writer, &frame, FrameType::StreamData, body).await?;
                continue;
            }
            let request: ClientControlRequest =
                serde_json::from_value(request).map_err(io::Error::other)?;
            // An unanswered capability probe spends the caller's short deadline
            // before route.open, so even this legacy daemon must answer it.
            let body = match request {
                ClientControlRequest::ServerDescribe {} => serde_json::to_vec(&serde_json::json!({
                    "op": "server.describe",
                    "protocol_ver": 1,
                    "subc_ops": [],
                    "capabilities": [],
                    "connected_clients": 1
                })),
                ClientControlRequest::RouteOpen {
                    target: RouteTarget::ToolProvider { module_id },
                    ..
                } if module_id == SLOW_MODULE => {
                    let first = seen.slow_opens.fetch_add(1, Ordering::Relaxed) == 0;
                    match (mode, first) {
                        (DaemonMode::DeafAtOpen, true) => {
                            deaf = true;
                            continue;
                        }
                        (DaemonMode::LateOpen, false) => {
                            let late: Option<Frame> = late_open.take();
                            let writer = Arc::clone(&writer);
                            tokio::spawn(async move {
                                sleep(PAST_THE_VERDICT).await;
                                if let Some(late) = late {
                                    let body = opened(LATE_CHANNEL)?;
                                    send_control(&writer, &late, FrameType::Response, body).await?;
                                }
                                let body = opened(NEXT_CHANNEL)?;
                                send_control(&writer, &frame, FrameType::Response, body).await
                            });
                            continue;
                        }
                        (_, true) => {
                            late_open = Some(frame);
                            continue;
                        }
                        (_, false) => opened(NEXT_CHANNEL),
                    }
                }
                ClientControlRequest::RouteOpen { .. } if mode == DaemonMode::FailingAtOpen => {
                    if seen.slow_opens.fetch_add(1, Ordering::Relaxed) == 0 {
                        send_control(
                            &writer,
                            &frame,
                            FrameType::Error,
                            FAILING_REFUSAL.as_bytes().to_vec(),
                        )
                        .await?;
                        continue;
                    }
                    opened(FIRST_CHANNEL)
                }
                ClientControlRequest::RouteOpen { .. } => opened(FIRST_CHANNEL),
                ClientControlRequest::CatalogList { .. } if mode == DaemonMode::BusyWithCatalog => {
                    sleep(PAST_THE_VERDICT).await;
                    serde_json::to_vec(&ClientControlResponse::CatalogList {
                        generation: 1,
                        modules: Vec::new(),
                        subc_ops: Vec::new(),
                    })
                }
                _ => continue,
            }
            .map_err(io::Error::other)?;
            send_control(&writer, &frame, FrameType::Response, body).await?;
            continue;
        }

        match mode {
            DaemonMode::SilentHold => {}
            DaemonMode::HalfOpen if seen.data.fetch_add(1, Ordering::Relaxed) == 0 => {
                deaf = true;
            }
            _ => {
                send_frame(
                    &writer,
                    Frame::build_with_version(
                        frame.header.ver,
                        FrameType::Response,
                        Flags::new(false, Priority::Interactive, false),
                        frame.header.channel,
                        frame.header.epoch,
                        frame.header.corr,
                        frame.body,
                    )
                    .map_err(io::Error::other)?,
                )
                .await?;
            }
        }
    }
}

fn opened(route_channel: u16) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&ClientControlResponse::RouteOpen {
        request_window: None,
        watch_window: None,
        route_channel,
        route_epoch: 1,
    })
}

async fn send_control(
    writer: &AsyncMutex<OwnedWriteHalf>,
    request: &Frame,
    ty: FrameType,
    body: Vec<u8>,
) -> io::Result<()> {
    let flags = Flags::new(false, Priority::Interactive, false);
    let (ver, corr) = (request.header.ver, request.header.corr);
    let frame =
        Frame::build_with_version(ver, ty, flags, 0, 0, corr, body).map_err(io::Error::other)?;
    send_frame(writer, frame).await
}

async fn send_frame(writer: &AsyncMutex<OwnedWriteHalf>, frame: Frame) -> io::Result<()> {
    let mut writer = writer.lock().await;
    write_frame(&mut *writer, &frame)
        .await
        .map_err(io::Error::other)?;
    writer.flush().await
}

fn unique_temp_dir(name: &str) -> ScratchDir {
    ScratchDir::new(name)
}
