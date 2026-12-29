//! The daemon's scope table.
//!
//! A scope is an owned identity record for a session, keyed `(owner, ref)`. The
//! owner is the module whose own registered connection synced it; the daemon
//! never takes the owner from a request body. Everything here is in memory and
//! starts empty in every daemon incarnation: owners re-sync after a restart and
//! readers hold until they do (`docs/designs/daemon-scopes.md`, sections 2, 3,
//! 5 and 6).
//!
//! The table owns scope state and its injected wall clock. The control handler
//! determines the syncing owner and whether its connection belongs to that
//! owner's current launch, then passes both values to the table. Each rule
//! below can therefore be tested without a socket.
//!
//! Route admission ([`ScopeTable::admit`]) reads the table and returns the stamp
//! for the bind and the tag it was taken at. A sync reports each scope whose
//! `(scope_epoch, version)` it changed ([`ScopeTagChange`]), with which live
//! routes the change closes ([`ScopeDrain`]), so the caller publishes the tags
//! into the forwarding table and closes those routes in the same step: a bind
//! commit compares its captured tag against the published one and must never
//! take the scope lock.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    sync::Arc,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use subc_protocol::{
    call_mode::CALL_MODES_CAPABILITY,
    error_codes,
    manifest::CapabilityDeclarations,
    scope::{
        FederatedAttributes, ParentState, ScopeAttributes, ScopeEnd, ScopeEndOutcome,
        ScopeEndResult, ScopeEnded, ScopeKind, ScopeParent, ScopeRecord, ScopeRecordOutcome,
        ScopeRecordResult, ScopeSelector, ScopeStamp, ScopeStatus, AGENT_RUN_SCOPES_CAPABILITY,
        FLOW_SCOPES_CAPABILITY, MAX_CARRIER_TARGETS, MAX_LIVE_SCOPES_PER_OWNER,
        MAX_SCOPE_ATTRIBUTE_BYTES, MAX_SCOPE_EXPIRY_AHEAD_MS, MAX_SCOPE_TOMBSTONES_PER_OWNER,
        WORKER_RUNS_CAPABILITY,
    },
    Principal, RouteCloseReason,
};

use crate::registry::ConnectionId;

pub(crate) mod admission;
mod billing;
pub(crate) mod personal;

use billing::{BillingIdentity, BillingLink, EndedBilling};

/// The code a malformed sync body is refused with, the same one the control
/// plane uses for any body that does not parse.
const INVALID_CONTROL_BODY: &str = "invalid_control_body";

fn same_federated_identity(
    a: Option<&FederatedAttributes>,
    b: Option<&FederatedAttributes>,
) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same_identity(b),
        (None, None) => true,
        _ => false,
    }
}

/// Display renames refresh the stored record without changing the [`ScopeTag`]
/// fence used to validate in-flight binds.
/// Preserve structural equality for every other field, including future fields.
fn same_record_identity(a: &ScopeRecord, b: &ScopeRecord) -> bool {
    if a == b {
        return true;
    }
    if !same_federated_identity(
        a.attributes.federated.as_ref(),
        b.attributes.federated.as_ref(),
    ) {
        return false;
    }
    let mut comparable = a.clone();
    comparable.attributes.federated = b.attributes.federated.clone();
    comparable == *b
}

/// Whether a connection belongs to its owner's current supervised launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LaunchStanding {
    Current,
    NotCurrent,
    /// The daemon cannot tell yet: the launch record is briefly busy, or a
    /// cutover has promoted the registration but not yet rewritten the launch
    /// record. A refusal for this reason is retryable, never terminal.
    Unsettled,
}

impl From<bool> for LaunchStanding {
    fn from(current: bool) -> Self {
        if current {
            Self::Current
        } else {
            Self::NotCurrent
        }
    }
}

/// The refusal for [`LaunchStanding::Unsettled`]: the daemon's generic
/// retryable code, so no new wire constant is needed.
pub(crate) const SCOPE_AUTHORITY_UNSETTLED: &str = "busy";

/// The launch nonce each module connection presented in its HELLO, kept so the
/// scope table can tell whether a connection belongs to its module's current
/// launch. The registry keeps no nonce, and the supervisor's record says only
/// which nonce is current, not which connection holds it.
#[derive(Default)]
pub(crate) struct HelloLaunchNonces {
    by_connection: HashMap<ConnectionId, String>,
}

// Hand-written so no launch nonce is ever printed. Each nonce is the credential
// that attributes a connection to a supervised module, and a derived Debug
// would write every module's nonce into any log line or panic message that
// formats the handler or this map. Same reasoning as ConsumerIdentity's Debug.
impl std::fmt::Debug for HelloLaunchNonces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelloLaunchNonces")
            .field("connections", &self.by_connection.len())
            .finish()
    }
}

impl HelloLaunchNonces {
    /// Record what `connection_id` presented, replacing any earlier HELLO on the
    /// same connection. `None` forgets it: a HELLO without a nonce proves no
    /// launch.
    pub(crate) fn record(&mut self, connection_id: ConnectionId, nonce: Option<&str>) {
        match nonce {
            Some(nonce) if !nonce.is_empty() => {
                self.by_connection.insert(connection_id, nonce.to_string());
            }
            _ => {
                self.by_connection.remove(&connection_id);
            }
        }
    }

    pub(crate) fn forget(&mut self, connection_id: ConnectionId) {
        self.by_connection.remove(&connection_id);
    }

    /// The launch nonce this connection presented at HELLO, if any. Unlike
    /// [`Self::presented`], this does not compare it with the module's current
    /// launch: during a blue/green swap two launches of one module are live, and
    /// the caller asks the supervisor whether either of them issued this nonce.
    pub(crate) fn nonce(&self, connection_id: ConnectionId) -> Option<&str> {
        self.by_connection.get(&connection_id).map(String::as_str)
    }

    /// Whether `connection_id` presented `current`, the module's recorded
    /// spawn nonce. No recorded nonce (a module the supervisor did not spawn)
    /// is never current.
    pub(crate) fn presented(&self, connection_id: ConnectionId, current: Option<&str>) -> bool {
        match (self.by_connection.get(&connection_id), current) {
            (Some(presented), Some(current)) => {
                constant_time_eq(presented.as_bytes(), current.as_bytes())
            }
            _ => false,
        }
    }
}

/// Byte comparison whose time does not depend on where the inputs differ, so
/// comparing a presented nonce leaks nothing about how much of it matched.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn bind_proof_matches(proof: &str, hash: &str) -> bool {
    let mut decoded = [0u8; 32];
    if proof.len() != 43 || URL_SAFE_NO_PAD.decode_slice(proof, &mut decoded) != Ok(32) {
        return false;
    }
    // The stored hash is validated before entering the table. Compare digest
    // bytes in constant time; neither the proof nor its digest enters a stamp.
    let nibble = |b: u8| if b <= b'9' { b - b'0' } else { b - b'a' + 10 };
    let expected: [u8; 32] = std::array::from_fn(|i| {
        (nibble(hash.as_bytes()[2 * i]) << 4) | nibble(hash.as_bytes()[2 * i + 1])
    });
    bool::from(Sha256::digest(decoded).as_slice().ct_eq(&expected))
}

/// What a bind captures at admission and compares at commit: the session the
/// scope names and the daemon's counter of its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScopeTag {
    pub(crate) scope_epoch: u64,
    pub(crate) version: u64,
}

/// One scope whose tag a sync changed. `after: None` means the scope ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeTagChange {
    pub(crate) owner: String,
    pub(crate) scope_ref: String,
    pub(crate) before: Option<ScopeTag>,
    pub(crate) after: Option<ScopeTag>,
    /// Which live routes under the scope's `before` epoch the change closes.
    pub(crate) drain: ScopeDrain,
}

/// Which live routes a change to one scope closes (the drain table in
/// `docs/scopes.md`). Ending a scope or its parent closes routes, as does
/// changing any identity input used to derive a remote claim, including enabling
/// delegation. Removing a carrier or target closes only its affected routes.
/// Adding carriers or targets leaves existing routes and in-flight calls alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScopeDrain {
    /// Nothing: a carrier or target added, `child_owners` changed, a parent
    /// link going from pending to linked, or a change to no identity input.
    Nothing,
    /// Every route under the scope, with this reason.
    All(RouteCloseReason),
    /// Only routes opened by these carriers: every such route when the
    /// allowance is `None` (the carrier entry was removed), or those whose
    /// target module is outside the allowance (targets were removed).
    Carriers(Vec<(Principal, Option<BTreeSet<String>>)>),
}

impl ScopeDrain {
    /// Rank for combining two drains of one scope in the same sync: closing
    /// every route beats closing some carriers' routes, and among reasons
    /// that close every route the most final is reported (the scope ended,
    /// then its parent ended, then its delegation changed), so a client is
    /// told the reason that also explains why reopening will not work.
    fn rank(&self) -> u8 {
        match self {
            Self::Nothing => 0,
            Self::Carriers(_) => 1,
            Self::All(RouteCloseReason::ScopeDelegationChanged) => 2,
            Self::All(RouteCloseReason::ScopeParentEnded) => 3,
            Self::All(_) => 4,
        }
    }

    fn widen(self, other: ScopeDrain) -> ScopeDrain {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }
}

/// The modules one principal may open to under a record: `None` if it may not
/// open at all, `Some(None)` for any module, `Some(Some(set))` for those only.
/// The owner is not a carrier and is not answered here.
fn carrier_allowance(
    record: &ScopeRecord,
    principal: &Principal,
) -> Option<Option<BTreeSet<String>>> {
    let mut allowance: Option<Option<BTreeSet<String>>> = None;
    for carrier in record.carriers.iter().filter(|c| &c.principal == principal) {
        allowance = Some(match (allowance, &carrier.targets) {
            (Some(None), _) | (_, None) => None,
            (Some(Some(mut set)), Some(targets)) => {
                set.extend(targets.iter().cloned());
                Some(set)
            }
            (None, Some(targets)) => Some(targets.iter().cloned().collect()),
        });
    }
    allowance
}

/// Which routes of the same scope a content change at one epoch closes.
fn drain_for_change(before: &LiveScope, after: &LiveScope) -> ScopeDrain {
    let mut drain = ScopeDrain::Nothing;
    let mut narrowed = Vec::new();
    let mut principals: Vec<&Principal> = Vec::new();
    for carrier in &before.record.carriers {
        if !principals.contains(&&carrier.principal) {
            principals.push(&carrier.principal);
        }
    }
    for principal in principals {
        let was = carrier_allowance(&before.record, principal);
        let now = carrier_allowance(&after.record, principal);
        match (was, now) {
            (Some(_), None) => narrowed.push((principal.clone(), None)),
            (Some(None), Some(Some(set))) => narrowed.push((principal.clone(), Some(set))),
            (Some(Some(old)), Some(Some(set))) if !old.is_subset(&set) => {
                narrowed.push((principal.clone(), Some(set)))
            }
            _ => {}
        }
    }
    if !narrowed.is_empty() {
        drain = ScopeDrain::Carriers(narrowed);
    }
    let before_attributes = &before.record.attributes;
    let after_attributes = &after.record.attributes;
    if before_attributes.delegates != after_attributes.delegates
        || before_attributes.agent_id != after_attributes.agent_id
        || before_attributes.on_behalf_of_agent != after_attributes.on_behalf_of_agent
        || before_attributes.flow_id != after_attributes.flow_id
        || before_attributes.run_id != after_attributes.run_id
        || before_attributes.flow_version != after_attributes.flow_version
        || before_attributes.flow_code_hash != after_attributes.flow_code_hash
        || before_attributes.flow_install_id != after_attributes.flow_install_id
        || before.record.kind != after.record.kind
        || before.owner_authorized != after.owner_authorized
    {
        drain = drain.widen(ScopeDrain::All(RouteCloseReason::ScopeDelegationChanged));
    }
    if after.parent_state == Some(ParentState::Ended)
        && before.parent_state != Some(ParentState::Ended)
    {
        drain = drain.widen(ScopeDrain::All(RouteCloseReason::ScopeParentEnded));
    }
    drain
}

/// The scope a pending bind or a live route was admitted under, as the
/// forwarding table keeps it: enough to compare against the published tag at
/// commit and to find the route when the scope changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundScope {
    pub(crate) owner: String,
    pub(crate) scope_ref: String,
    pub(crate) tag: ScopeTag,
    pub(crate) workdir: Option<String>,
    // Shared by pending and committed forwarding entries, so moving a bind
    // into a route never creates an idle window.
    _lease: Arc<ScopeBindLease>,
}

#[derive(Debug)]
struct ScopeBindLease {
    binds: Arc<std::sync::atomic::AtomicUsize>,
    released: std::sync::atomic::AtomicBool,
    presence: Option<Arc<std::sync::atomic::AtomicBool>>,
    served_modules: Arc<std::sync::Mutex<BTreeSet<String>>>,
    /// The scope's absolute deadline when the bind was admitted, and the wall
    /// clock the scope table judges expiry by. Bind commit and live request
    /// admission both check these without taking the scope lock again.
    expires_at_ms: Option<u64>,
    billing_parent_deadline: Option<u64>,
    wall_clock: LeaseWallClock,
    expiry_requested: std::sync::atomic::AtomicBool,
}

struct LeaseWallClock(Arc<dyn Fn() -> u64 + Send + Sync>);

impl std::fmt::Debug for LeaseWallClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LeaseWallClock")
    }
}

impl PartialEq for ScopeBindLease {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.binds, &other.binds)
    }
}

impl Eq for ScopeBindLease {}

impl Drop for ScopeBindLease {
    fn drop(&mut self) {
        self.release();
    }
}

impl ScopeBindLease {
    fn release(&self) {
        if !self
            .released
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            self.binds.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl BoundScope {
    /// Called only after the target acknowledges `route.bind` and the
    /// acknowledgement is accepted.
    pub(crate) fn record_served(&self, module_id: &str, verified_prefix_owner: Option<&str>) {
        let mut served = self
            ._lease
            .served_modules
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        served.insert(module_id.to_owned());
        if let Some(owner) = verified_prefix_owner {
            served.insert(owner.to_owned());
        }
    }

    pub(crate) fn commit_presence(&self) {
        if let Some(presence) = &self._lease.presence {
            presence.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Data dispatch can retain binding snapshots after a route closes. Release
    /// usage at table removal rather than waiting for those snapshots to drop.
    pub(crate) fn release_bind(&self) {
        self._lease.release();
    }

    /// The elapsed deadline and the wall time at which it was observed.
    pub(crate) fn observed_expiry(&self) -> Option<(u64, u64)> {
        let deadline = self._lease.expires_at_ms?;
        let now = (self._lease.wall_clock.0)();
        (deadline <= now).then_some((deadline, now))
    }

    /// Only the first request to observe expiry on this bind needs to wake the sweep.
    pub(crate) fn request_expiry_once(&self) -> bool {
        !self
            ._lease
            .expiry_requested
            .swap(true, std::sync::atomic::Ordering::Relaxed)
    }

    /// The refusal for a bind whose scope's absolute deadline has passed by
    /// the scope table's wall clock, even if no expiry sweep has published
    /// that yet. It is the refusal an open gets when it arrives after expiry.
    pub(crate) fn deadline_refusal(&self) -> Option<subc_protocol::ErrorBody> {
        if self
            ._lease
            .billing_parent_deadline
            .is_some_and(|deadline| deadline <= (self._lease.wall_clock.0)())
        {
            return Some(subc_protocol::ErrorBody::new(
                error_codes::SCOPE_PARENT_ENDED,
                "the parent link for this scope's billing has ended",
            ));
        }
        let (deadline, _) = self.observed_expiry()?;
        Some(subc_protocol::ErrorBody::new(
            error_codes::SCOPE_NOT_LIVE,
            format!(
                "scope '{}' of {} deadline {deadline} has passed",
                self.scope_ref, self.owner
            ),
        ))
    }
}

/// An admitted scoped open: what the bind is stamped with, and the tag the
/// commit compares against the published one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeAdmission {
    pub(crate) owner: String,
    pub(crate) stamp: ScopeStamp,
    pub(crate) tag: ScopeTag,
    /// Daemon-only routing instruction, kept outside the provider stamp.
    pub(crate) stamp_required: bool,
}

/// Refuse before relaying a flow bind unless the target promises flow
/// behaviour. Decoding the stamp does not prove correct handling of approvals,
/// writes or grants. Never strip the field: without it a flow could run as
/// its owner's ordinary session.
pub(crate) fn check_target_flow_support(
    stamp: &ScopeStamp,
    target_module: &str,
    capabilities: Option<&CapabilityDeclarations>,
) -> Result<(), ScopeAdmissionRefusal> {
    check_target_federated_support(stamp, target_module, capabilities)?;
    personal::check_target_support(stamp, target_module, capabilities)?;
    if stamp.attributes.flow_id.is_none() {
        return Ok(());
    }
    let supported = capabilities.is_some_and(|capabilities| {
        capabilities.provides.iter().any(|capability| {
            capability == FLOW_SCOPES_CAPABILITY || capability == CALL_MODES_CAPABILITY
        })
    });
    if supported {
        return Ok(());
    }
    Err(ScopeAdmissionRefusal {
        code: error_codes::TARGET_FLOW_UNSUPPORTED,
        message: format!(
            "target module '{target_module}' does not provide capability \
             '{CALL_MODES_CAPABILITY}' or '{FLOW_SCOPES_CAPABILITY}', required for a scope carrying flow_id"
        ),
    })
}

pub(crate) fn target_supports_federated(capabilities: Option<&CapabilityDeclarations>) -> bool {
    capabilities.is_some_and(|caps| {
        caps.provides
            .iter()
            .any(|cap| cap == subc_protocol::scope::SCOPE_FEDERATED_CAPABILITY)
    })
}

/// An unstamped route can inherit permissions shared by all programs on a paired peer.
/// Runs and flows must never fall back to those shared permissions.
pub(crate) fn check_target_federated_support(
    stamp: &ScopeStamp,
    target_module: &str,
    capabilities: Option<&CapabilityDeclarations>,
) -> Result<(), ScopeAdmissionRefusal> {
    use subc_protocol::scope::RemoteClaim;
    if stamp.kind == ScopeKind::Federated
        && !target_supports_federated(capabilities)
        && stamp
            .attributes
            .federated
            .as_ref()
            .and_then(|facts| facts.remote_claim.as_ref())
            .is_some_and(|claim| {
                matches!(claim, RemoteClaim::Flow { .. } | RemoteClaim::Run { .. })
            })
    {
        return Err(ScopeAdmissionRefusal {
            code: error_codes::TARGET_FEDERATED_UNSUPPORTED,
            message: format!("target module '{target_module}' does not provide scope-federated/v1"),
        });
    }
    Ok(())
}

pub(crate) fn check_target_required_stamp(
    required: bool,
    target_module: &str,
    capabilities: Option<&CapabilityDeclarations>,
) -> Result<(), ScopeAdmissionRefusal> {
    if required && !target_supports_federated(capabilities) {
        return Err(ScopeAdmissionRefusal {
            code: error_codes::FEDERATED_STAMP_REQUIRED,
            message: format!(
                "target module '{target_module}' cannot receive the required federated stamp"
            ),
        });
    }
    Ok(())
}

/// A worker run: a run scope attributed to a Fonso through
/// `on_behalf_of_agent` but without its `agent_id`, so it carries none of that
/// Fonso's authority. Record validation guarantees a `run_id` without `agent_id`
/// carries `on_behalf_of_agent`, so the test needs only the first two fields.
pub(crate) fn is_worker_run(stamp: &ScopeStamp) -> bool {
    stamp.attributes.run_id.is_some() && stamp.attributes.agent_id.is_none()
}

/// The role whose provider judges tool calls through hooks, with its version, as the
/// public contract `cortexkit-role-step-transform-provider` names them.
const HOOK_ROLE: (&str, &str) = ("step-transform-provider", "v2");
/// The capability with which a manifest says that it provides [`HOOK_ROLE`].
const HOOK_ROLE_CAPABILITY: &str = "step-transform-provider/v2";

/// Whether a route is for hooks and nothing else: it selects only the hook role, and
/// the target provides that role.
///
/// The run gates protect a module that acts for a Fonso: one that doesn't know runs
/// could take a program's call for the Fonso's own. On a hook route the target acts for
/// nobody. It judges a call that another module carries out, and its contract says that
/// a module which runs programs asks it about their calls, too. A route that selects any
/// other role as well can carry tool calls, so it keeps the gates.
fn is_hook_route(
    role_versions: Option<&BTreeMap<String, String>>,
    capabilities: Option<&CapabilityDeclarations>,
) -> bool {
    let (role, version) = HOOK_ROLE;
    role_versions.is_some_and(|selected| {
        selected.len() == 1 && selected.get(role).is_some_and(|chosen| chosen == version)
    }) && capabilities.is_some_and(|caps| {
        caps.provides
            .iter()
            .any(|provided| provided == HOOK_ROLE_CAPABILITY)
    })
}

/// A run requires `call-modes/v1` or, during migration, `agent-run-scopes/v1`.
/// Delegating runs require `call-modes/v1`: legacy providers assumed a run never
/// carries its Fonso's authority, so decoding the stamp alone is not sufficient.
/// A worker run requires `worker-runs/v1` and nothing else admits it: both older
/// capabilities were written assuming a run carries its Fonso's identity, so a
/// provider declaring only those could read a run without `agent_id` wrongly.
/// A hook route needs none of them, see [`is_hook_route`].
pub(crate) fn check_target_agent_run_support(
    stamp: &ScopeStamp,
    role_versions: Option<&BTreeMap<String, String>>,
    target_module: &str,
    capabilities: Option<&CapabilityDeclarations>,
) -> Result<(), ScopeAdmissionRefusal> {
    if stamp.attributes.run_id.is_none() || is_hook_route(role_versions, capabilities) {
        return Ok(());
    }
    let provides = |wanted: &str| {
        capabilities.is_some_and(|caps| caps.provides.iter().any(|cap| cap == wanted))
    };
    if is_worker_run(stamp) {
        if provides(WORKER_RUNS_CAPABILITY) {
            return Ok(());
        }
        return Err(ScopeAdmissionRefusal {
            code: error_codes::TARGET_AGENT_RUN_UNSUPPORTED,
            message: format!(
                "target module '{target_module}' does not provide capability \
                 '{WORKER_RUNS_CAPABILITY}', required for a worker run scope (run_id without agent_id)"
            ),
        });
    }
    if provides(CALL_MODES_CAPABILITY)
        || (!stamp.attributes.delegates && provides(AGENT_RUN_SCOPES_CAPABILITY))
    {
        return Ok(());
    }
    Err(ScopeAdmissionRefusal {
        code: error_codes::TARGET_AGENT_RUN_UNSUPPORTED,
        message: if stamp.attributes.delegates {
            format!("target module '{target_module}' does not provide capability '{CALL_MODES_CAPABILITY}', required for a run scope delegating Fonso authority")
        } else {
            format!("target module '{target_module}' does not provide capability '{CALL_MODES_CAPABILITY}' or '{AGENT_RUN_SCOPES_CAPABILITY}', required for a scope carrying run_id")
        },
    })
}

/// A refused scoped open: a code from `error_codes` and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeAdmissionRefusal {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

/// The reply contents and tag changes produced by an accepted sync or apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncApplied {
    pub(crate) results: Vec<ScopeRecordResult>,
    pub(crate) end_results: Vec<ScopeEndResult>,
    pub(crate) ended: Vec<ScopeEnded>,
    pub(crate) owner_ended: Vec<(ScopeEnded, EndCause)>,
    pub(crate) tag_changes: Vec<ScopeTagChange>,
    pub(crate) expired: Vec<ScopeExpired>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeExpired {
    pub(crate) owner: String,
    pub(crate) scope_ref: String,
    pub(crate) scope_epoch: u64,
    pub(crate) expires_at_ms: u64,
}

#[derive(Debug, Default)]
pub(crate) struct ExpirySwept {
    pub(crate) expired: Vec<ScopeExpired>,
    pub(crate) tag_changes: Vec<ScopeTagChange>,
}

/// One `scope.sync` (`end` is `None`: the records are the owner's whole set) or
/// one `scope.apply` (`end` is `Some`: the records and ends are a delta).
struct ScopeChange {
    generation: u64,
    scopes: ScopeRecords,
    end: Option<Vec<ScopeEnd>>,
}

/// Records prepared before the scope-table lock is taken. Filesystem failures
/// travel with their record index so a refused upsert can retain its live state.
pub(crate) struct ScopeRecords {
    pub(crate) records: Vec<ScopeRecord>,
    pub(crate) refusals: HashMap<usize, RecordRefusal>,
}

impl From<Vec<ScopeRecord>> for ScopeRecords {
    fn from(records: Vec<ScopeRecord>) -> Self {
        Self {
            records,
            refusals: HashMap::new(),
        }
    }
}

/// A refused sync or apply leaves the table unchanged, including sync authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncRefusal {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

/// The table's half of a `scope.describe` answer. The caller adds what the
/// table cannot know: the daemon incarnation and whether the owner is in the
/// supervisor's roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeDescription {
    pub(crate) status: ScopeStatus,
    pub(crate) scope_epoch: Option<u64>,
    pub(crate) owner_synced: bool,
    pub(crate) stamp: Option<ScopeStamp>,
}

#[derive(Debug, Clone)]
struct LiveScope {
    record: ScopeRecord,
    owner_authorized: bool,
    version: u64,
    /// `None` exactly when the record has no parent.
    parent_state: Option<ParentState>,
    billing_link: BillingLink,
    billing_identity: Option<BillingIdentity>,
    binds: Arc<std::sync::atomic::AtomicUsize>,
    presence: HashMap<ConnectionId, Arc<std::sync::atomic::AtomicBool>>,
    // Route-bind acknowledgement handling records history through this shared
    // set, avoiding the scope-table lock while the forwarding lock is held.
    // Each new epoch gets a fresh set.
    served_modules: Arc<std::sync::Mutex<BTreeSet<String>>>,
}

impl LiveScope {
    fn tag(&self) -> ScopeTag {
        ScopeTag {
            scope_epoch: self.record.scope_epoch,
            version: self.version,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyncAuthority {
    connection_id: ConnectionId,
    last_generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndCause {
    Expired,
    Omitted,
    NewEpoch,
    Ended,
}

impl EndCause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Omitted => "omitted",
            Self::NewEpoch => "new_epoch",
            Self::Ended => "ended",
        }
    }
}

/// Ended `(ref, scope_epoch)` pairs and their causes for this daemon incarnation,
/// oldest first, bounded by [`MAX_SCOPE_TOMBSTONES_PER_OWNER`]. Eviction never
/// causes a refusal. Describe reports `not_live` when no live record or
/// tombstone remains; admission refuses both ended and absent scopes.
#[derive(Debug, Default, Clone)]
struct Tombstones {
    order: VecDeque<(String, u64)>,
    by_ref: HashMap<String, BTreeMap<u64, EndCause>>,
}

impl Tombstones {
    fn insert(&mut self, scope_ref: &str, scope_epoch: u64, cause: EndCause) {
        let epochs = self.by_ref.entry(scope_ref.to_string()).or_default();
        if epochs.contains_key(&scope_epoch) {
            return;
        }
        epochs.insert(scope_epoch, cause);
        self.order.push_back((scope_ref.to_string(), scope_epoch));
        while self.order.len() > MAX_SCOPE_TOMBSTONES_PER_OWNER {
            let Some((evicted_ref, evicted_epoch)) = self.order.pop_front() else {
                break;
            };
            if let Some(epochs) = self.by_ref.get_mut(&evicted_ref) {
                epochs.remove(&evicted_epoch);
                if epochs.is_empty() {
                    self.by_ref.remove(&evicted_ref);
                }
            }
        }
    }

    fn cause(&self, scope_ref: &str, scope_epoch: u64) -> Option<EndCause> {
        self.by_ref
            .get(scope_ref)
            .and_then(|epochs| epochs.get(&scope_epoch).copied())
    }

    fn latest(&self, scope_ref: &str) -> Option<u64> {
        self.by_ref
            .get(scope_ref)
            .and_then(|epochs| epochs.last_key_value().map(|(epoch, _)| *epoch))
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.order.len()
    }
}

#[derive(Debug, Default, Clone)]
struct OwnerScopes {
    authority: Option<SyncAuthority>,
    /// Whether this owner has had a sync accepted in this incarnation. Readers
    /// need it to tell "not re-synced yet" from "gone", and parent links need
    /// it to tell "unverified" from "refused".
    synced: bool,
    live: BTreeMap<String, LiveScope>,
    tombstones: Tombstones,
    ended_billing: EndedBilling,
}

/// All scopes, per owner, for one daemon incarnation.
pub(crate) struct ScopeTable {
    federated_owner: String,
    /// Module ids whose scopes may carry authority attributes. Fixed for
    /// the daemon's life: the config key is restart-required, so no live route
    /// can hold an `owner_authorized` stamp its owner has since lost.
    authority_owners: BTreeSet<String>,
    /// Module ids with authority over flow identity and its optional author,
    /// but over no other gated attributes or scope kinds.
    flow_authority_owners: BTreeSet<String>,
    personal_scope_owners: BTreeSet<String>,
    owners: HashMap<String, OwnerScopes>,
    /// Source of every `version`. One counter for the whole table, so a version
    /// is never reused within an incarnation even across an epoch change.
    last_version: u64,
    watches: Vec<ScopeWatchLatch>,
    wall_clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    #[cfg(test)]
    link_lookups: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) idle_check_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

struct ScopeWatchLatch {
    remaining: Vec<subc_control::ScopeWatchSelector>,
    events: tokio::sync::watch::Sender<Vec<subc_control::ScopeWatchPush>>,
}

fn reserved_module_id(principal: &Principal) -> Option<&str> {
    match principal {
        Principal::Reserved { module_id } => Some(module_id),
        _ => None,
    }
}

fn reserved(module_id: &str) -> Principal {
    Principal::Reserved {
        module_id: module_id.to_string(),
    }
}

/// A per-record refusal: the code and a message naming what was wrong.
pub(crate) type RecordRefusal = (&'static str, String);

/// The owner whose sync is in progress, and its set as it will stand.
type Overlay<'a> = Option<(&'a str, &'a BTreeMap<String, ScopeRecord>)>;

type ScopeLinkKey<'a> = (&'a str, &'a str, u64);

#[derive(Default)]
struct LinkCycleCache<'a> {
    acyclic: HashSet<ScopeLinkKey<'a>>,
    cycles: HashMap<ScopeLinkKey<'a>, usize>,
    members: Vec<HashSet<(&'a str, &'a str)>>,
}

impl ScopeTable {
    pub(crate) fn new(authority_owners: impl IntoIterator<Item = String>) -> Self {
        Self {
            federated_owner: crate::daemon_config::default_federated_scope_owner(),
            authority_owners: authority_owners.into_iter().collect(),
            flow_authority_owners: BTreeSet::new(),
            personal_scope_owners: crate::daemon_config::default_personal_scope_owners()
                .into_iter()
                .collect(),
            owners: HashMap::new(),
            last_version: 0,
            watches: Vec::new(),
            wall_clock: Arc::new(crate::clock::wall_now_ms),
            #[cfg(test)]
            link_lookups: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            idle_check_hook: None,
        }
    }

    pub(crate) fn with_federated_owner(mut self, owner: String) -> Self {
        self.federated_owner = owner;
        self
    }

    pub(crate) fn with_flow_scope_authority_owners(
        mut self,
        owners: impl IntoIterator<Item = String>,
    ) -> Self {
        self.flow_authority_owners = owners.into_iter().collect();
        self
    }

    pub(crate) fn is_federated_owner(&self, owner: &Principal) -> bool {
        reserved_module_id(owner) == Some(self.federated_owner.as_str())
    }

    /// Share describe's reader gate with watches, including after an end.
    pub(crate) fn reader_permitted(
        &self,
        owner: &Principal,
        capabilities: Option<&subc_protocol::manifest::CapabilityDeclarations>,
    ) -> bool {
        !self.is_federated_owner(owner) || target_supports_federated(capabilities)
    }

    fn watch_state(
        &self,
        selector: &subc_control::ScopeWatchSelector,
    ) -> subc_control::ScopeWatchState {
        use subc_control::ScopeWatchStatus;
        let state =
            reserved_module_id(&selector.scope_ref.owner).and_then(|owner| self.owners.get(owner));
        let live = state.and_then(|state| state.live.get(&selector.scope_ref.scope_ref));
        let (status, by_epoch) = match live.map(|scope| scope.record.scope_epoch) {
            Some(epoch) if epoch == selector.epoch => (ScopeWatchStatus::Live, None),
            Some(epoch) if epoch > selector.epoch => (ScopeWatchStatus::Superseded, Some(epoch)),
            _ if state
                .and_then(|state| state.tombstones.latest(&selector.scope_ref.scope_ref))
                .is_some_and(|epoch| epoch >= selector.epoch) =>
            {
                (ScopeWatchStatus::Ended, None)
            }
            _ => (ScopeWatchStatus::UnknownScope, None),
        };
        subc_control::ScopeWatchState {
            scope_ref: selector.scope_ref.clone(),
            epoch: selector.epoch,
            status,
            by_epoch,
        }
    }

    /// Snapshot and subscribe under the same write lock as scope changes. Each
    /// terminal event stays latched until cancellation, even behind slow egress.
    pub(crate) fn watch(
        &mut self,
        selectors: Vec<subc_control::ScopeWatchSelector>,
        capabilities: Option<&subc_protocol::manifest::CapabilityDeclarations>,
    ) -> (
        Vec<subc_control::ScopeWatchState>,
        tokio::sync::watch::Receiver<Vec<subc_control::ScopeWatchPush>>,
    ) {
        use subc_control::ScopeWatchStatus;
        let mut remaining = Vec::new();
        let states = selectors
            .into_iter()
            .map(|selector| {
                if !self.reader_permitted(&selector.scope_ref.owner, capabilities) {
                    return subc_control::ScopeWatchState {
                        scope_ref: selector.scope_ref,
                        epoch: selector.epoch,
                        status: ScopeWatchStatus::UnknownScope,
                        by_epoch: None,
                    };
                }
                let state = self.watch_state(&selector);
                if matches!(
                    state.status,
                    ScopeWatchStatus::Live | ScopeWatchStatus::UnknownScope
                ) {
                    remaining.push(selector);
                }
                state
            })
            .collect();
        let (events, receiver) = tokio::sync::watch::channel(Vec::new());
        self.watches.retain(|watch| !watch.events.is_closed());
        self.watches.push(ScopeWatchLatch { remaining, events });
        (states, receiver)
    }

    fn notify_scope_watches(&mut self, changes: &[ScopeTagChange]) {
        use subc_control::{ScopeWatchEvent, ScopeWatchPush, ScopeWatchStatus};
        let changed: HashSet<_> = changes
            .iter()
            .map(|change| (change.owner.as_str(), change.scope_ref.as_str()))
            .collect();
        let mut watches = std::mem::take(&mut self.watches);
        watches.retain_mut(|watch| {
            if watch.events.is_closed() {
                return false;
            }
            let mut pending = Vec::new();
            watch.remaining.retain(|selector| {
                let Some(owner) = reserved_module_id(&selector.scope_ref.owner) else {
                    return true;
                };
                if !changed.contains(&(owner, selector.scope_ref.scope_ref.as_str())) {
                    return true;
                }
                let state = self.watch_state(selector);
                let event = match state.status {
                    ScopeWatchStatus::Ended => ScopeWatchEvent::Ended,
                    ScopeWatchStatus::Superseded => ScopeWatchEvent::Superseded,
                    _ => return true,
                };
                pending.push(ScopeWatchPush::new(
                    event,
                    state.scope_ref,
                    state.epoch,
                    state.by_epoch,
                ));
                false
            });
            if !pending.is_empty() {
                watch.events.send_modify(|events| events.extend(pending));
            }
            true
        });
        self.watches = watches;
    }

    pub(crate) fn set_wall_clock(&mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) {
        self.wall_clock = clock;
    }

    fn expire_owner(owner: &str, state: &mut OwnerScopes, now: u64) -> Vec<ScopeExpired> {
        let mut expired = Vec::new();
        state.live.retain(|scope_ref, scope| {
            let Some(deadline) = scope
                .record
                .expires_at_ms
                .filter(|deadline| *deadline <= now)
            else {
                return true;
            };
            state
                .tombstones
                .insert(scope_ref, scope.record.scope_epoch, EndCause::Expired);
            state.ended_billing.remember(scope_ref, scope);
            expired.push(ScopeExpired {
                owner: owner.to_string(),
                scope_ref: scope_ref.clone(),
                scope_epoch: scope.record.scope_epoch,
                expires_at_ms: deadline,
            });
            false
        });
        expired
    }

    /// Whether any live scope carries a deadline, which is when the expiry
    /// loop needs to tick.
    pub(crate) fn has_deadlines(&self) -> bool {
        self.owners.values().any(|state| {
            state
                .live
                .values()
                .any(|scope| scope.record.expires_at_ms.is_some())
        })
    }

    /// Wall time decides expiry; timers only prompt this operation. Authority
    /// and generation are deliberately independent of a scope's lifetime.
    pub(crate) fn sweep_expired(&mut self) -> ExpirySwept {
        self.sweep_expired_at((self.wall_clock)())
    }

    pub(crate) fn sweep_expired_at(&mut self, now: u64) -> ExpirySwept {
        let mut swept = ExpirySwept::default();
        let mut changed_owners = Vec::new();
        for (owner, state) in &mut self.owners {
            let before: HashMap<_, _> = state
                .live
                .iter()
                .filter(|(_, scope)| {
                    scope
                        .record
                        .expires_at_ms
                        .is_some_and(|deadline| deadline <= now)
                })
                .map(|(scope_ref, scope)| (scope_ref.clone(), scope.tag()))
                .collect();
            let expired = Self::expire_owner(owner, state, now);
            if !expired.is_empty() {
                for scope in &expired {
                    swept.tag_changes.push(ScopeTagChange {
                        owner: owner.clone(),
                        scope_ref: scope.scope_ref.clone(),
                        before: Some(before[&scope.scope_ref]),
                        after: None,
                        drain: ScopeDrain::All(RouteCloseReason::ScopeEnded),
                    });
                }
                changed_owners.push(owner.clone());
                swept.expired.extend(expired);
            }
        }
        for owner in changed_owners {
            self.refresh_links_to(&owner, &mut swept.tag_changes);
        }
        if !swept.expired.is_empty() {
            self.refresh_billing_links(&mut swept.tag_changes, now);
        }
        self.notify_scope_watches(&swept.tag_changes);
        swept
    }

    fn owner_authorized(&self, owner: &str) -> bool {
        owner != self.federated_owner && self.authority_owners.contains(owner)
    }

    fn flow_scope_authority_owner(&self, owner: &str) -> bool {
        owner != self.federated_owner && self.flow_authority_owners.contains(owner)
    }

    fn has_gated_attributes(record: &ScopeRecord) -> bool {
        record.attributes
            != ScopeAttributes::new()
                .with_federated(record.attributes.federated.clone())
                .with_personal(personal::marked(record))
    }

    fn next_version(&mut self) -> u64 {
        self.last_version += 1;
        self.last_version
    }

    /// Forget sync authority held by a connection that has gone away, so the
    /// owner's next connection to sync can take it.
    pub(crate) fn release_connection(&mut self, connection_id: ConnectionId) {
        for state in self.owners.values_mut() {
            for scope in state.live.values_mut() {
                scope.presence.remove(&connection_id);
            }
            if state
                .authority
                .is_some_and(|authority| authority.connection_id == connection_id)
            {
                state.authority = None;
            }
        }
    }

    /// Apply `owner`'s full scope set.
    ///
    /// `is_current_launch` answers, for a connection of this owner, whether it
    /// belongs to the owner's current launch: the one whose launch nonce the
    /// supervisor records as the module's spawn nonce. A blue/green candidate
    /// before cutover, an incumbent after it, and a module the supervisor did
    /// not spawn are all not current.
    pub(crate) fn sync<S: Into<LaunchStanding>>(
        &mut self,
        owner: &str,
        connection_id: ConnectionId,
        is_current_launch: impl Fn(ConnectionId) -> S,
        generation: u64,
        scopes: impl Into<ScopeRecords>,
    ) -> Result<SyncApplied, SyncRefusal> {
        self.change(
            owner,
            connection_id,
            is_current_launch,
            generation,
            scopes.into(),
            None,
        )
    }

    pub(crate) fn apply<S: Into<LaunchStanding>>(
        &mut self,
        owner: &str,
        connection_id: ConnectionId,
        is_current_launch: impl Fn(ConnectionId) -> S,
        generation: u64,
        upsert: impl Into<ScopeRecords>,
        end: Vec<ScopeEnd>,
    ) -> Result<SyncApplied, SyncRefusal> {
        self.change(
            owner,
            connection_id,
            is_current_launch,
            generation,
            upsert.into(),
            Some(end),
        )
    }

    fn change<S: Into<LaunchStanding>>(
        &mut self,
        owner: &str,
        connection_id: ConnectionId,
        is_current_launch: impl Fn(ConnectionId) -> S,
        generation: u64,
        scopes: ScopeRecords,
        end: Option<Vec<ScopeEnd>>,
    ) -> Result<SyncApplied, SyncRefusal> {
        // Taken out of the map for the duration so the other owners' scopes can
        // be read while this owner's are rebuilt. Every path puts it back.
        let original = self.owners.remove(owner).unwrap_or_default();
        // Stage expiry changes along with record changes. If the proposed set
        // exceeds the live-scope limit, discard both without publishing tags
        // or changing the generation baseline.
        let mut state = original.clone();
        let outcome = self.sync_owner(
            owner,
            &mut state,
            connection_id,
            &is_current_launch,
            ScopeChange {
                generation,
                scopes,
                end,
            },
        );
        self.owners.insert(
            owner.to_string(),
            if outcome.is_ok() { state } else { original },
        );
        let mut applied = outcome?;
        self.refresh_links_to(owner, &mut applied.tag_changes);
        let now = (self.wall_clock)();
        self.refresh_billing_links(&mut applied.tag_changes, now);
        // The refresh can change parent states and versions, so the reply is
        // read from the table after it rather than before.
        let state = &self.owners[owner];
        let moved: HashSet<_> = applied
            .tag_changes
            .iter()
            .filter(|change| change.owner == owner)
            .map(|change| change.scope_ref.as_str())
            .collect();
        for result in &mut applied.results {
            let live = state.live.get(&result.scope_ref);
            result.version = live.map(|scope| scope.version);
            result.parent_state = live.and_then(|scope| scope.effective_parent_state(now));
            // A record re-sent unchanged can still change here, when the same
            // sync ended the parent its link names.
            let tag_moved = moved.contains(result.scope_ref.as_str());
            if result.outcome == ScopeRecordOutcome::Unchanged && tag_moved {
                result.outcome = ScopeRecordOutcome::Updated;
            }
        }
        self.notify_scope_watches(&applied.tag_changes);
        Ok(applied)
    }

    fn sync_owner<S: Into<LaunchStanding>>(
        &mut self,
        owner: &str,
        state: &mut OwnerScopes,
        connection_id: ConnectionId,
        is_current_launch: &impl Fn(ConnectionId) -> S,
        change: ScopeChange,
    ) -> Result<SyncApplied, SyncRefusal> {
        let ScopeChange {
            generation,
            scopes,
            end,
        } = change;
        let ScopeRecords {
            records: scopes,
            mut refusals,
        } = scopes;
        let taking_authority = Self::check_authority(state, connection_id, is_current_launch)?;
        if end.is_some() && (taking_authority || !state.synced) {
            return Err(SyncRefusal {
                code: error_codes::SCOPE_SYNC_REQUIRED,
                message: "scope.apply requires a full scope.sync on this authority connection"
                    .to_string(),
            });
        }
        if let (false, Some(authority)) = (taking_authority, state.authority) {
            if generation <= authority.last_generation {
                return Err(SyncRefusal {
                    code: error_codes::SCOPE_SYNC_STALE,
                    message: format!(
                        "generation {generation} is not larger than the last accepted generation {}",
                        authority.last_generation
                    ),
                });
            }
        }
        Self::check_sync_bounds(&scopes)?;
        if let Some(end) = &end {
            Self::check_end_bounds(&scopes, end)?;
        }

        let now = (self.wall_clock)();
        let before_call = state.live.clone();
        let expired = Self::expire_owner(owner, state, now);
        let mut ended: Vec<_> = expired
            .iter()
            .map(|scope| ScopeEnded {
                scope_ref: scope.scope_ref.clone(),
                scope_epoch: scope.scope_epoch,
            })
            .collect();
        let end_results: Vec<_> = end
            .iter()
            .flatten()
            .map(|entry| {
                let live = state
                    .live
                    .get(&entry.scope_ref)
                    .is_some_and(|held| held.record.scope_epoch == entry.scope_epoch);
                ScopeEndResult::new(
                    entry.scope_ref.clone(),
                    entry.scope_epoch,
                    if live {
                        ScopeEndOutcome::Ended
                    } else {
                        ScopeEndOutcome::NotLive
                    },
                )
            })
            .collect();

        let owner_authorized = self.owner_authorized(owner);
        let flow_scope_owner = self.flow_scope_authority_owner(owner);
        // The set as it will stand after this call. A refused record keeps its
        // previous state, so its held record (if any) stays in the set.
        let mut next: BTreeMap<String, ScopeRecord> = if end.is_some() {
            state
                .live
                .iter()
                .map(|(scope_ref, held)| (scope_ref.clone(), held.record.clone()))
                .collect()
        } else {
            BTreeMap::new()
        };
        for entry in &end_results {
            if entry.outcome == ScopeEndOutcome::Ended {
                next.remove(&entry.scope_ref);
            }
        }
        for (index, record) in scopes.iter().enumerate() {
            let held = state.live.get(&record.scope_ref);
            let refusal = refusals
                .remove(&index)
                .or_else(|| self.personal_refusal(owner, record, held))
                .or_else(|| state.billing_record_refusal(record))
                .or_else(|| self.federated_refusal(owner, record, held))
                .or_else(|| {
                    Self::record_refusal(
                        record,
                        held,
                        &state.tombstones,
                        owner_authorized,
                        flow_scope_owner,
                        now,
                    )
                })
                .or_else(|| {
                    #[cfg(test)]
                    if record.replace_only_if_idle {
                        if let Some(hook) = &self.idle_check_hook {
                            hook();
                        }
                    }
                    held.filter(|held| {
                        record.replace_only_if_idle
                            && (record.scope_epoch > held.record.scope_epoch
                                || record.bind_proof_sha256 != held.record.bind_proof_sha256)
                            && (held.binds.load(std::sync::atomic::Ordering::SeqCst) != 0
                                || held.presence.values().any(|present| {
                                    present.load(std::sync::atomic::Ordering::SeqCst)
                                }))
                    })
                    .map(|_| {
                        (
                            error_codes::SCOPE_EPOCH_IN_USE,
                            "routes are still bound to the live scope epoch".to_string(),
                        )
                    })
                });
            match refusal {
                Some(refusal) => {
                    refusals.insert(index, refusal);
                    if let Some(held) = held {
                        next.insert(record.scope_ref.clone(), held.record.clone());
                    }
                }
                None => {
                    let mut stored = record.clone();
                    stored.replace_only_if_idle = false;
                    next.insert(record.scope_ref.clone(), stored);
                }
            }
        }

        // Refusing a parent only invalidates its direct children. Settle these
        // dependencies with a queue before walking ancestry for cycles, so a
        // leaf-first chain with a refused root does not repeatedly walk every
        // surviving ancestor under the scope write lock.
        let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut new_links = vec![false; scopes.len()];
        for (index, record) in scopes.iter().enumerate() {
            let Some(parent) = record.parent.as_ref() else {
                continue;
            };
            new_links[index] = state.live.get(&record.scope_ref).is_none_or(|held| {
                held.record.scope_epoch != record.scope_epoch
                    || held.record.parent.as_ref() != Some(parent)
            });
            if reserved_module_id(&parent.owner) == Some(owner) {
                children.entry(&parent.scope_ref).or_default().push(index);
            }
        }
        let mut pending: VecDeque<usize> = (0..scopes.len()).collect();
        let mut queued = vec![true; scopes.len()];
        let mut new_link_states: HashMap<String, ParentState> = HashMap::new();
        loop {
            let mut rejected = None;
            while let Some(index) = pending.pop_front() {
                queued[index] = false;
                if refusals.contains_key(&index) || !new_links[index] {
                    continue;
                }
                let record = &scopes[index];
                let parent = record.parent.as_ref().expect("new link has a parent");
                // A link the daemon already accepted is not re-checked when the
                // owner re-sends it unchanged: its state is kept current by the
                // parent's owner's syncs. Re-checking it would refuse the child
                // record on every later sync once its parent ended, although
                // the link was valid when it was made.
                match self.check_new_link(owner, record, parent, &next) {
                    Ok(link_state) => {
                        new_link_states.insert(record.scope_ref.clone(), link_state);
                    }
                    Err(message) => {
                        rejected =
                            Some((index, (error_codes::SCOPE_PARENT_NOT_PERMITTED, message)));
                        break;
                    }
                }
            }
            if rejected.is_none() {
                // Memoize ancestry only for this stable overlay. A
                // refused cyclic link can restore an older record, so any
                // topology change discards the cache before checking again.
                let mut cache = LinkCycleCache::default();
                for (index, record) in scopes.iter().enumerate() {
                    if new_link_states.get(&record.scope_ref) == Some(&ParentState::Linked)
                        && self.link_closes_cycle_cached(
                            Some((owner, &next)),
                            owner,
                            &record.scope_ref,
                            record.parent.as_ref().unwrap(),
                            &mut cache,
                        )
                    {
                        rejected = Some((
                            index,
                            (
                                error_codes::SCOPE_PARENT_NOT_PERMITTED,
                                "the parent link would close a cycle".to_string(),
                            ),
                        ));
                        break;
                    }
                }
            }
            let Some((index, refusal)) = rejected.or_else(|| {
                self.staged_billing_refusal(owner, state, &next, &new_link_states, &scopes, now)
            }) else {
                break;
            };
            let record = &scopes[index];
            refusals.insert(index, refusal);
            new_link_states.remove(&record.scope_ref);
            match state.live.get(&record.scope_ref) {
                Some(held) => {
                    next.insert(record.scope_ref.clone(), held.record.clone());
                }
                None => {
                    next.remove(&record.scope_ref);
                }
            }
            for &child in children
                .get(record.scope_ref.as_str())
                .into_iter()
                .flatten()
            {
                if !queued[child] {
                    pending.push_back(child);
                    queued[child] = true;
                }
            }
        }

        if next.len() > MAX_LIVE_SCOPES_PER_OWNER {
            return Err(SyncRefusal {
                code: error_codes::SCOPE_LIVE_LIMIT_EXCEEDED,
                message: format!(
                    "{} live scopes exceed the limit of {MAX_LIVE_SCOPES_PER_OWNER}",
                    next.len()
                ),
            });
        }

        // Commit the staged owner's state only after every whole-call check.
        let old = std::mem::take(&mut state.live);
        let mut billing_identities: HashMap<_, _> = next
            .values()
            .filter(|record| record.billed_to_parent)
            .filter_map(|record| {
                state
                    .take_billing_identity(&record.scope_ref, &old)
                    .map(|identity| (record.scope_ref.clone(), identity))
            })
            .collect();
        let mut owner_ended = Vec::new();
        for (scope_ref, held) in &old {
            let replaced = next
                .get(scope_ref)
                .is_none_or(|record| record.scope_epoch != held.record.scope_epoch);
            if replaced {
                if !next.contains_key(scope_ref) {
                    state.ended_billing.remember(scope_ref, held);
                }
                let cause = if next.contains_key(scope_ref) {
                    EndCause::NewEpoch
                } else if end.is_some() {
                    EndCause::Ended
                } else {
                    EndCause::Omitted
                };
                state
                    .tombstones
                    .insert(scope_ref, held.record.scope_epoch, cause);
                let entry = ScopeEnded {
                    scope_ref: scope_ref.clone(),
                    scope_epoch: held.record.scope_epoch,
                };
                ended.push(entry.clone());
                owner_ended.push((entry, cause));
            }
        }
        for (scope_ref, record) in next {
            let billing_identity = billing_identities.remove(&scope_ref);
            let record_owner_authorized =
                owner_authorized || (flow_scope_owner && Self::has_gated_attributes(&record));
            let held = old
                .get(&scope_ref)
                .filter(|held| held.record.scope_epoch == record.scope_epoch);
            let parent_state = match (&record.parent, held) {
                (None, _) => None,
                (Some(_), _) if new_link_states.contains_key(&scope_ref) => {
                    new_link_states.get(&scope_ref).copied()
                }
                (Some(_), Some(held)) => held.parent_state,
                // Unreachable in practice: a new record with a parent always
                // passed through the link check above. Pending grants nothing.
                (Some(_), None) => Some(ParentState::Pending),
            };
            let version = match held {
                Some(held)
                    if same_record_identity(&held.record, &record)
                        && held.parent_state == parent_state
                        && held.owner_authorized == record_owner_authorized =>
                {
                    held.version
                }
                _ => self.next_version(),
            };
            let billing_link = held
                .filter(|held| {
                    held.record.parent == record.parent
                        || held.billing_link.state() == ParentState::Linked
                })
                .map_or(BillingLink::Pending, |held| held.billing_link.clone());
            state.live.insert(
                scope_ref,
                LiveScope {
                    record,
                    owner_authorized: record_owner_authorized,
                    version,
                    parent_state,
                    billing_link,
                    billing_identity,
                    binds: held.map(|held| Arc::clone(&held.binds)).unwrap_or_default(),
                    presence: held.map(|held| held.presence.clone()).unwrap_or_default(),
                    served_modules: held
                        .map(|held| held.served_modules.clone())
                        .unwrap_or_default(),
                },
            );
        }
        state.synced = true;
        state.authority = Some(SyncAuthority {
            connection_id,
            last_generation: generation,
        });

        let mut tag_changes = Vec::new();
        let refs: BTreeSet<&String> = before_call.keys().chain(state.live.keys()).collect();
        for scope_ref in refs {
            let old_scope = before_call.get(scope_ref);
            let new_scope = state.live.get(scope_ref);
            let before = old_scope.map(LiveScope::tag);
            let after = new_scope.map(LiveScope::tag);
            if before != after {
                let drain = match (old_scope, new_scope) {
                    (Some(old_scope), Some(new_scope))
                        if old_scope.record.scope_epoch == new_scope.record.scope_epoch =>
                    {
                        drain_for_change(old_scope, new_scope)
                    }
                    // Removed, or replaced by a higher epoch: a new session never
                    // inherits a live route of the old one.
                    (Some(_), _) => ScopeDrain::All(RouteCloseReason::ScopeEnded),
                    (None, _) => ScopeDrain::Nothing,
                };
                tag_changes.push(ScopeTagChange {
                    owner: owner.to_string(),
                    scope_ref: scope_ref.clone(),
                    before,
                    after,
                    drain,
                });
            }
        }

        let results = scopes
            .into_iter()
            .enumerate()
            .map(|(index, record)| {
                let (outcome, code, message) = match refusals.remove(&index) {
                    Some((code, message)) => (
                        ScopeRecordOutcome::Refused,
                        Some(code.to_string()),
                        Some(message),
                    ),
                    None => {
                        let held = old.get(&record.scope_ref);
                        let live = state.live.get(&record.scope_ref);
                        let outcome = match (held, live) {
                            (None, _) => ScopeRecordOutcome::Created,
                            (Some(held), _) if held.record.scope_epoch != record.scope_epoch => {
                                ScopeRecordOutcome::Replaced
                            }
                            (Some(held), Some(live)) if held.version == live.version => {
                                ScopeRecordOutcome::Unchanged
                            }
                            _ => ScopeRecordOutcome::Updated,
                        };
                        (outcome, None, None)
                    }
                };
                ScopeRecordResult {
                    scope_ref: record.scope_ref,
                    scope_epoch: record.scope_epoch,
                    outcome,
                    code,
                    message,
                    // Filled in by `sync` once parent links are refreshed.
                    version: None,
                    parent_state: None,
                }
            })
            .collect();

        Ok(SyncApplied {
            results,
            end_results,
            ended,
            owner_ended,
            tag_changes,
            expired,
        })
    }

    /// Whether this connection may sync for the owner, and whether doing so
    /// takes authority (which makes this sync a full replace at any generation).
    fn check_authority<S: Into<LaunchStanding>>(
        state: &OwnerScopes,
        connection_id: ConnectionId,
        is_current_launch: &impl Fn(ConnectionId) -> S,
    ) -> Result<bool, SyncRefusal> {
        let not_authority = |message: &str| SyncRefusal {
            code: error_codes::SCOPE_SYNC_NOT_AUTHORITY,
            message: message.to_string(),
        };
        let unsettled = || SyncRefusal {
            code: SCOPE_AUTHORITY_UNSETTLED,
            message: "whether this launch is the owner's current one cannot be told yet; retry"
                .to_string(),
        };
        match is_current_launch(connection_id).into() {
            LaunchStanding::Current => {}
            // Covers a swap candidate before cutover (its nonce is the swap's
            // candidate token, not the recorded spawn nonce), the incumbent
            // after cutover, and a module the supervisor never spawned.
            LaunchStanding::NotCurrent => {
                return Err(not_authority(
                    "this connection is not the owner's current supervised launch",
                ))
            }
            LaunchStanding::Unsettled => return Err(unsettled()),
        }
        match state.authority {
            Some(authority) if authority.connection_id == connection_id => Ok(false),
            // A newer launch takes authority from an older launch's connection
            // that is still open, so a wedged predecessor cannot lock a
            // restarted owner out. Two connections of the current launch are
            // not ordered by anything, so the second is refused. A holder whose
            // standing cannot be told yet keeps authority until it can.
            Some(authority) => match is_current_launch(authority.connection_id).into() {
                LaunchStanding::Current => Err(not_authority(
                    "another connection of the owner's current launch holds sync authority",
                )),
                LaunchStanding::Unsettled => Err(unsettled()),
                LaunchStanding::NotCurrent => Ok(true),
            },
            None => Ok(true),
        }
    }

    /// Bounds that refuse the whole sync, and bodies that are malformed as a
    /// set (a ref twice, or an empty ref).
    fn check_sync_bounds(scopes: &[ScopeRecord]) -> Result<(), SyncRefusal> {
        if scopes.len() > MAX_LIVE_SCOPES_PER_OWNER {
            return Err(SyncRefusal {
                code: error_codes::SCOPE_LIVE_LIMIT_EXCEEDED,
                message: format!(
                    "{} scopes exceed the limit of {MAX_LIVE_SCOPES_PER_OWNER} live scopes per owner",
                    scopes.len()
                ),
            });
        }
        let mut seen = HashSet::new();
        for record in scopes {
            if let Some(attributes) = &record.attributes.federated {
                attributes.validate().map_err(|message| SyncRefusal {
                    code: INVALID_CONTROL_BODY,
                    message,
                })?;
            }
            if let Some(project_id) = &record.project_id {
                subc_protocol::scope::validate_project_id(project_id).map_err(|message| {
                    SyncRefusal {
                        code: INVALID_CONTROL_BODY,
                        message: message.to_string(),
                    }
                })?;
            }
            if let Some(root_key) = &record.root_key {
                root_key.validate().map_err(|message| SyncRefusal {
                    code: INVALID_CONTROL_BODY,
                    message: message.to_string(),
                })?;
                if record.project_id.is_none() {
                    return Err(SyncRefusal {
                        code: INVALID_CONTROL_BODY,
                        message: "root_key requires project_id".to_string(),
                    });
                }
            }
            if let Some(hash) = &record.bind_proof_sha256 {
                subc_protocol::scope::validate_bind_proof_sha256(hash).map_err(|message| {
                    SyncRefusal {
                        code: INVALID_CONTROL_BODY,
                        message: message.to_string(),
                    }
                })?;
            }
            if record.scope_ref.is_empty() {
                return Err(SyncRefusal {
                    code: INVALID_CONTROL_BODY,
                    message: "a scope ref must not be empty".to_string(),
                });
            }
            if !seen.insert(record.scope_ref.as_str()) {
                return Err(SyncRefusal {
                    code: INVALID_CONTROL_BODY,
                    message: format!("scope ref '{}' appears more than once", record.scope_ref),
                });
            }
            if let Some(flow_id) = &record.attributes.flow_id {
                subc_protocol::scope::validate_flow_id(flow_id).map_err(|error| SyncRefusal {
                    code: INVALID_CONTROL_BODY,
                    message: error.to_string(),
                })?;
            }
            if let Some(version) = record.attributes.flow_version {
                subc_protocol::scope::validate_flow_version(version).map_err(|message| {
                    SyncRefusal {
                        code: INVALID_CONTROL_BODY,
                        message: message.to_string(),
                    }
                })?;
            }
            if let Some(hash) = &record.attributes.flow_code_hash {
                subc_protocol::scope::validate_flow_code_hash(hash).map_err(|message| {
                    SyncRefusal {
                        code: INVALID_CONTROL_BODY,
                        message: message.to_string(),
                    }
                })?;
            }
            if let Some(install_id) = &record.attributes.flow_install_id {
                subc_protocol::scope::validate_flow_install_id(install_id).map_err(|error| {
                    SyncRefusal {
                        code: INVALID_CONTROL_BODY,
                        message: error.to_string(),
                    }
                })?;
            }
            if let Some(run_id) = &record.attributes.run_id {
                subc_protocol::scope::validate_run_id(run_id).map_err(|error| SyncRefusal {
                    code: INVALID_CONTROL_BODY,
                    message: error.to_string(),
                })?;
            }
            if let Some(agent) = &record.attributes.agent_id {
                subc_protocol::scope::validate_agent_id(agent).map_err(|error| SyncRefusal {
                    code: INVALID_CONTROL_BODY,
                    message: error.to_string(),
                })?;
            }
            if let Some(agent) = &record.attributes.on_behalf_of_agent {
                subc_protocol::scope::validate_on_behalf_of_agent(agent).map_err(|error| {
                    SyncRefusal {
                        code: INVALID_CONTROL_BODY,
                        message: error.to_string(),
                    }
                })?;
            }
            // The limits of the single attributes are reached first; this holds for all of
            // them together, also for one that is added without a limit of its own.
            let attribute_bytes = serde_json::to_vec(&record.attributes)
                .map(|bytes| bytes.len())
                .unwrap_or(usize::MAX);
            if attribute_bytes > MAX_SCOPE_ATTRIBUTE_BYTES {
                return Err(SyncRefusal {
                    code: error_codes::SCOPE_ATTRIBUTES_TOO_LARGE,
                    message: format!(
                        "scope '{}' carries {attribute_bytes} bytes of attributes, over the \
                         limit of {MAX_SCOPE_ATTRIBUTE_BYTES}",
                        record.scope_ref
                    ),
                });
            }
        }
        Ok(())
    }

    fn check_end_bounds(scopes: &[ScopeRecord], end: &[ScopeEnd]) -> Result<(), SyncRefusal> {
        if end.len() > MAX_LIVE_SCOPES_PER_OWNER {
            return Err(SyncRefusal {
                code: error_codes::SCOPE_LIVE_LIMIT_EXCEEDED,
                message: format!(
                    "{} end entries exceed the limit of {MAX_LIVE_SCOPES_PER_OWNER}",
                    end.len()
                ),
            });
        }
        let mut seen: HashSet<_> = scopes
            .iter()
            .map(|scope| scope.scope_ref.as_str())
            .collect();
        for entry in end {
            if entry.scope_ref.is_empty() || !seen.insert(entry.scope_ref.as_str()) {
                return Err(SyncRefusal {
                    code: INVALID_CONTROL_BODY,
                    message: format!(
                        "scope ref '{}' is empty or appears more than once",
                        entry.scope_ref
                    ),
                });
            }
        }
        Ok(())
    }

    fn federated_refusal(
        &self,
        owner: &str,
        record: &ScopeRecord,
        held: Option<&LiveScope>,
    ) -> Option<RecordRefusal> {
        let federated = record.kind == ScopeKind::Federated;
        if (owner == self.federated_owner) != federated
            || federated != record.attributes.federated.is_some()
            || (federated && (record.workdir.is_some() || record.project_id.is_some()))
            || (federated
                && record.attributes
                    != ScopeAttributes::new().with_federated(record.attributes.federated.clone()))
        {
            return Some((error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED,
                "only the configured federated owner may own federated records, which require federated attributes and forbid local identity attributes".to_string()));
        }
        if federated
            && record
                .carriers
                .iter()
                .any(|carrier| carrier.targets.is_none())
        {
            return Some((
                error_codes::SCOPE_CARRIER_TARGETS_INVALID,
                "federated carrier entries require explicit targets".to_string(),
            ));
        }
        if record.child_owners.iter().any(|child| {
            let child = reserved_module_id(child);
            if federated {
                child != Some(owner)
            } else {
                child == Some(self.federated_owner.as_str())
            }
        }) {
            return Some((
                error_codes::SCOPE_PARENT_NOT_PERMITTED,
                "child_owners cannot cross the federated owner boundary".to_string(),
            ));
        }
        if held.is_some_and(|held| {
            held.record.scope_epoch == record.scope_epoch
                && !same_federated_identity(
                    held.record.attributes.federated.as_ref(),
                    record.attributes.federated.as_ref(),
                )
        }) {
            return Some((
                error_codes::SCOPE_FEDERATED_CHANGED,
                "federated attributes are fixed for the scope epoch; use a higher epoch"
                    .to_string(),
            ));
        }
        None
    }

    /// Flow authority covers exactly the records the session runtime installs:
    /// an installed head scope and an expiring per-target ephemeral scope.
    fn flow_scope_attribute_refusal(record: &ScopeRecord) -> Option<RecordRefusal> {
        for (present, field) in [
            (
                record.attributes.on_behalf_of_agent.is_some(),
                "on_behalf_of_agent",
            ),
            (record.attributes.run_id.is_some(), "run_id"),
        ] {
            if present {
                return Some((
                    error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED,
                    format!("a flow-scope owner may not set {field}"),
                ));
            }
        }
        if !matches!(record.kind, ScopeKind::Head | ScopeKind::Ephemeral) {
            return Some((
                error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED,
                format!(
                    "a flow-scope owner may set gated attributes only on head or ephemeral records carrying flow_id, not {:?}",
                    record.kind
                ),
            ));
        }

        None
    }

    fn flow_scope_required_fields_refusal(record: &ScopeRecord) -> Option<RecordRefusal> {
        let mut missing = Vec::new();
        if record.attributes.flow_id.is_none() {
            missing.push("flow_id");
        }
        match record.kind {
            ScopeKind::Head => {
                for (present, field) in [
                    (record.attributes.flow_version.is_some(), "flow_version"),
                    (record.attributes.flow_code_hash.is_some(), "flow_code_hash"),
                    (
                        record.attributes.flow_install_id.is_some(),
                        "flow_install_id",
                    ),
                ] {
                    if !present {
                        missing.push(field);
                    }
                }
            }
            ScopeKind::Ephemeral => {
                if record.expires_at_ms.is_none() {
                    missing.push("expires_at_ms");
                }
            }
            _ => unreachable!("the flow scope kind was checked above"),
        }
        if !missing.is_empty() {
            return Some((
                error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED,
                format!(
                    "a flow-scope owner record with gated attributes is missing required fields: {}",
                    missing.join(", ")
                ),
            ));
        }
        None
    }

    /// The checks one record fails or passes on its own, before parent links.
    fn record_refusal(
        record: &ScopeRecord,
        held: Option<&LiveScope>,
        tombstones: &Tombstones,
        owner_authorized: bool,
        flow_scope_owner: bool,
        now: u64,
    ) -> Option<RecordRefusal> {
        for carrier in &record.carriers {
            if let Some(targets) = &carrier.targets {
                if targets.is_empty() || targets.len() > MAX_CARRIER_TARGETS {
                    return Some((
                        error_codes::SCOPE_CARRIER_TARGETS_INVALID,
                        format!(
                            "a targeted carrier must list 1 to {MAX_CARRIER_TARGETS} modules, \
                             not {}",
                            targets.len()
                        ),
                    ));
                }
            }
        }
        let gated = Self::has_gated_attributes(record);
        let narrow_flow_record = gated && !owner_authorized && flow_scope_owner;
        if gated && !owner_authorized {
            if flow_scope_owner {
                if let Some(refusal) = Self::flow_scope_attribute_refusal(record) {
                    return Some(refusal);
                }
            } else {
                return Some((
                    error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED,
                    "agent_id, on_behalf_of_agent, delegates, flow_id, flow_version, flow_code_hash, flow_install_id and run_id may be set only by an owner listed in \
                     scope_authority_owners or, for the permitted flow attributes, flow_scope_authority_owners"
                        .to_string(),
                ));
            }
        }
        // A worker run (run_id with on_behalf_of_agent) is the one combination
        // attribution may join: it names the agent the run works for without
        // handing it that agent's authority. Its parent is deliberately not
        // checked here; the run is attribution-only whatever it hangs under,
        // and the parent may not be linked yet.
        if record.attributes.on_behalf_of_agent.is_some()
            && (record.attributes.agent_id.is_some()
                || record.attributes.delegates
                || record.attributes.flow_id.is_some())
        {
            return Some((
                error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED,
                "on_behalf_of_agent cannot accompany agent_id, delegates or flow_id".to_string(),
            ));
        }
        if record.attributes.delegates && record.attributes.agent_id.is_none() {
            return Some((
                error_codes::SCOPE_DELEGATES_WITHOUT_AGENT,
                "delegates requires an agent_id".to_string(),
            ));
        }
        if record.attributes.run_id.is_some() {
            if record.attributes.agent_id.is_none()
                && record.attributes.on_behalf_of_agent.is_none()
            {
                return Some((
                    error_codes::SCOPE_RUN_ID_WITHOUT_AGENT,
                    "run_id requires an agent_id or, for a worker run, an on_behalf_of_agent"
                        .to_string(),
                ));
            }
            if record.attributes.flow_id.is_some() {
                return Some((
                    error_codes::SCOPE_RUN_ID_WITH_FLOW_ID,
                    "run_id cannot accompany flow_id".to_string(),
                ));
            }
        }
        let epoch = record.scope_epoch;
        if let Some(cause) = tombstones.cause(&record.scope_ref, epoch) {
            return Some((
                if cause == EndCause::Expired {
                    error_codes::SCOPE_EXPIRED
                } else {
                    error_codes::SCOPE_EPOCH_ENDED
                },
                format!("scope_epoch {epoch} of this ref already ended; use a higher epoch"),
            ));
        }
        let epoch_refusal = match held {
            Some(held) if epoch < held.record.scope_epoch => Some((
                error_codes::SCOPE_EPOCH_REGRESSED,
                format!(
                    "scope_epoch {epoch} is lower than the live epoch {}",
                    held.record.scope_epoch
                ),
            )),
            Some(held) if epoch == held.record.scope_epoch && record.kind != held.record.kind => {
                Some((
                    error_codes::SCOPE_KIND_CHANGED,
                    format!(
                        "kind is fixed for scope_epoch {epoch}; use a higher epoch to change it"
                    ),
                ))
            }
            Some(held)
                if epoch == held.record.scope_epoch
                    && (record.attributes.flow_version != held.record.attributes.flow_version
                        || record.attributes.flow_code_hash != held.record.attributes.flow_code_hash
                        || record.attributes.flow_install_id != held.record.attributes.flow_install_id) =>
            {
                Some((
                    error_codes::SCOPE_FLOW_IDENTITY_CHANGED,
                    format!("flow_version, flow_code_hash and flow_install_id are fixed for scope_epoch {epoch}; use a higher epoch to change them"),
                ))
            }
            Some(held)
                if epoch == held.record.scope_epoch && record.workdir != held.record.workdir =>
            {
                Some((
                    error_codes::SCOPE_WORKDIR_CHANGED,
                    format!("workdir is fixed for scope_epoch {epoch}; use a higher epoch to change it"),
                ))
            }
            Some(held)
                if epoch == held.record.scope_epoch
                    && (record.project_id != held.record.project_id
                        || record.root_key != held.record.root_key) =>
            {
                Some((
                    error_codes::SCOPE_PROJECT_CHANGED,
                    format!("project_id and root_key are fixed for scope_epoch {epoch}; use a higher epoch to change them"),
                ))
            }
            Some(_) => None,
            // Not live, but a later epoch of the ref ended in this incarnation:
            // an older session must not come back after a newer one.
            None => tombstones
                .latest(&record.scope_ref)
                .filter(|latest| epoch < *latest)
                .map(|latest| {
                    (
                        error_codes::SCOPE_EPOCH_REGRESSED,
                        format!("scope_epoch {epoch} is lower than the ended epoch {latest}"),
                    )
                }),
        };
        if epoch_refusal.is_some() {
            return epoch_refusal;
        }
        // Epoch identity checks above must see an installed-identity change
        // before the required-field check describes its resulting partial set.
        if narrow_flow_record {
            if let Some(refusal) = Self::flow_scope_required_fields_refusal(record) {
                return Some(refusal);
            }
        }
        let identity_fields = [
            record.attributes.flow_version.is_some(),
            record.attributes.flow_code_hash.is_some(),
            record.attributes.flow_install_id.is_some(),
        ];
        if identity_fields.iter().any(|present| *present)
            && (!identity_fields.iter().all(|present| *present)
                || record.attributes.flow_id.is_none())
        {
            return Some((
                error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED,
                "flow_version, flow_code_hash and flow_install_id must be present together and require flow_id".to_string(),
            ));
        }
        if let Some(held) = held.filter(|held| epoch == held.record.scope_epoch) {
            return (held.record.expires_at_ms != record.expires_at_ms).then(|| (
                error_codes::SCOPE_EXPIRY_IMMUTABLE,
                format!("expires_at_ms is fixed for scope_epoch {epoch}; use a higher epoch to change it"),
            ));
        }
        if let Some(deadline) = record.expires_at_ms {
            if deadline <= now {
                return Some((
                    error_codes::SCOPE_EXPIRED,
                    format!(
                        "scope '{}' deadline {deadline} has passed",
                        record.scope_ref
                    ),
                ));
            }
            if deadline - now > MAX_SCOPE_EXPIRY_AHEAD_MS {
                return Some((error_codes::SCOPE_EXPIRY_TOO_FAR, format!("scope '{}' deadline exceeds the {MAX_SCOPE_EXPIRY_AHEAD_MS} ms expiry horizon", record.scope_ref)));
            }
        }
        None
    }

    /// The record `owner/scope_ref` names. With an overlay `(syncing owner,
    /// set being synced)`, that owner's scopes are read from the set and every
    /// other owner's from the table; without one, all come from the table.
    fn lookup<'a>(
        &'a self,
        overlay: Overlay<'a>,
        owner: &str,
        scope_ref: &str,
    ) -> Option<&'a ScopeRecord> {
        #[cfg(test)]
        self.link_lookups
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match overlay {
            Some((syncing_owner, next)) if syncing_owner == owner => next.get(scope_ref),
            _ => self
                .owners
                .get(owner)
                .and_then(|state| state.live.get(scope_ref))
                .map(|scope| &scope.record),
        }
    }

    /// Check a parent link a sync is creating or changing.
    ///
    /// Checked against the parent's owner's synced set. If that owner has not
    /// synced in this incarnation (owners re-sync in any order after a daemon
    /// restart) the link is accepted as `pending` and settled when it does;
    /// a child is never refused because its parent's owner is late.
    fn check_new_link(
        &self,
        owner: &str,
        child: &ScopeRecord,
        parent: &ScopeParent,
        next: &BTreeMap<String, ScopeRecord>,
    ) -> Result<ParentState, String> {
        let Some(parent_owner) = reserved_module_id(&parent.owner) else {
            return Err("a parent's owner must be a supervised module".to_string());
        };
        if personal::marked(child) && owner != parent_owner {
            return Err("a personal scope's parent must have the same owner".to_string());
        }
        if (owner == self.federated_owner || parent_owner == self.federated_owner)
            && owner != parent_owner
        {
            return Err("federated parent links must stay within the federated owner".to_string());
        }
        let parent_owner_synced = parent_owner == owner
            || self
                .owners
                .get(parent_owner)
                .is_some_and(|state| state.synced);
        if !parent_owner_synced {
            // The parent's owner holds no scopes in this incarnation yet, so
            // no cycle can pass through it.
            return Ok(ParentState::Pending);
        }
        let overlay = Some((owner, next));
        let Some(parent_record) = self.lookup(overlay, parent_owner, &parent.scope_ref) else {
            return Err(format!(
                "parent {parent_owner}/{} is not live",
                parent.scope_ref
            ));
        };
        if parent_record.scope_epoch != parent.scope_epoch {
            return Err(format!(
                "parent {parent_owner}/{} is live at scope_epoch {}, not {}",
                parent.scope_ref, parent_record.scope_epoch, parent.scope_epoch
            ));
        }
        if !personal::allows_parent(owner, child, parent_owner, parent_record) {
            return Err("personal and managed scopes cannot share a parent link".to_string());
        }
        if parent_owner != owner && !parent_record.child_owners.contains(&reserved(owner)) {
            return Err(format!(
                "{owner} is neither the owner of parent {parent_owner}/{} nor in its child_owners",
                parent.scope_ref
            ));
        }
        Ok(ParentState::Linked)
    }

    /// Cache both terminating paths and cycle membership, sharing the work
    /// across children of the same ancestry. An unrelated cycle does not make
    /// a child cyclic, but its members must still be refused when examined.
    fn link_closes_cycle_cached<'a>(
        &'a self,
        overlay: Overlay<'a>,
        child_owner: &str,
        child_ref: &str,
        parent: &'a ScopeParent,
        cache: &mut LinkCycleCache<'a>,
    ) -> bool {
        let mut visited = HashMap::new();
        let mut path: Vec<ScopeLinkKey<'a>> = Vec::new();
        let mut link = parent;
        while let Some(owner) = reserved_module_id(&link.owner) {
            let key = (owner, link.scope_ref.as_str(), link.scope_epoch);
            if owner == child_owner && link.scope_ref == child_ref {
                return true;
            }
            if cache.acyclic.contains(&key) {
                break;
            }
            if let Some(&cycle) = cache.cycles.get(&key) {
                let closes_cycle = cache.members[cycle].contains(&(child_owner, child_ref));
                if !closes_cycle {
                    cache.acyclic.extend(path);
                }
                return closes_cycle;
            }
            if let Some(&start) = visited.get(&key) {
                let cycle = cache.members.len();
                cache.members.push(
                    path[start..]
                        .iter()
                        .map(|&(owner, scope_ref, _)| (owner, scope_ref))
                        .collect(),
                );
                for &member in &path[start..] {
                    cache.cycles.insert(member, cycle);
                }
                cache.acyclic.extend(path[..start].iter().copied());
                return false;
            }
            visited.insert(key, path.len());
            path.push(key);
            let Some(record) = self.lookup(overlay, owner, &link.scope_ref) else {
                break;
            };
            if record.scope_epoch != link.scope_epoch {
                break;
            }
            let Some(up) = record.parent.as_ref() else {
                break;
            };
            link = up;
        }
        cache.acyclic.extend(path);
        false
    }

    /// Whether following parent links up from `parent` reaches
    /// `child_owner/child_ref`. Only links whose named epoch is the live one are
    /// followed, since any other link joins nothing.
    fn link_closes_cycle(
        &self,
        overlay: Overlay<'_>,
        child_owner: &str,
        child_ref: &str,
        parent: &ScopeParent,
    ) -> bool {
        let mut visited: HashSet<(String, String)> = HashSet::new();
        let mut link = parent.clone();
        loop {
            let Some(owner) = reserved_module_id(&link.owner) else {
                return false;
            };
            if owner == child_owner && link.scope_ref == child_ref {
                return true;
            }
            if !visited.insert((owner.to_string(), link.scope_ref.clone())) {
                return false;
            }
            let Some(record) = self.lookup(overlay, owner, &link.scope_ref) else {
                return false;
            };
            if record.scope_epoch != link.scope_epoch {
                return false;
            }
            let Some(up) = record.parent.clone() else {
                return false;
            };
            link = up;
        }
    }

    /// Settle every parent link that points into `parent_owner`'s scopes, after
    /// that owner's sync. `pending` becomes `linked` or `ended`; `linked`
    /// becomes `ended` when the parent is gone or at another epoch; `ended`
    /// stays ended, because a link pins one session of the parent and a new
    /// session under the same ref never adopts the old one's children.
    fn refresh_links_to(&mut self, parent_owner: &str, tag_changes: &mut Vec<ScopeTagChange>) {
        let parent_principal = reserved(parent_owner);
        let mut updates: Vec<(String, String, ParentState)> = Vec::new();
        for (child_owner, state) in &self.owners {
            for (child_ref, scope) in &state.live {
                let Some(parent) = scope.record.parent.as_ref() else {
                    continue;
                };
                if parent.owner != parent_principal {
                    continue;
                }
                let current = scope.parent_state;
                let parent_record = self.owners.get(parent_owner).and_then(|parent_state| {
                    parent_state
                        .live
                        .get(&parent.scope_ref)
                        .filter(|parent_scope| {
                            parent_scope.record.scope_epoch == parent.scope_epoch
                        })
                        .map(|parent_scope| &parent_scope.record)
                });
                let settled = match (current, parent_record) {
                    (Some(ParentState::Ended), _) | (_, None) => ParentState::Ended,
                    (Some(ParentState::Linked), Some(_)) => ParentState::Linked,
                    (_, Some(parent_record)) => {
                        let permitted = child_owner == parent_owner
                            || parent_record.child_owners.contains(&reserved(child_owner));
                        if permitted
                            && personal::allows_parent(
                                child_owner,
                                &scope.record,
                                parent_owner,
                                parent_record,
                            )
                            && !self.link_closes_cycle(None, child_owner, child_ref, parent)
                        {
                            ParentState::Linked
                        } else {
                            ParentState::Ended
                        }
                    }
                };
                if Some(settled) != current {
                    updates.push((child_owner.clone(), child_ref.clone(), settled));
                }
            }
        }
        for (child_owner, child_ref, settled) in updates {
            let version = self.next_version();
            let Some(scope) = self
                .owners
                .get_mut(&child_owner)
                .and_then(|state| state.live.get_mut(&child_ref))
            else {
                continue;
            };
            let before = scope.tag();
            scope.parent_state = Some(settled);
            scope.version = version;
            let after = scope.tag();
            // A link settling to linked narrows nothing; one ending means no
            // live route may keep a stamp saying the parent is live.
            let drain = if settled == ParentState::Ended {
                ScopeDrain::All(RouteCloseReason::ScopeParentEnded)
            } else {
                ScopeDrain::Nothing
            };
            // The syncing owner's own scopes are already in its change list
            // with their pre-sync tag; keep that entry and move its `after`.
            if let Some(change) = tag_changes
                .iter_mut()
                .find(|change| change.owner == child_owner && change.scope_ref == child_ref)
            {
                change.after = Some(after);
                let current = std::mem::replace(&mut change.drain, ScopeDrain::Nothing);
                change.drain = current.widen(drain);
            } else {
                tag_changes.push(ScopeTagChange {
                    owner: child_owner,
                    scope_ref: child_ref,
                    before: Some(before),
                    after: Some(after),
                    drain,
                });
            }
        }
    }

    /// Admit a `route.open` naming a scope, or refuse it by name.
    ///
    /// `opener` is the route's attested principal, never anything from the
    /// request body; `target_module` is the module the route is opened to;
    /// `owner_configured` is whether the owner is in the supervisor's roster.
    /// The checks run in this order, each refusing with its own code: an epoch
    /// is named, the owner has synced since this daemon started, the ref is
    /// live, the named epoch is the live one, and the opener is the owner or a
    /// carrier permitted to reach `target_module`. Earlier checks come first
    /// so that a retryable refusal (owner not synced yet) is never masked by a
    /// terminal one that would only be true until the owner re-syncs.
    pub(crate) fn admit(
        &self,
        opener: &Principal,
        target_module: &str,
        selector: &ScopeSelector,
        owner_configured: bool,
    ) -> Result<ScopeAdmission, ScopeAdmissionRefusal> {
        let (owner, scope) = self.resolve(selector, owner_configured)?;
        self.check_carrier(scope, owner, opener, target_module)?;
        self.check_bind_proof(opener, selector)?;
        let now = (self.wall_clock)();
        scope.check_billing_link(now)?;
        Ok(Self::admission_stamp(owner, scope, selector, now))
    }

    /// Reserve usage while the caller still holds the scope write lock used for
    /// admission. The forwarding entry owns the lease until failure or close;
    /// successful presence instead belongs to the client connection and survives
    /// route close. A failed bind never promotes its provisional presence.
    /// Reserved openers are launch-attested carriers, not evidence of a live
    /// host: their binds and requested presence do not count toward idleness.
    pub(crate) fn reserve_bind(
        &mut self,
        admission: &ScopeAdmission,
        opener: &Principal,
        connection_id: ConnectionId,
        hold_presence: bool,
    ) -> BoundScope {
        let held = self
            .owners
            .get_mut(&admission.owner)
            .unwrap()
            .live
            .get_mut(&admission.stamp.scope_ref)
            .unwrap();
        let counts_for_idle = !matches!(opener, Principal::Reserved { .. });
        if counts_for_idle {
            held.binds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        held.presence.retain(|_, present| {
            present.load(std::sync::atomic::Ordering::SeqCst) || Arc::strong_count(present) > 1
        });
        let presence = if hold_presence && counts_for_idle {
            if let Some(present) = held.presence.get(&connection_id) {
                Some(Arc::clone(present))
            } else if held.presence.len() < 8 {
                let present = Arc::new(std::sync::atomic::AtomicBool::new(false));
                held.presence.insert(connection_id, Arc::clone(&present));
                Some(present)
            } else {
                None
            }
        } else {
            None
        };
        BoundScope {
            owner: admission.owner.clone(),
            scope_ref: admission.stamp.scope_ref.clone(),
            tag: admission.tag,
            workdir: admission.stamp.workdir.clone(),
            _lease: Arc::new(ScopeBindLease {
                binds: Arc::clone(&held.binds),
                released: std::sync::atomic::AtomicBool::new(!counts_for_idle),
                presence,
                served_modules: Arc::clone(&held.served_modules),
                expires_at_ms: held.record.expires_at_ms,
                billing_parent_deadline: held.billing_parent_deadline(),
                wall_clock: LeaseWallClock(Arc::clone(&self.wall_clock)),
                expiry_requested: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    /// Recheck only the proof constraint on the selected live epoch. Tag
    /// settlement still handles ended or changed scopes, preserving the bind
    /// behavior of records without a hash.
    /// The daemon-stamped opener determines whether proof is needed; reserved
    /// modules are already launch-attested, so any proof they send is ignored.
    pub(crate) fn check_bind_proof(
        &self,
        opener: &Principal,
        selector: &ScopeSelector,
    ) -> Result<(), ScopeAdmissionRefusal> {
        if matches!(opener, Principal::Reserved { .. }) {
            return Ok(());
        }
        let record = reserved_module_id(&selector.owner)
            .and_then(|owner| self.owners.get(owner))
            .and_then(|owner| owner.live.get(&selector.scope_ref))
            .map(|scope| &scope.record)
            .filter(|record| Some(record.scope_epoch) == selector.scope_epoch);
        let Some(record) = record else {
            return Ok(());
        };
        if let Some(hash) = &record.bind_proof_sha256 {
            let proof = selector
                .bind_proof
                .as_deref()
                .ok_or_else(|| ScopeAdmissionRefusal {
                    code: error_codes::SCOPE_BIND_PROOF_REQUIRED,
                    message: "this scope requires a bind proof".to_string(),
                })?;
            if !bind_proof_matches(proof, hash) {
                return Err(ScopeAdmissionRefusal {
                    code: error_codes::SCOPE_BIND_PROOF_MISMATCH,
                    message: "the bind proof does not match this scope".to_string(),
                });
            }
        }
        Ok(())
    }

    /// Resolve attribution for an already attested module or bound route.
    /// Activity reporting is not a new bind and must not retain or require the
    /// original bind proof. Route opens must use `admit` instead.
    pub(crate) fn attribute(
        &self,
        opener: &Principal,
        target_module: &str,
        selector: &ScopeSelector,
        owner_configured: bool,
    ) -> Result<ScopeAdmission, ScopeAdmissionRefusal> {
        let (owner, scope) = self.resolve(selector, owner_configured)?;
        self.check_carrier(scope, owner, opener, target_module)?;
        Ok(Self::admission_stamp(
            owner,
            scope,
            selector,
            (self.wall_clock)(),
        ))
    }

    fn resolve<'a>(
        &'a self,
        selector: &'a ScopeSelector,
        owner_configured: bool,
    ) -> Result<(&'a str, &'a LiveScope), ScopeAdmissionRefusal> {
        let refuse = |code: &'static str, message: String| ScopeAdmissionRefusal { code, message };
        let Some(scope_epoch) = selector.scope_epoch else {
            return Err(refuse(
                error_codes::SCOPE_EPOCH_REQUIRED,
                "a scoped route.open must name the scope_epoch it serves".to_string(),
            ));
        };
        let scope_ref = &selector.scope_ref;
        let Some(owner) = reserved_module_id(&selector.owner) else {
            return Err(refuse(
                error_codes::SCOPE_NOT_LIVE,
                "a scope's owner is always a supervised module".to_string(),
            ));
        };
        let state = self.owners.get(owner).filter(|state| state.synced);
        let Some(state) = state else {
            return Err(if owner_configured {
                refuse(
                    error_codes::SCOPE_NOT_SYNCED,
                    format!("{owner} has not synced its scopes since this daemon started"),
                )
            } else {
                refuse(
                    error_codes::SCOPE_NOT_LIVE,
                    format!("{owner} is not a configured module and will never sync"),
                )
            });
        };
        let Some(scope) = state.live.get(scope_ref) else {
            return Err(refuse(
                error_codes::SCOPE_NOT_LIVE,
                format!("{owner} holds no live scope '{scope_ref}'"),
            ));
        };
        if scope.record.scope_epoch != scope_epoch {
            return Err(refuse(
                error_codes::SCOPE_ENDED,
                format!(
                    "scope '{scope_ref}' of {owner} is live at scope_epoch {}, not {scope_epoch}",
                    scope.record.scope_epoch
                ),
            ));
        }
        if let Some(deadline) = scope
            .record
            .expires_at_ms
            .filter(|deadline| *deadline <= (self.wall_clock)())
        {
            return Err(refuse(
                error_codes::SCOPE_NOT_LIVE,
                format!("scope '{scope_ref}' of {owner} deadline {deadline} has passed"),
            ));
        }
        Ok((owner, scope))
    }

    fn check_carrier(
        &self,
        scope: &LiveScope,
        owner: &str,
        opener: &Principal,
        target_module: &str,
    ) -> Result<(), ScopeAdmissionRefusal> {
        let scope_ref = &scope.record.scope_ref;
        if reserved_module_id(opener) != Some(owner) {
            let permitted = match carrier_allowance(&scope.record, opener) {
                None => false,
                Some(None) => true,
                Some(Some(targets)) => targets.contains(target_module),
            };
            if !permitted {
                return Err(ScopeAdmissionRefusal {
                    code: error_codes::SCOPE_NOT_CARRIER,
                    message: format!(
                        "the opener is not the owner or a carrier of scope '{scope_ref}' of \
                         {owner} permitted to open to '{target_module}'"
                    ),
                });
            }
        }
        Ok(())
    }

    fn admission_stamp(
        owner: &str,
        scope: &LiveScope,
        selector: &ScopeSelector,
        now: u64,
    ) -> ScopeAdmission {
        let mut attributes = scope.record.attributes.clone();
        let stamp_required = attributes.federated.as_mut().is_some_and(|facts| {
            let required = facts.stamp_required;
            facts.stamp_required = false;
            required
        });
        ScopeAdmission {
            owner: owner.to_string(),
            stamp_required,
            stamp: scope.stamp_billing(
                ScopeStamp::new(
                    selector.owner.clone(),
                    selector.scope_ref.clone(),
                    scope.record.scope_epoch,
                    scope.record.kind,
                )
                .with_workdir(scope.record.workdir.clone())
                .with_project_id(scope.record.project_id.clone())
                .with_root_key(scope.record.root_key.clone())
                .with_parent(scope.record.parent.clone())
                .with_attributes(attributes)
                .with_owner_authorized(scope.owner_authorized)
                .with_expires_at_ms(scope.record.expires_at_ms),
                now,
            ),
            tag: scope.tag(),
        }
    }

    /// The caller supplies its registered module id, never another owner's id.
    pub(crate) fn served_by(
        &self,
        owner: &str,
        scope_ref: &str,
        scope_epoch: u64,
        module_id: &str,
    ) -> subc_control::ScopeServedByAnswer {
        use subc_control::ScopeServedByAnswer;
        let Some(scope) = self
            .owners
            .get(owner)
            .and_then(|state| state.live.get(scope_ref))
        else {
            return ScopeServedByAnswer::Unknown;
        };
        if scope.record.scope_epoch != scope_epoch
            || scope
                .record
                .expires_at_ms
                .is_some_and(|deadline| deadline <= (self.wall_clock)())
        {
            ScopeServedByAnswer::Unknown
        } else if scope
            .served_modules
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(module_id)
        {
            ScopeServedByAnswer::Served
        } else {
            ScopeServedByAnswer::NotServed
        }
    }

    /// Whether `(owner, ref)` is still a row of the live table, deadline aside.
    /// Tests use it to show that a refused call or another owner's sweep left the
    /// row in place, which `describe` can no longer show once the deadline passed.
    #[cfg(test)]
    pub(crate) fn holds_live_row(&self, owner_id: &str, scope_ref: &str) -> bool {
        self.owners
            .get(owner_id)
            .is_some_and(|state| state.live.contains_key(scope_ref))
    }

    /// The table's answer about one `(owner, ref)`.
    pub(crate) fn describe(&self, owner: &Principal, scope_ref: &str) -> ScopeDescription {
        let not_live = ScopeDescription {
            status: ScopeStatus::NotLive,
            scope_epoch: None,
            owner_synced: false,
            stamp: None,
        };
        let Some(owner_id) = reserved_module_id(owner) else {
            return not_live;
        };
        let Some(state) = self.owners.get(owner_id) else {
            return not_live;
        };
        if let Some(scope) = state.live.get(scope_ref) {
            let now = (self.wall_clock)();
            // Wall time decides expiry, as at route admission: a row whose
            // deadline has passed is already ended, even before the sweep
            // moves it to the tombstones.
            if scope
                .record
                .expires_at_ms
                .is_some_and(|deadline| deadline <= now)
            {
                return ScopeDescription {
                    status: ScopeStatus::Ended,
                    scope_epoch: Some(scope.record.scope_epoch),
                    owner_synced: state.synced,
                    stamp: None,
                };
            }
            return ScopeDescription {
                status: ScopeStatus::Live,
                scope_epoch: Some(scope.record.scope_epoch),
                owner_synced: state.synced,
                stamp: Some(
                    scope.stamp_billing(
                        ScopeStamp::new(
                            owner.clone(),
                            scope_ref,
                            scope.record.scope_epoch,
                            scope.record.kind,
                        )
                        .with_workdir(scope.record.workdir.clone())
                        .with_project_id(scope.record.project_id.clone())
                        .with_root_key(scope.record.root_key.clone())
                        .with_parent(scope.record.parent.clone())
                        .with_attributes(scope.record.attributes.clone())
                        .with_owner_authorized(scope.owner_authorized)
                        .with_expires_at_ms(scope.record.expires_at_ms),
                        now,
                    ),
                ),
            };
        }
        match state.tombstones.latest(scope_ref) {
            Some(epoch) => ScopeDescription {
                status: ScopeStatus::Ended,
                scope_epoch: Some(epoch),
                owner_synced: state.synced,
                stamp: None,
            },
            None => ScopeDescription {
                owner_synced: state.synced,
                ..not_live
            },
        }
    }
}

#[cfg(test)]
#[path = "scope_delta_tests.rs"]
mod delta_tests;

#[cfg(test)]
mod tests {
    use subc_protocol::scope::{ScopeAttributes, ScopeCarrier, ScopeKind};

    use super::*;

    const PREFRONTAL: &str = "prefrontal-core";
    mod federated {
        include!("scope_federated_table_tests.rs");
    }
    const MAGIC: &str = "magic-context";
    const BROCA: &str = "broca";
    const FLOW_OWNER: &str = "flow-owner";
    const AFT: &str = "aft";

    fn conn(raw: u64) -> ConnectionId {
        ConnectionId::new(raw)
    }

    fn table() -> ScopeTable {
        ScopeTable::new([PREFRONTAL.to_string()])
    }

    fn flow_table() -> ScopeTable {
        table().with_flow_scope_authority_owners([FLOW_OWNER.to_string()])
    }

    #[tokio::test]
    async fn config_admission_policy_rebind_removes_live_and_pending_scope_stamps() {
        let mut scopes = table();
        let mut record = head("policy", 1).with_bind_proof_sha256(Some(
            "4bb06f8e4e3a7715d201d573d0aa423762e55dabd61a2c02278fa56cc6d294e0".into(),
        ));
        record.carriers.push(ScopeCarrier::new(Principal::Direct));
        let applied = sync(&mut scopes, PREFRONTAL, conn(1), 1, vec![record]);
        let selector = ScopeSelector::new(reserved(PREFRONTAL), "policy", Some(1))
            .with_bind_proof(Some("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc".into()));
        let forwarding = crate::ForwardingTable::default();
        forwarding
            .publish_scope_changes(&applied.tag_changes)
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        forwarding
            .register_module_connection(
                conn(100),
                AFT.into(),
                subc_protocol::PROTOCOL_VERSION,
                subc_protocol::manifest::Concurrency::ModuleManaged,
                crate::FrameSink::new(tx),
            )
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let sink = crate::FrameSink::new(tx);
        let mut routes = Vec::new();
        for corr in [1, 2] {
            let admission = scopes
                .admit(&Principal::Direct, AFT, &selector, true)
                .unwrap();
            let scope = scopes.reserve_bind(&admission, &Principal::Direct, conn(200), false);
            routes.push(
                forwarding
                    .begin_route_bind_relay_for(
                        conn(200),
                        sink.clone(),
                        subc_protocol::PROTOCOL_VERSION,
                        corr,
                        AFT,
                        Principal::Direct,
                        Some(scope),
                        None,
                        subc_protocol::BindIdentity::new("", ""),
                        None,
                        None,
                        Default::default(),
                        tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                        false,
                        None,
                    )
                    .await
                    .unwrap(),
            );
        }
        let live = routes.remove(0);
        let mut pending = routes.remove(0);
        forwarding
            .complete_pending_relay(
                conn(100),
                live.corr,
                crate::forwarding::RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        rx.try_recv().unwrap();
        let snapshot = match forwarding
            .lookup_data_route(conn(200), live.client_channel, live.client_epoch)
            .unwrap()
        {
            crate::forwarding::DataRoute::Client(crate::forwarding::DataRouteState::Bound(
                binding,
            )) => binding,
            other => panic!("{other:?}"),
        };
        assert!(snapshot.scope.is_some());
        assert_eq!(
            scopes.owners[PREFRONTAL].live["policy"]
                .binds
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        forwarding
            .rebind_module_policy(AFT, Some(conn(100)), || true)
            .unwrap()
            .unwrap();
        assert!(matches!(
            pending.receiver.try_recv().unwrap(),
            crate::forwarding::RouteBindRelayOutcome::DaemonRejected(_)
        ));
        assert_eq!(forwarding.active_binding_count().unwrap(), 0);
        assert!(matches!(
            forwarding
                .lookup_data_route(conn(200), live.client_channel, live.client_epoch)
                .unwrap(),
            crate::forwarding::DataRoute::Client(crate::forwarding::DataRouteState::Absent)
        ));
        assert!(snapshot.flow.acquire().await.is_err());
        assert_eq!(scopes.owners[PREFRONTAL].live["policy"].binds.load(std::sync::atomic::Ordering::SeqCst),0,"both in-flight and committed scope leases must be revoked even while a data-path snapshot survives");
        assert!(
            !forwarding
                .complete_pending_relay(
                    conn(100),
                    pending.corr,
                    crate::forwarding::RouteBindRelayOutcome::Accepted
                )
                .unwrap()
                .settled
        );
    }

    #[test]
    fn served_history_is_epoch_local_and_late_ack_does_not_resurrect_it() {
        use subc_control::ScopeServedByAnswer::{NotServed, Served, Unknown};
        let mut table = table();
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![head("s", 1)]);
        let selector = ScopeSelector::new(reserved(PREFRONTAL), "s", Some(1));
        let admission = table
            .admit(&reserved(PREFRONTAL), "tool", &selector, true)
            .unwrap();
        let bound = table.reserve_bind(&admission, &reserved(PREFRONTAL), conn(1), false);
        assert_eq!(table.served_by(PREFRONTAL, "s", 1, "tool"), NotServed);
        bound.record_served("tool", None);
        assert_eq!(table.served_by(PREFRONTAL, "s", 1, "tool"), Served);
        assert_eq!(table.served_by("other", "s", 1, "tool"), Unknown);
        sync(&mut table, PREFRONTAL, conn(1), 2, vec![head("s", 1)]);
        assert_eq!(table.served_by(PREFRONTAL, "s", 1, "tool"), Served);
        sync(&mut table, PREFRONTAL, conn(1), 3, vec![head("s", 2)]);
        bound.record_served("late-tool", None);
        assert_eq!(table.served_by(PREFRONTAL, "s", 1, "tool"), Unknown);
        assert_eq!(table.served_by(PREFRONTAL, "s", 2, "late-tool"), NotServed);
        sync(&mut table, PREFRONTAL, conn(1), 4, vec![]);
        assert_eq!(table.served_by(PREFRONTAL, "s", 2, "tool"), Unknown);
    }

    #[test]
    fn scope_bind_proof_non_reserved_openers_require_matching_proof() {
        const HASH: &str = "4bb06f8e4e3a7715d201d573d0aa423762e55dabd61a2c02278fa56cc6d294e0";
        const PROOF: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";
        let mut table = table();
        let mut record = head("s", 1).with_bind_proof_sha256(Some(HASH.into()));
        record.carriers.push(ScopeCarrier::new(Principal::Direct));
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![record]);
        let selector = ScopeSelector::new(reserved(PREFRONTAL), "s", Some(1));
        assert_eq!(
            table
                .admit(&Principal::Direct, AFT, &selector, true)
                .unwrap_err()
                .code,
            error_codes::SCOPE_BIND_PROOF_REQUIRED
        );
        for opener in [Principal::Direct, Principal::Unverified] {
            assert_eq!(
                table.check_bind_proof(&opener, &selector).unwrap_err().code,
                error_codes::SCOPE_BIND_PROOF_REQUIRED
            );
            assert_eq!(
                table
                    .check_bind_proof(
                        &opener,
                        &selector.clone().with_bind_proof(Some("wrong".into()))
                    )
                    .unwrap_err()
                    .code,
                error_codes::SCOPE_BIND_PROOF_MISMATCH
            );
            table
                .check_bind_proof(
                    &opener,
                    &selector.clone().with_bind_proof(Some(PROOF.into())),
                )
                .unwrap();
        }
        table
            .admit(
                &Principal::Direct,
                AFT,
                &selector.with_bind_proof(Some(PROOF.into())),
                true,
            )
            .unwrap();
    }

    #[test]
    fn scope_bind_proof_does_not_constrain_a_non_live_epoch() {
        // A proof belongs to the live epoch. The proof check must not refuse
        // a selector for another epoch on account of the live epoch's hash.
        let mut table = table();
        let mut record = head("s", 1).with_bind_proof_sha256(Some("a".repeat(64)));
        record.carriers.push(ScopeCarrier::new(Principal::Direct));
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![record]);

        let live = ScopeSelector::new(reserved(PREFRONTAL), "s", Some(1));
        assert_eq!(
            table
                .check_bind_proof(&Principal::Direct, &live)
                .unwrap_err()
                .code,
            error_codes::SCOPE_BIND_PROOF_REQUIRED
        );
        let other = ScopeSelector::new(reserved(PREFRONTAL), "s", Some(2));
        table
            .check_bind_proof(&Principal::Direct, &other)
            .expect("a different epoch should not require the live epoch's proof");
    }

    #[test]
    fn scope_record_validation_refuses_malformed_bind_proof_hashes() {
        for hash in ["A".repeat(64), "a".repeat(63), "g".repeat(64)] {
            let mut table = table();
            let record = head("s", 1).with_bind_proof_sha256(Some(hash));
            let error = table
                .sync(PREFRONTAL, conn(1), any_current, 1, vec![record])
                .unwrap_err();
            assert_eq!(error.code, INVALID_CONTROL_BODY);
            assert!(error.message.contains("bind_proof_sha256"));
        }
    }

    fn record(scope_ref: &str, scope_epoch: u64, kind: ScopeKind) -> ScopeRecord {
        ScopeRecord::new(scope_ref, scope_epoch, kind)
    }

    fn head(scope_ref: &str, scope_epoch: u64) -> ScopeRecord {
        record(scope_ref, scope_epoch, ScopeKind::Head)
    }

    fn with_child_owner(mut record: ScopeRecord, owner: &str) -> ScopeRecord {
        record.child_owners.push(reserved(owner));
        record
    }

    fn child_of(
        scope_ref: &str,
        parent_owner: &str,
        parent_ref: &str,
        parent_epoch: u64,
    ) -> ScopeRecord {
        let mut record = record(scope_ref, 1, ScopeKind::Worker);
        record.parent = Some(ScopeParent::new(
            reserved(parent_owner),
            parent_ref.to_string(),
            parent_epoch,
        ));
        record
    }

    /// Every connection counts as its owner's current launch. For tests about
    /// everything except authority.
    fn any_current(_: ConnectionId) -> bool {
        true
    }

    fn sync(
        table: &mut ScopeTable,
        owner: &str,
        connection: ConnectionId,
        generation: u64,
        scopes: Vec<ScopeRecord>,
    ) -> SyncApplied {
        table
            .sync(owner, connection, any_current, generation, scopes)
            .unwrap_or_else(|refusal| panic!("sync for {owner} refused: {refusal:?}"))
    }

    fn outcome<'a>(applied: &'a SyncApplied, scope_ref: &str) -> &'a ScopeRecordResult {
        applied
            .results
            .iter()
            .find(|result| result.scope_ref == scope_ref)
            .unwrap_or_else(|| panic!("no result for {scope_ref}"))
    }

    fn describe(table: &ScopeTable, owner: &str, scope_ref: &str) -> ScopeDescription {
        table.describe(&reserved(owner), scope_ref)
    }

    fn live_epoch(table: &ScopeTable, owner: &str, scope_ref: &str) -> Option<u64> {
        let description = describe(table, owner, scope_ref);
        (description.status == ScopeStatus::Live)
            .then_some(description.scope_epoch)
            .flatten()
    }

    fn parent_state(table: &ScopeTable, owner: &str, scope_ref: &str) -> Option<ParentState> {
        describe(table, owner, scope_ref)
            .stamp
            .and_then(|stamp| stamp.parent_state)
    }

    fn version(table: &ScopeTable, owner: &str, scope_ref: &str) -> u64 {
        table.owners[owner].live[scope_ref].version
    }

    #[test]
    fn hello_launch_nonces_debug_prints_no_nonce() {
        let mut nonces = HelloLaunchNonces::default();
        nonces.record(conn(1), Some("secret-nonce-one"));
        nonces.record(conn(2), Some("secret-nonce-two"));
        let printed = format!("{nonces:?}");
        assert!(!printed.contains("secret-nonce"), "{printed}");
        // Control: the instance is populated, so an empty map is not why no
        // nonce was printed.
        assert!(printed.contains('2'), "{printed}");
        assert!(nonces.presented(conn(1), Some("secret-nonce-one")));
    }

    // ---- ownership -------------------------------------------------------

    #[test]
    fn the_same_ref_under_two_owners_is_two_scopes() {
        let mut table = table();
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![head("s", 5)]);
        sync(
            &mut table,
            BROCA,
            conn(2),
            1,
            vec![record("s", 9, ScopeKind::Worker)],
        );
        assert_eq!(live_epoch(&table, PREFRONTAL, "s"), Some(5));
        assert_eq!(live_epoch(&table, BROCA, "s"), Some(9));

        // Removing it from one owner's set leaves the other owner's alone.
        sync(&mut table, BROCA, conn(2), 2, Vec::new());
        assert_eq!(describe(&table, BROCA, "s").status, ScopeStatus::Ended);
        assert_eq!(live_epoch(&table, PREFRONTAL, "s"), Some(5));
    }

    #[test]
    fn a_non_module_principal_owns_nothing() {
        let mut table = table();
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![head("s", 5)]);
        for principal in [Principal::Direct, Principal::Unverified] {
            let description = table.describe(&principal, "s");
            assert_eq!(description.status, ScopeStatus::NotLive);
            assert!(!description.owner_synced);
        }
    }

    // ---- the authority gate -------------------------------------------------

    #[test]
    fn a_gated_attribute_from_an_unlisted_owner_is_refused() {
        let mut table = table();
        let mut gated = head("h", 1);
        gated.attributes = ScopeAttributes::new().with_agent_id(Some("agent".to_string()));
        let mut delegating = head("d", 1);
        delegating.attributes.delegates = true;

        let applied = sync(
            &mut table,
            BROCA,
            conn(2),
            1,
            vec![gated.clone(), delegating, head("plain", 1)],
        );
        assert_eq!(outcome(&applied, "h").outcome, ScopeRecordOutcome::Refused);
        assert_eq!(
            outcome(&applied, "h").code.as_deref(),
            Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED)
        );
        assert_eq!(
            outcome(&applied, "d").code.as_deref(),
            Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED)
        );
        assert_eq!(
            outcome(&applied, "plain").outcome,
            ScopeRecordOutcome::Created
        );
        assert_eq!(describe(&table, BROCA, "h").status, ScopeStatus::NotLive);

        // The listed owner may set it, and only its stamp is owner_authorized.
        let applied = sync(&mut table, PREFRONTAL, conn(1), 1, vec![gated]);
        assert_eq!(outcome(&applied, "h").outcome, ScopeRecordOutcome::Created);
        let stamp = describe(&table, PREFRONTAL, "h").stamp.unwrap();
        assert!(stamp.owner_authorized);
        assert_eq!(stamp.attributes.agent_id.as_deref(), Some("agent"));
        assert!(
            !describe(&table, BROCA, "plain")
                .stamp
                .unwrap()
                .owner_authorized
        );
    }

    #[test]
    fn delegates_without_an_agent_and_an_empty_target_list_are_refused_by_name() {
        let mut table = table();
        let mut delegating = head("d", 1);
        delegating.attributes.delegates = true;
        let mut empty_targets = head("t", 1);
        empty_targets
            .carriers
            .push(ScopeCarrier::new(reserved(AFT)).with_targets(Some(Vec::new())));
        let mut too_many_targets = head("u", 1);
        too_many_targets
            .carriers
            .push(ScopeCarrier::new(reserved(AFT)).with_targets(Some(
                (0..=MAX_CARRIER_TARGETS).map(|i| format!("m{i}")).collect(),
            )));
        let mut targeted = head("ok", 1);
        targeted
            .carriers
            .push(ScopeCarrier::new(reserved(AFT)).with_targets(Some(vec!["plexus".to_string()])));
        let applied = sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            1,
            vec![delegating, empty_targets, too_many_targets, targeted],
        );
        assert_eq!(
            outcome(&applied, "d").code.as_deref(),
            Some(error_codes::SCOPE_DELEGATES_WITHOUT_AGENT)
        );
        for scope_ref in ["t", "u"] {
            assert_eq!(
                outcome(&applied, scope_ref).code.as_deref(),
                Some(error_codes::SCOPE_CARRIER_TARGETS_INVALID),
                "{scope_ref}"
            );
        }
        assert_eq!(outcome(&applied, "ok").outcome, ScopeRecordOutcome::Created);
    }

    #[test]
    fn flow_id_from_a_non_authority_owner_is_refused_like_agent_id() {
        let mut table = table();
        let mut flow = head("flow", 1);
        flow.attributes.flow_id = Some("flow:7".to_string());
        let mut agent = head("agent", 1);
        agent.attributes.agent_id = Some("agent-7".to_string());
        let applied = sync(
            &mut table,
            BROCA,
            conn(2),
            1,
            vec![flow, agent, head("plain", 1)],
        );
        let flow_result = outcome(&applied, "flow");
        let agent_result = outcome(&applied, "agent");
        assert_eq!(flow_result.outcome, ScopeRecordOutcome::Refused);
        assert_eq!(
            flow_result.code.as_deref(),
            Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED)
        );
        assert_eq!(flow_result.code, agent_result.code);
        assert_eq!(flow_result.message, agent_result.message);
        assert_eq!(flow_result.version, None);
        assert_eq!(describe(&table, BROCA, "flow").status, ScopeStatus::NotLive);
        assert_eq!(
            outcome(&applied, "plain").outcome,
            ScopeRecordOutcome::Created
        );
    }

    #[test]
    fn malformed_flow_id_refuses_sync_by_name_without_applying_it() {
        let mut table = table();
        sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            1,
            vec![head("original", 1)],
        );
        for bad in [
            "".to_string(),
            "f".repeat(257),
            "flow 7".to_string(),
            "flow\n7".to_string(),
        ] {
            let mut flow = head("flow", 1);
            flow.attributes.flow_id = Some(bad);
            let refusal = table
                .sync(PREFRONTAL, conn(1), any_current, 2, vec![flow])
                .unwrap_err();
            assert_eq!(refusal.code, INVALID_CONTROL_BODY);
            assert!(
                refusal.message.starts_with("flow_id"),
                "{}",
                refusal.message
            );
            assert_eq!(
                describe(&table, PREFRONTAL, "original").status,
                ScopeStatus::Live
            );
            assert_eq!(
                describe(&table, PREFRONTAL, "flow").status,
                ScopeStatus::NotLive
            );
        }
    }

    #[test]
    fn a_malformed_agent_id_refuses_the_sync_by_name() {
        let mut table = table();
        for bad in [
            "".to_string(),
            "a".repeat(257),
            "agent 7".to_string(),
            "agent\n7".to_string(),
            "agent_\u{e9}".to_string(),
        ] {
            let mut scope = head("scope", 1);
            scope.attributes.agent_id = Some(bad);
            let refusal = table
                .sync(PREFRONTAL, conn(1), any_current, 1, vec![scope])
                .unwrap_err();
            assert_eq!(refusal.code, INVALID_CONTROL_BODY);
            assert!(
                refusal.message.starts_with("agent_id"),
                "{}",
                refusal.message
            );
        }
        let mut longest = head("scope", 1);
        longest.attributes.agent_id = Some("a".repeat(256));
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![longest]);
    }

    // ---- sync authority -----------------------------------------------------

    #[test]
    fn a_connection_that_is_not_the_owners_current_launch_cannot_sync() {
        let mut table = table();
        let refusal = table
            .sync(PREFRONTAL, conn(1), |_| false, 1, vec![head("s", 1)])
            .unwrap_err();
        assert_eq!(refusal.code, error_codes::SCOPE_SYNC_NOT_AUTHORITY);
        let description = describe(&table, PREFRONTAL, "s");
        assert_eq!(description.status, ScopeStatus::NotLive);
        assert!(
            !description.owner_synced,
            "a refused sync does not count as the owner having synced"
        );
    }

    /// A blue/green swap, driven through the one fact the table sees: which
    /// connection holds the module's recorded spawn nonce.
    #[test]
    fn a_swap_candidate_never_takes_authority_and_the_serving_owner_syncs_throughout() {
        let mut table = table();
        let incumbent = conn(1);
        let candidate = conn(2);
        // Before cutover the recorded nonce is still the incumbent's; the
        // candidate holds the swap token.
        let before_cutover = |c: ConnectionId| c == incumbent;

        table
            .sync(PREFRONTAL, incumbent, before_cutover, 1, vec![head("s", 1)])
            .unwrap();
        let refusal = table
            .sync(
                PREFRONTAL,
                candidate,
                before_cutover,
                99,
                vec![head("x", 1)],
            )
            .unwrap_err();
        assert_eq!(refusal.code, error_codes::SCOPE_SYNC_NOT_AUTHORITY);
        assert_eq!(live_epoch(&table, PREFRONTAL, "x"), None);
        table
            .sync(
                PREFRONTAL,
                incumbent,
                before_cutover,
                2,
                vec![head("s", 1), head("t", 1)],
            )
            .expect("the serving owner's sync is accepted while a candidate exists");

        // The candidate fails and is rolled back: its token never became the
        // recorded nonce, so it still cannot sync, and the incumbent can.
        let refusal = table
            .sync(PREFRONTAL, candidate, before_cutover, 100, Vec::new())
            .unwrap_err();
        assert_eq!(refusal.code, error_codes::SCOPE_SYNC_NOT_AUTHORITY);
        assert_eq!(live_epoch(&table, PREFRONTAL, "t"), Some(1));
        table
            .sync(PREFRONTAL, incumbent, before_cutover, 3, vec![head("s", 1)])
            .expect("the serving owner's sync is accepted after the rollback");

        // A second swap that cuts over: the promoted candidate's nonce becomes
        // the recorded one. Moving authority does not touch the set; the
        // promoted connection's first sync replaces it at any generation, and
        // the superseded incumbent is refused from then on.
        let promoted = conn(3);
        let after_cutover = |c: ConnectionId| c == promoted;
        let before = describe(&table, PREFRONTAL, "s");
        let refusal = table
            .sync(PREFRONTAL, incumbent, after_cutover, 4, vec![head("s", 1)])
            .unwrap_err();
        assert_eq!(refusal.code, error_codes::SCOPE_SYNC_NOT_AUTHORITY);
        assert_eq!(describe(&table, PREFRONTAL, "s"), before);
        table
            .sync(PREFRONTAL, promoted, after_cutover, 1, vec![head("s", 1)])
            .expect("the promoted launch takes authority at any generation");
        let refusal = table
            .sync(PREFRONTAL, incumbent, after_cutover, 50, Vec::new())
            .unwrap_err();
        assert_eq!(refusal.code, error_codes::SCOPE_SYNC_NOT_AUTHORITY);
        assert_eq!(live_epoch(&table, PREFRONTAL, "s"), Some(1));
    }

    #[test]
    fn a_newer_launch_takes_authority_from_an_older_launchs_open_connection() {
        let mut table = table();
        let wedged = conn(1);
        let restarted = conn(2);
        table
            .sync(PREFRONTAL, wedged, |c| c == wedged, 10, vec![head("s", 1)])
            .unwrap();
        // The owner restarted: its new process holds the recorded nonce while
        // the old connection is still open.
        let now = |c: ConnectionId| c == restarted;
        table
            .sync(PREFRONTAL, restarted, now, 1, vec![head("t", 1)])
            .expect("the current launch takes authority from the older one");
        assert_eq!(live_epoch(&table, PREFRONTAL, "t"), Some(1));
        assert_eq!(describe(&table, PREFRONTAL, "s").status, ScopeStatus::Ended);
        let refusal = table
            .sync(PREFRONTAL, wedged, now, 11, vec![head("s", 2)])
            .unwrap_err();
        assert_eq!(refusal.code, error_codes::SCOPE_SYNC_NOT_AUTHORITY);
    }

    #[test]
    fn a_second_connection_of_the_current_launch_is_refused() {
        let mut table = table();
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![head("s", 1)]);
        let refusal = table
            .sync(PREFRONTAL, conn(2), any_current, 2, Vec::new())
            .unwrap_err();
        assert_eq!(refusal.code, error_codes::SCOPE_SYNC_NOT_AUTHORITY);
        assert_eq!(live_epoch(&table, PREFRONTAL, "s"), Some(1));

        // Once the authority's connection closes, the next connection takes it.
        table.release_connection(conn(1));
        sync(&mut table, PREFRONTAL, conn(2), 1, vec![head("s", 1)]);
    }

    // ---- generations --------------------------------------------------------

    #[test]
    fn a_restarted_owners_first_sync_replaces_at_any_generation_and_a_later_equal_or_smaller_one_is_refused_unchanged(
    ) {
        let mut table = table();
        sync(&mut table, PREFRONTAL, conn(1), 100, vec![head("old", 1)]);
        table.release_connection(conn(1));

        // A restarted owner starts its generations again; its first sync on the
        // new connection replaces the set whatever the number.
        let applied = sync(&mut table, PREFRONTAL, conn(2), 3, vec![head("new", 1)]);
        assert_eq!(applied.ended.len(), 1);
        assert_eq!(live_epoch(&table, PREFRONTAL, "new"), Some(1));
        assert_eq!(
            describe(&table, PREFRONTAL, "old").status,
            ScopeStatus::Ended
        );

        for stale in [3, 2] {
            let refusal = table
                .sync(PREFRONTAL, conn(2), any_current, stale, Vec::new())
                .unwrap_err();
            assert_eq!(
                refusal.code,
                error_codes::SCOPE_SYNC_STALE,
                "generation {stale}"
            );
            assert_eq!(
                live_epoch(&table, PREFRONTAL, "new"),
                Some(1),
                "a stale sync removed nothing"
            );
        }
        // A stale sync refuses even records that would otherwise apply.
        let refusal = table
            .sync(
                PREFRONTAL,
                conn(2),
                any_current,
                1,
                vec![head("new", 1), head("x", 1)],
            )
            .unwrap_err();
        assert_eq!(refusal.code, error_codes::SCOPE_SYNC_STALE);
        assert_eq!(
            describe(&table, PREFRONTAL, "x").status,
            ScopeStatus::NotLive
        );
        sync(&mut table, PREFRONTAL, conn(2), 4, vec![head("new", 1)]);
    }

    // ---- epochs and kinds ---------------------------------------------------

    fn flow_identity() -> ScopeAttributes {
        ScopeAttributes::new()
            .with_flow_id(Some("flow:7".into()))
            .with_flow_version(Some(1))
            .with_flow_code_hash(Some("a".repeat(64)))
            .with_flow_install_id(Some("install:7".into()))
    }

    #[test]
    fn flow_scope_authority_accepts_installed_head_scopes() {
        let mut table = flow_table();
        let agent = head("agent-flow", 1).with_attributes(
            flow_identity()
                .with_agent_id(Some("agent:7".into()))
                .with_delegates(true),
        );
        let global = head("global-flow", 1).with_attributes(flow_identity());
        let applied = sync(&mut table, FLOW_OWNER, conn(1), 1, vec![agent, global]);
        for scope_ref in ["agent-flow", "global-flow"] {
            assert_eq!(
                outcome(&applied, scope_ref).outcome,
                ScopeRecordOutcome::Created
            );
            let stamp = describe(&table, FLOW_OWNER, scope_ref).stamp.unwrap();
            assert!(stamp.owner_authorized);
            assert_eq!(stamp.kind, ScopeKind::Head);
            assert_eq!(stamp.attributes.flow_version, Some(1));
        }
        let stamp = describe(&table, FLOW_OWNER, "agent-flow").stamp.unwrap();
        assert_eq!(stamp.attributes.agent_id.as_deref(), Some("agent:7"));
        assert!(stamp.attributes.delegates);
        let stamp = describe(&table, FLOW_OWNER, "global-flow").stamp.unwrap();
        assert_eq!(stamp.attributes.agent_id, None);
        assert!(!stamp.attributes.delegates);

        let changed = head("agent-flow", 1).with_attributes(
            flow_identity()
                .with_flow_version(Some(2))
                .with_agent_id(Some("agent:7".into()))
                .with_delegates(true),
        );
        let applied = sync(&mut table, FLOW_OWNER, conn(1), 2, vec![changed]);
        assert_eq!(
            outcome(&applied, "agent-flow").code.as_deref(),
            Some(error_codes::SCOPE_FLOW_IDENTITY_CHANGED)
        );
        assert_eq!(
            describe(&table, FLOW_OWNER, "agent-flow")
                .stamp
                .unwrap()
                .attributes
                .flow_version,
            Some(1)
        );

        let partial = head("agent-flow", 1).with_attributes(
            flow_identity()
                .with_flow_version(None)
                .with_agent_id(Some("agent:7".into()))
                .with_delegates(true),
        );
        let applied = sync(&mut table, FLOW_OWNER, conn(1), 3, vec![partial]);
        assert_eq!(
            outcome(&applied, "agent-flow").code.as_deref(),
            Some(error_codes::SCOPE_FLOW_IDENTITY_CHANGED),
            "identity immutability takes precedence over the resulting partial set"
        );
    }

    #[test]
    fn flow_scope_authority_accepts_expiring_ephemeral_target_scopes() {
        let mut table = flow_table();
        table.set_wall_clock(Arc::new(|| 100));
        let attributes = ScopeAttributes::new()
            .with_flow_id(Some("flow:7".into()))
            .with_agent_id(Some("agent:7".into()))
            .with_delegates(true);
        let target = record("target", 1, ScopeKind::Ephemeral)
            .with_expires_at_ms(Some(10_000))
            .with_attributes(attributes.clone());
        let applied = sync(&mut table, FLOW_OWNER, conn(1), 1, vec![target]);
        assert_eq!(
            outcome(&applied, "target").outcome,
            ScopeRecordOutcome::Created
        );
        let stamp = describe(&table, FLOW_OWNER, "target").stamp.unwrap();
        assert!(stamp.owner_authorized);
        assert_eq!(stamp.kind, ScopeKind::Ephemeral);
        assert_eq!(stamp.expires_at_ms, Some(10_000));
        assert_eq!(stamp.attributes, attributes);
        assert_eq!(stamp.attributes.flow_version, None);
        assert_eq!(stamp.attributes.flow_code_hash, None);
        assert_eq!(stamp.attributes.flow_install_id, None);
    }

    #[test]
    fn flow_scope_authority_requires_flow_identity_kind_and_target_expiry() {
        let mut table = flow_table();
        table.set_wall_clock(Arc::new(|| 100));
        let agent_only = head("agent-only", 1)
            .with_attributes(ScopeAttributes::new().with_agent_id(Some("agent:7".into())));
        let flow_only = head("flow-only", 1)
            .with_attributes(ScopeAttributes::new().with_flow_id(Some("flow:7".into())));
        let target_without_flow = record("target-without-flow", 1, ScopeKind::Ephemeral)
            .with_expires_at_ms(Some(10_000))
            .with_attributes(ScopeAttributes::new().with_agent_id(Some("agent:7".into())));
        let target_without_expiry = record("target-without-expiry", 1, ScopeKind::Ephemeral)
            .with_attributes(ScopeAttributes::new().with_flow_id(Some("flow:7".into())));
        let wrong_kind =
            record("wrong-kind", 1, ScopeKind::Worker).with_attributes(flow_identity());
        let partial_target = record("partial-target", 1, ScopeKind::Ephemeral)
            .with_expires_at_ms(Some(10_000))
            .with_attributes(
                ScopeAttributes::new()
                    .with_flow_id(Some("flow:7".into()))
                    .with_flow_version(Some(1)),
            );
        let applied = sync(
            &mut table,
            FLOW_OWNER,
            conn(1),
            1,
            vec![
                agent_only,
                flow_only,
                target_without_flow,
                target_without_expiry,
                wrong_kind,
                partial_target,
            ],
        );
        for scope_ref in [
            "agent-only",
            "flow-only",
            "target-without-flow",
            "target-without-expiry",
            "wrong-kind",
        ] {
            let result = outcome(&applied, scope_ref);
            assert_eq!(
                result.code.as_deref(),
                Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED),
                "{scope_ref}"
            );
            assert!(
                result.message.as_deref().unwrap().contains("flow-scope"),
                "{scope_ref}: {}",
                result.message.as_deref().unwrap()
            );
        }
        for field in [
            "flow_id",
            "flow_version",
            "flow_code_hash",
            "flow_install_id",
        ] {
            assert!(outcome(&applied, "agent-only")
                .message
                .as_deref()
                .unwrap()
                .contains(field));
        }
        assert!(outcome(&applied, "flow-only")
            .message
            .as_deref()
            .unwrap()
            .contains("flow_version"));
        assert!(outcome(&applied, "target-without-flow")
            .message
            .as_deref()
            .unwrap()
            .contains("flow_id"));
        assert!(outcome(&applied, "target-without-expiry")
            .message
            .as_deref()
            .unwrap()
            .contains("expires_at_ms"));
        let wrong_kind_message = outcome(&applied, "wrong-kind").message.as_deref().unwrap();
        assert!(wrong_kind_message.contains("head"));
        assert!(wrong_kind_message.contains("ephemeral"));
        let partial = outcome(&applied, "partial-target");
        assert_eq!(
            partial.code.as_deref(),
            Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED)
        );
        for field in ["flow_version", "flow_code_hash", "flow_install_id"] {
            assert!(partial.message.as_deref().unwrap().contains(field));
        }
    }

    #[test]
    fn flow_scope_authority_refuses_other_identity_but_keeps_delegation_rules() {
        let mut table = flow_table();
        table.set_wall_clock(Arc::new(|| 100));
        let on_behalf = head("on-behalf", 1)
            .with_attributes(flow_identity().with_on_behalf_of_agent(Some("agent:7".into())));
        let run = record("run", 1, ScopeKind::Ephemeral)
            .with_expires_at_ms(Some(10_000))
            .with_attributes(
                ScopeAttributes::new()
                    .with_flow_id(Some("flow:7".into()))
                    .with_agent_id(Some("agent:7".into()))
                    .with_run_id(Some("run:7".into())),
            );
        let delegating_without_agent =
            head("delegating", 1).with_attributes(flow_identity().with_delegates(true));
        let applied = sync(
            &mut table,
            FLOW_OWNER,
            conn(1),
            1,
            vec![on_behalf, run, delegating_without_agent],
        );
        for (scope_ref, field) in [("on-behalf", "on_behalf_of_agent"), ("run", "run_id")] {
            let result = outcome(&applied, scope_ref);
            assert_eq!(
                result.code.as_deref(),
                Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED)
            );
            assert!(result.message.as_deref().unwrap().contains("flow-scope"));
            assert!(result.message.as_deref().unwrap().contains(field));
        }
        assert_eq!(
            outcome(&applied, "delegating").code.as_deref(),
            Some(error_codes::SCOPE_DELEGATES_WITHOUT_AGENT)
        );
    }

    #[test]
    fn flow_scope_authority_leaves_plain_records_and_unlisted_owners_unchanged() {
        let mut table = flow_table();
        let applied = sync(
            &mut table,
            FLOW_OWNER,
            conn(1),
            1,
            vec![
                head("plain-head", 1),
                record("plain-worker", 1, ScopeKind::Worker),
            ],
        );
        for scope_ref in ["plain-head", "plain-worker"] {
            assert_eq!(
                outcome(&applied, scope_ref).outcome,
                ScopeRecordOutcome::Created
            );
            assert!(
                !describe(&table, FLOW_OWNER, scope_ref)
                    .stamp
                    .unwrap()
                    .owner_authorized
            );
        }

        let gated = head("unlisted-gated", 1).with_attributes(
            flow_identity()
                .with_agent_id(Some("agent:7".into()))
                .with_delegates(true),
        );
        let applied = sync(
            &mut table,
            BROCA,
            conn(2),
            1,
            vec![gated, head("unlisted-plain", 1)],
        );
        assert_eq!(
            outcome(&applied, "unlisted-gated").code.as_deref(),
            Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED)
        );
        assert_eq!(
            outcome(&applied, "unlisted-plain").outcome,
            ScopeRecordOutcome::Created
        );
        assert!(
            !describe(&table, BROCA, "unlisted-plain")
                .stamp
                .unwrap()
                .owner_authorized
        );
    }

    #[test]
    fn flow_identity_requires_all_three_fields_and_flow_id() {
        for mask in 1..7 {
            let mut table = table();
            let mut attributes = flow_identity();
            if mask & 1 == 0 {
                attributes.flow_version = None;
            }
            if mask & 2 == 0 {
                attributes.flow_code_hash = None;
            }
            if mask & 4 == 0 {
                attributes.flow_install_id = None;
            }
            let applied = sync(
                &mut table,
                PREFRONTAL,
                conn(1),
                1,
                vec![head("s", 1).with_attributes(attributes)],
            );
            let result = outcome(&applied, "s");
            assert_eq!(
                result.code.as_deref(),
                Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED),
                "mask {mask}"
            );
            for field in [
                "flow_version",
                "flow_code_hash",
                "flow_install_id",
                "flow_id",
            ] {
                assert!(result.message.as_deref().unwrap().contains(field));
            }
        }
        let mut table = table();
        let attributes = flow_identity().with_flow_id(None);
        let applied = sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            1,
            vec![head("s", 1).with_attributes(attributes)],
        );
        assert_eq!(
            outcome(&applied, "s").code.as_deref(),
            Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED)
        );
    }

    #[test]
    fn flow_identity_requires_an_authority_owner() {
        for attributes in [
            flow_identity(),
            flow_identity().with_flow_id(None),
            ScopeAttributes::new().with_flow_version(Some(1)),
        ] {
            let mut table = table();
            let applied = sync(
                &mut table,
                MAGIC,
                conn(1),
                1,
                vec![head("s", 1).with_attributes(attributes)],
            );
            assert_eq!(
                outcome(&applied, "s").code.as_deref(),
                Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED)
            );
        }
    }

    #[test]
    fn flow_identity_changes_require_a_new_epoch() {
        for delta in [false, true] {
            let change = |table: &mut ScopeTable, generation, record| {
                if delta {
                    table
                        .apply(
                            PREFRONTAL,
                            conn(1),
                            any_current,
                            generation,
                            vec![record],
                            vec![],
                        )
                        .unwrap()
                } else {
                    sync(table, PREFRONTAL, conn(1), generation, vec![record])
                }
            };
            let original = flow_identity();
            let absent = ScopeAttributes::new().with_flow_id(original.flow_id.clone());
            for (before, after) in [
                (
                    original.clone(),
                    original.clone().with_flow_version(Some(2)),
                ),
                (
                    original.clone(),
                    original.clone().with_flow_code_hash(Some("b".repeat(64))),
                ),
                (
                    original.clone(),
                    original
                        .clone()
                        .with_flow_install_id(Some("install:8".into())),
                ),
                (original.clone(), absent.clone()),
                (absent, original),
            ] {
                let mut table = table();
                let record = head("s", 1).with_attributes(before.clone());
                sync(&mut table, PREFRONTAL, conn(1), 1, vec![record.clone()]);
                let applied = change(&mut table, 2, record);
                assert_eq!(
                    outcome(&applied, "s").outcome,
                    ScopeRecordOutcome::Unchanged
                );
                let first_version = version(&table, PREFRONTAL, "s");
                let applied = change(&mut table, 3, head("s", 1).with_attributes(after.clone()));
                assert_eq!(
                    outcome(&applied, "s").code.as_deref(),
                    Some(error_codes::SCOPE_FLOW_IDENTITY_CHANGED)
                );
                assert_eq!(version(&table, PREFRONTAL, "s"), first_version);
                assert_eq!(
                    describe(&table, PREFRONTAL, "s").stamp.unwrap().attributes,
                    before
                );
                let applied = change(&mut table, 4, head("s", 2).with_attributes(after.clone()));
                assert_eq!(outcome(&applied, "s").outcome, ScopeRecordOutcome::Replaced);
                assert_eq!(
                    describe(&table, PREFRONTAL, "s").stamp.unwrap().attributes,
                    after
                );
            }
            let full = flow_identity();
            let empty = ScopeAttributes::new().with_flow_id(full.flow_id.clone());
            for (before, after) in [
                (full.clone(), full.clone().with_flow_version(None)),
                (full.clone(), full.clone().with_flow_code_hash(None)),
                (full.clone(), full.with_flow_install_id(None)),
                (empty.clone(), empty.clone().with_flow_version(Some(1))),
                (
                    empty.clone(),
                    empty.clone().with_flow_code_hash(Some("a".repeat(64))),
                ),
                (
                    empty.clone(),
                    empty.with_flow_install_id(Some("install:7".into())),
                ),
            ] {
                let mut table = table();
                sync(
                    &mut table,
                    PREFRONTAL,
                    conn(1),
                    1,
                    vec![head("s", 1).with_attributes(before)],
                );
                let applied = change(&mut table, 2, head("s", 1).with_attributes(after));
                assert_eq!(
                    outcome(&applied, "s").code.as_deref(),
                    Some(error_codes::SCOPE_FLOW_IDENTITY_CHANGED)
                );
            }
        }
    }

    #[test]
    fn flow_identity_invalid_values_refuse_the_sync_by_field_name() {
        for (field, attributes) in [
            ("flow_version", flow_identity().with_flow_version(Some(0))),
            (
                "flow_code_hash",
                flow_identity().with_flow_code_hash(Some("A".repeat(64))),
            ),
            (
                "flow_install_id",
                flow_identity().with_flow_install_id(Some("has space".into())),
            ),
        ] {
            let mut table = table();
            let refusal = table
                .sync(
                    PREFRONTAL,
                    conn(1),
                    any_current,
                    1,
                    vec![head("s", 1).with_attributes(attributes)],
                )
                .unwrap_err();
            assert_eq!(refusal.code, INVALID_CONTROL_BODY);
            assert!(refusal.message.contains(field));
        }
    }

    #[test]
    fn a_higher_epoch_ends_the_old_scope_and_a_lower_one_is_refused() {
        let mut table = table();
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![head("s", 5)]);
        let first = version(&table, PREFRONTAL, "s");

        let applied = sync(&mut table, PREFRONTAL, conn(1), 2, vec![head("s", 6)]);
        assert_eq!(outcome(&applied, "s").outcome, ScopeRecordOutcome::Replaced);
        assert_eq!(
            applied.ended,
            vec![ScopeEnded {
                scope_ref: "s".to_string(),
                scope_epoch: 5
            }]
        );
        assert_ne!(version(&table, PREFRONTAL, "s"), first);
        assert_eq!(
            applied.tag_changes,
            vec![ScopeTagChange {
                owner: PREFRONTAL.to_string(),
                scope_ref: "s".to_string(),
                before: Some(ScopeTag {
                    scope_epoch: 5,
                    version: first
                }),
                after: Some(ScopeTag {
                    scope_epoch: 6,
                    version: version(&table, PREFRONTAL, "s")
                }),
                drain: ScopeDrain::All(RouteCloseReason::ScopeEnded),
            }]
        );

        let applied = sync(&mut table, PREFRONTAL, conn(1), 3, vec![head("s", 4)]);
        assert_eq!(
            outcome(&applied, "s").code.as_deref(),
            Some(error_codes::SCOPE_EPOCH_REGRESSED)
        );
        assert_eq!(live_epoch(&table, PREFRONTAL, "s"), Some(6));
    }

    #[test]
    fn a_kind_change_at_the_same_epoch_is_refused() {
        let mut table = table();
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![head("s", 5)]);
        let applied = sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            2,
            vec![record("s", 5, ScopeKind::Ephemeral)],
        );
        assert_eq!(
            outcome(&applied, "s").code.as_deref(),
            Some(error_codes::SCOPE_KIND_CHANGED)
        );
        assert_eq!(
            describe(&table, PREFRONTAL, "s").stamp.unwrap().kind,
            ScopeKind::Head
        );
        // A higher epoch may change it.
        let applied = sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            3,
            vec![record("s", 6, ScopeKind::Ephemeral)],
        );
        assert_eq!(outcome(&applied, "s").outcome, ScopeRecordOutcome::Replaced);
    }

    #[test]
    fn a_resent_tombstoned_epoch_is_refused() {
        let mut table = table();
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![head("s", 5)]);
        sync(&mut table, PREFRONTAL, conn(1), 2, Vec::new());
        let applied = sync(&mut table, PREFRONTAL, conn(1), 3, vec![head("s", 5)]);
        assert_eq!(
            outcome(&applied, "s").code.as_deref(),
            Some(error_codes::SCOPE_EPOCH_ENDED)
        );
        assert_eq!(describe(&table, PREFRONTAL, "s").status, ScopeStatus::Ended);

        // An older session of the ref cannot come back after a newer one ended.
        let applied = sync(&mut table, PREFRONTAL, conn(1), 4, vec![head("s", 4)]);
        assert_eq!(
            outcome(&applied, "s").code.as_deref(),
            Some(error_codes::SCOPE_EPOCH_REGRESSED)
        );
        let applied = sync(&mut table, PREFRONTAL, conn(1), 5, vec![head("s", 6)]);
        assert_eq!(outcome(&applied, "s").outcome, ScopeRecordOutcome::Created);
    }

    // ---- versions and partial application ------------------------------------

    #[test]
    fn an_unchanged_record_does_not_move_its_version() {
        let mut table = table();
        let mut scope = head("s", 1);
        scope
            .carriers
            .push(ScopeCarrier::new(reserved(BROCA)).with_targets(None));
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![scope.clone()]);
        let before = version(&table, PREFRONTAL, "s");

        let applied = sync(&mut table, PREFRONTAL, conn(1), 2, vec![scope.clone()]);
        assert_eq!(
            outcome(&applied, "s").outcome,
            ScopeRecordOutcome::Unchanged
        );
        assert_eq!(outcome(&applied, "s").version, Some(before));
        assert_eq!(version(&table, PREFRONTAL, "s"), before);
        assert!(applied.tag_changes.is_empty(), "{:?}", applied.tag_changes);

        // Control: a content change does move it.
        scope.carriers.clear();
        let applied = sync(&mut table, PREFRONTAL, conn(1), 3, vec![scope]);
        assert_eq!(outcome(&applied, "s").outcome, ScopeRecordOutcome::Updated);
        assert!(version(&table, PREFRONTAL, "s") > before);
    }

    #[test]
    fn a_refused_record_keeps_its_previous_state_while_the_rest_apply() {
        let mut table = table();
        let mut kept = head("kept", 5);
        kept.carriers
            .push(ScopeCarrier::new(reserved(BROCA)).with_targets(None));
        sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            1,
            vec![kept.clone(), head("other", 1)],
        );
        let kept_version = version(&table, PREFRONTAL, "kept");

        // The refused record is regressed AND drops its carrier; neither
        // applies. The other record changes, and a new one is created.
        let mut regressed = head("kept", 4);
        regressed.carriers.clear();
        let mut other = head("other", 1);
        other.child_owners.push(reserved(MAGIC));
        let applied = sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            2,
            vec![regressed, other, head("new", 1)],
        );
        let refused = outcome(&applied, "kept");
        assert_eq!(refused.outcome, ScopeRecordOutcome::Refused);
        assert_eq!(refused.version, Some(kept_version));
        assert!(
            applied.ended.is_empty(),
            "a refused record is not a removal"
        );
        let stamp_epoch = live_epoch(&table, PREFRONTAL, "kept");
        assert_eq!(stamp_epoch, Some(5));
        assert_eq!(table.owners[PREFRONTAL].live["kept"].record, kept);
        assert_eq!(
            outcome(&applied, "other").outcome,
            ScopeRecordOutcome::Updated
        );
        assert_eq!(
            outcome(&applied, "new").outcome,
            ScopeRecordOutcome::Created
        );
    }

    // ---- parents ------------------------------------------------------------

    #[test]
    fn a_parent_is_accepted_only_from_its_owner_or_a_child_owner_at_its_live_epoch() {
        let mut table = table();
        let mut parent = with_child_owner(head("h", 3), MAGIC);
        parent
            .carriers
            .push(ScopeCarrier::new(reserved(AFT)).with_targets(None));
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![parent.clone()]);

        // The parent's owner.
        let applied = sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            2,
            vec![parent.clone(), child_of("own-child", PREFRONTAL, "h", 3)],
        );
        assert_eq!(
            outcome(&applied, "own-child").parent_state,
            Some(ParentState::Linked)
        );

        // A principal in child_owners, at the live epoch.
        let applied = sync(
            &mut table,
            MAGIC,
            conn(2),
            1,
            vec![child_of("hist", PREFRONTAL, "h", 3)],
        );
        assert_eq!(
            outcome(&applied, "hist").outcome,
            ScopeRecordOutcome::Created
        );
        assert_eq!(
            parent_state(&table, MAGIC, "hist"),
            Some(ParentState::Linked)
        );

        // A child owner naming another epoch is refused.
        let applied = sync(
            &mut table,
            MAGIC,
            conn(2),
            2,
            vec![
                child_of("hist", PREFRONTAL, "h", 3),
                child_of("stale", PREFRONTAL, "h", 2),
            ],
        );
        assert_eq!(
            outcome(&applied, "stale").code.as_deref(),
            Some(error_codes::SCOPE_PARENT_NOT_PERMITTED)
        );

        // A carrier of the parent is not thereby a child owner.
        let applied = sync(
            &mut table,
            AFT,
            conn(3),
            1,
            vec![child_of("c", PREFRONTAL, "h", 3)],
        );
        assert_eq!(
            outcome(&applied, "c").code.as_deref(),
            Some(error_codes::SCOPE_PARENT_NOT_PERMITTED)
        );
        assert_eq!(describe(&table, AFT, "c").status, ScopeStatus::NotLive);

        // Neither is an owner that is not listed at all.
        let applied = sync(
            &mut table,
            BROCA,
            conn(4),
            1,
            vec![child_of("c", PREFRONTAL, "h", 3)],
        );
        assert_eq!(
            outcome(&applied, "c").code.as_deref(),
            Some(error_codes::SCOPE_PARENT_NOT_PERMITTED)
        );
    }

    #[test]
    fn a_cycle_is_refused() {
        let mut table = table();
        // Within one owner: a names b and b names a.
        let mut a = with_child_owner(head("a", 1), MAGIC);
        a.parent = Some(ScopeParent::new(reserved(PREFRONTAL), "b".to_string(), 1));
        let mut b = head("b", 1);
        b.parent = Some(ScopeParent::new(reserved(PREFRONTAL), "a".to_string(), 1));
        let applied = sync(&mut table, PREFRONTAL, conn(1), 1, vec![a, b]);
        let refused = applied
            .results
            .iter()
            .filter(|result| {
                result.code.as_deref() == Some(error_codes::SCOPE_PARENT_NOT_PERMITTED)
            })
            .count();
        assert!(refused >= 1, "{:?}", applied.results);

        // A scope naming itself.
        let mut own = head("self", 1);
        own.parent = Some(ScopeParent::new(
            reserved(PREFRONTAL),
            "self".to_string(),
            1,
        ));
        let applied = sync(&mut table, PREFRONTAL, conn(1), 2, vec![own]);
        assert_eq!(
            outcome(&applied, "self").code.as_deref(),
            Some(error_codes::SCOPE_PARENT_NOT_PERMITTED)
        );

        // Across owners: magic's m names prefrontal's p while prefrontal has not
        // synced (pending); prefrontal then syncs p naming m.
        let mut table = super::tests::table();
        let mut m = with_child_owner(child_of("m", PREFRONTAL, "p", 1), PREFRONTAL);
        m.scope_epoch = 1;
        sync(&mut table, MAGIC, conn(2), 1, vec![m]);
        assert_eq!(parent_state(&table, MAGIC, "m"), Some(ParentState::Pending));
        let mut p = with_child_owner(head("p", 1), MAGIC);
        p.parent = Some(ScopeParent::new(reserved(MAGIC), "m".to_string(), 1));
        let applied = sync(&mut table, PREFRONTAL, conn(1), 1, vec![p]);
        assert_eq!(
            outcome(&applied, "p").code.as_deref(),
            Some(error_codes::SCOPE_PARENT_NOT_PERMITTED)
        );
        // p was refused, so m's parent is absent in prefrontal's synced set.
        assert_eq!(parent_state(&table, MAGIC, "m"), Some(ParentState::Ended));
    }

    #[test]
    fn leaf_first_parent_chains_use_bounded_link_work() {
        for size in [100, 1000] {
            for refuse_root in [false, true] {
                let mut table = table();
                let mut root = head("0", 1);
                if refuse_root {
                    root.attributes.delegates = true;
                }
                let mut records = (1..size)
                    .rev()
                    .map(|index| {
                        child_of(&index.to_string(), PREFRONTAL, &(index - 1).to_string(), 1)
                    })
                    .collect::<Vec<_>>();
                records.push(root);
                let applied = sync(&mut table, PREFRONTAL, conn(1), 1, records);
                assert!(applied.results.iter().all(|result| result.outcome
                    == if refuse_root {
                        ScopeRecordOutcome::Refused
                    } else {
                        ScopeRecordOutcome::Created
                    }));
                let lookups = table
                    .link_lookups
                    .load(std::sync::atomic::Ordering::Relaxed);
                assert!(
                    lookups <= size * 20,
                    "{size} records used {lookups} parent lookups (refused root: {refuse_root})"
                );
            }
        }
    }

    #[test]
    fn shared_cyclic_ancestry_is_walked_once_per_overlay() {
        let table = table();
        let size = 100;
        let next = (0..size)
            .map(|index| {
                let record = child_of(
                    &index.to_string(),
                    PREFRONTAL,
                    &((index + 1) % size).to_string(),
                    1,
                );
                (record.scope_ref.clone(), record)
            })
            .collect::<BTreeMap<_, _>>();
        let parent = ScopeParent::new(reserved(PREFRONTAL), "0".to_string(), 1);
        let mut cache = Default::default();
        for index in 0..size {
            assert!(!table.link_closes_cycle_cached(
                Some((PREFRONTAL, &next)),
                PREFRONTAL,
                &format!("leaf-{index}"),
                &parent,
                &mut cache
            ));
        }
        let lookups = table
            .link_lookups
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(lookups <= size * 2, "shared cycle needed {lookups} lookups");
        assert!(
            table.link_closes_cycle_cached(
                Some((PREFRONTAL, &next)),
                PREFRONTAL,
                "50",
                &parent,
                &mut cache
            ),
            "memoization must still refuse a member of the cycle"
        );
    }

    /// Every order in which a parent's owner and a child's owner can sync after
    /// a daemon restart. The child is never refused for the order; the link
    /// settles when the parent's owner syncs.
    #[test]
    fn every_ordering_of_parent_and_child_owner_syncs_settles_the_link() {
        struct Case {
            name: &'static str,
            parent_first: bool,
            parent_set: Vec<ScopeRecord>,
            expected: ParentState,
        }
        let permitted = with_child_owner(head("h", 3), MAGIC);
        let cases = [
            Case {
                name: "parent owner first, parent live and permitted",
                parent_first: true,
                parent_set: vec![permitted.clone()],
                expected: ParentState::Linked,
            },
            Case {
                name: "child owner first, parent then live and permitted",
                parent_first: false,
                parent_set: vec![permitted.clone()],
                expected: ParentState::Linked,
            },
            Case {
                name: "child owner first, parent then absent",
                parent_first: false,
                parent_set: Vec::new(),
                expected: ParentState::Ended,
            },
            Case {
                name: "child owner first, parent then at another epoch",
                parent_first: false,
                parent_set: vec![with_child_owner(head("h", 4), MAGIC)],
                expected: ParentState::Ended,
            },
            Case {
                name: "child owner first, parent then live but the link not permitted",
                parent_first: false,
                parent_set: vec![head("h", 3)],
                expected: ParentState::Ended,
            },
        ];
        for case in cases {
            let mut table = table();
            if case.parent_first {
                sync(&mut table, PREFRONTAL, conn(1), 1, case.parent_set.clone());
            }
            let applied = sync(
                &mut table,
                MAGIC,
                conn(2),
                1,
                vec![child_of("w", PREFRONTAL, "h", 3)],
            );
            assert_ne!(
                outcome(&applied, "w").outcome,
                ScopeRecordOutcome::Refused,
                "{}: a child is never refused for the order",
                case.name
            );
            if !case.parent_first {
                assert_eq!(
                    parent_state(&table, MAGIC, "w"),
                    Some(ParentState::Pending),
                    "{}",
                    case.name
                );
                let before = version(&table, MAGIC, "w");
                let applied = sync(&mut table, PREFRONTAL, conn(1), 1, case.parent_set.clone());
                // The settled link is a content change of the child, which a
                // bind in flight must notice.
                assert!(version(&table, MAGIC, "w") > before, "{}", case.name);
                assert!(
                    applied
                        .tag_changes
                        .iter()
                        .any(|change| change.owner == MAGIC && change.scope_ref == "w"),
                    "{}: {:?}",
                    case.name,
                    applied.tag_changes
                );
            }
            assert_eq!(
                parent_state(&table, MAGIC, "w"),
                Some(case.expected),
                "{}",
                case.name
            );
            assert_eq!(
                live_epoch(&table, MAGIC, "w"),
                Some(1),
                "{}: the child stays live whatever the link settles to",
                case.name
            );
        }
    }

    #[test]
    fn a_parent_ending_ends_its_childrens_links_and_a_new_session_never_adopts_them() {
        let mut table = table();
        let parent = with_child_owner(head("h", 3), MAGIC);
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![parent]);
        sync(
            &mut table,
            MAGIC,
            conn(2),
            1,
            vec![child_of("w", PREFRONTAL, "h", 3)],
        );
        assert_eq!(parent_state(&table, MAGIC, "w"), Some(ParentState::Linked));

        // A new session under the parent's ref.
        sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            2,
            vec![with_child_owner(head("h", 4), MAGIC)],
        );
        assert_eq!(parent_state(&table, MAGIC, "w"), Some(ParentState::Ended));

        // Re-sending the child unchanged is not a new link, so it is neither
        // refused nor revived.
        let applied = sync(
            &mut table,
            MAGIC,
            conn(2),
            2,
            vec![child_of("w", PREFRONTAL, "h", 3)],
        );
        assert_eq!(
            outcome(&applied, "w").outcome,
            ScopeRecordOutcome::Unchanged
        );
        assert_eq!(parent_state(&table, MAGIC, "w"), Some(ParentState::Ended));
    }

    #[test]
    fn a_same_owner_parent_removed_in_the_same_sync_ends_the_childs_link() {
        let mut table = table();
        let child = child_of("w", PREFRONTAL, "h", 3);
        sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            1,
            vec![head("h", 3), child.clone()],
        );
        assert_eq!(
            parent_state(&table, PREFRONTAL, "w"),
            Some(ParentState::Linked)
        );
        let applied = sync(&mut table, PREFRONTAL, conn(1), 2, vec![child]);
        assert_eq!(outcome(&applied, "w").outcome, ScopeRecordOutcome::Updated);
        assert_eq!(
            outcome(&applied, "w").parent_state,
            Some(ParentState::Ended)
        );
    }

    /// The tag change one sync recorded for `scope_ref`, which carries the
    /// drain the forwarding table applies to that scope's live routes.
    fn tag_change<'a>(applied: &'a SyncApplied, scope_ref: &str) -> &'a ScopeTagChange {
        applied
            .tag_changes
            .iter()
            .find(|change| change.scope_ref == scope_ref)
            .unwrap_or_else(|| panic!("no tag change for {scope_ref}"))
    }

    /// Open a route to a provider on `scope_ref` at `scope_epoch`, as the
    /// scope's owner, and return the stamp the bind would carry.
    fn admitted_stamp(table: &ScopeTable, scope_ref: &str, scope_epoch: u64) -> ScopeStamp {
        let selector = ScopeSelector::new(reserved(PREFRONTAL), scope_ref, Some(scope_epoch));
        table
            .admit(&reserved(PREFRONTAL), AFT, &selector, true)
            .unwrap_or_else(|refusal| panic!("open on {scope_ref} refused: {refusal:?}"))
            .stamp
    }

    /// The daemon never cascades an end down a parent link. When a head ends,
    /// a run scope under it stays live at its own epoch: its routes drain with
    /// `scope_parent_ended`, and a new open is still admitted and stamped
    /// `parent_state: ended`, so refusing such calls is the provider's job.
    #[test]
    fn a_parent_ending_never_ends_a_child_which_still_admits_binds_stamped_ended() {
        let mut table = table();
        let child = child_of("run", PREFRONTAL, "h", 3);
        sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            1,
            vec![head("h", 3), child.clone()],
        );
        assert_eq!(
            admitted_stamp(&table, "run", 1).parent_state,
            Some(ParentState::Linked)
        );

        // The head leaves the owner's set; the child is re-sent unchanged.
        let applied = sync(&mut table, PREFRONTAL, conn(1), 2, vec![child]);
        assert_eq!(live_epoch(&table, PREFRONTAL, "h"), None);
        assert_eq!(live_epoch(&table, PREFRONTAL, "run"), Some(1));
        assert_eq!(
            parent_state(&table, PREFRONTAL, "run"),
            Some(ParentState::Ended)
        );
        assert_eq!(
            tag_change(&applied, "run").drain,
            ScopeDrain::All(RouteCloseReason::ScopeParentEnded)
        );
        assert_eq!(
            admitted_stamp(&table, "run", 1).parent_state,
            Some(ParentState::Ended)
        );
    }

    /// When a head moves to a new epoch, the owner re-points its run scopes'
    /// parent links at the new epoch while each run keeps its own epoch. In the
    /// same sync as the epoch change the link never ends, so no run route
    /// drains. A re-point in a later sync, after the link ended and the routes
    /// drained, makes the link `linked` again for new binds.
    #[test]
    fn a_child_repointed_in_the_same_sync_stays_linked_and_a_later_repoint_relinks_it() {
        let mut table = table();
        sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            1,
            vec![head("h", 3), child_of("run", PREFRONTAL, "h", 3)],
        );

        // Same sync: the head moves to epoch 4 and the child follows it.
        let applied = sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            2,
            vec![head("h", 4), child_of("run", PREFRONTAL, "h", 4)],
        );
        assert_eq!(live_epoch(&table, PREFRONTAL, "run"), Some(1));
        assert_eq!(
            parent_state(&table, PREFRONTAL, "run"),
            Some(ParentState::Linked)
        );
        assert_eq!(tag_change(&applied, "run").drain, ScopeDrain::Nothing);

        // The head moves to epoch 5 without a re-point: the link ends.
        let applied = sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            3,
            vec![head("h", 5), child_of("run", PREFRONTAL, "h", 4)],
        );
        assert_eq!(
            parent_state(&table, PREFRONTAL, "run"),
            Some(ParentState::Ended)
        );
        assert_eq!(
            tag_change(&applied, "run").drain,
            ScopeDrain::All(RouteCloseReason::ScopeParentEnded)
        );

        // A later re-point links the child again and drains nothing more.
        let applied = sync(
            &mut table,
            PREFRONTAL,
            conn(1),
            4,
            vec![head("h", 5), child_of("run", PREFRONTAL, "h", 5)],
        );
        assert_eq!(live_epoch(&table, PREFRONTAL, "run"), Some(1));
        assert_eq!(
            parent_state(&table, PREFRONTAL, "run"),
            Some(ParentState::Linked)
        );
        assert_eq!(tag_change(&applied, "run").drain, ScopeDrain::Nothing);
        assert_eq!(
            admitted_stamp(&table, "run", 1).parent_state,
            Some(ParentState::Linked)
        );
    }

    // ---- describe -----------------------------------------------------------

    /// The answers a reader holding a binding to one session tells apart: live
    /// at an epoch it compares with its own, ended, not live after the owner
    /// synced (gone), and not live before the owner synced (wait). Whether the
    /// owner is in the supervisor's roster, which separates "wait" from "will
    /// never sync", is added by the control handler and tested there.
    #[test]
    fn describe_separates_the_reader_cases() {
        let mut table = table();
        // Owner has not synced: not live, and owner_synced false.
        let description = describe(&table, PREFRONTAL, "s");
        assert_eq!(description.status, ScopeStatus::NotLive);
        assert!(!description.owner_synced);

        sync(&mut table, PREFRONTAL, conn(1), 1, vec![head("s", 5)]);
        // Live at epoch 5. A reader holding epoch 5 uses it; one holding any
        // other epoch learns its session was replaced.
        let description = describe(&table, PREFRONTAL, "s");
        assert_eq!(description.status, ScopeStatus::Live);
        assert_eq!(description.scope_epoch, Some(5));
        assert!(description.owner_synced);
        let stamp = description.stamp.unwrap();
        assert_eq!((stamp.scope_epoch, stamp.kind), (5, ScopeKind::Head));

        // Removed by a sync: ended, with the epoch that ended.
        sync(&mut table, PREFRONTAL, conn(1), 2, Vec::new());
        let description = describe(&table, PREFRONTAL, "s");
        assert_eq!(description.status, ScopeStatus::Ended);
        assert_eq!(description.scope_epoch, Some(5));
        assert!(description.stamp.is_none());

        // Never synced by an owner that has synced: not live, owner_synced
        // true, which a reader treats as gone.
        let description = describe(&table, PREFRONTAL, "never");
        assert_eq!(description.status, ScopeStatus::NotLive);
        assert!(description.owner_synced);
    }

    // ---- bounds -------------------------------------------------------------

    #[test]
    fn the_live_scope_bound_refuses_the_whole_sync() {
        let mut table = table();
        sync(&mut table, BROCA, conn(1), 1, vec![head("keep", 1)]);
        let too_many: Vec<_> = (0..=MAX_LIVE_SCOPES_PER_OWNER)
            .map(|i| head(&format!("s{i}"), 1))
            .collect();
        let refusal = table
            .sync(BROCA, conn(1), any_current, 2, too_many)
            .unwrap_err();
        assert_eq!(refusal.code, error_codes::SCOPE_LIVE_LIMIT_EXCEEDED);
        assert_eq!(live_epoch(&table, BROCA, "keep"), Some(1));
        assert_eq!(describe(&table, BROCA, "s0").status, ScopeStatus::NotLive);

        // Control: exactly the bound is accepted.
        let at_bound = (0..MAX_LIVE_SCOPES_PER_OWNER)
            .map(|i| head(&format!("s{i}"), 1))
            .collect();
        sync(&mut table, BROCA, conn(1), 3, at_bound);
    }

    #[test]
    fn an_attribute_over_its_limit_refuses_the_whole_sync() {
        let mut table = table();
        sync(&mut table, PREFRONTAL, conn(1), 1, vec![head("keep", 1)]);
        let mut large = head("large", 1);
        large.attributes.agent_id = Some("a".repeat(257));
        let refusal = table
            .sync(PREFRONTAL, conn(1), any_current, 2, vec![large])
            .unwrap_err();
        assert_eq!(refusal.code, INVALID_CONTROL_BODY);
        assert_eq!(live_epoch(&table, PREFRONTAL, "keep"), Some(1));

        // Control: attributes that fit are accepted.
        let mut fits = head("fits", 1);
        fits.attributes.agent_id = Some("a".repeat(256));
        sync(&mut table, PREFRONTAL, conn(1), 3, vec![fits]);
    }

    #[test]
    fn the_tombstone_bound_evicts_the_oldest_and_never_refuses() {
        let mut table = table();
        let count = MAX_SCOPE_TOMBSTONES_PER_OWNER + 5;
        let all = (0..count).map(|i| head(&format!("s{i}"), 1)).collect();
        sync(&mut table, BROCA, conn(1), 1, all);
        let applied = sync(&mut table, BROCA, conn(1), 2, Vec::new());
        assert_eq!(applied.ended.len(), count, "every removal applies");
        assert_eq!(
            table.owners[BROCA].tombstones.len(),
            MAX_SCOPE_TOMBSTONES_PER_OWNER
        );
        // The tombstones of the five oldest removals were evicted: those scopes
        // now read not_live (after the owner's sync a reader treats that as
        // gone), while the retained ones read ended.
        assert_eq!(describe(&table, BROCA, "s0").status, ScopeStatus::NotLive);
        assert_eq!(describe(&table, BROCA, "s5").status, ScopeStatus::Ended);
        assert_eq!(
            describe(&table, BROCA, &format!("s{}", count - 1)).status,
            ScopeStatus::Ended
        );
    }

    #[test]
    fn a_duplicate_or_empty_ref_refuses_the_whole_sync() {
        let mut table = table();
        for scopes in [vec![head("a", 1), head("a", 2)], vec![head("", 1)]] {
            let refusal = table
                .sync(PREFRONTAL, conn(1), any_current, 1, scopes)
                .unwrap_err();
            assert_eq!(refusal.code, INVALID_CONTROL_BODY);
        }
        assert!(!describe(&table, PREFRONTAL, "a").owner_synced);
    }
}
