//! The SHA-256 of files that this process has read already.
//!
//! The steps of an update look at the same large files again and again, to
//! notice a change in between. A file that is still the same one, with the same
//! size and times, needn't be read again for that. A check that must see the
//! bytes themselves uses [`read`].

use std::{
    collections::BTreeMap,
    fs::File,
    io,
    path::Path,
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use sha2::{Digest as _, Sha256};

const MILLISECOND: i128 = 1_000_000;

/// Which file it is and when it changed last, in nanoseconds since 1970. No
/// program can set `changed`.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Version {
    device: u64,
    file: u64,
    size: u64,
    modified: i128,
    changed: i128,
}

impl Version {
    #[cfg(unix)]
    fn of(file: &File) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let info = file.metadata().ok()?;
        let time =
            |seconds: i64, rest: i64| i128::from(seconds) * 1000 * MILLISECOND + i128::from(rest);
        Some(Self {
            device: info.dev(),
            file: info.ino(),
            size: info.size(),
            modified: time(info.mtime(), info.mtime_nsec()),
            changed: time(info.ctime(), info.ctime_nsec()),
        })
    }

    #[cfg(windows)]
    fn of(file: &File) -> Option<Self> {
        // Windows counts in steps of 100 ns from 1601.
        let time = |steps: i64| (i128::from(steps) - 116_444_736_000_000_000) * 100;
        let info = subc_os::retained_file_version(file).ok()?;
        Some(Self {
            device: info.identity.volume_serial.into(),
            file: info.identity.file_index,
            size: info.len,
            modified: time(info.last_write_time),
            changed: time(info.change_time),
        })
    }

    /// Whether every write after `now` must show in the times. Not so if the
    /// clock of the file system may still stand at the last change. A clock
    /// that only knows steps of 10 ms or more is never trusted, because a
    /// server's clock can be behind this computer's by any time.
    fn is_settled(&self, now: i128) -> bool {
        now - self.modified >= 2000 * MILLISECOND
            && now - self.changed >= 100 * MILLISECOND
            && self.changed % (10 * MILLISECOND) != 0
    }
}

static KNOWN: Mutex<BTreeMap<Version, String>> = Mutex::new(BTreeMap::new());

fn known() -> MutexGuard<'static, BTreeMap<Version, String>> {
    KNOWN.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The digest of the bytes in `file`, which was opened at `path`.
pub(crate) fn read(path: &Path, file: &mut File) -> io::Result<String> {
    #[cfg(test)]
    tests::note(path);
    #[cfg(not(test))]
    let _ = path;
    let before = Version::of(file);
    let now = now();
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    let digest = format!("{:x}", hash.finalize());
    if let (Some(version), Some(now)) = (before, now) {
        if version.is_settled(now) && Version::of(file).as_ref() == Some(&version) {
            known().insert(version, digest.clone());
        }
    }
    Ok(digest)
}

/// The digest from the last [`read`] if nobody has changed the file since,
/// otherwise a new one.
pub(crate) fn recall(path: &Path, file: &mut File) -> io::Result<String> {
    let version = Version::of(file).filter(|version| nobody_writes(path, version));
    let digest = version.and_then(|version| known().get(&version).cloned());
    match digest {
        Some(digest) => Ok(digest),
        None => read(path, file),
    }
}

#[cfg(unix)]
fn nobody_writes(_path: &Path, _version: &Version) -> bool {
    true
}

/// Windows may set the times of a file only when its writer closes it. A file
/// that opens without letting others write has no writer.
#[cfg(windows)]
fn nobody_writes(path: &Path, version: &Version) -> bool {
    use std::os::windows::fs::OpenOptionsExt as _;
    const SHARE_READ_AND_DELETE: u32 = 0x1 | 0x4;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_AND_DELETE)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
        .is_ok_and(|file| Version::of(&file).as_ref() == Some(version))
}

fn now() -> Option<i128> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    #[cfg(test)]
    let now = now + tests::ahead();
    i128::try_from(now.as_nanos()).ok()
}

#[cfg(test)]
pub(crate) mod tests;
