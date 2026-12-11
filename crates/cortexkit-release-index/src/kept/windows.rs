#![allow(unsafe_code)]

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::thread;
use std::time::Duration;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    NtCreateFile, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{
    RtlNtStatusToDosError, ERROR_ACCESS_DENIED, ERROR_NO_MORE_FILES, ERROR_SUCCESS, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileFullDirectoryInfo, FileFullDirectoryRestartInfo, FlushFileBuffers,
    GetFileInformationByHandleEx, GetFileType, MoveFileExW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_GENERIC_READ, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, FILE_TYPE_UNKNOWN,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, SYNCHRONIZE,
};
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;
use windows_sys::Win32::System::IO::{DeviceIoControl, IO_STATUS_BLOCK};

use super::{read_capped, ReadError, SettledError, CURRENT, GENERATION_PREFIX};

pub(super) type Directory = File;

const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_DELETE;
const POINTER_LIMIT: u64 = 64;

fn open_relative(dir: &Directory, name: &Path) -> Result<File, ReadError> {
    // The callers pass either a validated component or a fixed file name.
    let mut name: Vec<_> = name.as_os_str().encode_wide().collect();
    let length = u16::try_from(name.len() * size_of::<u16>())
        .map_err(|_| SettledError::InvalidGenerationName)?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: name.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.as_raw_handle(),
        ObjectName: &name,
        Attributes: 0x40, // OBJ_CASE_INSENSITIVE
        SecurityDescriptor: null(),
        SecurityQualityOfService: null(),
    };
    let mut handle = null_mut();
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: The directory, name and attributes are live for the call. The
    // output buffers are writable and the open is synchronous.
    let result = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_GENERIC_READ | SYNCHRONIZE,
            &attributes,
            &mut status,
            null(),
            FILE_ATTRIBUTE_NORMAL,
            SHARE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    };
    if result < 0 {
        // SAFETY: The conversion accepts any NTSTATUS value.
        return Err(
            io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(result) } as i32).into(),
        );
    }
    // SAFETY: On success, NtCreateFile returned a new owned handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn disk_attributes(file: &File, name: &'static str) -> Result<u32, ReadError> {
    // SAFETY: The file keeps the handle live for the call.
    match unsafe { GetFileType(file.as_raw_handle()) } {
        FILE_TYPE_DISK => Ok(file.metadata()?.file_attributes()),
        FILE_TYPE_UNKNOWN => {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_SUCCESS as i32) {
                return Err(error.into());
            }
            Err(SettledError::WrongKind(name).into())
        }
        _ => Err(SettledError::WrongKind(name).into()),
    }
}

fn require_directory(file: File, name: &'static str) -> Result<Directory, ReadError> {
    if disk_attributes(&file, name)? & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
        != FILE_ATTRIBUTE_DIRECTORY
    {
        return Err(SettledError::WrongKind(name).into());
    }
    Ok(file)
}

pub(super) fn open_root(root: &Path) -> Result<Directory, ReadError> {
    let file = OpenOptions::new()
        .read(true)
        // Publication needs to add or replace a child of this directory.
        // The reader already reopens changed entries and verifies the pair;
        // pointer and member file handles still share only read and delete.
        .share_mode(SHARE | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root)?;
    require_directory(file, "directory")
}

pub(super) fn open_generation(root: &Directory, name: &Path) -> Result<Directory, ReadError> {
    require_directory(open_relative(root, name)?, "generation")
}

pub(super) fn open_member(dir: &Directory, name: &'static str) -> Result<File, ReadError> {
    let file = open_relative(dir, Path::new(name))?;
    if disk_attributes(&file, name)? & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
        != 0
    {
        return Err(SettledError::WrongKind(name).into());
    }
    Ok(file)
}

pub(super) fn read_current(root: &Directory) -> Result<PathBuf, ReadError> {
    let file = open_relative(root, Path::new(CURRENT))?;
    let attributes = disk_attributes(&file, CURRENT)?;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        legacy_symlink(&file)
    } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        Err(SettledError::WrongKind(CURRENT).into())
    } else {
        let bytes = read_capped(file, CURRENT, POINTER_LIMIT)?;
        let name = String::from_utf8(bytes).map_err(|_| SettledError::InvalidGenerationName)?;
        Ok(name.into())
    }
}

fn legacy_symlink(file: &File) -> Result<PathBuf, ReadError> {
    // The Windows reparse data maximum is 16 KiB, including the header.
    let mut buffer = [0; 16 * 1024];
    let mut returned = 0;
    // SAFETY: The handle is live and was opened without following the reparse
    // point. The output buffer and byte count are writable for the call.
    let result = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            null(),
            0,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error().into());
    }
    parse_symlink(&buffer[..returned as usize])
}

fn parse_symlink(buffer: &[u8]) -> Result<PathBuf, ReadError> {
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000000C;
    const SYMLINK_FLAG_RELATIVE: u32 = 1;
    if le_u32(buffer, 0) != Some(IO_REPARSE_TAG_SYMLINK) {
        return Err(SettledError::WrongKind(CURRENT).into());
    }
    let invalid = || SettledError::InvalidGenerationName;
    if le_u32(buffer, 16) != Some(SYMLINK_FLAG_RELATIVE) {
        return Err(invalid().into());
    }
    // Use the substitute name Windows actually resolves, not the print name.
    let offset = le_u16(buffer, 8).ok_or_else(invalid)? as usize;
    let length = le_u16(buffer, 10).ok_or_else(invalid)? as usize;
    let name = buffer
        .get(20 + offset..20 + offset + length)
        .ok_or_else(invalid)?;
    if !offset.is_multiple_of(2) || !length.is_multiple_of(2) {
        return Err(invalid().into());
    }
    Ok(wide_name(name).into())
}

fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn wide_name(bytes: &[u8]) -> OsString {
    OsString::from_wide(
        &bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect::<Vec<_>>(),
    )
}

pub(super) fn directory_names(
    root: &Directory,
    valid: impl Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>, ReadError> {
    // The directory query requires an eight-byte-aligned output buffer.
    let mut buffer = [0u64; 4096];
    let mut names = Vec::new();
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        // SAFETY: The directory is open, and the aligned buffer is writable
        // for its full length. The API does not keep a pointer to the buffer.
        let result = unsafe {
            GetFileInformationByHandleEx(
                root.as_raw_handle(),
                class,
                buffer.as_mut_ptr().cast(),
                size_of::<[u64; 4096]>() as u32,
            )
        };
        if result == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                Ok(names)
            } else {
                Err(error.into())
            };
        }
        // SAFETY: The buffer is initialized and u8 has no alignment requirement.
        let bytes = unsafe {
            std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), size_of::<[u64; 4096]>())
        };
        append_names(bytes, &valid, &mut names)?;
        class = FileFullDirectoryInfo;
    }
}

fn append_names(
    mut entry: &[u8],
    valid: impl Fn(&Path) -> bool,
    names: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid directory listing record",
        )
    };
    let start = offset_of!(FILE_FULL_DIR_INFO, FileName);
    loop {
        let next = le_u32(entry, offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset))
            .ok_or_else(invalid)? as usize;
        let len = le_u32(entry, offset_of!(FILE_FULL_DIR_INFO, FileNameLength))
            .ok_or_else(invalid)? as usize;
        let end = if next == 0 { entry.len() } else { next };
        if !len.is_multiple_of(2) || len > end.saturating_sub(start) || end > entry.len() {
            return Err(invalid());
        }
        let name = wide_name(entry.get(start..start + len).ok_or_else(invalid)?);
        if valid(Path::new(&name)) {
            names.push(name.into());
        }
        if next == 0 {
            return Ok(());
        }
        entry = &entry[next..];
    }
}

pub(super) fn create_generation(root: &Path) -> io::Result<tempfile::TempDir> {
    subc_os::windows_acl::create_private_dir(root)?;
    // The new directory initially inherits the private root's ACL.
    let generation = tempfile::Builder::new()
        .prefix(GENERATION_PREFIX)
        .tempdir_in(root)?;
    subc_os::windows_acl::create_private_dir(generation.path())?;
    Ok(generation)
}

pub(super) fn create_member(options: OpenOptions, path: &Path) -> io::Result<File> {
    options.open(path)
}

pub(super) fn sync_member(file: &File) -> io::Result<()> {
    // SAFETY: The writable file keeps the handle live through the call.
    if unsafe { FlushFileBuffers(file.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn swap_current(root: &Path, generation: &Path) -> io::Result<()> {
    swap_with_retry(root, generation, |_| {})
}

pub(super) fn swap_with_retry(
    root: &Path,
    generation: &Path,
    mut after_failed_rename: impl FnMut(&io::Error),
) -> io::Result<()> {
    let name = generation
        .to_str()
        .filter(|name| name.len() as u64 <= POINTER_LIMIT)
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid Windows pointer name")
        })?;
    let root = fs::canonicalize(root)?;
    let mut pending = tempfile::Builder::new()
        .prefix(".current-")
        .make_in(&root, |path| {
            OpenOptions::new().write(true).create_new(true).open(path)
        })?;
    pending.write_all(name.as_bytes())?;
    sync_member(pending.as_file())?;
    // Close the flushed file before Win32 tries to rename it.
    let pending = pending.into_temp_path();
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let current = root.join(CURRENT);
    let source = wide(&pending);
    let destination = wide(&current);
    let result = retry(|| {
        // SAFETY: Both NUL-terminated paths are valid for the duration of the call.
        if unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            after_failed_rename(&error);
            return Err(error);
        }
        Ok(())
    });
    match result {
        // MoveFileExW reports access denied for a directory symlink. Use an
        // atomic POSIX-style rename rather than unlinking the existing pointer.
        Err(error)
            if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                && fs::symlink_metadata(&current)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink_dir()) =>
        {
            subc_os::durable_replace(&pending, &current).map_err(Into::into)
        }
        result => result,
    }
}

fn retry(mut operation: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for delay_ms in [5, 10, 20, 40, 80] {
        if operation().is_ok() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(delay_ms));
    }
    operation()
}

pub(super) fn entry_identity(root: &Directory, name: &Path) -> Result<impl Eq + Copy, ReadError> {
    let entry = open_relative(root, name)?;
    Ok(subc_os::retained_file_identity(&entry)?)
}

pub(super) fn remove_generation(path: &Path) -> io::Result<()> {
    let _ = retry(|| {
        let result = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink_dir() => fs::remove_dir(path),
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(error) => Err(error),
        };
        match result {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    });
    // Windows may keep the entry busy while another process has a handle open.
    // A later prune can retry the exact same name.
    Ok(())
}
