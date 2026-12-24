//! Own the fork, release barrier and exec status of a Linux app child.

use std::{
    ffi::CString,
    fs::File,
    io,
    mem::MaybeUninit,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    ptr,
};

use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    io::Errno,
    process::{
        pidfd_open, pidfd_send_signal, waitid, Pid, PidfdFlags, Signal, WaitId, WaitIdOptions,
    },
};

const RELEASE: u8 = 1;

/// Whether this kernel has every call that starting and tracking an app needs:
/// `pidfd_open` (Linux 5.3), `waitid` on a pidfd (5.4) and `close_range` (5.9).
/// The calls are tried, because distributions add newer ones to older kernels.
#[allow(unsafe_code)]
pub fn kernel_can_launch() -> bool {
    let Ok(own) = pidfd_open(rustix::process::getpid(), PidfdFlags::empty()) else {
        return false;
    };
    // This process isn't its own child, and an older kernel doesn't get as far
    // as finding that out.
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG;
    let waits = matches!(
        waitid(WaitId::PidFd(own.as_fd()), options),
        Err(Errno::CHILD)
    );
    let last = libc::c_uint::MAX;
    // SAFETY: No descriptor can have the highest number, so this closes nothing.
    waits && unsafe { libc::syscall(libc::SYS_close_range, last, last, 0u32) } == 0
}

/// A forked child that must be killed and reaped unless exec succeeds.
pub struct PendingAppChild {
    release: Option<OwnedFd>,
    status: Option<OwnedFd>,
    child: Option<AppChild>,
}

/// An owned child and its pidfd. Drop reaps an exited child without signalling
/// a live one; the daemon can forget its launch table without stopping apps.
pub struct AppChild {
    pid: Pid,
    pidfd: OwnedFd,
    reaped: bool,
}

impl AppChild {
    pub fn pid(&self) -> u32 {
        self.pid.as_raw_nonzero().get() as u32
    }

    pub fn is_alive(&self) -> bool {
        let mut fds = [PollFd::new(&self.pidfd, PollFlags::IN)];
        loop {
            match poll(&mut fds, Some(&Timespec::default())) {
                Ok(0) => return true,
                Err(Errno::INTR) => continue,
                _ => return false,
            }
        }
    }
}

/// Tells how a child ended without reaping it, also after the child's owner moved.
pub struct EndWatch(OwnedFd);

/// How a process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Code(i32),
    Signal(i32),
    /// It ended, and somebody already took its status.
    Unknown,
}

impl PendingAppChild {
    pub fn end_watch(&self) -> io::Result<EndWatch> {
        let child = self.child.as_ref().expect("pending child");
        Ok(EndWatch(rustix::io::fcntl_dupfd_cloexec(&child.pidfd, 3)?))
    }
}

impl EndWatch {
    /// `None` while the child runs.
    pub fn ended(&self) -> Option<End> {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        loop {
            return match waitid(WaitId::PidFd(self.0.as_fd()), options) {
                Ok(None) => None,
                Err(Errno::INTR) => continue,
                Ok(Some(status)) => Some(
                    status
                        .exit_status()
                        .map(End::Code)
                        .or_else(|| status.terminating_signal().map(End::Signal))
                        .unwrap_or(End::Unknown),
                ),
                Err(_) => Some(End::Unknown),
            };
        }
    }
}

impl Drop for AppChild {
    fn drop(&mut self) {
        if !self.reaped {
            wait(self.pid, libc::WNOHANG);
        }
    }
}

impl PendingAppChild {
    /// Fork this process and wait in the child for a release byte before
    /// executing `image` by descriptor. The child never runs Rust destructors.
    /// The caller must exclusively own waits for this child (no wildcard reaper
    /// or disposition that auto-reaps SIGCHLD).
    #[allow(unsafe_code)]
    pub fn fork(image: BorrowedFd<'_>, argv: &[CString], envp: &[CString]) -> io::Result<Self> {
        let _fork = crate::child_spawn::creation_lock();
        let image = rustix::io::fcntl_dupfd_cloexec(image, 3)?;
        // Keep stdin, stdout and stderr detached from the daemon. The original
        // descriptors and every non-handoff descriptor are closed by the child.
        let null = File::options().read(true).write(true).open("/dev/null")?;
        let null = rustix::io::fcntl_dupfd_cloexec(null, 3)?;
        let (release_read, release_write) = pipe(libc::O_CLOEXEC)?;
        let (status_read, status_write) = pipe(libc::O_CLOEXEC | libc::O_NONBLOCK)?;
        let argv = pointers(argv);
        let envp = pointers(envp);
        let plan = ChildExec::new(
            [
                image.as_raw_fd(),
                release_read.as_raw_fd(),
                status_write.as_raw_fd(),
                null.as_raw_fd(),
            ],
            [release_write.as_raw_fd(), status_read.as_raw_fd()],
        )?;

        // Don't run an inherited application signal handler between fork and
        // resetting dispositions. The forking daemon thread restores its mask.
        let mask = SignalMask::block(&plan.full)?;
        require_waitable_children()?;
        // SAFETY: In the child we call only run(), which does not return and
        // uses only async-signal-safe operations and prefork data.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY: The plan, descriptor owners and string tables are intact
            // in the child's private copy of memory. No destructor will run.
            unsafe { plan.run(argv.as_ptr(), envp.as_ptr()) }
        }
        let fork_error = (pid < 0).then(io::Error::last_os_error);
        drop(release_read);
        drop(status_write);
        drop(mask);
        if let Some(error) = fork_error {
            return Err(error);
        }
        let pid = Pid::from_raw(pid).expect("fork returned a positive pid");
        // Only this code can wait on the child, so the kernel cannot reuse
        // its PID if it exits before pidfd_open. Never rediscover it later.
        let pidfd = match pidfd_open(pid, PidfdFlags::empty()) {
            Ok(pidfd) => pidfd,
            Err(error) => {
                drop(release_write);
                // Without a pidfd this is still our own unreaped child.
                let _ = rustix::process::kill_process(pid, Signal::KILL);
                wait(pid, 0);
                return Err(error.into());
            }
        };
        Ok(Self {
            release: Some(release_write),
            status: Some(status_read),
            child: Some(AppChild {
                pid,
                pidfd,
                reaped: false,
            }),
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("pending child").pid()
    }

    pub fn take_status_reader(&mut self) -> OwnedFd {
        self.status.take().expect("take status reader once")
    }

    pub fn release(&mut self) -> io::Result<()> {
        let writer = self.release.take().expect("release child once");
        write_release(&writer)
    }

    /// Read the close-on-exec pipe once it is ready. An outer error is a pipe
    /// read error (including WouldBlock); an inner error is the child's errno.
    pub fn read_exec_status(fd: &OwnedFd) -> io::Result<io::Result<()>> {
        let mut bytes = [0; size_of::<libc::c_int>()];
        loop {
            match rustix::io::read(fd, &mut bytes) {
                Ok(0) => return Ok(Ok(())),
                Ok(n) if n == bytes.len() => {
                    return Ok(Err(io::Error::from_raw_os_error(i32::from_ne_bytes(bytes))));
                }
                Ok(_) => return Err(io::Error::other("short app exec status")),
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Transfer the retained child after an empty exec status. Refuse when
    /// the child has already exited instead of publishing a dead entry.
    pub fn into_live(mut self) -> io::Result<AppChild> {
        if self.release.is_some() || !self.child.as_ref().expect("pending child").is_alive() {
            return Err(io::Error::other("app child exited before exec completed"));
        }
        Ok(self.child.take().expect("pending child"))
    }
}

impl Drop for PendingAppChild {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(mut child) = self.child.take() {
            let _ = pidfd_send_signal(&child.pidfd, Signal::KILL);
            wait(child.pid, 0);
            child.reaped = true;
        }
    }
}

fn pointers(strings: &[CString]) -> Vec<*const libc::c_char> {
    strings
        .iter()
        .map(|s| s.as_ptr())
        .chain([ptr::null()])
        .collect()
}

#[allow(unsafe_code)]
fn pipe(flags: libc::c_int) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 initializes two descriptors on success; each is owned here.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let [a, b] = fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    let above_stdio = |fd: OwnedFd| -> io::Result<OwnedFd> {
        if fd.as_raw_fd() < 3 {
            Ok(rustix::io::fcntl_dupfd_cloexec(fd, 3)?)
        } else {
            Ok(fd)
        }
    };
    Ok((above_stdio(a)?, above_stdio(b)?))
}

#[allow(unsafe_code)]
fn wait(pid: Pid, flags: libc::c_int) {
    // SAFETY: Only this owner waits for the child; no status buffer is needed.
    while unsafe { libc::waitpid(pid.as_raw_nonzero().get(), ptr::null_mut(), flags) } < 0
        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
    {}
}

#[allow(unsafe_code)]
fn require_waitable_children() -> io::Result<()> {
    let mut action = MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: The action buffer is writable, and initialized on success.
    let action = unsafe {
        if libc::sigaction(libc::SIGCHLD, ptr::null(), action.as_mut_ptr()) < 0 {
            return Err(io::Error::last_os_error());
        }
        action.assume_init()
    };
    if action.sa_sigaction == libc::SIG_IGN || action.sa_flags & libc::SA_NOCLDWAIT != 0 {
        return Err(io::Error::other(
            "SIGCHLD disposition auto-reaps app children",
        ));
    }
    Ok(())
}

struct SignalMask(libc::sigset_t);

#[allow(unsafe_code)]
impl SignalMask {
    fn block(set: &libc::sigset_t) -> io::Result<Self> {
        let mut old = MaybeUninit::uninit();
        // SAFETY: The input set is initialized; pthread_sigmask writes old on success.
        let error = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, set, old.as_mut_ptr()) };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        Ok(Self(unsafe { old.assume_init() }))
    }
}

impl Drop for SignalMask {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: Restore the initialized mask returned for this thread.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, ptr::null_mut()) };
    }
}

#[allow(unsafe_code)]
fn write_release(writer: &OwnedFd) -> io::Result<()> {
    // SAFETY: Initialize both sets through libc before using them.
    let mut only_sigpipe: libc::sigset_t = unsafe { std::mem::zeroed() };
    let mut pending: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut only_sigpipe);
        libc::sigaddset(&mut only_sigpipe, libc::SIGPIPE);
    }
    let _mask = SignalMask::block(&only_sigpipe)?;
    if unsafe { libc::sigpending(&mut pending) } < 0 {
        return Err(io::Error::last_os_error());
    }
    loop {
        match rustix::io::write(writer, &[RELEASE]) {
            Ok(1) => return Ok(()),
            Ok(_) => return Err(io::Error::other("app release byte not written")),
            Err(Errno::INTR) => continue,
            Err(error) => {
                // A child can exit before release. Don't terminate a caller
                // with SIGPIPE or consume a signal it already had pending.
                if error == Errno::PIPE
                    && unsafe { libc::sigismember(&pending, libc::SIGPIPE) } == 0
                {
                    let zero = libc::timespec {
                        tv_sec: 0,
                        tv_nsec: 0,
                    };
                    while unsafe { libc::sigtimedwait(&only_sigpipe, ptr::null_mut(), &zero) } < 0
                        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                    {
                    }
                }
                return Err(error.into());
            }
        }
    }
}

struct ChildExec {
    image: RawFd,
    release: RawFd,
    status: RawFd,
    null: RawFd,
    parent_ends: [RawFd; 2],
    close: Vec<(libc::c_uint, libc::c_uint)>,
    full: libc::sigset_t,
    default_action: libc::sigaction,
    max_signal: libc::c_int,
}

#[allow(unsafe_code)]
impl ChildExec {
    fn new(
        [image, release, status, null]: [RawFd; 4],
        parent_ends: [RawFd; 2],
    ) -> io::Result<Self> {
        let mut keep = [image, release, status, null];
        keep.sort_unstable();
        let mut start = 3;
        let mut close = Vec::new();
        for fd in keep.map(|fd| fd as libc::c_uint) {
            if start < fd {
                close.push((start, fd - 1));
            }
            start = fd + 1;
        }
        close.push((start, libc::c_uint::MAX));
        // SAFETY: The masks and the action are initialized before use; all
        // signal numbers and pointer tables are prepared in the parent.
        let mut full = unsafe { std::mem::zeroed() };
        let mut default_action: libc::sigaction = unsafe { std::mem::zeroed() };
        default_action.sa_sigaction = libc::SIG_DFL;
        if unsafe {
            libc::sigfillset(&mut full) != 0 || libc::sigemptyset(&mut default_action.sa_mask) != 0
        } {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            image,
            release,
            status,
            null,
            parent_ends,
            close,
            full,
            default_action,
            max_signal: libc::SIGRTMAX(),
        })
    }

    /// Only async-signal-safe calls and prefork data may be used here. Every
    /// path ends in execveat or _exit, so no Rust code unwinds in the child.
    unsafe fn run(&self, argv: *const *const libc::c_char, envp: *const *const libc::c_char) -> ! {
        for fd in self.parent_ends {
            libc::close(fd);
        }
        for &(first, last) in &self.close {
            if libc::syscall(libc::SYS_close_range, first, last, 0u32) < 0 {
                self.fail(*libc::__errno_location());
            }
        }
        for fd in 0..=2 {
            if libc::dup2(self.null, fd) < 0 {
                self.fail(*libc::__errno_location());
            }
        }
        libc::close(self.null);
        if libc::setpgid(0, 0) < 0 {
            self.fail(*libc::__errno_location());
        }
        for signal in 1..=self.max_signal {
            if signal != libc::SIGKILL
                && signal != libc::SIGSTOP
                && libc::sigaction(signal, &self.default_action, ptr::null_mut()) < 0
            {
                let errno = *libc::__errno_location();
                // libc rejects its reserved thread-library signals.
                if errno != libc::EINVAL {
                    self.fail(errno);
                }
            }
        }
        if libc::sigprocmask(
            libc::SIG_SETMASK,
            &self.default_action.sa_mask,
            ptr::null_mut(),
        ) < 0
        {
            self.fail(*libc::__errno_location());
        }
        let mut byte = 0u8;
        loop {
            match libc::read(self.release, ptr::from_mut(&mut byte).cast(), 1) {
                1 if byte == RELEASE => break,
                -1 if *libc::__errno_location() == libc::EINTR => continue,
                _ => libc::_exit(125),
            }
        }
        libc::close(self.release);
        libc::syscall(
            libc::SYS_execveat,
            self.image,
            c"".as_ptr(),
            argv,
            envp,
            libc::AT_EMPTY_PATH,
        );
        self.fail(*libc::__errno_location())
    }

    unsafe fn fail(&self, errno: libc::c_int) -> ! {
        let bytes = errno.to_ne_bytes();
        while libc::write(self.status, bytes.as_ptr().cast(), bytes.len()) == -1
            && *libc::__errno_location() == libc::EINTR
        {}
        libc::_exit(126)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        os::fd::AsFd,
        time::{Duration, Instant},
    };

    #[allow(unsafe_code)]
    fn wait_for_group(pid: u32) {
        let pid = pid as libc::pid_t;
        let deadline = Instant::now() + Duration::from_secs(2);
        // SAFETY: getpgid only reads kernel state. The original process
        // group ID can be zero when its leader is outside this PID namespace.
        while unsafe { libc::getpgid(pid) } != pid {
            assert!(
                Instant::now() < deadline,
                "child never entered its own group"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn status(fd: &OwnedFd) -> io::Result<()> {
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        let timeout = Timespec {
            tv_sec: 2,
            tv_nsec: 0,
        };
        assert_eq!(poll(&mut fds, Some(&timeout)).unwrap(), 1, "no exec status");
        PendingAppChild::read_exec_status(fd).unwrap()
    }

    fn assert_reaped(pid: u32) {
        use rustix::process::{waitpid, WaitOptions};
        let pid = Pid::from_raw(pid as i32).unwrap();
        assert!(matches!(
            waitpid(Some(pid), WaitOptions::NOHANG),
            Err(Errno::CHILD)
        ));
    }

    #[test]
    fn a_kernel_that_launches_apps_says_so() {
        // The other tests here launch, so this kernel must have the calls.
        assert!(kernel_can_launch());
    }

    #[test]
    fn failed_exec_sends_errno_and_drops_the_child() {
        let mut image = File::from(
            rustix::fs::memfd_create(c"invalid-app", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
        );
        image.write_all(b"not an executable").unwrap();
        let mut child = PendingAppChild::fork(image.as_fd(), &[c"app".to_owned()], &[]).unwrap();
        let pid = child.pid();
        let reader = child.take_status_reader();
        child.release().unwrap();
        assert_eq!(
            status(&reader).unwrap_err().raw_os_error(),
            Some(libc::ENOEXEC)
        );
        drop(child);
        assert_reaped(pid);
    }

    #[test]
    fn dropping_a_paused_child_kills_and_reaps_it() {
        let image = File::open("/proc/self/exe").unwrap();
        let mut child = PendingAppChild::fork(image.as_fd(), &[c"app".to_owned()], &[]).unwrap();
        let pid = child.pid();
        let reader = child.take_status_reader();
        wait_for_group(pid);
        drop(child);
        status(&reader).unwrap();
        assert_reaped(pid);
    }
}
