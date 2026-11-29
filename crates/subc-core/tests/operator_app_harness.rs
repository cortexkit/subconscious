#![forbid(unsafe_code)]

mod common;

use common::{ckdev_subc, ckdev_subc_under_test, connect_authed_client};
use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
use subc_protocol::{
    manifest::{CapabilityDeclarations, Concurrency, IdentityScope, ModuleManifest, ProviderRole},
    peer::OPERATOR_APP_CAPABILITY,
    BindIdentity, Flags, Frame, FrameType, ModuleHelloBody, Priority, RouteTarget,
    PROTOCOL_VERSION,
};
use subc_transport::{read_frame, write_frame, CONNECTION_FILE_NAME};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};

const HARNESS: &str = "test-desktop";
const OPTED_IN: &str = "operator-app-opted-in";
const LEGACY: &str = "operator-app-legacy";

struct Daemon {
    child: Child,
    connection: PathBuf,
    _root: ScratchDir,
}

impl Daemon {
    async fn start(binary: impl AsRef<Path>) -> Self {
        let root = ScratchDir::new("operator-app-harness");
        for dir in ["data", "runtime", "config/cortexkit"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("config/cortexkit/subc.jsonc"),
            r#"{"version":1,"modules":{}}"#,
        )
        .unwrap();
        let child = Command::new(binary.as_ref())
            .env_remove(subc_protocol::SUBC_MODULE_ID_ENV)
            .env_remove(subc_protocol::SUBC_LAUNCH_NONCE_ENV)
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("SUBC_PORT", "0")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .env("SUBC_TEST_OPERATOR_APP_HARNESS", HARNESS)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Self {
            child,
            connection: root.join("runtime").join(CONNECTION_FILE_NAME),
            _root: root,
        };
        timeout(Duration::from_secs(10), async {
            while !daemon.connection.exists() {
                assert!(
                    daemon.child.try_wait().unwrap().is_none(),
                    "daemon exited during startup"
                );
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("daemon did not publish its connection file");
        daemon
    }

    async fn connect(&self) -> TcpStream {
        connect_authed_client(&self.connection).await.unwrap()
    }

    async fn register(&self, id: &str, operator_app: bool) -> TcpStream {
        let mut stream = self.connect().await;
        let mut manifest = ModuleManifest::builder(id, "0.0.0-test").build();
        manifest.provides = vec![ProviderRole::ToolProvider {
            tools: vec![],
            identity_scope: vec![IdentityScope::Session],
            concurrency: Concurrency::ModuleManaged,
            emits_push: false,
            sub_supervises: false,
        }];
        if operator_app {
            manifest.capabilities = Some(CapabilityDeclarations {
                provides: vec![OPERATOR_APP_CAPABILITY.into()],
                requires: vec![],
                must_never_reach: vec![],
            });
        }
        let hello = ModuleHelloBody {
            manifest,
            protocol_ver: PROTOCOL_VERSION,
            control_ops: None,
            launch_nonce: None,
            module_capabilities: None,
            resume_token: None,
        };
        send(&mut stream, FrameType::Hello, 1, &hello).await;
        let reply = receive(&mut stream).await;
        assert_eq!(
            reply.header.ty,
            FrameType::HelloAck,
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
        stream
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn send(stream: &mut TcpStream, ty: FrameType, corr: u64, body: &impl serde::Serialize) {
    let frame = Frame::build(
        ty,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        serde_json::to_vec(body).unwrap(),
    )
    .unwrap();
    write_frame(stream, &frame).await.unwrap();
}

async fn receive(stream: &mut TcpStream) -> Frame {
    timeout(Duration::from_secs(10), read_frame(stream))
        .await
        .expect("timed out reading daemon frame")
        .unwrap()
        .expect("daemon closed the connection")
}

async fn bind(
    opener: &mut TcpStream,
    module: &mut TcpStream,
    module_id: &str,
    harness: &str,
    corr: u64,
) -> Value {
    send(
        opener,
        FrameType::Request,
        corr,
        &json!({
            "op": "route.open",
            "target": RouteTarget::ToolProvider { module_id: module_id.into() },
            "identity": BindIdentity::new(harness, "wire-test"),
        }),
    )
    .await;
    let frame = receive(module).await;
    assert_eq!(frame.header.ty, FrameType::Request);
    assert_eq!(frame.header.channel, 0);
    let body: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(body["op"], "route.bind");
    assert_eq!(body["identity"]["harness"], harness);
    send(
        module,
        FrameType::Response,
        frame.header.corr,
        &json!({"op": "route.bind"}),
    )
    .await;
    let reply = receive(opener).await;
    assert_eq!(
        reply.header.ty,
        FrameType::Response,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    assert_eq!(reply.header.corr, corr);
    body
}

#[tokio::test]
async fn named_harness_is_stamped_only_for_opted_in_targets() {
    let daemon = Daemon::start(ckdev_subc_under_test()).await;
    let mut opener = daemon.connect().await;
    let mut opted_in = daemon.register(OPTED_IN, true).await;
    let mut legacy = daemon.register(LEGACY, false).await;

    let stamped = bind(&mut opener, &mut opted_in, OPTED_IN, HARNESS, 1).await;
    assert_eq!(stamped["operator_app"]["app"], "alfonso-desktop");
    assert!(stamped["operator_app"]["pid"].is_u64());

    let other = bind(
        &mut opener,
        &mut opted_in,
        OPTED_IN,
        "test-desktop-other",
        2,
    )
    .await;
    assert!(other.get("operator_app").is_none(), "{other}");

    let not_opted_in = bind(&mut opener, &mut legacy, LEGACY, HARNESS, 3).await;
    assert!(not_opted_in.get("operator_app").is_none(), "{not_opted_in}");
}

#[tokio::test]
async fn unrenamed_test_daemon_ignores_the_harness() {
    assert_no_stamp(env!("CARGO_BIN_EXE_ck-subc-under-test")).await;
}

#[tokio::test]
async fn regular_daemon_target_ignores_the_harness_even_when_renamed_ckdev() {
    // The integration test build enables test-support even for this target.
    assert_no_stamp(ckdev_subc()).await;
}

async fn assert_no_stamp(binary: impl AsRef<Path>) {
    let daemon = Daemon::start(binary).await;
    let mut opener = daemon.connect().await;
    let mut module = daemon.register(OPTED_IN, true).await;
    let body = bind(&mut opener, &mut module, OPTED_IN, HARNESS, 1).await;
    assert!(body.get("operator_app").is_none(), "{body}");
}
