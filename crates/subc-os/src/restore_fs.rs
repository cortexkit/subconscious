use std::{io, path::Path};

fn parents<'a, 'b>(from: &'a Path, to: &'b Path) -> io::Result<(&'a Path, &'b Path)> {
    from.parent().zip(to.parent()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "move needs two parent directories",
        )
    })
}

/// Move a plain file or directory to a vacant name without following links in
/// either parent. Both names must be on the same filesystem.
///
/// On a Unix filesystem without exclusive rename, a file can have both names
/// after an interruption. A caller that journals its moves must account for
/// that state. Directory renames on such filesystems cannot exclude a writer
/// racing to create an empty directory of the same name.
#[cfg(unix)]
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{linkat, renameat, statat, unlinkat, AtFlags, FileType};
    let (a, b) = parents(from, to)?;
    let source = crate::open_directory_nofollow_all(a).map_err(io::Error::other)?;
    let target = crate::open_directory_nofollow_all(b).map_err(io::Error::other)?;
    let (old, new) = from
        .file_name()
        .zip(to.file_name())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "move needs two leaf names"))?;
    let stat = statat(&source, old, AtFlags::SYMLINK_NOFOLLOW)?;
    let kind = FileType::from_raw_mode(stat.st_mode);
    if !matches!(kind, FileType::RegularFile | FileType::Directory) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a plain restore entry",
        ));
    }
    match exclusive(&source, old, &target, new) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EINVAL | libc::ENOTSUP | libc::ENOSYS)
            ) =>
        {
            if kind == FileType::RegularFile {
                linkat(&source, old, &target, new, AtFlags::empty())?;
                // The old name must remain until the new name is durable.
                target.sync_all()?;
                unlinkat(&source, old, AtFlags::empty())?;
            } else {
                match statat(&target, new, AtFlags::SYMLINK_NOFOLLOW) {
                    Err(rustix::io::Errno::NOENT) => (),
                    Err(error) => return Err(error.into()),
                    Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
                }
                // Without exclusive directory rename a fresh empty directory
                // can still appear between this check and the rename.
                renameat(&source, old, &target, new)?;
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn exclusive(
    a: &std::fs::File,
    old: &std::ffi::OsStr,
    b: &std::fs::File,
    new: &std::ffi::OsStr,
) -> io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags};
    renameat_with(a, old, b, new, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn exclusive(
    a: &std::fs::File,
    old: &std::ffi::OsStr,
    b: &std::fs::File,
    new: &std::ffi::OsStr,
) -> io::Result<()> {
    use std::{
        ffi::CString,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };
    let old = CString::new(old.as_bytes())?;
    let new = CString::new(new.as_bytes())?;
    // SAFETY: Both descriptors and the NUL-terminated leaf names outlive the call.
    if unsafe {
        libc::renameatx_np(
            a.as_raw_fd(),
            old.as_ptr(),
            b.as_raw_fd(),
            new.as_ptr(),
            libc::RENAME_EXCL,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let (a, b) = parents(from, to)?;
    let _source = crate::open_directory_nofollow_all(a).map_err(io::Error::other)?;
    let _target = crate::open_directory_nofollow_all(b).map_err(io::Error::other)?;
    if from.symlink_metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a plain restore entry",
        ));
    }
    crate::durable_move_to_new_name(from, to)
}

/// Flush a directory after checking it and its parents for links.
#[cfg(unix)]
pub fn sync_directory(path: &Path) -> io::Result<()> {
    crate::open_directory_nofollow_all(path)
        .map_err(io::Error::other)?
        .sync_all()
}

#[cfg(windows)]
pub fn sync_directory(path: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let _pin = crate::open_directory_nofollow_all(path).map_err(io::Error::other)?;
    // File::sync_all calls FlushFileBuffers. Its handle must allow writes.
    std::fs::OpenOptions::new()
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?
        .sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn restore_rename_keeps_the_file_a_writer_put_at_the_target() {
        let scratch = cortexkit_test_support::ScratchDir::new("exclusive-move");
        let root = scratch.path().canonicalize().unwrap();
        let from = root.join("staged");
        let to = root.join("live");
        fs::write(&from, "backup").unwrap();
        assert!(!to.exists());
        fs::write(&to, "new work").unwrap();
        assert_eq!(
            rename_noreplace(&from, &to).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&to).unwrap(), b"new work");
        assert_eq!(fs::read(&from).unwrap(), b"backup");
        fs::remove_file(&to).unwrap();
        rename_noreplace(&from, &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"backup");
        assert!(!from.exists());
    }

    #[test]
    fn restore_rename_keeps_an_existing_empty_directory() {
        let scratch = cortexkit_test_support::ScratchDir::new("exclusive-directory-move");
        let root = scratch.path().canonicalize().unwrap();
        let from = root.join("staged");
        let to = root.join("live");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("entry"), "backup").unwrap();
        fs::create_dir(&to).unwrap();
        assert!(rename_noreplace(&from, &to).is_err());
        assert!(fs::read_dir(&to).unwrap().next().is_none());
        assert!(from.join("entry").is_file());
        fs::remove_dir(&to).unwrap();
        rename_noreplace(&from, &to).unwrap();
        assert!(to.join("entry").is_file());
        assert!(!from.exists());
    }

    #[test]
    fn sync_directory_flushes_a_new_child_and_its_parent() {
        let scratch = cortexkit_test_support::ScratchDir::new("directory-flush");
        let root = scratch.path().canonicalize().unwrap();
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        sync_directory(&child).unwrap();
        sync_directory(&root).unwrap();
    }
}
