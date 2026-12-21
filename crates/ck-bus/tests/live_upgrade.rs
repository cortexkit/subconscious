//! ck-bus and a participant carried through a real in-place daemon upgrade.
//!
//! The daemon, ck-bus and the participant are separate processes, and nats-server
//! outlives them all. While the new daemon is still taking the participant over, its
//! spawn snapshot lists ck-bus alone; the test holds it there until ck-bus has judged the
//! census against that snapshot.
//!
//! Run it with `cargo test --locked -p ck-bus --features test-support --test live_upgrade`.
//! `CK_SUBC_BIN` must name a `ck-subc-under-test` built with
//! `cargo build --locked -p subc-core --features test-support --bin ck-subc-under-test`:
//! only a test build can be told to pause and to approve the upgrade itself. Without it,
//! or without a nats-server, the test prints SKIP (`CK_BUS_TESTKIT_REQUIRE=1` makes that
//! a failure).
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_bus_testkit::{skip_or_fail, BusServer, DaemonOptions, Module, PrivateDaemon};
use serde_json::{json, Value};
use subc_client_rs::consumer::{CallOptions, ConsumerOptions, SubcConsumer};
use subc_control::{ClientControlRequest, ClientControlResponse};
use subc_protocol::{BindIdentity, Flags, Frame, FrameType, Priority, RouteTarget};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UnixListener},
    time::{sleep, timeout},
};

const LIMIT: Duration = Duration::from_secs(60);
const PARTICIPANT: &str = "participant";

/// One raw control request, for the replies `ClientControlResponse` does not model.
async fn raw_control(connection_file: &Path, request: &ClientControlRequest) -> Option<Value> {
    let info = subc_transport::read_for_client(connection_file).ok()?;
    let endpoint = &info.endpoints[0];
    let mut stream = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .ok()?;
    subc_transport::authenticate_client(&mut stream, &info, Duration::from_secs(5))
        .await
        .ok()?;
    let frame = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        1,
        serde_json::to_vec(request).unwrap(),
    )
    .unwrap();
    subc_transport::write_frame(&mut stream, &frame)
        .await
        .ok()?;
    stream.flush().await.ok()?;
    let frame = subc_transport::read_frame(&mut stream).await.ok()??;
    Some(json!({
        "ok": frame.header.ty == FrameType::Response,
        "body": serde_json::from_slice::<Value>(&frame.body).ok()?,
    }))
}

struct Rig {
    daemon: PrivateDaemon,
    bus: BusServer,
}

impl Rig {
    async fn until<T>(&self, what: &str, mut attempt: impl AsyncFnMut() -> Option<T>) -> T {
        timeout(LIMIT, async {
            loop {
                if let Some(found) = attempt().await {
                    return found;
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} never happened:\n{}", self.daemon.log_text()))
    }

    async fn describe(&self) -> Option<Value> {
        raw_control(
            &self.daemon.connection_file,
            &ClientControlRequest::ServerDescribe {},
        )
        .await
        .map(|reply| reply["body"]["counters"].clone())
    }

    /// `(module, generation, pid)` for every process the daemon lists as live.
    async fn live(&self) -> Vec<(String, u64, u32)> {
        let reply = self
            .daemon
            .control(ClientControlRequest::SupervisorSpawnSnapshot {})
            .await
            .unwrap();
        let ClientControlResponse::SupervisorSpawnSnapshot { snapshot } = reply else {
            panic!("unexpected reply: {reply:?}");
        };
        snapshot
            .live
            .into_iter()
            .map(|spawn| (spawn.module_id, spawn.spawn_generation, spawn.pid))
            .collect()
    }

    async fn ckbus_is_up(&self) -> Option<()> {
        let reply = self
            .daemon
            .control(ClientControlRequest::SupervisorHealthProbe {
                module_id: "ckbus".into(),
            })
            .await
            .ok()?;
        serde_json::to_value(reply).ok()?["status"]
            .as_str()
            .filter(|status| *status == "ok")
            .map(|_| ())
    }

    /// ck-bus's structured log lines naming `event`.
    fn ckbus_events(&self, event: &str) -> Vec<Value> {
        self.daemon
            .log_text()
            .lines()
            .filter_map(|line| line.find('{').map(|at| &line[at..]))
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|value| value["event"] == event)
            .collect()
    }

    fn high_water(&self) -> Vec<u8> {
        fs::read(
            self.daemon
                .data_home
                .join("cortexkit/ckbus/epoch_high_water.json"),
        )
        .unwrap()
    }

    /// The signer runs in this process and is not carried, so it registers again.
    fn restart_signer(&self) -> tokio::task::JoinHandle<()> {
        let signer = self.bus.trust.signer.clone();
        let connection_file = self.daemon.connection_file.clone();
        tokio::spawn(async move {
            loop {
                let _ =
                    subc_client_rs::serve_with(&connection_file, signer.manifest(), signer.clone())
                        .await;
                sleep(Duration::from_millis(200)).await;
            }
        })
    }
}

/// Has the participant call ck-bus and returns ck-bus's result, or why there is none.
async fn relay(connection_file: &Path, method: &str, params: Value) -> Result<Value, String> {
    let consumer = SubcConsumer::connect(connection_file, ConsumerOptions::default())
        .await
        .map_err(|error| error.to_string())?;
    let body = json!({
        "method": "participant.relay",
        "params": { "method": method, "params": params },
    });
    let reply = consumer
        .call(
            RouteTarget::ManagementSurface {
                module_id: PARTICIPANT.into(),
            },
            BindIdentity::new("ck-bus-live-upgrade", "test"),
            serde_json::to_vec(&body).unwrap(),
            CallOptions::default(),
        )
        .await
        .map_err(|error| error.to_string());
    consumer.close().await;
    let reply: Value = serde_json::from_slice(&reply?).unwrap();
    reply.get("ok").cloned().ok_or_else(|| reply.to_string())
}

#[test]
fn an_in_place_upgrade_keeps_ck_bus_and_the_credentials_it_issued() {
    // A Unix socket path must stay short, which a macOS temporary folder is not. The
    // daemon under test inherits these; its XDG folders are set on its own command.
    std::env::set_var("TMPDIR", "/tmp");
    std::env::set_var("SUBC_TEST_RESUME_PAUSE_MODULE", PARTICIPANT);
    // Production waits 10 s before each retry; there is nothing to learn from that here.
    std::env::set_var("CKBUS_SENTINEL_PERIOD_MS", "1000");
    std::env::set_var("CK_BUS_BIN", env!("CARGO_BIN_EXE_ck-bus"));
    let approvals = tempfile::NamedTempFile::new().unwrap();
    fs::write(approvals.path(), "approve\n".repeat(4)).unwrap();
    std::env::set_var("SUBC_TEST_OPERATOR_SCRIPT", approvals.path());
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(upgrade_keeps_ck_bus());
}

async fn upgrade_keeps_ck_bus() {
    let bus = match BusServer::start(Default::default()).await {
        Ok(bus) => bus,
        Err(error) => return skip_or_fail(error),
    };
    let options = DaemonOptions {
        modules: vec![Module::new(
            PARTICIPANT,
            env!("CARGO_BIN_EXE_live-participant"),
        )],
        ..Default::default()
    };
    let daemon = match PrivateDaemon::start(&bus, options).await {
        Ok(daemon) => daemon,
        Err(error) => return skip_or_fail(error),
    };
    let rig = Rig { daemon, bus };
    let connection_file = rig.daemon.connection_file.clone();
    rig.until("ck-bus readiness", async || rig.ckbus_is_up().await)
        .await;

    // The participant's credential, and a broker connection that uses it. ck-bus holds
    // the key, so the connection is signed for through the participant.
    let credential = rig
        .until("a credential", async || {
            relay(&connection_file, "ckbus.credential", json!({}))
                .await
                .ok()
        })
        .await;
    let public = credential["credential_public"].clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    let (signing_file, signing_public) = (connection_file.clone(), public.clone());
    let client = async_nats::ConnectOptions::with_jwt(
        credential["jwt"].as_str().unwrap().into(),
        move |nonce| {
            let (file, public) = (signing_file.clone(), signing_public.clone());
            let signing = tokio::spawn(async move {
                let params =
                    json!({"nonce_b64": STANDARD.encode(nonce), "credential_public": public});
                let answer = relay(&file, "ckbus.nonce_sign", params).await?;
                STANDARD
                    .decode(answer["signature_b64"].as_str().unwrap())
                    .map_err(|error| error.to_string())
            });
            async move {
                signing
                    .await
                    .map_err(async_nats::AuthError::new)?
                    .map_err(async_nats::AuthError::new)
            }
        },
    )
    .event_callback(move |event| {
        let seen = seen.clone();
        async move { seen.lock().unwrap().push(event.to_string()) }
    })
    .custom_inbox_prefix(credential["inbox_prefix"].as_str().unwrap())
    .connect(credential["server_url"].as_str().unwrap())
    .await
    .unwrap();
    let live = rig.live().await;
    assert_eq!(live.len(), 2, "{live:?}");
    let high_water = rig.high_water();
    let reconciled = rig.ckbus_events("ckbus.spawn.reconciled").len();

    // Upgrade to the same build. The new daemon stops before it takes the participant
    // over, already serving snapshots that do not list it.
    let gate = UnixListener::bind(rig.daemon.data_home.join("cortexkit/run/rp.sock")).unwrap();
    let before = rig.describe().await.unwrap();
    let request = ClientControlRequest::DaemonUpgradeInPlace {
        executable_sha256: before["daemon_identity"]["executable_sha256"]
            .as_str()
            .unwrap()
            .into(),
    };
    rig.until("an accepted upgrade", async || {
        // `upgrade_busy` while the daemon still has startup work to finish.
        raw_control(&connection_file, &request)
            .await
            .filter(|reply| reply["ok"] == true)
    })
    .await;
    let (mut held, _) = timeout(LIMIT, gate.accept())
        .await
        .unwrap_or_else(|_| panic!("the upgrade never paused:\n{}", rig.daemon.log_text()))
        .unwrap();
    assert_eq!(held.read_u8().await.unwrap(), 1);
    let signer = rig.restart_signer();
    rig.until(
        "a reconciliation against the partial snapshot",
        async || {
            rig.ckbus_events("ckbus.spawn.reconciled")
                .iter()
                .skip(reconciled)
                .find(|event| event["not_live"].to_string().contains("kept: "))
                .map(|_| ())
        },
    )
    .await;
    held.write_u8(1).await.unwrap();

    rig.until("the end of the upgrade", async || {
        rig.describe()
            .await
            .filter(|counters| counters["last_upgrade"]["outcome"] == "upgraded")
    })
    .await;
    assert_eq!(rig.live().await, live, "same processes, same generations");
    assert_eq!(rig.ckbus_events("ckbus.upgrade.resumed").len(), 1);

    // The held key is still the current one at the same epoch. Renewing needs the route
    // to ck-bus, ck-bus's spawn snapshot and its vault route on the new daemon.
    let renewed = rig
        .until("a renewal through the new daemon", async || {
            relay(
                &connection_file,
                "ckbus.credential_renew",
                json!({"credential_public": public}),
            )
            .await
            .ok()
        })
        .await;
    for field in ["credential_public", "spawn_generation", "credential_epoch"] {
        assert_eq!(renewed[field], credential[field], "{field}");
    }
    // ck-bus follows the new daemon's spawn stream and finds the census complete.
    rig.until("a complete reconciliation", async || {
        rig.ckbus_events("ckbus.spawn.reconciled")
            .last()
            .filter(|event| event["complete"] == true && event["live"] == 2)
            .map(|_| ())
    })
    .await;
    assert_eq!(rig.high_water(), high_water, "no epoch was issued");
    assert_eq!(
        client.connection_state(),
        async_nats::connection::State::Connected
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("disconnected")),
        "the broker connection must survive: {:?}",
        events.lock().unwrap()
    );
    rig.until("a healthy ck-bus", async || rig.ckbus_is_up().await)
        .await;
    signer.abort();
}
