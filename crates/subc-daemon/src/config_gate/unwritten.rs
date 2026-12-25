//! Approved edits that aren't in their settings file yet, because the write
//! failed or the service ended before it. The service writes them by itself.
//! Until then it doesn't ask a person to approve what such a file says: the
//! file lacks the approved values, so that question would be to undo them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::super::{approved_edits, capture::CapturedFile, capture_plan, GateSnapshot, Result};
use super::{edits, project_edits, OwnerState, RuntimeOwner};
use crate::config_store::{ProjectFileLayer, ProjectWriteBackIntent, StoreState};
use crate::control::upgrade_in_place::SettingsPermit;

fn write(
    path: &Path,
    approved: Option<&[u8]>,
    edits: &[approved_edits::ApprovedEdit],
) -> Result<()> {
    let disk = CapturedFile::open(path)?;
    let merged = approved_edits::merge(disk.bytes.as_deref(), approved, edits)?;
    if disk.bytes.as_deref().unwrap_or(b"{}\n") == merged.bytes {
        return Ok(());
    }
    edits::replace_file(path, &disk.state, &merged.bytes)
}

impl RuntimeOwner {
    /// Write what waits for the user's files. `planned` are the files of a plan
    /// that was approved just now. Returns the files that still can't be written.
    pub(super) fn write_user_files(
        &self,
        state: &mut OwnerState,
        planned: &[edits::WriteBack],
    ) -> BTreeSet<PathBuf> {
        let (store, body) = state.store.loaded_admission_state();
        let intents = if store == StoreState::Stamped {
            body.user_write_back.clone()
        } else {
            BTreeMap::new()
        };
        let mut written = BTreeSet::new();
        for file in planned {
            // The plan knows only its own edits, not those of an approval
            // before it that never reached the file.
            let whole = intents
                .get(&file.path)
                .is_none_or(|intent| intent.edits == file.edits);
            if whole && file.write_back().is_ok() {
                written.insert(file.path.clone());
            }
        }
        let mut unwritten = BTreeSet::new();
        for (path, intent) in &intents {
            if written.contains(path) {
                continue;
            }
            match write(
                path,
                edits::approved_file(body, &intent.module),
                &intent.edits,
            ) {
                Ok(()) => {
                    written.insert(path.clone());
                }
                Err(error) => {
                    // Later tries fail in the same way until somebody helps.
                    if planned.iter().any(|file| file.path == *path) {
                        tracing::warn!(path = %path.display(), code = %error.code, detail = %error.detail, "approved settings not written into their file yet");
                    }
                    unwritten.insert(path.clone());
                }
            }
        }
        written.retain(|path| intents.contains_key(path));
        if !written.is_empty() {
            if let Err(error) = state.store.end_user_write_backs(&written) {
                tracing::warn!(%error, "written settings files not recorded yet");
            }
        }
        unwritten
    }

    /// The user's files that still lack something approved, after another try.
    pub(crate) async fn retry_user_files(self: &Arc<Self>) -> Result<BTreeSet<PathBuf>> {
        self.on_blocking(|owner| {
            let mut state = owner.lock()?;
            let (store, body) = state.store.loaded_admission_state();
            if store != StoreState::Stamped || body.user_write_back.is_empty() {
                return Ok(BTreeSet::new());
            }
            let waiting = body.user_write_back.len();
            Self::check_authority(&mut state, false)?;
            let unwritten = owner.write_user_files(&mut state, &[]);
            drop(state);
            if unwritten.len() < waiting {
                owner.notify_delivery_changed();
            }
            Ok(unwritten)
        })
        .await
    }

    /// Write what was approved for the workspace files among `due`, before a
    /// person is asked to approve what they say. Returns those that nobody may be
    /// asked about now: they were written just now, or still can't be.
    pub(crate) async fn retry_workspace_files(
        self: &Arc<Self>,
        due: &BTreeSet<PathBuf>,
        settings: Option<SettingsPermit>,
    ) -> BTreeSet<PathBuf> {
        let wanted = due.clone();
        let intents = self
            .on_blocking(move |owner| {
                let mut state = owner.lock()?;
                let (store, body) = state.store.loaded_admission_state();
                if store != StoreState::Stamped
                    || !wanted
                        .iter()
                        .any(|path| body.project_write_back.contains_key(path))
                {
                    return Ok(BTreeMap::new());
                }
                Self::check_authority(&mut state, false)?;
                let body = state.store.body()?;
                let approved = GateSnapshot::from_store(&body.approved)?;
                Ok(body
                    .project_write_back
                    .iter()
                    .filter(|(path, intent)| {
                        let digest = subc_config::raw_digest(&intent.bytes);
                        wanted.contains(*path)
                            && matches!(intent.target.layer, ProjectFileLayer::Workspace { .. })
                            // Other settings may have been approved since then.
                            && approved
                                .inputs
                                .get(&capture_plan::file_key(&intent.target.module, path))
                                .is_some_and(|input| {
                                    input.state == capture_plan::file_input(Some(digest)).state
                                })
                    })
                    .map(|(path, intent)| (path.clone(), intent.clone()))
                    .collect::<BTreeMap<_, _>>())
            })
            .await
            .unwrap_or_default();
        if intents.is_empty() {
            return BTreeSet::new();
        }
        let scopes = project_edits::reconciliation_scopes(&intents);
        let mut held: BTreeSet<_> = intents.keys().cloned().collect();
        let Ok((_, revisions)) = self.capturer.projects.capture_batch(&scopes).await else {
            return held;
        };
        let revisions = Arc::new(revisions);
        for (path, intent) in intents {
            let result = self
                .write_workspace_file(&revisions, intent, settings.clone(), path.clone())
                .await;
            if let Err(error) = result {
                tracing::debug!(path = %path.display(), code = %error.code, detail = %error.detail, "approved settings not written into their workspace file yet");
                // Somebody changed the same settings in the file since. A person
                // decides about that change.
                if error.code == "config_changed_since_review" {
                    held.remove(&path);
                }
            }
        }
        held
    }

    async fn write_workspace_file(
        self: &Arc<Self>,
        revisions: &Arc<BTreeMap<String, super::super::project_registry::RegistryRevision>>,
        mut intent: ProjectWriteBackIntent,
        settings: Option<SettingsPermit>,
        path: PathBuf,
    ) -> Result<()> {
        if let Some(target) = revisions
            .get(&intent.target.module)
            .and_then(|revision| revision.same_workspace(&intent.target))
        {
            intent.target = target;
        }
        let generation = intent.generation;
        let revisions = revisions.clone();
        let job = self
            .on_blocking(move |owner| {
                owner.submit_project_write(&revisions, intent, settings, None)
            })
            .await?;
        let written = job.wait().await.map_err(super::GateError::from)??;
        self.record_project_write(path, generation, written).await
    }
}
