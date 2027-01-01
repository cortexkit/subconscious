//! Metadata hints for observation only. Approval and delivery still obtain
//! their own fresh, retained file evidence.

use std::{
    fs::File,
    io,
    path::Path,
    time::{Duration, SystemTime},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileVersion {
    modified: SystemTime,
    #[cfg(unix)]
    stat: (u64, u64, u64, i64, i64),
    #[cfg(windows)]
    stat: subc_os::WindowsFileVersion,
}

impl FileVersion {
    #[cfg(unix)]
    fn from_metadata(metadata: &std::fs::Metadata) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            modified: metadata.modified()?,
            stat: (
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        })
    }

    pub(crate) fn from_handle(file: &File) -> io::Result<Self> {
        #[cfg(unix)]
        return Self::from_metadata(&file.metadata()?);
        #[cfg(windows)]
        {
            let stat = subc_os::retained_file_version(file)?;
            let modified = windows_time(stat.last_write_time)?;
            Ok(Self { modified, stat })
        }
    }

    pub(crate) fn at_path(path: &Path) -> io::Result<Option<Self>> {
        let _metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => return Err(io::Error::other("not a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        #[cfg(unix)]
        return Self::from_metadata(&_metadata).map(Some);
        #[cfg(windows)]
        {
            let handle = subc_os::open_regular_nofollow(path).map_err(io::Error::other)?;
            Self::from_handle(&handle).map(Some)
        }
    }

    /// When the file changed last, as the system says. No ordinary program can
    /// set this time on Linux and macOS, unlike the modification time.
    pub(crate) fn changed_at(&self) -> io::Result<SystemTime> {
        #[cfg(unix)]
        {
            let (.., seconds, nanoseconds) = self.stat;
            u64::try_from(seconds)
                .ok()
                .zip(u32::try_from(nanoseconds).ok())
                .and_then(|(seconds, nanoseconds)| {
                    SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, nanoseconds))
                })
                .ok_or_else(|| io::ErrorKind::InvalidData.into())
        }
        #[cfg(windows)]
        windows_time(self.stat.change_time)
    }

    /// Whether the file can have the same bytes as at an earlier look, while it
    /// stayed open in between.
    ///
    /// Windows moves the change time without a write: it notes beside a program
    /// that it has checked its signature (`$KERNEL.PURGE.ESBCACHE`), shortly
    /// after the program was started. A large one is still being read then, for
    /// the check that follows its start, and would seem to change each time.
    pub(crate) fn same_bytes_as(&self, earlier: &Self) -> bool {
        #[cfg(unix)]
        return self == earlier;
        #[cfg(windows)]
        return self.modified == earlier.modified
            && self.stat.identity == earlier.stat.identity
            && self.stat.len == earlier.stat.len;
    }

    /// The file's length in bytes.
    pub(crate) fn len(&self) -> u64 {
        #[cfg(unix)]
        return self.stat.2;
        #[cfg(windows)]
        return self.stat.len;
    }

    /// Enough for reading a small settings file again and again. What the
    /// service remembers about a program has a stricter rule; see
    /// `crate::program_digests`.
    pub(super) fn is_clean(&self, read_started: SystemTime) -> bool {
        // A write in the same timestamp granule can have the same size and
        // timestamps. Read again until the last read lies beyond that window.
        read_started
            .duration_since(self.modified)
            .is_ok_and(|age| age > Duration::from_secs(2))
    }
}

/// A Windows file time: steps of 100 ns since the year 1601.
#[cfg(windows)]
fn windows_time(ticks: i64) -> io::Result<SystemTime> {
    let ticks =
        u64::try_from(ticks).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let windows_epoch = SystemTime::UNIX_EPOCH - Duration::from_secs(11_644_473_600);
    Ok(windows_epoch + Duration::new(ticks / 10_000_000, (ticks % 10_000_000) as u32 * 100))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReadVersion {
    file: Option<FileVersion>,
    started: SystemTime,
}

impl ReadVersion {
    pub(super) fn observe<T>(path: &Path, read: impl FnOnce() -> T) -> (T, Option<Self>) {
        let started = SystemTime::now();
        let before = FileVersion::at_path(path);
        let value = read();
        let stable = before
            .ok()
            .filter(|before| FileVersion::at_path(path).is_ok_and(|after| *before == after));
        (value, stable.map(|file| Self { file, started }))
    }

    pub(super) fn matches(&self, path: &Path) -> bool {
        self.file
            .as_ref()
            .is_none_or(|file| file.is_clean(self.started))
            && FileVersion::at_path(path).is_ok_and(|current| self.file == current)
    }
}

pub(super) fn normalized_schema(
    schema: &serde_json::Value,
) -> Result<subc_config::Schema, subc_config::Refusal> {
    use std::{
        collections::BTreeMap,
        sync::{Mutex, OnceLock},
    };
    static SCHEMAS: OnceLock<Mutex<BTreeMap<subc_config::Digest, subc_config::Schema>>> =
        OnceLock::new();
    #[cfg(test)]
    crate::registration_cost::count(|cost| cost.schema_digests += 1);
    #[cfg(test)]
    let _schema = crate::registration_cost::time(crate::registration_cost::Stage::Schema);
    let key = subc_config::raw_digest(&serde_json::to_vec(schema).expect("schema is JSON"));
    let mut schemas = SCHEMAS.get_or_init(Mutex::default).lock().unwrap();
    if let Some(schema) = schemas.get(&key) {
        return Ok(schema.clone());
    }
    let schema = subc_config::Schema::new(schema.clone())?;
    // Declarations can change over the lifetime of the daemon. Bound the
    // reusable schema work instead of retaining every historical declaration.
    if schemas.len() == 128 {
        schemas.pop_first();
    }
    schemas.insert(key, schema.clone());
    Ok(schema)
}
