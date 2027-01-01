//! Start a program that belongs to nobody: it goes on when the program that
//! started it ends, together with that program's whole session or job.

use std::{ffi::OsString, io, path::Path};

/// Start `program` with null standard streams and none of this process's other
/// descriptors or handles, so nobody waits on a pipe that it holds open.
///
/// - Unix: it leads a session of its own.
/// - macOS: it also answers for itself when the system asks about privacy, and
///   not under the app that this process belongs to.
/// - Windows: it leaves this process's job. When the job forbids that, it stays
///   in it, and ends with it if the job is ended.
///
/// It doesn't leave this process's control group on Linux; see
/// `user_scope::enter`.
pub fn spawn_detached(program: &Path, args: &[OsString]) -> io::Result<u32> {
    if !program.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a detached program needs an absolute path",
        ));
    }
    platform::spawn(program, args)
}

/// Start with only the supplied environment. On Windows, refuse rather than
/// fall back to staying in the caller's job. On Linux, a session still shares
/// the caller's cgroup; a service must arrange scope placement before exec.
#[cfg(any(target_os = "macos", windows))]
pub fn spawn_detached_with_env(
    program: &Path,
    args: &[OsString],
    environment: Vec<(OsString, OsString)>,
) -> io::Result<u32> {
    if !program.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a detached program needs an absolute path",
        ));
    }
    platform::spawn_with_env(program, args, environment, true)
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use std::{
        ffi::OsString,
        io,
        os::unix::process::CommandExt as _,
        path::Path,
        process::{Command, Stdio},
    };

    #[allow(unsafe_code)]
    pub(super) fn spawn(program: &Path, args: &[OsString]) -> io::Result<u32> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: getrlimit writes only the given, initialized structure.
        let limit = unsafe {
            let mut limit: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) < 0 {
                return Err(io::Error::last_os_error());
            }
            limit.rlim_cur.min(1 << 20) as libc::c_int
        };
        // SAFETY: between fork and exec this calls only setsid, close_range and
        // fcntl, which are async-signal-safe and touch no memory of the parent.
        // Descriptors are marked and not closed, because the standard library
        // reports a failed exec through one of its own.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                if libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_uint,
                    libc::c_uint::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) == 0
                {
                    return Ok(());
                }
                for fd in 3..limit {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags >= 0 {
                        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
                Ok(())
            });
        }
        Ok(crate::child_spawn::spawn(&mut command)?.id())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::{
        ffi::{CString, OsString},
        io,
        os::unix::ffi::{OsStrExt as _, OsStringExt as _},
        path::Path,
        ptr,
    };

    /// `spawn.h`: the child leads a new session.
    const POSIX_SPAWN_SETSID: libc::c_int = 0x0400;

    pub(super) fn spawn(program: &Path, args: &[OsString]) -> io::Result<u32> {
        spawn_with_env(program, args, std::env::vars_os(), false)
    }

    #[allow(unsafe_code)]
    pub(super) fn spawn_with_env(
        program: &Path,
        args: &[OsString],
        environment: impl IntoIterator<Item = (OsString, OsString)>,
        _strict: bool,
    ) -> io::Result<u32> {
        let disclaim = crate::privacy_identity::disclaim_function()?;
        let program = CString::new(program.as_os_str().as_bytes())?;
        let args = args
            .iter()
            .map(|arg| CString::new(arg.as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;
        let environment = environment
            .into_iter()
            .map(|(mut key, value)| {
                key.push("=");
                key.push(value);
                CString::new(key.into_vec())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let pointers = |strings: &mut dyn Iterator<Item = &CString>| {
            strings
                .map(|string| string.as_ptr().cast_mut())
                .chain([ptr::null_mut()])
                .collect::<Vec<_>>()
        };
        let argv = pointers(&mut std::iter::once(&program).chain(&args));
        let envp = pointers(&mut environment.iter());
        let check = |result: libc::c_int| match result {
            0 => Ok(()),
            error => Err(io::Error::from_raw_os_error(error)),
        };
        // SAFETY: both spawn objects are initialized before use and destroyed on
        // every path after that. All strings and the terminated pointer arrays
        // live through the call, and `disclaim` has the ABI its lookup states.
        unsafe {
            let mut attributes: libc::posix_spawnattr_t = ptr::null_mut();
            check(libc::posix_spawnattr_init(&mut attributes))?;
            let mut actions: libc::posix_spawn_file_actions_t = ptr::null_mut();
            let started = check(libc::posix_spawn_file_actions_init(&mut actions)).and_then(|()| {
                let mut run = || {
                    for (fd, mode) in [
                        (0, libc::O_RDONLY),
                        (1, libc::O_WRONLY),
                        (2, libc::O_WRONLY),
                    ] {
                        check(libc::posix_spawn_file_actions_addopen(
                            &mut actions,
                            fd,
                            c"/dev/null".as_ptr(),
                            mode,
                            0,
                        ))?;
                    }
                    let flags = POSIX_SPAWN_SETSID | libc::POSIX_SPAWN_CLOEXEC_DEFAULT;
                    check(libc::posix_spawnattr_setflags(
                        &mut attributes,
                        flags as libc::c_short,
                    ))?;
                    check(disclaim(&mut attributes, 1))?;
                    let mut pid = 0;
                    check(libc::posix_spawn(
                        &mut pid,
                        program.as_ptr(),
                        &actions,
                        &attributes,
                        argv.as_ptr(),
                        envp.as_ptr(),
                    ))?;
                    Ok(pid as u32)
                };
                let started = run();
                libc::posix_spawn_file_actions_destroy(&mut actions);
                started
            });
            libc::posix_spawnattr_destroy(&mut attributes);
            started
        }
    }
}

#[cfg(windows)]
mod platform {
    use crate::windows_spawn::{spawn_app, Environment};
    use std::{ffi::OsString, io, path::Path};
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP,
    };

    pub(super) fn spawn(program: &Path, args: &[OsString]) -> io::Result<u32> {
        spawn_with_env(program, args, std::env::vars_os(), false)
    }

    pub(super) fn spawn_with_env(
        program: &Path,
        args: &[OsString],
        environment: impl IntoIterator<Item = (OsString, OsString)>,
        strict: bool,
    ) -> io::Result<u32> {
        let environment = Environment::from_entries(environment, [])?;
        let folder = program
            .parent()
            .ok_or_else(|| io::Error::other("the program has no folder"))?;
        // This passes only a null device as the standard streams.
        let start = |flags| {
            spawn_app(
                program,
                args.iter().map(OsString::as_os_str),
                &environment,
                folder,
                flags | CREATE_NEW_PROCESS_GROUP,
            )
        };
        // Windows answers "Access is denied" when the job lets nobody leave. A
        // program that this account can't start fails the second time, too.
        let mut child = match start(CREATE_BREAKAWAY_FROM_JOB) {
            Err(error) if !strict && error.kind() == io::ErrorKind::PermissionDenied => start(0),
            result => result,
        }?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("the started program has no id"))?;
        child.resume()?;
        child.disarm_kill_on_drop();
        Ok(pid)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        os::fd::FromRawFd as _,
        time::{Duration, Instant},
    };

    /// A pipe that every ordinary child would inherit ends when this process
    /// closes it, although the detached program still runs.
    #[test]
    #[allow(unsafe_code)]
    fn a_detached_program_holds_no_pipe_and_has_its_own_session() {
        // Children of other tests would inherit the pipe, so it exists only in
        // a process of its own.
        const CHILD: &str = "SUBC_OS_TEST_DETACHED_PIPE";
        if std::env::var_os(CHILD).is_none() {
            let name = "detached::tests::a_detached_program_holds_no_pipe_and_has_its_own_session";
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && text.contains("1 passed"),
                "{text}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let mut ends = [0; 2];
        // SAFETY: pipe writes two descriptors, which this test then owns.
        let (reader, writer) = unsafe {
            assert_eq!(libc::pipe(ends.as_mut_ptr()), 0);
            (
                std::fs::File::from_raw_fd(ends[0]),
                std::fs::File::from_raw_fd(ends[1]),
            )
        };
        #[cfg(not(target_os = "macos"))]
        let pid = spawn_detached(Path::new("/bin/sleep"), &["600".into()]).unwrap();
        // The service starts an update with an explicit environment. Verify
        // that this variant still creates a session outside its process group.
        #[cfg(target_os = "macos")]
        let pid =
            spawn_detached_with_env(Path::new("/bin/sleep"), &["600".into()], Vec::new()).unwrap();
        // SAFETY: getsid only reads the session of the child.
        assert_eq!(unsafe { libc::getsid(pid as i32) }, pid as i32);
        drop(writer);
        let deadline = Instant::now() + Duration::from_secs(20);
        let ended = loop {
            let mut poll = libc::pollfd {
                fd: ends[0],
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one initialized pollfd for the duration of the call.
            if unsafe { libc::poll(&mut poll, 1, 100) } == 1 {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
        };
        // SAFETY: the pid is this test's own child, not collected yet.
        unsafe {
            assert_eq!(libc::kill(pid as i32, libc::SIGKILL), 0);
            libc::waitpid(pid as i32, std::ptr::null_mut(), 0);
        }
        drop(reader);
        assert!(ended, "the detached program holds the pipe");
        assert!(spawn_detached(Path::new("sleep"), &[]).is_err());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use windows_sys::Win32::System::{
        JobObjects::{AssignProcessToJobObject, CreateJobObjectW},
        Threading::GetCurrentProcess,
    };

    /// GitHub's runners, and the shells that agents run commands in, keep their
    /// programs in such a job.
    #[test]
    #[allow(unsafe_code)]
    fn a_detached_program_starts_also_from_a_job_that_nobody_may_leave() {
        // A process never leaves a job again, so this happens in one of its own.
        const CHILD: &str = "SUBC_OS_TEST_DETACHED_JOB";
        if std::env::var_os(CHILD).is_none() {
            let name =
                "detached::windows_tests::a_detached_program_starts_also_from_a_job_that_nobody_may_leave";
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && text.contains("1 passed"),
                "{text}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // SAFETY: an unnamed job with default limits, which forbid leaving it.
        // Its handle stays open until this process ends.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            assert!(!job.is_null());
            assert_ne!(AssignProcessToJobObject(job, GetCurrentProcess()), 0);
        }
        let system = std::env::var_os("SystemRoot").unwrap();
        let program = Path::new(&system).join("System32").join("cmd.exe");
        assert_ne!(
            spawn_detached(&program, &["/c".into(), "exit".into()]).unwrap(),
            0
        );
        let missing = Path::new(&system).join("no-such-program.exe");
        assert!(spawn_detached(&missing, &[]).is_err());
    }
}
