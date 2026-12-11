use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{open, openat, readlinkat, statat, AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

use super::{ReadError, SettledError, CURRENT, GENERATION_PREFIX};

pub(super) type Directory = File;

const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn open_error(error: Errno, name: &'static str) -> ReadError {
    match error {
        Errno::NOTDIR | Errno::LOOP => SettledError::WrongKind(name).into(),
        error => io::Error::from(error).into(),
    }
}

pub(super) fn open_root(root: &Path) -> Result<Directory, ReadError> {
    open(root, DIRECTORY_FLAGS, Mode::empty())
        .map(File::from)
        .map_err(|error| open_error(error, "directory"))
}

pub(super) fn open_generation(root: &Directory, name: &Path) -> Result<Directory, ReadError> {
    openat(root, name, DIRECTORY_FLAGS, Mode::empty())
        .map(File::from)
        .map_err(|error| open_error(error, "generation"))
}

pub(super) fn read_current(root: &Directory) -> Result<PathBuf, ReadError> {
    let name = readlinkat(root, CURRENT, Vec::new()).map_err(|error| match error {
        Errno::INVAL => ReadError::from(SettledError::WrongKind(CURRENT)),
        error => io::Error::from(error).into(),
    })?;
    Ok(std::ffi::OsString::from_vec(name.into_bytes()).into())
}

pub(super) fn open_member(dir: &Directory, name: &'static str) -> Result<File, ReadError> {
    // Refuse special files even on platforms where they cannot be opened for
    // reading. Check again on the handle in case the entry changed in between.
    let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(SettledError::WrongKind(name).into());
    }
    let file = File::from(
        openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| open_error(error, name))?,
    );
    if !file.metadata()?.is_file() {
        return Err(SettledError::WrongKind(name).into());
    }
    Ok(file)
}

pub(super) fn directory_names(
    root: &Directory,
    valid: impl Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>, ReadError> {
    let mut names = Vec::new();
    for entry in Dir::read_from(root).map_err(io::Error::from)? {
        let name = std::ffi::OsString::from_vec(
            entry
                .map_err(io::Error::from)?
                .file_name()
                .to_bytes()
                .to_vec(),
        );
        if valid(Path::new(&name)) {
            names.push(name.into());
        }
    }
    Ok(names)
}

pub(super) fn create_generation(root: &Path) -> io::Result<tempfile::TempDir> {
    DirBuilder::new().mode(0o700).recursive(true).create(root)?;
    let dir = File::from(open(root, DIRECTORY_FLAGS, Mode::empty())?);
    if dir.metadata()?.permissions().mode() & 0o777 != 0o700 {
        dir.set_permissions(Permissions::from_mode(0o700))?;
    }
    let generation = tempfile::Builder::new()
        .prefix(GENERATION_PREFIX)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(root)?;
    fs::set_permissions(generation.path(), Permissions::from_mode(0o700))?;
    Ok(generation)
}

pub(super) fn create_member(mut options: OpenOptions, path: &Path) -> io::Result<File> {
    let file = options.mode(0o600).open(path)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok(file)
}

pub(super) fn sync_member(file: &File) -> io::Result<()> {
    file.sync_all()
}

pub(super) fn swap_current(root: &Path, generation: &Path) -> io::Result<()> {
    let pending = tempfile::Builder::new()
        .prefix(".current-")
        .make_in(root, |path| symlink(generation, path))?;
    fs::rename(pending.path(), root.join(CURRENT))?;
    File::open(root)?.sync_all()
}

pub(super) fn entry_identity(root: &Directory, name: &Path) -> Result<impl Eq + Copy, ReadError> {
    let stat = statat(root, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
    Ok((stat.st_dev, stat.st_ino))
}

pub(super) fn remove_generation(path: &Path) -> io::Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
