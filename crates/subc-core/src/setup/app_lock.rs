//! The lock that the desktop app holds from its start to its end.
//!
//! The system releases it when the app's process ends, however it ends. Setup
//! takes the same lock while it replaces the app: an app that starts then never
//! finds half of its files. The app's helper programs don't hold it.

use std::{
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
};

/// Held while the app's files are replaced.
#[derive(Debug)]
pub(super) struct AppLock {
    /// None if the app never ran on this account, so there is no lock to take.
    _file: Option<File>,
}

/// Why the lock could not be taken.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Refused {
    /// The app has it.
    Running,
    /// The lock says nothing about the app, for example because its file is a
    /// link. The text names the technical cause.
    Unknown(String),
}

impl AppLock {
    /// Take the lock. Do this only right before the app's files change: an app
    /// that starts meanwhile may end at once.
    pub(super) fn take() -> Result<Self, Refused> {
        take_at(&place().map_err(Refused::Unknown)?, true)
    }

    /// Take the lock if it is free, for a command that also replaces an app
    /// that runs.
    pub(super) fn take_if_free() -> Option<Self> {
        Self::take()
            .inspect_err(|refused| {
                super::presentation::log(format!("the app's lock was not taken: {refused:?}"));
            })
            .ok()
    }
}

/// Look whether the lock is free, without keeping it or creating its file.
pub(super) fn look() -> Result<(), Refused> {
    take_at(&place().map_err(Refused::Unknown)?, false).map(drop)
}

fn take_at(path: &Path, create: bool) -> Result<AppLock, Refused> {
    let unknown = |error: String| Refused::Unknown(format!("{}: {error}", path.display()));
    let folder = path.parent().ok_or_else(|| unknown("no folder".into()))?;
    match fs::metadata(folder) {
        Ok(info) if info.is_dir() => {}
        Ok(_) => return Err(unknown("its folder is not a folder".into())),
        // A link that leads nowhere is there as well.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(folder).is_err() =>
        {
            return Ok(AppLock { _file: None });
        }
        Err(error) => return Err(unknown(error.to_string())),
    }
    let opened = match subc_os::open_regular_nofollow(path) {
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(AppLock { _file: None });
            }
            match create_private(path) {
                // The app created it first.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    subc_os::open_regular_nofollow(path)
                }
                created => created.map_err(subc_os::OpenRegularError::Io),
            }
        }
        opened => opened,
    };
    let file = opened.map_err(|error| unknown(error.to_string()))?;
    check_owner(path, &file).map_err(|error| unknown(error.to_string()))?;
    match file.try_lock() {
        Ok(()) => Ok(AppLock { _file: Some(file) }),
        Err(TryLockError::WouldBlock) => Err(Refused::Running),
        Err(TryLockError::Error(error)) => Err(unknown(error.to_string())),
    }
}

#[cfg(unix)]
fn create_private(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(windows)]
fn create_private(path: &Path) -> io::Result<File> {
    subc_os::windows_acl::create_private_file(path)
}

#[cfg(unix)]
fn check_owner(_path: &Path, file: &File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    if file.metadata()?.uid() == subc_os::effective_uid() {
        Ok(())
    } else {
        Err(io::Error::other("it belongs to another account"))
    }
}

#[cfg(windows)]
fn check_owner(path: &Path, _file: &File) -> io::Result<()> {
    subc_os::windows_acl::verify_current_owner(path, false)
}

/// The lock's file, exactly where the app has it. The app doesn't follow
/// environment variables here, so setup doesn't either.
fn place() -> Result<PathBuf, String> {
    let base = base().map_err(|error| format!("the app's settings folder: {error}"))?;
    let folder = base.join("Alfonso");
    #[cfg(target_os = "macos")]
    return Ok(folder.join(format!(
        "{}.lock",
        subc_daemon::operator_apps::COMPILED_APP.macos_bundle_id
    )));
    #[cfg(not(target_os = "macos"))]
    Ok(folder.join("running.lock"))
}

#[cfg(unix)]
fn base() -> io::Result<PathBuf> {
    let below = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".config"
    };
    Ok(home()?.join(below))
}

#[cfg(all(unix, not(any(test, feature = "test-support"))))]
fn home() -> io::Result<PathBuf> {
    subc_os::real_user_home_dir()
}

/// Tests must never touch the lock of an app that the developer uses.
#[cfg(all(unix, any(test, feature = "test-support")))]
fn home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("HOME is not set"))
}

#[cfg(all(windows, not(any(test, feature = "test-support"))))]
fn base() -> io::Result<PathBuf> {
    subc_os::roaming_app_data()
}

/// Tests must never touch the lock of an app that the developer uses.
#[cfg(all(windows, any(test, feature = "test-support")))]
fn base() -> io::Result<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("APPDATA is not set"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    /// Take a lock that was just released. A program that another test starts
    /// at this moment has the open file too, until its own code runs.
    fn take_released(path: &Path) -> AppLock {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match take_at(path, true) {
                Err(Refused::Running) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                taken => return taken.unwrap(),
            }
        }
    }

    #[test]
    fn app_lock_is_free_taken_or_unknown() {
        let root = ScratchDir::new("app-lock");
        let path = root.join("Alfonso/running.lock");
        // The app never ran here. Nothing is created for it.
        assert!(take_at(&path, true).unwrap()._file.is_none());
        assert!(!path.parent().unwrap().exists());

        fs::create_dir(path.parent().unwrap()).unwrap();
        assert!(take_at(&path, false).unwrap()._file.is_none());
        assert!(!path.exists());
        let held = take_at(&path, true).unwrap();
        assert!(held._file.is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        for create in [false, true] {
            assert_eq!(take_at(&path, create).unwrap_err(), Refused::Running);
        }
        drop(held);
        drop(take_released(&path));
        fs::remove_file(&path).unwrap();

        let unknown = || matches!(take_at(&path, true), Err(Refused::Unknown(_)));
        fs::create_dir(&path).unwrap();
        assert!(unknown(), "a folder in its place");
        fs::remove_dir(&path).unwrap();
        #[cfg(unix)]
        {
            let real = root.join("real.lock");
            fs::write(&real, b"").unwrap();
            std::os::unix::fs::symlink(&real, &path).unwrap();
            assert!(unknown(), "a link in its place");
            fs::remove_file(&path).unwrap();
            fs::remove_dir(path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(root.join("gone"), path.parent().unwrap()).unwrap();
            assert!(unknown(), "a folder that is a link to nowhere");
        }
    }
}
