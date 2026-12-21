use std::{io::ErrorKind, net::TcpListener as StdListener, process::Command};

use subc_control::{DaemonCommitUpgradeRequest, DaemonPrepareUpgradeReply};
use subc_transport::{
    auth::authenticate_server,
    connection_file::{write_atomic, ConnectionInfo, Endpoint, SCHEMA_VERSION},
    read_frame,
};
use tokio::net::{TcpListener, TcpSocket, TcpStream};

use super::super::super::super::super::AUTH_DEADLINE;
use super::*;

fn record(port: u16, unique: u8) -> ConnectionInfo {
    ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: Some(subc_protocol::PROTOCOL_VERSION),
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port,
        }],
        key: vec![unique; 32],
        daemon_id: [unique; 16],
        pid: PID,
        daemon_ver: "fixture".into(),
    }
}

async fn authenticated(listener: &TcpListener, info: &ConnectionInfo) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    authenticate_server(
        &mut stream,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        AUTH_DEADLINE,
    )
    .await
    .unwrap();
    stream
}

async fn request(peer: &mut TcpStream, corr: u64, expected: Value) {
    let received = read_frame(peer).await.unwrap().unwrap();
    assert_eq!(received.header.ty, FrameType::Request);
    assert_eq!(received.header.channel, 0);
    assert_eq!(received.header.corr, corr);
    assert_eq!(
        serde_json::from_slice::<Value>(&received.body).unwrap(),
        expected
    );
}

async fn respond(peer: &mut TcpStream, corr: u64, body: Value) {
    write_frame(peer, &frame(FrameType::Response, 0, corr, body))
        .await
        .unwrap();
}

async fn poll_exchange(peer: &mut TcpStream, live: bool) {
    request(peer, 1, json!({"op": "server.describe"})).await;
    respond(peer, 1, described()).await;
    request(peer, 2, json!({"op": "supervisor.list"})).await;
    respond(
        peer,
        2,
        json!({"op": "supervisor.list", "modules": [
            {"module_id": "active", "state": "running", "live": live},
        ]}),
    )
    .await;
    assert!(read_frame(peer).await.unwrap().is_none());
}

async fn reconcile_after_record_changes(has_receipt: bool) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("connection.json");
    let old = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let new = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let old_info = record(old.local_addr().unwrap().port(), 1);
    let new_info = record(new.local_addr().unwrap().port(), 2);
    write_atomic(&path, &old_info).unwrap();

    let caller = async {
        let mut prepared = Prepared {
            client: PinnedClient::connect(path.clone()).await.unwrap(),
            identity: startup(),
            approval: DaemonPrepareUpgradeReply::new(A, D, 300_000_000_000).unwrap(),
        };
        // The socket fixture stands in for prepare; reserve describe and prepare
        // correlations locally before sending the only effectful request.
        for _ in 0..2 {
            prepared
                .client
                .request_frame(&ClientControlRequest::ServerDescribe {})
                .unwrap();
        }
        let commit = prepared
            .client
            .request_frame(&DaemonCommitUpgradeRequest::new(A, D).unwrap())
            .unwrap();
        assert_eq!(commit.header.corr, CORR);
        let called_at_ms = unix_ms();
        write_frame(&mut prepared.client.stream, &commit)
            .await
            .unwrap();
        after_dispatch(prepared, CORR, called_at_ms).await
    };
    let daemon = async {
        let mut original = authenticated(&old, &old_info).await;
        request(
            &mut original,
            CORR,
            json!({"op": "daemon.commit_upgrade", "attempt_id": A, "executable_sha256": D}),
        )
        .await;
        if has_receipt {
            respond(&mut original, CORR, receipt()).await;
            assert!(read_frame(&mut original).await.unwrap().is_none());
        }
        drop(original);
        // The matching attempt and running image are not enough while an
        // active module isn't live. The next poll must reread the same path.
        let mut first_poll = authenticated(&old, &old_info).await;
        poll_exchange(&mut first_poll, false).await;
        write_atomic(&path, &new_info).unwrap();
        let mut second_poll = authenticated(&new, &new_info).await;
        poll_exchange(&mut second_poll, true).await;
    };
    let (outcome, ()) = time::timeout(time::Duration::from_secs(5), async {
        tokio::join!(caller, daemon)
    })
    .await
    .expect("isolated peers must reach live roster on the new endpoint");
    assert_eq!(outcome, Completion::Upgraded);
}

#[tokio::test]
async fn staged_reconciliation_polls_replaced_record_after_matching_receipt() {
    reconcile_after_record_changes(true).await;
}

#[tokio::test]
async fn staged_reconciliation_polls_replaced_record_after_receipt_lost_across_exec() {
    reconcile_after_record_changes(false).await;
}

#[tokio::test(start_paused = true)]
async fn staged_reconciliation_does_not_try_second_endpoint() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("connection.json");
    let unavailable = TcpSocket::new_v4().unwrap();
    unavailable.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let alternate = StdListener::bind("127.0.0.1:0").unwrap();
    alternate.set_nonblocking(true).unwrap();
    let mut info = record(unavailable.local_addr().unwrap().port(), 1);
    info.endpoints
        .extend(record(alternate.local_addr().unwrap().port(), 1).endpoints);
    write_atomic(&path, &info).unwrap();
    assert_eq!(
        poll_until(&path, &commit(&startup())).await,
        Completion::Unknown("upgrade_completion_unconfirmed")
    );
    assert_eq!(
        alternate.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
}

#[test]
fn staged_reconciliation_does_not_discover_alternate_when_original_file_is_missing() {
    const CHILD: &str = "STAGED_RECONCILIATION_MISSING_ORIGINAL";
    if let Some(path) = std::env::var_os(CHILD) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            let start = Instant::now();
            assert_eq!(
                poll_until(Path::new(&path), &commit(&startup())).await,
                Completion::Unknown("upgrade_completion_unconfirmed")
            );
            assert_eq!(start.elapsed(), time::Duration::from_secs(60));
        });
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let alternate = StdListener::bind("127.0.0.1:0").unwrap();
    alternate.set_nonblocking(true).unwrap();
    let alternate_path = root.path().join("alternate.json");
    write_atomic(
        &alternate_path,
        &record(alternate.local_addr().unwrap().port(), 2),
    )
    .unwrap();

    let mut child = Command::new(std::env::current_exe().unwrap());
    let (_, test_module) = module_path!().split_once("::").unwrap();
    child.env_clear().current_dir(root.path())
        .env(CHILD, root.path().join("missing.json"))
        .env("SUBC_CONNECTION_FILE", alternate_path)
        .arg("--exact")
        .arg(format!("{test_module}::staged_reconciliation_does_not_discover_alternate_when_original_file_is_missing"));
    for (name, dir) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_RUNTIME_DIR", "run"),
        ("TMPDIR", "tmp"),
    ] {
        let path = root.path().join(dir);
        std::fs::create_dir(&path).unwrap();
        child.env(name, path);
    }
    let output = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        alternate.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
}
