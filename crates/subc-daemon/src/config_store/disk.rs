#[cfg(unix)]
use std::fs::File;
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

#[cfg(test)]
use crate::registration_cost::{self, Stage};
use sha2::{Digest as _, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PausePoint {
    BeforeRename,
    AfterRename,
    #[cfg(feature = "test-support")]
    AfterRenameBeforeSync,
    #[cfg(feature = "test-support")]
    BeforeAnchor,
    #[cfg(feature = "test-support")]
    SpawnBeforeExec,
    #[cfg(feature = "test-support")]
    SwapBeforePromotion,
}

use super::STORE_BYTE_LIMIT;

#[cfg(test)]
#[path = "disk_tests.rs"]
mod tests;

#[derive(PartialEq, Eq)]
pub(super) struct Fingerprint {
    identity: subc_os::RetainedFileIdentity,
    length: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

pub(super) fn fingerprint(path: &Path) -> io::Result<Option<Fingerprint>> {
    #[cfg(unix)]
    let (metadata, identity) = {
        use std::os::unix::fs::MetadataExt;

        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => return Err(io::Error::other("store input is not a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let identity = subc_os::RetainedFileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        (metadata, identity)
    };
    #[cfg(windows)]
    let (metadata, identity) = {
        let file = match subc_os::open_regular_nofollow(path) {
            Ok(file) => file,
            Err(subc_os::OpenRegularError::Io(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(error) => return Err(io::Error::other(error)),
        };
        (file.metadata()?, subc_os::retained_file_identity(&file)?)
    };
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Ok(Some(Fingerprint {
        identity,
        length: metadata.len(),
        modified: metadata.modified()?,
        #[cfg(unix)]
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    }))
}

#[derive(Debug)]
pub(crate) enum ReadError {
    /// The system didn't hand over the file. Nothing is known about it.
    Io(io::Error),
    /// This isn't a file that the store wrote.
    Refused(String),
}
impl ReadError {
    fn refused(detail: impl ToString) -> Self {
        Self::Refused(detail.to_string())
    }
}
impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Refused(detail) => f.write_str(detail),
        }
    }
}
impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub(crate) fn read(path: &Path) -> Result<Option<Vec<u8>>, ReadError> {
    read_checked(path, |reader| {
        #[cfg(test)]
        let _read = registration_cost::time(Stage::StoreRead);
        let mut bytes = Vec::new();
        let count = reader.read_to_end(&mut bytes)?;
        Ok((count as u64, bytes))
    })
}

/// Verify bytes without retaining a second copy of the authority record.
pub(super) fn matches_digest(path: &Path, expected: Option<[u8; 32]>) -> Result<bool, ReadError> {
    Ok(read_checked(path, read_digest)? == expected)
}

fn read_digest(reader: &mut io::Take<&mut fs::File>) -> io::Result<(u64, [u8; 32])> {
    let mut digest = Sha256::new();
    let mut count = 0;
    #[cfg(test)]
    let (started, mut reading) = (std::time::Instant::now(), std::time::Duration::ZERO);
    // On Windows a virus scanner makes each call expensive, and the file has tens of megabytes.
    let mut buffer = vec![0; 256 * 1024];
    loop {
        #[cfg(test)]
        let before = std::time::Instant::now();
        let result = reader.read(&mut buffer);
        #[cfg(test)]
        {
            reading += before.elapsed();
        }
        let length = match result {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if length == 0 {
            break;
        }
        digest.update(&buffer[..length]);
        count += length as u64;
    }
    #[cfg(test)]
    {
        registration_cost::elapsed(Stage::StoreRead, reading);
        registration_cost::elapsed(Stage::StoreHash, started.elapsed().saturating_sub(reading));
    }
    Ok((count, digest.finalize().into()))
}

fn read_checked<T>(
    path: &Path,
    consume: impl FnOnce(&mut io::Take<&mut fs::File>) -> io::Result<(u64, T)>,
) -> Result<Option<T>, ReadError> {
    open_checked(path)?
        .map(|file| read_opened(file, consume))
        .transpose()
}

fn open_checked(path: &Path) -> Result<Option<fs::File>, ReadError> {
    #[cfg(test)]
    let _open = registration_cost::time(Stage::StoreOpen);
    let file = match subc_os::open_regular_nofollow(path) {
        Ok(file) => file,
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None)
        }
        Err(subc_os::OpenRegularError::Io(error)) => return Err(ReadError::Io(error)),
        Err(error) => return Err(ReadError::refused(error)),
    };
    if file.metadata()?.len() > STORE_BYTE_LIMIT as u64 {
        return Err(ReadError::refused(
            "store exceeds the 64 MiB STORE_BYTE_LIMIT",
        ));
    }
    #[cfg(test)]
    drop(_open);
    #[cfg(test)]
    let _access = registration_cost::time(Stage::StoreAccess);
    #[cfg(test)]
    crate::registration_cost::count(|cost| cost.access_checks += 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        if meta.mode() & 0o077 != 0 || meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(ReadError::refused("store must be owner-only"));
        }
    }
    #[cfg(windows)]
    subc_os::windows_acl::verify_owner_only(&file).map_err(|error| {
        if error.kind() == io::ErrorKind::PermissionDenied {
            ReadError::refused(error)
        } else {
            ReadError::Io(error)
        }
    })?;
    Ok(Some(file))
}

fn read_opened<T>(
    mut file: fs::File,
    consume: impl FnOnce(&mut io::Take<&mut fs::File>) -> io::Result<(u64, T)>,
) -> Result<T, ReadError> {
    let (count, value) = consume(&mut (&mut file).take(STORE_BYTE_LIMIT as u64))?;
    #[cfg(test)]
    crate::registration_cost::count(|cost| {
        cost.store_reads += 1;
        cost.store_bytes += count;
    });
    let length = file.metadata()?.len();
    if length > STORE_BYTE_LIMIT as u64 || length != count {
        return Err(ReadError::refused(
            "store changed or exceeded its read limit",
        ));
    }
    Ok(value)
}

pub(super) fn private_directory(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    registration_cost::count(|cost| cost.access_checks += 1);
    #[cfg(test)]
    let _access = registration_cost::time(Stage::StoreAccess);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if !meta.is_dir() || meta.uid() != rustix::process::geteuid().as_raw() {
                    return Err(io::Error::other(
                        "store directory is not an owned ordinary directory",
                    ));
                }
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(path)?;
                // The directory entry itself must survive a first-stamp crash.
                if let Some(parent) = path.parent() {
                    File::open(parent)?.sync_all()?;
                }
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        subc_os::windows_acl::create_private_dir(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(io::Error::other("private store directories unsupported"))
    }
}

pub(crate) fn publish(
    path: &Path,
    bytes: &[u8],
    mut pause: impl FnMut(PausePoint) -> io::Result<()>,
) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("store has no parent"))?;
    private_directory(directory)?;
    let mut random = [0; 16];
    getrandom::getrandom(&mut random).map_err(|e| io::Error::other(e.to_string()))?;
    let temp = directory.join(format!(
        ".approved-{:032x}.tmp",
        u128::from_be_bytes(random)
    ));
    let result = (|| {
        #[cfg(test)]
        let writing = registration_cost::time(Stage::StorePublish);
        #[cfg(windows)]
        let mut file = subc_os::windows_acl::create_private_file(&temp)?;
        #[cfg(not(windows))]
        let mut file = {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(&temp)?
        };
        file.write_all(bytes)?;
        #[cfg(test)]
        crate::registration_cost::count(|cost| cost.store_writes += 1);
        #[cfg(test)]
        drop(writing);
        #[cfg(test)]
        let flushing = registration_cost::time(Stage::StoreFlush);
        file.sync_all()?;
        drop(file);
        #[cfg(test)]
        drop(flushing);
        pause(PausePoint::BeforeRename)?;
        #[cfg(test)]
        let replacing = registration_cost::time(Stage::StoreReplace);
        #[cfg(feature = "test-support")]
        let replaced = subc_os::durable_replace_with_rename_hook(&temp, path, || {
            pause(PausePoint::AfterRenameBeforeSync)
        });
        #[cfg(not(feature = "test-support"))]
        let replaced = subc_os::durable_replace(&temp, path);
        #[cfg(test)]
        drop(replacing);
        if let Err(error) = replaced {
            if error.renamed() {
                // Run AfterRename so the store advances its publication sequence
                // even though durability failed. Preserve that original error
                // if a diagnostic hook also fails.
                let _ = pause(PausePoint::AfterRename);
            }
            return Err(error.into());
        }
        pause(PausePoint::AfterRename)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}
