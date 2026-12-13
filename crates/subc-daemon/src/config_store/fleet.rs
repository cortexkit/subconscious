//! Publishing fleet setting rows and the generations they create.

use super::*;

/// The first daemon release that reads fleet setting rows and the
/// `fleet_record` approval channel.
pub(super) const FIRST_RELEASE_READING_FLEET_RECORD: &str = "0.64.13";

impl ConfigStore {
    /// The fleet rows of the loaded body, when they belong to a verified store.
    pub(crate) fn loaded_fleet_settings(&self) -> Option<&FleetSettings> {
        if matches!(
            self.state,
            StoreState::StoreMissing | StoreState::StoreUnverified
        ) {
            return None;
        }
        self.envelope.body.fleet_settings.as_ref()
    }

    /// Publish `fleet` as the complete fleet rows and, at the same commit
    /// point, one generation per entry. Each entry must be a fleet-record
    /// approval that carries the approved files unchanged: the approved
    /// snapshot and the observed proposal base stay as they are. Entries are
    /// allowed only on a stamped store; an unstamped store keeps rows only.
    pub(crate) fn commit_fleet_settings(
        &mut self,
        fleet: Option<FleetSettings>,
        entries: Vec<HistoryEntry>,
        now_ms: u64,
    ) -> Result<Vec<u64>, StoreError> {
        self.delivery_ready()?;
        let mut body = self.envelope.body.clone();
        body.fleet_settings = fleet;
        let mut ids = Vec::with_capacity(entries.len());
        if !entries.is_empty() {
            if self.state != StoreState::Stamped {
                return Err(StoreError::new(
                    StoreErrorCode::InvalidState,
                    "fleet generations need a stamped store",
                ));
            }
            for mut entry in entries {
                if entry.generation.approval_channel != ApprovalChannel::FleetRecord
                    || entry.kind != CommitKind::Approved
                    || entry.configuration != body.approved
                {
                    return Err(StoreError::new(
                        StoreErrorCode::InvalidState,
                        "not a fleet setting generation",
                    ));
                }
                let id = body.last_generation.checked_add(1).ok_or_else(|| {
                    StoreError::new(
                        StoreErrorCode::RevisionExhausted,
                        "generation ids exhausted",
                    )
                })?;
                entry.generation.id = id;
                entry.bind_project_bases(&body);
                entry.initialize_project_outcomes();
                for tuple in &entry.tuples {
                    let index = body
                        .versions
                        .iter()
                        .position(|(t, _)| t == tuple)
                        .unwrap_or_else(|| {
                            body.versions.push((tuple.clone(), Versions::default()));
                            body.versions.len() - 1
                        });
                    body.versions[index].1.pending = Some(id);
                }
                body.last_generation = id;
                if body.awaits_restart(&entry) {
                    body.daemon.awaiting_restart = Some(id);
                }
                body.generations.insert(id, entry);
                ids.push(id);
            }
            if body
                .min_daemon_version
                .as_deref()
                .is_none_or(|floor| version_below(floor, FIRST_RELEASE_READING_FLEET_RECORD))
            {
                body.min_daemon_version = Some(FIRST_RELEASE_READING_FLEET_RECORD.into());
            }
            body.base_revision =
                self.next_revision(self.envelope.integrity == IntegrityMode::Sealed, false)?;
            body.fail_projects_on_rejected_bases();
            let proposal_changed = body.rebase_proposal()?;
            body.prune(now_ms);
            self.publish(body, false, now_ms)?;
            if proposal_changed {
                self.proposal_activity();
            }
            return Ok(ids);
        }
        self.publish(body, false, now_ms)?;
        Ok(ids)
    }
}

/// Whether release `version` is older than `floor`. An unparsable recorded
/// floor is kept as it is.
pub(super) fn version_below(version: &str, floor: &str) -> bool {
    match (
        semver::Version::parse(version),
        semver::Version::parse(floor),
    ) {
        (Ok(version), Ok(floor)) => version < floor,
        _ => false,
    }
}
