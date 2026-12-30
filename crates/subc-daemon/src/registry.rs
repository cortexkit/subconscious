use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    error::Error,
    fmt,
    sync::{Arc, Mutex, MutexGuard},
};

use subc_protocol::manifest::{
    CapabilityDeclarations, ExecutionMode, ManagementOperationKind, ModuleManifest, ProviderRole,
};
use tokio::sync::watch;
use tracing::info;

#[cfg(test)]
#[path = "registry_admission_tests.rs"]
mod admission_cache_tests;

/// Per-connection identity assigned by [`crate::Router`] while serving a socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(u64);

impl ConnectionId {
    /// Synthetic connection id used by unit tests. Router-issued connection ids
    /// start at 1, so this 0 value never collides with a real socket owner.
    #[cfg(test)]
    pub const LOCAL: Self = Self(0);

    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

/// Lifecycle state for a module's channel allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelState {
    Active,
    Closed,
}

/// Why a module registration stopped belonging to its connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegistrationEndReason {
    ConnectionClosed,
    ExplicitGoodbye,
    Replaced,
    SupervisorStop,
    SupervisorRestart,
    RegistrationFailed,
}

impl RegistrationEndReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::ConnectionClosed => "connection_closed",
            Self::ExplicitGoodbye => "explicit_goodbye",
            Self::Replaced => "replaced",
            Self::SupervisorStop => "supervisor_stop",
            Self::SupervisorRestart => "supervisor_restart",
            Self::RegistrationFailed => "registration_failed",
        }
    }
}

/// Registry record for one active module registration.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleRegistration {
    pub manifest: ModuleManifest,
    pub ready: bool,
    pub negotiated_ver: u8,
    pub state: ChannelState,
    pub connection_id: ConnectionId,
    pub control_ops: Vec<String>,
}

#[derive(Debug)]
struct RegisteredModule {
    registration: ModuleRegistration,
    operation_kinds: CatalogOperationKinds,
    readiness_changed_at: Option<tokio::time::Instant>,
    approver_take_over_answered: bool,
    approver_reset_asked: bool,
    /// The `computer` of the last take-over, if it was refused because the approval list
    /// belongs to another one.
    approver_refused_computer: Option<String>,
    approver_reset_written: bool,
}

impl RegisteredModule {
    fn new(registration: ModuleRegistration) -> Self {
        Self {
            operation_kinds: CatalogOperationKinds::from_roles(&registration.manifest.provides),
            registration,
            readiness_changed_at: None,
            approver_take_over_answered: false,
            approver_reset_asked: false,
            approver_refused_computer: None,
            approver_reset_written: false,
        }
    }
}

impl std::ops::Deref for RegisteredModule {
    type Target = ModuleRegistration;

    fn deref(&self) -> &Self::Target {
        &self.registration
    }
}

#[derive(Debug, Default)]
struct CatalogOperationKinds {
    // Keep removed names: a caller may still have the older catalog cached.
    tools: HashMap<String, Option<ExecutionMode>>,
    management: HashMap<String, Option<ManagementOperationKind>>,
}

impl CatalogOperationKinds {
    fn from_roles(roles: &[ProviderRole]) -> Self {
        fn record<K: PartialEq>(kinds: &mut HashMap<String, Option<K>>, name: &str, kind: K) {
            // Conflicting declarations leave the name without a single kind.
            kinds
                .entry(name.to_owned())
                .and_modify(|previous| {
                    if previous.as_ref() != Some(&kind) {
                        *previous = None;
                    }
                })
                .or_insert(Some(kind));
        }

        let mut kinds = Self::default();
        for role in roles {
            match role {
                ProviderRole::ToolProvider { tools, .. } => {
                    for tool in tools {
                        record(&mut kinds.tools, &tool.name, tool.execution_mode);
                    }
                }
                ProviderRole::ManagementSurface { operations, .. } => {
                    for op in operations {
                        record(&mut kinds.management, &op.name, op.kind.clone());
                    }
                }
                _ => {}
            }
        }
        kinds
    }

    fn record_update(&mut self, roles: &[ProviderRole]) -> Result<(), RegistryError> {
        fn check<K: PartialEq>(
            known: &HashMap<String, Option<K>>,
            proposed: &HashMap<String, Option<K>>,
        ) -> Result<(), RegistryError> {
            for (name, kind) in proposed {
                if kind.is_none() || known.get(name).is_some_and(|previous| previous != kind) {
                    return Err(RegistryError::OperationKindChanged { name: name.clone() });
                }
            }
            Ok(())
        }

        let proposed = Self::from_roles(roles);
        check(&self.tools, &proposed.tools)?;
        check(&self.management, &proposed.management)?;
        self.tools.extend(proposed.tools);
        self.management.extend(proposed.management);
        Ok(())
    }
}

pub(crate) struct ConfigReviewRegistration {
    pub(crate) module_id: String,
    pub(crate) connection_id: ConnectionId,
    pub(crate) negotiated_ver: u8,
}

/// Only the role identities used by route target selection, not their schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AdmissionRole {
    ToolProvider,
    ManagementSurface,
    InternalService(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RouteRegistration {
    pub(crate) module_id: String,
    pub(crate) capabilities: Option<CapabilityDeclarations>,
    pub(crate) roles: Vec<AdmissionRole>,
    pub(crate) ready: bool,
    pub(crate) readiness_changed_at: Option<tokio::time::Instant>,
    pub(crate) state: ChannelState,
    pub(crate) connection_id: ConnectionId,
}

impl From<&ModuleRegistration> for RouteRegistration {
    fn from(registration: &ModuleRegistration) -> Self {
        Self {
            module_id: registration.manifest.module_id.clone(),
            capabilities: registration.manifest.capabilities.clone(),
            roles: registration
                .manifest
                .provides
                .iter()
                .filter_map(|role| match role {
                    ProviderRole::ToolProvider { .. } => Some(AdmissionRole::ToolProvider),
                    ProviderRole::ManagementSurface { .. } => {
                        Some(AdmissionRole::ManagementSurface)
                    }
                    ProviderRole::InternalService { service_id, .. } => {
                        Some(AdmissionRole::InternalService(service_id.clone()))
                    }
                    _ => None,
                })
                .collect(),
            ready: registration.ready,
            readiness_changed_at: None,
            state: registration.state,
            connection_id: registration.connection_id,
        }
    }
}

/// Immutable admission facts from one registry lock. Capability verdicts and
/// forwarding availability are deliberately checked live, outside this view.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RouteAdmissionSnapshot {
    pub(crate) modules: Vec<Arc<RouteRegistration>>,
    pub(crate) unpublished: HashSet<ConnectionId>,
    pub(crate) connections: HashMap<ConnectionId, Arc<RouteRegistration>>,
}

impl std::ops::Deref for RouteAdmissionSnapshot {
    type Target = [Arc<RouteRegistration>];

    fn deref(&self) -> &Self::Target {
        &self.modules
    }
}

/// Which registration a lookup or a lifecycle wait is about.
///
/// A module id alone stops naming one process once a blue/green swap runs two
/// processes under the same id: the incumbent in the active slot, the
/// replacement in the candidate slot, and, after cutover, the old incumbent
/// demoted until its connection goes away. A wait keyed on the bare id would
/// confuse them (a successful swap never empties the id's active slot, and a
/// candidate's "has it registered yet" would be answered by the incumbent).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationSlot<'a> {
    /// The routable registration for this module id. This is what every plain
    /// start, stop and restart path means by "the module is registered".
    Active(&'a str),
    /// A swap candidate registered under this module id and not yet promoted.
    Candidate(&'a str),
    /// Whatever registration this module connection holds, in any slot.
    Connection(ConnectionId),
}

/// The result of promoting a module's candidate registration to active.
#[derive(Debug, Clone, PartialEq)]
pub struct RegistryCutover {
    /// The registration that is now active (the former candidate).
    pub promoted: ModuleRegistration,
    /// The former active registration, now demoted. `None` when the incumbent
    /// had already gone away before the promotion.
    pub superseded: Option<ModuleRegistration>,
}

/// Control-plane registry for module manifests and supervision ownership.
///
/// Duplicate active `module_id`s are rejected rather than replaced. Rejection is
/// the safer v1 behavior because replacing a still-connected module could hijack
/// in-flight routes. Stale registrations are removed by connection cleanup; a
/// reconnect after the old connection drops can then register the same id again.
///
/// A blue/green swap is the one sanctioned way two processes hold the same id.
/// The replacement registers into a separate candidate slot, which every by-id
/// lookup ignores, so it stays unroutable until [`Registry::promote_candidate`]
/// swaps it in. The old incumbent is then kept as "superseded" until its
/// connection deregisters. Lookups keyed by connection id search all three
/// slots, because a connection must be able to update and remove its own
/// registration whichever slot it currently sits in.
#[derive(Debug, Default)]
pub struct Registry {
    inner: Mutex<RegistryInner>,
    #[cfg(test)]
    next_lock_attempt: Mutex<Option<std::sync::mpsc::Sender<bool>>>,
}

/// Registrations as of a held registry lock; see
/// [`Registry::with_registrations_locked`].
pub(crate) struct RegistrationView<'a>(&'a RegistryInner);

impl RegistrationView<'_> {
    /// The active registration for `module_id`.
    pub(crate) fn active(&self, module_id: &str) -> Option<&ModuleRegistration> {
        self.0
            .modules
            .get(module_id)
            .map(|entry| &entry.registration)
    }

    /// The registration `connection_id` holds, in whichever slot: active, swap
    /// candidate, or a superseded incumbent that is still draining.
    pub(crate) fn by_connection(&self, connection_id: ConnectionId) -> Option<&ModuleRegistration> {
        self.0
            .modules
            .values()
            .chain(self.0.candidates.values())
            .chain(self.0.superseded.iter())
            .find(|registration| registration.connection_id == connection_id)
            .map(|entry| &entry.registration)
    }
}

#[derive(Debug, Default)]
struct RegistryInner {
    installed_catalog: installed_catalog::InstalledCatalog,
    admission_cache: Option<Arc<RouteAdmissionSnapshot>>,
    /// Only subscribed module ids have a sender. Changes coalesce, and writers
    /// never wait for a supervisor to receive them.
    // The value counts accepted active registrations. Keep that evidence even
    // when register and disconnect coalesce before a supervisor receives them.
    module_changes: HashMap<String, watch::Sender<u64>>,
    modules: HashMap<String, RegisteredModule>,
    /// Swap candidates by module id: registered, never routable, never listed.
    candidates: HashMap<String, RegisteredModule>,
    /// Former incumbents demoted by a promotion, kept only so their own
    /// connection can still find and remove them. Never routable, never listed.
    superseded: Vec<RegisteredModule>,
    /// Connections whose HELLO passed the launch-nonce check required for a
    /// reserved module or swap candidate. Kept outside ModuleRegistration so
    /// adding this catalog fact does not break callers that construct the public
    /// registration struct.
    nonce_verified: HashSet<ConnectionId>,
    /// The active connection that displaced each superseded registration.
    superseded_by: HashMap<ConnectionId, ConnectionId>,
    /// Connections whose registration is reserved but not yet published.
    ///
    /// A HELLO registers in the registry before the daemon installs the
    /// module's forwarding endpoint, and until that endpoint exists a
    /// `route.open` to the module cannot be relayed. A registration in this set
    /// already holds its module id (a duplicate HELLO is refused) and is found
    /// by every lookup except two: [`Registry::list_modules`], which feeds
    /// `catalog.list`, and [`Registry::published_registration`], which the swap
    /// supervisor reads to decide that a candidate has registered. Adding a
    /// registration to this set does not bump the catalog generation;
    /// [`Registry::publish_registration`] removes it and bumps the generation
    /// in the same critical section, so a catalog reader sees the module and
    /// the new generation together.
    unpublished: HashSet<ConnectionId>,
    generation: u64,
    catalog_generation: u64,
    catalog_changes: Option<watch::Sender<u64>>,
}

impl Registry {
    /// Capture the current catalog generation and subscribe atomically. Writers
    /// replace one value; they never wait for discovery clients to receive it.
    pub(crate) fn subscribe_catalog_changes(&self) -> Result<watch::Receiver<u64>, RegistryError> {
        let mut inner = self.lock_inner()?;
        let generation = inner.catalog_generation;
        Ok(inner
            .catalog_changes
            .get_or_insert_with(|| watch::channel(generation).0)
            .subscribe())
    }

    /// Notify discovery after an approved declaration-set change or a change to
    /// the spawn's first-party mark (whether it may receive automatic grants).
    /// The authority owner calls this only after publishing the new state; it
    /// must not hold a spawn or forwarding lock while taking the registry lock.
    pub fn catalog_authority_changed(&self) -> Result<(), RegistryError> {
        self.lock_inner()?.bump_generation();
        Ok(())
    }

    /// Subscribe before reading a registration so a change between the read
    /// and the supervisor's wait remains pending on this receiver.
    pub(crate) fn subscribe_module_changes(
        &self,
        module_id: &str,
    ) -> Result<watch::Receiver<u64>, RegistryError> {
        let mut inner = self.lock_inner()?;
        // Retired supervisors must not leave an ever-growing set of ids.
        inner
            .module_changes
            .retain(|_, sender| sender.receiver_count() > 0);
        Ok(inner
            .module_changes
            .entry(module_id.to_string())
            .or_insert_with(|| watch::channel(0).0)
            .subscribe())
    }

    /// Register a module manifest with the module's effective granted control op set.
    ///
    /// The registration is published at once: it is listed by
    /// [`Self::list_modules`] and bumps the catalog generation. The HELLO path
    /// uses [`Self::register_unpublished_with_control_ops`] instead, because it
    /// still has to install the module's forwarding endpoint.
    pub fn register_with_control_ops(
        &self,
        manifest: ModuleManifest,
        negotiated_ver: u8,
        connection_id: ConnectionId,
        control_ops: Vec<String>,
    ) -> Result<ModuleRegistration, RegistryError> {
        self.register_active(
            manifest,
            negotiated_ver,
            connection_id,
            control_ops,
            true,
            false,
        )
    }

    /// Register a module manifest without listing it yet.
    ///
    /// The registration holds its module id and is visible to every lookup
    /// except [`Self::list_modules`] (and so `catalog.list`) and
    /// [`Self::published_registration`]. The catalog generation does not move.
    /// Call [`Self::publish_registration`] once the module can actually be
    /// routed to; if that never becomes possible, deregistering the connection
    /// removes the entry without the catalog ever having listed it.
    pub fn register_unpublished_with_control_ops(
        &self,
        manifest: ModuleManifest,
        negotiated_ver: u8,
        connection_id: ConnectionId,
        control_ops: Vec<String>,
    ) -> Result<ModuleRegistration, RegistryError> {
        self.register_active(
            manifest,
            negotiated_ver,
            connection_id,
            control_ops,
            false,
            false,
        )
    }

    /// Register a module after its HELLO is accepted, without listing it before forwarding is installed.
    pub(crate) fn register_unpublished_verified_with_control_ops(
        &self,
        manifest: ModuleManifest,
        negotiated_ver: u8,
        connection_id: ConnectionId,
        control_ops: Vec<String>,
        nonce_verified: bool,
    ) -> Result<ModuleRegistration, RegistryError> {
        self.register_active(
            manifest,
            negotiated_ver,
            connection_id,
            control_ops,
            false,
            nonce_verified,
        )
    }

    fn register_active(
        &self,
        manifest: ModuleManifest,
        negotiated_ver: u8,
        connection_id: ConnectionId,
        control_ops: Vec<String>,
        publish: bool,
        nonce_verified: bool,
    ) -> Result<ModuleRegistration, RegistryError> {
        let module_id = manifest.module_id.clone();
        if let Err(reason) = module_id_path_hazard(&module_id) {
            return Err(RegistryError::PathHazardModuleId { module_id, reason });
        }
        let mut inner = self.lock_inner()?;
        if inner.modules.contains_key(&module_id) {
            return Err(RegistryError::DuplicateModuleId { module_id });
        }

        let ready = manifest.ready.unwrap_or(true);
        let registration = ModuleRegistration {
            manifest,
            ready,
            negotiated_ver,
            state: ChannelState::Active,
            connection_id,
            control_ops,
        };

        inner
            .modules
            .insert(module_id, RegisteredModule::new(registration.clone()));
        inner.admission_cache = None;
        if nonce_verified {
            inner.nonce_verified.insert(connection_id);
        } else {
            inner.nonce_verified.remove(&connection_id);
        }
        if publish {
            inner.record_catalog_registration(&registration, true);
            inner.bump_generation();
        } else {
            inner.unpublished.insert(connection_id);
        }
        if let Some(sender) = inner.module_changes.get(&registration.manifest.module_id) {
            sender.send_modify(|accepted| *accepted = accepted.wrapping_add(1));
        }
        Ok(registration)
    }

    /// Register a swap candidate for `manifest.module_id` into the candidate slot.
    ///
    /// The candidate is invisible to [`Self::get_module`], [`Self::list_modules`]
    /// and every other by-id lookup until [`Self::promote_candidate`]. An active
    /// registration for the id is not required, because the incumbent may die
    /// while the swap is open; deciding whether a candidate may register at all
    /// belongs to the caller that admits it. A second candidate for the same id
    /// is refused.
    ///
    /// The candidate is published at once, meaning candidate-slot lookups
    /// through [`Self::published_registration`] return it immediately. The
    /// HELLO path uses
    /// [`Self::register_unpublished_candidate_with_control_ops`] instead.
    pub fn register_candidate_with_control_ops(
        &self,
        manifest: ModuleManifest,
        negotiated_ver: u8,
        connection_id: ConnectionId,
        control_ops: Vec<String>,
    ) -> Result<ModuleRegistration, RegistryError> {
        self.register_candidate(
            manifest,
            negotiated_ver,
            connection_id,
            control_ops,
            true,
            false,
        )
    }

    /// Register a swap candidate that [`Self::published_registration`] does not
    /// return until [`Self::publish_registration`] is called for its
    /// connection. The swap supervisor reads that lookup to decide the
    /// candidate has registered, and it promotes a ready candidate straight
    /// away; promoting one whose forwarding endpoint is not installed yet would
    /// fail the cutover.
    pub fn register_unpublished_candidate_with_control_ops(
        &self,
        manifest: ModuleManifest,
        negotiated_ver: u8,
        connection_id: ConnectionId,
        control_ops: Vec<String>,
    ) -> Result<ModuleRegistration, RegistryError> {
        self.register_candidate(
            manifest,
            negotiated_ver,
            connection_id,
            control_ops,
            false,
            false,
        )
    }

    /// Register a blue/green swap candidate after its required launch nonce has been verified.
    pub(crate) fn register_unpublished_verified_candidate_with_control_ops(
        &self,
        manifest: ModuleManifest,
        negotiated_ver: u8,
        connection_id: ConnectionId,
        control_ops: Vec<String>,
    ) -> Result<ModuleRegistration, RegistryError> {
        self.register_candidate(
            manifest,
            negotiated_ver,
            connection_id,
            control_ops,
            false,
            true,
        )
    }

    fn register_candidate(
        &self,
        manifest: ModuleManifest,
        negotiated_ver: u8,
        connection_id: ConnectionId,
        control_ops: Vec<String>,
        publish: bool,
        nonce_verified: bool,
    ) -> Result<ModuleRegistration, RegistryError> {
        let module_id = manifest.module_id.clone();
        if let Err(reason) = module_id_path_hazard(&module_id) {
            return Err(RegistryError::PathHazardModuleId { module_id, reason });
        }
        let mut inner = self.lock_inner()?;
        if inner.candidates.contains_key(&module_id) {
            return Err(RegistryError::DuplicateModuleId { module_id });
        }
        let ready = manifest.ready.unwrap_or(true);
        let registration = ModuleRegistration {
            manifest,
            ready,
            negotiated_ver,
            state: ChannelState::Active,
            connection_id,
            control_ops,
        };
        inner
            .candidates
            .insert(module_id, RegisteredModule::new(registration.clone()));
        if nonce_verified {
            inner.nonce_verified.insert(connection_id);
        } else {
            inner.nonce_verified.remove(&connection_id);
        }
        if !publish {
            inner.unpublished.insert(connection_id);
        }
        inner.notify_module_changed(&registration.manifest.module_id);
        Ok(registration)
    }

    /// Publish the registration `connection_id` holds, in whichever slot.
    ///
    /// For an active registration this is the moment `catalog.list` starts
    /// listing the module, and the catalog generation advances under the same
    /// lock, so no reader can see the new generation without the module or the
    /// module without the new generation. A candidate is not listed either way;
    /// publishing it only makes it visible to
    /// [`Self::published_registration`].
    ///
    /// Returns `false` when there is nothing to publish: the connection holds
    /// no registration any more, or it was already published.
    pub fn publish_registration(&self, connection_id: ConnectionId) -> Result<bool, RegistryError> {
        let mut inner = self.lock_inner()?;
        Ok(inner.publish_registration(connection_id))
    }

    /// Run `settle` with the registry lock held, reading registrations through
    /// the view it is given. A capability-fenced route.bind settles inside this
    /// so a concurrent manifest change lands wholly before or after it. The
    /// lock order is Registry -> ForwardingTable::inner: `settle` may take
    /// forwarding's lock, but must not re-enter the registry.
    pub(crate) fn with_registrations_locked<R>(
        &self,
        settle: impl FnOnce(&RegistrationView<'_>) -> R,
    ) -> Result<R, RegistryError> {
        let inner = self.lock_inner()?;
        Ok(settle(&RegistrationView(&inner)))
    }

    /// Install forwarding and publish without letting a registry reader observe
    /// the interval after HELLO_ACK is queued but before publication. The install
    /// callback may take forwarding's lock, but must not re-enter the registry:
    /// the lock order is Registry -> ForwardingTable::inner.
    ///
    /// Skip install if a disconnect removed the unpublished entry. Otherwise
    /// an install could queue a HELLO_ACK for a registration that cannot publish.
    /// An install error leaves the registration unpublished. The caller must
    /// roll it back after this method releases the registry lock. The outer
    /// result reports registry locking errors; the inner result reports install
    /// errors or whether the registration was published.
    pub(crate) fn publish_registration_after<E>(
        &self,
        connection_id: ConnectionId,
        install: impl FnOnce() -> Result<(), E>,
    ) -> Result<Result<bool, E>, RegistryError> {
        let mut inner = self.lock_inner()?;
        if !inner.unpublished.contains(&connection_id)
            || inner.find_by_connection(connection_id).is_none()
        {
            return Ok(Ok(false));
        }
        if let Err(err) = install() {
            return Ok(Err(err));
        }
        Ok(Ok(inner.publish_registration(connection_id)))
    }

    #[cfg(test)]
    pub(crate) fn hold_lock_for_test(&self, while_locked: impl FnOnce()) {
        let _hold = self.lock_inner().unwrap();
        while_locked();
    }

    #[cfg(test)]
    pub(crate) fn observe_next_lock_attempt(&self) -> std::sync::mpsc::Receiver<bool> {
        let (sender, receiver) = std::sync::mpsc::channel();
        *self.next_lock_attempt.lock().unwrap() = Some(sender);
        receiver
    }

    /// Move the candidate for `module_id` into the active slot and demote the
    /// previous active registration, in one registry critical section.
    ///
    /// Returns `Ok(None)` when there is no candidate to promote. Bumps the
    /// catalog generation, because the listed registration for the id changed.
    pub fn promote_candidate(
        &self,
        module_id: &str,
    ) -> Result<Option<RegistryCutover>, RegistryError> {
        let mut inner = self.lock_inner()?;
        let Some(promoted) = inner.candidates.remove(module_id) else {
            return Ok(None);
        };
        let promoted_registration = promoted.registration.clone();
        let superseded = inner.modules.insert(module_id.to_string(), promoted);
        let superseded_registration = superseded.as_ref().map(|entry| entry.registration.clone());
        if let Some(superseded) = superseded {
            let replaced_connection_id = superseded.connection_id.get();
            inner.superseded_by.insert(
                superseded.connection_id,
                promoted_registration.connection_id,
            );
            inner.superseded.push(superseded);
            info!(
                target: "subc.registry",
                module_id = %module_id,
                connection_id = promoted_registration.connection_id.get(),
                replaced = true,
                replaced_connection_id,
                "module registration promoted"
            );
        }
        inner.record_catalog_registration(&promoted_registration, true);
        inner.bump_generation();
        inner.notify_module_changed(module_id);
        Ok(Some(RegistryCutover {
            promoted: promoted_registration,
            superseded: superseded_registration,
        }))
    }

    /// The ACTIVE registration for `module_id`. Candidates and superseded
    /// incumbents are never returned: this is the lookup routing decisions use.
    pub fn get_module(&self, module_id: &str) -> Result<Option<ModuleRegistration>, RegistryError> {
        Ok(self
            .lock_inner()?
            .modules
            .get(module_id)
            .map(|entry| entry.registration.clone()))
    }

    /// Check the grant only on the active incarnation the caller inspected.
    /// `None` means it is gone or replaced, not that it denied the grant.
    pub(crate) fn grants_control_op(
        &self,
        module_id: &str,
        connection_id: ConnectionId,
        op: &str,
    ) -> Result<Option<bool>, RegistryError> {
        Ok(self
            .lock_inner()?
            .modules
            .get(module_id)
            .filter(|registration| registration.connection_id == connection_id)
            .map(|registration| registration.control_ops.iter().any(|granted| granted == op)))
    }

    pub(crate) fn approver_take_over_answered(
        &self,
        module: &str,
        connection: ConnectionId,
    ) -> bool {
        self.lock_inner().is_ok_and(|inner| {
            inner.modules.get(module).is_some_and(|registration| {
                registration.connection_id == connection && registration.approver_take_over_answered
            })
        })
    }

    pub(crate) fn note_approver_take_over(&self, module: &str, connection: ConnectionId) {
        if let Ok(mut inner) = self.lock_inner() {
            if let Some(registration) = inner
                .modules
                .get_mut(module)
                .filter(|registration| registration.connection_id == connection)
            {
                registration.approver_take_over_answered = true;
                registration.approver_refused_computer = None;
            }
        }
    }

    pub(crate) fn note_approver_computer_changed(
        &self,
        module: &str,
        connection: ConnectionId,
        computer: String,
    ) -> bool {
        let Ok(mut inner) = self.lock_inner() else {
            return false;
        };
        let Some(registration) = inner
            .modules
            .get_mut(module)
            .filter(|r| r.connection_id == connection)
        else {
            return false;
        };
        registration.approver_take_over_answered = false;
        registration.approver_refused_computer = Some(computer);
        !std::mem::replace(&mut registration.approver_reset_asked, true)
    }

    /// The last take-over was refused for another reason than a different computer.
    pub(crate) fn forget_approver_computer_changed(&self, module: &str, connection: ConnectionId) {
        if let Ok(mut inner) = self.lock_inner() {
            if let Some(registration) = inner
                .modules
                .get_mut(module)
                .filter(|r| r.connection_id == connection)
            {
                registration.approver_refused_computer = None;
            }
        }
    }

    /// The active registration whose last take-over was refused because the approval list
    /// belongs to another computer, and the `computer` that it named.
    pub(crate) fn approver_refused_computer(&self, module: &str) -> Option<(ConnectionId, String)> {
        let inner = self.lock_inner().ok()?;
        let registration = inner.modules.get(module)?;
        let computer = registration.approver_refused_computer.clone()?;
        Some((registration.connection_id, computer))
    }

    pub(crate) fn approver_registration_needs_restart(
        &self,
        module: &str,
        connection: ConnectionId,
    ) -> bool {
        self.lock_inner().is_ok_and(|inner| {
            inner
                .modules
                .get(module)
                .is_some_and(|r| r.connection_id == connection && r.approver_reset_written)
        })
    }

    pub(crate) fn note_approver_reset(&self, module: &str, connection: ConnectionId) {
        if let Ok(mut inner) = self.lock_inner() {
            if let Some(registration) = inner
                .modules
                .get_mut(module)
                .filter(|r| r.connection_id == connection)
            {
                registration.approver_take_over_answered = false;
                registration.approver_refused_computer = None;
                registration.approver_reset_written = true;
            }
        }
    }

    /// Unlike the published-only catalog view, admission sees staged active
    /// registrations too, exactly as `get_module` does. A target whose
    /// registration is accepted but not yet published in the catalog must
    /// answer `target_unavailable`, not `unknown_module`, on an ordinary open.
    pub(crate) fn route_admission_snapshot(
        &self,
    ) -> Result<Arc<RouteAdmissionSnapshot>, RegistryError> {
        let mut inner = self.lock_inner()?;
        if let Some(snapshot) = &inner.admission_cache {
            return Ok(snapshot.clone());
        }
        let mut modules = inner
            .modules
            .values()
            .map(|entry| {
                Arc::new(RouteRegistration {
                    readiness_changed_at: entry.readiness_changed_at,
                    ..RouteRegistration::from(&entry.registration)
                })
            })
            .collect::<Vec<_>>();
        modules.sort_by(|a, b| a.module_id.cmp(&b.module_id));
        let mut connections: HashMap<_, _> = modules
            .iter()
            .map(|registration| (registration.connection_id, registration.clone()))
            .collect();
        for registration in inner.candidates.values().chain(inner.superseded.iter()) {
            connections
                .entry(registration.connection_id)
                .or_insert_with(|| Arc::new(RouteRegistration::from(&registration.registration)));
        }
        let snapshot = Arc::new(RouteAdmissionSnapshot {
            modules,
            unpublished: inner.unpublished.clone(),
            connections,
        });
        inner.admission_cache = Some(snapshot.clone());
        Ok(snapshot)
    }

    pub(crate) fn route_registration_by_connection(
        &self,
        connection: ConnectionId,
    ) -> Result<Option<Arc<RouteRegistration>>, RegistryError> {
        Ok(self
            .route_admission_snapshot()?
            .connections
            .get(&connection)
            .cloned())
    }

    /// The swap candidate registered for `module_id`, if any.
    pub fn get_candidate(
        &self,
        module_id: &str,
    ) -> Result<Option<ModuleRegistration>, RegistryError> {
        Ok(self
            .lock_inner()?
            .candidates
            .get(module_id)
            .map(|entry| entry.registration.clone()))
    }

    /// The registration held in one specific slot. See [`RegistrationSlot`].
    pub fn registration(
        &self,
        slot: RegistrationSlot<'_>,
    ) -> Result<Option<ModuleRegistration>, RegistryError> {
        let inner = self.lock_inner()?;
        let registration = match slot {
            RegistrationSlot::Active(module_id) => inner.modules.get(module_id),
            RegistrationSlot::Candidate(module_id) => inner.candidates.get(module_id),
            RegistrationSlot::Connection(connection_id) => inner
                .find_by_connection(connection_id)
                .map(|(_, registration)| registration),
        };
        Ok(registration.map(|entry| entry.registration.clone()))
    }

    pub fn active_registration_count(&self) -> Result<usize, RegistryError> {
        Ok(self.lock_inner()?.modules.len())
    }

    /// The catalog generation and the active registrations `catalog.list`
    /// shows. Unpublished registrations (see
    /// [`Self::register_unpublished_with_control_ops`]) are left out.
    pub fn list_modules(&self) -> Result<(u64, Vec<ModuleRegistration>), RegistryError> {
        let inner = self.lock_inner()?;
        let mut modules = inner
            .modules
            .values()
            .filter(|registration| !inner.unpublished.contains(&registration.connection_id))
            .map(|entry| entry.registration.clone())
            .collect::<Vec<_>>();
        modules.sort_by(|left, right| left.manifest.module_id.cmp(&right.manifest.module_id));
        Ok((inner.generation, modules))
    }

    /// List published active registrations together with their HELLO nonce-verification status.
    /// Both values are captured under the registry lock so a concurrent swap or
    /// disconnect cannot separate a registration from its verification fact.
    pub fn list_modules_with_nonce_verification(
        &self,
    ) -> Result<(u64, Vec<(ModuleRegistration, bool)>), RegistryError> {
        let inner = self.lock_inner()?;
        let mut registrations = inner
            .modules
            .values()
            .filter(|registration| !inner.unpublished.contains(&registration.connection_id))
            .collect::<Vec<_>>();
        registrations.sort_by(|left, right| left.manifest.module_id.cmp(&right.manifest.module_id));
        let modules = registrations
            .into_iter()
            .map(|registration| {
                (
                    registration.registration.clone(),
                    inner.nonce_verified.contains(&registration.connection_id),
                )
            })
            .collect();
        Ok((inner.generation, modules))
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn published_nonce_registration(
        &self,
        module_id: &str,
    ) -> Result<Option<ModuleRegistration>, RegistryError> {
        let inner = self.lock_inner()?;
        Ok(inner
            .modules
            .get(module_id)
            .filter(|entry| {
                !inner.unpublished.contains(&entry.connection_id)
                    && inner.nonce_verified.contains(&entry.connection_id)
            })
            .map(|entry| entry.registration.clone()))
    }

    /// Every active registration, including unpublished ones.
    ///
    /// For the capability evaluator and the capability deny census, which
    /// count a module as soon as it has registered. Whether `catalog.list`
    /// shows the module yet does not change their verdicts.
    pub fn list_registered_modules(&self) -> Result<Vec<ModuleRegistration>, RegistryError> {
        let inner = self.lock_inner()?;
        let mut modules = inner
            .modules
            .values()
            .map(|entry| entry.registration.clone())
            .collect::<Vec<_>>();
        modules.sort_by(|left, right| left.manifest.module_id.cmp(&right.manifest.module_id));
        Ok(modules)
    }

    /// IDs from the active registration slots, including unpublished ones.
    pub(crate) fn registered_module_ids(&self) -> Result<BTreeSet<String>, RegistryError> {
        Ok(self.lock_inner()?.modules.keys().cloned().collect())
    }

    /// The connection of each active, published module that doesn't say that it
    /// is still starting.
    pub(crate) fn ready_connections(
        &self,
    ) -> Result<BTreeMap<String, ConnectionId>, RegistryError> {
        let inner = self.lock_inner()?;
        Ok(inner
            .modules
            .iter()
            .filter(|(_, entry)| {
                entry.ready
                    && entry.state == ChannelState::Active
                    && !inner.unpublished.contains(&entry.connection_id)
            })
            .map(|(module, entry)| (module.clone(), entry.connection_id))
            .collect())
    }

    /// Active config reviewers, even if their catalog entries are not published yet.
    pub(crate) fn config_review_registrations(
        &self,
    ) -> Result<Vec<ConfigReviewRegistration>, RegistryError> {
        let inner = self.lock_inner()?;
        let mut registrations: Vec<_> = inner
            .modules
            .iter()
            .filter(|(_, registration)| {
                registration
                    .control_ops
                    .iter()
                    .any(|op| op == "config.review")
            })
            .map(|(module_id, registration)| ConfigReviewRegistration {
                module_id: module_id.clone(),
                connection_id: registration.connection_id,
                negotiated_ver: registration.negotiated_ver,
            })
            .collect();
        registrations.sort_unstable_by(|left, right| left.module_id.cmp(&right.module_id));
        Ok(registrations)
    }

    /// Like [`Self::registration`], but a registration that is not published
    /// yet is reported as absent.
    pub fn published_registration(
        &self,
        slot: RegistrationSlot<'_>,
    ) -> Result<Option<ModuleRegistration>, RegistryError> {
        let inner = self.lock_inner()?;
        let registration = match slot {
            RegistrationSlot::Active(module_id) => inner.modules.get(module_id),
            RegistrationSlot::Candidate(module_id) => inner.candidates.get(module_id),
            RegistrationSlot::Connection(connection_id) => inner
                .find_by_connection(connection_id)
                .map(|(_, registration)| registration),
        };
        Ok(registration
            .filter(|registration| !inner.unpublished.contains(&registration.connection_id))
            .map(|entry| entry.registration.clone()))
    }

    pub fn generation(&self) -> Result<u64, RegistryError> {
        Ok(self.lock_inner()?.generation)
    }

    #[cfg(test)]
    pub(crate) fn set_module_state_for_test(
        &self,
        module_id: &str,
        state: ChannelState,
    ) -> Result<bool, RegistryError> {
        let mut inner = self.lock_inner()?;
        let Some(registration) = inner.modules.get_mut(module_id) else {
            return Ok(false);
        };
        registration.registration.state = state;
        inner.notify_module_changed(module_id);
        Ok(true)
    }

    /// The registration owned by `connection_id`, searching the active,
    /// candidate and superseded slots in that order.
    pub fn get_module_by_connection(
        &self,
        connection_id: ConnectionId,
    ) -> Result<Option<ModuleRegistration>, RegistryError> {
        Ok(self
            .lock_inner()?
            .find_by_connection(connection_id)
            .map(|(_, entry)| entry.registration.clone()))
    }

    pub(crate) fn module_id_for_connection(
        &self,
        connection_id: ConnectionId,
    ) -> Result<Option<String>, RegistryError> {
        Ok(self
            .lock_inner()?
            .find_by_connection(connection_id)
            .map(|(_, registration)| registration.manifest.module_id.clone()))
    }

    /// Replace only the validated role declarations owned by this connection.
    pub fn replace_role_declarations_for_connection(
        &self,
        connection_id: ConnectionId,
        role_declarations: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    ) -> Result<Option<ModuleRegistration>, RegistryError> {
        let mut inner = self.lock_inner()?;
        let Some((slot, _)) = inner.find_by_connection(connection_id) else {
            return Ok(None);
        };
        let registration = inner
            .registration_mut(slot, connection_id)
            .expect("registration discovered under the same registry lock must still exist");
        registration.registration.manifest.role_declarations = role_declarations;
        let updated = registration.registration.clone();
        if matches!(slot, SlotKind::Active) && !inner.unpublished.contains(&connection_id) {
            inner.record_catalog_registration(&updated, false);
            inner.bump_generation();
        }
        inner.notify_module_changed(&updated.manifest.module_id);
        Ok(Some(updated))
    }

    /// Replace the provider role list and, when supplied, the attested capability
    /// declaration for the module owned by `connection_id`.
    ///
    /// Searches every slot: a swap candidate declares itself ready through this
    /// call, and if only the active slot were searched its update would find
    /// nothing and the candidate would never become ready. Only a change to the
    /// active slot bumps the catalog generation, because only the active slot is
    /// listed, and only once that registration is published.
    pub fn replace_catalog_for_connection(
        &self,
        connection_id: ConnectionId,
        provides: Vec<ProviderRole>,
        capabilities: Option<CapabilityDeclarations>,
        ready: Option<bool>,
    ) -> Result<Option<ModuleRegistration>, RegistryError> {
        let mut inner = self.lock_inner()?;
        let Some((slot, _)) = inner.find_by_connection(connection_id) else {
            return Ok(None);
        };
        let registration = inner
            .registration_mut(slot, connection_id)
            .expect("registration discovered under the same registry lock must still exist");
        if let Some(capabilities) = capabilities.as_ref() {
            // Pending binds rely on this declaration while the target module's outbound queue is full.
            for (capability, error) in [
                (
                    subc_protocol::scope::SCOPE_FEDERATED_CAPABILITY,
                    RegistryError::FederatedCapabilityChanged,
                ),
                (
                    subc_protocol::scope::SCOPE_PERSONAL_CAPABILITY,
                    RegistryError::PersonalCapabilityChanged,
                ),
            ] {
                let declares = |caps: Option<&CapabilityDeclarations>| {
                    caps.is_some_and(|caps| caps.provides.iter().any(|cap| cap == capability))
                };
                if declares(registration.manifest.capabilities.as_ref())
                    != declares(Some(capabilities))
                {
                    return Err(error);
                }
            }
            // Pending binds also decide from this declaration whether to
            // carry `caller`, so routes bound before and after an update
            // could otherwise attest differently.
            let declares_caller = |caps: Option<&CapabilityDeclarations>| {
                caps.is_some_and(|caps| {
                    caps.provides
                        .iter()
                        .any(|cap| cap == subc_protocol::peer::CALLER_ATTESTATION_CAPABILITY)
                })
            };
            if declares_caller(registration.manifest.capabilities.as_ref())
                != declares_caller(Some(capabilities))
            {
                return Err(RegistryError::CallerAttestationCapabilityChanged);
            }
        }
        registration.operation_kinds.record_update(&provides)?;
        if ready.is_some_and(|ready| ready != registration.ready) {
            registration.readiness_changed_at = Some(tokio::time::Instant::now());
        }
        let registration = &mut registration.registration;
        registration.manifest.provides = provides;
        if let Some(capabilities) = capabilities {
            registration.manifest.capabilities = Some(capabilities);
        }
        if let Some(ready) = ready {
            registration.ready = ready;
            registration.manifest.ready = Some(ready);
        }
        let updated = registration.clone();
        if matches!(slot, SlotKind::Active) && !inner.unpublished.contains(&connection_id) {
            inner.record_catalog_registration(&updated, false);
            inner.bump_generation();
        }
        inner.notify_module_changed(&updated.manifest.module_id);
        Ok(Some(updated))
    }

    /// Deregister every module owned by a dropped connection, in any slot.
    pub fn deregister_connection(
        &self,
        connection_id: ConnectionId,
    ) -> Result<Vec<ModuleRegistration>, RegistryError> {
        self.deregister_connection_with_reason(
            connection_id,
            RegistrationEndReason::ConnectionClosed,
        )
    }

    pub(crate) fn deregister_connection_with_reason(
        &self,
        connection_id: ConnectionId,
        reason: RegistrationEndReason,
    ) -> Result<Vec<ModuleRegistration>, RegistryError> {
        let mut inner = self.lock_inner()?;
        // A registration that was never published was never listed, so
        // removing it leaves the catalog, and its generation, as they were.
        let was_published = !inner.unpublished.remove(&connection_id);
        let module_ids: Vec<String> = inner
            .modules
            .iter()
            .filter(|(_, registration)| registration.connection_id == connection_id)
            .map(|(module_id, _)| module_id.clone())
            .collect();

        let mut closed: Vec<ModuleRegistration> = module_ids
            .into_iter()
            .filter_map(|module_id| inner.close_module(&module_id, was_published))
            .collect();

        let candidate_ids: Vec<String> = inner
            .candidates
            .iter()
            .filter(|(_, registration)| registration.connection_id == connection_id)
            .map(|(module_id, _)| module_id.clone())
            .collect();
        for module_id in candidate_ids {
            if let Some(entry) = inner.candidates.remove(&module_id) {
                let mut registration = entry.registration;
                registration.state = ChannelState::Closed;
                closed.push(registration);
            }
        }

        let (removed, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut inner.superseded)
            .into_iter()
            .partition(|registration| registration.connection_id == connection_id);
        let superseded_connections: std::collections::HashSet<_> = removed
            .iter()
            .map(|registration| registration.connection_id)
            .collect();
        inner.superseded = kept;
        closed.extend(removed.into_iter().map(|entry| {
            let mut registration = entry.registration;
            registration.state = ChannelState::Closed;
            registration
        }));
        for registration in &closed {
            inner.nonce_verified.remove(&registration.connection_id);
            inner.notify_module_changed(&registration.manifest.module_id);
            let replaced = superseded_connections.contains(&registration.connection_id);
            let end_reason = if replaced {
                RegistrationEndReason::Replaced
            } else {
                reason
            };
            let replaced_by_connection_id = if replaced {
                inner
                    .superseded_by
                    .remove(&registration.connection_id)
                    .map(ConnectionId::get)
            } else {
                None
            };
            if let Some(replaced_by_connection_id) = replaced_by_connection_id {
                info!(
                    target: "subc.registry",
                    module_id = %registration.manifest.module_id,
                    connection_id = registration.connection_id.get(),
                    reason = %end_reason.as_str(),
                    replaced_by_connection_id,
                    "module registration ended"
                );
                continue;
            }
            info!(
                target: "subc.registry",
                module_id = %registration.manifest.module_id,
                connection_id = registration.connection_id.get(),
                reason = %end_reason.as_str(),
                "module registration ended"
            );
        }
        Ok(closed)
    }

    fn lock_inner(&self) -> Result<MutexGuard<'_, RegistryInner>, RegistryError> {
        #[cfg(test)]
        {
            let observer = self.next_lock_attempt.lock().unwrap().take();
            if let Some(observer) = observer {
                // Tell a held-publication test whether its reader acquired the
                // lock or must wait. This lets it release publication only after
                // the reader actually attempts the lookup, without a timer.
                match self.inner.try_lock() {
                    Ok(inner) => {
                        observer.send(true).unwrap();
                        return Ok(inner);
                    }
                    Err(std::sync::TryLockError::WouldBlock) => observer.send(false).unwrap(),
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        return Err(RegistryError::Poisoned);
                    }
                }
            }
        }
        self.inner.lock().map_err(|_| RegistryError::Poisoned)
    }
}

/// Which internal slot a connection-keyed lookup found its registration in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotKind {
    Active,
    Candidate,
    Superseded,
}

impl RegistryInner {
    fn publish_registration(&mut self, connection_id: ConnectionId) -> bool {
        if !self.unpublished.remove(&connection_id) {
            return false;
        }
        let Some((slot, registration)) = self.find_by_connection(connection_id) else {
            return false;
        };
        let module_id = registration.manifest.module_id.clone();
        if matches!(slot, SlotKind::Active) {
            let registration = registration.registration.clone();
            self.record_catalog_registration(&registration, true);
            self.bump_generation();
        }
        self.notify_module_changed(&module_id);
        true
    }

    fn notify_module_changed(&mut self, module_id: &str) {
        // Staging, candidate updates and disconnects can change admission facts
        // without advancing the published catalog generation.
        self.admission_cache = None;
        if let Some(sender) = self.module_changes.get(module_id) {
            sender.send_modify(|_| {});
        }
    }

    fn find_by_connection(
        &self,
        connection_id: ConnectionId,
    ) -> Option<(SlotKind, &RegisteredModule)> {
        let owned_by =
            |registration: &&RegisteredModule| registration.connection_id == connection_id;
        self.modules
            .values()
            .find(owned_by)
            .map(|registration| (SlotKind::Active, registration))
            .or_else(|| {
                self.candidates
                    .values()
                    .find(owned_by)
                    .map(|registration| (SlotKind::Candidate, registration))
            })
            .or_else(|| {
                self.superseded
                    .iter()
                    .find(owned_by)
                    .map(|registration| (SlotKind::Superseded, registration))
            })
    }

    fn registration_mut(
        &mut self,
        slot: SlotKind,
        connection_id: ConnectionId,
    ) -> Option<&mut RegisteredModule> {
        let owned_by =
            |registration: &&mut RegisteredModule| registration.connection_id == connection_id;
        match slot {
            SlotKind::Active => self.modules.values_mut().find(owned_by),
            SlotKind::Candidate => self.candidates.values_mut().find(owned_by),
            SlotKind::Superseded => self.superseded.iter_mut().find(owned_by),
        }
    }

    fn close_module(&mut self, module_id: &str, listed: bool) -> Option<ModuleRegistration> {
        let mut registration = self.modules.remove(module_id)?.registration;
        registration.state = ChannelState::Closed;
        if listed {
            self.bump_generation();
        }
        Some(registration)
    }

    fn bump_generation(&mut self) {
        self.admission_cache = None;
        self.generation = self.generation.wrapping_add(1);
        self.bump_catalog_generation();
    }

    fn bump_catalog_generation(&mut self) {
        self.catalog_generation = self.catalog_generation.wrapping_add(1);
        if let Some(sender) = &self.catalog_changes {
            sender.send_replace(self.catalog_generation);
        }
    }
}

mod installed_catalog;
pub(crate) use installed_catalog::{CatalogLifecycle, CatalogModule};

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegistryError {
    FederatedCapabilityChanged,
    PersonalCapabilityChanged,
    /// A `catalog.update` tried to add or drop `caller-attestation/v1`, which
    /// decides whether binds carry `caller` and so is fixed at HELLO.
    CallerAttestationCapabilityChanged,
    OperationKindChanged {
        name: String,
    },
    DuplicateModuleId {
        module_id: String,
    },
    /// The id is unusable as a single path component. Enforced at
    /// registration because the daemon MINTS A STORAGE DESCRIPTOR from the
    /// self-claimed id verbatim (`<data_home>/cortexkit/<module_id>/store.db`),
    /// so an id carrying separators or dot components is a path-traversal or
    /// store-collision primitive handed to whoever claims it (issue #32). The
    /// derivations deliberately do NOT sanitize instead: sanitizing here would
    /// silently re-path every deployed store and desynchronize the Rust and TS
    /// derivations, while refusal changes nothing for any id that ever worked.
    PathHazardModuleId {
        module_id: String,
        reason: String,
    },
    Poisoned,
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FederatedCapabilityChanged => write!(
                f,
                "scope-federated/v1 is fixed at HELLO; restart the module to change it"
            ),
            Self::PersonalCapabilityChanged => write!(
                f,
                "scope-personal/v1 is fixed at HELLO; restart the module to change it"
            ),
            Self::CallerAttestationCapabilityChanged => write!(
                f,
                "caller-attestation/v1 is fixed at HELLO; restart the module to change it"
            ),
            Self::OperationKindChanged { name } => write!(
                f,
                "operation {name:?} has a fixed read/mutate kind; restart the module (send a new HELLO) to change it"
            ),
            Self::DuplicateModuleId { module_id } => {
                write!(f, "module_id '{module_id}' is already registered")
            }
            Self::PathHazardModuleId { module_id, reason } => {
                write!(
                    f,
                    "module_id '{}' is not usable as a path component: {reason}",
                    module_id.escape_debug()
                )
            }
            Self::Poisoned => write!(f, "registry lock was poisoned"),
        }
    }
}

impl Error for RegistryError {}

/// Why `module_id` cannot serve as a single path component, or `Ok(())`.
///
/// This is a REFUSAL predicate, not a sanitizer: every currently-working fleet
/// id passes untouched, and anything refused here never worked meaningfully --
/// it either escaped `<data_home>/cortexkit/` (separators, dot components) or
/// aliased another module's store (`a/b` vs `a//b` collapsing on POSIX).
/// Colons are allowed: reserved-namespace children (`mcp:...`) register today
/// and a colon cannot traverse. Windows path legality is the store library's
/// concern, not an identity rule.
pub fn module_id_path_hazard(module_id: &str) -> Result<(), String> {
    subc_protocol::module_id::module_id_path_hazard(module_id)
}

#[cfg(test)]
mod change_notification_tests {
    use super::*;

    fn manifest() -> ModuleManifest {
        ModuleManifest::builder("watched", "1.0.0")
            .protocol_ver(1)
            .build()
    }

    fn changed(receiver: &mut watch::Receiver<u64>) {
        assert!(
            receiver.has_changed().unwrap(),
            "registry write must notify"
        );
        receiver.borrow_and_update();
    }

    #[test]
    fn every_registration_write_notifies_only_its_module() {
        let registry = Registry::default();
        let mut events = registry.subscribe_module_changes("watched").unwrap();
        let other = registry.subscribe_module_changes("other").unwrap();
        let active = ConnectionId::new(1);
        let candidate = ConnectionId::new(2);
        registry
            .register_with_control_ops(manifest(), 1, active, vec![])
            .unwrap();
        changed(&mut events);
        registry
            .set_module_state_for_test("watched", ChannelState::Active)
            .unwrap();
        changed(&mut events);
        registry
            .replace_catalog_for_connection(active, vec![], None, Some(true))
            .unwrap();
        changed(&mut events);
        registry
            .register_candidate_with_control_ops(manifest(), 1, candidate, vec![])
            .unwrap();
        changed(&mut events);
        registry
            .replace_catalog_for_connection(candidate, vec![], None, Some(true))
            .unwrap();
        changed(&mut events);
        registry.promote_candidate("watched").unwrap().unwrap();
        changed(&mut events);
        // Superseded connections can still update and deregister their slot.
        registry
            .replace_catalog_for_connection(active, vec![], None, Some(false))
            .unwrap();
        changed(&mut events);
        registry.deregister_connection(active).unwrap();
        changed(&mut events);
        registry.deregister_connection(candidate).unwrap();
        changed(&mut events);
        registry
            .register_candidate_with_control_ops(manifest(), 1, candidate, vec![])
            .unwrap();
        changed(&mut events);
        registry.deregister_connection(candidate).unwrap();
        changed(&mut events);
        assert!(
            !other.has_changed().unwrap(),
            "other module must stay parked"
        );
    }

    #[test]
    fn subscription_before_read_keeps_a_change_until_waited_on() {
        let registry = Registry::default();
        let mut events = registry.subscribe_module_changes("watched").unwrap();
        assert!(registry.get_module("watched").unwrap().is_none());
        registry
            .register_with_control_ops(manifest(), 1, ConnectionId::new(1), vec![])
            .unwrap();
        // Neither a later lookup nor a coalesced catalog update consumes it.
        registry.get_module("watched").unwrap().unwrap();
        registry
            .replace_catalog_for_connection(ConnectionId::new(1), vec![], None, Some(true))
            .unwrap();
        changed(&mut events);
        assert!(!events.has_changed().unwrap());
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;

    fn manifest() -> ModuleManifest {
        ModuleManifest::builder("m", "1.0.0")
            .protocol_ver(1)
            .build()
    }

    /// An unpublished registration holds its id and answers routing lookups,
    /// but `list_modules` leaves it out and the generation stays put until
    /// it is published; publishing lists it and bumps the generation once.
    #[test]
    fn unpublished_registration_is_unlisted_until_published() {
        let registry = Registry::default();
        let connection = ConnectionId::new(1);
        registry
            .register_unpublished_with_control_ops(manifest(), 1, connection, vec![])
            .unwrap();
        assert_eq!(registry.list_modules().unwrap(), (0, Vec::new()));
        assert!(registry.get_module("m").unwrap().is_some());
        assert_eq!(registry.list_registered_modules().unwrap().len(), 1);
        assert!(registry
            .published_registration(RegistrationSlot::Active("m"))
            .unwrap()
            .is_none());
        assert!(matches!(
            registry.register_with_control_ops(manifest(), 1, ConnectionId::new(2), vec![]),
            Err(RegistryError::DuplicateModuleId { .. })
        ));
        // A catalog update before publication does not move the generation.
        registry
            .replace_catalog_for_connection(connection, vec![], None, Some(true))
            .unwrap();
        assert_eq!(registry.generation().unwrap(), 0);

        assert!(registry.publish_registration(connection).unwrap());
        let (generation, listed) = registry.list_modules().unwrap();
        assert_eq!(generation, 1);
        assert_eq!(listed.len(), 1);
        assert!(!registry.publish_registration(connection).unwrap());
        assert_eq!(registry.generation().unwrap(), 1);
    }

    /// Removing a registration that was never published leaves no catalog
    /// trace: the generation does not move, and a later publish is a no-op.
    #[test]
    fn deregistering_an_unpublished_registration_leaves_the_generation() {
        let registry = Registry::default();
        let connection = ConnectionId::new(1);
        registry
            .register_unpublished_with_control_ops(manifest(), 1, connection, vec![])
            .unwrap();
        assert_eq!(registry.deregister_connection(connection).unwrap().len(), 1);
        assert_eq!(registry.list_modules().unwrap(), (0, Vec::new()));
        assert!(!registry.publish_registration(connection).unwrap());
        assert_eq!(registry.generation().unwrap(), 0);
    }

    /// An unpublished candidate holds the candidate slot but
    /// `published_registration` does not return it until it is published.
    /// Publishing a candidate does not bump the generation: candidates are
    /// never listed.
    #[test]
    fn unpublished_candidate_is_hidden_from_published_lookups() {
        let registry = Registry::default();
        let candidate = ConnectionId::new(2);
        registry
            .register_unpublished_candidate_with_control_ops(manifest(), 1, candidate, vec![])
            .unwrap();
        assert!(registry
            .registration(RegistrationSlot::Candidate("m"))
            .unwrap()
            .is_some());
        assert!(registry
            .published_registration(RegistrationSlot::Candidate("m"))
            .unwrap()
            .is_none());
        assert!(registry
            .published_registration(RegistrationSlot::Connection(candidate))
            .unwrap()
            .is_none());
        assert!(registry.publish_registration(candidate).unwrap());
        assert!(registry
            .published_registration(RegistrationSlot::Candidate("m"))
            .unwrap()
            .is_some());
        assert_eq!(registry.generation().unwrap(), 0);
    }
}

#[cfg(test)]
mod path_hazard_tests {
    use super::*;
    use crate::ConnectionId;
    use subc_protocol::manifest::ModuleManifest;

    fn manifest(module_id: &str) -> ModuleManifest {
        ModuleManifest::builder(module_id, "0.1.0")
            .protocol_ver(1)
            .build()
    }

    #[test]
    fn path_hazard_ids_are_refused_and_nothing_registers() {
        let registry = Registry::default();
        for (bad, reason_fragment) in [
            ("../escape", "path separator"),
            ("a/b", "path separator"),
            ("a\\b", "path separator"),
            ("..", "dot path component"),
            (".", "dot path component"),
            ("", "empty"),
            ("evil\u{0}id", "control character"),
        ] {
            let err = registry
                .register_with_control_ops(manifest(bad), 1, ConnectionId::new(7), Vec::new())
                .expect_err("path-hazard id must refuse");
            // Reason asserted so a predicate throwing the WRONG refusal fails.
            assert!(
                err.to_string().contains(reason_fragment),
                "id {bad:?}: expected {reason_fragment:?} in {err}"
            );
        }
        // THE EFFECT, not just the verdicts: no refusal left a registration
        // behind, and the generation never moved.
        assert_eq!(registry.active_registration_count().unwrap(), 0);
        assert_eq!(registry.generation().unwrap(), 0);
    }

    #[test]
    fn module_id_path_component_length_matches_shared_refusal_vectors() {
        let doc: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/golden/module_id_path_component_refusals.json"
        ))
        .expect("refusal fixture parses");

        for case in doc["vectors"].as_array().expect("vectors array") {
            let name = case["name"].as_str().expect("name");
            let module_id = case["module_id"]["unit"]
                .as_str()
                .expect("module_id unit")
                .repeat(
                    case["module_id"]["repeat"]
                        .as_u64()
                        .expect("module_id repeat") as usize,
                );
            assert_eq!(
                module_id.len(),
                case["utf8_bytes"].as_u64().expect("utf8 bytes") as usize
            );

            let expected = case["expect_reason"].as_str().map(str::to_owned);
            assert_eq!(
                module_id_path_hazard(&module_id).err(),
                expected,
                "shared refusal vector {name:?} diverged"
            );
        }
    }

    #[test]
    fn working_id_shapes_register_including_namespace_colons() {
        let registry = Registry::default();
        for (i, good) in ["magic-context", "mcp:everything", "v1.2-module"]
            .iter()
            .enumerate()
        {
            registry
                .register_with_control_ops(
                    manifest(good),
                    1,
                    ConnectionId::new(10 + i as u64),
                    Vec::new(),
                )
                .unwrap_or_else(|err| panic!("id {good:?} must register: {err}"));
        }
        assert_eq!(registry.active_registration_count().unwrap(), 3);
    }
}

#[cfg(test)]
mod swap_slot_tests {
    use super::*;

    fn manifest(module_id: &str, ready: Option<bool>) -> ModuleManifest {
        let mut manifest = ModuleManifest::builder(module_id, "0.1.0").build();
        manifest.ready = ready;
        manifest
    }

    const INCUMBENT: ConnectionId = ConnectionId(1);
    const CANDIDATE: ConnectionId = ConnectionId(2);

    fn registry_with_candidate() -> Registry {
        let registry = Registry::default();
        registry
            .register_with_control_ops(manifest("m", None), 1, INCUMBENT, Vec::new())
            .unwrap();
        registry
            .register_candidate_with_control_ops(
                manifest("m", Some(false)),
                1,
                CANDIDATE,
                Vec::new(),
            )
            .unwrap();
        registry
    }

    #[test]
    fn candidate_is_invisible_to_by_id_lookups_and_listing() {
        let registry = registry_with_candidate();
        let generation = registry.generation().unwrap();
        assert_eq!(
            registry.get_module("m").unwrap().unwrap().connection_id,
            INCUMBENT
        );
        let (listed_generation, listed) = registry.list_modules().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].connection_id, INCUMBENT);
        assert_eq!(listed_generation, generation);
        assert_eq!(registry.active_registration_count().unwrap(), 1);
        assert_eq!(
            registry.get_candidate("m").unwrap().unwrap().connection_id,
            CANDIDATE
        );
        assert_eq!(
            registry
                .register_candidate_with_control_ops(
                    manifest("m", None),
                    1,
                    ConnectionId(3),
                    Vec::new()
                )
                .unwrap_err(),
            RegistryError::DuplicateModuleId {
                module_id: "m".to_string()
            }
        );
    }

    #[test]
    fn promoted_candidate_keeps_its_verified_nonce_fact() {
        let registry = Registry::default();
        registry
            .register_unpublished_verified_candidate_with_control_ops(
                manifest("m", Some(true)),
                1,
                CANDIDATE,
                Vec::new(),
            )
            .unwrap();
        assert!(registry.publish_registration(CANDIDATE).unwrap());
        assert!(registry
            .list_modules_with_nonce_verification()
            .unwrap()
            .1
            .is_empty());

        registry.promote_candidate("m").unwrap().unwrap();
        let (_, modules) = registry.list_modules_with_nonce_verification().unwrap();
        assert_eq!(modules.len(), 1);
        assert!(modules[0].1);
    }

    /// Without the candidate slot in the connection-keyed search, this update
    /// returns `Ok(None)` and the candidate never becomes ready.
    #[test]
    fn candidate_catalog_update_reaches_the_candidate_registration() {
        let registry = registry_with_candidate();
        assert!(!registry.get_candidate("m").unwrap().unwrap().ready);

        let updated = registry
            .replace_catalog_for_connection(CANDIDATE, Vec::new(), None, Some(true))
            .unwrap()
            .expect("the candidate's own connection finds its registration");

        assert_eq!(updated.connection_id, CANDIDATE);
        assert!(registry.get_candidate("m").unwrap().unwrap().ready);
        assert_eq!(
            registry.get_module_by_connection(CANDIDATE).unwrap(),
            Some(updated)
        );
        assert_eq!(
            registry.get_module("m").unwrap().unwrap().connection_id,
            INCUMBENT,
            "a candidate's update must not touch the active registration"
        );
    }

    #[test]
    fn promotion_swaps_slots_and_each_connection_still_deregisters_its_own() {
        let registry = registry_with_candidate();
        let before = registry.generation().unwrap();
        let cutover = registry.promote_candidate("m").unwrap().unwrap();
        assert_eq!(cutover.promoted.connection_id, CANDIDATE);
        assert_eq!(cutover.superseded.unwrap().connection_id, INCUMBENT);
        assert_ne!(registry.generation().unwrap(), before);
        assert_eq!(registry.promote_candidate("m").unwrap(), None);

        assert_eq!(
            registry
                .registration(RegistrationSlot::Active("m"))
                .unwrap()
                .unwrap()
                .connection_id,
            CANDIDATE
        );
        assert!(registry
            .registration(RegistrationSlot::Candidate("m"))
            .unwrap()
            .is_none());
        assert!(registry
            .registration(RegistrationSlot::Connection(INCUMBENT))
            .unwrap()
            .is_some());

        let closed = registry.deregister_connection(INCUMBENT).unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].connection_id, INCUMBENT);
        assert_eq!(closed[0].state, ChannelState::Closed);
        assert!(registry
            .registration(RegistrationSlot::Connection(INCUMBENT))
            .unwrap()
            .is_none());
        assert_eq!(
            registry.get_module("m").unwrap().unwrap().connection_id,
            CANDIDATE
        );
    }

    #[test]
    fn a_dropped_candidate_deregisters_from_the_candidate_slot_only() {
        let registry = registry_with_candidate();
        let closed = registry.deregister_connection(CANDIDATE).unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].connection_id, CANDIDATE);
        assert!(registry.get_candidate("m").unwrap().is_none());
        assert_eq!(
            registry.get_module("m").unwrap().unwrap().connection_id,
            INCUMBENT
        );
    }
}
