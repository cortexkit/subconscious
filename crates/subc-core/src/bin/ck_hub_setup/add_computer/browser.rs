//! Opens the sign-in page in the person's browser.

use std::{
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// `ck account` answers here, and leads one browser on to the real page.
const THIS_COMPUTER: &str = "http://127.0.0.1:";
/// Some openers stay until the browser ends. Then the page is open.
const FAILS_WITHIN: Duration = Duration::from_secs(3);

/// Whether the browser took `address`. Every program of the computer can read what
/// another one was started with, so only an address that is of no use to them goes
/// there.
pub(super) fn open(address: &str) -> bool {
    if !allowed(address) {
        return false;
    }
    let Some(mut command) = opener() else {
        return false;
    };
    command
        .arg(address)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        // Ctrl-C in setup must not end the browser.
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let deadline = Instant::now() + FAILS_WITHIN;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => return false,
        }
    }
    thread::spawn(move || child.wait());
    true
}

fn allowed(address: &str) -> bool {
    address.starts_with(THIS_COMPUTER) && address.bytes().all(|byte| byte.is_ascii_graphic())
}

#[cfg(target_os = "macos")]
fn opener() -> Option<Command> {
    Some(Command::new("/usr/bin/open"))
}

#[cfg(windows)]
fn opener() -> Option<Command> {
    let system = std::path::PathBuf::from(std::env::var_os("SystemRoot")?).join("System32");
    let mut command = Command::new(system.join("rundll32.exe"));
    command.arg("url.dll,FileProtocolHandler");
    Some(command)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn opener() -> Option<Command> {
    let is_set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    // Without a desktop, `xdg-open` would start a browser in this terminal.
    (is_set("WAYLAND_DISPLAY") || is_set("DISPLAY")).then(|| Command::new("xdg-open"))
}

#[cfg(test)]
#[test]
fn only_the_address_on_this_computer_goes_to_the_browser() {
    assert!(allowed("http://127.0.0.1:49731/open/SAMPLE"));
    for address in [
        "https://account.cortexkit.io/login/start#SAMPLE",
        "http://127.0.0.1.example.com/",
        "http://127.0.0.1:49731/a b",
        "file:///etc/passwd",
        "--help",
    ] {
        assert!(!allowed(address), "{address}");
        assert!(!open(address));
    }
}
