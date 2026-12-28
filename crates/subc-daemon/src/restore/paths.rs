use std::{
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use super::{plan::sha256, retention::identity, Refusal, Result};

const BAD_FOLDER: Refusal = Refusal::new(
    "invalid_restore_folder",
    "Use the private folder for this restore step.",
);
const CHANGED_DOCUMENT: Refusal = Refusal::new(
    "document_changed",
    "The restore document doesn't match the prepared folder.",
);
const MAX_DOCUMENT_BYTES: u64 = 1024 * 1024;
const UNKNOWN_UNDO_FOLDER: Refusal = Refusal::new(
    "undo_folder_unknown",
    "The folder for this part's data from before the restore isn't the one CortexKit made.",
);

/// The private folders of one restore. A module's own folder in `prepared` is
/// made by Backup and Restore, and its folder in `undo` by the service.
pub(super) struct Folders {
    restores: PathBuf,
    run: PathBuf,
}

impl Folders {
    pub(super) fn new(root: &Path, run: &str) -> Result<Self> {
        let valid = run.strip_prefix("rr_").is_some_and(|id| {
            id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        if !valid {
            return Err(BAD_FOLDER);
        }
        let restores = restores(root)?;
        Ok(Self {
            run: restores.join(run),
            restores,
        })
    }

    pub(super) fn prepared(&self, module: &str) -> PathBuf {
        self.run.join("prepared").join(module)
    }

    pub(super) fn undo(&self, module: &str) -> PathBuf {
        self.run.join("undo").join(module)
    }

    pub(super) fn make(&self) -> Result<()> {
        make_private(&self.restores)?;
        make_private(&self.run)?;
        make_private(&self.run.join("prepared"))?;
        make_private(&self.run.join("undo"))
    }

    pub(super) fn new_undo(
        &self,
        module: &str,
        opening: u64,
        known: Option<&str>,
    ) -> Result<(String, Option<String>)> {
        use std::{fs, io::ErrorKind};

        let path = self.undo(module);
        let mut removed = None;
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(_) => return Err(BAD_FOLDER),
            Ok(_) => {
                let old =
                    subc_os::open_directory_nofollow_all(&path).map_err(|_| UNKNOWN_UNDO_FOLDER)?;
                let old_id = identity(&old).ok_or(UNKNOWN_UNDO_FOLDER)?;
                let used = fs::read_dir(&path)
                    .map_err(|_| BAD_FOLDER)?
                    .next()
                    .is_some();
                // Windows keeps the name from being renamed while opened this way.
                drop(old);
                if used {
                    if known != Some(&old_id) {
                        return Err(UNKNOWN_UNDO_FOLDER);
                    }
                    let kept = path.with_file_name(format!("{module}.{opening}"));
                    if kept.symlink_metadata().is_ok() {
                        return Err(UNKNOWN_UNDO_FOLDER);
                    }
                    let parent = path.parent().ok_or(BAD_FOLDER)?;
                    subc_os::sync_directory(parent).map_err(|_| BAD_FOLDER)?;
                    subc_os::rename_noreplace(&path, &kept).map_err(|_| BAD_FOLDER)?;
                    subc_os::sync_directory(parent).map_err(|_| BAD_FOLDER)?;
                } else {
                    fs::remove_dir(&path).map_err(|_| BAD_FOLDER)?;
                    removed = Some(old_id);
                }
            }
        }
        subc_os::create_private_directory_exclusive(&path).map_err(|_| BAD_FOLDER)?;
        private_dir(&path)?;
        let folder = subc_os::open_directory_nofollow_all(&path).map_err(|_| BAD_FOLDER)?;
        let id = identity(&folder).ok_or(BAD_FOLDER)?;
        for directory in path.ancestors().take(5) {
            subc_os::sync_directory(directory).map_err(|_| BAD_FOLDER)?;
        }
        Ok((id, removed))
    }
}

/// Checked before the person's yes is written, so that a run never starts
/// without a place for its files.
pub(crate) fn begin_folder(root: &Path) -> Result<()> {
    make_private(&restores(root)?)
}

/// Where the restores of the service's data folder lie. A person may keep that
/// folder behind a link, for example `~/.local` on another disk, and on macOS the
/// folder for temporary files is always behind one. So the links above it are
/// resolved once, here. From it on, and in each module's own checks, a link is
/// refused.
pub(super) fn restores(root: &Path) -> Result<PathBuf> {
    // On Windows this would give the path another form, which modules don't expect.
    #[cfg(unix)]
    let root = root.canonicalize().map_err(|_| BAD_FOLDER)?;
    Ok(root.join("restores"))
}

fn make_private(path: &Path) -> Result<()> {
    match subc_os::create_private_directory_exclusive(path) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(_) => return Err(BAD_FOLDER),
    }
    private_dir(path)
}

/// Check that a module's prepared folder has exactly the document with this digest.
pub(crate) fn verify_prepared(root: &Path, run: &str, module: &str, digest: &str) -> Result<()> {
    if !sha256(digest) {
        return Err(BAD_FOLDER);
    }
    let folders = Folders::new(root, run)?;
    let folder = folders.prepared(module);
    for path in [&folders.restores, &folders.run, &folder] {
        private_dir(path)?;
    }
    if format!("{:x}", Sha256::digest(document(&folder)?)) != digest {
        return Err(CHANGED_DOCUMENT);
    }
    Ok(())
}

fn private_dir(path: &Path) -> Result<()> {
    let folder = subc_os::open_directory_nofollow_all(path).map_err(|_| BAD_FOLDER)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = folder.metadata().map_err(|_| BAD_FOLDER)?;
        if metadata.uid() != subc_os::effective_uid() || metadata.mode() & 0o777 != 0o700 {
            return Err(BAD_FOLDER);
        }
    }
    #[cfg(windows)]
    {
        let _pinned_dir = folder;
        subc_os::windows_acl::verify_private_dir(path).map_err(|_| BAD_FOLDER)?;
    }
    Ok(())
}

fn document(folder: &Path) -> Result<Vec<u8>> {
    let path = folder.join("restore.json");
    let file: File = subc_os::open_regular_nofollow_all(&path).map_err(|_| BAD_FOLDER)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata().map_err(|_| BAD_FOLDER)?;
        if metadata.uid() != subc_os::effective_uid()
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
        {
            return Err(BAD_FOLDER);
        }
    }
    #[cfg(windows)]
    subc_os::windows_acl::verify_owner_only(&file).map_err(|_| BAD_FOLDER)?;
    let mut bytes = Vec::new();
    file.take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| BAD_FOLDER)?;
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(BAD_FOLDER);
    }
    Ok(bytes)
}
