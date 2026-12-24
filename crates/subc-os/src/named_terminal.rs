//! macOS can't wait for key presses on `/dev/tty`: kqueue refuses that file and
//! poll(2) calls it invalid. The terminal's own file, such as `/dev/ttys003`,
//! works. A shell script that was piped into `sh` hands its commands `/dev/tty`,
//! because its own standard input is the script.

use std::{ffi::CStr, fs::OpenOptions, io, os::fd::AsRawFd, os::unix::fs::OpenOptionsExt};

/// If this program's standard input is `/dev/tty`, replaces it with the terminal
/// that standard output or standard error shows. Otherwise changes nothing.
///
/// Call it at the program's start, before anything reads standard input.
pub fn name_the_input_terminal() -> io::Result<()> {
    if terminal_name(libc::STDIN_FILENO).as_deref() != Some(GENERIC) {
        return Ok(());
    }
    let Some(name) = [libc::STDOUT_FILENO, libc::STDERR_FILENO]
        .into_iter()
        .filter_map(terminal_name)
        .find(|name| name != GENERIC)
    else {
        return Ok(());
    };
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(name)?;
    // SAFETY: both descriptors are open, and dup2 replaces standard input in one step.
    #[allow(unsafe_code)]
    if unsafe { libc::dup2(terminal.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

const GENERIC: &str = "/dev/tty";

fn terminal_name(descriptor: libc::c_int) -> Option<String> {
    let mut name = [0; libc::PATH_MAX as usize];
    // SAFETY: the buffer is writable for the length that goes with it.
    #[allow(unsafe_code)]
    let found = unsafe { libc::ttyname_r(descriptor, name.as_mut_ptr(), name.len()) } == 0;
    if !found {
        return None;
    }
    // SAFETY: ttyname_r succeeded, so the buffer holds a string that ends with a zero.
    #[allow(unsafe_code)]
    let name = unsafe { CStr::from_ptr(name.as_ptr()) };
    name.to_str().ok().map(str::to_owned)
}
