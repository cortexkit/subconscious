//! Forwarding snapshots and route publication. Spawn/claim publication takes
//! the spawn transition, claim state/index, then forwarding, in that order.
//! Bind commits read only the launch watch, never the spawn transition lock.
//! No forwarding guard is held while awaiting a module.
//! HELLO publication holds Registry before ForwardingTable::inner so an ACK
//! cannot be observed before registry publication. Code holding inner must not
//! take the registry lock, including through a callback.
//!
//! Spawn authority: an authority change takes the spawn's authority record
//! state, then `inner` (see `crate::spawn_authority`). Code holding `inner`
//! never takes a record's authority state; it reads only the record's
//! immutable identity and the epochs and first-party marks published into
//! `spawn_epochs` and `spawn_marks`.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    error::Error,
    fmt,
    sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard},
    time::Duration,
};

use subc_control::{
    ClientControlResponse, RouteCloseReason, RouteOpenReplyExt, RouteOpenTarget,
    RouteOpenTargetKind, RouteTargetPin,
};
use subc_protocol::{
    manifest::Concurrency,
    session::{LiveRoot, ModuleControlResponse, ModuleControlResponseToModule},
    ErrorBody, Flags, FrameType, Principal, Priority,
};
use tokio::sync::{oneshot, Semaphore};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::spawn_authority::ApprovedDeclarations;
use crate::{
    control::{RouteBindBreakers, RouteBindConcurrency},
    observability::DaemonCounters,
    registry::ConnectionId,
    router::FrameSink,
    scopes::{BoundScope, ScopeDrain, ScopeTag, ScopeTagChange},
    spawn_authority::{AuthorityPair, SpawnAuthorityRecord, SpawnKey},
    Frame, ProjectRootId,
};

/// Default per-channel request-credit window for modules that schedule internally.
const DEFAULT_MODULE_MANAGED_WINDOW: usize = 32;

/// Watches leave eight request credits available for ordinary calls.
const DEFAULT_MODULE_MANAGED_WATCH_WINDOW: usize = 24;

/// High per-channel cap for stateless modules; this is an OOM guard, not scheduling policy.
const STATELESS_PARALLEL_WINDOW: usize = 1024;

/// A stopped probe cycle cannot retain its last unanswered correlation forever.
/// Active endpoints replace the tombstone on their next serial health probe;
/// this backstop covers endpoints that stop probing altogether.
const HEALTH_PROBE_TOMBSTONE_TTL: Duration = Duration::from_secs(5 * 60);

/// Module connection identity used in forwarding keys.
///
/// The generation is bumped every time a module connection is registered so a future restart cannot
/// accidentally reuse a stale `(connection_id, route_channel)` binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModuleEndpointId {
    pub connection_id: ConnectionId,
    pub generation: u64,
}

/// Client-local route key. A route channel is unique only within one client connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ClientRouteKey {
    pub connection_id: ConnectionId,
    pub channel: u16,
}

/// Module-local route key. A route channel is unique only within one live module endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ModuleRouteKey {
    pub endpoint: ModuleEndpointId,
    pub channel: u16,
}

#[derive(Debug)]
pub(crate) struct RouteBinding {
    pub client_connection_id: ConnectionId,
    pub client_sink: FrameSink,
    pub client_negotiated_ver: u8,
    pub client_channel: u16,
    pub client_epoch: u32,
    pub module_id: String,
    pub module_endpoint: ModuleEndpointId,
    pub module_sink: FrameSink,
    pub module_negotiated_ver: u8,
    pub module_channel: u16,
    pub module_epoch: u32,
    pub principal: Principal,
    /// Opener attributes captured at admission for daemon-side prompt policy.
    #[allow(dead_code)]
    pub harness: String,
    /// Only Callosum's exact production claim is retained; never relayed.
    #[allow(dead_code)]
    pub build_class: Option<String>,
    /// Captured at connect, carried through admission; not standing authority.
    #[allow(dead_code)]
    pub operator_app: Option<crate::operator_apps::OperatorAppStamp>,
    pub project_root: Option<ProjectRootId>,
    pub bound_at: Instant,
    pub flow: Arc<ChannelFlow>,
    /// The scope the route was admitted under, with the tag its bind was
    /// stamped at. A scope change finds the routes to close by it.
    pub scope: Option<BoundScope>,
    /// Close reasons this route's opener can decode, captured from route.open.
    pub accepts_close_reasons: Option<Vec<String>>,
    /// The opener's spawn and authority epoch when the open was attested;
    /// `None` for an opener with no supervised spawn.
    pub caller_authority: Option<AuthorityPair>,
    /// The serving spawn and its authority epoch when the route was reserved;
    /// `None` for a prefix or unsupervised target.
    pub target_authority: Option<AuthorityPair>,
}

#[cfg(debug_assertions)]
thread_local! {
    /// Forwarding guards this thread holds, counted in debug builds.
    static FORWARDING_GUARDS_HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A guard on the forwarding table's state. Debug builds count the guards
/// each thread holds, so code that must never wait while the forwarding lock
/// is held can check it with [`assert_forwarding_unlocked`].
struct InnerGuard<G>(G);

impl<G> InnerGuard<G> {
    fn new(guard: G) -> Self {
        #[cfg(debug_assertions)]
        FORWARDING_GUARDS_HELD.with(|held| held.set(held.get() + 1));
        Self(guard)
    }
}

impl<G> Drop for InnerGuard<G> {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        FORWARDING_GUARDS_HELD.with(|held| held.set(held.get().saturating_sub(1)));
    }
}

impl<G: std::ops::Deref> std::ops::Deref for InnerGuard<G> {
    type Target = G::Target;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<G: std::ops::DerefMut> std::ops::DerefMut for InnerGuard<G> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Panic in a debug build when this thread holds the forwarding lock. The
/// configuration owner's state and a spawn authority record's state are taken
/// before the forwarding lock, never under it; their lock functions call this
/// so a path that inverts the order fails in tests instead of deadlocking.
pub(crate) fn assert_forwarding_unlocked(what: &str) {
    #[cfg(debug_assertions)]
    FORWARDING_GUARDS_HELD.with(|held| {
        assert_eq!(
            held.get(),
            0,
            "{what} must not be taken while this thread holds the forwarding lock"
        );
    });
    #[cfg(not(debug_assertions))]
    let _ = what;
}

/// The spawn authority facts `route.open` hands to the relay reservation.
#[derive(Debug, Clone, Default)]
pub(crate) struct RouteAuthority {
    /// The running daemon's incarnation. The reply's `target` reports it only
    /// for a target with no spawn behind it; a spawn reports its own.
    pub(crate) incarnation: String,
    /// An optional caller pin for the target of this bind.
    pub(crate) expect_target: Option<RouteTargetPin>,
    /// The opener's spawn and epoch, captured once at admission.
    pub(crate) caller: Option<AuthorityPair>,
    /// The admitted capability deny check, for an attested opener.
    pub(crate) capability_fence: Option<CapabilityFence>,
}

#[derive(Debug)]
pub(crate) enum RouteBindReservationError {
    Forwarding(ForwardingError),
    TargetChanged {
        expected: RouteTargetPin,
        current: Option<RouteTargetPin>,
    },
}

impl From<ForwardingError> for RouteBindReservationError {
    fn from(error: ForwardingError) -> Self {
        Self::Forwarding(error)
    }
}

mod accepting_drain;
#[path = "forwarding_capability_fence.rs"]
mod capability_fence;
mod registration;
mod target_authority;

use accepting_drain::AcceptingDrain;
pub(crate) use accepting_drain::AcceptingDrainFinish;
use capability_fence::refuse_acked_bind_locked;
pub(crate) use capability_fence::CapabilityFence;
use target_authority::route_open_reply_body;

/// What the reservation found serving the route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetAuthority {
    /// A reserved-prefix child, which never reports its owner's mark.
    Prefix,
    /// A registration with no supervised spawn behind it.
    Unsupervised,
    /// A supervised spawn's own registration, at the epoch and with the mark
    /// the forwarding table had published when the endpoint was reserved.
    Spawn {
        /// The incarnation of the daemon that launched the spawn, which is
        /// not the running daemon's for a child carried across an in-place
        /// upgrade. It is the incarnation half of the spawn's pin.
        incarnation: String,
        pair: AuthorityPair,
        approved_digest: String,
        effective_digest: Option<String>,
        first_party: bool,
    },
}

/// Which digest a spawn-bound HELLO publishes for paired-device consumers.
#[derive(Debug)]
pub(crate) enum EffectiveDeclarationsDigest {
    Approved,
    Requested(String),
}

#[derive(Debug)]
struct TargetRegistration {
    record: Arc<SpawnAuthorityRecord>,
    effective: Option<EffectiveDeclarationsDigest>,
}

#[derive(Debug, Clone)]
pub(crate) enum DataRoute {
    Client(DataRouteState),
    Module(DataRouteState),
}

#[derive(Debug, Clone)]
pub(crate) enum DataRouteState {
    Bound(Arc<RouteBinding>),
    Reserved,
    EpochMismatch,
    Absent,
}

/// Which kind of peer a route GOODBYE is being delivered to. This decides what
/// happens when the GOODBYE cannot be enqueued (egress full/closed):
/// - `Client`: escalate to closing that client connection (a socket close is a
///   stronger teardown signal, and a full client egress means it is the slow
///   client we would drop anyway).
/// - `Module`: never close; deliver late instead (see
///   [`send_module_route_goodbye`]), and drop only if the module still has no
///   room after [`LATE_MODULE_GOODBYE_DEADLINE`]. A client-disconnect notifies the
///   SHARED module that one client's route is gone; closing the module on its
///   egress backpressure would tear down every co-tenant client (the exact
///   cross-tenant blast radius this never-close rule exists to prevent — observed when a
///   flooding dead client filled BOTH its own and the module's egress, so its
///   route-gone GOODBYE to the module failed and closed the shared connection).
///   subc has already removed the route from its forwarding state and drops
///   stale module frames for the released channel (see router.rs), so subc's
///   own routing is correct. The residual: under SUSTAINED module-egress
///   backpressure a module-targeted route-gone notification can be lost, which a
///   module using it for client-refcounting (e.g. AFT's session accounting)
///   would miss. This is INTENTIONALLY ACCEPTED, not a gap. A consuming module
///   must bound stale bindings with its own idle-activity reaper (last-touched
///   TTL) independent of route-gone signals — AFT does exactly this, so a lost
///   GOODBYE degrades to "the
///   binding stays warm until its idle TTL" (bounded wasted resources), never an
///   unbounded leak; disk-durable replay is unaffected. A dedicated reliable
///   module control lane was evaluated and deliberately NOT
///   built: it would add starvation-avoidance machinery to the thin core for a
///   bounded warm-resource window that is not a correctness issue. never-close
///   is the invariant that matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GoodbyeTargetKind {
    Client,
    Module,
}

#[derive(Debug, Clone)]
pub(crate) struct GoodbyeTarget {
    pub connection_id: ConnectionId,
    pub sink: FrameSink,
    pub negotiated_ver: u8,
    pub channel: u16,
    pub epoch: u32,
    pub kind: GoodbyeTargetKind,
    /// The module on the other end of the route: for a module-targeted relay
    /// the receiving module (attributing a dropped relay), for a client target
    /// the module whose route is going away (naming it when an undeliverable
    /// relay closes the client).
    pub module_id: Option<String>,
}

/// The frame a client connection's egress queue refused, for the diagnosis
/// logged when that refusal closes the connection.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UndeliveredFrame<'a> {
    /// The module on the other end of the route the frame belonged to, when known.
    pub module_id: Option<&'a str>,
    /// The refusing connection's sink, read for what its queue held.
    pub sink: &'a FrameSink,
}

/// How a route's principal appears in logs: `direct`, or `reserved:<module>`.
pub(crate) fn principal_label(principal: &Principal) -> String {
    match principal {
        Principal::Reserved { module_id } => format!("reserved:{module_id}"),
        Principal::Direct => "direct".to_string(),
        other => format!("{other:?}"),
    }
}

/// The distinct principals of the routes bound on one client connection,
/// sorted and comma-joined, or `none` when it has no bound route.
fn connection_principals_locked(inner: &ForwardingInner, connection_id: ConnectionId) -> String {
    let labels = inner
        .client_to_module
        .iter()
        .filter(|(key, _)| key.connection_id == connection_id)
        .map(|(_, route)| principal_label(&route.principal))
        .collect::<std::collections::BTreeSet<_>>();
    if labels.is_empty() {
        "none".to_string()
    } else {
        labels.into_iter().collect::<Vec<_>>().join(",")
    }
}

impl GoodbyeTarget {
    /// True only when an undeliverable GOODBYE should escalate to closing the
    /// target connection. Never escalate for module recipients.
    pub(crate) fn close_on_delivery_failure(&self) -> bool {
        matches!(self.kind, GoodbyeTargetKind::Client)
    }
}

/// How long a route GOODBYE that a module's egress queue refused keeps waiting
/// for room before it is given up and counted as dropped.
///
/// A module that stops reading for a moment (a GC pause, a long synchronous
/// handler, a reconnect herd it is still working through) should still learn
/// that the route is gone, because a module that never hears the GOODBYE keeps
/// the route and keeps sending on it for as long as its connection lives. The
/// value is the default module drain timeout: the daemon already treats that as
/// the longest it is reasonable to wait on a module that is busy but alive, and
/// a module that cannot free 21 bytes of egress in that time is wedged rather
/// than slow. Resolving each module's own configured drain timeout here would
/// need a registry lookup on a path that holds only the module's sink.
pub(crate) const LATE_MODULE_GOODBYE_DEADLINE: Duration = crate::supervise::DEFAULT_DRAIN_TIMEOUT;

/// Send a route GOODBYE to a module without ever closing the module's shared
/// connection, which would sever every other route it serves.
///
/// The frame is enqueued at once when the module's egress queue has room. When
/// it does not, a detached task waits for room (bounded by
/// [`LATE_MODULE_GOODBYE_DEADLINE`]) and sends it then. Arriving late is safe:
/// the daemon has already released the route, and module SDKs tear a route
/// down only when both the channel AND the epoch match the route installed on
/// that channel, so a late GOODBYE for a channel since reused at a newer epoch
/// is ignored. The GOODBYE is counted in `goodbye_relay_module_dropped` only
/// when the connection is closed or the deadline passes.
pub(crate) fn send_module_route_goodbye(
    counters: &DaemonCounters,
    sink: &FrameSink,
    frame: Frame,
    module_id: Option<&str>,
    context: &'static str,
) {
    let channel = frame.header.channel;
    let epoch = frame.header.epoch;
    let Err(err) = sink.try_send(frame.clone()) else {
        return;
    };
    // Waiting is pointless once the module's writer is gone, and impossible
    // outside a Tokio runtime (cleanup that runs from a destructor at shutdown).
    let runtime = match tokio::runtime::Handle::try_current() {
        Ok(runtime) if !sink.is_closed() => runtime,
        _ => {
            counters.increment_goodbye_relay_module_dropped(module_id);
            warn!(
            module_id = module_id.unwrap_or("unknown"),
            route_channel = channel,
            route_epoch = epoch,
            error = %err,
            context,
            "route GOODBYE to module dropped: module connection is closed; not closing shared module connection"
            );
            return;
        }
    };
    debug!(
        module_id = module_id.unwrap_or("unknown"),
        route_channel = channel,
        route_epoch = epoch,
        error = %err,
        context,
        "module egress queue refused route GOODBYE; delivering it once the module frees room"
    );
    let counters = counters.clone();
    let sink = sink.clone();
    let module_id = module_id.map(str::to_string);
    runtime.spawn(async move {
        let outcome = tokio::time::timeout(LATE_MODULE_GOODBYE_DEADLINE, sink.send(frame)).await;
        let why = match outcome {
            Ok(Ok(())) => {
                debug!(
                    module_id = module_id.as_deref().unwrap_or("unknown"),
                    route_channel = channel,
                    route_epoch = epoch,
                    context,
                    "late route GOODBYE delivered to module"
                );
                return;
            }
            Ok(Err(err)) => err.to_string(),
            Err(_) => format!(
                "module egress queue had no room within {LATE_MODULE_GOODBYE_DEADLINE:?}"
            ),
        };
        counters.increment_goodbye_relay_module_dropped(module_id.as_deref());
        warn!(
            module_id = module_id.as_deref().unwrap_or("unknown"),
            route_channel = channel,
            route_epoch = epoch,
            error = %why,
            context,
            "route GOODBYE to module dropped under backpressure; not closing shared module connection"
        );
    });
}

/// One route currently served by a module endpoint.
///
/// `goodbye_target` is deliberately retained alongside the census projection so
/// a draining caller can address exactly the same route set that this read
/// reports, without a second forwarding-table pass.
#[derive(Debug, Clone)]
pub(crate) struct EndpointRoute {
    pub goodbye_target: GoodbyeTarget,
    pub accepts_close_reasons: Option<Vec<String>>,
    pub principal: Principal,
    pub bound_at: Instant,
    pub draining: bool,
    /// WHY the endpoint is draining, when it is. Carried per-route so the
    /// census can answer "closing because of what" without a second lookup;
    /// `None` exactly when `draining` is false (one source: the drain map).
    pub drain_reason: Option<RouteCloseReason>,
}

/// One live route a scope change closed: both ends to send GOODBYE to, and the
/// reason for the client's `route.closed`.
#[derive(Debug, Clone)]
pub(crate) struct ScopeDrainedRoute {
    pub reason: RouteCloseReason,
    pub scope: BoundScope,
    pub module_id: String,
    pub client: GoodbyeTarget,
    pub module: GoodbyeTarget,
    pub accepts_close_reasons: Option<Vec<String>>,
}

/// One live route an authority change closed: both ends to send GOODBYE to,
/// and the route as it was recorded, for the client's `route.closed`.
#[derive(Debug, Clone)]
pub(crate) struct AuthorityClosedRoute {
    pub route: Arc<RouteBinding>,
    pub client: GoodbyeTarget,
    pub module: GoodbyeTarget,
}

#[derive(Debug)]
pub(crate) struct PendingRouteBindRelay {
    pub endpoint: ModuleEndpointId,
    pub module_sink: FrameSink,
    pub negotiated_ver: u8,
    pub client_channel: u16,
    pub client_epoch: u32,
    pub module_channel: u16,
    pub module_epoch: u32,
    pub corr: u64,
    pub receiver: oneshot::Receiver<RouteBindRelayOutcome>,
}

#[derive(Debug, Clone)]
pub(crate) struct ModuleDrainTarget {
    pub endpoint: ModuleEndpointId,
    pub sink: FrameSink,
    pub negotiated_ver: u8,
    pub abandoned_bindings: Vec<GoodbyeTarget>,
    pub excluded_subscriptions: u32,
}

/// One registered module connection, with its endpoint-bound output sink.
#[cfg(unix)]
#[derive(Debug, Clone)]
pub(crate) struct ModuleConnectionTarget {
    pub module_id: String,
    pub endpoint: ModuleEndpointId,
    pub sink: FrameSink,
    pub negotiated_ver: u8,
}

#[derive(Debug, Clone)]
pub(crate) enum RouteBindRelayOutcome {
    Accepted,
    /// The module refused the bind with its own body. Relayed to the client
    /// without the daemon-origin bit: the code and message are module-chosen,
    /// so the frame must not claim daemon authorship, even when the module
    /// picks a daemon code like `module_reloading`.
    Rejected(ErrorBody),
    /// The daemon refused the bind itself — a drain or superseded endpoint
    /// (`module_reloading`), a reply that arrived after the deadline
    /// (`module_timeout`), or a scope that ended mid-bind. Carries the
    /// daemon-origin bit because the daemon wrote it. The module may still
    /// have received the bind (a late reply, or a drain that began after it
    /// accepted); the daemon then ends that binding with a GOODBYE, so no
    /// call runs on it.
    DaemonRejected(ErrorBody),
    ModuleGone(String),
}

/// What [`ForwardingTable::cutover_candidate`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ForwardingCutover {
    /// The endpoint now in the active slot (the former candidate).
    pub promoted: ModuleEndpointId,
    /// The endpoint demoted out of the active slot, to be drained by endpoint.
    /// `None` when the incumbent's connection was already gone.
    pub incumbent: Option<ModuleEndpointId>,
}

/// What tearing down one connection released.
#[derive(Debug)]
pub(crate) struct ConnectionCleanup {
    /// Routes whose other end must be sent GOODBYE.
    pub released: Vec<GoodbyeTarget>,
    /// Pending route.bind relays to the closed module that were aborted: opens
    /// that had not been bound yet. Zero when a client connection closed.
    pub abandoned_relays: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingRelayCompletion {
    pub settled: bool,
    pub abandoned: Option<GoodbyeTarget>,
}

#[derive(Debug)]
pub(crate) struct PendingModuleControlRpc {
    pub endpoint: ModuleEndpointId,
    pub module_sink: FrameSink,
    pub negotiated_ver: u8,
    pub corr: u64,
    pub receiver: oneshot::Receiver<ModuleControlRpcOutcome>,
}

#[derive(Debug, Clone)]
pub(crate) enum ModuleControlRpcOutcome {
    RawResponse(Vec<u8>),
    Response(ModuleControlResponse),
    Rejected(ErrorBody),
    ModuleGone(String),
    MalformedResponse(String),
    UnexpectedOp { expected: String, actual: String },
    DeadlineElapsed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModuleControlRpcCompletion {
    Unknown,
    Settled,
    LateHealthAnswer {
        module_id: String,
        latency: Duration,
    },
}

#[derive(Debug)]
struct PendingModuleControlRpcEntry {
    expected_op: String,
    deadline: Instant,
    health_probe_started_at: Option<Instant>,
    sender: oneshot::Sender<ModuleControlRpcOutcome>,
}

#[derive(Debug)]
struct HealthProbeTombstone {
    expected_op: String,
    module_id: String,
    probe_started_at: Instant,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct RouteReservation {
    client_key: ClientRouteKey,
    module_key: ModuleRouteKey,
    client_epoch: u32,
    module_epoch: u32,
    project_root: Option<ProjectRootId>,
}

#[derive(Debug)]
struct PendingRouteBindRelayEntry {
    reservation: RouteReservation,
    client_sink: FrameSink,
    client_negotiated_ver: u8,
    client_permit: crate::router::EgressPermit,
    route_open_frame: Frame,
    busy_refusals: bool,
    accepts_close_reasons: Option<Vec<String>>,
    request_window: usize,
    watch_window: Option<usize>,
    principal: Principal,
    /// The scope admitted at `route.open`, with the tag captured then. Commit
    /// compares it with the published tag.
    scope: Option<BoundScope>,
    harness: String,
    build_class: Option<String>,
    operator_app: Option<crate::operator_apps::OperatorAppStamp>,
    /// The opener's spawn and epoch, captured once at `route.open` admission
    /// and never re-read; commit compares it with `spawn_epochs`.
    caller_authority: Option<AuthorityPair>,
    /// What served the reserved endpoint, read under the write lock that
    /// reserved it; commit compares a spawn's epoch with `spawn_epochs`.
    target_authority: TargetAuthority,
    /// Rechecked when the target acknowledges; see `capability_fence`.
    capability_fence: Option<CapabilityFence>,
    /// The daemon incarnation for the reply's `target` if commit rebuilds it.
    incarnation: String,
    deadline: Instant,
    /// Set once `route.open` has finished putting the route.bind on the
    /// module's egress queue. A path that drops this entry WITHOUT a module
    /// reply (client teardown, module drain, the open's own abort) sends the
    /// module a GOODBYE for the bind only when this is set, because only then
    /// is the GOODBYE guaranteed to queue behind the bind. When it is not set,
    /// the removal is recorded in `relays_released_before_enqueue` instead and
    /// `route.open` sends that GOODBYE itself once its send has completed.
    ///
    /// A module reply does not consult it: an ack proves the module received
    /// the bind, so the reply path decides about the GOODBYE on its own.
    relay_enqueued: bool,
    sender: oneshot::Sender<RouteBindRelayOutcome>,
}

/// What `mark_route_bind_relay_enqueued` found once `route.open` had put the
/// route.bind on the module's queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteBindRelayMark {
    /// The relay is still pending; later removals handle their own GOODBYE.
    Marked,
    /// The module already answered and the reply path settled the relay:
    /// it committed the route, or it refused it and sent any GOODBYE the
    /// module needed. `route.open` must send nothing.
    SettledByReply,
    /// The relay was dropped without a module reply while the bind was still
    /// being queued, so nothing has told the module to drop the binding it
    /// is about to create. `route.open` must send that GOODBYE.
    ReleasedWithoutReply,
}

#[derive(Debug, Clone)]
pub(crate) enum RouteRelease {
    Removed(GoodbyeTarget),
    Stale,
    Absent,
}

#[derive(Debug, Clone)]
pub(crate) enum RoutePollSnapshot {
    Bound {
        module_id: String,
        status: Option<String>,
    },
    Absent,
}

#[derive(Debug, Clone)]
struct ModuleConnection {
    endpoint: ModuleEndpointId,
    sink: FrameSink,
    negotiated_ver: u8,
    concurrency: Concurrency,
    // Captured at HELLO, not inferred from the id or a later prefix policy.
    verified_prefix_owner: Option<String>,
}

pub(crate) struct ModuleHelloAck<'a> {
    pub(crate) frame: crate::supervise::resume_hello::PreparedAck<'a>,
    pub(crate) verified_prefix_owner: Option<String>,
}

#[derive(Debug, Default)]
struct ForwardingInner {
    upgrade_fenced: bool,
    operator_confirms: Arc<crate::operator_confirm::OperatorConfirms>,
    daemon_draining: bool,
    #[cfg(unix)]
    daemon_shutdown_waits: HashMap<ModuleEndpointId, tokio::sync::oneshot::Sender<()>>,
    /// Whether forwarding reached quiescence during daemon shutdown, for each
    /// active endpoint present when shutdown began. A pending wait is false
    /// because it has not proved quiescence. Endpoint generations prevent a
    /// result from describing a replacement connection with the same module id.
    daemon_drain_results: HashMap<ModuleEndpointId, bool>,
    /// The ACTIVE slot: the one endpoint per module id that routing resolves.
    /// Every by-id lookup (relay reservation, drain-by-id, liveness, census,
    /// live roots, module-control RPCs) reads this map and nothing else.
    modules_by_id: HashMap<String, ModuleConnection>,
    /// The CANDIDATE slot of a blue/green swap: a second process registered
    /// under an id that already has an active endpoint. It has a full endpoint
    /// identity (so its own connection can be looked up and torn down) but no
    /// by-id lookup sees it, so nothing is routed to it until `cutover_candidate`
    /// promotes it.
    candidates_by_id: HashMap<String, ModuleConnection>,
    /// Former active endpoints demoted by `cutover_candidate`, until their
    /// connection is removed. Membership is what distinguishes an endpoint that
    /// was SUPERSEDED by a promotion (still alive, still carrying bound routes,
    /// about to be drained) from one that is merely STALE (replaced some other
    /// way, which is treated as a fault on the acking connection).
    superseded_endpoints: HashMap<ModuleEndpointId, ModuleConnection>,
    endpoint_by_connection: HashMap<ConnectionId, ModuleEndpointId>,
    module_id_by_endpoint: HashMap<ModuleEndpointId, String>,
    /// Endpoints mid-drain, keyed to the reason the drain was begun with. The
    /// value serves the census ("draining because restart"); membership alone
    /// still answers every admission-gate check.
    draining_endpoints: HashMap<ModuleEndpointId, RouteCloseReason>,
    accepting_drains: HashMap<ModuleEndpointId, AcceptingDrain>,
    closing_connections: HashSet<ConnectionId>,
    /// Pending binds check spawn liveness without keeping the spawn alive.
    spawn_connections: HashMap<ConnectionId, std::sync::Weak<crate::supervise::RegistrationSpawn>>,
    /// The spawn whose own registration each module connection is, for the
    /// reply's `target`. A prefix child's connection never has an entry.
    target_authority_by_connection: HashMap<ConnectionId, TargetRegistration>,
    spawn_approved: HashMap<SpawnKey, ApprovedDeclarations>,
    /// The authority epoch each spawn's last authority change published. A
    /// spawn with no entry is at the initial epoch. A bind whose captured
    /// caller or target epoch is older than this is refused at commit.
    spawn_epochs: HashMap<SpawnKey, u64>,
    /// The spawns whose first-party mark is raised, published by activation
    /// and withdrawn by lowering or death, for the reply's `target`.
    spawn_marks: HashSet<SpawnKey>,
    /// Spawns published dead whose `spawn_epochs` entry is kept as a
    /// tombstone. A module keeps the tombstone of its most recent death, plus
    /// those a pending bind still names, so they cannot pile up.
    dead_spawns: HashSet<SpawnKey>,
    next_generation: u64,
    reserved_client: HashMap<ClientRouteKey, ModuleRouteKey>,
    reserved_module: HashMap<ModuleRouteKey, ClientRouteKey>,
    next_client_channel: HashMap<ConnectionId, u16>,
    next_module_channel: HashMap<ModuleEndpointId, u16>,
    client_slot_epochs: HashMap<ClientRouteKey, u32>,
    module_slot_epochs: HashMap<ModuleRouteKey, u32>,
    last_published_epoch: HashMap<ClientRouteKey, u32>,
    client_to_module: HashMap<ClientRouteKey, Arc<RouteBinding>>,
    module_to_client: HashMap<ModuleRouteKey, Arc<RouteBinding>>,
    status: HashMap<(ClientRouteKey, u32), String>,
    pending_relays: HashMap<(ModuleEndpointId, u64), PendingRouteBindRelayEntry>,
    /// Pending relays removed without a module reply before `route.open`
    /// marked them enqueued. `route.open` consumes its key when it marks the
    /// relay (and sends the GOODBYE the removal could not send safely) or when
    /// it aborts, so an entry lives only while that open is mid-send.
    relays_released_before_enqueue: HashSet<(ModuleEndpointId, u64)>,
    /// Each scope's current `(scope_epoch, version)`, keyed `(owner, ref)`,
    /// published by a scope sync in the same step that changes the record. A
    /// bind commit reads it here so it never takes the scope table's lock
    /// while holding this one. Absent means the scope is not live.
    scope_tags: HashMap<(String, String), ScopeTag>,
    next_control_corr: HashMap<ModuleEndpointId, u64>,
    pending_control_rpcs: HashMap<(ModuleEndpointId, u64), PendingModuleControlRpcEntry>,
    health_probe_tombstones: HashMap<(ModuleEndpointId, u64), HealthProbeTombstone>,
}

#[derive(Debug, Clone)]
pub(crate) struct CloseReason {
    code: &'static str,
    message: String,
}

impl CloseReason {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for CloseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use upgrade::CutoverCount;
use upgrade::{close_channel, ConnectionCloseSender};
pub(crate) use upgrade::{ConnectionCloseReceiver, CutoverTask, CutoverTasks};

/// Dynamic forwarding state shared by the control plane and data-plane router.
#[derive(Debug, Default)]
pub struct ForwardingTable {
    pub(crate) upgrade_refusals: crate::control::upgrade_in_place::RefusalFlushes,
    pub(crate) upgrade_admission: crate::control::upgrade_in_place::AdmissionGate,
    #[cfg(all(test, target_os = "linux"))]
    route_commit_pause: Mutex<Option<RouteCommitPause>>,
    #[cfg(all(test, target_os = "linux"))]
    cleanup_tie_observer: Mutex<Option<oneshot::Sender<(bool, usize)>>>,
    #[cfg(all(test, target_os = "linux"))]
    cleanup_pause: Mutex<Option<RouteCommitPause>>,
    #[cfg(test)]
    policy_rebind_before_write: Mutex<Option<Arc<std::sync::Barrier>>>,
    inner: Arc<RwLock<ForwardingInner>>,
    frame_drop_warnings: Mutex<HashMap<ConnectionId, ChannelDropWarnings>>,
    #[cfg(feature = "test-support")]
    route_closing_hold: Mutex<Option<oneshot::Receiver<()>>>,
    close_registry: Mutex<HashMap<ConnectionId, ConnectionCloseSender>>,
    counters: DaemonCounters,
    /// Per-target-module bind-relay breaker state. It lives here, beside the
    /// module connections it describes, because this is where a module
    /// connection's identity is established and therefore where a stale
    /// verdict has to be discarded.
    route_bind_breakers: RouteBindBreakers,
    /// Current route.bind relays keyed by target module. Admission is shared
    /// across every client connection that points at the same endpoint.
    route_bind_concurrency: RouteBindConcurrency,
    /// Start and end of each module's `route.open` outage. Held here for the
    /// same reason as the breakers: every handler built over this table must
    /// see one outage per module, or each would log its own opening line.
    route_outages: Arc<crate::route_outage::RouteOutageTracker>,
}

#[cfg(all(test, target_os = "linux"))]
#[derive(Debug)]
struct RouteCommitPause {
    reached: oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

pub(crate) type PolicyRevocation = (Vec<EndpointRoute>, Vec<GoodbyeTarget>);

#[derive(Debug)]
struct FrameDropWarning {
    last_warned: tokio::time::Instant,
    suppressed: u64,
}

type ChannelDropWarnings = HashMap<(u16, &'static str), FrameDropWarning>;

impl ForwardingTable {
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn pause_cleanup_for_test(
        &self,
    ) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, observed) = oneshot::channel();
        let (release, paused) = std::sync::mpsc::channel();
        *self.cleanup_pause.lock().unwrap() = Some(RouteCommitPause {
            reached,
            release: paused,
        });
        (observed, release)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn observe_cleanup_tie_for_test(&self) -> oneshot::Receiver<(bool, usize)> {
        let (send, receive) = oneshot::channel();
        *self.cleanup_tie_observer.lock().unwrap() = Some(send);
        receive
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn spawn_connection_recorded_for_test(&self, connection: ConnectionId) -> bool {
        self.read_inner()
            .unwrap()
            .spawn_connections
            .contains_key(&connection)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn pause_route_commit_for_test(
        &self,
    ) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, observed) = oneshot::channel();
        let (release, paused) = std::sync::mpsc::channel();
        *self.route_commit_pause.lock().unwrap() = Some(RouteCommitPause {
            reached,
            release: paused,
        });
        (observed, release)
    }
    pub(crate) fn bind_spawn(
        &self,
        connection: ConnectionId,
        spawn: &Arc<crate::supervise::RegistrationSpawn>,
    ) -> Result<(), ForwardingError> {
        self.write_inner()?
            .spawn_connections
            .insert(connection, Arc::downgrade(spawn));
        Ok(())
    }

    /// Record that `connection` is `record`'s spawn's own module registration,
    /// so a route reserved on it reports `target.kind: spawn`.
    pub(crate) fn bind_target_authority(
        &self,
        connection: ConnectionId,
        record: Arc<SpawnAuthorityRecord>,
        effective: Option<EffectiveDeclarationsDigest>,
    ) -> Result<(), ForwardingError> {
        record.with_approved(|approved| {
            let mut inner = self.write_inner()?;
            inner.spawn_approved.insert(record.key(), approved.clone());
            inner.target_authority_by_connection.insert(
                connection,
                TargetRegistration {
                    record: record.clone(),
                    effective,
                },
            );
            Ok(())
        })
    }

    /// Undo [`Self::bind_target_authority`] for a HELLO that was refused
    /// after it: the connection is no registration of the spawn.
    pub(crate) fn unbind_target_authority(
        &self,
        connection: ConnectionId,
    ) -> Result<(), ForwardingError> {
        self.write_inner()?
            .target_authority_by_connection
            .remove(&connection);
        Ok(())
    }
    /// The spawn whose own module registration `connection` is, if any.
    pub(crate) fn target_authority_for_connection(
        &self,
        connection: ConnectionId,
    ) -> Result<Option<Arc<SpawnAuthorityRecord>>, ForwardingError> {
        Ok(self
            .read_inner()?
            .target_authority_by_connection
            .get(&connection)
            .map(|target| target.record.clone()))
    }

    /// The module connection that is `key`'s spawn's own registration.
    pub(crate) fn connection_for_spawn(
        &self,
        key: &SpawnKey,
    ) -> Result<Option<ConnectionId>, ForwardingError> {
        Ok(self
            .read_inner()?
            .target_authority_by_connection
            .iter()
            .find(|(_, target)| target.record.key() == *key)
            .map(|(connection, _)| *connection))
    }

    pub(crate) fn active_module_endpoint(
        &self,
        module_id: &str,
    ) -> Result<Option<ModuleEndpointId>, ForwardingError> {
        Ok(self
            .read_inner()?
            .modules_by_id
            .get(module_id)
            .map(|module| module.endpoint))
    }

    pub(crate) fn config_delivery_sink(
        &self,
        module: &str,
        connection: ConnectionId,
    ) -> Result<Option<FrameSink>, ForwardingError> {
        let inner = self.read_inner()?;
        Ok(inner
            .modules_by_id
            .get(module)
            .filter(|target| {
                target.endpoint.connection_id == connection
                    && !inner.closing_connections.contains(&connection)
            })
            .map(|target| target.sink.clone()))
    }

    pub(crate) fn live_project_hint_target(
        &self,
        module: &str,
        connection: ConnectionId,
    ) -> Result<Option<(FrameSink, u8)>, ForwardingError> {
        let inner = self.read_inner()?;
        if inner.closing_connections.contains(&connection) {
            return Ok(None);
        }
        Ok(inner
            .modules_by_id
            .get(module)
            .into_iter()
            .chain(inner.candidates_by_id.get(module))
            .find(|target| target.endpoint.connection_id == connection)
            .map(|target| (target.sink.clone(), target.negotiated_ver)))
    }
    /// Keep a silent route diagnosable without letting a broken peer flood logs.
    /// Epoch and direction describe the dropped frame, but do not split its limit.
    pub(crate) fn warn_frame_drop(
        &self,
        connection_id: ConnectionId,
        channel: u16,
        epoch: u32,
        direction: &'static str,
        reason: &'static str,
    ) {
        let now = tokio::time::Instant::now();
        let mut warnings = self
            .frame_drop_warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = warnings
            .entry(connection_id)
            .or_default()
            .entry((channel, reason));
        let suppressed = match entry {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let state = entry.get_mut();
                if now.saturating_duration_since(state.last_warned) < Duration::from_secs(60) {
                    state.suppressed = state.suppressed.saturating_add(1);
                    return;
                }
                state.last_warned = now;
                std::mem::take(&mut state.suppressed)
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(FrameDropWarning {
                    last_warned: now,
                    suppressed: 0,
                });
                0
            }
        };
        warn!(
            connection_id = connection_id.get(),
            channel, epoch, direction, reason, suppressed, "dropping data-plane frame"
        );
    }

    /// Install scripted operator confirmation for an in-process integration harness,
    /// without bootstrapping a daemon process. Only available with `test-support`.
    ///
    /// The script has one response per line: `approve`, `decline`, `unavailable`,
    /// `hang` (until withdrawn), or `approve when <path>` (wait for the path to
    /// exist). Unreadable or exhausted scripts fail closed. If supplied, `events`
    /// receives the provider's JSON-lines event log. `limits: None` uses
    /// [`OperatorLimits::default`](crate::operator_confirm::OperatorLimits); use
    /// `Some(OperatorLimits { queue_wait, prompt_timeout, stuck_grace })` to
    /// override the queue wait, prompt timeout and stuck-provider grace periods.
    ///
    /// The current executable's file name **must start with `ckdev-`**. Otherwise
    /// this logs a warning and keeps the OS provider, just like bootstrap.
    /// `cortexkit-test-support`'s `ckdev_binary` copies a harness executable under
    /// a qualifying name; run that copy to enable scripted confirmation. See
    /// `crates/subc-client-rs/tests/real_daemon/operator_confirm.rs` for the
    /// reference end-to-end harness.
    ///
    /// Configure the table shared by the harness's `ControlHandler` and `Router`
    /// before serving any requests. This also configures privileged confirmations
    /// that use the same table.
    ///
    /// # Panics
    ///
    /// Panics if operator-confirm processing has already started.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use std::{path::Path, sync::Arc};
    /// use subc_daemon::{ControlHandler, ForwardingTable, Registry};
    ///
    /// let registry = Arc::new(Registry::default());
    /// let forwarding = Arc::new(ForwardingTable::default());
    /// forwarding.configure_operator_script(
    ///     Path::new("operator.script"),
    ///     Some(Path::new("operator.events")),
    ///     None,
    /// );
    /// let handler = ControlHandler::with_forwarding(registry, forwarding);
    /// ```
    #[cfg(feature = "test-support")]
    pub fn configure_operator_script(
        &self,
        script: &std::path::Path,
        events: Option<&std::path::Path>,
        limits: Option<crate::operator_confirm::OperatorLimits>,
    ) {
        self.operator_confirms()
            .configure_script(script, events, limits);
    }

    /// Hold the next supervisor drain between enqueueing `module.draining` and
    /// `route.closing`, so a test can forward a response in that window. Dropping
    /// the returned sender also releases the hold, including on a test panic.
    #[cfg(feature = "test-support")]
    pub fn hold_route_closing_for_test(&self) -> oneshot::Sender<()> {
        let (release, hold) = oneshot::channel();
        *self.route_closing_hold.lock().unwrap() = Some(hold);
        release
    }

    #[cfg(feature = "test-support")]
    pub(crate) async fn wait_before_route_closing_for_test(&self) {
        let hold = self.route_closing_hold.lock().unwrap().take();
        if let Some(hold) = hold {
            let _ = hold.await;
        }
    }

    pub(crate) fn operator_confirms(&self) -> Arc<crate::operator_confirm::OperatorConfirms> {
        Arc::clone(
            &self
                .inner
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .operator_confirms,
        )
    }

    #[cfg(test)]
    pub(crate) fn inject_operator_principal(&self, key: ModuleRouteKey, principal: Principal) {
        self.alter_operator_binding_for_test(key, |binding| binding.principal = principal);
    }

    #[cfg(test)]
    pub(crate) fn alter_operator_binding_for_test(
        &self,
        key: ModuleRouteKey,
        alter: impl FnOnce(&mut RouteBinding),
    ) {
        let mut inner = self.write_inner().unwrap();
        let old = inner.module_to_client.remove(&key).unwrap();
        let client = ClientRouteKey {
            connection_id: old.client_connection_id,
            channel: old.client_channel,
        };
        inner.client_to_module.remove(&client);
        let mut binding = Arc::try_unwrap(old).expect("test binding has no outstanding readers");
        alter(&mut binding);
        let binding = Arc::new(binding);
        inner.client_to_module.insert(client, Arc::clone(&binding));
        inner.module_to_client.insert(key, binding);
    }

    /// Mutate the route without delivering its withdrawal notice, so tests can
    /// exercise the commit-point route check rather than the withdrawal path.
    #[cfg(test)]
    pub(crate) fn invalidate_operator_route_for_test(&self, key: ModuleRouteKey, stale: bool) {
        let mut inner = self.write_inner().unwrap();
        let old = inner.module_to_client.remove(&key).unwrap();
        let client = ClientRouteKey {
            connection_id: old.client_connection_id,
            channel: old.client_channel,
        };
        inner.client_to_module.remove(&client);
        if stale {
            let mut binding = Arc::try_unwrap(old).expect("no binding readers at the test pause");
            binding.module_epoch += 1;
            let binding = Arc::new(binding);
            inner.client_to_module.insert(client, binding.clone());
            inner.module_to_client.insert(key, binding);
        }
    }

    /// Keep the binding protected through confirmation admission. Route release
    /// takes the write lock and then the same confirm-state lock, so it cannot
    /// miss an admitted request or leave it waiting on a vanished route.
    pub(crate) fn with_operator_route<T>(
        &self,
        connection_id: ConnectionId,
        channel: u16,
        epoch: u32,
        admit: impl FnOnce(Option<&RouteBinding>) -> T,
    ) -> Result<T, ForwardingError> {
        self.with_operator_route_epoch(connection_id, channel, |binding| {
            admit(binding.filter(|binding| binding.module_epoch == epoch))
        })
    }

    /// Like admission, but retains a mismatched epoch so a shortcut can audit
    /// a stale channel separately from a closed one, under the same read lock.
    pub(crate) fn with_operator_route_epoch<T>(
        &self,
        connection_id: ConnectionId,
        channel: u16,
        decide: impl FnOnce(Option<&RouteBinding>) -> T,
    ) -> Result<T, ForwardingError> {
        let inner = self.read_inner()?;
        let binding = inner
            .endpoint_by_connection
            .get(&connection_id)
            .and_then(|endpoint| {
                inner.module_to_client.get(&ModuleRouteKey {
                    endpoint: *endpoint,
                    channel,
                })
            });
        Ok(decide(binding.map(Arc::as_ref)))
    }

    pub(crate) fn counters(&self) -> DaemonCounters {
        self.counters.clone()
    }

    pub(crate) fn counters_ref(&self) -> &DaemonCounters {
        &self.counters
    }

    pub(crate) fn route_bind_breakers(&self) -> RouteBindBreakers {
        self.route_bind_breakers.clone()
    }

    pub(crate) fn route_bind_concurrency(&self) -> RouteBindConcurrency {
        self.route_bind_concurrency.clone()
    }

    pub(crate) fn route_outages(&self) -> Arc<crate::route_outage::RouteOutageTracker> {
        Arc::clone(&self.route_outages)
    }

    pub(crate) fn register_connection_close(
        &self,
        connection_id: ConnectionId,
    ) -> ConnectionCloseReceiver {
        let (sender, receiver) = close_channel();
        let replaced = self
            .lock_close_registry()
            .insert(connection_id, sender)
            .is_some();
        if replaced {
            warn!(
                connection_id = connection_id.get(),
                "replaced existing connection close registration"
            );
        }
        receiver
    }

    pub(crate) fn unregister_connection_close(&self, connection_id: ConnectionId) {
        self.lock_close_registry().remove(&connection_id);
        // The read loop and its tasks have ended and connection cleanup has
        // removed its routes and pending relays. The writer may still drain.
        // A channel-0 GOODBYE preserves the connection-to-launch association
        // until that cleanup.
        if let Ok(mut inner) = self.write_inner() {
            inner.spawn_connections.remove(&connection_id);
            inner.target_authority_by_connection.remove(&connection_id);
        }
    }

    /// Close every established connection, modules and clients alike, as the
    /// last step of an announced daemon shutdown. By the time this runs each
    /// registered module has already been sent a module GOODBYE (see
    /// `Supervisor::end_children_for_daemon_shutdown`), so the EOF that follows
    /// is a planned stop; EOF with no GOODBYE before it stays reserved for a
    /// daemon that went away unannounced. Closing while the daemon is still
    /// alive lets it wait for the modules' own teardowns before it ends
    /// whatever is left.
    #[cfg(unix)]
    pub(crate) fn close_all_connections(&self, reason: &CloseReason) -> usize {
        self.lock_close_registry()
            .values_mut()
            .map(|entry| usize::from(entry.send(reason.clone())))
            .sum()
    }

    /// Every registered module connection, whichever slot it occupies (active,
    /// swap candidate, or superseded incumbent), once each. Daemon shutdown
    /// uses this to tell each of them it is a planned stop before closing it.
    #[cfg(unix)]
    pub(crate) fn module_connections(
        &self,
    ) -> Result<Vec<ModuleConnectionTarget>, ForwardingError> {
        let inner = self.read_inner()?;
        let mut seen = HashSet::new();
        Ok(inner
            .modules_by_id
            .values()
            .chain(inner.candidates_by_id.values())
            .chain(inner.superseded_endpoints.values())
            .filter(|module| seen.insert(module.endpoint))
            .map(|module| ModuleConnectionTarget {
                module_id: inner
                    .module_id_by_endpoint
                    .get(&module.endpoint)
                    .cloned()
                    .unwrap_or_default(),
                endpoint: module.endpoint,
                sink: module.sink.clone(),
                negotiated_ver: module.negotiated_ver,
            })
            .collect())
    }

    /// Ask a registered connection to close. Returns true only for the request
    /// that actually reached it; later requests for the same connection, and
    /// requests for a connection that is not registered, return false.
    pub(crate) fn request_connection_close(
        &self,
        connection_id: ConnectionId,
        reason: CloseReason,
    ) -> bool {
        let requested = self
            .lock_close_registry()
            .get_mut(&connection_id)
            .is_some_and(|sender| sender.send(reason.clone()));
        if requested {
            debug!(
                connection_id = connection_id.get(),
                close_reason = %reason,
                "requesting connection close"
            );
            true
        } else {
            debug!(
                connection_id = connection_id.get(),
                close_reason = %reason,
                "connection close request ignored for inactive connection"
            );
            false
        }
    }

    pub fn register_module_connection(
        &self,
        connection_id: ConnectionId,
        module_id: String,
        negotiated_ver: u8,
        concurrency: Concurrency,
        sink: FrameSink,
    ) -> Result<ModuleEndpointId, ForwardingError> {
        self.register_module_connection_inner(
            connection_id,
            module_id,
            negotiated_ver,
            concurrency,
            sink,
            None,
        )
    }

    /// Register a module connection and queue its HELLO_ACK as the first frame
    /// on its sink, in the same write-lock critical section that makes the
    /// endpoint visible.
    ///
    /// A module reads HELLO_ACK as the first frame after its HELLO and exits on
    /// anything else. Once the endpoint is in `modules_by_id`, a `route.open`
    /// on any other connection can queue a `route.bind` request onto this sink,
    /// so the ack must already be queued by then. Every lookup that can queue a
    /// frame for the module takes this lock, so nothing can get in ahead of it.
    ///
    /// If the ack cannot be queued (the sink is closed or full), the
    /// registration fails with nothing inserted.
    pub(crate) fn register_module_connection_acked(
        &self,
        connection_id: ConnectionId,
        module_id: String,
        negotiated_ver: u8,
        concurrency: Concurrency,
        sink: FrameSink,
        hello_ack: ModuleHelloAck<'_>,
    ) -> Result<ModuleEndpointId, ForwardingError> {
        self.register_module_connection_inner(
            connection_id,
            module_id,
            negotiated_ver,
            concurrency,
            sink,
            Some(hello_ack),
        )
    }

    fn register_module_connection_inner(
        &self,
        connection_id: ConnectionId,
        module_id: String,
        negotiated_ver: u8,
        concurrency: Concurrency,
        sink: FrameSink,
        hello_ack: Option<ModuleHelloAck<'_>>,
    ) -> Result<ModuleEndpointId, ForwardingError> {
        let verified_prefix_owner = hello_ack
            .as_ref()
            .and_then(|hello| hello.verified_prefix_owner.clone());
        let mut inner = self.register_ack(
            &sink,
            connection_id,
            hello_ack.map(|hello| hello.frame),
            |_| Ok(()),
        )?;
        self.fence_new_module_sink(&sink);

        inner.next_generation = inner.next_generation.checked_add(1).unwrap_or(1);
        let endpoint = ModuleEndpointId {
            connection_id,
            generation: inner.next_generation,
        };
        inner.endpoint_by_connection.insert(connection_id, endpoint);
        inner
            .module_id_by_endpoint
            .insert(endpoint, module_id.clone());
        inner.next_module_channel.insert(endpoint, 1);
        inner.next_control_corr.insert(endpoint, 1);
        inner.modules_by_id.insert(
            module_id.clone(),
            ModuleConnection {
                endpoint,
                sink,
                negotiated_ver,
                concurrency,
                verified_prefix_owner,
            },
        );
        drop(inner);

        // A new module connection has arrived under this id, so anything the
        // bind-relay breaker learned was learned about a process that is no
        // longer the one behind this name. See
        // `RouteBindBreakers::reset_for_new_module_connection`.
        //
        // Keyed on ARRIVAL rather than on teardown deliberately: a connection
        // going away is not evidence about anything, and a module whose
        // connection drops without coming back should keep its verdict until
        // something actually registers in its place. This also covers the
        // unclean replacements -- a module killed mid-bind, or one whose
        // connection was closing -- because registration is the single path by
        // which any module connection becomes usable.
        if let Some(discarded) = self
            .route_bind_breakers
            .reset_for_new_module_connection(&module_id)
        {
            info!(
                module_id = %module_id,
                discarded_consecutive_timeouts = discarded,
                "route.bind breaker state discarded: a new module connection replaced the process it described"
            );
        }
        Ok(endpoint)
    }

    /// Register a blue/green swap candidate for `module_id` into the candidate
    /// slot, alongside whatever endpoint is active for the id.
    ///
    /// Unlike [`Self::register_module_connection`], this never touches the
    /// active slot and never resets the bind-relay breaker: the incumbent is
    /// still the process serving the id, so what the breaker learned about it
    /// is still true. The breaker is reset at cutover instead, when the process
    /// behind the name actually changes. A second candidate for the same id is
    /// refused.
    ///
    /// Production registers candidates through
    /// [`Self::register_candidate_module_connection_acked`]; this ack-less form
    /// is for tests that build forwarding state directly.
    #[cfg(test)]
    pub(crate) fn register_candidate_module_connection(
        &self,
        connection_id: ConnectionId,
        module_id: String,
        negotiated_ver: u8,
        concurrency: Concurrency,
        sink: FrameSink,
    ) -> Result<ModuleEndpointId, ForwardingError> {
        self.register_candidate_module_connection_inner(
            connection_id,
            module_id,
            negotiated_ver,
            concurrency,
            sink,
            None,
        )
    }

    /// The swap-candidate counterpart of
    /// [`Self::register_module_connection_acked`]: the HELLO_ACK is queued on
    /// the candidate's sink before its endpoint is inserted. No by-id lookup
    /// sees a candidate, but its own connection's endpoint does become
    /// resolvable here, and at cutover it becomes routable; the ack has to be
    /// ahead of anything either can queue.
    pub(crate) fn register_candidate_module_connection_acked(
        &self,
        connection_id: ConnectionId,
        module_id: String,
        negotiated_ver: u8,
        concurrency: Concurrency,
        sink: FrameSink,
        hello_ack: crate::supervise::resume_hello::PreparedAck<'_>,
    ) -> Result<ModuleEndpointId, ForwardingError> {
        self.register_candidate_module_connection_inner(
            connection_id,
            module_id,
            negotiated_ver,
            concurrency,
            sink,
            Some(hello_ack),
        )
    }

    fn register_candidate_module_connection_inner(
        &self,
        connection_id: ConnectionId,
        module_id: String,
        negotiated_ver: u8,
        concurrency: Concurrency,
        sink: FrameSink,
        hello_ack: Option<crate::supervise::resume_hello::PreparedAck<'_>>,
    ) -> Result<ModuleEndpointId, ForwardingError> {
        let mut inner = self.register_ack(&sink, connection_id, hello_ack, |inner| {
            if inner.candidates_by_id.contains_key(&module_id) {
                return Err(ForwardingError::CandidateSlotOccupied {
                    module_id: module_id.clone(),
                });
            }
            Ok(())
        })?;
        self.fence_new_module_sink(&sink);

        inner.next_generation = inner.next_generation.checked_add(1).unwrap_or(1);
        let endpoint = ModuleEndpointId {
            connection_id,
            generation: inner.next_generation,
        };
        inner.endpoint_by_connection.insert(connection_id, endpoint);
        inner
            .module_id_by_endpoint
            .insert(endpoint, module_id.clone());
        inner.next_module_channel.insert(endpoint, 1);
        inner.next_control_corr.insert(endpoint, 1);
        inner.candidates_by_id.insert(
            module_id,
            ModuleConnection {
                endpoint,
                sink,
                negotiated_ver,
                concurrency,
                verified_prefix_owner: None,
            },
        );
        Ok(endpoint)
    }

    /// Promote `module_id`'s candidate to the active slot, in ONE forwarding
    /// write-lock critical section.
    ///
    /// That single section is the linearization point of a swap. Every relay
    /// reservation resolves the active slot under the same lock, so each one
    /// lands wholly before cutover (on the incumbent) or wholly after it (on the
    /// promoted candidate), never on a mix. A relay reserved on the incumbent
    /// before cutover can no longer commit: `commit_route_locked` requires the
    /// reservation's endpoint to be the active one, and an ack for it arriving
    /// later is answered by the superseded-endpoint arm of
    /// `complete_pending_relay` instead of ending the incumbent's connection.
    ///
    /// Both endpoints keep their identities: nothing is re-keyed, so the
    /// incumbent's bound routes and its pending correlation keys stay exactly
    /// where they are until it is drained with [`Self::begin_endpoint_drain`],
    /// using the incumbent endpoint this returns. Returns `Ok(None)` when there
    /// is no candidate for the id.
    pub(crate) fn cutover_candidate(
        &self,
        module_id: &str,
    ) -> Result<Option<ForwardingCutover>, ForwardingError> {
        let mut inner = self.write_inner()?;
        if inner.daemon_draining {
            return Err(ForwardingError::ModuleReloading {
                module_id: module_id.to_string(),
            });
        }
        let Some(candidate) = inner.candidates_by_id.remove(module_id) else {
            return Ok(None);
        };
        let promoted = candidate.endpoint;
        let incumbent = inner.modules_by_id.insert(module_id.to_string(), candidate);
        let incumbent = incumbent.map(|incumbent| {
            let endpoint = incumbent.endpoint;
            inner.superseded_endpoints.insert(endpoint, incumbent);
            endpoint
        });
        drop(inner);

        // A different process now answers for this id; see the matching reset
        // in `register_module_connection` for why a verdict about the old one
        // must not carry over.
        if let Some(discarded) = self
            .route_bind_breakers
            .reset_for_new_module_connection(module_id)
        {
            info!(
                module_id = %module_id,
                discarded_consecutive_timeouts = discarded,
                "route.bind breaker state discarded: a swap candidate was promoted over the process it described"
            );
        }
        Ok(Some(ForwardingCutover {
            promoted,
            incumbent,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn begin_route_bind_relay_for(
        &self,
        client_connection_id: ConnectionId,
        client_sink: FrameSink,
        client_negotiated_ver: u8,
        client_corr: u64,
        module_id: &str,
        principal: Principal,
        scope: Option<BoundScope>,
        project_root: Option<ProjectRootId>,
        harness: String,
        build_class: Option<String>,
        operator_app: Option<crate::operator_apps::OperatorAppStamp>,
        authority: RouteAuthority,
        deadline: Instant,
        busy_refusals: bool,
        accepts_close_reasons: Option<Vec<String>>,
    ) -> Result<PendingRouteBindRelay, RouteBindReservationError> {
        // Reserve egress capacity before taking the forwarding lock. The permit is
        // held until the bind reaches one terminal state, so an accepted bind can
        // publish its table entry and RouteOpen response in one critical section.
        // The wait spends the open's relay deadline, like the bind's own send.
        let client_permit = tokio::time::timeout_at(deadline, client_sink.reserve_owned())
            .await
            .map_err(|_| ForwardingError::RelayDeadlineElapsed)?
            .map_err(|_| ForwardingError::ClientEgressClosed {
                connection_id: client_connection_id,
            })?;
        self.begin_route_bind_relay_inner(
            client_connection_id,
            client_sink,
            client_negotiated_ver,
            client_corr,
            module_id,
            principal,
            scope,
            project_root,
            harness,
            build_class,
            operator_app,
            authority,
            deadline,
            client_permit,
            busy_refusals,
            accepts_close_reasons,
        )
    }

    #[cfg(test)]
    pub(crate) fn begin_route_bind_relay_for_test(
        &self,
        client_connection_id: ConnectionId,
        client_sink: FrameSink,
        client_corr: u64,
        module_id: &str,
    ) -> Result<PendingRouteBindRelay, ForwardingError> {
        self.begin_route_bind_relay_with_busy_for_test(
            client_connection_id,
            client_sink,
            client_corr,
            module_id,
            false,
        )
    }

    #[cfg(test)]
    pub(crate) fn begin_route_bind_relay_with_busy_for_test(
        &self,
        client_connection_id: ConnectionId,
        client_sink: FrameSink,
        client_corr: u64,
        module_id: &str,
        busy_refusals: bool,
    ) -> Result<PendingRouteBindRelay, ForwardingError> {
        let permit =
            client_sink
                .try_reserve_owned()
                .map_err(|_| ForwardingError::ClientEgressClosed {
                    connection_id: client_connection_id,
                })?;
        self.begin_route_bind_relay_inner(
            client_connection_id,
            client_sink,
            subc_protocol::PROTOCOL_VERSION,
            client_corr,
            module_id,
            Principal::Direct,
            None,
            None,
            String::new(),
            None,
            None,
            RouteAuthority::default(),
            Instant::now() + std::time::Duration::from_secs(60),
            permit,
            busy_refusals,
            None,
        )
        .map_err(|error| match error {
            RouteBindReservationError::Forwarding(error) => error,
            RouteBindReservationError::TargetChanged { .. } => {
                unreachable!("no target pin supplied")
            }
        })
    }

    pub(crate) fn begin_module_control_rpc_for(
        &self,
        module_id: &str,
        expected_op: &str,
        deadline: Instant,
    ) -> Result<PendingModuleControlRpc, ForwardingError> {
        self.begin_module_control_rpc_inner(module_id, expected_op, deadline, None, false)
    }

    pub(crate) fn begin_health_probe_rpc_for(
        &self,
        module_id: &str,
        expected_op: &str,
        probe_started_at: Instant,
        deadline: Instant,
    ) -> Result<PendingModuleControlRpc, ForwardingError> {
        self.begin_module_control_rpc_inner(
            module_id,
            expected_op,
            deadline,
            Some(probe_started_at),
            false,
        )
    }

    pub(crate) fn begin_drain_health_probe_rpc_for(
        &self,
        module_id: &str,
        expected_op: &str,
        probe_started_at: Instant,
        deadline: Instant,
    ) -> Result<PendingModuleControlRpc, ForwardingError> {
        self.begin_module_control_rpc_inner(
            module_id,
            expected_op,
            deadline,
            Some(probe_started_at),
            true,
        )
    }

    /// A health probe addressed to one endpoint, in whichever slot it is.
    ///
    /// Every other control RPC resolves the id's ACTIVE endpoint, which is how
    /// a swap candidate (not active until cutover) and a superseded incumbent
    /// (not active after it) are unreachable by them. A swap needs to probe
    /// exactly those two: the candidate before promoting it, and the incumbent
    /// for its busy gauges while it drains.
    pub(crate) fn begin_endpoint_health_probe_rpc_for(
        &self,
        endpoint: ModuleEndpointId,
        expected_op: &str,
        probe_started_at: Instant,
        deadline: Instant,
    ) -> Result<PendingModuleControlRpc, ForwardingError> {
        let inner = self.write_inner()?;
        let module = module_connection_for_endpoint_locked(&inner, endpoint)
            .cloned()
            .ok_or(ForwardingError::NoModuleConnection)?;
        let module_id = inner
            .module_id_by_endpoint
            .get(&endpoint)
            .cloned()
            .unwrap_or_default();
        // A draining incumbent is exactly what this probes for busy gauges, so
        // draining is allowed, as it is for the by-id drain probe.
        self.begin_control_rpc_locked(
            inner,
            &module_id,
            module,
            expected_op,
            deadline,
            Some(probe_started_at),
            true,
        )
    }

    fn begin_module_control_rpc_inner(
        &self,
        module_id: &str,
        expected_op: &str,
        deadline: Instant,
        health_probe_started_at: Option<Instant>,
        allow_draining: bool,
    ) -> Result<PendingModuleControlRpc, ForwardingError> {
        let inner = self.write_inner()?;
        let module = inner
            .modules_by_id
            .get(module_id)
            .cloned()
            .ok_or(ForwardingError::NoModuleConnection)?;
        self.begin_control_rpc_locked(
            inner,
            module_id,
            module,
            expected_op,
            deadline,
            health_probe_started_at,
            allow_draining,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_control_rpc_locked(
        &self,
        mut inner: InnerGuard<RwLockWriteGuard<'_, ForwardingInner>>,
        module_id: &str,
        module: ModuleConnection,
        expected_op: &str,
        deadline: Instant,
        health_probe_started_at: Option<Instant>,
        allow_draining: bool,
    ) -> Result<PendingModuleControlRpc, ForwardingError> {
        if !allow_draining && inner.draining_endpoints.contains_key(&module.endpoint) {
            return Err(ForwardingError::ModuleReloading {
                module_id: module_id.to_string(),
            });
        }
        if inner
            .closing_connections
            .contains(&module.endpoint.connection_id)
        {
            return Err(ForwardingError::ConnectionClosing {
                connection_id: module.endpoint.connection_id,
            });
        }
        if health_probe_started_at.is_some() {
            // Recurring health probes are serial per endpoint. Once the next one
            // starts, an older answer can no longer improve the current snapshot,
            // so retaining more than the newest unanswered probe has no value.
            inner
                .health_probe_tombstones
                .retain(|(endpoint, _), _| *endpoint != module.endpoint);
        }
        let corr = match inner.allocate_control_corr(module.endpoint) {
            Ok(corr) => corr,
            Err(err) => {
                drop(inner);
                self.request_connection_close(
                    module.endpoint.connection_id,
                    CloseReason::new(
                        "control_correlation_exhausted",
                        "daemon-originated channel-0 correlation space exhausted",
                    ),
                );
                return Err(err);
            }
        };
        let (sender, receiver) = oneshot::channel();
        inner.pending_control_rpcs.insert(
            (module.endpoint, corr),
            PendingModuleControlRpcEntry {
                expected_op: expected_op.to_string(),
                deadline,
                health_probe_started_at,
                sender,
            },
        );

        Ok(PendingModuleControlRpc {
            endpoint: module.endpoint,
            module_sink: module.sink,
            negotiated_ver: module.negotiated_ver,
            corr,
            receiver,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_route_bind_relay_inner(
        &self,
        client_connection_id: ConnectionId,
        client_sink: FrameSink,
        client_negotiated_ver: u8,
        client_corr: u64,
        expected_module_id: &str,
        principal: Principal,
        scope: Option<BoundScope>,
        project_root: Option<ProjectRootId>,
        harness: String,
        build_class: Option<String>,
        operator_app: Option<crate::operator_apps::OperatorAppStamp>,
        authority: RouteAuthority,
        deadline: Instant,
        client_permit: crate::router::EgressPermit,
        busy_refusals: bool,
        accepts_close_reasons: Option<Vec<String>>,
    ) -> Result<PendingRouteBindRelay, RouteBindReservationError> {
        let mut inner = self.write_inner()?;
        // HELLO and route.open can run on different tasks. Decide the role under
        // the same lock that installs endpoints and reserves client channels so
        // neither task can turn one connection into both kinds of owner.
        if inner
            .endpoint_by_connection
            .contains_key(&client_connection_id)
        {
            return Err(ForwardingError::ConnectionRoleConflict {
                connection_id: client_connection_id,
            }
            .into());
        }
        if inner.closing_connections.contains(&client_connection_id) {
            return Err(ForwardingError::ConnectionClosing {
                connection_id: client_connection_id,
            }
            .into());
        }
        let module = inner
            .modules_by_id
            .get(expected_module_id)
            .cloned()
            .ok_or(ForwardingError::NoModuleConnection)?;
        // Check the same endpoint and authority the bind will use, after the
        // wait for egress that may have overlapped a restart or swap cutover.
        let target_authority = target_authority_locked(&inner, &module);
        if let Some(expected) = authority.expect_target {
            // Compare with the spawn's own pin, not the running daemon's
            // incarnation: a child carried across an in-place upgrade keeps
            // the incarnation it was launched under, and the catalog names it
            // by that pin.
            let current = target_authority.pin();
            if current.as_ref() != Some(&expected) {
                return Err(RouteBindReservationError::TargetChanged { expected, current });
            }
        }
        if inner.draining_endpoints.contains_key(&module.endpoint) {
            return Err(ForwardingError::ModuleReloading {
                module_id: expected_module_id.to_string(),
            }
            .into());
        }
        if let Some(fence) = authority.capability_fence.as_ref() {
            if fence.target_connection != module.endpoint.connection_id {
                return Err(ForwardingError::TargetRegistrationChanged(
                    fence.registration_changed().message,
                )
                .into());
            }
        }
        if inner
            .closing_connections
            .contains(&module.endpoint.connection_id)
        {
            return Err(ForwardingError::ConnectionClosing {
                connection_id: module.endpoint.connection_id,
            }
            .into());
        }

        let corr = match inner.allocate_control_corr(module.endpoint) {
            Ok(corr) => corr,
            Err(err) => {
                drop(inner);
                self.request_connection_close(
                    module.endpoint.connection_id,
                    CloseReason::new(
                        "control_correlation_exhausted",
                        "daemon-originated channel-0 correlation space exhausted",
                    ),
                );
                return Err(err.into());
            }
        };
        let (client_channel, client_epoch, module_channel, module_epoch) =
            inner.allocate_route_slots(client_connection_id, module.endpoint)?;
        let client_key = ClientRouteKey {
            connection_id: client_connection_id,
            channel: client_channel,
        };
        let module_key = ModuleRouteKey {
            endpoint: module.endpoint,
            channel: module_channel,
        };
        let reservation = RouteReservation {
            client_key,
            module_key,
            client_epoch,
            module_epoch,
            project_root,
        };
        let response_body = route_open_reply_body(
            &ClientControlResponse::RouteOpen {
                request_window: None,
                watch_window: None,
                route_channel: client_channel,
                route_epoch: client_epoch,
            },
            &target_authority,
            &authority.incarnation,
        )?;
        let route_open_frame = Frame::build_with_version(
            client_negotiated_ver,
            FrameType::Response,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            client_corr,
            response_body,
        )
        .map_err(|err| ForwardingError::RouteOpenBuild(err.to_string()))?;
        let (sender, receiver) = oneshot::channel();
        inner.reserved_client.insert(client_key, module_key);
        inner.reserved_module.insert(module_key, client_key);
        inner.pending_relays.insert(
            (module.endpoint, corr),
            PendingRouteBindRelayEntry {
                reservation,
                client_sink,
                client_negotiated_ver,
                client_permit,
                route_open_frame,
                busy_refusals,
                accepts_close_reasons,
                request_window: window_for(&module.concurrency),
                watch_window: (busy_refusals && module.concurrency == Concurrency::ModuleManaged)
                    .then_some(DEFAULT_MODULE_MANAGED_WATCH_WINDOW),
                principal,
                scope,
                harness,
                build_class,
                operator_app,
                caller_authority: authority.caller,
                target_authority,
                capability_fence: authority.capability_fence,
                incarnation: authority.incarnation,
                deadline,
                relay_enqueued: false,
                sender,
            },
        );

        Ok(PendingRouteBindRelay {
            endpoint: module.endpoint,
            module_sink: module.sink,
            negotiated_ver: module.negotiated_ver,
            client_channel,
            client_epoch,
            module_channel,
            module_epoch,
            corr,
            receiver,
        })
    }

    /// Attach the stamp chosen for the reserved endpoint's actual registration,
    /// before the module can reply and commit the pending route.
    pub(crate) fn set_pending_operator_app(
        &self,
        endpoint: ModuleEndpointId,
        corr: u64,
        stamp: crate::operator_apps::OperatorAppStamp,
    ) -> Result<bool, ForwardingError> {
        let mut inner = self.write_inner()?;
        let Some(pending) = inner.pending_relays.get_mut(&(endpoint, corr)) else {
            return Ok(false);
        };
        pending.operator_app = Some(stamp);
        Ok(true)
    }

    /// Called by `route.open` right after the route.bind entered the module's
    /// egress queue.
    ///
    /// The module reader runs concurrently with `route.open`, so a fast module
    /// can receive the bind, ack it, and have the reader commit the route
    /// before this runs. A missing entry therefore does not mean the bind was
    /// abandoned: only a removal recorded in `relays_released_before_enqueue`
    /// does. Telling the two apart is what stops `route.open` from sending a
    /// GOODBYE for a route that was just committed.
    pub(crate) fn mark_route_bind_relay_enqueued(
        &self,
        endpoint: ModuleEndpointId,
        corr: u64,
    ) -> Result<RouteBindRelayMark, ForwardingError> {
        let mut inner = self.write_inner()?;
        if let Some(pending) = inner.pending_relays.get_mut(&(endpoint, corr)) {
            pending.relay_enqueued = true;
            return Ok(RouteBindRelayMark::Marked);
        }
        if inner
            .relays_released_before_enqueue
            .remove(&(endpoint, corr))
        {
            return Ok(RouteBindRelayMark::ReleasedWithoutReply);
        }
        Ok(RouteBindRelayMark::SettledByReply)
    }

    pub(crate) fn release_client_route(
        &self,
        client_connection_id: ConnectionId,
        client_channel: u16,
        expected_epoch: u32,
    ) -> Result<RouteRelease, ForwardingError> {
        let mut inner = self.write_inner()?;
        let release = release_client_route_locked(
            &mut inner,
            ClientRouteKey {
                connection_id: client_connection_id,
                channel: client_channel,
            },
            expected_epoch,
        );
        self.record_route_release(&release);
        Ok(release)
    }

    pub(crate) fn release_module_route(
        &self,
        module_connection_id: ConnectionId,
        module_channel: u16,
        expected_epoch: u32,
    ) -> Result<RouteRelease, ForwardingError> {
        let mut inner = self.write_inner()?;
        let Some(endpoint) = inner
            .endpoint_by_connection
            .get(&module_connection_id)
            .copied()
        else {
            return Ok(RouteRelease::Absent);
        };
        let release = release_module_route_locked(
            &mut inner,
            ModuleRouteKey {
                endpoint,
                channel: module_channel,
            },
            expected_epoch,
        );
        self.record_route_release(&release);
        Ok(release)
    }

    pub(crate) fn abort_pending_relay(
        &self,
        endpoint: ModuleEndpointId,
        corr: u64,
        outcome: RouteBindRelayOutcome,
    ) -> Result<Option<GoodbyeTarget>, ForwardingError> {
        let mut inner = self.write_inner()?;
        let Some(pending) = inner.pending_relays.remove(&(endpoint, corr)) else {
            // If another path dropped the relay while `route.open` was still
            // sending the bind, and that open is now giving up without marking
            // it (its send failed or it was cancelled), forget the record so it
            // cannot outlive the open.
            inner
                .relays_released_before_enqueue
                .remove(&(endpoint, corr));
            return Ok(None);
        };
        release_reserved_route_locked(
            &mut inner,
            pending.reservation.client_key,
            pending.reservation.module_key,
        );
        let target = pending
            .relay_enqueued
            .then(|| abandoned_route_target(&inner, &pending.reservation));
        let _ = pending.sender.send(outcome);
        Ok(target.flatten())
    }

    pub(crate) fn cancel_module_control_rpc(
        &self,
        endpoint: ModuleEndpointId,
        corr: u64,
    ) -> Result<(), ForwardingError> {
        self.write_inner()?
            .pending_control_rpcs
            .remove(&(endpoint, corr));
        Ok(())
    }

    pub(crate) fn tombstone_health_probe_rpc(
        &self,
        endpoint: ModuleEndpointId,
        corr: u64,
    ) -> Result<bool, ForwardingError> {
        let key = (endpoint, corr);
        let expires_at = Instant::now() + HEALTH_PROBE_TOMBSTONE_TTL;
        {
            let mut inner = self.write_inner()?;
            let Some(pending) = inner.pending_control_rpcs.remove(&key) else {
                return Ok(false);
            };
            let Some(probe_started_at) = pending.health_probe_started_at else {
                inner.pending_control_rpcs.insert(key, pending);
                return Ok(false);
            };
            let module_id = inner
                .module_id_by_endpoint
                .get(&endpoint)
                .cloned()
                .unwrap_or_else(|| "unknown".to_string());
            inner.health_probe_tombstones.insert(
                key,
                HealthProbeTombstone {
                    expected_op: pending.expected_op,
                    module_id,
                    probe_started_at,
                    expires_at,
                },
            );
        }
        self.schedule_health_probe_tombstone_expiration(key, expires_at);
        Ok(true)
    }

    fn schedule_health_probe_tombstone_expiration(
        &self,
        key: (ModuleEndpointId, u64),
        expires_at: Instant,
    ) {
        let inner = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            tokio::time::sleep_until(expires_at).await;
            let Some(inner) = inner.upgrade() else {
                return;
            };
            let Ok(mut inner) = inner.write() else {
                return;
            };
            let expired = inner
                .health_probe_tombstones
                .get(&key)
                .is_some_and(|tombstone| tombstone.expires_at <= Instant::now());
            if expired {
                inner.health_probe_tombstones.remove(&key);
            }
        });
    }

    pub(crate) fn complete_pending_relay(
        &self,
        connection_id: ConnectionId,
        corr: u64,
        outcome: RouteBindRelayOutcome,
    ) -> Result<PendingRelayCompletion, ForwardingError> {
        self.complete_pending_relay_fenced(connection_id, corr, outcome, |_| None)
    }

    /// Settle a route.bind reply. An accepted bind with a capability fence
    /// commits only if `fence_refusal` finds nothing wrong with it now.
    pub(crate) fn complete_pending_relay_fenced(
        &self,
        connection_id: ConnectionId,
        corr: u64,
        outcome: RouteBindRelayOutcome,
        fence_refusal: impl FnOnce(&CapabilityFence) -> Option<ErrorBody>,
    ) -> Result<PendingRelayCompletion, ForwardingError> {
        let mut inner = self.write_inner()?;
        let Some(endpoint) = inner.endpoint_by_connection.get(&connection_id).copied() else {
            return Ok(PendingRelayCompletion {
                settled: false,
                abandoned: None,
            });
        };
        let Some(pending) = inner.pending_relays.remove(&(endpoint, corr)) else {
            return Ok(PendingRelayCompletion {
                settled: false,
                abandoned: None,
            });
        };

        if Instant::now() >= pending.deadline {
            release_reserved_route_locked(
                &mut inner,
                pending.reservation.client_key,
                pending.reservation.module_key,
            );
            let abandoned = matches!(outcome, RouteBindRelayOutcome::Accepted)
                .then(|| abandoned_route_target(&inner, &pending.reservation))
                .flatten();
            let _ = pending
                .sender
                .send(RouteBindRelayOutcome::DaemonRejected(ErrorBody {
                    code: "module_timeout".to_string(),
                    message: "route.bind response arrived after its daemon deadline".to_string(),
                    detail: None,
                }));
            return Ok(PendingRelayCompletion {
                settled: true,
                abandoned,
            });
        }

        let fence_refusal = match (&outcome, &pending.capability_fence) {
            (RouteBindRelayOutcome::Accepted, Some(fence)) => fence_refusal(fence),
            _ => None,
        };
        // Read once: the scope check reads the wall clock, which can step
        // backwards, so a guard and a body that each read it could disagree.
        let scope_refusal = match (&outcome, &pending.scope) {
            (RouteBindRelayOutcome::Accepted, Some(scope)) => scope_refusal_locked(&inner, scope),
            _ => None,
        };
        // These readiness reads are not atomic with publication: a route may
        // commit after Dead. Taking a spawn transition lock here would invert
        // the publication lock order. Retirement, in one critical section,
        // stops every connection bound by the launch's claims and its own
        // registration channel from reading or sending frames, and shuts that
        // channel.
        // Once that step completes, no new request can cross the transient route
        // to or from the retired launch; connection teardown removes the route.
        match outcome {
            // Three shapes of "the client is not there to receive this route" that
            // must resolve identically: its egress is already closed, or it is
            // marked closing (its connection loop has been asked to end, but has
            // not drained yet, so the sink is still open), or its spawn is dead
            // before connection-close notifications have reached that loop.
            //
            // Only the first used to be caught here. The second fell through to
            // `commit_route_locked`, which refuses a closing client with
            // `ConnectionClosing` -- and this function is called from the MODULE
            // connection's frame handler, so that refusal ended the module's
            // connection instead of this one client's route. One dying client's
            // route.open then took down a connection carrying every other
            // client's routes to that module.
            //
            // The remedy for both is the same, which is why they share an arm:
            // give back the reserved handle pair, tell the waiting route.open the
            // route is gone, and report the module-side channel so the caller can
            // send a channel-scoped GOODBYE for the binding the module just
            // created. Nothing here touches the module connection.
            RouteBindRelayOutcome::Accepted
                if pending.client_sink.is_closed()
                    || spawn_connection_dead(
                        &inner,
                        pending.reservation.client_key.connection_id,
                    )
                    || inner
                        .closing_connections
                        .contains(&pending.reservation.client_key.connection_id) =>
            {
                let reason = if pending.client_sink.is_closed() {
                    "client egress closed before route publication"
                } else {
                    "client connection is closing before route publication"
                };
                release_reserved_route_locked(
                    &mut inner,
                    pending.reservation.client_key,
                    pending.reservation.module_key,
                );
                // Not gated on `relay_enqueued`: an ack proves the module
                // received the bind, and `route.open` sends nothing for a
                // relay a reply already settled, so this is the only GOODBYE.
                let abandoned = abandoned_route_target(&inner, &pending.reservation);
                let _ = pending
                    .sender
                    .send(RouteBindRelayOutcome::ModuleGone(reason.to_string()));
                return Ok(PendingRelayCompletion {
                    settled: true,
                    abandoned,
                });
            }
            // The endpoint that acked this bind is no longer accepting new
            // routes, for one of two reasons. Either it was the module's active
            // endpoint when this relay was reserved and a blue/green swap has
            // since promoted a candidate (the replacement process registered
            // beside it) into the active slot, superseding it; or a daemon
            // drain has gated it, and the ack arrived before the ordered module
            // drain settled pending relays. The module did nothing wrong: it
            // bound the route it was asked to bind, and the endpoint still
            // carries every other client's routes until it is drained. So the
            // ack is settled here, while the pending entry still holds the
            // client's sender and the reserved handle pair: release the pair,
            // refuse the waiting route.open with `module_reloading`, which
            // callers retry (after a swap the retry reserves on the promoted
            // endpoint), and hand back the module-side channel so the caller
            // sends one channel-scoped GOODBYE for the binding the module just
            // created. Returning an error instead would end the module
            // connection all those other routes share; nothing here touches it.
            //
            // An endpoint that stopped being active any other way is stale
            // (replaced, but not by a swap and not draining). It still falls
            // through to `commit_route_locked`, which refuses it with
            // `StaleModuleEndpoint` exactly as before swaps existed.
            RouteBindRelayOutcome::Accepted
                if inner.superseded_endpoints.contains_key(&endpoint)
                    || spawn_connection_dead(&inner, connection_id)
                    || inner.draining_endpoints.contains_key(&endpoint) =>
            {
                release_reserved_route_locked(
                    &mut inner,
                    pending.reservation.client_key,
                    pending.reservation.module_key,
                );
                // Not gated on `relay_enqueued`: an ack proves the module
                // received the bind, whether or not the enqueue mark was set.
                let abandoned = abandoned_route_target(&inner, &pending.reservation);
                let module_id = inner
                    .module_id_by_endpoint
                    .get(&endpoint)
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                let _ = pending
                    .sender
                    .send(RouteBindRelayOutcome::DaemonRejected(ErrorBody::new(
                        "module_reloading",
                        format!("module_id '{module_id}' is reloading"),
                    )));
                return Ok(PendingRelayCompletion {
                    settled: true,
                    abandoned,
                });
            }
            // The scope the open was admitted under ended or changed after
            // admission. The module bound a route under a stamp that is no
            // longer true, so it must not become routable. Settled here like
            // the superseded arm above, never as an error from
            // `commit_route_locked`, which would close the module's whole
            // connection and every other client's routes to it: release the
            // pair, answer the waiting route.open by name, and hand back the
            // module-side channel for one channel-scoped GOODBYE.
            RouteBindRelayOutcome::Accepted if scope_refusal.is_some() => {
                let refusal = scope_refusal.expect("guard checked the refusal");
                let refused = RouteBindRelayOutcome::DaemonRejected(refusal);
                return Ok(refuse_acked_bind_locked(&mut inner, pending, refused));
            }
            // The caller's or the target's authority changed after the open
            // was attested, so the attestation the module bound on is no
            // longer true. Settled like the scope arm, never as an error from
            // `commit_route_locked`, which would close the module's shared
            // connection: release the pair, refuse the open by name, and hand
            // back the module-side channel for one channel-scoped GOODBYE.
            RouteBindRelayOutcome::Accepted
                if authority_stale_locked(&inner, pending.caller_authority.as_ref())
                    || authority_stale_locked(&inner, pending.target_authority.pair()) =>
            {
                let refused = RouteBindRelayOutcome::DaemonRejected(ErrorBody::new(
                    subc_protocol::error_codes::STALE_AUTHORITY_EPOCH,
                    "the caller's or target's authority changed while the route was binding",
                ));
                return Ok(refuse_acked_bind_locked(&mut inner, pending, refused));
            }
            // The opener's capability deny check no longer holds: the target
            // now provides a capability the opener must never reach, or the
            // admitted registration is gone. Settled like the arms above.
            RouteBindRelayOutcome::Accepted if fence_refusal.is_some() => {
                let refusal = fence_refusal.expect("guard checked the refusal");
                let refused = RouteBindRelayOutcome::DaemonRejected(refusal);
                return Ok(refuse_acked_bind_locked(&mut inner, pending, refused));
            }
            RouteBindRelayOutcome::Accepted => {
                #[cfg(all(test, target_os = "linux"))]
                if let Some(pause) = self.route_commit_pause.lock().unwrap().take() {
                    let _ = pause.reached.send(());
                    pause
                        .release
                        .recv_timeout(Duration::from_secs(5))
                        .expect("test must release bind publication");
                }
                let abandoned = commit_route_locked(&mut inner, pending)?;
                return Ok(PendingRelayCompletion {
                    settled: true,
                    abandoned,
                });
            }
            terminal => {
                release_reserved_route_locked(
                    &mut inner,
                    pending.reservation.client_key,
                    pending.reservation.module_key,
                );
                let _ = pending.sender.send(terminal);
            }
        }
        Ok(PendingRelayCompletion {
            settled: true,
            abandoned: None,
        })
    }

    pub(crate) fn pending_module_control_op(
        &self,
        connection_id: ConnectionId,
        corr: u64,
    ) -> Result<Option<String>, ForwardingError> {
        let inner = self.read_inner()?;
        let Some(endpoint) = inner.endpoint_by_connection.get(&connection_id).copied() else {
            return Ok(None);
        };
        let key = (endpoint, corr);
        Ok(inner
            .pending_control_rpcs
            .get(&key)
            .map(|pending| pending.expected_op.clone())
            .or_else(|| {
                inner
                    .health_probe_tombstones
                    .get(&key)
                    .filter(|tombstone| tombstone.expires_at > Instant::now())
                    .map(|tombstone| tombstone.expected_op.clone())
            }))
    }

    pub(crate) fn complete_module_control_rpc(
        &self,
        connection_id: ConnectionId,
        corr: u64,
        actual_op: Option<&str>,
        outcome: ModuleControlRpcOutcome,
    ) -> Result<ModuleControlRpcCompletion, ForwardingError> {
        let now = Instant::now();
        let mut inner = self.write_inner()?;
        let Some(endpoint) = inner.endpoint_by_connection.get(&connection_id).copied() else {
            return Ok(ModuleControlRpcCompletion::Unknown);
        };
        let key = (endpoint, corr);
        if let Some(pending) = inner.pending_control_rpcs.remove(&key) {
            if now >= pending.deadline {
                let late_health_answer = pending.health_probe_started_at.map(|probe_started_at| {
                    ModuleControlRpcCompletion::LateHealthAnswer {
                        module_id: inner
                            .module_id_by_endpoint
                            .get(&endpoint)
                            .cloned()
                            .unwrap_or_else(|| "unknown".to_string()),
                        latency: now.saturating_duration_since(probe_started_at),
                    }
                });
                let _ = pending
                    .sender
                    .send(ModuleControlRpcOutcome::DeadlineElapsed);
                return Ok(late_health_answer.unwrap_or(ModuleControlRpcCompletion::Settled));
            }
            let outcome = match actual_op {
                Some(actual) if actual != pending.expected_op => {
                    ModuleControlRpcOutcome::UnexpectedOp {
                        expected: pending.expected_op,
                        actual: actual.to_string(),
                    }
                }
                _ => outcome,
            };
            let _ = pending.sender.send(outcome);
            return Ok(ModuleControlRpcCompletion::Settled);
        }

        let Some(tombstone) = inner.health_probe_tombstones.remove(&key) else {
            return Ok(ModuleControlRpcCompletion::Unknown);
        };
        if tombstone.expires_at <= now {
            return Ok(ModuleControlRpcCompletion::Unknown);
        }
        Ok(ModuleControlRpcCompletion::LateHealthAnswer {
            module_id: tombstone.module_id,
            latency: now.saturating_duration_since(tombstone.probe_started_at),
        })
    }

    #[cfg(test)]
    pub(crate) fn health_probe_tombstone_count(&self) -> Result<usize, ForwardingError> {
        Ok(self.read_inner()?.health_probe_tombstones.len())
    }

    #[cfg(test)]
    pub(crate) fn closing_connection_count(&self) -> Result<usize, ForwardingError> {
        Ok(self.read_inner()?.closing_connections.len())
    }

    /// Reserved-but-uncommitted route handles, counted on both index sides, so
    /// a test can assert a reservation pair was actually given back.
    #[cfg(test)]
    pub(crate) fn reserved_route_count(&self) -> Result<(usize, usize), ForwardingError> {
        let inner = self.read_inner()?;
        Ok((inner.reserved_client.len(), inner.reserved_module.len()))
    }

    pub(crate) fn module_endpoint_for_connection(
        &self,
        connection_id: ConnectionId,
    ) -> Result<Option<ModuleEndpointId>, ForwardingError> {
        Ok(self
            .read_inner()?
            .endpoint_by_connection
            .get(&connection_id)
            .copied())
    }

    /// Looks up the module registered on a data-plane connection so route-drop
    /// diagnostics name the emitter instead of only reporting a daemon total.
    pub(crate) fn module_id_for_connection(
        &self,
        connection_id: ConnectionId,
    ) -> Result<Option<String>, ForwardingError> {
        let inner = self.read_inner()?;
        Ok(inner
            .endpoint_by_connection
            .get(&connection_id)
            .and_then(|endpoint| inner.module_id_by_endpoint.get(endpoint))
            .cloned())
    }

    /// Whether the daemon ever allocated `(channel, epoch)` on this module
    /// connection. Epochs on a module channel are handed out as 1, 2, 3, ...
    /// and the last one handed out is remembered until the connection ends, so
    /// every epoch from 1 up to that one was a real route at some point. Used
    /// only on the drop path, to tell a module still sending on a route the
    /// daemon released from one sending on a route that never existed.
    pub(crate) fn module_route_epoch_was_allocated(
        &self,
        connection_id: ConnectionId,
        channel: u16,
        epoch: u32,
    ) -> Result<bool, ForwardingError> {
        let inner = self.read_inner()?;
        let Some(endpoint) = inner.endpoint_by_connection.get(&connection_id).copied() else {
            return Ok(false);
        };
        Ok(inner
            .module_slot_epochs
            .get(&ModuleRouteKey { endpoint, channel })
            .is_some_and(|last| epoch != 0 && epoch <= *last))
    }

    pub(crate) fn has_live_module_connection(
        &self,
        module_id: &str,
    ) -> Result<bool, ForwardingError> {
        Ok(self.read_inner()?.modules_by_id.contains_key(module_id))
    }

    /// Admission and route teardown share the forwarding-then-flow lock order.
    /// No asynchronous work may split validation from recording the credits.
    pub(crate) fn try_admit_request(
        &self,
        route: &Arc<RouteBinding>,
        epoch: u32,
        corr: u64,
        subscription: bool,
    ) -> Result<RequestAdmission, ForwardingError> {
        let inner = self.read_inner()?;
        if inner.upgrade_fenced {
            return Ok(RequestAdmission::DaemonUpgrade);
        }
        let key = ClientRouteKey {
            connection_id: route.client_connection_id,
            channel: route.client_channel,
        };
        if epoch != route.client_epoch
            || !inner
                .client_to_module
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, route))
        {
            return Ok(RequestAdmission::Stale);
        }
        let admission = route.flow.try_acquire_tagged(corr, subscription);
        Ok(match admission {
            RequestAdmission::Stale
                if inner
                    .draining_endpoints
                    .contains_key(&route.module_endpoint) =>
            {
                RequestAdmission::ModuleReloading
            }
            admission => admission,
        })
    }

    pub(crate) fn lookup_data_route(
        &self,
        connection_id: ConnectionId,
        channel: u16,
        epoch: u32,
    ) -> Result<DataRoute, ForwardingError> {
        let inner = self.read_inner()?;
        let state = if let Some(endpoint) =
            inner.endpoint_by_connection.get(&connection_id).copied()
        {
            let key = ModuleRouteKey { endpoint, channel };
            match inner.module_to_client.get(&key) {
                Some(route) if route.module_epoch == epoch => {
                    DataRouteState::Bound(Arc::clone(route))
                }
                Some(_) => DataRouteState::EpochMismatch,
                None if inner.reserved_module.contains_key(&key)
                    && inner.module_slot_epochs.get(&key).copied() == Some(epoch) =>
                {
                    DataRouteState::Reserved
                }
                None if inner.reserved_module.contains_key(&key) => DataRouteState::EpochMismatch,
                None => DataRouteState::Absent,
            }
        } else {
            let key = ClientRouteKey {
                connection_id,
                channel,
            };
            match inner.client_to_module.get(&key) {
                Some(route) if route.client_epoch == epoch => {
                    DataRouteState::Bound(Arc::clone(route))
                }
                Some(_) => DataRouteState::EpochMismatch,
                None if inner.reserved_client.contains_key(&key)
                    && inner.client_slot_epochs.get(&key).copied() == Some(epoch) =>
                {
                    DataRouteState::Reserved
                }
                None if inner.reserved_client.contains_key(&key) => DataRouteState::EpochMismatch,
                None => DataRouteState::Absent,
            }
        };
        Ok(
            if inner.endpoint_by_connection.contains_key(&connection_id) {
                DataRoute::Module(state)
            } else {
                DataRoute::Client(state)
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn inject_client_slot_epoch(
        &self,
        connection_id: ConnectionId,
        channel: u16,
        last_epoch: u32,
    ) {
        let mut inner = self.write_inner().expect("forwarding lock");
        inner.client_slot_epochs.insert(
            ClientRouteKey {
                connection_id,
                channel,
            },
            last_epoch,
        );
        inner.next_client_channel.insert(connection_id, channel);
    }

    #[cfg(test)]
    pub(crate) fn inject_module_slot_epoch(
        &self,
        endpoint: ModuleEndpointId,
        channel: u16,
        last_epoch: u32,
    ) {
        let mut inner = self.write_inner().expect("forwarding lock");
        inner
            .module_slot_epochs
            .insert(ModuleRouteKey { endpoint, channel }, last_epoch);
        inner.next_module_channel.insert(endpoint, channel);
    }

    #[cfg(test)]
    pub(crate) fn inject_control_corr(&self, endpoint: ModuleEndpointId, next_corr: u64) {
        self.write_inner()
            .expect("forwarding lock")
            .next_control_corr
            .insert(endpoint, next_corr);
    }

    pub(crate) fn cache_status(
        &self,
        endpoint: ModuleEndpointId,
        module_channel: u16,
        module_epoch: u32,
        status: String,
    ) -> Result<bool, ForwardingError> {
        let mut inner = self.write_inner()?;
        if !inner.module_id_by_endpoint.contains_key(&endpoint) {
            return Err(ForwardingError::StaleModuleEndpoint);
        }

        let module_key = ModuleRouteKey {
            endpoint,
            channel: module_channel,
        };
        let handle = if let Some(route) = inner.module_to_client.get(&module_key) {
            (route.module_epoch == module_epoch).then_some((
                ClientRouteKey {
                    connection_id: route.client_connection_id,
                    channel: route.client_channel,
                },
                route.client_epoch,
            ))
        } else if let Some(client_key) = inner.reserved_module.get(&module_key).copied() {
            (inner.module_slot_epochs.get(&module_key).copied() == Some(module_epoch)).then_some((
                client_key,
                inner
                    .client_slot_epochs
                    .get(&client_key)
                    .copied()
                    .unwrap_or(0),
            ))
        } else {
            None
        };

        if let Some(handle) = handle {
            inner.status.insert(handle, status);
            Ok(true)
        } else {
            debug!(
                module_channel,
                module_epoch,
                generation = endpoint.generation,
                connection_id = endpoint.connection_id.get(),
                "dropping stale status update for module route handle"
            );
            Ok(false)
        }
    }

    pub(crate) fn route_poll_snapshot(
        &self,
        client_connection_id: ConnectionId,
        client_channel: u16,
        client_epoch: u32,
    ) -> Result<RoutePollSnapshot, ForwardingError> {
        let inner = self.read_inner()?;
        let client_key = ClientRouteKey {
            connection_id: client_connection_id,
            channel: client_channel,
        };
        let Some(route) = inner.client_to_module.get(&client_key) else {
            return Ok(RoutePollSnapshot::Absent);
        };
        if route.client_epoch != client_epoch
            || !inner
                .module_id_by_endpoint
                .contains_key(&route.module_endpoint)
        {
            return Ok(RoutePollSnapshot::Absent);
        }
        Ok(RoutePollSnapshot::Bound {
            module_id: route.module_id.clone(),
            status: inner.status.get(&(client_key, client_epoch)).cloned(),
        })
    }

    pub fn active_binding_count(&self) -> Result<usize, ForwardingError> {
        Ok(self.read_inner()?.client_to_module.len())
    }

    /// How many distinct client connections hold at least one committed route,
    /// alongside the largest number of routes any single connection holds.
    ///
    /// `connected_clients` alone cannot distinguish many clients with a route
    /// each from one client accumulating hundreds, and those have opposite
    /// causes. Reading it required an out-of-band `lsof` during a live
    /// investigation, and the count of connections was mistaken for a count of
    /// client processes — which sent two of us after cleanup paths that were
    /// working correctly.
    pub fn client_route_concentration(&self) -> Result<(usize, usize), ForwardingError> {
        let inner = self.read_inner()?;
        let mut per_connection: HashMap<ConnectionId, usize> = HashMap::new();
        for key in inner.client_to_module.keys() {
            *per_connection.entry(key.connection_id).or_insert(0) += 1;
        }
        let max = per_connection.values().copied().max().unwrap_or(0);
        Ok((per_connection.len(), max))
    }

    pub fn has_route_channel(&self, route_channel: u16) -> Result<bool, ForwardingError> {
        let inner = self.read_inner()?;
        Ok(inner
            .client_to_module
            .keys()
            .any(|key| key.channel == route_channel))
    }

    /// Whether daemon-wide shutdown has begun draining all providers.
    /// `None` means normal operation; during daemon shutdown, return the
    /// endpoint's measured result, or false if no completed measurement exists.
    pub(crate) fn daemon_drain_result_for_connection(
        &self,
        connection_id: ConnectionId,
    ) -> Result<Option<bool>, ForwardingError> {
        let inner = self.read_inner()?;
        Ok(inner.daemon_draining.then(|| {
            inner
                .endpoint_by_connection
                .get(&connection_id)
                .and_then(|endpoint| inner.daemon_drain_results.get(endpoint))
                .copied()
                .unwrap_or(false)
        }))
    }

    #[cfg(unix)]
    pub(crate) fn record_daemon_drain_result(
        &self,
        endpoint: ModuleEndpointId,
        drained: bool,
    ) -> Result<(), ForwardingError> {
        let mut inner = self.write_inner()?;
        // Only update an endpoint captured at the start of daemon shutdown.
        // Teardown removes its entry, so a late wait cannot recreate the result
        // or attribute it to a replacement connection.
        if let Some(result) = inner.daemon_drain_results.get_mut(&endpoint) {
            *result = drained;
        }
        Ok(())
    }

    /// Gate every provider atomically, including registrations racing shutdown.
    /// No supervisor lock is held while taking the forwarding lock.
    #[cfg(unix)]
    pub(crate) fn begin_daemon_drain(
        &self,
    ) -> Result<Vec<(String, ModuleEndpointId)>, ForwardingError> {
        let mut inner = self.write_inner()?;
        if inner.daemon_draining {
            return Ok(Vec::new());
        }
        inner.daemon_draining = true;
        let modules = inner
            .modules_by_id
            .iter()
            .map(|(id, module)| (id.clone(), module.endpoint))
            .collect::<Vec<_>>();
        for (_, endpoint) in &modules {
            inner.daemon_drain_results.insert(*endpoint, false);
            inner
                .draining_endpoints
                .insert(*endpoint, RouteCloseReason::Restart);
        }
        // Swap candidates and superseded incumbents are not routable, but they
        // are live endpoints that could still be sent module-control work, so
        // the daemon-wide gate covers them too. Only the active endpoints are
        // returned to the supervisor for measurement, one per module id.
        let off_slot_endpoints = inner
            .candidates_by_id
            .values()
            .map(|module| module.endpoint)
            .chain(inner.superseded_endpoints.keys().copied())
            .collect::<Vec<_>>();
        for endpoint in off_slot_endpoints {
            inner
                .draining_endpoints
                .insert(endpoint, RouteCloseReason::Restart);
        }
        accepting_drain::wake_accepting_drains_for_shutdown_locked(&inner);
        Ok(modules)
    }

    /// Begin draining whatever endpoint is ACTIVE for `module_id`.
    ///
    /// After a swap's cutover the active endpoint is the promoted candidate, so
    /// this must not be used to drain the incumbent; use
    /// [`Self::begin_endpoint_drain`] with the endpoint `cutover_candidate`
    /// returned.
    pub(crate) fn begin_module_drain(
        &self,
        module_id: &str,
        reason: RouteCloseReason,
    ) -> Result<Option<ModuleDrainTarget>, ForwardingError> {
        let mut inner = self.write_inner()?;
        let Some(module) = inner.modules_by_id.get(module_id).cloned() else {
            return Ok(None);
        };
        Ok(Some(begin_drain_locked(
            &mut inner, module_id, module, reason,
        )))
    }

    /// Begin draining one specific endpoint, whichever slot it is in.
    ///
    /// This is how a swap drains its incumbent after cutover: the incumbent's
    /// endpoint is captured by `cutover_candidate`, and resolving it by module id
    /// instead would find the promoted candidate and leave neither process
    /// routable. Returns `Ok(None)` when the endpoint is no longer registered.
    pub(crate) fn begin_endpoint_drain(
        &self,
        endpoint: ModuleEndpointId,
        reason: RouteCloseReason,
    ) -> Result<Option<ModuleDrainTarget>, ForwardingError> {
        let mut inner = self.write_inner()?;
        let Some(module) = module_connection_for_endpoint_locked(&inner, endpoint).cloned() else {
            return Ok(None);
        };
        let module_id = inner
            .module_id_by_endpoint
            .get(&endpoint)
            .cloned()
            .expect("an endpoint resolved to a module connection has a module id");
        Ok(Some(begin_drain_locked(
            &mut inner, &module_id, module, reason,
        )))
    }
}

/// Mark `module`'s endpoint draining and settle everything still pending on it.
/// Shared by the by-id and by-endpoint drain entry points, which differ only in
/// how they find the endpoint.
fn begin_drain_locked(
    inner: &mut ForwardingInner,
    module_id: &str,
    module: ModuleConnection,
    reason: RouteCloseReason,
) -> ModuleDrainTarget {
    {
        let endpoint = module.endpoint;
        inner.draining_endpoints.insert(endpoint, reason);

        let flows = inner
            .client_to_module
            .values()
            .filter(|route| route.module_endpoint == endpoint)
            .map(|route| Arc::clone(&route.flow))
            .collect::<Vec<_>>();
        let excluded_subscriptions = flows
            .into_iter()
            .map(|flow| flow.begin_drain())
            .fold(0u32, u32::saturating_add);

        let pending_keys = inner
            .pending_relays
            .keys()
            .filter(|(pending_endpoint, _)| *pending_endpoint == endpoint)
            .copied()
            .collect::<Vec<_>>();
        let mut abandoned_bindings = Vec::new();
        for key in pending_keys {
            let Some(pending) = inner.pending_relays.remove(&key) else {
                continue;
            };
            release_reserved_route_locked(
                inner,
                pending.reservation.client_key,
                pending.reservation.module_key,
            );
            if pending.relay_enqueued {
                if let Some(target) = abandoned_route_target(inner, &pending.reservation) {
                    abandoned_bindings.push(target);
                }
            } else {
                // The bind may still be on its way into the module's queue;
                // a GOODBYE sent now could overtake it. `route.open` sends
                // it once its send completes.
                inner.relays_released_before_enqueue.insert(key);
            }
            let _ = pending
                .sender
                .send(RouteBindRelayOutcome::DaemonRejected(ErrorBody::new(
                    "module_reloading",
                    format!("module_id '{module_id}' is reloading"),
                )));
        }

        let pending_control_keys = inner
            .pending_control_rpcs
            .keys()
            .filter(|(pending_endpoint, _)| *pending_endpoint == endpoint)
            .copied()
            .collect::<Vec<_>>();
        for key in pending_control_keys {
            if let Some(pending) = inner.pending_control_rpcs.remove(&key) {
                let _ = pending
                    .sender
                    .send(ModuleControlRpcOutcome::ModuleGone(format!(
                        "module '{module_id}' began draining during module-control RPC"
                    )));
            }
        }

        ModuleDrainTarget {
            endpoint,
            sink: module.sink,
            negotiated_ver: module.negotiated_ver,
            abandoned_bindings,
            excluded_subscriptions,
        }
    }
}

/// What a drain that timed out was still waiting on, for the log line that
/// reports the timeout. Per-request ages are not tracked.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DrainHoldouts {
    /// Requests still counted against the drain (subscriptions flagged as
    /// such are excluded from the drain and not counted here).
    pub(crate) requests: usize,
    /// Routes holding at least one of those requests.
    pub(crate) routes: usize,
    /// Every route on the endpoint, for scale.
    pub(crate) total_routes: usize,
    /// The client connections holding the most requests, largest first, at
    /// most three: enough to name the consumer without listing every route.
    pub(crate) top_connections: Vec<(u64, usize)>,
    /// The held requests themselves, as the module saw them, so its own log
    /// can say what each one was: `(module channel, corr)`, ordered by channel
    /// then corr, at most [`DRAIN_HELD_REQUESTS_LISTED`]. The daemon never reads
    /// request bodies, so it cannot name a request's method; the module can,
    /// from the channel and corr. A request is released only when the module
    /// sends a terminal frame (Response, Error or StreamEnd) with its corr on
    /// its route, so every pair listed here is one the module ended, if at all,
    /// without sending that frame.
    pub(crate) held: Vec<(u16, u64)>,
}

/// How many held requests the drain-timeout line lists by channel and corr.
pub(crate) const DRAIN_HELD_REQUESTS_LISTED: usize = 32;

impl ForwardingTable {
    /// Summarise the requests one endpoint's drain is still waiting on.
    pub(crate) fn endpoint_drain_holdouts(
        &self,
        endpoint: ModuleEndpointId,
    ) -> Result<DrainHoldouts, ForwardingError> {
        let inner = self.read_inner()?;
        let mut holdouts = DrainHoldouts::default();
        let mut by_connection: HashMap<u64, usize> = HashMap::new();
        for (key, route) in &inner.client_to_module {
            if route.module_endpoint != endpoint {
                continue;
            }
            holdouts.total_routes += 1;
            let held = route.flow.drain_in_flight();
            if held == 0 {
                continue;
            }
            holdouts.requests += held;
            holdouts.routes += 1;
            *by_connection.entry(key.connection_id.get()).or_default() += held;
            holdouts.held.extend(
                route
                    .flow
                    .drain_held_corrs()
                    .into_iter()
                    .map(|corr| (route.module_channel, corr)),
            );
        }
        holdouts.held.sort_unstable();
        holdouts.held.truncate(DRAIN_HELD_REQUESTS_LISTED);
        let mut connections = by_connection.into_iter().collect::<Vec<_>>();
        connections.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
        connections.truncate(3);
        holdouts.top_connections = connections;
        Ok(holdouts)
    }

    pub(crate) fn endpoint_in_flight_count(
        &self,
        endpoint: ModuleEndpointId,
    ) -> Result<usize, ForwardingError> {
        let inner = self.read_inner()?;
        Ok(inner
            .client_to_module
            .values()
            .filter(|route| route.module_endpoint == endpoint)
            .map(|route| route.flow.drain_in_flight())
            .sum())
    }

    pub(crate) fn endpoint_is_draining(
        &self,
        endpoint: ModuleEndpointId,
    ) -> Result<bool, ForwardingError> {
        Ok(self
            .read_inner()?
            .draining_endpoints
            .contains_key(&endpoint))
    }

    /// Read the supervisor's drain intent for the departing connection, not
    /// the module's active slot, which may already hold a swap replacement.
    pub(crate) fn connection_has_exit_intent(
        &self,
        connection: ConnectionId,
    ) -> Result<bool, ForwardingError> {
        let inner = self.read_inner()?;
        Ok(inner
            .endpoint_by_connection
            .get(&connection)
            .is_some_and(|endpoint| {
                inner.draining_endpoints.contains_key(endpoint)
                    || inner.accepting_drains.contains_key(endpoint)
            }))
    }

    pub(crate) fn module_is_draining(&self, module_id: &str) -> Result<bool, ForwardingError> {
        let inner = self.read_inner()?;
        Ok(inner
            .modules_by_id
            .get(module_id)
            .is_some_and(|module| inner.draining_endpoints.contains_key(&module.endpoint)))
    }

    pub(crate) fn release_module_endpoint_routes(
        &self,
        endpoint: ModuleEndpointId,
    ) -> Result<Vec<GoodbyeTarget>, ForwardingError> {
        let mut inner = self.write_inner()?;
        let routes = inner
            .module_to_client
            .iter()
            .filter(|(module_key, _)| module_key.endpoint == endpoint)
            .map(|(module_key, route)| (*module_key, route.module_epoch))
            .collect::<Vec<_>>();
        let mut released = Vec::with_capacity(routes.len());
        for (module_key, epoch) in routes {
            if let RouteRelease::Removed(target) =
                release_module_route_locked(&mut inner, module_key, epoch)
            {
                released.push(target);
            }
        }
        Ok(released)
    }

    /// Revoke old bind decisions atomically, including binds still in flight.
    /// The provider stays available: its acknowledged config governs new binds.
    pub(crate) fn rebind_module_policy(
        &self,
        module_id: &str,
        expected_connection: Option<ConnectionId>,
        authorized: impl FnOnce() -> bool,
    ) -> Result<Option<PolicyRevocation>, ForwardingError> {
        #[cfg(test)]
        if let Some(hold) = self.policy_rebind_before_write.lock().unwrap().take() {
            hold.wait();
            hold.wait();
        }
        let mut inner = self.write_inner()?;
        let module = inner
            .modules_by_id
            .get(module_id)
            .cloned()
            .ok_or(ForwardingError::NoModuleConnection)?;
        if expected_connection.is_some_and(|connection| module.endpoint.connection_id != connection)
            || !authorized()
        {
            return Ok(None);
        }
        let endpoint = module.endpoint;
        if inner.draining_endpoints.contains_key(&endpoint) {
            return Err(ForwardingError::ModuleReloading {
                module_id: module_id.to_owned(),
            });
        }
        let target = begin_drain_locked(&mut inner, module_id, module, RouteCloseReason::Reload);
        let routes = endpoint_routes_locked(&inner, endpoint);
        let mut goodbyes = target.abandoned_bindings;
        for route in &routes {
            let target = &route.goodbye_target;
            if let RouteRelease::Removed(module) = release_client_route_locked(
                &mut inner,
                ClientRouteKey {
                    connection_id: target.connection_id,
                    channel: target.channel,
                },
                target.epoch,
            ) {
                goodbyes.push(module);
                goodbyes.push(target.clone());
            }
        }
        inner.draining_endpoints.remove(&endpoint);
        Ok(Some((routes, goodbyes)))
    }

    #[cfg(test)]
    pub(crate) fn pause_policy_rebind_before_write(&self, hold: Arc<std::sync::Barrier>) {
        *self.policy_rebind_before_write.lock().unwrap() = Some(hold);
    }

    #[cfg(test)]
    pub(crate) fn with_forwarding_write_lock_for_test(&self, work: impl FnOnce()) {
        let _guard = self.write_inner().unwrap();
        work();
    }

    /// Enumerate one endpoint's current routes without contacting the module.
    ///
    /// The read lock makes this safe while the endpoint drains: the returned
    /// `draining` marker describes the same table state that owns the route,
    /// rather than inferring liveness from a module that may be stopping.
    pub(crate) fn endpoint_routes(
        &self,
        endpoint: ModuleEndpointId,
    ) -> Result<Vec<EndpointRoute>, ForwardingError> {
        let inner = self.read_inner()?;
        Ok(endpoint_routes_locked(&inner, endpoint))
    }

    /// Snapshot all live endpoint route sets under one forwarding-table read lock.
    pub(crate) fn route_census(
        &self,
        module_id: Option<&str>,
    ) -> Result<Vec<(String, Vec<EndpointRoute>)>, ForwardingError> {
        let inner = self.read_inner()?;
        let mut endpoints = inner
            .modules_by_id
            .iter()
            .filter(|(id, _)| module_id.is_none_or(|requested| requested == id.as_str()))
            .map(|(id, module)| (id.clone(), module.endpoint))
            .collect::<Vec<_>>();
        endpoints.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(endpoints
            .into_iter()
            .map(|(id, endpoint)| (id, endpoint_routes_locked(&inner, endpoint)))
            .collect())
    }

    /// Snapshot only the endpoint currently routable under this module id.
    pub(crate) fn live_roots(
        &self,
        module_id: &str,
    ) -> Result<ModuleControlResponseToModule, ForwardingError> {
        let inner = self.read_inner()?;
        let endpoint = inner
            .modules_by_id
            .get(module_id)
            .map(|module| module.endpoint);
        let mut roots = BTreeMap::new();
        let mut unknown_root_bindings = 0;
        let mut total_bindings = 0;
        if let Some(endpoint) = endpoint {
            for binding in inner
                .module_to_client
                .values()
                .filter(|binding| binding.module_endpoint == endpoint)
            {
                total_bindings += 1;
                let workdir = binding
                    .scope
                    .as_ref()
                    .and_then(|scope| scope.workdir.as_deref())
                    .map(std::path::Path::new);
                if let Some(root) = &binding.project_root {
                    let entry = roots.entry(root.as_path().to_path_buf()).or_insert((0, 0));
                    entry.0 += 1;
                } else if workdir.is_none() {
                    unknown_root_bindings += 1;
                }
                if let Some(workdir) = workdir.filter(|workdir| {
                    binding.project_root.as_ref().map(ProjectRootId::as_path) != Some(*workdir)
                }) {
                    roots.entry(workdir.to_path_buf()).or_insert((0, 0)).0 += 1;
                }
            }
            for pending in inner
                .pending_relays
                .values()
                .filter(|pending| pending.reservation.module_key.endpoint == endpoint)
            {
                total_bindings += 1;
                if let Some(root) = &pending.reservation.project_root {
                    let entry = roots.entry(root.as_path().to_path_buf()).or_insert((0, 0));
                    entry.1 += 1;
                } else {
                    unknown_root_bindings += 1;
                }
            }
        }
        Ok(ModuleControlResponseToModule::LiveRoots {
            roots: roots
                .into_iter()
                .map(|(project_root, (bound, pending))| LiveRoot {
                    project_root,
                    bound,
                    pending,
                })
                .collect(),
            unknown_root_bindings,
            total_bindings,
        })
    }

    /// True if this connection already owns committed or reserved CLIENT routes.
    /// A module registers (HELLO) before serving and never opens client routes, so
    /// a connection that has client routes must not also become a module endpoint
    /// — otherwise one connection holds both client and module state and cleanup
    /// only releases one side.
    pub(crate) fn connection_has_client_routes(
        &self,
        connection_id: ConnectionId,
    ) -> Result<bool, ForwardingError> {
        let inner = self.read_inner()?;
        Ok(connection_has_client_routes_locked(&inner, connection_id))
    }

    pub(crate) fn cleanup_connection(
        &self,
        connection_id: ConnectionId,
    ) -> Result<Vec<GoodbyeTarget>, ForwardingError> {
        self.cleanup_connection_counted(connection_id)
            .map(|cleanup| cleanup.released)
    }

    /// [`Self::cleanup_connection`], also reporting how many pending
    /// route.bind relays to the closed module were aborted. That count is the
    /// `abandoned` figure of the `route.closed` push sent for a lost module
    /// connection; it is always zero for a client connection.
    pub(crate) fn cleanup_connection_counted(
        &self,
        connection_id: ConnectionId,
    ) -> Result<ConnectionCleanup, ForwardingError> {
        self.frame_drop_warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&connection_id);
        let mut inner = self.write_inner()?;
        inner.closing_connections.insert(connection_id);
        #[cfg(all(test, target_os = "linux"))]
        if let Some(pause) = self.cleanup_pause.lock().unwrap().take() {
            let _ = pause.reached.send(());
            pause
                .release
                .recv_timeout(Duration::from_secs(5))
                .expect("test must release connection cleanup");
        }
        #[cfg(all(test, target_os = "linux"))]
        if let Some(observe) = self.cleanup_tie_observer.lock().unwrap().take() {
            let pending = inner
                .pending_relays
                .values()
                .filter(|relay| relay.reservation.client_key.connection_id == connection_id)
                .count();
            let _ = observe.send((
                inner.spawn_connections.contains_key(&connection_id),
                pending,
            ));
        }
        let cleanup = if let Some(endpoint) = inner.endpoint_by_connection.remove(&connection_id) {
            remove_module_connection_locked(&mut inner, endpoint)
        } else {
            ConnectionCleanup {
                released: Self::cleanup_client_connection_locked(&mut inner, connection_id),
                abandoned_relays: 0,
            }
        };
        // The closing mark refuses new work for a connection whose teardown is
        // still pending. This is the latest point at which lifting it is safe:
        // teardown has just removed every per-connection entry above, under
        // this same write lock, so no lookup can still find live state for the
        // id; and ids come from a monotonic counter that never reissues one,
        // so the id can never name a future connection either. Keeping the
        // mark past this point only grew the set by one entry per connection
        // for the life of the daemon.
        inner.closing_connections.remove(&connection_id);
        Ok(cleanup)
    }

    fn cleanup_client_connection_locked(
        inner: &mut ForwardingInner,
        connection_id: ConnectionId,
    ) -> Vec<GoodbyeTarget> {
        let routes = inner
            .client_to_module
            .iter()
            .filter(|(key, _)| key.connection_id == connection_id)
            .map(|(key, route)| (*key, route.client_epoch))
            .collect::<Vec<_>>();
        let mut released = Vec::with_capacity(routes.len());
        for (client_key, epoch) in routes {
            if let RouteRelease::Removed(target) =
                release_client_route_locked(inner, client_key, epoch)
            {
                released.push(target);
            }
        }

        let pending_keys = inner
            .pending_relays
            .iter()
            .filter(|(_, pending)| pending.reservation.client_key.connection_id == connection_id)
            .map(|(key, _)| *key)
            .collect::<Vec<_>>();
        for key in pending_keys {
            let Some(pending) = inner.pending_relays.remove(&key) else {
                continue;
            };
            release_reserved_route_locked(
                inner,
                pending.reservation.client_key,
                pending.reservation.module_key,
            );
            if pending.relay_enqueued {
                if let Some(target) = abandoned_route_target(inner, &pending.reservation) {
                    released.push(target);
                }
            } else {
                // The bind may still be on its way into the module's queue;
                // a GOODBYE sent now could overtake it. `route.open` sends
                // it once its send completes.
                inner.relays_released_before_enqueue.insert(key);
            }
            let _ = pending.sender.send(RouteBindRelayOutcome::ModuleGone(
                "client connection closed during route.bind relay".to_string(),
            ));
        }

        let orphaned = inner
            .reserved_client
            .iter()
            .filter(|(key, _)| key.connection_id == connection_id)
            .map(|(client, module)| (*client, *module))
            .collect::<Vec<_>>();
        for (client_key, module_key) in orphaned {
            release_reserved_route_locked(inner, client_key, module_key);
        }
        inner.next_client_channel.remove(&connection_id);
        inner
            .client_slot_epochs
            .retain(|key, _| key.connection_id != connection_id);
        inner
            .last_published_epoch
            .retain(|key, _| key.connection_id != connection_id);
        inner
            .status
            .retain(|(key, _), _| key.connection_id != connection_id);

        released
    }

    /// Close a client connection whose egress queue refused a frame for the
    /// route `(connection_id, channel)` at `expected_epoch`. The whole
    /// connection closes because its queue is shared by every route on it.
    ///
    /// The first request that actually closes the connection logs one WARN with
    /// the diagnosis: which principals the connection's routes belonged to,
    /// which module's frame did not fit and on which client channel, and what
    /// the queue held at that moment.
    pub(crate) fn escalate_client_delivery_failure(
        &self,
        connection_id: ConnectionId,
        channel: u16,
        expected_epoch: u32,
        reason: CloseReason,
        undelivered: UndeliveredFrame<'_>,
    ) -> Result<bool, ForwardingError> {
        self.escalate_client_delivery_failure_diagnosed(
            connection_id,
            channel,
            expected_epoch,
            reason,
            undelivered,
            None,
        )
    }

    pub(crate) fn escalate_client_delivery_failure_diagnosed(
        &self,
        connection_id: ConnectionId,
        channel: u16,
        expected_epoch: u32,
        reason: CloseReason,
        undelivered: UndeliveredFrame<'_>,
        diagnosis: Option<&crate::router::ClientDeliveryDiagnosis>,
    ) -> Result<bool, ForwardingError> {
        let principals = {
            let mut inner = self.write_inner()?;
            let key = ClientRouteKey {
                connection_id,
                channel,
            };
            if inner.last_published_epoch.get(&key).copied() != Some(expected_epoch) {
                None
            } else {
                inner.closing_connections.insert(connection_id);
                Some(connection_principals_locked(&inner, connection_id))
            }
        };
        let Some(principals) = principals else {
            // A concurrent release can remove the epoch before escalation.
            // The frame was still lost, even though this route can no longer
            // authorize closing the shared client connection.
            self.warn_frame_drop(
                connection_id,
                channel,
                expected_epoch,
                "module_to_client",
                diagnosis
                    .map(|failure| failure.cause)
                    .unwrap_or("delivery_failed"),
            );
            return Ok(false);
        };
        let backlog = undelivered.sink.backlog();
        let close_reason = reason.to_string();
        if self.request_connection_close(connection_id, reason) {
            warn!(
                connection_id = connection_id.get(),
                principals = %principals,
                module_id = undelivered.module_id.unwrap_or("unknown"),
                client_channel = channel,
                queued_bytes = backlog.queued_bytes,
                queued_frames = backlog.queued_frames,
                frame_type = ?diagnosis.map(|failure| failure.frame_type),
                frame_flags = ?diagnosis.map(|failure| failure.flags.0),
                close_cause = diagnosis.map(|failure| failure.cause).unwrap_or("delivery_failed"),
                oldest_queued_ms = backlog
                    .oldest_age
                    .map(|age| age.as_millis() as u64)
                    .unwrap_or(0),
                close_reason = %close_reason,
                "closing client connection: its egress queue could not take a frame"
            );
        }
        Ok(true)
    }

    /// Publish the tags a scope sync changed and close the live routes its
    /// drain table selects, in one critical section.
    ///
    /// The caller holds the scope table's write lock (scope table, then this
    /// table, always). Publishing and selecting under one lock is what closes
    /// the race with a bind commit: a commit before this sees the old tag and
    /// its route is selected here like any other; a commit after it sees the
    /// new tag and is refused.
    ///
    /// Every client route index entry is scanned, which includes routes on a
    /// swap's superseded endpoint (the old process of a module being replaced
    /// blue/green, which keeps its existing routes until they drain): those
    /// stay indexed until drained, so ending a scope reaches them too.
    pub(crate) fn publish_scope_changes(
        &self,
        changes: &[ScopeTagChange],
    ) -> Result<Vec<ScopeDrainedRoute>, ForwardingError> {
        let mut inner = self.write_inner()?;
        let mut by_scope: HashMap<(&str, &str), &ScopeTagChange> = HashMap::new();
        for change in changes {
            let key = (change.owner.clone(), change.scope_ref.clone());
            match change.after {
                Some(tag) => {
                    inner.scope_tags.insert(key, tag);
                }
                None => {
                    inner.scope_tags.remove(&key);
                }
            }
            by_scope.insert((change.owner.as_str(), change.scope_ref.as_str()), change);
        }
        let mut selected = Vec::new();
        for (client_key, route) in &inner.client_to_module {
            let Some(scope) = &route.scope else {
                continue;
            };
            let Some(change) = by_scope.get(&(scope.owner.as_str(), scope.scope_ref.as_str()))
            else {
                continue;
            };
            if change.before.map(|tag| tag.scope_epoch) != Some(scope.tag.scope_epoch) {
                continue;
            }
            let reason = match &change.drain {
                ScopeDrain::Nothing => continue,
                ScopeDrain::All(reason) => *reason,
                ScopeDrain::Carriers(narrowed) => {
                    let owner = Principal::Reserved {
                        module_id: scope.owner.clone(),
                    };
                    let hit = route.principal != owner
                        && narrowed.iter().any(|(principal, allowed)| {
                            *principal == route.principal
                                && allowed
                                    .as_ref()
                                    .is_none_or(|targets| !targets.contains(&route.module_id))
                        });
                    if !hit {
                        continue;
                    }
                    RouteCloseReason::ScopeCarrierRemoved
                }
            };
            selected.push((*client_key, route.client_epoch, reason));
        }
        let mut drained = Vec::new();
        for (client_key, client_epoch, reason) in selected {
            let Some(route) = inner.client_to_module.get(&client_key).cloned() else {
                continue;
            };
            let release = release_client_route_locked(&mut inner, client_key, client_epoch);
            self.record_route_release(&release);
            if let RouteRelease::Removed(module) = release {
                drained.push(ScopeDrainedRoute {
                    reason,
                    scope: route
                        .scope
                        .clone()
                        .expect("selected scope drain has a bound scope"),
                    module_id: route.module_id.clone(),
                    client: GoodbyeTarget {
                        connection_id: route.client_connection_id,
                        sink: route.client_sink.clone(),
                        negotiated_ver: route.client_negotiated_ver,
                        channel: route.client_channel,
                        epoch: route.client_epoch,
                        kind: GoodbyeTargetKind::Client,
                        module_id: Some(route.module_id.clone()),
                    },
                    module,
                    accepts_close_reasons: route.accepts_close_reasons.clone(),
                });
            }
        }
        Ok(drained)
    }

    /// Publish a spawn's new authority epoch and release every live route
    /// whose recorded caller or target is that spawn at an older epoch, in one
    /// critical section.
    ///
    /// The caller holds the spawn's authority record state (record, then this
    /// table, always; see `SpawnAuthorityRecord::change_authority`). A bind
    /// that commits before this is selected here like any other route; one
    /// that commits after it sees the new epoch and is refused as stale.
    ///
    /// Unlike [`Self::publish_scope_changes`], every client route is scanned,
    /// scoped or not. Once a spawn is dead (`alive` false), its own mark and
    /// approved set are dropped and its epoch stays as a tombstone, so a bind
    /// still naming it is refused as stale. Another spawn of the same module
    /// is never touched: a blue/green swap candidate takes a higher spawn
    /// number than the incumbent that keeps serving beside it, so spawn order
    /// says nothing about which of them is still alive. `first_party` is the
    /// spawn's mark after the change; a lowering withdraws it here, in the
    /// same critical section as the epoch.
    pub(crate) fn publish_authority_change(
        &self,
        key: &SpawnKey,
        epoch: u64,
        alive: bool,
        first_party: bool,
    ) -> Result<Vec<AuthorityClosedRoute>, ForwardingError> {
        self.publish_approved_authority_change(key, epoch, alive, Some(first_party), None)
    }

    /// Publish changed mark or approval facts with the new epoch. `None`
    /// leaves that fact unchanged; a dead spawn always loses its mark.
    pub(crate) fn publish_approved_authority_change(
        &self,
        key: &SpawnKey,
        epoch: u64,
        alive: bool,
        first_party: Option<bool>,
        approved: Option<&ApprovedDeclarations>,
    ) -> Result<Vec<AuthorityClosedRoute>, ForwardingError> {
        let mut inner = self.write_inner()?;
        if !alive {
            inner.spawn_approved.remove(key);
            inner.dead_spawns.insert(key.clone());
            prune_dead_spawn_tombstones_locked(&mut inner, key);
        } else if let Some(approved) = approved {
            inner.spawn_approved.insert(key.clone(), approved.clone());
        }
        // A record's epoch only rises; taking the larger keeps a published
        // epoch from ever moving backwards, whatever order publications land.
        let published = inner.spawn_epochs.entry(key.clone()).or_insert(epoch);
        *published = (*published).max(epoch);
        if !alive || first_party == Some(false) {
            inner.spawn_marks.remove(key);
        } else if first_party == Some(true) {
            inner.spawn_marks.insert(key.clone());
        }
        let older = |pair: &Option<AuthorityPair>| {
            pair.as_ref()
                .is_some_and(|pair| pair.key == *key && pair.epoch < epoch)
        };
        let selected = inner
            .client_to_module
            .iter()
            .filter(|(_, route)| older(&route.caller_authority) || older(&route.target_authority))
            .map(|(client_key, route)| (*client_key, route.client_epoch))
            .collect::<Vec<_>>();
        let mut closed = Vec::new();
        for (client_key, client_epoch) in selected {
            let Some(route) = inner.client_to_module.get(&client_key).cloned() else {
                continue;
            };
            let release = release_client_route_locked(&mut inner, client_key, client_epoch);
            self.record_route_release(&release);
            if let RouteRelease::Removed(module) = release {
                closed.push(AuthorityClosedRoute {
                    client: GoodbyeTarget {
                        connection_id: route.client_connection_id,
                        sink: route.client_sink.clone(),
                        negotiated_ver: route.client_negotiated_ver,
                        channel: route.client_channel,
                        epoch: route.client_epoch,
                        kind: GoodbyeTargetKind::Client,
                        module_id: Some(route.module_id.clone()),
                    },
                    module,
                    route,
                });
            }
        }
        Ok(closed)
    }

    /// Publish a spawn's activated mark and approved set for future opens.
    /// The caller holds the spawn's authority record state. The epoch is
    /// unchanged and no route is closed: routes
    /// bound before activation keep the `first_party: false` they were
    /// attested with.
    pub(crate) fn publish_spawn_mark(
        &self,
        key: &SpawnKey,
        approved: &ApprovedDeclarations,
    ) -> Result<(), ForwardingError> {
        let mut inner = self.write_inner()?;
        inner.spawn_approved.insert(key.clone(), approved.clone());
        inner.spawn_marks.insert(key.clone());
        Ok(())
    }

    /// The epoch published for a spawn, for tests of the commit re-check.
    #[cfg(all(test, unix, feature = "test-support"))]
    pub(crate) fn published_spawn_epoch(&self, key: &SpawnKey) -> u64 {
        published_epoch_locked(&self.read_inner().unwrap(), key)
    }

    /// The caller and target authority each live route opened by `client`
    /// recorded at commit.
    #[cfg(all(test, unix, feature = "test-support"))]
    pub(crate) fn route_authority_for_test(
        &self,
        client: ConnectionId,
    ) -> Vec<(Option<AuthorityPair>, Option<AuthorityPair>)> {
        self.read_inner()
            .unwrap()
            .client_to_module
            .iter()
            .filter(|(key, _)| key.connection_id == client)
            .map(|(_, route)| {
                (
                    route.caller_authority.clone(),
                    route.target_authority.clone(),
                )
            })
            .collect()
    }

    /// The published tag of one scope, for tests of the commit re-check.
    #[cfg(test)]
    pub(crate) fn published_scope_tag(&self, owner: &str, scope_ref: &str) -> Option<ScopeTag> {
        self.read_inner()
            .ok()?
            .scope_tags
            .get(&(owner.to_string(), scope_ref.to_string()))
            .copied()
    }

    fn record_route_release(&self, release: &RouteRelease) {
        match release {
            RouteRelease::Removed(_) => self.counters.increment_route_released_epoch_fenced(),
            RouteRelease::Stale => self.counters.increment_route_release_stale_skipped(),
            RouteRelease::Absent => {}
        }
    }

    fn read_inner(
        &self,
    ) -> Result<InnerGuard<RwLockReadGuard<'_, ForwardingInner>>, ForwardingError> {
        self.inner
            .read()
            .map(InnerGuard::new)
            .map_err(|_| ForwardingError::Poisoned)
    }

    fn write_inner(
        &self,
    ) -> Result<InnerGuard<RwLockWriteGuard<'_, ForwardingInner>>, ForwardingError> {
        self.inner
            .write()
            .map(InnerGuard::new)
            .map_err(|_| ForwardingError::Poisoned)
    }

    fn lock_close_registry(&self) -> MutexGuard<'_, HashMap<ConnectionId, ConnectionCloseSender>> {
        self.close_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl ForwardingInner {
    fn allocate_route_slots(
        &mut self,
        connection_id: ConnectionId,
        endpoint: ModuleEndpointId,
    ) -> Result<(u16, u32, u16, u32), ForwardingError> {
        let client_start = *self.next_client_channel.entry(connection_id).or_insert(1);
        let mut client_channel = client_start;
        let client_channel = loop {
            let key = ClientRouteKey {
                connection_id,
                channel: client_channel,
            };
            let eligible = !self.client_to_module.contains_key(&key)
                && !self.reserved_client.contains_key(&key)
                && self.client_slot_epochs.get(&key).copied().unwrap_or(0) < u32::MAX;
            if eligible {
                break client_channel;
            }
            client_channel = next_channel(client_channel);
            if client_channel == client_start {
                return Err(ForwardingError::ClientRouteChannelExhausted { connection_id });
            }
        };

        let module_start = *self.next_module_channel.entry(endpoint).or_insert(1);
        let mut module_channel = module_start;
        let module_channel = loop {
            let key = ModuleRouteKey {
                endpoint,
                channel: module_channel,
            };
            let eligible = !self.module_to_client.contains_key(&key)
                && !self.reserved_module.contains_key(&key)
                && self.module_slot_epochs.get(&key).copied().unwrap_or(0) < u32::MAX;
            if eligible {
                break module_channel;
            }
            module_channel = next_channel(module_channel);
            if module_channel == module_start {
                return Err(ForwardingError::ModuleRouteChannelExhausted { endpoint });
            }
        };

        let client_key = ClientRouteKey {
            connection_id,
            channel: client_channel,
        };
        let module_key = ModuleRouteKey {
            endpoint,
            channel: module_channel,
        };
        let client_epoch = self
            .client_slot_epochs
            .get(&client_key)
            .copied()
            .unwrap_or(0)
            + 1;
        let module_epoch = self
            .module_slot_epochs
            .get(&module_key)
            .copied()
            .unwrap_or(0)
            + 1;
        self.client_slot_epochs.insert(client_key, client_epoch);
        self.module_slot_epochs.insert(module_key, module_epoch);
        self.next_client_channel
            .insert(connection_id, next_channel(client_channel));
        self.next_module_channel
            .insert(endpoint, next_channel(module_channel));
        Ok((client_channel, client_epoch, module_channel, module_epoch))
    }

    fn allocate_control_corr(
        &mut self,
        endpoint: ModuleEndpointId,
    ) -> Result<u64, ForwardingError> {
        let candidate = self.next_control_corr.get(&endpoint).copied().unwrap_or(1);
        if candidate == 0 {
            self.closing_connections.insert(endpoint.connection_id);
            return Err(ForwardingError::RelayCorrelationExhausted);
        }
        self.next_control_corr.insert(
            endpoint,
            if candidate == u64::MAX {
                0
            } else {
                candidate + 1
            },
        );
        Ok(candidate)
    }
}

fn connection_has_client_routes_locked(
    inner: &ForwardingInner,
    connection_id: ConnectionId,
) -> bool {
    inner
        .client_to_module
        .keys()
        .any(|key| key.connection_id == connection_id)
        || inner
            .reserved_client
            .keys()
            .any(|key| key.connection_id == connection_id)
}

fn check_module_connection_role_locked(
    inner: &ForwardingInner,
    connection_id: ConnectionId,
) -> Result<(), ForwardingError> {
    if inner.endpoint_by_connection.contains_key(&connection_id)
        || connection_has_client_routes_locked(inner, connection_id)
    {
        return Err(ForwardingError::ConnectionRoleConflict { connection_id });
    }
    Ok(())
}

fn next_channel(channel: u16) -> u16 {
    let next = channel.wrapping_add(1);
    if next == 0 {
        1
    } else {
        next
    }
}

fn endpoint_routes_locked(
    inner: &ForwardingInner,
    endpoint: ModuleEndpointId,
) -> Vec<EndpointRoute> {
    let drain_reason = inner.draining_endpoints.get(&endpoint).copied();
    let draining = drain_reason.is_some();
    let mut routes = inner
        .module_to_client
        .iter()
        .filter(|(module_key, _)| module_key.endpoint == endpoint)
        .map(|(_, route)| EndpointRoute {
            goodbye_target: GoodbyeTarget {
                connection_id: route.client_connection_id,
                sink: route.client_sink.clone(),
                negotiated_ver: route.client_negotiated_ver,
                channel: route.client_channel,
                epoch: route.client_epoch,
                kind: GoodbyeTargetKind::Client,
                module_id: Some(route.module_id.clone()),
            },
            principal: route.principal.clone(),
            accepts_close_reasons: route.accepts_close_reasons.clone(),
            bound_at: route.bound_at,
            draining,
            drain_reason,
        })
        .collect::<Vec<_>>();
    routes.sort_by_key(|route| {
        (
            route.goodbye_target.connection_id.get(),
            route.goodbye_target.channel,
            route.goodbye_target.epoch,
        )
    });
    routes
}

/// Why a bind admitted under `scope` may no longer commit: its absolute
/// deadline has passed (whether or not a sweep has published that yet), or,
/// read from the published tags, `scope_ended` when the scope is gone or at
/// another epoch, `scope_changed` (retryable) when only its content moved.
fn scope_refusal_locked(inner: &ForwardingInner, scope: &BoundScope) -> Option<ErrorBody> {
    if let Some(expired) = scope.deadline_refusal() {
        return Some(expired);
    }
    let key = (scope.owner.clone(), scope.scope_ref.clone());
    match inner.scope_tags.get(&key) {
        Some(current) if *current == scope.tag => None,
        Some(current) if current.scope_epoch == scope.tag.scope_epoch => Some(ErrorBody::new(
            subc_protocol::error_codes::SCOPE_CHANGED,
            format!(
                "scope '{}' of {} changed while the route was being bound; re-open it",
                scope.scope_ref, scope.owner
            ),
        )),
        _ => Some(ErrorBody::new(
            subc_protocol::error_codes::SCOPE_ENDED,
            format!(
                "scope '{}' of {} at scope_epoch {} ended while the route was being bound",
                scope.scope_ref, scope.owner, scope.tag.scope_epoch
            ),
        )),
    }
}

fn release_reserved_route_locked(
    inner: &mut ForwardingInner,
    client_key: ClientRouteKey,
    module_key: ModuleRouteKey,
) {
    if inner.reserved_client.get(&client_key).copied() == Some(module_key) {
        inner.reserved_client.remove(&client_key);
    }
    if inner.reserved_module.get(&module_key).copied() == Some(client_key) {
        inner.reserved_module.remove(&module_key);
    }
    inner.status.retain(|(key, _), _| *key != client_key);
}

fn release_client_route_locked(
    inner: &mut ForwardingInner,
    client_key: ClientRouteKey,
    expected_epoch: u32,
) -> RouteRelease {
    let Some(route) = inner.client_to_module.get(&client_key) else {
        return RouteRelease::Absent;
    };
    if route.client_epoch != expected_epoch {
        return RouteRelease::Stale;
    }
    let route = inner
        .client_to_module
        .remove(&client_key)
        .expect("route checked under the same forwarding lock");
    route.flow.close();
    if let Some(scope) = &route.scope {
        scope.release_bind();
    }
    inner.module_to_client.remove(&ModuleRouteKey {
        endpoint: route.module_endpoint,
        channel: route.module_channel,
    });
    inner.operator_confirms.route_closed(ModuleRouteKey {
        endpoint: route.module_endpoint,
        channel: route.module_channel,
    });
    inner.status.remove(&(client_key, expected_epoch));
    RouteRelease::Removed(GoodbyeTarget {
        connection_id: route.module_endpoint.connection_id,
        sink: route.module_sink.clone(),
        negotiated_ver: route.module_negotiated_ver,
        channel: route.module_channel,
        epoch: route.module_epoch,
        kind: GoodbyeTargetKind::Module,
        module_id: Some(route.module_id.clone()),
    })
}

fn release_module_route_locked(
    inner: &mut ForwardingInner,
    module_key: ModuleRouteKey,
    expected_epoch: u32,
) -> RouteRelease {
    let Some(route) = inner.module_to_client.get(&module_key) else {
        return RouteRelease::Absent;
    };
    if route.module_epoch != expected_epoch {
        return RouteRelease::Stale;
    }
    let route = inner
        .module_to_client
        .remove(&module_key)
        .expect("route checked under the same forwarding lock");
    inner.operator_confirms.route_closed(module_key);
    route.flow.close();
    if let Some(scope) = &route.scope {
        scope.release_bind();
    }
    let client_key = ClientRouteKey {
        connection_id: route.client_connection_id,
        channel: route.client_channel,
    };
    inner.client_to_module.remove(&client_key);
    inner.status.remove(&(client_key, route.client_epoch));
    RouteRelease::Removed(GoodbyeTarget {
        connection_id: route.client_connection_id,
        sink: route.client_sink.clone(),
        negotiated_ver: route.client_negotiated_ver,
        channel: route.client_channel,
        epoch: route.client_epoch,
        kind: GoodbyeTargetKind::Client,
        module_id: Some(route.module_id.clone()),
    })
}

fn commit_route_locked(
    inner: &mut ForwardingInner,
    mut pending: PendingRouteBindRelayEntry,
) -> Result<Option<GoodbyeTarget>, ForwardingError> {
    let reservation = pending.reservation;
    if inner
        .closing_connections
        .contains(&reservation.client_key.connection_id)
    {
        return Err(ForwardingError::ConnectionClosing {
            connection_id: reservation.client_key.connection_id,
        });
    }
    let module_id = inner
        .module_id_by_endpoint
        .get(&reservation.module_key.endpoint)
        .cloned()
        .ok_or(ForwardingError::StaleModuleEndpoint)?;
    if inner
        .draining_endpoints
        .contains_key(&reservation.module_key.endpoint)
    {
        return Err(ForwardingError::ModuleReloading { module_id });
    }
    if pending.busy_refusals {
        let body = route_open_reply_body(
            &ClientControlResponse::RouteOpen {
                route_channel: reservation.client_key.channel,
                route_epoch: reservation.client_epoch,
                request_window: Some(pending.request_window),
                watch_window: pending.watch_window,
            },
            &pending.target_authority,
            &pending.incarnation,
        )?;
        pending.route_open_frame = Frame::build_with_version(
            pending.client_negotiated_ver,
            FrameType::Response,
            pending.route_open_frame.header.flags,
            0,
            0,
            pending.route_open_frame.header.corr,
            body,
        )
        .map_err(|err| ForwardingError::RouteOpenBuild(err.to_string()))?;
    }
    if inner.reserved_client.remove(&reservation.client_key) != Some(reservation.module_key)
        || inner.reserved_module.remove(&reservation.module_key) != Some(reservation.client_key)
    {
        return Err(ForwardingError::UnknownReservation {
            client_channel: reservation.client_key.channel,
            module_channel: reservation.module_key.channel,
        });
    }
    let module = inner
        .modules_by_id
        .get(&module_id)
        .filter(|module| module.endpoint == reservation.module_key.endpoint)
        .cloned()
        .ok_or(ForwardingError::StaleModuleEndpoint)?;
    let binding = Arc::new(RouteBinding {
        client_connection_id: reservation.client_key.connection_id,
        client_sink: pending.client_sink,
        client_negotiated_ver: pending.client_negotiated_ver,
        client_channel: reservation.client_key.channel,
        client_epoch: reservation.client_epoch,
        module_id,
        module_endpoint: reservation.module_key.endpoint,
        module_sink: module.sink,
        module_negotiated_ver: module.negotiated_ver,
        module_channel: reservation.module_key.channel,
        module_epoch: reservation.module_epoch,
        principal: pending.principal,
        harness: pending.harness,
        build_class: pending.build_class,
        operator_app: pending.operator_app,
        project_root: reservation.project_root.clone(),
        bound_at: Instant::now(),
        flow: Arc::new(if pending.busy_refusals {
            ChannelFlow::with_admission(pending.request_window, true, pending.watch_window)
        } else {
            ChannelFlow::new(pending.request_window)
        }),
        scope: pending.scope,
        caller_authority: pending.caller_authority,
        target_authority: pending.target_authority.pair().cloned(),
        accepts_close_reasons: pending.accepts_close_reasons,
    });
    inner
        .client_to_module
        .insert(reservation.client_key, Arc::clone(&binding));
    inner
        .module_to_client
        .insert(reservation.module_key, Arc::clone(&binding));
    let previous_published = inner
        .last_published_epoch
        .insert(reservation.client_key, reservation.client_epoch);

    // This point is reachable only through an accepted route.bind acknowledgement.
    // Publish history before notifying the opener, so a subsequent
    // `scope.served_by` query sees the acknowledged bind.
    if let Some(scope) = &binding.scope {
        scope.record_served(&binding.module_id, module.verified_prefix_owner.as_deref());
    }

    // Sending through the reserved slot cannot fail, but it reports a receiver
    // that closed after reservation and before this locked publication point.
    // The frame is stamped and charged to the queued-byte count here, when it
    // actually enters the queue, not when the slot was reserved.
    let client_writer_closed = pending.client_permit.send(pending.route_open_frame);
    if client_writer_closed {
        // Not gated on `relay_enqueued`: only a module ack reaches this
        // commit, which proves the module holds the binding, and `route.open`
        // sends nothing for a relay a reply already settled.
        let abandoned = abandoned_route_target(inner, &reservation);
        if let Some(route) = inner.client_to_module.remove(&reservation.client_key) {
            route.flow.close();
        }
        inner.module_to_client.remove(&reservation.module_key);
        inner
            .status
            .remove(&(reservation.client_key, reservation.client_epoch));
        match previous_published {
            Some(epoch) => {
                inner
                    .last_published_epoch
                    .insert(reservation.client_key, epoch);
            }
            None => {
                inner.last_published_epoch.remove(&reservation.client_key);
            }
        }
        let _ = pending.sender.send(RouteBindRelayOutcome::ModuleGone(
            "client egress closed during route publication".to_string(),
        ));
        return Ok(abandoned);
    }

    if let Some(scope) = &binding.scope {
        scope.commit_presence();
    }
    let _ = pending.sender.send(RouteBindRelayOutcome::Accepted);
    Ok(None)
}

/// What serves `module`'s endpoint: a prefix child, a supervised spawn's own
/// registration at its published epoch, or an unsupervised registration.
fn target_authority_locked(inner: &ForwardingInner, module: &ModuleConnection) -> TargetAuthority {
    if module.verified_prefix_owner.is_some() {
        return TargetAuthority::Prefix;
    }
    match inner
        .target_authority_by_connection
        .get(&module.endpoint.connection_id)
    {
        Some(target) => {
            let key = target.record.key();
            let approved_digest = inner
                .spawn_approved
                .get(&key)
                .map(|approved| approved.digest.clone())
                .unwrap_or_else(|| ApprovedDeclarations::none_approved().digest);
            let effective_digest = target.effective.as_ref().map(|effective| match effective {
                EffectiveDeclarationsDigest::Approved => approved_digest.clone(),
                EffectiveDeclarationsDigest::Requested(digest) => digest.clone(),
            });
            TargetAuthority::Spawn {
                incarnation: target.record.incarnation().to_owned(),
                pair: AuthorityPair {
                    epoch: published_epoch_locked(inner, &key),
                    key: key.clone(),
                },
                approved_digest,
                effective_digest,
                first_party: inner.spawn_marks.contains(&key),
            }
        }
        None => TargetAuthority::Unsupervised,
    }
}

fn published_epoch_locked(inner: &ForwardingInner, key: &SpawnKey) -> u64 {
    inner
        .spawn_epochs
        .get(key)
        .copied()
        .unwrap_or(crate::spawn_authority::INITIAL_AUTHORITY_EPOCH)
}

/// Drop the epoch tombstones of `newest`'s module's earlier dead spawns that
/// no pending bind names any more. A tombstone a pending bind still names is
/// kept, so that bind is refused as stale at commit rather than compared with
/// the initial epoch an absent entry reads as. Live spawns are never in
/// `dead_spawns`, so their entries are never touched here.
fn prune_dead_spawn_tombstones_locked(inner: &mut ForwardingInner, newest: &SpawnKey) {
    let named = inner
        .pending_relays
        .values()
        .flat_map(|pending| {
            [
                pending.caller_authority.as_ref(),
                pending.target_authority.pair(),
            ]
        })
        .flatten()
        .map(|pair| pair.key.clone())
        .collect::<HashSet<_>>();
    let expired = inner
        .dead_spawns
        .iter()
        .filter(|dead| {
            dead.module_id == newest.module_id && *dead != newest && !named.contains(*dead)
        })
        .cloned()
        .collect::<Vec<_>>();
    for dead in expired {
        inner.dead_spawns.remove(&dead);
        inner.spawn_epochs.remove(&dead);
    }
}

fn authority_stale_locked(inner: &ForwardingInner, pair: Option<&AuthorityPair>) -> bool {
    pair.is_some_and(|pair| published_epoch_locked(inner, &pair.key) > pair.epoch)
}

fn spawn_connection_dead(inner: &ForwardingInner, connection: ConnectionId) -> bool {
    inner
        .spawn_connections
        .get(&connection)
        .is_some_and(|spawn| spawn.upgrade().is_none_or(|spawn| !spawn.launch_ready()))
}

/// The live module connection registered under exactly `endpoint`, whichever
/// slot holds it: active, swap candidate, or superseded incumbent.
///
/// Resolving by endpoint rather than by module id is what keeps an incumbent
/// addressable after a swap promoted a candidate over its id. An endpoint that
/// is in none of the three (a stale one, replaced without a promotion) resolves
/// to nothing, as it always has.
fn module_connection_for_endpoint_locked(
    inner: &ForwardingInner,
    endpoint: ModuleEndpointId,
) -> Option<&ModuleConnection> {
    let module_id = inner.module_id_by_endpoint.get(&endpoint)?;
    inner
        .modules_by_id
        .get(module_id)
        .filter(|module| module.endpoint == endpoint)
        .or_else(|| {
            inner
                .candidates_by_id
                .get(module_id)
                .filter(|module| module.endpoint == endpoint)
        })
        .or_else(|| inner.superseded_endpoints.get(&endpoint))
}

fn abandoned_route_target(
    inner: &ForwardingInner,
    reservation: &RouteReservation,
) -> Option<GoodbyeTarget> {
    let module_id = inner
        .module_id_by_endpoint
        .get(&reservation.module_key.endpoint)?;
    let module = module_connection_for_endpoint_locked(inner, reservation.module_key.endpoint)?;
    (module.endpoint == reservation.module_key.endpoint).then(|| GoodbyeTarget {
        connection_id: module.endpoint.connection_id,
        sink: module.sink.clone(),
        negotiated_ver: module.negotiated_ver,
        channel: reservation.module_key.channel,
        epoch: reservation.module_epoch,
        kind: GoodbyeTargetKind::Module,
        module_id: Some(module_id.clone()),
    })
}

fn remove_module_connection_locked(
    inner: &mut ForwardingInner,
    endpoint: ModuleEndpointId,
) -> ConnectionCleanup {
    // Commit the disconnect before its routes are released, so their teardown
    // cannot replace module_closed with route_closed.
    inner.operator_confirms.module_closed(endpoint);
    inner.draining_endpoints.remove(&endpoint);
    inner.accepting_drains.remove(&endpoint);
    #[cfg(unix)]
    inner.daemon_shutdown_waits.remove(&endpoint);
    inner.daemon_drain_results.remove(&endpoint);
    let module_id = inner.module_id_by_endpoint.remove(&endpoint);
    if let Some(module_id) = module_id.as_ref() {
        if inner
            .modules_by_id
            .get(module_id)
            .is_some_and(|module| module.endpoint == endpoint)
        {
            inner.modules_by_id.remove(module_id);
        }
        if inner
            .candidates_by_id
            .get(module_id)
            .is_some_and(|module| module.endpoint == endpoint)
        {
            inner.candidates_by_id.remove(module_id);
        }
    }
    inner.superseded_endpoints.remove(&endpoint);
    inner.endpoint_by_connection.remove(&endpoint.connection_id);
    inner.next_module_channel.remove(&endpoint);
    inner.next_control_corr.remove(&endpoint);
    inner
        .health_probe_tombstones
        .retain(|(pending_endpoint, _), _| *pending_endpoint != endpoint);
    inner
        .module_slot_epochs
        .retain(|key, _| key.endpoint != endpoint);
    let reserved_module_keys: Vec<ModuleRouteKey> = inner
        .reserved_module
        .keys()
        .filter(|module_key| module_key.endpoint == endpoint)
        .copied()
        .collect();
    for module_key in reserved_module_keys {
        if let Some(client_key) = inner.reserved_module.get(&module_key).copied() {
            release_reserved_route_locked(inner, client_key, module_key);
        }
    }

    let pending_keys: Vec<_> = inner
        .pending_relays
        .keys()
        .filter(|(pending_endpoint, _)| *pending_endpoint == endpoint)
        .copied()
        .collect();
    let pending: Vec<_> = pending_keys
        .into_iter()
        .filter_map(|key| {
            inner
                .pending_relays
                .remove(&key)
                .map(|pending| (key, pending))
        })
        .collect();
    let abandoned_relays = u32::try_from(pending.len()).unwrap_or(u32::MAX);
    for (key, pending) in pending {
        // Recorded like every other removal without a reply, so a `route.open`
        // still sending the bind learns the relay was released rather than
        // settled by the module.
        if !pending.relay_enqueued {
            inner.relays_released_before_enqueue.insert(key);
        }
        let module_label = module_id.as_deref().unwrap_or("unknown");
        let _ = pending
            .sender
            .send(RouteBindRelayOutcome::ModuleGone(format!(
                "module '{module_label}' connection closed during route.bind relay"
            )));
    }

    let pending_control_keys: Vec<_> = inner
        .pending_control_rpcs
        .keys()
        .filter(|(pending_endpoint, _)| *pending_endpoint == endpoint)
        .copied()
        .collect();
    let pending_control: Vec<_> = pending_control_keys
        .into_iter()
        .filter_map(|key| inner.pending_control_rpcs.remove(&key))
        .collect();
    for pending in pending_control {
        let module_label = module_id.as_deref().unwrap_or("unknown");
        let _ = pending
            .sender
            .send(ModuleControlRpcOutcome::ModuleGone(format!(
                "module '{module_label}' connection closed during module-control RPC"
            )));
    }

    let module_routes = inner
        .module_to_client
        .iter()
        .filter(|(module_key, _)| module_key.endpoint == endpoint)
        .map(|(module_key, route)| (*module_key, route.module_epoch))
        .collect::<Vec<_>>();
    let mut released = Vec::with_capacity(module_routes.len());
    for (module_key, epoch) in module_routes {
        if let RouteRelease::Removed(target) = release_module_route_locked(inner, module_key, epoch)
        {
            released.push(target);
        }
    }
    ConnectionCleanup {
        released,
        abandoned_relays,
    }
}

mod credit_ledger;
mod stalled_cancels;
use credit_ledger::CreditLedger;
pub(crate) use stalled_cancels::StalledCancels;

#[derive(Debug, Default)]
struct ChannelFlowState {
    closed: bool,
    credits: CreditLedger,
    last_busy_warn: Option<tokio::time::Instant>,
    /// Requests whose client delivery ended with `frame_too_large` while the
    /// module may still be running them; see `refused_streams`.
    refused: std::collections::HashSet<u64>,
    /// Client frames waiting for this legacy route's credit.
    waiting: waiting_requests::WaitingRequests,
}

#[path = "forwarding_refused_streams.rs"]
mod refused_streams;
#[path = "forwarding_upgrade.rs"]
mod upgrade;
#[path = "forwarding_waiting_requests.rs"]
mod waiting_requests;
pub(crate) use waiting_requests::LegacyArrival;
#[cfg(test)]
pub(crate) use waiting_requests::WAITING_REQUESTS_PER_ROUTE;

/// Per-channel request-credit accounting shared by the client and module route halves.
#[derive(Debug)]
pub(crate) struct ChannelFlow {
    sem: Semaphore,
    window: usize,
    busy_refusals: bool,
    watch_sem: Option<Semaphore>,
    watch_window: Option<usize>,
    state: Mutex<ChannelFlowState>,
    /// How many entries `ChannelFlowState::refused` holds, read without the lock.
    refused_count: std::sync::atomic::AtomicUsize,
    /// How many frames wait in `ChannelFlowState::waiting`, and the wake-up
    /// for a reader waiting for room there.
    waiting_len: std::sync::atomic::AtomicUsize,
    waiting_room: tokio::sync::Notify,
}

impl ChannelFlow {
    pub(crate) fn new(window: usize) -> Self {
        Self::with_admission(window, false, None)
    }

    fn with_admission(window: usize, busy_refusals: bool, watch_window: Option<usize>) -> Self {
        debug_assert!(window > 0, "flow-control window must be non-zero");
        Self {
            sem: Semaphore::new(window),
            window,
            busy_refusals,
            watch_sem: watch_window.map(Semaphore::new),
            watch_window,
            state: Mutex::new(ChannelFlowState::default()),
            refused_count: std::sync::atomic::AtomicUsize::new(0),
            waiting_len: std::sync::atomic::AtomicUsize::new(0),
            waiting_room: tokio::sync::Notify::new(),
        }
    }

    pub(crate) fn busy_refusals(&self) -> bool {
        self.busy_refusals
    }

    fn try_acquire_tagged(&self, corr: u64, subscription: bool) -> RequestAdmission {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return RequestAdmission::Stale;
        }
        let busy = |state: &ChannelFlowState| {
            RequestAdmission::Busy(subc_protocol::RouteBusyDetail {
                reason: "no_credit".into(),
                request_in_flight: state.credits.in_flight(),
                watch_in_flight: state.credits.subscriptions,
                request_window: self.window,
                watch_window: self.watch_window,
            })
        };
        let Ok(total) = self.sem.try_acquire() else {
            return busy(&state);
        };
        // A watch takes the total credit first. Dropping it on watch-lane
        // exhaustion rolls back before any ledger entry becomes visible.
        let watch = if subscription {
            if let Some(sem) = &self.watch_sem {
                match sem.try_acquire() {
                    Ok(permit) => Some(permit),
                    Err(_) => return busy(&state),
                }
            } else {
                None
            }
        } else {
            None
        };
        state.credits.acquire(corr, subscription, watch.is_some());
        total.forget();
        if let Some(watch) = watch {
            watch.forget();
        }
        RequestAdmission::Admitted
    }

    pub(crate) fn should_warn_busy(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = tokio::time::Instant::now();
        if state
            .last_busy_warn
            .is_some_and(|last| now.duration_since(last) < std::time::Duration::from_secs(60))
        {
            return false;
        }
        state.last_busy_warn = Some(now);
        true
    }

    #[cfg(test)]
    pub(crate) async fn acquire(&self) -> Result<(), ChannelFlowClosed> {
        self.acquire_tagged(0, false).await
    }

    pub(crate) async fn acquire_tagged(
        &self,
        corr: u64,
        subscription: bool,
    ) -> Result<(), ChannelFlowClosed> {
        let permit = self.sem.acquire().await.map_err(|_| ChannelFlowClosed)?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return Err(ChannelFlowClosed);
        }
        state.credits.acquire(corr, subscription, false);
        permit.forget();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn release(&self) {
        self.release_corr(0);
    }

    pub(crate) fn release_corr(&self, corr: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(released) = state.credits.release(corr) else {
            // Protocol-conforming modules emit exactly one terminal per request.
            // This guard is a best-effort safety net against window growth, not a
            // security boundary against malicious peers.
            warn!(
                window = self.window,
                available = self.sem.available_permits(),
                "flow-control over-release ignored"
            );
            return;
        };
        if !self.sem.is_closed() {
            self.sem.add_permits(1);
        }
        if released.watch_credit {
            if let Some(watch_sem) = self.watch_sem.as_ref().filter(|sem| !sem.is_closed()) {
                watch_sem.add_permits(1);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .credits
            .in_flight()
    }

    pub(crate) fn drain_in_flight(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .credits
            .drain_in_flight()
    }

    pub(crate) fn drain_held_corrs(&self) -> Vec<u64> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .credits
            .drain_held_corrs()
    }

    #[cfg(test)]
    pub(crate) fn available_permits(&self) -> usize {
        self.sem.available_permits()
    }

    pub(crate) fn begin_drain(&self) -> u32 {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        self.sem.close();
        if let Some(sem) = &self.watch_sem {
            sem.close();
        }
        state.credits.capture_subscription_exclusions()
    }

    pub(crate) fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        state.credits.close_cancel_tracking();
        self.sem.close();
        if let Some(sem) = &self.watch_sem {
            sem.close();
        }
        // Ends the wait of a task forwarding this route's waiting requests.
        self.waiting_room.notify_waiters();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChannelFlowClosed;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RequestAdmission {
    DaemonUpgrade,
    Admitted,
    Busy(subc_protocol::RouteBusyDetail),
    ModuleReloading,
    Stale,
}

impl fmt::Display for ChannelFlowClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "flow-control window closed")
    }
}

impl Error for ChannelFlowClosed {}

#[cfg(test)]
#[path = "route_busy_flow_tests.rs"]
mod route_busy_flow_tests;

fn window_for(concurrency: &Concurrency) -> usize {
    match concurrency {
        Concurrency::Serial => 1,
        Concurrency::ModuleManaged => DEFAULT_MODULE_MANAGED_WINDOW,
        Concurrency::StatelessParallel => STATELESS_PARALLEL_WINDOW,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardingError {
    /// A connection cannot hold both client routes and a module endpoint, or
    /// replace a module identity while that endpoint is still registered.
    ConnectionRoleConflict {
        connection_id: ConnectionId,
    },
    NoModuleConnection,
    ModuleReloading {
        module_id: String,
    },
    StaleModuleEndpoint,
    UnknownReservation {
        client_channel: u16,
        module_channel: u16,
    },
    ClientRouteChannelExhausted {
        connection_id: ConnectionId,
    },
    ModuleRouteChannelExhausted {
        endpoint: ModuleEndpointId,
    },
    RelayCorrelationExhausted,
    ConnectionClosing {
        connection_id: ConnectionId,
    },
    ClientEgressClosed {
        connection_id: ConnectionId,
    },
    RouteOpenBuild(String),
    /// A swap candidate is already registered for this module id.
    CandidateSlotOccupied {
        module_id: String,
    },
    /// A registering module's HELLO_ACK could not be queued because its
    /// outbound queue is closed or full.
    ModuleEgressUnavailable {
        connection_id: ConnectionId,
    },
    HelloRegistrationRefused(&'static str),
    /// A capability-fenced bind's admitted target registration was replaced
    /// before the bind was reserved.
    TargetRegistrationChanged(String),
    /// `route.open`'s relay deadline passed before the bind could be reserved.
    RelayDeadlineElapsed,
    Poisoned,
}

impl fmt::Display for ForwardingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConnectionRoleConflict { connection_id } => write!(f, "connection {} already holds an incompatible role", connection_id.get()),
            Self::NoModuleConnection => write!(f, "no module connection is registered"),
            Self::ModuleReloading { module_id } => {
                write!(f, "module_id '{module_id}' is reloading")
            }
            Self::StaleModuleEndpoint => write!(f, "module connection generation is stale"),
            Self::UnknownReservation {
                client_channel,
                module_channel,
            } => write!(
                f,
                "route reservation client channel {client_channel} / module channel {module_channel} was not found"
            ),
            Self::ClientRouteChannelExhausted { connection_id } => write!(
                f,
                "no client route channels are available for connection {}",
                connection_id.get()
            ),
            Self::ModuleRouteChannelExhausted { endpoint } => write!(
                f,
                "no module route channels are available for endpoint generation {} on connection {}",
                endpoint.generation,
                endpoint.connection_id.get()
            ),
            Self::RelayCorrelationExhausted => {
                write!(f, "module control correlation ids are exhausted")
            }
            Self::ConnectionClosing { connection_id } => write!(
                f,
                "connection {} is closing and cannot accept route allocation",
                connection_id.get()
            ),
            Self::ClientEgressClosed { connection_id } => write!(
                f,
                "client connection {} egress is closed",
                connection_id.get()
            ),
            Self::RouteOpenBuild(message) => {
                write!(f, "failed to prebuild route.open response: {message}")
            }
            Self::CandidateSlotOccupied { module_id } => write!(
                f,
                "module_id '{module_id}' already has a swap candidate registered"
            ),
            Self::HelloRegistrationRefused(code) => write!(f, "module registration refused: {code}"),
            Self::ModuleEgressUnavailable { connection_id } => write!(
                f,
                "module connection {} egress is unavailable; HELLO_ACK could not be queued",
                connection_id.get()
            ),
            Self::TargetRegistrationChanged(message) => write!(f, "{message}"),
            Self::RelayDeadlineElapsed => write!(
                f,
                "the route.bind relay deadline passed while waiting for client egress"
            ),
            Self::Poisoned => write!(f, "forwarding table lock was poisoned"),
        }
    }
}

impl Error for ForwardingError {}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use tokio::sync::mpsc;

    #[test]
    fn ordinary_long_running_request_is_not_excluded_from_drain() {
        let mut ledger = CreditLedger::default();
        ledger.acquire(1, false, false);

        assert_eq!(ledger.capture_subscription_exclusions(), 0);
        assert_eq!(ledger.drain_in_flight(), 1);
    }

    #[test]
    fn bit_set_subscription_is_excluded_and_counted() {
        let mut ledger = CreditLedger::default();
        ledger.acquire(1, true, false);

        assert_eq!(ledger.capture_subscription_exclusions(), 1);
        assert_eq!(ledger.drain_in_flight(), 0);
    }

    #[test]
    fn subscription_opened_after_drain_snapshot_is_not_excluded() {
        let mut ledger = CreditLedger::default();
        ledger.acquire(1, true, false);
        assert_eq!(ledger.capture_subscription_exclusions(), 1);

        ledger.acquire(2, true, false);

        assert_eq!(ledger.drain_in_flight(), 1);
    }

    #[test]
    fn drain_with_no_subscriptions_reports_zero_excluded() {
        let mut ledger = CreditLedger::default();
        assert_eq!(ledger.capture_subscription_exclusions(), 0);
    }

    fn test_hello_ack(corr: u64) -> Frame {
        Frame::build(
            FrameType::HelloAck,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            corr,
            Vec::new(),
        )
        .unwrap()
    }

    /// An acked registration whose HELLO_ACK cannot be queued must leave no
    /// endpoint behind: a routable module that never got its ack would read a
    /// route.bind first and exit. A closed queue and a full one both refuse.
    #[test]
    fn acked_registration_that_cannot_queue_its_hello_ack_inserts_nothing() {
        let forwarding = ForwardingTable::default();

        let (closed_tx, closed_rx) = mpsc::channel(8);
        drop(closed_rx);
        let closed = ConnectionId::new(1);
        assert_eq!(
            forwarding.register_module_connection_acked(
                closed,
                "closed".to_string(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(closed_tx),
                ModuleHelloAck {
                    frame: test_hello_ack(1).into(),
                    verified_prefix_owner: None
                },
            ),
            Err(ForwardingError::ModuleEgressUnavailable {
                connection_id: closed
            })
        );

        let (full_tx, _full_rx) = mpsc::channel(1);
        let full_sink = FrameSink::new(full_tx);
        full_sink.try_send(test_hello_ack(99)).unwrap();
        let full = ConnectionId::new(2);
        assert_eq!(
            forwarding.register_module_connection_acked(
                full,
                "full".to_string(),
                2,
                Concurrency::ModuleManaged,
                full_sink.clone(),
                ModuleHelloAck {
                    frame: test_hello_ack(2).into(),
                    verified_prefix_owner: None
                },
            ),
            Err(ForwardingError::ModuleEgressUnavailable {
                connection_id: full
            })
        );
        assert_eq!(
            forwarding.register_candidate_module_connection_acked(
                full,
                "full".to_string(),
                2,
                Concurrency::ModuleManaged,
                full_sink,
                test_hello_ack(3).into(),
            ),
            Err(ForwardingError::ModuleEgressUnavailable {
                connection_id: full
            })
        );

        for (connection, module_id) in [(closed, "closed"), (full, "full")] {
            assert_eq!(
                forwarding
                    .module_endpoint_for_connection(connection)
                    .unwrap(),
                None
            );
            let (client_tx, _client_rx) = mpsc::channel(8);
            assert_eq!(
                forwarding
                    .begin_route_bind_relay_for_test(
                        ConnectionId::new(50),
                        FrameSink::new(client_tx),
                        1,
                        module_id,
                    )
                    .err(),
                Some(ForwardingError::NoModuleConnection)
            );
        }
        assert!(forwarding.read_inner().unwrap().candidates_by_id.is_empty());
    }

    /// Both acked registration forms put the HELLO_ACK on the module's queue
    /// by the time the endpoint can be resolved.
    #[test]
    fn acked_registration_queues_the_hello_ack_first() {
        let forwarding = ForwardingTable::default();
        let (active_tx, mut active_rx) = mpsc::channel(8);
        forwarding
            .register_module_connection_acked(
                ConnectionId::new(1),
                "acked".to_string(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(active_tx),
                ModuleHelloAck {
                    frame: test_hello_ack(11).into(),
                    verified_prefix_owner: None,
                },
            )
            .unwrap();
        let (candidate_tx, mut candidate_rx) = mpsc::channel(8);
        forwarding
            .register_candidate_module_connection_acked(
                ConnectionId::new(2),
                "acked".to_string(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(candidate_tx),
                test_hello_ack(12).into(),
            )
            .unwrap();

        let active_first = active_rx.try_recv().unwrap().frame;
        assert_eq!(active_first.header.ty, FrameType::HelloAck);
        assert_eq!(active_first.header.corr, 11);
        let candidate_first = candidate_rx.try_recv().unwrap().frame;
        assert_eq!(candidate_first.header.ty, FrameType::HelloAck);
        assert_eq!(candidate_first.header.corr, 12);
    }

    #[test]
    fn multi_provider_route_limit_reports_per_client_exhaustion_without_affecting_second_client() {
        let forwarding = ForwardingTable::default();
        let module_connection = ConnectionId::new(10);
        let exhausted_client = ConnectionId::new(20);
        let second_client = ConnectionId::new(30);
        let (module_tx, _module_rx) = mpsc::channel(1);
        let endpoint = forwarding
            .register_module_connection(
                module_connection,
                "route-limit-provider".to_string(),
                1,
                Concurrency::ModuleManaged,
                FrameSink::new(module_tx),
            )
            .unwrap();

        {
            let mut inner = forwarding.inner.write().unwrap();
            for channel in 1..=u16::MAX {
                inner.reserved_client.insert(
                    ClientRouteKey {
                        connection_id: exhausted_client,
                        channel,
                    },
                    ModuleRouteKey {
                        endpoint,
                        channel: 1,
                    },
                );
            }
        }

        let (exhausted_tx, _exhausted_rx) = mpsc::channel(1);
        let err = forwarding
            .begin_route_bind_relay_for_test(
                exhausted_client,
                FrameSink::new(exhausted_tx),
                1,
                "route-limit-provider",
            )
            .unwrap_err();
        assert!(matches!(
            err,
            ForwardingError::ClientRouteChannelExhausted { connection_id }
                if connection_id == exhausted_client
        ));

        let (second_tx, _second_rx) = mpsc::channel(1);
        let pending = forwarding
            .begin_route_bind_relay_for_test(
                second_client,
                FrameSink::new(second_tx),
                2,
                "route-limit-provider",
            )
            .unwrap();
        assert_eq!(pending.client_channel, 1);
    }

    #[test]
    fn released_module_channels_are_reused_after_wrap_without_slot_leak() {
        let forwarding = ForwardingTable::default();
        let module_connection = ConnectionId::new(40);
        let client = ConnectionId::new(50);
        let (module_tx, _module_rx) = mpsc::channel(1);
        forwarding
            .register_module_connection(
                module_connection,
                "slot-reuse-provider".to_string(),
                1,
                Concurrency::ModuleManaged,
                FrameSink::new(module_tx),
            )
            .unwrap();

        let (client_tx, _client_rx) = mpsc::channel(1);
        let client_sink = FrameSink::new(client_tx);
        let mut wrapped_channel = None;
        for index in 0..=usize::from(u16::MAX) {
            let pending = forwarding
                .begin_route_bind_relay_for_test(
                    client,
                    client_sink.clone(),
                    index as u64 + 1,
                    "slot-reuse-provider",
                )
                .unwrap();
            if index == usize::from(u16::MAX) {
                wrapped_channel = Some(pending.module_channel);
            }
            forwarding
                .abort_pending_relay(
                    pending.endpoint,
                    pending.corr,
                    RouteBindRelayOutcome::ModuleGone("test abort".to_string()),
                )
                .unwrap();
        }

        assert_eq!(wrapped_channel, Some(1));
    }

    #[test]
    fn cleanup_connection_prunes_stale_next_client_channel_cursor() {
        let forwarding = ForwardingTable::default();
        let client = ConnectionId::new(60);
        forwarding
            .inner
            .write()
            .unwrap()
            .next_client_channel
            .insert(client, 41);

        let released = forwarding.cleanup_connection(client).unwrap();

        assert!(released.is_empty());
        assert!(!forwarding
            .inner
            .read()
            .unwrap()
            .next_client_channel
            .contains_key(&client));
    }

    #[test]
    fn stale_module_cleanup_preserves_fast_reconnect_successor() {
        let forwarding = ForwardingTable::default();
        let module_id = "fast-reconnect-provider";
        let first_connection = ConnectionId::new(70);
        let second_connection = ConnectionId::new(80);
        let (first_tx, _first_rx) = mpsc::channel(1);
        let first_endpoint = forwarding
            .register_module_connection(
                first_connection,
                module_id.to_string(),
                1,
                Concurrency::ModuleManaged,
                FrameSink::new(first_tx),
            )
            .unwrap();
        let (second_tx, _second_rx) = mpsc::channel(1);
        let second_endpoint = forwarding
            .register_module_connection(
                second_connection,
                module_id.to_string(),
                1,
                Concurrency::ModuleManaged,
                FrameSink::new(second_tx),
            )
            .unwrap();
        assert_ne!(first_endpoint, second_endpoint);

        let released = forwarding.cleanup_connection(first_connection).unwrap();

        assert!(released.is_empty());
        assert_eq!(
            forwarding
                .inner
                .read()
                .unwrap()
                .modules_by_id
                .get(module_id)
                .map(|module| module.endpoint),
            Some(second_endpoint)
        );
        assert!(forwarding.has_live_module_connection(module_id).unwrap());
        let control_rpc = forwarding
            .begin_module_control_rpc_for(
                module_id,
                "health.check",
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(control_rpc.endpoint, second_endpoint);
    }

    fn route_fixture(
        module_id: &str,
    ) -> (
        ForwardingTable,
        ConnectionId,
        ModuleEndpointId,
        ConnectionId,
        FrameSink,
        mpsc::Receiver<crate::router::OutboundFrame>,
    ) {
        let forwarding = ForwardingTable::default();
        let module_connection = ConnectionId::new(100);
        let client_connection = ConnectionId::new(200);
        let (module_tx, _module_rx) = mpsc::channel(8);
        let endpoint = forwarding
            .register_module_connection(
                module_connection,
                module_id.to_string(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(module_tx),
            )
            .unwrap();
        let (client_tx, client_rx) = mpsc::channel(8);
        (
            forwarding,
            module_connection,
            endpoint,
            client_connection,
            FrameSink::new(client_tx),
            client_rx,
        )
    }

    #[test]
    #[cfg(unix)]
    fn daemon_drain_gates_current_and_racing_provider_registrations() {
        let (forwarding, _, endpoint, _, sink, _) = route_fixture("provider");
        assert_eq!(
            forwarding.begin_daemon_drain().unwrap(),
            [("provider".to_string(), endpoint)]
        );
        assert!(forwarding.endpoint_is_draining(endpoint).unwrap());
        assert!(matches!(
            forwarding.register_module_connection(
                ConnectionId::new(300),
                "late-provider".into(),
                2,
                Concurrency::ModuleManaged,
                sink,
            ),
            Err(ForwardingError::ConnectionClosing { .. })
        ));
    }

    #[test]
    #[cfg(unix)]
    fn daemon_drain_results_are_endpoint_fenced_and_removed_on_cleanup() {
        let (forwarding, connection, endpoint, _, _, _) = route_fixture("provider");
        assert_eq!(
            forwarding
                .daemon_drain_result_for_connection(connection)
                .unwrap(),
            None
        );
        forwarding
            .record_daemon_drain_result(endpoint, true)
            .unwrap();
        forwarding.begin_daemon_drain().unwrap();
        assert_eq!(
            forwarding
                .daemon_drain_result_for_connection(connection)
                .unwrap(),
            Some(false)
        );
        let replacement = ModuleEndpointId {
            generation: endpoint.generation + 1,
            ..endpoint
        };
        forwarding
            .record_daemon_drain_result(replacement, true)
            .unwrap();
        assert_eq!(
            forwarding
                .daemon_drain_result_for_connection(connection)
                .unwrap(),
            Some(false)
        );
        forwarding
            .record_daemon_drain_result(endpoint, true)
            .unwrap();
        assert_eq!(
            forwarding
                .daemon_drain_result_for_connection(connection)
                .unwrap(),
            Some(true)
        );
        assert_eq!(
            forwarding
                .daemon_drain_result_for_connection(ConnectionId::new(300))
                .unwrap(),
            Some(false)
        );
        forwarding.cleanup_connection(connection).unwrap();
        forwarding
            .record_daemon_drain_result(endpoint, true)
            .unwrap();
        assert_eq!(
            forwarding
                .daemon_drain_result_for_connection(connection)
                .unwrap(),
            Some(false)
        );
        assert!(forwarding
            .read_inner()
            .unwrap()
            .daemon_drain_results
            .is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn late_bind_ack_during_daemon_drain_settles_without_leaking_or_closing_module() {
        let (forwarding, module_connection, endpoint, client_connection, sink, mut rx) =
            route_fixture("provider");
        let mut pending =
            begin_test_route(&forwarding, client_connection, sink.clone(), 1, "provider");
        assert_eq!(forwarding.reserved_route_count().unwrap(), (1, 1));
        forwarding.begin_daemon_drain().unwrap();
        let completion = forwarding
            .complete_pending_relay(
                module_connection,
                pending.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .expect("draining admission is not a fatal module error");
        assert!(completion.settled);
        let abandoned = completion
            .abandoned
            .expect("late accepted bind needs a route GOODBYE");
        assert_eq!(abandoned.channel, pending.module_channel);
        assert!(matches!(pending.receiver.try_recv().unwrap(),
            RouteBindRelayOutcome::DaemonRejected(error) if error.code == "module_reloading"));
        assert_eq!(forwarding.reserved_route_count().unwrap(), (0, 0));
        assert_eq!(forwarding.active_binding_count().unwrap(), 0);
        assert!(
            rx.try_recv().is_err(),
            "no route.open may be published during drain"
        );
        assert_eq!(
            forwarding
                .module_endpoint_for_connection(module_connection)
                .unwrap(),
            Some(endpoint)
        );
        assert!(
            !forwarding
                .complete_pending_relay(
                    module_connection,
                    pending.corr,
                    RouteBindRelayOutcome::Accepted,
                )
                .unwrap()
                .settled
        );
    }

    fn test_ping(corr: u64) -> Frame {
        Frame::build(
            FrameType::Ping,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            corr,
            Vec::new(),
        )
        .unwrap()
    }

    fn begin_test_route(
        forwarding: &ForwardingTable,
        client_connection: ConnectionId,
        client_sink: FrameSink,
        corr: u64,
        module_id: &str,
    ) -> PendingRouteBindRelay {
        forwarding
            .begin_route_bind_relay_for_test(client_connection, client_sink, corr, module_id)
            .unwrap()
    }

    #[test]
    fn module_registration_and_client_reservation_are_mutually_exclusive_in_both_orders() {
        for candidate in [false, true] {
            for register_first in [false, true] {
                let (forwarding, module_connection, _, client_connection, sink, _rx) =
                    route_fixture("target");
                let register = || {
                    if candidate {
                        forwarding.register_candidate_module_connection(
                            client_connection,
                            "source".into(),
                            2,
                            Concurrency::ModuleManaged,
                            sink.clone(),
                        )
                    } else {
                        forwarding.register_module_connection(
                            client_connection,
                            "source".into(),
                            2,
                            Concurrency::ModuleManaged,
                            sink.clone(),
                        )
                    }
                };
                if register_first {
                    register().unwrap();
                    assert!(
                        forwarding
                            .begin_route_bind_relay_for_test(
                                client_connection,
                                sink.clone(),
                                1,
                                "target",
                            )
                            .is_err(),
                        "a deferred route.open cannot reserve after HELLO"
                    );
                    assert!(forwarding
                        .cleanup_connection(client_connection)
                        .unwrap()
                        .is_empty());
                } else {
                    let pending =
                        begin_test_route(&forwarding, client_connection, sink.clone(), 1, "target");
                    assert!(
                        register().is_err(),
                        "HELLO cannot register after a route reservation"
                    );
                    forwarding
                        .complete_pending_relay(
                            module_connection,
                            pending.corr,
                            RouteBindRelayOutcome::Accepted,
                        )
                        .unwrap();
                    assert_eq!(
                        forwarding
                            .cleanup_connection(client_connection)
                            .unwrap()
                            .len(),
                        1
                    );
                }
                assert_eq!(forwarding.reserved_route_count().unwrap(), (0, 0));
                assert_eq!(forwarding.active_binding_count().unwrap(), 0);
            }
        }
    }

    /// A pending route.open reserves its queue slot with `reserve_owned` and
    /// sends its prebuilt response through that slot when the module accepts.
    /// A queue already holding many data frames (far more than the old 64-frame
    /// queue) must not stop the open from reserving or completing, and the
    /// response must be charged to the queue's byte count when it is sent.
    #[tokio::test]
    async fn pending_route_open_completes_behind_queued_data_frames() {
        assert_eq!(
            crate::server::MAX_PENDING_ROUTE_OPENS_PER_CONNECTION,
            8,
            "the per-connection pending route.open limit is its own constant"
        );
        let (forwarding, module_connection, _endpoint, client, _unused_sink, _unused_rx) =
            route_fixture("open-behind-data");
        let (sink, mut client_rx) = crate::server::connection_egress();
        const DATA_FRAMES: usize = 1_000;
        let data = |corr: u64| {
            Frame::build(
                FrameType::StreamData,
                Flags::new(false, Priority::Interactive, false),
                9,
                1,
                corr,
                vec![b'x'; 200],
            )
            .unwrap()
        };
        for corr in 0..DATA_FRAMES as u64 {
            sink.try_send(data(corr)).unwrap();
        }
        let data_bytes = DATA_FRAMES * (subc_protocol::HEADER_LEN + 200);
        assert_eq!(sink.backlog().queued_bytes, data_bytes);

        let pending = tokio::time::timeout(
            Duration::from_secs(5),
            forwarding.begin_route_bind_relay_for(
                client,
                sink.clone(),
                subc_protocol::PROTOCOL_VERSION,
                4_242,
                "open-behind-data",
                Principal::Direct,
                None,
                None,
                "fixture".into(),
                None,
                None,
                RouteAuthority::default(),
                Instant::now() + Duration::from_secs(60),
                false,
                None,
            ),
        )
        .await
        .expect("reserving the route.open slot must not wait behind data frames")
        .unwrap();
        forwarding
            .complete_pending_relay(
                module_connection,
                pending.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();

        let backlog = sink.backlog();
        assert_eq!(backlog.queued_frames, DATA_FRAMES + 1);
        assert!(
            backlog.queued_bytes > data_bytes,
            "the route.open response must be counted in queued bytes: {backlog:?}"
        );
        for corr in 0..DATA_FRAMES as u64 {
            assert_eq!(client_rx.recv().await.unwrap().header.corr, corr);
        }
        let open = client_rx.recv().await.unwrap();
        assert_eq!(open.header.corr, 4_242);
        assert_eq!(open.header.ty, FrameType::Response);
        drop(open);
        assert_eq!(sink.backlog().queued_bytes, 0);
        assert_eq!(sink.backlog().queued_frames, 0);
    }

    /// The drain-timeout line reports these numbers, so they must count the
    /// requests the drain is waiting on and no others: a route with nothing in
    /// flight is not a holdout, and a flagged subscription is excluded from the
    /// drain and so from the count.
    #[tokio::test]
    async fn drain_holdouts_count_held_requests_and_name_the_connection() {
        let (forwarding, module_connection, endpoint, client, sink, mut client_rx) =
            route_fixture("holdouts");
        let mut bound = |corr| {
            let route = begin_test_route(&forwarding, client, sink.clone(), corr, "holdouts");
            forwarding
                .complete_pending_relay(
                    module_connection,
                    route.corr,
                    RouteBindRelayOutcome::Accepted,
                )
                .unwrap();
            client_rx.try_recv().unwrap();
            match forwarding
                .lookup_data_route(client, route.client_channel, route.client_epoch)
                .unwrap()
            {
                DataRoute::Client(DataRouteState::Bound(binding)) => binding,
                other => panic!("expected live route, got {other:?}"),
            }
        };
        let holding = bound(61);
        let _idle = bound(62);
        holding.flow.acquire_tagged(7, false).await.unwrap();
        holding.flow.acquire_tagged(2, false).await.unwrap();
        holding.flow.acquire_tagged(3, true).await.unwrap();
        forwarding
            .begin_module_drain("holdouts", RouteCloseReason::Restart)
            .unwrap();

        let holdouts = forwarding.endpoint_drain_holdouts(endpoint).unwrap();
        assert_eq!(
            holdouts,
            DrainHoldouts {
                requests: 2,
                routes: 1,
                total_routes: 2,
                top_connections: vec![(client.get(), 2)],
                // The held requests by the module's channel and corr, ascending,
                // without the excluded subscription (corr 3).
                held: vec![(holding.module_channel, 2), (holding.module_channel, 7)],
            }
        );
    }

    #[test]
    fn endpoint_routes_keep_goodbye_targets_and_mark_draining_routes() {
        let (forwarding, module_connection, endpoint, client, sink, _client_rx) =
            route_fixture("census");
        let pending = begin_test_route(&forwarding, client, sink, 1, "census");
        forwarding
            .complete_pending_relay(
                module_connection,
                pending.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();

        let routes = forwarding.endpoint_routes(endpoint).unwrap();
        assert_eq!(routes.len(), 1);
        assert!(matches!(routes[0].principal, Principal::Direct));
        assert_eq!(routes[0].goodbye_target.connection_id, client);
        assert_eq!(routes[0].goodbye_target.channel, pending.client_channel);
        assert_eq!(routes[0].goodbye_target.epoch, pending.client_epoch);
        assert!(!routes[0].draining);

        forwarding
            .begin_module_drain("census", RouteCloseReason::Restart)
            .unwrap();
        let draining_routes = forwarding.endpoint_routes(endpoint).unwrap();
        assert_eq!(draining_routes.len(), 1);
        assert!(draining_routes[0].draining);
    }

    #[test]
    fn aborted_reservation_consumes_both_epochs_and_reuse_advances_them() {
        let (forwarding, _, endpoint, client, sink, _client_rx) = route_fixture("epoch-abort");
        let first = begin_test_route(&forwarding, client, sink.clone(), 1, "epoch-abort");
        assert_eq!((first.client_epoch, first.module_epoch), (1, 1));
        forwarding
            .abort_pending_relay(
                first.endpoint,
                first.corr,
                RouteBindRelayOutcome::ModuleGone("abort".into()),
            )
            .unwrap();
        forwarding.inject_client_slot_epoch(client, first.client_channel, first.client_epoch);
        forwarding.inject_module_slot_epoch(endpoint, first.module_channel, first.module_epoch);

        let second = begin_test_route(&forwarding, client, sink, 2, "epoch-abort");
        assert_eq!(second.client_channel, first.client_channel);
        assert_eq!(second.module_channel, first.module_channel);
        assert_eq!((second.client_epoch, second.module_epoch), (2, 2));
    }

    #[test]
    fn stale_release_cannot_remove_reused_successor_and_status_is_epoch_fenced() {
        let (forwarding, module_connection, endpoint, client, sink, mut client_rx) =
            route_fixture("epoch-release");
        let first = begin_test_route(&forwarding, client, sink.clone(), 10, "epoch-release");
        forwarding
            .complete_pending_relay(
                module_connection,
                first.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        assert_eq!(client_rx.try_recv().unwrap().header.corr, 10);
        assert!(matches!(
            forwarding
                .release_client_route(client, first.client_channel, first.client_epoch)
                .unwrap(),
            RouteRelease::Removed(_)
        ));
        forwarding.inject_client_slot_epoch(client, first.client_channel, first.client_epoch);
        forwarding.inject_module_slot_epoch(endpoint, first.module_channel, first.module_epoch);

        let second = begin_test_route(&forwarding, client, sink, 11, "epoch-release");
        forwarding
            .complete_pending_relay(
                module_connection,
                second.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        assert_eq!(client_rx.try_recv().unwrap().header.corr, 11);
        assert!(matches!(
            forwarding
                .release_client_route(client, second.client_channel, first.client_epoch)
                .unwrap(),
            RouteRelease::Stale
        ));
        assert!(!forwarding
            .cache_status(
                endpoint,
                second.module_channel,
                first.module_epoch,
                "stale".into(),
            )
            .unwrap());
        assert!(forwarding
            .cache_status(
                endpoint,
                second.module_channel,
                second.module_epoch,
                "current".into(),
            )
            .unwrap());
        match forwarding
            .route_poll_snapshot(client, second.client_channel, second.client_epoch)
            .unwrap()
        {
            RoutePollSnapshot::Bound { status, .. } => {
                assert_eq!(status.as_deref(), Some("current"));
            }
            RoutePollSnapshot::Absent => panic!("successor binding was removed"),
        }
        let counters = forwarding.counters().snapshot();
        assert_eq!(counters["route_released_epoch_fenced"], 1);
        assert_eq!(counters["route_release_stale_skipped"], 1);
    }

    #[test]
    fn max_epoch_reservation_retires_only_that_slot() {
        let (forwarding, _, endpoint, client, sink, _client_rx) = route_fixture("epoch-max");
        forwarding.inject_client_slot_epoch(client, 7, u32::MAX - 1);
        forwarding.inject_module_slot_epoch(endpoint, 9, u32::MAX - 1);
        let final_use = begin_test_route(&forwarding, client, sink.clone(), 20, "epoch-max");
        assert_eq!(
            (final_use.client_channel, final_use.client_epoch),
            (7, u32::MAX)
        );
        assert_eq!(
            (final_use.module_channel, final_use.module_epoch),
            (9, u32::MAX)
        );
        forwarding
            .abort_pending_relay(
                endpoint,
                final_use.corr,
                RouteBindRelayOutcome::ModuleGone("abort".into()),
            )
            .unwrap();
        forwarding.inject_client_slot_epoch(client, 7, u32::MAX);
        forwarding.inject_module_slot_epoch(endpoint, 9, u32::MAX);
        let next = begin_test_route(&forwarding, client, sink, 21, "epoch-max");
        assert_ne!(next.client_channel, 7);
        assert_ne!(next.module_channel, 9);
        assert_eq!((next.client_epoch, next.module_epoch), (1, 1));
    }

    #[test]
    fn bind_and_module_control_share_monotonic_corr_and_deadline_arbitration() {
        let (forwarding, module_connection, endpoint, client, sink, _client_rx) =
            route_fixture("corr-shared");
        let bind = begin_test_route(&forwarding, client, sink, 30, "corr-shared");
        assert_eq!(bind.corr, 1);
        forwarding
            .abort_pending_relay(
                endpoint,
                bind.corr,
                RouteBindRelayOutcome::ModuleGone("abort".into()),
            )
            .unwrap();
        let rpc = forwarding
            .begin_module_control_rpc_for(
                "corr-shared",
                "health.check",
                Instant::now() - Duration::from_millis(1),
            )
            .unwrap();
        assert_eq!(rpc.corr, 2);
        assert_eq!(
            forwarding
                .complete_module_control_rpc(
                    module_connection,
                    rpc.corr,
                    Some("health.check"),
                    ModuleControlRpcOutcome::Response(ModuleControlResponse::HealthCheck {
                        status: subc_protocol::session::HealthStatus::Ok,
                        detail: None,
                        metrics: None,
                        summary: None,
                    }),
                )
                .unwrap(),
            ModuleControlRpcCompletion::Settled
        );
        assert!(matches!(
            rpc.receiver.blocking_recv().unwrap(),
            ModuleControlRpcOutcome::DeadlineElapsed
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn health_probe_tombstone_ttl_removes_an_endpoint_that_stops_probing() {
        let (forwarding, _, endpoint, _, _, _) = route_fixture("tombstone-ttl");
        let probe_started_at = Instant::now();
        let rpc = forwarding
            .begin_health_probe_rpc_for(
                "tombstone-ttl",
                "health.check",
                probe_started_at,
                probe_started_at + Duration::from_secs(5),
            )
            .unwrap();
        assert!(forwarding
            .tombstone_health_probe_rpc(endpoint, rpc.corr)
            .unwrap());
        assert_eq!(forwarding.health_probe_tombstone_count().unwrap(), 1);

        tokio::time::advance(HEALTH_PROBE_TOMBSTONE_TTL).await;
        tokio::task::yield_now().await;

        assert_eq!(forwarding.health_probe_tombstone_count().unwrap(), 0);
    }

    #[test]
    fn correlation_exhaustion_emits_max_once_then_closes_endpoint() {
        let (forwarding, _, endpoint, _, _, _) = route_fixture("corr-max");
        let mut close = forwarding.register_connection_close(endpoint.connection_id);
        forwarding.inject_control_corr(endpoint, u64::MAX);
        let final_rpc = forwarding
            .begin_module_control_rpc_for(
                "corr-max",
                "health.check",
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(final_rpc.corr, u64::MAX);
        forwarding
            .cancel_module_control_rpc(endpoint, final_rpc.corr)
            .unwrap();
        assert!(matches!(
            forwarding.begin_module_control_rpc_for(
                "corr-max",
                "health.check",
                Instant::now() + Duration::from_secs(1),
            ),
            Err(ForwardingError::RelayCorrelationExhausted)
        ));
        assert!(close.try_recv().is_ok());
    }

    #[test]
    fn publication_epoch_controls_delivery_failure_escalation() {
        fn setup_successor(
            commit_successor: Option<bool>,
        ) -> (ForwardingTable, ConnectionId, u16, u32) {
            let (forwarding, module_connection, endpoint, client, sink, mut client_rx) =
                route_fixture("escalation");
            let first = begin_test_route(&forwarding, client, sink.clone(), 40, "escalation");
            forwarding
                .complete_pending_relay(
                    module_connection,
                    first.corr,
                    RouteBindRelayOutcome::Accepted,
                )
                .unwrap();
            client_rx.try_recv().unwrap();
            assert!(matches!(
                forwarding
                    .release_client_route(client, first.client_channel, first.client_epoch)
                    .unwrap(),
                RouteRelease::Removed(_)
            ));
            if let Some(commit_successor) = commit_successor {
                forwarding.inject_client_slot_epoch(
                    client,
                    first.client_channel,
                    first.client_epoch,
                );
                forwarding.inject_module_slot_epoch(
                    endpoint,
                    first.module_channel,
                    first.module_epoch,
                );
                let successor = begin_test_route(&forwarding, client, sink, 41, "escalation");
                if commit_successor {
                    forwarding
                        .complete_pending_relay(
                            module_connection,
                            successor.corr,
                            RouteBindRelayOutcome::Accepted,
                        )
                        .unwrap();
                    client_rx.try_recv().unwrap();
                } else {
                    forwarding
                        .abort_pending_relay(
                            endpoint,
                            successor.corr,
                            RouteBindRelayOutcome::ModuleGone("abort".into()),
                        )
                        .unwrap();
                }
            }
            (forwarding, client, first.client_channel, first.client_epoch)
        }

        let probe_sink = FrameSink::new(mpsc::channel(1).0);
        let (no_successor, client, channel, epoch) = setup_successor(None);
        let mut close = no_successor.register_connection_close(client);
        assert!(no_successor
            .escalate_client_delivery_failure(
                client,
                channel,
                epoch,
                CloseReason::new("delivery", "failed"),
                UndeliveredFrame {
                    module_id: None,
                    sink: &probe_sink,
                },
            )
            .unwrap());
        assert!(close.try_recv().is_ok());

        let (aborted, client, channel, epoch) = setup_successor(Some(false));
        let mut close = aborted.register_connection_close(client);
        assert!(aborted
            .escalate_client_delivery_failure(
                client,
                channel,
                epoch,
                CloseReason::new("delivery", "failed"),
                UndeliveredFrame {
                    module_id: None,
                    sink: &probe_sink,
                },
            )
            .unwrap());
        assert!(close.try_recv().is_ok());

        let (published, client, channel, epoch) = setup_successor(Some(true));
        let mut close = published.register_connection_close(client);
        assert!(!published
            .escalate_client_delivery_failure(
                client,
                channel,
                epoch,
                CloseReason::new("delivery", "stale failure"),
                UndeliveredFrame {
                    module_id: None,
                    sink: &probe_sink,
                },
            )
            .unwrap());
        assert!(close.try_recv().is_err());
    }

    #[test]
    fn route_concentration_separates_client_count_from_routes_per_client() {
        // The distinction this asserts is the one a bare connection count cannot
        // make: two connections holding one route each and one connection
        // holding two are the same total, and have opposite causes.
        let (forwarding, module_connection, _, client, sink, _client_rx) =
            route_fixture("concentration");
        assert_eq!(forwarding.client_route_concentration().unwrap(), (0, 0));

        for corr in [70_u64, 71] {
            let pending =
                begin_test_route(&forwarding, client, sink.clone(), corr, "concentration");
            forwarding
                .complete_pending_relay(
                    module_connection,
                    pending.corr,
                    RouteBindRelayOutcome::Accepted,
                )
                .unwrap();
        }

        // One connection, two routes — not two connections with a route each.
        assert_eq!(forwarding.active_binding_count().unwrap(), 2);
        assert_eq!(forwarding.client_route_concentration().unwrap(), (1, 2));
    }

    #[test]
    fn cleanup_and_accepted_resolution_have_one_lock_winner() {
        let (forwarding, module_connection, _, client, sink, mut client_rx) =
            route_fixture("cleanup-race");
        let pending = begin_test_route(&forwarding, client, sink, 45, "cleanup-race");
        forwarding
            .mark_route_bind_relay_enqueued(pending.endpoint, pending.corr)
            .unwrap();
        let released = forwarding.cleanup_connection(client).unwrap();
        assert_eq!(released.len(), 1);
        let completion = forwarding
            .complete_pending_relay(
                module_connection,
                pending.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        assert!(!completion.settled);
        assert!(client_rx.try_recv().is_err());
        assert_eq!(forwarding.active_binding_count().unwrap(), 0);

        let (forwarding, module_connection, _, client, sink, mut client_rx) =
            route_fixture("accepted-race");
        let pending = begin_test_route(&forwarding, client, sink, 46, "accepted-race");
        forwarding
            .complete_pending_relay(
                module_connection,
                pending.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        assert_eq!(client_rx.try_recv().unwrap().header.corr, 46);
        let released = forwarding.cleanup_connection(client).unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(forwarding.active_binding_count().unwrap(), 0);
    }

    #[test]
    fn drain_marks_block_reservation_commit_and_live_request_admission_until_phase_two() {
        let (forwarding, module_connection, _, client, sink, mut client_rx) =
            route_fixture("drain-gap");
        let live = begin_test_route(&forwarding, client, sink.clone(), 47, "drain-gap");
        forwarding
            .complete_pending_relay(
                module_connection,
                live.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        client_rx.try_recv().unwrap();
        let binding = match forwarding
            .lookup_data_route(client, live.client_channel, live.client_epoch)
            .unwrap()
        {
            DataRoute::Client(DataRouteState::Bound(binding)) => binding,
            other => panic!("expected live route, got {other:?}"),
        };

        let pending = begin_test_route(&forwarding, client, sink.clone(), 48, "drain-gap");
        forwarding
            .mark_route_bind_relay_enqueued(pending.endpoint, pending.corr)
            .unwrap();
        let control_rpc = forwarding
            .begin_module_control_rpc_for(
                "drain-gap",
                "health.check",
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        let target = forwarding
            .begin_module_drain("drain-gap", RouteCloseReason::Reload)
            .unwrap()
            .unwrap();
        assert!(matches!(
            control_rpc.receiver.blocking_recv().unwrap(),
            ModuleControlRpcOutcome::ModuleGone(_)
        ));
        assert_eq!(target.abandoned_bindings.len(), 1);
        assert!(binding.flow.sem.is_closed());
        assert!(
            !forwarding
                .complete_pending_relay(
                    module_connection,
                    pending.corr,
                    RouteBindRelayOutcome::Accepted,
                )
                .unwrap()
                .settled
        );
        assert!(matches!(
            forwarding.begin_route_bind_relay_for_test(client, sink, 49, "drain-gap"),
            Err(ForwardingError::ModuleReloading { .. })
        ));
        let released = forwarding
            .release_module_endpoint_routes(target.endpoint)
            .unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(forwarding.active_binding_count().unwrap(), 0);
    }

    /// A client can be marked closing while its egress is still open: the daemon
    /// asks a connection to close (here through the production path, a module
    /// frame that its egress refused) and the connection loop tears down a moment
    /// later. A route.bind ack that lands inside that window is answered on the
    /// MODULE connection's frame handler, so resolving it must not produce an
    /// error -- an error there ends the module connection, and that connection
    /// carries every other client's routes to the module.
    #[test]
    fn accepted_bind_for_a_closing_client_releases_the_route_instead_of_failing_the_module() {
        let (forwarding, module_connection, endpoint, client, sink, mut client_rx) =
            route_fixture("closing-client");

        // A published route on this client: escalate_client_delivery_failure only
        // marks a connection closing for a route it has already published.
        let live = begin_test_route(&forwarding, client, sink.clone(), 60, "closing-client");
        forwarding
            .complete_pending_relay(
                module_connection,
                live.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        client_rx.try_recv().unwrap();

        // A second route.open from the same client, relayed and awaiting its ack.
        let pending = begin_test_route(&forwarding, client, sink.clone(), 61, "closing-client");
        forwarding
            .mark_route_bind_relay_enqueued(pending.endpoint, pending.corr)
            .unwrap();

        // The window: closing, but the sink is still open.
        assert!(forwarding
            .escalate_client_delivery_failure(
                client,
                live.client_channel,
                live.client_epoch,
                CloseReason::new(
                    "module_to_client_delivery_failed",
                    "client egress refused a module frame",
                ),
                UndeliveredFrame {
                    module_id: None,
                    sink: &sink,
                },
            )
            .unwrap());
        assert!(!sink.is_closed());

        let completion = forwarding
            .complete_pending_relay(
                module_connection,
                pending.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .expect("a closing client must not turn a module's ack into an error");

        assert!(completion.settled);
        let abandoned = completion
            .abandoned
            .expect("the module must be told to drop the binding it just created");
        assert_eq!(abandoned.connection_id, module_connection);
        assert_eq!(abandoned.channel, pending.module_channel);
        assert_eq!(abandoned.epoch, pending.module_epoch);
        assert!(matches!(abandoned.kind, GoodbyeTargetKind::Module));
        assert!(matches!(
            pending.receiver.blocking_recv().unwrap(),
            RouteBindRelayOutcome::ModuleGone(_)
        ));
        // No route was published to a client that is on its way out, and the
        // reserved handle pair went back.
        assert!(client_rx.try_recv().is_err());
        assert_eq!(forwarding.active_binding_count().unwrap(), 1);

        // The module endpoint is untouched: still live, and still able to take a
        // route from another client.
        assert!(forwarding
            .has_live_module_connection("closing-client")
            .unwrap());
        let cotenant = ConnectionId::new(201);
        let (cotenant_tx, mut cotenant_rx) = mpsc::channel(8);
        let cotenant_route = begin_test_route(
            &forwarding,
            cotenant,
            FrameSink::new(cotenant_tx),
            62,
            "closing-client",
        );
        assert_eq!(cotenant_route.endpoint, endpoint);
        forwarding
            .complete_pending_relay(
                module_connection,
                cotenant_route.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        assert_eq!(cotenant_rx.try_recv().unwrap().header.corr, 62);
        assert_eq!(forwarding.active_binding_count().unwrap(), 2);
    }

    #[test]
    fn pending_route_permit_is_released_on_rejection_and_abort() {
        let forwarding = ForwardingTable::default();
        let module_connection = ConnectionId::new(300);
        let client = ConnectionId::new(301);
        let (module_tx, _module_rx) = mpsc::channel(1);
        let endpoint = forwarding
            .register_module_connection(
                module_connection,
                "permit".into(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(module_tx),
            )
            .unwrap();
        let (client_tx, mut client_rx) = mpsc::channel(1);
        let sink = FrameSink::new(client_tx);
        let rejected = begin_test_route(&forwarding, client, sink.clone(), 50, "permit");
        assert!(sink.try_send(test_ping(999)).is_err());
        forwarding
            .complete_pending_relay(
                module_connection,
                rejected.corr,
                RouteBindRelayOutcome::Rejected(ErrorBody {
                    code: "no".into(),
                    message: "rejected".into(),
                    detail: None,
                }),
            )
            .unwrap();
        sink.try_send(test_ping(1000)).unwrap();
        assert_eq!(client_rx.try_recv().unwrap().header.corr, 1000);

        let aborted = begin_test_route(&forwarding, client, sink.clone(), 51, "permit");
        assert!(sink.try_send(test_ping(1001)).is_err());
        forwarding
            .abort_pending_relay(
                endpoint,
                aborted.corr,
                RouteBindRelayOutcome::ModuleGone("abort".into()),
            )
            .unwrap();
        sink.try_send(test_ping(1002)).unwrap();
        assert_eq!(client_rx.try_recv().unwrap().header.corr, 1002);

        let receiver_closed = begin_test_route(&forwarding, client, sink, 52, "permit");
        forwarding
            .mark_route_bind_relay_enqueued(endpoint, receiver_closed.corr)
            .unwrap();
        drop(client_rx);
        let completion = forwarding
            .complete_pending_relay(
                module_connection,
                receiver_closed.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        assert!(completion.abandoned.is_some());
        assert_eq!(forwarding.active_binding_count().unwrap(), 0);
    }

    /// Every connection teardown passes through `cleanup_connection`, and
    /// connection ids come from a monotonic counter that never hands an id out
    /// twice. If the closing mark survives teardown, the set grows by one entry
    /// per connection for the life of the daemon -- the self-watchdog alone
    /// reconnects once a minute.
    #[test]
    fn cleaned_up_connections_do_not_stay_in_the_closing_set() {
        let (forwarding, module_connection, _endpoint, _fixture_client, _sink, _rx) =
            route_fixture("closing-set-leak");

        const CONNECTIONS: u64 = 32;
        for index in 0..CONNECTIONS {
            let client = ConnectionId::new(1000 + index);
            let (client_tx, _client_rx) = mpsc::channel(8);
            let route = begin_test_route(
                &forwarding,
                client,
                FrameSink::new(client_tx),
                index + 1,
                "closing-set-leak",
            );
            forwarding
                .complete_pending_relay(
                    module_connection,
                    route.corr,
                    RouteBindRelayOutcome::Accepted,
                )
                .unwrap();
            forwarding.cleanup_connection(client).unwrap();
        }
        forwarding.cleanup_connection(module_connection).unwrap();

        assert_eq!(forwarding.closing_connection_count().unwrap(), 0);
    }

    /// The closing mark exists to refuse new work for a connection that is on
    /// its way out but whose teardown has not run yet: the daemon asks the
    /// connection loop to end, and only when the loop reacts does
    /// `cleanup_connection` strip the connection's state. Inside that window an
    /// operation for the dying connection must still be refused; only after
    /// cleanup completes may the mark go.
    #[test]
    fn closing_connection_is_refused_new_work_until_cleanup_completes() {
        let (forwarding, module_connection, _endpoint, client, sink, mut client_rx) =
            route_fixture("closing-gate");

        // A published route: escalate_client_delivery_failure only marks a
        // connection closing for a route it has already published.
        let live = begin_test_route(&forwarding, client, sink.clone(), 80, "closing-gate");
        forwarding
            .complete_pending_relay(
                module_connection,
                live.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        client_rx.try_recv().unwrap();

        // Mark the connection closing through the production path without
        // running teardown, pinning the window open.
        assert!(forwarding
            .escalate_client_delivery_failure(
                client,
                live.client_channel,
                live.client_epoch,
                CloseReason::new(
                    "module_to_client_delivery_failed",
                    "client egress refused a module frame",
                ),
                UndeliveredFrame {
                    module_id: None,
                    sink: &sink,
                },
            )
            .unwrap());
        assert_eq!(forwarding.closing_connection_count().unwrap(), 1);

        // A late route.open for the closing client is refused ...
        assert!(matches!(
            forwarding.begin_route_bind_relay_for_test(client, sink, 81, "closing-gate"),
            Err(ForwardingError::ConnectionClosing { connection_id })
                if connection_id == client
        ));
        // ... and so is a late attempt to register the connection as a module.
        let (late_tx, _late_rx) = mpsc::channel(1);
        assert!(matches!(
            forwarding.register_module_connection(
                client,
                "late-module".into(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(late_tx),
            ),
            Err(ForwardingError::ConnectionClosing { connection_id })
                if connection_id == client
        ));

        // Teardown is the point that lifts the mark: it has just removed every
        // per-connection entry under the same lock, so the gate has nothing
        // left to protect for this id.
        forwarding.cleanup_connection(client).unwrap();
        assert_eq!(forwarding.closing_connection_count().unwrap(), 0);
    }

    mod audit_measurements {
        use super::*;
        include!("forwarding_audit_measurements.rs");
    }

    mod waiting_requests {
        use super::*;
        include!("forwarding_waiting_requests_tests.rs");
    }
}

/// Blue/green swap slots: a candidate registered beside the active endpoint,
/// promoted by `cutover_candidate`, with the old incumbent drained by endpoint.
#[cfg(test)]
mod swap_slot_tests {
    use std::time::Duration;

    use super::*;
    use tokio::sync::mpsc;

    const MODULE_ID: &str = "swapped";

    struct SwapFixture {
        forwarding: ForwardingTable,
        incumbent_connection: ConnectionId,
        incumbent: ModuleEndpointId,
        candidate_connection: ConnectionId,
        candidate: ModuleEndpointId,
        _module_rxs: Vec<mpsc::Receiver<crate::router::OutboundFrame>>,
    }

    fn swap_fixture() -> SwapFixture {
        let forwarding = ForwardingTable::default();
        let incumbent_connection = ConnectionId::new(100);
        let candidate_connection = ConnectionId::new(110);
        let (incumbent_tx, incumbent_rx) = mpsc::channel(8);
        let incumbent = forwarding
            .register_module_connection(
                incumbent_connection,
                MODULE_ID.to_string(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(incumbent_tx),
            )
            .unwrap();
        let (candidate_tx, candidate_rx) = mpsc::channel(8);
        let candidate = forwarding
            .register_candidate_module_connection(
                candidate_connection,
                MODULE_ID.to_string(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(candidate_tx),
            )
            .unwrap();
        SwapFixture {
            forwarding,
            incumbent_connection,
            incumbent,
            candidate_connection,
            candidate,
            _module_rxs: vec![incumbent_rx, candidate_rx],
        }
    }

    fn client(
        raw: u64,
    ) -> (
        ConnectionId,
        FrameSink,
        mpsc::Receiver<crate::router::OutboundFrame>,
    ) {
        let (tx, rx) = mpsc::channel(8);
        (ConnectionId::new(raw), FrameSink::new(tx), rx)
    }

    fn committed_endpoints(forwarding: &ForwardingTable) -> Vec<ModuleEndpointId> {
        forwarding
            .read_inner()
            .unwrap()
            .client_to_module
            .values()
            .map(|route| route.module_endpoint)
            .collect()
    }

    #[test]
    fn candidate_is_unroutable_until_cutover_and_by_id_lookups_resolve_the_active_slot() {
        let fixture = swap_fixture();
        let forwarding = &fixture.forwarding;
        assert_ne!(fixture.incumbent, fixture.candidate);

        // Every by-id consumer still resolves the incumbent.
        assert!(forwarding.has_live_module_connection(MODULE_ID).unwrap());
        assert!(!forwarding.module_is_draining(MODULE_ID).unwrap());
        let (client_connection, client_sink, _client_rx) = client(200);
        let pending = forwarding
            .begin_route_bind_relay_for_test(client_connection, client_sink, 1, MODULE_ID)
            .unwrap();
        assert_eq!(pending.endpoint, fixture.incumbent);
        let rpc = forwarding
            .begin_module_control_rpc_for(
                MODULE_ID,
                "health.check",
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(rpc.endpoint, fixture.incumbent);
        let census = forwarding.route_census(Some(MODULE_ID)).unwrap();
        assert_eq!(census.len(), 1, "the census lists one endpoint per id");

        // Connection-keyed lookups see the candidate, so its own frames resolve.
        assert_eq!(
            forwarding
                .module_endpoint_for_connection(fixture.candidate_connection)
                .unwrap(),
            Some(fixture.candidate)
        );
        assert_eq!(
            forwarding
                .module_id_for_connection(fixture.candidate_connection)
                .unwrap()
                .as_deref(),
            Some(MODULE_ID)
        );

        // One candidate per id.
        let (other_tx, _other_rx) = mpsc::channel(1);
        assert_eq!(
            forwarding.register_candidate_module_connection(
                ConnectionId::new(120),
                MODULE_ID.to_string(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(other_tx),
            ),
            Err(ForwardingError::CandidateSlotOccupied {
                module_id: MODULE_ID.to_string()
            })
        );
    }

    #[tokio::test]
    async fn route_open_expect_target_refuses_the_incumbent_pin_after_cutover() {
        let fixture = swap_fixture();
        let forwarding = &fixture.forwarding;
        for (connection, spawn) in [
            (fixture.incumbent_connection, 1),
            (fixture.candidate_connection, 2),
        ] {
            forwarding
                .bind_target_authority(
                    connection,
                    SpawnAuthorityRecord::new("daemon", spawn, MODULE_ID),
                    None,
                )
                .unwrap();
        }
        let pin = RouteTargetPin {
            incarnation: "daemon".into(),
            spawn: 1,
        };
        let reserve = async |raw| {
            let (id, sink, _rx) = client(raw);
            forwarding
                .begin_route_bind_relay_for(
                    id,
                    sink,
                    subc_protocol::PROTOCOL_VERSION,
                    1,
                    MODULE_ID,
                    Principal::Direct,
                    None,
                    None,
                    "test".into(),
                    None,
                    None,
                    RouteAuthority {
                        incarnation: "daemon".into(),
                        expect_target: Some(pin.clone()),
                        ..RouteAuthority::default()
                    },
                    Instant::now() + Duration::from_secs(2),
                    false,
                    None,
                )
                .await
        };
        let incumbent = reserve(200).await.unwrap();
        assert_eq!(incumbent.endpoint, fixture.incumbent);

        forwarding.cutover_candidate(MODULE_ID).unwrap().unwrap();
        match reserve(201).await {
            Err(RouteBindReservationError::TargetChanged { expected, current }) => {
                assert_eq!(expected, pin);
                assert_eq!(
                    current,
                    Some(RouteTargetPin {
                        incarnation: "daemon".into(),
                        spawn: 2
                    })
                );
            }
            Err(other) => panic!("expected target_changed, got {other:?}"),
            Ok(_) => panic!("the candidate must not be reserved with an incumbent pin"),
        }
    }

    /// A child carried across an in-place upgrade keeps the incarnation it was
    /// launched under. The catalog pins it by that incarnation, so the bind
    /// must match that pin, not one naming the running daemon's incarnation.
    #[tokio::test]
    async fn route_open_expect_target_matches_a_carried_child_by_its_launch_incarnation() {
        let fixture = swap_fixture();
        let forwarding = &fixture.forwarding;
        forwarding
            .bind_target_authority(
                fixture.incumbent_connection,
                SpawnAuthorityRecord::new("previous-daemon", 3, MODULE_ID),
                None,
            )
            .unwrap();
        let reserve = async |raw, incarnation: &str| {
            let (id, sink, _rx) = client(raw);
            forwarding
                .begin_route_bind_relay_for(
                    id,
                    sink,
                    subc_protocol::PROTOCOL_VERSION,
                    1,
                    MODULE_ID,
                    Principal::Direct,
                    None,
                    None,
                    "test".into(),
                    None,
                    None,
                    RouteAuthority {
                        incarnation: "running-daemon".into(),
                        expect_target: Some(RouteTargetPin {
                            incarnation: incarnation.into(),
                            spawn: 3,
                        }),
                        ..RouteAuthority::default()
                    },
                    Instant::now() + Duration::from_secs(2),
                    false,
                    None,
                )
                .await
        };
        let carried = reserve(200, "previous-daemon").await.unwrap();
        assert_eq!(carried.endpoint, fixture.incumbent);
        match reserve(201, "running-daemon").await {
            Err(RouteBindReservationError::TargetChanged { current, .. }) => assert_eq!(
                current,
                Some(RouteTargetPin {
                    incarnation: "previous-daemon".into(),
                    spawn: 3
                })
            ),
            Err(other) => panic!("expected target_changed, got {other:?}"),
            Ok(_) => panic!("a pin naming the running daemon must not match a carried child"),
        }
    }

    /// The cutover linearization point. A relay reserved on the incumbent before
    /// cutover must never become a route on the incumbent, and every relay
    /// reserved after it must land on the promoted candidate.
    #[test]
    fn relay_reserved_before_cutover_never_commits_and_later_relays_land_on_the_candidate() {
        let fixture = swap_fixture();
        let forwarding = &fixture.forwarding;
        let (early_client, early_sink, _early_rx) = client(200);
        let mut early = forwarding
            .begin_route_bind_relay_for_test(early_client, early_sink, 1, MODULE_ID)
            .unwrap();
        assert_eq!(early.endpoint, fixture.incumbent);
        assert_eq!(
            forwarding
                .mark_route_bind_relay_enqueued(early.endpoint, early.corr)
                .unwrap(),
            RouteBindRelayMark::Marked
        );

        let cutover = forwarding.cutover_candidate(MODULE_ID).unwrap().unwrap();
        assert_eq!(
            cutover,
            ForwardingCutover {
                promoted: fixture.candidate,
                incumbent: Some(fixture.incumbent),
            }
        );

        // A route.open reserved after cutover goes to the promoted candidate.
        let (late_client, late_sink, _late_rx) = client(201);
        let late = forwarding
            .begin_route_bind_relay_for_test(late_client, late_sink, 2, MODULE_ID)
            .unwrap();
        assert_eq!(
            late.endpoint, fixture.candidate,
            "a route.open after cutover was reserved on the incumbent"
        );

        // The incumbent acks the early relay after cutover.
        let completion = forwarding
            .complete_pending_relay(
                fixture.incumbent_connection,
                early.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .expect("a superseded endpoint's ack is not an error on its connection");
        assert!(completion.settled);
        assert!(
            !committed_endpoints(forwarding).contains(&fixture.incumbent),
            "a relay reserved before cutover committed a route on the incumbent"
        );
        let goodbye = completion
            .abandoned
            .expect("the incumbent is told to drop the binding it just created");
        assert_eq!(goodbye.connection_id, fixture.incumbent_connection);
        assert_eq!(goodbye.channel, early.module_channel);
        assert_eq!(goodbye.epoch, early.module_epoch);
        assert_eq!(goodbye.kind, GoodbyeTargetKind::Module);
        match early.receiver.try_recv() {
            Ok(RouteBindRelayOutcome::DaemonRejected(body)) => {
                assert_eq!(body.code, "module_reloading")
            }
            other => panic!("expected a retryable module_reloading answer, got {other:?}"),
        }
        assert!(matches!(
            forwarding
                .lookup_data_route(early_client, early.client_channel, early.client_epoch)
                .unwrap(),
            DataRoute::Client(DataRouteState::Absent)
        ));

        // The late relay commits on the candidate; only its pair stays reserved
        // until then.
        assert_eq!(forwarding.reserved_route_count().unwrap(), (1, 1));
        forwarding
            .complete_pending_relay(
                fixture.candidate_connection,
                late.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        assert_eq!(forwarding.reserved_route_count().unwrap(), (0, 0));
        assert_eq!(committed_endpoints(forwarding), vec![fixture.candidate]);
    }

    #[test]
    fn endpoint_drain_after_cutover_drains_the_incumbent_not_the_promoted_candidate() {
        let fixture = swap_fixture();
        let forwarding = &fixture.forwarding;
        // One bound route and one in-flight relay on the incumbent.
        let (bound_client, bound_sink, _bound_rx) = client(200);
        let bound = forwarding
            .begin_route_bind_relay_for_test(bound_client, bound_sink, 1, MODULE_ID)
            .unwrap();
        forwarding
            .complete_pending_relay(
                fixture.incumbent_connection,
                bound.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        let (pending_client, pending_sink, _pending_rx) = client(201);
        let mut in_flight = forwarding
            .begin_route_bind_relay_for_test(pending_client, pending_sink, 2, MODULE_ID)
            .unwrap();
        forwarding
            .mark_route_bind_relay_enqueued(in_flight.endpoint, in_flight.corr)
            .unwrap();

        let incumbent = forwarding
            .cutover_candidate(MODULE_ID)
            .unwrap()
            .unwrap()
            .incumbent
            .unwrap();
        let target = forwarding
            .begin_endpoint_drain(incumbent, RouteCloseReason::Restart)
            .unwrap()
            .expect("the superseded incumbent is still registered");

        assert_eq!(target.endpoint, fixture.incumbent);
        assert!(forwarding.endpoint_is_draining(fixture.incumbent).unwrap());
        assert!(!forwarding.endpoint_is_draining(fixture.candidate).unwrap());
        assert!(!forwarding.module_is_draining(MODULE_ID).unwrap());
        assert_eq!(target.abandoned_bindings.len(), 1);
        assert_eq!(
            target.abandoned_bindings[0].channel,
            in_flight.module_channel
        );
        assert!(matches!(
            in_flight.receiver.try_recv(),
            Ok(RouteBindRelayOutcome::DaemonRejected(body)) if body.code == "module_reloading"
        ));
        assert_eq!(
            forwarding.endpoint_routes(fixture.incumbent).unwrap().len(),
            1,
            "the incumbent's bound route stays until its drain finishes"
        );

        let (next_client, next_sink, _next_rx) = client(202);
        let next = forwarding
            .begin_route_bind_relay_for_test(next_client, next_sink, 3, MODULE_ID)
            .expect("the promoted candidate keeps accepting routes");
        assert_eq!(next.endpoint, fixture.candidate);
    }

    /// An endpoint replaced WITHOUT a promotion (a successor registered over it
    /// as an ordinary active HELLO) is stale, not superseded, and its ack still
    /// fails the acking connection exactly as it did before swap slots existed:
    /// `StaleModuleEndpoint`, the reservation indexes already stripped, and the
    /// waiting client's sender dropped unanswered.
    #[test]
    fn stale_endpoint_ack_without_a_promotion_still_fails_as_before() {
        let forwarding = ForwardingTable::default();
        let first_connection = ConnectionId::new(70);
        let (first_tx, _first_rx) = mpsc::channel(8);
        forwarding
            .register_module_connection(
                first_connection,
                MODULE_ID.to_string(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(first_tx),
            )
            .unwrap();
        let (client_connection, client_sink, _client_rx) = client(200);
        let mut pending = forwarding
            .begin_route_bind_relay_for_test(client_connection, client_sink, 1, MODULE_ID)
            .unwrap();
        let (second_tx, _second_rx) = mpsc::channel(8);
        forwarding
            .register_module_connection(
                ConnectionId::new(80),
                MODULE_ID.to_string(),
                2,
                Concurrency::ModuleManaged,
                FrameSink::new(second_tx),
            )
            .unwrap();

        assert_eq!(
            forwarding
                .complete_pending_relay(
                    first_connection,
                    pending.corr,
                    RouteBindRelayOutcome::Accepted
                )
                .unwrap_err(),
            ForwardingError::StaleModuleEndpoint
        );
        assert!(committed_endpoints(&forwarding).is_empty());
        assert_eq!(forwarding.reserved_route_count().unwrap(), (0, 0));
        assert!(matches!(
            pending.receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn cleanup_releases_candidate_and_superseded_slots_without_touching_the_active_one() {
        // A candidate whose connection drops leaves the incumbent routable.
        let fixture = swap_fixture();
        let forwarding = &fixture.forwarding;
        assert!(forwarding
            .cleanup_connection(fixture.candidate_connection)
            .unwrap()
            .is_empty());
        assert_eq!(forwarding.cutover_candidate(MODULE_ID).unwrap(), None);
        let (client_connection, client_sink, _client_rx) = client(200);
        assert_eq!(
            forwarding
                .begin_route_bind_relay_for_test(client_connection, client_sink, 1, MODULE_ID)
                .unwrap()
                .endpoint,
            fixture.incumbent
        );

        // After a cutover, the incumbent's teardown releases its own routes and
        // leaves the promoted candidate in place.
        let fixture = swap_fixture();
        let forwarding = &fixture.forwarding;
        let (bound_client, bound_sink, _bound_rx) = client(200);
        let bound = forwarding
            .begin_route_bind_relay_for_test(bound_client, bound_sink, 1, MODULE_ID)
            .unwrap();
        forwarding
            .complete_pending_relay(
                fixture.incumbent_connection,
                bound.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        forwarding.cutover_candidate(MODULE_ID).unwrap().unwrap();
        let released = forwarding
            .cleanup_connection(fixture.incumbent_connection)
            .unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].connection_id, bound_client);
        assert!(forwarding
            .read_inner()
            .unwrap()
            .superseded_endpoints
            .is_empty());
        assert!(forwarding.has_live_module_connection(MODULE_ID).unwrap());
        let (next_client, next_sink, _next_rx) = client(201);
        assert_eq!(
            forwarding
                .begin_route_bind_relay_for_test(next_client, next_sink, 2, MODULE_ID)
                .unwrap()
                .endpoint,
            fixture.candidate
        );
    }
}
