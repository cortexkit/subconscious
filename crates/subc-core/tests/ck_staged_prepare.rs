#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    io::{self, ErrorKind},
    net::TcpListener,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::Duration,
};

use serde_json::{json, Value};
use subc_protocol::{Frame, FrameType};
use subc_transport::connection_file::{write_atomic, ConnectionInfo, Endpoint, SCHEMA_VERSION};
use subc_transport::{authenticate_server, read_frame, write_frame};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

const D: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const A: &str = "12345678901234567890123456789012";
const BUDGET: Duration = Duration::from_secs(10);

struct Spy {
    listener: TcpListener,
    record: PathBuf,
}

impl Spy {
    fn new(root: &Path, name: &str, unique: u8) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let record = root.join(name);
        write_atomic(
            &record,
            &ConnectionInfo {
                schema: SCHEMA_VERSION,
                wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                endpoints: vec![Endpoint {
                    host: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                }],
                pid: 4321,
                key: vec![unique; 32],
                daemon_id: [unique; 16],
                daemon_ver: "fixture".into(),
            },
        )
        .unwrap();
        Self { listener, record }
    }

    fn assert_not_contacted(&self) {
        assert_eq!(
            self.listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }
}

fn ck(root: &Path, env_default: Option<&Path>, args: &[&str]) -> Output {
    let child_root = tempfile::tempdir_in(root).unwrap();
    ck_command(child_root.path(), env_default, args)
        .stdin(Stdio::piped())
        .output()
        .unwrap()
}

fn ck_command(child_root: &Path, env_default: Option<&Path>, args: &[&str]) -> Command {
    let mut command = cortexkit_test_support::dev_command(cortexkit_test_support::ckdev_binary(
        env!("CARGO_BIN_EXE_ck"),
    ));
    command.env_clear().current_dir(child_root).args(args);
    for (name, dir) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_RUNTIME_DIR", "run"),
        ("TMPDIR", "tmp"),
    ] {
        let path = child_root.join(dir);
        std::fs::create_dir(&path).unwrap();
        command.env(name, path);
    }
    if let Some(record) = env_default {
        command.env("SUBC_CONNECTION_FILE", record);
    }
    command
}

fn assert_refusal(result: Output, reason: &str) {
    assert_eq!(result.status.code(), Some(3));
    assert!(result.stderr.is_empty());
    assert_eq!(
        result.stdout,
        format!("{{\"state\":\"final\",\"phase\":\"prepare\",\"outcome\":\"refused\",\"attempt_id\":null,\"reason\":\"{reason}\",\"detail\":null,\"serving\":\"unknown\"}}\n").into_bytes()
    );
}

#[test]
fn ck_staged_prepare_requires_exactly_one_explicit_selector_before_contact() {
    let root = tempfile::tempdir().unwrap();
    let left = Spy::new(root.path(), "left.json", 5);
    let right = Spy::new(root.path(), "right.json", 6);
    let left_path = left.record.to_str().unwrap();
    let right_path = right.record.to_str().unwrap();
    let staged = ["daemon", "upgrade", "--in-place", "--staged-sha256", D];
    for env in [None, Some(left.record.as_path())] {
        let result = ck(root.path(), env, &staged);
        assert_refusal(result, "staged_upgrade_requires_one_explicit_subc");
    }
    for args in [
        [&["--subc", left_path, "--subc", right_path][..], &staged].concat(),
        [&["--subc", left_path][..], &staged, &["--subc", right_path]].concat(),
        [&staged[..], &["--subc", left_path, "--subc", right_path]].concat(),
        [&["--subc", left_path][..], &staged, &["--subc", left_path]].concat(),
    ] {
        let result = ck(root.path(), None, &args);
        assert_refusal(result, "staged_upgrade_requires_one_explicit_subc");
    }
    left.assert_not_contacted();
    right.assert_not_contacted();
}

#[test]
fn ck_staged_prepare_with_valueless_dispatcher_selector_still_reports_preflight() {
    let root = tempfile::tempdir().unwrap();
    let spy = Spy::new(root.path(), "named.json", 7);
    let result = ck(
        root.path(),
        Some(&spy.record),
        &[
            "--subc",
            "--json",
            "daemon",
            "upgrade",
            "--in-place",
            "--staged-sha256",
            D,
        ],
    );
    assert_refusal(result, "staged_upgrade_requires_one_explicit_subc");
    spy.assert_not_contacted();
}

#[test]
fn ck_staged_prepare_rejects_noncanonical_digests_without_advertising_the_flag() {
    let root = tempfile::tempdir().unwrap();
    let spy = Spy::new(root.path(), "named.json", 7);
    let prefix = [
        "--subc",
        spy.record.to_str().unwrap(),
        "daemon",
        "upgrade",
        "--in-place",
        "--staged-sha256",
    ];
    for bad in [
        "".to_owned(),
        D.to_uppercase(),
        "x".repeat(64),
        "d".repeat(63),
        "d".repeat(65),
    ] {
        let result = ck(root.path(), None, &[&prefix[..], &[bad.as_str()]].concat());
        assert_refusal(result, "invalid_staged_upgrade_digest");
    }
    let help = ck(root.path(), None, &["daemon", "upgrade", "--help"]);
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("--in-place"));
    assert!(!help.contains("--staged-sha256"));
    spy.assert_not_contacted();
}

#[test]
fn ck_staged_prepare_missing_explicit_record_does_not_contact_ambient_daemon() {
    let root = tempfile::tempdir().unwrap();
    let spy = Spy::new(root.path(), "ambient.json", 7);
    let absent = root.path().join("missing.json");
    let result = ck(
        root.path(),
        Some(&spy.record),
        &[
            "--subc",
            absent.to_str().unwrap(),
            "daemon",
            "upgrade",
            "--in-place",
            "--staged-sha256",
            D,
        ],
    );
    assert_refusal(result, "invalid_connection_file");
    spy.assert_not_contacted();
}

#[tokio::test]
async fn ck_staged_prepare_signals_and_sends_one_commit_on_the_issuing_connection() {
    let root = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir_in(root.path()).unwrap();
    let executable = private.path().join("private-daemon");
    std::fs::write(&executable, b"untouched").unwrap();
    let spy = Spy::new(root.path(), "named.json", 7);
    let record = subc_transport::connection_file::read_for_client(&spy.record).unwrap();
    let args = [
        "--subc",
        spy.record.to_str().unwrap(),
        "daemon",
        "upgrade",
        "--in-place",
        "--staged-sha256",
        D,
    ];
    let mut child = tokio::process::Command::from(ck_command(private.path(), None, &args))
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let listener = tokio::net::TcpListener::from_std(spy.listener).unwrap();
    let connection = async || {
        let (mut socket, _) = listener.accept().await.unwrap();
        authenticate_server(
            &mut socket,
            &record.key,
            &record.daemon_id,
            &record.daemon_ver,
            BUDGET,
        )
        .await
        .unwrap();
        exchange(&mut socket, 1, json!({"op":"server.describe"}), FrameType::Response, json!({
            "op":"server.describe", "pid":record.pid,
            "subc_ops":["daemon.prepare_upgrade","daemon.commit_upgrade"],
            "counters":{"daemon_identity":{"pid":record.pid,"executable":executable,
                "executable_sha256":"a".repeat(64),"core_version":"1.0.0","build_git_sha":null}},
        })).await;
        socket
    };
    let service = async {
        let mut socket = connection().await;
        // Timestamp the decision only after reading PREPARE, as the serving daemon does.
        let prepare = request(
            &mut socket,
            2,
            json!({"op":"daemon.prepare_upgrade","executable_sha256":D}),
        )
        .await;
        send_reply(&mut socket, &prepare, FrameType::Response, json!({"outcome":"approved","attempt_id":A,
            "executable_sha256":D,"expires_at_monotonic_ns":subc_uptime::suspend_inclusive_now().as_nanos() as u64 + 300_000_000_000})).await;
        exchange(&mut socket, 3, json!({"op":"daemon.commit_upgrade","attempt_id":A,"executable_sha256":D}),
            FrameType::Error, json!({"code":"upgrade_executable_mismatch","message":"fixture refused","detail":{"attempt_id":A}})).await;
        assert!(read_frame(&mut socket).await.unwrap().is_none());
        // The final line needs one more look at what is running, on a
        // connection of its own.
        let mut last = connection().await;
        assert!(read_frame(&mut last).await.unwrap().is_none());
    };
    let parent = async {
        let mut line = String::new();
        output.read_line(&mut line).await.unwrap();
        assert_eq!(
            line,
            format!(
                "{{\"state\":\"approved\",\"attempt_id\":\"{A}\",\"executable_sha256\":\"{D}\"}}\n"
            )
        );
        assert_eq!(std::fs::read(&executable).unwrap(), b"untouched");
        input.write_all(b"commit\n").await.unwrap();
        line.clear();
        output.read_to_string(&mut line).await.unwrap();
        assert_eq!(line, format!("{{\"state\":\"final\",\"phase\":\"commit\",\"outcome\":\"rejected\",\"attempt_id\":\"{A}\",\"reason\":\"upgrade_executable_mismatch\",\"detail\":null,\"serving\":\"original\"}}\n"));
        let result = child.wait_with_output().await.unwrap();
        assert_eq!(result.status.code(), Some(7));
        assert!(result.stderr.is_empty());
    };
    tokio::time::timeout(BUDGET, async { tokio::join!(service, parent) })
        .await
        .unwrap();
    assert_eq!(std::fs::read(executable).unwrap(), b"untouched");
}

async fn request(socket: &mut TcpStream, corr: u64, body: Value) -> Frame {
    let frame = read_frame(socket).await.unwrap().unwrap();
    assert_eq!(frame.header.ty, FrameType::Request);
    assert_eq!(frame.header.channel, 0);
    assert_eq!(frame.header.corr, corr);
    assert_eq!(serde_json::from_slice::<Value>(&frame.body).unwrap(), body);
    frame
}

async fn send_reply(socket: &mut TcpStream, frame: &Frame, ty: FrameType, response: Value) {
    let wire = Frame::build(
        ty,
        frame.header.flags,
        0,
        0,
        frame.header.corr,
        serde_json::to_vec(&response).unwrap(),
    )
    .unwrap();
    write_frame(socket, &wire).await.unwrap();
}

async fn exchange(socket: &mut TcpStream, corr: u64, body: Value, ty: FrameType, response: Value) {
    let frame = request(socket, corr, body).await;
    send_reply(socket, &frame, ty, response).await;
}

#[test]
fn ck_staged_prepare_exits_unknown_when_final_stdout_is_closed() {
    let root = tempfile::tempdir().unwrap();
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    let result = ck_command(
        root.path(),
        None,
        &["daemon", "upgrade", "--in-place", "--staged-sha256", D],
    )
    .stdout(Stdio::from(OwnedFd::from(writer)))
    .output()
    .unwrap();
    assert_eq!(result.status.code(), Some(5));
    assert!(result.stderr.is_empty());
}

/// Some runtimes give a child sockets instead of pipes. The parent then has no
/// final line to read, so the refusal must be readable on stderr.
#[test]
fn ck_staged_prepare_says_on_stderr_that_it_needs_pipes() {
    let root = tempfile::tempdir().unwrap();
    let spy = Spy::new(root.path(), "named.json", 7);
    let args = [
        "--subc",
        spy.record.to_str().unwrap(),
        "daemon",
        "upgrade",
        "--in-place",
        "--staged-sha256",
        D,
    ];
    let run = |stdin: Stdio, stdout: Stdio| {
        let child_root = tempfile::tempdir_in(root.path()).unwrap();
        ck_command(child_root.path(), None, &args)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
            .wait_with_output()
            .unwrap()
    };

    let result = run(Stdio::null(), Stdio::piped());
    assert_eq!(result.status.code(), Some(3));
    assert!(String::from_utf8(result.stdout)
        .unwrap()
        .contains("\"reason\":\"staged_upgrade_requires_pipes\""));
    assert!(String::from_utf8(result.stderr)
        .unwrap()
        .contains("staged_upgrade_requires_pipes"));

    let (mut parent, child) = std::os::unix::net::UnixStream::pair().unwrap();
    let result = run(Stdio::piped(), Stdio::from(OwnedFd::from(child)));
    assert_eq!(result.status.code(), Some(5));
    let mut line = String::new();
    std::io::Read::read_to_string(&mut parent, &mut line).unwrap();
    assert!(line.is_empty(), "{line}");
    assert!(String::from_utf8(result.stderr)
        .unwrap()
        .contains("staged_upgrade_requires_pipes"));
    spy.assert_not_contacted();
}
