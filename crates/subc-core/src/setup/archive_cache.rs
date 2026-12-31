//! Verified release archives that can outlive an interrupted installer run.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Seek as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

use sha2::{Digest as _, Sha256};
use subc_os::{open_regular_nofollow, retained_file_identity, OpenRegularError};

use super::{
    file_modes,
    install_lock::{self, InstallHold, InstallLock},
    presentation,
};

const FOLDER: &str = "release-archives";
const RESERVE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub(super) struct ArchiveCache<'a> {
    folder: PathBuf,
    _lock: &'a InstallLock,
    free: fn(&Path) -> Option<u64>,
}

/// Whether an interrupted run left this archive in the install root. For announcing a
/// download's size only: the digest is checked when the archive is used.
pub(super) fn holds(root: &Path, digest: &str, bytes: u64) -> bool {
    digest.len() == 64
        && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        && fs::symlink_metadata(root.join(FOLDER).join(digest.to_ascii_lowercase()))
            .is_ok_and(|file| file.is_file() && file.len() == bytes)
}

impl<'a> ArchiveCache<'a> {
    pub(super) fn sources(&self) -> &super::archive_source::Run {
        self._lock.sources()
    }

    pub(super) fn new(lock: &'a InstallLock, root: &Path) -> Self {
        Self {
            folder: root.join(FOLDER),
            _lock: lock,
            free: |path| subc_os::host::disk_space(path).map(|space| space.free_bytes),
        }
    }

    /// Stage a checked cache hit at the caller's private download path.
    pub(super) fn reuse(&self, digest: &str, destination: &Path) -> Option<u64> {
        self.best_effort(self.reuse_checked(digest, destination))
            .flatten()
    }

    fn reuse_checked(&self, digest: &str, destination: &Path) -> Result<Option<u64>, String> {
        let Some(path) = self.path(digest) else {
            return Ok(None);
        };
        if !self.exists()? {
            return Ok(None);
        }
        let mut file = match open_regular_nofollow(&path) {
            Ok(file) => file,
            Err(OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(format!("could not open {}: {error}", path.display())),
        };
        let mut hash = Sha256::new();
        let bytes = io::copy(&mut file, &mut hash).map_err(|error| error.to_string())?;
        if format!("{:x}", hash.finalize()) != digest.to_ascii_lowercase() {
            drop(file);
            self.best_effort(remove_file(&path));
            return Err(format!("SHA-256 mismatch in {}", path.display()));
        }
        stage(&path, file, destination)?;
        Ok(Some(bytes))
    }

    /// Publish an archive only after the caller has verified its digest.
    pub(super) fn keep(&self, verified: &Path, digest: &str) {
        self.best_effort(self.keep_checked(verified, digest));
    }

    fn keep_checked(&self, verified: &Path, digest: &str) -> Result<(), String> {
        let Some(path) = self.path(digest) else {
            return Ok(());
        };
        let file = open_regular_nofollow(verified).map_err(|error| error.to_string())?;
        let bytes = file.metadata().map_err(|error| error.to_string())?.len();
        let volume = if self.exists()? {
            &self.folder
        } else {
            self.folder.parent().expect("cache is in the install root")
        };
        if !(self.free)(volume).is_some_and(|free| free > bytes.saturating_add(RESERVE)) {
            return Err("not enough free space to keep the verified download".into());
        }
        file_modes::create_private_directory(&self.folder)?;
        file_modes::set_new_file_mode(verified, 0o600)?;
        stage(verified, file, &path)
    }

    pub(super) fn prune(&self) {
        let now = SystemTime::now();
        self.sweep(|entry| {
            let modified = fs::symlink_metadata(entry)?.modified()?;
            Ok(now.duration_since(modified).is_ok_and(|age| age > MAX_AGE))
        });
    }

    pub(super) fn remove(&self) {
        if self.best_effort(self.exists()) == Some(true) {
            self.best_effort(delete_entry(&self.folder));
        }
    }

    #[cfg(all(test, unix))]
    pub(super) fn with_free(mut self, free: fn(&Path) -> Option<u64>) -> Self {
        self.free = free;
        self
    }

    fn sweep(&self, remove: impl Fn(&Path) -> io::Result<bool>) {
        if self.best_effort(self.exists()) != Some(true) {
            return;
        }
        let Some(entries) = self.best_effort(fs::read_dir(&self.folder)) else {
            return;
        };
        for entry in entries {
            if let Some(entry) = self.best_effort(entry) {
                let path = entry.path();
                if self.best_effort(remove(&path)) == Some(true) {
                    self.best_effort(delete_entry(&path));
                }
            }
        }
    }

    fn path(&self, digest: &str) -> Option<PathBuf> {
        (digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| self.folder.join(digest.to_ascii_lowercase()))
    }

    fn exists(&self) -> Result<bool, String> {
        match fs::symlink_metadata(&self.folder) {
            Ok(_) => install_lock::check_existing_root(&self.folder).map(|()| true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.to_string()),
        }
    }

    fn best_effort<T>(&self, result: Result<T, impl std::fmt::Display>) -> Option<T> {
        result
            .inspect_err(|error| {
                presentation::log(format!("download cache {}: {error}", self.folder.display()));
            })
            .ok()
    }
}

/// Stage a second name for the same bytes when the volumes allow it. Never
/// fall back to a space-consuming copy on the same volume. A rename publishes
/// only a complete file and never writes through an existing destination.
fn stage(source: &Path, mut file: File, destination: &Path) -> Result<(), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let temporary = destination.with_file_name(format!(".part-{}-{sequence}", std::process::id()));
    let prepare = || -> io::Result<()> {
        match fs::hard_link(source, &temporary) {
            Ok(()) => {
                let same_file = (|| {
                    let linked = open_regular_nofollow(&temporary).map_err(io::Error::other)?;
                    if retained_file_identity(&file)? != retained_file_identity(&linked)? {
                        return Err(io::Error::other("the archive changed while it was staged"));
                    }
                    Ok(())
                })();
                if let Err(error) = same_file {
                    let _ = fs::remove_file(&temporary);
                    return Err(error);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                let mut copy = options.open(&temporary)?;
                let copied = file.rewind().and_then(|()| io::copy(&mut file, &mut copy));
                drop(copy);
                if let Err(error) = copied {
                    let _ = fs::remove_file(&temporary);
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
        drop(file);
        let published = fs::rename(&temporary, destination);
        // A rename between two names for the same file can be a no-op.
        match fs::remove_file(&temporary) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => published,
            cleaned => published.and(cleaned),
        }
    };
    prepare().map_err(|error| format!("could not stage {}: {error}", destination.display()))
}

fn remove_file(path: &Path) -> Result<(), String> {
    fs::remove_file(path).map_err(|error| format!("could not remove {}: {error}", path.display()))
}

fn delete_entry(path: &Path) -> Result<(), String> {
    if fs::symlink_metadata(path).is_ok_and(|info| info.is_dir()) {
        // remove_dir_all does not descend into symlinks or Windows junctions.
        fs::remove_dir_all(path)
            .map_err(|error| format!("could not remove {}: {error}", path.display()))
    } else {
        remove_file(path)
    }
}

pub(super) fn upgrade_lock() -> Option<InstallLock> {
    InstallHold::current_lock(&super::upgrade::current_manifest().ok()?)
}

/// Fallback users that do not go through a batch still check the same digest
/// at their point of use. Verify here too, before adding a new cache entry.
pub(super) fn download(
    cache: Option<&ArchiveCache<'_>>,
    addresses: super::archive_source::Addresses<'_>,
    digest: &str,
    destination: &Path,
) -> Result<(), super::archive_source::FileError> {
    if super::upgrade_prefetch::take(digest, destination) {
        return Ok(());
    }
    if let Some(cache) = cache {
        if cache.reuse(digest, destination).is_some() {
            return Ok(());
        }
    }
    let local = super::archive_source::Run::default();
    let sources = cache.map_or(&local, ArchiveCache::sources);
    super::archive_source::download_watched(sources, addresses, digest, destination)?;
    if let Some(cache) = cache {
        cache.keep(destination, digest);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs::FileTimes, os::unix::fs::symlink};

    use cortexkit_test_support::ScratchDir;

    use super::*;

    fn lock(root: &ScratchDir) -> InstallLock {
        InstallLock::acquire_within(
            &root.join("installer-manifest.json"),
            "test",
            Duration::ZERO,
        )
        .unwrap()
    }

    #[test]
    fn a_bad_cached_digest_is_deleted_without_staging_the_archive() {
        let root = ScratchDir::new("cached-wrong-digest");
        let lock = lock(&root);
        let cache = lock.archive_cache().with_free(|_| Some(u64::MAX));
        let archive = root.join("archive.zip");
        fs::write(&archive, b"release archive").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"release archive"));
        cache.keep(&archive, &digest);
        let file = cache.folder.join(&digest);
        assert!(file.is_file());
        fs::remove_file(&archive).unwrap();
        fs::write(&file, b"different bytes").unwrap();

        assert_eq!(cache.reuse(&digest, &archive), None);
        assert!(!archive.exists());
        assert!(!file.exists());
    }

    #[test]
    fn cache_does_not_follow_links_to_archives_or_to_the_cache_directory() {
        let root = ScratchDir::new("cached-symlink");
        let lock = lock(&root);
        let cache = lock.archive_cache().with_free(|_| Some(u64::MAX));
        let external = root.join("external");
        file_modes::create_private_directory(&external).unwrap();
        let digest = format!("{:x}", Sha256::digest(b"release archive"));
        let valid = external.join(&digest);
        fs::write(&valid, b"release archive").unwrap();
        symlink(&external, &cache.folder).unwrap();
        let archive = root.join("archive.zip");
        assert_eq!(cache.reuse(&digest, &archive), None);
        cache.remove();
        assert!(valid.is_file());

        fs::remove_file(&cache.folder).unwrap();
        file_modes::create_private_directory(&cache.folder).unwrap();
        symlink(&valid, cache.folder.join(&digest)).unwrap();
        assert_eq!(cache.reuse(&digest, &archive), None);
        assert!(!archive.exists());
        assert_eq!(fs::read(&valid).unwrap(), b"release archive");
    }

    #[test]
    fn prune_removes_only_archives_older_than_seven_days() {
        let root = ScratchDir::new("cached-expiry");
        let lock = lock(&root);
        let cache = lock.archive_cache().with_free(|_| Some(u64::MAX));
        let store = |bytes: &str| {
            let archive = root.join("archive.zip");
            fs::write(&archive, bytes).unwrap();
            let digest = format!("{:x}", Sha256::digest(bytes));
            cache.keep(&archive, &digest);
            fs::remove_file(archive).unwrap();
            cache.folder.join(digest)
        };
        let expired = store("expired");
        let fresh = store("fresh");
        File::open(&expired)
            .unwrap()
            .set_times(
                FileTimes::new()
                    .set_modified(SystemTime::now() - MAX_AGE - Duration::from_secs(60)),
            )
            .unwrap();

        cache.prune();
        assert!(!expired.exists());
        assert!(fresh.is_file());
    }
}
