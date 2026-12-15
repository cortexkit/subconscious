use super::*;
use serde_json::json;
use std::{
    os::windows::io::{AsRawHandle, IntoRawHandle},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, GetHandleInformation, DUPLICATE_SAME_ACCESS, HANDLE},
    System::Threading::{GetCurrentProcess, GetCurrentThread},
};

fn duplicate_current(thread: bool) -> OwnedHandle {
    let mut duplicated = ptr::null_mut();
    // SAFETY: Both pseudo-handles refer to the current thread/process and
    // `duplicated` points to storage for the new, independently owned handle.
    unsafe {
        let process = GetCurrentProcess();
        let source = if thread { GetCurrentThread() } else { process };
        assert_ne!(
            DuplicateHandle(
                process,
                source,
                process,
                &mut duplicated,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            ),
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        OwnedHandle::from_raw_handle(duplicated)
    }
}

fn is_open(handle: RawHandle) -> bool {
    let mut flags = 0;
    // SAFETY: The function checks the handle value without dereferencing it;
    // GetHandleInformation returns failure if the value is no longer open.
    unsafe { GetHandleInformation(handle as HANDLE, &mut flags) != 0 }
}

fn response(process: u64, thread: u64) -> AppLaunchSuspendedReply {
    serde_json::from_value(json!({
        "launch_id": "test-launch",
        "pid": 19,
        "creation_time": 134_089_812_947_121_104u64,
        "process_handle": process,
        "thread_handle": thread,
    }))
    .unwrap()
}

fn handle_value(handle: RawHandle) -> u64 {
    handle as usize as u64
}

#[test]
fn suspended_body_includes_the_flat_wire_operation() {
    let body = suspended_body(AppLaunchSuspended {
        image: r"C:\Tools\editor.exe".into(),
        arguments: vec!["draft notes.txt".into()],
        working_directory: r"C:\Documents".into(),
    })
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        json!({
            "op": "app.launch_suspended", "image": r"C:\Tools\editor.exe",
            "arguments": ["draft notes.txt"], "working_directory": r"C:\Documents",
        })
    );
}

#[test]
fn adoption_borrows_handles_and_finish_closes_them() {
    let process = duplicate_current(false).into_raw_handle();
    let thread = duplicate_current(true).into_raw_handle();
    // SAFETY: Each value was just duplicated for this test with no other
    // owner. The reply is consumed once to simulate the daemon's transfer.
    let app =
        unsafe { SuspendedApp::from_reply(response(handle_value(process), handle_value(thread))) }
            .unwrap();
    assert_eq!(app.launch_id(), "test-launch");
    assert_eq!(app.pid(), 19);
    assert_eq!(app.creation_time(), 134_089_812_947_121_104);
    assert_eq!(app.process_handle().as_raw_handle(), process);
    assert_eq!(app.thread_handle().as_raw_handle(), thread);

    for (outcome, name) in [
        (AppLaunchOutcome::Resumed, "resumed"),
        (AppLaunchOutcome::Terminated, "terminated"),
    ] {
        let body = app.settled_body(outcome).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"op": "app.launch_settled", "launch_id": "test-launch", "outcome": name}),
        );
    }
    assert!(is_open(process) && is_open(thread));
    app.finish();
    assert!(!is_open(process) && !is_open(thread));
}

#[test]
fn dropping_a_late_adoption_closes_both_handles() {
    let process = duplicate_current(false).into_raw_handle();
    let thread = duplicate_current(true).into_raw_handle();
    assert!(is_open(process) && is_open(thread));
    // SAFETY: Each value was just duplicated for this test with no other
    // owner. The reply is consumed once to simulate the daemon's transfer.
    let app =
        unsafe { SuspendedApp::from_reply(response(handle_value(process), handle_value(thread))) }
            .unwrap();
    drop(app);
    assert!(!is_open(process) && !is_open(thread));
}

#[test]
fn an_invalid_handle_still_closes_its_valid_companion() {
    let thread = duplicate_current(true).into_raw_handle();
    // SAFETY: The thread handle is an unowned live duplicate; zero is rejected.
    let error = unsafe { SuspendedApp::from_reply(response(0, handle_value(thread))) }.unwrap_err();
    assert!(matches!(error, AppLaunchError::InvalidProcessHandle));
    assert!(!is_open(thread));

    let process = duplicate_current(false).into_raw_handle();
    // SAFETY: The process handle is an unowned live duplicate, and the
    // INVALID_HANDLE_VALUE sentinel is rejected without adopting it.
    let error =
        unsafe { SuspendedApp::from_reply(response(handle_value(process), usize::MAX as u64)) }
            .unwrap_err();
    assert!(matches!(error, AppLaunchError::InvalidThreadHandle));
    assert!(!is_open(process));
}

#[test]
fn a_repeated_handle_is_rejected_and_closed_once() {
    let process = duplicate_current(false).into_raw_handle();
    let value = handle_value(process);
    // SAFETY: There is one live unowned duplicate in this malformed reply.
    let error = unsafe { SuspendedApp::from_reply(response(value, value)) }.unwrap_err();
    assert!(matches!(error, AppLaunchError::DuplicateHandles));
    assert!(!is_open(process));
}
