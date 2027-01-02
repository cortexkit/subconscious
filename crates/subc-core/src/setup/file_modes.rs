use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use super::inventory::Inventory;

#[cfg(unix)]
use std::{
    ffi::OsString,
    fs::File,
    os::{
        fd::OwnedFd,
        unix::fs::{DirBuilderExt, PermissionsExt},
    },
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use rustix::{
    fs::{fchmod, fstat, open as rustix_open, FileType, Mode, OFlags},
    io::Errno,
};

pub(super) fn ensure_owned_directory(path: &Path, mode_ceiling: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        match open_nofollow(path, true) {
            Ok(fd) => {
                let (file_type, current_mode) = descriptor_type_and_mode(&fd, path)?;
                if file_type != FileType::Directory {
                    return Err(format!(
                        "managed directory {} is not a directory",
                        path.display()
                    ));
                }
                tighten(&fd, path, current_mode, mode_ceiling)
            }
            Err(error) if error == Errno::NOENT => {
                create_missing_parent_directories(path)?;
                create_directory_exact(path, mode_ceiling)
            }
            Err(error) => Err(format!(
                "could not securely open managed directory {}: {error}",
                path.display()
            )),
        }
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        if mode_ceiling & 0o077 == 0 {
            return subc_os::windows_acl::create_missing_private_dirs(path).map_err(|error| {
                format!(
                    "could not create managed directory {}: {error}",
                    path.display()
                )
            });
        }
        let _ = mode_ceiling;
        fs::create_dir_all(path).map_err(|error| {
            format!(
                "could not create managed directory {}: {error}",
                path.display()
            )
        })
    }
}

/// Closes an existing directory for other accounts. On Windows this also takes
/// away the access that its content inherited from it.
pub(super) fn make_owned_directory_private(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        if subc_os::windows_acl::verify_private_dir(path).is_ok() {
            return Ok(());
        }
        subc_os::windows_acl::create_private_dir(path).map_err(|error| {
            format!(
                "could not secure managed directory {}: {error}",
                path.display()
            )
        })
    }
    #[cfg(not(windows))]
    ensure_owned_directory(path, 0o700)
}

pub(super) fn tighten_owned_directory(path: &Path, mode_ceiling: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        let fd = match open_nofollow(path, true) {
            Ok(fd) => fd,
            Err(error) if is_missing_or_symlink(error) => return Ok(()),
            Err(error) if error == Errno::ACCESS => {
                let metadata = match fs::symlink_metadata(path) {
                    Ok(metadata) if metadata.file_type().is_dir() => metadata,
                    Ok(_) => return Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => {
                        return Err(format!(
                            "could not inspect managed directory {}: {error}",
                            path.display()
                        ));
                    }
                };
                let current_mode = metadata.permissions().mode() & 0o7777;
                if current_mode & mode_ceiling == current_mode {
                    return Ok(());
                }
                return Err(format!(
                    "cannot securely open loose-mode managed directory {}",
                    path.display()
                ));
            }
            Err(error) => {
                return Err(format!(
                    "could not securely open managed directory {}: {error}",
                    path.display()
                ));
            }
        };
        let (file_type, current_mode) = descriptor_type_and_mode(&fd, path)?;
        if file_type != FileType::Directory {
            return Ok(());
        }
        tighten(&fd, path, current_mode, mode_ceiling)
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode_ceiling);
        Ok(())
    }
}

pub(super) fn directory_needs_tightening(path: &Path, mode_ceiling: u32) -> Result<bool, String> {
    #[cfg(unix)]
    {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_dir() => {
                let mode = metadata.permissions().mode() & 0o7777;
                Ok(mode & mode_ceiling != mode)
            }
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!(
                "could not inspect managed directory {}: {error}",
                path.display()
            )),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode_ceiling);
        Ok(false)
    }
}

/// Creates a private staging directory, or restricts access to an existing
/// ordinary directory at the staging path. Existing parents are left unchanged.
pub(crate) fn create_private_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        create_missing_parent_directories(path)?;
        create_directory_exact(path, 0o700)
    }
    #[cfg(windows)]
    {
        subc_os::windows_acl::create_private_dir(path).map_err(|error| {
            format!(
                "could not secure staging directory {}: {error}",
                path.display()
            )
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::create_dir_all(path).map_err(|error| {
            format!(
                "could not create staging directory {}: {error}",
                path.display()
            )
        })
    }
}

/// Creates only missing parent directories with owner-only access. Existing
/// parents belong to the user or the platform and are left unchanged.
pub(crate) fn ensure_private_parents(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        create_missing_parents(path)
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        let result = subc_os::windows_acl::create_missing_private_dirs(path);
        #[cfg(not(windows))]
        let result = fs::create_dir_all(path);
        result.map_err(|error| {
            format!(
                "could not create parent directory {}: {error}",
                path.display()
            )
        })
    }
}

pub(super) fn set_new_file_mode(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        let fd = open_nofollow(path, false).map_err(|error| {
            format!(
                "could not securely open new file {} to set its mode: {error}",
                path.display()
            )
        })?;
        let (file_type, _) = descriptor_type_and_mode(&fd, path)?;
        if file_type != FileType::RegularFile {
            return Err(format!("{} is not a regular file", path.display()));
        }
        set_descriptor_mode(&fd, path, mode)
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

#[cfg(unix)]
pub(super) fn create_new_file(path: &Path, mode: u32) -> Result<(), String> {
    let raw_mode = mode_from_u32(mode, path)?;
    let fd = rustix_open(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        raw_mode,
    )
    .map_err(|error| format!("could not securely create {}: {error}", path.display()))?;
    fchmod(&fd, raw_mode)
        .map_err(|error| format!("could not set mode on {}: {error}", path.display()))
}

pub(super) fn copy_file_with_mode(
    source: &Path,
    destination: &Path,
    mode: u32,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        let source_fd = rustix_open(
            source,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|error| format!("could not securely open {}: {error}", source.display()))?;
        let source_stat = fstat(&source_fd).map_err(|error| {
            format!(
                "could not inspect opened source {}: {error}",
                source.display()
            )
        })?;
        let source_type = FileType::from_raw_mode(source_stat.st_mode);
        if source_type != FileType::RegularFile {
            return Err(format!("{} is not a regular file", source.display()));
        }
        let mut source_file = File::from(source_fd);
        let mode = mode_from_u32(mode, destination)?;
        let destination_fd = rustix_open(
            destination,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|error| {
            format!(
                "could not securely create {}: {error}",
                destination.display()
            )
        })?;
        let mut destination_file = File::from(destination_fd);
        let result = (|| {
            std::io::copy(&mut source_file, &mut destination_file).map_err(|error| {
                format!(
                    "could not copy {} to {}: {error}",
                    source.display(),
                    destination.display()
                )
            })?;
            fchmod(&destination_file, mode).map_err(|error| {
                format!("could not set mode on {}: {error}", destination.display())
            })
        })();
        if result.is_err() {
            drop(destination_file);
            let _ = fs::remove_file(destination);
        }
        result
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        fs::copy(source, destination).map(|_| ()).map_err(|error| {
            format!(
                "could not copy {} to {}: {error}",
                source.display(),
                destination.display()
            )
        })
    }
}

pub(super) fn tighten_owned_file(path: &Path, mode_ceiling: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        tighten_owned_file_with_hook(path, mode_ceiling, || {})
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode_ceiling);
        Ok(())
    }
}

#[cfg(unix)]
fn tighten_owned_file_with_hook(
    path: &Path,
    mode_ceiling: u32,
    after_open: impl FnOnce(),
) -> Result<(), String> {
    let fd = match open_nofollow(path, false) {
        Ok(fd) => fd,
        Err(error) if is_missing_or_symlink(error) => return Ok(()),
        Err(error) if error == Errno::ACCESS => {
            let metadata = match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_file() => metadata,
                Ok(_) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => {
                    return Err(format!(
                        "could not inspect owned file {}: {error}",
                        path.display()
                    ));
                }
            };
            let current_mode = metadata.permissions().mode() & 0o7777;
            if current_mode & mode_ceiling == current_mode {
                return Ok(());
            }
            return Err(format!(
                "cannot securely open loose-mode owned file {}",
                path.display()
            ));
        }
        Err(error) => {
            return Err(format!(
                "could not securely open owned file {}: {error}",
                path.display()
            ));
        }
    };
    let (file_type, current_mode) = descriptor_type_and_mode(&fd, path)?;
    if file_type != FileType::RegularFile {
        return Ok(());
    }
    after_open();
    tighten(&fd, path, current_mode, mode_ceiling)
}

#[cfg(unix)]
fn open_nofollow(path: &Path, directory: bool) -> Result<OwnedFd, Errno> {
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    rustix_open(path, flags, Mode::empty())
}

#[cfg(unix)]
fn descriptor_type_and_mode(fd: &OwnedFd, path: &Path) -> Result<(FileType, u32), String> {
    let stat = fstat(fd)
        .map_err(|error| format!("could not inspect opened path {}: {error}", path.display()))?;
    let file_type = FileType::from_raw_mode(stat.st_mode);
    #[cfg(target_os = "linux")]
    let mode = Mode::from_raw_mode(stat.st_mode).as_raw_mode() & 0o7777;
    #[cfg(not(target_os = "linux"))]
    let mode = u32::from(Mode::from_raw_mode(stat.st_mode).as_raw_mode() & 0o7777);
    Ok((file_type, mode))
}

/// Takes away the mode bits above the ceiling. A file that has none of them isn't
/// touched: on Linux even the same mode again gives a file a new change time, and an
/// update compares that with the start of a running program that hides its own file
/// (`install_journal::activation::spawned_after_placement`).
#[cfg(unix)]
fn tighten(fd: &OwnedFd, path: &Path, current: u32, ceiling: u32) -> Result<(), String> {
    if current & ceiling == current {
        return Ok(());
    }
    set_descriptor_mode(fd, path, current & ceiling)
}

/// Changes the mode of the open descriptor, using the path only in errors.
#[cfg(unix)]
pub(crate) fn set_descriptor_mode(fd: &OwnedFd, path: &Path, mode: u32) -> Result<(), String> {
    let mode = mode_from_u32(mode, path)?;
    fchmod(fd, mode).map_err(|error| format!("could not set mode on {}: {error}", path.display()))
}

#[cfg(unix)]
fn is_missing_or_symlink(error: Errno) -> bool {
    error == Errno::NOENT || error == Errno::LOOP || error == Errno::NOTDIR
}

#[cfg(target_os = "linux")]
fn mode_from_u32(mode: u32, _path: &Path) -> Result<Mode, String> {
    Ok(Mode::from_raw_mode(mode))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn mode_from_u32(mode: u32, path: &Path) -> Result<Mode, String> {
    let raw_mode = u16::try_from(mode).map_err(|_| {
        format!(
            "mode for {} does not fit the platform's file mode type",
            path.display()
        )
    })?;
    Ok(Mode::from_raw_mode(raw_mode))
}

pub(super) fn file_needs_tightening(path: &Path, mode_ceiling: u32) -> Result<bool, String> {
    #[cfg(unix)]
    {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => {
                let mode = metadata.permissions().mode() & 0o7777;
                Ok(mode & mode_ceiling != mode)
            }
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!(
                "could not inspect owned file {}: {error}",
                path.display()
            )),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode_ceiling);
        Ok(false)
    }
}

/// Repairs only paths that setup itself installed, as listed in `installer-manifest.json`.
pub(super) fn tighten_inventory_files(inventory: &Inventory) -> Result<(), String> {
    for kind in ["managed-binary", "binary-placement"] {
        for path in inventory.paths_for_kind(kind) {
            tighten_owned_file(&path, 0o755)?;
        }
    }
    for path in inventory.paths_for_kind("configuration") {
        tighten_owned_file(&path, 0o600)?;
    }
    for kind in ["runtime-definition", "runtime-registration"] {
        for path in inventory.paths_for_kind(kind) {
            tighten_owned_file(&path, 0o644)?;
        }
    }
    Ok(())
}

/// Writes through a same-directory temporary and assigns its final mode before
/// rename. Existing restrictive mode bits survive an update; new files receive
/// the requested default mode.
pub(super) fn write_atomic(
    path: &Path,
    bytes: &[u8],
    default_mode: u32,
    mode_ceiling: u32,
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("managed file {} has no parent directory", path.display()))?;
    ensure_private_parents(parent)?;

    #[cfg(unix)]
    {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let mode = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => {
                metadata.permissions().mode() & mode_ceiling
            }
            Ok(_) => default_mode,
            Err(error) if error.kind() == io::ErrorKind::NotFound => default_mode,
            Err(error) => {
                return Err(format!("could not inspect {}: {error}", path.display()));
            }
        };
        let temporary = unique_temporary_path(path, SEQUENCE.fetch_add(1, Ordering::Relaxed));
        let mut created = false;
        let result = (|| {
            let fd = rustix_open(
                &temporary,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::from_raw_mode(0o600),
            )
            .map_err(|error| {
                format!(
                    "could not create temporary file {}: {error}",
                    temporary.display()
                )
            })?;
            created = true;
            let mut file = File::from(fd);
            file.write_all(bytes).map_err(|error| {
                format!(
                    "could not write temporary file {}: {error}",
                    temporary.display()
                )
            })?;
            fchmod(&file, mode_from_u32(mode, path)?).map_err(|error| {
                format!(
                    "could not set mode on temporary file {}: {error}",
                    temporary.display()
                )
            })?;
            fs::rename(&temporary, path).map_err(|error| {
                format!(
                    "could not replace {} with {}: {error}",
                    path.display(),
                    temporary.display()
                )
            })
        })();
        if result.is_err() && created {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
    #[cfg(not(unix))]
    {
        let _ = mode_ceiling;
        let mut temporary = SyncedTemporary::write(path, bytes, default_mode)?;
        fs::rename(&temporary.path, path).map_err(|error| {
            format!(
                "could not replace {} with {}: {error}",
                path.display(),
                temporary.path.display()
            )
        })?;
        temporary.cleanup = false;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CreateOnlyOutcome {
    Created,
    AlreadyExists,
}

/// Publishes complete bytes without taking ownership of an existing entry,
/// even if that entry was created while the contents were being staged.
#[allow(dead_code, reason = "used by the module settings writer")]
pub(super) fn write_create_only(
    path: &Path,
    bytes: &[u8],
    mode: u32,
) -> Result<CreateOnlyOutcome, String> {
    write_create_only_with_hook(path, bytes, mode, || {})
}

fn write_create_only_with_hook(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    before_publish: impl FnOnce(),
) -> Result<CreateOnlyOutcome, String> {
    let temporary = SyncedTemporary::write(path, bytes, mode)?;
    before_publish();
    let outcome = match fs::hard_link(&temporary.path, path) {
        Ok(()) => CreateOnlyOutcome::Created,
        // Windows can report access denied, rather than AlreadyExists, for
        // some destination types. Inspect the entry itself, not its target.
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                || fs::symlink_metadata(path).is_ok() =>
        {
            CreateOnlyOutcome::AlreadyExists
        }
        Err(error) => return Err(format!("could not publish {}: {error}", path.display())),
    };
    temporary.remove()?;
    if outcome == CreateOnlyOutcome::Created {
        super::install_journal::sync_parent(path)?;
    }
    Ok(outcome)
}

/// A same-directory staging file, synced before it can be published. Only an
/// exclusive open gives us permission to remove the temporary name on failure.
pub(super) struct SyncedTemporary {
    path: PathBuf,
    cleanup: bool,
}

impl SyncedTemporary {
    pub(super) fn write(path: &Path, bytes: &[u8], mode: u32) -> Result<Self, String> {
        Self::write_with_privacy(path, bytes, mode, false)
    }

    pub(super) fn write_private(path: &Path, bytes: &[u8]) -> Result<Self, String> {
        Self::write_with_privacy(path, bytes, 0o600, true)
    }

    fn write_with_privacy(
        path: &Path,
        bytes: &[u8],
        mode: u32,
        owner_only: bool,
    ) -> Result<Self, String> {
        let parent = path
            .parent()
            .ok_or_else(|| format!("managed file {} has no parent directory", path.display()))?;
        ensure_private_parents(parent)?;

        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|error| {
            format!(
                "could not generate temporary name for {}: {error}",
                path.display()
            )
        })?;
        let nonce = u128::from_ne_bytes(nonce);
        let path = parent.join(format!(".ck-setup-{nonce:032x}.tmp"));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = mode;
        #[cfg(not(windows))]
        let _ = owner_only;
        #[cfg(windows)]
        let opened = if owner_only {
            subc_os::windows_acl::create_private_file(&path)
        } else {
            options.open(&path)
        };
        #[cfg(not(windows))]
        let opened = options.open(&path);
        let mut file = opened.map_err(|error| {
            format!(
                "could not create temporary file {}: {error}",
                path.display()
            )
        })?;
        let temporary = Self {
            path,
            cleanup: true,
        };
        let describe = |error| format!("could not prepare {}: {error}", temporary.path.display());
        // Close the handle before publishing or trying to remove the name.
        let result = (|| {
            file.write_all(bytes).map_err(describe)?;
            #[cfg(unix)]
            fchmod(&file, mode_from_u32(mode, &temporary.path)?)
                .map_err(|error| describe(error.into()))?;
            file.sync_all().map_err(describe)
        })();
        drop(file);
        result?;
        Ok(temporary)
    }

    pub(super) fn replace(mut self, path: &Path) -> Result<(), subc_os::DurableReplaceError> {
        let result = subc_os::durable_replace(&self.path, path);
        if result
            .as_ref()
            .err()
            .is_none_or(subc_os::DurableReplaceError::renamed)
        {
            self.cleanup = false;
        }
        result
    }

    fn remove(mut self) -> Result<(), String> {
        self.cleanup = false;
        fs::remove_file(&self.path).map_err(|error| {
            format!(
                "could not remove temporary file {}: {error}",
                self.path.display()
            )
        })
    }
}

impl Drop for SyncedTemporary {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
fn create_missing_parents(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() || path.exists() {
        if path.exists() && !fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(format!("{} is not a directory", path.display()));
        }
        return Ok(());
    }
    let parent = path.parent().filter(|parent| *parent != path);
    if let Some(parent) = parent {
        create_missing_parents(parent)?;
    }
    match create_directory_exact(path, 0o700) {
        Ok(()) => Ok(()),
        Err(_) if fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) => Ok(()),
        Err(error) => Err(format!(
            "could not create private directory {}: {error}",
            path.display()
        )),
    }
}

#[cfg(unix)]
fn create_missing_parent_directories(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|parent| *parent != path) {
        create_missing_parents(parent)?;
    }
    Ok(())
}

#[cfg(unix)]
fn create_directory_exact(path: &Path, mode: u32) -> Result<(), String> {
    match fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => {}
        // Another installer command created it first; the mode check below
        // still refuses anything but a directory.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(format!(
                "could not create managed directory {}: {error}",
                path.display()
            ))
        }
    }
    set_directory_mode(path, mode)
}

#[cfg(unix)]
fn set_directory_mode(path: &Path, mode: u32) -> Result<(), String> {
    let fd = open_nofollow(path, true).map_err(|error| {
        format!(
            "could not securely open directory {} to set its mode: {error}",
            path.display()
        )
    })?;
    let (file_type, _) = descriptor_type_and_mode(&fd, path)?;
    if file_type != FileType::Directory {
        return Err(format!("{} is not a directory", path.display()));
    }
    set_descriptor_mode(&fd, path, mode)
}

#[cfg(unix)]
fn unique_temporary_path(path: &Path, sequence: u64) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(format!(".tmp-{}-{sequence}", std::process::id()));
    path.with_file_name(name)
}

#[cfg(all(test, any(unix, windows)))]
mod create_only_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    #[cfg(unix)]
    use std::os::unix::fs::symlink as symlink_file;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file;

    #[test]
    fn create_only_publishes_the_complete_file_and_removes_the_temporary() {
        let root = ScratchDir::new("create-only-file");
        let path = root.join("settings.jsonc");
        assert_eq!(
            write_create_only(&path, b"new\n", 0o600).unwrap(),
            CreateOnlyOutcome::Created
        );
        assert_eq!(fs::read(&path).unwrap(), b"new\n");
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_directory_entries(root.path(), &["settings.jsonc"]);
    }

    #[test]
    fn create_only_leaves_a_file_that_appears_after_staging() {
        let root = ScratchDir::new("create-only-file-race");
        let path = root.join("settings.jsonc");
        let sibling = root.join("settings.jsonc.tmp");
        fs::write(&sibling, b"unrelated").unwrap();
        let outcome = write_create_only_with_hook(&path, b"new", 0o600, || {
            fs::write(&path, b"existing").unwrap();
        })
        .unwrap();
        assert_eq!(outcome, CreateOnlyOutcome::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"existing");
        assert_eq!(fs::read(&sibling).unwrap(), b"unrelated");
        assert_directory_entries(root.path(), &["settings.jsonc", "settings.jsonc.tmp"]);
    }

    #[test]
    fn create_only_leaves_a_dangling_link_that_appears_after_staging() {
        let root = ScratchDir::new("create-only-link-race");
        let path = root.join("settings.jsonc");
        let missing = root.join("missing");
        let outcome = write_create_only_with_hook(&path, b"new", 0o600, || {
            symlink_file(&missing, &path).expect("create a dangling settings symlink");
        })
        .unwrap();
        assert_eq!(outcome, CreateOnlyOutcome::AlreadyExists);
        assert_eq!(fs::read_link(&path).unwrap(), missing);
        assert!(!missing.exists());
        assert_directory_entries(root.path(), &["settings.jsonc"]);
    }

    #[test]
    fn create_only_leaves_an_existing_directory() {
        let root = ScratchDir::new("create-only-directory");
        let path = root.join("settings.jsonc");
        fs::create_dir(&path).unwrap();
        assert_eq!(
            write_create_only(&path, b"new", 0o600).unwrap(),
            CreateOnlyOutcome::AlreadyExists
        );
        assert!(path.is_dir());
        assert_directory_entries(root.path(), &["settings.jsonc"]);
    }

    fn assert_directory_entries(path: &Path, expected: &[&str]) {
        let mut names: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, expected);
    }
}

#[cfg(all(test, any(unix, windows)))]
mod write_atomic_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    fn names(path: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// On Windows the settings once went through `settings.jsonc.tmp` or
    /// `settings.tmp`, whatever was there.
    #[test]
    fn a_file_at_a_guessable_temporary_name_stays_untouched() {
        let root = ScratchDir::new("write-atomic-leftover");
        let path = root.join("settings.jsonc");
        fs::write(&path, b"old").unwrap();
        let planted = [root.join("settings.jsonc.tmp"), root.join("settings.tmp")];
        for planted in &planted {
            fs::write(planted, b"not ours").unwrap();
        }
        write_atomic(&path, b"new", 0o600, 0o600).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        for planted in &planted {
            assert_eq!(fs::read(planted).unwrap(), b"not ours");
        }
        assert_eq!(names(root.path()).len(), 3);
    }

    #[test]
    fn a_failed_replacement_leaves_no_temporary_file() {
        let root = ScratchDir::new("write-atomic-failure");
        let path = root.join("settings.jsonc");
        fs::create_dir_all(path.join("entry")).unwrap();
        write_atomic(&path, b"new", 0o600, 0o600).unwrap_err();
        assert_eq!(names(root.path()), ["settings.jsonc"]);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use cortexkit_test_support::ScratchDir;
    use subc_os::windows_acl::{
        test_support::{assert_dacl_owner_only, assert_owner_only, grant_everyone},
        verify_private_dir,
    };

    use super::*;

    #[test]
    fn staging_directory_and_missing_parents_are_private() {
        let root = ScratchDir::new("private-stage");
        grant_everyone(root.path());
        let parent = root.join("parent");
        let stage = parent.join("stage");

        create_private_directory(&stage).unwrap();

        assert_owner_only(&parent, true, true);
        assert_owner_only(&stage, true, true);
        assert!(verify_private_dir(root.path()).is_err());
    }

    #[test]
    fn existing_staging_directory_is_narrowed_without_changing_its_parent() {
        let root = ScratchDir::new("existing-stage");
        grant_everyone(root.path());
        let stage = root.join("stage");
        fs::create_dir(&stage).unwrap();
        let sentinel = stage.join("keep");
        fs::write(&sentinel, b"keep").unwrap();
        assert!(verify_private_dir(&stage).is_err());

        create_private_directory(&stage).unwrap();

        assert_dacl_owner_only(&stage, true, true);
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
        assert!(verify_private_dir(root.path()).is_err());
    }

    #[test]
    fn private_parents_create_only_missing_directories() {
        let root = ScratchDir::new("private-parents");
        let existing = root.join("existing");
        fs::create_dir(&existing).unwrap();
        grant_everyone(&existing);
        let parent = existing.join("parent");
        let leaf = parent.join("leaf");

        ensure_private_parents(&existing).unwrap();
        assert!(verify_private_dir(&existing).is_err());
        ensure_private_parents(&leaf).unwrap();

        assert_owner_only(&parent, true, true);
        assert_owner_only(&leaf, true, true);
        assert!(verify_private_dir(&existing).is_err());
    }

    #[test]
    fn installer_lock_creates_a_private_data_root() {
        use crate::setup::install_lock::InstallLock;
        use std::time::Duration;

        let home = ScratchDir::new("shared-data-home");
        grant_everyone(home.path());
        let data = home.join("cortexkit");
        let manifest = data.join("installer-manifest.json");

        let _lock = InstallLock::acquire_within(&manifest, "test", Duration::ZERO).unwrap();

        assert_owner_only(&data, true, true);
        let store = data.join("module-store");
        fs::create_dir(&store).unwrap();
        assert_dacl_owner_only(&store, true, false);
        assert!(verify_private_dir(home.path()).is_err());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        os::unix::fs::{symlink, FileTypeExt, PermissionsExt},
        process::Command,
        sync::mpsc,
        time::Duration,
    };

    use cortexkit_test_support::ScratchDir;

    use super::*;

    #[test]
    fn tighten_leaves_a_file_with_the_right_mode_untouched() {
        use std::os::unix::fs::MetadataExt;

        let root = ScratchDir::new("mode-untouched");
        let program = root.join("ck-claustrum");
        fs::write(&program, b"managed binary").unwrap();
        let changed = || {
            let metadata = fs::metadata(&program).unwrap();
            (metadata.ctime(), metadata.ctime_nsec())
        };
        // A mode below the ceiling stays as it is, too.
        for mode in [0o755, 0o700] {
            fs::set_permissions(&program, fs::Permissions::from_mode(mode)).unwrap();
            let before = changed();
            std::thread::sleep(Duration::from_millis(20));
            tighten_owned_file(&program, 0o755).unwrap();
            assert_eq!(changed(), before);
        }

        fs::set_permissions(&program, fs::Permissions::from_mode(0o777)).unwrap();
        tighten_owned_file(&program, 0o755).unwrap();
        assert_eq!(
            fs::metadata(&program).unwrap().permissions().mode() & 0o7777,
            0o755
        );
    }

    #[test]
    fn tighten_owned_file_does_not_chmod_a_symlink_swapped_in_after_open() {
        let root = ScratchDir::new("mode-symlink-race");
        let install = root.join("install");
        let outside = root.join("outside");
        fs::create_dir_all(&install).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let owned = install.join("ck-aft");
        let outside_file = outside.join("shared-data");
        let displaced = install.join("opened-inode");
        fs::write(&owned, b"managed binary").unwrap();
        fs::write(&outside_file, b"external file").unwrap();
        fs::set_permissions(&owned, fs::Permissions::from_mode(0o666)).unwrap();
        fs::set_permissions(&outside_file, fs::Permissions::from_mode(0o666)).unwrap();

        tighten_owned_file_with_hook(&owned, 0o755, || {
            fs::rename(&owned, &displaced).unwrap();
            symlink(&outside_file, &owned).unwrap();
        })
        .unwrap();

        assert_eq!(
            mode(&outside_file),
            0o666,
            "the external target is untouched"
        );
        assert_eq!(
            mode(&displaced),
            0o644,
            "the opened managed inode is tightened"
        );
        assert!(fs::symlink_metadata(&owned)
            .unwrap()
            .file_type()
            .is_symlink());

        tighten_owned_file(&owned, 0o755).unwrap();
        assert!(set_new_file_mode(&owned, 0o755).is_err());
        assert_eq!(
            mode(&outside_file),
            0o666,
            "a symlink path is never chmodded"
        );

        let directory_link = install.join("data-link");
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o777)).unwrap();
        symlink(&outside, &directory_link).unwrap();
        tighten_owned_directory(&directory_link, 0o700).unwrap();
        assert!(ensure_owned_directory(&directory_link, 0o700).is_err());
        assert_eq!(mode(&outside), 0o777, "the external directory is untouched");
    }

    #[test]
    fn tighten_owned_file_returns_promptly_for_fifo_without_changing_its_mode() {
        let root = ScratchDir::new("mode-fifo-nonblocking");
        let fifo = root.join("managed-pipe");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed with {status}");
        assert!(
            fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo(),
            "fixture path must be a FIFO"
        );
        fs::set_permissions(&fifo, fs::Permissions::from_mode(0o640)).unwrap();

        let worker_path = fifo.clone();
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(tighten_owned_file(&worker_path, 0o755));
        });
        done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("tightening a FIFO must not block while opening it")
            .unwrap();

        assert_eq!(mode(&fifo), 0o640, "the FIFO mode is unchanged");
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }
}
