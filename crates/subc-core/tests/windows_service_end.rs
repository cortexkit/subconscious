#![forbid(unsafe_code)]
#![cfg(windows)]

//! A service that is asked to end itself, the way `ck` asks on Windows.

use cortexkit_test_support::{ckdev_binary, dev_command, ScratchDir};
use serde_json::{json, Value};
use std::{
    fs,
    process::{Child, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use subc_client_rs::{HandlerOutcome, ModuleHandler, RequestCtx, RouteCloseReason};
use subc_protocol::{manifest::ModuleManifest, Flags, Frame, FrameType, Priority};
use subc_transport::{
    authenticate_client,
    frame_io::{read_frame, write_frame},
};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Observer(Arc<Mutex<Vec<RouteCloseReason>>>);

#[async_trait::async_trait]
impl ModuleHandler for Observer {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(Vec::new())
    }

    async fn on_draining(&self, reason: RouteCloseReason, _deadline: SystemTime) {
        self.0.lock().unwrap().push(reason);
    }
}

async fn request(connection: &std::path::Path, intent: &str) -> Value {
    let info = subc_transport::read_for_client(connection).unwrap();
    let endpoint = &info.endpoints[0];
    let mut stream = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .unwrap();
    authenticate_client(&mut stream, &info, Duration::from_secs(2))
        .await
        .unwrap();
    let frame = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        1,
        serde_json::to_vec(&json!({"op": "daemon.shutdown_intent", "intent": intent})).unwrap(),
    )
    .unwrap();
    write_frame(&mut stream, &frame).await.unwrap();
    let reply = read_frame(&mut stream).await.unwrap().unwrap();
    assert_eq!(reply.header.ty, FrameType::Response, "{:?}", reply.body);
    serde_json::from_slice(&reply.body).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_asked_to_end_tells_its_modules_and_ends() {
    let root = ScratchDir::new("windows-service-end");
    for dir in ["data", "runtime", "config/cortexkit"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(
        root.join("config/cortexkit/subc.jsonc"),
        serde_json::to_vec(&json!({"version": 1, "modules": {}})).unwrap(),
    )
    .unwrap();
    let mut daemon = Daemon(
        dev_command(ckdev_binary(env!("CARGO_BIN_EXE_ck-subc-under-test")))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("HOME", root.path())
            .env("USERPROFILE", root.path())
            .env("APPDATA", root.join("config"))
            .env("LOCALAPPDATA", root.join("data"))
            .env("SUBC_PORT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let connection = root
        .join("runtime")
        .join(subc_transport::CONNECTION_FILE_NAME);
    timeout(Duration::from_secs(20), async {
        while !connection.exists() {
            assert!(daemon.0.try_wait().unwrap().is_none(), "the daemon ended");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the daemon did not publish its connection file");

    let heard = Arc::new(Mutex::new(Vec::new()));
    let (_handle, serving) = subc_client_rs::serve_with_handle(
        &connection,
        ModuleManifest::builder("end-observer", "0.1.0").build(),
        Observer(Arc::clone(&heard)),
    )
    .await
    .unwrap();
    let serving = tokio::spawn(serving);

    assert_eq!(request(&connection, "restart").await["intent"], "restart");
    let reply = request(&connection, "end").await;
    assert_eq!(reply["intent"], "end");
    assert!(reply["expires_at_ms"].as_u64().is_some());

    let status = timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = daemon.0.try_wait().unwrap() {
                return status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the daemon did not end");
    assert!(status.success(), "{status}");
    timeout(Duration::from_secs(5), serving)
        .await
        .expect("the module's connection did not end")
        .unwrap()
        .unwrap();
    assert_eq!(*heard.lock().unwrap(), [RouteCloseReason::Restart]);
}
