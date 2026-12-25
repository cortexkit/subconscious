//! `settle_before_forks` against a real fork beside the notification library's
//! first use. Each try needs a new process, so this program starts itself.
#![cfg(target_os = "macos")]
#![allow(unsafe_code)]

use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;
use std::sync::Barrier;

const CHILD: &str = "SUBC_OS_FORK_STATE_CHILD";
const CRASHED: i32 = 9;

unsafe extern "C" {
    fn notify_is_valid_token(token: libc::c_int) -> bool;
}

/// One process: it settles, then forks while another thread uses the library.
fn child() -> ! {
    subc_os::settle_before_forks();
    let start = Barrier::new(2);
    let status = std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            // SAFETY: it only asks whether a number names a registration.
            unsafe { notify_is_valid_token(0) };
        });
        let mut command = Command::new("/usr/bin/true");
        // SAFETY: the step does nothing; it is there to make `spawn` fork.
        unsafe { command.pre_exec(|| Ok(())) };
        start.wait();
        command.status().unwrap()
    });
    std::process::exit(if status.signal().is_some() {
        CRASHED
    } else {
        0
    })
}

#[test]
fn a_fork_beside_the_first_notification_call_does_not_crash() {
    if std::env::var_os(CHILD).is_some() {
        child();
    }
    let program = std::env::current_exe().unwrap();
    for round in 0..300 {
        let status = Command::new(&program)
            .args([
                "--exact",
                "a_fork_beside_the_first_notification_call_does_not_crash",
            ])
            .env(CHILD, "1")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(0), "round {round}");
    }
}
