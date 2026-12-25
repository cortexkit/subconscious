use std::net::TcpListener as StdListener;

use subc_transport::{
    auth::authenticate_server,
    connection_file::{write_atomic, Endpoint, SCHEMA_VERSION},
};
use tokio::net::{TcpListener, TcpSocket};

use super::*;

fn record(port: u16) -> ConnectionInfo {
    ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: Some(subc_protocol::PROTOCOL_VERSION),
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port,
        }],
        key: vec![0x42; 32],
        daemon_id: [0x17; 16],
        pid: 4321,
        daemon_ver: "fixture".into(),
    }
}

fn description(pid: u32) -> Value {
    json!({
        "op": "server.describe",
        "subc_ops": [DaemonPrepareUpgradeRequest::OP, DaemonCommitUpgradeRequest::OP],
        "counters": {"daemon_identity": {
            "pid": pid,
            "executable": "/private/fixture/daemon",
            "executable_sha256": "b".repeat(64),
            "core_version": "0.99.0",
            "build_git_sha": null,
        }},
    })
}

fn options(path: PathBuf) -> Options {
    Options {
        path,
        request: request().0,
    }
}

async fn prepare_only(options: Options) -> Result<Prepared, Failure> {
    prepare(options, &mut None, std::future::pending()).await
}

async fn described_peer(
    listener: &TcpListener,
    info: &ConnectionInfo,
    description: Value,
) -> TcpStream {
    let (mut peer, _) = listener.accept().await.unwrap();
    authenticate_server(
        &mut peer,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        AUTH_DEADLINE,
    )
    .await
    .unwrap();
    let describe = read_frame(&mut peer).await.unwrap().unwrap();
    assert_eq!(describe.header.channel, 0);
    assert_eq!(describe.header.corr, 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&describe.body).unwrap(),
        json!({"op": "server.describe"})
    );
    write_frame(&mut peer, &frame(FrameType::Response, 1, description))
        .await
        .unwrap();
    peer
}

async fn received_prepare(peer: &mut TcpStream) {
    let prepare = read_frame(peer).await.unwrap().unwrap();
    assert_eq!(prepare.header.ty, FrameType::Request);
    assert_eq!(prepare.header.channel, 0);
    assert_eq!(prepare.header.corr, 2);
    assert_eq!(
        serde_json::from_slice::<Value>(&prepare.body).unwrap(),
        json!({"op": "daemon.prepare_upgrade", "executable_sha256": D})
    );
}

#[tokio::test]
async fn prepare_keeps_the_authenticated_connection_and_full_record() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("connection.json");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut info = record(listener.local_addr().unwrap().port());
    info.endpoints.push(Endpoint {
        host: "::1".into(),
        port: 4322,
    });
    write_atomic(&path, &info).unwrap();
    let peer = async {
        let mut peer = described_peer(&listener, &info, description(info.pid)).await;
        received_prepare(&mut peer).await;
        let expires = approval_clock().unwrap() + GRANT_NS;
        let mut old = approved(expires);
        old["attempt_id"] = json!("c".repeat(32));
        write_frame(&mut peer, &frame(FrameType::Response, 1, old))
            .await
            .unwrap();
        write_frame(&mut peer, &frame(FrameType::Response, 2, approved(expires)))
            .await
            .unwrap();
        peer
    };
    let (result, mut peer) = tokio::join!(prepare_only(options(path.clone())), peer);
    let mut prepared = result.unwrap();
    assert_eq!(prepared.identity.pid, info.pid);
    assert_eq!(
        prepared.identity.executable,
        PathBuf::from("/private/fixture/daemon")
    );
    assert_eq!(prepared.identity.executable_sha256, "b".repeat(64));
    assert_eq!(prepared.identity.core_version, "0.99.0");
    assert_eq!(prepared.identity.build_git_sha, None);
    assert_eq!(prepared.approval.attempt_id(), A);
    assert_eq!(
        prepared.client.stream.local_addr().unwrap(),
        peer.peer_addr().unwrap()
    );
    assert!(prepared.client.stream.nodelay().unwrap());
    let commit = DaemonCommitUpgradeRequest::new(prepared.approval.attempt_id(), D).unwrap();
    let commit_frame = prepared.client.request_frame(&commit).unwrap();
    assert_eq!(commit_frame.header.corr, 3);

    assert_eq!(prepared.client.path(), path);
    assert!(prepared.client.check_record().is_ok());
    let mut reordered = info.clone();
    reordered.endpoints.swap(0, 1);
    let mut different_daemon = info.clone();
    different_daemon.daemon_id[0] ^= 1;
    let mut different_key = info.clone();
    different_key.key[0] ^= 1;
    for changed in [reordered, different_daemon, different_key] {
        write_atomic(&path, &changed).unwrap();
        assert_eq!(
            prepared.client.check_record().err(),
            Some(Failure::refused("connection_file_changed"))
        );
    }
    drop(prepared);
    assert!(read_frame(&mut peer).await.unwrap().is_none());
}

#[tokio::test]
async fn prepare_requires_both_ops_and_a_valid_startup_identity_before_review() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("connection.json");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let info = record(listener.local_addr().unwrap().port());
    write_atomic(&path, &info).unwrap();
    let mut cases = Vec::new();
    for ops in [
        json!([]),
        json!([DaemonPrepareUpgradeRequest::OP]),
        json!([DaemonCommitUpgradeRequest::OP]),
    ] {
        let mut reply = description(info.pid);
        reply["subc_ops"] = ops;
        cases.push((reply, "staged_upgrade_unsupported"));
    }
    cases.push((description(info.pid + 1), "invalid_daemon_identity"));
    let mut no_identity = description(info.pid);
    no_identity["counters"] = json!({});
    cases.push((no_identity, "invalid_daemon_identity"));
    for field in [
        "executable",
        "executable_sha256",
        "core_version",
        "build_git_sha",
    ] {
        let mut reply = description(info.pid);
        reply["counters"]["daemon_identity"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        cases.push((reply, "invalid_daemon_identity"));
    }
    for (reply, code) in cases {
        let peer = async {
            let mut peer = described_peer(&listener, &info, reply).await;
            assert!(
                read_frame(&mut peer).await.unwrap().is_none(),
                "unexpected prepare for {code}"
            );
        };
        let (result, ()) = tokio::join!(prepare_only(options(path.clone())), peer);
        assert_eq!(result.err(), Some(Failure::refused(code)));
    }
}

#[tokio::test]
async fn no_matching_prepare_reply_cannot_adopt_an_abandoned_approval() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("connection.json");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let info = record(listener.local_addr().unwrap().port());
    write_atomic(&path, &info).unwrap();
    let only_abandoned = async {
        let mut peer = described_peer(&listener, &info, description(info.pid)).await;
        received_prepare(&mut peer).await;
        let expires = approval_clock().unwrap() + GRANT_NS;
        write_frame(&mut peer, &frame(FrameType::Response, 1, approved(expires)))
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(prepare_only(options(path)), only_abandoned);
    assert_eq!(
        result.err(),
        Some(Failure::Unknown("control_connection_closed"))
    );
}

#[tokio::test]
async fn refuses_nonloopback_first_and_never_tries_the_loopback_second() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("connection.json");
    let first = StdListener::bind("0.0.0.0:0").unwrap();
    let second = StdListener::bind("127.0.0.1:0").unwrap();
    let mut info = record(first.local_addr().unwrap().port());
    info.endpoints[0].host = "0.0.0.0".into();
    info.endpoints.push(
        record(second.local_addr().unwrap().port())
            .endpoints
            .remove(0),
    );
    write_atomic(&path, &info).unwrap();
    let result = prepare_only(options(path.clone())).await;
    assert_eq!(
        result.err(),
        Some(Failure::refused("first_endpoint_not_loopback"))
    );
    for listener in [&first, &second] {
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    let not_serving = TcpSocket::new_v4().unwrap();
    not_serving.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    info.endpoints[0] = record(not_serving.local_addr().unwrap().port())
        .endpoints
        .remove(0);
    write_atomic(&path, &info).unwrap();
    let result = prepare_only(options(path)).await;
    assert_eq!(
        result.err(),
        Some(Failure::refused("named_daemon_unreachable"))
    );
    assert_eq!(
        second.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
