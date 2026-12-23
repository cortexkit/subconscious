//! What a command needs to let another program ask a question in its terminal:
//! the terminal itself, and a helper program that never outlives the command.

use std::{
    fs::File,
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    process::{Child, Command},
    time::{Duration, Instant},
};

use rustix::event::{poll, PollFd, PollFlags, Timespec};

/// The terminal that controls this process, if this process may read from it
/// now. A background job may not: reading would stop it.
pub struct ForegroundTerminal {
    tty: File,
    at_start: libc::termios,
}

impl ForegroundTerminal {
    pub fn open() -> Option<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open("/dev/tty")
            .ok()?;
        let at_start = attributes(tty.as_fd())?;
        let terminal = Self { tty, at_start };
        terminal.is_foreground().then_some(terminal)
    }

    pub fn is_foreground(&self) -> bool {
        // SAFETY: both calls only read process state; the descriptor is open.
        #[allow(unsafe_code)]
        unsafe {
            libc::tcgetpgrp(self.tty.as_raw_fd()) == libc::getpgrp()
        }
    }

    /// Whether someone is reading a password from this terminal right now.
    pub fn is_reading_password(&self) -> bool {
        self.password_expected().is_some()
    }

    /// The echo is off for a password. A program that draws its own screen has
    /// line mode off as well, so it doesn't count.
    fn password_expected(&self) -> Option<libc::termios> {
        if !self.is_foreground() || self.at_start.c_lflag & libc::ECHO == 0 {
            return None;
        }
        attributes(self.tty.as_fd())
            .filter(|now| now.c_lflag & libc::ECHO == 0 && now.c_lflag & libc::ICANON != 0)
    }

    /// Forget a password that was typed but not yet sent, so that the shell
    /// doesn't read and show it. Does nothing if none is being asked for.
    pub fn discard_unsent_password(&self) {
        if self.is_reading_password() {
            // SAFETY: the descriptor is an open terminal.
            #[allow(unsafe_code)]
            unsafe {
                libc::tcflush(self.tty.as_raw_fd(), libc::TCIFLUSH);
            }
        }
    }

    /// Show typing again if whoever asked for a password left it hidden.
    pub fn restore_echo(&self) {
        let Some(mut now) = self.password_expected() else {
            return;
        };
        let echo = libc::ECHO | libc::ECHOE | libc::ECHOK | libc::ECHONL;
        now.c_lflag = (now.c_lflag & !echo) | (self.at_start.c_lflag & echo);
        // SAFETY: `now` came from this open terminal and only lost and gained
        // echo flags; the call reads it and keeps no pointer.
        #[allow(unsafe_code)]
        unsafe {
            libc::tcsetattr(self.tty.as_raw_fd(), libc::TCSANOW, &now);
        }
    }
}

fn attributes(tty: BorrowedFd<'_>) -> Option<libc::termios> {
    let mut attributes = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: the buffer is writable and sized for a termios, and it is read
    // only after the call reports that it filled it.
    #[allow(unsafe_code)]
    unsafe {
        (libc::tcgetattr(tty.as_raw_fd(), attributes.as_mut_ptr()) == 0)
            .then(|| attributes.assume_init())
    }
}

/// A helper program that ends with this process: also when this process is
/// killed, and also after it replaced itself with another program (`exec`).
pub struct BoundHelper {
    child: Child,
}

impl BoundHelper {
    /// Start `command`, with the given descriptors inherited under the same
    /// numbers.
    ///
    /// The kernel ends the helper with the *thread* that started it, so this
    /// refuses to run anywhere but on the main thread.
    pub fn spawn(mut command: Command, inherited: &[BorrowedFd<'_>]) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        // SAFETY: takes nothing and returns the calling thread's number.
        #[allow(unsafe_code)]
        let thread = unsafe { libc::syscall(libc::SYS_gettid) };
        if thread != libc::c_long::from(std::process::id() as libc::pid_t) {
            return Err(io::Error::other(
                "a helper bound to this process must be started on its main thread",
            ));
        }
        let parent = std::process::id() as libc::pid_t;
        let inherited: Vec<_> = inherited.iter().map(AsRawFd::as_raw_fd).collect();
        // SAFETY: the callback runs in the forked child before exec and only
        // makes async-signal-safe system calls on descriptors that stay open in
        // the parent until spawn returns. It allocates nothing.
        #[allow(unsafe_code)]
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // This process may have ended before the line above.
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                for fd in &inherited {
                    if libc::fcntl(*fd, libc::F_SETFD, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(Self {
            child: crate::child_spawn::spawn(&mut command)?,
        })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn has_ended(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// Ask the helper to end, then make it. Returns when it is gone.
    pub fn stop(&mut self) {
        if self.has_ended() {
            return;
        }
        // SAFETY: the child isn't reaped yet, so its number is still its own.
        #[allow(unsafe_code)]
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
            // A helper that Ctrl-Z stopped would never see the signal.
            libc::kill(self.child.id() as libc::pid_t, libc::SIGCONT);
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if self.has_ended() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for BoundHelper {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Wait until every writer has closed the other end of `pipe`. False when
/// `limit` passes first.
pub fn wait_until_closed(pipe: &OwnedFd, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec {
            tv_sec: left.as_secs() as _,
            tv_nsec: left.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(pipe, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return false,
            Ok(_) => return fds[0].revents().contains(PollFlags::HUP),
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}
