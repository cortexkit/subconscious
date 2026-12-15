//! The menu's per-user state and login entry live outside the installation.

use std::{env, io, path::PathBuf};

use crate::login_entry::LoginEntry;

#[derive(Debug)]
pub struct UserPaths {
    pub menu_dir: PathBuf,
    pub login_entry: LoginEntry,
}

impl UserPaths {
    pub fn discover() -> io::Result<Self> {
        #[cfg(not(windows))]
        let home = env::home_dir().ok_or_else(|| missing("home directory"))?;
        #[cfg(target_os = "macos")]
        {
            Self::from_home(&home)
        }
        #[cfg(target_os = "linux")]
        {
            Self::from_home(
                &home,
                env::var_os("XDG_STATE_HOME").map(PathBuf::from).as_deref(),
                env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).as_deref(),
            )
        }
        #[cfg(windows)]
        {
            Self::from_local_app_data(
                &env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .ok_or_else(|| missing("LOCALAPPDATA"))?,
                r"Software\Microsoft\Windows\CurrentVersion\Run",
            )
        }
    }

    #[cfg(target_os = "macos")]
    pub fn from_home(home: &std::path::Path) -> io::Result<Self> {
        require_absolute(home, "home directory")?;
        Ok(Self {
            menu_dir: home.join("Library/Application Support/CortexKit/menu"),
            login_entry: LoginEntry::at(home.join("Library/LaunchAgents/io.cortexkit.menu.plist")),
        })
    }

    #[cfg(target_os = "linux")]
    pub fn from_home(
        home: &std::path::Path,
        state_home: Option<&std::path::Path>,
        config_home: Option<&std::path::Path>,
    ) -> io::Result<Self> {
        require_absolute(home, "home directory")?;
        let state = state_home
            .filter(|path| path.is_absolute())
            .map_or_else(|| home.join(".local/state"), std::path::Path::to_path_buf);
        let config = config_home
            .filter(|path| path.is_absolute())
            .map_or_else(|| home.join(".config"), std::path::Path::to_path_buf);
        Ok(Self {
            menu_dir: state.join("cortexkit/menu"),
            login_entry: LoginEntry::at(config.join("autostart/cortexkit-menu.desktop")),
        })
    }

    #[cfg(windows)]
    pub fn from_local_app_data(local: &std::path::Path, login_key: &str) -> io::Result<Self> {
        require_absolute(local, "LOCALAPPDATA")?;
        Ok(Self {
            menu_dir: local.join("CortexKit").join("menu"),
            login_entry: LoginEntry::at(login_key.to_owned()),
        })
    }

    pub fn lock_path(&self) -> PathBuf {
        self.menu_dir.join("menu.lock")
    }

    pub fn state_path(&self) -> PathBuf {
        self.menu_dir.join("menu-state.json")
    }
}

fn missing(name: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("could not locate {name}"))
}

fn require_absolute(path: &std::path::Path, name: &str) -> io::Result<()> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be an absolute path"),
        ))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn paths_use_xdg_roots_or_home_fallbacks() {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join("state");
        let config = home.path().join("config");
        let paths = UserPaths::from_home(home.path(), Some(&state), Some(&config)).unwrap();
        assert_eq!(paths.lock_path(), state.join("cortexkit/menu/menu.lock"));
        paths
            .login_entry
            .enable(&home.path().join("ck-menu"))
            .unwrap();
        assert!(config.join("autostart/cortexkit-menu.desktop").is_file());

        let paths = UserPaths::from_home(home.path(), Some("relative".as_ref()), None).unwrap();
        assert_eq!(
            paths.state_path(),
            home.path()
                .join(".local/state/cortexkit/menu/menu-state.json")
        );
        paths
            .login_entry
            .enable(&home.path().join("ck-menu"))
            .unwrap();
        assert!(home
            .path()
            .join(".config/autostart/cortexkit-menu.desktop")
            .is_file());
    }
}
