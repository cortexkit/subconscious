#![cfg(windows)]

use cortexkit_test_support::ScratchDir;
use std::{
    ffi::OsString,
    io::Read as _,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

/// Whoever reads this process's output through a pipe sees its end when this
/// process ends, although the detached program still runs.
#[test]
fn a_detached_program_holds_no_pipe() {
    const CHILD: &str = "SUBC_OS_TEST_DETACHED_PIPE";
    let system = std::env::var_os("SystemRoot").unwrap();
    let system = Path::new(&system).join("System32");
    if let Some(note) = std::env::var_os(CHILD) {
        let args = ["-n", "600", "127.0.0.1"].map(OsString::from);
        let pid = subc_os::spawn_detached(&system.join("PING.EXE"), &args).unwrap();
        std::fs::write(note, pid.to_string()).unwrap();
        return;
    }
    let scratch = ScratchDir::new("detached-pipe");
    let note = scratch.join("pid");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_detached_program_holds_no_pipe"])
        .env(CHILD, &note)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = child.stdout.take().unwrap();
    let (ended, end) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = output.read_to_string(&mut text);
        let _ = ended.send(text);
    });
    assert!(child.wait().unwrap().success());
    let text = end.recv_timeout(Duration::from_secs(20));
    let pid = std::fs::read_to_string(&note).unwrap();
    let stopped = Command::new(system.join("taskkill.exe"))
        .args(["/F", "/PID", &pid])
        .output()
        .unwrap();
    assert!(stopped.status.success(), "the detached program had ended");
    let text = text.expect("the detached program holds the pipe");
    assert!(text.contains("1 passed"), "{text}");
}
