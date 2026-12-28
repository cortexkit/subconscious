use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    mem::{offset_of, size_of},
    os::windows::{ffi::OsStringExt as _, io::AsRawHandle as _},
};

use windows_sys::{
    Wdk::Storage::FileSystem::FILE_OPEN,
    Win32::{
        Foundation::ERROR_NO_MORE_FILES,
        Storage::FileSystem::{
            FileDispositionInfo, FileFullDirectoryInfo, FileFullDirectoryRestartInfo,
            GetFileInformationByHandleEx, SetFileInformationByHandle, DELETE,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
            FILE_FULL_DIR_INFO, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
        },
    },
};

use super::{invalid, open_relative};

const MAX_DEPTH: u8 = 128;

pub(crate) fn remove(
    root: &File,
    parents: &[&OsStr],
    known: impl Fn(&File) -> bool,
) -> io::Result<usize> {
    let volume = crate::retained_file_identity(root)?.volume_serial_number;
    let mut opened = Vec::new();
    for name in parents {
        let parent = opened.last().unwrap_or(root);
        let entry = match open(parent, name, volume, false) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            entry => entry?,
        };
        if !entry.directory() {
            return Err(invalid("cleanup parent is not an ordinary directory"));
        }
        opened.push(entry.file);
    }
    let parent = opened.last().unwrap_or(root);
    crate::windows_acl::verify_private_dir_handle(parent)?;
    let mut unknown = 0;
    for name in names(parent)? {
        let tree = open(parent, &name, volume, true).ok();
        let Some(tree) = tree.filter(|tree| tree.directory() && known(&tree.file)) else {
            unknown += 1;
            continue;
        };
        if walk(&tree, volume, 0, false, &mut |_| {}).is_err() {
            unknown += 1;
            continue;
        }
        walk(&tree, volume, 0, true, &mut |_| {})?;
    }
    Ok(unknown)
}

struct Entry {
    file: File,
    attributes: u32,
}

impl Entry {
    fn directory(&self) -> bool {
        self.attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
            == FILE_ATTRIBUTE_DIRECTORY
    }
}

fn open(parent: &File, name: &OsStr, volume: u64, delete: bool) -> io::Result<Entry> {
    crate::retained_replace::validate_leaf(name)?;
    // Deny delete sharing from the instant we open the entry. Never reopen
    // its name to descend or remove it, even for an ordinary directory.
    let access = FILE_GENERIC_READ | if delete { DELETE } else { 0 };
    let file = open_relative(
        parent,
        name,
        access,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        FILE_OPEN,
        0,
    )?;
    let info = crate::retained_file_information(&file)?;
    if crate::retained_file_identity(&file)?.volume_serial_number != volume {
        return Err(invalid("cleanup crossed a volume"));
    }
    crate::windows_acl::verify_current_owner_handle(&file)?;
    Ok(Entry {
        file,
        attributes: info.attributes(),
    })
}

fn walk(
    entry: &Entry,
    volume: u64,
    depth: u8,
    delete: bool,
    after_open: &mut impl FnMut(&OsStr),
) -> io::Result<()> {
    if depth >= MAX_DEPTH {
        return Err(invalid("cleanup directory is too deep"));
    }
    if entry.directory() {
        for name in names(&entry.file)? {
            let child = open(&entry.file, &name, volume, delete)?;
            after_open(&name);
            walk(&child, volume, depth + 1, delete, after_open)?;
        }
    }
    if delete {
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: The handle owns the checked entry and the input is live.
        if unsafe {
            SetFileInformationByHandle(
                entry.file.as_raw_handle(),
                FileDispositionInfo,
                std::ptr::from_ref(&disposition).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn names(directory: &File) -> io::Result<Vec<OsString>> {
    const BUFFER_WORDS: usize = 8192;
    const NAME_LENGTH: usize = offset_of!(FILE_FULL_DIR_INFO, FileNameLength);
    const NAME: usize = offset_of!(FILE_FULL_DIR_INFO, FileName);
    // The kernel writes aligned, variable-length entries. Read each header and
    // name from checked byte ranges rather than manufacturing a Rust struct.
    let mut buffer = vec![0u64; BUFFER_WORDS];
    let size = BUFFER_WORDS * size_of::<u64>();
    let mut class = FileFullDirectoryRestartInfo;
    let mut names = Vec::new();
    loop {
        // SAFETY: The directory is open, and the aligned buffer is writable for size bytes.
        let read = unsafe {
            GetFileInformationByHandleEx(
                directory.as_raw_handle(),
                class,
                buffer.as_mut_ptr().cast(),
                size as u32,
            )
        };
        if read == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32)
                || error.kind() == io::ErrorKind::NotFound
            {
                Ok(names)
            } else {
                Err(error)
            };
        }
        class = FileFullDirectoryInfo;
        // SAFETY: buffer is initialized even where the call didn't write.
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), size) };
        let mut start = 0;
        let bad = || invalid("invalid directory enumeration");
        loop {
            let entry = bytes.get(start..).ok_or_else(bad)?;
            let number = |at| {
                entry
                    .get(at..at + 4)
                    .and_then(|b| b.try_into().ok())
                    .map(u32::from_ne_bytes)
                    .ok_or_else(bad)
            };
            let offset = number(0)? as usize;
            let length = number(NAME_LENGTH)? as usize;
            let end = NAME.checked_add(length).ok_or_else(bad)?;
            if length == 0 || !length.is_multiple_of(2) || (offset != 0 && offset < end) {
                return Err(bad());
            }
            let name: Vec<_> = entry
                .get(NAME..end)
                .ok_or_else(bad)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_ne_bytes(*pair))
                .collect();
            if !matches!(name.as_slice(), [46] | [46, 46]) {
                names.push(OsString::from_wide(&name));
            }
            if offset == 0 {
                break;
            }
            start = start.checked_add(offset).ok_or_else(bad)?;
        }
    }
}

#[cfg(test)]
#[path = "tree/tests.rs"]
mod tests;
