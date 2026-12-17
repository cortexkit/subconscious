//! A macOS launcher whose child inherits nothing from this process except the
//! two pipes made for it.
//!
//! macOS has no `pipe2`, so a pipe is created first and only then marked
//! close-on-exec. A child that another thread starts in between inherits the
//! new pipe, and a helper whose input or output pipe leaks into an unrelated
//! child no longer sees end-of-file when its owner closes its end, and its
//! data can be read by the wrong process. [`spawn_piped_isolated`] closes both
//! directions of that race for spawns that go through this crate.

use std::{
    ffi::{CString, OsStr},
    fmt,
    io::{self, PipeReader, PipeWriter},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{ffi::OsStrExt, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::ExitStatus,
    ptr,
};

use super::creation_lock;

extern "C" {
    // libSystem has shipped this since macOS 10.15, but the libc crate version
    // this workspace pins does not declare it yet.
    fn posix_spawn_file_actions_addchdir_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        path: *const libc::c_char,
    ) -> libc::c_int;
}

/// Why [`spawn_piped_isolated`] did not start a child.
#[derive(Debug)]
pub enum IsolatedSpawnError {
    /// The program path is relative. Nothing was spawned.
    RelativeProgram(PathBuf),
    /// The working directory is relative. Nothing was spawned.
    RelativeDirectory(PathBuf),
    /// The program path, an argument or the working directory contains a NUL
    /// byte, which cannot be passed to the operating system. Nothing was spawned.
    InteriorNul,
    /// Creating the pipes or starting the program failed.
    Io(io::Error),
}

impl fmt::Display for IsolatedSpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RelativeProgram(path) => {
                write!(f, "program path is not absolute: {}", path.display())
            }
            Self::RelativeDirectory(path) => {
                write!(f, "working directory is not absolute: {}", path.display())
            }
            Self::InteriorNul => f.write_str("program, argument or directory contains a NUL byte"),
            Self::Io(error) => write!(f, "isolated spawn failed: {error}"),
        }
    }
}

impl std::error::Error for IsolatedSpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for IsolatedSpawnError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A child started by [`spawn_piped_isolated`], with this process's ends of
/// its input and output pipes.
///
/// The handle owns the child's wait status: nothing else in the process may
/// reap it, so the process must not ignore `SIGCHLD` or call `waitpid(-1)`.
/// No method holds a lock while it waits.
///
/// Dropping a handle whose child has not been reaped sends the child
/// `SIGKILL` and then reaps it, so the child never stays behind as a zombie.
/// That drop blocks only until the kernel finishes the killed process. Call
/// [`IsolatedChild::wait`] first to let the child finish on its own.
#[derive(Debug)]
pub struct IsolatedChild {
    pid: libc::pid_t,
    status: Option<ExitStatus>,
    /// Writes to the child's standard input. Drop it to send end-of-file.
    pub stdin: Option<PipeWriter>,
    /// Reads the child's standard output.
    pub stdout: Option<PipeReader>,
}

impl IsolatedChild {
    pub fn id(&self) -> u32 {
        self.pid as u32
    }

    /// Reap the child if it has exited, without blocking. `None` means it is
    /// still running.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.status.is_none() {
            self.status = reap(self.pid, libc::WNOHANG)?;
        }
        Ok(self.status)
    }

    /// Close the child's standard input, so a child reading it to the end
    /// cannot wait on this process, then block until the child exits and reap it.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        drop(self.stdin.take());
        if let Some(status) = self.status {
            return Ok(status);
        }
        let status = reap(self.pid, 0)?
            .ok_or_else(|| io::Error::other("blocking wait returned no child status"))?;
        self.status = Some(status);
        Ok(status)
    }

    /// Send the child `SIGKILL`. It stays unreaped until [`IsolatedChild::wait`]
    /// or [`IsolatedChild::try_wait`] reports its exit. Killing a child that
    /// was already reaped does nothing, because its pid may belong to another
    /// process by now.
    pub fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        // SAFETY: kill reads no memory. The pid is this handle's unreaped
        // child, so it cannot have been reused by another process.
        if unsafe { libc::kill(self.pid, libc::SIGKILL) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        // macOS can refuse to signal a child that has exited but is not yet reaped.
        if error.raw_os_error() == Some(libc::ESRCH) && self.try_wait()?.is_some() {
            return Ok(());
        }
        Err(error)
    }
}

impl Drop for IsolatedChild {
    fn drop(&mut self) {
        if self.status.is_none() {
            let _ = self.kill();
            let _ = reap(self.pid, 0);
        }
    }
}

/// Wait for `pid` with `options`; `None` means `WNOHANG` found it still running.
fn reap(pid: libc::pid_t, options: libc::c_int) -> io::Result<Option<ExitStatus>> {
    loop {
        let mut status = 0;
        // SAFETY: waitpid writes one int into the live local.
        let result = unsafe { libc::waitpid(pid, &mut status, options) };
        if result == pid {
            return Ok(Some(ExitStatus::from_raw(status)));
        }
        if result == 0 {
            return Ok(None);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Start `program` with `args` in `current_dir`, connected to this process by
/// two new pipes: one for its standard input and one for its standard output.
///
/// Guarantees, for the child:
/// - Its only open descriptors are 0 and 1, its ends of those two pipes,
///   and 2, which is `/dev/null` opened for writing. `POSIX_SPAWN_CLOEXEC_DEFAULT`
///   closes every other descriptor of this process in the child, including
///   ones not marked close-on-exec.
/// - Its environment is empty, always.
/// - Its working directory is `current_dir`. `program` and `current_dir` must
///   be absolute, and are refused before anything is created otherwise.
/// - Its signal mask is empty and every signal starts at its default action.
///
/// For the rest of this process: the pipes are created and marked
/// close-on-exec while holding this crate's exclusive child-creation lock, the
/// same lock every spawn in [`crate::child_spawn`] takes, so no child started
/// through this crate can inherit them.
///
/// Remaining risk: code in this process that creates a pipe or starts a child
/// without going through this crate does not take that lock. A child it starts
/// can inherit these pipes for the moment between `pipe` and close-on-exec, and
/// a child started here cannot take its pipes, but its own pipes are exposed
/// the same way to children started anywhere else. That is why every spawn in
/// the process should go through this crate.
pub fn spawn_piped_isolated<I, S>(
    program: &Path,
    args: I,
    current_dir: &Path,
) -> Result<IsolatedChild, IsolatedSpawnError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    if !program.is_absolute() {
        return Err(IsolatedSpawnError::RelativeProgram(program.to_path_buf()));
    }
    if !current_dir.is_absolute() {
        return Err(IsolatedSpawnError::RelativeDirectory(
            current_dir.to_path_buf(),
        ));
    }
    let c_string =
        |s: &OsStr| CString::new(s.as_bytes()).map_err(|_| IsolatedSpawnError::InteriorNul);
    let path = c_string(program.as_os_str())?;
    let directory = c_string(current_dir.as_os_str())?;
    let mut strings = vec![path.clone()];
    for arg in args {
        strings.push(c_string(arg.as_ref())?);
    }
    let argv: Vec<*mut libc::c_char> = strings
        .iter()
        .map(|s| s.as_ptr().cast_mut())
        .chain([ptr::null_mut()])
        .collect();
    let envp: [*mut libc::c_char; 1] = [ptr::null_mut()];
    let attributes = Attributes::new()?;

    let fork = creation_lock();
    let (child_stdin, parent_stdin) = cloexec_pipe()?;
    let (parent_stdout, child_stdout) = cloexec_pipe()?;
    let mut actions = FileActions::new()?;
    actions.dup2(&child_stdin, 0)?;
    actions.dup2(&child_stdout, 1)?;
    actions.open_dev_null(2)?;
    actions.chdir(&directory)?;
    let mut pid = 0;
    // SAFETY: the path, argv and envp are NUL-terminated and outlive the call;
    // argv's strings are owned by `strings`. Both attribute objects are
    // initialized and destroyed only when their owners drop after this call.
    let result = unsafe {
        libc::posix_spawn(
            &mut pid,
            path.as_ptr(),
            &actions.0,
            &attributes.0,
            argv.as_ptr(),
            envp.as_ptr(),
        )
    };
    drop(fork);
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result).into());
    }
    Ok(IsolatedChild {
        pid,
        status: None,
        stdin: Some(PipeWriter::from(parent_stdin)),
        stdout: Some(PipeReader::from(parent_stdout)),
    })
}

/// Create a pipe and mark both ends close-on-exec at once. The caller holds
/// the creation lock, so no child started through this crate sees the ends
/// before they are marked. Returns `(read, write)`.
fn cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe writes two ints into the live array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe just opened both descriptors and nothing else owns them.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    set_cloexec(&read)?;
    set_cloexec(&write)?;
    Ok((above_stdio(read)?, above_stdio(write)?))
}

fn set_cloexec(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: F_SETFD takes an integer flag word and touches no memory.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// If this process had closed its own stdin, stdout or stderr, a new pipe end
/// can land on 0, 1 or 2. The child's `dup2` actions would then overwrite one
/// pipe end with the other, or copy a descriptor onto itself, which leaves it
/// close-on-exec. Moving the end to 3 or above keeps the actions independent.
fn above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
    if fd.as_raw_fd() > 2 {
        return Ok(fd);
    }
    // SAFETY: F_DUPFD_CLOEXEC returns a new descriptor owned by nobody else.
    let moved = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if moved == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor was just created by F_DUPFD_CLOEXEC.
    Ok(unsafe { OwnedFd::from_raw_fd(moved) })
}

/// Spawn attributes: inherit no descriptor that is not named in the file
/// actions, start with an empty signal mask, and reset every signal to its
/// default action. Destroyed on drop.
struct Attributes(libc::posix_spawnattr_t);

impl Attributes {
    fn new() -> io::Result<Self> {
        let mut attributes = MaybeUninit::uninit();
        // SAFETY: init writes the attribute object into the live slot.
        check(unsafe { libc::posix_spawnattr_init(attributes.as_mut_ptr()) })?;
        // SAFETY: init succeeded, so the object is initialized; Drop destroys it.
        let mut attributes = Self(unsafe { attributes.assume_init() });
        let flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT
            | libc::POSIX_SPAWN_SETSIGMASK
            | libc::POSIX_SPAWN_SETSIGDEF;
        // SAFETY: each call reads or writes only the initialized attributes and
        // the local signal sets, which outlive the calls.
        unsafe {
            check(libc::posix_spawnattr_setflags(
                &mut attributes.0,
                flags as libc::c_short,
            ))?;
            let mut empty = MaybeUninit::uninit();
            libc::sigemptyset(empty.as_mut_ptr());
            check(libc::posix_spawnattr_setsigmask(
                &mut attributes.0,
                empty.as_ptr(),
            ))?;
            let mut every = MaybeUninit::uninit();
            libc::sigfillset(every.as_mut_ptr());
            libc::sigdelset(every.as_mut_ptr(), libc::SIGKILL);
            libc::sigdelset(every.as_mut_ptr(), libc::SIGSTOP);
            check(libc::posix_spawnattr_setsigdefault(
                &mut attributes.0,
                every.as_ptr(),
            ))?;
        }
        Ok(attributes)
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the object was initialized in new and is destroyed once.
        unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
    }
}

/// The descriptor and directory changes applied in the child before exec.
/// Destroyed on drop.
struct FileActions(libc::posix_spawn_file_actions_t);

impl FileActions {
    fn new() -> io::Result<Self> {
        let mut actions = MaybeUninit::uninit();
        // SAFETY: init writes the actions object into the live slot.
        check(unsafe { libc::posix_spawn_file_actions_init(actions.as_mut_ptr()) })?;
        // SAFETY: init succeeded, so the object is initialized; Drop destroys it.
        Ok(Self(unsafe { actions.assume_init() }))
    }

    /// A descriptor copied by `dup2` in the child is inherited even under
    /// `POSIX_SPAWN_CLOEXEC_DEFAULT`, and loses close-on-exec there.
    fn dup2(&mut self, fd: &OwnedFd, target: RawFd) -> io::Result<()> {
        // SAFETY: records two integers in the initialized actions object.
        check(unsafe {
            libc::posix_spawn_file_actions_adddup2(&mut self.0, fd.as_raw_fd(), target)
        })
    }

    fn open_dev_null(&mut self, target: RawFd) -> io::Result<()> {
        // SAFETY: the actions object copies the NUL-terminated static path.
        check(unsafe {
            libc::posix_spawn_file_actions_addopen(
                &mut self.0,
                target,
                c"/dev/null".as_ptr(),
                libc::O_WRONLY,
                0,
            )
        })
    }

    fn chdir(&mut self, directory: &CString) -> io::Result<()> {
        // SAFETY: the actions object copies the NUL-terminated path.
        check(unsafe { posix_spawn_file_actions_addchdir_np(&mut self.0, directory.as_ptr()) })
    }
}

impl Drop for FileActions {
    fn drop(&mut self) {
        // SAFETY: the object was initialized in new and is destroyed once.
        unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
    }
}

/// posix_spawn functions return an error number instead of setting errno.
fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(result))
    }
}

#[cfg(test)]
mod tests;
