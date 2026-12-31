//! One installer command at a time per install root.
//!
//! Setup, upgrade, uninstall and the verified bootstrap helper all recover or
//! update the same journal and inventory. The advisory lock on `installer.lock`
//! (`flock` on Unix, `LockFileEx` on Windows) covers recovery, ownership checks,
//! placement and commit. It is released while waiting for confirmation, then
//! reacquired before revalidating the plan. The OS releases it on process exit.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    process,
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};

/// How long a second command waits for the first to finish.
pub(crate) const WAIT: Duration = Duration::from_secs(30);

/// How the refusal of a second installer command begins.
pub const BUSY: &str = "refusal: another installer command";

pub(super) const LOCK_NAME: &str = "installer.lock";
/// Names the command holding the lock. A separate file, because on Windows
/// the locked file cannot be read by anyone else while it is held.
pub(super) const HOLDER_NAME: &str = "installer.lock.holder";

/// What the holder note says while a new version of the app is put in place.
/// The service then refuses to open the app.
pub(super) const PLACING: &str = "ck app place-waiting";

/// Why the lock could not be taken.
#[derive(Debug)]
pub(super) enum Refusal {
    /// Another command has it. `placing` tells that it puts the app in place.
    Held {
        placing: bool,
        message: String,
    },
    Failed(String),
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<Refusal> for String {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Held { message, .. } | Refusal::Failed(message) => message,
        }
    }
}

/// Held for as long as an installer command may change the install root.
#[derive(Debug)]
pub struct InstallLock {
    _held: Arc<Held>,
}

/// The locked file and the holder note naming this command. Shared between
/// the [`InstallHold`] an applying command takes first and the inventories
/// it loads afterwards, and released when the last of them is dropped.
#[derive(Debug)]
struct Held {
    _file: File,
    lock: PathBuf,
    holder: PathBuf,
    sources: super::archive_source::Run,
}

/// The lock an applying command (`ck upgrade`, the app's upgrade) takes
/// before it reads anything it will act on: discovery, the roster, the
/// ownership check, planning and every inventory it then loads run under
/// this one hold. Later acquisitions of the same lock in this process share
/// it instead of waiting on it.
#[derive(Debug)]
pub struct InstallHold {
    _lock: InstallLock,
}

/// The one hold this process has taken, which later acquisitions of the same
/// lock share.
static PROCESS_HOLD: Mutex<Option<Weak<Held>>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootAccess {
    CreateOrTighten,
    Existing,
    /// The root exists. Only the lock file may be created.
    Installed,
    FirstInstall,
}

impl InstallHold {
    /// Takes the install lock for the root holding `manifest`, waiting up
    /// to `wait`, and keeps it until the hold is dropped.
    pub(crate) fn take(manifest: &Path, command: &str, wait: Duration) -> Result<Self, String> {
        Ok(Self::register(InstallLock::acquire_within(
            manifest, command, wait,
        )?))
    }

    /// The installed handoff already has a lock file. Refuse rather than
    /// creating it or changing the root before validating the handoff.
    pub(super) fn take_existing(manifest: &Path, command: &str) -> Result<Self, String> {
        Self::take_existing_within(manifest, command, WAIT)
    }

    /// [`Self::take_existing`] with its own waiting limit, for a command that
    /// must not create or change anything in the root.
    pub(super) fn take_existing_within(
        manifest: &Path,
        command: &str,
        wait: Duration,
    ) -> Result<Self, String> {
        Ok(Self::register(InstallLock::acquire(
            manifest,
            command,
            wait,
            RootAccess::Existing,
        )?))
    }

    /// Take the lock to put a waiting app version in place, without waiting.
    pub(super) fn take_to_place_app(manifest: &Path) -> Result<Self, Refusal> {
        Ok(Self::register(InstallLock::acquire_or_refuse(
            manifest,
            PLACING,
            Duration::ZERO,
            RootAccess::Existing,
        )?))
    }

    /// Take the lock of an existing install without waiting. The root is never
    /// created and its permissions stay as they are.
    pub(super) fn take_now(manifest: &Path, command: &str) -> Result<Self, Refusal> {
        Self::take_installed_within(manifest, command, Duration::ZERO)
    }

    pub(super) fn take_installed_within(
        manifest: &Path,
        command: &str,
        wait: Duration,
    ) -> Result<Self, Refusal> {
        Ok(Self::register(InstallLock::acquire_or_refuse(
            manifest,
            command,
            wait,
            RootAccess::Installed,
        )?))
    }

    /// Take the lock of an existing install for work that can wait for another
    /// time. `None` means that another command has it.
    pub(crate) fn take_if_free(manifest: &Path, command: &str) -> Result<Option<Self>, String> {
        match Self::take_now(manifest, command) {
            Ok(hold) => Ok(Some(hold)),
            Err(Refusal::Held { .. }) => Ok(None),
            Err(Refusal::Failed(error)) => Err(error),
        }
    }

    pub(super) fn take_first_install(manifest: &Path) -> Result<Self, String> {
        Ok(Self::register(InstallLock::acquire(
            manifest,
            "ck desktop bootstrap",
            WAIT,
            RootAccess::FirstInstall,
        )?))
    }

    fn register(lock: InstallLock) -> Self {
        *PROCESS_HOLD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(Arc::downgrade(&lock._held));
        Self { _lock: lock }
    }

    /// Whether another command has the lock now, and if so, whether it puts the
    /// app in place. This only looks and creates nothing.
    pub(super) fn held_by_another(manifest: &Path) -> Option<bool> {
        if Self::is_held(manifest) {
            return None;
        }
        let file = open_lock_file_with_create(&manifest.with_file_name(LOCK_NAME), false).ok()?;
        matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)).then(|| {
            holder_note(&manifest.with_file_name(HOLDER_NAME))
                .is_some_and(|note| note.ends_with(PLACING))
        })
    }

    /// Whether this process holds the lock for the root holding `manifest`
    /// through an [`InstallHold`].
    pub(super) fn is_held(manifest: &Path) -> bool {
        Self::current_lock(manifest).is_some()
    }

    pub(super) fn current_lock(manifest: &Path) -> Option<InstallLock> {
        let path = manifest.parent()?.join(LOCK_NAME);
        PROCESS_HOLD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
            .filter(|held| held.lock == path)
            .map(|held| InstallLock { _held: held })
    }

    /// Discard downloads once the applying command has finished successfully.
    #[doc(hidden)]
    pub fn clear_downloads(&self) {
        self._lock.archive_cache().remove();
    }

    pub(super) fn prune_downloads(&self) {
        self._lock.archive_cache().prune();
    }

    /// Once the update can change the installation, forget the download kept
    /// by an earlier Setup. On an otherwise idle run this may be the only change.
    #[doc(hidden)]
    pub fn discard_first_app_for_run(
        &self,
        run: &super::update_run::UpdateRun,
    ) -> Result<(), String> {
        let root = self
            ._lock
            ._held
            .lock
            .parent()
            .expect("lock is in the install root");
        super::first_app::discard_for_run(root, run)
    }
}

impl InstallLock {
    pub(super) fn sources(&self) -> &super::archive_source::Run {
        &self._held.sources
    }

    pub(super) fn archive_cache(&self) -> super::archive_cache::ArchiveCache<'_> {
        super::archive_cache::ArchiveCache::new(
            self,
            self._held
                .lock
                .parent()
                .expect("lock is in the install root"),
        )
    }

    /// Locks the install root holding `manifest`, waiting up to `wait` for
    /// another installer command to finish. `command` names this one in the
    /// refusal another command would see.
    pub(crate) fn acquire_within(
        manifest: &Path,
        command: &str,
        wait: Duration,
    ) -> Result<InstallLock, String> {
        Self::acquire(manifest, command, wait, RootAccess::CreateOrTighten)
    }

    fn acquire(
        manifest: &Path,
        command: &str,
        wait: Duration,
        access: RootAccess,
    ) -> Result<InstallLock, String> {
        Self::acquire_or_refuse(manifest, command, wait, access).map_err(String::from)
    }

    fn acquire_or_refuse(
        manifest: &Path,
        command: &str,
        wait: Duration,
        access: RootAccess,
    ) -> Result<InstallLock, Refusal> {
        let root = manifest.parent().ok_or_else(|| {
            format!(
                "installer manifest {} has no parent directory",
                manifest.display()
            )
        })?;
        let path = root.join(LOCK_NAME);
        let holder = root.join(HOLDER_NAME);
        if access == RootAccess::FirstInstall {
            // Lock acquisition would replace this path even if it were a link.
            check_holder(&holder)?;
        }
        if let Some(held) = PROCESS_HOLD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
            .filter(|held| held.lock == path)
        {
            return Ok(InstallLock { _held: held });
        }
        let file = match access {
            RootAccess::CreateOrTighten => {
                super::file_modes::ensure_owned_directory(root, 0o700)?;
                open_lock_file(&path)?
            }
            RootAccess::Existing => {
                check_existing_root(root)?;
                open_lock_file_with_create(&path, false)?
            }
            RootAccess::Installed => {
                check_existing_root(root)?;
                open_lock_file(&path)?
            }
            RootAccess::FirstInstall => {
                if fs::symlink_metadata(root)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                {
                    if let Some(parent) = root.parent() {
                        super::file_modes::ensure_private_parents(parent)?;
                    }
                    match subc_os::create_private_directory_exclusive(root) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) => {
                            return Err(
                                format!("could not create {}: {error}", root.display()).into()
                            );
                        }
                    }
                }
                // Another CortexKit product, such as the Magic Context plugin,
                // may have created the folder readable by everybody. The
                // caller has already checked that nothing in it stops a first
                // install, so a refusal for its content never reaches this.
                check_owned_root(root)?;
                super::file_modes::make_owned_directory_private(root)?;
                check_existing_root(root)?;
                open_lock_file(&path)?
            }
        };
        let deadline = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(TryLockError::WouldBlock) => {
                    let note = holder_note(&holder);
                    let placing = note.as_ref().is_some_and(|note| note.ends_with(PLACING));
                    let holder = note.map_or_else(
                        || "another installer command".to_string(),
                        |text| format!("another installer command ({text})"),
                    );
                    let message = format!(
                        "refusal: {holder} is changing the install at {}; it still held {} after {} s. Wait for it to finish and run the command again",
                        root.display(),
                        path.display(),
                        wait.as_secs()
                    );
                    return Err(Refusal::Held { placing, message });
                }
                Err(TryLockError::Error(error)) => {
                    return Err(format!("could not lock {}: {error}", path.display()).into())
                }
            }
        }
        if access != RootAccess::CreateOrTighten {
            check_holder(&holder)?;
        }
        // Only a courtesy for the refusal text: a failure here does not
        // weaken the lock itself.
        let _ = write_holder(&holder, &format!("pid {}, {command}\n", process::id()));
        Ok(InstallLock {
            _held: Arc::new(Held {
                _file: file,
                lock: path,
                holder,
                sources: super::archive_source::Run::default(),
            }),
        })
    }
}

/// Who holds the lock. The note appears a moment after the lock was taken.
fn holder_note(holder: &Path) -> Option<String> {
    for attempt in 0..5 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(20));
        }
        let note = read_regular(holder).map(|text| text.trim().to_string());
        if let Some(note) = note.filter(|note| !note.is_empty()) {
            return Some(note);
        }
    }
    None
}

/// Say in the holder note that this command, which has the lock, puts the app
/// in place, until the returned value is dropped.
pub(super) fn note_placing(manifest: &Path) -> impl Drop {
    struct Restore(PathBuf, Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(note) = &self.1 {
                let _ = write_holder(&self.0, note);
            }
        }
    }
    let holder = manifest.with_file_name(HOLDER_NAME);
    let before = read_regular(&holder);
    let _ = write_holder(&holder, &format!("pid {}, {PLACING}\n", process::id()));
    Restore(holder, before)
}

impl Drop for Held {
    fn drop(&mut self) {
        // Removed while still holding the lock, so it never names a command
        // that has finished. Only a regular file is removed: anything else
        // there is not ours.
        if fs::symlink_metadata(&self.holder).is_ok_and(|metadata| metadata.is_file()) {
            let _ = fs::remove_file(&self.holder);
        }
        // Unlock explicitly instead of waiting for the last descriptor to
        // close: a concurrent fork can inherit it until the child execs.
        #[cfg(unix)]
        let _ = self._file.unlock();
    }
}

/// Writes the holder note to a new file with a name no one can have
/// prepared (pid and time), created exclusively and without following a
/// link, then renames it over the holder path. The rename replaces whatever
/// entry is there, a link included, rather than writing through it.
pub(crate) fn write_holder(holder: &Path, text: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        super::file_modes::write_atomic(holder, text.as_bytes(), 0o600, 0o600)
    }
    #[cfg(not(unix))]
    {
        use std::io::Write as _;
        let parent = holder.parent().ok_or("holder has no parent")?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let temporary = parent.join(format!(".{HOLDER_NAME}.{}.{nonce}", process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let written = (|| {
            let mut file = options.open(&temporary)?;
            if is_reparse_point(&file.metadata()?) {
                return Err(std::io::Error::other("the new holder file is a link"));
            }
            file.write_all(text.as_bytes())?;
            drop(file);
            fs::rename(&temporary, holder)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written.map_err(|error| format!("could not write {}: {error}", holder.display()))
    }
}

/// `FILE_FLAG_OPEN_REPARSE_POINT`: open a link itself, never its target.
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Whether an opened file is a link (a reparse point) rather than a file.
#[cfg(windows)]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

/// Opens (creating if needed) the lock file, refusing anything but a regular
/// file this account owns: a link there could point the lock, and with it
/// the installer, at a file that is not the installer's.
pub(crate) fn open_lock_file(path: &Path) -> Result<File, String> {
    open_lock_file_with_create(path, true)
}

fn open_lock_file_with_create(path: &Path, create: bool) -> Result<File, String> {
    let refuse = |what: &str| {
        format!(
            "refusal: install lock {} is {what}; remove it and run the command again",
            path.display()
        )
    };
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => return Err(refuse("a link")),
        Ok(metadata) if !metadata.is_file() => return Err(refuse("not a regular file")),
        _ => {}
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Refuses a link that appears between the check above and the open.
        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // Opens a link that appears after the check above as itself, which
        // the reparse-point check below then refuses.
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("could not open {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
    if is_reparse_point(&metadata) {
        return Err(refuse("a link"));
    }
    if !metadata.is_file() {
        return Err(refuse("not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.uid() != rustix::process::geteuid().as_raw() {
            return Err(refuse("owned by another account"));
        }
    }
    Ok(file)
}

pub(super) fn check_holder(holder: &Path) -> Result<(), String> {
    match fs::symlink_metadata(holder) {
        Ok(metadata) if metadata.is_file() && !is_reparse_point(&metadata) => Ok(()),
        Ok(_) => Err(format!(
            "install lock holder {} is not a regular file",
            holder.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not inspect {}: {error}", holder.display())),
    }
}

fn root_metadata(root: &Path) -> Result<fs::Metadata, String> {
    let metadata = fs::symlink_metadata(root)
        .map_err(|error| format!("could not inspect install root {}: {error}", root.display()))?;
    if !metadata.is_dir() || is_reparse_point(&metadata) {
        return Err(format!(
            "install root {} is not a regular directory",
            root.display()
        ));
    }
    Ok(metadata)
}

/// The root is a real directory of this account, whoever may read it.
pub(super) fn check_owned_root(root: &Path) -> Result<(), String> {
    #[cfg_attr(not(unix), allow(unused_variables))]
    let metadata = root_metadata(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.uid() != rustix::process::geteuid().as_raw() {
            return Err(format!(
                "install root {} belongs to another account",
                root.display()
            ));
        }
    }
    #[cfg(windows)]
    subc_os::windows_acl::verify_current_owner(root, true).map_err(|error| {
        format!(
            "install root {} belongs to another account: {error}",
            root.display()
        )
    })?;
    Ok(())
}

pub(super) fn check_existing_root(root: &Path) -> Result<(), String> {
    #[cfg_attr(not(unix), allow(unused_variables))]
    let metadata = root_metadata(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o7077 != 0 {
            return Err(format!(
                "install root {} is not a private owned directory",
                root.display()
            ));
        }
    }
    #[cfg(windows)]
    subc_os::windows_acl::verify_private_dir(root).map_err(|error| {
        format!(
            "install root {} is not a private owned directory: {error}",
            root.display()
        )
    })?;
    Ok(())
}

/// The text of `path` when it is a regular file, never following a link.
pub(crate) fn read_regular(path: &Path) -> Option<String> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())
        .and_then(|_| fs::read_to_string(path).ok())
}

#[cfg(test)]
mod tests;
