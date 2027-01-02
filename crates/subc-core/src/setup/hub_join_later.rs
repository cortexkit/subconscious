use std::{
    fs,
    path::{Path, PathBuf},
};

use subc_daemon::hub_join_later::{Retry, FILE};

use super::{file_modes::SyncedTemporary, install_lock::InstallHold, upgrade::current_manifest};

pub fn take_lock() -> Result<Option<InstallHold>, String> {
    InstallHold::take_if_free(&current_manifest()?, "ck setup join")
}

pub struct Later {
    path: PathBuf,
    existing: Option<Retry>,
}

impl Later {
    /// A record that is too old or can't be read is removed and counts as none.
    /// Only call while holding the install lock.
    pub fn read(now: u64) -> Result<Self, String> {
        let path = current_manifest()?.with_file_name(FILE);
        let existing = match Retry::read(&path) {
            Ok(Some(record)) if !record.expired(now) => Some(record),
            Ok(None) => None,
            Ok(Some(_)) | Err(_) => {
                remove(&path)?;
                None
            }
        };
        Ok(Self { path, existing })
    }

    pub fn retry(&self) -> Option<&Retry> {
        self.existing.as_ref()
    }

    pub fn set(
        &self,
        enrollment: &subc_daemon::hub_join_later::Enrollment,
        now: u64,
        not_before: Option<u64>,
    ) -> Result<bool, String> {
        if self
            .existing
            .as_ref()
            .is_some_and(|record| record.belongs_to(enrollment))
        {
            // A retry must not reset the clock that bounds how long we retry.
            return Ok(true);
        }
        let bytes = serde_json::to_vec(&Retry::new(enrollment.clone(), now, not_before))
            .map_err(|error| error.to_string())?;
        SyncedTemporary::write_private(&self.path, &bytes)?
            .replace(&self.path)
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    pub fn clear(&self) -> Result<(), String> {
        remove(&self.path)
    }
}

pub(super) fn remove_from(data_dir: &Path) -> Result<(), String> {
    remove(&data_dir.join(FILE))
}

fn remove(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Could not remove the note to connect this computer later: {error}"
        )),
    }
}
