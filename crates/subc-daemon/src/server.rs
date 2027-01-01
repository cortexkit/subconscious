use std::{
    any::Any,
    collections::HashMap,
    error::Error,
    fmt, io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU64, Ordering as AtomicOrdering},
        Arc, Weak,
    },
    time::{Duration, Instant},
};

use subc_transport::{
    authenticate_server, AuthError, AuthStage, DAEMON_ID_LEN, WATCHDOG_CLIENT_ROLE,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    net::TcpListener,
    sync::{mpsc, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tracing::{debug, info, warn};

use crate::{
    accept_fence::AcceptedPeer,
    forwarding::{CloseReason, ConnectionCloseReceiver},
    observability::ConnectedClients,
    read_frame,
    router::{FrameSink, RouteCtx, Router},
    write_frame, FrameIoError, RouterError,
};

mod handshake_slots;
use handshake_slots::HandshakeSlots;

/// Bytes (envelope header plus body) one connection's egress queue may hold
/// before a module-to-client enqueue must wait for room.
///
/// Sized for a client that is slow but still reading: one connection can
/// multiplex many token streams, and at roughly 200-byte frames (21-byte header
/// plus body) 4 MiB is about 19,000 queued frames, i.e. thousands of frames on
/// each of several routes, enough to ride out a pause of seconds. It is also the
/// most a stuck client can make the daemon hold for it: 4 MiB per connection,
/// so even 128 stuck connections stay near 512 MiB rather than growing without
/// bound. A single frame larger than the whole budget is still admitted into an
/// empty queue on send paths that do not check its size first.
///
/// The router, however, refuses a module-to-client frame whose header-plus-body
/// size exceeds the client connection's budget before queueing it, so the budget
/// is also the largest module-to-client frame the daemon delivers. Modules read
/// that limit from `subc_protocol::MAX_DELIVERED_FRAME_LEN`, so the budget is
/// defined as that constant; giving it a different value would make the
/// published limit wrong.
pub const CONNECTION_EGRESS_BYTE_BUDGET: usize = subc_protocol::MAX_DELIVERED_FRAME_LEN;
/// Let a reading client drain a short fanout burst, but never park a module's
/// frame reader for more than 250 ms. The atomic backlog age is measured from
/// the enqueue time of the frame the writer is on, or of the frame that made
/// the queue non-empty. A blocked writer makes that age the stopped-reader
/// signal; between frames it may be one frame older than the true head, which
/// is acceptable for this bounded grace and avoids a lock on every frame.
pub const CONNECTION_EGRESS_STALL_GRACE: Duration = Duration::from_millis(250);
/// Frame-count backstop for the same queue (the tokio channel's capacity).
/// The byte budget is the real bound; this one only matters for floods of tiny
/// or empty frames, which cost bookkeeping per frame rather than bytes. 32,768
/// frames times 128 bytes is exactly the 4 MiB budget, so for any mean frame of
/// 128 bytes or more the byte budget binds first; below that (for example
/// 21-byte empty frames, of which 4 MiB would be almost 200,000) the count
/// does. The channel allocates slots lazily, so a large capacity costs nothing
/// until it is used.
pub const CONNECTION_EGRESS_FRAME_CAP: usize = 32 * 1024;
/// A pending `route.open` holds one reserved slot in the connection's egress
/// queue until its module answers, and its response is sent outside the byte
/// budget. Eight concurrent opens per connection keep a reconnect burst
/// parallel while bounding both the reserved slots and the bytes that bypass
/// the budget.
pub const MAX_PENDING_ROUTE_OPENS_PER_CONNECTION: usize = 8;
/// A reconnect herd may spread one target's opens over many client connections.
/// Two safe per-connection bursts retain useful parallelism without restoring
/// the hundreds-of-binds fanout that serial dispatch used to suppress.
pub(crate) const MAX_PENDING_ROUTE_BINDS_PER_TARGET: usize =
    MAX_PENDING_ROUTE_OPENS_PER_CONNECTION * 2;
/// How many settings plans one connection can have waiting. They are made one
/// after another, each in at most half a minute.
const MAX_PENDING_CONFIG_PLANS_PER_CONNECTION: usize = 32;
pub const DEFAULT_AUTH_DEADLINE: Duration = Duration::from_secs(2);
/// The size of each of the two pools of handshake slots: one for connections
/// over TCP, one for connections over the local endpoint.
// Sized for the restart-herd shape: after a daemon bounce, every live client
// connection plus all supervised children re-dial within the same second
// (~120+ observed on the 2026-07-14 fleet). Handshakes are cheap loopback
// HMAC exchanges. A connection that never proves the key keeps its slot until
// the deadline, or only for `handshake_slots::EVICTABLE_AFTER` when others wait.
pub const DEFAULT_MAX_UNAUTHENTICATED_CONNECTIONS: usize = 256;
const CLOSE_DRAIN_GRACE: Duration = Duration::from_secs(2);
const REJECTION_LOG_INTERVAL: Duration = Duration::from_secs(1);

/// A connection's writer can outlive its reader while draining. Wake module
/// deliveries when the reader exits, including task cancellation or a panic.
struct ClientDeliveryGuard(FrameSink);

impl Drop for ClientDeliveryGuard {
    fn drop(&mut self) {
        self.0.close_client_delivery();
    }
}

#[derive(Clone, Copy, Debug)]
enum PreAuthRejectStage {
    WaitingForHandshakeSlot,
    HandshakeDeadline,
    InvalidProof,
    MalformedMessage,
    PeerClosed,
    OtherAuthenticationFailure,
    SlotGivenToNewerConnection,
}

impl PreAuthRejectStage {
    const COUNT: usize = 7;

    const fn index(self) -> usize {
        match self {
            Self::WaitingForHandshakeSlot => 0,
            Self::HandshakeDeadline => 1,
            Self::InvalidProof => 2,
            Self::MalformedMessage => 3,
            Self::PeerClosed => 4,
            Self::OtherAuthenticationFailure => 5,
            Self::SlotGivenToNewerConnection => 6,
        }
    }

    const fn stage(self) -> &'static str {
        match self {
            Self::WaitingForHandshakeSlot => "waiting_for_handshake_slot",
            Self::HandshakeDeadline => "handshake_deadline",
            Self::InvalidProof => "client_authentication",
            Self::MalformedMessage => "malformed_message",
            Self::PeerClosed => "peer_closed",
            Self::OtherAuthenticationFailure => "authentication",
            Self::SlotGivenToNewerConnection => "holding_handshake_slot",
        }
    }

    const fn reason(self) -> &'static str {
        match self {
            Self::WaitingForHandshakeSlot => "capacity_wait_timed_out",
            Self::HandshakeDeadline => "handshake_deadline_expired",
            Self::InvalidProof => "client_proof_mismatch",
            Self::MalformedMessage => "malformed_or_oversized_message",
            Self::PeerClosed => "peer_closed_before_authentication_completed",
            Self::OtherAuthenticationFailure => "authentication_failed_before_routing",
            Self::SlotGivenToNewerConnection => "slot_given_to_newer_connection",
        }
    }
}

#[derive(Debug)]
pub(crate) struct RejectionLogSlot {
    next_allowed_ns: AtomicU64,
    suppressed: AtomicU64,
}

impl RejectionLogSlot {
    pub(crate) const fn new() -> Self {
        Self {
            next_allowed_ns: AtomicU64::new(0),
            suppressed: AtomicU64::new(0),
        }
    }

    // Report accumulated rejects on the next allowed line instead of running a timer task.
    pub(crate) fn allow_at(&self, now: Duration) -> Option<u64> {
        let now_ns = now.as_nanos().min(u64::MAX as u128) as u64;
        let interval_ns = REJECTION_LOG_INTERVAL.as_nanos() as u64;
        let mut next_allowed_ns = self.next_allowed_ns.load(AtomicOrdering::Relaxed);

        loop {
            if now_ns < next_allowed_ns {
                self.suppressed.fetch_add(1, AtomicOrdering::Relaxed);
                return None;
            }

            match self.next_allowed_ns.compare_exchange_weak(
                next_allowed_ns,
                now_ns.saturating_add(interval_ns),
                AtomicOrdering::Relaxed,
                AtomicOrdering::Relaxed,
            ) {
                Ok(_) => return Some(self.suppressed.swap(0, AtomicOrdering::Relaxed)),
                Err(actual) => next_allowed_ns = actual,
            }
        }
    }
}

/// Rate-limit state for pre-authentication rejection logs. Each `ServerAuth`
/// has one per pool of handshake slots, so one daemon's (or one test's) rejects
/// never silence another's, and rejects over TCP never silence the local
/// endpoint's.
#[derive(Debug)]
struct PreAuthRejectLog {
    epoch: Instant,
    limiter: PreAuthRejectLimiter,
}

impl PreAuthRejectLog {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            limiter: PreAuthRejectLimiter::new(),
        }
    }
}

#[derive(Debug)]
struct PreAuthRejectLimiter {
    stages: [RejectionLogSlot; PreAuthRejectStage::COUNT],
}

impl PreAuthRejectLimiter {
    fn new() -> Self {
        Self {
            stages: std::array::from_fn(|_| RejectionLogSlot::new()),
        }
    }

    fn allow_at(&self, stage: PreAuthRejectStage, now: Duration) -> Option<u64> {
        self.stages[stage.index()].allow_at(now)
    }
}

fn log_pre_auth_rejection(
    failure: &ConnectionFailure,
    peer_addr: Option<SocketAddr>,
    elapsed: Duration,
    now: Duration,
    limiter: &PreAuthRejectLimiter,
) {
    let Some(stage) = failure.pre_auth_reject_stage() else {
        return;
    };
    let Some(suppressed_since_last) = limiter.allow_at(stage, now) else {
        return;
    };
    let elapsed_ms = elapsed.as_millis().min(u64::MAX as u128) as u64;

    let (stage, reason) = (stage.stage(), stage.reason());
    match peer_addr {
        Some(peer_addr) => info!(
            peer_addr = %peer_addr,
            elapsed_ms,
            stage,
            reason,
            auth_stage = ?failure.auth_stage(),
            suppressed_since_last,
            error = %failure,
            "subc TCP connection rejected before routing"
        ),
        None => info!(
            elapsed_ms,
            stage,
            reason,
            auth_stage = ?failure.auth_stage(),
            suppressed_since_last,
            error = %failure,
            "subc local-endpoint connection rejected before routing"
        ),
    }
}

async fn handle_accepted_connection<S>(
    stream: S,
    router: Arc<Router>,
    auth: ServerAuth,
    peer_addr: SocketAddr,
    accepted_at: Instant,
) -> Result<(), ConnectionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let reject_log = Arc::clone(&auth.tcp.reject_log);
    let result =
        handle_connection_with_peer(stream, router, auth, LocalOrigin::Tcp, None, None).await;
    if let Err(failure) = &result {
        if failure.is_quiet_reject() {
            log_pre_auth_rejection(
                failure,
                Some(peer_addr),
                accepted_at.elapsed(),
                reject_log.epoch.elapsed(),
                &reject_log.limiter,
            );
        } else {
            warn!(?peer_addr, error = %failure, "subc connection ended with error");
        }
    }
    result.map_err(ConnectionError::from)
}

/// What one kind of endpoint shares between its connections before they have
/// proven the connection key.
#[derive(Clone)]
struct PreAuthPool {
    slots: Arc<HandshakeSlots>,
    reject_log: Arc<PreAuthRejectLog>,
}

impl PreAuthPool {
    fn new(limit: usize) -> Self {
        Self {
            slots: HandshakeSlots::new(limit),
            reject_log: Arc::new(PreAuthRejectLog::new()),
        }
    }
}

/// Authentication material and DoS bounds applied before a connection may
/// reach the frame router.
#[derive(Clone)]
pub struct ServerAuth {
    key: Arc<[u8]>,
    daemon_id: [u8; DAEMON_ID_LEN],
    daemon_ver: Arc<str>,
    deadline: Duration,
    /// Every loopback TCP listener. Any account on this computer can connect.
    tcp: PreAuthPool,
    /// The Unix socket or named pipe. Only the account that runs the daemon can
    /// connect, so it has slots that connections over TCP can never take.
    local: PreAuthPool,
    connected_clients: ConnectedClients,
}

impl ServerAuth {
    pub fn new(
        key: Vec<u8>,
        daemon_id: [u8; DAEMON_ID_LEN],
        daemon_ver: impl Into<String>,
    ) -> Self {
        Self::with_limits(
            key,
            daemon_id,
            daemon_ver,
            DEFAULT_AUTH_DEADLINE,
            DEFAULT_MAX_UNAUTHENTICATED_CONNECTIONS,
        )
    }

    /// `max_unauthenticated` is the number of handshake slots for connections
    /// over TCP, and again for connections over the local endpoint.
    // Production limits are deliberately not config-routed: loosening pre-auth DoS posture changes attack surface.
    pub fn with_limits(
        key: Vec<u8>,
        daemon_id: [u8; DAEMON_ID_LEN],
        daemon_ver: impl Into<String>,
        deadline: Duration,
        max_unauthenticated: usize,
    ) -> Self {
        Self {
            key: Arc::from(key),
            daemon_id,
            daemon_ver: Arc::from(daemon_ver.into()),
            deadline,
            tcp: PreAuthPool::new(max_unauthenticated),
            local: PreAuthPool::new(max_unauthenticated),
            connected_clients: ConnectedClients::new(),
        }
    }

    /// The slots a connection from `origin` shares with others until it has
    /// proven the key. Each supervised child receives exactly one registration
    /// channel, which doesn't compete with other connections for a slot.
    fn handshake_slots(&self, origin: &LocalOrigin) -> Option<&Arc<HandshakeSlots>> {
        match origin {
            LocalOrigin::Tcp => Some(&self.tcp.slots),
            LocalOrigin::Local => Some(&self.local.slots),
            LocalOrigin::RegistrationChannel(_) => None,
        }
    }

    pub fn with_connected_clients(mut self, connected_clients: ConnectedClients) -> Self {
        self.connected_clients = connected_clients;
        self
    }
}

impl fmt::Debug for ServerAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerAuth")
            .field("key", &"<redacted>")
            .field("daemon_id", &self.daemon_id)
            .field("daemon_ver", &self.daemon_ver)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

/// Serve an already-bound TCP listener. Each accepted connection gets its own
/// async task so concurrent clients do not block the accept loop.
pub async fn serve_listener(
    listener: TcpListener,
    router: Arc<Router>,
    auth: ServerAuth,
) -> Result<(), ServerError> {
    serve_listener_on(&listener, router, auth).await
}

async fn serve_listener_on(
    listener: &TcpListener,
    router: Arc<Router>,
    auth: ServerAuth,
) -> Result<(), ServerError> {
    serve_listener_with_accept(listener.local_addr().ok(), router, auth, || {
        listener.accept()
    })
    .await
}

async fn serve_listener_with_accept<A, F>(
    local_addr: Option<SocketAddr>,
    router: Arc<Router>,
    auth: ServerAuth,
    mut accept: A,
) -> Result<(), ServerError>
where
    A: FnMut() -> F,
    F: std::future::Future<Output = io::Result<(tokio::net::TcpStream, SocketAddr)>>,
{
    let mut admission = router.forwarding().upgrade_admission.subscribe();
    loop {
        let (stream, peer_addr) = match accept_when_unpaused(&mut admission, &mut accept).await {
            Ok(accepted) => accepted,
            Err(source) => {
                let kind = source.kind();
                // Aborted/reset connections and interrupted syscalls affect one accept only.
                // File-descriptor or socket-buffer exhaustion needs a short backoff to avoid spinning;
                // other errors may mean the listener itself is unusable.
                let exhausted = accept_resource_exhausted(&source);
                if matches!(
                    kind,
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::Interrupted
                ) || exhausted
                {
                    warn!(?local_addr, error = %source, "temporary TCP accept failure");
                    if exhausted {
                        tokio::time::sleep(Duration::from_millis(75)).await;
                    }
                    continue;
                }
                return Err(ServerError::Accept { local_addr, source });
            }
        };
        let accepted_at = Instant::now();
        // Every route frame is a discrete message whose reply the peer is waiting
        // for, so there is never a later write for Nagle to coalesce with -- it can
        // only hold a frame back until an ACK arrives.
        //
        // MEASURED: no effect on this transport. A 50-sample-per-arm sweep from
        // 1 to 32 KiB over the full client->daemon->module->client path showed a
        // flat 0.28-0.38ms p50 with no step at any buffer boundary, because a
        // loopback ACK returns in microseconds and never reaches the delayed-ACK
        // timer that makes Nagle expensive on a real network. Kept anyway: it is
        // one syscall at accept, it removes the mechanism rather than relying on
        // loopback staying fast, and Windows loopback was not part of that sweep.
        // Do not cite it as a latency fix -- the measurement says it is not one.
        //
        // Failure is not fatal: the connection works, and refusing to serve a
        // client over a socket option would be worse than anything it saves.
        if let Err(source) = stream.set_nodelay(true) {
            warn!(?peer_addr, error = %source, "could not disable Nagle on accepted connection");
        }
        debug!(?peer_addr, ?local_addr, "accepted subc TCP connection");
        let router = Arc::clone(&router);
        let auth = auth.clone();
        tokio::spawn(async move {
            let _ = handle_accepted_connection(stream, router, auth, peer_addr, accepted_at).await;
        });
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
fn temporary_accept_failure(source: &io::Error) -> bool {
    matches!(
        source.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
    ) || accept_resource_exhausted(source)
}

fn accept_resource_exhausted(error: &io::Error) -> bool {
    // ENFILE/EMFILE/ENOBUFS by name rather than number: the numbers differ by
    // platform (ENOBUFS is 55 on macOS and 105 on Linux, and each number means
    // something unrelated on the other), so a literal list misclassifies.
    // Winsock: WSAEMFILE and WSAENOBUFS.
    #[cfg(unix)]
    {
        use rustix::io::Errno;
        let exhausted = [Errno::NFILE, Errno::MFILE, Errno::NOBUFS];
        error
            .raw_os_error()
            .is_some_and(|code| exhausted.iter().any(|e| e.raw_os_error() == code))
    }
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(10024 | 10055))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

/// Serve this daemon's local endpoint (a Unix-domain socket, or a Windows named
/// pipe) until its accept loop fails.
///
/// Uses the TCP key handshake and router. Only an adopted module can register
/// here with a resume token; plain HELLOs remain clients-only. A peer read
/// failure costs that connection; a terminal accept error ends the listener.
pub async fn serve_local_listener(
    bound: crate::local_listener::BoundLocalListener,
    router: Arc<Router>,
    auth: ServerAuth,
) -> Result<(), ServerError> {
    match bound {
        #[cfg(unix)]
        crate::local_listener::BoundLocalListener::Unix { listener, path } => {
            serve_unix_local(listener, path, router, auth).await
        }
        #[cfg(windows)]
        crate::local_listener::BoundLocalListener::Windows {
            pipe_name,
            first_instance,
        } => serve_pipe_local(pipe_name, first_instance, router, auth).await,
        // The variants above exist only on their own platform.
        #[allow(unreachable_patterns)]
        _ => Err(ServerError::NoListeners),
    }
}

#[cfg(unix)]
async fn serve_unix_local(
    listener: std::os::unix::net::UnixListener,
    path: std::path::PathBuf,
    router: Arc<Router>,
    auth: ServerAuth,
) -> Result<(), ServerError> {
    serve_unix_local_with_start(listener, path, router, auth, None::<fn()>).await
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn serve_resumed_local_listener(
    bound: crate::local_listener::BoundLocalListener,
    router: Arc<Router>,
    auth: ServerAuth,
    on_accepting: impl FnOnce() + Send,
) -> Result<(), ServerError> {
    match bound {
        crate::local_listener::BoundLocalListener::Unix { listener, path } => {
            serve_unix_local_with_start(listener, path, router, auth, Some(on_accepting)).await
        }
    }
}

#[cfg(unix)]
async fn serve_unix_local_with_start(
    listener: std::os::unix::net::UnixListener,
    path: std::path::PathBuf,
    router: Arc<Router>,
    auth: ServerAuth,
    on_accepting: Option<impl FnOnce() + Send>,
) -> Result<(), ServerError> {
    // The socket file is removed when this future ends, whether it returns or is
    // dropped during shutdown, so a later daemon start finds no leftover.
    let _release = SocketFileRelease(path.clone());
    listener
        .set_nonblocking(true)
        .map_err(|source| local_accept_error(&path, source))?;
    let listener = tokio::net::UnixListener::from_std(listener)
        .map_err(|source| local_accept_error(&path, source))?;
    let mut admission = router.forwarding().upgrade_admission.subscribe();
    #[cfg(target_os = "linux")]
    let owner = Arc::clone(&router);
    #[cfg(target_os = "linux")]
    let numbering = owner.accept_fence().start_accepting();
    #[cfg(target_os = "linux")]
    let mut emptying = None;
    // A bound socket or a live TCP loop cannot accept a module's resume HELLO.
    // Record readiness here, after the Unix socket enters the async accept loop.
    if let Some(on_accepting) = on_accepting {
        on_accepting();
    }
    loop {
        #[cfg(not(target_os = "linux"))]
        let arrival = accept_when_unpaused(&mut admission, || async {
            let (stream, _addr) = listener.accept().await?;
            Ok(LocalArrival::Connection(stream))
        })
        .await;
        #[cfg(target_os = "linux")]
        let arrival = accept_when_unpaused(&mut admission, || {
            next_local_arrival(&listener, numbering.as_ref(), emptying.is_some())
        })
        .await;
        let stream = match arrival {
            Ok(LocalArrival::Connection(stream)) => stream,
            #[cfg(target_os = "linux")]
            Ok(LocalArrival::NumberWanted(number)) => {
                emptying = Some(number);
                continue;
            }
            #[cfg(target_os = "linux")]
            Ok(LocalArrival::NoneWaits) => {
                if let Some((numbering, number)) = numbering.as_ref().zip(emptying.take()) {
                    numbering.raise_to(number);
                }
                continue;
            }
            Err(source) if temporary_accept_failure(&source) => {
                warn!(error = %source, "temporary local-socket accept failure");
                if accept_resource_exhausted(&source) {
                    tokio::time::sleep(Duration::from_millis(75)).await;
                }
                continue;
            }
            Err(source) => return Err(local_accept_error(&path, source)),
        };
        #[cfg(not(target_os = "linux"))]
        let (peer, diagnostic_pid) =
            subc_os::local_peer::capture_unix_peer_with_diagnostic_pid(&stream);
        #[cfg(target_os = "linux")]
        let (peer, diagnostic_pid) = owner.accept_fence().capture(numbering.as_ref(), &stream);
        let opener = diagnostic_pid.map(subc_os::local_peer::DiagnosticProcess::capture);
        let router = Arc::clone(&router);
        let auth = auth.clone();
        tokio::spawn(async move {
            let _ = handle_accepted_local_connection(stream, router, auth, peer, opener).await;
        });
    }
}

/// What the local socket's accept loop does next.
#[cfg(unix)]
enum LocalArrival {
    Connection(tokio::net::UnixStream),
    /// An app launch wants to tell later connections from earlier ones; see
    /// [`crate::accept_fence`].
    #[cfg(target_os = "linux")]
    NumberWanted(u64),
    /// The kernel has no waiting connection.
    #[cfg(target_os = "linux")]
    NoneWaits,
}

/// While `emptying`, this asks the kernel and never waits. tokio's own accept
/// can answer that nothing waits from what it noted earlier.
#[cfg(target_os = "linux")]
async fn next_local_arrival(
    listener: &tokio::net::UnixListener,
    numbering: Option<&crate::accept_fence::Numbering<'_>>,
    emptying: bool,
) -> io::Result<LocalArrival> {
    use rustix::net::{accept_with, SocketFlags};
    if emptying {
        return match accept_with(listener, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK) {
            Ok(stream) => tokio::net::UnixStream::from_std(stream.into()),
            Err(rustix::io::Errno::AGAIN) => return Ok(LocalArrival::NoneWaits),
            Err(error) => Err(error.into()),
        }
        .map(LocalArrival::Connection);
    }
    let wanted = async {
        match numbering {
            Some(numbering) => numbering.wanted().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        number = wanted => Ok(LocalArrival::NumberWanted(number)),
        accepted = listener.accept() => accepted.map(|(stream, _)| LocalArrival::Connection(stream)),
    }
}

#[cfg(unix)]
fn local_accept_error(endpoint: &std::path::Path, source: io::Error) -> ServerError {
    ServerError::LocalAccept {
        endpoint: endpoint.display().to_string(),
        source,
    }
}

#[cfg(unix)]
struct SocketFileRelease(std::path::PathBuf);

#[cfg(unix)]
impl Drop for SocketFileRelease {
    fn drop(&mut self) {
        crate::local_listener::remove_unix_socket(&self.0);
    }
}

#[cfg(windows)]
async fn serve_pipe_local(
    pipe_name: String,
    first_instance: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
    router: Arc<Router>,
    auth: ServerAuth,
) -> Result<(), ServerError> {
    // The end a client may connect to. An end exists whenever the loop is not
    // accepting one, because Win32 refuses a client that finds none, and no
    // other task accepts ends here.
    let mut free = first_instance;
    loop {
        let server = match free.take() {
            Some(server) => server,
            None => create_pipe_instance(&pipe_name)?,
        };
        // Overlapped I/O: the accepted end is AsyncRead and AsyncWrite, so a
        // connection's reader and writer never wait for each other. A
        // synchronous handle would, and the daemon's reply would sit behind the
        // reader's pending read while the client waited for that reply.
        if let Err(source) = server.connect().await {
            if temporary_accept_failure(&source) {
                continue;
            }
            return Err(ServerError::LocalAccept {
                endpoint: pipe_name.clone(),
                source,
            });
        }
        // The next end is made before this one is served, so a client that
        // arrives while this one is being served still finds an end.
        free = Some(create_pipe_instance(&pipe_name)?);
        let router = Arc::clone(&router);
        let auth = auth.clone();
        // Refuse network clients before observing a process or reading a byte.
        // The pipe's PIPE_REJECT_REMOTE_CLIENTS flag is the first gate.
        let (peer, diagnostic_pid) =
            match subc_os::local_peer::capture_pipe_client_with_diagnostic_pid(&server) {
                Ok(capture) => capture,
                Err(error) => {
                    warn!(%error, "refused a non-local named-pipe client on the local endpoint");
                    continue;
                }
            };
        let opener = Some(subc_os::local_peer::DiagnosticProcess::capture(
            diagnostic_pid,
        ));
        tokio::spawn(async move {
            let _ = handle_accepted_local_connection(server, router, auth, peer, opener).await;
        });
    }
}

#[cfg(windows)]
fn create_pipe_instance(
    pipe_name: &str,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer, ServerError> {
    crate::local_listener::create_named_pipe_end(pipe_name).map_err(|source| {
        ServerError::LocalAccept {
            endpoint: pipe_name.to_owned(),
            source,
        }
    })
}

/// Run the shared handshake with local peer credentials for resumable HELLOs.
async fn handle_accepted_local_connection<S>(
    stream: S,
    router: Arc<Router>,
    auth: ServerAuth,
    peer: impl Into<AcceptedPeer>,
    opener: Option<subc_os::local_peer::DiagnosticProcess>,
) -> Result<(), ConnectionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let accepted_at = Instant::now();
    let reject_log = Arc::clone(&auth.local.reject_log);
    let result = handle_connection_with_peer(
        stream,
        router,
        auth,
        LocalOrigin::Local,
        Some(peer.into()),
        opener,
    )
    .await;
    match &result {
        // Something of this account fills the local endpoint's slots, which a
        // person must be able to see at the default log level.
        Err(failure @ ConnectionFailure::HandshakeSlotEvicted) => log_pre_auth_rejection(
            failure,
            None,
            accepted_at.elapsed(),
            reject_log.epoch.elapsed(),
            &reject_log.limiter,
        ),
        Err(failure) => debug!(error = %failure, "local-endpoint connection ended"),
        Ok(()) => {}
    }
    result.map_err(ConnectionError::from)
}

/// Where a connection came in. Only a spawn's inherited channel carries its
/// launch context; local client sockets never acquire module authority.
#[derive(Debug, Clone)]
pub(crate) enum LocalOrigin {
    Tcp,
    Local,
    RegistrationChannel(Arc<crate::supervise::RegistrationSpawn>),
}

/// Serve all already-bound loopback TCP listeners until one accept loop fails.
pub async fn serve_listeners(
    listeners: Vec<TcpListener>,
    router: Arc<Router>,
    auth: ServerAuth,
) -> Result<(), ServerError> {
    serve_shared_listeners(listeners.into_iter().map(Arc::new).collect(), router, auth).await
}

pub(crate) async fn serve_shared_listeners(
    listeners: Vec<Arc<TcpListener>>,
    router: Arc<Router>,
    auth: ServerAuth,
) -> Result<(), ServerError> {
    if listeners.is_empty() {
        return Err(ServerError::NoListeners);
    }
    router.install_registration_service(auth.clone());

    let (tx, mut rx) = mpsc::channel(listeners.len());
    let mut accept_tasks = AbortTasksOnDrop::default();
    for listener in listeners {
        let router = Arc::clone(&router);
        let auth = auth.clone();
        let tx = tx.clone();
        accept_tasks.push(tokio::spawn(async move {
            let result = serve_listener_on(&listener, router, auth).await;
            let _ = tx.send(result).await;
        }));
    }
    drop(tx);

    rx.recv().await.unwrap_or(Ok(()))
}

#[derive(Default)]
struct AbortTasksOnDrop {
    handles: Vec<JoinHandle<()>>,
}

impl AbortTasksOnDrop {
    fn push(&mut self, handle: JoinHandle<()>) {
        self.handles.push(handle);
    }
}

impl Drop for AbortTasksOnDrop {
    fn drop(&mut self) {
        for handle in &self.handles {
            if !handle.is_finished() {
                handle.abort();
            }
        }
    }
}

#[derive(Debug)]
enum ConnectionLoopExit {
    PeerClosed,
    CloseRequested(CloseReason),
}

#[derive(Default)]
struct ConnectionTasks {
    routes: JoinSet<Result<(), RouterError>>,
    privileged: JoinSet<Result<(), RouterError>>,
    activity: JoinSet<Result<(), RouterError>>,
    project_work: crate::control::ModuleProjectWork,
    #[cfg(test)]
    refusal_before_send: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
}

impl ConnectionTasks {
    async fn shutdown(&mut self) {
        self.activity.abort_all();
        self.project_work.shutdown().await;
        self.routes.shutdown().await;
        self.privileged.shutdown().await;
        // Accepted appends belong to the writer queue, not these reply waiters.
        self.activity.shutdown().await;
    }
}

/// Run the authenticated frame read -> route loop for one connection.
///
/// Every accepted TCP connection must complete the key-auth prelude before any
/// envelope bytes are read by the router. Outbound frames flow through a bounded
/// [`FrameSink`] drained by one writer task. Inbound dispatch remains serial for
/// most frames; route opens, activity and privileged operations, settings plans,
/// and live project registry waits run in connection-owned tasks.
pub async fn handle_connection<S>(
    stream: S,
    router: Arc<Router>,
    auth: ServerAuth,
) -> Result<(), ConnectionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    handle_connection_with_origin(stream, router, auth, LocalOrigin::Tcp).await
}

/// [`handle_connection`] for one endpoint kind: `origin` decides whether a
/// module HELLO is refused before it can register.
pub(crate) async fn handle_connection_with_origin<S>(
    stream: S,
    router: Arc<Router>,
    auth: ServerAuth,
    origin: LocalOrigin,
) -> Result<(), ConnectionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    handle_connection_with_peer(stream, router, auth, origin, None, None)
        .await
        .map_err(ConnectionError::from)
}

fn clone_tcp_socket(stream: &tokio::net::TcpStream) -> io::Result<std::net::TcpStream> {
    #[cfg(unix)]
    let socket = {
        use std::os::fd::AsFd;
        stream.as_fd().try_clone_to_owned()?
    };
    #[cfg(windows)]
    let socket = {
        use std::os::windows::io::AsSocket;
        stream.as_socket().try_clone_to_owned()?
    };
    Ok(socket.into())
}

struct ShutdownTcpOnDrop(std::net::TcpStream);

impl Drop for ShutdownTcpOnDrop {
    fn drop(&mut self) {
        // Dropping our descriptors is not enough if a forked pre-exec child
        // retained another copy of this endpoint. Shutdown affects every copy.
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

async fn handle_connection_with_peer<S>(
    mut stream: S,
    router: Arc<Router>,
    auth: ServerAuth,
    origin: LocalOrigin,
    peer: Option<AcceptedPeer>,
    opener: Option<subc_os::local_peer::DiagnosticProcess>,
) -> Result<(), ConnectionFailure>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let channel_spawn = match &origin {
        LocalOrigin::RegistrationChannel(spawn) => Some(spawn.clone()),
        _ => None,
    };
    let mut upgrade_admission = router.forwarding().upgrade_admission.subscribe();
    struct RetireRegistration(Option<Arc<crate::supervise::RegistrationSpawn>>);
    impl Drop for RetireRegistration {
        fn drop(&mut self) {
            if let Some(spawn) = &self.0 {
                spawn.retire_registration_channel();
            }
        }
    }
    let _registration_lifetime = RetireRegistration(channel_spawn.clone());
    let channel_closed = async {
        match &channel_spawn {
            Some(spawn) => spawn.wait_closed().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(channel_closed);
    // Capture only socket facts here. Process-table lookup happens lazily on a
    // blocking thread when privileged dispatch needs a caller description.
    let endpoints = (&stream as &dyn Any)
        .downcast_ref::<tokio::net::TcpStream>()
        .and_then(|tcp| tcp.local_addr().ok().zip(tcp.peer_addr().ok()));
    // Over-cap connections WAIT for a handshake slot (bounded by the auth deadline)
    // instead of being reset. A restart herd — every client and supervised child
    // re-dialing the fresh daemon at once — otherwise loses supervised modules to
    // the permit lottery: each reset burns a module restart-budget slot, and a
    // module that treats auth failure as fatal can exhaust its budget into
    // state=failed within the boot window (2026-07-14 aft outage). On loopback
    // with the pre-auth HMAC deadline, a bounded queue is strictly safer than a
    // reset.
    //
    // Pre-auth time is governed by TWO deliberately separate budgets: the queue
    // wait below is bounded by `auth.deadline`, and `authenticate_server` then
    // starts a FRESH `auth.deadline` for the handshake itself. Total pre-auth
    // occupancy per connection is therefore up to 2x the configured deadline.
    // This is intentional, not an accounting slip: charging queue time against
    // the handshake budget would hand a herd-queued supervised module a
    // near-zero handshake window under CPU saturation, recreating the fatal
    // auth-failure -> restart-budget-burn path this queue exists to prevent.
    //
    // Without a line the doubled bound only costs an idle slot. With one, a
    // holder that has had its slot for `handshake_slots::EVICTABLE_AFTER` can
    // lose it to the connection at the head of the line. That time also starts
    // when the slot is taken, so waiting in line never counts against it.
    let slot = match auth.handshake_slots(&origin) {
        None => None,
        Some(slots) => {
            let slot = slots.enter();
            tokio::select! {
                biased;
                _ = wait_for_upgrade_listener_pause(&mut upgrade_admission) => return Ok(()),
                _ = &mut channel_closed => return Ok(()),
                granted = timeout(auth.deadline, slot.granted()) => if granted.is_err() {
                    drop(slot);
                    let _ = stream.shutdown().await;
                    return Err(ConnectionError::UnauthenticatedCapacity.into());
                },
            }
            Some(slot)
        }
    };
    let evicted = async {
        match &slot {
            Some(slot) => slot.evicted().await,
            None => std::future::pending().await,
        }
    };
    let handshake_budget = channel_spawn.as_ref().map_or(auth.deadline, |spawn| {
        spawn
            .deadline()
            .saturating_duration_since(tokio::time::Instant::now())
    });
    let authenticated = tokio::select! {
        biased;
        _ = wait_for_upgrade_listener_pause(&mut upgrade_admission) => return Ok(()),
        _ = &mut channel_closed => { let _ = stream.shutdown().await; return Ok(()); },
        result = authenticate_server(
        &mut stream,
        auth.key.as_ref(),
        &auth.daemon_id,
        auth.daemon_ver.as_ref(),
        handshake_budget,
        ) => result.map_err(ConnectionError::Auth)?,
        // Polled after the handshake: a peer whose proof has been checked stays
        // connected even if its slot went to someone else at the same moment.
        _ = evicted => {
            let _ = stream.shutdown().await;
            return Err(ConnectionFailure::HandshakeSlotEvicted);
        }
    };
    drop(slot);

    // Keep shutdown until after writer drain, including when the connection
    // future is cancelled. Authentication refusals retain their existing path.
    let _tcp_shutdown = (&stream as &dyn Any)
        .downcast_ref::<tokio::net::TcpStream>()
        .map(|tcp| clone_tcp_socket(tcp).map(ShutdownTcpOnDrop))
        .transpose()
        .map_err(|err| ConnectionError::FrameIo(FrameIoError::Io(err)))?;

    let mut connection = router.begin_connection();
    let connection_id = connection.id();
    if let LocalOrigin::RegistrationChannel(spawn) = &origin {
        spawn.bind(connection_id);
    }
    router.record_caller_endpoints(connection_id, endpoints);
    use crate::control::RouteOpenerConnection;
    match &origin {
        LocalOrigin::Local => {
            router.record_local_connection(connection_id);
            router.record_route_opener(connection_id, RouteOpenerConnection::Local(opener));
        }
        LocalOrigin::Tcp => router.record_route_opener(connection_id, RouteOpenerConnection::Tcp),
        LocalOrigin::RegistrationChannel(_) => {}
    }
    if let Some(peer) = peer {
        router.record_captured_peer(connection_id, peer);
    }
    // `authenticated.role` is CLIENT-SUPPLIED and unverified -- the handshake
    // proves possession of the connection key, nothing about who is calling. So
    // this exclusion is safe ONLY while the role decides a reporting question and
    // never an authorization one: the watchdog's own loopback probe would
    // otherwise inflate the very count it exists to sanity-check.
    //
    // The consequence of it being unverified, stated so nobody has to rediscover
    // it: ANY client holding the key can claim this role and omit itself from
    // `connected_clients`. That is a gauge a caller can lie to, and it is
    // acceptable because the gauge informs an operator rather than gating
    // anything. IF A ROLE IS EVER USED TO DECIDE ADMISSION, CAPACITY, OR PRIVILEGE,
    // this stops being safe and the role must be attested rather than declared --
    // the daemon already has the mechanism for that in the spawn-nonce path used
    // for module identity.
    let _connected_client = (authenticated.role != WATCHDOG_CLIENT_ROLE)
        .then(|| auth.connected_clients.open(connection_id));
    let close_receiver = connection.take_close_receiver();
    debug!(
        connection_id = connection_id.get(),
        "subc authenticated connection opened"
    );

    let (read_half, write_half) = tokio::io::split(stream);
    // Authentication is complete before this buffer can read ahead. The connection loop
    // retains a partial frame read across completed route.open tasks; dropping the read
    // happens only when a frame finishes or the connection ends.
    let mut read_half = BufReader::new(read_half);
    let (egress, rx) = connection_egress();
    let delivery_guard = ClientDeliveryGuard(egress.clone());
    let writer = tokio::spawn(drain_writer(write_half, rx));

    let ctx = RouteCtx {
        connection_id,
        egress: egress.clone(),
    };

    let mut tasks = ConnectionTasks::default();
    let registration_expired = async {
        match &channel_spawn {
            Some(spawn) => spawn.registration_expired().await,
            None => std::future::pending().await,
        }
    };
    // Keep the large reader future off the worker stack when the outer select
    // races the connection reader against approval writer failure.
    let read_connection = Box::pin(async {
        tokio::select! {
            _ = registration_expired => Ok(ConnectionLoopExit::CloseRequested(CloseReason::new("registration_timeout", "module did not complete HELLO before its spawn deadline"))),
            _ = &mut channel_closed => Ok(ConnectionLoopExit::CloseRequested(CloseReason::new("registration_channel_closed", "the supervised launch ended"))),
            result = connection_loop(
            &mut read_half,
            Arc::clone(&router),
            ctx.clone(),
            close_receiver,
            &mut tasks,
            origin,
            ) => result,
        }
    });
    let loop_result = until_approval_write_failure(&egress, read_connection).await;

    // EOF and errors revoke an accepted or required registration before task
    // withdrawal or writer drain can await. An unused legacy channel does not
    // end its child's nonce authority. The TCP shutdown guard invalidates
    // inherited endpoint copies after queued output has had its bounded drain.
    if let Some(spawn) = &channel_spawn {
        spawn.retire_registration_channel();
    }
    drop(delivery_guard);
    #[cfg(any(test, target_os = "macos"))]
    router.close_setup_connection(connection_id);
    // Every in-flight route.open must have FINISHED before `connection` drops,
    // because that drop runs the forwarding cleanup for this id, and cleanup is
    // also where the id's closing mark is lifted. Dropping a JoinSet only
    // requests abort: a task already running on another worker keeps going
    // until its next await, and could commit a route for this connection after
    // cleanup has cleared it, with nothing left to refuse it and nothing to
    // clean it up. shutdown() aborts and then waits.
    // Include approval withdrawals and activity publishers before lifting the
    // cleanup state or sweeping this connection's subscriptions and endpoints.
    tasks.shutdown().await;

    drop(ctx);
    drop(egress);
    drop(connection);

    let close_reason = match &loop_result {
        Ok(ConnectionLoopExit::CloseRequested(reason)) => Some(reason.to_string()),
        Ok(ConnectionLoopExit::PeerClosed) | Err(_) => None,
    };
    let writer_result = finish_connection_writer(writer, connection_id.get()).await;

    let result = if let Some(reason) = close_reason.as_deref() {
        match writer_result {
            Some(Ok(Ok(()))) | None => Ok(()),
            Some(Ok(Err(writer_err))) => {
                debug!(
                    connection_id = connection_id.get(),
                    close_reason = reason,
                    writer_error = %writer_err,
                    "writer failed after requested connection close"
                );
                Ok(())
            }
            Some(Err(join_err)) => {
                warn!(
                    connection_id = connection_id.get(),
                    close_reason = reason,
                    join_error = %join_err,
                    "writer task join failed after requested connection close"
                );
                Ok(())
            }
        }
    } else {
        match (loop_result, writer_result) {
            (Err(loop_err), Some(Ok(Ok(()))) | None) => Err(loop_err),
            (Err(loop_err), Some(Ok(Err(writer_err)))) => {
                warn!(
                    connection_id = connection_id.get(),
                    writer_error = %writer_err,
                    "writer failed while closing after connection error"
                );
                Err(loop_err)
            }
            (Err(loop_err), Some(Err(join_err))) => {
                warn!(
                    connection_id = connection_id.get(),
                    join_error = %join_err,
                    "writer task join failed while closing after connection error"
                );
                Err(loop_err)
            }
            (Ok(ConnectionLoopExit::PeerClosed), Some(Ok(Ok(()))) | None) => Ok(()),
            (Ok(ConnectionLoopExit::PeerClosed), Some(Ok(Err(writer_err)))) => {
                Err(ConnectionError::FrameIo(writer_err))
            }
            (Ok(ConnectionLoopExit::PeerClosed), Some(Err(join_err))) => Err(join_err),
            (Ok(ConnectionLoopExit::CloseRequested(_)), _) => {
                unreachable!("close requests are handled before normal writer result matching")
            }
        }
    };

    match &result {
        Ok(()) => {
            if let Some(reason) = close_reason.as_deref() {
                debug!(
                    connection_id = connection_id.get(),
                    close_reason = reason,
                    "subc connection closed by request"
                );
            } else {
                debug!(
                    connection_id = connection_id.get(),
                    "subc connection closed"
                );
            }
        }
        Err(err) => debug!(
            connection_id = connection_id.get(),
            error = %err,
            "subc connection exited with error"
        ),
    }

    result.map_err(ConnectionFailure::from)
}

async fn until_approval_write_failure(
    egress: &FrameSink,
    reader: impl std::future::Future<Output = Result<ConnectionLoopExit, ConnectionError>>,
) -> Result<ConnectionLoopExit, ConnectionError> {
    let ownership = egress.control_ownership();
    tokio::select! {
        biased;
        () = ownership.approval_write_failed() => Ok(ConnectionLoopExit::CloseRequested(
            CloseReason::new("upgrade_approval_write_failed", "staged upgrade approval write did not finish"),
        )),
        result = reader => result,
    }
}

async fn finish_connection_writer(
    mut writer: JoinHandle<Result<(), FrameIoError>>,
    connection_id: u64,
) -> Option<Result<Result<(), FrameIoError>, ConnectionError>> {
    // Even after inbound EOF or an error, the peer may keep its receive side
    // open without reading. Give queued frames the same grace on every exit.
    match timeout(CLOSE_DRAIN_GRACE, &mut writer).await {
        Ok(result) => Some(result.map_err(ConnectionError::WriterTask)),
        Err(_) => {
            warn!(
                connection_id,
                grace = ?CLOSE_DRAIN_GRACE,
                "connection writer did not drain during teardown; aborting writer task"
            );
            writer.abort();
            let _ = writer.await;
            None
        }
    }
}

#[cfg(test)]
pub(crate) fn config_test_connection_loop(
    router: Arc<Router>,
) -> (
    crate::ConnectionId,
    tokio::io::DuplexStream,
    JoinHandle<Result<(), ConnectionError>>,
) {
    config_test_connection_loop_with_origin(router, LocalOrigin::Local)
}

#[cfg(test)]
pub(crate) fn config_test_module_connection_loop(
    router: Arc<Router>,
) -> (
    crate::ConnectionId,
    tokio::io::DuplexStream,
    JoinHandle<Result<(), ConnectionError>>,
) {
    config_test_connection_loop_with_origin(router, LocalOrigin::Tcp)
}

#[cfg(test)]
fn config_test_connection_loop_with_origin(
    router: Arc<Router>,
    origin: LocalOrigin,
) -> (
    crate::ConnectionId,
    tokio::io::DuplexStream,
    JoinHandle<Result<(), ConnectionError>>,
) {
    config_test_connection_loop_with_capacity(router, origin, 64 * 1024)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) fn config_test_staged_connection_loop(
    router: Arc<Router>,
    capacity: usize,
) -> (
    crate::ConnectionId,
    tokio::io::DuplexStream,
    JoinHandle<Result<(), ConnectionError>>,
) {
    config_test_connection_loop_with_capacity(router, LocalOrigin::Tcp, capacity)
}

#[cfg(test)]
fn config_test_connection_loop_with_capacity(
    router: Arc<Router>,
    origin: LocalOrigin,
    capacity: usize,
) -> (
    crate::ConnectionId,
    tokio::io::DuplexStream,
    JoinHandle<Result<(), ConnectionError>>,
) {
    let mut connection = router.begin_connection();
    let id = connection.id();
    let close = connection.take_close_receiver();
    router.record_local_connection(id);
    let (client, server) = tokio::io::duplex(capacity);
    let (mut read, write) = tokio::io::split(server);
    let (sender, outgoing) = tokio::sync::mpsc::channel::<crate::router::OutboundFrame>(8);
    let ctx = RouteCtx {
        connection_id: id,
        egress: crate::FrameSink::new(sender),
    };
    let writer = tokio::spawn(drain_writer(write, outgoing));
    let task = tokio::spawn(async move {
        let mut tasks = ConnectionTasks::default();
        let result = until_approval_write_failure(
            &ctx.egress,
            connection_loop(&mut read, router, ctx.clone(), close, &mut tasks, origin),
        )
        .await;
        tasks.shutdown().await;
        drop(ctx);
        drop(connection);
        writer.abort();
        let _ = writer.await;
        result.map(|_| ())
    });
    (id, client, task)
}

async fn connection_loop<R>(
    read_half: &mut R,
    router: Arc<Router>,
    ctx: RouteCtx,
    mut close_receiver: ConnectionCloseReceiver,
    tasks: &mut ConnectionTasks,
    origin: LocalOrigin,
) -> Result<ConnectionLoopExit, ConnectionError>
where
    R: AsyncRead + Unpin,
{
    #[cfg(test)]
    let mut refusal_before_send = tasks.refusal_before_send.take();
    let ConnectionTasks {
        routes: route_open_tasks,
        privileged: privileged_tasks,
        activity: activity_tasks,
        project_work,
        ..
    } = tasks;
    let forwarding = router.forwarding();
    let ownership = ctx.egress.control_ownership();
    let _staged_reader = ownership.reader_lifetime();
    let mut upgrade_admission = forwarding.upgrade_admission.subscribe();
    let (phase, _live_reader) = forwarding.start_upgrade_reader(ctx.connection_id);
    close_receiver.initialize_phase(phase);
    let mut cancels = HashMap::<u64, Weak<watch::Sender<bool>>>::new();
    // The settings plans of this connection are made one at a time, and an apply
    // that follows one waits until that plan is finished.
    let settings_turn = Arc::new(tokio::sync::Mutex::new(()));
    loop {
        while let Some(result) = activity_tasks.try_join_next() {
            finish_route_open_task(result)?;
        }
        while let Some(result) = privileged_tasks.try_join_next() {
            finish_route_open_task(result)?;
        }
        while let Some(result) = route_open_tasks.try_join_next() {
            finish_route_open_task(result)?;
        }

        // Keep the same read future when a task completes: read_frame owns
        // partial header/body buffers that would be lost if that future were dropped.
        let read = read_frame(&mut *read_half);
        tokio::pin!(read);
        close_receiver.acknowledge_reader();
        let frame = loop {
            let can_read = !close_receiver.phase().clients_frozen();
            tokio::select! {
                biased;
                signal = close_receiver.next_signal() => {
                    match signal {
                        Ok(None) => {
                            if close_receiver.phase().fenced() {
                                ownership.revoke();
                            }
                            close_receiver.acknowledge_reader();
                        }
                        Ok(Some(reason)) => return Ok(ConnectionLoopExit::CloseRequested(reason)),
                        Err(error) => return Ok(ConnectionLoopExit::CloseRequested(close_reason(Err(error)))),
                    }
                }
                _ = wait_for_upgrade_listener_pause(&mut upgrade_admission), if matches!(&origin, LocalOrigin::RegistrationChannel(spawn) if !spawn.registered()) => {
                    return Ok(ConnectionLoopExit::PeerClosed);
                }
                result = route_open_tasks.join_next(), if !route_open_tasks.is_empty() => {
                    finish_route_open_task(
                        result.expect("a non-empty route.open JoinSet has a next task")
                    )?;
                }
                result = activity_tasks.join_next(), if !activity_tasks.is_empty() => {
                    finish_route_open_task(result.expect("non-empty activity task set"))?;
                }
                result = privileged_tasks.join_next(), if !privileged_tasks.is_empty() => {
                    finish_route_open_task(result.expect("non-empty privileged task set"))?;
                }
                result = project_work.worker.join_next(), if !project_work.worker.is_empty() => {
                    finish_route_open_task(result.expect("non-empty project worker task set"))?;
                }
                result = project_work.edit_notes.join_next(), if !project_work.edit_notes.is_empty() => {
                    finish_route_open_task(result.expect("non-empty edit note task set"))?;
                }
                result = &mut read, if can_read => {
                    break match result.map_err(ConnectionError::FrameIo)? {
                        Some(frame) => frame,
                        None => return Ok(ConnectionLoopExit::PeerClosed),
                    };
                }
            }
        };

        let control_dispatch = ControlDispatch::of(&frame);
        let commit = (control_dispatch == ControlDispatch::CommitUpgrade)
            .then(|| ownership.take_commit(frame.header.corr));
        // A close notification can lose an unbiased select to buffered input.
        // Terminal ingress fences both inline handling and every offload below.
        if ctx.egress.ingress_terminal() {
            return Ok(ConnectionLoopExit::PeerClosed);
        }
        let first = ctx.egress.first_ingress_frame();
        let hello = frame.header.ty == subc_protocol::FrameType::Hello;
        if hello && upgrade_admission.borrow().listeners_paused() {
            return Ok(ConnectionLoopExit::PeerClosed);
        }
        if hello && frame.header.channel == 0 && project_work.registration_ended() {
            // A transport can register again after its previous session ended.
            project_work.shutdown().await;
        }
        if frame.header.channel == 0 && frame.header.ty == subc_protocol::FrameType::Goodbye {
            ownership.revoke();
            project_work.shutdown().await;
            activity_tasks.shutdown().await;
        }
        if let Some((code, message)) = hello_transport_refusal(&origin, &frame) {
            ctx.egress.terminate_ingress();
            let refusal = crate::control::control_error_frame(&frame, code, message)
                .map_err(ConnectionError::Router)?;
            // The connection ends as soon as the refusal is sent, so the bytes
            // must reach the socket first: a client that has not yet read its
            // reply would otherwise see only the end of the stream.
            let send_result = tokio::select! {
                close = &mut close_receiver => {
                    return Ok(ConnectionLoopExit::CloseRequested(close_reason(close)));
                }
                result = router.observe_connection_wait(&ctx, "reply_egress", send_refusal(&ctx.egress, refusal)) => result,
            };
            send_result.map_err(ConnectionError::Router)?;
            return Ok(ConnectionLoopExit::PeerClosed);
        }

        if let LocalOrigin::RegistrationChannel(spawn) = &origin {
            let hello = frame.header.ty == subc_protocol::FrameType::Hello;
            if (!spawn.registered() && !hello) || (spawn.registered() && hello) {
                ctx.egress.terminate_ingress();
                spawn.retire_registration_channel();
                return Ok(ConnectionLoopExit::PeerClosed);
            }
        }

        if frame.header.channel == 0 && frame.header.ty == subc_protocol::FrameType::Cancel {
            if ownership.cancel(frame.header.corr) {
                continue;
            }
            if let Some(cancel) = cancels
                .remove(&frame.header.corr)
                .and_then(|entry| entry.upgrade())
            {
                cancel.send_replace(true);
                continue;
            }
        }
        let staged_refusal = if let Some(commit) = commit {
            if let Some(reply) = router
                .commit_staged_upgrade(&ctx, frame, commit)
                .map_err(ConnectionError::Router)?
            {
                if let Some(exit) =
                    send_control_ingress_reply(&router, &ctx, &mut close_receiver, reply).await?
                {
                    return Ok(exit);
                }
            }
            continue;
        } else if control_dispatch == ControlDispatch::PrepareUpgrade {
            match ownership.start_prepare(frame.header.corr) {
                Ok(task) => {
                    let (router, ctx) = (router.clone(), ctx.clone());
                    privileged_tasks.spawn(async move {
                        router.prepare_staged_upgrade(ctx, frame, task).await
                    });
                    continue;
                }
                Err(error) => Err(error),
            }
        } else {
            ownership.start_ordinary(&frame)
        };
        let work = match staged_refusal {
            Ok(work) => work,
            Err(error) => {
                let reply = crate::control::control_error_body_frame(&frame, error)
                    .map_err(ConnectionError::Router)?;
                if let Some(exit) =
                    send_control_ingress_reply(&router, &ctx, &mut close_receiver, reply).await?
                {
                    return Ok(exit);
                }
                continue;
            }
        };
        if matches!(
            control_dispatch,
            ControlDispatch::AppConfirm | ControlDispatch::ConfigPlan
        ) {
            cancels.retain(|_, entry| entry.strong_count() != 0);
            // A plan can wait 30 seconds for a module's review of the new
            // settings. The connection's other frames must not wait behind it.
            let turn = if control_dispatch == ControlDispatch::ConfigPlan {
                if cancels.len() >= MAX_PENDING_CONFIG_PLANS_PER_CONNECTION {
                    let refusal = crate::control::control_error_frame(
                        &frame,
                        "config_busy",
                        "Too many settings requests are waiting. Try again when one has finished.",
                    )
                    .map_err(ConnectionError::Router)?;
                    if let Some(exit) =
                        send_control_ingress_reply(&router, &ctx, &mut close_receiver, refusal)
                            .await?
                    {
                        return Ok(exit);
                    }
                    continue;
                }
                Some(Arc::clone(&settings_turn))
            } else {
                None
            };
            // Reserve before spawning: CANCEL can arrive before caller lookup
            // finishes, the request enters the presence queue or a plan's turn
            // comes.
            let entry = cancels.entry(frame.header.corr).or_default();
            let cancel = entry.upgrade().unwrap_or_else(|| {
                let cancel = Arc::new(watch::Sender::new(false));
                *entry = Arc::downgrade(&cancel);
                cancel
            });
            let task_router = Arc::clone(&router);
            let task_ctx = ctx.clone();
            let started = Instant::now();
            privileged_tasks.spawn(async move {
                let _work = work;
                let mut cancelled = cancel.subscribe();
                tokio::select! {
                    biased;
                    _ = cancelled.wait_for(|requested| *requested) => Ok(()),
                    result = async {
                        let _turn = match &turn {
                            Some(turn) => Some(turn.lock().await),
                            None => None,
                        };
                        route_open_tail(&task_router, task_ctx, frame, started, first).await
                    } => result,
                }
            });
            continue;
        }
        if control_dispatch == ControlDispatch::Activity {
            // Bound outstanding activity tasks as well as the disk queue,
            // so the reader never waits for either capacity when the disk stalls.
            if activity_tasks.len() >= 128 {
                let response = crate::control::control_error_frame(
                    &frame,
                    subc_control::ACTIVITY_UNAVAILABLE,
                    "activity queue full",
                )
                .map_err(ConnectionError::Router)?;
                let send_result = tokio::select! {
                    close = &mut close_receiver => {
                        return Ok(ConnectionLoopExit::CloseRequested(close_reason(close)));
                    }
                    result = router.observe_connection_wait(&ctx, "reply_egress", ctx.egress.send(response)) => result,
                };
                send_result.map_err(ConnectionError::Router)?;
            } else {
                // Reserved before the hand-off, so a CANCEL the reader handles
                // next finds this subscription even before it is installed.
                let reservation = router.reserve_activity_subscription(&ctx, &frame);
                let task_router = Arc::clone(&router);
                let task_ctx = ctx.clone();
                activity_tasks.spawn(async move {
                    let _work = work;
                    let _reservation = reservation;
                    route_open_tail(&task_router, task_ctx, frame, Instant::now(), first).await
                });
            }
            continue;
        }

        if let Some(target_module_id) = (control_dispatch == ControlDispatch::RouteOpen)
            .then(|| router.route_open_target(&frame))
            .flatten()
        {
            // A task can finish while the reader is waiting for the next frame.
            // Reap it before checking admission so completed work never occupies
            // one of the deliberately scarce connection slots.
            while let Some(result) = route_open_tasks.try_join_next() {
                finish_route_open_task(result)?;
            }

            if route_open_tasks.len() >= MAX_PENDING_ROUTE_OPENS_PER_CONNECTION {
                // Never wait for capacity here: doing so would recreate the same
                // reader head-of-line stall with a smaller constant.
                let refusal = router
                    .route_open_capacity_refusal(
                        &ctx,
                        &frame,
                        &target_module_id,
                        route_open_tasks.len(),
                        MAX_PENDING_ROUTE_OPENS_PER_CONNECTION,
                    )
                    .map_err(ConnectionError::Router)?;
                let send_result = tokio::select! {
                    close = &mut close_receiver => {
                        return Ok(ConnectionLoopExit::CloseRequested(close_reason(close)));
                    }
                    result = router.observe_connection_wait(&ctx, "reply_egress", ctx.egress.send(refusal)) => result,
                };
                send_result.map_err(ConnectionError::Router)?;
                continue;
            }

            let task_router = router.clone().track_cutover_task();
            let task_ctx = ctx.clone();
            // Start slow-dispatch timing before spawn so it covers the task's
            // full scheduler and handler lifetime, as inline timing did.
            let dispatch_started_at = Instant::now();
            route_open_tasks.spawn(async move {
                let _work = work;
                route_open_tail(
                    task_router.owner(),
                    task_ctx,
                    frame,
                    dispatch_started_at,
                    first,
                )
                .await
            });
            continue;
        }

        if router.defers_config_approval(&frame) || router.defers_privileged_control(&ctx, &frame) {
            let reservation = match router.reserve_config_approval(&ctx, &frame) {
                Ok(reservation) => reservation,
                Err(error) => {
                    ctx.egress
                        .send(
                            crate::control::control_error_body_frame(
                                &frame,
                                subc_protocol::ErrorBody {
                                    code: error.code,
                                    message: error.detail,
                                    detail: None,
                                },
                            )
                            .map_err(ConnectionError::Router)?,
                        )
                        .await
                        .map_err(ConnectionError::Router)?;
                    continue;
                }
            };
            // Configuration prompts for the specific plan, not the generic
            // privileged operation. Only task lifetime/reader scheduling is shared.
            let task_router = Arc::clone(&router);
            let task_ctx = ctx.clone();
            let started = Instant::now();
            let turn = reservation
                .as_ref()
                .map(|reservation| (Arc::clone(&settings_turn), reservation.request.clone()));
            privileged_tasks.spawn(async move {
                let _work = work;
                // The future owns cleanup even if it is dropped before its
                // first poll or authorization refuses before approval begins.
                let _reservation = reservation;
                if let Some((turn, request)) = turn {
                    // Which plan an app has received is recorded just after it
                    // was sent. An apply that comes at once must find that.
                    drop(turn.lock().await);
                    // A CANCEL can come while the apply waits. Changes that need
                    // no approval would be made without another look at it.
                    if let Err(error) = request.ensure_live() {
                        let refusal = crate::control::control_error_body_frame(
                            &frame,
                            subc_protocol::ErrorBody::new(error.code, error.detail),
                        )?;
                        return task_ctx.egress.send(refusal).await;
                    }
                }
                route_open_tail(&task_router, task_ctx, frame, started, first).await
            });
            continue;
        }

        // Other frames still route serially, including config admission. Only
        // its live project registry work can enter the FIFO.
        let route_result = tokio::select! {
            biased;
            _ = wait_for_upgrade_listener_pause(&mut upgrade_admission), if hello => {
                return Ok(ConnectionLoopExit::PeerClosed);
            }
            close = &mut close_receiver => {
                return Ok(ConnectionLoopExit::CloseRequested(close_reason(close)));
            }
            result = router.route_with_project_work(&ctx, frame, None, first, Some(project_work)) => result,
        };

        if let Err(err) = route_result {
            if let Some(reply) = router.prepare_routed_error(&err) {
                #[cfg(test)]
                if let Some((built, release)) = refusal_before_send.take() {
                    let _ = built.send(());
                    let _ = release.await;
                }
                warn!(
                    connection_id = ctx.connection_id.get(),
                    error = %err,
                    "routing failure recovered with ERROR frame"
                );
                let send_result = tokio::select! {
                    biased;
                    close = &mut close_receiver => {
                        return Ok(ConnectionLoopExit::CloseRequested(close_reason(close)));
                    }
                    result = router.observe_connection_wait(&ctx, "reply_egress", reply.send(&ctx.egress)) => result,
                };
                send_result.map_err(ConnectionError::Router)?;
            } else {
                debug!(
                    connection_id = ctx.connection_id.get(),
                    error = %err,
                    "fatal routing failure"
                );
                return Err(ConnectionError::Router(err));
            }
        }
    }
}

async fn accept_when_unpaused<F, T>(
    admission: &mut tokio::sync::watch::Receiver<crate::control::upgrade_in_place::Admission>,
    mut accept: impl FnMut() -> F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    loop {
        let _ = admission.wait_for(|phase| !phase.listeners_paused()).await;
        tokio::select! {
            biased;
            _ = wait_for_upgrade_listener_pause(admission) => {},
            accepted = accept() => {
                // If accept raced the pause, keep the socket unopened at the
                // protocol layer until unwind. Exec closes it like the backlog.
                let _ = admission.wait_for(|phase| !phase.listeners_paused()).await;
                return accepted;
            }
        }
    }
}

async fn wait_for_upgrade_listener_pause(
    admission: &mut tokio::sync::watch::Receiver<crate::control::upgrade_in_place::Admission>,
) {
    let _ = admission.wait_for(|phase| phase.listeners_paused()).await;
}

fn hello_transport_refusal(
    origin: &LocalOrigin,
    frame: &crate::Frame,
) -> Option<(&'static str, &'static str)> {
    use crate::supervise::resume_hello;
    if frame.header.ty != subc_protocol::FrameType::Hello {
        return None;
    }
    let local = matches!(origin, LocalOrigin::Local);
    let value = serde_json::from_slice::<serde_json::Value>(&frame.body).ok();
    if let Some(value) = value
        .as_ref()
        .filter(|value| resume_hello::has_resume_token(value))
    {
        if !local
            || !cfg!(any(target_os = "macos", target_os = "linux"))
            || frame.header.channel != 0
            || resume_hello::parse_resume_hash(value).is_none()
        {
            return Some((resume_hello::REFUSED, resume_hello::REFUSAL_MESSAGE));
        }
    } else if local {
        return Some((
            crate::local_listener::LOCAL_ENDPOINT_CLIENTS_ONLY,
            "the local endpoint serves clients only; modules register over TCP",
        ));
    }
    None
}

/// Send a refusal before ending the connection. Unix waits for a writer flush;
/// other platforms retain their existing queue-only refusal policy.
async fn send_refusal(sink: &FrameSink, frame: crate::Frame) -> Result<(), RouterError> {
    #[cfg(unix)]
    {
        sink.send_flushed(frame).await
    }
    #[cfg(not(unix))]
    {
        sink.send(frame).await
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlDispatch {
    Activity,
    AppConfirm,
    PrepareUpgrade,
    CommitUpgrade,
    ConfigPlan,
    RouteOpen,
    Other,
}

impl ControlDispatch {
    fn of(frame: &crate::Frame) -> Self {
        if frame.header.channel != 0 || frame.header.ty != subc_protocol::FrameType::Request {
            return Self::Other;
        }
        serde_json::from_slice(&frame.body).unwrap_or(Self::Other)
    }

    fn for_op(op: &str) -> Self {
        match op {
            subc_control::ops::ACTIVITY_RECORD
            | subc_control::ops::ACTIVITY_QUERY
            | subc_control::ops::ACTIVITY_SUBSCRIBE => Self::Activity,
            subc_control::ops::APP_CONFIRM => Self::AppConfirm,
            subc_control::ops::DAEMON_PREPARE_UPGRADE => Self::PrepareUpgrade,
            subc_control::ops::DAEMON_COMMIT_UPGRADE => Self::CommitUpgrade,
            subc_control::ops::ROUTE_OPEN => Self::RouteOpen,
            op if crate::control::is_config_plan_op(op) => Self::ConfigPlan,
            _ => Self::Other,
        }
    }
}

impl<'de> serde::Deserialize<'de> for ControlDispatch {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(field_identifier, rename_all = "lowercase")]
        enum Field {
            Op,
            #[serde(other)]
            Other,
        }
        struct Probe;
        impl<'de> serde::de::Visitor<'de> for Probe {
            type Value = ControlDispatch;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a control request object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut dispatch = None;
                while let Some(key) = map.next_key::<Field>()? {
                    match key {
                        Field::Op => {
                            let raw = map.next_value::<&serde_json::value::RawValue>()?;
                            let next = serde_json::from_str::<&str>(raw.get())
                                .map(ControlDispatch::for_op)
                                .or_else(|_| {
                                    serde_json::from_str::<String>(raw.get())
                                        .map(|op| ControlDispatch::for_op(&op))
                                })
                                .unwrap_or(ControlDispatch::Other);
                            // A duplicate op is rejected by typed decoding, but
                            // cannot conceal an identifiable commit from ingress.
                            dispatch = Some(match (dispatch, next) {
                                (Some(ControlDispatch::CommitUpgrade), _)
                                | (_, ControlDispatch::CommitUpgrade) => {
                                    ControlDispatch::CommitUpgrade
                                }
                                (Some(ControlDispatch::PrepareUpgrade), _)
                                | (_, ControlDispatch::PrepareUpgrade) => {
                                    ControlDispatch::PrepareUpgrade
                                }
                                (None, next) => next,
                                (Some(_), _) => ControlDispatch::Other,
                            });
                        }
                        Field::Other => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(dispatch.unwrap_or(ControlDispatch::Other))
            }
        }
        deserializer.deserialize_map(Probe)
    }
}

async fn send_control_ingress_reply(
    router: &Router,
    ctx: &RouteCtx,
    close: &mut ConnectionCloseReceiver,
    reply: crate::Frame,
) -> Result<Option<ConnectionLoopExit>, ConnectionError> {
    tokio::select! {
        biased;
        close = close => Ok(Some(ConnectionLoopExit::CloseRequested(close_reason(close)))),
        result = router.observe_connection_wait(ctx, "reply_egress", ctx.egress.send(reply)) => {
            result.map(|()| None).map_err(ConnectionError::Router)
        }
    }
}

async fn route_open_tail(
    router: &Router,
    ctx: RouteCtx,
    frame: crate::Frame,
    dispatch_started_at: Instant,
    first: bool,
) -> Result<(), RouterError> {
    match router
        .route_with_project_work(&ctx, frame, Some(dispatch_started_at), first, None)
        .await
    {
        Ok(()) => Ok(()),
        Err(err) => {
            let Some(reply) = router.prepare_routed_error(&err) else {
                return Err(err);
            };
            warn!(
                connection_id = ctx.connection_id.get(),
                error = %err,
                "routing failure recovered with ERROR frame"
            );
            router
                .observe_connection_wait(&ctx, "reply_egress", reply.send(&ctx.egress))
                .await
        }
    }
}

fn finish_route_open_task(
    result: Result<Result<(), RouterError>, tokio::task::JoinError>,
) -> Result<(), ConnectionError> {
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(ConnectionError::Router(err)),
        Err(err) => Err(ConnectionError::Router(RouterError::backend(
            0,
            0,
            format!("route.open task failed: {err}"),
        ))),
    }
}

fn close_reason(
    result: Result<CloseReason, tokio::sync::oneshot::error::RecvError>,
) -> CloseReason {
    result.unwrap_or_else(|_| {
        CloseReason::new(
            "close_registry_dropped",
            "connection close registration was dropped without a reason",
        )
    })
}

/// The outbound queue for one daemon connection: a sink bounded by
/// [`CONNECTION_EGRESS_BYTE_BUDGET`] and [`CONNECTION_EGRESS_FRAME_CAP`], and
/// the receiver its writer drains.
pub(crate) fn connection_egress() -> (FrameSink, mpsc::Receiver<crate::router::OutboundFrame>) {
    let (tx, rx) = mpsc::channel::<crate::router::OutboundFrame>(CONNECTION_EGRESS_FRAME_CAP);
    (
        FrameSink::with_byte_budget(tx, CONNECTION_EGRESS_BYTE_BUDGET),
        rx,
    )
}

pub(crate) async fn drain_writer<W>(
    write_half: W,
    mut rx: mpsc::Receiver<crate::router::OutboundFrame>,
) -> Result<(), FrameIoError>
where
    W: AsyncWrite + Unpin,
{
    let mut writer = BufWriter::new(write_half);
    while let Some(outbound) = rx.recv().await {
        write_outbound(&mut writer, outbound).await?;
        while let Ok(outbound) = rx.try_recv() {
            write_outbound(&mut writer, outbound).await?;
        }
        writer.flush().await.map_err(FrameIoError::Io)?;
    }
    writer.flush().await.map_err(FrameIoError::Io)?;
    Ok(())
}

/// Reply-path half of slow-control diagnosis: a channel-0 reply that sat in
/// the writer queue past the threshold is reported with its queue residency
/// and its own write duration separated, because "writer task not scheduled"
/// and "socket write blocked" are different defects and the sum hides which.
/// Data-plane frames are exempt: their latency is the client's own flow
/// control, and logging them would drown the control signal in bulk traffic.
async fn write_outbound<W>(
    writer: &mut BufWriter<W>,
    outbound: crate::router::OutboundFrame,
) -> Result<(), FrameIoError>
where
    W: AsyncWrite + Unpin,
{
    const SLOW_REPLY_QUEUE: Duration = Duration::from_millis(1000);
    let queued = outbound.enqueued_at.elapsed();
    // Held until this frame has been written, then dropped at the end of this
    // function, which gives its bytes back to the connection's egress budget.
    let charge = outbound.charge;
    if let Some(charge) = &charge {
        charge.taken_by_writer();
    }
    #[cfg(any(test, target_os = "macos"))]
    if let Some(turn) = outbound.writer_turn {
        return turn.write(writer).await;
    }
    let frame = outbound.frame;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(approval) = outbound.staged_approval {
        if approval.write(writer, &frame).await? {
            if let Some(flushed) = outbound.flushed {
                let _ = flushed.send(());
            }
        }
        return Ok(());
    }
    #[cfg(all(
        feature = "test-support",
        any(target_os = "linux", target_os = "macos")
    ))]
    if let Some(gate) = outbound.fixture_flush_gate {
        crate::control::upgrade_in_place::wait_at_gate(&gate, 3)
            .await
            .map_err(FrameIoError::Io)?;
    }
    if frame.header.channel == 0
        && !outbound.suppress_write_diagnostic
        && queued >= SLOW_REPLY_QUEUE
    {
        let write_started = std::time::Instant::now();
        let result = write_frame(writer, &frame).await;
        tracing::warn!(
            corr = frame.header.corr,
            queued_ms = queued.as_millis() as u64,
            write_ms = write_started.elapsed().as_millis() as u64,
            "slow control reply write"
        );
        result?;
    } else {
        write_frame(writer, &frame).await?;
    }
    if let Some(flushed) = outbound.flushed {
        // Upgrade GOODBYE reserves every queue slot before entering this FIFO.
        // An earlier sender with a slot either queued before it or did not
        // send. Flushing GOODBYE therefore flushes all earlier writes too.
        writer.flush().await.map_err(FrameIoError::Io)?;
        let _ = flushed.send(());
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn shutdown_notice_ack_waits_for_socket_flush() {
    let (socket, mut peer) = tokio::io::duplex(1);
    let (tx, rx) = mpsc::channel(1);
    let sink = FrameSink::new(tx);
    let writer = tokio::spawn(drain_writer(socket, rx));
    let frame = crate::Frame::build(
        subc_protocol::FrameType::Push,
        subc_protocol::Flags::new(false, subc_protocol::Priority::Interactive, false),
        0,
        0,
        0,
        b"notice".to_vec(),
    )
    .unwrap();
    let send = sink.send_flushed(frame);
    tokio::pin!(send);
    assert!(
        timeout(Duration::from_millis(20), &mut send).await.is_err(),
        "queueing bytes is not a socket flush acknowledgement"
    );
    let (sent, received) = timeout(Duration::from_secs(1), async {
        tokio::join!(&mut send, read_frame(&mut peer))
    })
    .await
    .unwrap();
    sent.unwrap();
    assert_eq!(received.unwrap().unwrap().body, b"notice");
    writer.abort();
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[tokio::test]
async fn close_requested_reader_stays_counted_while_its_request_is_parked() {
    closing_reader_accounts_for_dropped_request(false).await;
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[tokio::test]
async fn closing_reader_accounts_for_a_refusal_built_before_close() {
    closing_reader_accounts_for_dropped_request(true).await;
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
async fn closing_reader_accounts_for_dropped_request(already_built_refusal: bool) {
    use crate::{
        forwarding::{DataRoute, DataRouteState, RouteBindRelayOutcome},
        ConnectionId,
    };
    use subc_protocol::{
        manifest::Concurrency, Flags, Frame, FrameType, Priority, PROTOCOL_VERSION,
    };

    let router = Arc::new(Router::default());
    let forwarding = router.forwarding();
    let mut connection = router.begin_connection();
    let (reader_sink, mut reader_replies) = connection_egress();
    let ctx = RouteCtx {
        connection_id: connection.id(),
        egress: reader_sink,
    };
    let (module_tx, mut module_rx) = mpsc::channel(1);
    let sink = FrameSink::new(module_tx);
    let module = ConnectionId::new(15_000);
    forwarding
        .register_module_connection(
            module,
            "blocked-module".into(),
            PROTOCOL_VERSION,
            Concurrency::ModuleManaged,
            sink.clone(),
        )
        .unwrap();
    let (client_sink, mut client_rx) = connection_egress();
    let route = forwarding
        .begin_route_bind_relay_for_test(ctx.connection_id, client_sink, 80, "blocked-module")
        .unwrap();
    forwarding
        .complete_pending_relay(module, route.corr, RouteBindRelayOutcome::Accepted)
        .unwrap();
    assert_eq!(client_rx.try_recv().unwrap().header.corr, 80);
    let flags = Flags::new(false, Priority::Passive, false);
    sink.try_send(Frame::build(FrameType::Push, flags, 0, 0, 81, vec![]).unwrap())
        .unwrap();
    let (mut peer, mut reader) = tokio::io::duplex(4096);
    let request = Frame::build(
        FrameType::Request,
        flags,
        route.client_channel,
        route.client_epoch,
        82,
        vec![],
    )
    .unwrap();
    crate::write_frame(&mut peer, &request).await.unwrap();

    let mut tasks = ConnectionTasks::default();
    let refusal_pause = already_built_refusal.then(|| {
        let (built, seen) = tokio::sync::oneshot::channel();
        let (resume, wait) = tokio::sync::oneshot::channel();
        tasks.refusal_before_send = Some((built, wait));
        (seen, resume)
    });
    let loop_future = connection_loop(
        &mut reader,
        router,
        ctx.clone(),
        connection.take_close_receiver(),
        &mut tasks,
        LocalOrigin::Tcp,
    );
    tokio::pin!(loop_future);
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(loop_future.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let DataRoute::Client(DataRouteState::Bound(binding)) = forwarding
        .lookup_data_route(ctx.connection_id, route.client_channel, route.client_epoch)
        .unwrap()
    else {
        panic!("expected bound route");
    };
    assert_eq!(
        binding.flow.in_flight(),
        1,
        "the reader decoded the request and took credit before blocking on the writer"
    );

    forwarding.upgrade_refusals.begin();
    let resume = if let Some((mut seen, resume)) = refusal_pause {
        forwarding.set_upgrade_admission(crate::control::upgrade_in_place::Admission::Fenced);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(loop_future.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        seen.try_recv()
            .expect("the reader already built its upgrade refusal");
        Some(resume)
    } else {
        None
    };
    assert!(forwarding.request_connection_close(
        ctx.connection_id,
        CloseReason::new("test_close", "reader is still dispatching")
    ));
    // Do not poll the reader again until the freeze has counted it.
    let readers = forwarding.freeze_upgrade_readers();
    let remaining = readers.subscribe();
    assert_eq!(
        *remaining.borrow(),
        1,
        "requesting close does not acknowledge the reader's current frame"
    );
    if let Some(resume) = resume {
        resume.send(()).unwrap();
    }
    assert!(matches!(
        loop_future.await.unwrap(),
        ConnectionLoopExit::CloseRequested(_)
    ));
    assert_eq!(
        *remaining.borrow(),
        0,
        "the reader has returned and no longer owns its frame"
    );
    assert_eq!(module_rx.try_recv().unwrap().header.corr, 81);
    assert!(module_rx.try_recv().is_err());
    assert!(reader_replies.try_recv().is_err());
    let tracked = usize::from(already_built_refusal);
    assert_eq!(
        forwarding.upgrade_refusals.receipt_for_test(&readers).await,
        (tracked, tracked, true),
        "only a daemon fence refusal already built before the close is counted"
    );
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn activity_and_other_control_ops_skip_the_typed_route_open_probe() {
    use subc_protocol::{Flags, Frame, FrameType, Priority};
    let router = Arc::new(Router::default());
    let (_id, mut client, server) = config_test_connection_loop(router.clone());
    let request = |corr, body: serde_json::Value| {
        Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap()
    };
    for (i, op) in [
        "activity.query",
        "activity.record",
        "activity.subscribe",
        "server.describe",
    ]
    .into_iter()
    .enumerate()
    {
        let corr = 100 + i as u64;
        crate::write_frame(&mut client, &request(corr, serde_json::json!({"op":op})))
            .await
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(2), read_frame(&mut client))
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .header
                .corr,
            corr
        );
        assert_eq!(
            router.route_open_probes_for_test(),
            0,
            "{op} must not reach the typed route.open probe"
        );
    }
    crate::write_frame(
        &mut client,
        &request(
            200,
            serde_json::json!({
                "op":"route.open",
                "target":subc_protocol::RouteTarget::ToolProvider { module_id: "no-module".into() },
                "identity":subc_protocol::BindIdentity::new("probe-fixture", "route"),
            }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), read_frame(&mut client))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .header
            .corr,
        200
    );
    assert_eq!(router.route_open_probes_for_test(), 1);
    drop(client);
    server.await.unwrap().unwrap();
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[tokio::test]
async fn relayed_health_error_with_upgrade_body_does_not_enter_refusal_accounting() {
    use crate::{ConnectionId, ControlHandler, ForwardingTable, Registry};
    use subc_protocol::{
        manifest::{Concurrency, ModuleManifest},
        ErrorBody, Flags, Frame, FrameType, Priority, PROTOCOL_VERSION,
    };
    let registry = Arc::new(Registry::default());
    let forwarding = Arc::new(ForwardingTable::default());
    let router = Arc::new(Router::with_control_handler(Arc::new(
        ControlHandler::with_forwarding(registry.clone(), forwarding.clone()),
    )));
    let module_id = "receipt-probe";
    let module_connection = ConnectionId::new(400);
    let (module_sink, mut module_reader) = connection_egress();
    registry
        .register_with_control_ops(
            ModuleManifest::builder(module_id, "1.0.0").build(),
            PROTOCOL_VERSION,
            module_connection,
            vec!["health.check".into()],
        )
        .unwrap();
    forwarding
        .register_module_connection(
            module_connection,
            module_id.into(),
            PROTOCOL_VERSION,
            Concurrency::ModuleManaged,
            module_sink.clone(),
        )
        .unwrap();
    let (client_sink, mut replies) = connection_egress();
    let flags = Flags::new(false, Priority::Passive, false);
    let make = |ty, corr, body| Frame::build(ty, flags, 0, 0, corr, body).unwrap();
    let health = make(
        FrameType::Request,
        501,
        serde_json::to_vec(
            &serde_json::json!({"op":"supervisor.health_probe","module_id":module_id}),
        )
        .unwrap(),
    );
    let active = tokio::spawn({
        let router = router.clone();
        async move {
            router
                .route_for_connection(
                    &RouteCtx {
                        connection_id: ConnectionId::new(401),
                        egress: client_sink,
                    },
                    health,
                )
                .await
        }
    });
    let probe = timeout(Duration::from_secs(2), module_reader.recv())
        .await
        .unwrap()
        .unwrap();
    forwarding.upgrade_refusals.begin();
    forwarding.set_upgrade_admission(crate::control::upgrade_in_place::Admission::Fenced);
    let error = ErrorBody::module_reloading_for_daemon_upgrade("module-authored error");
    router
        .route_for_connection(
            &RouteCtx {
                connection_id: module_connection,
                egress: module_sink,
            },
            make(
                FrameType::Error,
                probe.header.corr,
                serde_json::to_vec(&error).unwrap(),
            ),
        )
        .await
        .unwrap();
    active.await.unwrap().unwrap();
    let reply = replies.try_recv().unwrap();
    assert_eq!(reply.header.corr, 501);
    assert_eq!(
        serde_json::from_slice::<ErrorBody>(&reply.body).unwrap(),
        error
    );
    assert!(
        reply.flushed.is_none(),
        "a module-authored error is not a tracked fence refusal"
    );
    assert_eq!(
        forwarding
            .upgrade_refusals
            .receipt_for_test(&Default::default())
            .await,
        (0, 0, true)
    );
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[tokio::test]
async fn upgrade_fence_refuses_health_and_flushes_queued_request_before_goodbye() {
    use crate::control::upgrade_in_place::Admission;
    use crate::{ControlHandler, ForwardingTable, Registry};
    use subc_protocol::{Flags, Frame, FrameType, Priority};

    let (socket, mut peer) = tokio::io::duplex(1);
    let (sink, queued) = connection_egress();
    let writer = tokio::spawn(drain_writer(socket, queued));
    let frame = |ty, channel, corr, body| {
        Frame::build(
            ty,
            Flags::new(false, Priority::Passive, false),
            channel,
            0,
            corr,
            body,
        )
        .unwrap()
    };
    sink.try_send(frame(FrameType::Request, 1, 33, b"request".to_vec()))
        .unwrap();

    let forwarding = Arc::new(ForwardingTable::default());
    forwarding.set_upgrade_admission(Admission::Fenced);
    let control = ControlHandler::with_forwarding(Arc::new(Registry::default()), forwarding);
    let (egress, _replies) = connection_egress();
    let probe = frame(
        FrameType::Request,
        0,
        44,
        serde_json::to_vec(
            &serde_json::json!({"op":"supervisor.health_probe", "module_id":"module"}),
        )
        .unwrap(),
    );
    let replies = control
        .handle_control_frame_timed(
            &RouteCtx {
                connection_id: crate::ConnectionId::new(15),
                egress,
            },
            probe,
            None,
        )
        .await
        .unwrap();
    let refused: subc_protocol::ErrorBody = serde_json::from_slice(&replies[0].body).unwrap();
    assert_eq!(refused.code, "upgrade_busy");

    let notices = async {
        sink.send_flushed(frame(FrameType::Push, 0, 0, b"upgrading".to_vec()))
            .await
            .unwrap();
        sink.send_flushed(frame(FrameType::Goodbye, 0, 0, vec![]))
            .await
            .unwrap();
    };
    tokio::pin!(notices);
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(notices.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let (_, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(
            async {
                for expected in [FrameType::Request, FrameType::Push, FrameType::Goodbye] {
                    assert_eq!(
                        read_frame(&mut peer).await.unwrap().unwrap().header.ty,
                        expected
                    );
                }
            },
            &mut notices
        )
    })
    .await
    .unwrap();
    writer.abort();
}

#[derive(Debug)]
pub enum ServerError {
    NoListeners,
    Accept {
        local_addr: Option<SocketAddr>,
        source: io::Error,
    },
    /// The local endpoint (a Unix-domain socket or a named pipe) could not be
    /// created or could not accept.
    LocalAccept {
        endpoint: String,
        source: io::Error,
    },
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoListeners => write!(f, "no TCP listeners were provided"),
            Self::Accept { local_addr, source } => match local_addr {
                Some(addr) => write!(f, "failed to accept TCP connection on {addr}: {source}"),
                None => write!(f, "failed to accept TCP connection: {source}"),
            },
            Self::LocalAccept { endpoint, source } => {
                write!(f, "local endpoint {endpoint} failed: {source}")
            }
        }
    }
}

impl Error for ServerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Accept { source, .. } | Self::LocalAccept { source, .. } => Some(source),
            Self::NoListeners => None,
        }
    }
}

#[derive(Debug)]
pub enum ConnectionError {
    Auth(AuthError),
    /// The connection got no handshake slot in time, or lost its slot to a newer
    /// connection before it had proven the key.
    UnauthenticatedCapacity,
    FrameIo(FrameIoError),
    Router(RouterError),
    WriterTask(tokio::task::JoinError),
}

impl ConnectionError {
    fn is_quiet_reject(&self) -> bool {
        matches!(self, Self::Auth(_) | Self::UnauthenticatedCapacity)
    }

    fn pre_auth_reject_stage(&self) -> Option<PreAuthRejectStage> {
        match self {
            Self::UnauthenticatedCapacity => Some(PreAuthRejectStage::WaitingForHandshakeSlot),
            Self::Auth(AuthError::Timeout { .. }) => Some(PreAuthRejectStage::HandshakeDeadline),
            Self::Auth(
                AuthError::InvalidClientAuth
                | AuthError::InvalidServerProof
                | AuthError::DaemonIdMismatch,
            ) => Some(PreAuthRejectStage::InvalidProof),
            Self::Auth(AuthError::MessageTooLarge { .. } | AuthError::JsonDecode { .. }) => {
                Some(PreAuthRejectStage::MalformedMessage)
            }
            Self::Auth(AuthError::UnexpectedEof { .. }) => Some(PreAuthRejectStage::PeerClosed),
            Self::Auth(AuthError::Io { source, .. })
                if matches!(
                    source.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                Some(PreAuthRejectStage::PeerClosed)
            }
            Self::Auth(_) => Some(PreAuthRejectStage::OtherAuthenticationFailure),
            Self::FrameIo(_) | Self::Router(_) | Self::WriterTask(_) => None,
        }
    }

    fn auth_stage(&self) -> Option<AuthStage> {
        match self {
            Self::Auth(
                AuthError::Io { stage, .. }
                | AuthError::Timeout { stage, .. }
                | AuthError::UnexpectedEof { stage, .. }
                | AuthError::MessageTooLarge { stage, .. }
                | AuthError::JsonEncode { stage, .. }
                | AuthError::JsonDecode { stage, .. },
            ) => Some(*stage),
            Self::Auth(
                AuthError::Random(_)
                | AuthError::KeyTooShort { .. }
                | AuthError::InvalidServerProof
                | AuthError::DaemonIdMismatch
                | AuthError::InvalidClientAuth,
            )
            | Self::UnauthenticatedCapacity
            | Self::FrameIo(_)
            | Self::Router(_)
            | Self::WriterTask(_) => None,
        }
    }
}

impl fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth(err) => write!(f, "connection auth failed: {err}"),
            Self::UnauthenticatedCapacity => {
                write!(f, "too many concurrent unauthenticated subc connections")
            }
            Self::FrameIo(err) => write!(f, "frame connection error: {err}"),
            Self::Router(err) => write!(f, "router connection error: {err}"),
            Self::WriterTask(err) => write!(f, "connection writer task failed: {err}"),
        }
    }
}

impl Error for ConnectionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Auth(err) => Some(err),
            Self::FrameIo(err) => Some(err),
            Self::Router(err) => Some(err),
            Self::WriterTask(err) => Some(err),
            Self::UnauthenticatedCapacity => None,
        }
    }
}

/// How a connection failed, in more detail than [`ConnectionError`] tells
/// callers outside this crate, so that the log can name an eviction.
#[derive(Debug)]
enum ConnectionFailure {
    /// The connection held a handshake slot for a while without proving the key,
    /// and a newer connection needed the slot.
    HandshakeSlotEvicted,
    Error(ConnectionError),
}

impl From<ConnectionError> for ConnectionFailure {
    fn from(error: ConnectionError) -> Self {
        Self::Error(error)
    }
}

impl From<ConnectionFailure> for ConnectionError {
    fn from(failure: ConnectionFailure) -> Self {
        match failure {
            ConnectionFailure::HandshakeSlotEvicted => Self::UnauthenticatedCapacity,
            ConnectionFailure::Error(error) => error,
        }
    }
}

impl ConnectionFailure {
    fn is_quiet_reject(&self) -> bool {
        match self {
            Self::HandshakeSlotEvicted => true,
            Self::Error(error) => error.is_quiet_reject(),
        }
    }

    fn pre_auth_reject_stage(&self) -> Option<PreAuthRejectStage> {
        match self {
            Self::HandshakeSlotEvicted => Some(PreAuthRejectStage::SlotGivenToNewerConnection),
            Self::Error(error) => error.pre_auth_reject_stage(),
        }
    }

    fn auth_stage(&self) -> Option<AuthStage> {
        match self {
            Self::HandshakeSlotEvicted => None,
            Self::Error(error) => error.auth_stage(),
        }
    }
}

impl fmt::Display for ConnectionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HandshakeSlotEvicted => write!(
                f,
                "handshake not finished in time while newer connections waited for a slot"
            ),
            Self::Error(error) => error.fmt(f),
        }
    }
}

#[cfg(all(test, unix))]
#[path = "server/peer_liveness_test.rs"]
mod peer_liveness_test;

#[cfg(test)]
pub(crate) mod handshake_slot_tests;

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::Pin,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Poll},
    };

    use super::*;
    use serde::{de::DeserializeOwned, Serialize};
    use subc_protocol::{
        DecodeError, ErrorBody, Flags, FrameType, Priority, HEADER_LEN, PROTOCOL_VERSION,
    };
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, ReadBuf};

    use subc_transport::{
        authenticate_client, compute_proof, ClientAuth, ClientHello, ConnectionInfo, Endpoint,
        ServerProof, CLIENT_AUTH_DOMAIN, NONCE_LEN, SCHEMA_VERSION,
    };

    use crate::{ControlHandler, EchoBackend, Frame, ReadStage, Registry};

    const TEST_DEADLINE: Duration = Duration::from_secs(2);
    const TEST_DAEMON_VER: &str = "test-subc-server";

    #[test]
    fn null_resume_token_is_an_ordinary_hello() {
        let frame = Frame::build(
            FrameType::Hello,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            1,
            serde_json::to_vec(&serde_json::json!({
                "protocol_ver": PROTOCOL_VERSION,
                "manifest": subc_protocol::manifest::ModuleManifest::builder("fresh", "1.0.0")
                    .build(),
                "resume_token": null,
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(hello_transport_refusal(&LocalOrigin::Tcp, &frame), None);
        assert_eq!(
            hello_transport_refusal(&LocalOrigin::Local, &frame)
                .unwrap()
                .0,
            crate::local_listener::LOCAL_ENDPOINT_CLIENTS_ONLY
        );
        let control = ControlHandler::new(Arc::new(Registry::default()));
        let replies = control
            .handle_control(crate::ConnectionId::new(1), frame)
            .unwrap();
        assert_eq!(replies[0].header.ty, FrameType::HelloAck);
    }

    /// Modules size their replies against the published limit, and the router
    /// refuses any module frame over the egress budget, so the two must be the
    /// same number. This fails if the budget is ever given its own value.
    #[test]
    fn egress_budget_is_the_published_delivered_frame_limit() {
        assert_eq!(
            CONNECTION_EGRESS_BYTE_BUDGET,
            subc_protocol::MAX_DELIVERED_FRAME_LEN
        );
    }

    struct ObservedStream {
        inner: tokio::io::DuplexStream,
        write_blocked: Arc<tokio::sync::Notify>,
        dropped: Arc<AtomicUsize>,
        read_error: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    impl AsyncRead for ObservedStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if let Some(receiver) = self.read_error.as_mut() {
                match Pin::new(receiver).poll(cx) {
                    Poll::Ready(Ok(())) => {
                        self.read_error = None;
                        return Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()));
                    }
                    Poll::Ready(Err(_)) => self.read_error = None,
                    Poll::Pending => {}
                }
            }
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for ObservedStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let result = Pin::new(&mut self.inner).poll_write(cx, buf);
            if result.is_pending() {
                self.write_blocked.notify_one();
            }
            result
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl Drop for ObservedStream {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct BlockedWriterConnection {
        client: tokio::io::DuplexStream,
        server: JoinHandle<Result<(), ConnectionError>>,
        stream_dropped: Arc<AtomicUsize>,
        read_error: Option<tokio::sync::oneshot::Sender<()>>,
        router: Arc<Router>,
    }

    impl BlockedWriterConnection {
        async fn new() -> Self {
            let (mut client, inner) = duplex(256);
            let write_blocked = Arc::new(tokio::sync::Notify::new());
            let stream_dropped = Arc::new(AtomicUsize::new(0));
            let (read_error, receiver) = tokio::sync::oneshot::channel();
            let stream = ObservedStream {
                inner,
                write_blocked: Arc::clone(&write_blocked),
                dropped: Arc::clone(&stream_dropped),
                read_error: Some(receiver),
            };
            let (auth, conn) = test_auth();
            let router = echo_router();
            let server = tokio::spawn(handle_connection(stream, Arc::clone(&router), auth));
            authenticate(&mut client, &conn).await;

            // Ignore any backpressure observed during authentication. The echo
            // reply is larger than the duplex capacity and the client never reads it.
            let _ = timeout(Duration::ZERO, write_blocked.notified()).await;
            write_frame(&mut client, &request(7, 1, &[b'x'; 1024]))
                .await
                .unwrap();
            timeout(TEST_DEADLINE, write_blocked.notified())
                .await
                .expect("writer should block on the unread echo reply");
            assert!(!server.is_finished());
            assert_eq!(stream_dropped.load(Ordering::SeqCst), 0);
            Self {
                client,
                server,
                stream_dropped,
                read_error: Some(read_error),
                router,
            }
        }

        async fn finish(&mut self) -> Result<(), ConnectionError> {
            let started = tokio::time::Instant::now();
            let result = timeout(CLOSE_DRAIN_GRACE + Duration::from_secs(1), &mut self.server)
                .await
                .expect("connection teardown exceeded writer drain grace plus margin")
                .expect("connection task should not panic");
            assert!(started.elapsed() >= CLOSE_DRAIN_GRACE);
            assert_eq!(
                self.stream_dropped.load(Ordering::SeqCst),
                1,
                "writer must release its stream half before teardown completes"
            );
            result
        }

        fn request_close(&self) {
            // Each fixture owns a fresh router, so its only connection has ID 1.
            assert!(self.router.forwarding().request_connection_close(
                crate::registry::ConnectionId::new(1),
                CloseReason::new("test_close", "test requested close"),
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn peer_eof_bounds_blocked_writer_teardown() {
        let mut connection = BlockedWriterConnection::new().await;
        // Half-close only the client-to-server direction: the unread receive
        // buffer must stay alive so the server's writer cannot finish naturally.
        connection.client.shutdown().await.unwrap();
        connection.finish().await.unwrap();
    }

    #[tokio::test]
    async fn tcp_teardown_sends_eof_while_another_endpoint_copy_is_open() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut peer = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        // Model the descriptor held by a sibling between fork and exec without
        // making the test depend on process scheduling or descriptor inheritance.
        let inherited_copy = clone_tcp_socket(&stream).unwrap();
        let (auth, conn) = test_auth();
        let router = echo_router();
        let server = tokio::spawn(handle_connection(stream, Arc::clone(&router), auth));
        authenticate(&mut peer, &conn).await;
        write_frame(&mut peer, &request(7, 1, b"ready"))
            .await
            .unwrap();
        read_frame(&mut peer).await.unwrap().unwrap();
        assert!(router.forwarding().request_connection_close(
            crate::registry::ConnectionId::new(1),
            CloseReason::new("test_close", "test requested close"),
        ));
        timeout(TEST_DEADLINE, server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(TEST_DEADLINE, peer.read(&mut byte))
                .await
                .expect("teardown must send EOF without waiting for inherited descriptors")
                .unwrap(),
            0,
        );
        drop(inherited_copy);
    }

    #[tokio::test(start_paused = true)]
    async fn read_error_bounds_blocked_writer_teardown() {
        let mut connection = BlockedWriterConnection::new().await;
        connection.read_error.take().unwrap().send(()).unwrap();
        let error = connection.finish().await.unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::FrameIo(FrameIoError::Io(error))
                if error.kind() == io::ErrorKind::ConnectionReset
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn close_requested_bounds_blocked_writer_teardown() {
        let mut connection = BlockedWriterConnection::new().await;
        connection.request_close();
        connection.finish().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn close_requested_flushes_queued_reply_before_grace() {
        let mut connection = BlockedWriterConnection::new().await;
        connection.request_close();
        let started = tokio::time::Instant::now();
        let reply = timeout(CLOSE_DRAIN_GRACE, read_frame(&mut connection.client))
            .await
            .expect("queued reply should flush before the grace expires")
            .unwrap()
            .unwrap();
        assert_eq!(reply.body, vec![b'x'; 1024]);
        timeout(CLOSE_DRAIN_GRACE, &mut connection.server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(started.elapsed() < CLOSE_DRAIN_GRACE);
        assert_eq!(connection.stream_dropped.load(Ordering::SeqCst), 1);
    }

    /// Reply-path stamp, slow polarity: a channel-0 reply whose queue residency
    /// exceeds the threshold must produce the slow-control-reply-write WARN with
    /// queued_ms reflecting the residency. Uses a backdated stamp rather than a
    /// real stall so the test is fast and deterministic.
    #[tokio::test]
    async fn stale_queued_control_reply_logs_slow_reply_write() {
        let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::WARN);
        let (tx, rx) = mpsc::channel::<crate::router::OutboundFrame>(4);
        let reply = Frame::build_with_version(
            PROTOCOL_VERSION,
            FrameType::Error,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            7,
            serde_json::to_vec(&ErrorBody {
                code: "test".into(),
                message: "reply".into(),
                detail: None,
            })
            .expect("body encodes"),
        )
        .expect("frame builds");
        tx.send(crate::router::OutboundFrame {
            frame: reply,
            enqueued_at: std::time::Instant::now() - Duration::from_millis(1500),
            suppress_write_diagnostic: false,
            flushed: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            staged_approval: None,
            writer_turn: None,
            #[cfg(all(
                feature = "test-support",
                any(target_os = "linux", target_os = "macos")
            ))]
            fixture_flush_gate: None,
            charge: None,
        })
        .await
        .expect("queued");
        drop(tx);
        let (write_half, mut read_half) = duplex(64 * 1024);
        drain_writer(write_half, rx).await.expect("writer drains");
        let mut sink = Vec::new();
        read_half.read_to_end(&mut sink).await.expect("read");
        assert!(!sink.is_empty(), "frame reached the socket");
        let captured = crate::router::test_log::captured_logs(&logs);
        assert!(
            captured.contains("slow control reply write") && captured.contains("corr=7"),
            "expected slow reply WARN naming corr, got: {captured}"
        );
        let queued_ms: u64 = captured
            .split("queued_ms=")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .expect("queued_ms present");
        assert!(
            queued_ms >= 1500,
            "queued_ms reflects residency: {queued_ms}"
        );
    }

    /// Fast polarity: a promptly-drained control reply and a stale DATA-PLANE
    /// frame must both stay silent — the WARN is channel-0-only by design, and
    /// a healthy queue must add zero log volume.
    #[tokio::test]
    async fn fresh_control_and_stale_data_frames_log_nothing() {
        let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::WARN);
        let (tx, rx) = mpsc::channel::<crate::router::OutboundFrame>(4);
        let control = Frame::build_with_version(
            PROTOCOL_VERSION,
            FrameType::Error,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            8,
            serde_json::to_vec(&ErrorBody {
                code: "test".into(),
                message: "fresh".into(),
                detail: None,
            })
            .expect("body encodes"),
        )
        .expect("frame builds");
        tx.send(crate::router::OutboundFrame {
            frame: control,
            enqueued_at: std::time::Instant::now(),
            suppress_write_diagnostic: false,
            flushed: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            staged_approval: None,
            writer_turn: None,
            #[cfg(all(
                feature = "test-support",
                any(target_os = "linux", target_os = "macos")
            ))]
            fixture_flush_gate: None,
            charge: None,
        })
        .await
        .expect("queued");
        let data = Frame::build_with_version(
            PROTOCOL_VERSION,
            FrameType::Error,
            Flags::new(false, Priority::Interactive, false),
            9,
            1,
            9,
            serde_json::to_vec(&ErrorBody {
                code: "test".into(),
                message: "data".into(),
                detail: None,
            })
            .expect("body encodes"),
        )
        .expect("frame builds");
        tx.send(crate::router::OutboundFrame {
            frame: data,
            enqueued_at: std::time::Instant::now() - Duration::from_millis(5000),
            suppress_write_diagnostic: false,
            flushed: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            staged_approval: None,
            writer_turn: None,
            #[cfg(all(
                feature = "test-support",
                any(target_os = "linux", target_os = "macos")
            ))]
            fixture_flush_gate: None,
            charge: None,
        })
        .await
        .expect("queued");
        drop(tx);
        let (write_half, _read_half) = duplex(64 * 1024);
        drain_writer(write_half, rx).await.expect("writer drains");
        let captured = crate::router::test_log::captured_logs(&logs);
        assert!(
            !captured.contains("slow control reply write"),
            "no WARN for fresh control or stale data frames, got: {captured}"
        );
    }

    struct CountingReader {
        bytes: Vec<u8>,
        offset: usize,
        first_read_end: Option<usize>,
        reads: Arc<AtomicUsize>,
    }

    impl CountingReader {
        fn new(bytes: Vec<u8>, first_read_end: Option<usize>) -> (Self, Arc<AtomicUsize>) {
            let reads = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    bytes,
                    offset: 0,
                    first_read_end,
                    reads: Arc::clone(&reads),
                },
                reads,
            )
        }
    }

    impl AsyncRead for CountingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let available = self.bytes.len().saturating_sub(self.offset);
            let first_read_remaining = self
                .first_read_end
                .filter(|end| self.offset < *end)
                .map_or(available, |end| end - self.offset);
            let count = available.min(first_read_remaining).min(buf.remaining());
            let end = self.offset + count;
            buf.put_slice(&self.bytes[self.offset..end]);
            self.offset = end;
            Poll::Ready(Ok(()))
        }
    }

    fn encode_frames(frames: &[Frame]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for frame in frames {
            bytes.extend_from_slice(&frame.header.encode());
            bytes.extend_from_slice(&frame.body);
        }
        bytes
    }

    async fn read_frames<R>(reader: &mut R, count: usize) -> Vec<Frame>
    where
        R: AsyncRead + Unpin,
    {
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            frames.push(read_frame(reader).await.unwrap().unwrap());
        }
        frames
    }

    fn request(channel: u16, corr: u64, body: &[u8]) -> Frame {
        Frame::build(
            FrameType::Request,
            Flags::new(true, Priority::Interactive, false),
            channel,
            0,
            corr,
            body.to_vec(),
        )
        .unwrap()
    }

    fn echo_router() -> Arc<Router> {
        let mut router = Router::with_default_self_handler();
        router.register_backend(7, EchoBackend).unwrap();
        router.register_backend(9, EchoBackend).unwrap();
        Arc::new(router)
    }

    fn test_auth() -> (ServerAuth, ConnectionInfo) {
        test_auth_with_limit(4)
    }

    fn test_auth_with_limit(max_unauthenticated: usize) -> (ServerAuth, ConnectionInfo) {
        test_auth_with_deadline_and_limit(TEST_DEADLINE, max_unauthenticated)
    }

    fn test_auth_with_deadline_and_limit(
        deadline: Duration,
        max_unauthenticated: usize,
    ) -> (ServerAuth, ConnectionInfo) {
        let key = vec![0x42; 32];
        let daemon_id = [0x24; 16];
        let conn = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![Endpoint {
                host: "127.0.0.1".to_owned(),
                port: 1,
            }],
            key: key.clone(),
            daemon_id,
            pid: std::process::id(),
            daemon_ver: TEST_DAEMON_VER.to_owned(),
        };
        (
            ServerAuth::with_limits(
                key,
                daemon_id,
                TEST_DAEMON_VER,
                deadline,
                max_unauthenticated,
            ),
            conn,
        )
    }

    async fn authenticate<S>(stream: &mut S, conn: &ConnectionInfo)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        authenticate_client(stream, conn, TEST_DEADLINE)
            .await
            .expect("test client should authenticate")
    }

    async fn write_auth_message<S, T>(stream: &mut S, value: &T)
    where
        S: AsyncWrite + Unpin,
        T: Serialize,
    {
        let body = serde_json::to_vec(value).expect("auth message encodes");
        stream
            .write_all(&(body.len() as u32).to_le_bytes())
            .await
            .expect("auth message length writes");
        stream
            .write_all(&body)
            .await
            .expect("auth message body writes");
    }

    async fn read_auth_message<S, T>(stream: &mut S) -> T
    where
        S: AsyncRead + Unpin,
        T: DeserializeOwned,
    {
        let mut length = [0; 4];
        stream
            .read_exact(&mut length)
            .await
            .expect("auth message length reads");
        let mut body = vec![0; u32::from_le_bytes(length) as usize];
        stream
            .read_exact(&mut body)
            .await
            .expect("auth message body reads");
        serde_json::from_slice(&body).expect("auth message decodes")
    }

    async fn send_wrong_key_client_auth<S>(stream: &mut S, conn: &ConnectionInfo)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let hello = ClientHello {
            client_nonce: [0x57; NONCE_LEN],
            role: "client".to_owned(),
        };
        write_auth_message(stream, &hello).await;
        let proof: ServerProof = read_auth_message(stream).await;
        let mut wrong_key = conn.key.clone();
        wrong_key[0] ^= 0xff;
        let client_auth = ClientAuth {
            client_auth: compute_proof(
                &wrong_key,
                CLIENT_AUTH_DOMAIN,
                &hello.client_nonce,
                &proof.server_nonce,
                &conn.daemon_id,
            ),
        };
        write_auth_message(stream, &client_auth).await;
    }

    fn assert_pre_auth_log(logs: &Arc<std::sync::Mutex<Vec<u8>>>, stage: &str, port: u16) {
        let captured = crate::router::test_log::captured_logs(logs);
        assert!(
            captured.contains(&format!("stage=\"{stage}\"")),
            "expected rejection stage {stage}, got: {captured}"
        );
        assert!(
            captured.contains(&format!("peer_addr=127.0.0.1:{port}")),
            "expected peer address, got: {captured}"
        );
        assert!(
            captured.contains("elapsed_ms=") && captured.contains("suppressed_since_last="),
            "expected elapsed time and suppression count, got: {captured}"
        );
        assert!(
            !captured.contains("WARN"),
            "pre-auth rejection must not be logged as a warning: {captured}"
        );
    }

    #[tokio::test]
    async fn logs_handshake_deadline_pre_auth_rejection() {
        let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
        let deadline = Duration::from_millis(60);
        let (auth, _) = test_auth_with_deadline_and_limit(deadline, 4);
        let (client, server_stream) = duplex(512);
        let port = 41001;
        let server = handle_accepted_connection(
            server_stream,
            echo_router(),
            auth,
            SocketAddr::from(([127, 0, 0, 1], port)),
            Instant::now(),
        );

        let error = tokio::time::timeout(deadline * 3, server)
            .await
            .expect("idle handshake should end at its deadline")
            .expect_err("idle handshake must be rejected");
        drop(client);
        assert!(matches!(
            error,
            ConnectionError::Auth(AuthError::Timeout {
                stage: AuthStage::ClientHello,
                ..
            })
        ));
        let captured = crate::router::test_log::captured_logs(&logs);
        assert!(
            captured.contains("reason=\"handshake_deadline_expired\""),
            "{captured}"
        );
        assert_pre_auth_log(&logs, "handshake_deadline", port);
    }

    #[tokio::test]
    async fn logs_invalid_client_proof_pre_auth_rejection() {
        let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
        let (auth, conn) = test_auth_with_deadline_and_limit(Duration::from_millis(200), 4);
        let (mut client, server_stream) = duplex(512);
        let port = 41002;
        let server = handle_accepted_connection(
            server_stream,
            echo_router(),
            auth,
            SocketAddr::from(([127, 0, 0, 1], port)),
            Instant::now(),
        );

        let (error, ()) = tokio::join!(server, send_wrong_key_client_auth(&mut client, &conn));
        assert!(matches!(
            error,
            Err(ConnectionError::Auth(AuthError::InvalidClientAuth))
        ));
        let captured = crate::router::test_log::captured_logs(&logs);
        assert!(
            captured.contains("reason=\"client_proof_mismatch\""),
            "{captured}"
        );
        assert_pre_auth_log(&logs, "client_authentication", port);
    }

    #[tokio::test]
    async fn logs_malformed_pre_auth_message() {
        let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
        let (auth, _) = test_auth_with_deadline_and_limit(Duration::from_millis(200), 4);
        let (mut client, server_stream) = duplex(512);
        let port = 41003;
        let server = handle_accepted_connection(
            server_stream,
            echo_router(),
            auth,
            SocketAddr::from(([127, 0, 0, 1], port)),
            Instant::now(),
        );
        let send_malformed_message = async {
            let body = b"{";
            client
                .write_all(&(body.len() as u32).to_le_bytes())
                .await
                .expect("message length writes");
            client.write_all(body).await.expect("message body writes");
        };

        let (error, ()) = tokio::join!(server, send_malformed_message);
        assert!(matches!(
            error,
            Err(ConnectionError::Auth(AuthError::JsonDecode {
                stage: AuthStage::ClientHello,
                ..
            }))
        ));
        let captured = crate::router::test_log::captured_logs(&logs);
        assert!(
            captured.contains("reason=\"malformed_or_oversized_message\""),
            "{captured}"
        );
        assert_pre_auth_log(&logs, "malformed_message", port);
    }

    #[tokio::test]
    async fn logs_peer_close_during_handshake() {
        let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
        let (auth, _) = test_auth_with_deadline_and_limit(Duration::from_millis(200), 4);
        let (client, server_stream) = duplex(512);
        let port = 41004;
        drop(client);

        let error = handle_accepted_connection(
            server_stream,
            echo_router(),
            auth,
            SocketAddr::from(([127, 0, 0, 1], port)),
            Instant::now(),
        )
        .await
        .expect_err("closed peer must be rejected");
        assert!(matches!(
            error,
            ConnectionError::Auth(AuthError::UnexpectedEof {
                stage: AuthStage::ClientHello,
                actual: 0,
                ..
            })
        ));
        let captured = crate::router::test_log::captured_logs(&logs);
        assert!(
            captured.contains("reason=\"peer_closed_before_authentication_completed\""),
            "{captured}"
        );
        assert_pre_auth_log(&logs, "peer_closed", port);
    }

    // Rejection-log rate limits belong to one listener. A process-wide limiter
    // let one listener's rejects silence another's for a second, which hid the
    // second listener's first rejection entirely.
    #[tokio::test]
    async fn each_listener_rate_limits_its_own_rejection_logs() {
        let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
        for port in [41011, 41012] {
            let (auth, _) = test_auth_with_deadline_and_limit(Duration::from_millis(200), 4);
            let (client, server_stream) = duplex(512);
            drop(client);
            handle_accepted_connection(
                server_stream,
                echo_router(),
                auth,
                SocketAddr::from(([127, 0, 0, 1], port)),
                Instant::now(),
            )
            .await
            .expect_err("closed peer must be rejected");
        }
        let captured = crate::router::test_log::captured_logs(&logs);
        for port in [41011, 41012] {
            assert!(
                captured.contains(&format!("127.0.0.1:{port}")),
                "listener on port {port} logged nothing: {captured}"
            );
        }
    }

    #[tokio::test]
    async fn logs_unauthenticated_capacity_rejection() {
        let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
        let deadline = Duration::from_millis(60);
        let (auth, _) = test_auth_with_deadline_and_limit(deadline, 1);
        let held_slot = auth.tcp.slots.enter();
        let (client, server_stream) = duplex(512);
        let port = 41005;
        let server = handle_accepted_connection(
            server_stream,
            echo_router(),
            auth,
            SocketAddr::from(([127, 0, 0, 1], port)),
            Instant::now(),
        );

        let error = tokio::time::timeout(deadline * 3, server)
            .await
            .expect("queued connection should end at the capacity deadline")
            .expect_err("connection without a free slot must be rejected");
        drop(held_slot);
        drop(client);
        assert!(matches!(error, ConnectionError::UnauthenticatedCapacity));
        let captured = crate::router::test_log::captured_logs(&logs);
        assert!(
            captured.contains("reason=\"capacity_wait_timed_out\""),
            "{captured}"
        );
        assert_pre_auth_log(&logs, "waiting_for_handshake_slot", port);
    }

    #[test]
    fn pre_auth_rejection_limiter_suppresses_bursts_and_reports_count() {
        let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
        let limiter = PreAuthRejectLimiter::new();
        let capacity = ConnectionFailure::from(ConnectionError::UnauthenticatedCapacity);
        let handshake_timeout =
            ConnectionFailure::from(ConnectionError::Auth(AuthError::Timeout {
                stage: AuthStage::ClientHello,
                deadline: Duration::from_millis(200),
            }));
        let peer_addr = Some(SocketAddr::from(([127, 0, 0, 1], 41006)));

        log_pre_auth_rejection(
            &capacity,
            peer_addr,
            Duration::from_millis(1),
            Duration::ZERO,
            &limiter,
        );
        for _ in 0..4 {
            log_pre_auth_rejection(
                &capacity,
                peer_addr,
                Duration::from_millis(2),
                Duration::from_millis(100),
                &limiter,
            );
        }
        log_pre_auth_rejection(
            &handshake_timeout,
            peer_addr,
            Duration::from_millis(3),
            Duration::from_millis(100),
            &limiter,
        );
        log_pre_auth_rejection(
            &capacity,
            peer_addr,
            Duration::from_millis(4),
            Duration::from_secs(1),
            &limiter,
        );

        let captured = crate::router::test_log::captured_logs(&logs);
        assert_eq!(
            captured
                .matches("subc TCP connection rejected before routing")
                .count(),
            3,
            "one line per stage in a burst, then a later capacity line: {captured}"
        );
        assert!(
            captured.contains("suppressed_since_last=4"),
            "later capacity line should report the four hidden rejects: {captured}"
        );
        assert!(
            captured.contains("stage=\"handshake_deadline\""),
            "{captured}"
        );
    }

    #[tokio::test]
    async fn buffered_frame_reader_coalesces_reads_and_preserves_short_reads() {
        let frames = vec![
            request(7, 1, b"first"),
            request(9, 2, b"second"),
            request(7, 3, b"third"),
            request(9, 4, b"fourth"),
        ];
        let bytes = encode_frames(&frames);

        let (mut direct, direct_reads) = CountingReader::new(bytes.clone(), None);
        assert_eq!(read_frames(&mut direct, frames.len()).await, frames);
        assert_eq!(direct_reads.load(Ordering::Relaxed), frames.len() * 3);

        let (buffered_source, buffered_reads) = CountingReader::new(bytes, None);
        let mut buffered = BufReader::new(buffered_source);
        assert_eq!(read_frames(&mut buffered, frames.len()).await, frames);
        assert_eq!(buffered_reads.load(Ordering::Relaxed), 1);

        let split_frame = request(7, 5, b"split-body");
        let split_bytes = encode_frames(std::slice::from_ref(&split_frame));
        let (split_source, split_reads) = CountingReader::new(split_bytes, Some(10));
        let mut split_reader = BufReader::new(split_source);
        assert_eq!(
            read_frame(&mut split_reader).await.unwrap(),
            Some(split_frame)
        );
        assert_eq!(split_reads.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn interleaved_channels_on_one_stream_demux_byte_identically_after_auth() {
        let (mut client, server_stream) = duplex(4096);
        let (auth, conn) = test_auth();
        let server = tokio::spawn(handle_connection(server_stream, echo_router(), auth));
        authenticate(&mut client, &conn).await;
        let frames = [
            request(7, 1, b"chan7-first\0opaque"),
            request(9, 2, b"chan9-middle-{json?}"),
            request(7, 3, b"chan7-second\xffbytes"),
        ];

        for frame in &frames {
            crate::write_frame(&mut client, frame).await.unwrap();
        }

        for expected in &frames {
            let response = crate::read_frame(&mut client).await.unwrap().unwrap();
            assert_eq!(response.header.ty, FrameType::Response);
            assert_eq!(response.header.channel, expected.header.channel);
            assert_eq!(response.header.corr, expected.header.corr);
            assert_eq!(response.body, expected.body);
        }

        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn channel_zero_goes_to_subc_self_handler_after_auth() {
        let (mut client, server_stream) = duplex(512);
        let (auth, conn) = test_auth();
        let server = tokio::spawn(handle_connection(
            server_stream,
            Arc::new(Router::with_default_self_handler()),
            auth,
        ));
        authenticate(&mut client, &conn).await;
        let ping = Frame::build(
            FrameType::Ping,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            55,
            Vec::new(),
        )
        .unwrap();

        crate::write_frame(&mut client, &ping).await.unwrap();
        let response = crate::read_frame(&mut client).await.unwrap().unwrap();

        assert_eq!(response.header.ty, FrameType::Pong);
        assert_eq!(response.header.channel, 0);
        assert_eq!(response.header.corr, 55);
        assert!(response.body.is_empty());

        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn unauthenticated_connection_is_rejected_before_routing() {
        let (mut client, server_stream) = duplex(512);
        let (auth, _conn) = test_auth();
        let registry = Arc::new(Registry::default());
        let router = Arc::new(Router::with_control_handler(Arc::new(ControlHandler::new(
            Arc::clone(&registry),
        ))));
        let server = tokio::spawn(handle_connection(server_stream, router, auth));
        let ping = Frame::build(
            FrameType::Ping,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            66,
            Vec::new(),
        )
        .unwrap();

        crate::write_frame(&mut client, &ping).await.unwrap();
        if let Ok(Ok(Some(frame))) =
            tokio::time::timeout(Duration::from_millis(200), crate::read_frame(&mut client)).await
        {
            panic!("unauthenticated frame reached router: {frame:?}");
        }

        let err = server.await.unwrap().unwrap_err();
        assert!(matches!(err, ConnectionError::Auth(_)));
        assert_eq!(registry.active_registration_count().unwrap(), 0);
    }

    #[tokio::test]
    async fn over_cap_peer_queues_for_a_slot_and_authenticates_when_one_frees() {
        // Restart-herd contract: an over-cap pre-auth connection WAITS (bounded by
        // the auth deadline) instead of being reset. When the slot-holder finishes,
        // the queued peer must complete a normal handshake — the 2026-07-14 aft
        // outage was exactly a supervised child being reset out of this lottery.
        let (mut first_client, first_server_stream) = duplex(2048);
        let (mut second_client, second_server_stream) = duplex(2048);
        let (auth, conn) = test_auth_with_limit(1);
        let registry = Arc::new(Registry::default());
        let router = Arc::new(Router::with_control_handler(Arc::new(ControlHandler::new(
            Arc::clone(&registry),
        ))));

        let first_server = tokio::spawn(handle_connection(
            first_server_stream,
            Arc::clone(&router),
            auth.clone(),
        ));

        let second_server = tokio::spawn(handle_connection(
            second_server_stream,
            Arc::clone(&router),
            auth.clone(),
        ));

        // The second peer must still be pending (not reset) while the slot is held.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !second_server.is_finished(),
            "queued peer must not be reset"
        );

        // First peer completes its handshake, freeing the slot; the queued second
        // peer then authenticates normally.
        authenticate(&mut first_client, &conn).await;
        authenticate(&mut second_client, &conn).await;

        drop(first_client);
        drop(second_client);
        let _ = first_server.await;
        let _ = second_server.await;
        assert_eq!(registry.active_registration_count().unwrap(), 0);
    }

    #[tokio::test]
    async fn over_cap_peer_is_rejected_when_no_slot_frees_within_deadline() {
        // The deadline stays the DoS bound: if no slot frees, the queued peer is
        // rejected at the deadline with a closed stream. The slot is held DIRECTLY
        // (not by another connection) so nothing can free it mid-test — a squatting
        // connection's own auth deadline would release the slot at exactly the
        // waiter's timeout, making the outcome racy. The deadline is shorter than
        // the time after which a waiting peer can take the slot from its holder.
        let deadline = Duration::from_millis(400);
        assert!(deadline < handshake_slots::EVICTABLE_AFTER);
        let (mut second_client, second_server_stream) = duplex(512);
        let (auth, conn) = test_auth_with_deadline_and_limit(deadline, 1);
        let registry = Arc::new(Registry::default());
        let router = Arc::new(Router::with_control_handler(Arc::new(ControlHandler::new(
            Arc::clone(&registry),
        ))));

        let held_slot = auth.tcp.slots.enter();

        let second_server = tokio::spawn(handle_connection(
            second_server_stream,
            Arc::clone(&router),
            auth.clone(),
        ));
        let second_err = tokio::time::timeout(TEST_DEADLINE * 2, second_server)
            .await
            .expect("capacity reject should settle at the deadline")
            .expect("second connection task should not panic")
            .expect_err("queued peer must be rejected when no slot frees");
        drop(held_slot);
        assert!(matches!(
            second_err,
            ConnectionError::UnauthenticatedCapacity
        ));
        let mut closed = [0u8; 1];
        assert_eq!(
            second_client.read(&mut closed).await.unwrap(),
            0,
            "capacity-rejected peer should observe a closed stream"
        );
        assert_eq!(registry.active_registration_count().unwrap(), 0);

        let (mut authed_client, authed_server_stream) = duplex(2048);
        let authed_server = tokio::spawn(handle_connection(
            authed_server_stream,
            Arc::clone(&router),
            auth,
        ));
        authenticate(&mut authed_client, &conn).await;
        let ping = Frame::build(
            FrameType::Ping,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            77,
            Vec::new(),
        )
        .unwrap();
        crate::write_frame(&mut authed_client, &ping).await.unwrap();
        let pong = crate::read_frame(&mut authed_client)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pong.header.ty, FrameType::Pong);
        assert_eq!(pong.header.channel, 0);
        assert_eq!(pong.header.corr, 77);
        assert_eq!(registry.active_registration_count().unwrap(), 0);

        drop(authed_client);
        authed_server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn bind_ack_during_partial_frame_preserves_next_request() {
        use subc_control::ClientControlRequest;
        use subc_protocol::{
            manifest::{
                Concurrency, ExecutionMode, IdentityScope, ModuleManifest, ProviderRole, Tool,
            },
            session::{ModuleControlRequest, ModuleControlResponse},
            BindIdentity, ModuleHelloBody, RouteTarget,
        };

        let mut configured_router = Router::with_default_self_handler();
        configured_router.register_backend(7, EchoBackend).unwrap();
        let router = Arc::new(configured_router);
        let (auth, conn) = test_auth();
        let (mut module, module_stream) = duplex(4096);
        let module_server = tokio::spawn(handle_connection(
            module_stream,
            Arc::clone(&router),
            auth.clone(),
        ));
        authenticate(&mut module, &conn).await;
        let manifest = ModuleManifest::builder("frame-test", "0.1.0")
            .protocol_ver(PROTOCOL_VERSION)
            .provides(vec![ProviderRole::ToolProvider {
                tools: vec![Tool {
                    name: "read".into(),
                    description: None,
                    execution_mode: ExecutionMode::Pure,
                    schema: serde_json::json!({"type": "object"}),
                }],
                identity_scope: vec![IdentityScope::Project, IdentityScope::Session],
                concurrency: Concurrency::ModuleManaged,
                emits_push: true,
                sub_supervises: true,
            }])
            .build();
        let hello = Frame::build(
            FrameType::Hello,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            1,
            serde_json::to_vec(&ModuleHelloBody {
                module_capabilities: None,
                resume_token: None,
                manifest,
                protocol_ver: PROTOCOL_VERSION,
                control_ops: None,
                launch_nonce: None,
            })
            .unwrap(),
        )
        .unwrap();
        crate::write_frame(&mut module, &hello).await.unwrap();
        assert_eq!(
            read_frame(&mut module).await.unwrap().unwrap().header.ty,
            FrameType::HelloAck
        );

        let (mut client, client_stream) = duplex(4096);
        let client_server = tokio::spawn(handle_connection(client_stream, router, auth));
        authenticate(&mut client, &conn).await;
        let open = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            2,
            serde_json::to_vec(&ClientControlRequest::RouteOpen {
                busy_refusals: None,
                target: RouteTarget::ToolProvider {
                    module_id: "frame-test".into(),
                },
                identity: BindIdentity::new("unit", "session"),
                consumer_identity: None,
                consumer_capabilities: None,
                role_versions: None,
                admission_facts: None,
                scope: None,
            })
            .unwrap(),
        )
        .unwrap();
        crate::write_frame(&mut client, &open).await.unwrap();
        let bind = timeout(TEST_DEADLINE, read_frame(&mut module))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            serde_json::from_slice::<ModuleControlRequest>(&bind.body).unwrap(),
            ModuleControlRequest::RouteBind { .. }
        ));

        let ping = request(7, 3, b"partial-frame-body");
        client.write_all(&ping.header.encode()).await.unwrap();
        // Give the connection reader time to consume the header while the bind is pending.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let ack = Frame::build(
            FrameType::Response,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            bind.header.corr,
            serde_json::to_vec(&ModuleControlResponse::RouteBindAck {}).unwrap(),
        )
        .unwrap();
        crate::write_frame(&mut module, &ack).await.unwrap();
        let opened = timeout(TEST_DEADLINE, read_frame(&mut client))
            .await
            .unwrap()
            .unwrap();
        if opened.is_none() {
            panic!("client closed: {:?}", client_server.await);
        }
        let opened = opened.unwrap();
        assert_eq!(opened.header.corr, 2);
        client.write_all(&ping.body).await.unwrap();
        let pong = timeout(TEST_DEADLINE, read_frame(&mut client))
            .await
            .expect("partial frame must reach the router after the bind ack")
            .expect("frame must decode")
            .expect("connection must remain open");
        assert_eq!(pong.header.ty, FrameType::Response);
        assert_eq!(pong.header.corr, 3);
        assert_eq!(pong.body, ping.body);
        drop(client);
        drop(module);
        client_server.await.unwrap().unwrap();
        let _ = module_server.await.unwrap();
    }

    #[tokio::test]
    async fn full_module_egress_health_probe_does_not_block_same_client_other_route() {
        use crate::ConnectionId;
        use subc_control::{ClientControlRequest, ClientControlResponse};
        use subc_protocol::{
            manifest::{
                Concurrency, ExecutionMode, IdentityScope, ModuleManifest, ProviderRole, Tool,
            },
            session::ModuleControlResponse,
            BindIdentity, ModuleHelloBody, RouteTarget,
        };

        let probe_timeout = Duration::from_millis(100);
        let handler = Arc::new(
            ControlHandler::new(Arc::new(Registry::default()))
                .with_health_probe_timeout(probe_timeout),
        );
        let router = Arc::new(Router::with_control_handler(Arc::clone(&handler)));
        let hello = |name: &str| {
            Frame::build(
                FrameType::Hello,
                Flags::new(false, Priority::Passive, false),
                0,
                0,
                1,
                serde_json::to_vec(&ModuleHelloBody {
                    module_capabilities: None,
                    resume_token: None,
                    manifest: ModuleManifest::builder(name, "0.1.0")
                        .protocol_ver(PROTOCOL_VERSION)
                        .provides(vec![ProviderRole::ToolProvider {
                            tools: vec![Tool {
                                name: "read".into(),
                                description: None,
                                execution_mode: ExecutionMode::Pure,
                                schema: serde_json::json!({"type": "object"}),
                            }],
                            identity_scope: vec![IdentityScope::Project, IdentityScope::Session],
                            concurrency: Concurrency::ModuleManaged,
                            emits_push: false,
                            sub_supervises: false,
                        }])
                        .build(),
                    protocol_ver: PROTOCOL_VERSION,
                    control_ops: Some(vec!["health.check".to_owned()]),
                    launch_nonce: None,
                })
                .unwrap(),
            )
            .unwrap()
        };
        let (blocked_tx, mut blocked_rx) = mpsc::channel(1);
        let blocked_ctx = RouteCtx {
            connection_id: ConnectionId::new(90001),
            egress: FrameSink::new(blocked_tx),
        };
        handler
            .handle_control_frame(&blocked_ctx, hello("blocked"))
            .await
            .unwrap();
        assert_eq!(
            blocked_rx.try_recv().unwrap().header.ty,
            FrameType::HelloAck
        );
        let filler = request(0, 99, b"queue filler");
        blocked_ctx.egress.try_send(filler.clone()).unwrap();
        assert!(
            blocked_ctx.egress.try_send(filler).is_err(),
            "module queue must actually be full"
        );

        let (healthy_tx, mut healthy_rx) = mpsc::channel(8);
        let healthy_ctx = RouteCtx {
            connection_id: ConnectionId::new(90002),
            egress: FrameSink::new(healthy_tx),
        };
        handler
            .handle_control_frame(&healthy_ctx, hello("healthy"))
            .await
            .unwrap();
        assert_eq!(
            healthy_rx.try_recv().unwrap().header.ty,
            FrameType::HelloAck
        );
        let (auth, conn) = test_auth();
        let (mut client, client_stream) = duplex(4096);
        let client_server =
            tokio::spawn(handle_connection(client_stream, Arc::clone(&router), auth));
        authenticate(&mut client, &conn).await;
        let control_request = |corr, body: ClientControlRequest| {
            Frame::build(
                FrameType::Request,
                Flags::new(false, Priority::Interactive, false),
                0,
                0,
                corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap()
        };
        crate::write_frame(
            &mut client,
            &control_request(
                2,
                ClientControlRequest::RouteOpen {
                    busy_refusals: None,
                    target: RouteTarget::ToolProvider {
                        module_id: "healthy".into(),
                    },
                    identity: BindIdentity::new("unit", "session"),
                    consumer_identity: None,
                    consumer_capabilities: None,
                    role_versions: None,
                    admission_facts: None,
                    scope: None,
                },
            ),
        )
        .await
        .unwrap();
        let bind = timeout(TEST_DEADLINE, healthy_rx.recv())
            .await
            .unwrap()
            .unwrap();
        handler
            .handle_control_frame(
                &healthy_ctx,
                Frame::build(
                    FrameType::Response,
                    Flags::new(false, Priority::Passive, false),
                    0,
                    0,
                    bind.header.corr,
                    serde_json::to_vec(&ModuleControlResponse::RouteBindAck {}).unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let opened = timeout(TEST_DEADLINE, read_frame(&mut client))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let (channel, epoch) =
            match serde_json::from_slice::<ClientControlResponse>(&opened.body).unwrap() {
                ClientControlResponse::RouteOpen {
                    route_channel,
                    route_epoch,
                    ..
                } => (route_channel, route_epoch),
                other => panic!("expected a healthy module route, got {other:?}"),
            };

        let probe = control_request(
            3,
            ClientControlRequest::SupervisorHealthProbe {
                module_id: "blocked".into(),
            },
        );
        let mut ping = request(channel, 4, b"healthy request");
        ping.header.epoch = epoch;
        crate::write_frame(&mut client, &probe).await.unwrap();
        crate::write_frame(&mut client, &ping).await.unwrap();
        timeout(probe_timeout + Duration::from_secs(1), async {
            let timed_out = read_frame(&mut client).await.unwrap().unwrap();
            assert_eq!(timed_out.header.corr, 3);
            assert_eq!(timed_out.header.ty, FrameType::Error);
            let error: ErrorBody = serde_json::from_slice(&timed_out.body).unwrap();
            assert_eq!(error.code, "module_timeout");
            let forwarded = healthy_rx.recv().await.unwrap();
            assert_eq!(forwarded.header.corr, ping.header.corr);
            assert_eq!(forwarded.body, ping.body);
            let reply = Frame::build(
                FrameType::Response,
                ping.header.flags,
                forwarded.header.channel,
                forwarded.header.epoch,
                forwarded.header.corr,
                b"healthy response".to_vec(),
            )
            .unwrap();
            router
                .route_for_connection(&healthy_ctx, reply)
                .await
                .unwrap();
            let pong = read_frame(&mut client).await.unwrap().unwrap();
            assert_eq!(pong.header.ty, FrameType::Response);
            assert_eq!(pong.header.channel, channel);
            assert_eq!(pong.header.epoch, epoch);
            assert_eq!(pong.header.corr, 4);
            assert_eq!(pong.body, b"healthy response");
        })
        .await
        .expect(
            "the same client's healthy route must answer within the probe deadline plus margin",
        );
        assert_eq!(
            blocked_rx.len(),
            1,
            "the blocked module must remain undrained"
        );
        assert_eq!(blocked_rx.try_recv().unwrap().header.corr, 99);
        assert!(
            blocked_rx.try_recv().is_err(),
            "a timed-out probe must not be enqueued later"
        );
        drop(client);
        client_server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn aborted_accept_does_not_end_listener() {
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let addr = listener.local_addr().unwrap();
        let (auth, conn) = test_auth();
        let mut attempts = 0;
        let server = tokio::spawn(serve_listener_with_accept(
            Some(addr),
            echo_router(),
            auth,
            move || {
                attempts += 1;
                let result = if attempts == 1 {
                    Some(io::Error::from(io::ErrorKind::ConnectionAborted))
                } else {
                    None
                };
                let listener = Arc::clone(&listener);
                async move {
                    match result {
                        Some(err) => Err(err),
                        None => listener.accept().await,
                    }
                }
            },
        ));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        authenticate(&mut client, &conn).await;
        let ping = Frame::build(
            FrameType::Ping,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            77,
            Vec::new(),
        )
        .unwrap();
        crate::write_frame(&mut client, &ping).await.unwrap();
        let pong = timeout(TEST_DEADLINE, read_frame(&mut client))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(pong.header.ty, FrameType::Pong);
        assert!(
            !server.is_finished(),
            "a temporary accept failure must not stop the listener"
        );
        server.abort();
    }

    #[tokio::test]
    async fn exhausted_accept_backs_off_then_serves_connection() {
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let addr = listener.local_addr().unwrap();
        let (auth, conn) = test_auth();
        let mut attempts = 0;
        let server = tokio::spawn(serve_listener_with_accept(
            Some(addr),
            echo_router(),
            auth,
            move || {
                attempts += 1;
                // The platform's "too many open files" code: EMFILE on Unix,
                // WSAEMFILE on Windows. A bare 24 is ERROR_BAD_LENGTH on Windows.
                #[cfg(unix)]
                let emfile = rustix::io::Errno::MFILE.raw_os_error();
                #[cfg(windows)]
                let emfile = 10024;
                let error = (attempts == 1).then(|| io::Error::from_raw_os_error(emfile));
                let listener = Arc::clone(&listener);
                async move {
                    match error {
                        Some(err) => Err(err),
                        None => listener.accept().await,
                    }
                }
            },
        ));
        let started = Instant::now();
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        authenticate(&mut client, &conn).await;
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "fd exhaustion must back off before retrying"
        );
        assert!(!server.is_finished());
        server.abort();
    }

    #[tokio::test]
    async fn fatal_accept_error_still_stops_listener() {
        let (auth, _) = test_auth();
        let err = serve_listener_with_accept(None, echo_router(), auth, || async {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .await
        .unwrap_err();
        assert!(
            matches!(err, ServerError::Accept { source, .. } if source.kind() == io::ErrorKind::PermissionDenied)
        );
    }

    #[tokio::test]
    async fn serve_listeners_with_no_listeners_returns_typed_error() {
        let (auth, _conn) = test_auth();
        let err = serve_listeners(Vec::new(), echo_router(), auth)
            .await
            .expect_err("empty listener set must fail loudly");
        assert!(matches!(err, ServerError::NoListeners));
    }

    #[tokio::test]
    async fn malformed_header_returns_typed_error_no_panic() {
        let (mut client, server_stream) = duplex(128);
        let (auth, conn) = test_auth();
        let server = tokio::spawn(handle_connection(server_stream, echo_router(), auth));
        authenticate(&mut client, &conn).await;
        let mut header = [0u8; HEADER_LEN];
        header[4] = PROTOCOL_VERSION;
        header[5] = 250;

        client.write_all(&header).await.unwrap();
        drop(client);

        let err = server.await.unwrap().unwrap_err();
        assert!(matches!(
            err,
            ConnectionError::FrameIo(FrameIoError::DecodeHeader(DecodeError::UnknownFrameType {
                byte: 250
            }))
        ));
    }

    #[tokio::test]
    async fn truncated_body_returns_typed_error_no_panic() {
        let (mut client, server_stream) = duplex(128);
        let (auth, conn) = test_auth();
        let server = tokio::spawn(handle_connection(server_stream, echo_router(), auth));
        authenticate(&mut client, &conn).await;
        let frame = request(7, 8, b"abcd");

        client.write_all(&frame.header.encode()).await.unwrap();
        client.write_all(b"ab").await.unwrap();
        drop(client);

        let err = server.await.unwrap().unwrap_err();
        assert!(matches!(
            err,
            ConnectionError::FrameIo(FrameIoError::UnexpectedEof {
                stage: ReadStage::Body,
                expected: 4,
                actual: 2
            })
        ));
    }

    #[tokio::test]
    async fn unknown_channel_is_returned_as_error_frame_and_connection_continues() {
        let (mut client, server_stream) = duplex(1024);
        let (auth, conn) = test_auth();
        let server = tokio::spawn(handle_connection(server_stream, echo_router(), auth));
        authenticate(&mut client, &conn).await;
        let unknown = request(42, 10, b"lost");
        let known = request(7, 11, b"still-routes");

        crate::write_frame(&mut client, &unknown).await.unwrap();
        crate::write_frame(&mut client, &known).await.unwrap();

        let error = crate::read_frame(&mut client).await.unwrap().unwrap();
        assert_eq!(error.header.ty, FrameType::Error);
        assert_eq!(error.header.channel, 42);
        assert_eq!(error.header.corr, 10);
        let error_body: ErrorBody = serde_json::from_slice(&error.body).unwrap();
        assert_eq!(error_body.code, "unknown_channel");

        let response = crate::read_frame(&mut client).await.unwrap().unwrap();
        assert_eq!(response.header.ty, FrameType::Response);
        assert_eq!(response.header.channel, 7);
        assert_eq!(response.header.corr, 11);
        assert_eq!(response.body, b"still-routes");

        drop(client);
        server.await.unwrap().unwrap();
    }

    mod audit_findings {
        use super::*;
        include!("server_audit_tests.rs");
    }
}
