use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(crate) fn default_safety_data_directory() -> PathBuf {
    // Setup recorded the marker in LOCALAPPDATA on Windows, even with XDG set.
    #[cfg(windows)]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local_app_data).join("cortexkit");
    }
    crate::daemon_config::default_data_home().join("cortexkit")
}

/// The per-user marker shared by the daemon and older setup clients.
pub fn safety_asked_path(data_directory: &Path) -> PathBuf {
    data_directory.join("safety-level-asked")
}

/// Record the answer without replacing an existing marker.
pub fn record_safety_asked(data_directory: &Path) -> io::Result<()> {
    let path = safety_asked_path(data_directory);
    fs::create_dir_all(data_directory)?;
    #[cfg(windows)]
    let created = subc_os::windows_acl::create_private_file(&path);
    #[cfg(not(windows))]
    let created = {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(unix)]
        options.mode(0o600);
        options.open(&path)
    };
    match created {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}
