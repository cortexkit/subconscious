//! What a connection can rely on before it has proven the connection key.
//!
//! The clock is paused, so every time below is simulated: it moves only when all
//! tasks wait, and a two-second wait costs no real time.

use std::sync::atomic::{AtomicUsize, Ordering};

use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::{
    authenticate_client, compute_proof, ClientAuth, ClientHello, ConnectionInfo, ServerProof,
    CLIENT_AUTH_DOMAIN, NONCE_LEN, SCHEMA_VERSION,
};
use tokio::{
    io::{duplex, AsyncReadExt, DuplexStream},
    time::{sleep, Instant as SimulatedInstant},
};

use super::*;

const MS: Duration = Duration::from_millis(1);

/// A connection's client end and the daemon's task for it.
struct Peer {
    stream: DuplexStream,
    server: JoinHandle<Result<(), ConnectionError>>,
}

impl Peer {
    fn is_closed(&self) -> bool {
        self.server.is_finished()
    }

    async fn authenticate(
        &mut self,
        conn: &ConnectionInfo,
    ) -> Result<(), subc_transport::AuthError> {
        authenticate_client(&mut self.stream, conn, DEFAULT_AUTH_DEADLINE).await
    }

    /// The daemon answers requests only from a connection that proved the key.
    async fn is_served(&mut self) -> bool {
        let ping = Frame::build(
            FrameType::Ping,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            1,
            Vec::new(),
        )
        .unwrap();
        crate::write_frame(&mut self.stream, &ping).await.is_ok()
            && matches!(
                crate::read_frame(&mut self.stream).await,
                Ok(Some(reply)) if reply.header.ty == FrameType::Pong
            )
    }
}

struct Daemon {
    router: Arc<Router>,
    auth: ServerAuth,
    conn: ConnectionInfo,
}

impl Daemon {
    /// The limits the shipped daemon uses.
    fn new() -> Self {
        Self::with_slots(DEFAULT_MAX_UNAUTHENTICATED_CONNECTIONS)
    }

    fn with_slots(limit: usize) -> Self {
        let key = vec![0x42; 32];
        let daemon_id = [0x24; DAEMON_ID_LEN];
        Self {
            router: Arc::new(Router::with_default_self_handler()),
            auth: ServerAuth::with_limits(
                key.clone(),
                daemon_id,
                "test",
                DEFAULT_AUTH_DEADLINE,
                limit,
            ),
            conn: ConnectionInfo {
                schema: SCHEMA_VERSION,
                wire_version: None,
                endpoints: Vec::new(),
                key,
                daemon_id,
                pid: std::process::id(),
                daemon_ver: "test".to_owned(),
            },
        }
    }

    fn open(&self, origin: LocalOrigin) -> Peer {
        let (stream, server_stream) = duplex(2048);
        Peer {
            stream,
            server: tokio::spawn(handle_connection_with_origin(
                server_stream,
                Arc::clone(&self.router),
                self.auth.clone(),
                origin,
            )),
        }
    }

    /// Connections that never send a byte, opened in order.
    async fn open_silent(&self, origin: LocalOrigin, count: usize) -> Vec<Peer> {
        let peers = (0..count).map(|_| self.open(origin.clone())).collect();
        sleep(MS).await;
        peers
    }

    /// Open a connection that proves the key at once, and return how long it
    /// took until the daemon served it.
    async fn connect(&self, origin: LocalOrigin) -> Result<Duration, subc_transport::AuthError> {
        let started = SimulatedInstant::now();
        let mut peer = self.open(origin);
        peer.authenticate(&self.conn).await?;
        assert!(peer.is_served().await, "a proven connection is served");
        Ok(started.elapsed())
    }
}

fn closed(peers: &[Peer]) -> Vec<usize> {
    (0..peers.len())
        .filter(|index| peers[*index].is_closed())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_client_gets_in_soon_when_silent_connections_hold_every_tcp_slot() {
    let daemon = Daemon::new();
    let silent = daemon
        .open_silent(LocalOrigin::Tcp, DEFAULT_MAX_UNAUTHENTICATED_CONNECTIONS)
        .await;

    let waited = daemon
        .connect(LocalOrigin::Tcp)
        .await
        .expect("a client with the key gets in");

    assert!(waited <= Duration::from_millis(510), "waited {waited:?}");
    assert_eq!(
        closed(&silent),
        [0],
        "one waiting client closes one connection, the oldest"
    );
}

#[tokio::test(start_paused = true)]
async fn every_client_gets_in_behind_six_hundred_silent_connections() {
    let daemon = Arc::new(Daemon::new());
    let _silent = daemon.open_silent(LocalOrigin::Tcp, 600).await;

    let mut clients = JoinSet::new();
    for _ in 0..24 {
        let daemon = Arc::clone(&daemon);
        clients.spawn(async move { daemon.connect(LocalOrigin::Tcp).await });
    }
    let waits: Vec<_> = clients
        .join_all()
        .await
        .into_iter()
        .map(|waited| waited.expect("a client with the key gets in"))
        .collect();

    let worst = waits.iter().max().unwrap();
    println!("worst simulated wait of 24 clients: {worst:?}");
    // The silent connections in front fill the slots twice over, and the third
    // round has room for the last of them and every client.
    assert!(*worst <= Duration::from_millis(1010), "worst {worst:?}");
}

#[tokio::test(start_paused = true)]
async fn tcp_and_the_local_endpoint_never_use_each_others_slots() {
    for (full, other) in [
        (LocalOrigin::Tcp, LocalOrigin::Local),
        (LocalOrigin::Local, LocalOrigin::Tcp),
    ] {
        let daemon = Daemon::new();
        let silent = daemon.open_silent(full.clone(), 600).await;

        let waited = daemon.connect(other.clone()).await.unwrap();

        assert_eq!(waited, Duration::ZERO, "{full:?} is full, {other:?} is not");
        assert_eq!(closed(&silent), [0usize; 0], "nobody had to make room");
    }
}

#[tokio::test(start_paused = true)]
async fn the_local_endpoints_slots_follow_the_same_rule() {
    let daemon = Daemon::with_slots(2);
    let silent = daemon.open_silent(LocalOrigin::Local, 2).await;

    let waited = daemon.connect(LocalOrigin::Local).await.unwrap();

    assert!(waited <= Duration::from_millis(510), "waited {waited:?}");
    assert_eq!(closed(&silent), [0]);
}

#[tokio::test(start_paused = true)]
async fn a_slow_client_keeps_its_slot_while_nobody_waits() {
    let daemon = Daemon::with_slots(4);
    // The oldest of four, so it would be the first to go.
    let mut slow = daemon.open(LocalOrigin::Tcp);
    let _silent = daemon.open_silent(LocalOrigin::Tcp, 3).await;
    assert_eq!(
        daemon.auth.tcp.slots.occupancy(),
        (4, 0),
        "every slot is taken"
    );

    sleep(Duration::from_millis(1500)).await;

    slow.authenticate(&daemon.conn)
        .await
        .expect("a proof within the deadline is accepted");
    assert!(slow.is_served().await);
}

/// A client that stood in line still has the whole deadline for its handshake.
#[tokio::test(start_paused = true)]
async fn time_in_line_does_not_count_against_the_handshake() {
    let daemon = Daemon::with_slots(1);
    let _silent = daemon.open_silent(LocalOrigin::Tcp, 1).await;
    let mut client = daemon.open(LocalOrigin::Tcp);

    // About half a second in line, then 1.9 seconds with the slot.
    sleep(Duration::from_millis(2400)).await;

    client
        .authenticate(&daemon.conn)
        .await
        .expect("the handshake deadline starts with the slot");
    assert!(client.is_served().await);
}

#[tokio::test(start_paused = true)]
async fn only_a_connection_that_held_its_slot_for_half_a_second_makes_room() {
    let daemon = Daemon::with_slots(2);
    let started = SimulatedInstant::now();
    let at = |ms: u64| tokio::time::sleep_until(started + Duration::from_millis(ms));

    let older = daemon.open(LocalOrigin::Tcp);
    at(300).await;
    let younger = daemon.open(LocalOrigin::Tcp);
    at(310).await;
    // Two wait, so both holders are wanted.
    let waiting = daemon.open_silent(LocalOrigin::Tcp, 2).await;
    let closed_now = || (older.is_closed(), younger.is_closed());

    at(499).await;
    assert_eq!(closed_now(), (false, false), "both are younger than 500 ms");
    at(505).await;
    assert_eq!(
        closed_now(),
        (true, false),
        "only the older one is old enough"
    );
    at(799).await;
    assert_eq!(
        closed_now(),
        (true, false),
        "the younger one keeps its 500 ms"
    );
    at(805).await;
    assert_eq!(closed_now(), (true, true));
    assert_eq!(closed(&waiting), [0usize; 0]);
}

#[tokio::test(start_paused = true)]
async fn a_burst_of_clients_that_need_400_ms_each_all_get_in() {
    let daemon = Arc::new(Daemon::new());
    let served = Arc::new(AtomicUsize::new(0));
    let mut clients = JoinSet::new();
    for _ in 0..500 {
        let (daemon, served) = (Arc::clone(&daemon), Arc::clone(&served));
        clients.spawn(async move {
            let mut peer = daemon.open(LocalOrigin::Tcp);
            sleep(Duration::from_millis(400)).await;
            peer.authenticate(&daemon.conn).await.unwrap();
            assert!(peer.is_served().await);
            served.fetch_add(1, Ordering::Relaxed);
        });
    }
    clients.join_all().await;
    assert_eq!(served.load(Ordering::Relaxed), 500);
}

/// Go through the handshake up to the client's proof, and return the bytes of
/// that last message without sending them.
pub(crate) async fn handshake_up_to_the_proof<S>(stream: &mut S, conn: &ConnectionInfo) -> Vec<u8>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn message(value: &impl serde::Serialize) -> Vec<u8> {
        let body = serde_json::to_vec(value).unwrap();
        [&(body.len() as u32).to_le_bytes()[..], &body].concat()
    }
    let hello = ClientHello {
        client_nonce: [0x57; NONCE_LEN],
        role: "a-name-the-peer-chose".to_owned(),
    };
    stream.write_all(&message(&hello)).await.unwrap();
    let len = stream.read_u32_le().await.unwrap();
    let mut body = vec![0; len as usize];
    stream.read_exact(&mut body).await.unwrap();
    let proof: ServerProof = serde_json::from_slice(&body).unwrap();
    message(&ClientAuth {
        client_auth: compute_proof(
            &conn.key,
            CLIENT_AUTH_DOMAIN,
            &hello.client_nonce,
            &proof.server_nonce,
            &conn.daemon_id,
        ),
    })
}

/// The result of a future that is ready without waiting. Nothing else can run
/// on this thread in the meantime.
fn at_once<T>(future: impl std::future::Future<Output = T>) -> T {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match std::pin::pin!(future).poll(&mut context) {
        std::task::Poll::Ready(value) => value,
        std::task::Poll::Pending => panic!("the future had to wait"),
    }
}

/// The proof arrives and the slot goes to someone else before the connection's
/// own task runs again, so that task finds both at once.
#[tokio::test(start_paused = true)]
async fn a_client_whose_proof_arrives_as_its_slot_is_given_away_stays_connected() {
    for proof_comes_first in [true, false] {
        let daemon = Daemon::with_slots(1);
        let slots = Arc::clone(&daemon.auth.tcp.slots);
        let mut client = daemon.open(LocalOrigin::Tcp);
        let proof = handshake_up_to_the_proof(&mut client.stream, &daemon.conn).await;
        sleep(Duration::from_millis(600)).await;

        // The test runs on the runtime's only thread and nothing here waits, so
        // the connection's task can't run between these steps.
        if proof_comes_first {
            at_once(client.stream.write_all(&proof)).unwrap();
        }
        let newer = slots.enter();
        at_once(newer.granted());
        if !proof_comes_first {
            at_once(client.stream.write_all(&proof)).unwrap();
        }
        let next = slots.enter();

        assert!(client.is_served().await, "a proven client is never closed");
        assert_eq!(
            slots.occupancy(),
            (1, 1),
            "the client gave its slot away once and doesn't free it a second time"
        );
        drop((newer, next));
        assert_eq!(slots.occupancy(), (0, 0));
    }
}

#[tokio::test(start_paused = true)]
async fn the_next_in_line_takes_over_when_the_first_gives_up() {
    let slots = HandshakeSlots::new(1);
    let _holder = slots.enter();
    let started = SimulatedInstant::now();
    let first = slots.enter();
    let second = slots.enter();
    let gives_up = async {
        assert!(timeout(200 * MS, first.granted()).await.is_err());
        drop(first);
    };
    let (_, granted) = tokio::join!(gives_up, timeout(DEFAULT_AUTH_DEADLINE, second.granted()));
    granted.expect("the second in line gets the slot");
    assert!(started.elapsed() <= Duration::from_millis(510));
    assert_eq!(slots.occupancy(), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn closing_a_connection_to_make_room_is_logged_once_per_burst() {
    let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
    let daemon = Daemon::with_slots(4);
    let open = |port: u16| {
        let (stream, server_stream) = duplex(2048);
        let server = tokio::spawn(handle_accepted_connection(
            server_stream,
            Arc::clone(&daemon.router),
            daemon.auth.clone(),
            SocketAddr::from(([127, 0, 0, 1], port)),
            Instant::now(),
        ));
        Peer { stream, server }
    };
    let mut held: Vec<_> = (41021..41025).map(&open).collect();
    for peer in &mut held {
        handshake_up_to_the_proof(&mut peer.stream, &daemon.conn).await;
    }
    let _waiting: Vec<_> = (41031..41035).map(&open).collect();
    sleep(Duration::from_millis(510)).await;

    assert_eq!(closed(&held), [0, 1, 2, 3]);
    // Callers outside the crate see the error they already know.
    assert!(matches!(
        at_once(&mut held[1].server).unwrap(),
        Err(ConnectionError::UnauthenticatedCapacity)
    ));
    let mut byte = [0; 1];
    assert_eq!(
        held[0].stream.read(&mut byte).await.unwrap(),
        0,
        "the peer sees a closed connection and nothing else"
    );
    let captured = crate::router::test_log::captured_logs(&logs);
    let lines: Vec<_> = captured
        .lines()
        .filter(|line| line.contains("reason=\"slot_given_to_newer_connection\""))
        .collect();
    assert_eq!(lines.len(), 1, "{captured}");
    assert!(
        lines[0].contains("stage=\"holding_handshake_slot\"")
            && lines[0].contains("peer_addr=127.0.0.1:41021")
            && lines[0].contains("INFO"),
        "{captured}"
    );
    assert!(!captured.contains("a-name-the-peer-chose"), "{captured}");
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn making_room_on_the_local_endpoint_is_logged_too() {
    let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
    let daemon = Daemon::with_slots(1);
    let mut clients = Vec::new();
    let mut servers = Vec::new();
    for _ in 0..2 {
        let (client, server_stream) = tokio::net::UnixStream::pair().unwrap();
        let (peer, _) = subc_os::local_peer::capture_unix_peer_with_diagnostic_pid(&server_stream);
        clients.push(client);
        servers.push(tokio::spawn(handle_accepted_local_connection(
            server_stream,
            Arc::clone(&daemon.router),
            daemon.auth.clone(),
            peer,
            None,
        )));
    }
    sleep(Duration::from_millis(510)).await;

    assert!(servers[0].is_finished() && !servers[1].is_finished());
    let captured = crate::router::test_log::captured_logs(&logs);
    assert_eq!(
        captured
            .matches("subc local-endpoint connection rejected before routing")
            .count(),
        1,
        "{captured}"
    );
    assert!(
        captured.contains("reason=\"slot_given_to_newer_connection\""),
        "{captured}"
    );
}

/// The limiter takes the time as an argument, so this covers the second after
/// which the next line may appear without waiting for it.
#[test]
fn the_log_line_for_making_room_counts_the_ones_it_left_out() {
    let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
    let limiter = PreAuthRejectLimiter::new();
    for at in [0, 100, 200, 999, 1000] {
        log_pre_auth_rejection(
            &ConnectionFailure::HandshakeSlotEvicted,
            Some(SocketAddr::from(([127, 0, 0, 1], 41041))),
            Duration::from_millis(600),
            Duration::from_millis(at),
            &limiter,
        );
    }
    let captured = crate::router::test_log::captured_logs(&logs);
    assert_eq!(
        captured
            .matches("reason=\"slot_given_to_newer_connection\"")
            .count(),
        2,
        "{captured}"
    );
    assert!(captured.contains("suppressed_since_last=3"), "{captured}");
}
