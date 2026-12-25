//! With settings approval on, the provider declarations of a genuine CortexKit
//! release count as approved with it: the person approved updates from
//! CortexKit. The spawn's mark carries them (`mark.rs`). This records them in
//! the approved store with the release as their source, so that the history
//! names them.

use super::*;
use crate::config_gate::GateSnapshot;
use crate::config_store::{CommitKind, HistoryEntry};
use crate::spawn_authority::SpawnAuthorityRecord;

/// Record the declarations that the marked release `spawn` got, once, when
/// they differ from those of the release before it.
pub(super) fn record(state: &mut OwnerGuard<'_>, spawn: &SpawnAuthorityRecord) -> Result<()> {
    if state.store.loaded_admission_state().0 != StoreState::Stamped {
        return Ok(());
    }
    let Some(declared) = spawn.unrecorded_release_declarations() else {
        return Ok(());
    };
    let module = spawn.module_id();
    let body = state.checked_body()?;
    let recorded = body.releases.modules.get(module);
    if recorded.is_some_and(|releases| releases.declarations == declared.digests)
        || recorded.is_none() && declared.digests.is_empty()
    {
        spawn.note_declarations_recorded();
        return Ok(());
    }
    let mut records = body.releases.clone();
    let releases = records.modules.entry(module.to_owned()).or_default();
    releases.declarations = declared.digests;
    let mut changeset = Changeset::new();
    changeset.launch_manifests.insert(
        module.to_owned(),
        serde_json::json!({
            "origin": "release",
            "release": declared.release,
            "provider_declarations": declared.entries,
        }),
    );
    let digest =
        subc_config::raw_digest(&serde_json::to_vec(&changeset).map_err(GateError::invalid)?);
    let approved = body.approved.clone();
    let observed = body.observed.clone().unwrap_or_else(|| approved.clone());
    let inputs = GateSnapshot::from_store(&approved)?.read_set(&BTreeSet::from([module.into()]))?;
    let entry = HistoryEntry {
        generation: subc_config::Generation::new(
            0,
            subc_config::ApprovalChannel::Release,
            digest,
            inputs,
            changeset,
        ),
        kind: CommitKind::DeclarationApproval,
        approval_id: format!("CortexKit release: {}", declared.release),
        outcome: "approved".into(),
        tuples: BTreeSet::new(),
        project_outcomes: BTreeMap::new(),
        configuration: approved.clone(),
        delivery: None,
    };
    state
        .store
        .commit_admitted_programs(entry, approved, observed, module, records)?;
    spawn.note_declarations_recorded();
    Ok(())
}
