//! Windows console control handling.

#![allow(unsafe_code)]

use std::io;

use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT};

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
