use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

use cortexkit_doctor::module::CheckError;
use subc_os::{
    open_directory_nofollow_all, open_directory_nofollow_at, open_single_link_file_nofollow_at,
    probe_retained_regular_file_at, OpenRetainedError,
};

pub(super) struct Directory(File);

impl Directory {
    pub(super) fn data_for_store(store: &Path) -> Result<Option<Self>, CheckError> {
        let data = store.parent().ok_or(CheckError)?;
        let home = data.parent().ok_or(CheckError)?;
        // The configured home can use an OS alias (for example macOS's /var).
        // Below that home, every lookup is relative to an open directory and rejects links.
        let canonical_home = match fs::canonicalize(home) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(CheckError),
        };
        let home = Self(open_directory_nofollow_all(&canonical_home).map_err(|_| CheckError)?);
        home.directory(data.file_name().ok_or(CheckError)?)
    }

    pub(super) fn directory(&self, leaf: impl AsRef<OsStr>) -> Result<Option<Self>, CheckError> {
        open_directory_nofollow_at(&self.0, leaf.as_ref())
            .map(|dir| dir.map(Self))
            .map_err(|_| CheckError)
    }

    pub(super) fn regular_file(&self, leaf: &str) -> Result<bool, CheckError> {
        probe_retained_regular_file_at(&self.0, leaf.as_ref()).map_err(|_| CheckError)
    }

    pub(super) fn may_exist(&self, leaf: &OsStr) -> bool {
        // For SQLite sidecars, ignore only a confirmed file-not-found result.
        !matches!(probe_retained_regular_file_at(&self.0, leaf), Ok(false))
    }

    pub(super) fn open_file(&self, leaf: &OsStr) -> io::Result<Option<File>> {
        open_single_link_file_nofollow_at(&self.0, leaf).map_err(|error| match error {
            OpenRetainedError::Io(error) => error,
            error => io::Error::other(error),
        })
    }

    pub(super) fn read_record(&self, path: &Path) -> Result<io::Result<Vec<u8>>, CheckError> {
        // Bound the bytes read and parsed in a quick check. A record beyond the
        // budget is not necessarily damaged, so fail the check rather than guess.
        const MAX_BYTES: usize = 16 * 1024 * 1024;
        let leaf = path.file_name().ok_or(CheckError)?;
        let file = match self.open_file(leaf) {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(Err(io::ErrorKind::NotFound.into())),
            Err(error) => return Ok(Err(error)),
        };
        let mut bytes = Vec::new();
        let read = file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes);
        if bytes.len() > MAX_BYTES {
            return Err(CheckError);
        }
        Ok(read.map(|_| bytes))
    }
}
