//! Suspended module creation with protected discretionary access control lists
//! (DACLs) for the process and its primary thread.

#![allow(unsafe_code)]

mod environment;
pub mod pending_app;
mod wait;

pub use environment::{powershell_folder, system_locations, windows_folder, Environment};

use environment::wide_without_nul;
use std::{
    ffi::OsStr,
    future::poll_fn,
    io,
    mem::{size_of, size_of_val},
    os::windows::{
        io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::ExitStatus,
    ptr::{null, null_mut},
    task::Poll,
};
use wait::ProcessWait;
use windows_sys::Win32::{
    Foundation::{
        DuplicateHandle, DUPLICATE_SAME_ACCESS, ERROR_ACCESS_DENIED, GENERIC_READ, GENERIC_WRITE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
    System::{
        Pipes::CreatePipe,
        Threading::{
            CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
            InitializeProcThreadAttributeList, ResumeThread, TerminateProcess,
            UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
            CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, PROCESS_INFORMATION,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
            PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        },
    },
};

/// A Windows child whose creation handles let the supervisor assign, resume,
/// wait and terminate without reopening the protected process or thread.
#[derive(Debug)]
pub struct Child {
    // Drop the wait registration before closing its process handle.
    wait: Option<ProcessWait>,
    process: OwnedHandle,
    primary_thread: Option<OwnedHandle>,
    pid: u32,
    exit: Option<ExitStatus>,
    kill_on_drop: bool,
    stdout: Option<OwnedHandle>,
    stderr: Option<OwnedHandle>,
}

impl Child {
    /// The PID while the child has not been reaped.
    pub fn id(&self) -> Option<u32> {
        self.exit.is_none().then_some(self.pid)
    }

    /// The unreaped process's creation handle, not a handle reopened by PID.
    pub fn process_handle(&self) -> Option<BorrowedHandle<'_>> {
        self.id().map(|_| self.process.as_handle())
    }

    /// Take the parent end of the synchronous stdout pipe.
    pub fn take_stdout(&mut self) -> Option<OwnedHandle> {
        self.stdout.take()
    }

    /// Take the parent end of the synchronous stderr pipe.
    pub fn take_stderr(&mut self) -> Option<OwnedHandle> {
        self.stderr.take()
    }

    /// Start execution and close the primary-thread handle on success.
    pub fn resume(&mut self) -> io::Result<()> {
        let thread = self
            .primary_thread
            .as_ref()
            .ok_or_else(|| io::Error::other("child already resumed"))?;
        // SAFETY: CreateProcessW supplied this live creator handle with full
        // access. Reopening by thread ID would be denied THREAD_SUSPEND_RESUME.
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        self.primary_thread = None;
        Ok(())
    }

    /// Check, while the child is still suspended, that its process and
    /// primary-thread DACLs are the protected ones `spawn` requested: no
    /// entry other than SYSTEM may grant more than querying, waiting and (for
    /// the process) termination, and an OWNER RIGHTS entry must remove the
    /// owner's implicit right to rewrite the DACL. Reads through the creation
    /// handles, never a handle reopened by PID.
    pub fn verify_protection(&self) -> io::Result<()> {
        let thread = self
            .primary_thread
            .as_ref()
            .ok_or_else(|| io::Error::other("child already resumed"))?;
        crate::windows_acl::verify_child_security(
            self.process.as_raw_handle(),
            thread.as_raw_handle(),
        )
    }

    /// Check, while the child is still suspended, that the kernel applied the
    /// `APP_MITIGATIONS` policies `spawn_app` requested: extension points
    /// disabled, and images preferred from System32, never loaded from a
    /// remote share or with a low mandatory label.
    pub fn verify_app_mitigations(&self) -> io::Result<()> {
        use windows_sys::Win32::System::Threading::{
            GetProcessMitigationPolicy, ProcessExtensionPointDisablePolicy, ProcessImageLoadPolicy,
            PROCESS_MITIGATION_POLICY,
        };
        let read = |policy: PROCESS_MITIGATION_POLICY| -> io::Result<u32> {
            let mut flags = 0u32;
            // SAFETY: The creation handle has full access; flags is a
            // writable DWORD, the size of both policy structures.
            if unsafe {
                GetProcessMitigationPolicy(
                    self.process.as_raw_handle(),
                    policy,
                    std::ptr::from_mut(&mut flags).cast(),
                    size_of::<u32>(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(flags)
        };
        // DisableExtensionPoints is bit 0. NoRemoteImages, NoLowMandatory-
        // LabelImages and PreferSystem32Images are bits 0, 1 and 2.
        if read(ProcessExtensionPointDisablePolicy)? & 1 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "extension points are not disabled",
            ));
        }
        if read(ProcessImageLoadPolicy)? & 0b111 != 0b111 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the image load policy is not applied",
            ));
        }
        Ok(())
    }

    /// The path Windows reports for this process's image, for logs and
    /// diagnostics only. It is text, not proof of what runs: opening it again
    /// can reach another file than the one that was mapped. To decide whether
    /// this child runs an expected file, use
    /// [`PrivateExecutableCopy::is_image_of`](crate::PrivateExecutableCopy::is_image_of)
    /// or [`ExecutableCapture::bind_protected`](crate::ExecutableCapture::bind_protected),
    /// which ask the kernel about a held file.
    pub fn image_path(&self) -> io::Result<PathBuf> {
        use std::os::windows::ffi::OsStringExt as _;
        use windows_sys::Win32::System::Threading::{
            QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        };
        let mut buffer = vec![0u16; 32 * 1024];
        let mut length = buffer.len() as u32;
        // SAFETY: The process handle is live; buffer is writable for length
        // UTF-16 units, and length is updated to the characters written.
        if unsafe {
            QueryFullProcessImageNameW(
                self.process.as_raw_handle(),
                PROCESS_NAME_WIN32,
                buffer.as_mut_ptr(),
                &mut length,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        buffer.truncate(length as usize);
        Ok(PathBuf::from(std::ffi::OsString::from_wide(&buffer)))
    }

    /// Leave termination to another owner if this child is dropped after resume.
    pub fn disarm_kill_on_drop(&mut self) {
        assert!(
            self.primary_thread.is_none(),
            "cannot disarm a suspended child"
        );
        self.kill_on_drop = false;
    }

    /// Check for exit without blocking, recording the exit status if signalled.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.exit.is_some() {
            return Ok(self.exit);
        }
        let handle = self.process.as_raw_handle();
        // SAFETY: The process handle stays live throughout both queries.
        match unsafe { WaitForSingleObject(handle, 0) } {
            WAIT_OBJECT_0 => {
                let mut code = 0;
                // SAFETY: code points to a writable DWORD and the process has exited.
                if unsafe { GetExitCodeProcess(handle, &mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                self.wait = None;
                self.exit = Some(ExitStatus::from_raw(code));
                Ok(self.exit)
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Wait asynchronously for exit without dedicating a thread to this child.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        poll_fn(|cx| {
            if let Some(status) = self.try_wait()? {
                return Poll::Ready(Ok(status));
            }
            let registration = match &self.wait {
                Some(wait) => wait,
                None => self
                    .wait
                    .insert(ProcessWait::new(self.process.as_raw_handle())?),
            };
            match registration.poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(()) => Poll::Ready(
                    self.try_wait()?
                        .ok_or_else(|| io::Error::other("process wait callback fired before exit")),
                ),
            }
        })
        .await
    }

    /// Request termination; use `wait` or `try_wait` to reap.
    pub fn start_kill(&mut self) -> io::Result<()> {
        if self.exit.is_some() {
            return Ok(());
        }
        // SAFETY: The process handle is live and has termination access.
        if unsafe { TerminateProcess(self.process.as_raw_handle(), 1) } != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        // Windows also reports access denied when the process already exited.
        if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) && self.try_wait()?.is_some() {
            return Ok(());
        }
        Err(error)
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.kill_on_drop {
            let _ = self.start_kill();
        }
    }
}

/// Report the native thread ID from a fixture's entry point.
#[cfg(feature = "test-support")]
pub fn current_thread_id_for_test() -> u32 {
    // SAFETY: GetCurrentThreadId takes no arguments and returns a value.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

/// Create an executable image (see `resolve_program`) suspended with restricted
/// process and thread DACLs. Only stdin (NUL), stdout and stderr handles are
/// inherited by the child.
pub fn spawn<'a>(
    program: &Path,
    args: impl IntoIterator<Item = &'a OsStr>,
    environment: &Environment,
    current_dir: &Path,
) -> io::Result<Child> {
    let program = std::path::absolute(resolve_program(program)?)?;
    let mut command_line = command_line(program.as_os_str(), args)?;
    let mut application = wide_without_nul(program.as_os_str())?;
    application.push(0);
    let mut directory = wide_without_nul(std::path::absolute(current_dir)?.as_os_str())?;
    directory.push(0);

    let _inheritance = crate::child_spawn::windows_inheritance_lock();
    let (stdout, out_write) = output_pipe()?;
    let (stderr, err_write) = output_pipe()?;
    let stdin = null_input()?;
    let handles = [
        stdin.as_raw_handle(),
        out_write.as_raw_handle(),
        err_write.as_raw_handle(),
    ];
    let mut attributes = Attributes::new(&handles)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = handles;
    startup.lpAttributeList = attributes.as_mut_ptr();
    let mut info = PROCESS_INFORMATION::default();

    crate::windows_acl::with_child_security(|process, thread| {
        // SAFETY: The descriptors, attribute list, stdio handles and terminated
        // strings stay live through the call; only command_line and info are
        // output buffers. bInheritHandles enables the explicit stdio list, not
        // the non-inheritable process and thread handles returned to the creator.
        if unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                process,
                thread,
                1,
                CREATE_SUSPENDED
                    | CREATE_NO_WINDOW
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                environment.0.as_ptr().cast(),
                directory.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })?;
    // SAFETY: Successful CreateProcessW transfers both handles to the caller.
    let (process, primary_thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(info.hProcess),
            OwnedHandle::from_raw_handle(info.hThread),
        )
    };
    Ok(Child {
        wait: None,
        process,
        primary_thread: Some(primary_thread),
        pid: info.dwProcessId,
        exit: None,
        kill_on_drop: true,
        stdout: Some(stdout),
        stderr: Some(stderr),
    })
}

// Process creation mitigation flags (winbase.h). Not Microsoft-signed-only
// image loading: GPU vendors' user-mode drivers are not Microsoft-signed.
const EXTENSION_POINT_DISABLE_ALWAYS_ON: u64 = 1 << 32;
const IMAGE_LOAD_NO_REMOTE_ALWAYS_ON: u64 = 1 << 52;
const IMAGE_LOAD_NO_LOW_LABEL_ALWAYS_ON: u64 = 1 << 56;
const IMAGE_LOAD_PREFER_SYSTEM32_ALWAYS_ON: u64 = 1 << 60;

/// The mitigation policies `spawn_app` sets at creation.
pub const APP_MITIGATIONS: u64 = EXTENSION_POINT_DISABLE_ALWAYS_ON
    | IMAGE_LOAD_NO_REMOTE_ALWAYS_ON
    | IMAGE_LOAD_NO_LOW_LABEL_ALWAYS_ON
    | IMAGE_LOAD_PREFER_SYSTEM32_ALWAYS_ON;

/// Create a desktop application suspended, with the same protected process
/// and primary-thread DACLs as `spawn`: another program running as the same
/// user cannot open the process to write its memory, start a thread in it,
/// duplicate its handles, change its information or rewrite its DACL, and
/// the caller keeps the original full-access creation handles. The child gets
/// `args`, NUL for stdin, stdout and stderr, and exactly `environment`. It is
/// created with `APP_MITIGATIONS`: no legacy extension points (AppInit DLLs,
/// global window hooks, legacy IMEs, Winsock LSPs), and images load from
/// System32 before the application folder, never from a remote share, and
/// never with a low mandatory label.
/// `creation_flags` adds to the suspended, no-window creation (for example
/// breaking away from the caller's job).
pub fn spawn_app<'a>(
    program: &Path,
    args: impl IntoIterator<Item = &'a OsStr>,
    environment: &Environment,
    current_dir: &Path,
    creation_flags: u32,
) -> io::Result<Child> {
    spawn_app_with_jobs(program, args, environment, current_dir, creation_flags, &[])
}

fn spawn_app_with_jobs<'a>(
    program: &Path,
    args: impl IntoIterator<Item = &'a OsStr>,
    environment: &Environment,
    current_dir: &Path,
    creation_flags: u32,
    jobs: &[RawHandle],
) -> io::Result<Child> {
    let program = std::path::absolute(program)?;
    let mut command_line = command_line(program.as_os_str(), args)?;
    let mut application = wide_without_nul(program.as_os_str())?;
    application.push(0);
    let mut directory = wide_without_nul(std::path::absolute(current_dir)?.as_os_str())?;
    directory.push(0);

    let _inheritance = crate::child_spawn::windows_inheritance_lock();
    let nul = null_device(GENERIC_READ | GENERIC_WRITE)?;
    let handles = [nul.as_raw_handle()];
    let mitigations = APP_MITIGATIONS;
    let mut attributes = Attributes::with_app_policy(&handles, Some(&mitigations), jobs)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[0];
    startup.StartupInfo.hStdError = handles[0];
    startup.lpAttributeList = attributes.as_mut_ptr();
    let mut info = PROCESS_INFORMATION::default();

    crate::windows_acl::with_child_security(|process, thread| {
        // SAFETY: As in `spawn`: every pointer stays live through the call,
        // and only the NUL handle on the explicit list is inherited.
        if unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                process,
                thread,
                1,
                creation_flags
                    | CREATE_SUSPENDED
                    | CREATE_NO_WINDOW
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                environment.0.as_ptr().cast(),
                directory.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })?;
    // SAFETY: Successful CreateProcessW transfers both handles to the caller.
    let (process, primary_thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(info.hProcess),
            OwnedHandle::from_raw_handle(info.hThread),
        )
    };
    Ok(Child {
        wait: None,
        process,
        primary_thread: Some(primary_thread),
        pid: info.dwProcessId,
        exit: None,
        kill_on_drop: true,
        stdout: None,
        stderr: None,
    })
}

/// Accept an `.exe`, or a path with no extension resolved the way std's
/// `Command` resolves it: `<path>.exe` when that file exists, otherwise the
/// path itself. CreateProcessW hands only `.bat` and `.cmd` files to cmd.exe;
/// a file with no extension either loads as an executable image or fails, so
/// neither case reaches batch parsing. Every other extension is refused.
fn resolve_program(program: &Path) -> io::Result<PathBuf> {
    match program.extension() {
        Some(ext) if ext.eq_ignore_ascii_case("exe") => Ok(program.to_path_buf()),
        None => {
            let mut exe = program.as_os_str().to_owned();
            exe.push(".exe");
            let exe = PathBuf::from(exe);
            Ok(if exe.is_file() {
                exe
            } else {
                program.to_path_buf()
            })
        }
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows module program must be an .exe or have no extension",
        )),
    }
}

fn command_line<'a>(
    program: &OsStr,
    args: impl IntoIterator<Item = &'a OsStr>,
) -> io::Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const SPACE: u16 = b' ' as u16;
    const TAB: u16 = b'\t' as u16;
    const SLASH: u16 = b'\\' as u16;
    let program = wide_without_nul(program)?;
    if program.contains(&QUOTE) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "executable path contains a quote",
        ));
    }
    // The CRT parses argv[0] as a quoted executable name, not as a regular argument.
    let mut line = Vec::from([QUOTE]);
    line.extend(program);
    line.push(QUOTE);
    for arg in args {
        let arg = wide_without_nul(arg)?;
        line.push(SPACE);
        let quoted = arg.is_empty() || arg.contains(&SPACE) || arg.contains(&TAB);
        if quoted {
            line.push(QUOTE);
        }
        let mut slashes = 0;
        for ch in arg {
            match ch {
                SLASH => slashes += 1,
                _ => {
                    let escapes = if ch == QUOTE {
                        2 * slashes + 1
                    } else {
                        slashes
                    };
                    line.extend(std::iter::repeat_n(SLASH, escapes));
                    line.push(ch);
                    slashes = 0;
                }
            }
        }
        line.extend(std::iter::repeat_n(
            SLASH,
            if quoted { 2 * slashes } else { slashes },
        ));
        if quoted {
            line.push(QUOTE);
        }
    }
    line.push(0);
    Ok(line)
}

fn null_input() -> io::Result<OwnedHandle> {
    null_device(GENERIC_READ)
}

fn null_device(access: u32) -> io::Result<OwnedHandle> {
    let nul = [b'N' as u16, b'U' as u16, b'L' as u16, 0];
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    // SAFETY: NUL is terminated and the attributes live through the call.
    let handle = unsafe {
        CreateFileW(
            nul.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes,
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a new owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn output_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut reader, mut writer) = (null_mut(), null_mut());
    // SAFETY: Both outputs are writable. Neither handle is initially inheritable.
    if unsafe { CreatePipe(&mut reader, &mut writer, null(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe succeeded and transferred a new pair of handles.
    let (reader, writer) = unsafe {
        (
            OwnedHandle::from_raw_handle(reader),
            OwnedHandle::from_raw_handle(writer),
        )
    };
    let mut child_writer = null_mut();
    // SAFETY: DuplicateHandle borrows the live writer and writes the new handle.
    // Only the child end can be inherited; the daemon's reader never can.
    if unsafe {
        let process = GetCurrentProcess();
        DuplicateHandle(
            process,
            writer.as_raw_handle(),
            process,
            &mut child_writer,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: DuplicateHandle returned a new owned handle.
    Ok((reader, unsafe {
        OwnedHandle::from_raw_handle(child_writer)
    }))
}

struct Attributes<'a> {
    storage: Vec<usize>,
    _handles: &'a [RawHandle],
    _mitigations: Option<&'a u64>,
    _jobs: &'a [RawHandle],
}

impl<'a> Attributes<'a> {
    fn new(handles: &'a [RawHandle]) -> io::Result<Self> {
        Self::with_app_policy(handles, None, &[])
    }

    /// The explicit inherited-handle list and, when given, process creation
    /// mitigation policy and jobs to which the child belongs at creation.
    fn with_app_policy(
        handles: &'a [RawHandle],
        mitigations: Option<&'a u64>,
        jobs: &'a [RawHandle],
    ) -> io::Result<Self> {
        let count = 1 + u32::from(mitigations.is_some()) + u32::from(!jobs.is_empty());
        let mut bytes = 0;
        // SAFETY: A null list is the documented size query.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        // SAFETY: The buffer is pointer-aligned and at least the requested size.
        if unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), count, 0, &mut bytes)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut list = Self {
            storage,
            _handles: handles,
            _mitigations: mitigations,
            _jobs: jobs,
        };
        if !jobs.is_empty() {
            // SAFETY: The initialized list has room for this attribute and the
            // job handles stay live until the list is deleted.
            if unsafe {
                UpdateProcThreadAttribute(
                    list.as_mut_ptr(),
                    0,
                    PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                    jobs.as_ptr().cast(),
                    size_of_val(jobs),
                    null_mut(),
                    null(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        if let Some(policy) = mitigations {
            // SAFETY: The list is initialized with room for this attribute,
            // and the policy value lives as long as the list.
            if unsafe {
                UpdateProcThreadAttribute(
                    list.as_mut_ptr(),
                    0,
                    PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY as usize,
                    std::ptr::from_ref(policy).cast(),
                    size_of::<u64>(),
                    null_mut(),
                    null(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: The list is initialized and the handle slice stays
        // live through CreateProcessW and until the attribute list is deleted.
        if unsafe {
            UpdateProcThreadAttribute(
                list.as_mut_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(list)
    }

    fn as_mut_ptr(&mut self) -> *mut std::ffi::c_void {
        self.storage.as_mut_ptr().cast()
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: Only a successfully initialized list is wrapped in Attributes.
        unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
    }
}

#[cfg(test)]
#[path = "windows_spawn_tests.rs"]
mod tests;
