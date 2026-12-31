//! One fork boundary for daemon and OS helpers. On macOS, spawning holds the
//! lock exclusively: standard-library stdio pipes use `pipe()` followed by
//! setting `FD_CLOEXEC`, and a sibling could inherit an end in between. On
//! Linux, stdio pipes use `pipe2(O_CLOEXEC)`, so spawning can share the lock.
//! On macOS, the last pre-exec callback also drops unnamed inheritable
//! descriptors, including ones created without using this lock.
//! Unix descriptor creation and daemon image replacement take it exclusively.
//! A guard never survives into an await or a wait on a running process.

#[cfg(unix)]
use std::sync::RwLockWriteGuard;
use std::{io, process, sync::RwLock};

static FORK_LOCK: RwLock<()> = RwLock::new(());

/// A Linux exec path tied to an open file, not to the name it was opened by.
/// Retain this value until spawn returns. The command must set its original
/// argv[0]; the descriptor closes on exec and is unsuitable for scripts.
#[cfg(target_os = "linux")]
pub struct DescriptorExecutable {
    file: std::fs::File,
    path: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
impl DescriptorExecutable {
    pub fn new(file: &std::fs::File) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        // Keep clear of the daemon's fixed pre-exec descriptor slots 3–6.
        let file = std::fs::File::from(rustix::io::fcntl_dupfd_cloexec(file, 7)?);
        let path = format!("/proc/self/fd/{}", file.as_raw_fd()).into();
        Ok(Self { file, path })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn file(&self) -> &std::fs::File {
        &self.file
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn linux_descriptor_executable_uses_retained_inode_and_preserves_argv_zero() {
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, process::CommandExt},
    };

    let root = cortexkit_test_support::ScratchDir::new("descriptor-exec");
    let path = root.join("program");
    fs::copy("/bin/sh", &path).unwrap();
    let exec = DescriptorExecutable::new(&fs::File::open(&path).unwrap()).unwrap();
    fs::rename(&path, root.join("original")).unwrap();
    fs::write(&path, b"#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let output = process::Command::new(exec.path())
        .arg0("original-argv-zero")
        .args(["-c", "printf %s \"$0\""])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"original-argv-zero");
}

/// Keep other helper spawns from inheriting the protected spawn's temporary
/// inheritable stdio handles.
#[cfg(windows)]
pub(super) fn windows_inheritance_lock() -> std::sync::RwLockWriteGuard<'static, ()> {
    FORK_LOCK.write().unwrap_or_else(|error| error.into_inner())
}

/// Exclude child creation while changing which descriptors a fork can inherit.
/// Keep the guard on one thread, and restore the descriptor flags before dropping it.
#[cfg(unix)]
pub fn creation_lock() -> RwLockWriteGuard<'static, ()> {
    FORK_LOCK.write().unwrap_or_else(|error| error.into_inner())
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod isolated;
#[cfg(target_os = "macos")]
pub use isolated::{spawn_piped_isolated, IsolatedChild, IsolatedSpawnError};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use image::{
    exec_with_descriptors, monotonic_ns, ExecImage, ExecImageError, ExecTarget,
    InheritedDescriptors,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(unsafe_code)]
mod image {
    use super::creation_lock;
    #[cfg(target_os = "linux")]
    use std::os::fd::{AsRawFd, BorrowedFd};
    use std::{
        collections::{BTreeMap, BTreeSet},
        ffi::{c_char, CStr, CString, OsString},
        fs,
        io::{self, PipeWriter},
        os::fd::{FromRawFd, OwnedFd, RawFd},
        path::Path,
        ptr,
        sync::OnceLock,
    };

    /// Owns the strings and the null-terminated tables passed to execve.
    pub struct ExecImage {
        _args: Vec<CString>,
        _environment: Vec<CString>,
        argv: Vec<*const c_char>,
        envp: Vec<*const c_char>,
    }

    // SAFETY: All pointers address immutable, privately owned CString heaps.
    // Moving the owner between threads neither moves nor mutates those buffers.
    unsafe impl Send for ExecImage {}

    impl ExecImage {
        pub fn new(args: Vec<CString>, environment: Vec<CString>) -> Self {
            let pointers = |strings: &[CString]| {
                strings
                    .iter()
                    .map(|s| s.as_ptr())
                    .chain([ptr::null()])
                    .collect()
            };
            Self {
                argv: pointers(&args),
                envp: pointers(&environment),
                _args: args,
                _environment: environment,
            }
        }
    }

    #[derive(Debug)]
    pub enum ExecImageError {
        DescriptorFlags(io::Error),
        Recheck(io::Error),
        Exec(io::Error),
    }

    pub enum ExecTarget<'a> {
        Path(&'a CStr),
        #[cfg(target_os = "linux")]
        Descriptor(BorrowedFd<'a>),
    }

    #[derive(Default)]
    struct Changed(Vec<(RawFd, libc::c_int)>);

    impl Drop for Changed {
        fn drop(&mut self) {
            for &(fd, flags) in self.0.iter().rev() {
                // SAFETY: fcntl reads no user memory. It only changes flags on fd.
                unsafe { libc::fcntl(fd, libc::F_SETFD, flags) };
            }
        }
    }

    /// Replace this process, passing exactly the given descriptors above stdio.
    /// The caller keeps the passed descriptors open; all other descriptors opened
    /// concurrently by the process must use CLOEXEC. If exec returns, the flags
    /// are restored while forks are still excluded.
    pub fn exec_with_descriptors(
        target: ExecTarget<'_>,
        image: &ExecImage,
        fds: &BTreeSet<RawFd>,
        key_writer: PipeWriter,
        recheck: impl FnOnce() -> io::Result<()>,
    ) -> ExecImageError {
        let _fork = creation_lock();
        let mut changed = Changed::default();
        if let Err(error) = configure(fds, &mut changed) {
            return ExecImageError::DescriptorFlags(error);
        }
        drop(key_writer);
        if let Err(error) = recheck() {
            return ExecImageError::Recheck(error);
        }
        // SAFETY: The path and pointer tables are null-terminated and live.
        // The descriptor variant borrows the file for the entire syscall.
        unsafe {
            match target {
                ExecTarget::Path(path) => {
                    libc::execve(path.as_ptr(), image.argv.as_ptr(), image.envp.as_ptr());
                }
                #[cfg(target_os = "linux")]
                ExecTarget::Descriptor(fd) => {
                    libc::syscall(
                        libc::SYS_execveat,
                        fd.as_raw_fd(),
                        c"".as_ptr(),
                        image.argv.as_ptr(),
                        image.envp.as_ptr(),
                        libc::AT_EMPTY_PATH,
                    );
                }
            }
        }
        ExecImageError::Exec(io::Error::last_os_error())
    }

    fn descriptor_dir() -> &'static str {
        if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        }
    }

    /// A snapshot of descriptor numbers left open by an image replacement.
    /// A number in the snapshot is not owned until explicitly claimed.
    pub struct InheritedDescriptors {
        open: BTreeSet<RawFd>,
        key: RawFd,
    }

    impl InheritedDescriptors {
        /// Snapshot descriptors on the daemon's argv-gated resume path.
        ///
        /// # Safety
        /// Call first in `main`, after parsing the actual resume argv but
        /// before creating any descriptor or starting any thread. Until the
        /// snapshot is consumed, no other code may take ownership of, close,
        /// or replace a descriptor recorded in it.
        pub unsafe fn capture_daemon_resume(path: &Path, key_fd: RawFd) -> io::Result<Self> {
            static CLAIMED: OnceLock<()> = OnceLock::new();
            let args = std::env::args_os().skip(1).collect::<Vec<_>>();
            reserve_daemon_resume(&CLAIMED, &args, path, key_fd)?;
            Ok(Self {
                open: inherited_at_startup()?,
                key: key_fd,
            })
        }

        /// Take only the key named on the resume command line.
        pub fn take_key(&mut self, fd: RawFd) -> io::Result<OwnedFd> {
            if fd != self.key || !self.open.remove(&fd) {
                return Err(io::Error::other(
                    "handover key descriptor was not inherited",
                ));
            }
            // SAFETY: the startup preconditions and removal give this handle
            // exclusive ownership of the still-open key fd.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }

        /// Claim the descriptors named by the authenticated handover. Other
        /// descriptors are left untouched, including when validation fails.
        pub fn into_named(
            self,
            expected: &BTreeSet<RawFd>,
        ) -> io::Result<BTreeMap<RawFd, OwnedFd>> {
            if !expected.is_subset(&self.open) {
                return Err(io::Error::other(
                    "handover names a descriptor that was not inherited",
                ));
            }
            Ok(expected
                .iter()
                .map(|&fd| {
                    // SAFETY: consumption of the one-shot snapshot and its startup
                    // preconditions make each explicitly requested fd uniquely owned.
                    (fd, unsafe { OwnedFd::from_raw_fd(fd) })
                })
                .collect())
        }
    }

    fn inherited_at_startup() -> io::Result<BTreeSet<RawFd>> {
        let mut candidates = BTreeSet::new();
        for entry in fs::read_dir(descriptor_dir())? {
            if let Ok(fd) = entry?.file_name().to_string_lossy().parse::<RawFd>() {
                if fd > 2 {
                    candidates.insert(fd);
                }
            }
        }
        let mut inherited = BTreeSet::new();
        // The directory is closed before checking flags, so its own fd
        // can never be mistaken for an inherited one.
        for fd in candidates {
            // SAFETY: F_GETFD queries the fd table, not user memory.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags == -1 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EBADF) {
                    return Err(error);
                }
            } else if flags & libc::FD_CLOEXEC == 0 {
                inherited.insert(fd);
            }
        }
        Ok(inherited)
    }

    fn reserve_daemon_resume(
        claimed: &OnceLock<()>,
        args: &[OsString],
        path: &Path,
        key_fd: RawFd,
    ) -> io::Result<()> {
        let named_path = args
            .windows(2)
            .any(|pair| pair[0] == "--resume-handover" && pair[1] == path.as_os_str());
        let named_key = key_fd > 2
            && args.windows(2).any(|pair| {
                pair[0] == "--handover-key-fd"
                    && pair[1].to_str().and_then(|s| s.parse().ok()) == Some(key_fd)
            });
        if !named_path || !named_key {
            return Err(io::Error::other(
                "descriptor capture requires daemon resume arguments",
            ));
        }
        claimed
            .set(())
            .map_err(|()| io::Error::other("daemon resume descriptors already captured"))
    }

    #[cfg(test)]
    #[test]
    fn inherited_pass_set_rejects_closed_descriptors() {
        use std::os::fd::AsRawFd;

        let (first, second) = io::pipe().unwrap();
        let missing = second.as_raw_fd();
        drop(second);
        let mut snapshot = InheritedDescriptors {
            open: BTreeSet::from([first.as_raw_fd()]),
            key: missing,
        };
        assert!(snapshot.take_key(missing).is_err());
        assert!(snapshot.into_named(&BTreeSet::from([missing])).is_err());
    }

    #[cfg(test)]
    #[test]
    fn unnamed_inherited_descriptor_stays_open_and_unchanged() {
        use std::os::fd::{AsRawFd, IntoRawFd};

        let (first, unlisted) = io::pipe().unwrap();
        let wanted = first.into_raw_fd();
        let raw = unlisted.as_raw_fd();
        // SAFETY: F_GETFD observes the descriptor still owned by unlisted.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert_ne!(flags, -1);
        let snapshot = InheritedDescriptors {
            open: BTreeSet::from([wanted, raw]),
            key: -1,
        };
        let claimed = snapshot.into_named(&BTreeSet::from([wanted])).unwrap();
        assert_eq!(claimed.len(), 1);
        drop(claimed);
        // SAFETY: query the untouched descriptor without reading user memory.
        assert_eq!(unsafe { libc::fcntl(raw, libc::F_GETFD) }, flags);
    }

    #[cfg(test)]
    #[test]
    fn inherited_descriptor_capture_requires_resume_args_and_refuses_a_second_call() {
        let path = Path::new("/daemon/run/daemon-upgrade.handover");
        let claimed = OnceLock::new();
        assert!(reserve_daemon_resume(&claimed, &[], path, 3).is_err());
        let args = [
            "--resume-handover",
            path.to_str().unwrap(),
            "--handover-key-fd",
            "3",
        ]
        .map(OsString::from);
        assert!(reserve_daemon_resume(&claimed, &args, path, 4).is_err());
        reserve_daemon_resume(&claimed, &args, path, 3).unwrap();
        assert!(reserve_daemon_resume(&claimed, &args, path, 3)
            .unwrap_err()
            .to_string()
            .contains("already captured"));
    }

    fn configure(pass: &BTreeSet<RawFd>, changed: &mut Changed) -> io::Result<()> {
        let mut seen = BTreeSet::new();
        if pass.iter().any(|&fd| fd <= 2) {
            return Err(io::Error::other("handover descriptor aliases stdio"));
        }
        for entry in fs::read_dir(descriptor_dir())? {
            let entry = entry?;
            let Ok(fd) = entry.file_name().to_string_lossy().parse::<RawFd>() else {
                continue;
            };
            if fd <= 2 {
                continue;
            }
            // SAFETY: These fcntl operations access only kernel descriptor flags.
            let old = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if old == -1 {
                let error = io::Error::last_os_error();
                if !pass.contains(&fd) && error.raw_os_error() == Some(libc::EBADF) {
                    continue;
                }
                return Err(error);
            }
            let new = if pass.contains(&fd) {
                seen.insert(fd);
                old & !libc::FD_CLOEXEC
            } else {
                old | libc::FD_CLOEXEC
            };
            if old != new {
                // SAFETY: F_SETFD takes the integer flag word, not a pointer.
                if unsafe { libc::fcntl(fd, libc::F_SETFD, new) } == -1 {
                    return Err(io::Error::last_os_error());
                }
                changed.0.push((fd, old));
            }
        }
        if &seen != pass {
            return Err(io::Error::other("handover descriptor is not open"));
        }
        Ok(())
    }

    pub fn monotonic_ns() -> io::Result<u64> {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime writes a timespec into a live, writable object.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((time.tv_sec as u64).saturating_mul(1_000_000_000) + time.tv_nsec as u64)
    }
}

fn with_spawn_lock<T>(spawn: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "macos")]
    let _guard = creation_lock();
    #[cfg(not(target_os = "macos"))]
    let _guard = FORK_LOCK.read().unwrap_or_else(|error| error.into_inner());
    spawn()
}

pub fn spawn(command: &mut process::Command) -> io::Result<process::Child> {
    #[cfg(target_os = "macos")]
    return spawn_keeping(command, &[]);
    #[cfg(not(target_os = "macos"))]
    with_spawn_lock(|| command.spawn())
}

/// Spawn on macOS, allowing only these descriptors in addition to stdio.
/// The caller's pre-exec callbacks must place the slots and make them
/// inheritable. A missing slot is a spawn error.
#[cfg(target_os = "macos")]
pub fn spawn_keeping(
    command: &mut process::Command,
    keep: &[std::os::fd::RawFd],
) -> io::Result<process::Child> {
    with_spawn_lock(|| {
        let mut sweep = macos::Sweep::prepare(keep)?;
        let _active = sweep.install(command);
        command.spawn()
    })
}

/// Capture both output streams with null stdin. For custom stdio, call
/// [`spawn`] and then `Child::wait_with_output` instead.
pub fn output(command: &mut process::Command) -> io::Result<process::Output> {
    command
        .stdin(process::Stdio::null())
        .stdout(process::Stdio::piped())
        .stderr(process::Stdio::piped());
    spawn(command)?.wait_with_output()
}

pub fn status(command: &mut process::Command) -> io::Result<process::ExitStatus> {
    spawn(command)?.wait()
}

#[cfg(feature = "tokio")]
pub fn tokio_spawn(command: &mut tokio::process::Command) -> io::Result<tokio::process::Child> {
    #[cfg(target_os = "macos")]
    return tokio_spawn_keeping(command, &[]);
    #[cfg(not(target_os = "macos"))]
    with_spawn_lock(|| command.spawn())
}

/// Tokio equivalent of [`spawn_keeping`].
#[cfg(all(feature = "tokio", target_os = "macos"))]
pub fn tokio_spawn_keeping(
    command: &mut tokio::process::Command,
    keep: &[std::os::fd::RawFd],
) -> io::Result<tokio::process::Child> {
    with_spawn_lock(|| {
        let mut sweep = macos::Sweep::prepare(keep)?;
        let _active = sweep.install(command.as_std_mut());
        command.spawn()
    })
}

/// Spawn a child that gets `passed` beside its standard streams, under the same
/// numbers. They become inheritable only in the forked child, so no other child of
/// this process can receive them, however it is started.
#[cfg(all(unix, feature = "tokio"))]
#[allow(unsafe_code)]
pub fn tokio_spawn_passing(
    command: &mut tokio::process::Command,
    passed: &[std::os::fd::BorrowedFd<'_>],
) -> io::Result<tokio::process::Child> {
    use std::os::fd::AsRawFd;
    let passed: Vec<_> = passed.iter().map(AsRawFd::as_raw_fd).collect();
    let numbers = passed.clone();
    // SAFETY: fcntl is async-signal-safe and takes no pointer here, and the closure
    // allocates nothing. The borrows keep the numbers open until the spawn returns.
    // In a later spawn of the same command a closed number is an error.
    unsafe {
        command.pre_exec(move || {
            for &fd in &numbers {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    #[cfg(target_os = "macos")]
    return tokio_spawn_keeping(command, &passed);
    #[cfg(not(target_os = "macos"))]
    {
        drop(passed);
        with_spawn_lock(|| command.spawn())
    }
}

#[cfg(feature = "tokio")]
/// Capture both output streams with null stdin. Custom stdio callers use
/// [`tokio_spawn`] followed by `Child::wait_with_output`.
pub async fn tokio_output(command: &mut tokio::process::Command) -> io::Result<process::Output> {
    command
        .stdin(process::Stdio::null())
        .stdout(process::Stdio::piped())
        .stderr(process::Stdio::piped());
    tokio_spawn(command)?.wait_with_output().await
}

#[cfg(feature = "tokio")]
pub async fn tokio_status(
    command: &mut tokio::process::Command,
) -> io::Result<process::ExitStatus> {
    tokio_spawn(command)?.wait().await
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos {
    use std::{
        io,
        marker::PhantomData,
        os::{fd::RawFd, unix::process::CommandExt},
        process::Command,
        ptr,
        sync::{
            atomic::{AtomicPtr, Ordering},
            Arc,
        },
    };

    pub(super) struct Sweep {
        keep: Vec<RawFd>,
        listed: Vec<libc::proc_fdinfo>,
        limit: RawFd,
    }

    impl Sweep {
        pub(super) fn prepare(keep: &[RawFd]) -> io::Result<Self> {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: getrlimit writes into a live rlimit. A null buffer and
            // zero size ask PROC_PIDLISTFDS for the required size in bytes.
            let bytes = unsafe {
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == -1 {
                    return Err(io::Error::last_os_error());
                }
                libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0)
            };
            let entries = (bytes.max(0) as usize).div_ceil(size_of::<libc::proc_fdinfo>());
            // Allow room for stdio, std's exec-error pipe, and other threads
            // opening descriptors between the count and fork.
            let capacity = (entries + 32).min(i32::MAX as usize / size_of::<libc::proc_fdinfo>());
            Ok(Self {
                keep: keep.to_vec(),
                listed: vec![
                    libc::proc_fdinfo {
                        proc_fd: 0,
                        proc_fdtype: 0
                    };
                    capacity
                ],
                limit: limit.rlim_cur.try_into().unwrap_or(RawFd::MAX),
            })
        }

        pub(super) fn install(&mut self, command: &mut Command) -> ActiveSweep<'_> {
            let active = Arc::new(AtomicPtr::new(ptr::from_mut(self)));
            let callback = Arc::clone(&active);
            // SAFETY: the guard keeps the sweep borrowed during spawn and
            // clears the pointer on return, including unwinding. The command
            // is exclusively borrowed during spawn, and only the forked child
            // dereferences the pointer in its own address space. The callback
            // makes no allocations and acquires no locks.
            unsafe {
                command.pre_exec(move || match callback.load(Ordering::Acquire).as_mut() {
                    Some(sweep) => sweep.run(),
                    None => Ok(()),
                });
            }
            ActiveSweep {
                active,
                _sweep: PhantomData,
            }
        }

        fn run(&mut self) -> io::Result<()> {
            for &fd in &self.keep {
                if descriptor_flags(fd)? & libc::FD_CLOEXEC != 0 {
                    return Err(io::Error::from_raw_os_error(libc::EBADF));
                }
            }
            let size = size_of_val(self.listed.as_slice()) as i32;
            // SAFETY: proc_pidinfo writes at most size bytes into aligned,
            // initialized integer fields; the return count determines the slice.
            let bytes = unsafe {
                libc::proc_pidinfo(
                    libc::getpid(),
                    libc::PROC_PIDLISTFDS,
                    0,
                    self.listed.as_mut_ptr().cast(),
                    size,
                )
            };
            let entry = libc::PROC_PIDLISTFD_SIZE;
            if bytes > 0 && bytes < size && bytes % entry == 0 {
                for descriptor in &self.listed[..(bytes / entry) as usize] {
                    self.close_unlisted(descriptor.proc_fd)?;
                }
            } else {
                // A full list may have been truncated. An unavailable or
                // malformed list also cannot establish the descriptor set.
                for fd in 3..self.limit {
                    self.close_unlisted(fd)?;
                }
            }
            Ok(())
        }

        fn close_unlisted(&self, fd: RawFd) -> io::Result<()> {
            if fd < 3 || self.keep.contains(&fd) {
                return Ok(());
            }
            loop {
                match descriptor_flags(fd) {
                    // Exec closes these itself. In particular, std needs its
                    // private CLOEXEC pipe to report any exec error to the parent.
                    Ok(flags) if flags & libc::FD_CLOEXEC != 0 => return Ok(()),
                    Ok(_) => (),
                    Err(error) if error.raw_os_error() == Some(libc::EBADF) => return Ok(()),
                    Err(error) => return Err(error),
                }
                // SAFETY: the forked child owns this unnamed descriptor. No
                // other child thread can close it or reuse the number.
                if unsafe { libc::close(fd) } == 0 {
                    return Ok(());
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EINTR) {
                    return Err(error);
                }
            }
        }
    }

    pub(super) struct ActiveSweep<'a> {
        active: Arc<AtomicPtr<Sweep>>,
        _sweep: PhantomData<&'a mut Sweep>,
    }

    impl Drop for ActiveSweep<'_> {
        fn drop(&mut self) {
            // Command retains pre-exec callbacks across spawns. Only the
            // callback for the current spawn should run a sweep.
            self.active.store(ptr::null_mut(), Ordering::Release);
        }
    }

    fn descriptor_flags(fd: RawFd) -> io::Result<i32> {
        loop {
            // SAFETY: F_GETFD queries flags and takes no pointer argument.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags >= 0 {
                return Ok(flags);
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                return Err(error);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn spawns_exclude_sibling_readers_only_on_macos() {
        use std::{io::Read, io::Write, os::fd::AsRawFd};

        const ISOLATED: &str = "SUBC_TEST_ISOLATED_SPAWN_LOCK";
        if std::env::var_os(ISOLATED).is_none() {
            // An unrelated test waiting for the write lock could prevent a
            // probe from taking a read lock even when spawn only shares it.
            let result = output(
                process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "child_spawn::tests::spawns_exclude_sibling_readers_only_on_macos",
                    ])
                    .env(ISOLATED, "1"),
            )
            .unwrap();
            assert!(
                result.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
            return;
        }

        let mut command = process::Command::new("/bin/sh");
        command.args(["-c", "printf ready"]);
        let (observed, _writer) = io::pipe().unwrap();
        let (mut ready, mut release) =
            crate::fork_exec_test::pause_before_exec(&mut command, observed.as_raw_fd()).unwrap();
        let thread = std::thread::spawn(move || output(&mut command).unwrap());

        // The forked child tells us when the wrapper is still inside spawn.
        // Probe the read lock a shared sibling would take, without a timeout.
        ready.read_exact(&mut [0; 8]).unwrap();
        let sibling_can_share = FORK_LOCK.try_read().is_ok();
        release.write_all(&[1]).unwrap();
        let result = thread.join().unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, b"ready");
        assert_eq!(sibling_can_share, cfg!(target_os = "linux"));
    }

    #[test]
    fn socket_creation_excludes_child_forks() {
        let guard = creation_lock();
        let (started, ready) = std::sync::mpsc::channel();
        let (finished, result) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            started.send(()).unwrap();
            let child = spawn(process::Command::new("/bin/sh").args(["-c", "exit 0"])).unwrap();
            finished.send(child).unwrap();
        });
        ready.recv().unwrap();
        assert!(
            result
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "spawn bypassed exclusive socket creation"
        );
        drop(guard);
        assert!(result
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .wait()
            .unwrap()
            .success());
        thread.join().unwrap();
    }

    /// The passed pipe reaches the child and stays closed to others. On macOS one that
    /// other code left inheritable doesn't reach it.
    #[cfg(all(feature = "tokio", any(target_os = "linux", target_os = "macos")))]
    #[tokio::test]
    async fn a_child_gets_the_passed_descriptors_and_no_others() {
        use std::os::fd::{AsFd, AsRawFd};
        let (passed, _keep) = io::pipe().unwrap();
        let (stray, _open) = io::pipe().unwrap();
        #[cfg(target_os = "macos")]
        rustix::io::fcntl_setfd(&stray, rustix::io::FdFlags::empty()).unwrap();
        let has = |fd: i32| format!("if [ -e /dev/fd/{fd} ]; then echo yes; else echo no; fi");
        let script = [has(passed.as_raw_fd()), has(stray.as_raw_fd())].join("; ");
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args(["-c", &script])
            .stdout(process::Stdio::piped());
        let child = tokio_spawn_passing(&mut command, &[passed.as_fd()]).unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "yes\nno\n");
        let flags = rustix::io::fcntl_getfd(&passed).unwrap();
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[allow(unsafe_code)]
    fn failed_exec_restores_the_pass_descriptor_before_spawning() {
        use std::{collections::BTreeSet, ffi::CString, os::fd::AsRawFd};
        let (read, write) = io::pipe().unwrap();
        let fd = read.as_raw_fd();
        // SAFETY: F_GETFD only samples the live pipe descriptor's flags.
        let flags = || unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_eq!(flags(), libc::FD_CLOEXEC);
        let image = ExecImage::new(vec![CString::new("unavailable-fixture").unwrap()], vec![]);
        let result = exec_with_descriptors(
            ExecTarget::Path(c"/nonexistent/subc/fixture"),
            &image,
            &BTreeSet::from([fd]),
            write,
            || {
                assert_eq!(flags(), 0);
                Ok(())
            },
        );
        assert!(
            matches!(result, ExecImageError::Exec(error) if error.kind() == io::ErrorKind::NotFound)
        );
        assert_eq!(flags(), libc::FD_CLOEXEC);
        assert!(
            status(process::Command::new("/bin/sh").args(["-c", "exit 0"]))
                .unwrap()
                .success()
        );
    }
}

#[cfg(all(test, target_os = "macos"))]
#[allow(unsafe_code)]
pub(crate) mod macos_tests;
