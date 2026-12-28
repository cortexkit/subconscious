//! Windows console control handling.

#![allow(unsafe_code)]

use std::io;

use windows_sys::Win32::System::Console::{
    AttachConsole, FreeConsole, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler, CTRL_BREAK_EVENT,
    CTRL_C_EVENT,
};

/// Send Ctrl-Break to a child launched as the leader of a new console process
/// group. The caller must own the child and keep its handle until this returns.
/// If the caller is detached, briefly attach to the child's console.
pub fn break_child_group(child: &std::process::Child) -> io::Result<()> {
    let group = child.id();
    // SAFETY: group names the caller's child; these calls do not borrow buffers.
    unsafe {
        if GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, group) != 0 {
            return Ok(());
        }
        if AttachConsole(group) == 0 {
            return Err(io::Error::last_os_error());
        }
        let sent = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, group);
        let error = io::Error::last_os_error();
        FreeConsole();
        if sent == 0 {
            Err(error)
        } else {
            Ok(())
        }
    }
}

/// Keep this process alive on Ctrl-C and Ctrl-Break without changing how its
/// children handle those events. Other console events are not handled here.
pub fn ignore_ctrl_c_and_break() -> io::Result<()> {
    // SAFETY: The callback has the required calling convention, remains valid
    // for the process lifetime, and only compares the event code it receives.
    if unsafe { SetConsoleCtrlHandler(Some(handle_interrupt), 1) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

extern "system" fn handle_interrupt(event: u32) -> i32 {
    i32::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
}
