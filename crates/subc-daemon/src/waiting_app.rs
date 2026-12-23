//! The two small records about a new version of the desktop app that waits
//! until the app is closed. `ck` writes them under the install lock. This is
//! the one reader for `ck` and for the service, which only shows them.

use std::{
    ffi::OsStr,
    fs,
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use subc_control::{AppPlacement, UpgradeCheckStagedApp};

/// The archive and the record in the folder of a kept download.
pub const ARCHIVE: &str = "app.zip";
pub const RECORD: &str = "app.json";
const RECORD_LIMIT: u64 = 64 * 1024;

/// The record beside a kept archive of the app.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Record {
    pub version: String,
    pub target: String,
    pub archive_sha256: String,
    /// The signed release list that names the archive's checksum.
    pub index_pair_sha256: String,
    /// Where a first install placed the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_path: Option<PathBuf>,
    /// When an upgrade checked the archive and kept it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at_ms: Option<u64>,
    /// A first install's app was opened, so the archive is no longer needed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub opened: bool,
}

/// The version that waits: its record and the folder that holds its archive.
#[derive(Clone, Debug)]
pub struct Waiting {
    pub folder: PathBuf,
    pub record: Record,
}

impl Waiting {
    /// How the upgrade check report shows it.
    pub fn staged(&self) -> UpgradeCheckStagedApp {
        UpgradeCheckStagedApp {
            version: self.record.version.clone(),
            sha256: self.record.archive_sha256.clone(),
            verified_at_ms: self.record.verified_at_ms.unwrap_or_default(),
            extra: Default::default(),
        }
    }
}

/// The folder of the waiting version in the install at `root`.
pub fn folder(root: &Path) -> PathBuf {
    root.join("setup").join("app-next")
}

/// The last result of keeping or placing a version.
pub fn result_file(root: &Path) -> PathBuf {
    root.join("setup").join("app-placement.json")
}

/// The installation that this account's setup works on.
pub(crate) fn install_root() -> Option<PathBuf> {
    let lists = crate::program_origin::unstamped::release_index_root()?;
    Some(lists.parent()?.to_owned()).filter(|root| root.is_absolute())
}

/// Read a kept download's record. `None` means there is none.
pub fn read_record(path: &Path) -> Result<Option<Record>, String> {
    let Some(bytes) = read_small(path)? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// Find the version that waits. A folder without a record and an archive
/// doesn't count. If an upgrade was interrupted before it removed the version
/// it replaced, the one that was kept last counts. An error means that a record
/// is there but can't be read.
pub fn find(root: &Path) -> Result<Option<Waiting>, String> {
    let folder = folder(root);
    let entries = match fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(format!("{}: {error}", folder.display())),
    };
    let mut newest: Option<Waiting> = None;
    let mut unreadable = None;
    for entry in entries {
        let folder = entry.map_err(|error| error.to_string())?.path();
        let record = match read_record(&folder.join(RECORD)) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(error) => {
                unreadable = Some(error);
                continue;
            }
        };
        let complete = folder.file_name() == Some(OsStr::new(&record.archive_sha256))
            && fs::symlink_metadata(folder.join(ARCHIVE)).is_ok_and(|info| info.is_file());
        let age = |waiting: &Waiting| (waiting.record.verified_at_ms, waiting.folder.clone());
        let candidate = Waiting { folder, record };
        if complete && newest.as_ref().is_none_or(|old| age(old) < age(&candidate)) {
            newest = Some(candidate);
        }
    }
    match (newest, unreadable) {
        (None, Some(error)) => Err(error),
        (newest, _) => Ok(newest),
    }
}

/// The last result of keeping or placing a version, as the report carries it.
pub fn last_result(root: &Path) -> Result<Option<serde_json::Value>, String> {
    let path = result_file(root);
    let Some(bytes) = read_small(&path)? else {
        return Ok(None);
    };
    let sorted = || -> Result<_, Box<dyn std::error::Error>> {
        let result: AppPlacement = serde_json::from_slice(&bytes)?;
        // Sorted, so the report has the same bytes whether or not another crate
        // in the build turns on serde_json's `preserve_order`.
        let sorted = subc_config::canonical_json(&serde_json::to_value(result)?)?;
        Ok(serde_json::from_slice(&sorted)?)
    };
    sorted()
        .map(Some)
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn read_small(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = match subc_os::open_regular_nofollow(path) {
        Ok(file) => file,
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None)
        }
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(RECORD_LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    use serde_json::json;

    pub(super) fn keep(root: &Path, digest: &str, version: &str, at_ms: u64) -> PathBuf {
        let folder = folder(root).join(digest);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(ARCHIVE), version).unwrap();
        let record = json!({"version": version, "target": "any", "archive_sha256": digest,
            "index_pair_sha256": "ab".repeat(32), "verified_at_ms": at_ms, "later": true});
        fs::write(folder.join(RECORD), record.to_string()).unwrap();
        folder
    }

    #[test]
    fn the_complete_version_that_was_kept_last_waits() {
        let root = ScratchDir::new("waiting-app-find");
        assert!(find(&root).unwrap().is_none());
        let old = keep(&root, "ff", "0.2.0", 5);
        let new = keep(&root, "aa", "0.3.0", 6);
        let found = find(&root).unwrap().unwrap();
        assert_eq!(found.folder, new);
        let staged = found.staged();
        assert_eq!(
            (staged.version.as_str(), staged.sha256.as_str()),
            ("0.3.0", "aa")
        );
        assert_eq!(staged.verified_at_ms, 6);

        // Without its archive or with another folder's name, it isn't one.
        fs::remove_file(new.join(ARCHIVE)).unwrap();
        assert_eq!(find(&root).unwrap().unwrap().folder, old);
        fs::rename(&old, old.with_file_name("ee")).unwrap();
        assert!(find(&root).unwrap().is_none());
        // A damaged record is an error only while no other version is complete.
        let broken = keep(&root, "dd", "0.2.0", 5);
        fs::write(broken.join(RECORD), "{").unwrap();
        assert!(find(&root).is_err());
        keep(&root, "cc", "0.2.0", 1);
        assert_eq!(find(&root).unwrap().unwrap().record.archive_sha256, "cc");
    }

    #[test]
    fn the_last_result_is_read_whole_or_not_at_all() {
        let root = ScratchDir::new("waiting-app-result");
        assert!(last_result(&root).unwrap().is_none());
        let path = result_file(&root);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let result = json!({"version": "0.2.0", "sha256": "ab", "state": "placed",
            "reason": null, "at_ms": 8, "error": null});
        fs::write(&path, result.to_string()).unwrap();
        assert_eq!(last_result(&root).unwrap().unwrap(), result);
        fs::write(&path, "{").unwrap();
        assert!(last_result(&root).is_err());
    }
}
