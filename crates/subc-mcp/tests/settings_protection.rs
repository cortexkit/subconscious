#![cfg(target_os = "linux")]
//! The real gateway under a real service with settings protection on. The service
//! then hands out no launch nonce, only a registration channel.

use std::{fs, path::Path, process::Command, time::Duration};

use cortexkit_test_support::{ckdev_binary, ScratchDir};
use serde_json::{json, Value};
use subc_client_rs::{ConsumerOptions, SubcConsumer};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::{
    authenticate_client_with_role, connection_file::read_with_local_endpoint, read_frame,
    write_frame, LocalEndpoint,
};
use tokio::{
    net::UnixStream,
    time::{sleep, timeout},
};

const GATEWAY: &str = "subc-mcp";
const BUDGET: Duration = Duration::from_secs(30);

/// The service runs in a process of its own, because it reads its folders and
/// the scripted answers of the person from the environment.
#[test]
fn the_gateway_starts_and_connects_without_a_launch_nonce() {
    let rig = ScratchDir::new("mcp-protected");
    for folder in [
        "home",
        "data",
        "run",
        "logs",
        "config/cortexkit",
        "authority",
    ] {
        fs::create_dir_all(rig.join(folder)).unwrap();
    }
    let service = json!({"version":1,"port":0,"modules":{GATEWAY:{
        "program": ckdev_binary(env!("CARGO_BIN_EXE_ck-subc-mcp")),
        "args":["module"],
        "reserved":true,"registration_channel":true,
        "env":{"XDG_CONFIG_HOME":rig.join("config"),"XDG_DATA_HOME":rig.join("data"),"XDG_RUNTIME_DIR":rig.join("run")}
    }}});
    fs::write(rig.join("config/cortexkit/subc.jsonc"), service.to_string()).unwrap();
    fs::write(rig.join("operator"), "approve\n".repeat(3)).unwrap();
    let output = Command::new(ckdev_binary(std::env::current_exe().unwrap()))
        .args(["--exact", "isolated_service", "--ignored", "--nocapture"])
        .env("GATEWAY_FIXTURE", rig.path())
        .env("HOME", rig.join("home"))
        .env("XDG_CONFIG_HOME", rig.join("config"))
        .env("XDG_DATA_HOME", rig.join("data"))
        .env("XDG_RUNTIME_DIR", rig.join("run"))
        .env("SUBC_CONNECTION_FILE", rig.join("run/subc-connection.json"))
        .env("SUBC_TEST_CONFIG_GATE", "1")
        .env("SUBC_TEST_OPERATOR_SCRIPT", rig.join("operator"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run in the isolated test service process"]
async fn isolated_service() {
    let root = std::path::PathBuf::from(std::env::var_os("GATEWAY_FIXTURE").expect("isolated rig"));
    let connection = root.join("run/subc-connection.json");
    let bootstrap = subc_daemon::bootstrap::BootstrapConfig::from_env_for_daemon_binary()
        .unwrap()
        .with_local_listener_socket_dir(root.join("s"))
        .with_capture_logs_dir(root.join("logs"))
        .with_config_store_root(root.join("authority"))
        .unwrap();
    let service = tokio::spawn(subc_daemon::bootstrap::run_with_config(bootstrap));
    let client = timeout(BUDGET, async {
        loop {
            match SubcConsumer::connect(&connection, ConsumerOptions::default()).await {
                Ok(client) => break client,
                Err(_) => sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .unwrap();
    let result = timeout(BUDGET, check(&client, &connection)).await;
    if result.is_err() {
        eprintln!("modules: {:?}", client.supervisor_list().await);
        eprintln!(
            "gateway: {}",
            fs::read_to_string(root.join("logs/subc-mcp.stderr.log")).unwrap_or_default()
        );
    }
    let _ = client.supervisor_set_enabled(GATEWAY, false).await;
    client.close().await;
    service.abort();
    let _ = service.await;
    result.expect("the gateway never connected");
}

async fn check(client: &SubcConsumer, connection: &Path) {
    let first = connected(client, 0).await;
    let published = read_with_local_endpoint(connection).unwrap();
    let Some(LocalEndpoint::Unix { path }) = published.local_endpoint else {
        panic!("local socket required")
    };
    let mut desk = UnixStream::connect(path).await.unwrap();
    authenticate_client_with_role(&mut desk, &published.info, BUDGET, "desktop-app")
        .await
        .unwrap();
    // Edit before the first approval. This test service has no project
    // registry to review changed user settings against existing projects.
    let before = rpc(
        &mut desk,
        1,
        json!({"op":"config.show", "module_id": GATEWAY}),
    )
    .await;
    let generation = &before["base_generation"];
    assert!(generation.is_u64(), "{before}");
    let plan = rpc(
        &mut desk,
        2,
        json!({
            "op": "config.plan",
            "base_generations": { (GATEWAY): generation },
            "edits": [{
                "module_id": GATEWAY,
                "layer": "user",
                "path": "/harness/claude-code/replace_groups",
                "set": ["files"]
            }]
        }),
    )
    .await;
    let digest = &plan["view"]["digest"];
    assert!(digest.is_string(), "{plan}");
    assert!(
        plan["view"]
            .get("refusals")
            .is_none_or(|value| value == &json!([])),
        "{plan}"
    );
    let applied = rpc(&mut desk, 3, json!({"op":"config.apply", "digest":digest})).await;
    assert!(applied["generation"].is_u64(), "{applied}");

    let plan = rpc(&mut desk, 4, json!({"op":"config.stamp"})).await;
    let digest = plan["view"]["digest"].clone();
    assert!(digest.is_string(), "{plan}");
    let on = rpc(&mut desk, 5, json!({"op":"config.apply","digest":digest})).await;
    assert_eq!(on["generation"], 1, "{on}");
    // From here on the service starts it without a launch nonce.
    client.supervisor_restart(GATEWAY, None).await.unwrap();
    let second = connected(client, first).await;
    assert_ne!(first, second);
    // Nothing else tells the service then that the gateway's routes are its own.
    let health = client.supervisor_health_probe(GATEWAY).await.unwrap();
    let metrics = health.metrics.unwrap();
    assert_eq!(metrics["relay_proven"], true);
    assert_eq!(metrics["outside_apps"], json!([]));

    let settings = rpc(
        &mut desk,
        6,
        json!({"op":"config.show", "module_id": GATEWAY}),
    )
    .await;
    assert_eq!(
        settings.pointer("/effective/harness/claude-code/replace_groups"),
        Some(&json!(["files"])),
        "{settings}"
    );
}

/// Which start of the gateway runs, once it's a later one than `before` and has its
/// connection for tool calls.
async fn connected(client: &SubcConsumer, before: u64) -> u64 {
    loop {
        let modules = client.supervisor_list().await.unwrap().modules;
        let gateway = modules.iter().find(|row| row.module_id == GATEWAY).unwrap();
        if let Some(start) = gateway.spawn_generation.filter(|start| *start > before) {
            let health = client.supervisor_health_probe(GATEWAY).await;
            if health.is_ok_and(|health| {
                health
                    .metrics
                    .is_some_and(|metrics| metrics["relay_connected"] == true)
            }) {
                return start;
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
}

async fn rpc(desk: &mut UnixStream, corr: u64, request: Value) -> Value {
    let frame = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        request.to_string().into_bytes(),
    )
    .unwrap();
    write_frame(desk, &frame).await.unwrap();
    let reply = read_frame(desk).await.unwrap().unwrap();
    assert_eq!(reply.header.corr, corr);
    serde_json::from_slice(&reply.body).unwrap()
}
