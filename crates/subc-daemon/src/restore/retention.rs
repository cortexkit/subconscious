//! Deletes what restores set aside, once nobody can ask for it any more.

use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use serde::{Deserialize, Serialize};

use super::Records;
use crate::config_gate::runtime::RuntimeOwner;

mod remove;
#[cfg(test)]
mod tests;

pub(super) const DAY_MS: u64 = 24 * 60 * 60 * 1000;
pub(super) const RETENTION_MS: u64 = 30 * DAY_MS;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) struct Age {
    pub(super) looked_at_ms: u64,
    pub(super) elapsed_ms: u64,
}

impl Age {
    pub(super) fn new(now_ms: u64) -> Self {
        Self {
            looked_at_ms: now_ms,
            elapsed_ms: 0,
        }
    }

    pub(super) fn look(&mut self, now_ms: u64) {
        // A bad clock must not spend an entire undo window in one look.
        let delta = now_ms.saturating_sub(self.looked_at_ms).min(DAY_MS);
        self.elapsed_ms = self.elapsed_ms.saturating_add(delta);
        self.looked_at_ms = now_ms;
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) struct CleanupAge {
    pub(super) age: Age,
    pub(super) wait_ms: u64,
}

/// The folders below one run's `undo` that the restore itself used. They are
/// known by what they are and not by their names, because another folder can end
/// up under a name.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct UndoFolders {
    pub(super) folders: BTreeSet<String>,
    /// None while the run can still be taken back.
    pub(super) cleanup: Option<CleanupAge>,
}

/// What [`identity`] gives, without following a link to the folder.
#[cfg(test)]
pub(super) fn folder_id(folder: &std::path::Path) -> Option<String> {
    identity(&subc_os::open_directory_nofollow_all(folder).ok()?)
}

/// How a folder is known again, also after a restart of the computer.
pub(super) fn identity(folder: &std::fs::File) -> Option<String> {
    let id = subc_os::retained_file_identity(folder).ok()?;
    // Unix gives a disk another device number when it is attached in another
    // order, so the number of the file goes with the time it was made instead:
    // a later folder can get the same number again.
    #[cfg(unix)]
    let (made, file) = {
        let made = folder.metadata().ok()?.created().ok();
        let made = made.and_then(|made| made.duration_since(std::time::UNIX_EPOCH).ok());
        (made.map_or(0, |made| made.as_nanos()), id.inode)
    };
    #[cfg(windows)]
    let (made, file) = (id.volume_serial_number, u128::from_le_bytes(id.file_id));
    Some(format!("{made:x}:{file:x}"))
}

impl Records {
    fn due(&self) -> Vec<(String, BTreeSet<String>)> {
        self.undo_folders
            .iter()
            .filter(|(run, undo)| {
                !self.runs.contains_key(*run)
                    && undo
                        .cleanup
                        .is_some_and(|clock| clock.age.elapsed_ms >= clock.wait_ms)
            })
            .map(|(run, undo)| (run.clone(), undo.folders.clone()))
            .collect()
    }
}

pub(crate) struct UndoCleanup {
    owner: Arc<RuntimeOwner>,
    root: PathBuf,
}

impl UndoCleanup {
    pub(crate) fn new(owner: Arc<RuntimeOwner>, root: PathBuf) -> Self {
        Self { owner, root }
    }

    pub(crate) async fn run(self: &Arc<Self>) {
        let cleanup = Arc::clone(self);
        if tokio::task::spawn_blocking(move || cleanup.remove_expired())
            .await
            .is_err()
        {
            tracing::warn!("Restore undo cleanup did not finish; it will retry.");
        }
    }

    fn remove_expired(&self) {
        let Ok(due) = self.owner.read_restore(|records| Ok(records.due())) else {
            tracing::warn!("Restore undo cleanup could not read the service record.");
            return;
        };
        for (run, folders) in due {
            let restores = match super::paths::restores(&self.root) {
                Ok(restores) => restores,
                Err(_) => {
                    tracing::warn!(
                        run,
                        "Restore undo cleanup could not find its folder; it will retry."
                    );
                    continue;
                }
            };
            match remove::known_folders(&restores, &run, &folders) {
                Ok(0) => (),
                // No restore put these there, so they stay for good.
                Ok(unknown) => {
                    tracing::warn!(
                        run,
                        unknown,
                        "Restore undo cleanup left folders that it doesn't know."
                    );
                }
                Err(error) => {
                    // Paths can contain user names. The run id and error kind are enough.
                    tracing::warn!(run, kind = ?error.kind(), "Restore undo folders could not be removed; it will retry.");
                    continue;
                }
            }
            if self
                .owner
                .edit_restore(|records| {
                    records.undo_folders.remove(&run);
                    Ok(())
                })
                .is_err()
            {
                tracing::warn!(
                    run,
                    "Restore undo cleanup could not record the removal; it will retry."
                );
            }
        }
    }
}
