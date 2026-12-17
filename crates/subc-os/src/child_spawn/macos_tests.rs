use super::{output, spawn, spawn_keeping};
use crate::{admission_gate::AdmissionGate, registration_channel::ChildDescriptorSlots};
use std::{
    ffi::OsString,
    fs::File,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    process::{Command, Output, Stdio},
    time::Duration,
};

const PROBE: &str = "child_spawn::macos_tests::report_open_descriptors";
const ISOLATED: &str = "SUBC_TEST_ISOLATED_DESCRIPTOR_INHERITANCE";

pub(crate) fn isolated_args(test: &str) -> [&str; 3] {
    ["--exact", test, "--nocapture"]
}

fn enter_isolated_test(test: &str) -> bool {
    if std::env::var_os(ISOLATED).is_some() {
        return true;
    }
    // Let only this test run in the process that opens the inheritable fd.
    let result = output(
        Command::new(std::env::current_exe().unwrap())
            .args(isolated_args(test))
            .env(ISOLATED, "1"),
    )
    .unwrap();
    assert_success(&result);
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    false
}

#[test]
fn report_open_descriptors() {
    // Query the kernel table without opening a descriptor to enumerate it.
    let descriptors: Vec<_> = (0..65_536)
        // SAFETY: F_GETFD reads flags, not user memory.
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0)
        .collect();
    println!("open descriptors: {descriptors:?}");
}

pub(crate) fn probe_arguments() -> [OsString; 4] {
    let [exact, test, nocapture] = isolated_args(PROBE);
    [
        std::env::current_exe().unwrap().into_os_string(),
        exact.into(),
        test.into(),
        nocapture.into(),
    ]
}

fn probe_command() -> Command {
    let [program, exact, test, nocapture] = probe_arguments();
    let mut command = Command::new(program);
    command
        .args([exact, test, nocapture])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn assert_success(result: &Output) {
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr),
    );
}

pub(crate) fn assert_descriptors(result: &Output, expected: &[i32]) {
    assert_success(result);
    let stdout = String::from_utf8_lossy(&result.stdout);
    let reported = stdout
        .lines()
        .find_map(|line| line.split_once("open descriptors: "));
    assert_eq!(
        reported.map(|(_, fds)| fds).unwrap_or(&stdout),
        format!("{expected:?}")
    );
}

fn inheritable_descriptor() -> OwnedFd {
    let file = File::open("/dev/null").unwrap();
    // SAFETY: duplicate a live descriptor above the launch and stdio slots.
    // F_DUPFD, unlike F_DUPFD_CLOEXEC, deliberately leaves it inheritable.
    let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 64) };
    assert!(fd >= 64, "{}", io::Error::last_os_error());
    // SAFETY: fcntl returned a newly owned descriptor.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

#[test]
fn plain_spawn_closes_unlisted_descriptors() {
    if !enter_isolated_test("child_spawn::macos_tests::plain_spawn_closes_unlisted_descriptors") {
        return;
    }
    let _unlisted = inheritable_descriptor();
    assert_descriptors(&output(&mut probe_command()).unwrap(), &[0, 1, 2]);
}

#[test]
fn keeping_spawn_inherits_only_placed_slots() {
    if !enter_isolated_test("child_spawn::macos_tests::keeping_spawn_inherits_only_placed_slots") {
        return;
    }
    let _unlisted = inheritable_descriptor();
    let mut command = probe_command();
    let (ack, _ack_writer) = io::pipe().unwrap();
    let (script, _script_writer) = io::pipe().unwrap();
    let mut slots = ChildDescriptorSlots::default();
    slots.acknowledgement(ack.into()).unwrap();
    slots.script(script.into()).unwrap();
    slots.install(&mut command);
    // An earlier empty keep set must not close slots on a later launch.
    assert_descriptors(&output(&mut command).unwrap(), &[0, 1, 2]);
    let result = spawn_keeping(&mut command, &[5, 6])
        .unwrap()
        .wait_with_output()
        .unwrap();
    assert_descriptors(&result, &[0, 1, 2, 5, 6]);

    // Reusing the command must honor the new keep set, not the previous one.
    assert_descriptors(&output(&mut command).unwrap(), &[0, 1, 2]);
}

#[test]
fn carried_spawn_waits_for_release_then_closes_unlisted_descriptors() {
    if !enter_isolated_test("child_spawn::macos_tests::carried_spawn_waits_for_release_then_closes_unlisted_descriptors") {
        return;
    }
    let _unlisted = inheritable_descriptor();
    let mut command = probe_command();
    let (mut gate, placement) = AdmissionGate::install(&mut command).unwrap();
    placement.install(&mut command);
    let (reader, _writer) = io::pipe().unwrap();
    let mut slots = ChildDescriptorSlots::default();
    slots.acknowledgement(reader.into()).unwrap();
    slots.install(&mut command);

    let worker = std::thread::spawn(move || {
        #[cfg(feature = "tokio")]
        {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut command = command.into();
                super::tokio_spawn_keeping(&mut command, &[5])?
                    .wait_with_output()
                    .await
            })
        }
        #[cfg(not(feature = "tokio"))]
        spawn_keeping(&mut command, &[5])?.wait_with_output()
    });
    let timeout = Duration::from_secs(5);
    gate.pid_within(timeout)
        .expect("child reports its PID before release");
    gate.ready_within(timeout)
        .expect("child reports placement before release");
    assert!(!worker.is_finished(), "spawn completed before release");
    gate.release().unwrap();
    let result = worker.join().unwrap().unwrap();
    assert_descriptors(&result, &[0, 1, 2, 5]);
}

#[test]
fn keeping_spawn_rejects_missing_slot() {
    let error = spawn_keeping(&mut Command::new("/usr/bin/true"), &[i32::MAX]).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EBADF));
}

#[test]
fn nonexistent_program_reports_exec_error() {
    let error = spawn(&mut Command::new("/nonexistent/subc-descriptor-probe")).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
}
