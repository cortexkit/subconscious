//! Confirm which file a process runs from the kernel's own record.
//!
//! A process's image is a section mapped from one open file. A path reported
//! for that image is only text: opening it again resolves the drive letter
//! and folders in the caller's own view at that later moment, and can reach a
//! file that was never mapped. The checks here therefore pass the kernel a
//! handle to a file the caller has held since before the process started, and
//! the kernel compares that file with the mapped section.

#![allow(unsafe_code)]

use std::{
    fs::File,
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, RawHandle},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, STATUS_UNSUCCESSFUL},
    Storage::FileSystem::{
        ReOpenFile, FILE_EXECUTE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
    },
};

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(
        process: RawHandle,
        class: u32,
        information: *mut std::ffi::c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

const PROCESS_IMAGE_FILE_MAPPING: u32 = 44;

/// The kernel's answer to whether `file` is the file mapped as the image of
/// `process`: zero for the same file, any other NTSTATUS otherwise. `file`
/// needs `FILE_EXECUTE | SYNCHRONIZE` access and `process` needs
/// `PROCESS_QUERY_INFORMATION`; without either the answer is
/// `STATUS_ACCESS_DENIED`, never success.
pub(crate) fn mapped_image_status(process: RawHandle, file: &File) -> i32 {
    // ProcessImageFileMapping takes a file handle as input, rather than a
    // path to reopen. It compares with the image section already mapped.
    let mut file = file.as_raw_handle();
    // SAFETY: The process and file handles are live, and the input points to
    // one handle, the size expected by ProcessImageFileMapping.
    unsafe {
        NtQueryInformationProcess(
            process,
            PROCESS_IMAGE_FILE_MAPPING,
            (&mut file as *mut RawHandle).cast(),
            size_of::<RawHandle>() as u32,
            null_mut(),
        )
    }
}

/// Whether `process` runs the file behind `held`. A `held` handle opened for
/// reading is enough: the access the kernel comparison needs is added by
/// reopening that handle, which reaches the same file without resolving any
/// path. A process or file that does not allow the query is an error, never a
/// match.
pub(crate) fn runs_file(process: BorrowedHandle<'_>, held: &File) -> io::Result<bool> {
    let file = reopen_for_execute(held)?;
    match mapped_image_status(process.as_raw_handle(), &file) {
        0 => Ok(true),
        // The kernel compared the two files and found them different.
        STATUS_UNSUCCESSFUL => Ok(false),
        status => Err(image_mismatch(status)),
    }
}

pub(crate) fn image_mismatch(status: i32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "could not confirm the held file matches the mapped image (NTSTATUS 0x{status:08x})"
        ),
    )
}

fn reopen_for_execute(held: &File) -> io::Result<File> {
    // The short-lived handle shares everything so it conflicts with no other
    // open. The held handle keeps enforcing its own sharing restrictions.
    // SAFETY: held owns a live file handle; the result is checked below.
    let raw = unsafe {
        ReOpenFile(
            held.as_raw_handle(),
            FILE_EXECUTE | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile returned a new owned handle.
    Ok(unsafe { File::from_raw_handle(raw) })
}

#[cfg(test)]
#[path = "windows_image_tests.rs"]
mod tests;
