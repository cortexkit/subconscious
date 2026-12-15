//! Non-privileged Windows fixtures can run inside a non-breakaway test job.

use super::*;
use windows_sys::Win32::{
    Foundation::ERROR_ACCESS_DENIED,
    System::JobObjects::{
        IsProcessInJob, QueryInformationJobObject, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    },
};

/// Explain an access-denied spawn only when the current test job actually
/// forbids breakaway. Other creation or image-check errors must fail the test.
pub fn report_blocked_breakaway(error: &io::Error) -> bool {
    if error.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) {
        return false;
    }
    let mut in_job = 0;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: Null queries the calling process's job; the output ranges match
    // the requested types and remain writable through the calls.
    let queried = unsafe {
        IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job) != 0
            && in_job != 0
            && QueryInformationJobObject(
                null_mut(),
                JobObjectExtendedLimitInformation,
                (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                null_mut(),
            ) != 0
    };
    let blocked = queried
        && limits.BasicLimitInformation.LimitFlags
            & (JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK)
            == 0;
    if blocked {
        use std::io::Write;
        let _ = writeln!(
            io::stderr(),
            "skipping pending app fixture: the parent job forbids CREATE_BREAKAWAY_FROM_JOB"
        );
    }
    blocked
}

/// Ask the filesystem for its short spelling. A volume without short-name
/// generation may return the long spelling unchanged.
pub fn short_path(path: &Path) -> io::Result<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut buffer = vec![0u16; 32_768];
    // SAFETY: The input is NUL-terminated and the output capacity matches its length.
    let length =
        unsafe { GetShortPathNameW(path.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) }
            as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length >= buffer.len() {
        return Err(io::Error::other("short path is too long"));
    }
    Ok(PathBuf::from(OsString::from_wide(&buffer[..length])))
}

/// Resume only the primary thread retained by a pending app fixture.
pub fn resume_fixture(app: &PendingApp) -> io::Result<()> {
    // SAFETY: The fixture still owns the primary thread's creation handle.
    if unsafe { ResumeThread(app.thread()) } == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
