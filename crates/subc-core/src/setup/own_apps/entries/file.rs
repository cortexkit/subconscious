use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use subc_os::{
    open_directory_nofollow_all, open_single_link_file_nofollow_at, retained_file_identity,
    DurableReplaceError, OpenRegularError, OpenRetainedError, RetainedTempFile,
};

use super::{check_size, Refusal, MAX_FILE};

pub(super) fn read(path: &Path) -> Result<Option<Vec<u8>>, Refusal> {
    let target = match Target::open(path, false) {
        Ok(target) => target,
        Err(Refusal::Changed) => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(file) = target.current()? else {
        return Ok(None);
    };
    verify_owner(&file, &target.parent_path.join(target.leaf))?;
    let mut bytes = Vec::new();
    file.take((MAX_FILE + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Refusal::Io)?;
    check_size(bytes.len())?;
    Ok(Some(bytes))
}

/// Publish only over the bytes the planner saw. An absent file is not the
/// same expectation as an existing empty file. The retained replacement helper
/// copies permissions (including Windows access rules) and flushes publication.
pub(super) fn apply(
    path: &Path,
    expected_bytes: Option<&[u8]>,
    new_text: &str,
) -> Result<(), Refusal> {
    let target = Target::open(path, expected_bytes.is_none())?;
    let staged = target.stage(expected_bytes, new_text)?;
    staged.publish()
}

pub(crate) struct Staged<'a> {
    target: &'a Target<'a>,
    expected: Option<&'a [u8]>,
    original: Option<File>,
    staged: Option<RetainedTempFile<'a>>,
}

impl Staged<'_> {
    pub(crate) fn publish(self) -> Result<(), Refusal> {
        let Self {
            target,
            expected,
            original,
            staged,
        } = self;
        match (expected, original, staged) {
            (Some(expected), Some(file), Some(stage)) => {
                let identity = retained_file_identity(&file).map_err(|_| Refusal::Io)?;
                let mut refused = None;
                let result = stage.replace_checked(target.leaf, &file, || {
                    let check = (|| {
                        let current = target.current()?.ok_or(Refusal::Changed)?;
                        if retained_file_identity(&current).map_err(|_| Refusal::Io)? != identity {
                            return Err(Refusal::Changed);
                        }
                        target.verify(&current, expected)
                    })();
                    refused = check.err();
                    if refused.is_some() {
                        Err(io::Error::other(
                            "settings changed or are no longer writable",
                        ))
                    } else {
                        Ok(())
                    }
                });
                result.map_err(|error| refused.unwrap_or_else(|| replace_error(error, target)))
            }
            (None, None, Some(stage)) => stage
                .publish(target.leaf)
                .map_err(|error| replace_error(error, target)),
            (Some(expected), Some(file), None) => {
                let current = target.current()?.ok_or(Refusal::Changed)?;
                if retained_file_identity(&file).map_err(|_| Refusal::Io)?
                    != retained_file_identity(&current).map_err(|_| Refusal::Io)?
                {
                    return Err(Refusal::Changed);
                }
                target.verify(&current, expected)
            }
            _ => Err(Refusal::Changed),
        }
    }
}

/// Remove a settings file created by the switch only if its bytes still
/// match the rollback plan. Inspect it again at a retained recovery name
/// before deleting it; a different or edited file is put back, not unlinked.
pub(super) fn apply_delete(path: &Path, expected: &[u8]) -> Result<(), Refusal> {
    let target = Target::open(path, false)?;
    let original = target.current()?.ok_or(Refusal::Changed)?;
    target.verify(&original, expected)?;
    let identity = retained_file_identity(&original).map_err(|_| Refusal::Io)?;
    let moved = subc_os::move_file_aside_nofollow_at(&target.parent, target.leaf)
        .map_err(|_| target.current().err().unwrap_or(Refusal::Io))?
        .ok_or(Refusal::Changed)?;
    let inspect = || {
        let file = moved.open().map_err(open_error)?;
        if retained_file_identity(&file).map_err(|_| Refusal::Io)? != identity {
            return Err(Refusal::Changed);
        }
        verify_owner(&file, &target.parent_path.join(moved.name()))?;
        check_bytes(&file, expected)?;
        Ok(file)
    };
    let recovery = target.parent_path.join(moved.name());
    match inspect() {
        Ok(file) => moved.discard(&file).map_err(|_| {
            tracing::warn!(path = %recovery.display(), "could not discard the settings file at its recovery name");
            Refusal::RecoveryKept
        })?,
        Err(refusal) => {
            if moved.put_back(target.leaf).is_err() {
                tracing::warn!(path = %recovery.display(), "could not put the settings file back from its recovery name");
                return Err(Refusal::RecoveryKept);
            }
            return Err(refusal);
        }
    }
    #[cfg(unix)]
    target
        .parent
        .sync_all()
        .map_err(|_| Refusal::PublishedNotSynced)?;
    Ok(())
}

pub(crate) struct Target<'a> {
    parent: File,
    parent_path: PathBuf,
    leaf: &'a OsStr,
}

impl<'a> Target<'a> {
    pub(crate) fn open(path: &'a Path, create_parent: bool) -> Result<Self, Refusal> {
        let leaf = path.file_name().ok_or(Refusal::NotRegular)?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if create_parent {
            fs::create_dir_all(parent).map_err(|_| Refusal::Io)?;
        }
        let parent_path = parent.canonicalize().map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Refusal::Changed,
            _ => Refusal::Io,
        })?;
        let parent = open_directory_nofollow_all(&parent_path).map_err(|error| match error {
            OpenRegularError::Symlink => Refusal::Symlink,
            OpenRegularError::NotRegularFile => Refusal::NotRegular,
            _ => Refusal::Io,
        })?;
        Ok(Self {
            parent,
            parent_path,
            leaf,
        })
    }

    pub(crate) fn current(&self) -> Result<Option<File>, Refusal> {
        open_single_link_file_nofollow_at(&self.parent, self.leaf).map_err(open_error)
    }

    pub(crate) fn bytes(&self) -> Result<Option<Vec<u8>>, Refusal> {
        let Some(file) = self.current()? else {
            return Ok(None);
        };
        verify_owner(&file, &self.parent_path.join(self.leaf))?;
        let mut bytes = Vec::new();
        file.take((MAX_FILE + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| Refusal::Io)?;
        check_size(bytes.len())?;
        Ok(Some(bytes))
    }

    pub(crate) fn stage(
        &'a self,
        expected: Option<&'a [u8]>,
        text: &str,
    ) -> Result<Staged<'a>, Refusal> {
        self.stage_with_mode(expected, text, false)
    }

    pub(crate) fn stage_private(
        &'a self,
        expected: Option<&'a [u8]>,
        text: &str,
    ) -> Result<Staged<'a>, Refusal> {
        self.stage_with_mode(expected, text, true)
    }

    fn stage_with_mode(
        &'a self,
        expected: Option<&'a [u8]>,
        text: &str,
        private: bool,
    ) -> Result<Staged<'a>, Refusal> {
        check_size(text.len())?;
        let original = self.current()?;
        let mut staged = match (expected, &original) {
            (Some(expected), Some(file)) => {
                self.verify(file, expected)?;
                if expected == text.as_bytes() {
                    None
                } else {
                    Some(RetainedTempFile::create(&self.parent).map_err(|_| Refusal::Io)?)
                }
            }
            (None, None) => {
                Some(RetainedTempFile::create_for_publish(&self.parent).map_err(|_| Refusal::Io)?)
            }
            _ => return Err(Refusal::Changed),
        };
        if let Some(stage) = &mut staged {
            #[cfg(unix)]
            if private && original.is_none() {
                use std::os::unix::fs::PermissionsExt;
                stage
                    .file_mut()
                    .set_permissions(fs::Permissions::from_mode(0o600))
                    .map_err(|_| Refusal::Io)?;
            }
            #[cfg(windows)]
            let _ = private;
            stage
                .file_mut()
                .write_all(text.as_bytes())
                .map_err(|_| Refusal::Io)?;
            if private {
                stage.file_mut().sync_all().map_err(|_| Refusal::Io)?;
            }
        }
        Ok(Staged {
            target: self,
            expected,
            original,
            staged,
        })
    }

    fn verify(&self, file: &File, expected: &[u8]) -> Result<(), Refusal> {
        verify_owner(file, &self.parent_path.join(self.leaf))?;
        check_bytes(file, expected)
    }
}

fn verify_owner(file: &File, path: &Path) -> Result<(), Refusal> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        let meta = file.metadata().map_err(|_| Refusal::Io)?;
        if meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(Refusal::DifferentOwner);
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = file;
        subc_os::windows_acl::verify_current_owner(path, false).map_err(|error| {
            match error.kind() {
                io::ErrorKind::PermissionDenied => Refusal::DifferentOwner,
                io::ErrorKind::NotFound => Refusal::Changed,
                _ => Refusal::Io,
            }
        })
    }
}

fn check_bytes(file: &File, expected: &[u8]) -> Result<(), Refusal> {
    check_size(expected.len())?;
    let mut bytes = Vec::with_capacity(expected.len());
    file.take((MAX_FILE + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Refusal::Io)?;
    if bytes != expected {
        Err(Refusal::Changed)
    } else {
        Ok(())
    }
}

fn open_error(error: OpenRetainedError) -> Refusal {
    match error {
        OpenRetainedError::Io(_) => Refusal::Io,
        OpenRetainedError::Symlink => Refusal::Symlink,
        OpenRetainedError::NotRegular | OpenRetainedError::Hardlinked => Refusal::NotRegular,
    }
}

fn replace_error(error: DurableReplaceError, target: &Target<'_>) -> Refusal {
    if error.renamed() {
        Refusal::PublishedNotSynced
    } else if io::Error::from(error).kind() == io::ErrorKind::AlreadyExists {
        Refusal::Changed
    } else {
        target.current().err().unwrap_or(Refusal::Io)
    }
}
