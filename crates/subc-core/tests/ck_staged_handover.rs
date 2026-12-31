#![forbid(unsafe_code)]
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "common/staged_parent.rs"]
mod parent;

use std::{
    fs, io,
    net::TcpListener as StdListener,
    path::{Path, PathBuf},
    time::Duration,
};

use parent::{isolated_command, Ck, Image, Installation, Terminal};
use serde_json::{json, Value};
use subc_protocol::{Frame, FrameType};
use subc_transport::{
    authenticate_server,
    connection_file::{write_atomic, ConnectionInfo, Endpoint, SCHEMA_VERSION},
    read_frame, write_frame, FrameIoError,
};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(15);
const ATTEMPT: &str = "0102030405060708090a0b0c0d0e0f10";
const OTHER: &str = "99999999999999999999999999999999";
const CHANGED_ID: [u8; 16] = [42; 16];

struct Script {
    listener: TcpListener,
    path: PathBuf,
    record: ConnectionInfo,
    image: PathBuf,
    original: Image,
}

impl Script {
    fn new(root: &Path, unique: u8) -> Self {
        let listener = loopback();
        let path = root.join("named.json");
        let image = root.join("private-daemon");
        fs::write(&image, b"original boot bytes").unwrap();
        let original = Image::at(&image).unwrap();
        let record = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(subc_protocol::PROTOCOL_VERSION),
            endpoints: vec![endpoint(&listener)],
            pid: std::process::id(),
            key: vec![unique; 32],
            daemon_id: [unique; 16],
            daemon_ver: "fixture".into(),
        };
        write_atomic(&path, &record).unwrap();
        Self {
            listener,
            path,
            record,
            image,
            original,
        }
    }

    fn base(&self, digest: &str) -> Value {
        json!({"op":"server.describe", "pid":self.record.pid, "uptime_ms":0,
            "subc_ops":["daemon.prepare_upgrade", "daemon.commit_upgrade"],
            "counters":{"daemon_identity":{"pid":self.record.pid,"executable":self.image,
                "executable_sha256":digest,"core_version":"1.0.0","build_git_sha":null}}})
    }

    fn original(&self) -> Value {
        self.base(&self.original.digest)
    }
}

/// The clock approvals expire on, as the service reads it.
fn approval_clock() -> u64 {
    u64::try_from(subc_uptime::suspend_inclusive_now().as_nanos()).unwrap()
}

fn loopback() -> TcpListener {
    let listener = StdListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    TcpListener::from_std(listener).unwrap()
}

fn endpoint(listener: &TcpListener) -> Endpoint {
    Endpoint {
        host: "127.0.0.1".into(),
        port: listener.local_addr().unwrap().port(),
    }
}

async fn accept(listener: &TcpListener, record: &ConnectionInfo) -> TcpStream {
    loop {
        let (mut socket, _) = listener.accept().await.unwrap();
        let proven = authenticate_server(
            &mut socket,
            &record.key,
            &record.daemon_id,
            &record.daemon_ver,
            WAIT,
        )
        .await;
        match proven {
            Ok(_) => return socket,
            // On a busy computer `ck` gives up a slow connection and opens another one.
            Err(error) => eprintln!("a connection ended before it was proven: {error}"),
        }
    }
}

async fn request(socket: &mut TcpStream, corr: u64, body: Value) -> Frame {
    let frame = read_frame(socket).await.unwrap().expect("request");
    assert_eq!(
        (frame.header.ty, frame.header.channel, frame.header.corr),
        (FrameType::Request, 0, corr)
    );
    assert_eq!(serde_json::from_slice::<Value>(&frame.body).unwrap(), body);
    frame
}

async fn reply(socket: &mut TcpStream, request: &Frame, kind: FrameType, body: Value) {
    let frame = Frame::build(
        kind,
        request.header.flags,
        0,
        0,
        request.header.corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    write_frame(socket, &frame).await.unwrap();
}

async fn description(socket: &mut TcpStream, body: Value) {
    let call = request(socket, 1, json!({"op":"server.describe"})).await;
    reply(socket, &call, FrameType::Response, body).await;
}

async fn original_read(service: &Script, body: Value) {
    let mut socket = accept(&service.listener, &service.record).await;
    description(&mut socket, body).await;
    assert!(read_frame(&mut socket).await.unwrap().is_none());
}

fn cli(root: &Path, name: &str) -> tokio::process::Command {
    let path = cortexkit_test_support::ckdev_binary(name);
    isolated_command(&path, root)
}

fn result(terminal: &Terminal, phase: &str, outcome: &str, reason: Option<&str>, id: Option<&str>) {
    assert_eq!(
        (terminal.phase.as_str(), terminal.outcome.as_str()),
        (phase, outcome),
        "{terminal:?}"
    );
    assert_eq!(terminal.attempt_id.as_deref(), id);
    assert_eq!(terminal.reason.as_deref(), reason);
}

#[test]
fn staged_clock_fixture_marker_is_absent_from_shipped_ck() {
    fn contains(path: &str, marker: &[u8]) -> bool {
        use io::Read;
        let mut file = fs::File::open(path).unwrap();
        let overlap = marker.len() - 1;
        let mut buffer = vec![0; 65536 + overlap];
        loop {
            let n = file.read(&mut buffer[overlap..]).unwrap();
            if n == 0 {
                return false;
            }
            if buffer[..n + overlap]
                .windows(marker.len())
                .any(|window| window == marker)
            {
                return true;
            }
            buffer.copy_within(n..n + overlap, 0);
        }
    }
    let marker = b"CK_FIXTURE_STAGED_PREPARE_WAIT_MS";
    assert!(contains(env!("CARGO_BIN_EXE_ck-under-test"), marker));
    assert!(!contains(env!("CARGO_BIN_EXE_ck"), marker));
}

#[tokio::test]
async fn staged_scripted_service_refuses_or_stays_silent_without_placement() {
    for mode in [
        "no_prepare",
        "no_commit",
        "declined",
        "unavailable",
        "timeout",
        "bad_echo",
        "expired",
        "disconnected",
    ] {
        let sandbox = tempfile::tempdir().unwrap();
        let service = Script::new(sandbox.path(), 17);
        let install = Installation::lock(service.image.clone()).unwrap();
        assert_eq!(
            Installation::lock(service.image.clone())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let candidate_path = sandbox.path().join("candidate");
        fs::write(&candidate_path, b"would be placed only after approval").unwrap();
        let candidate = Image::at(&candidate_path).unwrap();
        let digest = &candidate.digest;
        let daemon = async {
            original_read(&service, service.original()).await;
            let mut socket = accept(&service.listener, &service.record).await;
            let mut body = service.original();
            if mode == "no_prepare" {
                body["subc_ops"] = json!(["daemon.commit_upgrade"]);
            } else if mode == "no_commit" {
                body["subc_ops"] = json!(["daemon.prepare_upgrade"]);
            }
            description(&mut socket, body).await;
            if !mode.starts_with("no_") {
                let prepare = request(
                    &mut socket,
                    2,
                    json!({"op":"daemon.prepare_upgrade", "executable_sha256":digest}),
                )
                .await;
                match mode {
                    "declined" | "unavailable" => reply(&mut socket, &prepare, FrameType::Error,
                        json!({"code":format!("operator_{mode}"), "message":"scripted terminal decision"})).await,
                    "bad_echo" | "expired" => {
                        let now = approval_clock();
                        let (echo, expires) = if mode == "expired" { (digest.clone(), now) }
                            else { ("a".repeat(64), now + 300_000_000_000) };
                        reply(&mut socket, &prepare, FrameType::Response, json!({"outcome":"approved", "attempt_id":ATTEMPT,
                            "executable_sha256":echo, "expires_at_monotonic_ns":expires})).await;
                    }
                    "disconnected" => {
                        drop(socket);
                        original_read(&service, service.original()).await;
                        return;
                    }
                    "timeout" => (), // Hold the issuing socket until the prepare deadline closes it.
                    _ => unreachable!(),
                }
            }
            assert!(
                read_frame(&mut socket).await.unwrap().is_none(),
                "unexpected request after {mode}"
            );
            // The last look at what is running uses its own connection.
            original_read(&service, service.original()).await;
        };
        let parent = async {
            let pinned = install
                .pin(&service.path, service.record.pid)
                .await
                .unwrap();
            let root = tempfile::tempdir_in(sandbox.path()).unwrap();
            let mut command = cli(root.path(), env!("CARGO_BIN_EXE_ck-under-test"));
            command.env("CK_FIXTURE_STAGED_PREPARE_WAIT_MS", "1500");
            let ck = pinned.start(command, &candidate).await.unwrap();
            let terminal = ck.terminal().await.unwrap();
            assert!(terminal.allows_undo(), "{mode}: {terminal:?}");
            match mode {
                "no_prepare" | "no_commit" => result(
                    &terminal,
                    "prepare",
                    "refused",
                    Some("staged_upgrade_unsupported"),
                    None,
                ),
                "declined" | "unavailable" => result(
                    &terminal,
                    "prepare",
                    "refused",
                    Some(&format!("operator_{mode}")),
                    None,
                ),
                "timeout" => result(
                    &terminal,
                    "prepare",
                    "unknown",
                    Some("control_request_timed_out"),
                    None,
                ),
                _ => {
                    assert_eq!(
                        (terminal.phase.as_str(), terminal.outcome.as_str()),
                        ("prepare", "unknown")
                    );
                    assert!(terminal.attempt_id.is_none());
                }
            }
        };
        timeout(WAIT, async { tokio::join!(parent, daemon) })
            .await
            .unwrap();
        assert_eq!(Image::at(&service.image).unwrap(), service.original);
        assert_eq!(Image::at(&candidate_path).unwrap(), candidate);
    }
}

#[tokio::test]
async fn staged_scripted_two_installations_never_use_the_reachable_default() {
    let sandbox = tempfile::tempdir().unwrap();
    let left = tempfile::tempdir_in(sandbox.path()).unwrap();
    let right = tempfile::tempdir_in(sandbox.path()).unwrap();
    let intended = Script::new(left.path(), 21);
    let alternate = Script::new(right.path(), 22);
    let left_lock = Installation::lock(intended.image.clone()).unwrap();
    let _right_lock = Installation::lock(alternate.image.clone()).unwrap();
    let pid = intended.record.pid;
    timeout(WAIT, async {
        let mismatched = async {
            let mut wrong_path = intended.original();
            wrong_path["counters"]["daemon_identity"]["executable"] = json!(alternate.image);
            for body in [
                wrong_path,
                intended.original(),
                intended.base(&"b".repeat(64)),
            ] {
                original_read(&intended, body).await;
            }
        };
        let bind = async {
            for wrong_pid in [pid, pid + 1, pid] {
                assert!(left_lock.pin(&intended.path, wrong_pid).await.is_err());
            }
        };
        tokio::join!(mismatched, bind);
        let stale_path = intended.path.clone();
        drop(intended.listener);
        assert!(left_lock.pin(&stale_path, pid).await.is_err());
        for explicit in [false, true] {
            let root = tempfile::tempdir_in(sandbox.path()).unwrap();
            let mut command = cli(root.path(), env!("CARGO_BIN_EXE_ck"));
            if explicit {
                command.arg("--subc").arg(&stale_path);
            }
            command.env("SUBC_CONNECTION_FILE", &alternate.path).args([
                "daemon",
                "upgrade",
                "--in-place",
                "--staged-sha256",
                &"b".repeat(64),
            ]);
            let terminal = Ck::start(command).unwrap().terminal().await.unwrap();
            // Nothing was identified, so nothing can be recognized as unchanged.
            assert_eq!(terminal.serving.as_deref(), Some("unknown"));
            result(
                &terminal,
                "prepare",
                "refused",
                Some(if explicit {
                    "named_daemon_unreachable"
                } else {
                    "staged_upgrade_requires_one_explicit_subc"
                }),
                None,
            );
        }
        assert!(
            timeout(Duration::from_millis(50), alternate.listener.accept())
                .await
                .is_err()
        );
        assert_eq!(Image::at(&intended.image).unwrap(), intended.original);
    })
    .await
    .unwrap();
    assert_eq!(Image::at(&alternate.image).unwrap(), alternate.original);
}

async fn approve(service: &Script, digest: &str) -> TcpStream {
    let mut socket = accept(&service.listener, &service.record).await;
    description(&mut socket, service.original()).await;
    let prepare = request(
        &mut socket,
        2,
        json!({"op":"daemon.prepare_upgrade", "executable_sha256":digest}),
    )
    .await;
    let expires = approval_clock() + 300_000_000_000;
    reply(
        &mut socket,
        &prepare,
        FrameType::Response,
        json!({"outcome":"approved", "attempt_id":ATTEMPT,
        "executable_sha256":digest, "expires_at_monotonic_ns":expires}),
    )
    .await;
    socket
}

#[tokio::test]
async fn staged_scripted_parent_preserves_unexpected_file_or_record_changes() {
    for changed in ["file", "record", "identity"] {
        let sandbox = tempfile::tempdir().unwrap();
        let service = Script::new(sandbox.path(), 17);
        let install = Installation::lock(service.image.clone()).unwrap();
        let staged = sandbox.path().join("candidate");
        let injected = sandbox.path().join("injected");
        fs::write(&staged, b"candidate").unwrap();
        fs::write(&injected, b"not the candidate").unwrap();
        let candidate = Image::at(&staged).unwrap();
        let daemon = async {
            original_read(&service, service.original()).await;
            let mut socket = approve(&service, &candidate.digest).await;
            if changed == "identity" {
                original_read(&service, service.base(&"b".repeat(64))).await;
            }
            assert!(read_frame(&mut socket).await.unwrap().is_none());
            let mut record = service.record.clone();
            if changed == "record" {
                record.daemon_id = CHANGED_ID;
            }
            let mut last = accept(&service.listener, &record).await;
            description(&mut last, service.original()).await;
        };
        let parent = async {
            let pinned = install
                .pin(&service.path, service.record.pid)
                .await
                .unwrap();
            let root = tempfile::tempdir_in(sandbox.path()).unwrap();
            let mut ck = pinned
                .start(cli(root.path(), env!("CARGO_BIN_EXE_ck")), &candidate)
                .await
                .unwrap();
            let approval = ck.approved(&candidate.digest).await.unwrap();
            match changed {
                "file" => fs::rename(&injected, &service.image).unwrap(),
                "record" => {
                    let mut record = service.record.clone();
                    record.daemon_id = CHANGED_ID;
                    write_atomic(&service.path, &record).unwrap();
                }
                _ => (),
            }
            let before = Image::at(&service.image).unwrap();
            assert!(
                pinned.place(&mut ck, &approval, &staged).await.is_err(),
                "allowed placement after {changed} change"
            );
            assert!(ck.commit().await.is_err());
            let terminal = ck.terminal().await.unwrap();
            assert!(terminal.allows_undo(), "{terminal:?}");
            result(
                &terminal,
                "placement",
                "not_sent",
                Some("staged_input_eof"),
                Some(ATTEMPT),
            );
            assert_eq!(Image::at(&service.image).unwrap(), before);
            assert_eq!(Image::at(&staged).unwrap(), candidate);
        };
        timeout(WAIT, async { tokio::join!(parent, daemon) })
            .await
            .unwrap();
    }
}

/// The connection breaks after placement and before the commit. Only finding the
/// recorded process and program again proves that nothing was restarted.
#[tokio::test]
async fn staged_scripted_lost_connection_is_not_sent_only_if_the_original_still_serves() {
    for original_serves in [true, false] {
        let sandbox = tempfile::tempdir().unwrap();
        let service = Script::new(sandbox.path(), 17);
        let install = Installation::lock(service.image.clone()).unwrap();
        let staged = sandbox.path().join("candidate");
        fs::write(&staged, b"candidate").unwrap();
        let candidate = Image::at(&staged).unwrap();
        let daemon = async {
            original_read(&service, service.original()).await;
            let socket = approve(&service, &candidate.digest).await;
            // The parent's check before it places the file.
            original_read(&service, service.original()).await;
            drop(socket);
            // A service without its own digest yet hasn't answered the question.
            let mut unhashed = service.original();
            unhashed["counters"] = json!({});
            original_read(&service, unhashed).await;
            let digest = if original_serves {
                &service.original.digest
            } else {
                &candidate.digest
            };
            original_read(&service, service.base(digest)).await;
        };
        let parent = async {
            let pinned = install
                .pin(&service.path, service.record.pid)
                .await
                .unwrap();
            let root = tempfile::tempdir_in(sandbox.path()).unwrap();
            let mut ck = pinned
                .start(cli(root.path(), env!("CARGO_BIN_EXE_ck")), &candidate)
                .await
                .unwrap();
            let approval = ck.approved(&candidate.digest).await.unwrap();
            pinned.place(&mut ck, &approval, &staged).await.unwrap();
            // Keep stdin open: the lost connection must end the wait.
            ck.unprompted_terminal().await.unwrap()
        };
        let (terminal, ()) = timeout(WAIT, async { tokio::join!(parent, daemon) })
            .await
            .unwrap();
        let (outcome, serving) = if original_serves {
            ("not_sent", "original")
        } else {
            ("unknown", "candidate")
        };
        result(
            &terminal,
            "placement",
            outcome,
            Some("staged_connection_lost"),
            Some(ATTEMPT),
        );
        assert_eq!(terminal.serving.as_deref(), Some(serving));
        assert_eq!(terminal.allows_undo(), original_serves);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Evidence {
    Receipt,
    ReceiptLost,
    Rejected,
    Failed,
    /// Refused for work that ends by itself, before any hand-over.
    Busy,
    /// Refused because another upgrade runs, which then completes.
    BusyWithUpgrade,
    /// A refusal ck has never heard of, from an upgrade that completes.
    UnfamiliarError,
    Blocked,
    BlockedThenRunning,
    /// The receipt names a module that the final report leaves out.
    ForgottenModule,
    BadDigest,
    MissingDigest,
    BadBuild,
    UnrelatedSuccess,
    UnattributedError,
    WrongColdId,
    NoColdReport,
    MissingRecord,
}

fn receipt() -> Value {
    json!({"outcome":"exec_started", "attempt_id":ATTEMPT,
        "expected":{"core_version":"1.0.0", "build_git_sha":null}, "carried":["child"],
        "restarting":[], "refusals_tracked":0, "refusals_unconfirmed":0, "settled_in_time":true,
        "unacknowledged_connections":0, "unacknowledged_tasks":0})
}

fn polled(service: &Script, digest: &str, evidence: Evidence, earlier_polls: usize) -> Value {
    let mut body = service.base(digest);
    let mut attempt = json!({"attempt_id":ATTEMPT,"outcome":"upgraded", "modules":[{"id":"child","disposition":"resumed"}]});
    let identity = &mut body["counters"]["daemon_identity"];
    match evidence {
        Evidence::Blocked => attempt["modules"][0]["disposition"] = json!("blocked"),
        Evidence::BlockedThenRunning if earlier_polls == 0 => {
            attempt["modules"][0]["disposition"] = json!("blocked");
        }
        Evidence::ForgottenModule => attempt["modules"] = json!([]),
        Evidence::BadDigest => identity["executable_sha256"] = json!("c".repeat(64)),
        Evidence::MissingDigest => {
            identity
                .as_object_mut()
                .unwrap()
                .remove("executable_sha256");
        }
        Evidence::BadBuild => identity["core_version"] = json!("2.0.0"),
        Evidence::UnrelatedSuccess => attempt["attempt_id"] = json!(OTHER),
        Evidence::WrongColdId => {
            attempt =
                json!({"attempt_id":OTHER, "outcome":"failed", "stage":"daemon_restarted_cold"});
            identity["pid"] = json!(service.record.pid + 1);
            body["pid"] = json!(service.record.pid + 1);
        }
        Evidence::NoColdReport => {
            attempt = Value::Null;
            identity["pid"] = json!(service.record.pid + 1);
            body["pid"] = json!(service.record.pid + 1);
        }
        Evidence::UnattributedError => attempt["attempt_id"] = Value::Null,
        _ => (),
    }
    body["counters"]["last_upgrade"] = attempt;
    body
}

#[tokio::test]
async fn staged_scripted_post_dispatch_receipt_loss_failures_and_unrelated_evidence() {
    use Evidence::*;
    for evidence in [
        Receipt,
        ReceiptLost,
        Rejected,
        Failed,
        Busy,
        BusyWithUpgrade,
        UnfamiliarError,
        Blocked,
        BlockedThenRunning,
        ForgottenModule,
        BadDigest,
        MissingDigest,
        BadBuild,
        UnrelatedSuccess,
        UnattributedError,
        WrongColdId,
        NoColdReport,
        MissingRecord,
    ] {
        // The port of the other service is a free one of this computer, so a
        // client of a test that ran before may still try it once. ck itself
        // would do so in every run.
        assert!(
            left_the_other_service_alone(evidence).await
                || left_the_other_service_alone(evidence).await,
            "{evidence:?}: ck asked the service named in its environment"
        );
    }
}

/// Runs one upgrade against a scripted service. Answers whether nobody connected
/// to a second service, which ck's environment names.
async fn left_the_other_service_alone(evidence: Evidence) -> bool {
    use Evidence::*;
    let sandbox = tempfile::tempdir().unwrap();
    let service = Script::new(sandbox.path(), 17);
    let other_root = tempfile::tempdir_in(sandbox.path()).unwrap();
    let alternate = Script::new(other_root.path(), 18);
    let install = Installation::lock(service.image.clone()).unwrap();
    let staged = sandbox.path().join("candidate");
    fs::write(&staged, b"candidate").unwrap();
    let candidate = Image::at(&staged).unwrap();
    let digest = &candidate.digest;
    let parent = async {
        let pinned = install
            .pin(&service.path, service.record.pid)
            .await
            .unwrap();
        let root = tempfile::tempdir_in(sandbox.path()).unwrap();
        let mut command = cli(root.path(), env!("CARGO_BIN_EXE_ck-under-test"));
        command
            .env("CK_FIXTURE_STAGED_POLL_WAIT_MS", "1500")
            .env("CK_FIXTURE_STAGED_SERVING_WAIT_MS", "1500")
            .env("SUBC_CONNECTION_FILE", &alternate.path);
        let mut ck = pinned.start(command, &candidate).await.unwrap();
        let approval = ck.approved(digest).await.unwrap();
        assert_eq!(approval.attempt_id, ATTEMPT);
        pinned.place(&mut ck, &approval, &staged).await.unwrap();
        ck.commit().await.unwrap();
        ck.terminal().await.unwrap()
    };
    let daemon = async {
        original_read(&service, service.original()).await;
        let mut socket = approve(&service, digest).await;
        original_read(&service, service.original()).await;
        let commit = request(
            &mut socket,
            3,
            json!({"op":"daemon.commit_upgrade", "attempt_id":ATTEMPT, "executable_sha256":digest}),
        )
        .await;
        assert_eq!(Image::at(&service.image).unwrap().digest, *digest);
        let outbound = match evidence {
            Rejected | Failed | Busy => {
                let (code, detail) = match evidence {
                    Rejected => ("upgrade_executable_mismatch", json!({"attempt_id":ATTEMPT})),
                    Failed => (
                        "upgrade_failed",
                        json!({"attempt_id":ATTEMPT, "stage":"exec"}),
                    ),
                    _ => (
                        "upgrade_busy",
                        json!({"attempt_id":ATTEMPT, "reason":"settings"}),
                    ),
                };
                reply(
                    &mut socket,
                    &commit,
                    FrameType::Error,
                    json!({"code":code,"message":"scripted failure", "detail":detail}),
                )
                .await;
                assert!(read_frame(&mut socket).await.unwrap().is_none());
                original_read(&service, service.original()).await;
                std::future::pending::<()>().await;
                return;
            }
            UnattributedError => Some((
                FrameType::Error,
                json!({"code":"upgrade_failed","message":"unattributed failure","detail":{"stage":"exec"}}),
            )),
            BusyWithUpgrade => Some((
                FrameType::Error,
                json!({"code":"upgrade_busy","message":"scripted","detail":{"attempt_id":ATTEMPT,"reason":"upgrade"}}),
            )),
            UnfamiliarError => Some((
                FrameType::Error,
                json!({"code":"from_a_later_version","message":"scripted","detail":{"attempt_id":ATTEMPT}}),
            )),
            Receipt | Blocked | BlockedThenRunning | ForgottenModule | BadDigest
            | MissingDigest | BadBuild => Some((FrameType::Response, receipt())),
            _ => None,
        };
        // Publish the replacement record before letting ck start polling.
        // The old listener no longer responds; an authentication timeout
        // there would consume the fixture's shortened poll budget.
        let next = loopback();
        let mut record = service.record.clone();
        record.endpoints = vec![endpoint(&next)];
        record.daemon_id = [26; 16];
        record.key = vec![27; 32];
        if matches!(evidence, WrongColdId | NoColdReport) {
            record.pid += 1;
        }
        if evidence == MissingRecord {
            fs::remove_file(&service.path).unwrap();
        } else {
            write_atomic(&service.path, &record).unwrap();
        }
        if let Some((kind, body)) = outbound {
            reply(&mut socket, &commit, kind, body).await;
        }
        drop(socket);
        for earlier_polls in 0.. {
            let mut poll = accept(&next, &record).await;
            description(&mut poll, polled(&service, digest, evidence, earlier_polls)).await;
            let complete = match evidence {
                Receipt | ReceiptLost | BusyWithUpgrade | UnfamiliarError => true,
                BlockedThenRunning => earlier_polls > 0,
                _ => false,
            };
            if complete {
                let roster = request(&mut poll, 2, json!({"op":"supervisor.list"})).await;
                reply(&mut poll, &roster, FrameType::Response, json!({"op":"supervisor.list", "modules":[{"module_id":"child", "state":"running", "live":true}]})).await;
            }
            // Polling is read-only. Another commit (or unrelated call)
            // on any reconciliation connection fails the fixture. Linux
            // resets a connection that ck closes with an answer unread.
            match read_frame(&mut poll).await {
                Ok(None) => {}
                Err(FrameIoError::Io(error))
                    if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => panic!("ck sent more on a polling connection: {other:?}"),
            }
        }
    };
    let terminal = timeout(WAIT, async {
        let mut daemon = std::pin::pin!(daemon);
        tokio::select! {
            result = parent => result,
            () = &mut daemon => unreachable!("keep serving until ck exits"),
        }
    })
    .await
    .unwrap_or_else(|_| panic!("ck hung with {evidence:?}"));
    let (phase, outcome, reason) = match evidence {
        Receipt | ReceiptLost | BusyWithUpgrade | UnfamiliarError | BlockedThenRunning => {
            ("health", "upgraded", None)
        }
        Rejected => ("commit", "rejected", Some("upgrade_executable_mismatch")),
        Busy => ("commit", "rejected", Some("upgrade_busy")),
        Failed => ("handover", "failed", Some("exec")),
        Blocked => ("health", "failed", Some("blocked")),
        _ => ("commit", "unknown", Some("upgrade_completion_unconfirmed")),
    };
    let serving = match evidence {
        _ if outcome == "upgraded" => None,
        Rejected | Busy | Failed => Some("original"),
        BadDigest => Some("other"),
        MissingDigest | MissingRecord => Some("unknown"),
        _ => Some("candidate"),
    };
    assert_eq!(terminal.serving.as_deref(), serving, "{evidence:?}");
    assert_eq!(
        terminal.detail.as_deref(),
        (evidence == Busy).then_some("settings")
    );
    assert_eq!(
        (terminal.phase.as_str(), terminal.outcome.as_str()),
        (phase, outcome),
        "{evidence:?}"
    );
    result(&terminal, phase, outcome, reason, Some(ATTEMPT));
    assert_eq!(Image::at(&service.image).unwrap().digest, *digest);
    assert!(!staged.exists(), "parent must not undo the placement");
    timeout(Duration::from_millis(30), alternate.listener.accept())
        .await
        .is_err()
}

#[test]
fn staged_parent_rejects_missing_truncated_wrong_id_or_inconsistent_terminal_output() {
    let good = format!("{{\"state\":\"final\",\"phase\":\"health\",\"outcome\":\"upgraded\",\"attempt_id\":\"{ATTEMPT}\",\"reason\":null,\"detail\":null,\"serving\":null}}\n");
    assert!(Terminal::checked(good.as_bytes(), Some(0), Some(ATTEMPT)).is_ok());
    for (line, exit) in [
        (String::new(), Some(0)),
        (good.trim_end().into(), Some(0)),
        (good.replace(ATTEMPT, OTHER), Some(0)),
        (good.replace("upgraded", "started"), Some(0)),
        // Success never says what is running; a failure always does.
        (
            good.replace("\"serving\":null", "\"serving\":\"candidate\""),
            Some(0),
        ),
        (
            good.replace("health", "commit")
                .replace("upgraded", "unknown")
                .replace("\"reason\":null", "\"reason\":\"x\""),
            Some(5),
        ),
        (good.clone(), Some(5)),
        (good, None),
    ] {
        assert!(Terminal::checked(line.as_bytes(), exit, Some(ATTEMPT)).is_err());
    }
}
