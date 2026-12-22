//! When the wrapper keeps its engine and when it stops it, as the daemon connection ends.
//! Only an announced in-place upgrade that is followed by a reconnect in time keeps it.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};
use subc_protocol::{
    Flags, Frame, FrameType, ModuleHelloAckBody, ModuleHelloBody, Priority, PROTOCOL_VERSION,
};
use subc_transport::{
    authenticate_server,
    connection_file::{
        generate_daemon_id, generate_key, write_atomic_with_local_endpoint, ConnectionInfo,
        Endpoint, LocalEndpoint, SCHEMA_VERSION,
    },
    read_frame, write_frame,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream, UnixListener},
    process::{Child, Command},
    time::{sleep, timeout},
};

const LIMIT: Duration = Duration::from_secs(12);
/// Long enough that the engine would have been told to stop well before it, had the
/// wrapper read the end of the connection as a stop.
const RECONNECT: Duration = Duration::from_millis(2_500);

async fn send<S: AsyncWrite + Unpin>(stream: &mut S, ty: FrameType, corr: u64, body: Value) {
    let body = if ty == FrameType::Goodbye {
        vec![]
    } else {
        serde_json::to_vec(&body).unwrap()
    };
    let flags = Flags::new(false, Priority::Interactive, false);
    let frame = Frame::build(ty, flags, 0, 0, corr, body).unwrap();
    write_frame(stream, &frame).await.unwrap();
    stream.flush().await.unwrap();
}

/// Answers a HELLO and returns its body.
async fn register<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    info: &ConnectionInfo,
    resume_token: &str,
) -> ModuleHelloBody {
    authenticate_server(
        stream,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    let hello = read_frame(stream).await.unwrap().unwrap();
    assert_eq!(hello.header.ty, FrameType::Hello);
    let ack = ModuleHelloAckBody {
        resume_token: Some(resume_token.into()),
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: vec![],
        subc_capabilities: vec![],
        storage: None,
        machine_id: None,
    };
    send(
        stream,
        FrameType::HelloAck,
        hello.header.corr,
        serde_json::to_value(ack).unwrap(),
    )
    .await;
    serde_json::from_slice(&hello.body).unwrap()
}

fn unix_ms(after: Duration) -> u64 {
    (SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + after).as_millis() as u64
}

/// A wrapper registered with a stand-in daemon, running a stand-in engine.
struct Rig {
    root: tempfile::TempDir,
    wrapper: Child,
    primary: Option<TcpStream>,
    local: UnixListener,
    info: ConnectionInfo,
    // Keeps the wrapper's ck-bus connection attempts waiting instead of refused.
    _tcp: TcpListener,
}

impl Rig {
    async fn start(module_id: &str) -> Self {
        // A Unix socket path must stay short, which a macOS temporary folder is not.
        let root = tempfile::Builder::new()
            .prefix("ckn")
            .tempdir_in("/tmp")
            .unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let info = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: tcp.local_addr().unwrap().port(),
            }],
            key: generate_key().unwrap(),
            daemon_id: generate_daemon_id().unwrap(),
            pid: std::process::id(),
            daemon_ver: "0.41.0".into(),
        };
        let socket = root.path().join("subc.sock");
        let local = UnixListener::bind(&socket).unwrap();
        let connection = root.path().join("subc.json");
        write_atomic_with_local_endpoint(
            &connection,
            &info,
            Some(&LocalEndpoint::Unix { path: socket }),
        )
        .unwrap();
        let engine = root.path().join("engine");
        fs::write(&engine, include_str!("fixtures/engine.py")).unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o700)).unwrap();
        let config = root.path().join("server.conf");
        fs::write(
            &config,
            json!({"events": root.path().join("engine.jsonl")}).to_string(),
        )
        .unwrap();
        let wrapper = Command::new(env!("CARGO_BIN_EXE_ck-nats-server"))
            .arg("-c")
            .arg(config)
            .arg("--engine")
            .arg(engine)
            .arg("--subc")
            .arg(connection)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("SUBC_MODULE_ID", module_id)
            .env("SUBC_LAUNCH_NONCE", "wrapper-launch-nonce")
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (mut primary, _) = timeout(LIMIT, tcp.accept()).await.unwrap().unwrap();
        let hello = register(&mut primary, &info, "first-token").await;
        assert_eq!(hello.launch_nonce.as_deref(), Some("wrapper-launch-nonce"));
        assert_eq!(
            hello.module_capabilities,
            Some(vec!["live-upgrade/v1".to_string()])
        );
        let rig = Self {
            root,
            wrapper,
            primary: Some(primary),
            local,
            info,
            _tcp: tcp,
        };
        rig.wait_for("the first engine state", |events| {
            events.iter().any(|event| event["type"] == "state")
        })
        .await;
        rig
    }

    fn events(&self) -> Vec<Value> {
        fs::read_to_string(self.root.path().join("engine.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    async fn wait_for(&self, what: &str, done: impl Fn(&[Value]) -> bool) {
        timeout(LIMIT, async {
            while !done(&self.events()) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} did not arrive: {:?}", self.events()));
    }

    /// The pids of every engine started so far.
    fn engines(&self) -> Vec<u64> {
        self.events()
            .iter()
            .filter(|event| event["startup"] == true)
            .map(|event| event["process_id"].as_u64().unwrap())
            .collect()
    }

    fn told_to_stop(&self) -> bool {
        self.events()
            .iter()
            .any(|event| event["type"] == "shutdown")
    }

    async fn push(&mut self, body: Value) {
        send(self.primary.as_mut().unwrap(), FrameType::Push, 0, body).await;
    }

    async fn announce_upgrade(&mut self) {
        let reconnect_by_ms = unix_ms(RECONNECT);
        self.push(json!({"op": "module.upgrading", "reconnect_by_ms": reconnect_by_ms}))
            .await;
    }

    async fn stopped(&mut self) {
        self.wait_for("the engine's shutdown command", |events| {
            events.iter().any(|event| event["type"] == "shutdown")
        })
        .await;
        timeout(LIMIT, self.wrapper.wait())
            .await
            .expect("the wrapper exits after its engine")
            .unwrap();
        assert_eq!(self.engines().len(), 1, "no engine is started again");
    }
}

async fn health<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S) -> Value {
    send(
        stream,
        FrameType::Request,
        501,
        json!({"op": "health.check"}),
    )
    .await;
    timeout(LIMIT, async {
        loop {
            let frame = read_frame(stream).await.unwrap().unwrap();
            if frame.header.corr == 501 && frame.header.ty == FrameType::Response {
                return serde_json::from_slice(&frame.body).unwrap();
            }
        }
    })
    .await
    .expect("the wrapper answers health")
}

async fn keeps_its_engine_through_an_upgrade(module_id: &str) {
    let mut rig = Rig::start(module_id).await;
    let engines = rig.engines();
    assert_eq!(engines.len(), 1);

    rig.announce_upgrade().await;
    drop(rig.primary.take());
    let (mut resumed, _) = timeout(LIMIT, rig.local.accept()).await.unwrap().unwrap();
    let hello = register(&mut resumed, &rig.info, "second-token").await;
    assert_eq!(hello.resume_token.as_deref(), Some("first-token"));
    assert_eq!(hello.launch_nonce, None);
    assert_eq!(hello.manifest.module_id, module_id);
    assert_eq!(health(&mut resumed).await["status"], "ok");

    // Outlast the deadline: having reconnected, the wrapper must not act on it.
    sleep(RECONNECT).await;
    assert_eq!(rig.engines(), engines, "the engine process is the same one");
    assert!(!rig.told_to_stop());

    // The new connection has announced nothing, so its end is a stop again.
    drop(resumed);
    rig.stopped().await;
}

#[tokio::test]
async fn an_announced_upgrade_keeps_the_local_servers_engine() {
    keeps_its_engine_through_an_upgrade("nats-server").await;
}

#[tokio::test]
async fn an_announced_upgrade_keeps_the_hubs_engine() {
    keeps_its_engine_through_an_upgrade("nats-hub").await;
}

#[tokio::test]
async fn a_missed_reconnect_deadline_stops_the_engine() {
    let mut rig = Rig::start("nats-server").await;
    rig.announce_upgrade().await;
    drop(rig.primary.take());
    sleep(RECONNECT / 2).await;
    assert!(
        !rig.told_to_stop(),
        "the engine runs until the deadline: {:?}",
        rig.events()
    );
    rig.stopped().await;
}

#[tokio::test]
async fn a_connection_that_ends_unannounced_stops_the_engine() {
    let mut rig = Rig::start("nats-server").await;
    drop(rig.primary.take());
    rig.stopped().await;
}

#[tokio::test]
async fn a_daemon_goodbye_stops_the_engine() {
    let mut rig = Rig::start("nats-server").await;
    let primary = rig.primary.as_mut().unwrap();
    send(primary, FrameType::Goodbye, 0, Value::Null).await;
    rig.stopped().await;
}

/// The engine stops at the notice, while the connection is still open.
async fn draining_stops_the_engine(reason: &str) {
    let mut rig = Rig::start("nats-server").await;
    let deadline_ms = unix_ms(Duration::from_secs(5));
    rig.push(json!({"op": "module.draining", "reason": reason, "deadline_ms": deadline_ms}))
        .await;
    rig.wait_for("the engine's shutdown command", |events| {
        events.iter().any(|event| event["type"] == "shutdown")
    })
    .await;
    assert!(rig.wrapper.try_wait().unwrap().is_none());
    let primary = rig.primary.as_mut().unwrap();
    send(primary, FrameType::Goodbye, 0, Value::Null).await;
    rig.stopped().await;
}

#[tokio::test]
async fn draining_for_disable_stops_the_engine() {
    draining_stops_the_engine("disable").await;
}

#[tokio::test]
async fn draining_for_daemon_shutdown_stops_the_engine() {
    draining_stops_the_engine("daemon_shutdown").await;
}

#[tokio::test]
async fn an_engine_ends_with_a_wrapper_killed_while_it_waits_to_reconnect() {
    let mut rig = Rig::start("nats-server").await;
    rig.announce_upgrade().await;
    drop(rig.primary.take());
    sleep(Duration::from_millis(200)).await;
    assert!(rig.wrapper.try_wait().unwrap().is_none());
    rig.wrapper.kill().await.unwrap();
    rig.wait_for("the end of the engine's input", |events| {
        events.iter().any(|event| event["eof"] == true)
    })
    .await;
    assert!(!rig.told_to_stop(), "nobody was left to send a shutdown");
}
