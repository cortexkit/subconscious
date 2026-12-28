//! What the approved store remembers about CortexKit's releases, so that
//! neither a restart nor an older list put back on disk lets an old program in.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use subc_config::ApprovalChannel;

use super::{
    fleet::version_below, CommitKind, ConfigStore, DueSettings, ReleaseSettings, Snapshot,
    StoreBody, StoreError, StoreState,
};
use crate::config_gate::InputKey;

/// Earlier daemons refuse the programs that a release generation admitted and
/// would drop these records on their next write.
pub(super) const FIRST_RELEASE_READING_RELEASES: &str = "0.70.0";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReleaseRecords {
    /// `generated_at_ms` of the newest signed release list this daemon read.
    pub newest_list_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub modules: BTreeMap<String, ModuleReleases>,
}

impl ReleaseRecords {
    pub(super) fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ModuleReleases {
    /// The highest version approved for this module, by component. One module
    /// can start programs of two components, for example its own bundle in a
    /// script runner of CortexKit.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub floors: BTreeMap<String, String>,
    /// The programs that the last update replaced. They may come back once,
    /// so that an update can be undone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<ReplacedPrograms>,
    /// The newest programs a release generation admitted. They count from that
    /// generation on, whichever settings the module has activated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted: Option<AdmittedPrograms>,
    /// What the approved settings keep from before the release they came with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<ReleaseSettings>,
    /// The same for the declaration before that release, for its undo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_before: Option<ReleaseSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_due: Option<DueSettings>,
    /// The digest of each provider declaration that counted as approved with
    /// the last release that ran, by provider. A program that isn't a release
    /// gets nothing from them; those that a person approved are kept apart, in
    /// [`StoreBody::approved_declarations`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub declarations: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReplacedPrograms {
    pub programs: Snapshot,
    /// What our signed lists said about each file while one of them still
    /// named it, by input key. Lists of old versions are deleted some time.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub releases: BTreeMap<String, RecordedRelease>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RecordedRelease {
    pub component: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AdmittedPrograms {
    pub generation: u64,
    pub programs: Snapshot,
}

/// Every program file of a stored snapshot, with the module it belongs to.
pub(crate) fn program_keys(
    snapshot: &Snapshot,
) -> impl Iterator<Item = (String, &subc_config::RecordedValue)> {
    snapshot.iter().filter_map(|(key, value)| {
        // Most inputs are settings, and parsing each of their keys takes time.
        if !key.contains("Program") {
            return None;
        }
        match serde_json::from_str(key).ok()? {
            InputKey::Program { module, .. } => Some((module, value)),
            _ => None,
        }
    })
}

/// The program files of a stored snapshot, by module.
fn stored_programs(snapshot: &Snapshot) -> BTreeMap<String, Snapshot> {
    let mut modules = BTreeMap::<_, Snapshot>::new();
    for (key, value) in snapshot {
        if let Ok(InputKey::Program { module, .. }) = serde_json::from_str(key) {
            modules
                .entry(module)
                .or_default()
                .insert(key.clone(), value.clone());
        }
    }
    modules
}

pub(crate) fn same_stored_programs(old: &Snapshot, new: &Snapshot) -> bool {
    old.len() == new.len()
        && old.iter().all(|(key, value)| {
            crate::config_gate::same_stored_input(key, Some(value), new.get(key))
        })
}

impl StoreBody {
    /// The program files a start of `module` is compared with when a release
    /// was admitted after `generation`, the settings in force for the module.
    pub(crate) fn admitted_after(&self, module: &str, generation: u64) -> Option<&Snapshot> {
        self.releases
            .modules
            .get(module)?
            .admitted
            .as_ref()
            .filter(|admitted| admitted.generation > generation)
            .map(|admitted| &admitted.programs)
    }

    /// Follow a commit that replaces the approved snapshot. Called before the
    /// new one is stored. A release generation keeps these records itself.
    pub(super) fn note_replaced_programs(&mut self, kind: CommitKind, next: &Snapshot) {
        if matches!(kind, CommitKind::Stamp | CommitKind::Unstamp) {
            // Without settings approval any program may run, so nothing that
            // happened before says what an update replaced. The floors stay.
            for releases in self.releases.modules.values_mut() {
                releases.previous = None;
                releases.admitted = None;
                releases.settings_due = None;
            }
            return;
        }
        let next = stored_programs(next);
        for (module, old) in stored_programs(&self.approved) {
            if next
                .get(&module)
                .is_some_and(|new| !same_stored_programs(&old, new))
            {
                let releases = self.releases.modules.entry(module).or_default();
                releases.previous = Some(ReplacedPrograms {
                    programs: old,
                    releases: BTreeMap::new(),
                });
                releases.settings_due = None;
            }
        }
    }

    pub(super) fn raise_version_floor(&mut self, floor: &str) {
        if self
            .min_daemon_version
            .as_deref()
            .is_none_or(|current| version_below(current, floor))
        {
            self.min_daemon_version = Some(floor.into());
        }
    }
}

impl ConfigStore {
    /// Remember newer facts from our release lists. This approves nothing.
    pub(crate) fn record_releases(&mut self, releases: ReleaseRecords) -> Result<(), StoreError> {
        self.delivery_ready()?;
        if self.state != StoreState::Stamped || self.envelope.body.releases == releases {
            return Ok(());
        }
        let mut body = self.envelope.body.clone();
        body.releases = releases;
        self.publish(body, false, super::wall_time_ms())
    }

    /// Commit a generation that the daemon admitted without a person: a
    /// genuine release, its settings or its declarations, or on a development
    /// daemon a placed build. `records` are the release records after it. The
    /// commit fills in the number of a release generation of `module`.
    pub(crate) fn commit_admitted_programs(
        &mut self,
        entry: super::HistoryEntry,
        approved: impl Into<super::StoredSnapshot>,
        observed: impl Into<super::StoredSnapshot>,
        module: &str,
        records: ReleaseRecords,
    ) -> Result<u64, StoreError> {
        self.commit_release_batch(entry, approved, observed, &[module], records)
    }

    /// Publish all program replacements and their admission markers together.
    pub(crate) fn commit_release_batch(
        &mut self,
        entry: super::HistoryEntry,
        approved: impl Into<super::StoredSnapshot>,
        observed: impl Into<super::StoredSnapshot>,
        modules: &[&str],
        records: ReleaseRecords,
    ) -> Result<u64, StoreError> {
        debug_assert!(matches!(
            entry.generation.approval_channel,
            ApprovalChannel::Release | ApprovalChannel::DevelopmentPlacement
        ));
        self.commit(
            entry,
            approved.into(),
            observed.into(),
            super::ApprovedFiles::default(),
            super::wall_time_ms(),
            Some((modules, records)),
        )
    }
}
