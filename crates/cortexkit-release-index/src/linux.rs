//! Shared Linux install paths, release policy, and kept index storage.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{open, openat, Mode, OFlags};
use semver::Version;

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

const GENERATION_PREFIX: &str = "gen-";
const INDEX: &str = "index.json";
const SIGNATURE: &str = "index.json.sig";
const READ_ATTEMPTS: usize = 3;

/// The `current` symlink the install journal swaps or removes.
pub fn current_path(root: &Path) -> PathBuf {
    root.join("current")
}

/// The exact index bytes and base64 signature from a single generation.
/// Reading the pair does not authenticate it.
#[derive(Debug)]
pub struct KeptPair {
    pub bytes: Vec<u8>,
    pub signature: String,
}

/// Read both files relative to one directory descriptor. `NotFound` means
/// no complete pair could be found; other errors mean the pair is unreadable.
pub fn read_kept_pair(root: &Path) -> io::Result<KeptPair> {
    read_with(root, || {})
}

fn read_with(root: &Path, mut after_index: impl FnMut()) -> io::Result<KeptPair> {
    let mut generation = current_generation(root)?;
    for _ in 1..READ_ATTEMPTS {
        match read_generation(root, &generation, &mut after_index) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let next = current_generation(root)?;
                if next == generation {
                    return Err(error);
                }
                generation = next;
            }
            result => return result,
        }
    }
    read_generation(root, &generation, &mut after_index)
}

fn read_generation(
    root: &Path,
    generation: &Path,
    after_index: &mut impl FnMut(),
) -> io::Result<KeptPair> {
    // Resolve the target from a single symlink snapshot. If it disappears
    // before open, the caller can still tell whether `current` has changed.
    let dir = open(
        root.join(generation),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let read = |name| -> io::Result<Vec<u8>> {
        let mut file = File::from(openat(
            &dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular index file",
            ));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = read(INDEX)?;
    after_index();
    let signature = String::from_utf8(read(SIGNATURE)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(KeptPair { bytes, signature })
}

fn is_generation_name(path: &Path) -> bool {
    path.file_name() == Some(path.as_os_str())
        && path
            .as_os_str()
            .as_encoded_bytes()
            .starts_with(GENERATION_PREFIX.as_bytes())
}

/// The relative generation name `current` points to. Capture this under the
/// install lock before swapping the symlink, for use by [`cleanup_generations`].
pub fn current_generation(root: &Path) -> io::Result<PathBuf> {
    let generation = fs::read_link(current_path(root))?;
    if !is_generation_name(&generation) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid release index generation name",
        ));
    }
    Ok(generation)
}

/// Write and sync a private generation without publishing it. The returned
/// name is relative to `root`; use it as the target of the journaled `current`
/// symlink swap. An undone swap can leave an unused generation for later cleanup.
pub fn stage_generation(root: &Path, bytes: &[u8], signature: &str) -> io::Result<PathBuf> {
    DirBuilder::new().mode(0o700).recursive(true).create(root)?;
    let generation = tempfile::Builder::new()
        .prefix(GENERATION_PREFIX)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(root)?;
    fs::set_permissions(generation.path(), Permissions::from_mode(0o700))?;
    for (name, contents) in [(INDEX, bytes), (SIGNATURE, signature.as_bytes())] {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(generation.path().join(name))?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.write_all(contents)?;
        file.sync_all()?;
    }
    File::open(generation.path())?.sync_all()?;
    File::open(root)?.sync_all()?;
    Ok(generation.keep().file_name().unwrap().into())
}

/// After commit, under the install lock, keep the current generation and the
/// generation that `current` named immediately before the swap, if any.
pub fn cleanup_generations(root: &Path, previous: Option<&Path>) -> io::Result<()> {
    let current = current_generation(root)?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = PathBuf::from(entry.file_name());
        if name != current
            && Some(name.as_path()) != previous
            && is_generation_name(&name)
            && entry.file_type()?.is_dir()
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    File::open(root)?.sync_all()
}

#[cfg(test)]
mod tests;
