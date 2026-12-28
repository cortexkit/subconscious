use std::{collections::BTreeSet, io, path::Path};

#[cfg(unix)]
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
    use std::ffi::OsStr;
    let root = match subc_os::open_directory_nofollow_all(restores).map_err(open_error) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        opened => opened?,
    };
    subc_os::remove_retained_trees(&root, &[OsStr::new(run), OsStr::new("undo")], |folder| {
        super::identity(folder).is_some_and(|id| known.contains(&id))
    })
}
