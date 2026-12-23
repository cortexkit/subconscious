//! Runs this test program again under a real terminal, with `/dev/tty` as its
//! standard input, as a piped install script starts `ck setup`.
#![cfg(target_os = "macos")]

use std::process::{Command, Stdio};

use subc_os::name_the_input_terminal;

const CHILD: &str = "SUBC_OS_TEST_NAMED_TERMINAL";

/// Whether macOS can wait for input on standard input.
fn input_can_be_watched() -> bool {
    let mut input = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid entry, and no waiting.
    #[allow(unsafe_code)]
    unsafe {
        libc::poll(&mut input, 1, 0);
    }
    input.revents & libc::POLLNVAL == 0
}

#[test]
fn a_program_started_with_dev_tty_can_wait_for_keys() {
    if std::env::var_os(CHILD).is_some() {
        let before = input_can_be_watched();
        name_the_input_terminal().unwrap();
        println!(
            "watched before: {before}, after: {}",
            input_can_be_watched()
        );
        return;
    }
    let run = |redirect: &str| {
        let output = Command::new("/usr/bin/script")
            .args(["-q", "/dev/null", "/bin/sh", "-c"])
            .arg(format!("exec \"$0\" --exact a_program_started_with_dev_tty_can_wait_for_keys --nocapture {redirect}"))
            .arg(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let generic = run("</dev/tty");
    assert!(
        generic.contains("watched before: false, after: true"),
        "{generic}"
    );
    let named = run("");
    assert!(
        named.contains("watched before: true, after: true"),
        "{named}"
    );
}
