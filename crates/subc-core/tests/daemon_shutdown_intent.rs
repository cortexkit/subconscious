#![forbid(unsafe_code)]
#![cfg(unix)]

use cortexkit_test_support::{ckdev_binary, dev_command, ScratchDir};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Child, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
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

struct Daemon {
    child: Child,
    root: ScratchDir,
    connection: PathBuf,
}

impl Daemon {
    async fn start(window_ms: Option<u64>) -> Self {
        Self::start_with_modules(window_ms, &[]).await
    }

    async fn start_with_modules(window_ms: Option<u64>, modules: &[(&str, &str)]) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = ScratchDir::new(&format!("shutdown-intent-{stamp}"));
        for dir in ["data", "runtime", "config/cortexkit"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let configured: serde_json::Map<_, _> = modules
            .iter()
            .map(|&(id, fixture)| {
                (id.to_owned(), json!({
                    "program": env!("CARGO_BIN_EXE_channel-module-rs"),
                    "protocol": "subc", "enabled": true, "reserved": true,
                    "registration_channel": true,
                    "env": {"CHANNEL_MODULE_ROOT": root.path(), "CHANNEL_MODULE_UPGRADE_FIXTURE": fixture},
                }))
            })
            .collect();
        fs::write(
            root.join("config/cortexkit/subc.jsonc"),
            serde_json::to_vec(&json!({"version":1,"modules":configured})).unwrap(),
        )
        .unwrap();
        let mut command = dev_command(ckdev_binary(env!("CARGO_BIN_EXE_ck-subc-under-test")));
        command
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("SUBC_PORT", "0")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .env_remove("SUBC_TEST_SHUTDOWN_INTENT_WINDOW_MS")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(ms) = window_ms {
            command.env("SUBC_TEST_SHUTDOWN_INTENT_WINDOW_MS", ms.to_string());
        }
        let child = command.spawn().unwrap();
        let connection = root
            .join("runtime")
            .join(subc_transport::CONNECTION_FILE_NAME);
        let mut daemon = Self {
            child,
            root,
            connection,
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
        for (id, _) in modules {
            timeout(Duration::from_secs(10), async {
                while !daemon.root.join(format!("{id}.registered")).exists() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{id} did not register"));
        }
        daemon
    }

    async fn request(&self, body: Value) -> Frame {
        timeout(Duration::from_secs(3), async {
            let info = subc_transport::read_for_client(&self.connection).unwrap();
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
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            write_frame(&mut stream, &frame).await.unwrap();
            read_frame(&mut stream).await.unwrap().unwrap()
        })
        .await
        .unwrap()
    }

    fn drain_reasons(&self, id: &str) -> Vec<Value> {
        let events = fs::read_to_string(self.root.join(format!("{id}.events"))).unwrap_or_default();
        events
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["event"] == "draining")
            .map(|event| event["reason"].clone())
            .collect()
    }

    async fn stop(&mut self) {
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(self.child.id() as i32).unwrap(),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    assert!(status.success(), "graceful shutdown failed: {status}");
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("daemon did not shut down");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Observer(Arc<Mutex<Vec<(RouteCloseReason, SystemTime)>>>);

#[async_trait::async_trait]
impl ModuleHandler for Observer {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(Vec::new())
    }

    async fn on_draining(&self, reason: RouteCloseReason, deadline: SystemTime) {
        self.0.lock().unwrap().push((reason, deadline));
    }
}

async fn shutdown_notice(announce: bool, window_ms: Option<u64>, expected: RouteCloseReason) {
    let mut daemon = Daemon::start(window_ms).await;
    let events = Arc::new(Mutex::new(Vec::new()));
    let (_handle, serving) = subc_client_rs::serve_with_handle(
        &daemon.connection,
        ModuleManifest::builder("shutdown-observer", "0.1.0").build(),
        Observer(Arc::clone(&events)),
    )
    .await
    .unwrap();
    let serving = tokio::spawn(serving);
    if announce {
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let reply = daemon
            .request(json!({"op":"daemon.shutdown_intent", "intent":"restart"}))
            .await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["intent"], "restart");
        let expiry = body["expires_at_ms"].as_u64().unwrap();
        assert!(expiry >= before + window_ms.unwrap_or(120_000));
        assert!(
            expiry
                <= SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64
                    + window_ms.unwrap_or(120_000)
        );
    }
    if let Some(ms) = window_ms {
        sleep(Duration::from_millis(ms + 20)).await;
    }
    let stopped_at = SystemTime::now();
    daemon.stop().await;
    timeout(Duration::from_secs(2), serving)
        .await
        .expect("module connection did not end")
        .unwrap()
        .unwrap();
    let events = events.lock().unwrap();
    assert_eq!(
        events.len(),
        1,
        "on_draining must run exactly once before connection end"
    );
    assert_eq!(events[0].0, expected);
    assert!(
        events[0].1 > stopped_at,
        "notice must carry the shutdown deadline"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announced_daemon_restart_calls_on_draining_before_connection_end() {
    shutdown_notice(true, None, RouteCloseReason::Restart).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announced_daemon_shutdown_sends_new_reason_only_to_opted_in_modules() {
    let mut daemon = Daemon::start_with_modules(
        None,
        &[
            ("opted-in", "drain-daemon-shutdown"),
            ("legacy", "legacy-drain"),
        ],
    )
    .await;
    let reply = daemon
        .request(json!({"op":"daemon.shutdown_intent", "intent":"restart"}))
        .await;
    assert_eq!(reply.header.ty, FrameType::Response);
    daemon.stop().await;
    assert_eq!(daemon.drain_reasons("legacy"), [json!("restart")]);
    assert_eq!(daemon.drain_reasons("opted-in"), [json!("daemon_shutdown")]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opted_in_module_restart_still_sends_restart() {
    let mut daemon =
        Daemon::start_with_modules(None, &[("opted-in", "drain-daemon-shutdown")]).await;
    let reply = daemon
        .request(json!({"op":"supervisor.restart", "module_id":"opted-in"}))
        .await;
    assert_eq!(reply.header.ty, FrameType::Response, "{:?}", reply.body);
    timeout(Duration::from_secs(2), async {
        loop {
            let reasons = daemon.drain_reasons("opted-in");
            if !reasons.is_empty() {
                assert_eq!(reasons, [json!("restart")]);
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("module did not receive its restart notice");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unannounced_daemon_shutdown_calls_on_draining_with_disable() {
    shutdown_notice(false, None, RouteCloseReason::Disable).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_restart_intent_calls_on_draining_with_disable() {
    shutdown_notice(true, Some(20), RouteCloseReason::Disable).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_intent_refuses_unsupported_and_missing_intents() {
    let mut daemon = Daemon::start(None).await;
    for body in [
        json!({"op":"daemon.shutdown_intent", "intent":"stop"}),
        json!({"op":"daemon.shutdown_intent"}),
        json!({"op":"daemon.shutdown_intent", "intent":7}),
    ] {
        let reply = daemon.request(body).await;
        assert_eq!(reply.header.ty, FrameType::Error);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["code"], "invalid_params");
        assert!(body["message"].as_str().unwrap().contains("restart"));
    }
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hidden_announce_restart_command_prints_reply() {
    let mut daemon = Daemon::start(None).await;
    let output = dev_command(ckdev_binary(env!("CARGO_BIN_EXE_ck-under-test")))
        .env("XDG_DATA_HOME", daemon.root.join("client-data"))
        .env("XDG_RUNTIME_DIR", daemon.root.join("client-runtime"))
        .env("XDG_CONFIG_HOME", daemon.root.join("client-config"))
        .arg("--subc")
        .arg(&daemon.connection)
        .args(["daemon", "announce-restart"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["intent"], "restart");
    assert!(reply["expires_at_ms"].as_u64().is_some());
    daemon.stop().await;
}
