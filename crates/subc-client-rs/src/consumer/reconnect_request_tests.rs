//! `SubcConsumer::reconnect` against a stand-in daemon, whose accepts, handshakes
//! and answers the tests hold back to fix the order of events.

use super::*;
use cortexkit_test_support::ScratchDir;
use std::sync::atomic::AtomicUsize;
use std::task::Poll;
use subc_transport::connection_file::{ConnectionInfo, Endpoint, SCHEMA_VERSION};
use subc_transport::{authenticate_server, write_atomic};
use tokio::{net::TcpListener, time::timeout};

const BUDGET: Duration = Duration::from_secs(10);

/// What the stand-in counts and what the tests can change while it runs.
struct Daemon {
    info: ConnectionInfo,
    file: PathBuf,
    /// Whether the app is trusted. Read once per connection, at accept, as the
    /// real daemon does.
    trusted: AtomicBool,
    accepted: AtomicUsize,
    closed: AtomicUsize,
    /// `connection.describe` requests read, answered or not.
    describes: AtomicUsize,
    answers: AtomicBool,
    /// Handshakes that may complete.
    handshakes: Semaphore,
    changed: Notify,
}

impl Daemon {
    fn publish(&self) {
        write_atomic(&self.file, &self.info).unwrap();
    }

    fn unpublish(&self) {
        std::fs::remove_file(&self.file).unwrap();
    }

    fn count(&self, counter: &AtomicUsize) {
        counter.fetch_add(1, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    async fn reached(&self, counter: &AtomicUsize, wanted: usize) {
        timeout(BUDGET, async {
            loop {
                let changed = self.changed.notified();
                if counter.load(Ordering::SeqCst) >= wanted {
                    return;
                }
                changed.await;
            }
        })
        .await
        .expect("the stand-in daemon did not get that far");
    }

    async fn serve(self: Arc<Self>, mut stream: TcpStream) {
        let trusted = self.trusted.load(Ordering::SeqCst);
        self.count(&self.accepted);
        self.handshakes.acquire().await.unwrap().forget();
        let info = &self.info;
        if authenticate_server(
            &mut stream,
            &info.key,
            &info.daemon_id,
            &info.daemon_ver,
            BUDGET,
        )
        .await
        .is_ok()
        {
            while let Ok(Some(request)) = read_frame(&mut stream).await {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["op"], "connection.describe");
                self.count(&self.describes);
                if !self.answers.load(Ordering::SeqCst) {
                    continue;
                }
                let mut reply = serde_json::json!({"op": "connection.describe", "local": true});
                if trusted {
                    reply["operator_app"] = serde_json::json!({"app": "fixture", "pid": 42});
                }
                let reply = Frame::build(
                    FrameType::Response,
                    crate::control_flags(),
                    0,
                    0,
                    request.header.corr,
                    serde_json::to_vec(&reply).unwrap(),
                )
                .unwrap();
                write_frame(&mut stream, &reply).await.unwrap();
                stream.flush().await.unwrap();
            }
        }
        self.count(&self.closed);
    }
}

struct Rig {
    daemon: Arc<Daemon>,
    consumer: Arc<SubcConsumer>,
    states: mpsc::UnboundedReceiver<ConnectionState>,
    server: JoinHandle<()>,
    _dir: ScratchDir,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Rig {
    async fn start(reconnect_backoff: RetryBackoff) -> Self {
        let dir = ScratchDir::new("reconnect-request");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let daemon = Arc::new(Daemon {
            info: ConnectionInfo {
                schema: SCHEMA_VERSION,
                wire_version: None,
                endpoints: vec![Endpoint {
                    host: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                }],
                key: vec![0x42; 32],
                daemon_id: [0x21; 16],
                pid: std::process::id(),
                daemon_ver: "0.39.0".into(),
            },
            file: dir.join("connection.json"),
            trusted: AtomicBool::new(false),
            accepted: AtomicUsize::new(0),
            closed: AtomicUsize::new(0),
            describes: AtomicUsize::new(0),
            answers: AtomicBool::new(true),
            handshakes: Semaphore::new(1),
            changed: Notify::new(),
        });
        daemon.publish();
        let accepting = Arc::clone(&daemon);
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(Arc::clone(&accepting).serve(stream));
            }
        });
        // The constructor behind `connect_operator_app*`, given this daemon's
        // file instead of the installed daemon's.
        let file = daemon.file.clone();
        let consumer = SubcConsumer::connect_operator_app_resolving(
            ConsumerOptions {
                handshake_timeout: BUDGET,
                call_timeout: BUDGET,
                reconnect_backoff,
                restored_debounce: Duration::from_millis(1),
                ..ConsumerOptions::default()
            },
            ConsumerTransport::Tcp,
            || Ok(vec![file]),
        )
        .await
        .unwrap();
        let (tx, states) = mpsc::unbounded_channel();
        consumer.on_connection_state(move |state| {
            let _ = tx.send(state);
        });
        Self {
            daemon,
            consumer: Arc::new(consumer),
            states,
            server,
            _dir: dir,
        }
    }

    async fn state(&mut self) -> ConnectionState {
        timeout(BUDGET, self.states.recv()).await.unwrap().unwrap()
    }

    async fn marked(&self) -> bool {
        let facts = self.consumer.describe_connection().await.unwrap().unwrap();
        facts.operator_app().is_some()
    }

    fn reconnect(&self) -> JoinHandle<Result<(), ReconnectError>> {
        let consumer = Arc::clone(&self.consumer);
        tokio::spawn(async move { consumer.reconnect().await })
    }

    fn waiting(&self) -> usize {
        self.consumer.shared.lock_inner().reconnect_waiters.len()
    }

    /// Let the client find its connection gone, as when the daemon went away.
    fn lose_connection(&self) {
        let generation = self.consumer.shared.lock_inner().generation;
        self.consumer
            .shared
            .handle_generation_drop(generation, "daemon went away".into());
    }
}

async fn finished(call: JoinHandle<Result<(), ReconnectError>>) -> Result<(), ReconnectError> {
    timeout(BUDGET, call).await.unwrap().unwrap()
}

/// Poll `future` a single time and expect it to be waiting.
async fn poll_once<F: Future>(future: Pin<&mut F>) {
    let mut future = future;
    std::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

fn long_backoff() -> RetryBackoff {
    // Longer than any test waits, so a test that passes never slept it.
    RetryBackoff {
        base: Duration::from_secs(600),
        cap: Duration::from_secs(600),
        max_attempts: 2,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trust_change_reaches_the_same_consumer_and_shows_as_a_restored_connection() {
    let mut rig = Rig::start(RetryBackoff::default()).await;
    rig.daemon.handshakes.add_permits(2);
    assert!(!rig.marked().await);
    for (trusted, epoch) in [(true, 2), (false, 3)] {
        rig.daemon.trusted.store(trusted, Ordering::SeqCst);
        assert_eq!(
            rig.marked().await,
            !trusted,
            "an open connection keeps the answer it was accepted with"
        );
        finished(rig.reconnect()).await.unwrap();
        assert_eq!(rig.marked().await, trusted);
        assert_eq!(rig.consumer.current_epoch(), epoch);
        assert_eq!(rig.state().await, ConnectionState::Dropped);
        assert_eq!(rig.state().await, ConnectionState::Restored { epoch });
    }
    rig.consumer.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callers_share_one_new_connection_and_return_only_when_it_is_ready() {
    let mut rig = Rig::start(RetryBackoff::default()).await;
    rig.daemon.trusted.store(true, Ordering::SeqCst);
    let mut calls = vec![rig.reconnect(), rig.reconnect()];
    // The new connection is accepted but not ready, and the old one is closed
    // already rather than kept until the new one works.
    rig.daemon.reached(&rig.daemon.accepted, 2).await;
    rig.daemon.reached(&rig.daemon.closed, 1).await;
    calls.push(rig.reconnect());
    timeout(BUDGET, async {
        while rig.waiting() < 3 {
            assert!(
                calls.iter().all(|call| !call.is_finished()),
                "a call returned before the new connection was ready"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(calls.iter().all(|call| !call.is_finished()));

    rig.daemon.handshakes.add_permits(1);
    for call in calls {
        finished(call).await.unwrap();
    }
    assert!(rig.marked().await);
    assert_eq!(rig.daemon.accepted.load(Ordering::SeqCst), 2);
    assert_eq!(rig.consumer.current_epoch(), 2);
    assert_eq!(rig.state().await, ConnectionState::Dropped);
    assert_eq!(rig.state().await, ConnectionState::Restored { epoch: 2 });
    assert!(rig.states.try_recv().is_err());
    rig.consumer.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_request_that_was_sent_ends_as_unknown() {
    let rig = Rig::start(RetryBackoff::default()).await;
    rig.daemon.answers.store(false, Ordering::SeqCst);
    let consumer = Arc::clone(&rig.consumer);
    let pending = tokio::spawn(async move { consumer.describe_connection().await });
    rig.daemon.reached(&rig.daemon.describes, 1).await;
    rig.daemon.answers.store(true, Ordering::SeqCst);

    rig.daemon.handshakes.add_permits(1);
    finished(rig.reconnect()).await.unwrap();
    let error = timeout(BUDGET, pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.outcome_cause(),
        Some(OutcomeUnknownCause::ConnectionFailed),
        "{error:?}"
    );
    assert!(!rig.marked().await);
    rig.consumer.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_does_not_wait_out_the_backoff_of_earlier_failures() {
    let rig = Rig::start(long_backoff()).await;
    rig.daemon.unpublish();
    rig.lose_connection();
    // Give the client time to fail once and start its long backoff.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(rig.daemon.accepted.load(Ordering::SeqCst), 1);

    rig.daemon.publish();
    rig.daemon.handshakes.add_permits(1);
    // A request that arrives while an attempt is still failing waits out that
    // attempt's backoff, so on a slow machine it takes a second request.
    timeout(BUDGET, async {
        while !matches!(
            timeout(Duration::from_secs(1), rig.consumer.reconnect()).await,
            Ok(Ok(()))
        ) {}
    })
    .await
    .expect("a request ends the backoff");
    assert_eq!(rig.daemon.accepted.load(Ordering::SeqCst), 2);
    rig.consumer.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn giving_up_tells_every_caller_why_and_a_later_request_recovers() {
    let rig = Rig::start(RetryBackoff {
        base: Duration::from_millis(50),
        cap: Duration::from_millis(50),
        max_attempts: 3,
    })
    .await;
    rig.daemon.unpublish();
    let started = Instant::now();
    for call in [rig.reconnect(), rig.reconnect()] {
        let error = finished(call).await.unwrap_err();
        assert!(
            matches!(&error, ReconnectError::GaveUp { last_error }
                if matches!(**last_error, ConsumerError::ConnectionFile { .. })),
            "{error:?}"
        );
    }
    assert!(
        started.elapsed() >= Duration::from_millis(25),
        "the failed attempts did not back off"
    );
    assert!(!rig.consumer.shared.close_token.is_cancelled());

    rig.daemon.publish();
    rig.daemon.handshakes.add_permits(1);
    finished(rig.reconnect()).await.unwrap();
    assert!(!rig.marked().await);
    rig.consumer.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_client_answers_waiting_and_later_callers() {
    let rig = Rig::start(RetryBackoff::default()).await;
    let waiting = rig.reconnect();
    rig.daemon.reached(&rig.daemon.accepted, 2).await;
    rig.consumer.close().await;
    assert!(matches!(
        finished(waiting).await,
        Err(ReconnectError::Closed)
    ));
    assert!(matches!(
        finished(rig.reconnect()).await,
        Err(ReconnectError::Closed)
    ));
    assert_eq!(rig.daemon.accepted.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_future_does_not_stop_the_reconnect() {
    let mut rig = Rig::start(RetryBackoff::default()).await;
    {
        let consumer = Arc::clone(&rig.consumer);
        let mut call = Box::pin(consumer.reconnect());
        poll_once(call.as_mut()).await;
        rig.daemon.reached(&rig.daemon.accepted, 2).await;
    }
    rig.daemon.handshakes.add_permits(1);
    assert_eq!(rig.state().await, ConnectionState::Dropped);
    assert_eq!(rig.state().await, ConnectionState::Restored { epoch: 2 });
    rig.consumer.close().await;
}

/// An ordinary call can be the one that is reconnecting. It stops when its future
/// is dropped, and a reconnect request that joined it must carry on without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_joined_an_abandoned_call_still_reconnects() {
    let mut rig = Rig::start(RetryBackoff {
        max_attempts: 1,
        ..RetryBackoff::default()
    })
    .await;
    // Let the client give up, so that the next call has to reconnect itself.
    rig.daemon.unpublish();
    finished(rig.reconnect()).await.unwrap_err();
    assert_eq!(rig.state().await, ConnectionState::Dropped);
    rig.daemon.publish();
    {
        let consumer = Arc::clone(&rig.consumer);
        let mut ordinary = Box::pin(consumer.describe_connection());
        poll_once(ordinary.as_mut()).await;
        assert!(matches!(
            rig.consumer.shared.lock_inner().reconnect,
            ReconnectState::Inline { .. }
        ));
        let mut request = Box::pin(consumer.reconnect());
        poll_once(request.as_mut()).await;
        drop(request);
        // Dropped outside the runtime, where nothing can be spawned directly.
        std::thread::scope(|scope| {
            scope.spawn(|| drop(ordinary));
        });
    }
    rig.daemon.handshakes.add_permits(2);
    assert_eq!(rig.state().await, ConnectionState::Restored { epoch: 2 });
    rig.consumer.close().await;
}

/// The owner of the module's claims belongs to the whole process, so the test
/// body runs in a process of its own.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_announced_upgrade_keeps_the_connection_until_the_daemon_closes_it() {
    const CHILD: &str = "SUBC_RECONNECT_UPGRADE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "consumer::reconnect_request_tests::an_announced_upgrade_keeps_the_connection_until_the_daemon_closes_it",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }

    let rig = Rig::start(RetryBackoff::default()).await;
    let module = crate::live_upgrade::tests::owner_of_claims_during_upgrade(BUDGET);
    let call = rig.reconnect();
    timeout(BUDGET, async {
        while rig.waiting() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // The connection still answers, so nothing in progress on it was cut short.
    assert!(!rig.marked().await);
    assert_eq!(rig.consumer.current_epoch(), 1);
    assert_eq!(rig.daemon.closed.load(Ordering::SeqCst), 0);
    assert!(!call.is_finished());

    // The daemon closes it. The request follows the ordinary reconnect, which
    // here ends at once because the module has not resumed and can't get a claim.
    rig.daemon.handshakes.add_permits(1);
    rig.lose_connection();
    let error = finished(call).await.unwrap_err();
    assert!(
        matches!(&error, ReconnectError::GaveUp { last_error }
            if matches!(**last_error, ConsumerError::Connect { .. })),
        "{error:?}"
    );
    rig.consumer.close().await;
    drop(module);
}
