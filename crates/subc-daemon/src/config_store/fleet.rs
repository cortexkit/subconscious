//! Publishing fleet setting rows and the generations they create.

use super::*;

/// The first daemon release with fleet settings: it reads fleet setting rows
/// and the `fleet_record` approval channel, and merges a marked setting as
/// one unit.
pub(super) const FIRST_RELEASE_READING_FLEET_RECORD: &str = "0.66.0";

/// The most bytes fleet settings may take in the store: their rows, the fleet
/// generations the store still keeps and the summaries of pruned fleet
/// generations, each counted as encoded. The rest of the store's 64 MiB stays
/// for this computer's own settings history.
///
/// Fleet values copied into the person's own generations (a view that merges
/// the fleet layer) are not counted: they can't be dropped without dropping
/// the person's own history. They are bounded anyway: each copy is at most
/// the module's fleet document, which the 8 MiB row limit bounds, and the
/// person's recent history is at most `RECENT_HISTORY_LIMIT` generations per
/// tuple.
pub(crate) const MAX_FLEET_STORE_BYTES: usize = 24 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    /// A lower fleet share for tests, which can't easily fill 24 MiB.
    pub(crate) static FLEET_STORE_BYTES_FOR_TEST: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

fn fleet_share_limit() -> usize {
    #[cfg(test)]
    if let Some(limit) = FLEET_STORE_BYTES_FOR_TEST.with(std::cell::Cell::get) {
        return limit;
    }
    MAX_FLEET_STORE_BYTES
}

/// The bytes fleet settings take in `body`.
fn fleet_share(body: &StoreBody) -> usize {
    let encoded =
        |bytes: serde_json::Result<Vec<u8>>| bytes.map_or(usize::MAX / 2, |bytes| bytes.len());
    let rows = body
        .fleet_settings
        .as_ref()
        .map_or(0, |rows| encoded(serde_json::to_vec(rows)));
    let summaries = body
        .pruned
        .values()
        .filter(|pruned| pruned.approval_channel == ApprovalChannel::FleetRecord)
        .map(|pruned| encoded(serde_json::to_vec(pruned)))
        .fold(rows, usize::saturating_add);
    body.generations
        .values()
        .filter(|entry| entry.generation.approval_channel == ApprovalChannel::FleetRecord)
        .map(|entry| encoded(serde_json::to_vec(entry)))
        .fold(summaries, usize::saturating_add)
}

/// Keep fleet settings within their share of the store by dropping the
/// oldest summaries of pruned fleet generations, then the oldest fleet
/// generations the store doesn't need to keep. When the share still doesn't
/// fit, the publication is refused and nothing changes.
pub(super) fn fit_fleet_share(body: &mut StoreBody, now_ms: u64) -> Result<(), StoreError> {
    let limit = fleet_share_limit();
    while fleet_share(body) > limit {
        let summary = body
            .pruned
            .iter()
            .find(|(_, pruned)| pruned.approval_channel == ApprovalChannel::FleetRecord)
            .map(|(id, _)| *id);
        if let Some(id) = summary {
            body.pruned.remove(&id);
            continue;
        }
        let protected = body.protected_generations();
        let oldest = body
            .generations
            .iter()
            .find(|(id, entry)| {
                entry.generation.approval_channel == ApprovalChannel::FleetRecord
                    && !protected.contains(id)
            })
            .map(|(id, _)| *id);
        match oldest {
            Some(id) => body.prune_generation(id, now_ms),
            None => {
                return Err(StoreError::new(
                    StoreErrorCode::StoreTooLarge,
                    format!("fleet settings would take more than their {limit} bytes of the store"),
                ))
            }
        }
    }
    Ok(())
}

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
        // An older daemon would drop held rows (and tombstones) on its next
        // write, and a row whose signer was removed since can't be verified
        // again. So any held fleet state, not only a fleet generation, raises
        // the version floor.
        let holds_rows = fleet
            .as_ref()
            .is_some_and(|fleet| !fleet.rows.is_empty() || !fleet.tombstones.is_empty());
        body.fleet_settings = fleet;
        if let Some(floor) = (holds_rows || !entries.is_empty())
            .then_some(FIRST_RELEASE_READING_FLEET_RECORD)
            .filter(|floor| {
                body.min_daemon_version
                    .as_deref()
                    .is_none_or(|current| version_below(current, floor))
            })
        {
            body.min_daemon_version = Some(floor.into());
        }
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
            body.base_revision =
                self.next_revision(self.envelope.integrity == IntegrityMode::Sealed, false)?;
            body.fail_projects_on_rejected_bases();
            let proposal_changed = body.rebase_proposal()?;
            body.prune(now_ms);
            fit_fleet_share(&mut body, now_ms)?;
            self.publish(body, false, now_ms)?;
            if proposal_changed {
                self.proposal_activity();
            }
            return Ok(ids);
        }
        fit_fleet_share(&mut body, now_ms)?;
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
