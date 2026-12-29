//! Connection-bound delivery attempts; durable vectors remain in ConfigStore.

use std::collections::HashSet;
use subc_protocol::config::{ConfigAppliedRequest, ConfigGetReply, ConfigGetRequest};

use super::*;
use crate::config_gate::apply::Transition;
use crate::config_store::Tuple;

#[path = "rpc_delivery.rs"]
mod rpc_delivery;
use rpc_delivery::record_served_view;
#[path = "project_delivery.rs"]
mod projects;

pub(crate) const CONFIG_LIVE_ACK_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const CONFIG_WARMUP_SLACK: Duration = Duration::from_secs(10);
/// A module may declare its settings long after its start: a vault on a server
/// waits for a person to type its password. From then on it has at least this
/// long, because the health probe that must follow can be half a minute away.
pub(crate) const CONFIG_LATE_DECLARATION: Duration = Duration::from_secs(60);

/// What the module gave as its reasons, short enough for one line. The text is
/// the module's own, so it's marked as such.
fn refusal_text(request: &ConfigAppliedRequest) -> String {
    const LONGEST: usize = 200;
    let mut reasons: String = request
        .reasons
        .join("; ")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(LONGEST + 1)
        .collect();
    if reasons.chars().count() > LONGEST {
        reasons.pop();
        reasons.push('…');
    }
    match reasons.trim() {
        "" => "it refused them without a reason".into(),
        reasons => format!("it refused them, saying \"{reasons}\""),
    }
}

#[allow(clippy::too_many_arguments)]
fn allocate_spawn(
    delivery: &mut DeliveryState,
    module: &str,
    generation: u64,
    at: tokio::time::Instant,
    register: Duration,
    health: Duration,
    authority: Option<(
        std::sync::Arc<crate::spawn_authority::SpawnAuthorityRecord>,
        bool,
    )>,
    admitted_unstamped: bool,
    program: Option<super::admission::AdmittedProgram>,
) -> Result<DeliverySpawn> {
    #[cfg(test)]
    if delivery.failed_spawn_module.as_deref() == Some(module) {
        return Err(GateError::new(
            "delivery_spawn_exhausted",
            "delivery spawn identifiers exhausted",
        ));
    }
    delivery.next_spawn = delivery.next_spawn.checked_add(1).ok_or_else(|| {
        GateError::new(
            "delivery_spawn_exhausted",
            "delivery spawn identifiers exhausted",
        )
    })?;
    let (authority, stamped) =
        authority.map_or((None, false), |(record, stamped)| (Some(record), stamped));
    Ok(DeliverySpawn {
        id: delivery.next_spawn,
        module: module.into(),
        generation,
        deadline: at + register + health + CONFIG_WARMUP_SLACK,
        authority,
        stamped,
        admitted_unstamped,
        program,
    })
}

#[derive(Clone, Debug)]
struct Attempt {
    module: String,
    generation: u64,
    id: u64,
    transition: Transition,
    ready: bool,
    acknowledged: bool,
    delivered: bool,
    deadline: Option<tokio::time::Instant>,
    // Catch-up belongs to one promoted child, not to the durable generation.
    // A daemon restart drops it: every fresh launch receives the active vector.
    catchup: bool,
    write_deadline: Option<tokio::time::Instant>,
    policy_probe_requested: bool,
    /// The spawn this attempt was assigned to, when it carries an authority
    /// record. Its acknowledgement counts toward that spawn's first-party
    /// mark only, never another spawn's.
    spawn: Option<DeliverySpawn>,
    /// A catch-up assigned only so a fresh spawn acknowledges the active
    /// generation for its first-party mark. Its refusal or timeout leaves the
    /// spawn unmarked and starts no recovery.
    mark_only: bool,
    declaration_fallback: bool,
}

impl Attempt {
    fn window(&self) -> DeliveryWindow {
        DeliveryWindow {
            generation: self.generation,
            attempt: self.id,
            delivered: self.delivered,
            deadline: self.deadline,
        }
    }

    fn written(&mut self, written_at: tokio::time::Instant) -> Result<bool> {
        if self
            .write_deadline
            .is_some_and(|deadline| written_at >= deadline)
            || self.deadline.is_some_and(|deadline| written_at >= deadline)
        {
            return Err(GateError::new(
                "delivery_expired",
                "configuration delivery timed out",
            ));
        }
        let mut changed = !self.delivered;
        self.delivered = true;
        if !self.transition.requires_spawn() && self.deadline.is_none() {
            self.deadline = Some(written_at + CONFIG_LIVE_ACK_TIMEOUT);
            changed = true;
        }
        Ok(changed)
    }
}

#[derive(Clone, Debug)]
pub struct DeliverySpawn {
    id: u64,
    module: String,
    generation: u64,
    deadline: tokio::time::Instant,
    /// The launch's spawn authority record, when the supervisor launched it.
    authority: Option<std::sync::Arc<crate::spawn_authority::SpawnAuthorityRecord>>,
    /// The stamped store gated this module when the spawn was admitted.
    stamped: bool,
    /// True only when the loaded store was Unstamped at admission.
    admitted_unstamped: bool,
    /// The program the spawn was admitted under, when the stamped store
    /// gated its module. A placement or approval that supersedes it rules
    /// the spawn out of the mark.
    program: Option<super::admission::AdmittedProgram>,
}

/// A process that the service started. `program` is what it was admitted under
/// with Settings protection on.
#[cfg(all(test, feature = "test-support"))]
pub(super) fn spawn_for_test(
    state: &mut OwnerState,
    module: &str,
    record: std::sync::Arc<crate::spawn_authority::SpawnAuthorityRecord>,
    program: Option<super::admission::AdmittedProgram>,
) -> DeliverySpawn {
    let now = tokio::time::Instant::now();
    let long = Duration::from_secs(120);
    let stamped = program.is_some();
    let authority = Some((record, stamped));
    allocate_spawn(
        &mut state.delivery,
        module,
        0,
        now,
        long,
        long,
        authority,
        !stamped,
        program,
    )
    .unwrap()
}

/// Store facts checked before an adopted child's resume HELLO is published.
#[derive(Clone, Copy)]
pub(crate) struct ResumeAdmissionSnapshot((StoreState, u64, bool, u64));

/// How long a carried module's resume HELLO waits for the configuration
/// owner while another task holds it, and how often it tries again. The owner
/// is held only briefly (a settings poll, a publication), and refusing the
/// resume instead would restart a module the upgrade was meant to carry.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResumeOwnerWait {
    pub(crate) until: std::time::Instant,
    pub(crate) retry: Duration,
}

pub(crate) struct ResumeDeliveryCommit<'a> {
    state: std::sync::MutexGuard<'a, OwnerState>,
    snapshot: ResumeAdmissionSnapshot,
}

impl ResumeDeliveryCommit<'_> {
    pub(crate) fn commit(
        &mut self,
        module: &str,
        admission: &super::admission::SpawnAdmission,
        at: tokio::time::Instant,
        register: Duration,
        health: Duration,
        authority: std::sync::Arc<crate::spawn_authority::SpawnAuthorityRecord>,
    ) -> Result<DeliverySpawn> {
        if super::store_witness(&self.state.store) != self.snapshot.0 {
            return Err(GateError::new(
                "config_delivery_deferred",
                "configuration publication changed during resume",
            ));
        }
        let (store, _) = self.state.store.loaded_admission_state();
        let spawn = allocate_spawn(
            &mut self.state.delivery,
            module,
            admission.generation(),
            at,
            register,
            health,
            Some((authority, admission.gated() && store == StoreState::Stamped)),
            store == StoreState::Unstamped,
            admission.admitted_program(),
        )?;
        self.state.delivery.track_mark(&spawn);
        self.state
            .delivery
            .unregistered_children
            .insert((module.into(), true), spawn.clone());
        Ok(spawn)
    }
}

impl DeliverySpawn {
    pub(crate) fn module(&self) -> &str {
        &self.module
    }
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
    pub(crate) fn authority(
        &self,
    ) -> Option<&std::sync::Arc<crate::spawn_authority::SpawnAuthorityRecord>> {
        self.authority.as_ref()
    }
    pub(crate) fn stamped(&self) -> bool {
        self.stamped
    }
    pub(crate) fn admitted_unstamped(&self) -> bool {
        self.admitted_unstamped
    }
    pub(super) fn admitted_program(&self) -> Option<&super::admission::AdmittedProgram> {
        self.program.as_ref()
    }
    /// Attach a launch's authority record, as the supervisor's admission path
    /// does, to a spawn a test allocated directly.
    #[cfg(test)]
    pub(crate) fn with_authority_for_test(
        mut self,
        record: std::sync::Arc<crate::spawn_authority::SpawnAuthorityRecord>,
        stamped: bool,
    ) -> Self {
        self.authority = Some(record);
        self.stamped = stamped;
        self
    }
}

#[derive(Default)]
pub(super) struct DeliveryState {
    pub(super) fallback_applied: HashMap<ConnectionId, u64>,
    #[cfg(test)]
    failed_spawn_module: Option<String>,
    next_spawn: u64,
    next_attempt: u64,
    policy_epochs: HashMap<String, u64>,
    attempts: HashMap<ConnectionId, Attempt>,
    projects: HashMap<ConnectionId, BTreeMap<String, projects::ProjectSlot>>,
    served: HashMap<ConnectionId, (Option<u64>, Option<u64>)>,
    pub(super) unstamped_views: HashMap<ConnectionId, std::sync::Arc<ConfigView>>,
    /// The settings that each process was given first. What a module reads only
    /// at its start stays at these values while it runs. Kept while Settings
    /// protection goes on and off.
    first_views: HashMap<ConnectionId, std::sync::Arc<ConfigView>>,
    /// Connections whose latest `config.get` was refused before any view was
    /// delivered. Only an unstamped store has such records.
    pub(super) refused_gets: HashMap<ConnectionId, super::unstamped::RefusedGet>,
    pub(super) live_projects: super::unstamped_projects::LiveProjects,
    stamp_running: HashSet<ConnectionId>,
    initial_generation: u64,
    children: HashMap<ConnectionId, DeliverySpawn>,
    /// The processes that were running when Settings protection went off.
    /// Nothing is delivered to them any more, but the service still knows which
    /// program each of them runs, for the day when protection goes on again.
    earlier_children: HashMap<ConnectionId, DeliverySpawn>,
    healthy_children: HashSet<(ConnectionId, u64)>,
    readiness_observed: HashSet<(ConnectionId, u64)>,
    unregistered_children: HashMap<(String, bool), DeliverySpawn>,
    recoveries: Vec<(ConnectionId, String, AppliedDisposition)>,
    exited: HashMap<String, ExitedDelivery>,
    /// Why each module didn't take its settings the last time, for a person.
    failures: HashMap<String, String>,
    // Transport cleanup may precede the process-exit observation. Retain the
    // last active child's assigned generation, not an unattempted deferred one.
    last_target_attempt: HashMap<String, (u64, u64)>,
    /// Every tracked spawn that carries or may still earn
    /// the first-party mark. Unlike the rest of this state it survives
    /// `reset_for_authority_exit`, so a committed unstamp still finds the
    /// spawns whose marks must be lowered.
    mark_records: MarkRecords,
}

// A resume is tracked under the forwarding lock, before the authority record
// can receive its image proof. Use the admission decision from delivery itself.
#[derive(Clone)]
pub(super) enum MarkAdmission {
    Unstamped,
    Stamped(Option<std::sync::Arc<super::admission::AdmittedProgram>>),
}

/// The delivery records that no published view is made from, so changing them
/// publishes nothing. A field that such a view starts to read must leave this
/// struct; tests compare the published views at every release of the owner.
pub(super) struct DeliveryRecords<'a> {
    next_attempt: &'a mut u64,
    attempts: &'a mut HashMap<ConnectionId, Attempt>,
    projects: &'a mut HashMap<ConnectionId, BTreeMap<String, projects::ProjectSlot>>,
    healthy_children: &'a mut HashSet<(ConnectionId, u64)>,
    readiness_observed: &'a mut HashSet<(ConnectionId, u64)>,
    last_target_attempt: &'a mut HashMap<String, (u64, u64)>,
    /// Looked through at every release of the owner, whether it publishes or not.
    mark_records: &'a mut MarkRecords,
}

/// A receipt affects delivery and later takeover, not the published views.
pub(super) struct ReceiptRecords<'a> {
    pub(super) served: &'a mut HashMap<ConnectionId, (Option<u64>, Option<u64>)>,
    pub(super) first_views: &'a mut HashMap<ConnectionId, std::sync::Arc<ConfigView>>,
    pub(super) unstamped_views: &'a mut HashMap<ConnectionId, std::sync::Arc<ConfigView>>,
    pub(super) refused_gets: &'a mut HashMap<ConnectionId, super::unstamped::RefusedGet>,
}

type MarkRecords = Vec<(
    std::sync::Weak<crate::spawn_authority::SpawnAuthorityRecord>,
    MarkAdmission,
)>;

impl DeliveryRecords<'_> {
    fn allocate(
        &mut self,
        module: &str,
        generation: u64,
        transition: Transition,
    ) -> Result<Attempt> {
        allocate_attempt(self.next_attempt, module, generation, transition)
    }

    pub(super) fn track_mark(&mut self, spawn: &DeliverySpawn) {
        track_mark(self.mark_records, spawn);
    }
}

impl OwnerGuard<'_> {
    pub(super) fn delivery_records(&mut self) -> DeliveryRecords<'_> {
        self.owner_and_records().1
    }

    pub(super) fn receipt_records(&mut self) -> ReceiptRecords<'_> {
        let delivery = &mut self.state.delivery;
        ReceiptRecords {
            served: &mut delivery.served,
            first_views: &mut delivery.first_views,
            unstamped_views: &mut delivery.unstamped_views,
            refused_gets: &mut delivery.refused_gets,
        }
    }

    /// The owner's state to read, beside the records to change.
    pub(super) fn owner_and_records(&mut self) -> (OwnerView<'_>, DeliveryRecords<'_>) {
        let OwnerState {
            store,
            declarations,
            delivery,
            ..
        } = &mut *self.state;
        (
            OwnerView {
                store,
                declarations,
            },
            DeliveryRecords {
                next_attempt: &mut delivery.next_attempt,
                attempts: &mut delivery.attempts,
                projects: &mut delivery.projects,
                healthy_children: &mut delivery.healthy_children,
                readiness_observed: &mut delivery.readiness_observed,
                last_target_attempt: &mut delivery.last_target_attempt,
                mark_records: &mut delivery.mark_records,
            },
        )
    }
}

pub(super) struct OwnerView<'a> {
    store: &'a ConfigStore,
    declarations: &'a HashMap<ConnectionId, (String, std::sync::Arc<ConfigDeclareRequest>)>,
}

fn allocate_attempt(
    next_attempt: &mut u64,
    module: &str,
    generation: u64,
    transition: Transition,
) -> Result<Attempt> {
    *next_attempt = next_attempt.checked_add(1).ok_or_else(|| {
        GateError::new(
            "delivery_attempt_exhausted",
            "delivery attempt ids exhausted",
        )
    })?;
    Ok(Attempt {
        module: module.into(),
        generation,
        id: *next_attempt,
        transition,
        ready: transition == Transition::Live,
        acknowledged: false,
        delivered: false,
        deadline: None,
        catchup: false,
        write_deadline: None,
        policy_probe_requested: false,
        spawn: None,
        mark_only: false,
        declaration_fallback: false,
    })
}

/// Remember a spawn with an authority record admitted under either mark rule.
fn track_mark(records: &mut MarkRecords, spawn: &DeliverySpawn) {
    let Some(record) = spawn
        .authority
        .as_ref()
        .filter(|_| spawn.stamped || spawn.admitted_unstamped)
    else {
        return;
    };
    if !records
        .iter()
        .any(|(known, _)| std::ptr::eq(known.as_ptr(), std::sync::Arc::as_ptr(record)))
    {
        let admission = if spawn.admitted_unstamped {
            MarkAdmission::Unstamped
        } else {
            MarkAdmission::Stamped(spawn.program.clone().map(std::sync::Arc::new))
        };
        records.push((std::sync::Arc::downgrade(record), admission));
    }
}

impl DeliveryState {
    pub(super) fn reset_for_authority_exit(&mut self, generation: u64) {
        let mut earlier_children = std::mem::take(&mut self.earlier_children);
        earlier_children.extend(std::mem::take(&mut self.children));
        *self = Self {
            next_spawn: self.next_spawn,
            next_attempt: self.next_attempt,
            mark_records: std::mem::take(&mut self.mark_records),
            first_views: std::mem::take(&mut self.first_views),
            earlier_children,
            ..Self::new(generation)
        };
    }
    pub(super) fn track_mark(&mut self, spawn: &DeliverySpawn) {
        track_mark(&mut self.mark_records, spawn);
    }
    /// Whether `spawn` is the process that is made next in its slot, and no
    /// earlier exit of the module is waiting for its record.
    pub(super) fn is_next_spawn(&self, spawn: &DeliverySpawn, active: bool) -> bool {
        self.unregistered_children
            .get(&(spawn.module.clone(), active))
            .is_some_and(|current| current.id == spawn.id)
            && !self.exited.contains_key(&spawn.module)
    }
    pub(super) fn failures(&self) -> &HashMap<String, String> {
        &self.failures
    }
    fn note_failure(&mut self, module: &str, generation: u64, why: &str) {
        tracing::warn!(
            module_id = module,
            generation,
            reason = why,
            "the module didn't take its approved settings"
        );
        self.failures.insert(module.to_owned(), why.to_owned());
    }
    /// The program that the process on `connection` was started from.
    pub(super) fn program_of(
        &self,
        connection: ConnectionId,
    ) -> Option<&super::admission::AdmittedProgram> {
        self.children.get(&connection)?.admitted_program()
    }
    /// The SHA-256 of the program that the process on `connection` was proven
    /// to run, as release lists write it.
    pub(super) fn proven_program_of(&self, connection: ConnectionId) -> Option<String> {
        let record = self.child_on(connection)?.authority()?;
        Some(record.proven_program()?.hex_digest())
    }
    fn child_on(&self, connection: ConnectionId) -> Option<&DeliverySpawn> {
        self.children
            .get(&connection)
            .or_else(|| self.earlier_children.get(&connection))
    }
    /// Whether the process on `connection` is one of `module` and has answered a
    /// health check as a working one.
    pub(super) fn has_reported_ready(&self, connection: ConnectionId, module: &str) -> bool {
        self.child_on(connection)
            .filter(|spawn| spawn.module == module)
            .and_then(DeliverySpawn::authority)
            .is_some_and(|record| record.mark_facts().ready)
    }
    /// Whether the process on `connection` was launched from a release.
    pub(super) fn is_release(&self, connection: ConnectionId) -> bool {
        self.children
            .get(&connection)
            .and_then(DeliverySpawn::authority)
            .is_some_and(|record| record.launched_from_release())
    }
    #[cfg(all(test, feature = "test-support"))]
    pub(super) fn spawn_on(&self, connection: ConnectionId) -> Option<&DeliverySpawn> {
        self.children.get(&connection)
    }
    #[cfg(all(test, feature = "test-support"))]
    pub(super) fn run_for_test(&mut self, connection: ConnectionId, spawn: DeliverySpawn) {
        self.children.insert(connection, spawn);
    }
    pub(super) fn first_view(&self, connection: ConnectionId) -> Option<&ConfigView> {
        self.first_views.get(&connection).map(AsRef::as_ref)
    }
    /// Return live spawns with their original admission decisions.
    pub(super) fn mark_records(
        &mut self,
    ) -> Vec<(
        std::sync::Arc<crate::spawn_authority::SpawnAuthorityRecord>,
        MarkAdmission,
    )> {
        self.mark_records
            .retain(|(record, _)| record.upgrade().is_some_and(|record| record.alive()));
        self.mark_records
            .iter()
            .filter_map(|(record, program)| Some((record.upgrade()?, program.clone())))
            .collect()
    }
    /// Exchange the record of a process that was started without Settings
    /// protection for the one that a start under `admission` would have.
    pub(super) fn taken_over(
        &mut self,
        process: &super::take_over::RunningProcess,
        admission: &super::admission::SpawnAdmission,
        register: Duration,
        health: Duration,
    ) -> Result<DeliverySpawn> {
        let spawn = allocate_spawn(
            self,
            &process.module,
            admission.generation(),
            tokio::time::Instant::now(),
            register,
            health,
            Some((process.authority.clone(), true)),
            false,
            admission.admitted_program(),
        )?;
        self.mark_records
            .retain(|(known, _)| !std::ptr::eq(known.as_ptr(), &*process.authority));
        self.track_mark(&spawn);
        let before = self.children.insert(process.connection, spawn.clone());
        // The approved settings may be on their way to the process already.
        if let Some(attempt) = self.attempts.get_mut(&process.connection) {
            attempt.spawn = Some(spawn.clone());
        }
        if let Some((id, _)) = self
            .last_target_attempt
            .get_mut(&process.module)
            .filter(|(id, _)| before.is_some_and(|before| before.id == *id))
        {
            *id = spawn.id;
        }
        Ok(spawn)
    }
    pub(super) fn started_at_generation(&self) -> u64 {
        self.initial_generation
    }
    pub(super) fn policy_authorization(
        &self,
        module: &str,
        generation: u64,
        connection: ConnectionId,
    ) -> Option<(u64, tokio::time::Instant)> {
        let attempt = self.attempts.get(&connection)?;
        let deadline = attempt.deadline?;
        (attempt.module == module
            && attempt.generation == generation
            && attempt.delivered
            && attempt.acknowledged
            && tokio::time::Instant::now() < deadline)
            .then_some((attempt.id, deadline))
    }
    pub(super) fn fenced_modules(&self) -> impl Iterator<Item = String> + '_ {
        self.exited.keys().cloned()
    }
}

/// Captured before a health RPC; only the same child and installed policy may
/// consume its result. The fields are private so a completion cannot retarget it.
#[derive(Clone, Debug)]
pub struct DeliveryProbe {
    connection: ConnectionId,
    module: String,
    generation: u64,
    attempt: Option<u64>,
    policy_epoch: u64,
    route_readiness: bool,
}

impl DeliveryProbe {
    pub(crate) fn connection(&self) -> ConnectionId {
        self.connection
    }
    /// Whether settings were on their way to the module at the probe.
    pub(crate) fn has_attempt(&self) -> bool {
        self.attempt.is_some()
    }
    pub(crate) fn owns_failure(&self) -> bool {
        self.route_readiness
    }
}

#[derive(Clone)]
pub(crate) struct ExitedDelivery {
    pub module: String,
    spawn: u64,
    generation: u64,
    changed: tokio::sync::watch::Sender<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppliedDisposition {
    Ignored,
    WaitingForReadiness,
    Active,
    CatchupComplete,
    Failed {
        generation: u64,
        restore: Option<u64>,
        keep_running: bool,
    },
    CatchupFailed {
        active: u64,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct DeliveryWindow {
    pub generation: u64,
    pub attempt: u64,
    pub delivered: bool,
    pub deadline: Option<tokio::time::Instant>,
}

impl DeliveryState {
    pub(super) fn invalidate_policy(&mut self, module: &str, generation: u64) {
        for attempt in self
            .attempts
            .values_mut()
            .filter(|attempt| attempt.module == module && attempt.generation == generation)
        {
            attempt.ready = false;
            attempt.policy_probe_requested = false;
        }
    }
    pub(super) fn policy_installed(
        &mut self,
        module: &str,
        generation: u64,
        target: Option<ConnectionId>,
    ) -> Result<()> {
        // The generation may be unchanged after a restore and retry. Use a
        // separate epoch so a probe begun before this installation cannot count.
        let epoch = self.policy_epochs.entry(module.into()).or_default();
        *epoch = epoch.checked_add(1).ok_or_else(|| {
            GateError::new(
                "delivery_probe_exhausted",
                "policy readiness epochs exhausted",
            )
        })?;
        self.invalidate_policy(module, generation);
        let connections: HashSet<_> = self
            .children
            .iter()
            .filter(|(_, spawn)| spawn.module == module)
            .map(|(connection, _)| *connection)
            .chain(
                self.attempts
                    .iter()
                    .filter(|(_, attempt)| attempt.module == module)
                    .map(|(connection, _)| *connection),
            )
            .chain(target)
            .collect();
        self.readiness_observed.retain(|(connection, observed)| {
            *observed != generation || !connections.contains(connection)
        });
        self.healthy_children.retain(|(connection, observed)| {
            *observed != generation || !connections.contains(connection)
        });
        Ok(())
    }
    pub(super) fn declared(&mut self, connection: ConnectionId, module: &str, active: bool) {
        if let Some(spawn) = self.unregistered_children.remove(&(module.into(), active)) {
            self.children.insert(connection, spawn);
        }
    }
    pub(super) fn new(initial_generation: u64) -> Self {
        Self {
            initial_generation,
            ..Self::default()
        }
    }

    /// Forget `connection`'s delivery state. Returns whether it had any.
    pub(super) fn disconnected(&mut self, connection: ConnectionId) -> bool {
        let mut held = self.attempts.remove(&connection).is_some();
        held |= self.projects.remove(&connection).is_some();
        held |= self.fallback_applied.remove(&connection).is_some();
        held |= self.served.remove(&connection).is_some();
        held |= self.unstamped_views.remove(&connection).is_some();
        held |= self.first_views.remove(&connection).is_some();
        held |= self.refused_gets.remove(&connection).is_some();
        held |= self.live_projects.disconnected(connection);
        held |= self.stamp_running.remove(&connection);
        held |= self.children.remove(&connection).is_some();
        held |= self.earlier_children.remove(&connection).is_some();
        let observed = self.healthy_children.len() + self.readiness_observed.len();
        self.healthy_children
            .retain(|(child, _)| *child != connection);
        self.readiness_observed
            .retain(|(child, _)| *child != connection);
        held || self.healthy_children.len() + self.readiness_observed.len() != observed
    }

    pub(super) fn remember_stamp_connections(&mut self, connections: Vec<ConnectionId>) {
        self.stamp_running.extend(connections);
    }

    fn boundary_open(
        &self,
        connection: ConnectionId,
        generation: u64,
        transition: Transition,
    ) -> bool {
        if transition == Transition::DaemonRestart && generation > self.initial_generation {
            return false;
        }
        !transition.requires_spawn()
            || self
                .children
                .get(&connection)
                .is_some_and(|spawn| spawn.generation == generation)
    }

    fn allocate(
        &mut self,
        module: &str,
        generation: u64,
        transition: Transition,
    ) -> Result<Attempt> {
        allocate_attempt(&mut self.next_attempt, module, generation, transition)
    }
}

pub(super) fn visible_reply(
    state: &OwnerState,
    connection: ConnectionId,
    mut reply: ConfigGetReply,
    transition: Transition,
) -> Result<ConfigGetReply> {
    if reply.pending.as_ref().is_some_and(|view| {
        !state
            .delivery
            .boundary_open(connection, view.generation, transition)
    }) {
        reply.pending = None;
    }
    if reply.active.is_none() && reply.pending.is_none() {
        return Err(GateError::new(
            "config_gated",
            "generation waits for its required supervision or daemon boundary",
        ));
    }
    Ok(reply)
}

pub(super) fn bind_get(
    state: &mut OwnerGuard<'_>,
    connection: ConnectionId,
    module: &str,
    request: &ConfigGetRequest,
    reply: ConfigGetReply,
    transition: Transition,
) -> Result<ConfigGetReply> {
    let mut reply = visible_reply(state, connection, reply, transition)?;
    match (request.generation, request.attempt) {
        (None, None) => {}
        (Some(generation), Some(attempt))
            if state
                .delivery
                .attempts
                .get(&connection)
                .is_some_and(|bound| {
                    bound.module == module && bound.generation == generation && bound.id == attempt
                }) => {}
        _ => {
            return Err(GateError::new(
                "config_gated",
                "requested generation and attempt are not assigned to this connection",
            ))
        }
    }
    if reply.pending.is_none()
        && state
            .delivery
            .attempts
            .get(&connection)
            .is_some_and(|bound| {
                bound.catchup
                    && reply
                        .active
                        .as_ref()
                        .is_some_and(|view| view.generation == bound.generation)
            })
    {
        reply.pending = reply.active.clone();
        if let Some(view) = &mut reply.pending {
            view.status = ConfigStatus::Pending;
        }
    }
    if reply.pending.is_none() && request.generation.is_none() {
        let generation = reply.active.as_ref().map(|view| view.generation);
        if let Some(attempt) = generation
            .map(|generation| mark_acknowledgement(state, connection, module, generation))
            .transpose()?
            .flatten()
        {
            state
                .delivery_records()
                .attempts
                .insert(connection, attempt);
            reply.pending = reply.active.clone();
            if let Some(view) = &mut reply.pending {
                view.status = ConfigStatus::Pending;
            }
        }
    }
    if let Some(pending) = &mut reply.pending {
        let matches = state
            .delivery
            .attempts
            .get(&connection)
            .is_some_and(|bound| bound.module == module && bound.generation == pending.generation);
        if !matches {
            let mut attempt =
                state
                    .delivery_records()
                    .allocate(module, pending.generation, transition)?;
            if transition.requires_spawn() {
                attempt.ready = state
                    .delivery
                    .healthy_children
                    .contains(&(connection, pending.generation));
                attempt.deadline = state
                    .delivery
                    .children
                    .get(&connection)
                    .filter(|warmup| warmup.generation == pending.generation)
                    .map(|warmup| {
                        let declared = tokio::time::Instant::now();
                        warmup.deadline.max(declared + CONFIG_LATE_DECLARATION)
                    });
            }
            // The caller has checked the store.
            attempt.ready &= super::route_policy::ready_loaded(state, module, pending.generation);
            attempt.spawn = state.delivery.children.get(&connection).cloned();
            state
                .delivery_records()
                .attempts
                .insert(connection, attempt);
        }
        pending.attempt = state
            .delivery
            .attempts
            .get(&connection)
            .map(|bound| bound.id);
        let mark_only = state
            .delivery
            .attempts
            .get(&connection)
            .is_some_and(|bound| bound.mark_only);
        if state.active_declarations.get(module) == Some(&connection) && !mark_only {
            if let Some(spawn) = state.delivery.children.get(&connection) {
                let id = spawn.id;
                state
                    .delivery_records()
                    .last_target_attempt
                    .insert(module.into(), (id, pending.generation));
            }
        }
    } else {
        state.delivery_records().attempts.remove(&connection);
    }
    if request
        .generation
        .is_some_and(|id| reply.pending.as_ref().map(|view| view.generation) != Some(id))
    {
        return Err(GateError::new(
            "config_gated",
            "selected delivery has been superseded",
        ));
    }
    Ok(reply)
}

pub(super) fn bind_declaration_fallback(
    state: &mut OwnerGuard<'_>,
    connection: ConnectionId,
    module: &str,
    request: &ConfigGetRequest,
    mut reply: ConfigGetReply,
) -> Result<ConfigGetReply> {
    let active = reply.active.as_mut().ok_or_else(|| {
        GateError::new(
            "config_gated",
            "module has no approved active configuration",
        )
    })?;
    if request.generation.is_some() || request.attempt.is_some() {
        let assigned = state
            .delivery
            .attempts
            .get(&connection)
            .is_some_and(|attempt| {
                attempt.declaration_fallback
                    && attempt.module == module
                    && Some(attempt.generation) == request.generation
                    && Some(attempt.id) == request.attempt
                    && attempt.generation == active.generation
            });
        if !assigned {
            return Err(GateError::new(
                "config_gated",
                "requested fallback attempt is not assigned to this connection",
            ));
        }
    }
    if state.delivery.fallback_applied.get(&connection) == Some(&active.generation) {
        return Ok(reply);
    }
    if !state
        .delivery
        .attempts
        .get(&connection)
        .is_some_and(|attempt| {
            attempt.declaration_fallback && attempt.generation == active.generation
        })
    {
        // Serve only the daemon's approved bytes: a module-owned copy could be
        // edited without approval. Re-applying them is connection-local catch-up,
        // never an activation of a generation under the unapproved declaration.
        let mut attempt =
            state
                .delivery_records()
                .allocate(module, active.generation, Transition::Live)?;
        attempt.catchup = true;
        attempt.declaration_fallback = true;
        attempt.spawn = state.delivery.children.get(&connection).cloned();
        state
            .delivery_records()
            .attempts
            .insert(connection, attempt);
    }
    active.attempt = state
        .delivery
        .attempts
        .get(&connection)
        .map(|attempt| attempt.id);
    Ok(reply)
}

/// The catch-up attempt that asks a fresh spawn to acknowledge its module's
/// active generation, so the spawn can earn the first-party mark: a spawn is
/// marked only after it acknowledged the active generation and reported
/// ready, on every start path. Delivering
/// the active view at launch is not proof the spawn applied it, and without a
/// pending change a crash, health, manual or boot restart is otherwise never
/// asked for an acknowledgement.
///
/// Assigned only to the active target of a stamped, gated module whose spawn
/// carries an authority record that could still be marked, at most once per
/// active generation; never when a pending change already has an attempt.
/// Unstamped and ungated modules are never asked, so their delivery is
/// unchanged. A refusal or timeout leaves the spawn unmarked and starts no
/// recovery.
fn mark_acknowledgement(
    state: &mut OwnerGuard<'_>,
    connection: ConnectionId,
    module: &str,
    generation: u64,
) -> Result<Option<Attempt>> {
    if state.store.loaded_admission_state().0 != crate::config_store::StoreState::Stamped
        || state.active_declarations.get(module) != Some(&connection)
        || state.delivery.attempts.contains_key(&connection)
    {
        return Ok(None);
    }
    let Some(spawn) = state
        .delivery
        .children
        .get(&connection)
        .filter(|spawn| spawn.module == module)
        .cloned()
    else {
        return Ok(None);
    };
    let Some(record) = spawn.authority.as_ref() else {
        return Ok(None);
    };
    let facts = record.mark_facts();
    // The proof of a release may still be on its way, and the module asks for
    // its settings only once.
    let may_qualify = spawn.stamped && facts.origin_qualifies
        || facts.may_be_release && facts.hosts_no_foreign_code;
    if !facts.unmarked || !may_qualify || !record.request_acknowledgement(generation) {
        return Ok(None);
    }
    let mut attempt = state
        .delivery_records()
        .allocate(module, generation, Transition::Live)?;
    attempt.catchup = true;
    attempt.mark_only = true;
    attempt.spawn = Some(spawn);
    Ok(Some(attempt))
}

impl RuntimeOwner {
    pub(crate) fn policy_probe_due(&self, connection: ConnectionId) -> Result<Option<(u64, u64)>> {
        let mut state = self.lock()?;
        let Some(bound) = state.delivery.attempts.get(&connection) else {
            return Ok(None);
        };
        let (module, generation, attempt) = (bound.module.clone(), bound.generation, bound.id);
        // A mark-only attempt asks for an acknowledgement and nothing else;
        // readiness and route policy belong to the spawn's ordinary delivery.
        if bound.ready
            || bound.mark_only
            || bound.policy_probe_requested
            || state.active_declarations.get(&module) != Some(&connection)
            || !state
                .checked_body()?
                .generations
                .get(&generation)
                .is_some_and(|entry| {
                    super::route_policy::required(&entry.generation.changeset, &module)
                })
            || !super::route_policy::ready_loaded(&state, &module, generation)
        {
            return Ok(None);
        }
        state
            .delivery_records()
            .attempts
            .get_mut(&connection)
            .unwrap()
            .policy_probe_requested = true;
        Ok(Some((generation, attempt)))
    }

    pub(crate) fn policy_probe_pending(
        &self,
        connection: ConnectionId,
        generation: u64,
        attempt: u64,
    ) -> Result<bool> {
        let mut state = self.lock()?;
        let Some(bound) = state.delivery.attempts.get(&connection) else {
            return Ok(false);
        };
        let module = bound.module.clone();
        Ok(bound.generation == generation
            && bound.id == attempt
            && !bound.ready
            && state.active_declarations.get(&module) == Some(&connection)
            && state.route_policy_ready(&module, generation)?)
    }
    pub(crate) fn delivery_health_probe(
        &self,
        connection: ConnectionId,
        module: &str,
    ) -> Result<Option<DeliveryProbe>> {
        let mut state = self.lock()?;
        if state.active_declarations.get(module) != Some(&connection) {
            return Ok(None);
        }
        let attempt = state
            .delivery
            .attempts
            .get(&connection)
            .map(|attempt| (attempt.generation, attempt.id));
        let generation = attempt.map(|attempt| attempt.0).or_else(|| {
            state
                .delivery
                .children
                .get(&connection)
                .map(|child| child.generation)
        });
        let route_readiness = match generation {
            Some(generation) if attempt.is_some() => state
                .checked_body()?
                .generations
                .get(&generation)
                .is_some_and(|entry| {
                    super::route_policy::required(&entry.generation.changeset, module)
                }),
            _ => false,
        };
        Ok(generation.map(|generation| DeliveryProbe {
            connection,
            module: module.into(),
            generation,
            attempt: attempt.map(|attempt| attempt.1),
            route_readiness,
            policy_epoch: state
                .delivery
                .policy_epochs
                .get(module)
                .copied()
                .unwrap_or_default(),
        }))
    }

    pub(crate) fn delivery_health_result(
        &self,
        probe: DeliveryProbe,
        healthy: bool,
    ) -> Result<Option<AppliedDisposition>> {
        let attempt = {
            let mut state = self.lock()?;
            if state.active_declarations.get(&probe.module) != Some(&probe.connection)
                || state
                    .delivery
                    .policy_epochs
                    .get(&probe.module)
                    .copied()
                    .unwrap_or_default()
                    != probe.policy_epoch
            {
                return Ok(None);
            }
            let current = state.delivery.attempts.get(&probe.connection);
            if probe
                .attempt
                .is_some_and(|id| current.is_none_or(|bound| bound.id != id))
                || current.is_some_and(|bound| bound.generation != probe.generation)
            {
                return Ok(None);
            }
            // A warm-up probe answering not ready is no answer to a mark-only
            // attempt: only the spawn's own acknowledgement settles it, so a
            // spawn still warming up is never refused the mark by a probe.
            let attempt = current
                .filter(|bound| !bound.mark_only)
                .map(|bound| bound.id);
            if !healthy
                && (!state.route_policy_ready(&probe.module, probe.generation)?
                    || !state
                        .store
                        .loaded_admission_state()
                        .1
                        .generations
                        .get(&probe.generation)
                        .is_some_and(|entry| {
                            super::route_policy::required(
                                &entry.generation.changeset,
                                &probe.module,
                            )
                        }))
            {
                return Ok(None);
            }
            attempt
        };
        if healthy {
            self.delivery_readiness_complete(probe.connection, &probe.module, probe.generation)
        } else if let Some(attempt) = attempt {
            self.module_outcome(
                probe.connection,
                &probe.module,
                ConfigAppliedRequest::new(
                    probe.generation,
                    attempt,
                    subc_protocol::config::ConfigApplyResult::Nack,
                    vec![],
                ),
                true,
            )
            .map(Some)
        } else {
            Ok(None)
        }
    }

    #[cfg(test)]
    pub(super) fn ready(
        &self,
        connection: ConnectionId,
        module: &str,
        generation: u64,
    ) -> Result<Option<AppliedDisposition>> {
        self.delivery_readiness_complete(connection, module, generation)
    }

    pub(crate) fn pending_config_restarts(&self) -> Result<Vec<(String, u64)>> {
        let mut state = self.lock()?;
        state.check_delivery_ready()?;
        let body = state.store.loaded_admission_state().1;
        body.versions
            .iter()
            .filter(|(tuple, _)| tuple.project.is_none())
            .filter_map(|(tuple, versions)| {
                let generation = versions.pending?;
                let entry = body.generations.get(&generation)?;
                Some(
                    Transition::for_module(&entry.generation.changeset, &tuple.module).map(
                        |transition| {
                            (transition == Transition::ModuleRestart)
                                .then(|| (tuple.module.clone(), generation))
                        },
                    ),
                )
            })
            .collect::<Result<Vec<_>>>()
            .map(|entries| entries.into_iter().flatten().collect())
    }

    pub(crate) fn requires_fresher_spawn(
        &self,
        module: &str,
        spawn: Option<&DeliverySpawn>,
    ) -> Result<Option<u64>> {
        let mut state = self.lock()?;
        state.check_delivery_ready()?;
        Self::requires_fresher_spawn_loaded(&state, module, spawn)
    }

    pub(super) fn requires_fresher_spawn_loaded(
        state: &OwnerState,
        module: &str,
        spawn: Option<&DeliverySpawn>,
    ) -> Result<Option<u64>> {
        let body = state.store.loaded_admission_state().1;
        let pending = body
            .versions
            .iter()
            .find(|(tuple, _)| tuple.module == module && tuple.project.is_none())
            .and_then(|(_, versions)| versions.pending);
        let Some(generation) = pending else {
            return Ok(None);
        };
        let entry = body
            .generations
            .get(&generation)
            .ok_or_else(|| GateError::new("config_gated", "pending generation is absent"))?;
        let transition = Transition::for_module(&entry.generation.changeset, module)?;
        let deferred_daemon = transition == Transition::DaemonRestart
            && generation > state.delivery.initial_generation;
        Ok((transition.requires_spawn()
            && !deferred_daemon
            && spawn
                .is_none_or(|spawn| spawn.module != module || spawn.generation() != generation))
        .then_some(generation))
    }

    /// A supervised process exit, not a transport disconnect, fails warm-up.
    /// The synchronous fence closes the gap before the async failure commit.
    pub(crate) fn delivery_child_exited(&self, spawn: &DeliverySpawn) -> Result<()> {
        let mut state = self.lock()?;
        let pending = state
            .checked_body()?
            .versions
            .iter()
            .find(|(tuple, _)| tuple.module == spawn.module && tuple.project.is_none())
            .and_then(|(_, versions)| versions.pending);
        let pending = pending.filter(|generation| {
            state
                .store
                .loaded_admission_state()
                .1
                .generations
                .get(generation)
                .and_then(|entry| entry.delivery.as_ref())
                .is_some_and(|delivery| delivery.declarations.contains_key(&spawn.module))
        });
        if let Some(generation) = pending.filter(|generation| {
            *generation == spawn.generation
                || state.delivery.last_target_attempt.get(&spawn.module)
                    == Some(&(spawn.id, *generation))
        }) {
            state
                .delivery
                .exited
                .entry(spawn.module.clone())
                .or_insert_with(|| ExitedDelivery {
                    module: spawn.module.clone(),
                    spawn: spawn.id,
                    generation,
                    changed: tokio::sync::watch::channel(true).0,
                });
        }
        self.notify_delivery_changed();
        Ok(())
    }

    pub(crate) fn delivery_exit_fence(
        &self,
        module: &str,
    ) -> Result<Option<tokio::sync::watch::Receiver<bool>>> {
        Ok(self
            .lock()?
            .delivery
            .exited
            .get(module)
            .map(|entry| entry.changed.subscribe()))
    }

    pub(crate) fn delivery_exits(&self) -> Result<Vec<ExitedDelivery>> {
        Ok(self.lock()?.delivery.exited.values().cloned().collect())
    }

    /// The delivery worker holds this module's asynchronous configuration lock
    /// while recording the failure. Respawn stays blocked until the failure has
    /// restored the previous active generation or, if none exists, the supervisor
    /// has canceled respawn and stopped the module.
    /// `AnchorPending` still restores the previous active generation in memory;
    /// its durable failure record is retried before delivery can resume.
    pub(crate) fn delivery_record_exit(&self, exited: &ExitedDelivery) -> Result<bool> {
        #[cfg(test)]
        self.exit_record_attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut state = self.lock()?;
        if !state
            .delivery
            .exited
            .get(&exited.module)
            .is_some_and(|entry| entry.spawn == exited.spawn)
        {
            return Ok(false);
        }
        let tuple = Tuple {
            module: exited.module.clone(),
            project: None,
        };
        let versions = state
            .store
            .body()?
            .versions
            .iter()
            .find(|(key, _)| key == &tuple)
            .map(|(_, versions)| versions.clone())
            .unwrap_or_default();
        if versions
            .pending
            .is_some_and(|generation| generation != exited.generation)
        {
            return Ok(false);
        }
        if versions.pending == Some(exited.generation) {
            state.restore_route_policy(&exited.module, exited.generation);
            state.delivery.note_failure(
                &exited.module,
                exited.generation,
                "it ended before it had taken them",
            );
            let result = state
                .store
                .record_delivery(&tuple, exited.generation, false);
            if let Err(error) = result {
                if error.code != crate::config_store::StoreErrorCode::AnchorPending {
                    return Err(error.into());
                }
            }
            state.delivery.attempts.retain(|_, attempt| {
                attempt.module != exited.module || attempt.generation != exited.generation
            });
        }
        // Without a hold, the exit is a failed start like any other one.
        Ok(versions.active.is_none()
            && super::admission::AdmissionCache::from_state(&state)
                .spawn_generation(&exited.module)
                .is_err_and(|error| error.code != "config_delivery_deferred"))
    }

    #[cfg(all(test, unix))]
    pub(crate) fn exit_record_attempts_for_test(&self) -> usize {
        self.exit_record_attempts
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn delivery_release_exit(&self, exited: &ExitedDelivery) -> Result<()> {
        let mut state = self.lock()?;
        if state
            .delivery
            .exited
            .get(&exited.module)
            .is_some_and(|entry| entry.spawn == exited.spawn)
        {
            if let Some(entry) = state.delivery.exited.remove(&exited.module) {
                entry.changed.send_replace(false);
                // A prior release may have reached the worker while this fence
                // still blocked admission. Recheck it after the fence is gone;
                // the worker starts only enabled modules with no remaining hold.
                state.admission_releases.push(exited.module.clone());
            }
        }
        self.notify_delivery_changed();
        Ok(())
    }
    pub(crate) fn delivery_abandon_spawn(&self, spawn: &DeliverySpawn, active: bool) {
        if let Ok(mut state) = self.lock() {
            let key = (spawn.module.clone(), active);
            if state
                .delivery
                .unregistered_children
                .get(&key)
                .is_some_and(|current| current.id == spawn.id)
            {
                state.delivery.unregistered_children.remove(&key);
            }
        }
    }
    pub(crate) fn delivery_queue_abandoned_spawn(&self, spawn: DeliverySpawn, active: bool) {
        if let Ok(mut abandoned) = self.abandoned_spawns.lock() {
            abandoned.push((spawn, active));
        }
        self.notify_delivery_changed();
    }
    /// Forget spawns abandoned while the owner was busy. Returns whether any
    /// was queued.
    pub(super) fn drain_abandoned_spawns(&self, state: &mut OwnerState) -> bool {
        let mut drained = false;
        if let Ok(mut abandoned) = self.abandoned_spawns.lock() {
            for (spawn, active) in abandoned.drain(..) {
                drained = true;
                let key = (spawn.module.clone(), active);
                if state
                    .delivery
                    .unregistered_children
                    .get(&key)
                    .is_some_and(|current| current.id == spawn.id)
                {
                    state.delivery.unregistered_children.remove(&key);
                }
            }
        }
        drained
    }

    #[cfg(test)]
    pub(crate) fn pause_spawn_preflight_for_test(&self) {
        let hook = self.spawn_preflight_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }
    #[cfg(all(test, unix))]
    pub(crate) fn exhaust_delivery_spawns_for_test(&self) {
        self.lock().unwrap().delivery.next_spawn = u64::MAX;
    }
    #[cfg(all(test, unix))]
    pub(crate) fn restore_unused_delivery_spawns_for_test(&self) {
        self.lock().unwrap().delivery.next_spawn = 1000;
    }
    #[cfg(all(test, unix))]
    pub(crate) fn fail_delivery_spawns_for_module_for_test(&self, module: &str) {
        self.lock().unwrap().delivery.failed_spawn_module = Some(module.into());
    }
    #[cfg(all(test, unix))]
    pub(crate) fn clear_delivery_spawn_failure_for_test(&self) {
        self.lock().unwrap().delivery.failed_spawn_module = None;
    }
    #[cfg(all(test, unix))]
    pub(crate) fn set_spawn_preflight_hook_for_test(&self, hook: impl FnOnce() + Send + 'static) {
        *self.spawn_preflight_hook.lock().unwrap() = Some(Box::new(hook));
    }
    #[cfg(all(test, unix))]
    pub(crate) fn unregistered_spawn_count_for_test(&self) -> usize {
        self.lock().unwrap().delivery.unregistered_children.len()
    }
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub(crate) fn delivery_spawned_for_admission_in_slot(
        &self,
        module: &str,
        admission: &super::admission::SpawnAdmission,
        at: tokio::time::Instant,
        register: Duration,
        health: Duration,
        active: bool,
        authority: Option<std::sync::Arc<crate::spawn_authority::SpawnAuthorityRecord>>,
    ) -> Result<Option<DeliverySpawn>> {
        self.delivery_spawned_for_start(
            module, admission, at, register, health, active, authority, false,
        )
    }

    /// `wait` is for a thread that may block: the start then waits for the owner.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn delivery_spawned_for_start(
        &self,
        module: &str,
        admission: &super::admission::SpawnAdmission,
        at: tokio::time::Instant,
        register: Duration,
        health: Duration,
        active: bool,
        authority: Option<std::sync::Arc<crate::spawn_authority::SpawnAuthorityRecord>>,
        wait: bool,
    ) -> Result<Option<DeliverySpawn>> {
        let mut state = self.lock_for_start(wait)?;
        // The start checked the whole store before it read the program.
        state.store_read(ConfigStore::check_recent)?;
        let (store, _) = state.store.loaded_admission_state();
        let stamped = admission.gated() && store == StoreState::Stamped;
        let admitted_unstamped = store == StoreState::Unstamped;
        // In the same step as the start, so that each start gets one delivery.
        if stamped && state.store_update(|store| store.deliver_again(module))? {
            tracing::info!(
                module_id = module,
                generation = admission.generation(),
                "the module gets its approved settings once more, because it has no others"
            );
        }
        // Reserving an identifier and remembering an unregistered child are
        // bookkeeping. Published views can only read a child after it binds
        // to a connection with a declaration.
        let delivery = &mut state.state.delivery;
        let spawn = allocate_spawn(
            delivery,
            module,
            admission.generation(),
            at,
            register,
            health,
            authority.map(|record| (record, stamped)),
            admitted_unstamped,
            admission.admitted_program(),
        )?;
        if spawn.admitted_unstamped() || spawn.stamped() {
            if let Some(record) = spawn.authority() {
                if record.record_admission(spawn.admitted_unstamped()) {
                    self.lower_origin(record);
                }
            }
        }
        delivery.track_mark(&spawn);
        delivery
            .unregistered_children
            .insert((module.into(), active), spawn.clone());
        Ok(Some(spawn))
    }

    pub(crate) fn prepare_resume_delivery(
        &self,
        wait: ResumeOwnerWait,
    ) -> Result<ResumeAdmissionSnapshot> {
        let mut state = OwnerGuard::new(self.wait_resume_delivery_state(wait)?, self);
        state.store_read(crate::config_store::ConfigStore::check)?;
        Ok(ResumeAdmissionSnapshot(super::store_witness(&state.store)))
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn enter_recovery_during_resume_for_test(&self) {
        self.lock()
            .unwrap()
            .store
            .enter_recovery("configuration changed after resume preparation");
    }

    pub(crate) fn lock_resume_delivery(
        &self,
        snapshot: ResumeAdmissionSnapshot,
        wait: ResumeOwnerWait,
    ) -> Result<ResumeDeliveryCommit<'_>> {
        Ok(ResumeDeliveryCommit {
            state: self.wait_resume_delivery_state(wait)?,
            snapshot,
        })
    }

    /// Take the owner's state for a resume HELLO, waiting while another task
    /// holds it until `wait.until`. The HELLO runs on a blocking thread, so
    /// sleeping here doesn't stall the async runtime. Only a busy owner is
    /// retried: a poisoned owner fails at once, and when the wait runs out the
    /// resume is refused as before.
    fn wait_resume_delivery_state(
        &self,
        wait: ResumeOwnerWait,
    ) -> Result<std::sync::MutexGuard<'_, OwnerState>> {
        loop {
            match self.try_resume_delivery_state() {
                Err(error) if error.code == "config_delivery_deferred" => {
                    let remaining = wait
                        .until
                        .saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(error);
                    }
                    std::thread::sleep(wait.retry.min(remaining));
                }
                result => return result,
            }
        }
    }

    fn try_resume_delivery_state(&self) -> Result<std::sync::MutexGuard<'_, OwnerState>> {
        crate::forwarding::assert_forwarding_unlocked("the configuration owner's state");
        self.inner.try_lock().map_err(|error| match error {
            std::sync::TryLockError::Poisoned(_) => {
                GateError::new("config_unavailable", "configuration owner is poisoned")
            }
            std::sync::TryLockError::WouldBlock => GateError::new(
                "config_delivery_deferred",
                "configuration publication is busy",
            ),
        })
    }

    #[cfg(test)]
    pub(crate) fn delivery_spawned_in_slot(
        &self,
        module: &str,
        at: tokio::time::Instant,
        register: Duration,
        health: Duration,
        active: bool,
    ) -> Result<Option<DeliverySpawn>> {
        let spawn = self.delivery_spawned(module, at, register, health)?;
        if let Some(spawn) = &spawn {
            self.lock()?
                .delivery
                .unregistered_children
                .insert((module.into(), active), spawn.clone());
        }
        Ok(spawn)
    }
    pub(crate) fn delivery_take_recoveries(
        &self,
    ) -> Result<Vec<(ConnectionId, String, AppliedDisposition)>> {
        let mut state = self.lock()?;
        if state.delivery.recoveries.is_empty() {
            // Nothing to take: leave the owner unchanged.
            return Ok(Vec::new());
        }
        Ok(std::mem::take(&mut state.delivery.recoveries))
    }

    pub(crate) fn delivery_window(
        &self,
        connection: ConnectionId,
    ) -> Result<Option<DeliveryWindow>> {
        self.delivery_window_for(connection, None)
    }

    pub(crate) fn delivery_window_for(
        &self,
        connection: ConnectionId,
        project: Option<&str>,
    ) -> Result<Option<DeliveryWindow>> {
        Ok(self
            .lock()?
            .delivery
            .attempt_for(connection, project)
            .map(Attempt::window))
    }

    pub(crate) fn delivery_write_started(
        &self,
        connection: ConnectionId,
        generation: u64,
        attempt: u64,
        now: tokio::time::Instant,
    ) -> Result<()> {
        self.delivery_write_started_for(connection, None, generation, attempt, now)
    }

    pub(crate) fn delivery_write_started_for(
        &self,
        connection: ConnectionId,
        project: Option<&str>,
        generation: u64,
        attempt: u64,
        now: tokio::time::Instant,
    ) -> Result<()> {
        if let Some(bound) = self
            .lock()?
            .delivery_records()
            .attempt_for_mut(connection, project)
            .filter(|bound| {
                bound.generation == generation && bound.id == attempt && !bound.delivered
            })
        {
            bound
                .write_deadline
                .get_or_insert(now + CONFIG_LIVE_ACK_TIMEOUT);
        }
        Ok(())
    }

    pub(crate) fn delivery_timeout(
        &self,
        connection: ConnectionId,
        module: &str,
        generation: u64,
        attempt: u64,
    ) -> Result<AppliedDisposition> {
        self.delivery_timeout_for(connection, module, None, generation, attempt)
    }

    pub(crate) fn delivery_timeout_for(
        &self,
        connection: ConnectionId,
        module: &str,
        project: Option<String>,
        generation: u64,
        attempt: u64,
    ) -> Result<AppliedDisposition> {
        let mut request = ConfigAppliedRequest::new(
            generation,
            attempt,
            subc_protocol::config::ConfigApplyResult::Nack,
            vec![],
        );
        request.project_id = project;
        self.module_outcome(connection, module, request, true)
    }

    /// Capture the common spawn instant, not the later HELLO instant, so a slow
    /// registration cannot extend the approved generation's warm-up deadline.
    pub(crate) fn delivery_spawned(
        &self,
        module: &str,
        spawned_at: tokio::time::Instant,
        register_timeout: Duration,
        first_health_budget: Duration,
    ) -> Result<Option<DeliverySpawn>> {
        let mut state = self.lock()?;
        state.store.check()?;
        let admission = super::admission::AdmissionCache::from_state(&state);
        let generation = admission.spawn_generation(module)?;
        allocate_spawn(
            &mut state.delivery,
            module,
            generation,
            spawned_at,
            register_timeout,
            first_health_budget,
            None,
            false,
            admission.admitted_program(module),
        )
        .map(Some)
    }

    pub(crate) fn delivery_child_registered(
        &self,
        connection: ConnectionId,
        spawn: &DeliverySpawn,
    ) -> Result<()> {
        let mut state = self.lock()?;
        // A declared module may be waiting for this child before it can
        // use its approved settings. Registering it can change that status.
        state.changed |= state.declarations.contains_key(&connection);
        state.state.delivery.track_mark(spawn);
        state
            .state
            .delivery
            .children
            .insert(connection, spawn.clone());
        if let Some(bound) = state
            .delivery_records()
            .attempts
            .get_mut(&connection)
            .filter(|bound| bound.module == spawn.module && bound.generation == spawn.generation)
        {
            if bound.transition.requires_spawn() {
                bound.deadline = bound.deadline.max(Some(spawn.deadline));
            }
        }
        Ok(())
    }

    pub(crate) fn module_view_delivered(
        &self,
        connection: ConnectionId,
        module: &str,
        reply: &ConfigGetReply,
        written_at: tokio::time::Instant,
        active: bool,
    ) -> Result<()> {
        {
            let mut state = self.lock()?;
            if !state
                .declarations
                .get(&connection)
                .is_some_and(|(id, _)| id == module)
            {
                return Err(GateError::new(
                    "not_delivery_target",
                    "configuration connection has ended",
                ));
            }
            let before = store_witness(&state.store);
            let checked = state.store_read(ConfigStore::check);
            if store_witness(&state.store) != before {
                self.notify_delivery_changed();
            }
            checked?;
            if let Some(project) = reply
                .pending
                .as_ref()
                .or(reply.active.as_ref())
                .and_then(|view| view.project_id.as_deref())
            {
                if reply
                    .active
                    .as_ref()
                    .is_some_and(|view| view.status == ConfigStatus::Unstamped)
                    && state.store.loaded_admission_state().0 == StoreState::Unstamped
                {
                    // A live view has no delivery attempt or approved generation to confirm.
                    return Ok(());
                }
                let wrote = Self::project_view_delivered(
                    &mut state, connection, module, project, reply, written_at, active,
                )?;
                if wrote {
                    self.notify_delivery_changed();
                }
                return Ok(());
            }
            let (_, body) = state.store.loaded_admission_state();
            if body.stamped {
                let versions = body
                    .versions
                    .iter()
                    .find(|(tuple, _)| tuple.module == module && tuple.project.is_none())
                    .map(|(_, versions)| versions.clone())
                    .unwrap_or_default();
                if reply
                    .active
                    .as_ref()
                    .is_some_and(|view| versions.active != Some(view.generation))
                    || reply.pending.as_ref().is_some_and(|view| {
                        // A promoted child catches up to the durable active
                        // vector through its own pending, child-local attempt.
                        let catchup = versions.active == Some(view.generation)
                            && state
                                .delivery
                                .attempts
                                .get(&connection)
                                .is_some_and(|bound| {
                                    bound.catchup
                                        && bound.generation == view.generation
                                        && Some(bound.id) == view.attempt
                                });
                        versions.pending != Some(view.generation) && !catchup
                    })
                {
                    return Err(GateError::new(
                        "delivery_superseded",
                        "configuration changed while its view was being written",
                    ));
                }
            }
        }
        if active {
            if reply.declaration_pending.is_some() {
                if let Some(view) = &reply.active {
                    if let Some(attempt) = view.attempt {
                        self.record_rpc_write(connection, view.generation, attempt, written_at)?;
                    }
                }
            }
            if let Some(view) = &reply.pending {
                if let Some(attempt) = view.attempt {
                    self.record_rpc_write(connection, view.generation, attempt, written_at)?;
                }
            }
        }
        let mut state = self.lock()?;
        if !state
            .declarations
            .get(&connection)
            .is_some_and(|(id, _)| id == module)
        {
            return Err(GateError::new(
                "not_delivery_target",
                "configuration connection has ended",
            ));
        }
        if record_served_view(&mut state, connection, reply) {
            self.notify_delivery_changed();
        }
        Ok(())
    }
    /// Completion is supplied by the supervisor after registration, the first
    /// healthy probe and any required route teardown, never by a module body.
    pub(crate) fn delivery_readiness_complete(
        &self,
        connection: ConnectionId,
        module: &str,
        generation: u64,
    ) -> Result<Option<AppliedDisposition>> {
        let attempt = {
            let mut state = self.lock()?;
            if state.active_declarations.get(module) != Some(&connection) {
                return Err(GateError::new(
                    "not_delivery_target",
                    "readiness belongs to another connection",
                ));
            }
            let started_for_generation = state
                .delivery
                .children
                .get(&connection)
                .is_some_and(|warmup| warmup.generation == generation);
            if started_for_generation {
                state
                    .delivery_records()
                    .healthy_children
                    .insert((connection, generation));
            }
            let policy_ready = state.route_policy_ready(module, generation)?;
            let records = state.delivery_records();
            let Some(bound) = records
                .attempts
                .get_mut(&connection)
                .filter(|bound| bound.module == module && bound.generation == generation)
            else {
                return Ok(None);
            };
            if bound.transition.requires_spawn() && !started_for_generation {
                return Ok(None);
            }
            bound.ready = policy_ready;
            let acknowledged = bound.ready && bound.acknowledged;
            let id = bound.id;
            records.readiness_observed.insert((connection, generation));
            acknowledged.then_some(id)
        };
        attempt
            .map(|attempt| {
                self.module_applied(
                    connection,
                    module,
                    ConfigAppliedRequest::new(
                        generation,
                        attempt,
                        subc_protocol::config::ConfigApplyResult::Ack,
                        vec![],
                    ),
                )
            })
            .transpose()
    }

    /// Both forwarding and registry promotion happen under the caller's module
    /// gate before this connection becomes an acknowledgement target.
    pub(crate) fn delivery_promoted(
        &self,
        connection: ConnectionId,
        module: &str,
        cutover_at: tokio::time::Instant,
    ) -> Result<Option<(u64, u64)>> {
        let mut state = self.lock()?;
        state.store.delivery_ready()?;
        Self::promote_loaded(&mut state, connection, module, cutover_at)
    }

    pub(super) fn promote_loaded(
        state: &mut OwnerState,
        connection: ConnectionId,
        module: &str,
        cutover_at: tokio::time::Instant,
    ) -> Result<Option<(u64, u64)>> {
        if state.store.loaded_admission_state().0 == crate::config_store::StoreState::Unstamped {
            if state
                .declarations
                .get(&connection)
                .is_some_and(|(id, _)| id == module)
            {
                state.phone_target_changed(module, connection);
                state.active_declarations.insert(module.into(), connection);
            }
            return Ok(None);
        }
        let Some((id, declaration)) = state
            .declarations
            .get(&connection)
            .cloned()
            .filter(|(id, _)| id == module)
        else {
            return Err(GateError::new(
                "config_gated",
                "candidate has not declared its approved configuration",
            ));
        };
        let tuple = Tuple {
            module: module.into(),
            project: None,
        };
        let body = state.store.loaded_admission_state().1;
        let versions = body
            .versions
            .iter()
            .find(|(key, _)| key == &tuple)
            .map(|(_, versions)| versions.clone())
            .unwrap_or_default();
        let transition = versions
            .pending
            .and_then(|id| body.generations.get(&id))
            .map(|entry| Transition::for_module(&entry.generation.changeset, module))
            .transpose()?
            .unwrap_or(Transition::Live);
        let pending_declaration = versions
            .pending
            .and_then(|id| body.generations.get(&id))
            .and_then(|entry| entry.delivery.as_ref())
            .and_then(|snapshot| snapshot.declarations.get(module))
            .cloned();
        let active_declaration = versions
            .active
            .and_then(|id| body.generations.get(&id))
            .and_then(|entry| entry.delivery.as_ref())
            .and_then(|snapshot| snapshot.declarations.get(module))
            .cloned();
        let pending = versions.pending.filter(|generation| {
            state
                .delivery
                .boundary_open(connection, *generation, transition)
        });
        if pending != versions.pending && transition != Transition::DaemonRestart {
            return Err(GateError::new(
                "config_gated",
                "candidate launch was superseded by a configuration requiring a fresh start",
            ));
        }
        let expected = if pending.is_some() {
            pending_declaration
        } else {
            active_declaration
        };
        if expected.as_ref() != Some(&*declaration) {
            return Err(GateError::new(
                "config_gated",
                "candidate declaration differs from the approved declaration",
            ));
        }
        let transition = if pending.is_some() {
            transition
        } else {
            Transition::Live
        };
        let vector = (versions.active, pending);
        let catchup = pending.is_none()
            && versions.active.is_some()
            && state.delivery.served.get(&connection) != Some(&vector);
        state.phone_target_changed(module, connection);
        state.active_declarations.insert(id, connection);
        state.delivery.attempts.remove(&connection);
        let Some(generation) = pending.or_else(|| catchup.then_some(versions.active).flatten())
        else {
            return Ok(None);
        };
        let mut attempt = state.delivery.allocate(module, generation, transition)?;
        attempt.catchup = catchup;
        attempt.spawn = state.delivery.children.get(&connection).cloned();
        // Swap readiness completed before promotion. Its new target now gets
        // a full live ACK window, independently of the finished spawn budget.
        // A route obligation still needs its own post-install probe: the
        // candidate's earlier HEALTHY did not bind the installed policy epoch.
        attempt.ready = super::route_policy::ready_loaded(state, module, generation)
            && !state
                .store
                .loaded_admission_state()
                .1
                .generations
                .get(&generation)
                .is_some_and(|entry| {
                    super::route_policy::required(&entry.generation.changeset, module)
                });
        attempt.deadline = Some(cutover_at + CONFIG_LIVE_ACK_TIMEOUT);
        let assignment = (generation, attempt.id);
        state.delivery.attempts.insert(connection, attempt);
        state
            .delivery
            .readiness_observed
            .insert((connection, generation));
        Ok(Some(assignment))
    }

    /// The control adapter calls this only for the active target while holding
    /// its module gate, after the delivery frame's writer flush succeeds.
    pub(crate) fn delivery_written(
        &self,
        connection: ConnectionId,
        generation: u64,
        attempt: u64,
        written_at: tokio::time::Instant,
    ) -> Result<()> {
        self.record_delivery_written(connection, generation, attempt, written_at)?;
        Ok(())
    }

    fn record_delivery_written(
        &self,
        connection: ConnectionId,
        generation: u64,
        attempt: u64,
        written_at: tokio::time::Instant,
    ) -> Result<bool> {
        let mut state = self.lock()?;
        let bound = state
            .delivery_records()
            .attempts
            .get_mut(&connection)
            .filter(|bound| bound.generation == generation && bound.id == attempt)
            .ok_or_else(|| {
                GateError::new(
                    "delivery_superseded",
                    "writer receipt no longer names the current delivery attempt",
                )
            })?;
        bound.written(written_at)
    }

    pub(crate) fn module_applied(
        &self,
        connection: ConnectionId,
        module: &str,
        request: ConfigAppliedRequest,
    ) -> Result<AppliedDisposition> {
        self.module_outcome(connection, module, request, false)
    }

    fn module_outcome(
        &self,
        connection: ConnectionId,
        module: &str,
        request: ConfigAppliedRequest,
        timed_out: bool,
    ) -> Result<AppliedDisposition> {
        // The module's time counts until its answer is here, not until the owner
        // is free to look at it.
        let answered = tokio::time::Instant::now();
        let mut state = self.lock()?;
        if !state
            .declarations
            .get(&connection)
            .is_some_and(|(id, _)| id == module)
        {
            return Err(GateError::new(
                "declaration_order",
                "config.declare must precede get or applied on this connection",
            ));
        }
        if let Some(project) = &request.project_id {
            let answered = (!timed_out).then_some(answered);
            return self
                .project_outcome(&mut state, connection, module, project, &request, answered);
        }
        if state.active_declarations.get(module) != Some(&connection) {
            return Err(GateError::new(
                "not_delivery_target",
                "connection is not the active delivery target",
            ));
        }
        state.store_read(ConfigStore::check)?;
        let Some(bound) = state
            .delivery
            .attempts
            .get(&connection)
            .cloned()
            .filter(|bound| {
                bound.module == module
                    && bound.generation == request.generation
                    && bound.id == request.attempt
            })
        else {
            return Ok(AppliedDisposition::Ignored);
        };
        if !bound.delivered && !timed_out {
            return Ok(AppliedDisposition::Ignored);
        }
        let tuple = Tuple {
            module: module.into(),
            project: None,
        };
        let versions = state
            .store
            .loaded_admission_state()
            .1
            .versions
            .iter()
            .find(|(key, _)| key == &tuple)
            .map(|(_, versions)| versions.clone())
            .unwrap_or_default();
        let ack =
            request.result.is_ack() && !bound.deadline.is_some_and(|deadline| answered >= deadline);
        if bound.declaration_fallback {
            let declaration = &state.declarations[&connection].1;
            if versions.active != Some(bound.generation)
                || Self::declaration_pending(&state, module, declaration).is_none()
            {
                return Ok(AppliedDisposition::Ignored);
            }
            state.delivery.attempts.remove(&connection);
            if ack {
                state
                    .delivery
                    .fallback_applied
                    .insert(connection, bound.generation);
                super::mark::acknowledged(self, &state, bound.spawn.as_ref(), bound.generation);
                return Ok(AppliedDisposition::CatchupComplete);
            }
            return Ok(AppliedDisposition::Ignored);
        }
        if bound.catchup {
            // A later approval waiting for a new daemon cannot replace the
            // active configuration this child is catching up to now.
            let pending_transition = versions
                .pending
                .map(|generation| {
                    let entry = state
                        .store
                        .loaded_admission_state()
                        .1
                        .generations
                        .get(&generation)
                        .ok_or_else(|| {
                            GateError::new("config_gated", "pending generation is absent")
                        })?;
                    Transition::for_module(&entry.generation.changeset, module)
                })
                .transpose()?;
            let pending_is_deliverable =
                versions
                    .pending
                    .zip(pending_transition)
                    .is_some_and(|(generation, transition)| {
                        state
                            .delivery
                            .boundary_open(connection, generation, transition)
                    });
            if pending_is_deliverable || versions.active != Some(bound.generation) {
                return Ok(AppliedDisposition::Ignored);
            }
            state.delivery.attempts.remove(&connection);
            if bound.mark_only {
                // Asked only for the mark: a refusal or timeout leaves the
                // spawn unmarked and starts no recovery.
                return Ok(if ack {
                    super::mark::acknowledged(self, &state, bound.spawn.as_ref(), bound.generation);
                    AppliedDisposition::CatchupComplete
                } else {
                    super::mark::acknowledgement_refused(self, &state, bound.spawn.as_ref());
                    AppliedDisposition::Ignored
                });
            }
            if ack {
                super::mark::acknowledged(self, &state, bound.spawn.as_ref(), bound.generation);
            } else {
                super::mark::delivery_failed(self, bound.spawn.as_ref());
                state.delivery.recoveries.push((
                    connection,
                    module.into(),
                    AppliedDisposition::CatchupFailed {
                        active: bound.generation,
                    },
                ));
            }
            return Ok(if ack {
                AppliedDisposition::CatchupComplete
            } else {
                AppliedDisposition::CatchupFailed {
                    active: bound.generation,
                }
            });
        }
        if versions.pending != Some(bound.generation) {
            return Ok(AppliedDisposition::Ignored);
        }
        if ack
            && (!bound.ready
                || (bound.transition == Transition::DaemonRestart
                    && bound.generation > state.delivery.initial_generation))
        {
            if let Some(bound) = state.delivery.attempts.get_mut(&connection) {
                bound.acknowledged = true;
            }
            return Ok(AppliedDisposition::WaitingForReadiness);
        }
        if !ack {
            state.restore_route_policy(module, bound.generation);
            let why = if request.result.is_ack() || timed_out {
                "it didn't confirm them in time".to_owned()
            } else {
                refusal_text(&request)
            };
            state.delivery.note_failure(module, bound.generation, &why);
        }
        let result = state
            .store
            .record_checked_delivery(&tuple, bound.generation, ack);
        if self.project_capture_enabled {
            self.notify_delivery_changed();
        }
        if result.is_ok() && ack {
            state.commit_route_policy(module, bound.generation);
        }
        // A pending-anchor NACK has already restored memory. Discard its attempt
        // even though the durable failure must wait for the anchor retry.
        if result.is_ok() || !ack {
            state.delivery.attempts.remove(&connection);
        }
        if !ack {
            let keep_running =
                versions.active.is_none() && state.delivery.stamp_running.contains(&connection);
            state.delivery.recoveries.push((
                connection,
                module.into(),
                AppliedDisposition::Failed {
                    generation: bound.generation,
                    restore: versions.active,
                    keep_running,
                },
            ));
        }
        if ack && result.is_ok() {
            super::mark::acknowledged(self, &state, bound.spawn.as_ref(), bound.generation);
        } else if !ack {
            super::mark::delivery_failed(self, bound.spawn.as_ref());
        }
        result?;
        Ok(if ack {
            AppliedDisposition::Active
        } else {
            AppliedDisposition::Failed {
                generation: bound.generation,
                restore: versions.active,
                keep_running: versions.active.is_none()
                    && state.delivery.stamp_running.contains(&connection),
            }
        })
    }
}
