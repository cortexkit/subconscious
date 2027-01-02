use super::*;

#[cfg(target_os = "linux")]
#[path = "fence_tests.rs"]
mod fence_tests;
#[cfg(target_os = "linux")]
#[path = "linux_app.rs"]
pub(crate) mod linux_app;
#[cfg(any(windows, target_os = "linux"))]
#[path = "presence_tests.rs"]
mod presence_tests;
use crate::{
    control::ControlHandler,
    operator_apps::{OperatorAppPolicy, TestOperatorAppPolicy},
    registry::ConnectionId,
    router::{FrameSink, RouteCtx},
};
use semver::Version;
use serde_json::{json, Value};
use std::sync::Arc;
use subc_protocol::{Flags, FrameType, Priority};

const TEST_APP: &str = "test-app";

pub(super) fn test_policy() -> TestOperatorAppPolicy {
    TestOperatorAppPolicy {
        macos_enabled: false,
        windows_enabled: true,
        linux_enabled: true,
        app: TEST_APP,
        requirement: "always",
        floor: Version::new(1, 2, 10),
        windows_path: None,
        linux_path: None,
        windows_breakaway: true,
        linux_force_direct: true,
    }
}

fn test_handler() -> ControlHandler {
    ControlHandler::default().with_test_operator_app_policy(test_policy())
}

// Workspace builds turn on serde_json's preserve_order through another crate,
// so a Value's key order differs between `-p subc-daemon` and workspace test
// runs. Sort keys explicitly so the sample bytes are the same in both.
fn sorted_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, sorted_keys(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted_keys).collect()),
        other => other,
    }
}

#[tokio::test]
async fn app_open_vectors_match_real_handler_bytes() {
    use sha2::{Digest, Sha256};

    const PID: u32 = 4242;
    let directory =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/app-open-v1");
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let directory = if update {
        std::env::var_os("UPDATE_GOLDEN_DIR").map_or(directory, PathBuf::from)
    } else {
        directory
    };
    let mut sums = String::new();
    for case in [
        "after_exit",
        "already_running",
        "already_running_after_exit",
        "app_ended_at_start",
        "app_no_desktop",
        "app_not_installed",
        "app_open_disabled",
        "app_open_not_used",
        "app_unknown",
        "app_updating",
        "app_verification_failed",
        "launched",
        "linux_asset_missing",
        "linux_below_floor",
        "linux_digest_mismatch",
        "linux_digest_missing",
        "linux_index_missing",
        "linux_index_signature_invalid",
        "linux_install_unreadable",
        "linux_memfd_exec_denied",
    ] {
        let mut policy = test_policy();
        let linux_reason = case.strip_prefix("linux_");
        if linux_reason.is_some() {
            policy.app = "alfonso-desktop";
        }
        if case == "app_open_disabled" {
            policy.linux_enabled = false;
        }
        if linux_reason.is_some()
            || matches!(
                case,
                "launched" | "app_verification_failed" | "app_no_desktop" | "app_ended_at_start"
            )
        {
            // Only existence is checked before the injected launcher. The path
            // never reaches a frame, and no executable is run by this test.
            policy.linux_path = Some(std::env::current_exe().unwrap());
        }
        let mut handler = ControlHandler::default().with_test_operator_app_policy(policy);
        handler.app_open_test_platform = Some(if case == "app_open_not_used" {
            AppOpenPlatform::MacOS
        } else {
            AppOpenPlatform::Linux
        });
        use ImageRefusal::*;
        handler.app_open_test_launch = Some(match case {
            "app_verification_failed" => || {
                Err(AppOpenRefusal::verification_failed(
                    "installed app failed verification",
                ))
            },
            "app_no_desktop" => || Err(AppOpenRefusal::no_desktop()),
            "app_ended_at_start" => || Err(AppOpenRefusal::ended_at_start("exit code 1")),
            "linux_asset_missing" => || Err(AssetMissing.refusal()),
            "linux_below_floor" => || Err(BelowFloor.refusal()),
            "linux_digest_mismatch" => || Err(DigestMismatch.refusal()),
            "linux_digest_missing" => || Err(DigestMissing.refusal()),
            "linux_index_missing" => || Err(IndexMissing.refusal()),
            "linux_index_signature_invalid" => || Err(IndexSignatureInvalid.refusal()),
            "linux_install_unreadable" => || Err(InstallUnreadable.refusal()),
            "linux_memfd_exec_denied" => || Err(MemfdExecDenied.refusal()),
            _ => || Ok(PID),
        });
        if case == "app_updating" {
            handler.app_open_test_place = Some(Arc::new(|| {
                let sample = "../../vectors/ck-app-place-v1/waiting-placing.json";
                let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(sample);
                std::fs::read_to_string(path).unwrap()
            }));
        }
        if matches!(
            case,
            "after_exit" | "already_running" | "already_running_after_exit"
        ) {
            handler
                .launch_table
                .publish(TEST_APP, PID, live_process(), None);
        }
        if matches!(case, "after_exit" | "already_running_after_exit") {
            let caller_pid = if case == "after_exit" { PID } else { PID + 1 };
            handler = handler.with_caller_lookup_for_test(move |_| {
                crate::caller_identity::CallerIdentity::from_lookup_result(Some(
                    subc_os::socket_peer::SocketPeer {
                        pid: caller_pid,
                        executable: "fixture".into(),
                    },
                ))
            });
        }
        let handler = attach_app_open_handler(handler);
        let app = if linux_reason.is_some() {
            "alfonso-desktop"
        } else if case == "app_unknown" {
            "unknown-app"
        } else {
            TEST_APP
        };
        let request = if matches!(case, "after_exit" | "already_running_after_exit") {
            after_exit_frame(11, app)
        } else {
            app_open_frame(11, app)
        };
        let (ctx, _rx) = route_ctx(7);
        let replies = handler
            .handle_control_frame(&ctx, request.clone())
            .await
            .unwrap();
        assert_eq!(replies.len(), 1);
        let reply: Value = serde_json::from_slice(&replies[0].body).unwrap();
        let request: Value = serde_json::from_slice(&request.body).unwrap();
        let sample = match replies[0].header.ty {
            FrameType::Response => {
                let expected_status = if case == "already_running_after_exit" {
                    "already_running"
                } else {
                    case
                };
                assert_eq!(reply["status"], expected_status);
                assert_eq!(reply["pid"], PID);
                json!({"request":request, "reply":reply})
            }
            FrameType::Error => {
                if let Some(reason) = linux_reason {
                    assert_eq!(reply["code"], "app_verification_failed");
                    assert!(reply["message"]
                        .as_str()
                        .unwrap()
                        .starts_with(&format!("{reason}: ")));
                } else {
                    assert_eq!(reply["code"], case);
                }
                assert_eq!(reply.as_object().unwrap().len(), 2);
                json!({"request":request, "error":reply})
            }
            ty => panic!("unexpected app.open reply: {ty:?}"),
        };
        let mut bytes = serde_json::to_vec_pretty(&sorted_keys(sample)).unwrap();
        bytes.push(b'\n');
        let name = format!("{case}.json");
        if update {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join(&name), &bytes).unwrap();
        }
        assert_eq!(
            std::fs::read(directory.join(&name)).unwrap(),
            bytes,
            "{name}; regenerate with UPDATE_GOLDEN=1"
        );
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(&bytes)));
    }
    if update {
        std::fs::write(directory.join("SHA256SUMS"), &sums).unwrap();
    }
    assert_eq!(
        std::fs::read(directory.join("SHA256SUMS")).unwrap(),
        sums.as_bytes()
    );
}

fn route_ctx(
    connection: u64,
) -> (
    RouteCtx,
    tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    (
        RouteCtx {
            connection_id: ConnectionId::new(connection),
            egress: FrameSink::new(tx),
        },
        rx,
    )
}

fn app_open_frame(corr: u64, app: &str) -> Frame {
    app_open_request_frame(corr, subc_control::AppOpenRequest::new(app))
}

fn after_exit_frame(corr: u64, app: &str) -> Frame {
    app_open_request_frame(
        corr,
        subc_control::AppOpenRequest::new(app).with_after_exit(),
    )
}

fn app_open_request_frame(corr: u64, request: subc_control::AppOpenRequest) -> Frame {
    let body = serde_json::to_vec(&request).unwrap();
    Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        corr,
        body,
    )
    .unwrap()
}

fn attach_app_open_handler(handler: ControlHandler) -> Arc<ControlHandler> {
    let handler = Arc::new(handler);
    let _router = crate::router::Router::with_control_handler(Arc::clone(&handler));
    handler
}

#[cfg(any(windows, target_os = "linux"))]
async fn assert_app_open_status(
    handler: &ControlHandler,
    ctx: &RouteCtx,
    frame: Frame,
    status: &str,
    pid: u32,
) {
    let replies = handler.handle_control_frame(ctx, frame).await.unwrap();
    assert_eq!(
        response_body(&replies[0]),
        json!({"op":"app.open", "status":status, "pid":pid})
    );
}

#[cfg(any(windows, target_os = "linux"))]
async fn assert_worker_event(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<&'static str>,
    expected: &'static str,
) {
    let event = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
        .await
        .expect("the deferred open reports its progress");
    assert_eq!(event, Some(expected));
}

async fn call_app_open(handler: &ControlHandler, app: &str) -> Vec<Frame> {
    let (ctx, _rx) = route_ctx(7);
    handler
        .handle_control_frame(&ctx, app_open_frame(11, app))
        .await
        .unwrap()
}

fn error_code(frame: &Frame) -> (String, String) {
    assert_eq!(frame.header.ty, FrameType::Error);
    let body: Value = serde_json::from_slice(&frame.body).unwrap();
    (
        body["code"].as_str().unwrap().to_owned(),
        body["message"].as_str().unwrap_or_default().to_owned(),
    )
}

#[cfg(any(target_os = "linux", windows))]
fn response_body(frame: &Frame) -> Value {
    assert_eq!(
        frame.header.ty,
        FrameType::Response,
        "expected a response, got {:?}: {}",
        frame.header.ty,
        String::from_utf8_lossy(&frame.body)
    );
    serde_json::from_slice(&frame.body).unwrap()
}

/// Every answer of `ck` except a placement that runs right now opens what is
/// installed. A running app is never touched.
#[tokio::test]
async fn app_open_lets_ck_place_a_waiting_version_first() {
    for (answer, expected) in [
        ("placed", "launched"),
        ("waiting-app_running", "launched"),
        ("waiting-busy", "launched"),
        ("failed-place_failed", "launched"),
        ("waiting-placing", subc_control::APP_UPDATING),
        ("already_running", "already_running"),
    ] {
        static ANSWER: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
        let running = answer == "already_running";
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/ck-app-place-v1");
        let sample = if running { "waiting-placing" } else { answer };
        *ANSWER.lock().unwrap() =
            std::fs::read_to_string(directory.join(format!("{sample}.json"))).unwrap();
        let mut policy = test_policy();
        policy.linux_path = Some(std::env::current_exe().unwrap());
        let mut handler = ControlHandler::default().with_test_operator_app_policy(policy);
        handler.app_open_test_platform = Some(AppOpenPlatform::Linux);
        handler.app_open_test_launch = Some(|| Ok(4242));
        handler.app_open_test_place = Some(Arc::new(|| ANSWER.lock().unwrap().clone()));
        if running {
            publish_self(&handler.launch_table, TEST_APP);
        }
        let replies = call_app_open(&handler, TEST_APP).await;
        let body: Value = serde_json::from_slice(&replies[0].body).unwrap();
        let outcome = body.get("status").or(body.get("code")).unwrap();
        assert_eq!(outcome, expected, "{answer}: {body}");
    }
}

/// A live handle on this test process: alive on every platform, so decisions
/// and tables can be driven without spawning anything.
fn live_process() -> subc_os::Process {
    subc_os::Process::open(std::process::id())
        .unwrap()
        .expect("the test process is alive")
}

fn publish_self(table: &LaunchTable, app: &str) -> u64 {
    table.publish(app, std::process::id(), live_process(), None)
}

fn decide(policy: &OperatorAppPolicy, platform: AppOpenPlatform, app: &str) -> AppOpenDecision {
    decide_app_open(policy, &LaunchTable::new(), platform, app)
}

fn decide_code(decision: AppOpenDecision) -> &'static str {
    match decision {
        AppOpenDecision::Refuse(refusal) => refusal.code,
        AppOpenDecision::AlreadyRunning { .. } => "already_running",
        AppOpenDecision::Launch { .. } => "launched",
        #[cfg(any(windows, target_os = "linux"))]
        AppOpenDecision::LaunchTest => "launched",
    }
}

#[test]
fn decision_order_macos_and_other_never_launch() {
    let policy = OperatorAppPolicy::from(test_policy());
    let table = LaunchTable::new();
    // macOS answers `app_open_not_used` with the switch on and off, and for
    // an unknown app: it is the first check.
    for enabled in [false, true] {
        let mut policy = policy.clone();
        policy.macos_enabled = enabled;
        for app in [TEST_APP, "unknown"] {
            assert_eq!(
                decide_code(decide_app_open(
                    &policy,
                    &table,
                    AppOpenPlatform::MacOS,
                    app
                )),
                subc_control::APP_OPEN_NOT_USED,
                "enabled={enabled} app={app}"
            );
        }
    }
    assert_eq!(
        decide_code(decide(&policy, AppOpenPlatform::Other, TEST_APP)),
        subc_control::APP_OPEN_NOT_USED
    );
    // A macOS `app.open` over the wire is refused before any table or
    // filesystem state matters.
    let _ = table;
}

#[test]
fn decision_order_disabled_before_unknown() {
    let mut policy = test_policy();
    policy.windows_enabled = false;
    policy.linux_enabled = false;
    let policy = OperatorAppPolicy::from(policy);
    for platform in [AppOpenPlatform::Windows, AppOpenPlatform::Linux] {
        // Unknown app with the switch off: the switch is checked first.
        assert_eq!(
            decide_code(decide(&policy, platform, "unknown")),
            subc_control::APP_OPEN_DISABLED,
            "{platform:?}"
        );
        assert_eq!(
            decide_code(decide(&policy, platform, TEST_APP)),
            subc_control::APP_OPEN_DISABLED,
            "{platform:?}"
        );
    }
}

#[test]
fn decision_order_production_table_opens_only_the_installed_alfonso() {
    let mut policy = OperatorAppPolicy::default();
    // The developer's own computer can have the app installed.
    (policy.windows_path, policy.linux_path) = (None, None);
    assert_eq!(policy.app_id(), Some("alfonso-desktop"));
    assert_eq!(
        decide_code(decide(&policy, AppOpenPlatform::MacOS, "alfonso-desktop")),
        subc_control::APP_OPEN_NOT_USED
    );
    for platform in [AppOpenPlatform::Windows, AppOpenPlatform::Linux] {
        assert_eq!(
            decide_code(decide(&policy, platform, "alfonso-desktop")),
            subc_control::APP_NOT_INSTALLED,
            "{platform:?}"
        );
        for app in [TEST_APP, "unknown"] {
            assert_eq!(
                decide_code(decide(&policy, platform, app)),
                subc_control::APP_UNKNOWN,
                "{platform:?}"
            );
        }
    }
}

#[test]
fn decision_order_already_running_beats_not_installed() {
    // A live entry answers `already_running` even when the installed file is
    // gone: the running process is what the caller asked about. The policy
    // here names no install location at all, which would otherwise be
    // `app_not_installed`.
    let mut policy = test_policy();
    policy.windows_path = None;
    policy.linux_path = None;
    let policy = OperatorAppPolicy::from(policy);
    for platform in [AppOpenPlatform::Windows, AppOpenPlatform::Linux] {
        let table = LaunchTable::new();
        assert_eq!(
            decide_code(decide_app_open(&policy, &table, platform, TEST_APP)),
            subc_control::APP_NOT_INSTALLED,
            "{platform:?} without an entry"
        );
        let incarnation = publish_self(&table, TEST_APP);
        assert!(table.is_live_incarnation(TEST_APP, incarnation));
        match decide_app_open(&policy, &table, platform, TEST_APP) {
            AppOpenDecision::AlreadyRunning { pid } => {
                assert_eq!(pid, std::process::id());
            }
            other => panic!(
                "{platform:?}: expected already_running, got {}",
                decide_code(other)
            ),
        }
    }
}

#[test]
fn decision_order_unknown_then_not_installed_then_launch() {
    let policy = OperatorAppPolicy::from(test_policy());
    for platform in [AppOpenPlatform::Windows, AppOpenPlatform::Linux] {
        let table = LaunchTable::new();
        assert_eq!(
            decide_code(decide_app_open(&policy, &table, platform, "unknown")),
            subc_control::APP_UNKNOWN,
            "{platform:?}"
        );
        assert_eq!(
            decide_code(decide_app_open(&policy, &table, platform, TEST_APP)),
            subc_control::APP_NOT_INSTALLED,
            "{platform:?} with no install location"
        );
        // An existing file advances the decision to the launch step.
        let dir = cortexkit_test_support::ScratchDir::new("app-open-decide");
        let installed = dir.join("installed");
        std::fs::write(&installed, b"installed").unwrap();
        let mut policy = test_policy();
        if platform == AppOpenPlatform::Windows {
            policy.windows_path = Some(installed.clone());
        } else {
            policy.linux_path = Some(installed.clone());
        }
        let policy = OperatorAppPolicy::from(policy);
        match decide_app_open(&policy, &table, platform, TEST_APP) {
            AppOpenDecision::Launch { path } => assert_eq!(path, installed),
            other => panic!("{platform:?}: expected launch, got {}", decide_code(other)),
        }
    }
}

#[test]
fn launch_table_retires_dead_entries_and_reuses_nothing() {
    let table = LaunchTable::new();
    assert_eq!(table.live_entry(TEST_APP), None);
    assert_eq!(table.match_live_pid(TEST_APP, 1), None);
    assert!(!table.is_live_incarnation(TEST_APP, 1));

    let first = publish_self(&table, TEST_APP);
    let live = table.live_entry(TEST_APP).expect("just published");
    assert_eq!(live.pid, std::process::id());
    assert_eq!(live.incarnation, first);
    assert_eq!(table.match_live_pid(TEST_APP, live.pid), Some(first));
    assert_eq!(
        table.match_live_pid(TEST_APP, live.pid.wrapping_add(1)),
        None
    );
    assert!(table.is_live_incarnation(TEST_APP, first));
    assert!(!table.is_live_incarnation(TEST_APP, first.wrapping_add(1)));

    // Retirement closes the entry: the same numeric pid never matches again,
    // and the old incarnation never revalidates.
    table.retire(TEST_APP);
    assert_eq!(table.live_entry(TEST_APP), None);
    assert_eq!(table.match_live_pid(TEST_APP, live.pid), None);
    assert!(!table.is_live_incarnation(TEST_APP, first));

    // A replacement gets a fresh incarnation; the old one stays dead.
    let second = publish_self(&table, TEST_APP);
    assert_ne!(second, first);
    assert!(table.is_live_incarnation(TEST_APP, second));
    assert!(!table.is_live_incarnation(TEST_APP, first));
    // Publishing over a live entry retires it first: no entry leaks.
    let third = publish_self(&table, TEST_APP);
    assert!(!table.is_live_incarnation(TEST_APP, second));
    assert!(table.is_live_incarnation(TEST_APP, third));
}

#[test]
fn launch_table_reports_exit_as_dead() {
    // Publish a live child, end it, and require the table to read the exit
    // from its handle: the numeric pid alone must never read as live.
    #[cfg(unix)]
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    #[cfg(windows)]
    let mut child = std::process::Command::new("C:\\Windows\\System32\\cmd.exe")
        .args(["/c", "ping -n 30 127.0.0.1 >NUL"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    #[cfg(not(any(unix, windows)))]
    let mut child = {
        let _ = TEST_APP;
        unreachable!("this test runs on unix or Windows");
    };
    let pid = child.id();
    let table = LaunchTable::new();
    let process = subc_os::Process::open(pid).unwrap().unwrap();
    let incarnation = table.publish(TEST_APP, pid, process, None);
    assert!(table.is_live_incarnation(TEST_APP, incarnation));
    child.kill().unwrap();
    let _ = child.wait();
    // The handle reports the exit even though no wait on our side reaped
    // through the entry (the direct `Child` above is outside the table).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while table.live_entry(TEST_APP).is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "exited child still reads as live"
        );
        std::thread::yield_now();
    }
    assert!(!table.is_live_incarnation(TEST_APP, incarnation));
}

#[tokio::test]
async fn malformed_app_open_body_is_refused_before_any_check() {
    // No `app` field: the body cannot launch anything, whatever the platform.
    let (ctx, _rx) = route_ctx(7);
    let body = serde_json::to_vec(&json!({"op": "app.open"})).unwrap();
    let frame = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        11,
        body,
    )
    .unwrap();
    let replies = test_handler()
        .handle_control_frame(&ctx, frame)
        .await
        .unwrap();
    assert_eq!(replies.len(), 1);
    let (code, _) = error_code(&replies[0]);
    assert_eq!(code, "invalid_control_body");
}

#[tokio::test]
async fn enforce_mode_never_gates_app_open() {
    // `app.open` is classified `None` in the privileged-operation classifier:
    // even in `enforce` mode no prompt, decline or dispatch machinery engages.
    // The call answers with the platform's own code at once.
    #[cfg(windows)]
    let policy = {
        let mut policy = test_policy();
        // Reach the launch step, where the fail-closed default (no verifier
        // in a plain test build) refuses without prompting.
        policy.windows_path = Some(std::env::current_exe().unwrap());
        policy
    };
    #[cfg(not(windows))]
    let policy = test_policy();
    let handler = ControlHandler::default()
        .with_test_operator_app_policy(policy)
        .with_privileged_operator_prompt(crate::daemon_config::PrivilegedOperatorPrompt::Enforce);
    let replies = call_app_open(&handler, TEST_APP).await;
    assert_eq!(replies.len(), 1);
    match AppOpenPlatform::current() {
        AppOpenPlatform::MacOS | AppOpenPlatform::Other => {
            let (code, _) = error_code(&replies[0]);
            assert_eq!(code, subc_control::APP_OPEN_NOT_USED);
        }
        AppOpenPlatform::Linux => {
            // Force-direct with no install location: refused without a prompt.
            let (code, _) = error_code(&replies[0]);
            assert_eq!(code, subc_control::APP_NOT_INSTALLED);
        }
        AppOpenPlatform::Windows => {
            // No verifier in the test build: refused without a prompt.
            let (code, _) = error_code(&replies[0]);
            assert_eq!(code, subc_control::APP_VERIFICATION_FAILED);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    use std::{fs, io::Write as _, path::Path, sync::OnceLock};
    use subc_os::local_peer::{ObservedPeer as OsPeer, PeerObservation, PeerUser};

    #[test]
    fn unowned_entry_never_reaps_a_reserved_child_pid() {
        struct OwnedChild(std::process::Child);
        impl Drop for OwnedChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = OwnedChild(
            std::process::Command::new("/bin/sleep")
                .arg("0.05")
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let process = subc_os::Process::open(pid).unwrap().unwrap();
        let entry = super::super::LaunchEntry {
            trust: LaunchTrust::Release,
            incarnation: 1,
            pid,
            fence: None,
            process: LaunchProcess::Platform {
                start_time: subc_os::start_time(pid),
                process,
                child: None,
            },
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while subc_os::child_exit::observe(pid).unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "owned child did not exit"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // An unowned test entry knows a numeric PID, not this child handle. Even
        // if that PID now belongs to a leader retained unreaped to reserve its
        // process group, retiring the entry has no reap authority.
        entry.reap();
        assert!(
            subc_os::child_exit::observe(pid).unwrap().is_some(),
            "only the owner of the child handle may reap the reserved PID"
        );
        assert!(child.0.wait().unwrap().success());
    }

    pub(super) fn linux_policy(path: PathBuf) -> TestOperatorAppPolicy {
        TestOperatorAppPolicy {
            macos_enabled: false,
            windows_enabled: false,
            linux_enabled: true,
            app: TEST_APP,
            requirement: "always",
            floor: Version::new(1, 2, 10),
            windows_path: None,
            linux_path: Some(path),
            windows_breakaway: true,
            linux_force_direct: true,
        }
    }

    pub(super) fn launched_pid(frame: &Frame) -> u32 {
        let body = response_body(frame);
        assert_eq!(
            body["status"].as_str(),
            Some("launched"),
            "expected a launch reply, got {body}"
        );
        body["pid"].as_u64().expect("launch pid") as u32
    }

    pub(super) fn kill(pid: u32) {
        if let Some(process) = subc_os::Process::open(pid).unwrap() {
            let _ = process.signal(subc_os::Signal::Kill);
        }
    }

    /// Compile a C program for a test.
    pub(super) fn compile(source: &str, out: &Path) {
        let mut cc = std::process::Command::new("cc")
            .args(["-x", "c", "-pthread", "-o"])
            .arg(out)
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = cc.stdin.take().unwrap();
        stdin.write_all(source.as_bytes()).unwrap();
        drop(stdin);
        assert!(cc.wait().unwrap().success());
    }

    pub(super) fn sleeper(dir: &ScratchDir) -> PathBuf {
        static IMAGE: OnceLock<Vec<u8>> = OnceLock::new();
        let image = IMAGE.get_or_init(|| {
            let temp = ScratchDir::new("app-open-sleeper-build");
            let out = temp.join("sleeper");
            compile(
                "#include <unistd.h>\nint main(void) { alarm(30); for (;;) pause(); }\n",
                &out,
            );
            fs::read(out).unwrap()
        });
        let path = dir.join("sleeper");
        fs::write(&path, image).unwrap();
        path
    }

    pub(super) fn signed_handler(dir: &ScratchDir, installed: PathBuf) -> ControlHandler {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use cortexkit_release_index::linux::{current_path, stage_generation, LINUX_APP_ID};
        use ed25519_dalek::{Signer as _, SigningKey};
        use sha2::{Digest, Sha256};
        let seed = STANDARD
            .decode(
                include_str!(
                    "../../../cortexkit-release-index/tests/fixtures/index-signing-seed.b64"
                )
                .trim(),
            )
            .unwrap();
        let key = SigningKey::from_bytes(&seed.try_into().unwrap());
        let digest = format!("{:x}", Sha256::digest(fs::read(&installed).unwrap()));
        let asset = json!({"url":"https://invalid.example/app.zip", "sha256":"archive", "executable_sha256":digest});
        let bytes = serde_json::to_vec(&json!({
            "schema": 1, "channel": "test", "generated_at_ms": 0,
            "components": {LINUX_APP_ID: {"version": "1.2.10", "release":"test",
                "assets": {"linux-x64": {LINUX_APP_ID: asset}, "linux-arm64": {LINUX_APP_ID: asset}}}},
        })).unwrap();
        let signature = STANDARD.encode(key.sign(&bytes).to_bytes());
        let root = dir.join("release-index");
        let generation = stage_generation(&root, &bytes, &signature).unwrap();
        std::os::unix::fs::symlink(generation, current_path(&root)).unwrap();
        let mut handler =
            ControlHandler::default().with_test_operator_app_policy(linux_policy(installed));
        handler.operator_app_policy.linux_release_index_dir = Some(root);
        handler.operator_app_policy.release_index_test_key = Some(key.verifying_key().to_bytes());
        handler
    }

    /// Wait until the entry retires, so a directly spawned child is reaped
    /// through its retained handle instead of lingering as a zombie.
    pub(super) async fn wait_for_retire(handler: &ControlHandler) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while handler.launch_table.live_entry(TEST_APP).is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "killed app still reads as live"
            );
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn linux_direct_launch_reports_already_running_then_relaunches() {
        let dir = cortexkit_test_support::ScratchDir::new("app-open-relaunch");
        let handler = signed_handler(&dir, sleeper(&dir));
        let first = launched_pid(&call_app_open(&handler, TEST_APP).await[0]);
        let live = handler
            .launch_table
            .live_entry(TEST_APP)
            .expect("a launch entry is published before the reply");
        assert_eq!(live.pid, first);
        let first_incarnation = live.incarnation;

        // While the process lives, no second process starts: the same pid and
        // the same incarnation answer `already_running`.
        let replies = call_app_open(&handler, TEST_APP).await;
        let body = response_body(&replies[0]);
        assert_eq!(body["status"].as_str(), Some("already_running"));
        assert_eq!(body["pid"].as_u64(), Some(u64::from(first)));
        assert!(handler
            .launch_table
            .is_live_incarnation(TEST_APP, first_incarnation));

        // After the exit the entry retires, and the next call launches a new
        // process with a fresh incarnation: the old pid confers nothing.
        kill(first);
        wait_for_retire(&handler).await;
        assert!(!handler
            .launch_table
            .is_live_incarnation(TEST_APP, first_incarnation));
        let second = launched_pid(&call_app_open(&handler, TEST_APP).await[0]);
        let live = handler.launch_table.live_entry(TEST_APP).unwrap();
        assert_eq!(live.pid, second);
        assert_ne!(live.incarnation, first_incarnation);
        kill(second);
        wait_for_retire(&handler).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn linux_concurrent_app_open_launches_once_then_reports_already_running() {
        // Two calls racing the same app serialize on the handler's launch
        // lock: exactly one launch happens, and both answers name its pid.
        let dir = cortexkit_test_support::ScratchDir::new("app-open-race");
        let installed = sleeper(&dir);
        let handler = std::sync::Arc::new(signed_handler(&dir, installed));
        let start = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let first_gate = std::sync::Arc::clone(&start);
        let second_gate = std::sync::Arc::clone(&start);
        // One `Arc` per racer: the tables and the launch lock behind them
        // are shared, which is exactly what the test synchronizes on.
        let first_handler = std::sync::Arc::clone(&handler);
        let second_handler = std::sync::Arc::clone(&handler);
        let (first, second) = tokio::join!(
            async move {
                first_gate.wait().await;
                call_app_open(&first_handler, TEST_APP).await
            },
            async move {
                second_gate.wait().await;
                call_app_open(&second_handler, TEST_APP).await
            }
        );
        let mut launched = None;
        let mut running = None;
        for replies in [&first, &second] {
            assert_eq!(replies.len(), 1);
            let body = response_body(&replies[0]);
            match body["status"].as_str() {
                Some("launched") => launched = Some(body["pid"].as_u64().expect("launch pid")),
                Some("already_running") => {
                    running = Some(body["pid"].as_u64().expect("running pid"))
                }
                other => panic!("unexpected app.open answer: {other:?}"),
            }
        }
        let (launched, running) = (
            launched.expect("one call launched"),
            running.expect("one call found it running"),
        );
        assert_eq!(
            launched, running,
            "both answers name the single launched process"
        );
        let live = handler
            .launch_table
            .live_entry(TEST_APP)
            .expect("one live entry");
        assert_eq!(u64::from(live.pid), launched);
        kill(launched as u32);
        wait_for_retire(&handler).await;
    }

    #[tokio::test]
    async fn linux_launch_does_not_stamp_an_unverified_peer() {
        // A peer PID and program path without kernel peer evidence must not
        // add a trusted app identity to the connection.
        let dir = cortexkit_test_support::ScratchDir::new("app-open-nostamp");
        let installed = sleeper(&dir);
        let handler = signed_handler(&dir, installed.clone());
        let pid = launched_pid(&call_app_open(&handler, TEST_APP).await[0]);
        assert!(handler.launch_table.live_entry(TEST_APP).is_some());
        let (ctx, _rx) = route_ctx(21);
        handler.record_captured_peer(
            ctx.connection_id,
            subc_os::local_peer::CapturedPeer::from(OsPeer::Observed(PeerObservation {
                user: PeerUser::Uid(rustix::process::geteuid().as_raw()),
                pid,
                exe: Some(installed),
                signing_id: None,
            })),
        );
        assert!(
            handler
                .operator_apps
                .lock()
                .unwrap()
                .get(&ctx.connection_id)
                .is_none(),
            "a launch entry alone does not establish peer identity"
        );
        kill(pid);
        wait_for_retire(&handler).await;
    }

    #[tokio::test]
    async fn linux_restart_drops_entries_and_reconnects_unstamped() {
        // Installed-service restart at the handler level: launch entries die
        // with the daemon because they are memory-only. The launched process
        // survives outside the daemon's kill domain, and its new connection
        // is plain `direct` with no stamp.
        let dir = cortexkit_test_support::ScratchDir::new("app-open-restart");
        let installed = sleeper(&dir);
        let handler = signed_handler(&dir, installed.clone());
        let pid = launched_pid(&call_app_open(&handler, TEST_APP).await[0]);
        drop(handler);

        let process = subc_os::Process::open(pid)
            .unwrap()
            .expect("the launched process survives the restart");
        assert!(
            process.observe().is_some(),
            "the launched process is still running"
        );
        let restarted = ControlHandler::default()
            .with_test_operator_app_policy(linux_policy(installed.clone()));
        assert!(
            restarted.launch_table.live_entry(TEST_APP).is_none(),
            "a restarted daemon tracks no launch"
        );
        let (ctx, _rx) = route_ctx(23);
        restarted.record_captured_peer(
            ctx.connection_id,
            subc_os::local_peer::CapturedPeer::from(OsPeer::Observed(PeerObservation {
                user: PeerUser::Uid(rustix::process::geteuid().as_raw()),
                pid,
                exe: Some(installed),
                signing_id: None,
            })),
        );
        assert!(
            restarted
                .operator_apps
                .lock()
                .unwrap()
                .get(&ctx.connection_id)
                .is_none(),
            "a post-restart connection is unstamped"
        );
        kill(pid);
        use rustix::process::{waitpid, Pid, WaitOptions};
        waitpid(Pid::from_raw(pid as i32), WaitOptions::empty()).unwrap();
    }

    #[test]
    fn linux_sealed_copy_stops_at_the_size_limit() {
        // A file longer than the limit is refused once the copy passes it,
        // so an approved path that grows without end costs bounded memory.
        let dir = ScratchDir::new("app-open-limit");
        let path = dir.join("app");
        fs::write(&path, vec![7u8; 4096]).unwrap();
        let digest =
            crate::operator_apps::checksum_builds::hash_image(&fs::read(&path).unwrap()[..])
                .unwrap();
        assert!(matches!(
            linux::sealed_copy_limited(&path, 4095),
            Err(ImageRefusal::TooLarge)
        ));
        assert_eq!(linux::sealed_copy_limited(&path, 4096).unwrap().1, digest);
    }

    #[test]
    fn linux_environment_passes_only_the_session_allowlist() {
        let keep = [
            "HOME",
            "USER",
            "LOGNAME",
            "PATH",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "TZ",
            "DISPLAY",
            "XAUTHORITY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "XDG_CURRENT_DESKTOP",
            "XDG_SESSION_TYPE",
            "XMODIFIERS",
            "DBUS_SESSION_BUS_ADDRESS",
            "RUNE_LINUX_FRAME",
            "CK_RELEASE_INDEX_URL",
        ];
        let scrub = [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "LD_AUDIT",
            "GCONV_PATH",
            "LOCPATH",
            "VK_ICD_FILENAMES",
            "GTK_MODULES",
            "GIO_EXTRA_MODULES",
            "FOO_PATH",
            "GTK_IM_MODULE",
            "QT_IM_MODULE",
            "XDG_DATA_DIRS",
            "XDG_CONFIG_DIRS",
            "RUNE_OTHER",
            "LC",
            "VK_LOADER_LAYERS_DISABLE",
            "VK_LOADER_LAYERS_ENABLE",
        ];
        let vars = keep
            .into_iter()
            .chain(scrub)
            .map(|name| (name.into(), "inherited".into()));
        let envp = linux::app_environment(vars).unwrap();
        let got = envp
            .iter()
            .map(|assignment| assignment.to_str().unwrap())
            .collect::<Vec<_>>();
        // The daemon's own settings come last and cannot be inherited.
        let expected = keep
            .map(|name| format!("{name}=inherited"))
            .into_iter()
            .chain([
                "XDG_DATA_DIRS=/usr/local/share:/usr/share:/var/lib/snapd/desktop\
                 :/var/lib/flatpak/exports/share:/run/current-system/sw/share"
                    .to_owned(),
                "VK_LOADER_LAYERS_DISABLE=~implicit~".to_owned(),
            ])
            .collect::<Vec<_>>();
        assert_eq!(got, expected);
    }

    #[test]
    fn linux_scope_passes_only_the_child_pid_to_root_busctl() {
        let dir = ScratchDir::new("app-open-busctl");
        let fake = dir.join("busctl");
        fs::copy("/bin/true", &fake).unwrap();
        assert!(subc_os::user_scope::trusted_busctl(&[&fake]).is_none());
        let trusted = Path::new("/usr/bin/busctl");
        let command = subc_os::user_scope::scope_command(trusted, "app-test.scope", 1234);
        assert_eq!(command.get_program(), trusted);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "--user",
                "--timeout=2s",
                "call",
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "StartTransientUnit",
                "ssa(sv)a(sa(sv))",
                "app-test.scope",
                "fail",
                "1",
                "PIDs",
                "au",
                "1",
                "1234",
                "0",
            ]
        );
    }

    #[tokio::test]
    async fn linux_cancelled_handler_removes_the_pending_entry_and_fork_descriptors() {
        use std::{collections::HashSet, sync::Arc, time::Duration};

        let pipes = |dir: &Path| -> HashSet<PathBuf> {
            fs::read_dir(dir)
                .unwrap()
                .filter_map(|entry| {
                    let path = fs::read_link(entry.ok()?.path()).ok()?;
                    path.to_str()?.starts_with("pipe:[").then_some(path)
                })
                .collect()
        };
        let dir = ScratchDir::new("app-open-cancel");
        let pause = dir.join("pause.pid");
        let mut handler = signed_handler(&dir, sleeper(&dir));
        handler.operator_app_policy.linux_test_pause = Some(pause.clone());
        let handler = Arc::new(handler);
        let task = tokio::spawn({
            let handler = Arc::clone(&handler);
            async move { call_app_open(&handler, TEST_APP).await }
        });
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = fs::read_to_string(&pause) {
                    // Closing inherited descriptors precedes setpgid in the
                    // child. Don't sample its pipes until that has happened.
                    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
                    let group = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(2);
                    if group == Some(&pid) {
                        break pid.parse::<u32>().unwrap();
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let child_dir = PathBuf::from(format!("/proc/{pid}"));
        let child_pipes = pipes(&child_dir.join("fd"));
        assert_eq!(child_pipes.len(), 2, "child retained unexpected pipes");
        let parent_dir = Path::new("/proc/self/fd");
        assert!(child_pipes.is_subset(&pipes(parent_dir)));
        let mut phase = handler
            .launch_table
            .observe_linux_launch(TEST_APP, pid)
            .unwrap();
        assert_eq!(*phase.borrow_and_update(), LinuxLaunchPhase::Pending);
        assert!(handler.launch_table.live_entry(TEST_APP).is_none());
        assert!(handler
            .launch_table
            .observe_linux_launch(TEST_APP, pid + 1)
            .is_none());

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!child_dir.exists(), "cancelled child was not reaped");
        assert!(
            child_pipes.is_disjoint(&pipes(parent_dir)),
            "a handoff pipe leaked"
        );
        phase.changed().await.unwrap();
        assert_eq!(*phase.borrow_and_update(), LinuxLaunchPhase::Failed);
        assert!(!handler.launch_table.lock().contains_key(TEST_APP));

        fs::remove_file(&pause).unwrap();
        let next = tokio::spawn({
            let handler = Arc::clone(&handler);
            async move { call_app_open(&handler, TEST_APP).await }
        });
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = fs::read_to_string(&pause) {
                    break pid.parse().unwrap();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let mut phase = handler
            .launch_table
            .observe_linux_launch(TEST_APP, pid)
            .unwrap();
        assert_eq!(*phase.borrow_and_update(), LinuxLaunchPhase::Pending);
        fs::write(pause.with_extension("release"), b"").unwrap();
        assert_eq!(launched_pid(&next.await.unwrap()[0]), pid);
        phase.changed().await.unwrap();
        assert_eq!(
            Some(match *phase.borrow_and_update() {
                LinuxLaunchPhase::Live(live) => live,
                phase => panic!("expected a live launch; got {phase:?}"),
            }),
            handler.launch_table.live_entry(TEST_APP)
        );
        kill(pid);
        wait_for_retire(&handler).await;
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_app_open_is_never_used() {
    // macOS answers `app_open_not_used` with the switch on and off, for a
    // known app with an install location and for an unknown app: launching
    // through the daemon is not how macOS apps start.
    let mut policy = test_policy();
    policy.macos_enabled = true;
    policy.linux_path = Some(std::env::current_exe().unwrap());
    let handler = ControlHandler::default().with_test_operator_app_policy(policy);
    for app in [TEST_APP, "unknown"] {
        let replies = call_app_open(&handler, app).await;
        assert_eq!(replies.len(), 1);
        let (code, _) = error_code(&replies[0]);
        assert_eq!(code, subc_control::APP_OPEN_NOT_USED, "app={app}");
    }
}
#[cfg(windows)]
mod windows_tests {
    use super::*;
    use subc_os::local_peer::{ObservedPeer as OsPeer, PeerObservation, PeerUser};

    pub(super) fn windows_policy(path: PathBuf) -> TestOperatorAppPolicy {
        TestOperatorAppPolicy {
            macos_enabled: false,
            windows_enabled: true,
            linux_enabled: false,
            app: TEST_APP,
            requirement: "always",
            floor: Version::new(1, 2, 10),
            windows_path: Some(path),
            linux_path: None,
            windows_breakaway: false,
            linux_force_direct: false,
        }
    }

    /// The no-arguments long-lived fixture: a GUI app that stays running with
    /// null stdio, exactly as `app.open` launches it (the wire carries no
    /// arguments).
    fn notepad() -> PathBuf {
        let system_root = std::env::var("SystemRoot").expect("SystemRoot is always set");
        let path = PathBuf::from(system_root)
            .join("System32")
            .join("notepad.exe");
        assert!(
            path.exists(),
            "notepad.exe is the no-args long-lived fixture: {}",
            path.display()
        );
        path
    }

    fn copy_test_exe(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("subc-app-open-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("app.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
        copy
    }

    const APP_FIXTURE: &str = "app_open::tests::windows_tests::windows_app_fixture";
    const APP_FIXTURE_PARK: &str = "SUBC_TEST_WINDOWS_APP_FIXTURE";

    /// A long-lived app stand-in: this test binary, launched by the daemon
    /// with arguments that select only this test, parks until stopped.
    #[test]
    fn windows_app_fixture() {
        if std::env::var_os(APP_FIXTURE_PARK).is_some() {
            loop {
                std::thread::park();
            }
        }
    }

    pub(super) fn with_app_fixture(mut handler: ControlHandler) -> ControlHandler {
        handler.windows_app_fixture = Some(WindowsAppFixture {
            args: ["--exact", APP_FIXTURE].map(Into::into).to_vec(),
            environment: vec![(APP_FIXTURE_PARK.into(), "1".into())],
        });
        handler
    }

    /// A pipe client capture for `pid`, with the creation time the accept
    /// path records for a process that existed when it connected.
    pub(super) fn pipe_peer(pid: u32) -> subc_os::local_peer::CapturedPeer {
        let started = subc_os::Process::open(pid)
            .ok()
            .flatten()
            .and_then(|process| process.observe())
            .map(|observed| observed.start_time);
        pipe_peer_started(pid, started)
    }

    fn pipe_peer_started(pid: u32, started: Option<u64>) -> subc_os::local_peer::CapturedPeer {
        subc_os::local_peer::CapturedPeer::from(OsPeer::Observed(PeerObservation {
            user: PeerUser::Sid("S-1-5-21-1".to_string()),
            pid,
            exe: None,
            signing_id: None,
        }))
        .with_windows_start_time(started)
    }

    fn spawn_attempts(handler: &ControlHandler) -> u64 {
        handler
            .windows_spawn_attempts
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(super) fn stop_windows_process(pid: u32) {
        if let Some(process) = subc_os::Process::open(pid).unwrap() {
            if let Some(observed) = process.observe() {
                let _ = process.force_stop(observed.start_time, std::time::Duration::from_secs(10));
            }
        }
    }

    pub(super) async fn wait_for_retire(handler: &ControlHandler) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while handler.launch_table.live_entry(TEST_APP).is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "stopped app still reads as live"
            );
            tokio::task::yield_now().await;
        }
    }

    fn launched_pid_of(frame: &Frame) -> u32 {
        let body = response_body(frame);
        assert_eq!(
            body["status"].as_str(),
            Some("launched"),
            "expected a launch reply, got {body}"
        );
        body["pid"].as_u64().expect("launch pid") as u32
    }

    fn after_exit_handler(name: &str) -> (ControlHandler, PathBuf) {
        let path = copy_test_exe(name);
        let mut policy = windows_policy(path.clone());
        policy.windows_enabled = false;
        let handler = with_app_fixture(
            ControlHandler::default()
                .with_test_operator_app_policy(policy)
                .with_test_checksum_build(&path),
        );
        crate::operator_confirm::tests::approve_immediately(&handler);
        (handler, path)
    }

    #[tokio::test]
    async fn windows_app_open_after_exit_relaunches_once_without_the_connection() {
        let (mut handler, image) = after_exit_handler("after-exit");
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        handler.app_open_after_exit.test_events = Some(events_tx);
        let first = launched_pid_of(&call_app_open(&handler, TEST_APP).await[0]);
        let old = handler.launch_table.live_entry(TEST_APP).unwrap();
        assert_eq!(first, old.pid);
        let placed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let did_place = Arc::clone(&placed);
        handler.app_open_test_place = Some(Arc::new(move || {
            did_place.store(true, Ordering::SeqCst);
            r#"{"schema":"ck.app.place/v1","state":"placed","version":"1.2.10","reopened":false,"reason":null,"sentence":""}"#.into()
        }));
        let handler = attach_app_open_handler(handler);
        let (ctx, _rx) = route_ctx(7);
        handler.record_captured_peer(ctx.connection_id, pipe_peer(first));
        for corr in [1, 2] {
            assert_app_open_status(
                &handler,
                &ctx,
                after_exit_frame(corr, TEST_APP),
                "after_exit",
                first,
            )
            .await;
        }
        assert_worker_event(&mut events, "started").await;
        assert!(!placed.load(Ordering::SeqCst));
        handler.cleanup_connection(ctx.connection_id).unwrap();
        drop(ctx);
        stop_windows_process(first);
        assert_worker_event(&mut events, "launched").await;
        // This is a test build: it runs from its own folder, so its opening is no
        // moment for a release that waits. The Linux tests cover that case.
        assert!(!placed.load(Ordering::SeqCst));
        let new = handler.launch_table.live_entry(TEST_APP).unwrap();
        assert_ne!(new.pid, first);
        assert_ne!(new.incarnation, old.incarnation);
        assert_eq!(spawn_attempts(&handler), 2);
        assert!(
            events.try_recv().is_err(),
            "one wait and one background open"
        );
        stop_windows_process(new.pid);
        wait_for_retire(&handler).await;
        let _ = std::fs::remove_dir_all(image.parent().unwrap());
    }

    #[tokio::test]
    async fn windows_app_open_after_exit_requires_the_live_pipe_opener_and_the_flag() {
        let (mut handler, image) = after_exit_handler("after-exit-caller");
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        handler.app_open_after_exit.test_events = Some(events_tx);
        let handler = attach_app_open_handler(handler);
        let first = launched_pid_of(&call_app_open(&handler, TEST_APP).await[0]);
        let (ctx, _rx) = route_ctx(7);
        handler.record_captured_peer(ctx.connection_id, pipe_peer(first));
        assert_app_open_status(
            &handler,
            &ctx,
            app_open_frame(1, TEST_APP),
            "already_running",
            first,
        )
        .await;
        handler.record_captured_peer(ctx.connection_id, pipe_peer(std::process::id()));
        assert_app_open_status(
            &handler,
            &ctx,
            after_exit_frame(2, TEST_APP),
            "already_running",
            first,
        )
        .await;
        let birth = subc_os::Process::open(first)
            .unwrap()
            .unwrap()
            .observe()
            .unwrap()
            .start_time;
        handler.record_captured_peer(ctx.connection_id, pipe_peer_started(first, Some(birth - 1)));
        assert_app_open_status(
            &handler,
            &ctx,
            after_exit_frame(3, TEST_APP),
            "already_running",
            first,
        )
        .await;
        stop_windows_process(first);
        wait_for_retire(&handler).await;
        assert!(
            events.try_recv().is_err(),
            "none of the requests starts a wait"
        );
        assert_eq!(spawn_attempts(&handler), 1);
        let _ = std::fs::remove_dir_all(image.parent().unwrap());
    }

    #[tokio::test]
    async fn windows_app_open_after_exit_times_out_without_relaunching() {
        let (mut handler, image) = after_exit_handler("after-exit-timeout");
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        handler.app_open_after_exit.test_events = Some(events_tx);
        handler.app_open_after_exit.test_limit = Some(std::time::Duration::from_millis(100));
        let handler = attach_app_open_handler(handler);
        let first = launched_pid_of(&call_app_open(&handler, TEST_APP).await[0]);
        let (ctx, _rx) = route_ctx(7);
        handler.record_captured_peer(ctx.connection_id, pipe_peer(first));
        assert_app_open_status(
            &handler,
            &ctx,
            after_exit_frame(1, TEST_APP),
            "after_exit",
            first,
        )
        .await;
        assert_worker_event(&mut events, "started").await;
        assert_worker_event(&mut events, "still_running").await;
        assert_eq!(
            handler.launch_table.live_entry(TEST_APP).unwrap().pid,
            first
        );
        stop_windows_process(first);
        wait_for_retire(&handler).await;
        assert_eq!(spawn_attempts(&handler), 1);
        let _ = std::fs::remove_dir_all(image.parent().unwrap());
    }

    #[test]
    fn windows_environment_takes_system_locations_from_the_system() {
        // Per-user values pass through from the daemon; the system locations
        // and PATH come only from what the system reports, so a per-user
        // override of SystemRoot or ProgramFiles never reaches the app, and
        // code-loading variables are dropped.
        let keep = [
            "APPDATA",
            "CK_RELEASE_INDEX_URL",
            "COMPUTERNAME",
            "HOMEDRIVE",
            "HOMEPATH",
            "LANG",
            "LOCALAPPDATA",
            "NUMBER_OF_PROCESSORS",
            "OS",
            "PATHEXT",
            "PROCESSOR_ARCHITECTURE",
            "TEMP",
            "TMP",
            "TZ",
            "USERDOMAIN",
            "USERNAME",
            "USERPROFILE",
        ];
        let scrub = [
            "SystemRoot",
            "windir",
            "SystemDrive",
            "ComSpec",
            "ProgramFiles",
            "ProgramData",
            "CommonProgramFiles",
            "ALLUSERSPROFILE",
            "PUBLIC",
            "PATH",
            "WEBVIEW2_BROWSER_EXECUTABLE_FOLDER",
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            "__COMPAT_LAYER",
            "COR_PROFILER",
        ];
        let vars = keep
            .into_iter()
            .chain(scrub)
            .map(|name| (name.into(), r"C:\inherited".into()));
        let system = [
            ("SystemRoot", r"C:\Windows"),
            ("windir", r"C:\Windows"),
            ("ProgramFiles", r"C:\Program Files"),
        ]
        .map(|(name, value)| (name.into(), value.into()));
        let got = windows_app_environment(vars, &system, &[])
            .unwrap()
            .entries()
            .into_iter()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().to_uppercase(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut expected = keep
            .map(|name| (name.to_uppercase(), r"C:\inherited".to_owned()))
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>();
        expected.insert("SYSTEMROOT".into(), r"C:\Windows".into());
        expected.insert("WINDIR".into(), r"C:\Windows".into());
        expected.insert("PROGRAMFILES".into(), r"C:\Program Files".into());
        expected.insert(
            "PATH".into(),
            r"C:\Windows\System32;C:\Windows;C:\Windows\System32\Wbem;C:\Windows\System32\WindowsPowerShell\v1.0".into(),
        );
        assert_eq!(got, expected);
    }

    #[tokio::test]
    async fn windows_launch_verifies_resumes_tracks_flashes_and_relaunches() {
        let flashed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let flashed_hook = std::sync::Arc::clone(&flashed);
        let path = copy_test_exe("relaunch");
        let mut policy = windows_policy(path.clone());
        policy.windows_enabled = false;
        let handler = with_app_fixture(
            ControlHandler::default()
                .with_test_operator_app_policy(policy)
                .with_test_checksum_build(&path)
                .with_test_windows_flash(std::sync::Arc::new(move |pid| {
                    flashed_hook.lock().unwrap().push(pid);
                })),
        );

        crate::operator_confirm::tests::approve_immediately(&handler);

        // The approved test digest lets the child launch with the release
        // switch off. The child is bound before it resumes.
        let first = launched_pid_of(&call_app_open(&handler, TEST_APP).await[0]);
        assert_eq!(spawn_attempts(&handler), 1);
        let live = handler
            .launch_table
            .live_entry(TEST_APP)
            .expect("the entry is published before the image runs");
        assert_eq!(live.pid, first);
        assert!(live.test_build);
        let peer = pipe_peer(first);
        let (stamp, admission) = handler.observe_windows_launch(&peer).unwrap();
        assert!(stamp.test_launch && admission.allows_mark().await);
        let first_incarnation = live.incarnation;

        // While it lives, `app.open` starts nothing and only flashes: the
        // spawn count is unchanged and the flash hook saw the pid.
        let replies = call_app_open(&handler, TEST_APP).await;
        let body = response_body(&replies[0]);
        assert_eq!(body["status"].as_str(), Some("already_running"));
        assert_eq!(body["pid"].as_u64(), Some(u64::from(first)));
        assert_eq!(spawn_attempts(&handler), 1);
        assert_eq!(*flashed.lock().unwrap(), vec![first]);

        // After the exit the entry retires, and the next call re-verifies the
        // current bytes and launches a new process with a fresh incarnation.
        stop_windows_process(first);
        wait_for_retire(&handler).await;
        assert!(!handler
            .launch_table
            .is_live_incarnation(TEST_APP, first_incarnation));
        let second = launched_pid_of(&call_app_open(&handler, TEST_APP).await[0]);
        let live = handler.launch_table.live_entry(TEST_APP).unwrap();
        assert_eq!(live.pid, second);
        assert_ne!(live.incarnation, first_incarnation);
        assert_eq!(spawn_attempts(&handler), 2);
        stop_windows_process(second);
        wait_for_retire(&handler).await;
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn windows_changed_file_refused() {
        use std::io::Write as _;
        let copy = swappable_tool("digest-changed");
        let handler = ControlHandler::default()
            .with_test_operator_app_policy(windows_policy(copy.clone()))
            .with_test_checksum_build(&copy);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&copy)
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        let replies = call_app_open(&handler, TEST_APP).await;
        assert_eq!(
            replies[0].header.ty,
            FrameType::Error,
            "a different digest must not start"
        );
        let body: serde_json::Value = serde_json::from_slice(&replies[0].body).unwrap();
        assert_eq!(body["code"], subc_control::APP_VERIFICATION_FAILED);
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("digest_changed:"));
        assert_eq!(spawn_attempts(&handler), 0);
        assert!(handler.launch_table.live_entry(TEST_APP).is_none());
        assert!(handler.operator_apps.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(copy.parent().unwrap());
    }

    /// A customer's first start: the shipped switch and floor, the signed list
    /// that setup kept and the program that setup installed. No test build is
    /// approved here.
    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn windows_released_app_is_recognised_only_as_listed_and_opened_by_the_daemon() {
        use crate::program_origin::unstamped::tests::{component, publish, release_test_sandbox};
        let Some(sandbox) = release_test_sandbox(concat!(
            module_path!(),
            "::windows_released_app_is_recognised_only_as_listed_and_opened_by_the_daemon"
        )) else {
            return;
        };
        let installed = copy_test_exe("released");
        let digest = image_digest(std::fs::File::open(&installed).unwrap()).unwrap();
        let root = sandbox.join("release-index");
        let list = |version: &str| {
            let app = component(json!(version), "alfonso-desktop", &digest);
            publish(&root, &json!({"alfonso-desktop": app}), true);
        };
        let shipped = OperatorAppPolicy::default();
        let mut policy = windows_policy(installed.clone());
        policy.windows_enabled = shipped.windows_enabled;
        policy.floor = shipped.release_floor().clone();
        let mut handler =
            with_app_fixture(ControlHandler::default().with_test_operator_app_policy(policy));
        handler.operator_app_policy.windows_release_index_dir = Some(root.clone());

        for version in ["0.2.0", "0.2.1-rc.1", "0.2"] {
            list(version);
            let (code, _) = error_code(&call_app_open(&handler, TEST_APP).await[0]);
            assert_eq!(code, subc_control::APP_VERIFICATION_FAILED, "{version}");
            assert_eq!(spawn_attempts(&handler), 0, "{version}");
        }
        for version in ["0.2.1", "0.2.2", "1.0.0"] {
            list(version);
            let pid = launched_pid_of(&call_app_open(&handler, TEST_APP).await[0]);
            assert!(
                !handler
                    .launch_table
                    .live_entry(TEST_APP)
                    .unwrap()
                    .test_build
            );
            let (ctx, _rx) = route_ctx(51);
            handler.record_captured_peer(ctx.connection_id, pipe_peer(pid));
            let stamps = || handler.operator_apps.lock().unwrap();
            assert_eq!(stamps()[&ctx.connection_id].app.pid, pid, "{version}");

            // The same file, started by the person instead of the daemon.
            let mut direct = std::process::Command::new(&installed)
                .args(["--exact", APP_FIXTURE])
                .env(APP_FIXTURE_PARK, "1")
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let (other, _rx) = route_ctx(52);
            handler.record_captured_peer(other.connection_id, pipe_peer(direct.id()));
            assert!(!stamps().contains_key(&other.connection_id), "{version}");
            direct.kill().unwrap();
            direct.wait().unwrap();
            stop_windows_process(pid);
            wait_for_retire(&handler).await;
        }

        let attempts = spawn_attempts(&handler);
        list("0.2.1");
        std::io::Write::write_all(
            &mut std::fs::OpenOptions::new()
                .append(true)
                .open(&installed)
                .unwrap(),
            b"changed",
        )
        .unwrap();
        let (code, message) = error_code(&call_app_open(&handler, TEST_APP).await[0]);
        assert_eq!(code, subc_control::APP_VERIFICATION_FAILED);
        assert!(message.starts_with("digest_mismatch: "), "{message}");
        assert_eq!(spawn_attempts(&handler), attempts);
        let _ = std::fs::remove_dir_all(installed.parent().unwrap());
    }

    #[tokio::test]
    async fn windows_untrackable_launch_is_stopped_and_publishes_nothing() {
        // A launch whose tracking handle cannot be opened is stopped before
        // it runs: the child is killed and reaped synchronously, the refusal
        // names verification failure, and no entry is published.
        let copy = copy_test_exe("untracked");
        let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let started_hook = std::sync::Arc::clone(&started);
        let track: WindowsTrackFn = std::sync::Arc::new(move |pid| {
            started_hook.lock().unwrap().push(pid);
            Err(std::io::Error::other(
                "the tracking handle cannot be opened",
            ))
        });
        let handler = ControlHandler::default()
            .with_test_operator_app_policy(windows_policy(copy.clone()))
            .with_test_checksum_build(&copy)
            .with_test_windows_track(track);
        let replies = call_app_open(&handler, TEST_APP).await;
        assert_eq!(replies.len(), 1);
        let (code, _) = error_code(&replies[0]);
        assert_eq!(code, subc_control::APP_VERIFICATION_FAILED);
        assert_eq!(
            spawn_attempts(&handler),
            1,
            "the child started before tracking failed"
        );
        assert!(handler.launch_table.live_entry(TEST_APP).is_none());
        assert!(handler.operator_apps.lock().unwrap().is_empty());
        // The started child was stopped, not orphaned: its pid names no
        // live process.
        let started = started.lock().unwrap();
        assert_eq!(started.len(), 1);
        let observed = subc_os::Process::open(started[0])
            .unwrap()
            .and_then(|process| process.observe());
        assert!(observed.is_none(), "a stopped child must not read as live");
        let _ = std::fs::remove_dir_all(copy.parent().unwrap());
    }

    #[test]
    fn windows_spawn_flags_keep_suspend_no_window_and_breakaway() {
        // The production mask is pinned bit by bit: a child that runs before
        // it is bound, flashes a console window, or joins the daemon's root
        // job breaks the launch contract. Tests clear only the breakaway bit,
        // where the job running the tests forbids it; the no-breakaway spawn
        // stays outside a job because a test handler creates none.
        assert_eq!(
            windows_creation_flags(true),
            subc_jobobject::CONTAINMENT_CREATION_FLAGS | 0x0100_0000
        );
        assert_eq!(
            windows_creation_flags(false),
            subc_jobobject::CONTAINMENT_CREATION_FLAGS
        );
    }

    /// A side-effect-free console tool copied to a temp dir, so the test can
    /// attempt a parent swap around it. It exits at once with no arguments,
    /// so a launch that proceeds on the original bytes ends by itself.
    fn swappable_tool(name: &str) -> PathBuf {
        let tool = PathBuf::from(std::env::var("SystemRoot").expect("SystemRoot is always set"))
            .join("System32")
            .join("whoami.exe");
        assert!(tool.exists(), "whoami.exe must exist: {}", tool.display());
        let dir = std::env::temp_dir().join(format!("subc-app-open-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("app.exe");
        std::fs::copy(&tool, &copy).unwrap();
        copy
    }

    #[tokio::test]
    async fn windows_source_swap_after_verification_cannot_change_what_runs() {
        // The launch runs the daemon's own verified copy. Moving the source's
        // folder away and putting other bytes at the approved path after
        // verification changes nothing: the verified copy still starts. A
        // launch that reopened the original path would fail on these bytes.
        let source = swappable_tool("subst");
        let handler = ControlHandler::default()
            .with_test_operator_app_policy(windows_policy(source.clone()))
            .with_test_checksum_build(&source);
        let copies = handler.operator_app_policy.windows_launch_copies.clone();
        let verified = select_verified_image(
            &handler.operator_app_policy,
            None,
            windows_private_copy(
                copies,
                handler.operator_app_policy.windows_launch_anchor.clone(),
            ),
        )
        .unwrap();
        let folder = source.parent().unwrap();
        let moved = folder.with_extension("moved");
        std::fs::rename(folder, &moved).expect("the source is no longer held after copying");
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(&source, b"not the verified program").unwrap();
        handler
            .windows_start_copy(TEST_APP, verified)
            .expect("the verified copy starts");
        assert_eq!(spawn_attempts(&handler), 1);
        assert!(handler.operator_apps.lock().unwrap().is_empty());
        // The tool runs and exits by itself.
        wait_for_retire(&handler).await;
        let _ = std::fs::remove_dir_all(&moved);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn windows_held_handle_pins_the_file_and_binds_the_spawn() {
        // The held read-sharing handle denies renaming the installed file, so
        // a leaf substitution cannot land while verification and spawn run.
        // A suspended spawn then binds to the pinned bytes without resuming
        // the test binary: the image comparison passes on the original file.
        let copy = copy_test_exe("pin");
        let capture = subc_os::ExecutableCapture::open_immutable(&copy).unwrap();
        assert!(
            std::fs::rename(&copy, copy.with_extension("moved")).is_err(),
            "the held handle must pin the installed file"
        );
        assert!(std::fs::OpenOptions::new().write(true).open(&copy).is_err());
        let mut command = std::process::Command::new(capture.path());
        subc_jobobject::suspend_on_create(&mut command);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = command.spawn().unwrap();
        let image = capture.bind_held(&child).unwrap();
        assert!(
            matches!(
                image.agreement(image.start_time()),
                subc_os::ImageAgreement::Match(_)
            ),
            "the bound image must match the pinned file"
        );
        assert!(std::fs::OpenOptions::new().write(true).open(&copy).is_err());
        let _ = child.kill();
        while matches!(child.try_wait(), Ok(None)) {
            std::thread::yield_now();
        }
        drop(capture);
        let _ = std::fs::remove_dir_all(copy.parent().unwrap());
    }

    #[tokio::test]
    async fn windows_pipe_client_matching_a_live_entry_is_stamped() {
        let handler =
            ControlHandler::default().with_test_operator_app_policy(windows_policy(notepad()));
        let own_pid = std::process::id();
        let incarnation = handler
            .launch_table
            .publish(TEST_APP, own_pid, live_process(), None);
        let (ctx, _rx) = route_ctx(31);
        handler.record_captured_peer(ctx.connection_id, pipe_peer(own_pid));
        let stamp = handler
            .operator_apps
            .lock()
            .unwrap()
            .get(&ctx.connection_id)
            .cloned()
            .expect("a pipe client of a live entry is stamped");
        assert_eq!(stamp.app.app, TEST_APP);
        assert_eq!(stamp.app.pid, own_pid);
        assert!(handler
            .launch_table
            .is_live_incarnation(TEST_APP, incarnation));

        // The same pid with another creation time is a process that reused
        // the pid (or opened the pipe and handed it on): never stamped. Nor
        // is a capture whose creation time could not be read.
        let started = live_process().observe().unwrap().start_time;
        for (id, start) in [(41, Some(started + 1)), (43, None)] {
            let (reused, _rx) = route_ctx(id);
            handler.record_captured_peer(reused.connection_id, pipe_peer_started(own_pid, start));
            assert!(handler
                .operator_apps
                .lock()
                .unwrap()
                .get(&reused.connection_id)
                .is_none());
        }

        // A pid that matches no live entry is observed but never stamped.
        let (other, _rx) = route_ctx(33);
        handler.record_captured_peer(other.connection_id, pipe_peer(own_pid.wrapping_add(1)));
        assert!(handler
            .operator_apps
            .lock()
            .unwrap()
            .get(&other.connection_id)
            .is_none());

        // Retiring the entry unstamps future connects, even for the same pid.
        handler.launch_table.retire(TEST_APP);
        let (third, _rx) = route_ctx(35);
        handler.record_captured_peer(third.connection_id, pipe_peer(own_pid));
        assert!(handler
            .operator_apps
            .lock()
            .unwrap()
            .get(&third.connection_id)
            .is_none());
    }

    #[tokio::test]
    async fn windows_test_build_client_gets_operator_app_but_no_config_review_identity() {
        // A person-approved test build may receive operator_app, but only a
        // release build may review daemon settings through the desktop
        // channel, as on macOS. Releases are off here, so the only trust is
        // the test approval.
        let path = notepad();
        let mut policy = windows_policy(path.clone());
        policy.windows_enabled = false;
        let handler = ControlHandler::default()
            .with_test_operator_app_policy(policy)
            .with_test_checksum_build(&path);
        let candidate = handler
            .operator_app_policy
            .checksum_builds
            .candidates()
            .unwrap()
            .remove(0);
        let own_pid = std::process::id();
        handler
            .launch_table
            .publish_test_build(TEST_APP, own_pid, live_process(), candidate);
        let (ctx, _rx) = route_ctx(39);
        handler.record_captured_peer(ctx.connection_id, pipe_peer(own_pid));
        let stamp = handler
            .operator_apps
            .lock()
            .unwrap()
            .get(&ctx.connection_id)
            .cloned()
            .expect("the approved test build is stamped operator_app");
        assert!(stamp.test_launch);
        assert!(
            !handler
                .config_desktop_stamps
                .lock()
                .unwrap()
                .contains_key(&ctx.connection_id),
            "a test build must not become the settings reviewer"
        );
        // Builds with `dev-desktop-approval` review settings through another
        // path, so this reader exists only in release builds.
        #[cfg(not(feature = "dev-desktop-approval"))]
        assert!(
            !handler
                .has_current_config_desktop_stamp(ctx.connection_id)
                .await
        );

        // Even a test-build stamp that reached the map is not a reviewer.
        handler
            .config_desktop_stamps
            .lock()
            .unwrap()
            .insert(ctx.connection_id, stamp);
        #[cfg(not(feature = "dev-desktop-approval"))]
        assert!(
            !handler
                .has_current_config_desktop_stamp(ctx.connection_id)
                .await
        );
    }

    #[tokio::test]
    async fn windows_restart_survives_and_reconnects_unstamped() {
        // Installed-service restart at the handler level: entries die with the
        // daemon because they are memory-only. The launched process survives
        // outside the module job, and its new connection is plain `direct`.
        let path = copy_test_exe("restart");
        let handler = with_app_fixture(
            ControlHandler::default()
                .with_test_operator_app_policy(windows_policy(path.clone()))
                .with_test_checksum_build(&path),
        );
        crate::operator_confirm::tests::approve_immediately(&handler);
        let pid = launched_pid_of(&call_app_open(&handler, TEST_APP).await[0]);
        drop(handler);

        let process = subc_os::Process::open(pid)
            .unwrap()
            .expect("the launched process survives the restart");
        assert!(
            process.observe().is_some(),
            "the launched process is still running"
        );
        let restarted =
            ControlHandler::default().with_test_operator_app_policy(windows_policy(notepad()));
        assert!(
            restarted.launch_table.live_entry(TEST_APP).is_none(),
            "a restarted daemon tracks no launch"
        );
        let (ctx, _rx) = route_ctx(37);
        restarted.record_captured_peer(
            ctx.connection_id,
            subc_os::local_peer::CapturedPeer::from(OsPeer::Observed(PeerObservation {
                user: PeerUser::Sid("S-1-5-21-1".to_string()),
                pid,
                exe: None,
                signing_id: None,
            })),
        );
        assert!(
            restarted
                .operator_apps
                .lock()
                .unwrap()
                .get(&ctx.connection_id)
                .is_none(),
            "a post-restart connection is unstamped"
        );
        stop_windows_process(pid);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
