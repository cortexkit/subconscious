//! Additive metadata for an upgrade in the placement journal.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::journal::Owner;

/// Older ck reads the journal without this file. Its revert restores journaled
/// files and snapshots only, not the inventory rows or other sidecar steps.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UpdateMetadata {
    pub title: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) legacy: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) fleet: bool,
    pub owner: Option<Owner>,
    pub finished_ms: Option<u64>,
    pub install_transaction: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) unbacked: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) unbacked_committed: bool,
    #[serde(default)]
    pub modules: Vec<String>,
    /// Stable component labels from the update plan, not display names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) parts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kept_app: Option<KeptApp>,
    #[serde(default)]
    pub health: BTreeMap<String, Observation>,
    /// The modules that didn't run or reported a failure before the update. `None`
    /// means that nobody knows: an older `ck` made the update, or the service
    /// didn't answer then. An empty set says that every module was well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub down_before: Option<BTreeSet<String>>,
    /// The modules that ran but were already not ready in the catalog before the update.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) not_ready_before: BTreeSet<String>,
    /// Declared stores whose damage was established by the upgrade itself.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) damaged_stores: BTreeMap<String, BTreeSet<String>>,
    /// Damage seen without a pre-update copy also needs the module's diagnosis.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) damaged_stores_after_start: BTreeMap<String, BTreeSet<String>>,
    /// Modules the catalog says aren't ready now, which may have worked before the update.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) newly_not_ready: BTreeSet<String>,
    /// How long the service was seen running since the update.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) seen_running_ms: u64,
    /// The newest look at which the service answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_look: Option<Look>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) native_stores: BTreeMap<String, NativeStores>,
    pub close_reason: Option<String>,
    pub closed_ms: Option<u64>,
    #[serde(default)]
    pub changes: Vec<Change>,
    /// One-based sidecar changes restored by undo. Legacy steps also have journal marks.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub undo_done: BTreeSet<usize>,
}

/// A version this update downloaded for placement outside the update itself.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct KeptApp {
    pub(crate) version: String,
    pub(crate) archive_sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct NativeStores {
    pub folder: PathBuf,
    /// SQLite store format numbers, keyed by path from the module folder.
    pub formats: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub named_formats: BTreeMap<String, u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StoreAnchor {
    pub(crate) target: PathBuf,
    parent: PathBuf,
    volume: u64,
    id: [u8; 16],
    /// The start of the computer that `volume` belongs to. macOS, and some Linux
    /// file systems, number their volumes anew at every start, so the number
    /// says nothing about another one. `ck` up to 0.25.83 didn't write this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<String>,
}

impl StoreAnchor {
    pub(crate) fn capture(target: &Path) -> Result<Self, String> {
        for parent in target.ancestors().skip(1) {
            let Some(_) = super::journal::paths::info(parent)? else {
                continue;
            };
            let (volume, id) = directory_identity(parent)?;
            return Ok(Self {
                target: target.into(),
                parent: parent.into(),
                volume,
                id,
                boot: super::journal::owner::boot().ok().flatten(),
            });
        }
        Err(format!("{} has no existing parent", target.display()))
    }

    pub(crate) fn verify(&self, target: &Path) -> Result<(), String> {
        let (volume, id) = directory_identity(&self.parent)?;
        if !super::journal::paths::same_path(&self.target, target)
            || !target.starts_with(&self.parent)
            || id != self.id
            || (volume != self.volume && !self.volume_was_renumbered())
        {
            return Err(format!(
                "Store location changed since capture: {}",
                target.display()
            ));
        }
        Ok(())
    }

    /// Whether the computer may have started since the capture, so that the
    /// same volume can have another number now. Windows keeps its numbers.
    fn volume_was_renumbered(&self) -> bool {
        cfg!(unix)
            && super::journal::owner::boot().is_ok_and(|now| now.is_some() && now != self.boot)
    }
}

fn directory_identity(path: &Path) -> Result<(u64, [u8; 16]), String> {
    let at = |error: &dyn std::fmt::Display| format!("{}: {error}", path.display());
    let dir = subc_os::open_directory_nofollow_all(path).map_err(|error| at(&error))?;
    let identity = subc_os::retained_file_identity(&dir).map_err(|error| at(&error))?;
    #[cfg(unix)]
    {
        let mut id = [0; 16];
        id[..8].copy_from_slice(&identity.inode.to_le_bytes());
        Ok((identity.device, id))
    }
    #[cfg(windows)]
    Ok((identity.volume_serial_number, identity.file_id))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Observation {
    pub status: Health,
    pub sampled_ms: u64,
    pub first_unhealthy_ms: Option<u64>,
    /// The module didn't run or reported a failure at the last look that found
    /// something out. A record without this field doesn't know of that: the module
    /// was well, was only degraded, or an older ck looked, which didn't say.
    #[serde(default, skip_serializing_if = "is_false")]
    pub failing: bool,
    /// The update has changed the module's data, and the old version that is back
    /// can't use it. That is worse than whatever the module had before.
    #[serde(default, skip_serializing_if = "is_false")]
    pub data_changed: bool,
    /// How long the module was seen healthy since the update.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub healthy_ms: u64,
}

/// When a look happened, by the time since the computer started. That includes
/// sleep, and setting the clock doesn't change it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Look {
    pub boot: Option<String>,
    pub uptime_ms: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Health {
    Healthy,
    Unhealthy,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Change {
    pub transaction: Option<String>,
    pub state: ChangeState,
    #[serde(flatten)]
    pub action: ChangeAction,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChangeState {
    Planned,
    Done,
    Undone,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ChangeAction {
    Journal {
        index: usize,
    },
    Snapshot {
        index: usize,
        captured_ms: u64,
        module: String,
    },
    Inventory {
        row_kind: String,
        path: PathBuf,
        before: Option<Value>,
        after: Option<Value>,
    },
    AbsentStore {
        data_folder: PathBuf,
        relative: String,
        module: String,
        captured_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<StoreAnchor>,
    },
    AbsentFile {
        path: PathBuf,
        after_sha256: String,
    },
    Symlink {
        path: PathBuf,
        before: Option<PathBuf>,
        after: Option<PathBuf>,
    },
    ReleaseIndex {
        before: Option<PathBuf>,
        after: PathBuf,
        backup: Option<PathBuf>,
    },
    Restart {
        module: String,
    },
}

impl Observation {
    /// The module was `status` at `sampled_ms`, which nobody has looked at before.
    pub(crate) fn first(status: Health, sampled_ms: u64) -> Self {
        Self {
            status,
            sampled_ms,
            first_unhealthy_ms: None,
            failing: false,
            data_changed: false,
            healthy_ms: 0,
        }
    }
}

impl UpdateMetadata {
    pub fn new(title: String, owner: Option<Owner>) -> Self {
        Self {
            title,
            legacy: false,
            fleet: false,
            owner,
            finished_ms: None,
            install_transaction: None,
            unbacked: false,
            unbacked_committed: false,
            modules: Vec::new(),
            parts: Vec::new(),
            kept_app: None,
            health: BTreeMap::new(),
            down_before: None,
            not_ready_before: BTreeSet::new(),
            damaged_stores: BTreeMap::new(),
            damaged_stores_after_start: BTreeMap::new(),
            newly_not_ready: BTreeSet::new(),
            seen_running_ms: 0,
            last_look: None,
            native_stores: BTreeMap::new(),
            close_reason: None,
            closed_ms: None,
            changes: Vec::new(),
            undo_done: BTreeSet::new(),
        }
    }

    /// A legacy record's finish time was assigned when cleanup first saw it.
    pub(crate) fn recorded_finish(&self) -> Option<u64> {
        self.finished_ms.filter(|_| !self.legacy)
    }

    /// Whether `module` was better off before the update than it is while it
    /// fails. `None` if nobody knows.
    pub(crate) fn was_better(&self, module: &str) -> Option<bool> {
        let lost_its_data = |sample: &Observation| sample.data_changed;
        if self.health.get(module).is_some_and(lost_its_data) {
            return Some(true);
        }
        self.down_before.as_ref().map(|down| !down.contains(module))
    }

    pub fn read(directory: &Path) -> Result<Option<Self>, String> {
        use std::io::Read;
        let path = directory.join("update.json");
        let mut file = match subc_os::open_regular_nofollow(&path) {
            Ok(file) => file,
            Err(subc_os::OpenRegularError::Io(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        serde_json::from_slice(&data)
            .map(Some)
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    /// The caller holds the placement journal lock when updating a published record.
    pub fn write(&self, directory: &Path) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        crate::setup::write_update_metadata(&directory.join("update.json"), &data)
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[cfg(test)]
mod anchor_tests {
    use super::StoreAnchor;

    fn anchor() -> (tempfile::TempDir, std::path::PathBuf, StoreAnchor) {
        let home = tempfile::tempdir().unwrap();
        let target = home.path().canonicalize().unwrap().join("module/store.db");
        std::fs::create_dir(target.parent().unwrap()).unwrap();
        let anchor = StoreAnchor::capture(&target).unwrap();
        (home, target, anchor)
    }

    /// A Mac that was restarted after an update gave its volume another number,
    /// and the undo refused: "Store location changed since capture".
    #[cfg(unix)]
    #[test]
    fn a_restart_that_renumbers_the_volume_does_not_move_a_store() {
        let (_home, target, mut anchor) = anchor();
        anchor.verify(&target).unwrap();
        assert!(anchor.boot.is_some());
        anchor.volume += 4;
        // The same start of the computer: that's another volume.
        assert!(anchor.verify(&target).is_err());
        anchor.boot = Some("an earlier start".into());
        anchor.verify(&target).unwrap();
        // Written by an older ck, which didn't say which start it was.
        anchor.boot = None;
        anchor.verify(&target).unwrap();
    }

    #[test]
    fn another_folder_at_the_same_path_is_refused_after_a_restart_too() {
        let (_home, target, mut anchor) = anchor();
        anchor.boot = Some("an earlier start".into());
        let folder = target.parent().unwrap();
        std::fs::rename(folder, folder.with_extension("old")).unwrap();
        std::fs::create_dir(folder).unwrap();
        assert!(anchor.verify(&target).is_err());
    }
}
