//! This file grants no authority to restore anything. It keeps modules with
//! unfinished data changes stopped if the approved settings record is lost.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::File,
    io::{ErrorKind, Read as _, Write as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use subc_os::{open_directory_nofollow_all, open_single_link_file_nofollow_at, RetainedTempFile};

use super::{paths, Records, Result, UNAVAILABLE};

const FILE: &str = "unfinished.json";
const MAX_BYTES: u64 = 256 * 1024;
pub(crate) use subc_control::stopped_codes::RESTORE_RECORD_LOST as LOST;
const UNREADABLE: super::Refusal = super::Refusal::new(
    "restore_unavailable",
    "The service can't read restores/unfinished.json in CortexKit's data folder, its list of restores that were cut off. If none was cut off, move that file away and restart CortexKit.",
);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Marker {
    pub(super) run: String,
    pub(super) opening: u64,
}

pub(super) struct Unfinished {
    root: Option<PathBuf>,
    /// An error if the file is there but can't be read. Then no restore starts, but every
    /// module does and updates go on: the file only counts when the settings record is lost
    /// as well, and a computer must not stand still for one damaged file.
    entries: Result<BTreeMap<String, Marker>>,
}

impl Unfinished {
    pub(super) fn load(root: Option<PathBuf>) -> Self {
        let entries = root.as_deref().map_or_else(|| Ok(BTreeMap::new()), read);
        if entries.is_err() {
            tracing::warn!(
                "restores/{FILE} in CortexKit's data folder can't be read; no restore can start"
            );
        }
        Self { root, entries }
    }

    pub(super) fn orphan(&self, records: &Records, module: &str) -> Option<Marker> {
        self.entries
            .as_ref()
            .ok()?
            .get(module)
            .filter(|marker| !records.knows(module, marker))
            .cloned()
    }

    pub(super) fn blocks(&self, records: &Records) -> bool {
        self.entries.as_ref().is_ok_and(|entries| {
            entries
                .iter()
                .any(|(module, marker)| !records.knows(module, marker))
        })
    }

    /// The modules with a mark whose restore the service has no record of.
    pub(super) fn orphans(&self, records: &Records) -> Result<BTreeSet<String>> {
        let entries = self.entries.as_ref().map_err(|_| UNREADABLE)?;
        Ok(entries
            .iter()
            .filter(|(module, marker)| !records.knows(module, marker))
            .map(|(module, _)| module.clone())
            .collect())
    }

    /// For a service that has no record to compare with. Here an unreadable file counts,
    /// because nothing else is left that could say it.
    pub(super) fn may_have_any(&self) -> bool {
        self.entries
            .as_ref()
            .map_or(true, |entries| !entries.is_empty())
    }

    pub(super) fn describe(&self, module: &str, marker: &Marker) -> Option<String> {
        let folder = paths::Folders::new(self.root.as_deref()?, &marker.run)
            .ok()?
            .undo(module);
        Some(format!("A restore of {module} was cut off, and CortexKit has lost its record. Its data here may be half from the backup. The data from before lies in {}.", folder.display()))
    }

    pub(super) fn before(&mut self, records: &Records) -> Result<()> {
        let Some((module, marker)) = records.data_opening() else {
            return Ok(());
        };
        self.allow_opening(records, &module)?;
        self.edit(|entries| {
            entries.insert(module, marker);
        })
    }

    pub(super) fn allow_opening(&self, records: &Records, module: &str) -> Result<()> {
        if self.orphan(records, module).is_some() {
            return Err(super::Refusal::new(
                LOST,
                "The module is held because CortexKit has lost the record of an earlier restore.",
            ));
        }
        if self.entries.is_err() {
            return Err(UNREADABLE);
        }
        Ok(())
    }

    pub(super) fn after(&mut self, records: &Records) -> Result<()> {
        self.edit(|entries| entries.retain(|module, marker| !records.closed_whole(module, marker)))
    }

    pub(super) fn release(
        &mut self,
        records: &Records,
        module: &str,
        expected: &Marker,
    ) -> Result<()> {
        if self.orphan(records, module).as_ref() != Some(expected) {
            return Err(UNAVAILABLE);
        }
        self.edit(|entries| {
            entries.remove(module);
        })
    }

    fn edit(&mut self, change: impl FnOnce(&mut BTreeMap<String, Marker>)) -> Result<()> {
        let Some(root) = self.root.as_deref() else {
            return Ok(());
        };
        let existing = self.entries.as_ref().map_err(|_| UNREADABLE)?;
        let mut next = existing.clone();
        change(&mut next);
        if next == *existing {
            return Ok(());
        }
        let dir = open_dir(root)?.ok_or(UNAVAILABLE)?;
        let mut stage = RetainedTempFile::create(&dir).map_err(|_| UNAVAILABLE)?;
        let data = serde_json::to_vec(&next).map_err(|_| UNAVAILABLE)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(UNAVAILABLE);
        }
        stage.file_mut().write_all(&data).map_err(|_| UNAVAILABLE)?;
        let name = OsStr::new(FILE);
        match open_single_link_file_nofollow_at(&dir, name).map_err(|_| UNAVAILABLE)? {
            Some(file) => stage.replace(name, &file),
            // Preserve the private staging permissions when publishing the first file.
            None => stage.publish_restored(name, None, None),
        }
        .map_err(|_| UNAVAILABLE)?;
        self.entries = Ok(next);
        Ok(())
    }
}

fn open_dir(root: &Path) -> Result<Option<File>> {
    match root.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNAVAILABLE),
        Ok(_) => (),
    }
    match open_directory_nofollow_all(&paths::restores(root)?) {
        Ok(dir) => Ok(Some(dir)),
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == ErrorKind::NotFound => {
            Ok(None)
        }
        Err(_) => Err(UNAVAILABLE),
    }
}

fn read(root: &Path) -> Result<BTreeMap<String, Marker>> {
    let Some(dir) = open_dir(root)? else {
        return Ok(BTreeMap::new());
    };
    let Some(file) =
        open_single_link_file_nofollow_at(&dir, OsStr::new(FILE)).map_err(|_| UNAVAILABLE)?
    else {
        return Ok(BTreeMap::new());
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
        if meta.mode() & 0o077 != 0 || meta.uid() != subc_os::effective_uid() {
            return Err(UNAVAILABLE);
        }
    }
    #[cfg(windows)]
    subc_os::windows_acl::verify_owner_only(&file).map_err(|_| UNAVAILABLE)?;
    let mut data = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|_| UNAVAILABLE)?;
    if data.len() as u64 > MAX_BYTES {
        return Err(UNAVAILABLE);
    }
    let entries: BTreeMap<String, Marker> =
        serde_json::from_slice(&data).map_err(|_| UNAVAILABLE)?;
    for (module, marker) in &entries {
        if !super::plan::valid_id(module) || marker.opening == 0 {
            return Err(UNAVAILABLE);
        }
        paths::Folders::new(root, &marker.run)?;
    }
    Ok(entries)
}
