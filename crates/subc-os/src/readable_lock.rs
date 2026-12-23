//! A lock that says "the process that writes this file still runs", on a file
//! that everybody else reads meanwhile.
//!
//! On Unix it is an ordinary advisory lock. On Windows a lock keeps other
//! processes from reading the locked bytes, so it covers one byte far behind
//! any real content. The system lets go of it when the process ends, however it
//! ends.

use std::{fs::File, io};

/// Hold the lock until `file` is closed. This waits for a process that has it,
/// or that just looks at it through [`is_readable_lock_held`].
pub fn hold_readable_lock(file: &File) -> io::Result<()> {
    platform::hold(file)
}

/// Whether another open file holds the lock.
pub fn is_readable_lock_held(file: &File) -> io::Result<bool> {
    platform::is_held(file)
}

#[cfg(not(windows))]
mod platform {
    use std::{
        fs::{File, TryLockError},
        io,
    };

    pub(super) fn hold(file: &File) -> io::Result<()> {
        file.lock()
    }

    pub(super) fn is_held(file: &File) -> io::Result<bool> {
        match file.try_lock_shared() {
            Ok(()) => file.unlock().map(|()| false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::{fs::File, io, os::windows::io::AsRawHandle as _};
    use windows_sys::Win32::{
        Foundation::{ERROR_IO_PENDING, ERROR_LOCK_VIOLATION},
        Storage::FileSystem::{
            LockFileEx, UnlockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        },
        System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0},
    };

    /// Where the locked byte is. A range behind the end of a file may be locked.
    const OFFSET: u64 = 1 << 62;

    fn place() -> OVERLAPPED {
        OVERLAPPED {
            Anonymous: OVERLAPPED_0 {
                Anonymous: OVERLAPPED_0_0 {
                    Offset: OFFSET as u32,
                    OffsetHigh: (OFFSET >> 32) as u32,
                },
            },
            ..Default::default()
        }
    }

    #[allow(unsafe_code)]
    fn lock(file: &File, flags: u32) -> io::Result<()> {
        let mut place = place();
        // SAFETY: the handle is open for the whole call, and the structure is
        // initialized and lives until this synchronous call returns.
        match unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut place) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    pub(super) fn hold(file: &File) -> io::Result<()> {
        lock(file, LOCKFILE_EXCLUSIVE_LOCK)
    }

    #[allow(unsafe_code)]
    pub(super) fn is_held(file: &File) -> io::Result<bool> {
        match lock(file, LOCKFILE_FAIL_IMMEDIATELY) {
            Ok(()) => {
                let mut place = place();
                // SAFETY: as in `lock`; the range is the one just locked.
                match unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut place) } {
                    0 => Err(io::Error::last_os_error()),
                    _ => Ok(false),
                }
            }
            Err(error)
                if [ERROR_LOCK_VIOLATION, ERROR_IO_PENDING]
                    .map(|code| Some(code as i32))
                    .contains(&error.raw_os_error()) =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn a_held_file_is_readable_and_free_again_when_its_holder_is_gone() {
        let folder = cortexkit_test_support::ScratchDir::new("readable-lock");
        let path = folder.join("run");
        let mut writer = File::create(&path).unwrap();
        let reader = File::open(&path).unwrap();
        assert!(!is_readable_lock_held(&reader).unwrap());
        hold_readable_lock(&writer).unwrap();
        writer.write_all(b"one line\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one line\n");
        assert!(is_readable_lock_held(&reader).unwrap());
        assert!(is_readable_lock_held(&reader).unwrap());
        drop(writer);
        // A program that another test starts at this moment holds a copy of
        // every open file until it runs its own image.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while is_readable_lock_held(&reader).unwrap() {
            assert!(std::time::Instant::now() < deadline, "the lock stayed held");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!is_readable_lock_held(&reader).unwrap());
    }
}
