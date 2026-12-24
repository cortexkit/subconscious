//! Which program macOS asks and blames for what this process does.
//!
//! A command in a terminal window counts as the terminal's doing. macOS then
//! refuses it every change inside an app that has run once, unless the person
//! allowed the terminal to manage apps, and shows "Terminal was prevented from
//! modifying apps on your Mac". An app may always be changed by a program of the
//! same maker that answers for itself.

use std::{
    ffi::{CString, OsStr},
    io,
    os::unix::ffi::OsStrExt,
};

/// Makes this program answer for itself: it starts again in place, with the same
/// process number, arguments, environment and open files, and doesn't return.
/// Returns at once if it answers for itself already, or an error if macOS refuses.
///
/// Call it at the program's start, because everything up to here runs again.
pub fn answer_for_itself() -> io::Result<()> {
    if answers_for_itself()? {
        return Ok(());
    }
    let disclaim = crate::privacy_identity::disclaim_function()?;
    let text = |text: &OsStr| CString::new(text.as_bytes()).map_err(io::Error::other);
    let program = text(std::env::current_exe()?.as_os_str())?;
    let arguments = std::env::args_os()
        .map(|argument| text(&argument))
        .collect::<Result<Vec<_>, _>>()?;
    let mut argv: Vec<_> = arguments.iter().map(|a| a.as_ptr().cast_mut()).collect();
    argv.push(std::ptr::null_mut());
    // SAFETY: the attributes are initialized before use and destroyed once. Every
    // pointer in `argv` and `program` stays valid through the call, and the
    // environment is the process's own, which nothing else changes at the start.
    #[allow(unsafe_code)]
    unsafe {
        let mut attributes = std::mem::zeroed();
        check(libc::posix_spawnattr_init(&mut attributes))?;
        let started = check(libc::posix_spawnattr_setflags(
            &mut attributes,
            libc::POSIX_SPAWN_SETEXEC as libc::c_short,
        ))
        .and_then(|()| check(disclaim(&mut attributes, 1)))
        .and_then(|()| {
            check(libc::posix_spawn(
                std::ptr::null_mut(),
                program.as_ptr(),
                std::ptr::null(),
                &attributes,
                argv.as_ptr(),
                *libc::_NSGetEnviron(),
            ))
        });
        libc::posix_spawnattr_destroy(&mut attributes);
        started?;
    }
    Err(io::Error::other("macOS didn't start the program again"))
}

fn check(result: libc::c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

fn answers_for_itself() -> io::Result<bool> {
    // SAFETY: a fixed name is looked up in libSystem, which stays loaded, and the
    // function takes and returns a process number.
    #[allow(unsafe_code)]
    unsafe {
        let address = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"responsibility_get_pid_responsible_for_pid".as_ptr(),
        );
        if address.is_null() {
            return Err(io::Error::other("macOS doesn't say who answers"));
        }
        let responsible: unsafe extern "C" fn(libc::pid_t) -> libc::pid_t =
            std::mem::transmute(address);
        let own = libc::getpid();
        Ok(responsible(own) == own)
    }
}
