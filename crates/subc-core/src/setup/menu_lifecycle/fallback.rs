//! This path is used only when the OS cannot start `ck-menu --forget`.

use std::{
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
};

pub(super) fn forget() -> io::Result<()> {
    let paths = Paths::discover()?;
    forget_with_lock(&paths.dir, || paths.remove_login_entry())
}

fn forget_with_lock(
    dir: &Path,
    remove_login_entry: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let path = dir.join("menu.lock");
    fs::create_dir_all(dir)?;
    let opened = open_lock(&path, true)?;
    match opened.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(io::Error::other("the CortexKit menu is running"))
        }
        Err(TryLockError::Error(error)) => return Err(error),
    }
    // The menu unlinks the lock on --forget. Do not clean up under the
    // guard for an unlinked file if a contender has created a new lock.
    let named = open_lock(&path, false)?;
    #[cfg(unix)]
    let identity = subc_os::retained_file_identity;
    #[cfg(windows)]
    let identity = subc_os::retained_file_index;
    if identity(&opened)? != identity(&named)? {
        return Err(io::Error::other("menu.lock changed during cleanup"));
    }
    drop(named);
    remove_login_entry()?;
    ignore_missing(fs::remove_file(dir.join("menu-state.json")))?;
    fs::remove_file(path)?;
    drop(opened);
    Ok(())
}

#[cfg(unix)]
fn open_lock(path: &Path, create: bool) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    let mut flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if create {
        flags |= OFlags::CREATE;
    }
    let file = File::from(open(path, flags, Mode::RUSR | Mode::WUSR)?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::other(
            "menu.lock must be a regular file without hard links",
        ));
    }
    Ok(file)
}

#[cfg(windows)]
fn open_lock(path: &Path, create: bool) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(
            "menu.lock must be a regular file, not a reparse point",
        ));
    }
    Ok(file)
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

struct Paths {
    dir: PathBuf,
    #[cfg(unix)]
    login_entry: PathBuf,
}

impl Paths {
    fn discover() -> io::Result<Self> {
        #[cfg(unix)]
        let home = absolute(std::env::home_dir(), "home directory")?;
        #[cfg(target_os = "macos")]
        let paths = Self {
            dir: home.join("Library/Application Support/CortexKit/menu"),
            login_entry: home.join("Library/LaunchAgents/io.cortexkit.menu.plist"),
        };
        #[cfg(target_os = "linux")]
        let paths = Self::linux(
            &home,
            std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        );
        #[cfg(windows)]
        let local = absolute(
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            "LOCALAPPDATA",
        )?;
        #[cfg(windows)]
        let paths = Self {
            dir: local.join("CortexKit/menu"),
        };
        Ok(paths)
    }

    #[cfg(target_os = "linux")]
    fn linux(home: &Path, state_home: Option<PathBuf>, config_home: Option<PathBuf>) -> Self {
        let state = state_home
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".local/state"));
        let config = config_home
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        Self {
            dir: state.join("cortexkit/menu"),
            login_entry: config.join("autostart/cortexkit-menu.desktop"),
        }
    }

    fn remove_login_entry(&self) -> io::Result<()> {
        #[cfg(unix)]
        let result = fs::remove_file(&self.login_entry);
        #[cfg(windows)]
        let result = {
            use winreg::{
                enums::{HKEY_CURRENT_USER, KEY_SET_VALUE},
                RegKey,
            };

            RegKey::predef(HKEY_CURRENT_USER)
                .open_subkey_with_flags(
                    r"Software\Microsoft\Windows\CurrentVersion\Run",
                    KEY_SET_VALUE,
                )
                .and_then(|key| key.delete_value("CortexKit menu"))
        };
        ignore_missing(result)
    }
}

fn absolute(path: Option<PathBuf>, what: &str) -> io::Result<PathBuf> {
    path.filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other(format!("could not locate an absolute {what}")))
}
