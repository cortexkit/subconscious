#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    fs,
    future::Future,
    io::{Read, Seek, SeekFrom},
    panic::Location,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use subc_control::{
    CatalogState, ClientControlRequest, ClientControlResponse, ConsumerIdentity,
    ReloadPathAgreement, SupervisorEntry, SupervisorRescanResult,
};
use subc_daemon::{
    bootstrap::{run_with_config, run_with_daemon_config_path, BootstrapConfig},
    daemon_config, read_frame,
    supervise::CHILD_ADMISSION_TIMEOUT,
    write_frame, Frame, Registry, RestartPolicy, Supervisor,
};
use subc_protocol::{
    manifest::ModuleManifest, BindIdentity, ErrorBody, Flags, FrameType, ModuleHelloBody, Priority,
    RouteTarget, PROTOCOL_VERSION,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    task::JoinHandle,
    time::{sleep, timeout, Instant},
};

mod common;
use common::{ck_under_test_command, connect_authed_client};

const READ_TIMEOUT: Duration = Duration::from_secs(2);
const START_TIMEOUT: Duration = Duration::from_secs(10);
const STATE_TIMEOUT: Duration = Duration::from_secs(10);

struct RunningDaemon {
    connection_file_path: PathBuf,
    config_path: PathBuf,
    // Held for RAII lifetime: the guard's `Drop` removes the tree (or
    // preserves it on panic). Tests also place the binaries they run under
    // their `ckdev-` names in it.
    temp_dir: ScratchDir,
    task: JoinHandle<Result<(), subc_daemon::bootstrap::BootstrapError>>,
}

impl RunningDaemon {
    /// Like `start`, but deliberately WITHOUT the capture redirect, to exercise
    /// the shape every sibling repo's harness has: a daemon booted through
    /// `run_with_config` by a caller that never sets `capture_logs_dir`.
    async fn start_without_capture_redirect(name: &str, config_doc: Option<String>) -> Self {
        Self::start_inner(name, config_doc, false).await
    }

    async fn start(name: &str, config_doc: Option<String>) -> Self {
        Self::start_inner(name, config_doc, true).await
    }

    async fn start_inner(name: &str, config_doc: Option<String>, redirect: bool) -> Self {
        let temp_dir = unique_temp_dir(name);
        let connection_file_path = temp_dir.join("subc-conn.json");
        let config_path = temp_dir.join("config").join("cortexkit").join("subc.jsonc");
        if let Some(config_doc) = config_doc {
            fs::create_dir_all(config_path.parent().unwrap()).unwrap();
            fs::write(&config_path, config_doc).unwrap();
        }

        // Child stdout/stderr capture files land wherever this points. Without
        // the override the supervisor resolves the REAL run directory from the
        // environment and writes `<module_id>.stderr.log` into the operator's
        // live data home under fixture module ids.
        let config = BootstrapConfig::new(&connection_file_path, 0)
            .with_privacy_trampoline(common::ckdev_subc())
            .with_terminal_journal_path(temp_dir.join("run").join("terminals.jsonl"))
            .with_daemon_config_path(&config_path)
            .unwrap();
        let config = if redirect {
            config.with_capture_logs_dir(temp_dir.join("run").join("logs"))
        } else {
            config
        };
        let task = tokio::spawn(run_with_config(config));
        let mut client = wait_for_client(&connection_file_path, START_TIMEOUT).await;
        let _ =
            control_rpc_on_stream(&mut client, 1, ClientControlRequest::ServerDescribe {}).await;

        Self {
            connection_file_path,
            config_path,
            temp_dir,
            task,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_describe_reports_answering_pid_and_growing_uptime() {
    let daemon = RunningDaemon::start("describe-uptime", None).await;
    let mut client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let mut uptimes = Vec::new();
    for corr in [1, 2] {
        let reply =
            control_rpc_on_stream(&mut client, corr, ClientControlRequest::ServerDescribe {}).await;
        let ClientControlResponse::ServerDescribe { pid, uptime_ms, .. } = reply else {
            panic!("expected server.describe, got {reply:?}");
        };
        assert_eq!(pid, Some(std::process::id()));
        uptimes.push(uptime_ms.expect("a bootstrapped daemon reports uptime"));
        if corr == 1 {
            sleep(Duration::from_millis(40)).await;
        }
    }
    assert!(uptimes[1] > uptimes[0], "uptime did not grow: {uptimes:?}");
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        self.task.abort();
        if std::thread::panicking() {
            // The in-process daemon has no log sink. Preserve captured module
            // output in the test log before the runner discards the fixture.
            if let Ok(entries) = fs::read_dir(self.temp_dir.join("run").join("logs")) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.to_string_lossy().ends_with(".stderr.log") {
                        match captured_log_tail(&path) {
                            Ok(tail) => eprintln!(
                                "Captured module output {} (last up to 40 lines / 64 KiB):\n{tail}",
                                path.display()
                            ),
                            Err(error) => eprintln!("Cannot read {}: {error}", path.display()),
                        }
                    }
                }
            }
        }
        // The temp dir is owned by the `cortexkit_test_support::ScratchDir` guard, whose `Drop` removes
        // the tree (or preserves it on panic).
    }
}

fn captured_log_tail(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(64 * 1024);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(64 * 1024).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines().rev().take(40).collect::<Vec<_>>();
    lines.reverse();
    Ok(lines.join("\n"))
}

#[test]
fn module_capture_tail_is_bounded() {
    let dir = unique_temp_dir("daemon-module-log-tail");
    let path = dir.join("module.stderr.log");
    let text = (0..45)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    fs::write(&path, text).unwrap();
    let tail = captured_log_tail(&path).unwrap();
    assert_eq!(tail.lines().count(), 40);
    assert!(tail.starts_with("line 5\n"));
    assert!(tail.ends_with("\nline 44"));

    fs::write(&path, "x".repeat(128 * 1024)).unwrap();
    assert_eq!(captured_log_tail(&path).unwrap().len(), 64 * 1024);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_ck_log_is_present_in_the_spawned_child_and_unconfigured_is_absent() {
    let temp = unique_temp_dir("logging-env-spawn");
    let configured_env = temp.join("configured-env.txt");
    let absent_env = temp.join("absent-env.txt");
    let config_path = temp.join("subc.jsonc");
    let program = env!("CARGO_BIN_EXE_log-child-fixture");
    fs::write(
        &config_path,
        serde_json::to_string(&json!({
            "version": 1,
            "modules": {
                "configured-log": {
                    "program": program,
                    "env": { "LOG_CHILD_ENV_PATH": configured_env },
                    "log": { "level": "warn", "tags": { "perf": "debug", "gc.walk": "trace", "configured-log": "error" }, "max_age_days": 3, "alarm_segment_mb": 64 }
                },
                "absent-log": {
                    "program": program,
                    "env": { "LOG_CHILD_ENV_PATH": absent_env }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let config = daemon_config::load(&config_path).unwrap().unwrap();
    let supervisor = Supervisor::new(
        Arc::new(Registry::default()),
        RestartPolicy::new(0, Duration::from_millis(1)),
    )
    .with_privacy_trampoline(common::ckdev_subc());
    let modules = config
        .modules
        .iter()
        .map(|configured| supervisor.spawn(configured.module_spec()).unwrap())
        .collect::<Vec<_>>();

    let deadline = Instant::now() + Duration::from_secs(5);
    while (!configured_env.exists() || !absent_env.exists()) && Instant::now() < deadline {
        sleep(Duration::from_millis(10)).await;
    }
    // A dotless key is a component of THIS module (`perf` -> `configured-log.perf`);
    // a dotted key and the module's own id pass through verbatim. BTreeMap
    // order: "configured-log" < "gc.walk" < "perf".
    assert_eq!(
        fs::read_to_string(configured_env).unwrap(),
        "present:warn,configured-log=error,gc.walk=trace,configured-log.perf=debug\n\
         present:3\n\
         present:64"
    );
    // No log block: nothing is injected, not defaults -- absence must mean absence.
    assert_eq!(
        fs::read_to_string(absent_env).unwrap(),
        "absent\nabsent\nabsent"
    );
    drop(modules);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_spawns_supervises_registers_and_routes_stub_module() {
    let module_id = "daemon-aft";
    let daemon = RunningDaemon::start(
        "daemon-config-spawn",
        Some(config_doc([stub_module(module_id, true, [])])),
    )
    .await;

    let entry = wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| entry.state == "running" && entry.enabled && entry.live,
        STATE_TIMEOUT,
    )
    .await;
    assert_eq!(entry.module_id, module_id);
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;

    let mut client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let route_channel = open_route(&mut client, module_id, 100).await;
    write_frame(
        &mut client,
        &data_request(
            route_channel,
            101,
            br#"{ "name": "echo", "arguments": { "value": 1 } }"#,
        ),
    )
    .await
    .unwrap();
    client.flush().await.unwrap();

    let response = read_frame_timeout(&mut client).await;
    assert_eq!(response.header.ty, FrameType::Response);
    assert_eq!(response.header.channel, route_channel.channel);
    assert_eq!(response.header.corr, 101);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    let text = body["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("fake-aft tool echo called"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervisor_list_reports_effective_policy_from_running_config() {
    let module_id = "reported-running-policy";
    let mut configured = stub_module(module_id, true, []);
    let configured = configured.as_object_mut().unwrap();
    configured.insert("drain_timeout_ms".to_string(), json!(4_321));
    configured.insert(
        "restart".to_string(),
        json!({
            "backoff_ms": 257,
            "max_backoff_ms": 9_876
        }),
    );
    let daemon = RunningDaemon::start(
        "daemon-reported-running-policy",
        Some(config_doc([Value::Object(configured.clone())])),
    )
    .await;

    let entry = wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |_| true,
        STATE_TIMEOUT,
    )
    .await;
    assert_eq!(entry.drain_timeout_ms, Some(4_321));
    assert_eq!(entry.restart_backoff_ms, Some(257));
    assert_eq!(entry.restart_max_backoff_ms, Some(9_876));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_configured_module_is_listed_then_enable_spawns_and_registers() {
    let module_id = "disabled-aft";
    let daemon = RunningDaemon::start(
        "daemon-config-disabled",
        Some(config_doc([stub_module(module_id, false, [])])),
    )
    .await;

    let entry = wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| entry.state == "disabled" && !entry.enabled && !entry.live,
        STATE_TIMEOUT,
    )
    .await;
    assert_eq!(entry.module_id, module_id);
    let modules = catalog_modules(&daemon.connection_file_path, Some(module_id), 10).await;
    let [entry] = modules.as_slice() else {
        panic!("expected one installed module: {modules:?}")
    };
    assert_eq!(entry.state, Some(CatalogState::Disabled));
    assert!(!entry.ready);

    let mut client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    match control_rpc_on_stream(
        &mut client,
        11,
        ClientControlRequest::SupervisorSetEnabled {
            module_id: module_id.to_string(),
            enabled: true,
        },
    )
    .await
    {
        ClientControlResponse::SupervisorAck {
            module_id: actual,
            applied,
        } => {
            assert_eq!(actual, module_id);
            assert!(applied);
        }
        other => panic!("unexpected supervisor.set_enabled response: {other:?}"),
    }

    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| entry.state == "running" && entry.enabled && entry.live,
        STATE_TIMEOUT,
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrelated_rescan_restores_configured_enabled_after_runtime_start() {
    let module_id = "temporary-start";
    let daemon = RunningDaemon::start(
        "enabled-drift-rescan",
        Some(config_doc([
            stub_module(module_id, false, []),
            stub_module("other", false, []),
        ])),
    )
    .await;
    let mut client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let ack = control_rpc_on_stream(
        &mut client,
        1,
        ClientControlRequest::SupervisorSetEnabled {
            module_id: module_id.into(),
            enabled: true,
        },
    )
    .await;
    assert!(matches!(
        ack,
        ClientControlResponse::SupervisorAck { applied: true, .. }
    ));
    let entry = wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| entry.enabled && entry.live,
        STATE_TIMEOUT,
    )
    .await;
    assert_eq!(entry.configured_enabled, Some(false));

    fs::write(
        &daemon.config_path,
        config_doc([
            stub_module(module_id, false, []),
            stub_module("other", true, []),
        ]),
    )
    .unwrap();
    let rescan = control_rpc_on_stream(
        &mut client,
        2,
        ClientControlRequest::SupervisorRescan { preview: false },
    )
    .await;
    let ClientControlResponse::SupervisorRescan { result } = rescan else {
        panic!("unexpected rescan: {rescan:?}")
    };
    assert!(result.enabled_changes.contains(&module_id.to_string()));
    assert!(result.enabled_changes.contains(&"other".to_string()));
    let entry = wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| !entry.enabled && !entry.live,
        STATE_TIMEOUT,
    )
    .await;
    assert_eq!(entry.configured_enabled, Some(false));
    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        "other",
        |entry| entry.enabled && entry.live,
        STATE_TIMEOUT,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_list_and_status_mark_drift_both_ways_and_clear_when_matching() {
    let daemon = RunningDaemon::start(
        "enabled-drift-output",
        Some(config_doc([
            stub_module("configured-off", false, []),
            stub_module("configured-on", true, []),
        ])),
    )
    .await;
    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        "configured-on",
        |entry| entry.live,
        STATE_TIMEOUT,
    )
    .await;
    for drift in [false, true, false] {
        let mut client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
        for (module_id, configured) in [("configured-off", false), ("configured-on", true)] {
            let enabled = configured != drift;
            control_rpc_on_stream(
                &mut client,
                1,
                ClientControlRequest::SupervisorSetEnabled {
                    module_id: module_id.into(),
                    enabled,
                },
            )
            .await;
            let entry = wait_for_supervisor_entry(
                &daemon.connection_file_path,
                module_id,
                |entry| entry.enabled == enabled && entry.live == enabled,
                STATE_TIMEOUT,
            )
            .await;
            assert_eq!(entry.configured_enabled, Some(configured));
        }
        for (module_id, configured) in [("configured-off", false), ("configured-on", true)] {
            let enabled = configured != drift;
            for args in [
                vec!["module", "list"],
                vec!["module", "list", "--verbose"],
                vec!["module", "status", module_id],
            ] {
                let output = ck_under_test_command()
                    .arg("--subc")
                    .arg(&daemon.connection_file_path)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                let stdout = String::from_utf8(output.stdout).unwrap();
                if drift {
                    let expected = if enabled {
                        "running (config: disabled)"
                    } else {
                        "stopped (config: enabled)"
                    };
                    assert!(stdout.contains(expected), "{stdout}");
                } else {
                    assert!(!stdout.contains("(config:"), "{stdout}");
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_spawn_is_visible_and_good_modules_still_start() {
    let good_module_id = "good-aft";
    let bad_module_id = "missing-aft";
    let missing_program = unique_temp_dir("missing-program").join("definitely-not-a-module");
    let daemon = RunningDaemon::start(
        "daemon-config-failed-spawn",
        Some(config_doc([
            stub_module(good_module_id, true, []),
            module_doc(bad_module_id, &missing_program, true, BTreeMap::new()),
        ])),
    )
    .await;

    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        bad_module_id,
        |entry| entry.state == "failed" && entry.enabled && !entry.live,
        STATE_TIMEOUT,
    )
    .await;
    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        good_module_id,
        |entry| entry.state == "running" && entry.enabled && entry.live,
        STATE_TIMEOUT,
    )
    .await;

    let mut client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let route_channel = open_route(&mut client, good_module_id, 20).await;
    write_frame(&mut client, &data_request(route_channel, 21, b"ping"))
        .await
        .unwrap();
    client.flush().await.unwrap();
    let response = read_frame_timeout(&mut client).await;
    assert_eq!(response.header.ty, FrameType::Response);
    assert_eq!(response.header.channel, route_channel.channel);
    assert_eq!(response.header.corr, 21);
    assert_eq!(response.body, b"ping");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_adds_reserved_module_and_attests_its_launch_nonce() {
    let existing_id = "rescan-existing";
    let added_id = "rescan-added";
    let existing = stub_module(existing_id, true, []);
    let daemon =
        RunningDaemon::start("daemon-rescan-add", Some(config_doc([existing.clone()]))).await;
    wait_for_catalog_module(&daemon.connection_file_path, existing_id, STATE_TIMEOUT).await;

    let mut added = stub_module(added_id, true, []);
    added["reserved"] = json!(true);
    fs::write(&daemon.config_path, config_doc([existing, added])).unwrap();
    let result = supervisor_rescan(&daemon.connection_file_path, 300).await;
    assert_eq!(result.added, [added_id]);
    assert!(result.removed.is_empty());
    assert!(result.changed_pending_reload.is_empty());
    assert_eq!(result.unchanged, 1);

    wait_for_catalog_module(&daemon.connection_file_path, added_id, STATE_TIMEOUT).await;
    let mut added_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let added_route = open_route(&mut added_client, added_id, 301).await;
    let nonce = call_tool(&mut added_client, added_route, 302, "_test.launch_nonce").await;
    assert!(
        !nonce.is_empty(),
        "rescan-added module must receive a launch nonce"
    );

    let mut consumer_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let attested_route = open_route_with_consumer_identity(
        &mut consumer_client,
        existing_id,
        303,
        ConsumerIdentity {
            module_id: added_id.to_string(),
            launch_nonce: nonce,
        },
    )
    .await
    .expect("launch nonce from rescan-added module should attest its consumer identity");
    assert!(attested_route.channel > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_removes_module_and_leaves_other_open_route_undisturbed() {
    let kept_id = "rescan-kept";
    let removed_id = "rescan-removed";
    let kept = stub_module(kept_id, true, []);
    let removed = stub_module(removed_id, true, []);
    let daemon = RunningDaemon::start(
        "daemon-rescan-remove",
        Some(config_doc([kept.clone(), removed])),
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, kept_id, STATE_TIMEOUT).await;
    wait_for_catalog_module(&daemon.connection_file_path, removed_id, STATE_TIMEOUT).await;

    let mut kept_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let kept_route = open_route(&mut kept_client, kept_id, 400).await;
    let mut removed_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let removed_route = open_route(&mut removed_client, removed_id, 401).await;

    fs::write(&daemon.config_path, config_doc([kept])).unwrap();
    let result = supervisor_rescan(&daemon.connection_file_path, 402).await;
    assert_eq!(result.removed, [removed_id]);
    assert_eq!(result.unchanged, 1);
    wait_for_supervisor_absent(&daemon.connection_file_path, removed_id, STATE_TIMEOUT).await;
    wait_for_catalog_absent(&daemon.connection_file_path, removed_id, STATE_TIMEOUT).await;

    let closing = read_frame_timeout(&mut removed_client).await;
    assert_eq!(closing.header.ty, FrameType::Push);
    assert_eq!(closing.header.channel, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&closing.body).unwrap(),
        json!({"op": "route.closing", "module_id": removed_id, "channels": [removed_route.channel], "reason": "disable"})
    );
    let closed = read_frame_timeout(&mut removed_client).await;
    assert_eq!(closed.header.ty, FrameType::Push);
    assert_eq!(closed.header.channel, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&closed.body).unwrap(),
        json!({
            "op": "route.closed",
            "module_id": removed_id,
            "channels": [removed_route.channel],
            "reason": "disable",
            "drained": true,
            "abandoned": 0,
            "excluded_subscriptions": 0,
            "terminal": true,
        })
    );
    let goodbye = read_frame_timeout(&mut removed_client).await;
    assert_eq!(goodbye.header.ty, FrameType::Goodbye);
    assert_eq!(goodbye.header.channel, removed_route.channel);

    write_frame(
        &mut kept_client,
        &data_request(kept_route, 403, b"still-open"),
    )
    .await
    .unwrap();
    kept_client.flush().await.unwrap();
    let response = read_frame_timeout(&mut kept_client).await;
    assert_eq!(response.header.ty, FrameType::Response);
    assert_eq!(response.body, b"still-open");

    let mut unknown_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let error = open_route_with_identity(&mut unknown_client, removed_id, 404, None)
        .await
        .unwrap_err();
    assert_eq!(error.code, "module_removed");
    assert!(error.message.contains(removed_id));
    assert!(error.message.contains("ago"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_open_unknown_id_without_tombstone_stays_unknown_module() {
    let daemon = RunningDaemon::start("daemon-unknown-no-tombstone", Some(config_doc([]))).await;
    let mut client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let error = open_route_with_identity(&mut client, "never-configured", 405, None)
        .await
        .unwrap_err();
    assert_eq!(error.code, "unknown_module");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_readding_a_module_clears_its_route_open_removal_tombstone() {
    let module_id = "rescan-readd";
    let configured = stub_module(module_id, true, []);
    let daemon = RunningDaemon::start(
        "daemon-rescan-readd",
        Some(config_doc([configured.clone()])),
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;

    fs::write(&daemon.config_path, config_doc([])).unwrap();
    let removed = supervisor_rescan(&daemon.connection_file_path, 410).await;
    assert_eq!(removed.removed, [module_id]);
    wait_for_catalog_absent(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;
    let mut removed_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let tombstone = open_route_with_identity(&mut removed_client, module_id, 411, None)
        .await
        .unwrap_err();
    assert_eq!(tombstone.code, "module_removed");

    fs::write(&daemon.config_path, config_doc([configured])).unwrap();
    let added = supervisor_rescan(&daemon.connection_file_path, 412).await;
    assert_eq!(added.added, [module_id]);
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;
    let mut readded_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let route = open_route(&mut readded_client, module_id, 413).await;
    assert!(
        route.channel > 0,
        "re-added module must open a normal route"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_reserved_gate_refuses_hello_until_explicit_release_after_rescan_removal() {
    let module_id = "reserved-after-removal";
    let mut reserved = stub_module(module_id, false, []);
    reserved["reserved"] = json!(true);
    let daemon =
        RunningDaemon::start("daemon-reserved-release", Some(config_doc([reserved]))).await;
    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| entry.state == "disabled" && !entry.enabled,
        STATE_TIMEOUT,
    )
    .await;

    let mut configured_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let configured_error = control_rpc_result_on_stream(
        &mut configured_client,
        420,
        ClientControlRequest::SupervisorReleaseReserved {
            module_id: module_id.to_string(),
        },
    )
    .await
    .expect_err("release must refuse while the module remains configured");
    assert_eq!(configured_error.code, "reserved_module_configured");

    fs::write(&daemon.config_path, config_doc([])).unwrap();
    let removed = supervisor_rescan(&daemon.connection_file_path, 421).await;
    assert_eq!(removed.removed, [module_id]);
    wait_for_supervisor_absent(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;

    let mut forged_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let rejection =
        hello_error_on_stream(&mut forged_client, untrusted_hello_frame(module_id, 422)).await;
    assert_eq!(rejection.code, "reserved_module");
    assert_catalog_modules(&daemon.connection_file_path, Some(module_id), 423, 0).await;

    let mut release_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let released = control_rpc_on_stream(
        &mut release_client,
        424,
        ClientControlRequest::SupervisorReleaseReserved {
            module_id: module_id.to_string(),
        },
    )
    .await;
    assert!(matches!(
        released,
        ClientControlResponse::SupervisorAck { applied: true, .. }
    ));

    let mut released_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let accepted =
        hello_on_stream(&mut released_client, untrusted_hello_frame(module_id, 425)).await;
    assert_eq!(accepted.header.ty, FrameType::HelloAck);
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;
}

async fn assert_rescan_cli_reports_live_drain(launch_change: bool) {
    let mut a = stub_module("a", false, []);
    let mut b = stub_module("b", false, []);
    b["drain_timeout_ms"] = json!(11_000);
    let daemon = RunningDaemon::start(
        "daemon-rescan-live-drain",
        Some(config_doc([a.clone(), b.clone()])),
    )
    .await;
    if launch_change {
        let replacement = daemon.temp_dir.join("replacement-fake-aft-stub");
        common::copy_executable(Path::new(env!("CARGO_BIN_EXE_fake-aft-stub")), &replacement);
        a["program"] = json!(replacement);
    }
    b["drain_timeout_ms"] = json!(12_000);
    fs::write(&daemon.config_path, config_doc([a, b])).unwrap();

    let rescan_text = |preview| {
        let mut command = ck_under_test_command();
        common::kit::isolate_client_fully(&mut command, daemon.temp_dir.path());
        command
            .args(["module", "rescan", "--subc"])
            .arg(&daemon.connection_file_path);
        if preview {
            command.arg("--dry-run");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let preview = rescan_text(true);
    assert!(!preview.contains("no changes"), "{preview}");
    assert!(
        preview.contains("would change now: b (drain_timeout_ms)"),
        "{preview}"
    );
    assert_eq!(
        preview.contains("would change (pending reload): a"),
        launch_change,
        "{preview}"
    );

    let applied = rescan_text(false);
    assert!(
        applied
            .lines()
            .any(|line| line.contains("changed now") && line.contains("b (drain_timeout_ms)")),
        "{applied}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_cli_reports_live_drain_only_in_preview_and_apply() {
    assert_rescan_cli_reports_live_drain(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_cli_reports_live_drain_alongside_another_modules_launch_change() {
    assert_rescan_cli_reports_live_drain(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_changed_spec_is_pending_until_reload_uses_it() {
    let module_id = "rescan-changed";
    let original = stub_module(
        module_id,
        true,
        [("FAKE_AFT_TOOLCALL_RESULT", "before-rescan")],
    );
    let daemon = RunningDaemon::start("daemon-rescan-changed", Some(config_doc([original]))).await;
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;
    let mut old_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let old_route = open_route(&mut old_client, module_id, 501).await;
    let before_pid = call_tool(&mut old_client, old_route, 502, "_test.pid").await;

    let mut changed = stub_module(
        module_id,
        true,
        [("FAKE_AFT_TOOLCALL_RESULT", "after-reload")],
    );
    let replacement = daemon.temp_dir.join("replacement-fake-aft-stub");
    common::copy_executable(Path::new(env!("CARGO_BIN_EXE_fake-aft-stub")), &replacement);
    changed["program"] = json!(replacement.to_string_lossy());
    fs::write(&daemon.config_path, config_doc([changed])).unwrap();
    let preview = ck_under_test_command()
        .args(["module", "rescan", "--dry-run", "--subc"])
        .arg(&daemon.connection_file_path)
        .output()
        .unwrap();
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let preview_text = String::from_utf8(preview.stdout).unwrap();
    assert!(
        preview_text.contains("would change (pending reload)"),
        "{preview_text}"
    );
    assert!(!preview_text.contains("would restart"), "{preview_text}");
    let applied = ck_under_test_command()
        .args(["module", "rescan", "--subc"])
        .arg(&daemon.connection_file_path)
        .output()
        .unwrap();
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let applied_text = String::from_utf8(applied.stdout).unwrap();
    assert!(
        applied_text.contains("changed-pending-reload"),
        "{applied_text}"
    );
    assert!(applied_text.contains(module_id), "{applied_text}");
    assert!(
        applied_text.contains("ck module restart <id>"),
        "{applied_text}"
    );
    let pending = wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| {
            matches!(
                entry.pending_reload.as_ref().map(|verdict| &verdict.path),
                Some(ReloadPathAgreement::Mismatch { .. })
            )
        },
        STATE_TIMEOUT,
    )
    .await;
    let verdict = pending.pending_reload.unwrap();
    assert!(matches!(
        verdict.spec,
        Some(subc_control::LaunchSpecAgreement::Mismatch)
    ));
    assert!(
        matches!(verdict.path, ReloadPathAgreement::Mismatch { configured, .. } if configured == replacement)
    );
    let again = supervisor_rescan(&daemon.connection_file_path, 510).await;
    assert!(again.changed_pending_reload.is_empty());
    let still_pending = supervisor_modules(&daemon.connection_file_path, 511).await;
    assert!(matches!(
        still_pending
            .iter()
            .find(|entry| entry.module_id == module_id)
            .and_then(|entry| entry.pending_reload.as_ref())
            .map(|verdict| &verdict.path),
        Some(ReloadPathAgreement::Mismatch { .. })
    ));
    let list = ck_under_test_command()
        .args(["module", "list", "--subc"])
        .arg(&daemon.connection_file_path)
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert!(String::from_utf8(list.stdout)
        .unwrap()
        .contains("pending (path+spec)"));
    let status = ck_under_test_command()
        .args(["module", "status", module_id, "--subc"])
        .arg(&daemon.connection_file_path)
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_text = String::from_utf8(status.stdout).unwrap();
    assert!(
        status_text.contains("configured program: pending reload"),
        "{status_text}"
    );
    assert!(
        status_text.contains("launch spec: pending reload"),
        "{status_text}"
    );
    assert!(
        status_text.contains(&replacement.display().to_string()),
        "{status_text}"
    );
    assert_eq!(
        call_tool(&mut old_client, old_route, 504, "_test.pid").await,
        before_pid
    );
    assert_eq!(
        call_tool(&mut old_client, old_route, 505, "echo").await,
        "before-rescan"
    );

    let mut control = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let response = control_rpc_on_stream(
        &mut control,
        506,
        ClientControlRequest::SupervisorReload {
            module_id: module_id.to_string(),
        },
    )
    .await;
    assert!(matches!(
        response,
        ClientControlResponse::SupervisorAck { applied: true, .. }
    ));
    let reloaded = wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| {
            matches!(
                entry.pending_reload.as_ref().map(|verdict| &verdict.path),
                Some(ReloadPathAgreement::Match)
            )
        },
        STATE_TIMEOUT,
    )
    .await;
    assert!(matches!(
        reloaded.pending_reload.unwrap().spec,
        Some(subc_control::LaunchSpecAgreement::Match)
    ));

    let mut new_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let new_route = open_route(&mut new_client, module_id, 507).await;
    assert_ne!(
        call_tool(&mut new_client, new_route, 508, "_test.pid").await,
        before_pid
    );
    assert_eq!(
        call_tool(&mut new_client, new_route, 509, "echo").await,
        "after-reload"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_env_args_and_protocol_only_edits_stay_pending_until_restart() {
    for dimension in ["env", "args", "protocol"] {
        let module_id = "launch-only";
        let mut original = stub_module(module_id, true, [("FAKE_AFT_NEVER_CONNECT", "1")]);
        if dimension == "args" {
            original["protocol"] = json!("none");
        }
        let daemon =
            RunningDaemon::start("daemon-launch-spec", Some(config_doc([original.clone()]))).await;
        wait_for_supervisor_entry(
            &daemon.connection_file_path,
            module_id,
            |entry| {
                matches!(
                    entry.pending_reload.as_ref().and_then(|v| v.spec.as_ref()),
                    Some(subc_control::LaunchSpecAgreement::Match)
                )
            },
            STATE_TIMEOUT,
        )
        .await;

        let mut changed = original;
        match dimension {
            "env" => changed["env"]["FAKE_AFT_TOOLCALL_RESULT"] = json!("after-rescan"),
            "args" => changed["args"] = json!(["--new-configured-argument"]),
            "protocol" => changed["protocol"] = json!("none"),
            _ => unreachable!(),
        }
        fs::write(&daemon.config_path, config_doc([changed])).unwrap();
        let applied = supervisor_rescan(&daemon.connection_file_path, 960).await;
        assert_eq!(applied.changed_pending_reload, [module_id], "{dimension}");
        wait_for_supervisor_entry(
            &daemon.connection_file_path,
            module_id,
            |entry| {
                matches!(
                    entry.pending_reload.as_ref().and_then(|v| v.spec.as_ref()),
                    Some(subc_control::LaunchSpecAgreement::Mismatch)
                )
            },
            STATE_TIMEOUT,
        )
        .await;
        let mut control = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
        let result = control_rpc_on_stream(
            &mut control,
            961,
            ClientControlRequest::SupervisorRestart {
                module_id: module_id.into(),
                drain_timeout_ms: Some(0),
            },
        )
        .await;
        assert!(
            matches!(
                result,
                ClientControlResponse::SupervisorAck { applied: true, .. }
            ),
            "{dimension}"
        );
        wait_for_supervisor_entry(
            &daemon.connection_file_path,
            module_id,
            |entry| {
                matches!(
                    entry.pending_reload.as_ref().and_then(|v| v.spec.as_ref()),
                    Some(subc_control::LaunchSpecAgreement::Match)
                )
            },
            STATE_TIMEOUT,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_add_does_not_interrupt_existing_in_flight_request() {
    let existing_id = "rescan-in-flight";
    let added_id = "rescan-in-flight-added";
    let existing = stub_module(existing_id, true, [("FAKE_AFT_TOOLCALL_DELAY_MS", "250")]);
    let daemon = RunningDaemon::start(
        "daemon-rescan-in-flight",
        Some(config_doc([existing.clone()])),
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, existing_id, STATE_TIMEOUT).await;

    let mut existing_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let existing_route = open_route(&mut existing_client, existing_id, 600).await;
    write_frame(
        &mut existing_client,
        &data_request(
            existing_route,
            601,
            br#"{"name":"echo","arguments":{"value":"in-flight"}}"#,
        ),
    )
    .await
    .unwrap();
    existing_client.flush().await.unwrap();

    fs::write(
        &daemon.config_path,
        config_doc([existing, stub_module(added_id, true, [])]),
    )
    .unwrap();
    let result = supervisor_rescan(&daemon.connection_file_path, 602).await;
    assert_eq!(result.added, [added_id]);
    assert_eq!(result.unchanged, 1);

    let response = read_frame_timeout(&mut existing_client).await;
    assert_eq!(response.header.ty, FrameType::Response);
    assert_eq!(response.header.channel, existing_route.channel);
    assert_eq!(response.header.corr, 601);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    assert!(body["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("in-flight"));

    assert_eq!(
        call_tool(&mut existing_client, existing_route, 603, "echo").await,
        "fake-aft tool echo called with {}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_invalid_config_is_rejected_without_mutating_modules() {
    let module_id = "rescan-fail-loud";
    let original = stub_module(module_id, true, []);
    let daemon = RunningDaemon::start(
        "daemon-rescan-fail-loud",
        Some(config_doc([original.clone()])),
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;
    let mut module_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let module_route = open_route(&mut module_client, module_id, 700).await;
    let before_pid = call_tool(&mut module_client, module_route, 701, "_test.pid").await;

    fs::write(&daemon.config_path, "{ invalid jsonc").unwrap();
    let corrupt_error = supervisor_rescan_error(&daemon.connection_file_path, 702).await;
    assert_eq!(corrupt_error.code, "invalid_daemon_config");
    let after_corrupt = supervisor_modules(&daemon.connection_file_path, 703).await;
    assert_eq!(after_corrupt.len(), 1);
    assert_eq!(
        call_tool(&mut module_client, module_route, 704, "_test.pid").await,
        before_pid
    );

    let mut owner = original;
    owner["reserved"] = json!(true);
    owner["reserved_prefixes"] = json!(["owned:"]);
    let overlapping = stub_module("owned:child", true, []);
    fs::write(&daemon.config_path, config_doc([owner, overlapping])).unwrap();
    let overlap_error = supervisor_rescan_error(&daemon.connection_file_path, 705).await;
    assert_eq!(overlap_error.code, "invalid_daemon_config");
    let after_overlap = supervisor_modules(&daemon.connection_file_path, 706).await;
    assert_eq!(after_overlap.len(), 1);
    assert_eq!(after_overlap[0].module_id, module_id);
    assert_eq!(
        call_tool(&mut module_client, module_route, 707, "_test.pid").await,
        before_pid
    );
}

/// A corrupt config is refused loudly and was already covered. An ABSENT one
/// took the quieter path: `load` reports a missing file as Ok(None), which is
/// right at boot and wrong here, because rescan reads "not in the config" as
/// "remove it". An empty module list is therefore an instruction to retire the
/// entire running fleet, and any editor writing via write-new-then-rename opens
/// a window where that is what rescan sees.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_absent_config_is_refused_and_retires_nothing() {
    let module_id = "rescan-absent-config";
    let daemon = RunningDaemon::start(
        "daemon-rescan-absent",
        Some(config_doc([stub_module(module_id, true, [])])),
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;
    let mut module_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let module_route = open_route(&mut module_client, module_id, 760).await;
    let before_pid = call_tool(&mut module_client, module_route, 761, "_test.pid").await;

    fs::remove_file(&daemon.config_path).unwrap();
    let error = supervisor_rescan_error(&daemon.connection_file_path, 762).await;
    assert_eq!(error.code, "invalid_daemon_config");

    // The module is not merely still listed: it is the same process, still
    // serving on the route opened before the rescan.
    let after = supervisor_modules(&daemon.connection_file_path, 763).await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].module_id, module_id);
    assert_eq!(
        call_tool(&mut module_client, module_route, 764, "_test.pid").await,
        before_pid
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_preview_reports_the_removal_it_would_make_and_makes_none() {
    // The preview exists so an operator can see that a rescan is about to stop a
    // live process BEFORE it stops one. So the assertion that matters is not that
    // the diff is right -- it is that the process named in the diff is still
    // serving afterwards. Asserting only the returned lists would pass on an
    // implementation that reported correctly and retired anyway.
    let module_id = "rescan-preview";
    let daemon = RunningDaemon::start(
        "daemon-rescan-preview",
        Some(config_doc([stub_module(module_id, true, [])])),
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;
    let mut module_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let module_route = open_route(&mut module_client, module_id, 900).await;
    let before_pid = call_tool(&mut module_client, module_route, 901, "_test.pid").await;

    // Remove the module from the config, then preview.
    fs::write(&daemon.config_path, config_doc([])).unwrap();
    let preview = supervisor_rescan_with(&daemon.connection_file_path, 902, true).await;

    assert_eq!(preview.removed, vec![module_id.to_string()]);
    // Print the whole result on failure, so a failure names the module the
    // supervisor reported rather than only that the list was not empty.
    assert!(
        preview.added.is_empty(),
        "unexpected additions: {preview:?}"
    );
    assert!(
        preview.preview,
        "the result must carry the preview flag, or a reader meeting this output \
         later cannot tell a preview from an execution"
    );

    // The effect assertion: same process, same route, still answering.
    let after = supervisor_modules(&daemon.connection_file_path, 903).await;
    assert_eq!(after.len(), 1, "preview must not retire the module");
    assert_eq!(after[0].module_id, module_id);
    assert_eq!(
        call_tool(&mut module_client, module_route, 904, "_test.pid").await,
        before_pid,
        "the route opened before the preview must still be served by the same process"
    );

    // And the same call without preview DOES apply it, so the test cannot pass on
    // an implementation that simply never retires anything.
    let applied = supervisor_rescan_with(&daemon.connection_file_path, 905, false).await;
    assert_eq!(applied.removed, vec![module_id.to_string()]);
    assert!(!applied.preview);
    assert!(
        supervisor_modules(&daemon.connection_file_path, 906)
            .await
            .is_empty(),
        "a non-preview rescan must retire the module the preview only reported"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_reports_config_sections_it_cannot_apply() {
    // A section outside `modules` changes, rescan cannot apply it, and until now
    // the only evidence was a journal warning. Reported by an outside contributor
    // whose module crash-looped through four respawns because a new top-level
    // `storage` section was silently not applied: rescan said `added: <module>`,
    // which was true, and the module could not run.
    //
    // Asserted on BOTH the preview and the executed rescan, because the preview
    // is where a careful operator looks first and is exactly where a missing
    // warning costs the most.
    let module_id = "rescan-restart-required";
    let daemon = RunningDaemon::start(
        "daemon-rescan-restart-required",
        Some(config_doc([stub_module(module_id, true, [])])),
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;

    // With only the `modules` section touched, `restart_required` must stay
    // empty. Without this the test would pass on an implementation that reports a
    // restart requirement for EVERY rescan, including the ones where no such
    // section changed -- an alarm that is always on carries no information.
    let unchanged_sections = supervisor_rescan_with(&daemon.connection_file_path, 940, true).await;
    assert!(
        unchanged_sections.restart_required.is_empty(),
        "no non-modules section changed, so nothing should be reported: {:?}",
        unchanged_sections.restart_required
    );

    // Add a top-level storage section, leaving the modules section identical.
    let mut doc: Value =
        serde_json::from_str(&config_doc([stub_module(module_id, true, [])])).unwrap();
    doc["storage"] = json!({
        "backend": "sqlite",
        "data_home": daemon.config_path.parent().unwrap().join("store"),
    });
    fs::write(
        &daemon.config_path,
        serde_json::to_string_pretty(&doc).unwrap(),
    )
    .unwrap();

    let preview = supervisor_rescan_with(&daemon.connection_file_path, 941, true).await;
    assert_eq!(
        preview.restart_required,
        vec!["storage".to_string()],
        "the preview must name the section it cannot apply"
    );
    // The module section is genuinely unchanged, so the operator would otherwise
    // read a completely quiet result for a config edit that does not take effect.
    // Print the whole result on failure, so a failure names the module the
    // supervisor reported rather than only that the list was not empty.
    assert!(
        preview.added.is_empty(),
        "unexpected additions: {preview:?}"
    );
    assert!(
        preview.changed_pending_reload.is_empty(),
        "unexpected pending reloads: {preview:?}"
    );

    let applied = supervisor_rescan_with(&daemon.connection_file_path, 942, false).await;
    assert_eq!(
        applied.restart_required,
        vec!["storage".to_string()],
        "an executed rescan must report it too -- it is the run that leaves the \
         daemon serving stale config"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_preview_reports_an_enabled_flip_it_would_apply() {
    // Rescan calls set_enabled for an enabled-flip, so a preview that omits them
    // under-reports a mutation class it performs. The bucket arithmetic is what
    // exposes it: a module changing only its enabled flag is deliberately not
    // counted as unchanged, so before this field existed the buckets summed to one
    // less than the configured module count and nothing else in the output moved.
    //
    // Asserting the sum is what makes this fail if a FUTURE mutation class is added
    // without a bucket; naming the field alone would only cover this one.
    let module_id = "rescan-preview-enabled";
    let daemon = RunningDaemon::start(
        "daemon-rescan-preview-enabled",
        Some(config_doc([stub_module(module_id, true, [])])),
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;

    fs::write(
        &daemon.config_path,
        config_doc([stub_module(module_id, false, [])]),
    )
    .unwrap();
    let preview = supervisor_rescan_with(&daemon.connection_file_path, 940, true).await;

    assert_eq!(
        preview.enabled_changes,
        vec![module_id.to_string()],
        "an enabled flip must appear in the preview, or the operator is told a rescan \
         will change nothing while it is about to stop a live module"
    );
    // Print the whole result on failure, so a failure names the module the
    // supervisor reported rather than only that the list was not empty.
    assert!(
        preview.added.is_empty(),
        "unexpected additions: {preview:?}"
    );
    assert!(preview.removed.is_empty());
    assert!(
        preview.changed_pending_reload.is_empty(),
        "unexpected pending reloads: {preview:?}"
    );
    assert_eq!(
        preview.added.len()
            + preview.removed.len()
            + preview.changed_pending_reload.len()
            + preview.enabled_changes.len()
            + preview.unchanged as usize,
        1,
        "every configured module must land in exactly one bucket; a shortfall means the \
         preview performs a mutation class it does not report"
    );

    // The effect assertion: the preview reported the flip and must not have applied
    // it, so the module is still enabled and live.
    let after = supervisor_modules(&daemon.connection_file_path, 941).await;
    assert_eq!(after.len(), 1);
    assert!(
        after[0].enabled && after[0].live,
        "preview must not apply the enabled flip it reported"
    );

    // And the applying call reports the same bucket, so a reader cannot conclude the
    // field is preview-only decoration.
    let applied = supervisor_rescan_with(&daemon.connection_file_path, 942, false).await;
    assert_eq!(applied.enabled_changes, vec![module_id.to_string()]);
    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| entry.state == "disabled" && !entry.enabled && !entry.live,
        STATE_TIMEOUT,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_preview_matches_apply_for_config_and_runtime_enabled_drift() {
    for (name, configured_enabled, runtime_enabled, file_enabled) in [
        ("stopped-disabling", true, false, false),
        ("running-disabling", true, true, false),
        ("stopped-enabling", true, false, true),
        ("started-enabling", false, true, true),
    ] {
        let module_id = "enabled-drift";
        let daemon = RunningDaemon::start(
            name,
            Some(config_doc([
                stub_module(module_id, configured_enabled, []),
                stub_module("unchanged", false, []),
            ])),
        )
        .await;
        wait_for_supervisor_entry(
            &daemon.connection_file_path,
            module_id,
            |entry| entry.enabled == configured_enabled && entry.live == configured_enabled,
            STATE_TIMEOUT,
        )
        .await;
        let mut client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
        if runtime_enabled != configured_enabled {
            let ack = control_rpc_on_stream(
                &mut client,
                1,
                ClientControlRequest::SupervisorSetEnabled {
                    module_id: module_id.into(),
                    enabled: runtime_enabled,
                },
            )
            .await;
            assert!(matches!(
                ack,
                ClientControlResponse::SupervisorAck { applied: true, .. }
            ));
        }
        let before = wait_for_supervisor_entry(
            &daemon.connection_file_path,
            module_id,
            |entry| entry.enabled == runtime_enabled && entry.live == runtime_enabled,
            STATE_TIMEOUT,
        )
        .await;
        assert_eq!(before.configured_enabled, Some(configured_enabled));
        let retained_route = if runtime_enabled && file_enabled {
            let route = open_route(&mut client, module_id, 2).await;
            let pid = call_tool(&mut client, route, 3, "_test.pid").await;
            Some((route, pid))
        } else {
            None
        };

        fs::write(
            &daemon.config_path,
            config_doc([
                stub_module(module_id, file_enabled, []),
                stub_module("unchanged", false, []),
            ]),
        )
        .unwrap();
        let preview = supervisor_rescan_with(&daemon.connection_file_path, 4, true).await;
        assert_eq!(preview.enabled_changes, [module_id], "{name}: {preview:?}");
        assert_eq!(preview.unchanged, 1, "{name}: {preview:?}");
        assert!(preview.added.is_empty());
        assert!(preview.removed.is_empty());
        assert!(preview.changed_pending_reload.is_empty());
        let after_preview = wait_for_supervisor_entry(
            &daemon.connection_file_path,
            module_id,
            |entry| entry.enabled == runtime_enabled && entry.live == runtime_enabled,
            STATE_TIMEOUT,
        )
        .await;
        assert_eq!(after_preview.configured_enabled, Some(configured_enabled));

        let applied = supervisor_rescan_with(&daemon.connection_file_path, 5, false).await;
        assert_eq!(applied.enabled_changes, preview.enabled_changes, "{name}");
        assert_eq!(applied.unchanged, preview.unchanged, "{name}");
        let after = wait_for_supervisor_entry(
            &daemon.connection_file_path,
            module_id,
            |entry| entry.enabled == file_enabled && entry.live == file_enabled,
            STATE_TIMEOUT,
        )
        .await;
        assert_eq!(after.configured_enabled, Some(file_enabled), "{name}");
        if let Some((route, pid)) = retained_route {
            assert_eq!(call_tool(&mut client, route, 6, "_test.pid").await, pid);
        }
        let second_preview = supervisor_rescan_with(&daemon.connection_file_path, 7, true).await;
        assert!(second_preview.enabled_changes.is_empty(), "{name}");
        assert_eq!(second_preview.unchanged, 2, "{name}: {second_preview:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_applies_enabled_flips_without_daemon_restart() {
    let module_id = "rescan-enabled";
    let daemon = RunningDaemon::start(
        "daemon-rescan-enabled",
        Some(config_doc([stub_module(module_id, true, [])])),
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;
    let mut before_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let before_route = open_route(&mut before_client, module_id, 800).await;
    let before_pid = call_tool(&mut before_client, before_route, 801, "_test.pid").await;

    fs::write(
        &daemon.config_path,
        config_doc([stub_module(module_id, false, [])]),
    )
    .unwrap();
    supervisor_rescan(&daemon.connection_file_path, 802).await;
    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| entry.state == "disabled" && !entry.enabled && !entry.live,
        STATE_TIMEOUT,
    )
    .await;
    let disabled = wait_for_catalog_state(
        &daemon.connection_file_path,
        module_id,
        CatalogState::Disabled,
        STATE_TIMEOUT,
    )
    .await;
    assert!(!disabled.ready);

    fs::write(
        &daemon.config_path,
        config_doc([stub_module(module_id, true, [])]),
    )
    .unwrap();
    supervisor_rescan(&daemon.connection_file_path, 803).await;
    wait_for_catalog_module(&daemon.connection_file_path, module_id, STATE_TIMEOUT).await;
    let mut enabled_client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let enabled_route = open_route(&mut enabled_client, module_id, 804).await;
    assert_ne!(
        call_tool(&mut enabled_client, enabled_route, 805, "_test.pid").await,
        before_pid
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_rescans_queue_and_reconcile_once() {
    let existing_id = "rescan-concurrent-existing";
    let added_id = "rescan-concurrent-added";
    let existing = stub_module(existing_id, true, []);
    let daemon = RunningDaemon::start(
        "daemon-rescan-concurrent",
        Some(config_doc([existing.clone()])),
    )
    .await;
    wait_for_catalog_module(&daemon.connection_file_path, existing_id, STATE_TIMEOUT).await;
    fs::write(
        &daemon.config_path,
        config_doc([existing, stub_module(added_id, true, [])]),
    )
    .unwrap();

    let (first, second) = tokio::join!(
        supervisor_rescan(&daemon.connection_file_path, 900),
        supervisor_rescan(&daemon.connection_file_path, 901),
    );
    let reports = [first, second];
    assert_eq!(
        reports
            .iter()
            .filter(|report| report.added == [added_id])
            .count(),
        1
    );
    assert_eq!(
        reports
            .iter()
            .filter(|report| report.added.is_empty() && report.unchanged == 2)
            .count(),
        1
    );
    wait_for_catalog_module(&daemon.connection_file_path, added_id, STATE_TIMEOUT).await;
    let modules = supervisor_modules(&daemon.connection_file_path, 902).await;
    assert_eq!(modules.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ck_module_rescan_pending_policy_edits_are_visible_in_status_and_json() {
    let module_id = "pending-policy";
    let original = stub_module(module_id, false, []);
    let daemon = RunningDaemon::start(
        "daemon-pending-policy",
        Some(config_doc([original.clone()])),
    )
    .await;
    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| !entry.enabled,
        STATE_TIMEOUT,
    )
    .await;
    let mut next = original;
    next["register_timeout_s"] = json!(1800);
    next["registration_channel"] = json!(true);
    fs::write(&daemon.config_path, config_doc([next])).unwrap();
    for json_output in [false, true] {
        let mut command = ck_under_test_command();
        command
            .args(["module", "rescan", "--subc"])
            .arg(&daemon.connection_file_path);
        if json_output {
            command.arg("--json");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        if json_output {
            let result: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(result["unchanged"], 0);
            assert_eq!(result["changed_pending"][0]["module_id"], module_id);
            assert_eq!(
                result["changed_pending"][0]["fields"],
                json!([{"field":"register_timeout_s","applies":"next_supervision"}])
            );
        } else {
            assert!(stdout.contains("changed, pending"), "{stdout}");
            assert!(
                stdout.contains("register timeout pending: applies when supervision next starts"),
                "{stdout}"
            );
        }
    }
    for json_output in [false, true] {
        let mut command = ck_under_test_command();
        command
            .args(["module", "status", module_id, "--subc"])
            .arg(&daemon.connection_file_path);
        if json_output {
            command.arg("--json");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        if json_output {
            let status: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(status["module"]["pending"][0]["value"], 1800);
        } else {
            assert!(
                stdout.contains(
                    "register timeout 1800 s pending: applies when supervision next starts"
                ),
                "{stdout}"
            );
            assert!(!stdout.contains("registration channel"), "{stdout}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ck_module_rescan_prints_reconcile_table() {
    let existing_id = "ck-rescan-existing";
    let added_id = "ck-rescan-added";
    let existing = stub_module(existing_id, true, []);
    let daemon =
        RunningDaemon::start("daemon-ck-rescan", Some(config_doc([existing.clone()]))).await;
    wait_for_catalog_module(&daemon.connection_file_path, existing_id, STATE_TIMEOUT).await;
    fs::write(
        &daemon.config_path,
        config_doc([existing, stub_module(added_id, true, [])]),
    )
    .unwrap();

    let output = ck_under_test_command()
        .args(["module", "rescan", "--subc"])
        .arg(&daemon.connection_file_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "ck stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("change"));
    assert!(stdout.contains("changed-pending-reload"));
    assert!(stdout.contains(added_id));
    assert!(stdout.contains("unchanged"));
    wait_for_catalog_module(&daemon.connection_file_path, added_id, STATE_TIMEOUT).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn required_capability_absence_surfaces_in_health_and_server_describe() {
    let consumer = stub_module(
        "capability-consumer",
        true,
        [
            (
                "FAKE_AFT_CAPABILITIES",
                r#"{"requires":[{"capability":"credentials-provider/v1","need":"required"}]}"#,
            ),
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
        ],
    );
    let disabled_provider = stub_module(
        "capability-provider",
        false,
        [(
            "FAKE_AFT_CAPABILITIES",
            r#"{"provides":["credentials-provider/v1"]}"#,
        )],
    );
    let daemon = RunningDaemon::start(
        "capability-surface",
        Some(config_doc([consumer, disabled_provider])),
    )
    .await;
    wait_for_catalog_module(
        &daemon.connection_file_path,
        "capability-consumer",
        STATE_TIMEOUT,
    )
    .await;

    let mut client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    let describe =
        control_rpc_on_stream(&mut client, 950, ClientControlRequest::ServerDescribe {}).await;
    let ClientControlResponse::ServerDescribe {
        capability_requirements,
        ..
    } = describe
    else {
        panic!("server.describe response expected");
    };
    assert!(capability_requirements.iter().any(|status| {
        status.consumer == "capability-consumer"
            && status.capability == "credentials-provider/v1"
            && status.verdict == "never_provided"
            && status.detail.contains("credentials-provider/v1")
    }));

    let health = supervisor_health_entries(&daemon.connection_file_path, 951).await;
    let consumer_health = health
        .iter()
        .find(|entry| entry.module_id == "capability-consumer")
        .expect("consumer health row");
    assert!(
        consumer_health
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("requires:credentials-provider/v1 unprovided"),
        "capability absence must render in ck health/module status detail"
    );

    // The daemon's capability note is operator detail, which ck shows only
    // under --verbose; by default a person sees the plain status line.
    for args in [
        vec![
            "--verbose",
            "health",
            "--subc",
            daemon.connection_file_path.to_str().unwrap(),
        ],
        vec![
            "--verbose",
            "health",
            "capability-consumer",
            "--subc",
            daemon.connection_file_path.to_str().unwrap(),
        ],
        vec![
            "--verbose",
            "module",
            "status",
            "capability-consumer",
            "--subc",
            daemon.connection_file_path.to_str().unwrap(),
        ],
    ] {
        let output = ck_under_test_command()
            .args(args)
            .output()
            .expect("ck launches");
        assert!(
            output.status.success(),
            "ck stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("requires:credentials-provider/v1 unprovided"),
            "ck must render the daemon-owned capability detail"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescan_preview_reports_removal_that_strands_a_capability_consumer() {
    let consumer = stub_module(
        "preview-consumer",
        true,
        [(
            "FAKE_AFT_CAPABILITIES",
            r#"{"requires":[{"capability":"credentials-provider/v1","need":"required"}]}"#,
        )],
    );
    let provider = stub_module(
        "preview-provider",
        true,
        [(
            "FAKE_AFT_CAPABILITIES",
            r#"{"provides":["credentials-provider/v1"]}"#,
        )],
    );
    let daemon = RunningDaemon::start(
        "capability-preview",
        Some(config_doc([consumer.clone(), provider])),
    )
    .await;
    wait_for_catalog_module(
        &daemon.connection_file_path,
        "preview-consumer",
        STATE_TIMEOUT,
    )
    .await;
    wait_for_catalog_module(
        &daemon.connection_file_path,
        "preview-provider",
        STATE_TIMEOUT,
    )
    .await;

    fs::write(&daemon.config_path, config_doc([consumer])).unwrap();
    let preview = supervisor_rescan_with(&daemon.connection_file_path, 952, true).await;
    assert_eq!(
        preview.capability_warnings,
        vec![
            "removing preview-provider leaves preview-consumer requires:credentials-provider/v1 unprovided"
                .to_string()
        ]
    );
    assert!(
        catalog_modules(&daemon.connection_file_path, Some("preview-provider"), 953)
            .await
            .len()
            == 1,
        "preview must not remove the provider it warns about"
    );
    let output = ck_under_test_command()
        .args(["module", "rescan", "--dry-run", "--subc"])
        .arg(&daemon.connection_file_path)
        .output()
        .expect("ck launches");
    assert!(
        output.status.success(),
        "ck stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("removing preview-provider leaves preview-consumer requires:credentials-provider/v1 unprovided")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absent_config_starts_bare_daemon_with_no_supervised_modules() {
    let daemon = RunningDaemon::start("daemon-config-absent", None).await;
    assert!(!daemon.config_path.exists());
    let modules = supervisor_modules(&daemon.connection_file_path, 30).await;
    assert!(modules.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn present_invalid_config_fails_loud_before_daemon_starts() {
    let temp_dir = unique_temp_dir("daemon-config-invalid");
    let connection_file_path = temp_dir.join("subc-conn.json");
    let config_path = temp_dir.join("subc.jsonc");
    fs::write(
        &config_path,
        r#"{ "version": 1, "modules": { "aft": "wrong" } }"#,
    )
    .unwrap();

    let err = run_with_daemon_config_path(
        BootstrapConfig::new(&connection_file_path, 0)
            .with_privacy_trampoline(common::ckdev_subc())
            .with_terminal_journal_path(temp_dir.join("run").join("terminals.jsonl")),
        &config_path,
    )
    .await
    .unwrap_err();
    let message = err.to_string();
    assert!(message.contains(&config_path.display().to_string()));
    assert!(message.contains("invalid service config"));
    assert!(!connection_file_path.exists());
}

/// The supervisor writes each child's stdout/stderr into
/// `<capture dir>/<module_id>.stderr.log`. That directory is derived from the
/// ENVIRONMENT unless a caller overrides it, so an in-process test daemon that
/// does not override it writes its fixture module ids into the operator's live
/// `~/.local/share/cortexkit/run/logs/` — which is where five fixture files
/// (good-aft, disabled-aft, capability-consumer, ck-rescan-added,
/// daemon-aft) were found on this host on 2026-09-16.
///
/// This asserts the capture file appears under the FIXTURE tree. Drop the
/// `with_capture_logs_dir` call in `RunningDaemon::start` and it reds: the file
/// is written to the real run directory instead, and nothing here finds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_stderr_capture_is_written_inside_the_fixture_tree() {
    let module_id = "capture-redirect-aft";
    let daemon = RunningDaemon::start(
        "daemon-config-capture-redirect",
        Some(config_doc([stub_module(module_id, true, [])])),
    )
    .await;

    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| entry.live,
        STATE_TIMEOUT,
    )
    .await;

    let expected = daemon
        .connection_file_path
        .parent()
        .unwrap()
        .join("run")
        .join("logs")
        .join(format!("{module_id}.stderr.log"));

    let deadline = Instant::now() + STATE_TIMEOUT;
    while !expected.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        expected.exists(),
        "child capture file not found under the fixture tree at {}; \
         if this reds, the capture directory fell back to the real run dir",
        expected.display()
    );
}

fn config_doc<const N: usize>(modules: [Value; N]) -> String {
    let mut module_map = serde_json::Map::new();
    for module in modules {
        let module_id = module["module_id"].as_str().unwrap().to_string();
        let mut module = module.as_object().unwrap().clone();
        module.remove("module_id");
        module_map.insert(module_id, Value::Object(module));
    }
    serde_json::to_string_pretty(&json!({
        "version": 1,
        "modules": module_map,
    }))
    .unwrap()
}

fn stub_module<const N: usize>(
    module_id: &str,
    enabled: bool,
    extra_env: [(&str, &str); N],
) -> Value {
    let mut env = BTreeMap::from([("FAKE_AFT_MODULE_ID".to_string(), module_id.to_string())]);
    for (key, value) in extra_env {
        env.insert(key.to_string(), value.to_string());
    }
    module_doc(
        module_id,
        Path::new(env!("CARGO_BIN_EXE_fake-aft-stub")),
        enabled,
        env,
    )
}

fn module_doc(
    module_id: &str,
    program: &Path,
    enabled: bool,
    env: BTreeMap<String, String>,
) -> Value {
    json!({
        "module_id": module_id,
        "program": program.to_string_lossy(),
        "args": [],
        "env": env,
        "enabled": enabled,
    })
}

#[track_caller]
fn wait_for_client(path: &Path, wait: Duration) -> impl Future<Output = TcpStream> + '_ {
    let caller = Location::caller();
    async move {
        let deadline = Instant::now() + wait;
        loop {
            match connect_authed_client(path).await {
                Ok(client) => return client,
                Err(err) if Instant::now() < deadline => {
                    let _ = err;
                    sleep(Duration::from_millis(20)).await;
                }
                Err(err) => panic!(
                    "daemon did not accept authenticated client within {wait:?} at {caller}: {err}"
                ),
            }
        }
    }
}

#[track_caller]
fn wait_for_supervisor_entry<'a>(
    path: &'a Path,
    module_id: &'a str,
    predicate: impl Fn(&SupervisorEntry) -> bool + 'a,
    wait: Duration,
) -> impl Future<Output = SupervisorEntry> + 'a {
    let caller = Location::caller();
    async move {
        let deadline = Instant::now() + wait;
        let mut corr = 1_000;
        loop {
            let modules = supervisor_modules(path, corr).await;
            if let Some(entry) = modules
                .into_iter()
                .find(|entry| entry.module_id == module_id && predicate(entry))
            {
                return entry;
            }
            if Instant::now() >= deadline {
                let modules = supervisor_modules(path, corr + 10_000).await;
                panic!("module {module_id} did not reach expected supervisor state within {wait:?} at {caller}; modules: {modules:?}");
            }
            corr += 1;
            sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn supervisor_modules(path: &Path, corr: u64) -> Vec<SupervisorEntry> {
    let mut client = wait_for_client(path, START_TIMEOUT).await;
    match control_rpc_on_stream(&mut client, corr, ClientControlRequest::SupervisorList {}).await {
        ClientControlResponse::SupervisorList { modules, .. } => modules,
        other => panic!("unexpected supervisor.list response: {other:?}"),
    }
}

#[track_caller]
fn wait_for_catalog_module<'a>(
    path: &'a Path,
    module_id: &'a str,
    wait: Duration,
) -> impl Future<Output = ()> + 'a {
    let running = wait_for_catalog_state(path, module_id, CatalogState::Running, wait);
    async {
        let _ = running.await;
    }
}

#[track_caller]
fn wait_for_catalog_state<'a>(
    path: &'a Path,
    module_id: &'a str,
    state: CatalogState,
    wait: Duration,
) -> impl Future<Output = subc_control::CatalogEntry> + 'a {
    let caller = Location::caller();
    async move {
        let deadline = Instant::now() + wait;
        let mut corr = 2_000;
        loop {
            let modules = catalog_modules(path, Some(module_id), corr).await;
            if matches!(modules.as_slice(), [entry] if entry.state.as_ref() == Some(&state)) {
                return modules.into_iter().next().unwrap();
            }
            if Instant::now() >= deadline {
                panic!(
                    "module {module_id} did not reach catalog state {state:?} within {wait:?} at {caller}; modules: {modules:?}"
                );
            }
            corr += 1;
            sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Assert the catalog holds `expected` modules matching `module_id`.
///
/// WHAT THIS DOES NOT PROVE: that the daemon's `SUBC_MODULE_ID` injection
/// reached the module. The stub reads its id from its OWN variable
/// (`FAKE_AFT_MODULE_ID`), so these assertions establish that the stub honours
/// its own config and are silent on daemon injection.
///
/// NOR IS THAT PROVEN ELSEWHERE, and this comment first claimed it was. The
/// spawn-attestation tests in `control.rs` assert the daemon REFUSES a bad
/// consumer identity and STAMPS `Reserved` for a good one -- they seed the
/// nonce directly via `set_spawn_nonce` and never spawn a process, so they
/// prove the guard's logic and are equally silent on whether a spawned child
/// receives the variable. The two suites fail in the same direction, which is
/// why reading either one leaves the impression the other covers it.
///
/// What is actually established: the daemon SETS the variable at the spawn site
/// (`supervise.rs`, `command.env(SUBC_MODULE_ID_ENV, ..)`), and the real client
/// library CONSUMES it (`subc-client-rs::serve` overrides `manifest.module_id`).
/// Both are single-line source facts; neither is under test end to end.
/// Proving it needs a supervised module spawned WITHOUT the variable, asserted
/// to register under its compiled fallback -- a configuration production never
/// uses, which is why it does not exist yet. Recorded as a gap rather than left
/// to be inferred as coverage.
///
/// The pointer is here because this is where a reader forms the wrong
/// conclusion: someone auditing "is id delivery tested" finds module-id
/// assertions in the catalog tests and answers yes for the wrong reason.
/// Coverage that lives somewhere other than where a reader looks for it will
/// eventually be re-asserted wrongly (CKE2E's clause, from the same exchange
/// that produced the vacuity note on `DEFAULT_MODULE_ID`).
async fn assert_catalog_modules(path: &Path, module_id: Option<&str>, corr: u64, expected: usize) {
    let modules = catalog_modules(path, module_id, corr).await;
    assert_eq!(modules.len(), expected, "catalog modules: {modules:?}");
}

async fn catalog_modules(
    path: &Path,
    module_id: Option<&str>,
    corr: u64,
) -> Vec<subc_control::CatalogEntry> {
    let mut client = wait_for_client(path, START_TIMEOUT).await;
    match control_rpc_on_stream(
        &mut client,
        corr,
        ClientControlRequest::CatalogList {
            module_id: module_id.map(ToOwned::to_owned),
        },
    )
    .await
    {
        ClientControlResponse::CatalogList { modules, .. } => modules,
        other => panic!("unexpected catalog.list response: {other:?}"),
    }
}

async fn supervisor_health_entries(
    path: &Path,
    corr: u64,
) -> Vec<subc_control::SupervisorHealthEntry> {
    let mut client = wait_for_client(path, START_TIMEOUT).await;
    match control_rpc_on_stream(&mut client, corr, ClientControlRequest::SupervisorHealth {}).await
    {
        ClientControlResponse::SupervisorHealth { modules, .. } => modules,
        other => panic!("unexpected supervisor.health response: {other:?}"),
    }
}

async fn supervisor_rescan(path: &Path, corr: u64) -> SupervisorRescanResult {
    supervisor_rescan_with(path, corr, false).await
}

async fn supervisor_rescan_with(path: &Path, corr: u64, preview: bool) -> SupervisorRescanResult {
    let mut client = wait_for_client(path, START_TIMEOUT).await;
    match control_rpc_on_stream(
        &mut client,
        corr,
        ClientControlRequest::SupervisorRescan { preview },
    )
    .await
    {
        ClientControlResponse::SupervisorRescan { result } => result,
        other => panic!("unexpected supervisor.rescan response: {other:?}"),
    }
}

async fn supervisor_rescan_error(path: &Path, corr: u64) -> ErrorBody {
    let mut client = wait_for_client(path, START_TIMEOUT).await;
    control_rpc_result_on_stream(
        &mut client,
        corr,
        ClientControlRequest::SupervisorRescan { preview: false },
    )
    .await
    .expect_err("supervisor.rescan should return a typed error")
}

#[track_caller]
fn wait_for_supervisor_absent<'a>(
    path: &'a Path,
    module_id: &'a str,
    wait: Duration,
) -> impl Future<Output = ()> + 'a {
    let caller = Location::caller();
    async move {
        let deadline = Instant::now() + wait;
        let mut corr = 3_000;
        loop {
            if supervisor_modules(path, corr)
                .await
                .iter()
                .all(|entry| entry.module_id != module_id)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "module {module_id} remained in supervisor.list after {wait:?} at {caller}"
            );
            corr += 1;
            sleep(Duration::from_millis(20)).await;
        }
    }
}

#[track_caller]
fn wait_for_catalog_absent<'a>(
    path: &'a Path,
    module_id: &'a str,
    wait: Duration,
) -> impl Future<Output = ()> + 'a {
    let caller = Location::caller();
    async move {
        let deadline = Instant::now() + wait;
        let mut corr = 4_000;
        loop {
            if catalog_modules(path, Some(module_id), corr)
                .await
                .is_empty()
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "module {module_id} remained in catalog after {wait:?} at {caller}"
            );
            corr += 1;
            sleep(Duration::from_millis(20)).await;
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RouteHandle {
    channel: u16,
    epoch: u32,
}

async fn open_route<S>(stream: &mut S, module_id: &str, corr: u64) -> RouteHandle
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    open_route_with_identity(stream, module_id, corr, None)
        .await
        .unwrap_or_else(|error| panic!("route.open returned error: {error:?}"))
}

async fn open_route_with_consumer_identity<S>(
    stream: &mut S,
    module_id: &str,
    corr: u64,
    consumer_identity: ConsumerIdentity,
) -> Result<RouteHandle, ErrorBody>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    open_route_with_identity(stream, module_id, corr, Some(consumer_identity)).await
}

async fn open_route_with_identity<S>(
    stream: &mut S,
    module_id: &str,
    corr: u64,
    consumer_identity: Option<ConsumerIdentity>,
) -> Result<RouteHandle, ErrorBody>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match control_rpc_result_on_stream(
        stream,
        corr,
        ClientControlRequest::RouteOpen {
            busy_refusals: None,
            target: RouteTarget::ToolProvider {
                module_id: module_id.to_string(),
            },
            identity: BindIdentity::new(
                "daemon-config-test".to_string(),
                format!("session-{corr}"),
            ),
            consumer_identity,
            consumer_capabilities: None,
            role_versions: None,
            admission_facts: None,
            scope: None,
        },
    )
    .await?
    {
        ClientControlResponse::RouteOpen {
            route_channel,
            route_epoch,
            ..
        } => Ok(RouteHandle {
            channel: route_channel,
            epoch: route_epoch,
        }),
        other => panic!("unexpected route.open response: {other:?}"),
    }
}

async fn call_tool<S>(stream: &mut S, route: RouteHandle, corr: u64, name: &str) -> String
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let body = serde_json::to_vec(&json!({ "name": name, "arguments": {} })).unwrap();
    write_frame(stream, &data_request(route, corr, &body))
        .await
        .unwrap();
    stream.flush().await.unwrap();
    let response = read_frame_timeout_for(stream, format!("tool {name} corr={corr}")).await;
    assert_eq!(response.header.ty, FrameType::Response);
    assert_eq!(response.header.channel, route.channel);
    assert_eq!(response.header.corr, corr);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    body["content"][0]["text"]
        .as_str()
        .expect("stub tool response should contain text")
        .to_string()
}

async fn control_rpc_on_stream<S>(
    stream: &mut S,
    corr: u64,
    request: ClientControlRequest,
) -> ClientControlResponse
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    control_rpc_result_on_stream(stream, corr, request)
        .await
        .unwrap_or_else(|error| panic!("control RPC returned error: {error:?}"))
}

async fn control_rpc_result_on_stream<S>(
    stream: &mut S,
    corr: u64,
    request: ClientControlRequest,
) -> Result<ClientControlResponse, ErrorBody>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let description = format!("control RPC {request:?} corr={corr}");
    let reply_timeout = control_rpc_timeout(&request);
    write_frame(stream, &control_request_frame(corr, request))
        .await
        .unwrap();
    stream.flush().await.unwrap();
    let frame = read_frame_with_timeout(stream, description, reply_timeout).await;
    assert_eq!(frame.header.channel, 0);
    assert_eq!(frame.header.corr, corr);
    match frame.header.ty {
        FrameType::Response => Ok(serde_json::from_slice(&frame.body).unwrap()),
        FrameType::Error => Err(serde_json::from_slice(&frame.body).unwrap()),
        ty => panic!("unexpected control RPC frame type: {ty:?}"),
    }
}

fn control_rpc_timeout(request: &ClientControlRequest) -> Duration {
    use subc_daemon::supervise::{DEFAULT_DRAIN_TIMEOUT, DEFAULT_SWAP_READY_TIMEOUT};

    // Rescan answers after spawning added children, not after their HELLO. Child
    // admission can use its whole daemon-side budget before spawn returns; allow
    // that budget plus one ordinary frame-read window for the reply. Other
    // launch operations need the same allowance, and may also drain an old child
    // or wait for a swap candidate to become ready.
    let work_timeout = match request {
        ClientControlRequest::SupervisorRescan { preview: false }
        | ClientControlRequest::SupervisorSetEnabled { enabled: true, .. } => {
            CHILD_ADMISSION_TIMEOUT
        }
        ClientControlRequest::SupervisorRestart {
            drain_timeout_ms, ..
        } => {
            drain_timeout_ms.map_or(DEFAULT_DRAIN_TIMEOUT, Duration::from_millis)
                + CHILD_ADMISSION_TIMEOUT
        }
        ClientControlRequest::SupervisorReload { .. } => {
            DEFAULT_DRAIN_TIMEOUT + CHILD_ADMISSION_TIMEOUT
        }
        ClientControlRequest::SupervisorSetEnabled { enabled: false, .. } => DEFAULT_DRAIN_TIMEOUT,
        ClientControlRequest::SupervisorSwap {
            ready_timeout_ms, ..
        } => {
            CHILD_ADMISSION_TIMEOUT
                + ready_timeout_ms.map_or(DEFAULT_SWAP_READY_TIMEOUT, Duration::from_millis)
        }
        _ => Duration::ZERO,
    };
    work_timeout + READ_TIMEOUT
}

fn control_request_frame(corr: u64, request: ClientControlRequest) -> Frame {
    let body = serde_json::to_vec(&request).unwrap();
    Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        corr,
        body,
    )
    .unwrap()
}

fn untrusted_hello_frame(module_id: &str, corr: u64) -> Frame {
    let manifest = ModuleManifest::builder(module_id, "0.0.0-test").build();
    let body = serde_json::to_vec(&ModuleHelloBody {
        module_capabilities: None,
        resume_token: None,
        manifest,
        protocol_ver: PROTOCOL_VERSION,
        control_ops: None,
        launch_nonce: None,
    })
    .unwrap();
    Frame::build(
        FrameType::Hello,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        corr,
        body,
    )
    .unwrap()
}

async fn hello_on_stream<S>(stream: &mut S, hello: Frame) -> Frame
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_frame(stream, &hello).await.unwrap();
    stream.flush().await.unwrap();
    read_frame_timeout(stream).await
}

async fn hello_error_on_stream<S>(stream: &mut S, hello: Frame) -> ErrorBody
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let frame = hello_on_stream(stream, hello).await;
    assert_eq!(frame.header.ty, FrameType::Error);
    serde_json::from_slice(&frame.body).unwrap()
}

fn data_request(route: RouteHandle, corr: u64, body: &[u8]) -> Frame {
    Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        route.channel,
        route.epoch,
        corr,
        body.to_vec(),
    )
    .unwrap()
}

// Capture the call site before constructing the future: #[track_caller] on an
// async fn does not propagate the caller location when the future is polled.
#[track_caller]
fn read_frame_timeout<S>(stream: &mut S) -> impl Future<Output = Frame> + '_
where
    S: AsyncRead + Unpin,
{
    read_frame_timeout_for(stream, "frame".to_string())
}

#[track_caller]
fn read_frame_timeout_for<S>(
    stream: &mut S,
    description: String,
) -> impl Future<Output = Frame> + '_
where
    S: AsyncRead + Unpin,
{
    read_frame_with_timeout(stream, description, READ_TIMEOUT)
}

#[track_caller]
fn read_frame_with_timeout<S>(
    stream: &mut S,
    description: String,
    wait: Duration,
) -> impl Future<Output = Frame> + '_
where
    S: AsyncRead + Unpin,
{
    let caller = Location::caller();
    async move {
        timeout(wait, async {
            read_frame(stream)
                .await
                .unwrap()
                .expect("connection should stay open")
        })
        .await
        .unwrap_or_else(|error| panic!("timed out waiting for {description} at {caller}: {error}"))
    }
}

#[tokio::test(start_paused = true)]
async fn spawn_control_rpc_accepts_reply_after_frame_deadline() {
    let requests = [
        ClientControlRequest::SupervisorRescan { preview: false },
        ClientControlRequest::SupervisorRestart {
            module_id: "delayed-spawn".into(),
            drain_timeout_ms: Some(0),
        },
        ClientControlRequest::SupervisorReload {
            module_id: "delayed-spawn".into(),
        },
        ClientControlRequest::SupervisorSetEnabled {
            module_id: "delayed-spawn".into(),
            enabled: true,
        },
        ClientControlRequest::SupervisorSwap {
            module_id: "delayed-spawn".into(),
            ready_timeout_ms: Some(10_000),
        },
    ];
    for request in requests {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let responder = tokio::spawn(async move {
            let request = read_frame(&mut server).await.unwrap().unwrap();
            // Model a spawn that completes within admission's budget but takes
            // longer than a plain frame read. Paused time avoids a real sleep.
            sleep(READ_TIMEOUT + Duration::from_secs(1)).await;
            let error = ErrorBody {
                code: "spawn_refused".into(),
                message: "delayed child admission refusal".into(),
                detail: None,
            };
            let response = Frame::build(
                FrameType::Error,
                request.header.flags,
                0,
                0,
                request.header.corr,
                serde_json::to_vec(&error).unwrap(),
            )
            .unwrap();
            write_frame(&mut server, &response).await.unwrap();
        });
        let error = control_rpc_result_on_stream(&mut client, 300, request)
            .await
            .expect_err("a delayed admission refusal should remain a typed RPC error");
        assert_eq!(error.code, "spawn_refused");
        responder.await.unwrap();
    }
}

#[test]
fn ordinary_control_rpc_keeps_frame_deadline() {
    for request in [
        ClientControlRequest::ServerDescribe {},
        ClientControlRequest::SupervisorList {},
        ClientControlRequest::SupervisorRescan { preview: true },
    ] {
        assert_eq!(control_rpc_timeout(&request), READ_TIMEOUT, "{request:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn frame_timeout_reports_call_site() {
    let (_writer, mut reader) = tokio::io::duplex(64);
    let caller_line = line!() + 2;
    let task = tokio::spawn(async move {
        read_frame_timeout(&mut reader).await;
    });
    let error = task
        .await
        .expect_err("a frame that never arrives must time out");
    let message = error.into_panic().downcast::<String>().unwrap();
    assert!(message.contains("timed out waiting for frame"), "{message}");
    assert!(
        message.contains(&format!("{}:{caller_line}:", file!())),
        "{message}"
    );
}

#[tokio::test]
#[should_panic(expected = "module never-registers did not reach catalog state Running")]
async fn catalog_wait_is_bounded_for_unregistered_module() {
    let daemon = RunningDaemon::start("daemon-catalog-wait-bounded", None).await;
    wait_for_catalog_module(
        &daemon.connection_file_path,
        "never-registers",
        Duration::from_millis(100),
    )
    .await;
}

fn unique_temp_dir(name: &str) -> ScratchDir {
    ScratchDir::new(name)
}

/// An in-process daemon with NO `capture_logs_dir` must capture NOWHERE --
/// not into the operator's real run directory.
///
/// THIS ARM PROTECTS TWELVE SIBLING REPOS RATHER THAN THIS ONE. Their
/// integration tests boot a daemon through `run_with_config`; until 2026-09-19
/// an absent capture dir fell back to `daemon_run_dir()/logs`, so every one of
/// them wrote `<module_id>.stderr.log` into the operator's live
/// `~/.local/share/cortexkit/run/logs/` -- none of them asked for it, and none
/// could see it from their side.
///
/// Asserts on the FIXTURE tree, not on the real run directory: an assertion
/// against the real path would pass on a machine where the file happens not to
/// exist yet and fail for unrelated reasons on one where it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unset_capture_dir_captures_nowhere() {
    let module_id = "no-capture-probe";
    let daemon = RunningDaemon::start_without_capture_redirect(
        "daemon-config-no-capture",
        Some(config_doc([stub_module(module_id, true, [])])),
    )
    .await;

    wait_for_supervisor_entry(
        &daemon.connection_file_path,
        module_id,
        |entry| entry.live,
        STATE_TIMEOUT,
    )
    .await;

    // ASSERT ON THE PATH THE DEFECT WOULD USE, which is the REAL run directory.
    //
    // My first version of this asserted the fixture tree was empty -- and was
    // VACUOUS, because under the old fallback the file lands in the real run dir
    // and the fixture tree is empty either way. It would have passed against the
    // defect it exists to catch.
    //
    // Naming a real path is safe here ONLY because the module id is unique to
    // this test: that file can exist only if this daemon wrote it, so the
    // assertion is about this run rather than about the machine.
    let leaked = subc_daemon::daemon_config::daemon_run_dir()
        .expect("the test environment has an absolute data home")
        .join("logs")
        .join(format!("{module_id}.stderr.log"));

    // Give a capture that WOULD be written time to appear.
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(
        !leaked.exists(),
        "an unset capture dir wrote into the OPERATOR'S REAL run directory at {}; \
         absent means no capture, not the real directory",
        leaked.display()
    );
}

/// A daemon booted from config with a capability consumer and a provider
/// declared `overlap: "safe"`, whose config is then changed (as an operator
/// would) so the replacement provides the capability the consumer requires,
/// rescanned, and swapped.
///
/// The replacement crashes 1.5 s after it starts, well after cutover, which
/// leaves the provider enabled but unregistered for a while: the one state in
/// which the capability evaluator answers from its cached manifest rather than
/// from the live registry. The incumbent declares a busy gauge that never
/// reaches zero, so its drain after cutover holds for the module's 3 s budget
/// and the supervisor does not respawn the crashed replacement before then.
async fn swapped_provider_daemon(name: &str) -> RunningDaemon {
    let consumer = stub_module(
        "swap-consumer",
        true,
        [(
            "FAKE_AFT_CAPABILITIES",
            r#"{"requires":[{"capability":"swap-capability/v1","need":"required"}]}"#,
        )],
    );
    let provider = |extra: &[(&str, &str)]| {
        let mut env = vec![
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
            ("FAKE_AFT_BUSY_GAUGES", "runs_in_flight"),
            ("FAKE_AFT_HEALTH_METRICS", r#"{"runs_in_flight":1}"#),
        ];
        env.extend_from_slice(extra);
        let mut env_map = BTreeMap::from([(
            "FAKE_AFT_MODULE_ID".to_string(),
            "swap-provider".to_string(),
        )]);
        for (key, value) in env {
            env_map.insert(key.to_string(), value.to_string());
        }
        let mut module = module_doc(
            "swap-provider",
            Path::new(env!("CARGO_BIN_EXE_fake-aft-stub")),
            true,
            env_map,
        );
        module["overlap"] = json!("safe");
        module["drain_timeout_ms"] = json!(3000);
        module
    };
    let daemon =
        RunningDaemon::start(name, Some(config_doc([consumer.clone(), provider(&[])]))).await;
    wait_for_catalog_module(&daemon.connection_file_path, "swap-consumer", STATE_TIMEOUT).await;
    wait_for_catalog_module(&daemon.connection_file_path, "swap-provider", STATE_TIMEOUT).await;

    fs::write(
        &daemon.config_path,
        config_doc([
            consumer,
            provider(&[
                (
                    "FAKE_AFT_CAPABILITIES",
                    r#"{"provides":["swap-capability/v1"]}"#,
                ),
                ("FAKE_AFT_ECHO_ENV", "SUBC_SPAWN_ROLE"),
                ("FAKE_AFT_CRASH_AFTER_MS", "1500"),
            ]),
        ]),
    )
    .unwrap();
    supervisor_rescan(&daemon.connection_file_path, 960).await;

    let mut client = wait_for_client(&daemon.connection_file_path, START_TIMEOUT).await;
    match control_rpc_result_on_stream(
        &mut client,
        961,
        ClientControlRequest::SupervisorSwap {
            module_id: "swap-provider".to_string(),
            ready_timeout_ms: Some(10_000),
        },
    )
    .await
    {
        Ok(ClientControlResponse::SupervisorAck { applied: true, .. }) => {}
        other => panic!("swap did not cut over: {other:?}"),
    }
    daemon
}

async fn swap_capability_status(
    path: &Path,
    corr: u64,
) -> subc_control::CapabilityRequirementStatus {
    let mut client = wait_for_client(path, START_TIMEOUT).await;
    let ClientControlResponse::ServerDescribe {
        capability_requirements,
        ..
    } = control_rpc_on_stream(&mut client, corr, ClientControlRequest::ServerDescribe {}).await
    else {
        panic!("server.describe response expected");
    };
    capability_requirements
        .iter()
        .find(|status| {
            status.consumer == "swap-consumer" && status.capability == "swap-capability/v1"
        })
        .cloned()
        .unwrap_or_else(|| panic!("no requirement status: {capability_requirements:?}"))
}

/// A swap candidate's HELLO skips the capability bookkeeping an ordinary HELLO
/// does, because it is not routable yet; promotion must run it.
///
/// `server.describe` recomputes requirements from the live registry on every
/// read, so while the promoted provider is registered its capability shows as
/// provided either way. What promotion's bookkeeping changes is the
/// evaluator's cached manifest, which is what answers while the provider is
/// enabled but not registered (here: after the replacement crashes). With the
/// promoted manifest cached, the requirement is `pending` and satisfiable by
/// config; with the incumbent's still cached, which provided nothing, it would
/// read `never_provided` and unsatisfiable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swap_promotion_caches_the_promoted_manifest_for_capability_requirements() {
    let daemon = swapped_provider_daemon("swap-capabilities").await;
    let path = &daemon.connection_file_path;
    let live = swap_capability_status(path, 962).await;
    assert_eq!(live.verdict, "provided", "{live:?}");

    let deadline = Instant::now() + STATE_TIMEOUT;
    let mut corr = 963;
    let absent = loop {
        let status = swap_capability_status(path, corr).await;
        if !status.runtime_available {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the replacement never went away: {status:?}"
        );
        corr += 1;
        sleep(Duration::from_millis(20)).await;
    };
    assert!(
        absent.config_satisfiable && absent.verdict == "pending",
        "with the provider unregistered, the requirement is answered from a cached manifest \
         that is not the promoted one: {absent:?}"
    );
}

/// Every process of a module writes `<module_id>.stderr.log`, the one file
/// `ck module logs` reads, whichever cgroup slot it runs in. After a swap the
/// promoted process's stderr is found there, and there is no second file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swap_promoted_process_writes_the_modules_one_capture_file() {
    let daemon = swapped_provider_daemon("swap-capture-file").await;
    let logs = daemon.temp_dir.join("run").join("logs");
    let capture = logs.join("swap-provider.stderr.log");
    let deadline = Instant::now() + STATE_TIMEOUT;
    loop {
        let contents = fs::read_to_string(&capture).unwrap_or_default();
        if contents.contains("echo-env SUBC_SPAWN_ROLE=swap_candidate") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the promoted process's stderr is not in {}; files: {:?}",
            capture.display(),
            fs::read_dir(&logs)
                .map(|entries| entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name())
                    .collect::<Vec<_>>())
                .unwrap_or_default()
        );
        sleep(Duration::from_millis(20)).await;
    }
    let other_files = fs::read_dir(&logs)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("swap-provider") && name != "swap-provider.stderr.log")
        .collect::<Vec<_>>();
    assert!(
        other_files.is_empty(),
        "a swap must not create a second capture file: {other_files:?}"
    );
}
