//! Windows creation handles for a desktop app awaiting handoff to its caller.

use super::{spawn_app_with_jobs, Child, Environment};
use crate::SpawnedImage;
use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        DuplicateHandle, DUPLICATE_CLOSE_SOURCE, ERROR_INVALID_PARAMETER, ERROR_NOT_FOUND,
        FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Globalization::{CompareStringOrdinal, CSTR_EQUAL},
    Storage::FileSystem::{
        GetFileInformationByHandle, GetFinalPathNameByHandleW, BY_HANDLE_FILE_INFORMATION,
        FILE_EXECUTE, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE, VOLUME_NAME_DOS, VOLUME_NAME_NT,
    },
    System::{
        JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::{
            GetCurrentProcess, GetProcessIdOfThread, GetProcessTimes, GetThreadId, GetThreadTimes,
            OpenProcess, OpenThread, ResumeThread, SuspendThread, TerminateProcess,
            WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB, PROCESS_DUP_HANDLE,
            PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            PROCESS_TERMINATE, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
        },
    },
};

const PROCESS_RIGHTS: u32 =
    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE;
const THREAD_RIGHTS: u32 = THREAD_QUERY_LIMITED_INFORMATION | THREAD_SUSPEND_RESUME;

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

/// A resolved executable held without write or delete sharing. The NT volume
/// name is used for policy; the Win32 path is used by CreateProcessW.
pub struct HeldImage {
    file: File,
    path: PathBuf,
}

impl HeldImage {
    pub fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::other("the image path must be absolute"));
        }
        // ProcessImageFileMapping requires FILE_EXECUTE and SYNCHRONIZE on
        // the pinned file. A generic read handle cannot perform the comparison.
        let file = OpenOptions::new()
            .access_mode(FILE_EXECUTE | SYNCHRONIZE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("the image must be a regular file"));
        }
        let path = final_path(&file, VOLUME_NAME_DOS)?;
        let image = Self { file, path };
        image.require_single_link()?;
        Ok(image)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The final name identifies the link used to open the file, not its other
    /// names. An additional hard link could put the same file under a refused root.
    pub fn require_single_link(&self) -> io::Result<()> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: The held executable is live and the output structure is writable.
        if unsafe { GetFileInformationByHandle(self.file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.nNumberOfLinks > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hard-linked app images are not allowed",
            ));
        }
        Ok(())
    }

    pub fn is_beneath(&self, root: &Path) -> io::Result<bool> {
        let path = final_path(&self.file, VOLUME_NAME_NT)?;
        let root = final_root(root)?;
        let mut parts = path.components();
        Ok(root.components().all(|part| {
            parts
                .next()
                .is_some_and(|candidate| equal_ordinal(part.as_os_str(), candidate.as_os_str()))
        }))
    }
}

fn equal_ordinal(left: &OsStr, right: &OsStr) -> bool {
    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    // SAFETY: Both UTF-16 buffers are readable for the supplied character counts.
    unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left.len() as i32,
            right.as_ptr(),
            right.len() as i32,
            1,
        ) == CSTR_EQUAL
    }
}

fn final_path(file: &File, volume: u32) -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; 32_768];
    // SAFETY: The file stays open, and the buffer is writable for its declared size.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            volume,
        )
    } as usize;
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    if len >= buffer.len() {
        return Err(io::Error::other("final path is too long"));
    }
    Ok(PathBuf::from(OsString::from_wide(&buffer[..len])))
}

fn final_root(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::other("a refused root is not absolute"));
    }
    let mut base = path;
    let mut suffix = Vec::new();
    loop {
        match OpenOptions::new()
            .access_mode(0)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(base)
        {
            Ok(directory) => {
                let mut real = final_path(&directory, VOLUME_NAME_NT)?;
                real.extend(suffix.into_iter().rev());
                return Ok(real);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // An absent root need not be created to enforce the floor. Resolve
                // its existing ancestor so an alias in that part is still covered.
                let (Some(parent), Some(leaf)) = (base.parent(), base.file_name()) else {
                    return Err(error);
                };
                suffix.push(leaf);
                base = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Exact kernel identities from the creation handles, not a PID snapshot.
#[derive(Clone, Copy, Debug)]
pub struct Birth {
    pub pid: u32,
    pub creation_time: u64,
    pub thread_id: u32,
    pub thread_creation_time: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Resumed,
    Terminated,
}

/// Drop closes the job and ends any app that has not been released.
pub struct PendingApp {
    child: Child,
    job: OwnedHandle,
    birth: Birth,
}

impl PendingApp {
    pub fn create<'a>(
        image: &HeldImage,
        args: impl IntoIterator<Item = &'a OsStr>,
        environment: &Environment,
        directory: &Path,
    ) -> io::Result<Self> {
        Self::create_at_path(image, image.path(), args, environment, directory)
    }

    fn create_at_path<'a>(
        image: &HeldImage,
        program: &Path,
        args: impl IntoIterator<Item = &'a OsStr>,
        environment: &Environment,
        directory: &Path,
    ) -> io::Result<Self> {
        if !directory.is_absolute() {
            return Err(io::Error::other("the working directory must be absolute"));
        }
        // SAFETY: Null security attributes make the unnamed job non-inheritable.
        let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
        // Descendants stay in the job unless they explicitly request breakaway.
        set_job_limits(
            &job,
            JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        )?;
        let child = spawn_app_with_jobs(
            program,
            args,
            environment,
            directory,
            CREATE_BREAKAWAY_FROM_JOB,
            &[job.as_raw_handle()],
        )?;
        let process = child.process.as_raw_handle();
        let thread = child.primary_thread.as_ref().unwrap().as_raw_handle();
        let status = mapped_image_status(process, &image.file);
        if status != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                "could not confirm the held file matches the mapped image (NTSTATUS 0x{status:08x})"
            ),
            ));
        }
        let birth = Birth {
            pid: child.pid,
            creation_time: creation_time(process, GetProcessTimes)?,
            // SAFETY: This is the thread handle from creation.
            thread_id: unsafe { GetThreadId(thread) },
            thread_creation_time: creation_time(thread, GetThreadTimes)?,
        };
        Ok(Self { child, job, birth })
    }

    pub fn birth(&self) -> Birth {
        self.birth
    }

    /// Mint non-inheritable handles in the exact process retained at spawn.
    pub fn duplicate_to(&self, caller: &SpawnedImage) -> io::Result<(u64, u64)> {
        self.duplicate_to_process(caller.process().as_raw_handle())
    }

    fn duplicate_to_process(&self, caller: RawHandle) -> io::Result<(u64, u64)> {
        if exited(caller, 0)? {
            return Err(io::Error::other("the requesting process exited"));
        }
        // SAFETY: The pseudo-handle names the current process for this call.
        let this = unsafe { GetCurrentProcess() };
        let target = owned(duplicate(this, caller, this, PROCESS_DUP_HANDLE)?)?;
        let process = duplicate(
            this,
            self.child.process.as_raw_handle(),
            target.as_raw_handle(),
            // The module also compares the mapped file with its own held file.
            PROCESS_RIGHTS | PROCESS_QUERY_INFORMATION,
        )?;
        let thread = duplicate(this, self.thread(), target.as_raw_handle(), THREAD_RIGHTS);
        match thread {
            Ok(thread) => Ok((process as usize as u64, thread as usize as u64)),
            Err(error) => {
                // SAFETY: The unpublished handle value belongs to the pinned
                // requester and has not been returned to the caller.
                let closed = unsafe {
                    DuplicateHandle(
                        target.as_raw_handle(),
                        process,
                        null_mut(),
                        null_mut(),
                        0,
                        0,
                        DUPLICATE_CLOSE_SOURCE,
                    )
                };
                if closed == 0 {
                    // The caller logs this error. Nothing else records that
                    // the requester may still hold the handle.
                    let close = io::Error::last_os_error();
                    return Err(io::Error::new(
                        error.kind(),
                        format!("{error}; the copied process handle could not be closed: {close}"),
                    ));
                }
                Err(error)
            }
        }
    }

    fn thread(&self) -> RawHandle {
        self.child.primary_thread.as_ref().unwrap().as_raw_handle()
    }

    /// Settle based on the actual thread state, not the requested outcome. If
    /// `only_if_resumed` is set, a still-suspended app remains pending.
    pub fn settle(&mut self, only_if_resumed: bool) -> io::Result<Option<Disposition>> {
        let actual = classify_and_clean(
            self.child.process.as_raw_handle(),
            self.thread(),
            only_if_resumed,
        )?;
        if actual == Some(Disposition::Resumed) {
            set_job_limits(&self.job, JOB_OBJECT_LIMIT_BREAKAWAY_OK)?;
            self.child.kill_on_drop = false;
        }
        Ok(actual)
    }
}

fn mapped_image_status(process: RawHandle, file: &File) -> i32 {
    // ProcessImageFileMapping takes a file handle as input, rather than a
    // path to reopen. It compares with the image section already mapped.
    let mut file = file.as_raw_handle();
    // SAFETY: The process and file handles are live, and the input points to
    // one handle, the size expected by ProcessImageFileMapping.
    unsafe {
        NtQueryInformationProcess(
            process,
            44,
            (&mut file as *mut RawHandle).cast(),
            size_of::<RawHandle>() as u32,
            null_mut(),
        )
    }
}

fn set_job_limits(job: &OwnedHandle, flags: u32) -> io::Result<()> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = flags;
    // SAFETY: The job is live and limits has the layout requested by the class.
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn duplicate(
    source: RawHandle,
    object: RawHandle,
    target: RawHandle,
    rights: u32,
) -> io::Result<RawHandle> {
    let mut handle = null_mut();
    // SAFETY: The caller holds the supplied process and object handles for the call.
    if unsafe { DuplicateHandle(source, object, target, &mut handle, rights, 0, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

fn owned(handle: RawHandle) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Call sites pass only the result of an API that transfers a kernel
    // handle to this process on success and returns null on failure.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn creation_time(
    handle: RawHandle,
    query: unsafe extern "system" fn(
        RawHandle,
        *mut FILETIME,
        *mut FILETIME,
        *mut FILETIME,
        *mut FILETIME,
    ) -> i32,
) -> io::Result<u64> {
    let (mut birth, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: This is a process or thread handle matching the query; the four
    // outputs are valid and distinct.
    if unsafe { query(handle, &mut birth, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(birth.dwHighDateTime) << 32) | u64::from(birth.dwLowDateTime))
}

fn exited(handle: RawHandle, timeout_ms: u32) -> io::Result<bool> {
    // SAFETY: The supplied process or thread handle is live and synchronizable.
    match unsafe { WaitForSingleObject(handle, timeout_ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn undo_suspend(thread: RawHandle) -> io::Result<()> {
    // SAFETY: Only called to undo a suspend on this same held thread handle.
    if unsafe { ResumeThread(thread) } == u32::MAX && !exited(thread, 0)? {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn classify_and_clean(
    process: RawHandle,
    thread: RawHandle,
    only_if_resumed: bool,
) -> io::Result<Option<Disposition>> {
    if exited(process, 0)? {
        return Ok(Some(Disposition::Terminated));
    }
    // SAFETY: The held thread grants suspend/resume. Taking an extra suspend
    // and reading the prior count is one kernel operation. If the caller has
    // not yet resumed, its single ResumeThread cannot release our suspend.
    let previous = unsafe { SuspendThread(thread) };
    match previous {
        u32::MAX => {
            let error = io::Error::last_os_error();
            if exited(process, 0)? {
                Ok(Some(Disposition::Terminated))
            } else if exited(thread, 0)? {
                Ok(Some(Disposition::Resumed))
            } else {
                Err(error)
            }
        }
        0 => {
            undo_suspend(thread)?;
            Ok(Some(Disposition::Resumed))
        }
        _ if only_if_resumed => {
            undo_suspend(thread)?;
            Ok(None)
        }
        _ => {
            // SAFETY: The process handle grants terminate; our own suspend is
            // still held on the exact primary thread created with this process.
            if unsafe { TerminateProcess(process, 1) } == 0 && !exited(process, 0)? {
                let error = io::Error::last_os_error();
                undo_suspend(thread)?;
                return Err(error);
            }
            if !exited(process, 5_000)? {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "terminated app did not exit",
                ));
            }
            Ok(Some(Disposition::Terminated))
        }
    }
}

#[derive(Debug)]
pub enum SweepOutcome {
    NoMatchingProcess,
    NoMatchingThread,
    Settled(Disposition),
    /// The matching process survived; cleanup could not safely resolve it.
    Blocked(io::Error),
}

fn missing_object(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        code == ERROR_INVALID_PARAMETER as i32 || code == ERROR_NOT_FOUND as i32
    })
}

/// Recover a pending entry without trusting PID or TID alone. Establish the
/// process birth with query rights before trying to open objects for cleanup.
pub fn sweep(birth: Birth) -> io::Result<SweepOutcome> {
    // SAFETY: OpenProcess takes a numeric PID and returns an owned handle or null.
    let witness = match owned(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            birth.pid,
        )
    }) {
        Ok(witness) => witness,
        Err(error) if missing_object(&error) => return Ok(SweepOutcome::NoMatchingProcess),
        Err(error) => return Err(error),
    };
    let observed = witness.as_raw_handle();
    if creation_time(observed, GetProcessTimes)? != birth.creation_time || exited(observed, 0)? {
        return Ok(SweepOutcome::NoMatchingProcess);
    }
    let result = sweep_matching(birth);
    match result {
        Ok(outcome) => Ok(outcome),
        Err(_) if exited(observed, 0)? => Ok(SweepOutcome::NoMatchingProcess),
        Err(error) => Ok(SweepOutcome::Blocked(error)),
    }
}

fn sweep_matching(birth: Birth) -> io::Result<SweepOutcome> {
    // SAFETY: OpenThread takes a numeric TID and returns an owned handle or null.
    let thread =
        match owned(unsafe { OpenThread(THREAD_RIGHTS | PROCESS_SYNCHRONIZE, 0, birth.thread_id) })
        {
            Ok(thread) => thread,
            Err(error) if missing_object(&error) => return Ok(SweepOutcome::NoMatchingThread),
            Err(error) => return Err(error),
        };
    // SAFETY: The thread handle is live and grants query access.
    if unsafe { GetProcessIdOfThread(thread.as_raw_handle()) } != birth.pid
        || creation_time(thread.as_raw_handle(), GetThreadTimes)? != birth.thread_creation_time
    {
        return Ok(SweepOutcome::NoMatchingThread);
    }
    // SAFETY: OpenProcess takes a numeric PID and returns an owned handle or null.
    let process = owned(unsafe { OpenProcess(PROCESS_RIGHTS, 0, birth.pid) })?;
    if creation_time(process.as_raw_handle(), GetProcessTimes)? != birth.creation_time {
        return Ok(SweepOutcome::NoMatchingProcess);
    }
    classify_and_clean(process.as_raw_handle(), thread.as_raw_handle(), false)?
        .map(SweepOutcome::Settled)
        .ok_or_else(|| io::Error::other("could not classify the pending launch"))
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(test)]
mod tests;
