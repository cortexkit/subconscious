use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use subc_config::{Digest, Generation, GenerationState, RecordedValue};
use subc_protocol::config::ConfigView;

use super::{shared::SharePool, Shared, StoredSnapshot};

mod fleet_settings;
mod project_files;
pub use fleet_settings::*;
pub use project_files::*;

/// Other than the active, recovery and pending versions, retained per tuple.
pub const RECENT_HISTORY_LIMIT: usize = 20;
pub type Snapshot = BTreeMap<String, RecordedValue>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityMode {
    Sealed,
    DigestOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Tuple {
    pub module: String,
    pub project: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Versions {
    pub active: Option<u64>,
    pub recovery: Option<u64>,
    pub pending: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitKind {
    Stamp,
    Unstamp,
    Approved,
    Rollback,
    Development,
    DeclarationApproval,
}

type ByProject<T> = BTreeMap<String, BTreeMap<String, T>>;

pub type DeliverySnapshot = Shared<DeliverySnapshotData>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeliverySnapshotData {
    pub daemon: Option<subc_protocol::config::ConfigLayerSnapshot>,
    pub modules: BTreeMap<String, subc_protocol::config::ConfigView>,
    pub declarations: BTreeMap<String, subc_protocol::config::ConfigDeclareRequest>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_views: ByProject<ConfigView>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_cutoffs: ByProject<ProjectCutoffs>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_approval_digests: ByProject<Digest>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectCutoffs {
    /// The user view the project view was reviewed against; its generation
    /// names that user approval.
    pub user: ConfigView,
    pub workspace: ConfigView,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectDeliveryState {
    Pending,
    Resumed,
    Active,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectOutcome {
    pub state: ProjectDeliveryState,
    pub never_redeliver: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub generation: Generation,
    pub kind: CommitKind,
    pub approval_id: String,
    pub outcome: String,
    pub tuples: BTreeSet<Tuple>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_outcomes: ByProject<ProjectOutcome>,
    /// Approved configuration only; program bytes are never rollback artifacts.
    pub configuration: super::StoredSnapshot,
    /// Approved byte-exact inputs for delivery, never diagnostic plan/history
    /// output. Vault reference strings are allowed; literal secrets are not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliverySnapshot>,
}

impl HistoryEntry {
    /// The daemon recorded a CortexKit release itself. Nobody approved
    /// anything, and no setting changed.
    pub(crate) fn is_release(&self) -> bool {
        self.generation.approval_channel == subc_config::ApprovalChannel::Release
    }

    /// Whether earlier development placements stay in force after this
    /// generation. Only an approval by a person ends them; a release replaces
    /// the placement of its own module alone.
    pub(crate) fn keeps_placements(&self) -> bool {
        self.is_release()
            || matches!(
                self.kind,
                CommitKind::Development | CommitKind::DeclarationApproval
            )
    }

    pub(crate) fn project_basis(&self, tuple: &Tuple) -> Option<u64> {
        let project = tuple.project.as_ref()?;
        let generation = self
            .delivery
            .as_ref()?
            .project_cutoffs
            .get(&tuple.module)?
            .get(project)?
            .user
            .generation;
        (generation != 0).then_some(generation)
    }

    pub(super) fn bind_project_bases(&mut self, body: &StoreBody) {
        let Some(delivery) = &mut self.delivery else {
            return;
        };
        for tuple in &self.tuples {
            let Some(cutoffs) = tuple.project.as_ref().and_then(|project| {
                delivery
                    .project_cutoffs
                    .get_mut(&tuple.module)?
                    .get_mut(project)
            }) else {
                continue;
            };
            let user = Tuple {
                module: tuple.module.clone(),
                project: None,
            };
            // A project-only review uses the last approved user input, even
            // if the module has not activated that approval yet.
            cutoffs.user.generation = if self.tuples.contains(&user) {
                self.generation.id
            } else {
                body.generations
                    .iter()
                    .rev()
                    .find_map(|(&id, entry)| entry.tuples.contains(&user).then_some(id))
                    .unwrap_or(0)
            };
        }
    }

    pub(super) fn initialize_project_outcomes(&mut self) {
        for tuple in &self.tuples {
            if let Some(project) = &tuple.project {
                self.project_outcomes
                    .entry(tuple.module.clone())
                    .or_default()
                    .insert(
                        project.clone(),
                        ProjectOutcome {
                            state: ProjectDeliveryState::Pending,
                            never_redeliver: false,
                        },
                    );
            }
        }
    }

    pub fn redelivery_suppressed(&self, tuple: &Tuple) -> bool {
        match &tuple.project {
            Some(project) => self
                .project_outcomes
                .get(&tuple.module)
                .and_then(|projects| projects.get(project))
                .is_some_and(|outcome| outcome.never_redeliver),
            None => self.generation.never_redeliver.contains(&tuple.module),
        }
    }

    pub(super) fn record_tuple_delivery(&mut self, tuple: &Tuple, ack: bool, anchoring: bool) {
        if let Some(project) = &tuple.project {
            self.set_project_outcome(
                &tuple.module,
                project,
                if ack {
                    ProjectDeliveryState::Active
                } else {
                    ProjectDeliveryState::Failed
                },
            );
            return;
        }
        self.generation.module_states.insert(
            tuple.module.clone(),
            if ack {
                GenerationState::Active
            } else {
                GenerationState::Failed
            },
        );
        if !ack && !self.redelivery_suppressed(tuple) {
            self.generation.never_redeliver.push(tuple.module.clone());
        }
        // When merging a deferred failure, do not overwrite the user failure
        // already made visible while this ACK was waiting for its anchor.
        if !anchoring
            || !self
                .generation
                .module_states
                .values()
                .any(|state| *state == GenerationState::Failed)
        {
            self.outcome = if ack { "active" } else { "failed" }.into();
        }
    }

    pub(super) fn resume_tuple_delivery(&mut self, tuple: &Tuple) {
        if let Some(project) = &tuple.project {
            self.set_project_outcome(&tuple.module, project, ProjectDeliveryState::Resumed);
        } else {
            self.outcome = "resumed".into();
        }
    }

    fn set_project_outcome(&mut self, module: &str, project: &str, state: ProjectDeliveryState) {
        self.project_outcomes
            .entry(module.into())
            .or_default()
            .insert(
                project.into(),
                ProjectOutcome {
                    state,
                    never_redeliver: state == ProjectDeliveryState::Failed,
                },
            );
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrunedGeneration {
    pub generation: u64,
    pub approval_channel: subc_config::ApprovalChannel,
    pub plan_digest: Digest,
    pub approval_id: String,
    pub outcome: String,
    pub pruned_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    pub base_revision: u64,
    pub snapshot_digest: Digest,
    pub diff: BTreeMap<String, Option<RecordedValue>>,
}

/// One durable refused identity relative to a module's approved program set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProgramRefusal {
    pub module: String,
    pub approved_base: Digest,
    pub refused_identity: Digest,
}

pub const PROGRAM_REFUSAL_LIMIT: usize = 256;

/// The module id the daemon uses for its own failure marks, matching the
/// `module_id` the reviewer gives daemon-level fields.
pub const DAEMON_MODULE: &str = "subc";

/// The operator asked for a daemon restart while this approved generation
/// awaited one. The next start may warm it up exactly once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartIntent {
    pub generation: u64,
    /// Set durably before the daemon boots this generation. A start that finds
    /// it set knows the earlier warm-up never recorded readiness.
    pub attempted: bool,
}

/// Durable daemon generation pointers. Required in every store body: a body
/// without them is malformed and opens in recovery.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonPointers {
    /// The newest generation whose `daemon_restart` changes a daemon has put
    /// into effect: the stamp, a recovery exit, or a restart boot that recorded
    /// readiness. Later generations without such changes take effect when they
    /// commit; see [`StoreBody::active_daemon_generation`].
    pub active: u64,
    /// The first generation after `active` with a change that waits for a
    /// daemon restart. Approved bytes are cumulative, so neither it nor any
    /// later generation is active until a restart warms one of them up.
    pub awaiting_restart: Option<u64>,
    pub restart: Option<RestartIntent>,
}

/// When settings approval was turned on or off, and how a person confirmed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalSwitch {
    pub since_ms: u64,
    pub channel: subc_config::ApprovalChannel,
}

/// All authority state shares one atomic publication boundary. Tuple pointers
/// use a list because JSON object keys cannot represent structured tuples.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StoreBody {
    /// Last person-approved provider-entry digests, retained across development placements.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub approved_declarations: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub program_refusals: Vec<ProgramRefusal>,
    pub stamped: bool,
    /// The last switch of `stamped`. Earlier daemons ignore this member and
    /// drop it when they write the store, so it never describes a switch that
    /// they made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_switch: Option<ApprovalSwitch>,
    /// The system's key store remembered a store whose file was gone, so
    /// protection may have been on or off here before. Kept, because the next
    /// write makes the file look like one that never held anything else.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_lost: bool,
    pub base_revision: u64,
    pub last_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_daemon_version: Option<String>,
    pub approved: super::StoredSnapshot,
    // Delivery outcomes can change without copying the rest of the history.
    pub generations: BTreeMap<u64, Shared<HistoryEntry>>,
    pub versions: Vec<(Tuple, Versions)>,
    pub pruned: BTreeMap<u64, PrunedGeneration>,
    pub proposal: Option<Proposal>,
    /// Retained to recompute a proposal against the next approved base.
    pub observed: Option<super::StoredSnapshot>,
    pub daemon: DaemonPointers,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_membership: Option<RegistryMembership>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_write_back: BTreeMap<std::path::PathBuf, ProjectWriteBackIntent>,
    /// Approved edits that aren't in the user's settings files yet.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub user_write_back: BTreeMap<std::path::PathBuf, UserWriteBackIntent>,
    /// Verified fleet setting records, one per subject. Older daemons ignore
    /// this member; a fleet generation raises the store's version floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_settings: Option<FleetSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvers: Option<super::Approvers>,
    #[serde(default, skip_serializing_if = "super::ReleaseRecords::is_empty")]
    pub releases: super::ReleaseRecords,
    #[serde(default, skip_serializing_if = "crate::restore::Records::is_empty")]
    pub(crate) restores: crate::restore::Records,
}

impl StoreBody {
    pub(super) fn requires_anchor(&self) -> bool {
        // A confirmed run is authority even on an installation that uses its
        // ordinary settings files. Clearing the keychain anchor would let an older file
        // make the service forget which modules it must keep stopped.
        self.stamped || !self.restores.is_empty()
    }
}

/// Some field of this generation only takes effect when the daemon restarts:
/// a reviewed field with that apply kind, or a daemon setting that only
/// bootstrap reads and that differs from `base`'s approved daemon bytes.
fn requires_daemon_restart(base: Option<&HistoryEntry>, entry: &HistoryEntry) -> bool {
    if entry.generation.changeset.fields.iter().any(|field| {
        field.project_id.is_none() && field.apply == subc_config::ApplyKind::DaemonRestart
    }) {
        return true;
    }
    if entry
        .delivery
        .as_ref()
        .is_none_or(|delivery| delivery.daemon.is_none())
    {
        // No daemon bytes: nothing in this generation could ever boot.
        return false;
    }
    let (Some(base), Some(next)) = (base.and_then(daemon_config), daemon_config(entry)) else {
        // Unreadable daemon bytes cannot show the restart is unnecessary.
        return true;
    };
    base.port != next.port
        || base.storage != next.storage
        || base.admission_facts_carrier_module_id != next.admission_facts_carrier_module_id
        || base.admission_facts_targets != next.admission_facts_targets
        || base.scope_authority_owners != next.scope_authority_owners
        || base.flow_scope_authority_owners != next.flow_scope_authority_owners
        || base.personal_scope_owners != next.personal_scope_owners
        || base.privileged_operator_prompt != next.privileged_operator_prompt
}

fn daemon_config(entry: &HistoryEntry) -> Option<crate::daemon_config::DaemonConfig> {
    let layer = entry.delivery.as_ref()?.daemon.as_ref()?;
    let doc = std::str::from_utf8(layer.bytes.as_deref()?).ok()?;
    let path = std::path::Path::new(layer.path.as_deref()?);
    crate::daemon_config::parse_with_activity(doc, path)
        .ok()
        .map(|(config, _)| config)
}

/// The daemon itself failed with this generation: a restart into it never
/// became ready. It is never booted again.
///
/// A module that failed with the generation doesn't count. The module's own
/// version pointers keep that failure, and the daemon's settings of the same
/// generation work without the module. Counting it here would leave nothing to
/// boot if the module fails in the first approved generation.
fn daemon_failed(entry: &HistoryEntry) -> bool {
    entry
        .generation
        .never_redeliver
        .iter()
        .any(|module| module == DAEMON_MODULE)
        || entry.generation.module_states.get(DAEMON_MODULE)
            == Some(&subc_config::GenerationState::Failed)
}

fn bootable(entry: &HistoryEntry) -> bool {
    !matches!(entry.kind, CommitKind::Development | CommitKind::Unstamp)
        && !entry.generation.development
        && entry
            .delivery
            .as_ref()
            .is_some_and(|delivery| delivery.daemon.is_some())
        && !daemon_failed(entry)
}

impl StoreBody {
    /// The settings and declarations approved last. A release that only records
    /// its own declarations changes no setting and carries none of them.
    pub(crate) fn approved_delivery(&self) -> Option<&DeliverySnapshot> {
        self.generations
            .values()
            .rev()
            .find(|entry| !(entry.is_release() && entry.delivery.is_none()))?
            .delivery
            .as_ref()
    }

    /// Once the file has been parsed, keep one copy of each identical payload.
    pub(super) fn share_snapshots(&mut self) {
        let mut snapshots = SharePool::new();
        let mut deliveries = SharePool::new();
        snapshots.share(&mut self.approved);
        for entry in self.generations.values_mut().rev() {
            snapshots.share(&mut entry.configuration);
            if let Some(delivery) = &mut entry.delivery {
                deliveries.share(delivery);
            }
        }
        if let Some(observed) = &mut self.observed {
            snapshots.share(observed);
        }
    }

    pub(super) fn share_snapshot(&self, snapshot: &mut StoredSnapshot) {
        if !snapshot.share_with(&self.approved) {
            for entry in self.generations.values().rev() {
                if snapshot.share_with(&entry.configuration) {
                    break;
                }
            }
        }
    }

    pub(super) fn share_entry(&self, entry: &mut HistoryEntry, approved: &StoredSnapshot) {
        if !entry.configuration.share_with(approved) {
            self.share_snapshot(&mut entry.configuration);
        }
        if let Some(delivery) = &mut entry.delivery {
            for candidate in self
                .generations
                .values()
                .rev()
                .filter_map(|entry| entry.delivery.as_ref())
            {
                if delivery.share_with(candidate) {
                    break;
                }
            }
        }
    }

    /// Turn settings approval on or off. Approving everything again while it's
    /// on doesn't switch anything.
    pub(super) fn switch_approval(
        &mut self,
        on: bool,
        channel: subc_config::ApprovalChannel,
        now_ms: u64,
    ) {
        if self.stamped != on {
            self.stamped = on;
            self.approval_switch = Some(ApprovalSwitch {
                since_ms: now_ms,
                channel,
            });
        }
    }

    /// Whether changed settings wait for an approval. Changed program files
    /// don't count here: `ConfigStatus::waiting_programs` names them.
    pub(crate) fn settings_wait_for_approval(&self) -> bool {
        self.proposal.as_ref().is_some_and(|proposal| {
            proposal.diff.keys().any(|key| {
                !serde_json::from_str::<crate::config_gate::InputKey>(key)
                    .is_ok_and(|key| matches!(key, crate::config_gate::InputKey::Program { .. }))
            })
        })
    }

    /// What differed from the approved settings when the files were last
    /// recorded, without program files.
    pub(crate) fn recorded_settings_changes(&self) -> BTreeSet<crate::config_gate::InputKey> {
        self.proposal
            .iter()
            .flat_map(|proposal| proposal.diff.keys())
            .filter_map(|key| serde_json::from_str::<crate::config_gate::InputKey>(key).ok())
            .filter(|key| !key.is_program())
            .collect()
    }

    /// The modules whose program files differ in the recorded proposal.
    pub(crate) fn proposed_programs(&self) -> BTreeSet<String> {
        self.proposal
            .iter()
            .flat_map(|proposal| proposal.diff.keys())
            .filter_map(|key| match serde_json::from_str(key).ok()? {
                crate::config_gate::InputKey::Program { module, .. } => Some(module),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn user_versions(&self, module: &str) -> Option<&Versions> {
        self.versions.iter().find_map(|(key, versions)| {
            (key.module == module && key.project.is_none()).then_some(versions)
        })
    }

    /// The generation that a new start of `module` gets once more.
    ///
    /// A failed generation is never delivered again, because the module falls
    /// back to an earlier one. A module that failed its first generation has
    /// none, and would stay off for good. So each new start tries the newest
    /// approved generation, unless the service itself failed with it.
    pub(crate) fn delivered_again(&self, module: &str) -> Option<u64> {
        let versions = self.user_versions(module)?;
        if [versions.active, versions.recovery, versions.pending]
            .iter()
            .any(Option::is_some)
        {
            return None;
        }
        self.newest_approved_for(module)
    }

    /// The newest approved generation, if it has settings of `module` and the
    /// service didn't fail with it.
    pub(crate) fn newest_approved_for(&self, module: &str) -> Option<u64> {
        let (&id, entry) = self.generations.iter().rev().find(|(_, entry)| {
            !matches!(
                entry.kind,
                CommitKind::Development | CommitKind::DeclarationApproval
            )
        })?;
        let delivery = entry.delivery.as_ref()?;
        (bootable(entry)
            && delivery.declarations.contains_key(module)
            && delivery.modules.contains_key(module))
        .then_some(id)
    }

    pub(crate) fn project_versions(&self, tuple: &Tuple) -> Option<&Versions> {
        self.versions
            .iter()
            .find_map(|(key, versions)| (key == tuple).then_some(versions))
    }

    pub(crate) fn project_sendable(&self, tuple: &Tuple, generation: u64) -> bool {
        let Some(entry) = self.generations.get(&generation) else {
            return false;
        };
        !entry.redelivery_suppressed(tuple)
            && entry.project_basis(tuple).is_some_and(|basis| {
                self.user_versions(&tuple.module)
                    .is_some_and(|user| user.active == Some(basis) && user.pending.is_none())
            })
    }

    pub(super) fn fail_projects_on_rejected_bases(&mut self) {
        for (tuple, versions) in &mut self.versions {
            let (Some(_), Some(pending)) = (&tuple.project, versions.pending) else {
                continue;
            };
            let Some(entry) = self.generations.get(&pending) else {
                continue;
            };
            let rejected = entry
                .project_basis(tuple)
                .and_then(|basis| self.generations.get(&basis))
                .is_some_and(|basis| {
                    use crate::config_gate::Transition;
                    let suppressed = &basis.generation.never_redeliver;
                    suppressed.contains(&tuple.module)
                        || (suppressed.iter().any(|module| module == DAEMON_MODULE)
                            && Transition::for_module(&basis.generation.changeset, &tuple.module)
                                .is_ok_and(|transition| transition == Transition::DaemonRestart))
                });
            if rejected {
                versions.pending = None;
                if let Some(entry) = self.generations.get_mut(&pending) {
                    entry.record_tuple_delivery(tuple, false, false);
                }
            }
        }
    }

    /// Called before a configuration generation is inserted: whether it is the
    /// first one since the daemon's activation point to wait for a restart.
    pub(super) fn awaits_restart(&self, entry: &HistoryEntry) -> bool {
        let base = self
            .active_daemon_generation()
            .and_then(|id| self.generations.get(&id))
            .map(AsRef::as_ref);
        self.daemon.awaiting_restart.is_none() && requires_daemon_restart(base, entry)
    }

    /// After a restart activated `active`, find the first later generation
    /// whose changes still wait for another daemon restart.
    pub(super) fn first_awaiting_restart_after(&self, active: u64) -> Option<u64> {
        let base = self.generations.get(&active).map(AsRef::as_ref);
        self.generations
            .range(active.saturating_add(1)..)
            .find(|(_, entry)| {
                !matches!(entry.kind, CommitKind::Development | CommitKind::Unstamp)
                    && !entry.generation.development
                    && requires_daemon_restart(base, entry)
            })
            .map(|(&id, _)| id)
    }

    /// The last active daemon generation: what an ordinary start boots. It is
    /// the newest bootable generation before the first one awaiting a daemon
    /// restart, so a generation whose restart failed falls back to an earlier
    /// one.
    pub(crate) fn active_daemon_generation(&self) -> Option<u64> {
        let limit = self.daemon.awaiting_restart.unwrap_or(u64::MAX);
        self.generations
            .range(..limit)
            .rev()
            .find(|(_, entry)| bootable(entry))
            .map(|(&id, _)| id)
    }

    /// The newest approved generation a restart intent may name, when it is
    /// newer than the active daemon generation.
    pub(crate) fn restart_candidate(&self) -> Option<u64> {
        let candidate = self
            .generations
            .iter()
            .rev()
            .find(|(_, entry)| bootable(entry))
            .map(|(&id, _)| id)?;
        (Some(candidate) > self.active_daemon_generation()).then_some(candidate)
    }

    pub(crate) fn bootable_generation(&self, id: u64) -> bool {
        self.generations
            .get(&id)
            .is_some_and(|entry| bootable(entry))
    }

    /// Module tuple pointers and distinct approved daemon inputs retain their
    /// active/recovery versions even when recent history must be discarded.
    pub(super) fn protected_generations(&self) -> BTreeSet<u64> {
        let mut keep = BTreeSet::new();
        // Program-only placements have no configuration tuple pointer. Retain
        // each module's newest placement until a person-approved generation
        // supersedes the development overlay.
        let mut placed_modules = BTreeSet::new();
        for (&id, entry) in self
            .generations
            .iter()
            .rev()
            .take_while(|(_, entry)| entry.keeps_placements())
        {
            for module in entry.generation.changeset.launch_manifests.keys() {
                if placed_modules.insert(module) && entry.kind == CommitKind::Development {
                    keep.insert(id);
                }
            }
        }
        for (_, versions) in &self.versions {
            keep.extend(
                [versions.active, versions.recovery, versions.pending]
                    .into_iter()
                    .flatten(),
            );
        }
        // Boot selection needs the daemon's active generation, any restart
        // target, and the first generation still waiting for a daemon restart.
        // The activation point itself is only a lower bound and may be pruned.
        keep.extend(
            [
                self.daemon.restart.map(|intent| intent.generation),
                self.active_daemon_generation(),
                self.daemon.awaiting_restart,
            ]
            .into_iter()
            .flatten()
            .filter(|id| self.generations.contains_key(id)),
        );
        let mut daemon_versions = Vec::new();
        for (&id, entry) in self.generations.iter().rev() {
            if daemon_versions.len() == 2 {
                break;
            }
            if matches!(
                entry.kind,
                CommitKind::Development | CommitKind::DeclarationApproval
            ) || entry.generation.development
            {
                continue;
            }
            let Some(daemon) = entry
                .delivery
                .as_ref()
                .and_then(|delivery| delivery.daemon.as_ref())
            else {
                continue;
            };
            let Some(input) = entry.generation.input_vector.inputs.get("subc.jsonc") else {
                // Without a bound input identity, dropping this carrier could
                // discard a distinct approved version. Keep it rather than guess.
                keep.insert(id);
                continue;
            };
            let version = (input, &daemon.digest);
            if !daemon_versions.contains(&version) {
                daemon_versions.push(version);
                keep.insert(id);
            }
        }
        keep
    }

    /// The empty-tuple bucket also bounds daemon-only history; protected daemon
    /// active/recovery carriers do not consume its recent-history allowance.
    /// Fleet generations have an allowance of their own, so fleet changes
    /// never push the person's own generations out of the recent history.
    pub(super) fn prune(&mut self, now_ms: u64) {
        let protected = self.protected_generations();
        let mut keep = protected.clone();
        let tuples: BTreeSet<_> = self
            .generations
            .values()
            .flat_map(|e| e.tuples.iter().cloned())
            .collect();
        for tuple in tuples.into_iter().map(Some).chain(std::iter::once(None)) {
            // Recent generations seen so far: the person's own, and the fleet's.
            let mut recent = [0usize; 2];
            for (&id, entry) in self.generations.iter().rev() {
                let belongs = match &tuple {
                    Some(tuple) => entry.tuples.contains(tuple),
                    None => entry.tuples.is_empty(),
                };
                if !belongs || protected.contains(&id) {
                    continue;
                }
                let fleet = usize::from(
                    entry.generation.approval_channel == subc_config::ApprovalChannel::FleetRecord,
                );
                if recent[fleet] < RECENT_HISTORY_LIMIT {
                    keep.insert(id);
                }
                recent[fleet] += 1;
            }
        }
        let removed: Vec<_> = self
            .generations
            .keys()
            .copied()
            .filter(|id| !keep.contains(id))
            .collect();
        for id in removed {
            self.prune_generation(id, now_ms);
        }
    }

    pub(super) fn prune_oldest(&mut self, now_ms: u64) -> bool {
        let protected = self.protected_generations();
        let Some(id) = self
            .generations
            .keys()
            .copied()
            .find(|id| !protected.contains(id))
        else {
            return false;
        };
        self.prune_generation(id, now_ms);
        true
    }

    pub(super) fn prune_generation(&mut self, id: u64, now_ms: u64) {
        if let Some(entry) = self.generations.remove(&id) {
            self.pruned.insert(
                id,
                PrunedGeneration {
                    generation: id,
                    approval_channel: entry.generation.approval_channel,
                    plan_digest: entry.generation.plan_digest.clone(),
                    approval_id: entry.approval_id.clone(),
                    outcome: entry.outcome.clone(),
                    pruned_at_ms: now_ms,
                },
            );
        }
    }

    pub(super) fn rebase_proposal(&mut self) -> Result<bool, super::StoreError> {
        let old_diff = self
            .proposal
            .as_ref()
            .map(|p| &p.diff)
            .cloned()
            .unwrap_or_default();
        let Some(snapshot) = &self.observed else {
            self.proposal = None;
            return Ok(!old_diff.is_empty());
        };
        let keys: BTreeSet<_> = self.approved.keys().chain(snapshot.keys()).collect();
        let diff: BTreeMap<_, _> = keys
            .into_iter()
            .filter(|key| {
                !crate::config_gate::same_stored_input(
                    key,
                    self.approved.get(*key),
                    snapshot.get(*key),
                )
            })
            .map(|key| (key.clone(), snapshot.get(key).cloned()))
            .collect();
        let changed = old_diff != diff;
        self.proposal = if diff.is_empty() {
            None
        } else {
            Some(Proposal {
                base_revision: self.base_revision,
                snapshot_digest: subc_config::digest(
                    subc_config::PURPOSE_SNAPSHOT,
                    &serde_json::to_value(snapshot).map_err(super::StoreError::serialization)?,
                )
                .map_err(super::StoreError::serialization)?,
                diff,
            })
        };
        Ok(changed)
    }
}
