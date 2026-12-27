use std::{collections::BTreeSet, io, path::Path};

const MAX_DEPTH: u8 = 128;

fn open_error(error: subc_os::OpenRegularError) -> io::Error {
    match error {
        subc_os::OpenRegularError::Io(error) => error,
        _ => refused(),
    }
}

fn refused() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

/// Delete the folders below `<restores>/<run>/undo` whose identity is in `known`.
/// Returns how many other things are there; none of them is touched.
#[cfg(unix)]
pub(super) fn known_folders(
    restores: &Path,
    run: &str,
    known: &BTreeSet<String>,
) -> io::Result<usize> {
    use rustix::fs::{unlinkat, AtFlags, Dir};
    let restores = match subc_os::open_directory_nofollow_all(restores).map_err(open_error) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        opened => opened?,
    };
    let undo = match child(&restores, run).and_then(|run| child(&run, "undo")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        opened => opened?,
    };
    let mut unknown = 0;
    for entry in Dir::read_from(&undo)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let folder = child(&undo, name).ok();
        let folder =
            folder.filter(|folder| super::identity(folder).is_some_and(|id| known.contains(&id)));
        let Some(folder) = folder else {
            unknown += 1;
            continue;
        };
        // Look at everything first: with a mount or another account's file
        // anywhere below it, nothing of the folder is deleted.
        if check(&folder, 0).is_err() {
            unknown += 1;
            continue;
        }
        delete_contents(&folder)?;
        unlinkat(&undo, name, AtFlags::REMOVEDIR)?;
    }
    Ok(unknown)
}

/// Open a folder below `parent` that is no link and no mount.
#[cfg(unix)]
fn child(parent: &std::fs::File, name: impl rustix::path::Arg) -> io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    // A folder of the same disk that is mounted here has the same device number,
    // so only the kernel can say that this is another place.
    #[cfg(target_os = "linux")]
    let folder = {
        use rustix::fs::ResolveFlags;
        let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV;
        rustix::fs::openat2(parent, name, flags, Mode::empty(), resolve)?
    };
    #[cfg(not(target_os = "linux"))]
    let folder = rustix::fs::openat(parent, name, flags, Mode::empty())?;
    let folder = std::fs::File::from(folder);
    let (inside, outside) = (rustix::fs::fstat(&folder)?, rustix::fs::fstat(parent)?);
    if inside.st_dev != outside.st_dev || inside.st_uid != rustix::process::geteuid().as_raw() {
        return Err(refused());
    }
    Ok(folder)
}

#[cfg(unix)]
fn check(folder: &std::fs::File, depth: u8) -> io::Result<()> {
    use rustix::fs::{fstat, statat, AtFlags, Dir, FileType};
    if depth >= MAX_DEPTH {
        return Err(refused());
    }
    let own = fstat(folder)?;
    for entry in Dir::read_from(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = statat(folder, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if stat.st_uid != own.st_uid || stat.st_dev != own.st_dev {
            return Err(refused());
        }
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            check(&child(folder, name)?, depth + 1)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn delete_contents(folder: &std::fs::File) -> io::Result<()> {
    use rustix::fs::{statat, unlinkat, AtFlags, Dir, FileType};
    for entry in Dir::read_from(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = statat(folder, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let flags = if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            delete_contents(&child(folder, name)?)?;
            AtFlags::REMOVEDIR
        } else {
            // unlinkat removes the link itself, never the contents it names.
            AtFlags::empty()
        };
        unlinkat(folder, name, flags)?;
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn known_folders(
    restores: &Path,
    run: &str,
    known: &BTreeSet<String>,
) -> io::Result<usize> {
    let undo = restores.join(run).join("undo");
    let _undo = match subc_os::open_directory_nofollow_all(&undo).map_err(open_error) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        opened => opened?,
    };
    subc_os::windows_acl::verify_private_dir(&undo)?;
    let mut unknown = 0;
    for entry in std::fs::read_dir(&undo)? {
        let path = entry?.path();
        {
            // While this handle is open nothing else can take the folder's name.
            let folder = subc_os::open_directory_nofollow_all(&path).ok();
            let folder = folder
                .filter(|folder| super::identity(folder).is_some_and(|id| known.contains(&id)));
            if folder.is_none() || check(&path, 0).is_err() {
                unknown += 1;
                continue;
            }
            delete_contents(&path)?;
        }
        // Only an empty folder can be removed this way.
        std::fs::remove_dir(path)?;
    }
    Ok(unknown)
}

/// Whether this is a folder, and whether it is a link or a mounted volume. A
/// reparse point is never entered; only itself is removed.
#[cfg(windows)]
fn kind(path: &Path) -> io::Result<(bool, bool)> {
    use std::os::windows::fs::MetadataExt as _;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    let attributes = std::fs::symlink_metadata(path)?.file_attributes();
    let is = |attribute| attributes & attribute != 0;
    Ok((
        is(FILE_ATTRIBUTE_DIRECTORY),
        is(FILE_ATTRIBUTE_REPARSE_POINT),
    ))
}

#[cfg(windows)]
fn check(path: &Path, depth: u8) -> io::Result<()> {
    if depth >= MAX_DEPTH {
        return Err(refused());
    }
    let (folder, link) = kind(path)?;
    if link {
        return Ok(());
    }
    subc_os::windows_acl::verify_current_owner(path, folder)?;
    if folder {
        for entry in std::fs::read_dir(path)? {
            check(&entry?.path(), depth + 1)?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn delete_contents(folder: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        match kind(&path)? {
            (false, _) => std::fs::remove_file(path)?,
            (true, link) => {
                if !link {
                    delete_contents(&path)?;
                }
                std::fs::remove_dir(path)?;
            }
        }
    }
    Ok(())
}
