//! Shared Linux install paths, release policy, and kept index storage.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use semver::Version;

use crate::kept;

/// Compatibility exports. New callers should use the portable [`crate::kept`] module.
pub use kept::{current_path, stage_generation, KeptPair};

pub const LINUX_APP_ID: &str = "alfonso-desktop";

/// A reserved floor that never admits a release.
pub const RESERVED_LINUX_RELEASE_FLOOR: Version = Version::new(u64::MAX, u64::MAX, u64::MAX);

/// The shipped Linux floor. Use the reserved value until a release is enabled.
pub const LINUX_RELEASE_FLOOR: Version = RESERVED_LINUX_RELEASE_FLOOR;

pub fn linux_release_floor() -> Version {
    #[cfg(feature = "test-support")]
    if let Some(floor) = std::env::var("SUBC_TEST_LINUX_APP_FLOOR")
        .ok()
        .and_then(|floor| Version::parse(&floor).ok())
    {
        return floor;
    }
    LINUX_RELEASE_FLOOR
}

/// Compare SemVer precedence (ignoring build metadata). An absent or invalid
/// version does not pass, and the sentinel admits nothing, including itself.
pub fn meets_linux_release_floor(version: Option<&str>, floor: &Version) -> bool {
    *floor != RESERVED_LINUX_RELEASE_FLOOR
        && version
            .and_then(|version| Version::parse(version).ok())
            .is_some_and(|version| version.cmp_precedence(floor).is_ge())
}

/// App paths sharing one snapshot of the user's XDG data home.
#[derive(Clone, Debug)]
pub struct LinuxPaths {
    data_home: PathBuf,
}

impl LinuxPaths {
    pub fn from_env() -> io::Result<Self> {
        Self::from_data_home(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
    }

    fn from_data_home(xdg: Option<OsString>, home: Option<OsString>) -> io::Result<Self> {
        let data_home = if let Some(xdg) = xdg.filter(|value| !value.is_empty()) {
            PathBuf::from(xdg)
        } else {
            let home = home.filter(|value| !value.is_empty()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "the user home directory is unavailable",
                )
            })?;
            PathBuf::from(home).join(".local/share")
        };
        Ok(Self { data_home })
    }

    pub fn data_directory(&self) -> PathBuf {
        self.data_home.join("cortexkit")
    }

    pub fn app_install_path(&self) -> PathBuf {
        self.data_directory()
            .join("apps")
            .join(LINUX_APP_ID)
            .join(LINUX_APP_ID)
    }

    pub fn release_index_dir(&self) -> PathBuf {
        self.data_directory().join("release-index")
    }

    pub fn launcher_path(&self) -> PathBuf {
        self.data_home
            .join("applications/io.cortexkit.alfonso-desktop.desktop")
    }

    pub fn ck_path(&self) -> PathBuf {
        self.data_directory().join("cmd/ck")
    }
}

/// Deprecated compatibility reader; use [`kept::read_kept_pair`] for a verified
/// pair and typed failures. Callers of this API must still verify the raw pair.
pub fn read_kept_pair(root: &Path) -> io::Result<KeptPair> {
    read_with(root, || {})
}

fn read_with(root: &Path, after_index: impl FnMut()) -> io::Result<KeptPair> {
    kept::read_with(root, after_index, || {})
        .map(|(_, pair)| pair)
        .map_err(Into::into)
}

/// Deprecated compatibility wrapper; use [`kept::current_generation`] for
/// the relative generation name and typed failures.
pub fn current_generation(root: &Path) -> io::Result<PathBuf> {
    kept::current_generation(root).map_err(Into::into)
}

/// Deprecated compatibility wrapper; use [`kept::prune_generations`] after
/// commit. This wrapper has no installed inventory and never prunes.
pub fn cleanup_generations(root: &Path, _previous: Option<&Path>) -> io::Result<()> {
    kept::prune_generations(root, None).map_err(Into::into)
}

#[cfg(test)]
mod tests;
