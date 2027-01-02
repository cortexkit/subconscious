#![forbid(unsafe_code)]

use cortexkit_test_support::ScratchDir as TempDir;
use std::{
    collections::BTreeMap,
    fs,
    ops::Deref,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Arc,
    time::Duration,
};

use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_control::{
    ClientControlRequest, ClientControlResponse, ModuleProtocol, RunningImageAgreement,
    RunningImageUnavailableReason, SupervisorEntry, SupervisorHealthStatus,
};
use subc_daemon::{
    read_frame, write_frame, Frame, HealthConfig, ModuleSpec, RestartPolicy, SupervisedModule,
    Supervisor, SupervisorHandle, SupervisorProcessLiveness,
};
use subc_protocol::{BindIdentity, Flags, FrameType, Priority, RouteTarget, PROTOCOL_VERSION};
use subc_transport::{
    generate_daemon_id, generate_key, write_atomic, ConnectionInfo, Endpoint, SCHEMA_VERSION,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    time::{sleep, timeout, Instant},
};

mod common;
use common::{
    connect_authed_client,
    scripted_daemon::{ScriptedControlAction, ScriptedControlStep, ScriptedDaemon},
    start_test_daemon_with_image, TestDaemon, TestDaemonImage,
};

#[path = "ck_cli/command_json.rs"]
mod command_json;
#[path = "ck_cli/doctor_agent.rs"]
mod doctor_agent;
#[path = "ck_cli/doctor_log_files.rs"]
mod doctor_log_files;
#[path = "ck_cli/hub_join_stream.rs"]
mod hub_join_stream;
mod inline_actions;
mod inline_views;
#[path = "common/inspecting_program/mod.rs"]
mod inspecting_program;
#[path = "ck_cli/install_crashes.rs"]
mod install_crashes;
#[path = "ck_cli/key_list.rs"]
mod key_list;
#[path = "fixtures/message-bus.rs"]
mod message_bus;
#[cfg(windows)]
#[path = "common/redirected_terminal.rs"]
mod redirected_terminal;
#[cfg(unix)]
#[path = "ck_cli/setup_app_offer.rs"]
mod setup_app_offer;
#[cfg(unix)]
#[path = "ck_cli/setup_bus_ports.rs"]
mod setup_bus_ports;
#[path = "ck_cli/setup_desktop_app.rs"]
mod setup_desktop_app;
#[path = "ck_cli/setup_desktop_bootstrap.rs"]
mod setup_desktop_bootstrap;
#[cfg(unix)]
#[path = "ck_cli/setup_join_code.rs"]
mod setup_join_code;
#[path = "ck_cli/setup_over_old.rs"]
mod setup_over_old;
#[cfg(windows)]
#[path = "ck_cli/setup_powershell.rs"]
mod setup_powershell;
#[cfg(unix)]
#[path = "ck_cli/setup_proxy.rs"]
mod setup_proxy;
#[cfg(unix)]
#[path = "ck_cli/setup_stream.rs"]
mod setup_stream;
#[path = "ck_cli/setup_stream_recording.rs"]
mod setup_stream_recording;
#[cfg(target_os = "linux")]
#[path = "ck_cli/stack_restart.rs"]
mod stack_restart;
#[cfg(target_os = "linux")]
#[path = "ck_cli/stack_vectors.rs"]
mod stack_vectors;
#[path = "common/stand_in_proxy/mod.rs"]
mod stand_in_proxy;
#[cfg(unix)]
#[path = "ck_cli/store_formats.rs"]
mod store_formats;
#[path = "ck_cli/upgrade_backup.rs"]
mod upgrade_backup;
#[path = "ck_cli/upgrade_contract.rs"]
mod upgrade_contract;
#[cfg(target_os = "linux")]
#[path = "ck_cli/upgrade_in_place.rs"]
mod upgrade_in_place;
#[cfg(unix)]
#[path = "ck_cli/upgrade_own_apps.rs"]
mod upgrade_own_apps;
#[path = "ck_cli/upgrade_proxy.rs"]
mod upgrade_proxy;
#[path = "ck_cli/upgrade_record.rs"]
mod upgrade_record;
#[path = "ck_cli/upgrade_report.rs"]
mod upgrade_report;
#[path = "ck_cli/upgrade_run.rs"]
mod upgrade_run;
#[cfg(target_os = "linux")]
#[path = "ck_cli/upgrade_run_service.rs"]
mod upgrade_run_service;
#[path = "ck_cli/upgrade_undo.rs"]
mod upgrade_undo;
#[cfg(target_os = "linux")]
#[path = "ck_cli/upgrade_undo_apart.rs"]
mod upgrade_undo_apart;
#[path = "ck_cli/upgrade_undo_list.rs"]
mod upgrade_undo_list;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "ck_cli/upgrade_whole.rs"]
mod upgrade_whole;
#[path = "ck_cli/ux.rs"]
mod ux;
#[cfg(unix)]
#[path = "ck_cli/vault_password.rs"]
mod vault_password;
use message_bus::{bus_env, public_half, BUS_VERSION, SIGNER_ID, SYSACCOUNT_ID, VAULT_VERSION};

// Only the Unix owner-socket handshake below still uses the short read.
#[cfg(unix)]
#[cfg(target_os = "linux")]
const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Ends a test that hangs. A whole update takes several seconds here, and more on a busy
/// build server.
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);

struct InspectReply {
    expected: Value,
    reply: Value,
}

#[async_trait::async_trait]
impl subc_client_rs::ModuleHandler for InspectReply {
    async fn handle(
        &self,
        _ctx: subc_client_rs::RequestCtx,
        body: Vec<u8>,
    ) -> subc_client_rs::HandlerOutcome {
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            self.expected
        );
        subc_client_rs::HandlerOutcome::Response(
            serde_json::to_vec(&json!({ "result": self.reply })).unwrap(),
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inspect_queries_use_routes_print_full_values_and_version_ckni_json() {
    use subc_protocol::manifest::{
        Concurrency, ManagementOperation, ManagementOperationKind, ModuleManifest, ProviderRole,
    };
    let long_name = "worker-".repeat(30);
    let cases = [
        (
            vec!["module", "resources"],
            json!({"method":"module.resources","params":{}}),
            json!({"modules":[{"module_id":"fixture","state":"running","pid":72,"spawn_generation":3,"resources":{"status":"unavailable","reason":"read_failed"}}]}),
            "ck.module.resources/v1",
        ),
        (
            vec!["module", "profile", "fixture", "--seconds", "7"],
            json!({"method":"module.profile","params":{"module_id":"fixture","seconds":7}}),
            json!({"module_id":"fixture","pid":72,"seconds":7,"method":"sample","threads":[{"name":long_name,"samples":90,"stacks":[{"count":45,"frames":["leaf","root"]}]}],"idle_threads":1,"truncated":true}),
            "ck.module.profile/v1",
        ),
        (
            vec!["module", "profile", "fixture"],
            json!({"method":"module.profile","params":{"module_id":"fixture","seconds":1}}),
            json!({"module_id":"fixture","pid":72,"seconds":1,"method":"proc_threads","threads":[{"name":long_name,"cpu_ms":900,"stacks":[]}],"idle_threads":1,"truncated":false}),
            "ck.module.profile/v1",
        ),
    ];
    for (args, expected, reply, schema) in cases {
        let server = TestServer::start().await;
        let manifest = ModuleManifest::builder("inspect", "0.1.0")
            .provides(vec![ProviderRole::ManagementSurface {
                operations: ["module.resources", "module.profile"]
                    .into_iter()
                    .map(|name| ManagementOperation {
                        name: name.into(),
                        kind: ManagementOperationKind::Query,
                        description: None,
                    })
                    .collect(),
                config_schema: json!({}),
                observability: vec![],
                identity_scope: vec![],
                concurrency: Concurrency::StatelessParallel,
            }])
            .build();
        let (_handle, serving) = subc_client_rs::serve_with_handle(
            &server.connection_file_path,
            manifest,
            InspectReply {
                expected,
                reply: reply.clone(),
            },
        )
        .await
        .unwrap();
        let serving = tokio::spawn(serving);
        let plain = inspect_ck_output(&server.connection_file_path, &args);
        assert_exit(&plain, 0);
        let stdout = text(&plain.stdout);
        if args[1] == "profile" {
            assert!(stdout.contains(&long_name), "{stdout}");
        } else {
            assert!(stdout.contains("generation=3"), "{stdout}");
        }
        let mut json_args = args.clone();
        json_args.push("--json");
        assert_eq!(
            assert_json_success(inspect_ck_output(&server.connection_file_path, &json_args)),
            reply
        );
        let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
        let output = command
            .arg("--subc")
            .arg(&server.connection_file_path)
            .arg("--json")
            .args(&args)
            .output()
            .unwrap();
        let mut versioned = reply;
        versioned["schema"] = schema.into();
        assert_eq!(assert_json_success(output), versioned);
        serving.abort();
        assert!(serving.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inspect_missing_module_is_a_single_actionable_refusal() {
    let server = TestServer::start().await;
    for args in [
        vec!["module", "resources"],
        vec!["module", "profile", "fixture"],
    ] {
        let output = inspect_ck_output(&server.connection_file_path, &args);
        assert_exit(&output, 1);
        let stderr = text(&output.stderr);
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(
            stderr.contains("inspect is not installed or running")
                && stderr.contains("A normal installation doesn't have this module")
                && stderr.contains("ck module status <id>"),
            "{stderr}"
        );
    }
}

fn inspect_ck_output(connection: &Path, args: &[&str]) -> Output {
    ck_command()
        .args(args)
        .arg("--subc")
        .arg(connection)
        .output()
        .unwrap()
}

struct TestServer {
    daemon: TestDaemon,
    process_liveness: Arc<SupervisorProcessLiveness>,
    supervisor_handle: SupervisorHandle,
}

impl TestServer {
    async fn start() -> Self {
        Self::start_named("ck-cli-server").await
    }

    async fn start_named(name: &str) -> Self {
        // The in-process daemon's own executable is this integration test
        // binary. Status needs the module's image, not a SHA-256 of the test
        // binary on every new server's first provenance request.
        Self::start_named_with_image(name, TestDaemonImage::Unavailable).await
    }

    async fn start_named_with_image(name: &str, image: TestDaemonImage) -> Self {
        let process_liveness = Arc::new(SupervisorProcessLiveness::new());
        let supervisor_handle = SupervisorHandle::new();
        let daemon = start_test_daemon_with_image(
            name,
            process_liveness.clone(),
            supervisor_handle.clone(),
            image,
        )
        .await;
        Self {
            daemon,
            process_liveness,
            supervisor_handle,
        }
    }
}

#[tokio::test]
async fn module_status_fixture_does_not_hash_the_daemon_test_executable() {
    let server = TestServer::start().await;
    let mut client = wait_for_client(&server.connection_file_path).await;
    let response = control_rpc_value_on_stream_within(
        &mut client,
        93,
        ClientControlRequest::SupervisorProvenance { module_id: None },
        Duration::from_secs(120),
    )
    .await;
    let observed = &response["daemon"]["daemon_observed"];
    assert_eq!(observed["pid"], std::process::id());
    assert_eq!(
        serde_json::from_value::<RunningImageAgreement>(observed["running_image"].clone()).unwrap(),
        RunningImageAgreement::Unavailable {
            reason: RunningImageUnavailableReason::SpawnedPathUnreadable,
        }
    );
}

impl Deref for TestServer {
    type Target = TestDaemon;

    fn deref(&self) -> &Self::Target {
        &self.daemon
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_reports_and_renders_route_counters() {
    let server = TestServer::start().await;

    let response = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["daemon", "--json"],
    ));
    assert_eq!(response["counters"]["module_frames_dropped_no_route"], 0);
    assert_eq!(response["counters"]["route_release_stale_skipped"], 0);

    // The `ck daemon --json` above has exited, but its connection counts until
    // the daemon reads the close. The line below prints the count.
    wait_for_connected_clients(&server, 0).await;
    let output = ck_with_subc(&server.connection_file_path, ["daemon"]);
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        format!(
            "service {} · pid {} · up unknown · 1 clients · no frame drops in the last 10 minutes\nmachine id: not reported by this service\n",
            common::TEST_DAEMON_VER,
            std::process::id()
        )
    );

    let verbose = ck_with_subc(&server.connection_file_path, ["daemon", "--verbose"]);
    assert_exit(&verbose, 0);
    let stdout = text(&verbose.stdout);
    assert!(stdout.contains("counter"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("module_frames_dropped_no_route"),
        "stdout:\n{stdout}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn describe_status_prefers_reply_pid_and_uptime() {
    let daemon = common::scripted_daemon::ScriptedDescribeDaemon::start(
        "ck-describe-current",
        "test-daemon",
        json!({"op": "server.describe", "pid": u32::MAX, "uptime_ms": 90_123, "connected_clients": 1}),
    )
    .await;
    let output = ck_with_subc(&daemon.connection_file_path, ["daemon"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with("service test-daemon · pid 4294967295 · up 1m · "),
        "{stdout}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn describe_status_labels_connection_file_fallback() {
    let daemon = common::scripted_daemon::ScriptedDescribeDaemon::start(
        "ck-describe-legacy",
        "test-daemon",
        json!({"op": "server.describe", "connected_clients": 1}),
    )
    .await;
    let output = ck_with_subc(&daemon.connection_file_path, ["daemon"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with(&format!(
            "service test-daemon · pid {} (from connection file) · up unknown · ",
            std::process::id(),
        )),
        "{stdout}"
    );
}

/// The dashboard's production deadline is two seconds. On a loaded 2-vCPU CI
/// runner a healthy test daemon has taken longer to answer, and `ck` then
/// rendered it as stopped. The tests below prove what a live daemon renders, not
/// the deadline, so they give the probe more time.
const LIVE_DASHBOARD_PROBE_TIMEOUT_MS: &str = "20000";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn describe_status_dashboard_uses_reply_pid_and_uptime() {
    let replies = [
        (
            ClientControlRequest::ServerDescribe {},
            ClientControlResponse::ServerDescribe {
                protocol_ver: PROTOCOL_VERSION,
                subc_ops: vec![],
                capabilities: vec![],
                connected_clients: 1,
                counters: None,
                build_git_sha: None,
                build_lock_digest: None,
                capability_requirements: vec![],
                machine_id: None,
                config_path: None,
                pid: Some(u32::MAX),
                uptime_ms: Some(90_123),
                disk: None,
            },
        ),
        (
            ClientControlRequest::SupervisorList {},
            ClientControlResponse::SupervisorList {
                generation: 0,
                modules: vec![],
                daemon: None,
                agent_commands: None,
            },
        ),
        (
            ClientControlRequest::SupervisorHealth {},
            ClientControlResponse::SupervisorHealth {
                generation: 0,
                modules: vec![],
            },
        ),
    ];
    let mut daemon = ScriptedDaemon::start(
        "ck-describe-dashboard",
        replies
            .into_iter()
            .map(|(expected, reply)| ScriptedControlStep {
                expected,
                action: ScriptedControlAction::Reply(Box::new(reply)),
            })
            .collect(),
    )
    .await;
    let output = ck_command()
        .env(
            "CK_TEST_DASHBOARD_PROBE_TIMEOUT_MS",
            LIVE_DASHBOARD_PROBE_TIMEOUT_MS,
        )
        .arg("--subc")
        .arg(&daemon.connection_file_path)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with(&format!(
            "ck {} · service running (pid 4294967295, up 1m, 1 clients)\n",
            env!("CARGO_PKG_VERSION"),
        )),
        "{stdout}"
    );
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_ck_renders_live_dashboard_and_commands() {
    let server = TestServer::start().await;
    let output = ck_command()
        .env(
            "CK_TEST_DASHBOARD_PROBE_TIMEOUT_MS",
            LIVE_DASHBOARD_PROBE_TIMEOUT_MS,
        )
        .arg("--subc")
        .arg(&server.connection_file_path)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with(&format!(
            "ck {} · service running (pid {}, up ",
            env!("CARGO_PKG_VERSION"),
            std::process::id()
        )),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("modules: none"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("updates: unknown (could not reach cortexkit.io)"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("commands:"), "stdout:\n{stdout}");
    assert!(
        stdout.ends_with("run `ck <command>` for its verbs, `ck --help` for everything\n"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn explicit_help_prints_the_one_top_help() {
    let empty_path = TempDir::new("ck-top-help-path");
    let output = ck_command()
        .arg("--help")
        .env("PATH", empty_path.path())
        .output()
        .unwrap();
    assert_exit(&output, 0);
    // Only builds for tests offer these two so far.
    let shown: String = text(&output.stdout)
        .split_inclusive('\n')
        .filter(|line| !line.starts_with("  connect ") && !line.starts_with("  disconnect "))
        .collect();
    assert_eq!(shown, include_str!("golden/ck-help.txt"));
}

#[test]
fn help_does_not_name_undo_in_general_or_upgrade_help() {
    let empty_path = TempDir::new("ck-upgrade-help-path");
    for args in [
        &["--help"][..],
        &["help"][..],
        &["upgrade", "--help"][..],
        &["help", "upgrade"][..],
    ] {
        let output = ck_command()
            .args(args)
            .env("PATH", empty_path.path())
            .output()
            .unwrap();
        assert_exit(&output, 0);
        assert!(
            !text(&output.stdout).to_lowercase().contains("undo"),
            "{args:?}: {}",
            text(&output.stdout)
        );
        assert!(
            output.stderr.is_empty(),
            "{args:?}: {}",
            text(&output.stderr)
        );
    }
}

#[test]
fn upgrade_stop_appears_in_upgrade_help() {
    let output = ck_command().args(["upgrade", "--help"]).output().unwrap();
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        include_str!("golden/ck-upgrade-help.txt")
    );
}

/// Runs Cargo's `ck-under-test` through a link named `ckni` in its own temp
/// folder, the way setup places it beside `ck`: a symlink on Unix, a copy
/// named `ckni.exe` on Windows.
fn ckni_command(name: &str) -> (TempDir, Command) {
    let dir = TempDir::new("ckni-link");
    let target = cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_ck-under-test"));
    let link = dir.join(name);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).unwrap();
    #[cfg(not(unix))]
    fs::copy(&target, &link).unwrap();
    let mut command = Command::new(&link);
    isolate_ck_command(&mut command);
    (dir, command)
}

#[test]
fn upgrade_stop_is_available_in_ckni_and_requires_a_run_id() {
    let (_dir, mut ckni) = ckni_command(&platform_binary("ckni"));
    let missing = ckni.args(["upgrade", "--stop", "--json"]).output().unwrap();
    assert_exit(&missing, 2);
    assert_eq!(
        serde_json::from_slice::<Value>(&missing.stdout).unwrap()["code"],
        "bad_args"
    );
    let (_dir, mut ckni) = ckni_command(&platform_binary("ckni"));
    let unknown = ckni
        .args(["--json", "upgrade", "--stop", "20210101T000000Z-abcd"])
        .output()
        .unwrap();
    assert_exit(&unknown, 2);
    assert_eq!(
        serde_json::from_slice::<Value>(&unknown.stdout).unwrap()["code"],
        "run_not_found"
    );
}

#[test]
fn stack_help_explains_wait_without_running_a_command() {
    let output = ck_command()
        .args(["stack", "stop", "--help"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty());
    let stdout = text(&output.stdout);
    assert!(!stdout.contains("logout or reboot"), "{stdout}");
    for fragment in [
        "A stop holds until `ck stack start`, including across sign-out and restart.",
        "`ck setup` also starts the stack; `ck upgrade` (including app upgrade and undo) and fleet placement tools leave a stopped stack stopped.",
        "Standalone stop tells modules to stop and give up long-running work.",
        "default: 70 s",
    ] {
        assert!(
            stdout.contains(fragment),
            "missing {fragment:?} in {stdout}"
        );
    }
}

#[test]
fn stack_restart_help_and_timeout_parsing() {
    let output = ck_command().args(["stack", "--help"]).output().unwrap();
    assert_exit(&output, 0);
    assert!(text(&output.stdout).contains("restart CortexKit and wait until it is healthy"));

    let output = ck_command()
        .args(["stack", "restart", "--help"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty());
    let stdout = text(&output.stdout);
    for fragment in [
        "ck stack restart [<options>]",
        "--timeout <secs>",
        "--json",
        "bound the start leg (default: 120 s)",
        "The stop leg has its own 70 s timeout. --timeout applies only to the start leg.",
    ] {
        assert!(
            stdout.contains(fragment),
            "missing {fragment:?} in {stdout}"
        );
    }

    let output = ck_command()
        .args(["stack", "restart", "--json", "--timeout", "spurious"])
        .output()
        .unwrap();
    assert_exit(&output, 2);
    assert!(text(&output.stderr).contains("--timeout requires a whole number of seconds"));
}

#[test]
fn windows_roaming_help_works_without_a_daemon() {
    let profile = TempDir::new("ck-roaming-help");
    let mut command = ck_command();
    command
        .arg("--subc")
        .arg(profile.join("no-daemon.json"))
        .args(["hub", "help", "windows-roaming"]);
    let (roaming, local) = if cfg!(windows) {
        let roaming = profile.join("Test Roaming");
        let local = profile.join("Test Local");
        command.env("APPDATA", &roaming).env("LOCALAPPDATA", &local);
        (roaming.display().to_string(), local.display().to_string())
    } else {
        ("%APPDATA%".to_owned(), "%LOCALAPPDATA%".to_owned())
    };
    let output = command.output().unwrap();
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty());
    let stdout = text(&output.stdout);
    assert!(stdout.starts_with("Windows: message bus data still in the Roaming folder\n"));
    for (number, fragment) in [
        "1. If your Credential Vault also needs to move",
        "2. Run `ck module stop nats-hub --wait`",
        "3. Move the entire ckbus folder",
        "4. Run `ck setup`",
        "5. Run `ck hub status`",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            stdout.lines().any(|line| line.starts_with(fragment)),
            "step {}: {stdout}",
            number + 1
        );
    }
    assert!(stdout.contains(&format!(r"{roaming}\cortexkit\ckbus")));
    assert!(stdout.contains(&format!(r"{local}\cortexkit\ckbus")));
}

#[test]
fn stack_json_completion_reports_preserve_the_refusal_exit_code() {
    let data = TempDir::new("ck-stack-window-missing-install");
    let missing = data.join("missing");
    let name = if cfg!(windows) { "ckni.exe" } else { "ckni" };
    for (args, schema) in [
        (&["stack", "stop"][..], "ck.stack.result/v1"),
        (
            &["stack", "start", "--timeout", "1"][..],
            "ck.stack.result/v1",
        ),
    ] {
        let (_link, ckni) = ckni_command(name);
        for mut command in [ck_command(), ckni] {
            let output = command
                .arg("--json")
                .args(args)
                .env("XDG_DATA_HOME", &missing)
                .env("LOCALAPPDATA", &missing)
                .env_remove("HOME")
                .env_remove("USERPROFILE")
                .output()
                .unwrap();
            assert_exit(&output, 2);
            assert!(output.stderr.is_empty());
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["schema"], schema);
            assert_eq!(report["exit"], 2);
            for key in ["survivors", "unhealthy", "not_health_checked", "restored"] {
                assert_eq!(report[key], json!([]), "{args:?}: {key}");
            }
            for key in ["marker_removed", "daemon_unreachable", "daemon_past_bound"] {
                assert_eq!(report[key], false, "{args:?}: {key}");
            }
            for key in ["relaunched_pid", "manager_error", "roster_error"] {
                assert_eq!(report.get(key), Some(&Value::Null), "{args:?}: {key}");
            }
        }
    }
}

const DOCTOR_MODULE: &str = "doctor-fixture";
const DOCTOR_LOG_LINE: &str =
    "2026-09-05T10:00:01.000Z INFO  doctor-fixture: saved before shutdown";

struct DoctorRig {
    root: TempDir,
}

impl DoctorRig {
    fn new() -> Self {
        let root = unique_temp_dir("ck-doctor");
        for folder in ["data", "run", "config"] {
            fs::create_dir(root.join(folder)).unwrap();
        }
        Self { root }
    }

    fn command(&self) -> Command {
        let mut command = ck_command();
        command
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("APPDATA", self.root.join("config"))
            .env_remove("CK_LOG")
            .env_remove("SUBC_CONNECTION_FILE")
            .current_dir(self.root.path());
        command
    }

    fn write_offline_module(&self) {
        let config = self.root.join("config/cortexkit");
        fs::create_dir(&config).unwrap();
        let config_value = json!({
            "version": 1,
            "modules": {
                (DOCTOR_MODULE): {
                    "program": self.root.join("unused-program"),
                    "protocol": "none",
                }
            }
        });
        fs::write(config.join("subc.jsonc"), config_value.to_string()).unwrap();
        let logs = self
            .root
            .join("data/cortexkit")
            .join(DOCTOR_MODULE)
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join(format!("{DOCTOR_MODULE}.2026-09-05.log")),
            format!("{DOCTOR_LOG_LINE}\n"),
        )
        .unwrap();
    }

    async fn report(&self, path: &Path) -> Output {
        let mut command = self.command();
        command.args(["doctor", "--json", "--report"]).arg(path);
        doctor_output(command, DOCTOR_LIMIT).await
    }
}

/// Long enough for a runner that is busy with other tests. A doctor that hangs still
/// fails.
const DOCTOR_LIMIT: Duration = Duration::from_secs(120);

async fn doctor_output(command: Command, budget: Duration) -> Output {
    let mut child = tokio::process::Command::from(command);
    child.stdin(std::process::Stdio::null()).kill_on_drop(true);
    timeout(budget, child.output())
        .await
        .expect("ck doctor did not exit within its time bound")
        .expect("run ck doctor")
}

fn doctor_document(output: &Output, exit_code: i32) -> Value {
    assert_exit(output, exit_code);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    let document: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "expected one JSON document ({err}): {}",
            text(&output.stdout)
        )
    });
    assert_eq!(document.as_object().unwrap().len(), 9, "{document}");
    assert_eq!(document["schema"], "ck.doctor.report/v1");
    assert!(document["daemon_answered"].is_boolean());
    assert!(document.get("fix").unwrap().is_null());
    assert!(document.get("offer").unwrap().is_null());
    assert!(document["modules"].is_array(), "{document}");
    let connection = document.get("connection_override").unwrap();
    assert!(connection.is_null() || connection.is_string());
    let report = document.get("report").unwrap();
    if !report.is_null() {
        assert_eq!(report.as_object().unwrap().len(), 2, "{report}");
        assert!(report["path"].is_string());
        assert_eq!(report["sanitized"], false);
    }
    let findings = document["findings"].as_array().unwrap();
    assert_eq!(
        document["ok"],
        !findings.iter().any(|f| f["severity"] == "error")
    );
    for finding in findings {
        let (fix, causes) = (finding.get("fix"), finding.get("causes"));
        assert_eq!(
            finding.as_object().unwrap().len(),
            6 + usize::from(fix.is_some()) + usize::from(causes.is_some()),
            "{finding}"
        );
        if let Some(causes) = causes {
            let causes = causes.as_array().unwrap();
            assert!((1..=8).contains(&causes.len()), "{finding}");
            assert!(causes.iter().all(|cause| cause["code"].is_string()));
        }
        if let Some(fix) = fix {
            assert!(fix.is_object(), "{finding}");
            assert!(finding["evidence"].is_array(), "{finding}");
        } else {
            assert!(finding["evidence"].is_object(), "{finding}");
        }
        for key in ["id", "layer", "owner", "summary"] {
            assert!(finding[key].is_string(), "invalid {key}: {finding}");
        }
        assert!(matches!(
            finding["severity"].as_str(),
            Some("error" | "warning" | "info")
        ));
    }
    document
}

fn doctor_findings(document: &Value) -> &[Value] {
    document["findings"].as_array().unwrap()
}

fn only_doctor_finding<'a>(document: &'a Value, ids: &[&str]) -> &'a Value {
    let findings = doctor_findings(document);
    let mut matching = findings
        .iter()
        .filter(|f| f["id"].as_str().is_some_and(|id| ids.contains(&id)));
    let found = matching
        .next()
        .unwrap_or_else(|| panic!("missing {ids:?} in {findings:?}"));
    assert!(
        matching.next().is_none(),
        "repeated {ids:?} in {findings:?}"
    );
    found
}

fn assert_doctor_empty_install(document: &Value) {
    let findings = doctor_findings(document);
    assert!(
        findings.iter().any(|f| f["id"] == "install.binary_missing"
            && f["severity"] == "error"
            && f["evidence"]["binary"].is_string()
            && f["evidence"]["path"].is_string()),
        "{findings:?}"
    );
    assert!(
        !findings.iter().any(|f| f["layer"] == "window"),
        "{findings:?}"
    );
}

fn assert_doctor_report_file(document: &Value, path: &Path) -> Vec<Value> {
    let resolved = fs::canonicalize(path).unwrap();
    assert_eq!(document["report"]["path"], resolved.to_str().unwrap());
    #[cfg(unix)]
    assert_mode(path, 0o600);
    let mut on_disk: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let tails = on_disk
        .as_object_mut()
        .unwrap()
        .remove("log_tails")
        .unwrap();
    assert_eq!(&on_disk, document);
    tails.as_array().unwrap().to_vec()
}

fn doctor_log_tail() -> Value {
    json!({
        "module": DOCTOR_MODULE,
        "source": "log_file",
        "status": "read",
        "reason": null,
        "dropped_lines": null,
        "truncated": false,
        "entries": [{"kind": "line", "text": DOCTOR_LOG_LINE, "truncated": false}],
    })
}

#[tokio::test]
async fn doctor_offline_json_reports_no_daemon_and_reads_the_module_log() {
    let rig = DoctorRig::new();
    rig.write_offline_module();
    let mut command = rig.command();
    command.args(["doctor", "--json"]);
    let output = doctor_output(command, DOCTOR_LIMIT).await;
    let document = doctor_document(&output, 1);
    assert_doctor_empty_install(&document);
    assert_eq!(document["daemon_answered"], false);
    assert!(document["report"].is_null());
    assert!(document["connection_override"].is_null());

    let daemon = only_doctor_finding(&document, &["daemon.not_running", "daemon.unreachable"]);
    assert_eq!(daemon["severity"], "error");
    let evidence = daemon["evidence"].as_object().unwrap();
    assert_eq!(evidence.len(), 6, "{evidence:?}");
    assert!(evidence["manager"].is_string());
    assert!(evidence["manager_error"].is_string() || evidence["manager_error"].is_null());
    assert!(evidence["recorded_pid"].is_u64() || evidence["recorded_pid"].is_null());
    assert!(evidence["process_entry"].is_object() || evidence["process_entry"].is_null());
    assert!(evidence["connection_pid_hint"].is_null());
    assert!(evidence["override_path"].is_null());

    let module = only_doctor_finding(&document, &["module.daemon_unavailable"]);
    assert_eq!(module["owner"], "ck");
    assert_eq!(module["severity"], "info");
    assert_eq!(module["evidence"]["tails"], json!([doctor_log_tail()]));
}

#[tokio::test]
async fn doctor_unstamped_daemon_answers_without_daemon_or_module_errors() {
    let daemon = common::kit::Kit::boot("ck-doctor-live", &[]);
    let rig = DoctorRig::new();
    let connection = daemon.connection();
    let mut command = rig.command();
    command
        .env("XDG_RUNTIME_DIR", connection.parent().unwrap())
        .args(["doctor", "--json"]);
    let output = doctor_output(command, DOCTOR_LIMIT).await;
    let document = doctor_document(&output, 1);
    assert_doctor_empty_install(&document);
    assert_eq!(document["daemon_answered"], true);
    assert!(document["connection_override"].is_null());
    let findings = doctor_findings(&document);
    assert!(
        !findings.iter().any(|f| f["severity"] == "error"
            && matches!(f["layer"].as_str(), Some("daemon" | "module"))),
        "{findings:?}"
    );
}

/// A test program is neither a signed release nor a recorded placement, so a
/// real daemon doesn't recognise it.
#[cfg(unix)]
#[tokio::test]
async fn doctor_warns_about_a_running_module_the_daemon_does_not_recognize() {
    let state = unique_temp_dir("ck-doctor-unrecognized");
    // Only a daemon with a settings store ever recognises a program.
    let daemon = common::kit::Kit::boot_with_config_gate(
        "ck-doctor-unrecognized",
        &[(
            "insula",
            json!({
                "program": env!("CARGO_BIN_EXE_channel-module-rs"),
                "enabled": true,
                "registration_channel": true,
                "health": {"cadence_ms": 100},
                "env": {
                    "CHANNEL_MODULE_ROOT": state.path(),
                    "CHANNEL_MODULE_UPGRADE_FIXTURE": "own-code",
                },
            }),
        )],
    );
    let rig = DoctorRig::new();
    // Before the service has its first release list, doctor says nothing about it.
    let lists = rig.root.join("data/cortexkit/release-index");
    let list = cortexkit_release_index::kept::stage_generation(&lists, b"{}", "signature").unwrap();
    std::os::unix::fs::symlink(list, cortexkit_release_index::kept::current_path(&lists)).unwrap();
    let connection = daemon.connection();
    let warning = || async {
        let mut command = rig.command();
        command
            .env("XDG_RUNTIME_DIR", connection.parent().unwrap())
            .args(["doctor", "--json"]);
        let output = doctor_output(command, DOCTOR_LIMIT).await;
        let document = doctor_document(&output, 1);
        let row = doctor_findings(&document)
            .iter()
            .find(|row| row["id"] == "module.not_recognized")
            .cloned();
        row.ok_or(document)
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let ordinary = loop {
        // The daemon reports the module only after its first health check.
        match warning().await {
            Ok(row) => break row,
            Err(document) => {
                assert!(std::time::Instant::now() < deadline, "{document:#}");
            }
        }
    };
    assert_eq!(ordinary["severity"], "warning");
    assert_eq!(ordinary["owner"], "insula");
    assert_eq!(ordinary["evidence"]["remedy"], "ck setup insula");

    fs::create_dir_all(rig.root.join("data/cortexkit/run/dev-origin")).unwrap();
    let developer = warning().await.expect("the module still runs");
    assert!(
        developer["summary"]
            .as_str()
            .unwrap()
            .contains("without a matching placement record"),
        "{developer}"
    );
    assert!(developer["evidence"]["remedy"].is_null());
}

#[tokio::test]
async fn doctor_report_has_the_stdout_document_and_full_log_tails() {
    let rig = DoctorRig::new();
    rig.write_offline_module();
    let path = rig.root.join("diagnosis.json");
    let output = rig.report(&path).await;
    let document = doctor_document(&output, 1);
    assert_eq!(
        assert_doctor_report_file(&document, &path),
        [doctor_log_tail()]
    );
}

#[tokio::test]
async fn doctor_existing_report_is_not_replaced() {
    let rig = DoctorRig::new();
    let requested = rig.root.join("existing.json");
    fs::write(&requested, b"previous report").unwrap();
    let output = rig.report(&requested).await;
    let document = doctor_document(&output, 1);
    assert_eq!(fs::read(&requested).unwrap(), b"previous report");
    assert!(assert_doctor_report_file(&document, &rig.root.join("existing-1.json")).is_empty());
}

#[tokio::test]
async fn doctor_symlink_report_is_not_followed_or_replaced() {
    let rig = DoctorRig::new();
    let destination = rig.root.join("do-not-write.json");
    fs::write(&destination, b"unrelated file").unwrap();
    let requested = rig.root.join("linked.json");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&destination, &requested).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&destination, &requested).unwrap();
    let output = rig.report(&requested).await;
    let document = doctor_document(&output, 1);
    assert_eq!(fs::read_link(&requested).unwrap(), destination);
    assert_eq!(fs::read(&destination).unwrap(), b"unrelated file");
    assert!(assert_doctor_report_file(&document, &rig.root.join("linked-1.json")).is_empty());
}

#[tokio::test]
async fn doctor_fix_with_subc_is_refused_before_creating_a_report() {
    let rig = DoctorRig::new();
    let requested = rig.root.join("refused.json");
    let mut command = rig.command();
    command
        .arg("--subc")
        .arg(rig.root.join("nonexistent-connection.json"))
        .args(["doctor", "--json", "--fix", "--report"])
        .arg(&requested);
    let output = doctor_output(command, DOCTOR_LIMIT).await;
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty(), "stdout: {}", text(&output.stdout));
    assert!(text(&output.stderr).contains("--fix cannot be used with --subc"));
    assert!(!requested.exists());
}

#[cfg(windows)]
#[tokio::test]
async fn doctor_windows_offline_missing_program_has_no_checks_or_issue_candidates() {
    let rig = DoctorRig::new();
    let config = rig.root.join("config/cortexkit");
    fs::create_dir(&config).unwrap();
    fs::write(
        config.join("subc.jsonc"),
        json!({"version": 1, "modules": {
            "binary": {"program": rig.root.join("unused.exe"), "enabled": false}
        }})
        .to_string(),
    )
    .unwrap();
    let mut command = rig.command();
    command.args(["doctor", "--json"]);
    let output = doctor_output(command, DOCTOR_LIMIT).await;
    let document = doctor_document(&output, 1);
    assert_eq!(
        document["modules"],
        json!([{
            "id": "binary", "outcome": "no_checks", "findings": 0, "detail": null
        }])
    );
    assert!(document["findings"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["layer"] != "module_program"));

    let mut command = rig.command();
    command.args(["doctor", "--issue"]);
    let output = doctor_output(command, DOCTOR_LIMIT).await;
    assert_exit(&output, 1);
    assert!(text(&output.stdout).ends_with("No module findings to file.\n"));
}

#[tokio::test]
async fn doctor_connection_environment_override_has_no_offer_or_local_log_preview() {
    let rig = DoctorRig::new();
    rig.write_offline_module();
    let connection = rig.root.join("nonexistent-connection.json");
    let mut command = rig.command();
    command
        .env("SUBC_CONNECTION_FILE", &connection)
        .args(["doctor", "--json"]);
    let output = doctor_output(command, DOCTOR_LIMIT).await;
    let document = doctor_document(&output, 1);
    assert_eq!(document["daemon_answered"], false);
    assert_eq!(
        document["connection_override"],
        connection.to_str().unwrap()
    );
    let daemon = only_doctor_finding(&document, &["daemon.not_running", "daemon.unreachable"]);
    assert_eq!(daemon["id"], "daemon.unreachable");
    assert_eq!(
        daemon["evidence"]["override_path"],
        document["connection_override"]
    );
    let module = only_doctor_finding(&document, &["module.daemon_unavailable"]);
    assert_eq!(module["evidence"]["tails"], json!([]));
}

#[test]
fn ckni_with_no_command_is_a_usage_error_not_the_dashboard() {
    let name = if cfg!(windows) { "CKNI.exe" } else { "ckni" };
    let (_dir, mut command) = ckni_command(name);
    let output = command.output().unwrap();
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty(), "stdout: {}", text(&output.stdout));
    assert_eq!(
        text(&output.stderr),
        "ckni: usage: ckni needs a command; it never opens the terminal app. Run ckni --help for the commands.\nRun ckni --help for the commands.\n"
    );
}

#[test]
fn ckni_through_a_link_runs_the_same_program() {
    let (_dir, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
    let output = command.arg("--version").output().unwrap();
    assert_exit(&output, 0);
    let version = ck_command().arg("--version").output().unwrap();
    assert_eq!(text(&output.stdout), text(&version.stdout));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ckni_decoded_refusal_keeps_its_code_and_ck_keeps_its_stderr() {
    use common::scripted_daemon::{ScriptedControlAction, ScriptedControlStep, ScriptedDaemon};
    for ckni in [false, true] {
        let daemon = ScriptedDaemon::start(
            "ckni-refusal",
            vec![ScriptedControlStep {
                expected: ClientControlRequest::SupervisorHealth {},
                action: ScriptedControlAction::Error(subc_protocol::ErrorBody {
                    code: "fed_not_authorized".into(),
                    message: "access denied".into(),
                    detail: None,
                }),
            }],
        )
        .await;
        let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
        if !ckni {
            command = ck_command();
        }
        let output = command
            .arg("--subc")
            .arg(&daemon.connection_file_path)
            .arg("health")
            .output()
            .unwrap();
        assert_exit(&output, 1);
        assert!(output.stdout.is_empty());
        assert_eq!(
            text(&output.stderr),
            if ckni {
                "ckni: fed_not_authorized: access denied\nCheck the refusal above before retrying the command.\n"
            } else {
                "fed_not_authorized — access denied\n"
            }
        );
    }
}

#[test]
fn ckni_parse_errors_are_formatted_even_before_dispatch() {
    let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
    let output = command.arg("--not-a-flag").output().unwrap();
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    assert_eq!(text(&output.stderr), "ckni: usage: unknown flag '--not-a-flag'. Run ck --help.\nRun ckni --help for the commands.\n");
}

#[test]
fn ckni_external_face_passes_ansi_own_json_stderr_and_exit_seven_unchanged() {
    let data = TempDir::new("ckni-external-face");
    let bin = data.join("cortexkit/bin");
    fs::create_dir_all(&bin).unwrap();
    let fixture = cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_external-face-fixture"));
    fs::copy(fixture, bin.join(platform_binary("ck-example-face"))).unwrap();
    for ckni in [false, true] {
        let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
        if !ckni {
            command = ck_command();
        } else {
            command.arg("--json");
        }
        // ck finds external commands in the CortexKit bin folder under the
        // data home: XDG_DATA_HOME on Unix, LOCALAPPDATA on Windows.
        let output = command
            .env("XDG_DATA_HOME", data.path())
            .env("LOCALAPPDATA", data.path())
            .args(["example-face", "--json"])
            .output()
            .unwrap();
        assert_exit(&output, 7);
        assert_eq!(
            output.stdout,
            b"\x1b[31mface\x1b[0m\n{\"schema\":\"face/v9\",\"ok\":true}\n"
        );
        assert_eq!(output.stderr, b"face error\n");
    }
}

#[cfg(windows)]
#[test]
fn external_domain_waits_for_child_exit_after_console_ctrl_c() {
    let data = TempDir::new("ck-external-ctrl-c");
    let bin = data.join("cortexkit/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(
        env!("CARGO_BIN_EXE_external-face-fixture"),
        bin.join(platform_binary("ck-example-face")),
    )
    .unwrap();
    let mut command = ck_command();
    command
        .current_dir(data.path())
        .env("XDG_DATA_HOME", data.path())
        .env("LOCALAPPDATA", data.path())
        .args(["example-face", "wait-for-interrupt"]);
    let mut tty = redirected_terminal::Tty::start(&command);
    tty.expect("face ready for Ctrl-C", 1);
    tty.interrupt();
    // The launcher returns ck's status, not the module's. A premature exit
    // from ck loses both the cleanup line and the module's exit code.
    let (stdout, _) = tty.finish(203);
    assert_eq!(stdout, "face cleanup complete\n");
}

#[cfg(target_os = "linux")]
#[test]
fn ckni_quota_on_a_terminal_matches_piped_ck_without_color() {
    let kit = common::kit::Kit::boot(
        "ckni-quota-pty",
        &[(
            "insula",
            json!({
                "program": env!("CARGO_BIN_EXE_fake-aft-stub"),
                "env": {
                    "FAKE_AFT_MODULE_ID": "insula", "FAKE_AFT_ROLE": "management_surface",
                    "FAKE_AFT_USAGE_GET_FIXTURE": json!([{
                        "provider":"claude", "account":"acct-ops",
                        "usage":{"primary":{"usedPercent":25.0,"windowMinutes":300,"resetsAt":"2020-01-01T05:00:00Z"}}
                    }]).to_string(),
                }
            }),
        )],
    );
    kit.wait_json(
        "quota module live",
        &["--json", "module", "status", "insula"],
        |status| status["module"]["live"] == true,
    );
    let piped = kit.ck(&["quota"]);
    assert_exit(&piped, 0);
    assert!(piped.stderr.is_empty());
    assert!(
        text(&piped.stdout).contains("25%"),
        "{}",
        text(&piped.stdout)
    );
    let (_link, mut command) = ckni_command("ckni");
    common::kit::isolate_client_fully(&mut command, &kit.client_root());
    command
        .env_remove("NO_COLOR")
        .arg("--subc")
        .arg(kit.connection())
        .arg("quota");
    let terminal = upgrade_terminal_output(&command);
    assert_exit(&terminal, 0);
    assert_eq!(terminal.stdout, piped.stdout);
    assert_eq!(terminal.stderr, piped.stderr);
}

#[test]
fn ckni_three_tables_are_selected_through_the_link_and_other_text_is_unchanged() {
    let kit = common::kit::Kit::boot("ckni-tables", &[]);
    for (args, header) in [
        (vec!["health"], "MODULE  HEALTH  SUMMARY"),
        (
            vec!["module", "list"],
            "MODULE  STATUS  HEALTH  PID  UP (s)  RESTARTS  BUILD  PENDING",
        ),
        (vec!["activity"], "TIME (UTC)  SUBJECT  EVENT  BY"),
    ] {
        let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
        common::kit::isolate_client(&mut command, &kit.client_root());
        let output = command
            .arg("--subc")
            .arg(kit.connection())
            .args(args)
            .output()
            .unwrap();
        assert_exit(&output, 0);
        assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
        assert_eq!(text(&output.stdout).trim_end(), header);
    }
    for args in [
        vec!["module", "logs"],
        vec!["routes"],
        vec!["catalog"],
        vec!["module", "rescan", "--dry-run"],
    ] {
        let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
        common::kit::isolate_client(&mut command, &kit.client_root());
        let output = command
            .arg("--subc")
            .arg(kit.connection())
            .args(&args)
            .output()
            .unwrap();
        let ck = kit.ck(&args);
        assert_exit(&output, 0);
        assert_eq!(output.stdout, ck.stdout, "{}", args.join(" "));
        assert_eq!(output.stderr, ck.stderr);
    }
}

#[test]
fn ckni_json_wins_over_each_plain_table_and_versions_the_piped_ck_payload() {
    let kit = common::kit::Kit::boot("ckni-json-tables", &[]);
    // ckni and ck read the module list one after the other. Until the daemon
    // commits its first resource reading the list has no daemon process row
    // and no agent commands, so a pair of reads that straddles that commit
    // differs in shape, not only in live counters.
    wait_for_first_resource_reading(&kit);
    for (args, schema) in [
        (&["health"][..], "ck.health/v1"),
        (&["module", "list"][..], "ck.module.list/v1"),
        (&["activity"][..], "ck.activity/v1"),
    ] {
        let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
        common::kit::isolate_client_fully(&mut command, &kit.client_root());
        let output = command
            .arg("--subc")
            .arg(kit.connection())
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        let mut ck_args = vec!["--json"];
        ck_args.extend_from_slice(args);
        let ck = kit.ck(&ck_args);
        assert_exit(&ck, 0);
        assert_exit(&output, 0);
        assert!(ck.stderr.is_empty(), "{}", text(&ck.stderr));
        assert_eq!(output.stderr, ck.stderr, "--json {}", args.join(" "));
        let mut versioned: Value =
            serde_json::from_slice(&output.stdout).expect("ckni --json prints JSON");
        assert_eq!(
            versioned.as_object_mut().unwrap().remove("schema"),
            Some(json!(schema))
        );
        let mut legacy: Value = serde_json::from_slice(&ck.stdout).unwrap();
        if args == ["module", "list"] {
            // The two requests observe the daemon at different instants. Keep
            // field names and kinds in the comparison, but not live counters,
            // nor the time each reading was measured: a background refresh can
            // commit a newer reading between the two requests.
            for value in [&mut versioned, &mut legacy] {
                for field in ["memory_bytes", "cpu_user_ms", "cpu_system_ms", "swap_bytes"] {
                    if let Some(counter) = value["daemon"]["resources"].get_mut(field) {
                        assert!(counter.is_u64(), "{field} must remain an unsigned counter");
                        *counter = json!("<resource_counters>");
                    }
                }
                mask_measured_at(value);
            }
        }
        if args == ["activity"] {
            assert_eq!(versioned, json!({"entries": legacy}));
        } else {
            assert_eq!(versioned, legacy);
        }
    }
}

/// Waits until `ck --json module list` carries the daemon's first resource
/// reading (a measured daemon row). Every later reading is measured too.
fn wait_for_first_resource_reading(kit: &common::kit::Kit) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let output = kit.ck(&["--json", "module", "list"]);
        assert_exit(&output, 0);
        let list: Value =
            serde_json::from_slice(&output.stdout).expect("ck --json module list prints JSON");
        if list["daemon"].get("measured_at_ms").is_some() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the daemon committed no resource reading within 60 s: {list}"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Replace every `measured_at_ms` in a module-list reply (daemon row, module
/// trees, agent commands) with a placeholder, after checking it is still a
/// millisecond time.
fn mask_measured_at(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, field) in map.iter_mut() {
                if key == "measured_at_ms" {
                    assert!(
                        field.is_u64(),
                        "measured_at_ms must remain a millisecond time"
                    );
                    *field = json!("<measured_at_ms>");
                } else {
                    mask_measured_at(field);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_measured_at),
        _ => {}
    }
}

#[test]
fn ckni_json_rejects_prose_help_and_version_before_discovery() {
    for (args, name) in [
        (vec!["setup", "--dry-run"], "setup"),
        (vec!["upgrade", "--check"], "upgrade"),
        (vec!["daemon", "lint"], "daemon lint"),
        (vec!["--help"], "help"),
        (vec!["module", "--help"], "help"),
        (vec!["--version"], "version"),
        (vec![], "help"),
    ] {
        let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
        let output = command.arg("--json").args(&args).output().unwrap();
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(
            text(&output.stderr),
            format!("ckni: usage: {name} has no JSON form\nRun ckni --help for the commands.\n")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ckni_json_exemptions_keep_probes_and_action_acks_byte_identical() {
    for flag in ["--ck-build-shape", "--ck-cli-face-reserved-names"] {
        let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
        let ckni = command.args(["--json", flag]).output().unwrap();
        let ck = ck_command().args(["--json", flag]).output().unwrap();
        assert_exit(&ckni, 0);
        assert_exit(&ck, 0);
        assert_eq!(ckni.stdout, ck.stdout);
        assert_eq!(ckni.stderr, ck.stderr);
    }
    for args in [
        vec!["restart", "alpha"],
        vec!["restart", "alpha", "--swap"],
        vec!["stop", "alpha"],
        vec!["start", "alpha"],
    ] {
        let steps = || {
            let reply = |expected, response| ScriptedControlStep {
                expected,
                action: ScriptedControlAction::Reply(Box::new(response)),
            };
            let list = || {
                reply(
                    ClientControlRequest::SupervisorList {},
                    ClientControlResponse::SupervisorList {
                        generation: 1,
                        modules: vec![SupervisorEntry::new(
                            "alpha",
                            "starting",
                            true,
                            false,
                            SupervisorHealthStatus::Unknown,
                        )],
                        daemon: Some(serde_json::from_value(json!({"pid": 123, "start_time_ms": 456,
                            "version": "test-version", "resources": {"status": "measured", "cpu_user_ms": 10,
                            "cpu_system_ms": 20, "memory_bytes": 30, "memory_kind": "resident_set"},
                            "cpu_last_hour": {"cpu_ms": 40, "covered_ms": 60_000}})).unwrap()),
                        agent_commands: Some(serde_json::from_value(json!([{"module_id": "alpha",
                            "cpu_ms": 50, "memory_bytes": 60, "process_count": 1, "groups": [],
                            "cpu_last_hour": {"cpu_ms": 70, "covered_ms": 60_000}}])).unwrap()),
                    },
                )
            };
            let request = match args.as_slice() {
                ["restart", "alpha"] => ClientControlRequest::SupervisorRestart {
                    module_id: "alpha".into(),
                    drain_timeout_ms: None,
                },
                ["restart", "alpha", "--swap"] => ClientControlRequest::SupervisorSwap {
                    module_id: "alpha".into(),
                    ready_timeout_ms: None,
                },
                _ => ClientControlRequest::SupervisorSetEnabled {
                    module_id: "alpha".into(),
                    enabled: args[0] == "start",
                },
            };
            let mut steps = vec![];
            if args[0] != "restart" {
                steps.push(list());
            }
            steps.push(reply(
                request,
                ClientControlResponse::SupervisorAck {
                    module_id: "alpha".into(),
                    applied: true,
                },
            ));
            steps.push(list());
            steps
        };
        let daemon = ScriptedDaemon::start_sessions("ckni-ack-json", vec![steps(), steps()]).await;
        let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
        let ckni = command
            .arg("--subc")
            .arg(&daemon.connection_file_path)
            .args(["--json", "module"])
            .args(&args)
            .output()
            .unwrap();
        let ck = ck_command()
            .arg("--subc")
            .arg(&daemon.connection_file_path)
            .args(["--json", "module"])
            .args(&args)
            .output()
            .unwrap();
        assert_exit(&ckni, 0);
        assert_exit(&ck, 0);
        assert_eq!(ckni.stdout, ck.stdout, "{args:?}");
        assert_eq!(ckni.stderr, ck.stderr, "{args:?}");
        let body: Value = serde_json::from_slice(&ckni.stdout).unwrap();
        assert_eq!(body["applied"], true);
        assert!(body.get("schema").is_none());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ck_json_terminal_health_list_and_restart_are_exactly_piped_without_progress() {
    for args in [
        vec!["health"],
        vec!["module", "list"],
        vec!["module", "restart", "alpha"],
    ] {
        let steps = || {
            let reply = |expected, response| ScriptedControlStep {
                expected,
                action: ScriptedControlAction::Reply(Box::new(response)),
            };
            let list = || ClientControlResponse::SupervisorList {
                generation: 1,
                modules: vec![SupervisorEntry::new(
                    "alpha",
                    "starting",
                    true,
                    false,
                    SupervisorHealthStatus::Unknown,
                )],
                daemon: None,
                agent_commands: None,
            };
            match args.as_slice() {
                ["health"] => vec![reply(
                    ClientControlRequest::SupervisorHealth {},
                    ClientControlResponse::SupervisorHealth {
                        generation: 1,
                        modules: vec![],
                    },
                )],
                ["module", "list"] => vec![reply(ClientControlRequest::SupervisorList {}, list())],
                _ => vec![
                    reply(
                        ClientControlRequest::SupervisorRestart {
                            module_id: "alpha".into(),
                            drain_timeout_ms: None,
                        },
                        ClientControlResponse::SupervisorAck {
                            module_id: "alpha".into(),
                            applied: true,
                        },
                    ),
                    reply(ClientControlRequest::SupervisorList {}, list()),
                ],
            }
        };
        let daemon = ScriptedDaemon::start_sessions("ck-json-pty", vec![steps(), steps()]).await;
        let mut command = ck_command();
        command
            .env_remove("NO_COLOR")
            .arg("--subc")
            .arg(&daemon.connection_file_path)
            .arg("--json")
            .args(&args);
        let piped = command.output().unwrap();
        let terminal = upgrade_terminal_output(&command);
        assert_exit(&piped, 0);
        assert_exit(&terminal, 0);
        assert!(piped.stderr.is_empty());
        assert_eq!(terminal.stdout, piped.stdout, "{args:?}");
        assert_eq!(terminal.stderr, piped.stderr, "{args:?}");
        assert!(!terminal.stdout.contains(&0x1b));
        let body: Value = serde_json::from_slice(&terminal.stdout).unwrap();
        assert!(
            body.get("schema").is_none(),
            "ck keeps its existing JSON shape"
        );
        if args.contains(&"restart") {
            assert_eq!(body["applied"], true);
            assert_eq!(
                body["state"], "starting",
                "returns at the ack, not at healthy"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ckni_json_log_follow_versions_each_initial_and_appended_line() {
    use std::io::Write;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let data = TempDir::new("ckni-log-json");
    let logs = data.join("cortexkit/alpha/logs");
    fs::create_dir_all(&logs).unwrap();
    let path = logs.join("alpha.2026-01-01.log");
    fs::write(&path, "2026-01-01T00:00:00.000Z INFO  alpha: initial\n").unwrap();
    let daemon = ScriptedDaemon::start(
        "ckni-log-json",
        vec![ScriptedControlStep {
            expected: ClientControlRequest::SupervisorList {},
            action: ScriptedControlAction::Reply(Box::new(ClientControlResponse::SupervisorList {
                generation: 1,
                modules: vec![scripted_supervisor_entry("alpha", None)],
                daemon: None,
                agent_commands: None,
            })),
        }],
    )
    .await;
    let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
    command
        .env("XDG_DATA_HOME", data.path())
        .arg("--subc")
        .arg(&daemon.connection_file_path)
        .args(["--json", "module", "logs", "alpha", "-f"]);
    let mut command = tokio::process::Command::from(command);
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let initial = timeout(Duration::from_secs(10), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let initial: Value = serde_json::from_str(&initial).expect("one complete object per line");
    assert_eq!(initial["schema"], "ck.module.logs/v1");
    assert!(initial["line"].as_str().unwrap().ends_with("initial"));
    assert!(initial.get("lines").is_none());
    // The follower snapshots the file end after the initial output. Let that
    // snapshot complete before appending the line whose delivery is asserted.
    tokio::time::sleep(Duration::from_millis(500)).await;
    writeln!(
        fs::OpenOptions::new().append(true).open(&path).unwrap(),
        "2026-01-01T00:00:01.000Z INFO  alpha: appended"
    )
    .unwrap();
    let appended = timeout(Duration::from_secs(10), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let appended: Value = serde_json::from_str(&appended).unwrap();
    assert_eq!(appended["schema"], "ck.module.logs/v1");
    assert!(appended["line"].as_str().unwrap().ends_with("appended"));
    child.kill().await.unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert_eq!(text(&output.stderr), "showing 1 of 1 lines\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ckni_json_empty_logs_are_arrays_and_unknown_modules_are_refused() {
    for known in [true, false] {
        let data = TempDir::new("ckni-empty-log-json");
        let daemon = ScriptedDaemon::start(
            "ckni-empty-log-json",
            vec![ScriptedControlStep {
                expected: ClientControlRequest::SupervisorList {},
                action: ScriptedControlAction::Reply(Box::new(
                    ClientControlResponse::SupervisorList {
                        generation: 1,
                        modules: if known {
                            vec![scripted_supervisor_entry("alpha", None)]
                        } else {
                            vec![]
                        },
                        daemon: None,
                        agent_commands: None,
                    },
                )),
            }],
        )
        .await;
        let (_link, mut command) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
        let output = command
            .env("XDG_DATA_HOME", data.path())
            .arg("--subc")
            .arg(&daemon.connection_file_path)
            .args(["--json", "module", "logs", "alpha"])
            .output()
            .unwrap();
        if known {
            assert_exit(&output, 0);
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                json!({"schema":"ck.module.logs/v1","lines":[]})
            );
            assert_eq!(text(&output.stderr), "showing 0 of 0 lines\n");
        } else {
            assert_exit(&output, 1);
            assert!(output.stdout.is_empty());
            assert!(text(&output.stderr)
                .starts_with("ckni: failed: module_id 'alpha' is not supervised\n"));
        }
    }
}

#[test]
fn retired_policy_root_is_refused_without_searching_path_or_listing_help() {
    let data = TempDir::new("ck-removed-policy-root");
    let bin = data.join("cortexkit/bin");
    fs::create_dir_all(&bin).unwrap();
    let fixture = cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_external-face-fixture"));
    fs::copy(fixture, bin.join(platform_binary("ck-policy-root"))).unwrap();
    let command = || {
        let mut command = ck_command();
        command
            .env("XDG_DATA_HOME", data.path())
            .env("LOCALAPPDATA", data.path())
            .env("PATH", &bin);
        command
    };
    for tail in [
        vec!["policy-root"],
        vec!["policy-root", "show"],
        vec!["policy-root", "show", "--help"],
        vec!["policy-root", "set", "--public-key", "00", "--key-id", "00"],
    ] {
        let output = command().args(&tail).output().unwrap();
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty(), "{tail:?}: {output:?}");
        assert!(
            text(&output.stderr).contains("unknown command 'policy-root'"),
            "{tail:?}: {output:?}"
        );
    }
    let help = command().arg("--help").output().unwrap();
    assert_exit(&help, 0);
    assert!(!text(&help.stdout).contains("policy-root"), "{help:?}");

    let topic = command().args(["help", "policy-root"]).output().unwrap();
    assert_exit(&topic, 2);
    assert!(
        text(&topic.stderr).contains("unknown help topic"),
        "{topic:?}"
    );
}

#[test]
fn hidden_cli_face_reserved_names_list_every_builtin_domain() {
    let output = ck_command()
        .arg("--ck-cli-face-reserved-names")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let output_text = text(&output.stdout);
    let names = output_text.lines().collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "activity",
            "app",
            "backup",
            "catalog",
            "config",
            "daemon",
            "doctor",
            "health",
            "help",
            "hub",
            "machine",
            "mcp",
            "module",
            "policy-root",
            "provenance",
            "quota",
            "restore",
            "routes",
            "safety",
            "setup",
            "stack",
            "uninstall",
            "upgrade",
            "window",
        ]
    );
    assert!(output.stderr.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_ck_renders_degraded_module_and_no_updates_byte_for_byte() {
    let server = TestServer::start().await;
    let supervisor = supervisor_with_fast_health(&server);
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        "insula",
        vec![
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
            ("FAKE_AFT_HEALTH_STATUS", "degraded"),
            ("FAKE_AFT_HEALTH_DETAIL", "1 provider failing"),
        ],
    )
    .await;
    wait_for_health_status(
        &server.connection_file_path,
        "insula",
        SupervisorHealthStatus::Degraded,
    )
    .await;
    // Only the module's own connection may remain: the health wait's last
    // connection counts until the daemon reads its close, and the summary
    // below prints the count.
    wait_for_connected_clients(&server, 1).await;

    let cache_dir = TempDir::new("ck-dashboard-current-cache");
    let cache = cache_dir.path().join("update-metadata.json");
    fs::write(
        &cache,
        format!(
            r#"{{"format_version":3,"checked_at_unix_secs":{},"targets":{{}}}}"#,
            now_ms() / 1_000
        ),
    )
    .unwrap();
    let output = ck_command()
        .args(["--subc"])
        .arg(&server.connection_file_path)
        .env("CK_UPDATE_CACHE_PATH", &cache)
        .env(
            "CK_TEST_DASHBOARD_PROBE_TIMEOUT_MS",
            LIVE_DASHBOARD_PROBE_TIMEOUT_MS,
        )
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(
        // Only builds for tests offer these two so far.
        text(&output.stdout).replace(" · connect · disconnect", ""),
        format!(
            "ck {} · service running (pid {}, up unknown, 2 clients)\nmodules: insula degraded (1 provider failing)\nupdates: none\n\ncommands: setup · upgrade · module · health · routes · quota · daemon · doctor\nrun `ck <command>` for its verbs, `ck --help` for everything\n",
            env!("CARGO_PKG_VERSION"),
            std::process::id()
        )
    );

    module.stop().await.unwrap();
}

#[test]
fn bare_ck_degrades_to_domains_when_daemon_is_unreachable() {
    let missing = unique_temp_dir("ck-bare-missing").join("subc-connection.json");
    let output = ck_command()
        .args(["--subc"])
        .arg(&missing)
        .output()
        .unwrap();

    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with(&format!(
            "ck {} · service stopped",
            env!("CARGO_PKG_VERSION")
        )),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains(&missing.display().to_string()),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("updates: unknown (could not reach cortexkit.io)"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("commands:"), "stdout:\n{stdout}");
    assert!(stdout.contains("module"), "stdout:\n{stdout}");
    assert!(stdout.contains("next:"), "stdout:\n{stdout}");
}

#[test]
fn bare_ck_hanging_release_source_uses_stale_cache_within_the_refresh_budget() {
    let temp = TempDir::new("ck-update-timeout");
    let cache_path = temp.path().join("update-metadata.json");
    fs::write(
        &cache_path,
        r#"{"format_version":3,"checked_at_unix_secs":0,"targets":{}}"#,
    )
    .unwrap();

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let source_address = listener.local_addr().unwrap();
    let source_base = format!("http://{source_address}");
    let (release_done_tx, release_done_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0_u8; 1024];
        let _ = std::io::Read::read(&mut stream, &mut request);
        let _ = release_done_rx.recv_timeout(Duration::from_secs(90));
    });

    let missing = temp.path().join("subc-connection.json");
    let started = std::time::Instant::now();
    let output = ck_command()
        .args(["--subc"])
        .arg(&missing)
        .env("CK_UPDATE_CACHE_PATH", &cache_path)
        .env("CK_RELEASE_INDEX_URL", format!("{source_base}/index.json"))
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    let _ = release_done_tx.send(());
    // A ck that ends before its downloader has started takes that downloader with
    // it, and then nobody ever connects. Connect here, so the server can't wait forever.
    let _ = std::net::TcpStream::connect(source_address);
    server.join().unwrap();

    assert_exit(&output, 0);
    // Discriminating margin, not a latency SLO: a ck that BLOCKS on the hanging
    // source cannot return before the server's 90s hold releases, while an
    // unblocked ck is back in about a second on unix. On Windows the refresh
    // budget starts only after powershell.exe has started, which has been
    // measured at 5s on a VM and 22s on a loaded hosted runner, so the bound
    // sits far above that and far below the hold.
    assert!(
        elapsed < Duration::from_secs(45),
        "bare ck exceeded its bounded refresh envelope: {elapsed:?}"
    );
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("updates: unknown (could not reach cortexkit.io)"),
        "stdout:\n{stdout}"
    );
}

/// The downloader inherits `ck`'s output handles, so one that outlives `ck` makes
/// everybody who reads that output wait. The stand-in never looks at its deadline,
/// like a `powershell.exe` that is still starting.
#[cfg(windows)]
#[test]
fn bare_ck_takes_a_downloader_that_is_still_starting_with_it() {
    let temp = TempDir::new("ck-slow-downloader");
    let cache_path = temp.path().join("update-metadata.json");
    fs::write(
        &cache_path,
        r#"{"format_version":3,"checked_at_unix_secs":0,"targets":{}}"#,
    )
    .unwrap();
    // The stand-in notes its start in the home folder, so the test knows it ran.
    let home = temp.path().join("home");
    fs::create_dir(&home).unwrap();
    fs::write(home.join("count-app-starts"), "").unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_ck-under-test"));
    isolate_ck_command(&mut command);
    let started = std::time::Instant::now();
    let output = command
        .args(["--subc"])
        .arg(temp.path().join("subc-connection.json"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("CK_UPDATE_CACHE_PATH", &cache_path)
        .env("CK_RELEASE_INDEX_URL", "http://127.0.0.1:9/index.json")
        .env(
            "CK_TEST_POWERSHELL",
            env!("CARGO_BIN_EXE_parked-app-fixture"),
        )
        // Long enough for the stand-in to start on a busy runner.
        .env("CK_TEST_BARE_REFRESH_BUDGET_MS", "15000")
        .output()
        .unwrap();
    let elapsed = started.elapsed();

    assert_exit(&output, 0);
    assert_eq!(
        fs::read_to_string(home.join("count-app-starts")).unwrap(),
        "started\n",
        "the stand-in for powershell.exe must have run"
    );
    // The stand-in sleeps for 60 seconds.
    assert!(
        elapsed < Duration::from_secs(45),
        "the reader of ck's output waited for its downloader: {elapsed:?}"
    );
}

fn serve_index(body: &[u8], signature_header: Option<&str>) -> String {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let body = body.to_vec();
    let signature_header = signature_header.map(str::to_string);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut request = [0_u8; 2048];
            let _ = std::io::Read::read(&mut stream, &mut request);
            let mut header = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
                body.len()
            );
            if let Some(signature) = &signature_header {
                header.push_str(&format!("X-CortexKit-Signature-Ed25519: {signature}\r\n"));
            }
            header.push_str("\r\n");
            let _ = std::io::Write::write_all(&mut stream, header.as_bytes());
            let _ = std::io::Write::write_all(&mut stream, &body);
        }
    });
    format!("http://{addr}/index.json")
}

fn fixture_index_body() -> Vec<u8> {
    format!(
        r#"{{"schema":1,"channel":"alpha","generated_at_ms":{},"components":{{"core":{{"release":"subc-core-v{}","version":"{}","assets":{{}}}}}}}}"#,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
        env!("CARGO_PKG_VERSION"),
        env!("CARGO_PKG_VERSION"),
    )
    .into_bytes()
}

/// RFC 8032 test-key signature over `{{"schema":1}}` — valid Ed25519, wrong key.
const FOREIGN_SIGNATURE: &str =
    "fjYZ87Tka7M+yJ+lmjD7vjSjflypCGi2KIvmSktgssO79FN8/mntGhobmTCwYDeQRAEAu7oDdv7zrAkI9N9uDA==";

/// A bare `ck setup --dry-run` for the index-refusal tests. The host's own
/// service manager answers for the real user regardless of HOME (launchd
/// knows the developer's daemon), so the runtime is faked the same way the
/// fixtures do; otherwise the refusal under test is masked by a registry
/// read against whatever daemon the developer happens to be running.
fn bare_setup_dry_run(index_url: &str) -> Command {
    let mut command = ck_command();
    command
        .args(["setup", "--dry-run"])
        .env("CK_RELEASE_INDEX_URL", index_url)
        .env("CK_TEST_SETUP_CONTROL_OK", "1")
        .env("CK_TEST_SETUP_MODULES", "")
        .env("SUBC_CONNECTION_FILE", "/nonexistent/subc-connection.json");
    command
}

#[test]
fn setup_dry_run_refuses_when_the_signature_header_is_stripped() {
    let url = serve_index(&fixture_index_body(), None);
    let output = bare_setup_dry_run(&url).output().unwrap();
    assert_ne!(output.status.code(), Some(0), "stripped header must refuse");
    let combined = format!("{}{}", text(&output.stdout), text(&output.stderr));
    assert!(
        combined.contains("index_signature_invalid"),
        "stdout+stderr:\n{combined}"
    );
    assert!(
        !combined.contains("setup plan:"),
        "stripped header must plan nothing:\n{combined}"
    );
}

#[test]
fn production_ck_ignores_the_test_release_index_key() {
    // The shipped `ck` target, run as `ckdev-ck` like every test process.
    let production = cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_ck"));
    let shape = cortexkit_test_support::dev_command(&production)
        .arg("--ck-build-shape")
        .output()
        .expect("production ck build shape");
    let shape = String::from_utf8_lossy(&shape.stdout);
    if shape.trim() == "test-support: on" {
        eprintln!(
            "skipping production-key control: {} was built with test-support for this invocation",
            production.display()
        );
        return;
    }
    assert_eq!(
        shape.trim(),
        "test-support: off",
        "production ck returned an unknown build shape: {shape:?}"
    );

    let index = serve_signed_index(|base| setup_index(base, None));
    let temp = TempDir::new("production-ck-release-key");
    let home = temp.path().join("home");
    let data_home = home.join(".local").join("share");
    let config_home = home.join(".config");
    let tools = temp.path().join("tools");
    fs::create_dir_all(&tools).expect("service-manager fixture directory");
    // The service manager must answer "registered but not running" so setup
    // skips the live-module probe and reaches the release-index check. On
    // macOS that is a successful `launchctl print` whose output lacks
    // `state = running`; on Linux liveness is `systemctl --user is-active`
    // SUCCEEDING, so the fixture has to fail that verb (3 = inactive) while
    // still succeeding for `is-enabled`. A plain `exit 0` reads as a live
    // daemon on Linux and sends setup to `ck module list` against no daemon.
    write_executable(
        &tools.join(service_manager_program()),
        "#!/bin/sh\ncase \"$*\" in *is-active*) exit 3;; esac\nexit 0\n",
    );
    let path = std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .expect("fixture PATH");
    let output = cortexkit_test_support::dev_command(&production)
        .args(["setup", "--dry-run"])
        .env("CK_RELEASE_INDEX_URL", &index.url)
        .env("CK_TEST_RELEASE_INDEX_PUBKEY", &index.public_key)
        .env(
            "CK_UPDATE_CACHE_PATH",
            temp.path().join("update-metadata.json"),
        )
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("LOCALAPPDATA", &data_home)
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("PATH", path)
        .env("SUBC_CONNECTION_FILE", home.join("no-daemon.json"))
        .output()
        .expect("production ck launches");

    assert_ne!(output.status.code(), Some(0), "foreign key must refuse");
    let combined = format!("{}{}", text(&output.stdout), text(&output.stderr));
    assert!(
        combined.contains("index_signature_invalid"),
        "stdout+stderr:\n{combined}"
    );
}

#[test]
fn setup_dry_run_refuses_a_test_key_signature_against_the_embedded_key() {
    let url = serve_index(&fixture_index_body(), Some(FOREIGN_SIGNATURE));
    let output = bare_setup_dry_run(&url).output().unwrap();
    assert_ne!(
        output.status.code(),
        Some(0),
        "foreign signature must refuse"
    );
    let combined = format!("{}{}", text(&output.stdout), text(&output.stderr));
    assert!(
        combined.contains("index_signature_invalid"),
        "stdout+stderr:\n{combined}"
    );
}

struct SetupFixture {
    _root: TempDir,
    home: PathBuf,
    data_home: PathBuf,
    config_home: PathBuf,
    tools: PathBuf,
}

impl SetupFixture {
    fn installed(name: &str) -> Self {
        Self::new(name, true)
    }

    // Used only by the setup-apply tests, which are gated off Windows above.
    #[cfg(not(windows))]
    fn fresh(name: &str) -> Self {
        Self::new(name, false)
    }

    fn new(name: &str, installed: bool) -> Self {
        let root = TempDir::new(name);
        let home = root.path().join("home");
        let data_home = home.join(".local").join("share");
        let config_home = home.join(".config");
        let cortexkit = data_home.join("cortexkit");
        let bin = cortexkit.join("bin");
        let config = config_home.join("cortexkit").join("subc.jsonc");
        let tools = root.path().join("tools");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&tools).unwrap();
        write_executable(
            &tools.join(service_manager_program()),
            service_manager_script(),
        );
        #[cfg(target_os = "macos")]
        write_bundle_verifier_tools(&tools);

        if installed {
            let binaries = [
                ("core", "ck-subc"),
                ("core", "ck-subc-mcp"),
                ("core", "ck-script-runner-bun"),
                ("core", "ck-script-runner-python"),
                ("core", "ck-nats-engine"),
                ("core", "ck-nats-server"),
                ("core", "ck-bus"),
                ("aft", "ck-aft"),
                ("claustrum", "ck-claustrum"),
                ("claustrum", "ck-auth"),
                ("account", "ck-account"),
                ("insula", "ck-insula"),
            ];
            let mut mutations = binaries
                .iter()
                .map(|(component, binary)| {
                    let path = fixture_binary_path(&bin, binary);
                    if cfg!(target_os = "macos") && *binary == "ck-subc" {
                        write_fixture_daemon(&bin, "0.17.9");
                    } else if matches!(*binary, "ck-auth" | "ck-bus") {
                        common::copy_executable(
                            Path::new(env!("CARGO_BIN_EXE_vault-cli-fixture")),
                            &path,
                        );
                    } else {
                        fs::write(&path, binary).unwrap();
                    }
                    json!({
                        "kind": "managed-binary",
                        "path": path,
                        "component": component,
                    })
                })
                .collect::<Vec<_>>();
            let nats = cortexkit.join("nats");
            fs::create_dir_all(&nats).unwrap();
            fs::write(nats.join("operator.jwt"), b"fixture operator JWT").unwrap();
            mutations.push(json!({
                "kind": "bus-trust", "path": nats, "state": "applied",
                "root_pub": "78".repeat(32), "signer_pub": public_half(SIGNER_ID),
                "sysaccount_pub": public_half(SYSACCOUNT_ID), "activation_pending": false,
            }));
            mutations.push(json!({
                "kind": "runtime-definition",
                "path": runtime_definition(&home),
            }));
            let connection = root
                .path()
                .join("runtime")
                .join(subc_transport::connection_file::CONNECTION_FILE_NAME);
            fs::create_dir_all(config.parent().unwrap()).unwrap();
            fs::write(
                &config,
                serde_json::to_string_pretty(&json!({
                    "version": 1,
                    "storage": {"backend": "sqlite"},
                    "modules": {
                        "subc-mcp": {
                            "program": bin.join(platform_binary("ck-subc-mcp")),
                            "args": ["module"],
                            "registration_channel": true,
                            "reserved": true,
                        },
                        "aft": installed_entry(&bin, "ck-aft"),
                        "claustrum": installed_entry(&bin, "ck-claustrum"),
                        "ckbus": {"program": bin.join(platform_binary("ck-bus")), "args": [],
                            "env": bus_env(&nats), "registration_channel": true, "reserved": true, "enabled": true},
                        "nats-server": {"program": bin.join(platform_binary("ck-nats-server")),
                            "args": ["-c", nats.join("server.conf").to_str().unwrap(), "--subc", connection.to_str().unwrap()],
                            "protocol": "subc", "health": {"cadence_ms": 30000, "deadline_ms": 5000},
                            "registration_channel": true, "reserved": true, "enabled": true},
                        "nats-hub": fixture_hub_entry(&bin, &cortexkit),
                        "insula": installed_entry(&bin, "ck-insula"),
                    },
                }))
                .unwrap(),
            )
            .unwrap();
            fs::create_dir_all(&cortexkit).unwrap();
            let inventory = json!({
                "schema_version": 1,
                "platform": host_target(),
                "mutations": mutations,
            });
            fs::write(
                cortexkit.join("installer-manifest.json"),
                format!("{}\n", subc_jsonc::to_string_pretty_sorted(&inventory)),
            )
            .unwrap();
        }

        let fixture = Self {
            _root: root,
            home,
            data_home,
            config_home,
            tools,
        };
        #[cfg(target_os = "linux")]
        fixture.stub_loginctl(true);
        if installed {
            fixture.write_runtime_definition(false);
        }
        fixture
    }

    #[cfg(target_os = "linux")]
    fn stub_loginctl(&self, linger_enabled: bool) {
        let linger = if linger_enabled { "yes" } else { "no" };
        write_executable(
            &self.tools.join("loginctl"),
            &format!("#!/bin/sh\necho 'Linger={linger}'\n"),
        );
    }

    fn write_runtime_definition(&self, outdated: bool) {
        Self::write_runtime_definition_at(&self.home, &self.data_home.join("cortexkit"), outdated);
    }

    fn write_runtime_definition_at(home: &Path, cortexkit: &Path, outdated: bool) {
        Self::write_runtime_definition_to(&runtime_definition(home), cortexkit, outdated);
    }

    fn write_runtime_definition_to(path: &Path, cortexkit: &Path, outdated: bool) {
        // Each component needs its own join: a slash embedded in a component
        // survives Windows stringification, unlike the inventory's separators.
        let daemon = fixture_binary_path(&cortexkit.join("bin"), "ck-subc");
        let raw = daemon.to_string_lossy();
        let escape_xml = |text: &str| {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\'', "&apos;")
        };
        let xml = escape_xml(&raw);
        // Setup pins the daemon's config store beside bin/ in every definition.
        let store = cortexkit.join("config-store");
        #[cfg(windows)]
        let store = std::path::absolute(store).unwrap();
        let raw_store = store.to_string_lossy();
        let store_xml = escape_xml(&raw_store);
        let definition = if cfg!(target_os = "macos") {
            let recovery = if outdated {
                ""
            } else {
                "<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict><key>ThrottleInterval</key><integer>10</integer>"
            };
            format!("<plist version=\"1.0\"><dict><key>Label</key><string>cortexkit.subc</string><key>ProgramArguments</key><array><string>{xml}</string><string>--config-store-root</string><string>{store_xml}</string></array><key>RunAtLoad</key><true/>{recovery}<key>ExitTimeOut</key><integer>35</integer></dict></plist>")
        } else if cfg!(windows) {
            let user = format!(
                "{}\\{}",
                std::env::var("USERDOMAIN").unwrap_or_default(),
                std::env::var("USERNAME").unwrap_or_default()
            )
            .replace('&', "&amp;");
            let recovery = if outdated {
                ""
            } else {
                "<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><StartWhenAvailable>true</StartWhenAvailable><RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable><WakeToRun>false</WakeToRun><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><RestartOnFailure><Interval>PT1M</Interval><Count>255</Count></RestartOnFailure></Settings>"
            };
            format!("<Task version=\"1.4\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\"><RegistrationInfo><URI>\\CortexKit\\subc-daemon</URI></RegistrationInfo><Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers><Principals><Principal id=\"Author\"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>{recovery}<Actions Context=\"Author\"><Exec><Command>{xml}</Command><Arguments>--config-store-root &quot;{store_xml}&quot;</Arguments></Exec></Actions></Task>")
        } else {
            let systemd = |text: &str| {
                text.replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('%', "%%")
                    .replace('$', "$$")
            };
            let daemon = systemd(&raw);
            let store = systemd(&raw_store);
            let timeout = if outdated { "" } else { "TimeoutStopSec=35\n" };
            format!("[Unit]\nDescription=CortexKit subconscious daemon\n[Service]\nExecStart=\"{daemon}\" --config-store-root \"{store}\"\nRestart=on-failure\nDelegate=yes\nDelegateSubgroup=daemon\nKillMode=mixed\n{timeout}[Install]\nWantedBy=default.target\n")
        };
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, definition).unwrap();
    }

    fn command(&self, index: &SignedIndex, args: &[&str]) -> Command {
        #[cfg(unix)]
        let command = direct_ck_command();
        #[cfg(not(unix))]
        let command = ck_command();
        self.command_from(command, index, args)
    }

    #[cfg(unix)]
    fn command_direct(&self, index: &SignedIndex, args: &[&str]) -> Command {
        self.command_from(direct_ck_command(), index, args)
    }

    fn command_from(&self, mut command: Command, index: &SignedIndex, args: &[&str]) -> Command {
        #[cfg(target_os = "macos")]
        fs::create_dir_all(self.home.join("Applications")).unwrap();
        let path = std::env::join_paths(std::iter::once(self.tools.clone()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        command
            .args(args)
            .env("HOME", &self.home)
            .env("CK_TEST_MACOS_APPLICATIONS", self.home.join("Applications"))
            .env("USERPROFILE", &self.home)
            .env("LOCALAPPDATA", &self.data_home)
            .env("APPDATA", self.home.join("AppData").join("Roaming"))
            .env("CK_TEST_USER_PATH_FILE", self.home.join("user-path.json"))
            // Test bundles are signed without a certificate.
            .env(
                "CK_TEST_MACOS_APP_REQUIREMENT",
                "identifier \"io.cortexkit.alfonso.desktop\"",
            )
            .env("XDG_DATA_HOME", &self.data_home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", self._root.path().join("runtime"))
            .env("PATH", path)
            // Daemon discovery falls back to the system temp directory, which
            // is outside this fixture's HOME: without the fence a setup path
            // that reaches for a daemon finds the developer's live one and
            // passes here while failing on a runner with no daemon.
            .env("SUBC_CONNECTION_FILE", self.home.join("no-daemon.json"))
            // Don't wait ten seconds for a service that isn't there. A test
            // that has one removes this again.
            .env("CK_TEST_SERVICE_WAIT_MS", "200")
            .env("CK_RELEASE_INDEX_URL", &index.url)
            .env("CK_TEST_RELEASE_INDEX_PUBKEY", &index.public_key)
            // Copied launchers skip the usual CLI isolation. Most fixture
            // releases omit the menu; desktop tests opt in explicitly.
            .env("CK_TEST_NO_DESKTOP_SESSION", "1")
            // Whether the computer that runs the tests has the driver must not
            // change what setup downloads here.
            .env("CK_TEST_NVIDIA_DRIVER", "absent")
            .env("CK_TEST_SETUP_CONTROL_OK", "1")
            .env("CK_TEST_SETUP_MODULES", "aft,claustrum,insula");
        if args.first() == Some(&"setup")
            && !args.iter().any(|arg| {
                matches!(
                    *arg,
                    "--first-computer"
                        | "--add-computer"
                        | "--stream"
                        | "--dry-run"
                        | "--uninstall"
                        | "share-keys"
                        | "join"
                        | "operator-prompt"
                )
            })
        {
            command.arg("--first-computer");
        }
        if !runtime_definition(&self.home).exists() {
            command.env("CK_TEST_SETUP_RUNTIME_MISSING", "1");
        }
        command
    }

    #[cfg(unix)]
    fn command_with_zero_umask(&self, index: &SignedIndex, args: &[&str]) -> Command {
        let child = self.command_direct(index, args);
        let mut command = Command::new(env!("CARGO_BIN_EXE_mode-umask-helper"));
        command.arg(child.get_program()).args(child.get_args());
        for (key, value) in child.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        command
    }
}

fn fixture_hub_entry(bin: &Path, data: &Path) -> Value {
    json!({
        "program": bin.join(platform_binary("ck-nats-server")),
        "args": ["-c", data.join("nats-hub").join("server.conf")],
        "protocol": "subc", "registration_channel": true, "reserved": true, "enabled": true,
    })
}

fn assert_setup_maintenance_summary(output: &Output) {
    let stdout = text(&output.stdout);
    for expected in [
        "CortexKit setup\n",
        "CortexKit",
        "Credential Vault",
        "CortexKit account",
        "Done. 2 of 3 parts are installed and healthy.",
        "the main computer isn't ready yet: Connected Devices did not answer. Run `ck callosum hub set self` later.",
        if cfg!(windows) {
            r"Your settings file is at ~\.config\cortexkit\subc.jsonc."
        } else {
            "Your settings file is at ~/.config/cortexkit/subc.jsonc."
        },
    ] {
        assert!(stdout.contains(expected), "missing {expected:?}:\n{stdout}");
    }
    assert!(!stdout.contains("  outcome: no-op:"), "{stdout}");
    assert!(!stdout.contains("proposed configuration diff:"), "{stdout}");
    assert!(stdout
        .lines()
        .last()
        .is_some_and(|line| line.starts_with("Details: ")));
}

const UPGRADE_MAINTENANCE_PREFIX: &str = "Connection between your computers: nothing changed\nChecking access to the message bus keys.\nMessage bus keys: nothing changed\n";

/// Default setup leaves key-store selection to the vault on every platform.
fn installed_entry(bin: &Path, program: &str) -> Value {
    json!({
        "program": bin.join(platform_binary(program)),
        "registration_channel": true,
        "reserved": true,
    })
}

struct SignedIndex {
    url: String,
    public_key: String,
    body: Vec<u8>,
    signature: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    // Ends the server with its test. Otherwise every test's archives stay in memory
    // until the last test of this program is done.
    _server: ServerStop,
}

struct ServerStop {
    address: std::net::SocketAddr,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for ServerStop {
    fn drop(&mut self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        // Wakes the server, which looks at the flag before it answers.
        let _ = std::net::TcpStream::connect(self.address);
    }
}

fn serve_signed_index(
    build: impl FnOnce(&str) -> (Value, BTreeMap<String, Vec<u8>>),
) -> SignedIndex {
    serve_signed_index_after(Duration::ZERO, build)
}

fn serve_signed_index_after(
    index_delay: Duration,
    build: impl FnOnce(&str) -> (Value, BTreeMap<String, Vec<u8>>),
) -> SignedIndex {
    serve_signed_index_versions(index_delay, build, None)
}

fn serve_signed_index_versions(
    index_delay: Duration,
    build: impl FnOnce(&str) -> (Value, BTreeMap<String, Vec<u8>>),
    second: Option<Value>,
) -> SignedIndex {
    serve_signed_index_observed(index_delay, |base| (build(base), second), |_| {})
}

type FixtureRelease = (Value, BTreeMap<String, Vec<u8>>);

/// Before an asset's path: what the server sends for its first request only.
const FIRST_ANSWER: &str = "first:";

fn serve_signed_index_observed(
    index_delay: Duration,
    build: impl FnOnce(&str) -> (FixtureRelease, Option<Value>),
    observe: impl FnMut(&str) + Send + 'static,
) -> SignedIndex {
    serve_signed_index_switch(index_delay, build, observe, None)
}

fn serve_signed_index_switch(
    index_delay: Duration,
    build: impl FnOnce(&str) -> (FixtureRelease, Option<Value>),
    observe: impl FnMut(&str) + Send + 'static,
    newer_after: Option<&'static str>,
) -> SignedIndex {
    serve_index_with_signatures(index_delay, build, observe, newer_after, false)
}

fn serve_index_with_signatures(
    index_delay: Duration,
    build: impl FnOnce(&str) -> (FixtureRelease, Option<Value>),
    mut observe: impl FnMut(&str) + Send + 'static,
    newer_after: Option<&'static str>,
    only_next_is_trusted: bool,
) -> SignedIndex {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let ((document, assets), second) = build(&base);
    let body = serde_json::to_vec(&document).unwrap();
    let signing = SigningKey::from_bytes(&[0x42; 32]);
    let signature =
        base64::engine::general_purpose::STANDARD.encode(signing.sign(&body).to_bytes());
    let second = second.map(|document| {
        let body = serde_json::to_vec(&document).unwrap();
        let signature =
            base64::engine::general_purpose::STANDARD.encode(signing.sign(&body).to_bytes());
        (body, signature)
    });
    let public_key = base64::engine::general_purpose::STANDARD.encode(signing.verifying_key());
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let served_requests = requests.clone();
    let served_body = body.clone();
    let served_signature = signature.clone();
    let foreign = SigningKey::from_bytes(&[0x43; 32]);
    let server = ServerStop {
        address,
        stopped: Default::default(),
    };
    let stopped = server.stopped.clone();
    std::thread::spawn(move || {
        let mut newer = false;
        let mut assets = assets;
        for stream in listener.incoming() {
            if stopped.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut request = [0_u8; 4096];
            let read = std::io::Read::read(&mut stream, &mut request).unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..read]);
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            served_requests.lock().unwrap().push(path.to_string());
            observe(path);
            if newer_after == Some(path) {
                newer = true;
            }
            // What the first request for this file gets instead.
            let first = assets.remove(&format!("{FIRST_ANSWER}{path}"));
            let (response, signature_header) = if path == "/index.json" {
                if !index_delay.is_zero() {
                    std::thread::sleep(index_delay);
                }
                let alternate = newer.then_some(second.as_ref()).flatten();
                newer |= newer_after.is_none();
                let (body, signature) = alternate
                    .map_or((&served_body, &served_signature), |(body, signature)| {
                        (body, signature)
                    });
                (body, Some(signature.as_str()))
            } else if let Some(asset) = first.as_ref().or_else(|| assets.get(path)) {
                (asset, None)
            } else {
                let response = b"not found".to_vec();
                let header = format!(
                    "HTTP/1.1 404 Not Found\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    response.len()
                );
                let _ = std::io::Write::write_all(&mut stream, header.as_bytes());
                let _ = std::io::Write::write_all(&mut stream, &response);
                continue;
            };
            let mut header = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n",
                response.len()
            );
            if let Some(signature) = signature_header {
                if only_next_is_trusted {
                    let primary = base64::engine::general_purpose::STANDARD
                        .encode(foreign.sign(response).to_bytes());
                    header.push_str(&format!("X-CortexKit-Signature-Ed25519: {primary}\r\nX-CortexKit-Next-Signature-Ed25519: {signature}\r\n"));
                } else {
                    header.push_str(&format!("X-CortexKit-Signature-Ed25519: {signature}\r\n"));
                }
            }
            header.push_str("\r\n");
            let _ = std::io::Write::write_all(&mut stream, header.as_bytes());
            let _ = std::io::Write::write_all(&mut stream, response);
        }
    });
    SignedIndex {
        url: format!("{base}/index.json"),
        public_key,
        body,
        signature,
        requests,
        _server: server,
    }
}

#[cfg(unix)]
fn nats_fixture_archives(fixture: &SetupFixture) -> (Vec<u8>, Vec<u8>) {
    (
        fixture_archive(
            fixture._root.path(),
            "ck-nats-engine",
            "ck-nats-engine 0.1.1",
            0,
        ),
        fixture_archive(
            fixture._root.path(),
            "ck-nats-server",
            "ck-nats-server 0.1.1",
            0,
        ),
    )
}

fn setup_index(base: &str, mc_archive: Option<&[u8]>) -> (Value, BTreeMap<String, Vec<u8>>) {
    let target = host_target();
    let dummy = fixture_asset(format!("{base}/unused.zip"), "00".repeat(32), 1, None);
    let mut assets = BTreeMap::new();
    let bus = message_bus_fixture_asset(base, &mut assets, "ck-bus");
    let mut components = serde_json::Map::new();
    components.insert(
        "core".to_string(),
        index_component(
            "subc-core-v0.17.9",
            Some("0.17.9"),
            &target,
            [
                ("ck-subc", dummy.clone()),
                ("ck-subc-mcp", dummy.clone()),
                ("ck-script-runner-bun", dummy.clone()),
                ("ck-script-runner-python", dummy.clone()),
                ("ck-nats-engine", dummy.clone()),
                ("ck-nats-server", dummy.clone()),
                ("ck-bus", bus),
            ],
        ),
    );
    components.insert(
        "claustrum".to_string(),
        index_component(
            &format!("claustrum-v{VAULT_VERSION}"),
            Some(VAULT_VERSION),
            &target,
            [("ck-claustrum", dummy.clone()), ("ck-auth", dummy)],
        ),
    );
    components.insert(
        "account".to_string(),
        account_fixture_release(base, &mut assets, &target),
    );
    components.insert(
        "synapse".to_string(),
        json!({"release": "v0.1.0", "version": "0.1.0", "assets": {}}),
    );
    if let Some(archive) = mc_archive {
        let path = "/ck-mc.zip";
        components.insert(
            "mc".to_string(),
            index_component(
                "ck-mc-alpha.22464bf2",
                None,
                &target,
                [(
                    "ck-mc",
                    fixture_asset(
                        format!("{base}{path}"),
                        sha256_hex(archive),
                        archive.len() as u64,
                        Some("ck-mc-alpha.22464bf2"),
                    ),
                )],
            ),
        );
        assets.insert(path.to_string(), archive.to_vec());
    }
    (
        json!({
            "schema": 1,
            "channel": "alpha",
            "generated_at_ms": now_ms(),
            "components": components,
        }),
        assets,
    )
}

fn setup_stack_index(base: &str) -> (Value, BTreeMap<String, Vec<u8>>) {
    use subc_core::setup::{component_binaries_for_target, AlphaTarget, Component};

    let (mut index, blobs) = setup_index(base, None);
    let target_name = host_target();
    let target = AlphaTarget::ALL
        .into_iter()
        .find(|target| target.label() == target_name)
        .unwrap();
    let fixture = |name| fixture_asset(format!("{base}/{name}.zip"), "12".repeat(32), 100, None);
    for component in Component::ALL {
        if matches!(component, Component::Core | Component::Claustrum) {
            continue;
        }
        let binaries = match component {
            Component::Callosum => &["ck-callosum"],
            Component::Thalamus => &["ck-thalamus-harness"],
            Component::Prefrontal => &["ck-prefrontal"],
            Component::Occipital => &["ck-occipital"],
            Component::Colliculus => &["ck-colliculus"],
            Component::Engram => &["ck-engram"],
            _ => component_binaries_for_target(component, target),
        };
        let assets = binaries
            .iter()
            .map(|&name| (name.to_owned(), fixture(name)))
            .collect::<serde_json::Map<_, _>>();
        index["components"][component.label()] =
            index_component("v0.1.0", Some("0.1.0"), &target_name, []);
        index["components"][component.label()]["assets"][&target_name] = Value::Object(assets);
    }
    index["components"]["plexus"]["assets"][&target_name]["ck-plexus-catalog"] =
        fixture("ck-plexus-catalog");
    if target == AlphaTarget::DarwinArm64 {
        index["components"]["cerebellum"]["assets"][&target_name]["ck-cerebellum-extension"] =
            fixture("ck-cerebellum-extension");
    }
    (index, blobs)
}

fn index_component<const N: usize>(
    release: &str,
    version: Option<&str>,
    target: &str,
    assets: [(&str, Value); N],
) -> Value {
    let binaries = assets
        .into_iter()
        .map(|(name, asset)| (name.to_string(), asset))
        .collect::<serde_json::Map<_, _>>();
    let mut targets = serde_json::Map::new();
    targets.insert(target.to_string(), Value::Object(binaries));
    json!({
        "release": release,
        "version": version,
        "assets": targets,
    })
}

fn fixture_asset(url: String, sha256: String, bytes: u64, reports: Option<&str>) -> Value {
    json!({"url": url, "sha256": sha256, "bytes": bytes, "reports": reports})
}

#[cfg(unix)]
fn thalamus_fixture_archive() -> Vec<u8> {
    stored_zip(&[
        (
            "ck-thalamus-harness",
            b"#!/bin/sh\necho 'ck-thalamus-harness 0.1.0'\n",
        ),
        ("opencode2-plugin/thalamus/index.ts", b"export {}"),
        ("pi-extension/thalamus/index.ts", b"export {}"),
        ("claude-code-plugin/thalamus/plugin.json", b"{}"),
    ])
}

fn message_bus_fixture_archive(binary: &str) -> (Vec<u8>, String) {
    let executable = fs::read(env!("CARGO_BIN_EXE_vault-cli-fixture")).unwrap();
    let archive = stored_zip(&[(&platform_binary(binary), &executable)]);
    let digest = sha256_hex(&archive);
    (archive, digest)
}

fn account_fixture_release(
    base: &str,
    assets: &mut BTreeMap<String, Vec<u8>>,
    target: &str,
) -> Value {
    let path = format!("/ck-account-{target}.zip");
    let archive = stored_zip(&[(&platform_binary("ck-account"), b"#!/bin/sh\ncase \"$1\" in\n  --version) echo 'ck-account 0.1.0';;\n  --ck-domain) echo 'Manage the CortexKit account';;\n  *) printf '%s\\n' \"$@\";;\nesac\n")]);
    let asset = fixture_asset(
        format!("{base}{path}"),
        sha256_hex(&archive),
        archive.len() as u64,
        Some("0.1.0"),
    );
    assets.insert(path, archive);
    index_component("v0.1.0", Some("0.1.0"), target, [("ck-account", asset)])
}

fn bus_fixture_archive() -> &'static (Vec<u8>, String) {
    static ARCHIVE: std::sync::OnceLock<(Vec<u8>, String)> = std::sync::OnceLock::new();
    ARCHIVE.get_or_init(|| message_bus_fixture_archive("ck-bus"))
}

fn message_bus_fixture_asset(
    base: &str,
    assets: &mut BTreeMap<String, Vec<u8>>,
    binary: &str,
) -> Value {
    let (archive, digest) = if binary == "ck-bus" {
        bus_fixture_archive().clone()
    } else {
        message_bus_fixture_archive(binary)
    };
    let path = format!("/{binary}.zip");
    // ck-bus reports its own crate version, not the Core release version.
    let reports = (binary != "ck-bus").then_some(VAULT_VERSION);
    let asset = fixture_asset(
        format!("{base}{path}"),
        digest,
        archive.len() as u64,
        reports,
    );
    assets.insert(path, archive);
    asset
}

#[cfg(not(windows))]
fn vault_fixture_release(
    base: &str,
    assets: &mut BTreeMap<String, Vec<u8>>,
    target: &str,
) -> Value {
    index_component(
        &format!("claustrum-v{VAULT_VERSION}"),
        Some(VAULT_VERSION),
        target,
        ["ck-claustrum", "ck-auth"]
            .map(|binary| (binary, message_bus_fixture_asset(base, assets, binary))),
    )
}

// Used only by the setup-apply tests, which are gated off Windows above.
#[cfg(not(windows))]
fn fixture_archive(_root: &Path, binary: &str, version_line: &str, filler_bytes: u64) -> Vec<u8> {
    // The real script runners refuse these variables before they read an argument.
    let refusal = if binary.starts_with("ck-script-runner") {
        "if env | grep -qE '^(PYTHON|BUN_INSTALL=)'; then echo script_environment_refused >&2; exit 1; fi\n"
    } else {
        ""
    };
    let script = format!("#!/bin/sh\n{refusal}echo '{version_line}'\n").into_bytes();
    let filler = vec![0; filler_bytes.try_into().unwrap()];
    #[cfg(target_os = "macos")]
    if binary == "ck-subc" {
        return stored_zip(&[
            ("Subconscious.app/Contents/MacOS/ck-subc", &script),
            ("Subconscious.app/Contents/Info.plist", b"fixture metadata"),
            (
                "Subconscious.app/Contents/embedded.provisionprofile",
                b"signed profile fixture",
            ),
            ("fixture-padding", &filler),
        ]);
    }
    let archived_binary = platform_binary(binary);
    stored_zip(&[
        (archived_binary.as_str(), script.as_slice()),
        ("fixture-padding", filler.as_slice()),
    ])
}

fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = Vec::new();
    let mut central = Vec::new();
    for (name, bytes) in entries {
        let offset = u32::try_from(archive.len()).unwrap();
        let size = u32::try_from(bytes.len()).unwrap();
        let crc = crc32(bytes);
        push_u32(&mut archive, 0x0403_4b50);
        push_u16(&mut archive, 20);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 0);
        push_u32(&mut archive, crc);
        push_u32(&mut archive, size);
        push_u32(&mut archive, size);
        push_u16(&mut archive, u16::try_from(name.len()).unwrap());
        push_u16(&mut archive, 0);
        archive.extend_from_slice(name.as_bytes());
        archive.extend_from_slice(bytes);

        push_u32(&mut central, 0x0201_4b50);
        push_u16(&mut central, 20);
        push_u16(&mut central, 20);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u32(&mut central, crc);
        push_u32(&mut central, size);
        push_u32(&mut central, size);
        push_u16(&mut central, u16::try_from(name.len()).unwrap());
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u32(&mut central, 0);
        push_u32(&mut central, offset);
        central.extend_from_slice(name.as_bytes());
    }
    let central_offset = u32::try_from(archive.len()).unwrap();
    let central_size = u32::try_from(central.len()).unwrap();
    archive.extend_from_slice(&central);
    push_u32(&mut archive, 0x0605_4b50);
    push_u16(&mut archive, 0);
    push_u16(&mut archive, 0);
    push_u16(&mut archive, u16::try_from(entries.len()).unwrap());
    push_u16(&mut archive, u16::try_from(entries.len()).unwrap());
    push_u32(&mut archive, central_size);
    push_u32(&mut archive, central_offset);
    push_u16(&mut archive, 0);
    archive
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0_u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn push_u16(output: &mut Vec<u8>, value: u16) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(output: &mut Vec<u8>, value: u32) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn write_executable(path: &Path, contents: &str) {
    #[cfg(unix)]
    {
        use std::io::Write;
        let mut child = Command::new("sh")
            .args(["-c", "cat > \"$1\"", "write_executable"])
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("start executable fixture writer");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(contents.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
    #[cfg(not(unix))]
    fs::write(path, contents).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[cfg(unix)]
fn assert_mode(path: &Path, expected: u32) {
    use std::os::unix::fs::PermissionsExt;

    let actual = fs::metadata(path)
        .expect("mode metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(actual, expected, "unexpected mode for {}", path.display());
}

fn service_manager_program() -> &'static str {
    if cfg!(target_os = "macos") {
        "launchctl"
    } else if cfg!(windows) {
        "schtasks.exe"
    } else {
        "systemctl"
    }
}

fn service_manager_script() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "#!/bin/sh\nif [ \"$1\" = print ] && [ ! -f \"$HOME/Library/LaunchAgents/cortexkit.subc.plist\" ]; then exit 1; fi\necho 'state = running'\nexit 0\n"
    }
    // `systemctl --user show -p FragmentPath` names the unit file setup
    // wrote, as a user manager searching the same root would.
    #[cfg(not(target_os = "macos"))]
    {
        r#"#!/bin/sh
case "$2" in
  is-enabled) echo enabled ;;
  is-active) echo active ;;
  show) echo "FragmentPath=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/cortexkit-subc.service" ;;
  *) echo 'state = running' ;;
esac
exit 0
"#
    }
}

fn runtime_definition(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/LaunchAgents/cortexkit.subc.plist")
    } else if cfg!(windows) {
        home.join("cortexkit-subc-daemon.xml")
    } else {
        home.join(".config/systemd/user/cortexkit-subc.service")
    }
}

/// Where a new installation puts the definition. On Windows that is the data
/// folder; only an installation whose receipts name the home folder stays there.
fn new_runtime_definition(home: &Path, cortexkit: &Path) -> PathBuf {
    if cfg!(windows) {
        cortexkit.join("cortexkit-subc-daemon.xml")
    } else {
        runtime_definition(home)
    }
}

fn platform_binary(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn create_private_journal(path: &Path) -> fs::File {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .unwrap()
    }
    #[cfg(windows)]
    {
        subc_os::windows_acl::create_private_file(path).unwrap()
    }
}

#[cfg(windows)]
fn tagged_vault_fixture(tag: &str) -> Vec<u8> {
    // A PE image can carry a trailer without changing how Windows loads it.
    let mut image = fs::read(env!("CARGO_BIN_EXE_vault-cli-fixture")).unwrap();
    image.extend_from_slice(format!("\nck-test-release:{tag}").as_bytes());
    image
}

fn fixture_binary_path(binary_home: &Path, binary: &str) -> PathBuf {
    #[cfg(target_os = "macos")]
    if binary == "ck-subc" {
        return binary_home
            .parent()
            .unwrap()
            .join("apps/Subconscious.app/Contents/MacOS/ck-subc");
    }
    binary_home.join(platform_binary(binary))
}

fn write_fixture_daemon(binary_home: &Path, version: &str) {
    let daemon = fixture_binary_path(binary_home, "ck-subc");
    fs::create_dir_all(daemon.parent().unwrap()).unwrap();
    write_executable(&daemon, &format!("#!/bin/sh\necho 'ck-subc {version}'\n"));
    #[cfg(target_os = "macos")]
    {
        let contents = daemon.parent().unwrap().parent().unwrap();
        fs::write(contents.join("Info.plist"), format!("metadata {version}")).unwrap();
        fs::write(
            contents.join("embedded.provisionprofile"),
            "signed profile fixture",
        )
        .unwrap();
    }
}

#[cfg(target_os = "macos")]
fn write_bundle_verifier_tools(tools: &Path) {
    // Like the setup bundle unit tests' CommandRunner, these stand-ins verify
    // the candidate's shape and supply the expected profile identity. Keep
    // ditto and PlistBuddy real so extraction, copying and plist parsing run.
    write_executable(
        &tools.join("codesign"),
        "#!/bin/sh\nset -eu\n[ \"$1\" = --verify ]\n[ \"$2\" = --strict ]\n[ -f \"$3/Contents/MacOS/ck-subc\" ]\n[ -f \"$3/Contents/Info.plist\" ]\n[ -f \"$3/Contents/embedded.provisionprofile\" ]\n",
    );
    write_executable(
        &tools.join("openssl"),
        r#"#!/bin/sh
set -eu
[ "$1" = smime ]
[ "$2" = -verify ]
[ "$6" = -in ]
[ -f "$7" ]
printf '%s\n' '<?xml version="1.0"?><plist version="1.0"><dict><key>Entitlements</key><dict><key>com.apple.application-identifier</key><string>5R5846NBPW.io.cortexkit.daemon</string></dict></dict></plist>'
"#,
    );
}

#[cfg(target_os = "macos")]
#[test]
fn setup_macos_daemon_fixtures_include_bundle_metadata() {
    let fixture = SetupFixture::installed("setup-daemon-bundle-fixtures");
    let data = fixture.data_home.join("cortexkit");
    let archive = fixture._root.join("daemon.zip");
    fs::write(
        &archive,
        fixture_archive(fixture._root.path(), "ck-subc", "ck-subc 0.17.10", 0),
    )
    .unwrap();
    let extracted = fixture._root.join("extracted");
    let output = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&archive)
        .arg(&extracted)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    for root in [data.join("apps"), extracted] {
        let app = root.join("Subconscious.app");
        for file in [
            "Contents/MacOS/ck-subc",
            "Contents/Info.plist",
            "Contents/embedded.provisionprofile",
        ] {
            assert!(
                app.join(file).is_file(),
                "missing {file} in {}",
                app.display()
            );
        }
        assert!(!root.join("ck-subc").exists());
    }
    assert!(!data.join("bin/ck-subc").exists());
}

fn host_target() -> String {
    cortexkit_release_index::current_target()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH))
}

fn single_row_table<const N: usize>(headers: [&str; N], row: [&str; N]) -> String {
    let widths: Vec<_> = headers
        .iter()
        .zip(row)
        .map(|(header, cell)| header.len().max(cell.len()))
        .collect();
    let render = |cells: [&str; N]| {
        cells
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect::<Vec<_>>()
            .join("  ")
            + "\n"
    };
    format!("{}{}", render(headers), render(row))
}

fn age_from_ms(timestamp_ms: u64) -> String {
    let now = now_ms();
    if timestamp_ms > now {
        let seconds = (timestamp_ms - now) / 1_000;
        return if seconds == 0 {
            "just now".to_string()
        } else {
            format!("in {}", compact_duration(seconds))
        };
    }
    let seconds = (now - timestamp_ms) / 1_000;
    if seconds == 0 {
        "just now".to_string()
    } else {
        format!("{} ago", compact_duration(seconds))
    }
}

fn compact_duration(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
#[cfg(unix)]
fn setup_core_drift_floor_refusal_is_actionable_and_never_mutates() {
    let fixture = SetupFixture::installed("setup-drift-floor");
    let binary_home = fixture.data_home.join("cortexkit/bin");
    fs::remove_file(binary_home.join("ck-aft")).unwrap();
    write_executable(
        &fixture_binary_path(&binary_home, "ck-subc"),
        "#!/bin/sh\necho 'ck-subc 0.17.19'\n",
    );
    write_executable(
        &fixture.tools.join(service_manager_program()),
        "#!/bin/sh\nexit 1\n",
    );
    let config_path = fixture.config_home.join("cortexkit/subc.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config.as_object_mut().unwrap().remove("storage");
    config["modules"].as_object_mut().unwrap().remove("aft");
    let config_bytes = serde_json::to_vec_pretty(&config).unwrap();
    fs::write(&config_path, &config_bytes).unwrap();
    let manifest_path = fixture.data_home.join("cortexkit/installer-manifest.json");
    let manifest_before = fs::read(&manifest_path).unwrap();
    let index = serve_signed_index(|base| {
        let (mut index, assets) = setup_index(base, None);
        // Keep the core release current so the module-floor refusal, rather
        // than the independent downgrade refusal, is the property under test.
        index["components"]["core"]["version"] = json!("0.17.19");
        index["components"]["core"]["release"] = json!("subc-core-v0.17.19");
        let mut aft = index_component(
            "v1.0.0",
            Some("1.0.0"),
            &host_target(),
            [(
                "ck-aft",
                fixture_asset(
                    format!("{base}/unused.zip"),
                    "00".repeat(32),
                    1,
                    Some("1.0.0"),
                ),
            )],
        );
        aft["requires_core"] = json!("0.17.20");
        index["components"]["aft"] = aft;
        (index, assets)
    });
    for args in [&["setup", "aft", "--dry-run"][..], &["setup", "aft"][..]] {
        let output = fixture
            .command(&index, args)
            .env_remove("CK_TEST_SETUP_CONTROL_OK")
            // This test is about the core-version floor, not the Linux user-manager
            // preflight, which a CI container cannot satisfy.
            .env("CK_TEST_SETUP_PREFLIGHT_OK", "1")
            .output()
            .unwrap();
        assert_exit(&output, 1);
        assert_eq!(
            text(&output.stdout),
            "Agent Foundational Toolkit needs CortexKit 0.17.20 or later; CortexKit 0.17.19 is installed. Run `ck upgrade` first.\n"
        );
        assert_eq!(fs::read(&config_path).unwrap(), config_bytes);
        assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
        assert!(!binary_home.join("ck-aft").exists());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn setup_refuses_without_changes_when_the_macos_desktop_session_is_missing() {
    let root = TempDir::new("setup-missing-desktop-session");
    let tools = root.path().join("tools");
    let home = root.path().join("home");
    let data = root.path().join("data");
    let config = root.path().join("config");
    let state = root.path().join("state");
    let calls = root.path().join("launchctl-calls");
    fs::create_dir(&tools).unwrap();
    fs::create_dir(&home).unwrap();
    write_executable(
        &tools.join("launchctl"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$CK_TEST_LAUNCHCTL_CALLS\"\n\
         echo 'Could not print domain: 125: Domain does not support specified action' >&2\nexit 125\n",
    );

    let run = |args: &[&str]| {
        direct_ck_command()
            .args(args)
            .env("HOME", &home)
            .env("USER", "desktop-user")
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_STATE_HOME", &state)
            .env("PATH", &tools)
            .env("SUBC_CONNECTION_FILE", home.join("no-daemon.json"))
            .env("CK_TEST_LAUNCHCTL_CALLS", &calls)
            .env_remove("CK_TEST_SETUP_CONTROL_OK")
            .env_remove("CK_TEST_SETUP_PREFLIGHT_OK")
            .output()
            .unwrap()
    };

    let expected_call = format!("print gui/{}\n", rustix::process::getuid().as_raw());
    for args in [&["setup"][..], &["setup", "--dry-run"][..]] {
        let output = run(args);
        assert_exit(&output, 1);
        let combined = format!("{}{}", text(&output.stdout), text(&output.stderr));
        assert!(
            combined.contains(
                "Sign in to this Mac's desktop as desktop-user, then run ck setup again."
            ),
            "{combined}"
        );
        assert!(combined.contains("Nothing was changed."), "{combined}");
        assert!(!combined.contains("Domain does not support"), "{combined}");
        assert_eq!(fs::read_to_string(&calls).unwrap(), expected_call);
        fs::remove_file(&calls).unwrap();
        assert!(
            !data.exists(),
            "setup must not even create its lock directory"
        );
        assert!(!config.exists(), "setup must not write settings");
        assert!(!runtime_definition(&home).exists());
    }

    let json = run(&["--json", "setup"]);
    assert_exit(&json, 2);
    assert!(text(&json.stderr).contains("--json is not supported for ck setup"));
    assert!(!calls.exists(), "argument validation precedes preflight");
}

#[test]
#[cfg(unix)]
fn setup_unowned_refusals_match_dry_run_without_downloads_or_changes() {
    for version in ["0.20.98", "0.17.8", "unknown"] {
        let fixture = SetupFixture::fresh("setup-unowned-refusal");
        let binary_home = fixture.data_home.join("cortexkit/bin");
        let binary = binary_home.join("ck-subc-mcp");
        let script = format!("#!/bin/sh\necho 'ck-subc-mcp {version}'\n");
        write_executable(&binary, &script);
        let index = serve_signed_index(|base| setup_index(base, None));
        let mut outputs = Vec::new();
        for args in [&["setup", "--dry-run"][..], &["setup"][..]] {
            let output = fixture.command(&index, args).output().unwrap();
            assert_exit(&output, 1);
            assert!(!text(&output.stdout).contains("Installing"));
            assert!(!text(&output.stdout).contains("Continue?"));
            outputs.push(text(&output.stdout));
            assert_eq!(fs::read(&binary).unwrap(), script.as_bytes());
            assert!(!fixture_binary_path(&binary_home, "ck-subc").exists());
            assert!(!fixture
                .data_home
                .join("cortexkit/installer-manifest.json")
                .exists());
            assert!(!fixture.config_home.join("cortexkit/subc.jsonc").exists());
            assert!(!runtime_definition(&fixture.home).exists());
        }
        assert_eq!(outputs[0], outputs[1]);
        if version == "0.20.98" {
            assert!(outputs[0].contains("0.20.98, newer than the latest release (0.17.9)"));
            assert!(outputs[0].contains("ck setup will not downgrade it. Nothing was changed."));
        } else {
            assert!(outputs[0]
                .contains("ck setup did not install ~/.local/share/cortexkit/bin/ck-subc-mcp, so it won't replace it. Move it aside and run ck setup again."));
        }
        assert_eq!(
            *index.requests.lock().unwrap(),
            vec!["/index.json", "/index.json"]
        );
    }
}

#[cfg(unix)]
#[test]
fn setup_refuses_unowned_ck_bus_without_invoking_it() {
    let fixture = SetupFixture::fresh("ck-setup-unowned-bus");
    let data = fixture.data_home.join("cortexkit");
    let bus = data.join("bin/ck-bus");
    let marker = data.join("nats/server.conf");
    let script = format!("#!/bin/sh\ntouch \"$0.invoked\"\necho 'ck-bus {BUS_VERSION}'\n");
    write_executable(&bus, &script);
    fs::create_dir(marker.parent().unwrap()).unwrap();
    fs::write(&marker, b"operator NATS config\n").unwrap();
    let index = serve_signed_index(|base| setup_index(base, None));

    for args in [&["setup", "--dry-run"][..], &["setup"][..]] {
        let output = fixture.command(&index, args).output().unwrap();
        assert_exit(&output, 1);
        assert_eq!(text(&output.stdout), "ck setup did not install ~/.local/share/cortexkit/bin/ck-bus, so it won't replace it. Move it aside and run ck setup again. Nothing was changed.\n");
        assert!(
            !bus.with_extension("invoked").exists(),
            "the unowned ck-bus was invoked"
        );
        assert_eq!(fs::read(&bus).unwrap(), script.as_bytes());
        assert_eq!(fs::read(&marker).unwrap(), b"operator NATS config\n");
        assert_eq!(fs::read_dir(data.join("bin")).unwrap().count(), 1);
        assert!(!data.join("installer-manifest.json").exists());
        assert!(!fixture.config_home.join("cortexkit/subc.jsonc").exists());
        assert!(!runtime_definition(&fixture.home).exists());
    }
    assert_eq!(
        *index.requests.lock().unwrap(),
        ["/index.json", "/index.json"]
    );
}

#[cfg(unix)]
#[test]
fn setup_without_a_vault_release_refuses_before_placing_core() {
    let fixture = SetupFixture::fresh("ck-setup-no-vault-release");
    let index = serve_signed_index(|base| {
        let (mut index, assets) = setup_index(base, None);
        index["components"]
            .as_object_mut()
            .unwrap()
            .remove("claustrum")
            .unwrap();
        (index, assets)
    });
    let data = fixture.data_home.join("cortexkit");

    for args in [&["setup", "--dry-run"][..], &["setup"][..]] {
        let output = fixture.command(&index, args).output().unwrap();
        assert_exit(&output, 1);
        assert_eq!(
            text(&output.stdout),
            "the vault has no complete release for this computer, and CortexKit needs it\n"
        );
        assert_eq!(fs::read_dir(data.join("bin")).unwrap().count(), 0);
        assert!(!data.join("installer-manifest.json").exists());
        assert!(!fixture.config_home.join("cortexkit/subc.jsonc").exists());
        assert!(!runtime_definition(&fixture.home).exists());
    }
    assert_eq!(
        *index.requests.lock().unwrap(),
        ["/index.json", "/index.json"]
    );
}

#[cfg(unix)]
fn remove_installed_fixture_bus(data: &Path) -> Value {
    let bus = data.join("bin/ck-bus");
    fs::remove_file(&bus).unwrap();
    fs::remove_dir_all(data.join("nats")).unwrap();
    let manifest = data.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    inventory["mutations"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["path"] != json!(bus) && row["kind"] != "bus-trust");
    fs::write(&manifest, serde_json::to_vec(&inventory).unwrap()).unwrap();
    inventory
}

#[cfg(unix)]
fn assert_installed_fixture_bus(data: &Path, config: &Path) {
    let bus = data.join("bin/ck-bus");
    let nats = data.join("nats");
    assert_eq!(
        fs::read(&bus).unwrap(),
        fs::read(env!("CARGO_BIN_EXE_vault-cli-fixture")).unwrap()
    );
    let inventory: Value =
        serde_json::from_slice(&fs::read(data.join("installer-manifest.json")).unwrap()).unwrap();
    let rows = inventory["mutations"].as_array().unwrap();
    let bus_row = rows.iter().find(|row| row["path"] == json!(bus)).unwrap();
    assert_eq!(bus_row["archive_sha256"], json!(bus_fixture_archive().1));
    let trust = rows.iter().find(|row| row["kind"] == "bus-trust").unwrap();
    assert_eq!(trust["state"], "applied");
    assert_eq!(trust["activation_pending"], false);
    let (_, config) = subc_jsonc::read_document(config).unwrap();
    assert_eq!(config["modules"]["ckbus"]["program"], json!(bus));
    assert_eq!(config["modules"]["ckbus"]["env"], bus_env(&nats));
    assert_eq!(config["modules"]["nats-server"]["enabled"], true);
    assert!(nats.join("operator.jwt").is_file());
    assert!(nats.join("server.conf").is_file());
}

#[cfg(unix)]
#[test]
fn setup_pre_bus_core_adds_only_the_bus_even_when_the_daemon_digest_differs() {
    let fixture = SetupFixture::installed("ck-setup-pre-bus-core");
    let data = fixture.data_home.join("cortexkit");
    let config = fixture.config_home.join("cortexkit/subc.jsonc");
    let daemon = fixture_binary_path(&data.join("bin"), "ck-subc");
    write_fixture_daemon(&data.join("bin"), "0.17.9");
    let daemon_before = fs::read(&daemon).unwrap();
    let mut ownership = remove_installed_fixture_bus(&data);
    let installed_digest = "33".repeat(32);
    ownership["mutations"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["path"] == json!(daemon))
        .unwrap()["archive_sha256"] = json!(installed_digest);
    let manifest = data.join("installer-manifest.json");
    fs::write(&manifest, serde_json::to_vec(&ownership).unwrap()).unwrap();
    let (_, mut document) = subc_jsonc::read_document(&config).unwrap();
    let modules = document["modules"].as_object_mut().unwrap();
    modules.remove("ckbus").unwrap();
    modules.remove("nats-server").unwrap();
    fs::write(&config, serde_json::to_vec(&document).unwrap()).unwrap();
    let index = serve_signed_index(|base| {
        let (index, assets) = setup_index(base, None);
        assert_ne!(
            index["components"]["core"]["assets"][host_target()]["ck-subc"]["sha256"],
            json!(installed_digest)
        );
        (index, assets)
    });

    let output = fixture.command(&index, &["setup"]).output().unwrap();

    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        !stdout.contains("run ck upgrade, then ck setup"),
        "{stdout}"
    );
    assert_eq!(
        *index.requests.lock().unwrap(),
        ["/index.json", "/ck-bus.zip"]
    );
    assert_eq!(fs::read(&daemon).unwrap(), daemon_before);
    let after: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let daemon_row = after["mutations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == json!(daemon))
        .unwrap();
    assert_eq!(daemon_row["archive_sha256"], json!(installed_digest));
    assert_installed_fixture_bus(&data, &config);
}

#[test]
#[cfg(unix)]
fn setup_owned_newer_daemon_refuses_even_when_configuration_is_correct() {
    let fixture = SetupFixture::installed("setup-owned-newer-daemon");
    write_executable(
        &fixture_binary_path(&fixture.data_home.join("cortexkit/bin"), "ck-subc"),
        "#!/bin/sh\necho 'ck-subc 0.20.98+local'\n",
    );
    let config = fixture.config_home.join("cortexkit/subc.jsonc");
    let inventory = fixture.data_home.join("cortexkit/installer-manifest.json");
    let before = (fs::read(&config).unwrap(), fs::read(&inventory).unwrap());
    let index = serve_signed_index(|base| setup_index(base, None));
    for args in [&["setup", "--dry-run"][..], &["setup"][..]] {
        let output = fixture.command(&index, args).output().unwrap();
        assert_exit(&output, 1);
        assert_eq!(text(&output.stdout), "This computer runs CortexKit service 0.20.98+local, newer than the latest release (0.17.9). ck setup will not downgrade it. Nothing was changed.\n");
        assert_eq!(
            (fs::read(&config).unwrap(), fs::read(&inventory).unwrap()),
            before
        );
    }
    assert_eq!(
        *index.requests.lock().unwrap(),
        vec!["/index.json", "/index.json"]
    );
}

#[test]
fn ck_causes_prints_the_release_list_without_starting() {
    let root = TempDir::new("ck-offline-causes");
    let absent = root.join("not-created");
    let output = Command::new(env!("CARGO_BIN_EXE_ck"))
        .arg("--causes")
        .current_dir(root.path())
        .env("HOME", &absent)
        .env("USERPROFILE", &absent)
        .env("XDG_CONFIG_HOME", &absent)
        .env("XDG_DATA_HOME", &absent)
        .env("XDG_RUNTIME_DIR", &absent)
        .env("LOCALAPPDATA", &absent)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
    assert_eq!(output.stdout, include_bytes!("../causes-ck.json"));
    assert!(!absent.exists());
}

#[test]
fn daemon_causes_prints_the_release_list_without_starting() {
    let root = TempDir::new("daemon-offline-causes");
    let absent = root.join("not-created");
    let output = Command::new(env!("CARGO_BIN_EXE_ck-subc"))
        .arg("--causes")
        .env("HOME", &absent)
        .env("USERPROFILE", &absent)
        .env("XDG_CONFIG_HOME", &absent)
        .env("XDG_DATA_HOME", &absent)
        .env("XDG_RUNTIME_DIR", &absent)
        .env("SUBC_CGROUP_PLACEMENT", "invalid-must-not-be-read")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
    assert_eq!(
        output.stdout,
        include_bytes!("../../subc-daemon/causes-subc.json")
    );
    assert!(!absent.exists());
}

#[test]
fn daemon_build_info_is_offline_and_reports_the_core_release() {
    let root = TempDir::new("daemon-offline-build-info");
    let config_home = root.join("config");
    fs::create_dir_all(config_home.join("cortexkit")).unwrap();
    let config = config_home.join("cortexkit/subc.jsonc");
    fs::write(&config, "not valid configuration").unwrap();
    let runtime = root.join("runtime");
    let output = Command::new(cortexkit_test_support::ckdev_binary(env!(
        "CARGO_BIN_EXE_ck-subc-under-test"
    )))
    .arg("--build-info")
    .env("HOME", root.path())
    .env("USERPROFILE", root.path())
    .env("XDG_CONFIG_HOME", &config_home)
    .env("XDG_DATA_HOME", "relative-data-home-must-not-be-read")
    .env("XDG_RUNTIME_DIR", &runtime)
    .env("SUBC_CGROUP_PLACEMENT", "invalid-must-not-be-read")
    .output()
    .unwrap();
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
    let info: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(info["core_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(info["recognised_alfonso"]["oldest_version"], "0.2.1");
    for (key, length) in [("build_git_sha", 40), ("build_lock_digest", 64)] {
        let value = info.get(key).expect("offline identity field");
        assert!(
            value.is_null()
                || value.as_str().is_some_and(|value| value.len() == length
                    && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        );
    }
    assert_eq!(
        fs::read_to_string(config).unwrap(),
        "not valid configuration"
    );
    assert!(!runtime.exists());
    assert!(!root.join(".local").exists());
}

#[test]
#[cfg(unix)]
fn setup_live_daemon_uses_core_release_not_connection_library_version() {
    use std::os::unix::fs::PermissionsExt;
    use subc_transport::connection_file::{self, ConnectionInfo, Endpoint};

    let fixture = SetupFixture::installed("setup-live-core-version");
    write_executable(
        &fixture_binary_path(&fixture.data_home.join("cortexkit/bin"), "ck-subc"),
        "#!/bin/sh\necho 'ck-subc 0.20.83'\n",
    );
    set_setup_managed_modes(&fixture);
    let connection_path = fixture.home.join("live-daemon.json");
    let connection = ConnectionInfo {
        schema: connection_file::SCHEMA_VERSION,
        wire_version: Some(subc_protocol::PROTOCOL_VERSION),
        endpoints: vec![Endpoint {
            host: "127.0.0.1".to_string(),
            port: 1,
        }],
        key: vec![7; connection_file::KEY_LEN],
        daemon_id: [8; connection_file::DAEMON_ID_LEN],
        pid: std::process::id(),
        daemon_ver: "0.36.5".to_string(),
    };
    fs::write(&connection_path, serde_json::to_vec(&connection).unwrap()).unwrap();
    fs::set_permissions(&connection_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        connection_file::discover(Some(&connection_path))
            .unwrap()
            .info
            .daemon_ver,
        "0.36.5"
    );
    let config = fixture.config_home.join("cortexkit/subc.jsonc");
    let inventory = fixture.data_home.join("cortexkit/installer-manifest.json");
    let config_before = fs::read_to_string(&config).unwrap();
    let inventory_before = fs::read_to_string(&inventory).unwrap();
    let index = serve_signed_index(|base| {
        let (mut index, assets) = setup_index(base, None);
        index["components"]["core"]["version"] = json!("0.20.83");
        index["components"]["core"]["release"] = json!("subc-core-v0.20.83");
        (index, assets)
    });
    for args in [
        &["setup", "claustrum", "--dry-run", "--verbose"][..],
        &["setup", "claustrum"][..],
    ] {
        let output = fixture
            .command(&index, args)
            .env("SUBC_CONNECTION_FILE", &connection_path)
            .env_remove("CK_TEST_SERVICE_WAIT_MS")
            .output()
            .unwrap();
        assert_exit(&output, 0);
        if args.contains(&"--dry-run") {
            let stdout = text(&output.stdout);
            for line in [
                "  1. would Allow the message bus to use its keys",
                "  2. would Prepare the connection between your computers",
                "  3. message bus: checked after the vault is live",
            ] {
                assert!(stdout.contains(line), "missing {line:?}:\n{stdout}");
            }
        } else {
            assert_setup_maintenance_summary(&output);
        }
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            config_before,
            "{args:?} changed the config"
        );
        assert_eq!(
            fs::read_to_string(&inventory).unwrap(),
            inventory_before,
            "{args:?} changed the inventory"
        );
        assert!(!inventory.with_file_name("installer.journal").exists());
    }
    assert_eq!(
        *index.requests.lock().unwrap(),
        vec!["/index.json", "/index.json"]
    );
}

#[test]
fn setup_left_out_line_is_shared_by_verbose_dry_run_and_apply() {
    let fixture = SetupFixture::installed("ck-setup-optional-line");
    let path = fixture.config_home.join("cortexkit/subc.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["modules"]
        .as_object_mut()
        .unwrap()
        .remove("subc-mcp");
    config["modules"]["insula"]["program"] = json!("user-owned-insula");
    fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    fs::remove_file(
        fixture
            .data_home
            .join("cortexkit/bin")
            .join(platform_binary("ck-insula")),
    )
    .unwrap();
    let index = serve_signed_index(|base| {
        let (mut document, assets) = setup_index(base, None);
        document["components"]["insula"] = index_component(
            "v0.1.0",
            Some("0.1.0"),
            &host_target(),
            [(
                "ck-insula",
                fixture_asset(format!("{base}/unused.zip"), "00".repeat(32), 1, None),
            )],
        );
        (document, assets)
    });

    for args in [
        &["setup", "--dry-run", "--verbose"][..],
        &["setup", "--verbose"][..],
    ] {
        let output = fixture.command(&index, args).output().unwrap();
        assert_exit(&output, 0);
        let lines = text(&output.stdout);
        let insula_notes = lines
            .lines()
            .filter(|line| line.starts_with("  outcome: insula:"))
            .collect::<Vec<_>>();
        assert_eq!(
            insula_notes,
            [format!(
                "  outcome: insula: left out — user-owned configuration conflicts at key 'modules.insula' in {}. Setup writes this entry itself: remove yours from the file, then run ck setup again",
                path.display()
            )]
        );
        assert!(!lines.contains("Optional modules:"));
    }
    let output = fixture
        .command(&index, &["setup", "insula"])
        .output()
        .unwrap();
    assert_exit(&output, 1);
    assert!(
        text(&output.stdout).contains("user-owned configuration conflicts at key 'modules.insula'")
    );
    let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(after["modules"]["insula"], config["modules"]["insula"]);
    assert_eq!(
        *index.requests.lock().unwrap(),
        ["/index.json", "/index.json", "/index.json"]
    );
}

#[test]
fn setup_rerun_applies_the_missing_core_gateway_entry() {
    let fixture = SetupFixture::installed("ck-setup-repair-gateway");
    let path = fixture.config_home.join("cortexkit/subc.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["modules"]
        .as_object_mut()
        .unwrap()
        .remove("subc-mcp");
    fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));

    let output = fixture.command(&index, &["setup"]).output().unwrap();
    assert_exit(&output, 0);
    let written: Value = serde_json::from_str(
        &subc_jsonc::jsonc_to_json(&fs::read_to_string(&path).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        written["modules"]["subc-mcp"],
        json!({
            // Join each component separately: setup writes native separators,
            // and a "cortexkit/bin" literal would keep a forward slash on Windows.
            "program": fixture.data_home.join("cortexkit").join("bin").join(platform_binary("ck-subc-mcp")),
            "args": ["module"],
            "reserved": true,
            "registration_channel": true,
        })
    );
    assert_eq!(written["modules"]["aft"], config["modules"]["aft"]);
    assert_eq!(*index.requests.lock().unwrap(), vec!["/index.json"]);
}

/// An earlier version wrote only the program. Settings protection needs the other lines.
#[test]
fn setup_rerun_completes_an_entry_of_an_earlier_version() {
    let fixture = SetupFixture::installed("ck-setup-complete-entry");
    let path = fixture.config_home.join("cortexkit/subc.jsonc");
    let current: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut earlier = current.clone();
    let entry = earlier["modules"]["aft"].as_object_mut().unwrap();
    entry.retain(|name, _| name == "program");
    fs::write(&path, serde_json::to_vec_pretty(&earlier).unwrap()).unwrap();
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));

    let output = fixture.command(&index, &["setup"]).output().unwrap();
    assert_exit(&output, 0);
    assert!(text(&output.stdout).contains("Done."), "{output:?}");
    let written: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(written, current);
}

#[test]
fn setup_rerun_preserves_an_existing_operator_claustrum_key_path() {
    let fixture = SetupFixture::installed("ck-setup-keep-operator-key");
    let path = fixture.config_home.join("cortexkit/subc.jsonc");
    let key = fixture.config_home.join("cortexkit/secrets/master.key");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["modules"]["claustrum"]["env"] = json!({ "CK_MASTER_KEY_PATH": key });
    fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let before = fs::read(&path).unwrap();
    let index = serve_signed_index(|base| {
        let (mut document, assets) = setup_index(base, None);
        let unused = fixture_asset(format!("{base}/unused.zip"), "00".repeat(32), 1, None);
        document["components"]["claustrum"] = index_component(
            "v0.17.9",
            Some("0.17.9"),
            &host_target(),
            [("ck-claustrum", unused.clone()), ("ck-auth", unused)],
        );
        (document, assets)
    });

    let output = fixture
        .command(&index, &["setup", "claustrum"])
        .output()
        .unwrap();

    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    assert!(!text(&output.stdout).contains("initialized claustrum credentials"));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(*index.requests.lock().unwrap(), vec!["/index.json"]);
}

#[test]
fn setup_nothing_to_do_never_renders_outcome_no_op() {
    let fixture = SetupFixture::installed("ck-setup-current");
    // The no-op claim applies only when this existing install already has
    // setup's managed modes; loose paths now produce a real tightening step.
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup", "claustrum"])
        .output()
        .unwrap();

    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    assert_setup_maintenance_summary(&output);
}

#[cfg(target_os = "linux")]
#[test]
fn setup_prints_the_linger_hint_only_when_loginctl_reports_linger_off() {
    let fixture = SetupFixture::installed("ck-setup-linger-hint");
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));
    let hint = "type this once: loginctl enable-linger";
    // The hint is for computers without a desktop, like the ones that run this test.

    for linger_enabled in [false, true] {
        fixture.stub_loginctl(linger_enabled);
        let output = fixture
            .command(&index, &["setup", "claustrum"])
            .output()
            .unwrap();

        assert_exit(&output, 0);
        let stdout = text(&output.stdout);
        assert_eq!(
            stdout.lines().any(|line| line.contains(hint)),
            !linger_enabled,
            "linger enabled: {linger_enabled}; stdout: {stdout}",
        );
    }
}

#[test]
fn setup_without_a_terminal_or_with_yes_does_not_ask_for_a_hub_choice() {
    let fixture = SetupFixture::installed("ck-setup-hub-choice");
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));
    for args in [
        &["setup", "claustrum"][..],
        &["setup", "claustrum", "--yes"],
    ] {
        let output = fixture.command(&index, &[]).args(args).output().unwrap();
        assert_exit(&output, 0);
        assert!(output.stderr.is_empty());
        let stdout = text(&output.stdout);
        assert!(stdout.contains("Done. 3 of 3 parts are installed and healthy."));
        assert!(!stdout.contains("Let the message module use"));
        assert!(!stdout.contains("Is this your first CortexKit computer"));
        assert!(!stdout.contains("Main computer:"));
        assert!(stdout
            .lines()
            .last()
            .is_some_and(|line| line.starts_with("Details: ")));
    }
}

#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_noninteractive_fresh_install_becomes_its_own_hub() {
    let fixture = SetupFixture::fresh("ck-setup-auto-hub");
    let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
    let mut daemon = ScriptedDaemon::start_sessions(
        "ck-setup-auto-hub",
        vec![vec![vault_is_open()], new_hub_steps()],
    )
    .await;
    let output = fixture
        .command(&index, &[])
        .args(["setup", "--yes"])
        .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(stdout.contains(HUB_COMPLETED), "{stdout}");
    assert!(!stdout.contains("Is this your first CortexKit computer"));
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_noninteractive_leaves_a_previously_linked_computer_alone() {
    let fixture = SetupFixture::installed("ck-setup-linked-hub");
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));
    let mut daemon = ScriptedDaemon::start_sessions(
        "ck-setup-linked-hub",
        vec![
            vec![vault_is_open()],
            vec![vault_is_open()],
            vec![setup_recovery_devices_read(no_hub_roster())],
            vec![
                read_no_hub(),
                hub_health(json!({"fed.hub_state":"not_set_up","fed.hub_never_linked":false})),
            ],
        ],
    )
    .await;
    let output = fixture
        .command(&index, &[])
        .args(["setup", "claustrum"])
        .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(!text(&output.stdout).contains("Main computer:"));
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_noninteractive_skips_the_hub_when_connected_devices_is_missing() {
    let fixture = SetupFixture::installed("ck-setup-no-connected-devices");
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));
    let mut hub_read = read_no_hub();
    hub_read.action = ScriptedControlAction::Error(subc_protocol::ErrorBody::new(
        "target_unavailable",
        "fixture has no Connected Devices module",
    ));
    let mut recovery_read = setup_recovery_devices_read(no_hub_roster());
    recovery_read.action = ScriptedControlAction::Error(subc_protocol::ErrorBody::new(
        "target_unavailable",
        "fixture has no Connected Devices module",
    ));
    let mut daemon = ScriptedDaemon::start_sessions(
        "ck-setup-no-connected-devices",
        vec![
            vec![vault_is_open()],
            vec![vault_is_open()],
            vec![recovery_read],
            vec![hub_read],
        ],
    )
    .await;
    let output = fixture
        .command(&index, &[])
        .args(["setup", "claustrum", "--yes"])
        .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("Main computer: skipped — Connected Devices did not answer."),
        "{stdout}"
    );
    daemon.assert_complete().await;
}

/// The person said that this computer joins others. A later setup leaves the hub
/// alone until it has joined, and then goes by what Connected Devices says.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_computer_that_joins_others_gets_no_hub_from_a_later_setup() {
    let fixture = SetupFixture::installed("ck-setup-joins-others");
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));
    let remembered = || {
        let manifest = fixture.data_home.join("cortexkit/installer-manifest.json");
        fs::read_to_string(manifest)
            .unwrap()
            .contains("computer-answer")
    };
    let added = fixture
        .command(&index, &["setup", "claustrum", "--add-computer"])
        .output()
        .unwrap();
    assert_exit(&added, 0);
    assert!(remembered());

    let on_a_hub = json!({"hub":{"source":"peer"},"self":{"fingerprint":"local"},"devices":[]});
    let read = |devices: &Value| {
        setup_hub_call(
            "callosum",
            "callosum.devices_read",
            json!({}),
            Ok(devices.clone()),
        )
    };
    for (steps, still) in [
        (vec![read_no_hub()], true),
        (vec![read(&on_a_hub), read(&on_a_hub)], false),
    ] {
        let mut daemon = ScriptedDaemon::start_sessions(
            "ck-setup-joins-others",
            vec![
                vec![vault_is_open()],
                vec![vault_is_open()],
                vec![setup_recovery_devices_read(no_hub_roster())],
                steps,
            ],
        )
        .await;
        let output = fixture
            .command(&index, &[])
            .args(["setup", "claustrum"])
            .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
            .env_remove("CK_TEST_SERVICE_WAIT_MS")
            .output()
            .unwrap();
        assert_exit(&output, 0);
        let stdout = text(&output.stdout);
        assert!(!stdout.contains("Main computer:"), "{stdout}");
        daemon.assert_complete().await;
        assert_eq!(remembered(), still);
    }
}

#[test]
fn setup_adding_a_computer_without_a_terminal_prints_only_the_join_reminder() {
    let fixture = SetupFixture::installed("ck-setup-add-computer");
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup", "claustrum", "--add-computer"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(stdout.contains("Done. 3 of 3 parts are installed and healthy."));
    assert_eq!(
        stdout
            .matches("Join your other computers: run `ck setup join` in a terminal.")
            .count(),
        1
    );
    assert!(!stdout.contains("joining your other computers is not finished"));
    assert!(!stdout.contains("ck callosum enroll"));
    assert!(!stdout.contains("ck callosum pair --computer"));
    assert!(!stdout.contains("ck hub join"));
    assert!(!stdout.contains("hub set self"));
    assert!(!stdout.contains("Main computer:"));
}

#[test]
fn setup_join_help_and_noninteractive_runs_do_not_start_joining() {
    let fixture = SetupFixture::installed("ck-setup-join");
    let index = serve_signed_index(|base| setup_index(base, None));
    let help = fixture
        .command(&index, &["setup", "join", "--help"])
        .output()
        .unwrap();
    assert_exit(&help, 0);
    let help = text(&help.stdout);
    assert!(help.contains("usage:\n  ck setup join"), "{help}");
    assert!(
        help.contains("Steps already finished are skipped."),
        "{help}"
    );

    for args in [
        &["setup", "join"][..],
        &["setup", "join", "--yes"],
        &["--json", "setup", "join"],
    ] {
        let output = fixture.command(&index, args).output().unwrap();
        assert_exit(&output, 0);
        assert_eq!(
            text(&output.stdout).trim(),
            "Join your other computers: run `ck setup join` in a terminal."
        );
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn setup_join_refuses_when_cortexkit_is_not_installed() {
    let fixture = SetupFixture::new("ck-setup-join-fresh", false);
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup", "join"])
        .env_remove("SUBC_CONNECTION_FILE")
        .output()
        .unwrap();
    assert_exit(&output, 2);
    assert!(text(&output.stderr)
        .contains("CortexKit isn't set up on this computer yet. Run `ck setup` to install it."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_first_computer_finishes_after_hub_approval_is_declined() {
    let fixture = SetupFixture::installed("ck-setup-hub-declined");
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));
    // Setup opens one connection for the vault recovery step, then another for the hub.
    let mut daemon = ScriptedDaemon::start_sessions(
        "ck-setup-hub-declined",
        vec![
            vec![vault_is_open()],
            vec![vault_is_open()],
            vec![setup_recovery_devices_read(
                json!({"hub":null,"self":{"fingerprint":"local"},"devices":[]}),
            )],
            vec![
                setup_hub_call(
                    "callosum",
                    "callosum.devices_read",
                    json!({}),
                    Ok(json!({"hub":null,"self":{"fingerprint":"local"},"devices":[]})),
                ),
                setup_hub_call(
                    "callosum",
                    "callosum.hub_set",
                    json!({"self":true,"only_if_lone":true}),
                    Err(subc_protocol::ErrorBody::new(
                        "fed_operator_confirmation_refused",
                        "fixture decline",
                    )),
                ),
            ],
        ],
    )
    .await;
    let output = fixture
        .command(&index, &["setup", "claustrum", "--first-computer"])
        .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .output()
        .unwrap();
    daemon.assert_complete().await;
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty());
    let stdout = text(&output.stdout);
    assert!(!stdout.contains("Waiting for your approval"));
    assert!(!stdout.contains("approve this computer as the main computer"));
    assert!(stdout.contains("the main computer isn't ready yet: the question about the main computer was declined or couldn't be shown. Run `ck callosum hub set self` later."));
    assert!(stdout.contains("Done. 2 of 3 parts are installed and healthy."));
}

/// Setup and upgrade ask an installed vault whether it is locked before they do
/// anything else, and setup again before the step with the recovery key.
fn vault_is_open() -> ScriptedControlStep {
    let response = serde_json::from_value(json!({
        "op": "supervisor.health_probe", "module_id": "claustrum", "status": "ok",
    }))
    .unwrap();
    ScriptedControlStep {
        expected: ClientControlRequest::SupervisorHealthProbe {
            module_id: "claustrum".into(),
        },
        action: ScriptedControlAction::Reply(Box::new(response)),
    }
}

fn setup_hub_call(
    module: &str,
    method: &str,
    params: Value,
    reply: Result<Value, subc_protocol::ErrorBody>,
) -> ScriptedControlStep {
    setup_call("setup-hub", module, method, params, reply)
}

const HUB_COMPLETED: &str =
    "Main computer: this one. Your other computers stay in sync through it.";

fn no_hub_roster() -> Value {
    json!({"hub":null,"self":{"fingerprint":"local"},"devices":[]})
}

fn read_no_hub() -> ScriptedControlStep {
    setup_hub_call(
        "callosum",
        "callosum.devices_read",
        json!({}),
        Ok(no_hub_roster()),
    )
}

fn hub_health(metrics: Value) -> ScriptedControlStep {
    ScriptedControlStep {
        expected: ClientControlRequest::SupervisorHealthProbe {
            module_id: "ckbus".into(),
        },
        action: ScriptedControlAction::Reply(Box::new(
            ClientControlResponse::SupervisorHealthProbe {
                module_id: "ckbus".into(),
                status: subc_protocol::session::HealthStatus::Ok,
                detail: None,
                metrics: Some(metrics),
                summary: None,
            },
        )),
    }
}

fn new_hub_steps() -> Vec<ScriptedControlStep> {
    vec![
        read_no_hub(),
        hub_health(json!({"fed.hub_state":"not_set_up","fed.hub_never_linked":true})),
        setup_hub_call(
            "callosum",
            "callosum.hub_set",
            json!({"self":true,"only_if_lone":true}),
            Ok(json!({})),
        ),
        hub_health(
            json!({"fed.hub_setup":"ready","fed.hub_state":"ok","fed.hub_never_linked":false}),
        ),
        setup_hub_call(
            "entorhinal",
            "identity_log.enable",
            json!({}),
            Ok(json!({"state":"enabled"})),
        ),
    ]
}

/// The vault recovery step reads Connected Devices first, to tell a first
/// computer from one whose existing vault may already belong to a fleet.
fn setup_recovery_devices_read(reply: Value) -> ScriptedControlStep {
    setup_call(
        "setup-recovery",
        "callosum",
        "callosum.devices_read",
        json!({}),
        Ok(reply),
    )
}

fn setup_call(
    session: &str,
    module: &str,
    method: &str,
    params: Value,
    reply: Result<Value, subc_protocol::ErrorBody>,
) -> ScriptedControlStep {
    ScriptedControlStep {
        expected: ClientControlRequest::RouteOpen {
            target: RouteTarget::ManagementSurface {
                module_id: module.into(),
            },
            identity: BindIdentity::new("ck", session),
            busy_refusals: None,
            consumer_identity: None,
            consumer_capabilities: None,
            role_versions: None,
            admission_facts: None,
            scope: None,
        },
        action: ScriptedControlAction::RouteUnary {
            request: json!({"method": method, "params": params}),
            reply,
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_first_computer_puts_the_registry_refusal_in_the_log_not_the_summary() {
    let fixture = SetupFixture::installed("ck-setup-registry-key-missing");
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));
    // Setup opens one connection for the vault recovery step, then another for the hub.
    let mut daemon = ScriptedDaemon::start_sessions(
        "ck-setup-registry-key-missing",
        vec![
            vec![vault_is_open()],
            vec![vault_is_open()],
            vec![setup_recovery_devices_read(
                json!({"hub":{"source":"self"},"self":{"fingerprint":"local"},"devices":[]}),
            )],
            vec![
                setup_hub_call(
                    "callosum",
                    "callosum.devices_read",
                    json!({}),
                    Ok(json!({"hub":{"source":"self"},"self":{"fingerprint":"local"},"devices":[]})),
                ),
                ScriptedControlStep {
                    expected: ClientControlRequest::SupervisorHealthProbe {
                        module_id: "ckbus".into(),
                    },
                    action: ScriptedControlAction::Reply(Box::new(
                        ClientControlResponse::SupervisorHealthProbe {
                            module_id: "ckbus".into(),
                            status: subc_protocol::session::HealthStatus::Ok,
                            detail: None,
                            metrics: Some(json!({"fed.hub_setup":"ready","fed.hub_state":"ok"})),
                            summary: None,
                        },
                    )),
                },
                setup_hub_call(
                    "entorhinal",
                    "identity_log.enable",
                    json!({}),
                    Err(subc_protocol::ErrorBody::new(
                        "epoch_key_unavailable",
                        "the vault has no fleet epoch key",
                    )),
                ),
            ],
        ],
    )
    .await;
    let state = fixture._root.path().join("registry-state");
    let output = fixture
        .command(&index, &["setup", "claustrum", "--first-computer"])
        .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .env("XDG_STATE_HOME", &state)
        .output()
        .unwrap();
    daemon.assert_complete().await;
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(!stdout.contains("Waiting for your approval"));
    assert!(!stdout.contains("epoch_key_unavailable"));
    assert!(!stdout.contains("the vault has no fleet epoch key"));
    assert!(stdout.contains("Fonsos and projects aren't kept in sync yet: this computer is missing a key that syncing needs. Run `ck projects log enable` later."));
    let log_dir = if cfg!(windows) {
        fixture.data_home.join("cortexkit/setup")
    } else {
        state.join("cortexkit/setup")
    };
    assert!(fs::read_dir(log_dir).unwrap().any(|entry| {
        fs::read_to_string(entry.unwrap().path()).unwrap().contains(
            "identity_log.enable refused (epoch_key_unavailable): the vault has no fleet epoch key",
        )
    }));
}

/// Places the test CLI in the fixture's `cmd` folder, where the bootstrap
/// installer puts `ck`, and records it in the manifest as setup's own. It
/// keeps its `ckdev-` name, so no test process runs under a production name;
/// `ckni` is placed beside it all the same.
fn place_managed_ck(fixture: &SetupFixture) -> PathBuf {
    let cortexkit = fixture.data_home.join("cortexkit");
    let cmd = cortexkit.join("cmd");
    fs::create_dir_all(&cmd).unwrap();
    let published = cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_ck-under-test"));
    let placed = cmd.join(published.file_name().unwrap());
    fs::copy(&published, &placed).unwrap();
    // Setup identifies the running ck by its canonical path.
    let ck = fs::canonicalize(&placed).unwrap();
    let manifest_path = cortexkit.join("installer-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["mutations"].as_array_mut().unwrap().push(json!({
        "kind": "managed-binary",
        "path": ck,
        "component": "core",
    }));
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    ck
}

fn manifest_rows(fixture: &SetupFixture, kind: &str) -> Vec<Value> {
    let manifest: Value = serde_json::from_slice(
        &fs::read(fixture.data_home.join("cortexkit/installer-manifest.json")).unwrap(),
    )
    .unwrap();
    manifest["mutations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["kind"] == kind)
        .cloned()
        .collect()
}

#[test]
fn setup_puts_ckni_beside_the_managed_ck_and_then_has_nothing_to_do() {
    let fixture = SetupFixture::installed("ck-setup-ckni");
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let ck = place_managed_ck(&fixture);
    let ckni = ck.with_file_name(if cfg!(windows) { "ckni.exe" } else { "ckni" });
    let index = serve_signed_index(|base| setup_index(base, None));
    let run = |args: &[&str]| {
        fixture
            .command_from(Command::new(&ck), &index, args)
            .output()
            .unwrap()
    };
    let (verb, done) = if cfg!(windows) {
        ("would copy ck to ckni at ", "  copied ck to ")
    } else {
        ("would link ckni to ck at ", "  linked ")
    };

    let preview = run(&["setup", "claustrum", "--dry-run", "--verbose"]);
    assert_exit(&preview, 0);
    assert!(
        text(&preview.stdout).contains(verb),
        "stdout: {}",
        text(&preview.stdout)
    );
    assert!(
        fs::symlink_metadata(&ckni).is_err(),
        "a dry run placed ckni"
    );

    let applied = run(&["setup", "claustrum", "--verbose"]);
    assert_exit(&applied, 0);
    assert!(
        text(&applied.stdout).contains(done),
        "stdout: {}",
        text(&applied.stdout)
    );
    assert_eq!(fs::read(&ckni).unwrap(), fs::read(&ck).unwrap());
    let rows = manifest_rows(&fixture, "managed-link");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(Path::new(rows[0]["path"].as_str().unwrap()), ckni);
    #[cfg(unix)]
    {
        assert_eq!(
            fs::read_link(&ckni).unwrap(),
            Path::new(ck.file_name().unwrap())
        );
        assert_eq!(rows[0]["mechanism"], "symlink");
    }
    #[cfg(windows)]
    {
        assert!(fs::symlink_metadata(&ckni).unwrap().file_type().is_file());
        assert_eq!(rows[0]["mechanism"], "copy");
    }
    // Setup touched nothing else in ck's folder.
    let mut names = fs::read_dir(ck.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    let mut expected = vec![
        ck.file_name().unwrap().to_string_lossy().into_owned(),
        ckni.file_name().unwrap().to_string_lossy().into_owned(),
    ];
    expected.sort();
    assert_eq!(names, expected);

    let again = run(&["setup", "claustrum"]);
    assert_exit(&again, 0);
    assert_setup_maintenance_summary(&again);
}

/// Run from a byte copy named `ckni` (how Windows places it; on Unix a
/// regular file named `ckni` also keeps that name when its path is
/// canonicalized, unlike a symlink), setup acts on the `ck` beside the copy:
/// the plan adopts `ck`, the installer's unowned placement, rather than the
/// `ckni` it was started as. A setup that took the copy for `ck` would adopt
/// the copy and leave `ck` unmanaged, and an upgrade would replace the copy
/// instead.
#[test]
fn setup_run_from_a_ckni_copy_acts_on_the_ck_beside_it() {
    let fixture = SetupFixture::installed("ck-setup-from-ckni-copy");
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let cortexkit = fixture.data_home.join("cortexkit");
    let cmd = cortexkit.join("cmd");
    fs::create_dir_all(&cmd).unwrap();
    let published = cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_ck-under-test"));
    let (ck_name, ckni_name) = if cfg!(windows) {
        ("ck.exe", "ckni.exe")
    } else {
        ("ck", "ckni")
    };
    // `ck` is a placement the installer made and setup has not adopted yet.
    // Nothing executes it in a dry run; only the `ckni` copy runs.
    fs::copy(&published, cmd.join(ck_name)).unwrap();
    fs::copy(&published, cmd.join(ckni_name)).unwrap();
    let ck = fs::canonicalize(cmd.join(ck_name)).unwrap();
    let ckni = fs::canonicalize(cmd.join(ckni_name)).unwrap();
    // The copy is on record as setup's own, so it is not refused as unowned.
    let manifest_path = cortexkit.join("installer-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["mutations"].as_array_mut().unwrap().push(json!({
        "kind": "managed-link",
        "path": ckni,
        "links_to": ck,
        "mechanism": "copy",
        "sha256": format!("{:x}", Sha256::digest(fs::read(&ckni).unwrap())),
    }));
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let index = serve_signed_index(|base| setup_index(base, None));

    let output = fixture
        .command_from(
            Command::new(&ckni),
            &index,
            &["setup", "--dry-run", "--verbose"],
        )
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    let adopted: Vec<&str> = stdout
        .lines()
        .filter_map(|line| {
            line.split_once(". would adopt ")?
                .1
                .strip_suffix(" as the managed ck binary")
        })
        .collect();
    assert_eq!(
        adopted.len(),
        1,
        "the plan adopts exactly one ck:\n{stdout}"
    );
    assert_eq!(
        Path::new(adopted[0]).file_name().unwrap(),
        ck_name,
        "setup run from the ckni copy adopted {} instead of {}:\n{stdout}",
        adopted[0],
        ck.display()
    );
    // The adopted path is that ck, not a ck elsewhere with the same name.
    let relative = cmd.join(ck_name);
    let relative = relative
        .strip_prefix(&fixture.home)
        .unwrap()
        .display()
        .to_string();
    assert!(
        adopted[0].ends_with(&relative),
        "{} is not {relative}",
        adopted[0]
    );
}

#[test]
fn setup_refuses_a_ckni_it_did_not_install_and_changes_nothing() {
    let fixture = SetupFixture::installed("ck-setup-ckni-unowned");
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let ck = place_managed_ck(&fixture);
    let ckni = ck.with_file_name(if cfg!(windows) { "ckni.exe" } else { "ckni" });
    fs::write(&ckni, b"someone else's ckni").unwrap();
    let manifest = fs::read(fixture.data_home.join("cortexkit/installer-manifest.json")).unwrap();
    let index = serve_signed_index(|base| setup_index(base, None));

    let output = fixture
        .command_from(Command::new(&ck), &index, &["setup"])
        .output()
        .unwrap();
    assert_exit(&output, 1);
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with("ck setup did not install ")
            && stdout.ends_with(&format!(
                "{}, so it won't replace it. Move it aside and run ck setup again. Nothing was changed.\n",
                ckni.file_name().unwrap().to_string_lossy()
            )),
        "stdout: {stdout}"
    );
    assert_eq!(fs::read(&ckni).unwrap(), b"someone else's ckni");
    assert_eq!(
        fs::read(fixture.data_home.join("cortexkit/installer-manifest.json")).unwrap(),
        manifest
    );
}

#[cfg(unix)]
fn set_setup_managed_modes(fixture: &SetupFixture) {
    use std::os::unix::fs::PermissionsExt;

    let cortexkit = fixture.data_home.join("cortexkit");
    let binary_dir = cortexkit.join("bin");
    let config = fixture.config_home.join("cortexkit/subc.jsonc");
    let config_dir = config.parent().unwrap().to_path_buf();
    let manifest = cortexkit.join("installer-manifest.json");
    for (path, mode) in [
        (&cortexkit, 0o700),
        (&binary_dir, 0o755),
        (&config_dir, 0o700),
        (&config, 0o600),
        (&manifest, 0o644),
    ] {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    for binary in [
        "ck-subc",
        "ck-subc-mcp",
        "ck-script-runner-bun",
        "ck-script-runner-python",
        "ck-aft",
        "ck-claustrum",
        "ck-auth",
        "ck-insula",
    ] {
        fs::set_permissions(
            fixture_binary_path(&binary_dir, binary),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
}

/// A pending repair that requires plan confirmation on an installed computer.
#[cfg(unix)]
fn loosen_setup_binary_mode(fixture: &SetupFixture) {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(
        fixture_binary_path(&fixture.data_home.join("cortexkit/bin"), "ck-auth"),
        fs::Permissions::from_mode(0o777),
    )
    .unwrap();
}

// The executable in the setup archive fixture is a POSIX shell script.
#[cfg(not(windows))]
#[test]
fn setup_mc_verbose_apply_leaves_the_standalone_plugin_store_untouched() {
    let fixture = SetupFixture::installed("ck-setup-mc-apply");
    let plugin_dir = fixture.data_home.join("cortexkit/magic-context");
    fs::create_dir_all(&plugin_dir).unwrap();
    let plugin_store = plugin_dir.join("context.db");
    let sqlite = rusqlite::Connection::open(&plugin_store).unwrap();
    sqlite
        .execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER NOT NULL);
         INSERT INTO schema_migrations VALUES (105);
         CREATE TABLE compartments (id INTEGER PRIMARY KEY);
         INSERT INTO compartments VALUES (1);
         CREATE TABLE memories (id INTEGER PRIMARY KEY);
         CREATE TABLE tags (id INTEGER PRIMARY KEY);",
        )
        .unwrap();
    sqlite.close().unwrap();
    let store_before = fs::read(&plugin_store).unwrap();
    let archive = fixture_archive(
        fixture._root.path(),
        "ck-mc",
        "ck-mc ck-mc-alpha.22464bf2",
        12 * 1024 * 1024 + 102 * 1024,
    );
    let index = serve_signed_index(|base| setup_index(base, Some(&archive)));
    let output = fixture
        .command(&index, &["setup", "mc", "--verbose"])
        .env_remove("MAGIC_CONTEXT_TEST_DATA_DIR")
        .env_remove("MAGIC_CONTEXT_STORAGE_DIR")
        .output()
        .unwrap();

    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    let stdout = text(&output.stdout);
    for expected in [
        "Prepare the connection between your computers".to_string(),
        "  Connection between your computers: nothing changed".to_string(),
        format!(
            "Installing magic-context (ck-mc-alpha.22464bf2, {})",
            host_target()
        ),
        "  downloaded and verified ck-mc (12.1 MiB)".to_string(),
        format!(
            "  placed ~/.local/share/cortexkit/bin/{}",
            platform_binary("ck-mc")
        ),
        "  configured magic-context in ~/.config/cortexkit/subc.jsonc".to_string(),
        "Allow the message bus to use its keys".to_string(),
        "  Message bus keys: nothing changed".to_string(),
        "  registered with the service; magic-context ok".to_string(),
    ] {
        assert!(
            stdout.contains(&expected),
            "missing {expected:?}:\n{stdout}"
        );
    }
    assert!(!stdout.contains("setup plan:"), "stdout:\n{stdout}");
    assert!(
        !stdout.contains("proposed configuration diff:"),
        "stdout:\n{stdout}"
    );
    let config = fixture.config_home.join("cortexkit/subc.jsonc");
    let (_, document) = subc_jsonc::read_document(&config).unwrap();
    assert_eq!(
        document["modules"]["magic-context"]["registration_channel"],
        true
    );
    assert_eq!(fs::read(&plugin_store).unwrap(), store_before);
    assert!(!plugin_dir.join("mc.db").exists());
}

#[test]
fn setup_mc_missing_from_index_prints_instructions_for_ck_and_ckni() {
    let fixture = SetupFixture::installed("ck-setup-mc-unpublished");
    let index = serve_signed_index(|base| setup_index(base, None));
    let (_link, ckni) = ckni_command(&platform_binary("ckni"));
    let cases = [
        ("ck", fixture.command(&index, &["setup", "mc"])),
        ("ckni", fixture.command_from(ckni, &index, &["setup", "mc"])),
    ];
    let expected = concat!(
        "Magic Context's module (ck-mc) isn't published for public installs yet. ",
        "Magic Context runs fully inside its OpenCode and Pi plugin, so you don't ",
        "need the module. Install the plugin with:\n",
        "  OpenCode:    npx @cortexkit/magic-context@latest setup\n",
        "  Pi:          npx @cortexkit/magic-context@latest setup --harness pi\n",
        "  Oh My Pi:    npx @cortexkit/magic-context@latest setup --harness omp\n",
        "The module will install through `ck setup mc` once a release is published.\n",
    );

    for (face, mut command) in cases {
        let output = command.output().unwrap();
        assert_exit(&output, 0);
        assert!(output.stderr.is_empty(), "{face}: {}", text(&output.stderr));
        assert_eq!(text(&output.stdout), expected, "{face}");
    }
    let refused = fixture
        .command(&index, &["--json", "setup", "mc"])
        .output()
        .unwrap();
    assert_exit(&refused, 2);
    assert!(refused.stdout.is_empty());
    assert!(text(&refused.stderr).contains("--json is not supported for ck setup"));
}

#[cfg(not(windows))]
#[test]
fn upgrade_without_mc_index_entry_leaves_installed_mc_unchanged() {
    let fixture = UpgradeFixture::new("ck-upgrade-mc-unpublished");
    let mc_path = fixture
        .home
        .join(".local/share/cortexkit/bin")
        .join(platform_binary("ck-mc"));
    write_executable(&mc_path, "#!/bin/sh\necho 'ck-mc ck-mc-alpha.22464bf2'\n");
    let binary_before = fs::read(&mc_path).unwrap();
    let manifest = fixture
        .home
        .join(".local/share/cortexkit/installer-manifest.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    document["mutations"].as_array_mut().unwrap().push(json!({
        "kind": "managed-binary",
        "path": mc_path,
        "archive_sha256": "77".repeat(32),
    }));
    fs::write(&manifest, serde_json::to_vec(&document).unwrap()).unwrap();
    let manifest_before = fs::read(&manifest).unwrap();
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.1",
            &"22".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        )
    });

    for args in [&["upgrade", "--check"][..], &["upgrade"][..]] {
        let output = fixture
            .command(&index, args)
            .env("CK_TEST_MC_VERSION", "ck-mc-alpha.22464bf2")
            .output()
            .unwrap();

        assert_exit(&output, 0);
        assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
        let stdout = text(&output.stdout);
        if args.contains(&"--check") {
            assert!(stdout.starts_with("Everything is up to date"), "{stdout}");
            assert!(stdout.contains("ck-mc ck-mc-alpha.22464bf2"), "{stdout}");
        } else {
            assert_eq!(stdout, upgrade_hand_made_bus_output());
        }
        assert!(!stdout.contains("ck-mc →"), "{stdout}");
        assert_eq!(fs::read(&manifest).unwrap(), manifest_before);
        assert_eq!(fs::read(&mc_path).unwrap(), binary_before);
    }
}

#[test]
fn setup_definition_command_matches_inventory_binary_path() {
    let fixture = SetupFixture::installed("ck-definition-command");
    let manifest: Value = serde_json::from_slice(
        &fs::read(
            fixture
                .data_home
                .join("cortexkit")
                .join("installer-manifest.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let binary = manifest["mutations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| {
            entry["kind"] == "managed-binary"
                && entry["path"].as_str().is_some_and(|path| {
                    Path::new(path)
                        .file_name()
                        .is_some_and(|name| name == platform_binary("ck-subc").as_str())
                })
        })
        .expect("owned daemon binary");
    let expected = binary["path"].as_str().unwrap();
    for outdated in [false, true] {
        fixture.write_runtime_definition(outdated);
        let text = fs::read_to_string(runtime_definition(&fixture.home)).unwrap();
        let actual = if cfg!(windows) || cfg!(target_os = "macos") {
            let document = roxmltree::Document::parse(&text).unwrap();
            let command = if cfg!(windows) {
                document.descendants().find(|node| {
                    node.has_tag_name((
                        "http://schemas.microsoft.com/windows/2004/02/mit/task",
                        "Command",
                    ))
                })
            } else {
                document
                    .descendants()
                    .find(|node| node.has_tag_name("array"))
                    .and_then(|node| node.children().find(|node| node.has_tag_name("string")))
            }
            .expect("service executable element");
            command.text().unwrap().to_string()
        } else {
            // The daemon path is the first quoted word; the config store
            // argument follows it on the same line.
            text.lines()
                .find_map(|line| line.strip_prefix("ExecStart=\""))
                .and_then(|rest| rest.split_once('"'))
                .unwrap()
                .0
                .to_string()
        };
        assert_eq!(actual, expected, "the service command must spell the inventory-owned daemon path identically (outdated={outdated})");
    }
}

#[test]
fn setup_dry_run_shows_owned_service_definition_update_without_writing() {
    let fixture = SetupFixture::installed("ck-setup-definition-dry-run");
    fixture.write_runtime_definition(true);
    let definition = runtime_definition(&fixture.home);
    let before = fs::read(&definition).unwrap();
    let inventory = fixture.data_home.join("cortexkit/installer-manifest.json");
    let inventory_before = fs::read(&inventory).unwrap();
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup", "--dry-run", "--verbose"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("would update the service definition"),
        "{stdout}"
    );
    assert!(stdout.contains("restart after a crash"), "{stdout}");
    if cfg!(target_os = "macos") {
        assert!(
            stdout.contains("restarts the service and every module"),
            "{stdout}"
        );
    }
    assert_eq!(fs::read(&definition).unwrap(), before);
    assert_eq!(fs::read(&inventory).unwrap(), inventory_before);
}

#[cfg(not(windows))]
#[test]
fn setup_explicit_start_exits_one_when_login_start_cannot_be_enabled() {
    let fixture = SetupFixture::installed("ck-setup-explicit-start-refused");
    let root = fixture.data_home.join("cortexkit");
    let marker = root.join("stack-stopped");
    fs::write(&marker, "person stopped the stack").unwrap();
    fs::write(
        fixture.config_home.join("cortexkit/daemon.jsonc"),
        r#"{"confirm_module_control": true}"#,
    )
    .unwrap();
    write_fixture_daemon(&root.join("bin"), "0.17.9");
    write_executable(
        &fixture_binary_path(&root.join("bin"), "ck-subc"),
        r#"#!/bin/sh
case "$1" in
  --build-info) printf '%s\n' '{"build_git_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","build_lock_digest":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}' ;;
  --version) echo 'ck-subc 0.17.9' ;;
  *) exit 99 ;;
esac
"#,
    );
    let trace = fixture._root.path().join("service-manager.trace");
    let script = if cfg!(target_os = "macos") {
        r#"#!/bin/sh
echo "$1" >> "$FIXTURE_MANAGER_TRACE"
case "$1" in
  print) echo 'Could not find service "cortexkit.subc" in domain' >&2; exit 1 ;;
  print-disabled) echo '"cortexkit.subc" => disabled' ;;
  enable) exit 1 ;;
  *) exit 99 ;;
esac
"#
    } else {
        r#"#!/bin/sh
echo "$2" >> "$FIXTURE_MANAGER_TRACE"
case "$2" in
  is-enabled) echo disabled; exit 1 ;;
  is-active) echo inactive; exit 3 ;;
  show) echo "FragmentPath=$XDG_CONFIG_HOME/systemd/user/cortexkit-subc.service"; echo 'NeedDaemonReload=no' ;;
  daemon-reload) exit 0 ;;
  enable) exit 1 ;;
  *) exit 99 ;;
esac
"#
    };
    write_executable(&fixture.tools.join(service_manager_program()), script);
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup", "--yes", "--verbose"])
        .env_remove("CK_TEST_SETUP_CONTROL_OK")
        .env("CK_TEST_SETUP_PREFLIGHT_OK", "1")
        .env("FIXTURE_MANAGER_TRACE", &trace)
        .output()
        .unwrap();

    assert_exit(&output, 1);
    let combined = format!("{}{}", text(&output.stdout), text(&output.stderr));
    assert!(
        combined.contains("could not turn on login start (read back off)"),
        "{combined}"
    );
    let trace = fs::read_to_string(trace).unwrap();
    let read = if cfg!(target_os = "macos") {
        "print-disabled"
    } else {
        "is-enabled"
    };
    assert!(trace.contains(&format!("enable\n{read}\n")), "{trace}");
    assert!(
        !trace
            .lines()
            .any(|verb| matches!(verb, "bootstrap" | "kickstart" | "start" | "restart")),
        "{trace}"
    );
    assert_eq!(
        fs::read_to_string(marker).unwrap(),
        "person stopped the stack"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn setup_explicit_start_checks_login_before_the_authorization_fallback() {
    let fixture = SetupFixture::installed("ck-setup-authorization-start-refused");
    fs::write(
        fixture.config_home.join("cortexkit/daemon.jsonc"),
        r#"{"confirm_module_control": true}"#,
    )
    .unwrap();
    let trace = fixture._root.path().join("service-manager.trace");
    write_executable(
        &fixture.tools.join("systemctl"),
        r#"#!/bin/sh
echo "$2" >> "$FIXTURE_MANAGER_TRACE"
case "$2" in
  is-enabled)
    if [ -f "$FIXTURE_MANAGER_TRACE.attempted" ]; then echo disabled; exit 1; fi
    echo enabled ;;
  is-active) echo inactive; exit 3 ;;
  show) echo "FragmentPath=$XDG_CONFIG_HOME/systemd/user/cortexkit-subc.service" ;;
  enable) touch "$FIXTURE_MANAGER_TRACE.attempted" ;;
  *) exit 99 ;;
esac
"#,
    );
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup", "--yes", "--verbose"])
        .env_remove("CK_TEST_SETUP_CONTROL_OK")
        .env("CK_TEST_SETUP_PREFLIGHT_OK", "1")
        .env("FIXTURE_MANAGER_TRACE", &trace)
        .output()
        .unwrap();

    assert_exit(&output, 1);
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("could not turn on login start (read back off)"),
        "{stderr}"
    );
    let trace = fs::read_to_string(trace).unwrap();
    assert!(trace.ends_with("enable\nis-enabled\n"), "{trace}");
    assert!(
        !trace
            .lines()
            .any(|verb| matches!(verb, "start" | "restart" | "daemon-reload")),
        "{trace}"
    );
}

#[cfg(not(windows))]
#[test]
fn setup_mc_dry_run_has_future_steps_and_the_config_diff() {
    let fixture = SetupFixture::installed("ck-setup-mc-dry-run");
    fs::set_permissions(
        fixture.config_home.join("cortexkit"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let archive = fixture_archive(
        fixture._root.path(),
        "ck-mc",
        "ck-mc ck-mc-alpha.22464bf2",
        12 * 1024 * 1024 + 102 * 1024,
    );
    let index = serve_signed_index(|base| setup_index(base, Some(&archive)));
    let output = fixture
        .command(&index, &["setup", "mc", "--dry-run", "--verbose"])
        .output()
        .unwrap();

    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    for line in [
        "  1. would tighten permissions on existing CortexKit paths".to_string(),
        "  2. would download and verify ck-mc (12.1 MiB)".to_string(),
        format!(
            "  3. would place ~/.local/share/cortexkit/bin/{}",
            platform_binary("ck-mc")
        ),
        "  4. would configure magic-context in ~/.config/cortexkit/subc.jsonc".to_string(),
        // Magic Context is placed before the vault, so its grants follow the
        // vault's place in the plan, after its own registration.
        "  5. would register magic-context with the service and check its health".to_string(),
        "  6. would ensure mc vault grants".to_string(),
        "  7. would Allow the message bus to use its keys".to_string(),
        "  8. would Prepare the connection between your computers".to_string(),
        "proposed configuration diff:".to_string(),
        "+    \"magic-context\": {".to_string(),
        "+      \"registration_channel\": true".to_string(),
    ] {
        assert!(
            stdout.contains(&line),
            "missing {line:?} in stdout:\n{stdout}"
        );
    }
    assert!(
        !stdout.contains("observe alpha platform support"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("validate with ck daemon triage"),
        "{stdout}"
    );
}

#[test]
fn setup_synapse_without_a_host_asset_is_one_complete_refusal_line() {
    let fixture = SetupFixture::installed("ck-setup-synapse-unavailable");
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup", "synapse"])
        .output()
        .unwrap();

    assert_exit(&output, 1);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        format!(
            "synapse has no {} release yet; nothing was installed.\n",
            host_target()
        )
    );
}

#[test]
fn setup_share_keys_help_and_misuse_do_not_need_a_daemon() {
    let usage = "ck setup share-keys --with <paired-computer>";
    let help = ck_command().args(["setup", "--help"]).output().unwrap();
    assert_exit(&help, 0);
    assert!(text(&help.stdout).contains("share-keys"));
    let help = ck_command()
        .args(["setup", "share-keys", "--help"])
        .output()
        .unwrap();
    assert_exit(&help, 0);
    assert!(text(&help.stdout).contains(usage));
    let missing = ck_command().args(["setup", "share-keys"]).output().unwrap();
    assert_exit(&missing, 2);
    assert!(text(&missing.stderr).contains(usage));
    for (args, option) in [
        (&["setup", "share-keys", "--with"][..], "--with"),
        (
            &["setup", "share-keys", "--with", "Other PC", "--dry-run"][..],
            "--dry-run",
        ),
    ] {
        let output = ck_command().args(args).output().unwrap();
        assert_exit(&output, 2);
        let error = text(&output.stderr);
        assert!(error.contains(option));
        assert!(error.contains("ck setup share-keys --help"));
    }
}

#[test]
fn setup_plexus_dry_run_lists_programs_catalog_and_grants_without_agent_policy() {
    let fixture = SetupFixture::installed("ck-setup-plexus-plan");
    // The programs for local MCP servers are offered only when the installed
    // daemon is from the release that lists them.
    write_fixture_daemon(&fixture.data_home.join("cortexkit/bin"), "0.17.9");
    let index = serve_signed_index(|base| {
        let (mut index, blobs) = setup_index(base, None);
        let asset = |name| fixture_asset(format!("{base}/{name}.zip"), "12".repeat(32), 100, None);
        index["components"]["entorhinal"] = index_component(
            "v0.1.0",
            Some("0.1.0"),
            &host_target(),
            [("ck-entorhinal", asset("ck-entorhinal"))],
        );
        let target = if cfg!(windows) {
            "linux-x64".into()
        } else {
            host_target()
        };
        index["components"]["plexus"] = index_component(
            "v0.1.0",
            Some("0.1.0"),
            &target,
            ["ck-plexus", "ck-plexus-admin", "ck-plexus-catalog"].map(|name| (name, asset(name))),
        );
        for name in ["ck-mcp-stdio-adapter", "ck-sandbox-launch"] {
            index["components"]["core"]["assets"][host_target()][name] = asset(name);
        }
        (index, blobs)
    });
    let output = fixture
        .command(
            &index,
            &["setup", "--with", "plexus", "--dry-run", "--verbose"],
        )
        .output()
        .unwrap();
    let stdout = text(&output.stdout);
    if cfg!(windows) {
        assert_exit(&output, 1);
        assert!(
            stdout.contains(&format!("ck-plexus-{}.zip", host_target())),
            "{stdout}"
        );
        assert!(!stdout.contains("not offered on Windows"), "{stdout}");
        return;
    }
    assert_exit(&output, 0);
    assert!(
        stdout.contains("plexus needs entorhinal; it will be installed too"),
        "{stdout}"
    );
    let plan = stdout
        .lines()
        .filter_map(|line| line.split_once(". would ").map(|(_, step)| step))
        .filter(|step| step.contains("plexus") || step.contains("Plexus"))
        .map(|step| {
            // Normalize scratch paths so the golden plan checks phase order and
            // destination roles, not the host-specific spelling of a scratch path.
            if step.starts_with("place ") {
                format!("place bin/{}", step.rsplit('/').next().unwrap())
            } else if step.starts_with("configure ") {
                "configure plexus in subc.jsonc".into()
            } else if step.starts_with("verify and replace") {
                "verify and replace the Plexus catalog at cortexkit/plexus/catalog".into()
            } else {
                step.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_eq!(plan, include_str!("golden/piped/setup-plexus-plan.txt"));
    assert!(
        stdout.contains("+    \"plexus\": {") && stdout.contains("\"registration_channel\": true"),
        "{stdout}"
    );
    // The programs for local MCP servers come after Service Connections.
    let step = |text: &str| {
        stdout
            .lines()
            .position(|line| line.contains(". would ") && line.contains(text))
            .unwrap_or_else(|| panic!("missing step {text}: {stdout}"))
    };
    assert!(step("check its health") < step("install the programs for local MCP servers"));
    step("bin/ck-sandbox-launch");
    step("bin/ck-mcp-stdio-adapter");
    step("would add mcp-stdio-adapter to ");
    let data = fixture.data_home.join("cortexkit");
    assert!(!data.join("bin/ck-mcp-stdio-adapter").exists());
    assert!(!data.join("bin/ck-plexus").exists());
    assert!(!data.join("plexus/catalog").exists());
    assert!(!fixture.config_home.join("cortexkit/plexus.jsonc").exists());
}

#[test]
fn setup_basal_dry_run_lists_the_pair_and_its_needs() {
    let fixture = SetupFixture::installed("ck-setup-basal-plan");
    let index = serve_signed_index(|base| {
        let (mut index, blobs) = setup_index(base, None);
        let asset = |name| fixture_asset(format!("{base}/{name}.zip"), "12".repeat(32), 100, None);
        for (component, binary) in [
            ("cingulate", "ck-cingulate"),
            ("entorhinal", "ck-entorhinal"),
        ] {
            index["components"][component] = index_component(
                "v0.1.0",
                Some("0.1.0"),
                &host_target(),
                [(binary, asset(binary))],
            );
        }
        let target = if cfg!(windows) {
            "linux-x64".into()
        } else {
            host_target()
        };
        index["components"]["basal"] = index_component(
            "v0.2.0",
            Some("0.2.0"),
            &target,
            ["ck-basal", "ck-basal-worker"].map(|name| (name, asset(name))),
        );
        (index, blobs)
    });
    let output = fixture
        .command(
            &index,
            &["setup", "--with", "basal", "--dry-run", "--verbose"],
        )
        .output()
        .unwrap();
    let stdout = text(&output.stdout);
    if cfg!(windows) {
        assert_exit(&output, 1);
        assert!(
            stdout.contains(&format!("ck-basal-{}.zip", host_target())),
            "{stdout}"
        );
        assert!(!stdout.contains("not offered on Windows"), "{stdout}");
        return;
    }
    assert_exit(&output, 0);
    assert!(
        stdout.contains("basal needs cingulate and entorhinal; they will be installed too"),
        "{stdout}"
    );
    let plan = stdout
        .lines()
        .filter_map(|line| line.split_once(". would ").map(|(_, step)| step))
        .filter(|step| step.contains("basal"))
        .map(|step| {
            if step.starts_with("place ") {
                format!("place bin/{}", step.rsplit('/').next().unwrap())
            } else if step.starts_with("configure ") {
                "configure basal in subc.jsonc".into()
            } else {
                step.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_eq!(plan, include_str!("golden/piped/setup-basal-plan.txt"));
    assert!(!fixture.data_home.join("cortexkit/bin/ck-basal").exists());
}

#[test]
fn bare_setup_dry_run_plans_the_new_stack_modules_from_the_signed_index() {
    let fixture = SetupFixture::installed("ck-setup-stack-plan");
    let index = serve_signed_index(setup_stack_index);
    let output = fixture
        .command(&index, &["setup", "--dry-run", "--verbose"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    #[cfg(not(windows))]
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("Setup installs ") && line.ends_with(" parts (1 MB).")),
        "{stdout}"
    );
    let bin = fixture.data_home.join("cortexkit/bin");
    for (label, id, binaries, grant) in [
        ("callosum", "callosum", &["ck-callosum"][..], true),
        (
            "thalamus",
            "thalamus-harness",
            &["ck-thalamus-harness"][..],
            true,
        ),
        ("prefrontal", "prefrontal", &["ck-prefrontal"][..], true),
        ("occipital", "occipital", &["ck-occipital"][..], false),
        ("colliculus", "colliculus", &["ck-colliculus"][..], true),
        ("engram", "engram", &["ck-engram"][..], true),
    ] {
        assert!(
            stdout.contains(&format!("would configure {id} in ")),
            "{stdout}"
        );
        assert!(stdout.contains(&format!("+    \"{id}\": {{")), "{stdout}");
        assert_eq!(
            stdout.contains(&format!("would ensure {label} vault grants")),
            grant,
            "{stdout}"
        );
        for binary in binaries {
            assert!(
                stdout.contains(&format!("would download and verify {binary} (")),
                "{stdout}"
            );
            assert!(!bin.join(platform_binary(binary)).exists());
        }
    }
    for capability in ["app-server/v1", "tool-display/v1"] {
        assert!(
            stdout.contains(&format!("\"{capability}\": \"occipital\"")),
            "{stdout}"
        );
    }
    let profile = fixture
        .data_home
        .join("cortexkit")
        .join("callosum")
        .join("fed-profile.json");
    assert!(
        !stdout
            .lines()
            .any(|line| line.contains("would write") && line.contains("fed-profile.json")),
        "{stdout}"
    );
    assert!(!profile.exists());
    assert!(
        !stdout.contains("Remote Builds") && !stdout.contains("ck-motor"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("Chat Bots") && !stdout.contains("ck-wernicke"),
        "{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn setup_basal_places_the_unmodified_pair_and_writes_only_one_reserved_entry() {
    const REVISION: &str = "0123456789abcdef0123456789abcdef01234567";
    let fixture = SetupFixture::installed("ck-setup-basal-placement");
    let programs = [
        ("cingulate", "ck-cingulate", "ck-cingulate 0.1.0".to_owned()),
        (
            "entorhinal",
            "ck-entorhinal",
            "ck-entorhinal 0.1.0".to_owned(),
        ),
        ("basal", "ck-basal", format!("ck-basal 0.2.0 ({REVISION})")),
        (
            "basal",
            "ck-basal-worker",
            format!("ck-basal-worker 0.7.0 ({REVISION})"),
        ),
    ];
    let index = serve_signed_index(|base| {
        let (mut index, mut blobs) = setup_index(base, None);
        let target = host_target();
        for component in ["cingulate", "entorhinal", "basal"] {
            index["components"][component] = index_component("v0.1.0", Some("0.1.0"), &target, []);
        }
        for (component, binary, version) in &programs {
            let archive = if *binary == "ck-entorhinal" {
                stored_zip(&[(
                    binary,
                    br#"#!/bin/sh
case "$1" in
  --manifest) echo '{"manifest":{"cli_faces":[{"name":"projects","binary":"ck-entorhinal"},{"name":"test-new-face","binary":"ck-entorhinal"}]}}' ;;
  --version) echo 'ck-entorhinal 0.1.0' ;;
  --ck-domain) test "${0##*/}" = ck-projects && echo 'Projects' ;;
  log) test "${0##*/}" = ck-projects && echo "$*" ;;
  *) exit 64 ;;
esac
"#,
                )])
            } else {
                fixture_archive(fixture._root.path(), binary, version, 0)
            };
            let path = format!("/{binary}.zip");
            index["components"][*component]["assets"][&target][*binary] = fixture_asset(
                format!("{base}{path}"),
                sha256_hex(&archive),
                archive.len() as u64,
                (*binary == "ck-basal").then_some(REVISION),
            );
            blobs.insert(path, archive);
        }
        (index, blobs)
    });
    let output = fixture
        .command(&index, &["setup", "--with", "basal"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let data = fixture.data_home.join("cortexkit");
    let bin = data.join("bin");
    for face in ["ck-projects", "ck-test-new-face"] {
        assert_eq!(
            fs::read_link(bin.join(face)).unwrap(),
            bin.join("ck-entorhinal")
        );
    }
    let projects = fixture
        .command(&index, &["projects", "log", "enable"])
        .output()
        .unwrap();
    assert_exit(&projects, 0);
    assert_eq!(text(&projects.stdout).trim(), "log enable");
    for (_, binary, version) in &programs[2..] {
        assert_eq!(
            fs::read(bin.join(binary)).unwrap(),
            format!("#!/bin/sh\necho '{version}'\n").into_bytes()
        );
    }
    let config_home = fixture.config_home.join("cortexkit");
    let config = fs::read_to_string(config_home.join("subc.jsonc")).unwrap();
    let config: Value = serde_json::from_str(&subc_jsonc::jsonc_to_json(&config).unwrap()).unwrap();
    assert_eq!(
        config["modules"]["basal"],
        json!({"program": bin.join("ck-basal"), "reserved": true, "registration_channel": true})
    );
    assert!(config["modules"].get("basal-worker").is_none());
    assert!(!config_home.join("basal.jsonc").exists());
    assert!(!data.join("basal").exists());
}

#[test]
fn setup_verbose_keeps_every_preexisting_outcome_line() {
    let fixture = SetupFixture::installed("ck-setup-verbose");
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup", "--verbose"])
        .output()
        .unwrap();

    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    for outcome in [
        "  outcome: no-op: CortexKit is already correct",
        "  outcome: no-op: per-user runtime is already registered and live",
    ] {
        assert!(stdout.contains(outcome), "missing {outcome:?}:\n{stdout}");
    }
}

#[cfg(unix)]
#[test]
fn setup_thalamus_installs_the_binary_without_the_bundled_host_plugins() {
    let fixture = SetupFixture::installed("ck-setup-thalamus-placement");
    let index = serve_signed_index(|base| {
        let (mut index, mut blobs) = setup_index(base, None);
        let archive = thalamus_fixture_archive();
        let path = "/ck-thalamus-harness.zip";
        index["components"]["thalamus"] = index_component(
            "v0.1.0",
            Some("0.1.0"),
            &host_target(),
            [(
                "ck-thalamus-harness",
                fixture_asset(
                    format!("{base}{path}"),
                    sha256_hex(&archive),
                    archive.len() as u64,
                    Some("0.1.0"),
                ),
            )],
        );
        blobs.insert(path.to_owned(), archive);
        (index, blobs)
    });
    let output = fixture
        .command(&index, &["setup", "thalamus"])
        .output()
        .unwrap();
    assert_exit(&output, 0);

    let data = fixture.data_home.join("cortexkit");
    let bin = data.join("bin");
    assert!(bin.join("ck-thalamus-harness").is_file());
    for folder in ["opencode2-plugin", "pi-extension", "claude-code-plugin"] {
        assert!(!bin.join(folder).exists());
        assert!(!data.join(folder).exists());
    }
    let config_home = fixture.config_home.join("cortexkit");
    let config = fs::read_to_string(config_home.join("subc.jsonc")).unwrap();
    let config: Value = serde_json::from_str(&subc_jsonc::jsonc_to_json(&config).unwrap()).unwrap();
    assert_eq!(
        config["modules"]["thalamus-harness"],
        json!({
            "program": bin.join("ck-thalamus-harness"),
            "reserved": true,
            "registration_channel": true,
            "carry_containment": true,
        })
    );
    assert!(config["modules"].get("thalamus").is_none());
    assert!(!config_home.join("thalamus-harness.jsonc").exists());
}

#[cfg(unix)]
#[test]
fn setup_callosum_uses_defaults_and_keeps_owned_legacy_profile_until_uninstall() {
    let fixture = SetupFixture::installed("ck-setup-callosum-profile");
    let index = serve_signed_index(|base| {
        let (mut index, mut blobs) = setup_index(base, None);
        let archive = fixture_archive(fixture._root.path(), "ck-callosum", "ck-callosum 0.1.0", 0);
        let path = "/ck-callosum.zip";
        index["components"]["callosum"] = index_component(
            "v0.1.0",
            Some("0.1.0"),
            &host_target(),
            [(
                "ck-callosum",
                fixture_asset(
                    format!("{base}{path}"),
                    sha256_hex(&archive),
                    archive.len() as u64,
                    Some("0.1.0"),
                ),
            )],
        );
        blobs.insert(path.to_owned(), archive);
        (index, blobs)
    });
    let setup = || {
        fixture
            .command(&index, &["setup", "callosum"])
            .output()
            .unwrap()
    };
    assert_exit(&setup(), 0);
    let data = fixture.data_home.join("cortexkit");
    let home = data.join("callosum");
    let path = home.join("fed-profile.json");
    assert!(!path.exists());
    let config = fs::read_to_string(fixture.config_home.join("cortexkit/subc.jsonc")).unwrap();
    let config: Value = serde_json::from_str(&subc_jsonc::jsonc_to_json(&config).unwrap()).unwrap();
    assert_eq!(
        config["modules"]["callosum"],
        json!({
            "program": data.join("bin/ck-callosum"),
            "reserved": true,
            "registration_channel": true,
            "reserved_prefixes": ["fed:"],
            "env": { "FED_PROFILE": &path },
        })
    );

    fs::create_dir_all(&home).unwrap();
    let operator_edit = b"{\"listen_addr\":\"127.0.0.1:7841\"}\n";
    fs::write(&path, operator_edit).unwrap();
    let manifest = data.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let receipt = json!({"kind": "settings-receipt", "path": &path});
    inventory["mutations"]
        .as_array_mut()
        .unwrap()
        .push(receipt.clone());
    fs::write(&manifest, serde_json::to_vec_pretty(&inventory).unwrap()).unwrap();
    assert_exit(&setup(), 0);
    assert_eq!(fs::read(&path).unwrap(), operator_edit);
    let inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    assert!(inventory["mutations"]
        .as_array()
        .unwrap()
        .contains(&receipt));

    let output = fixture
        .command(&index, &["setup", "--uninstall", "--yes"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let said = String::from_utf8_lossy(&output.stdout);
    let removed = said
        .lines()
        .find_map(|line| {
            line.strip_prefix("Done. ")?
                .strip_suffix(" parts were removed.")
        })
        .unwrap_or_else(|| panic!("{said}"));
    let (done, all) = removed.split_once(" of ").unwrap();
    assert!(done == all && done != "1", "{said}");
    assert!(!said.contains("Recovery key"), "{said}");
    assert!(!path.exists());
    let inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    assert!(!inventory["mutations"]
        .as_array()
        .unwrap()
        .contains(&receipt));
}

// The apply path registers and starts the daemon through the service
// manager, which these tests stand in for with a script on PATH. Windows
// process creation searches System32 before PATH, so a fixture named
// `schtasks.exe` can never shadow the real one and the real one refuses the
// task it cannot find. The Windows registration path is exercised by the
// setup-runtime CI job against a real scheduled task instead.
#[cfg(not(windows))]
fn fresh_setup_index(base: &str, fixture: &SetupFixture) -> (Value, BTreeMap<String, Vec<u8>>) {
    let subc = fixture_archive(fixture._root.path(), "ck-subc", "ck-subc 0.17.10", 0);
    let mcp = fixture_archive(
        fixture._root.path(),
        "ck-subc-mcp",
        "ck-subc-mcp 0.17.10",
        0,
    );
    let target = host_target();
    let mut assets = BTreeMap::new();
    assets.insert("/ck-subc.zip".to_string(), subc.clone());
    assets.insert("/ck-subc-mcp.zip".to_string(), mcp.clone());
    let runner = fixture_archive(
        fixture._root.path(),
        "ck-script-runner-bun",
        "ck-script-runner-bun 0.1.0 (Bun 1.4.4)",
        0,
    );
    assets.insert("/runner.zip".to_string(), runner.clone());
    let python = fixture_archive(
        fixture._root.path(),
        "ck-script-runner-python",
        "ck-script-runner-python 0.1.0 (CPython 3.13.18)",
        0,
    );
    assets.insert("/python.zip".to_string(), python.clone());
    let (nats_engine, nats_server) = nats_fixture_archives(fixture);
    assets.insert("/nats-engine.zip".to_string(), nats_engine.clone());
    assets.insert("/nats-server.zip".to_string(), nats_server.clone());
    let bus = message_bus_fixture_asset(base, &mut assets, "ck-bus");
    let vault = vault_fixture_release(base, &mut assets, &target);
    let account = account_fixture_release(base, &mut assets, &target);
    (
        json!({
            "schema": 1,
            "channel": "alpha",
            "generated_at_ms": now_ms(),
            "components": {
                "core": index_component(
                    "subc-core-v0.17.10",
                    Some("0.17.10"),
                    &target,
                    [
                        ("ck-subc", fixture_asset(format!("{base}/ck-subc.zip"), sha256_hex(&subc), subc.len() as u64, Some("0.17.10"))),
                        ("ck-subc-mcp", fixture_asset(format!("{base}/ck-subc-mcp.zip"), sha256_hex(&mcp), mcp.len() as u64, Some("0.17.10"))),
                        ("ck-script-runner-bun", fixture_asset(format!("{base}/runner.zip"), sha256_hex(&runner), runner.len() as u64, None)),
                        ("ck-script-runner-python", fixture_asset(format!("{base}/python.zip"), sha256_hex(&python), python.len() as u64, None)),
                        ("ck-nats-engine", fixture_asset(format!("{base}/nats-engine.zip"), sha256_hex(&nats_engine), nats_engine.len() as u64, None)),
                        ("ck-nats-server", fixture_asset(format!("{base}/nats-server.zip"), sha256_hex(&nats_server), nats_server.len() as u64, None)),
                        ("ck-bus", bus),
                    ],
                ),
                "claustrum": vault,
                "account": account,
            },
        }),
        assets,
    )
}

#[cfg(target_os = "linux")]
#[test]
fn setup_counts_the_account_on_the_first_run_and_the_next() {
    let fixture = SetupFixture::fresh("ck-setup-account-count");
    let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
    for run in ["first", "second"] {
        let output = fixture
            .command(&index, &["setup"])
            .env("CK_TEST_OPERATOR_PROMPT", "ready")
            .output()
            .unwrap();
        assert_exit(&output, 0);
        let stdout = text(&output.stdout);
        assert!(
            stdout
                .lines()
                .any(|line| line.ends_with("of 3 parts are installed and healthy.")),
            "{run}: {stdout}"
        );
    }
}

#[cfg(not(windows))]
#[test]
fn fresh_setup_installs_runner_without_agent_connection_instructions() {
    let fixture = SetupFixture::fresh("ck-setup-fresh-next");
    let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
    let output = fixture
        .command(&index, &["setup"])
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        // As in the shell of many developers.
        .env("BUN_INSTALL", "/example/bun")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .unwrap();

    assert_exit(&output, 0);
    let installed_account = fixture.data_home.join("cortexkit/bin/ck-account");
    assert!(fs::symlink_metadata(installed_account).unwrap().is_file());
    let account = fixture
        .command(&index, &["account", "login", "--pair"])
        .output()
        .unwrap();
    assert_exit(&account, 0);
    assert_eq!(text(&account.stdout), "login\n--pair\n");
    let manifest: Value = serde_json::from_slice(
        &fs::read(fixture.data_home.join("cortexkit/installer-manifest.json")).unwrap(),
    )
    .unwrap();
    for binary in ["ck-script-runner-bun", "ck-script-runner-python"] {
        let runner = fixture
            .data_home
            .join("cortexkit/bin")
            .join(platform_binary(binary));
        assert!(
            runner.is_file(),
            "setup must place {binary} beside the daemon"
        );
        let entry = manifest["mutations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == json!(runner))
            .expect("runner ownership");
        assert_eq!(entry["component"], "core");
        assert_eq!(entry["sha256"], sha256_hex(&fs::read(&runner).unwrap()));
        assert!(entry["archive_sha256"]
            .as_str()
            .is_some_and(|digest| digest.len() == 64));
        assert_eq!(
            entry["version"], "0.1.0",
            "setup warm-probed the placed runner"
        );
        assert!(!runner.with_extension("setup.tmp").exists());
    }
    let stdout = text(&output.stdout);
    // The download size sums the fixture archives, whose bytes depend on how the
    // test binaries were built, so only the shape of the sentence is pinned.
    let install_line = stdout
        .lines()
        .find(|line| line.starts_with("This installs CortexKit: 3 parts, about "))
        .unwrap_or_else(|| panic!("no install summary line in:\n{stdout}"));
    assert!(install_line.ends_with(" MB to download."), "{install_line}");
    assert!(
        stdout.contains("Done. 2 of 3 parts are installed and healthy."),
        "{stdout}"
    );
    assert!(stdout.contains("Details: "));
    assert!(!stdout.contains("next: connect your agent"));
    assert!(!stdout.contains("claude mcp add"));
}

#[cfg(unix)]
#[test]
fn setup_creates_owned_paths_with_explicit_modes_under_zero_umask() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = SetupFixture::fresh("ck-setup-zero-umask-modes");
    let cortexkit = fixture.data_home.join("cortexkit");
    let bin = cortexkit.join("bin");
    fs::set_permissions(&cortexkit, fs::Permissions::from_mode(0o777)).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o777)).unwrap();
    let stage_report = fixture._root.path().join("stage-modes");
    write_executable(
        &fixture.tools.join("curl"),
        r#"#!/bin/sh
set -eu
previous=""
archive=""
for arg in "$@"; do
  if [ "$previous" = --output ]; then
    archive="$arg"
    break
  fi
  previous="$arg"
done
mode_of() {
  local mode
  mode=$(stat -f '%Lp' "$1" 2>/dev/null) || mode=$(stat -c '%a' "$1")
  printf '%s' "$mode"
}
/usr/bin/curl "$@"
case "$archive" in
  */ck-setup-*/*.zip)
    printf 'download %s %s\n' "$(mode_of "$(dirname "$archive")")" "$(mode_of "$archive")" >>"$CK_TEST_STAGE_REPORT"
    ;;
esac
"#,
    );
    #[cfg(target_os = "macos")]
    write_executable(
        &fixture.tools.join("ditto"),
        r#"#!/bin/sh
set -eu
if [ "$1" = -x ]; then
  mode_of() { stat -f '%Lp' "$1"; }
  printf 'bundle %s %s %s\n' "$(mode_of "$(dirname "$3")")" "$(mode_of "$4")" "$(mode_of "$3")" >>"$CK_TEST_STAGE_REPORT"
fi
exec /usr/bin/ditto "$@"
"#,
    );

    let subc = fixture_archive(fixture._root.path(), "ck-subc", "ck-subc 0.17.10", 0);
    let mcp = fixture_archive(
        fixture._root.path(),
        "ck-subc-mcp",
        "ck-subc-mcp 0.17.10",
        0,
    );
    let index = serve_signed_index(|base| {
        let target = host_target();
        let mut assets = BTreeMap::new();
        assets.insert("/ck-subc.zip".to_string(), subc.clone());
        assets.insert("/ck-subc-mcp.zip".to_string(), mcp.clone());
        let runner = fixture_archive(
            fixture._root.path(),
            "ck-script-runner-bun",
            "ck-script-runner-bun 0.1.0 (Bun 1.4.4)",
            0,
        );
        assets.insert("/runner.zip".to_string(), runner.clone());
        let python = fixture_archive(
            fixture._root.path(),
            "ck-script-runner-python",
            "ck-script-runner-python 0.1.0 (CPython 3.13.18)",
            0,
        );
        assets.insert("/python.zip".to_string(), python.clone());
        let (nats_engine, nats_server) = nats_fixture_archives(&fixture);
        assets.insert("/nats-engine.zip".to_string(), nats_engine.clone());
        assets.insert("/nats-server.zip".to_string(), nats_server.clone());
        let bus = message_bus_fixture_asset(base, &mut assets, "ck-bus");
        let vault = vault_fixture_release(base, &mut assets, &target);
        let account = account_fixture_release(base, &mut assets, &target);
        (
            json!({
                "schema": 1,
                "channel": "alpha",
                "generated_at_ms": now_ms(),
                "components": {
                    "core": index_component(
                        "subc-core-v0.17.10",
                        Some("0.17.10"),
                        &target,
                        [
                            ("ck-subc", fixture_asset(format!("{base}/ck-subc.zip"), sha256_hex(&subc), subc.len() as u64, Some("0.17.10"))),
                            ("ck-subc-mcp", fixture_asset(format!("{base}/ck-subc-mcp.zip"), sha256_hex(&mcp), mcp.len() as u64, Some("0.17.10"))),
                            ("ck-script-runner-bun", fixture_asset(format!("{base}/runner.zip"), sha256_hex(&runner), runner.len() as u64, None)),
                            ("ck-script-runner-python", fixture_asset(format!("{base}/python.zip"), sha256_hex(&python), python.len() as u64, None)),
                            ("ck-nats-engine", fixture_asset(format!("{base}/nats-engine.zip"), sha256_hex(&nats_engine), nats_engine.len() as u64, None)),
                            ("ck-nats-server", fixture_asset(format!("{base}/nats-server.zip"), sha256_hex(&nats_server), nats_server.len() as u64, None)),
                            ("ck-bus", bus),
                        ],
                    ),
                    "claustrum": vault,
                    "account": account,
                },
            }),
            assets,
        )
    });
    let output = fixture
        .command_with_zero_umask(&index, &["setup"])
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        .env("CK_TEST_STAGE_REPORT", &stage_report)
        .output()
        .expect("setup runs with zero umask in its child");

    assert_exit(&output, 0);
    assert_mode(&cortexkit, 0o700);
    assert_mode(&bin, 0o755);
    assert_mode(&fixture_binary_path(&bin, "ck-subc"), 0o755);
    assert_mode(&bin.join(platform_binary("ck-subc-mcp")), 0o755);
    assert_mode(&bin.join(platform_binary("ck-account")), 0o755);
    assert_mode(&cortexkit.join("installer-manifest.json"), 0o644);
    let config = fixture.config_home.join("cortexkit");
    assert_mode(&config, 0o700);
    assert_mode(&config.join("subc.jsonc"), 0o600);
    assert_mode(&runtime_definition(&fixture.home), 0o644);
    let stage_modes = fs::read_to_string(stage_report).expect("staging mode report");
    let expected_bundles = usize::from(cfg!(target_os = "macos"));
    assert_eq!(
        stage_modes.lines().count(),
        10 + expected_bundles,
        "{stage_modes}"
    );
    assert_eq!(
        stage_modes
            .lines()
            .filter(|line| *line == "download 700 600")
            .count(),
        10,
        "{stage_modes}"
    );
    assert_eq!(
        stage_modes
            .lines()
            .filter(|line| *line == "bundle 700 700 600")
            .count(),
        expected_bundles,
        "{stage_modes}"
    );
}

#[cfg(unix)]
#[test]
fn setup_tightens_existing_owned_modes_on_a_noop_plan_without_chmodding_unowned_files() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = SetupFixture::installed("ck-setup-tighten-existing-modes");
    let cortexkit = fixture.data_home.join("cortexkit");
    let bin = cortexkit.join("bin");
    let config = fixture.config_home.join("cortexkit").join("subc.jsonc");
    let manifest = cortexkit.join("installer-manifest.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    document["mutations"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind": "configuration", "path": config.clone()}));
    fs::write(&manifest, serde_json::to_vec_pretty(&document).unwrap()).unwrap();

    for path in [&cortexkit, &bin] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o777)).unwrap();
    }
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o666)).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o666)).unwrap();
    for binary in [
        "ck-subc",
        "ck-subc-mcp",
        "ck-script-runner-bun",
        "ck-script-runner-python",
        "ck-aft",
        "ck-claustrum",
        "ck-auth",
        "ck-insula",
    ] {
        fs::set_permissions(
            fixture_binary_path(&bin, binary),
            fs::Permissions::from_mode(0o777),
        )
        .unwrap();
    }
    let unrelated = cortexkit.join("user-owned.txt");
    fs::write(&unrelated, "leave this file alone").unwrap();
    fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o666)).unwrap();

    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command_direct(&index, &["setup", "claustrum"])
        .output()
        .unwrap();

    assert_exit(&output, 0);
    assert_setup_maintenance_summary(&output);
    assert!(!text(&output.stdout).contains("tightened permissions"));
    assert_mode(&cortexkit, 0o700);
    assert_mode(&bin, 0o755);
    assert_mode(&manifest, 0o644);
    assert_mode(&config, 0o600);
    assert_mode(&unrelated, 0o666);
    for binary in [
        "ck-subc",
        "ck-subc-mcp",
        "ck-script-runner-bun",
        "ck-script-runner-python",
        "ck-aft",
        "ck-claustrum",
        "ck-auth",
        "ck-insula",
    ] {
        assert_mode(&fixture_binary_path(&bin, binary), 0o755);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn setup_keeps_bootstrapped_claustrum_key_owner_only_under_zero_umask() {
    let fixture = SetupFixture::fresh("ck-setup-zero-umask-key");
    let core_daemon = fixture_archive(fixture._root.path(), "ck-subc", "ck-subc 0.17.10", 0);
    let core_mcp = fixture_archive(
        fixture._root.path(),
        "ck-subc-mcp",
        "ck-subc-mcp 0.17.10",
        0,
    );
    let index = serve_signed_index(|base| {
        let target = host_target();
        let mut assets = BTreeMap::new();
        let bus = message_bus_fixture_asset(base, &mut assets, "ck-bus");
        let vault = vault_fixture_release(base, &mut assets, &target);
        let account = account_fixture_release(base, &mut assets, &target);
        let runner = fixture_archive(
            fixture._root.path(),
            "ck-script-runner-bun",
            "ck-script-runner-bun 0.1.0",
            0,
        );
        let python = fixture_archive(
            fixture._root.path(),
            "ck-script-runner-python",
            "ck-script-runner-python 0.1.0",
            0,
        );
        let (nats_engine, nats_server) = nats_fixture_archives(&fixture);
        for (name, archive) in [
            ("ck-nats-engine", &nats_engine),
            ("ck-nats-server", &nats_server),
            ("ck-subc", &core_daemon),
            ("ck-subc-mcp", &core_mcp),
            ("ck-script-runner-bun", &runner),
            ("ck-script-runner-python", &python),
        ] {
            assets.insert(format!("/{name}.zip"), archive.clone());
        }
        (
            json!({
                "schema": 1,
                "channel": "alpha",
                "generated_at_ms": now_ms(),
                "components": {
                    "core": index_component(
                        "subc-core-v0.17.10",
                        Some("0.17.10"),
                        &target,
                        [
                            ("ck-subc", fixture_asset(format!("{base}/ck-subc.zip"), sha256_hex(&core_daemon), core_daemon.len() as u64, Some("0.17.10"))),
                            ("ck-subc-mcp", fixture_asset(format!("{base}/ck-subc-mcp.zip"), sha256_hex(&core_mcp), core_mcp.len() as u64, Some("0.17.10"))),
                            ("ck-script-runner-bun", fixture_asset(format!("{base}/ck-script-runner-bun.zip"), sha256_hex(&runner), runner.len() as u64, None)),
                            ("ck-script-runner-python", fixture_asset(format!("{base}/ck-script-runner-python.zip"), sha256_hex(&python), python.len() as u64, None)),
                            ("ck-nats-engine", fixture_asset(format!("{base}/ck-nats-engine.zip"), sha256_hex(&nats_engine), nats_engine.len() as u64, None)),
                            ("ck-nats-server", fixture_asset(format!("{base}/ck-nats-server.zip"), sha256_hex(&nats_server), nats_server.len() as u64, None)),
                            ("ck-bus", bus),

                        ],
                    ),
                    "claustrum": vault,
                    "account": account,
                },
            }),
            assets,
        )
    });
    let key = fixture.config_home.join("cortexkit/secrets/master.key");
    let output = fixture
        .command_with_zero_umask(
            &index,
            &["setup", "claustrum", "--key-path", key.to_str().unwrap()],
        )
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        .output()
        .expect("claustrum setup runs with zero umask in its child");

    assert_exit(&output, 0);
    let cortexkit = fixture.data_home.join("cortexkit");
    assert_mode(&cortexkit, 0o700);
    assert_mode(key.parent().unwrap(), 0o700);
    assert_mode(&key, 0o600);
    let config = fs::read_to_string(fixture.config_home.join("cortexkit/subc.jsonc")).unwrap();
    let config: Value = serde_json::from_str(&subc_jsonc::jsonc_to_json(&config).unwrap()).unwrap();
    assert_eq!(
        config.pointer("/modules/claustrum/env/CK_MASTER_KEY_PATH"),
        Some(&json!(key))
    );
}

struct UpgradeFixture {
    _root: TempDir,
    home: PathBuf,
    connection_file: PathBuf,
    #[cfg(windows)]
    core_version: std::cell::RefCell<String>,
}

impl UpgradeFixture {
    fn new(name: &str) -> Self {
        let root = TempDir::new(name);
        let home = root.path().join("home");
        Self::with_home(root, home)
    }

    fn with_home(root: TempDir, home: PathBuf) -> Self {
        let cortexkit = home.join(".local/share/cortexkit");
        fs::create_dir_all(cortexkit.parent().unwrap()).unwrap();
        if !cortexkit.exists() {
            subc_os::create_private_directory_exclusive(&cortexkit).unwrap();
        }
        let bin = cortexkit.join("bin");
        fs::create_dir_all(&bin).unwrap();
        // A standalone server.conf makes the bus look hand-installed, so
        // other upgrade tests leave it alone. Managed-bus tests remove it.
        fs::create_dir_all(cortexkit.join("nats")).unwrap();
        fs::write(cortexkit.join("nats/server.conf"), "operator NATS config\n").unwrap();
        #[cfg(target_os = "macos")]
        {
            let tools = root.join("tools");
            fs::create_dir_all(&tools).unwrap();
            write_bundle_verifier_tools(&tools);
        }
        let aft = bin.join(platform_binary("ck-aft"));
        let daemon = fixture_binary_path(&bin, "ck-subc");
        let mcp = bin.join(platform_binary("ck-subc-mcp"));
        let runner = bin.join(platform_binary("ck-script-runner-bun"));
        let python = bin.join(platform_binary("ck-script-runner-python"));
        let nats_engine = bin.join(platform_binary("ck-nats-engine"));
        let nats_server = bin.join(platform_binary("ck-nats-server"));
        let bus = bin.join(platform_binary("ck-bus"));
        let claustrum = bin.join(platform_binary("ck-claustrum"));
        let auth = bin.join(platform_binary("ck-auth"));
        write_executable(&aft, "#!/bin/sh\necho 'ck-aft 0.55.1'\n");
        write_fixture_daemon(&bin, "0.17.9");
        write_executable(&mcp, "#!/bin/sh\necho 'ck-subc-mcp 0.17.9'\n");
        write_executable(&runner, "#!/bin/sh\necho 'ck-script-runner-bun 0.1.0'\n");
        write_executable(&python, "#!/bin/sh\necho 'ck-script-runner-python 0.1.0'\n");
        write_executable(&nats_engine, "#!/bin/sh\necho 'ck-nats-engine 0.1.1'\n");
        write_executable(&nats_server, "#!/bin/sh\necho 'ck-nats-server 0.1.1'\n");
        write_executable(&claustrum, "#!/bin/sh\necho 'ck-claustrum 0.8.0'\n");
        common::copy_executable(Path::new(env!("CARGO_BIN_EXE_vault-cli-fixture")), &auth);
        common::copy_executable(Path::new(env!("CARGO_BIN_EXE_vault-cli-fixture")), &bus);
        // The manifest names the `ck` this fixture's commands run: the test
        // CLI as published under its `ckdev-` name.
        let ck = fs::canonicalize(cortexkit_test_support::ckdev_binary(env!(
            "CARGO_BIN_EXE_ck-under-test"
        )))
        .unwrap();
        let mutations = [
            (ck, "44".repeat(32)),
            (daemon, "33".repeat(32)),
            (mcp, "11".repeat(32)),
            (aft, "22".repeat(32)),
            (claustrum, "55".repeat(32)),
            (auth, "66".repeat(32)),
            (runner, "77".repeat(32)),
            (python, "88".repeat(32)),
            (nats_engine, "99".repeat(32)),
            (nats_server, "ab".repeat(32)),
            (bus, bus_fixture_archive().1.clone()),
        ]
        .into_iter()
        .map(|(path, archive_sha256)| {
            json!({
                "kind": "managed-binary",
                "path": path,
                "archive_sha256": archive_sha256,
            })
        })
        .collect::<Vec<_>>();
        fs::write(
            cortexkit.join("installer-manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "schema_version": 1,
                "platform": host_target(),
                "mutations": mutations,
            }))
            .unwrap(),
        )
        .unwrap();

        let config = home.join(".config/cortexkit/subc.jsonc");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            &config,
            serde_json::to_vec_pretty(
                &json!({"modules":{"nats-hub":fixture_hub_entry(&bin, &cortexkit)}}),
            )
            .unwrap(),
        )
        .unwrap();

        let connection_file = root.path().join("subc-connection.json");
        write_atomic(
            &connection_file,
            &ConnectionInfo {
                schema: SCHEMA_VERSION,
                wire_version: Some(PROTOCOL_VERSION),
                endpoints: vec![Endpoint {
                    host: "127.0.0.1".to_string(),
                    port: 9,
                }],
                key: generate_key().unwrap(),
                daemon_id: generate_daemon_id().unwrap(),
                pid: std::process::id(),
                daemon_ver: "0.36.5".to_string(),
            },
        )
        .unwrap();
        Self {
            _root: root,
            home,
            connection_file,
            #[cfg(windows)]
            core_version: std::cell::RefCell::new("0.17.9".to_string()),
        }
    }

    fn command(&self, index: &SignedIndex, args: &[&str]) -> Command {
        #[cfg(target_os = "macos")]
        fs::create_dir_all(self.home.join("Applications")).unwrap();
        let mut command = ck_command();
        command
            .args(args)
            .arg("--subc")
            .arg(&self.connection_file)
            .env("HOME", &self.home)
            .env("CK_TEST_MACOS_APPLICATIONS", self.home.join("Applications"))
            .env("USERPROFILE", &self.home)
            .env("LOCALAPPDATA", self.home.join(".local/share"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_RUNTIME_DIR", self._root.path().join("runtime"))
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("CK_RELEASE_INDEX_URL", &index.url)
            .env("CK_TEST_RELEASE_INDEX_PUBKEY", &index.public_key)
            .env("CK_TEST_CK_VERSION", "0.17.9")
            .env("CK_TEST_SUBC_MCP_VERSION", "0.17.9")
            .env("CK_TEST_SCRIPT_RUNNER_BUN_VERSION", "0.1.0")
            .env("CK_TEST_SCRIPT_RUNNER_PYTHON_VERSION", "0.1.0")
            .env("CK_TEST_NATS_ENGINE_VERSION", "0.1.1")
            .env("CK_TEST_NATS_SERVER_VERSION", "0.1.1")
            .env("CK_TEST_AFT_VERSION", "0.55.1")
            .env("CK_TEST_CLAUSTRUM_VERSION", VAULT_VERSION)
            .env("CK_TEST_SETUP_CONTROL_OK", "1")
            .env("CK_TEST_SETUP_MODULES", "aft,claustrum")
            .env("CK_TEST_UPGRADE_INITIAL_RUNNING", "1")
            // Nothing listens at the endpoint in the connection file, so don't
            // wait ten seconds for a service. A test that has one removes this.
            .env("CK_TEST_SERVICE_WAIT_MS", "200")
            .env(
                "CK_UPDATE_CACHE_PATH",
                self._root.path().join("update-metadata.json"),
            );
        #[cfg(windows)]
        command.env("CK_TEST_SUBC_VERSION", self.core_version.borrow().as_str());
        #[cfg(target_os = "macos")]
        command.env(
            "PATH",
            std::env::join_paths(std::iter::once(self._root.join("tools")).chain(
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
            ))
            .unwrap(),
        );
        command
    }

    fn set_core_version(&self, version: &str) {
        #[cfg(windows)]
        self.core_version.replace(version.to_string());
        write_fixture_daemon(&self.home.join(".local/share/cortexkit/bin"), version);
        let path = self
            .home
            .join(".local/share/cortexkit/installer-manifest.json");
        let mut inventory: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        // The fixture records ck, ck-subc and ck-subc-mcp before other components.
        for entry in inventory["mutations"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .take(3)
        {
            entry["version"] = json!(version);
        }
        fs::write(path, serde_json::to_vec(&inventory).unwrap()).unwrap();
    }
}

fn upgrade_hand_made_bus_output() -> String {
    format!("{UPGRADE_MAINTENANCE_PREFIX}message bus installed outside setup; left as is. the NATS directory has \"server.conf\" that setup didn't write.\nNothing changed.\nBackup size: 0 bytes.\n")
}

fn upgrade_hand_made_ckbus_output() -> String {
    format!("{UPGRADE_MAINTENANCE_PREFIX}message bus installed outside setup; left as is. subc.jsonc has a \"ckbus\" entry that setup didn't write. If it only reserves the name, remove it and run ck setup again; setup then installs the bus and writes its own reserved entry.\nNothing changed.\nBackup size: 0 bytes.\n")
}

fn current_upgrade_index(base: &str) -> (Value, BTreeMap<String, Vec<u8>>) {
    upgrade_index(
        base,
        "0.55.1",
        &"22".repeat(32),
        "0.17.9",
        &"44".repeat(32),
        VAULT_VERSION,
        &"55".repeat(32),
    )
}

fn upgrade_index(
    base: &str,
    aft_version: &str,
    aft_digest: &str,
    ck_version: &str,
    ck_digest: &str,
    claustrum_version: &str,
    claustrum_digest: &str,
) -> (Value, BTreeMap<String, Vec<u8>>) {
    let target = host_target();
    let mut archives = BTreeMap::new();
    let bus = message_bus_fixture_asset(base, &mut archives, "ck-bus");
    (
        json!({
            "schema": 1,
            "channel": "alpha",
            "generated_at_ms": now_ms(),
            "components": {
                "core": index_component(
                    "subc-core-v0.17.10",
                    Some(ck_version),
                    &target,
                    [
                        ("ck-subc-mcp", fixture_asset(format!("{base}/mcp.zip"), "11".repeat(32), 1, Some("0.17.9"))),
                        ("ck-subc", fixture_asset(format!("{base}/daemon.zip"), "33".repeat(32), 1, Some("0.17.9"))),
                        ("ck-script-runner-bun", fixture_asset(format!("{base}/runner.zip"), "77".repeat(32), 1, None)),
                        ("ck-script-runner-python", fixture_asset(format!("{base}/python.zip"), "88".repeat(32), 1, None)),
                        ("ck-nats-engine", fixture_asset(format!("{base}/nats-engine.zip"), "99".repeat(32), 1, Some("0.1.1"))),
                        ("ck-nats-server", fixture_asset(format!("{base}/nats-server.zip"), "ab".repeat(32), 1, Some("0.1.1"))),
                        ("ck-bus", bus),
                        ("ck", fixture_asset(format!("{base}/ck.zip"), ck_digest.to_string(), 1, Some(ck_version))),
                    ],
                ),
                "aft": index_component(
                    "v0.55.2",
                    Some(aft_version),
                    &target,
                    [(
                        "ck-aft",
                        fixture_asset(format!("{base}/aft.zip"), aft_digest.to_string(), 1, Some(aft_version)),
                    )],
                ),
                "claustrum": index_component(
                    "v0.8.1",
                    Some(claustrum_version),
                    &target,
                    [
                        (
                            "ck-claustrum",
                            fixture_asset(
                                format!("{base}/claustrum.zip"),
                                claustrum_digest.to_string(),
                                1,
                                Some(claustrum_version),
                            ),
                        ),
                        (
                            "ck-auth",
                            fixture_asset(
                                format!("{base}/auth.zip"),
                                "66".repeat(32),
                                1,
                                Some(claustrum_version),
                            ),
                        ),
                    ],
                ),
            },
        }),
        archives,
    )
}

#[test]
fn upgrade_runs_message_maintenance_while_check_only_reports_binary_currency() {
    let fixture = UpgradeFixture::new("ck-upgrade-current");
    let data = fixture.home.join(".local/share/cortexkit");
    let retired = data.join("installer.retired");
    subc_os::create_private_directory_exclusive(&retired).unwrap();
    let left_behind = retired.join("1-1.journal");
    fs::write(
        &left_behind,
        r#"{"record":"begin","version":1,"id":"1-1"}
{"record":"undo","phase":"quiesce"}
{"record":"undo","phase":"restore"}
{"record":"undo","phase":"reactivate"}
{"record":"close","outcome":"undone"}
"#,
    )
    .unwrap();
    #[cfg(unix)]
    fs::set_permissions(
        &left_behind,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let config = fixture.home.join(".config/cortexkit/subc.jsonc");
    fs::remove_file(data.join("nats/server.conf")).unwrap();
    let index = serve_signed_index(current_upgrade_index);
    let expected = format!(
        "Everything is up to date (ck 0.17.9 · ck-nats-engine 0.1.1 · ck-nats-server 0.1.1 · ck-subc 0.17.9 · ck-subc-mcp · ck-script-runner-bun 0.1.0 · ck-script-runner-python 0.1.0 · ck-bus {BUS_VERSION} · ck-aft 0.55.1 · ck-claustrum 0.8.0 · ck-auth 0.8.0).\n"
    );

    for (args, expected) in [
        (
            &["upgrade", "--check"][..],
            format!(
                "{expected}Backup size: {} bytes.\n",
                fs::metadata(&config).unwrap().len()
            ),
        ),
        (
            &["upgrade", "--no-backup"][..],
            format!("{UPGRADE_MAINTENANCE_PREFIX}Configured the message bus\nDone.\n"),
        ),
        (
            &["upgrade", "--no-backup"][..],
            format!("{UPGRADE_MAINTENANCE_PREFIX}Message bus: nothing changed\nNothing changed.\n"),
        ),
    ] {
        let output = fixture
            .command(&index, args)
            .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
            .output()
            .unwrap();
        assert_exit(&output, 0);
        assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
        let stdout = text(&output.stdout);
        if expected.ends_with("Nothing changed.\n") {
            assert_eq!(
                stdout,
                format!(
                    "{expected}Backup size: {} bytes.\n",
                    fs::metadata(&config).unwrap().len()
                )
            );
        } else {
            assert_eq!(stdout, expected);
        }
        assert_eq!(
            data.join("nats/server.conf").exists(),
            !args.contains(&"--check")
        );
        assert_eq!(left_behind.exists(), args.contains(&"--check"));
    }
    let (_, after) = subc_jsonc::read_document(&config).unwrap();
    assert_eq!(
        after["modules"]["ckbus"]["program"],
        json!(data.join("bin").join(platform_binary("ck-bus")))
    );
    assert_eq!(
        after["modules"]["nats-server"]["args"][3],
        json!(fixture.connection_file)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn upgrade_pre_bus_core_replaces_the_daemon_with_a_differing_digest_and_adds_the_bus() {
    use common::scripted_daemon::ScriptedDescribeDaemon;
    use subc_transport::connection_file::{write_atomic_with_local_endpoint, LocalEndpoint};

    let fixture = UpgradeFixture::new("ck-upgrade-pre-bus-core");
    let data = fixture.home.join(".local/share/cortexkit");
    let config = fixture.home.join(".config/cortexkit/subc.jsonc");
    let daemon = fixture_binary_path(&data.join("bin"), "ck-subc");
    let mut inventory = remove_installed_fixture_bus(&data);
    SetupFixture::write_runtime_definition_at(&fixture.home, &data, false);
    inventory["mutations"].as_array_mut().unwrap().push(json!({
        "kind": "runtime-definition", "path": runtime_definition(&fixture.home),
    }));
    let manifest = data.join("installer-manifest.json");
    fs::write(&manifest, serde_json::to_vec(&inventory).unwrap()).unwrap();
    let old_daemon = inventory["mutations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == json!(daemon))
        .unwrap();

    let version = "0.17.9";
    let build = json!({
        "core_version": version,
        "build_git_sha": "12".repeat(20),
        "build_lock_digest": "34".repeat(32),
    });
    let replacement = format!(
        "#!/bin/sh\nif [ \"$1\" = --build-info ]; then echo '{build}'; else echo 'ck-subc {version}'; fi\n"
    );
    let archive = stored_zip(&[("ck-subc", replacement.as_bytes())]);
    let digest = sha256_hex(&archive);
    assert_ne!(old_daemon["archive_sha256"], json!(digest));
    let index = serve_signed_index(|base| {
        let (mut index, mut assets) = current_upgrade_index(base);
        index["components"]["core"]["assets"][host_target()]["ck-subc"] = fixture_asset(
            format!("{base}/daemon.zip"),
            digest.clone(),
            archive.len() as u64,
            Some(version),
        );
        assets.insert("/daemon.zip".into(), archive);
        (index, assets)
    });

    let previous = ScriptedDescribeDaemon::start(
        "ck-upgrade-previous-daemon",
        common::TEST_DAEMON_VER,
        json!({
            "op": "server.describe",
            "protocol_ver": PROTOCOL_VERSION,
            "build_git_sha": "ab".repeat(20),
            "build_lock_digest": "cd".repeat(32),
        }),
    )
    .await;
    fs::copy(&previous.connection_file_path, &fixture.connection_file).unwrap();
    let running = ScriptedDescribeDaemon::start(
        "ck-upgrade-replacement-daemon",
        common::TEST_DAEMON_VER,
        json!({
            "op": "server.describe",
            "protocol_ver": PROTOCOL_VERSION,
            "build_git_sha": build["build_git_sha"],
            "build_lock_digest": build["build_lock_digest"],
        }),
    )
    .await;
    // The restarted daemon needs an owner-local endpoint even though this
    // release predates the module-control authorization operation.
    let owner_path = running.connection_file_path.with_file_name("o.sock");
    let owner = tokio::net::UnixListener::bind(&owner_path).unwrap();
    let connection = subc_transport::read_for_client(&running.connection_file_path).unwrap();
    write_atomic_with_local_endpoint(
        &running.connection_file_path,
        &connection,
        Some(&LocalEndpoint::Unix { path: owner_path }),
    )
    .unwrap();
    // This service knows none of the requests that `ck` sends to it here.
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let requests = asked.clone();
    let _service = tokio::spawn(async move {
        while let Ok((mut stream, _)) = owner.accept().await {
            subc_transport::authenticate_server(
                &mut stream,
                &connection.key,
                &connection.daemon_id,
                &connection.daemon_ver,
                READ_TIMEOUT,
            )
            .await
            .unwrap();
            while let Ok(Some(request)) = read_frame(&mut stream).await {
                assert_eq!(request.header.ty, FrameType::Request);
                assert_eq!(request.header.channel, 0);
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let op = body["op"].as_str().unwrap().to_owned();
                requests.lock().unwrap().push(op);
                let response = Frame::build_with_version(
                    request.header.ver,
                    FrameType::Error,
                    Flags::new(false, Priority::Passive, false).with_daemon_origin(),
                    0,
                    0,
                    request.header.corr,
                    serde_json::to_vec(
                        &json!({"code":"unknown_control_op","message":"not supported"}),
                    )
                    .unwrap(),
                )
                .unwrap();
                if write_frame(&mut stream, &response).await.is_err() {
                    break;
                }
                let _ = stream.flush().await;
            }
        }
    });
    let tools = fixture._root.join("tools");
    fs::create_dir(&tools).unwrap();
    // Publish the matching connection only when the installer restarts the service.
    write_executable(
        &tools.join("systemctl"),
        "#!/bin/sh\nif [ \"$2\" = restart ]; then exec cp \"$FIXTURE_NEW_CONNECTION\" \"$FIXTURE_CONNECTION\"; fi\nif [ \"$2\" = show ]; then echo \"FragmentPath=$XDG_CONFIG_HOME/systemd/user/cortexkit-subc.service\"; echo 'NeedDaemonReload=no'; fi\n",
    );
    let path = std::env::join_paths(
        std::iter::once(tools).chain(std::env::split_paths(&system_path_only())),
    )
    .unwrap();
    let mut command = tokio::process::Command::from(fixture.command(&index, &["upgrade"]));
    command
        .env("PATH", path)
        .env("FIXTURE_NEW_CONNECTION", &running.connection_file_path)
        .env("FIXTURE_CONNECTION", &fixture.connection_file)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .kill_on_drop(true);
    let output = timeout(SETUP_TIMEOUT, command.output())
        .await
        .unwrap()
        .unwrap();

    assert_exit(&output, 0);
    let asked = asked.lock().unwrap().clone();
    assert!(
        asked
            .iter()
            .any(|op| op == "supervisor.authorize_module_control"),
        "the restarted service wasn't asked for module control: {asked:?}"
    );
    let stdout = text(&output.stdout);
    assert!(stdout.contains("Configured the message bus"), "{stdout}");
    // The two archives are downloaded at the same time, in no fixed order.
    let mut requests = index.requests.lock().unwrap().clone();
    requests[1..].sort();
    assert_eq!(requests, ["/index.json", "/ck-bus.zip", "/daemon.zip"]);
    assert_eq!(fs::read(&daemon).unwrap(), replacement.as_bytes());
    let inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let daemon_row = inventory["mutations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == json!(daemon))
        .unwrap();
    assert_eq!(daemon_row["archive_sha256"], json!(digest));
    assert_installed_fixture_bus(&data, &config);
}

#[cfg(unix)]
#[test]
fn upgrade_refuses_unowned_ck_bus_without_invoking_it() {
    let fixture = UpgradeFixture::new("ck-upgrade-unowned-bus");
    let data = fixture.home.join(".local/share/cortexkit");
    let bus = data.join("bin/ck-bus");
    let manifest = data.join("installer-manifest.json");
    let config = fixture.home.join(".config/cortexkit/subc.jsonc");
    let invoked = data.join("invoked-bus");
    write_executable(
        &bus,
        &format!(
            "#!/bin/sh\ntouch '{}'\necho 'ck-bus {BUS_VERSION}'\n",
            invoked.display()
        ),
    );
    let mut record: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    record["mutations"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["path"] != json!(bus));
    fs::write(&manifest, serde_json::to_vec(&record).unwrap()).unwrap();
    let paths = [&manifest, &config, &bus];
    let before = paths.map(|path| fs::read(path).unwrap());
    let index = serve_signed_index(current_upgrade_index);

    for args in [&["upgrade", "--dry-run"][..], &["upgrade"][..]] {
        let output = fixture.command(&index, args).output().unwrap();
        assert_exit(&output, 1);
        let stdout = text(&output.stdout);
        assert_eq!(stdout, "ck upgrade manages only what ck setup installed. ck setup did not install these, so ck upgrade won't replace them:\n  ~/.local/share/cortexkit/bin/ck-bus\nMove them aside and run ck setup again. Nothing was changed.\n");
        assert!(!invoked.exists(), "the unowned ck-bus was invoked");
        assert!(index.requests.lock().unwrap().is_empty());
        assert_eq!(paths.map(|path| fs::read(path).unwrap()), before);
    }
}

#[test]
fn upgrade_refuses_a_signed_core_release_without_ck_bus_before_writing() {
    assert_upgrade_refuses_incomplete_core_release("ck-bus");
}

#[test]
fn upgrade_refuses_a_signed_core_release_without_ck_subc_mcp_before_writing() {
    assert_upgrade_refuses_incomplete_core_release("ck-subc-mcp");
}

fn assert_upgrade_refuses_incomplete_core_release(missing: &str) {
    let fixture = UpgradeFixture::new(&format!("ck-upgrade-incomplete-{missing}-release"));
    let data = fixture.home.join(".local/share/cortexkit");
    let runner = platform_binary("ck-script-runner-bun");
    let runner_path = data.join("bin").join(&runner);
    let archive = stored_zip(&[(&runner, &fs::read(&runner_path).unwrap())]);
    let paths = [
        data.join("installer-manifest.json"),
        data.join("nats/server.conf"),
        data.join("bin").join(platform_binary(missing)),
        fixture.home.join(".config/cortexkit/subc.jsonc"),
        runner_path,
    ];
    let before = paths.each_ref().map(|path| fs::read(path).unwrap());
    let index = serve_signed_index(|base| {
        let (mut index, mut archives) = current_upgrade_index(base);
        let assets = index["components"]["core"]["assets"][host_target()]
            .as_object_mut()
            .unwrap();
        assert!(assets.remove(missing).is_some());
        assets.insert(
            "ck-script-runner-bun".into(),
            fixture_asset(
                format!("{base}/runner.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                None,
            ),
        );
        archives.insert("/runner.zip".into(), archive);
        (index, archives)
    });

    let output = fixture.command(&index, &["upgrade"]).output().unwrap();
    assert_exit(&output, 1);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains(&format!(
            "CortexKit: no {missing}-{}.zip asset in subc-core-v0.17.10 yet",
            host_target()
        )),
        "{stdout}"
    );
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
    assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
}

#[test]
fn upgrade_without_a_vault_prints_the_handoff_and_does_not_install_one() {
    let fixture = UpgradeFixture::new("ck-upgrade-without-vault");
    let data = fixture.home.join(".local/share/cortexkit");
    let manifest = data.join("installer-manifest.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let vault =
        ["ck-claustrum", "ck-auth"].map(|binary| data.join("bin").join(platform_binary(binary)));
    for binary in &vault {
        fs::remove_file(binary).unwrap();
    }
    record["mutations"]
        .as_array_mut()
        .unwrap()
        .retain(|row| vault.iter().all(|binary| row["path"] != json!(binary)));
    fs::write(&manifest, serde_json::to_vec(&record).unwrap()).unwrap();
    let before = fs::read(&manifest).unwrap();
    let index = serve_signed_index(current_upgrade_index);

    let output = fixture.command(&index, &["upgrade"]).output().unwrap();
    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), "the vault and message bus are not installed yet; run ck setup\nConnection between your computers: nothing changed\nNothing changed.\nMain computer: skipped — the message bus is not installed.\nBackup size: 0 bytes.\n");
    assert!(vault.iter().all(|binary| !binary.exists()));
    assert_eq!(fs::read(&manifest).unwrap(), before);

    let json = fixture
        .command(&index, &["--json", "upgrade"])
        .output()
        .unwrap();
    assert_exit(&json, 0);
    let report: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(
        report["hub_step"],
        json!({
            "status": "skipped",
            "message": "Main computer: skipped — the message bus is not installed."
        })
    );
}

#[cfg(unix)]
#[test]
fn upgrade_reports_bus_entry_write_failure_and_closes_its_journal() {
    let fixture = UpgradeFixture::new("ck-upgrade-bus-entry-write-error");
    let data = fixture.home.join(".local/share/cortexkit");
    fs::remove_file(data.join("nats/server.conf")).unwrap();
    let config = fixture.home.join(".config/cortexkit/subc.jsonc");
    let original = config.with_file_name("operator-config.jsonc");
    fs::rename(&config, &original).unwrap();
    let before = fs::read(&original).unwrap();
    std::os::unix::fs::symlink(&original, &config).unwrap();
    let index = serve_signed_index(current_upgrade_index);

    let output = fixture.command(&index, &["upgrade"]).output().unwrap();
    assert_exit(&output, 1);
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    // The steps are in the log that the last line names.
    assert!(!stdout.contains("evidence: "), "{stdout}");
    assert!(
        stderr.starts_with(
            "The update failed, and every part is as it was before. Try again later.\nReason: ck-bus message bus failed:"
        ),
        "{stderr}"
    );
    let (_, log) = stderr.trim_end().rsplit_once("\nDetails: ").unwrap();
    let log = fs::read_to_string(log).unwrap();
    assert!(
        log.contains("evidence: ck-bus message bus: failed:"),
        "{log}"
    );
    assert!(
        stderr.contains("ck-bus message bus failed:")
            && stderr.contains(config.to_str().unwrap())
            && stderr.contains("run ck setup to retry"),
        "{stderr}"
    );
    assert!(!stdout.contains("rollback-offer"), "{stdout}");
    let preview = fixture
        .command(&index, &["upgrade", "--dry-run"])
        .output()
        .unwrap();
    assert_exit(&preview, 0);
    assert!(!text(&preview.stdout).contains("An install transaction needs recovery"));
    assert_eq!(fs::read_link(&config).unwrap(), original);
    assert_eq!(fs::read(&original).unwrap(), before);
}

#[test]
fn upgrade_adds_the_missing_hub_once_and_then_reports_no_changes() {
    let fixture = UpgradeFixture::new("ck-upgrade-message-hub");
    let config = fixture.home.join(".config/cortexkit/subc.jsonc");
    fs::write(&config, "{\"modules\":{}}\n").unwrap();
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.1",
            &"22".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        )
    });
    let preview = fixture
        .command(&index, &["upgrade", "--dry-run"])
        .output()
        .unwrap();
    assert_exit(&preview, 0);
    assert!(text(&preview.stdout).contains("Prepare the connection between your computers"));
    assert!(text(&preview.stdout).contains("Allow the message bus to use its keys"));
    assert_eq!(fs::read_to_string(&config).unwrap(), "{\"modules\":{}}\n");
    let first = fixture.command(&index, &["upgrade"]).output().unwrap();
    assert_exit(&first, 0);
    assert!(text(&first.stdout).contains("Prepared the connection between your computers"));
    assert!(text(&first.stdout).ends_with("Done.\n"));
    let saved = fs::read(&config).unwrap();
    let entry = subc_jsonc::read_document(&config).unwrap().1["modules"]["nats-hub"].clone();
    assert_eq!(entry["enabled"], true);
    assert_eq!(entry["protocol"], "subc");
    // Compared as paths: Windows accepts both separators, and the data folder
    // the fixture hands to ck is spelled with forward slashes.
    assert_eq!(
        std::path::Path::new(entry["args"][1].as_str().unwrap()),
        fixture
            .home
            .join(".local/share/cortexkit/nats-hub/server.conf")
    );
    let second = fixture.command(&index, &["upgrade"]).output().unwrap();
    assert_exit(&second, 0);
    assert_eq!(text(&second.stdout), upgrade_hand_made_bus_output());
    assert_eq!(fs::read(&config).unwrap(), saved);
}

#[test]
fn upgrade_previews_and_adds_a_missing_registration_channel_without_replacing_the_binary() {
    let fixture = UpgradeFixture::new("ck-upgrade-registration-channel");
    let config = fixture.home.join(".config/cortexkit/subc.jsonc");
    let bin = fixture.home.join(".local/share/cortexkit/bin");
    let (_, mut original) = subc_jsonc::read_document(&config).unwrap();
    original["modules"]["aft"] =
        json!({ "program": bin.join(platform_binary("ck-aft")), "protocol": "subc" });
    original["modules"]["claustrum"] =
        json!({ "program": bin.join(platform_binary("ck-claustrum")), "protocol": "none" });
    original["modules"]["subc-mcp"] = json!({ "program": bin.join(platform_binary("ck-subc-mcp")), "registration_channel": false });
    let before = serde_json::to_vec_pretty(&original).unwrap();
    fs::write(&config, &before).unwrap();
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.1",
            &"22".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        )
    });

    let preview = fixture
        .command(&index, &["upgrade", "--dry-run"])
        .output()
        .unwrap();
    assert_exit(&preview, 0);
    let preview = text(&preview.stdout);
    let step = |module: &str| {
        let step = format!("let only the program that CortexKit starts register as {module}");
        preview.lines().any(|line| line.ends_with(&step))
    };
    assert!(step("aft"), "{preview}");
    assert!(step("subc-mcp"), "{preview}");
    // It speaks no CortexKit protocol, so nothing registers under its name.
    assert!(!step("claustrum"), "{preview}");
    assert!(!preview.contains("replace ck-aft destination"));
    assert_eq!(fs::read(&config).unwrap(), before);

    let apply = fixture.command(&index, &["upgrade"]).output().unwrap();
    assert_exit(&apply, 0);
    for (module, name) in [
        ("aft", "Agent Foundational Toolkit"),
        ("subc-mcp", "MCP Gateway"),
    ] {
        let added = format!("Only the program that CortexKit starts can register as {name} now");
        assert!(text(&apply.stdout).contains(&added), "{apply:?}");
        original["modules"][module]["reserved"] = Value::Bool(true);
    }
    // The person's own `false` for subc-mcp stays.
    original["modules"]["aft"]["registration_channel"] = Value::Bool(true);
    let (after_bytes, after) = subc_jsonc::read_document(&config).unwrap();
    assert_eq!(after, original);

    let again = fixture.command(&index, &["upgrade"]).output().unwrap();
    assert_exit(&again, 0);
    assert_eq!(text(&again.stdout), upgrade_hand_made_bus_output());
    assert_eq!(fs::read_to_string(&config).unwrap(), after_bytes);
}

#[test]
fn upgrade_leaves_a_reserved_ckbus_placeholder_alone_with_its_fix() {
    let fixture = UpgradeFixture::new("ck-upgrade-hand-made-placeholder");
    let config = fixture.home.join(".config/cortexkit/subc.jsonc");
    // No bus-trust row and no NATS install files: the only hand-made marker is
    // the exact placeholder from the issue.
    fs::remove_file(fixture.home.join(".local/share/cortexkit/nats/server.conf")).unwrap();
    let (_, mut document) = subc_jsonc::read_document(&config).unwrap();
    document["modules"]["ckbus"] =
        json!({"reserved": true, "program": "/usr/bin/false", "enabled": false});
    let before = serde_json::to_vec_pretty(&document).unwrap();
    fs::write(&config, &before).unwrap();
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.1",
            &"22".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        )
    });
    // This update writes no settings line, so it has nothing to ask the stopped
    // service. The wait for it is far longer than an update on a busy computer.
    let started = Instant::now();
    let output = fixture
        .command(&index, &["upgrade"])
        .env("CK_TEST_SERVICE_WAIT_MS", "240000")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(started.elapsed() < Duration::from_secs(200));
    assert_eq!(text(&output.stdout), upgrade_hand_made_ckbus_output());
    assert_eq!(fs::read(&config).unwrap(), before);
}

// These byte pins protect redirected output as the terminal UI evolves. The
// index offers and installed versions are fixed. Only the test's temporary
// directory for retired journals is masked.
#[test]
#[cfg(target_os = "linux")]
fn upgrade_check_piped_pins() {
    for (available, plain, verbose) in [
        (
            false,
            include_str!("golden/piped/upgrade-check.txt"),
            include_str!("golden/piped/upgrade-check.verbose.txt"),
        ),
        (
            true,
            include_str!("golden/piped/upgrade-check.available.txt"),
            include_str!("golden/piped/upgrade-check.available.verbose.txt"),
        ),
    ] {
        let fixture = UpgradeFixture::new("upgrade-check-pin");
        // A read-only check lists retired entries without opening them. The
        // Windows launcher test also exercises cleanup of a real journal.
        let retired = fixture
            .home
            .join(".local/share/cortexkit/installer.retired");
        if !available {
            subc_os::create_private_directory_exclusive(&retired).unwrap();
            fs::write(retired.join("check-only.journal"), []).unwrap();
        }
        let index = serve_signed_index(|base| {
            upgrade_index(
                base,
                if available { "0.55.2" } else { "0.55.1" },
                &if available { "aa" } else { "22" }.repeat(32),
                "0.17.9",
                &"44".repeat(32),
                "0.8.0",
                &"55".repeat(32),
            )
        });
        for (args, pin) in [
            (&["upgrade", "--check"][..], plain),
            (&["upgrade", "--check", "--verbose"][..], verbose),
        ] {
            let mut output = fixture.command(&index, args).output().unwrap();
            output.stdout = text(&output.stdout)
                .replace(&retired.display().to_string(), "<retired>")
                .into_bytes();
            assert_piped_upgrade_pin(&output, pin);
        }
        if !available {
            assert!(retired.join("check-only.journal").is_file());
        }
        assert_eq!(*index.requests.lock().unwrap(), ["/index.json"; 2]);
    }
}

#[cfg(target_os = "linux")]
fn assert_piped_upgrade_pin(output: &Output, pin: &str) {
    let captured = format!(
        "exit: {}\nstdout:\n{}stderr:\n{}",
        output.status.code().expect("ck exited without a signal"),
        text(&output.stdout),
        text(&output.stderr),
    );
    assert_eq!(captured, pin);
}

#[test]
#[cfg(target_os = "linux")]
fn setup_unowned_piped_pin() {
    let fixture = SetupFixture::fresh("setup-unowned-pin");
    let binary = fixture.data_home.join("cortexkit/bin/ck-subc-mcp");
    let bytes = "#!/bin/sh\necho 'ck-subc-mcp 0.17.8'\n";
    write_executable(&binary, bytes);
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture.command(&index, &["setup"]).output().unwrap();
    assert_piped_upgrade_pin(&output, include_str!("golden/piped/setup-unowned.txt"));
    assert_eq!(fs::read(binary).unwrap(), bytes.as_bytes());
    assert!(!fixture
        .data_home
        .join("cortexkit/installer-manifest.json")
        .exists());
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
}

#[test]
#[cfg(target_os = "linux")]
fn upgrade_unowned_piped_pin() {
    let fixture = UpgradeFixture::new("upgrade-unowned-pin");
    let inventory = fixture
        .home
        .join(".local/share/cortexkit/installer-manifest.json");
    fs::remove_file(&inventory).unwrap();
    let binary = fixture.home.join(".local/share/cortexkit/bin/ck-aft");
    let bytes = fs::read(&binary).unwrap();
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.2",
            &"aa".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        )
    });
    for args in [
        &["upgrade"][..],
        &["upgrade", "--check"][..],
        &["upgrade", "--verbose"][..],
        &["upgrade", "--check", "--verbose"][..],
    ] {
        let output = fixture.command(&index, args).output().unwrap();
        assert_piped_upgrade_pin(&output, include_str!("golden/piped/upgrade-unowned.txt"));
    }
    assert_eq!(fs::read(binary).unwrap(), bytes);
    assert!(!inventory.exists());
    assert!(index.requests.lock().unwrap().is_empty());
}

#[test]
#[cfg(target_os = "linux")]
fn upgrade_unowned_inline_pin() {
    let fixture = UpgradeFixture::new("upgrade-unowned-inline-pin");
    fs::remove_file(
        fixture
            .home
            .join(".local/share/cortexkit/installer-manifest.json"),
    )
    .unwrap();
    let index = serve_signed_index(|base| core_release_index(base, "0.17.9"));
    for args in [&["upgrade"][..], &["upgrade", "--verbose"][..]] {
        let command = fixture.command(&index, args);
        let output = upgrade_terminal_output(&command);
        assert_piped_upgrade_pin(&output, include_str!("golden/piped/upgrade-unowned.txt"));
    }
    assert!(index.requests.lock().unwrap().is_empty());
}

#[cfg(target_os = "linux")]
fn upgrade_terminal_output(command: &Command) -> Output {
    let quote =
        |word: &std::ffi::OsStr| format!("'{}'", word.to_str().unwrap().replace('\'', "'\\''"));
    let shell_command = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ");
    // util-linux script supplies a real terminal and preserves the child's exit
    // code. Only the terminal driver's LF-to-CRLF translation is undone.
    let mut terminal = Command::new("script");
    terminal.args(["-qec", &shell_command, "/dev/null"]);
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            terminal.env(name, value);
        } else {
            terminal.env_remove(name);
        }
    }
    let mut output = terminal
        .output()
        .expect("util-linux script is required for the terminal pin");
    output.stdout = text(&output.stdout).replace("\r\n", "\n").into_bytes();
    output
}

#[test]
#[cfg(target_os = "linux")]
fn upgrade_without_managed_binaries_is_not_current() {
    for empty_inventory in [false, true] {
        let fixture = UpgradeFixture::new("upgrade-nothing-managed");
        let cortexkit = fixture.home.join(".local/share/cortexkit");
        fs::remove_dir_all(cortexkit.join("bin")).unwrap();
        let inventory = cortexkit.join("installer-manifest.json");
        if empty_inventory {
            fs::write(&inventory, br#"{"schema_version":1,"mutations":[]}"#).unwrap();
        } else {
            fs::remove_file(&inventory).unwrap();
        }
        let before = fs::read(&inventory).ok();
        let index = serve_signed_index(|base| core_release_index(base, "0.17.9"));
        for args in [
            &["upgrade"][..],
            &["upgrade", "--check"][..],
            &["upgrade", "--check", "--verbose"][..],
            &["upgrade", "--dry-run"][..],
        ] {
            let output = fixture.command(&index, args).output().unwrap();
            assert_piped_upgrade_pin(
                &output,
                include_str!("golden/piped/upgrade-nothing-managed.txt"),
            );
            assert_eq!(fs::read(&inventory).ok(), before);
        }
        assert!(index.requests.lock().unwrap().is_empty());
    }
}

#[test]
fn empty_install_record_does_not_claim_an_upgrade_check_for_ck_or_ckni() {
    let fixture = UpgradeFixture::new("empty-upgrade-check");
    let cortexkit = fixture.home.join(".local/share/cortexkit");
    fs::remove_dir_all(cortexkit.join("bin")).unwrap();
    #[cfg(target_os = "macos")]
    fs::remove_dir_all(cortexkit.join("apps")).unwrap();
    fs::write(
        cortexkit.join("installer-manifest.json"),
        br#"{"schema_version":1,"mutations":[]}"#,
    )
    .unwrap();
    let index = serve_signed_index(|base| core_release_index(base, "0.20.148"));
    let ck = fixture.command(&index, &["upgrade", "--check"]);
    let (_ckni_dir, mut ckni) = ckni_command(&platform_binary("ckni"));
    ckni.args(ck.get_args());
    for (name, value) in ck.get_envs() {
        match value {
            Some(value) => ckni.env(name, value),
            None => ckni.env_remove(name),
        };
    }
    for mut command in [ck, ckni] {
        let output = command.output().unwrap();
        assert_exit(&output, 1);
        assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
        let stdout = text(&output.stdout);
        assert_eq!(stdout, "No CortexKit programs installed by ck setup were found. ck upgrade manages only what ck setup installed. Run ck setup to install them or take over the ones already here. Nothing was changed.\n");
        assert!(!stdout.contains("up to date"));
        assert!(!stdout.contains("0.20.148"));
    }
    assert!(index.requests.lock().unwrap().is_empty());
}

#[test]
#[cfg(target_os = "linux")]
fn upgrade_mixed_ownership_refuses_before_checking_or_changing_binaries() {
    let fixture = UpgradeFixture::new("upgrade-mixed-ownership");
    let cortexkit = fixture.home.join(".local/share/cortexkit");
    let inventory = cortexkit.join("installer-manifest.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&inventory).unwrap()).unwrap();
    document["mutations"]
        .as_array_mut()
        .unwrap()
        .retain(|entry| !entry["path"].as_str().unwrap().ends_with("ck-auth"));
    fs::write(&inventory, serde_json::to_vec(&document).unwrap()).unwrap();
    let before = fs::read(&inventory).unwrap();
    let binary = cortexkit.join("bin/ck-auth");
    let marker = fixture._root.path().join("unowned-was-executed");
    let bytes = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
    write_executable(&binary, &bytes);
    let index = serve_signed_index(|base| core_release_index(base, "0.17.9"));
    for args in [
        &["upgrade", "--check"][..],
        &["upgrade"][..],
        &["upgrade", "--verbose"][..],
    ] {
        let output = fixture.command(&index, args).output().unwrap();
        assert_exit(&output, 1);
        assert!(output.stderr.is_empty());
        let reason = "ck upgrade manages only what ck setup installed. ck setup did not install these, so ck upgrade won't replace them:\n  ~/.local/share/cortexkit/bin/ck-auth\nMove them aside and run ck setup again. Nothing was changed.";
        let expected = format!("{reason}\n");
        assert_eq!(text(&output.stdout), expected);
        assert_eq!(fs::read(&inventory).unwrap(), before);
        assert_eq!(fs::read(&binary).unwrap(), bytes.as_bytes());
        assert!(
            !marker.exists(),
            "unowned discovery must not execute the binary"
        );
    }
    assert!(index.requests.lock().unwrap().is_empty());
}

#[test]
#[cfg(target_os = "linux")]
fn upgrade_tells_a_ck_that_was_never_noted_what_to_do() {
    let fixture = UpgradeFixture::new("upgrade-unowned-running-cli");
    let root = fixture.home.join(".local/share/cortexkit");
    let inventory = root.join("installer-manifest.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&inventory).unwrap()).unwrap();
    let copy = document["mutations"].as_array_mut().unwrap().remove(0)["path"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(&inventory, serde_json::to_vec(&document).unwrap()).unwrap();
    let before = fs::read(&inventory).unwrap();
    let index = serve_signed_index(|base| core_release_index(base, "0.17.9"));
    fs::create_dir_all(root.join("cmd")).unwrap();
    let placed = root.join("cmd/ck");
    fs::copy(&copy, &placed).unwrap();
    for (program, expected) in [
        (Path::new(&copy), format!("You started a copy of ck: {copy}. The ck command itself isn't installed on this computer. Install it with:\n  curl -fsSL https://cortexkit.io/install | bash\nNothing was changed.\n")),
        // Where the installer puts it: Setup was stopped before it noted the program.
        (placed.as_path(), "Setup isn't finished on this computer. Run ck setup first, then ck upgrade. Nothing was changed.\n".into()),
    ] {
        // The same command as the fixture's, from another file.
        let usual = fixture.command(&index, &["upgrade", "--check"]);
        let mut command = Command::new(program);
        command.args(usual.get_args());
        for (name, value) in usual.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        let output = command.output().unwrap();
        assert_exit(&output, 1);
        assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
        assert_eq!(text(&output.stdout), expected);
        assert_eq!(fs::read(&inventory).unwrap(), before);
    }
    assert!(index.requests.lock().unwrap().is_empty());
}

#[test]
#[cfg(target_os = "linux")]
fn upgrade_from_a_copy_of_ck_names_the_installed_one() {
    let fixture = UpgradeFixture::new("upgrade-from-a-copy");
    let data = fixture.home.join(".local/share/cortexkit");
    let inventory = data.join("installer-manifest.json");
    let installed = data.join("cmd/ck");
    let mut document: Value = serde_json::from_slice(&fs::read(&inventory).unwrap()).unwrap();
    let row = &mut document["mutations"].as_array_mut().unwrap()[0];
    let copy = row["path"].as_str().unwrap().to_string();
    row["path"] = json!(installed);
    fs::write(&inventory, serde_json::to_vec(&document).unwrap()).unwrap();
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, b"the installed ck").unwrap();
    let before = fs::read(&inventory).unwrap();
    let index = serve_signed_index(|base| core_release_index(base, "0.17.9"));
    let output = fixture
        .command(&index, &["upgrade", "--check"])
        .output()
        .unwrap();
    assert_exit(&output, 1);
    assert_eq!(text(&output.stdout), format!("You started a copy of ck: {copy}. Update with the installed one:\n  ~/.local/share/cortexkit/cmd/ck upgrade\nNothing was changed.\n"));
    assert_eq!(fs::read(&inventory).unwrap(), before);
    assert!(index.requests.lock().unwrap().is_empty());
}

fn core_release_index(base: &str, version: &str) -> (Value, BTreeMap<String, Vec<u8>>) {
    let (mut index, archives) = upgrade_index(
        base,
        "0.55.1",
        &"22".repeat(32),
        version,
        &"aa".repeat(32),
        "0.8.0",
        &"55".repeat(32),
    );
    let core = &mut index["components"]["core"];
    core["release"] = json!(format!("subc-core-v{version}"));
    let assets = &mut core["assets"][host_target()];
    assets["ck-subc"]["reports"] = json!(version);
    assets["ck-subc"]["sha256"] = json!("bb".repeat(32));
    assets["ck-subc-mcp"]["reports"] = Value::Null;
    assets["ck-subc-mcp"]["sha256"] = json!("cc".repeat(32));
    (index, archives)
}

#[test]
fn upgrade_noops_when_0_20_83_is_installed_and_cache_and_index_offer_0_20_41() {
    let fixture = UpgradeFixture::new("ck-upgrade-no-downgrade");
    fixture.set_core_version("0.20.83");
    let cache = fixture._root.path().join("update-metadata.json");
    fs::write(&cache, serde_json::to_vec(&json!({
        "format_version": 3,
        "checked_at_unix_secs": now_ms() / 1000,
        "targets": {
            "ck": {"version": "0.20.41", "sha256": "aa".repeat(32)},
            "ck-subc": {"version": "0.20.41", "sha256": "bb".repeat(32)},
            "ck-subc-mcp": {"version": "0.20.41", "sha256": "cc".repeat(32), "reports_release_version": false}
        }
    })).unwrap()).unwrap();
    let index = serve_signed_index(|base| core_release_index(base, "0.20.41"));
    let manifest = fixture
        .home
        .join(".local/share/cortexkit/installer-manifest.json");
    let before = fs::read(&manifest).unwrap();
    for args in [
        &["upgrade"][..],
        &["upgrade", "--check"][..],
        &["upgrade", "--dry-run"][..],
        &[][..],
    ] {
        let mut command = fixture.command(&index, args);
        command
            .env("CK_TEST_CK_VERSION", "0.20.83")
            .env("CK_TEST_SUBC_MCP_VERSION", "0.1.0");
        if args.is_empty() {
            command.env("CK_TEST_BARE_REFRESH_BUDGET_MS", "30000");
        }
        let output = command.output().unwrap();
        assert_exit(&output, 0);
        assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
        let stdout = text(&output.stdout);
        assert!(!stdout.contains("0.20.41"), "stdout:\n{stdout}");
        if args.is_empty() {
            assert!(stdout.contains("updates: none"), "stdout:\n{stdout}");
        } else if args.contains(&"--check") {
            assert!(
                stdout.starts_with("Everything is up to date"),
                "stdout:\n{stdout}"
            );
        } else if !args.contains(&"--dry-run") {
            assert_eq!(stdout, upgrade_hand_made_bus_output());
        }
        assert_eq!(
            fs::read(&manifest).unwrap(),
            before,
            "upgrade must not mutate inventory"
        );
    }
}

#[test]
fn upgrade_check_still_offers_a_strictly_newer_core_release() {
    let fixture = UpgradeFixture::new("ck-upgrade-newer-core");
    fixture.set_core_version("0.20.83");
    let index = serve_signed_index(|base| core_release_index(base, "0.20.84"));
    let output = fixture
        .command(&index, &["upgrade", "--check"])
        .env("CK_TEST_CK_VERSION", "0.20.83")
        .env("CK_TEST_SUBC_MCP_VERSION", "0.1.0")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    for update in [
        "ck 0.20.83 → 0.20.84",
        "ck-subc 0.20.83 → 0.20.84",
        "ck-subc-mcp → release 0.20.84",
    ] {
        assert!(stdout.contains(update), "stdout:\n{stdout}");
    }
}

#[test]
fn upgrade_check_names_a_version_exempt_release_without_a_double_space() {
    let fixture = UpgradeFixture::new("ck-upgrade-exempt-check");
    let index = serve_signed_index(|base| {
        let (mut index, assets) = upgrade_index(
            base,
            "0.55.1",
            &"22".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        );
        let asset = &mut index["components"]["core"]["assets"][host_target()]["ck-subc-mcp"];
        asset["sha256"] = json!("aa".repeat(32));
        asset["reports"] = Value::Null;
        (index, assets)
    });
    let output = fixture
        .command(&index, &["upgrade", "--check"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        format!(
            "ck-subc-mcp → release 0.17.9. Run ck upgrade.\nBackup size: {} bytes.\n",
            fs::metadata(
                fixture
                    .home
                    .join(".local/share/cortexkit/bin")
                    .join(platform_binary("ck-subc-mcp"))
            )
            .unwrap()
            .len()
        )
    );
}

#[test]
fn upgrade_check_reports_updates_when_the_daemon_is_down() {
    let fixture = UpgradeFixture::new("ck-upgrade-check-down");
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.2",
            &"aa".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        )
    });
    let output = fixture
        .command(&index, &["upgrade", "--check"])
        .env("CK_TEST_DAEMON_UNREACHABLE", "daemon is down")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        format!(
            "ck-aft 0.55.1 → 0.55.2. Run ck upgrade.\nBackup size: {} bytes.\n",
            fs::metadata(
                fixture
                    .home
                    .join(".local/share/cortexkit/bin")
                    .join(platform_binary("ck-aft"))
            )
            .unwrap()
            .len()
        )
    );
}

#[test]
fn upgrade_dry_run_exits_nonzero_when_activation_is_refused() {
    let fixture = UpgradeFixture::new("ck-upgrade-preview-down");
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.2",
            &"aa".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        )
    });
    let output = fixture
        .command(&index, &["upgrade", "--dry-run"])
        .env("CK_TEST_DAEMON_UNREACHABLE", "daemon is down")
        .output()
        .unwrap();
    assert_exit(&output, 1);
    assert!(text(&output.stdout).contains("service is unreachable: daemon is down"));
}

#[test]
fn upgrade_check_names_the_one_available_update_and_command() {
    let fixture = UpgradeFixture::new("ck-upgrade-check");
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.2",
            &"aa".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        )
    });
    let output = fixture
        .command(&index, &["upgrade", "--check"])
        .output()
        .unwrap();

    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        format!(
            "ck-aft 0.55.1 → 0.55.2. Run ck upgrade.\nBackup size: {} bytes.\n",
            fs::metadata(
                fixture
                    .home
                    .join(".local/share/cortexkit/bin")
                    .join(platform_binary("ck-aft"))
            )
            .unwrap()
            .len()
        )
    );
}

#[test]
fn upgrade_apply_reports_completed_targets_then_done() {
    let fixture = UpgradeFixture::new("ck-upgrade-apply");
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.2",
            &"aa".repeat(32),
            "0.17.10",
            &"bb".repeat(32),
            "0.8.1",
            &"cc".repeat(32),
        )
    });
    let output = fixture
        .command(&index, &["upgrade"])
        .env("CK_TEST_UPGRADE_APPLY_OK", "1")
        .output()
        .unwrap();

    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "upgraded ck-aft 0.55.1 → 0.55.2, restarted\nupgraded ck-claustrum 0.8.0 → 0.8.1, restarted\nupgraded ck 0.17.9 → 0.17.10\nDone.\n"
    );
}

/// `ck upgrade` takes the install lock before it reads anything it acts on.
/// Started while another installer command holds the lock, it waits; that
/// command takes ck-auth out of the inventory meanwhile; once the lock is
/// free, `ck upgrade` refuses on the ownership it then finds, instead of
/// acting on what it would have read before waiting.
#[test]
#[cfg(target_os = "linux")]
fn upgrade_reads_the_install_only_after_it_holds_the_install_lock() {
    let fixture = UpgradeFixture::new("upgrade-lock-first");
    let cortexkit = fixture.home.join(".local/share/cortexkit");
    let inventory = cortexkit.join("installer-manifest.json");
    let other_installer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cortexkit.join("installer.lock"))
        .unwrap();
    other_installer.lock().unwrap();
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.2",
            &"aa".repeat(32),
            "0.17.10",
            &"bb".repeat(32),
            "0.8.1",
            &"cc".repeat(32),
        )
    });
    let mut upgrade = fixture
        .command(&index, &["upgrade"])
        .env("CK_TEST_UPGRADE_APPLY_OK", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(
        upgrade.try_wait().unwrap().is_none(),
        "ck upgrade went ahead while another installer command held the lock"
    );
    let mut document: Value = serde_json::from_slice(&fs::read(&inventory).unwrap()).unwrap();
    document["mutations"]
        .as_array_mut()
        .unwrap()
        .retain(|entry| !entry["path"].as_str().unwrap().ends_with("ck-auth"));
    fs::write(&inventory, serde_json::to_vec(&document).unwrap()).unwrap();
    other_installer.unlock().unwrap();
    let output = upgrade.wait_with_output().unwrap();

    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stdout),
        "ck upgrade manages only what ck setup installed. ck setup did not install these, so ck upgrade won't replace them:\n  ~/.local/share/cortexkit/bin/ck-auth\nMove them aside and run ck setup again. Nothing was changed.\n"
    );
    assert!(index.requests.lock().unwrap().is_empty());
}

#[cfg(unix)]
fn exercise_runner_upgrade(
    name: &str,
    binary: &str,
    already_installed: bool,
    fails_warm_exec: bool,
) {
    let fixture = UpgradeFixture::new(name);
    let runner = fixture.home.join(".local/share/cortexkit/bin").join(binary);
    let manifest = fixture
        .home
        .join(".local/share/cortexkit/installer-manifest.json");
    if !already_installed {
        fs::remove_file(&runner).unwrap();
        let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        inventory["mutations"]
            .as_array_mut()
            .unwrap()
            .retain(|entry| entry["path"] != json!(runner));
        fs::write(&manifest, serde_json::to_vec_pretty(&inventory).unwrap()).unwrap();
    }
    let before: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let ledger = fixture._root.path().join("runner-probes");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$0\" >> '{}'\n{}\n",
        ledger.display(),
        if fails_warm_exec {
            "exit 1".to_string()
        } else {
            format!("echo '{binary} 0.2.0'")
        }
    );
    let archive = stored_zip(&[(binary, script.as_bytes())]);
    let index = serve_signed_index(|base| {
        let (mut index, mut assets) = upgrade_index(
            base,
            "0.55.1",
            &"22".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        );
        index["components"]["core"]["assets"][host_target()][binary] = fixture_asset(
            format!("{base}/{binary}.zip"),
            sha256_hex(&archive),
            archive.len() as u64,
            None,
        );
        assets.insert(format!("/{binary}.zip"), archive.clone());
        (index, assets)
    });
    let output = fixture.command(&index, &["upgrade"]).output().unwrap();
    let after: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    if fails_warm_exec {
        assert!(
            !output.status.success(),
            "a runner that fails warm-exec must fail upgrade"
        );
        assert!(
            text(&output.stderr).contains("warm-execution"),
            "{}",
            text(&output.stderr)
        );
        assert!(
            !runner.exists(),
            "rollback must remove a newly installed companion"
        );
        assert_eq!(after, before, "rollback must restore the prior inventory");
    } else {
        assert_exit(&output, 0);
        assert_eq!(fs::read(&runner).unwrap(), script.as_bytes());
        let entry = after["mutations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == json!(runner))
            .expect("runner recorded after placement");
        assert_eq!(entry["archive_sha256"], sha256_hex(&archive));
        assert_eq!(entry["sha256"], sha256_hex(script.as_bytes()));
        assert_eq!(entry["version"], "0.2.0");
        assert!(!runner.with_extension("ck-upgrade.rollback").exists());
    }
    let probes = fs::read_to_string(ledger).expect("the moved runner was warm-executed");
    assert!(
        probes.lines().all(|path| path == runner.to_str().unwrap()),
        "only the final destination may be probed: {probes}"
    );
}

#[cfg(unix)]
#[test]
fn upgrade_pre_runner_core_gains_verified_runner() {
    exercise_runner_upgrade("upgrade-new-runner", "ck-script-runner-bun", false, false);
}

#[cfg(unix)]
#[test]
fn upgrade_new_runner_rollback_restores_absence_and_inventory() {
    exercise_runner_upgrade(
        "upgrade-runner-rollback",
        "ck-script-runner-bun",
        false,
        true,
    );
}

#[cfg(unix)]
#[test]
fn upgrade_existing_runner_is_replaced_in_place() {
    exercise_runner_upgrade(
        "upgrade-existing-runner",
        "ck-script-runner-bun",
        true,
        false,
    );
}

#[cfg(unix)]
#[test]
fn upgrade_pre_python_core_gains_verified_python_runner() {
    exercise_runner_upgrade(
        "upgrade-new-python-runner",
        "ck-script-runner-python",
        false,
        false,
    );
}

#[cfg(unix)]
#[test]
fn upgrade_new_python_runner_rollback_restores_absence_and_inventory() {
    exercise_runner_upgrade(
        "upgrade-python-runner-rollback",
        "ck-script-runner-python",
        false,
        true,
    );
}

#[cfg(unix)]
#[test]
fn upgrade_existing_python_runner_is_replaced_in_place() {
    exercise_runner_upgrade(
        "upgrade-existing-python-runner",
        "ck-script-runner-python",
        true,
        false,
    );
}

#[cfg(unix)]
#[test]
fn upgrade_prints_no_undo_on_success_or_failure() {
    let (fixture, index, ..) = upgrade_backup::setup();
    let success = upgrade_backup::backup_command(
        &fixture,
        &index,
        &["upgrade", "--backup"],
        2 * 1024 * 1024 * 1024,
    )
    .output()
    .unwrap();
    assert_exit(&success, 0);
    assert!(text(&success.stdout).contains("Done."), "{success:?}");
    let said = format!("{}{}", text(&success.stdout), text(&success.stderr));
    assert!(!said.contains("undo") && !said.contains("undone"), "{said}");

    // The message names the log's path, so the folder's name mustn't hold the word.
    let fixture = UpgradeFixture::new("upgrade-fails-quietly");
    let runner = fixture
        .home
        .join(".local/share/cortexkit/bin")
        .join("ck-script-runner-bun");
    let manifest = fixture
        .home
        .join(".local/share/cortexkit/installer-manifest.json");
    fs::remove_file(&runner).unwrap();
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    inventory["mutations"]
        .as_array_mut()
        .unwrap()
        .retain(|entry| entry["path"] != json!(runner));
    fs::write(&manifest, serde_json::to_vec_pretty(&inventory).unwrap()).unwrap();
    let script: &[u8] = b"#!/bin/sh\nexit 1\n";
    let archive = stored_zip(&[("ck-script-runner-bun", script)]);
    let index = serve_signed_index(|base| {
        let (mut index, mut assets) = upgrade_index(
            base,
            "0.55.1",
            &"22".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        );
        index["components"]["core"]["assets"][host_target()]["ck-script-runner-bun"] =
            fixture_asset(
                format!("{base}/ck-script-runner-bun.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                None,
            );
        assets.insert("/ck-script-runner-bun.zip".to_owned(), archive);
        (index, assets)
    });
    let failed = fixture
        .command(&index, &["upgrade", "--no-backup"])
        .output()
        .unwrap();
    assert_exit(&failed, 1);
    assert!(
        text(&failed.stderr).contains("warm-execution"),
        "{failed:?}"
    );
    let said = format!("{}{}", text(&failed.stdout), text(&failed.stderr));
    assert!(!said.contains("undo") && !said.contains("undone"), "{said}");
}

#[test]
fn upgrade_verbose_keeps_every_preexisting_outcome_line() {
    let fixture = UpgradeFixture::new("ck-upgrade-verbose");
    let index = serve_signed_index(|base| {
        upgrade_index(
            base,
            "0.55.1",
            &"22".repeat(32),
            "0.17.9",
            &"44".repeat(32),
            "0.8.0",
            &"55".repeat(32),
        )
    });
    let output = fixture
        .command(&index, &["upgrade", "--verbose"])
        .output()
        .unwrap();

    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    for outcome in [
        "  outcome: no-op: ck-subc-mcp is already current",
        "  outcome: no-op: ck-aft is already current",
        "  outcome: no-op: ck-claustrum is already current",
        "  outcome: no-op: ck-auth is already current",
        "  outcome: no-op: ck-subc is already current",
        "  outcome: no-op: ck is already current",
    ] {
        assert!(stdout.contains(outcome), "missing {outcome:?}:\n{stdout}");
    }
}

#[test]
fn daemon_lint_uses_its_explicit_config_without_a_daemon_connection() {
    let temp = TempDir::new("ck-daemon-lint");
    let config = temp.path().join("subc.jsonc");
    fs::write(&config, r#"{"version":1,"modules":{}}"#).unwrap();

    let output = ck_command()
        .args(["daemon", "lint"])
        .arg(&config)
        .output()
        .unwrap();

    assert_exit(&output, 2);
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    assert!(
        text(&output.stdout).contains("checked 0 of 0 configured modules"),
        "stdout: {}",
        text(&output.stdout)
    );
}

// A copy of ck under a `ck-<name>` filename on PATH is what cargo test
// produces on Windows, where target/debug and its deps directory are
// prepended to PATH and every other build of ck sits there as `ck-<hash>`.
// The probe ck sends to domains is `--ck-domain`; if ck answered that flag
// by rendering help, help would discover domains, discover the copy, probe
// it, and the copy would do the same: each level waits out the two-second
// probe deadline and leaves orphans that keep spawning. Two properties keep
// that impossible, each proven here against real copies of ck rather than
// scripts, and measured by counting the probes a command launches (the
// test build logs each one as the parent spawns it), because a timing bound
// cannot tell a probe deadline from a loaded host: ck refuses `--ck-domain`
// before any discovery, so the probe launches nothing; and a ck copy is
// never listed as a domain by `--help`, which probes each copy exactly once
// and, since each copy refuses without probing, launches nothing further.
/// The one test allowed to place production-named (`ck-*`) executables.
const TWIN_TEST: &str = "a_copy_of_ck_on_path_is_neither_probed_recursively_nor_listed";

const PRODUCTION_NAME_EXEMPTIONS: &[(&str, &str)] =
    &[(TWIN_TEST, "ck-twin"), (TWIN_TEST, "ck-twin-two")];

/// The control for the twin exemption: in this same file, a production-named
/// spawn outside it is still refused, whether it borrows the twin test's name,
/// names a file the exemption does not list, or skips the exemption entirely.
#[test]
fn a_production_named_spawn_outside_the_twin_exemption_is_refused() {
    let bin = Path::new("/fixture/bin");
    let refused = |attempt: &dyn Fn()| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(attempt)).is_err()
    };
    assert!(
        refused(&|| {
            cortexkit_test_support::exempt_production_executable(
                TWIN_TEST,
                &bin.join("ck-twin"),
                PRODUCTION_NAME_EXEMPTIONS,
            );
        }),
        "another test must not borrow the twin test's exemption"
    );
    assert!(
        refused(&|| {
            cortexkit_test_support::exempt_production_executable(
                "a_production_named_spawn_outside_the_twin_exemption_is_refused",
                &bin.join("ck-twin"),
                PRODUCTION_NAME_EXEMPTIONS,
            );
        }),
        "the exemption names one test"
    );
    assert!(
        refused(&|| {
            let _ = cortexkit_test_support::dev_command(bin.join(platform_binary("ck-twin")));
        }),
        "the spawn guard refuses a ck-* program"
    );
}

#[test]
fn a_copy_of_ck_on_path_is_neither_probed_recursively_nor_listed() {
    let temp = TempDir::new("ck-twin-on-path");
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("create fake PATH");
    let invocations = temp.path().join("probes.log");
    let count_probes = || {
        fs::read_to_string(&invocations)
            .map(|log| {
                log.lines()
                    .filter(|line| line.starts_with("probe "))
                    .count()
            })
            .unwrap_or(0)
    };
    // Two copies, because a ck never probes its own executable: the CI shape
    // has many builds of ck side by side, and the recursion runs between
    // them, each copy probing the other.
    //
    // These copies keep `ck-` names on purpose, the one exemption from the
    // rule that test processes run as `ckdev-*`: what this test checks is
    // ck's production discovery of external domains, which matches `ck-*`
    // executables on PATH by design, so a `ckdev-` copy would never be probed
    // and the test would check something else. ck itself, not this test,
    // starts them, and each refuses `--ck-domain` and exits within
    // milliseconds. The exemption names this test and these two file names
    // exactly; any other production-named placement is refused.
    for name in ["ck-twin", "ck-twin-two"] {
        let copy = bin.join(platform_binary(name));
        common::copy_executable(
            Path::new(env!("CARGO_BIN_EXE_ck-under-test")),
            cortexkit_test_support::exempt_production_executable(
                TWIN_TEST,
                &copy,
                PRODUCTION_NAME_EXEMPTIONS,
            ),
        );
    }
    let path = std::env::join_paths(
        std::iter::once(bin.clone()).chain(std::env::split_paths(&system_path_only())),
    )
    .expect("fixture PATH");

    // The probe itself: ck must answer without discovering anything, so it
    // launches no probe of its own.
    let probed = ck_command()
        .arg("--ck-domain")
        .env("PATH", &path)
        .env("CK_TEST_INVOCATION_LOG", &invocations)
        .output()
        .expect("probe ck itself");
    assert_eq!(
        count_probes(),
        0,
        "ck --ck-domain launched probes:\n{}",
        fs::read_to_string(&invocations).unwrap_or_default()
    );
    assert_exit(&probed, 2);
    assert!(
        probed.stdout.is_empty(),
        "a probed ck must print no headline:\n{}",
        text(&probed.stdout)
    );
    assert!(
        text(&probed.stderr).contains("not a domain"),
        "refusal names the reason:\n{}",
        text(&probed.stderr)
    );

    // Help discovers: each copy is probed exactly once, the copies launch
    // no probes of their own (they inherit the log and would show here),
    // and neither is listed.
    fs::remove_file(&invocations).ok();
    let help = ck_command()
        .arg("--help")
        .env("PATH", &path)
        .env("CK_TEST_INVOCATION_LOG", &invocations)
        .output()
        .expect("run help with a ck copy on PATH");
    assert_exit(&help, 0);
    assert_eq!(
        count_probes(),
        2,
        "help must probe each of the two copies exactly once and nothing else:\n{}",
        fs::read_to_string(&invocations).unwrap_or_default()
    );
    let help_text = text(&help.stdout);
    assert!(
        !help_text.contains("\n  twin"),
        "a copy of ck was listed as a domain:\n{help_text}"
    );

    // An unknown flag takes the same no-discovery path: one line and the
    // next step, never the rendered command tree.
    let unknown = ck_command()
        .arg("--no-such-flag")
        .env("PATH", &path)
        .output()
        .expect("unknown flag");
    assert_exit(&unknown, 2);
    assert_eq!(
        text(&unknown.stderr).trim(),
        "unknown flag '--no-such-flag'. Run ck --help."
    );
}

/// One program can carry several faces chosen by argv[0], installed as
/// symlinks (entorhinal's `ck-projects` and `ck-workspaces` both link to
/// `ck-entorhinal`). ck must probe and run the name it found on PATH, not the
/// file the link points to, or every face arrives as the module and the
/// domain can never answer its handshake.
#[cfg(unix)]
#[test]
fn a_domain_installed_as_a_symlink_is_probed_and_run_by_its_own_name() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let temp = TempDir::new("ck-domain-symlink-face");
    let bin = temp.path().join("bin");
    let store = temp.path().join("store");
    fs::create_dir_all(&bin).expect("create fake PATH");
    fs::create_dir_all(&store).expect("create program dir");
    // Answers as a domain only under the face name; under its own file name
    // it refuses the probe exactly as a module binary does. `${0##*/}` rather
    // than basename: PATH holds only the fake bin, so no external command runs.
    let program = store.join("multi-face");
    fs::write(
        &program,
        "#!/bin/sh\ncase \"${0##*/}\" in\n  ck-faced)\n    if [ \"$1\" = \"--ck-domain\" ]; then echo \"faced domain headline\"; exit 0; fi\n    echo \"ran as ck-faced: $*\"; exit 0 ;;\n  *) echo \"unknown flag\" >&2; exit 64 ;;\nesac\n",
    )
    .expect("write multi-face program");
    let mut permissions = fs::metadata(&program).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&program, permissions).expect("mark executable");
    symlink(&program, bin.join("ck-faced")).expect("link the face");

    let cache = temp.path().join("update-metadata.json");
    let dispatched = ck_command()
        .args(["faced", "list"])
        .env("PATH", &bin)
        .env("CK_UPDATE_CACHE_PATH", &cache)
        .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", "8000")
        .output()
        .expect("dispatch the symlinked face");
    assert_exit(&dispatched, 0);
    assert_eq!(text(&dispatched.stdout).trim(), "ran as ck-faced: list");
}

#[cfg(unix)]
fn write_domain_program(directory: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(directory).expect("create fake domain directory");
    let path = directory.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake domain");
    let mut permissions = fs::metadata(&path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).expect("mark fake domain executable");
    path
}

#[cfg(unix)]
#[test]
fn domain_in_cortexkit_bin_is_discovered_and_dispatched() {
    let temp = TempDir::new("ck-domain-data-bin");
    let data_home = temp.path().join("data-home");
    let domain_bin = data_home.join("cortexkit").join("bin");
    write_domain_program(
        &domain_bin,
        "ck-local-only",
        "if [ \"$1\" = \"--ck-domain\" ]; then echo 'local domain'; exit 0; fi\necho dispatched-from-cortexkit-bin",
    );

    let dispatched = ck_command()
        .args(["local-only", "list"])
        .env("XDG_DATA_HOME", &data_home)
        .env("PATH", system_path_only())
        .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", "8000")
        .output()
        .expect("dispatch a domain installed only in CortexKit bin");
    assert_exit(&dispatched, 0);
    assert_eq!(
        text(&dispatched.stdout).trim(),
        "dispatched-from-cortexkit-bin"
    );
}

#[cfg(unix)]
#[test]
fn cortexkit_bin_domain_takes_precedence_over_path_domain() {
    let temp = TempDir::new("ck-domain-bin-precedence");
    let data_home = temp.path().join("data-home");
    let domain_bin = data_home.join("cortexkit").join("bin");
    let path_bin = temp.path().join("path-bin");
    write_domain_program(
        &domain_bin,
        "ck-priority",
        "if [ \"$1\" = \"--ck-domain\" ]; then echo 'bin-folder headline'; exit 0; fi\necho dispatched-from-cortexkit-bin",
    );
    write_domain_program(
        &path_bin,
        "ck-priority",
        "if [ \"$1\" = \"--ck-domain\" ]; then echo 'PATH headline'; exit 0; fi\necho dispatched-from-PATH",
    );

    let dispatched = ck_command()
        .args(["priority", "list"])
        .env("XDG_DATA_HOME", &data_home)
        .env("PATH", &path_bin)
        .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", "8000")
        .output()
        .expect("dispatch the higher-priority domain");
    assert_exit(&dispatched, 0);
    assert_eq!(
        text(&dispatched.stdout).trim(),
        "dispatched-from-cortexkit-bin"
    );

    let help = ck_command()
        .arg("--help")
        .env("XDG_DATA_HOME", &data_home)
        .env("PATH", &path_bin)
        .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", "8000")
        .output()
        .expect("list the selected domain once");
    assert_exit(&help, 0);
    let help_text = text(&help.stdout);
    assert!(help_text.contains("bin-folder headline"), "{help_text}");
    assert!(!help_text.contains("PATH headline"), "{help_text}");
    assert_eq!(
        help_text
            .lines()
            .filter(|line| line.contains("priority"))
            .count(),
        1,
        "a domain present in both locations must be listed only once:\n{help_text}"
    );
}

#[cfg(unix)]
#[test]
fn non_domain_in_cortexkit_bin_is_neither_listed_nor_dispatched() {
    let temp = TempDir::new("ck-domain-bin-nondomain");
    let data_home = temp.path().join("data-home");
    let domain_bin = data_home.join("cortexkit").join("bin");
    write_domain_program(
        &domain_bin,
        "ck-not-domain",
        "if [ \"$1\" = \"--ck-domain\" ]; then exit 1; fi\necho SHOULD_NOT_DISPATCH",
    );

    let help = ck_command()
        .arg("--help")
        .env("XDG_DATA_HOME", &data_home)
        .env("PATH", system_path_only())
        .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", "8000")
        .output()
        .expect("list domains without the non-domain binary");
    assert_exit(&help, 0);
    assert!(
        !text(&help.stdout).contains("not-domain"),
        "a binary that declined the handshake was listed:\n{}",
        text(&help.stdout)
    );

    let refused = ck_command()
        .arg("not-domain")
        .env("XDG_DATA_HOME", &data_home)
        .env("PATH", system_path_only())
        .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", "8000")
        .output()
        .expect("refuse to dispatch the non-domain binary");
    assert_exit(&refused, 1);
    assert!(
        refused.stdout.is_empty(),
        "non-domain binary was dispatched"
    );
    assert!(
        text(&refused.stderr).contains("is not a ck command"),
        "the refusal should explain why dispatch was denied:\n{}",
        text(&refused.stderr)
    );
}

#[cfg(unix)]
#[test]
fn path_only_domain_is_discovered_and_dispatched() {
    let temp = TempDir::new("ck-domain-path-only");
    let data_home = temp.path().join("data-home");
    let path_bin = temp.path().join("path-bin");
    fs::create_dir_all(&data_home).expect("create isolated data home without a domain");
    write_domain_program(
        &path_bin,
        "ck-path-only",
        "if [ \"$1\" = \"--ck-domain\" ]; then echo 'PATH-only domain'; exit 0; fi\necho dispatched-from-PATH",
    );

    let dispatched = ck_command()
        .args(["path-only", "list"])
        .env("XDG_DATA_HOME", &data_home)
        .env("PATH", &path_bin)
        .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", "8000")
        .output()
        .expect("dispatch a domain found only on PATH");
    assert_exit(&dispatched, 0);
    assert_eq!(text(&dispatched.stdout).trim(), "dispatched-from-PATH");
}

/// `su - name` and `sudo -u name` don't set XDG_RUNTIME_DIR. `ck` finds the service
/// without it, but `ck-auth` told Setup that the running vault couldn't be reached.
#[cfg(target_os = "linux")]
#[test]
fn a_program_that_ck_starts_finds_the_accounts_runtime_folder() {
    let temp = TempDir::new("ck-runtime-folder");
    let (home, folder) = (temp.path().join("home"), temp.path().join("run"));
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&folder).unwrap();
    write_domain_program(
        &temp.path().join("data/cortexkit/bin"),
        "ck-where",
        "if [ \"$1\" = \"--ck-domain\" ]; then echo where; exit 0; fi\necho \"at:$XDG_RUNTIME_DIR\"",
    );
    let asked = |set: Option<&str>| {
        let mut command = ck_command();
        command
            .args(["where", "now"])
            .env("HOME", &home)
            .env("XDG_DATA_HOME", temp.path().join("data"))
            .env("CK_TEST_RUNTIME_FOLDER", &folder)
            .env_remove("XDG_RUNTIME_DIR");
        if let Some(set) = set {
            command.env("XDG_RUNTIME_DIR", set);
        }
        let output = command.output().unwrap();
        assert_exit(&output, 0);
        text(&output.stdout).trim().to_owned()
    };
    assert_eq!(asked(None), format!("at:{}", folder.display()));
    assert_eq!(asked(Some("")), format!("at:{}", folder.display()));
    assert_eq!(asked(Some("/set/by/login")), "at:/set/by/login");
}

#[cfg(unix)]
#[test]
fn mcp_gateway_domain_is_listed_and_invoked_through_ck() {
    let temp = TempDir::new("ck-mcp-domain");
    let data_home = temp.path().join("data-home");
    let domain_bin = data_home.join("cortexkit").join("bin");
    write_domain_program(
        &domain_bin,
        "ck-subc-mcp",
        "if [ \"$1\" = \"--ck-domain\" ]; then printf '%s\\n' 'CortexKit MCP gateway'; exit 0; fi\nprintf 'forwarded:'\nfor arg in \"$@\"; do printf ' <%s>' \"$arg\"; done\nprintf '\\n'",
    );

    let help = ck_command()
        .arg("--help")
        .env("XDG_DATA_HOME", &data_home)
        .output()
        .expect("render command help with the MCP gateway");
    assert_exit(&help, 0);
    assert!(
        text(&help.stdout).contains("subc-mcp  CortexKit MCP gateway"),
        "the opted-in MCP gateway should be listed:\n{}",
        text(&help.stdout)
    );

    let dispatched = ck_command()
        .args(["subc-mcp", "shim", "--harness", "opencode"])
        .env("XDG_DATA_HOME", &data_home)
        .output()
        .expect("dispatch the MCP shim through ck");
    assert_exit(&dispatched, 0);
    assert_eq!(
        text(&dispatched.stdout),
        "forwarded: <shim> <--harness> <opencode>\n"
    );
}

#[cfg(unix)]
#[test]
fn external_domain_replaces_ck_and_preserves_signal_behavior() {
    use std::os::unix::process::ExitStatusExt;

    fn wait_for_path(path: &Path, duration: Duration) -> bool {
        let deadline = std::time::Instant::now() + duration;
        while std::time::Instant::now() < deadline {
            if path.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        path.exists()
    }

    fn wait_for_child(
        child: &mut std::process::Child,
        duration: Duration,
    ) -> Option<std::process::ExitStatus> {
        let deadline = std::time::Instant::now() + duration;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(None) | Err(_) => return None,
            }
        }
    }

    fn signal_pid(pid: u32, signal: &str) {
        let status = Command::new("kill")
            .args([format!("-{signal}"), pid.to_string()])
            .status()
            .expect("send a signal to the domain process");
        assert!(status.success(), "kill -{signal} {pid} failed: {status}");
    }

    fn pid_is_running(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn wait_for_pid_exit(pid: u32, duration: Duration) -> bool {
        let deadline = std::time::Instant::now() + duration;
        while std::time::Instant::now() < deadline {
            if !pid_is_running(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        !pid_is_running(pid)
    }

    let temp = TempDir::new("ck-domain-signals");
    let data_home = temp.path().join("data-home");
    let domain_bin = data_home.join("cortexkit").join("bin");
    write_domain_program(
        &domain_bin,
        "ck-signal-probe",
        "if [ \"$1\" = \"--ck-domain\" ]; then printf '%s\\n' 'Signal fixture'; exit 0; fi\n\
         trap 'printf \"term\\n\" > \"$CK_DOMAIN_TERM_MARKER\"; exit 7' TERM\n\
         printf '%s\\n' \"$$\" > \"$CK_DOMAIN_STARTED_MARKER.tmp\"\n\
         mv \"$CK_DOMAIN_STARTED_MARKER.tmp\" \"$CK_DOMAIN_STARTED_MARKER\"\n\
         while :; do sleep 0.05; done",
    );

    // The fixture writes its pid to a temporary name and renames it into
    // place, so the marker appears only once it holds the whole pid. The test
    // reads the pid as soon as the marker exists, and a plain `>` redirect
    // creates the file empty before writing to it.
    let started = temp.path().join("term-started");
    let term_marker = temp.path().join("term-received");
    let mut ck = ck_command()
        .arg("signal-probe")
        .env("XDG_DATA_HOME", &data_home)
        .env("CK_DOMAIN_STARTED_MARKER", &started)
        .env("CK_DOMAIN_TERM_MARKER", &term_marker)
        .spawn()
        .expect("start ck with the signal fixture");
    let started_in_time = wait_for_path(&started, Duration::from_secs(5));
    if !started_in_time {
        let _ = ck.kill();
        let _ = ck.wait();
    }
    assert!(started_in_time, "domain fixture did not start");
    let domain_pid: u32 = fs::read_to_string(&started)
        .expect("read domain process pid")
        .trim()
        .parse()
        .expect("domain process pid is numeric");
    signal_pid(ck.id(), "TERM");
    let term_status = wait_for_child(&mut ck, Duration::from_secs(5));
    let term_marker_written = wait_for_path(&term_marker, Duration::from_secs(3));
    if !term_marker_written {
        // Send SIGTERM directly so a failed test never leaves the fixture running.
        signal_pid(domain_pid, "TERM");
        let _ = wait_for_path(&term_marker, Duration::from_secs(3));
    }
    let domain_stopped = wait_for_pid_exit(domain_pid, Duration::from_secs(3));
    let term_status = term_status.unwrap_or_else(|| {
        let _ = ck.kill();
        ck.wait().expect("reap ck after the bounded wait")
    });
    assert!(
        domain_stopped,
        "domain script remained running after SIGTERM"
    );
    assert!(
        term_marker_written,
        "the domain process did not handle SIGTERM"
    );
    assert_eq!(term_status.code(), Some(7));

    let started = temp.path().join("sigkill-started");
    let mut ck = ck_command()
        .arg("signal-probe")
        .env("XDG_DATA_HOME", &data_home)
        .env("CK_DOMAIN_STARTED_MARKER", &started)
        .env(
            "CK_DOMAIN_TERM_MARKER",
            temp.path().join("sigkill-term-received"),
        )
        .spawn()
        .expect("start ck for the SIGKILL fixture");
    let started_in_time = wait_for_path(&started, Duration::from_secs(5));
    if !started_in_time {
        let _ = ck.kill();
        let _ = ck.wait();
    }
    assert!(started_in_time, "domain fixture did not start for SIGKILL");
    let domain_pid: u32 = fs::read_to_string(&started)
        .expect("read domain process pid")
        .trim()
        .parse()
        .expect("domain process pid is numeric");
    signal_pid(domain_pid, "KILL");
    let status = wait_for_child(&mut ck, Duration::from_secs(5)).unwrap_or_else(|| {
        let _ = ck.kill();
        ck.wait().expect("reap ck after the bounded SIGKILL wait")
    });
    assert_eq!(status.signal(), Some(9));
    assert!(
        wait_for_pid_exit(domain_pid, Duration::from_secs(3)),
        "domain script remained running after SIGKILL"
    );
}

#[cfg(unix)]
#[test]
fn external_domains_opt_in_dispatch_and_cache_their_probe() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new("ck-domain-probes");
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("create fake PATH");
    let count = temp.path().join("yes-probe-count");
    let cache = temp.path().join("update-metadata.json");
    let write_program = |name: &str, body: &str| {
        let path = bin.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake domain");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("mark fake domain executable");
    };
    write_program(
        "ck-yes",
        "if [ \"$1\" = \"--ck-domain\" ]; then printf x >> \"$CK_DOMAIN_PROBE_COUNT\"; echo \"helpful fake domain\"; exit 0; fi\necho dispatched-yes",
    );
    write_program("ck-no", "exit 1");
    // Far longer than the probe deadline, so the elapsed-time bound below
    // distinguishes "the deadline fired" from "the probe finished on its own".
    write_program("ck-hang", "sleep 30");
    write_program("ck-aft", "exit 1");
    write_program("ck-mc", "exit 1");
    // A rollback snapshot beside a live binary. It is the SAME program as
    // ck-yes and would answer the handshake if asked; the count below proves
    // it is never asked, because a dotted name is not a domain.
    write_program(
        "ck-yes.bak-20260914T004527",
        "if [ \"$1\" = \"--ck-domain\" ]; then printf x >> \"$CK_DOMAIN_PROBE_COUNT\"; echo \"stale snapshot answering\"; exit 0; fi",
    );

    // The production probe deadline is two seconds; under a full parallel
    // suite a shell-script domain has taken longer than that just to start,
    // and a genuine domain then read as refused. The test build accepts a
    // wider deadline, which changes nothing about what is proven: the hang
    // is 30 s, so returning well under that still shows the deadline fired.
    let probe_deadline_ms = "8000";
    let started = std::time::Instant::now();
    let help = ck_command()
        .arg("--help")
        .env("PATH", &bin)
        .env("CK_DOMAIN_PROBE_COUNT", &count)
        .env("CK_UPDATE_CACHE_PATH", &cache)
        .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", probe_deadline_ms)
        .output()
        .expect("run help");
    assert_exit(&help, 0);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "a hanging probe must stop at the probe deadline, not run to completion (took {:?})",
        started.elapsed()
    );
    let help_text = text(&help.stdout);
    assert!(
        help_text.contains("yes       helpful fake domain"),
        "approved domain is listed with its headline:\n{help_text}"
    );
    assert!(
        !help_text.contains("\n  no "),
        "refusing binary leaked into help:\n{help_text}"
    );
    assert!(
        !help_text.contains("\n  hang "),
        "hanging binary leaked into help:\n{help_text}"
    );
    assert!(
        !help_text.contains("\n  aft "),
        "module binary leaked into help:\n{help_text}"
    );
    assert_eq!(
        fs::read_to_string(&count).expect("probe count"),
        "x",
        "exactly one probe: the dotted rollback snapshot must never be spawned"
    );
    assert!(
        !help_text.contains("yes.bak"),
        "rollback snapshot leaked into help as a domain:\n{help_text}"
    );

    let refusing = ck_command()
        .arg("no")
        .env("PATH", &bin)
        .env("CK_UPDATE_CACHE_PATH", &cache)
        .output()
        .expect("reject unapproved domain");
    assert_exit(&refusing, 1);
    assert!(
        refusing.stdout.is_empty(),
        "unapproved domain was dispatched"
    );

    for _ in 0..2 {
        let dispatched = ck_command()
            .arg("yes")
            .env("PATH", &bin)
            .env("CK_DOMAIN_PROBE_COUNT", &count)
            .env("CK_UPDATE_CACHE_PATH", &cache)
            .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", probe_deadline_ms)
            .output()
            .expect("dispatch approved domain");
        assert_exit(&dispatched, 0);
        assert_eq!(text(&dispatched.stdout).trim(), "dispatched-yes");
        assert_eq!(
            fs::read_to_string(&count).expect("cached probe count"),
            "x",
            "a command uses the answer that the help page stored",
        );
    }

    fs::write(
        bin.join("ck-yes"),
        "#!/bin/sh\nif [ \"$1\" = \"--ck-domain\" ]; then printf x >> \"$CK_DOMAIN_PROBE_COUNT\"; echo \"helpful fake domain\"; exit 0; fi\necho dispatched-yes\n# changed\n",
    )
    .expect("change fake domain");
    let refreshed = ck_command()
        .arg("yes")
        .env("PATH", &bin)
        .env("CK_DOMAIN_PROBE_COUNT", &count)
        .env("CK_UPDATE_CACHE_PATH", &cache)
        .env("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS", probe_deadline_ms)
        .output()
        .expect("dispatch the changed domain");
    assert_exit(&refreshed, 0);
    assert_eq!(
        fs::read_to_string(&count).expect("changed probe count"),
        "xx",
        "a changed binary must be probed again"
    );

    let module = ck_command()
        .arg("aft")
        .env("PATH", &bin)
        .env("CK_DOMAIN_PROBE_COUNT", &count)
        .env("CK_UPDATE_CACHE_PATH", &cache)
        .output()
        .expect("reject module binary");
    assert_exit(&module, 1);
    assert_eq!(
        text(&module.stderr).trim(),
        "'aft' is a module, not a command. Try: ck module status aft"
    );

    let mc = ck_command()
        .arg("mc")
        .env("PATH", &bin)
        .env("CK_UPDATE_CACHE_PATH", &cache)
        .output()
        .expect("reject magic-context module binary");
    assert_exit(&mc, 1);
    assert_eq!(
        text(&mc.stderr).trim(),
        "'mc' is a module, not a command. Try: ck module status magic-context"
    );

    let unknown = ck_command()
        .arg("nosuch")
        .env("PATH", &bin)
        .env("CK_UPDATE_CACHE_PATH", &cache)
        .output()
        .expect("reject unknown command");
    assert_exit(&unknown, 1);
    assert!(
        text(&unknown.stderr)
            .contains("unknown command 'nosuch'. No ck-nosuch in the CortexKit bin folder ("),
        "unknown-command diagnostic did not name the managed bin folder:\n{}",
        text(&unknown.stderr)
    );
    assert!(
        text(&unknown.stderr).contains("from XDG_DATA_HOME) or on PATH. Run ck --help."),
        "unknown-command diagnostic did not name its search sources:\n{}",
        text(&unknown.stderr)
    );
    assert!(!text(&unknown.stderr).contains("usage:"));
}

#[cfg(not(windows))]
#[test]
fn unknown_command_names_managed_bin_folder_from_xdg_data_home() {
    let temp = TempDir::new("ck-unknown-xdg-data-home");
    let home = temp.path().join("home");
    let xdg_data_home = home.join("xdg");
    let path = temp.path().join("path");
    fs::create_dir_all(&home).expect("create isolated home");
    fs::create_dir_all(&path).expect("create isolated PATH");

    let output = ck_command()
        .arg("nosuchdomain")
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg_data_home)
        .env("PATH", &path)
        .output()
        .expect("run unknown command with XDG data home");
    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr).trim(),
        "unknown command 'nosuchdomain'. No ck-nosuchdomain in the CortexKit bin folder (~/xdg/cortexkit/bin, from XDG_DATA_HOME) or on PATH. Run ck --help."
    );
}

#[cfg(not(windows))]
#[test]
fn unknown_command_names_managed_bin_folder_from_home() {
    let temp = TempDir::new("ck-unknown-home-data-home");
    let home = temp.path().join("home");
    let path = temp.path().join("path");
    fs::create_dir_all(&home).expect("create isolated home");
    fs::create_dir_all(&path).expect("create isolated PATH");

    let output = ck_command()
        .arg("nosuchdomain")
        .env("HOME", &home)
        .env_remove("XDG_DATA_HOME")
        .env("PATH", &path)
        .output()
        .expect("run unknown command with HOME data home");
    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr).trim(),
        "unknown command 'nosuchdomain'. No ck-nosuchdomain in the CortexKit bin folder (~/.local/share/cortexkit/bin, from HOME) or on PATH. Run ck --help."
    );
}

#[test]
fn mc_hint_names_the_daemon_module_id() {
    let output = ck_command().arg("mc").output().unwrap();
    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr),
        "'mc' is a module, not a command. Try: ck module status magic-context\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_logs_merges_sources_by_timestamp_and_reports_real_filter_counts() {
    let module_id = "merged-logs";
    let data_home = unique_temp_dir("ck-module-logs-data");
    let module_logs = data_home.join("cortexkit").join(module_id).join("logs");
    let run_logs = data_home.join("cortexkit").join("run").join("logs");
    fs::create_dir_all(&module_logs).unwrap();
    fs::create_dir_all(&run_logs).unwrap();
    // Fleet-logging r2 layout: ONE dated segment per module carries every lane
    // (the module process and each harness plugin), told apart by the
    // `harness=` bound field on the line rather than by file name. The
    // daemon's own log is `subc.<date>.log` in the run directory. The stderr
    // capture is raw child bytes and is deliberately not in the fleet format.
    fs::write(
        module_logs.join(format!("{module_id}.2026-09-05.log")),
        format!(
            "2026-09-05T10:00:00.000Z DEBUG {module_id}: hidden debug\n\
             2026-09-05T10:00:01.000Z INFO  {module_id}: [harness=opencode] plugin line\n\
             2026-09-05T10:00:03.000Z INFO  {module_id}.perf: module line ms=7\n"
        ),
    )
    .unwrap();
    fs::write(
        run_logs.join(format!("{module_id}.stderr.log")),
        // Genuinely raw child output: a Rust panic line carries no timestamp
        // or level. (An r1-shaped line here would now parse, correctly, since
        // pre-adoption modules wrote r1 to stderr.)
        "thread 'main' panicked at src/main.rs:12:5: captured line\n",
    )
    .unwrap();
    fs::write(
        run_logs.join("subc.2026-09-05.log"),
        format!(
            "2026-09-05T10:00:02.000Z WARN  subc: daemon line module_id={module_id}\n\
             2026-09-05T10:00:05.000Z INFO  subc: unrelated module_id=other\n"
        ),
    )
    .unwrap();
    let daemon = ScriptedDaemon::start(
        "ck-module-logs-merge",
        vec![ScriptedControlStep {
            expected: ClientControlRequest::SupervisorList {},
            action: ScriptedControlAction::Reply(Box::new(ClientControlResponse::SupervisorList {
                generation: 1,
                modules: vec![scripted_supervisor_entry(module_id, None)],
                daemon: None,
                agent_commands: None,
            })),
        }],
    )
    .await;

    let output = ck_command()
        .args([
            "module", "logs", module_id, "-n", "20", "--level", "info", "--subc",
        ])
        .arg(&daemon.connection_file_path)
        .env("XDG_DATA_HOME", &*data_home)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        concat!(
            "mod          2026-09-05T10:00:01.000Z INFO  merged-logs: [harness=opencode] plugin line\n",
            "daemon       2026-09-05T10:00:02.000Z WARN  subc: daemon line module_id=merged-logs\n",
            "mod          2026-09-05T10:00:03.000Z INFO  merged-logs.perf: module line ms=7\n",
            "stderr       thread 'main' panicked at src/main.rs:12:5: captured line\n"
        )
    );
    assert_eq!(
        text(&output.stderr),
        // The stderr capture line is raw child bytes, not fleet format, and the
        // summary says so rather than counting it as if it had parsed.
        "showing 4 of 6 lines (1 below requested level, 1 daemon lines hidden, 1 unparsed lines shown)\n"
    );
}

/// A capture file begun before daemon stamping has an unstamped head.
/// Those lines inherit the first following stamp, so they stay at the
/// beginning of the capture lane instead of becoming the merged tail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_logs_orders_legacy_capture_head_before_stamped_tail() {
    let module_id = "stamped-capture";
    let data_home = unique_temp_dir("ck-module-logs-stamped-data");
    let runtime_dir = unique_temp_dir("ck-module-logs-stamped-runtime");
    let config_home = unique_temp_dir("ck-module-logs-stamped-config");
    let module_logs = data_home.join("cortexkit").join(module_id).join("logs");
    let run_logs = data_home.join("cortexkit").join("run").join("logs");
    fs::create_dir_all(&module_logs).unwrap();
    fs::create_dir_all(&run_logs).unwrap();
    fs::write(
        module_logs.join(format!("{module_id}.2026-09-19.log")),
        format!("2026-09-19T07:04:03.000Z INFO  {module_id}: module line\n"),
    )
    .unwrap();
    fs::write(
        run_logs.join(format!("{module_id}.stderr.log")),
        concat!(
            // Written by a daemon that did not stamp capture lines yet.
            "old unstamped line\n",
            "2026-09-19T07:04:02.000Z first stamped line\n",
            "2026-09-19T07:04:05.000Z second stamped line\n",
        ),
    )
    .unwrap();
    fs::write(
        run_logs.join("subc.2026-09-19.log"),
        format!(
            "2026-09-19T07:04:01.000Z INFO  subc: spawned module_id={module_id}\n\
             2026-09-19T07:04:04.000Z WARN  subc: slow module_id={module_id}\n"
        ),
    )
    .unwrap();
    let daemon = ScriptedDaemon::start(
        "ck-module-logs-stamped",
        vec![ScriptedControlStep {
            expected: ClientControlRequest::SupervisorList {},
            action: ScriptedControlAction::Reply(Box::new(ClientControlResponse::SupervisorList {
                generation: 1,
                modules: vec![scripted_supervisor_entry(module_id, None)],
                daemon: None,
                agent_commands: None,
            })),
        }],
    )
    .await;

    let output = ck_command()
        .args(["module", "logs", module_id, "-n", "20", "--subc"])
        .arg(&daemon.connection_file_path)
        .env("XDG_DATA_HOME", &*data_home)
        .env("XDG_RUNTIME_DIR", &*runtime_dir)
        .env("XDG_CONFIG_HOME", &*config_home)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        concat!(
            "daemon       2026-09-19T07:04:01.000Z INFO  subc: spawned module_id=stamped-capture\n",
            "stderr       old unstamped line\n",
            "stderr       2026-09-19T07:04:02.000Z first stamped line\n",
            "mod          2026-09-19T07:04:03.000Z INFO  stamped-capture: module line\n",
            "daemon       2026-09-19T07:04:04.000Z WARN  subc: slow module_id=stamped-capture\n",
            "stderr       2026-09-19T07:04:05.000Z second stamped line\n",
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_logs_empty_states_are_verbatim() {
    let data_home = unique_temp_dir("ck-module-logs-empty");
    let known = "quiet-module";
    let known_daemon = ScriptedDaemon::start(
        "ck-module-logs-known-empty",
        vec![ScriptedControlStep {
            expected: ClientControlRequest::SupervisorList {},
            action: ScriptedControlAction::Reply(Box::new(ClientControlResponse::SupervisorList {
                generation: 1,
                modules: vec![scripted_supervisor_entry(known, None)],
                daemon: None,
                agent_commands: None,
            })),
        }],
    )
    .await;
    let known_output = ck_command()
        .args(["module", "logs", known, "--subc"])
        .arg(&known_daemon.connection_file_path)
        .env("XDG_DATA_HOME", &*data_home)
        .output()
        .unwrap();
    assert_exit(&known_output, 0);
    assert_eq!(text(&known_output.stdout), "no log yet for quiet-module\n");
    assert!(known_output.stderr.is_empty());

    let unknown_daemon = ScriptedDaemon::start(
        "ck-module-logs-unknown",
        vec![ScriptedControlStep {
            expected: ClientControlRequest::SupervisorList {},
            action: ScriptedControlAction::Reply(Box::new(ClientControlResponse::SupervisorList {
                generation: 1,
                modules: Vec::new(),
                daemon: None,
                agent_commands: None,
            })),
        }],
    )
    .await;
    let unknown_output = ck_command()
        .args(["module", "logs", "missing", "--subc"])
        .arg(&unknown_daemon.connection_file_path)
        .env("XDG_DATA_HOME", &*data_home)
        .output()
        .unwrap();
    assert_exit(&unknown_output, 0);
    assert_eq!(
        text(&unknown_output.stdout),
        "no module named 'missing'. Run ck module list.\n"
    );
    assert!(unknown_output.stderr.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_list_json_uses_subc_override_and_shows_stub() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let module_id = "ck-list-stub";
    let module = spawn_stub(&server, &supervisor, module_id).await;
    let hidden_runtime = TempDir::new("ck-hidden-runtime");
    let hidden_home = TempDir::new("ck-hidden-home");
    let hidden_tmp = TempDir::new("ck-hidden-tmp");

    let output = ck_command()
        .args(["module", "list", "--json", "--subc"])
        .arg(&server.connection_file_path)
        .env("XDG_RUNTIME_DIR", hidden_runtime.path())
        .env("HOME", hidden_home.path())
        .env("TMPDIR", hidden_tmp.path())
        .env("TMP", hidden_tmp.path())
        .env("TEMP", hidden_tmp.path())
        .output()
        .unwrap();
    let json_stdout = text(&output.stdout);
    let value = assert_json_success(output);
    let modules = value["modules"].as_array().unwrap();
    assert!(
        modules
            .iter()
            .any(|module| module["module_id"] == module_id),
        "ck module list --json should include the supervised stub: {value}"
    );
    let entry = modules
        .iter()
        .find(|module| module["module_id"] == module_id)
        .unwrap();
    assert_eq!(entry["pending_reload"]["spec"]["status"], "match");
    if cfg!(windows) {
        assert_eq!(entry["launch_nonce_source"], "pipe");
    } else {
        assert!(entry.get("launch_nonce_source").is_none());
    }

    let text_output = module_list_with_image_verdict(&server, module_id).await;
    assert_exit(&text_output, 0);
    let text_stdout = text(&text_output.stdout);
    let expected_list = if cfg!(windows) {
        "module        status   health   reload   nonce source\nck-list-stub  running  unknown  nothing  pipe        \n"
    } else if cfg!(any(target_os = "linux", target_os = "macos")) {
        "module        status   health   reload \nck-list-stub  running  unknown  nothing\n"
    } else {
        "module        status   health   reload             \nck-list-stub  running  unknown  nothing (image n/a)\n"
    };
    assert_eq!(text_stdout, expected_list);
    assert!(
        !json_stdout.contains("next:"),
        "JSON output must not gain human footer: {json_stdout}"
    );

    module.stop().await.unwrap();
}

async fn module_list_with_image_verdict(server: &TestServer, module_id: &str) -> Output {
    module_list_with_image_verdict_using(module_id, || {
        ck_with_subc(&server.connection_file_path, ["module", "list"])
    })
    .await
}

async fn module_status_with_tree_using(mut read: impl FnMut() -> Output, json: bool) -> Output {
    let deadline = Instant::now() + SETUP_TIMEOUT;
    loop {
        let output = read();
        let stdout = text(&output.stdout);
        // Each status reply has its own bounded read. A prior ready reply
        // cannot make a later omitted measurement into a numeric zero.
        // The running-image check is bounded too: a fresh reply can still say
        // `not_yet_measured`, so the text form waits for a settled verdict in
        // the same reply whose bytes the caller pins.
        let ready = if json {
            serde_json::from_slice::<Value>(&output.stdout)
                .ok()
                .is_some_and(|value| {
                    value
                        .pointer("/module/tree/cpu_ms")
                        .and_then(Value::as_u64)
                        .is_some()
                })
        } else {
            stdout
                .lines()
                .filter_map(|line| line.strip_prefix("  cpu including child processes: "))
                .any(|reading| {
                    reading
                        .trim_start_matches('≥')
                        .chars()
                        .next()
                        .is_some_and(|first| first.is_ascii_digit())
                })
                && stdout.lines().any(|line| {
                    line.starts_with("  memory including child processes: ")
                        && line.contains("[source: ")
                })
                && !stdout
                    .lines()
                    .any(|line| line == "  running image: unknown (not_yet_measured)")
        };
        if !output.status.success() || ready {
            return output;
        }
        assert!(
            Instant::now() < deadline,
            "status tree stayed unavailable: {stdout}"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn module_status_byte_fixture_waits_for_the_tree_in_its_own_reply() {
    let status = ck_command().arg("--help").output().unwrap().status;
    for (json,pending,ready) in [
        (true,"{\"module\":{\"tree_unavailable\":\"tree_unavailable\"}}","{\"module\":{\"tree\":{\"cpu_ms\":0}}}"),
        (false,"  cpu including child processes: not measured\n  memory including child processes: not measured\n","  cpu including child processes: ≥0 ms\n  memory including child processes: 1 MiB [source: process_tree]\n"),
    ] {
        let mut calls=0;
        let output=module_status_with_tree_using(|| {calls+=1;Output {status,stdout:if calls==1 {pending.as_bytes().to_vec()} else {ready.as_bytes().to_vec()},stderr:Vec::new()}},json).await;
        assert_eq!(calls,2,"the bytes being pinned need a measured tree, not an earlier RPC's promise");
        assert_eq!(output.stdout,ready.as_bytes());
    }
}

#[tokio::test]
async fn module_status_byte_fixture_waits_for_the_running_image_verdict_in_its_own_reply() {
    let status = ck_command().arg("--help").output().unwrap().status;
    let tree = "  cpu including child processes: ≥0 ms\n  memory including child processes: 1 MiB [source: process_tree]\n";
    let pending = format!("{tree}  running image: unknown (not_yet_measured)\n");
    let ready = format!("{tree}  running image: matches file at spawned path\n");
    let mut calls = 0;
    let output = module_status_with_tree_using(
        || {
            calls += 1;
            Output {
                status,
                stdout: if calls == 1 {
                    pending.clone()
                } else {
                    ready.clone()
                }
                .into_bytes(),
                stderr: Vec::new(),
            }
        },
        false,
    )
    .await;
    assert_eq!(
        calls, 2,
        "a reply whose image check is still pending is not the one to pin"
    );
    assert_eq!(output.stdout, ready.as_bytes());
}

async fn module_list_with_image_verdict_using(
    module_id: &str,
    mut read: impl FnMut() -> Output,
) -> Output {
    let deadline = Instant::now() + SETUP_TIMEOUT;
    loop {
        let output = read();
        let stdout = text(&output.stdout);
        // A separate readiness RPC cannot guarantee that this fresh list gets
        // its image work admitted before the optional diagnostics deadline.
        // Wait only for a settled marker in the reply whose bytes are asserted.
        let pending = stdout
            .lines()
            .find_map(|line| {
                let mut columns = line.split_whitespace();
                (columns.next() == Some(module_id)).then(|| columns.nth(2) == Some("unknown"))
            })
            .unwrap_or(false);
        if !output.status.success() || !pending {
            return output;
        }
        assert!(
            Instant::now() < deadline,
            "module list image verdict stayed pending: {stdout}"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn module_list_byte_fixture_waits_for_the_verdict_in_the_rendered_reply() {
    let status = ck_command().arg("--help").output().unwrap().status;
    assert!(status.success());
    let ready = b"module  status   health    reload\ninsula  running  degraded  nothing\n";
    let mut calls = 0;
    let output = module_list_with_image_verdict_using("insula", || {
        calls += 1;
        Output {
            status,
            stdout: if calls == 1 {
                b"module  status   health    reload\ninsula  running  degraded  unknown\n".to_vec()
            } else {
                ready.to_vec()
            },
            stderr: Vec::new(),
        }
    })
    .await;
    assert_eq!(
        calls, 2,
        "an earlier ready RPC cannot settle a later pending reply"
    );
    assert_eq!(output.stdout, ready);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_list_renders_status_words_not_wire_booleans() {
    // A smoke check far above the 100 ms optional-work deadline, far below a
    // multi-second stall. image_probe_stalled_reader_has_a_bounded_reply proves
    // the bound; list_diagnostics_share_one_budget_and_skip_unready_readings
    // pins its exact duration with an injected clock.
    const STARTUP_LIST_ROUND_TRIP_LIMIT: Duration = Duration::from_secs(1);
    let server = TestServer::start().await;
    let supervisor = supervisor_with_fast_health(&server);
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        "insula",
        vec![
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
            ("FAKE_AFT_HEALTH_STATUS", "degraded"),
        ],
    )
    .await;
    let mut client = wait_for_client(&server.connection_file_path).await;
    let mut response = tokio::time::timeout(
        STARTUP_LIST_ROUND_TRIP_LIMIT,
        control_rpc_on_stream(&mut client, 29_000, ClientControlRequest::SupervisorList {}),
    )
    .await
    .expect("the first startup list must answer without waiting for a cold image hash");
    let image_deadline = Instant::now() + SETUP_TIMEOUT;
    let mut corr = 29_001;
    loop {
        let ClientControlResponse::SupervisorList { modules, .. } = response else {
            panic!("unexpected startup list response: {response:?}");
        };
        let entry = modules
            .iter()
            .find(|entry| entry.module_id == "insula")
            .expect("the startup list includes the module");
        let image = serde_json::to_value(&entry.pending_reload).unwrap();
        let ready = image.pointer("/image/status").and_then(Value::as_str) == Some("match")
            || image.pointer("/image/reason").and_then(Value::as_str)
                == Some("unsupported_platform");
        if ready {
            break;
        }
        assert!(
            Instant::now() < image_deadline,
            "startup image stayed unknown: {image}"
        );
        sleep(Duration::from_millis(20)).await;
        response =
            control_rpc_on_stream(&mut client, corr, ClientControlRequest::SupervisorList {}).await;
        corr += 1;
    }
    wait_for_health_status(
        &server.connection_file_path,
        "insula",
        SupervisorHealthStatus::Degraded,
    )
    .await;

    let output = module_list_with_image_verdict(&server, "insula").await;
    assert_exit(&output, 0);
    let expected_list = if cfg!(windows) {
        "module  status   health    reload   nonce source\ninsula  running  degraded  nothing  pipe        \n"
    } else if cfg!(any(target_os = "linux", target_os = "macos")) {
        "module  status   health    reload \ninsula  running  degraded  nothing\n"
    } else {
        "module  status   health    reload             \ninsula  running  degraded  nothing (image n/a)\n"
    };
    assert_eq!(text(&output.stdout), expected_list);
    assert!(!text(&output.stdout).contains("true"));
    assert!(!text(&output.stdout).contains("false"));

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_list_keeps_configured_path_mismatch_pending_on_every_platform() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let module_id = "path-mismatch";
    let module = spawn_stub(&server, &supervisor, module_id).await;
    let replacement_home = TempDir::new("ck-list-replacement");
    let replacement = replacement_home.path().join(
        Path::new(env!("CARGO_BIN_EXE_fake-aft-stub"))
            .file_name()
            .unwrap(),
    );
    fs::copy(env!("CARGO_BIN_EXE_fake-aft-stub"), &replacement).unwrap();
    let mut configured = stub_spec(module_id);
    configured.program = replacement.clone();
    module.update_spec_for_test(configured).await.unwrap();

    let json = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["module", "list", "--json"],
    ));
    let entry = &json["modules"][0];
    assert_eq!(entry["module_id"], module_id);
    assert_eq!(entry["pending_reload"]["path"]["status"], "mismatch");
    assert_eq!(
        entry["pending_reload"]["path"]["configured"],
        json!(replacement)
    );
    if cfg!(windows) {
        // Configuration points elsewhere, but the retained child still runs
        // the unchanged file at its original spawn path. Image agreement must
        // not erase the independent configured-path mismatch above.
        assert_eq!(entry["pending_reload"]["image"]["status"], "match");
        assert_eq!(entry["launch_nonce_source"], "pipe");
    } else if !cfg!(any(target_os = "linux", target_os = "macos")) {
        assert_eq!(entry["pending_reload"]["image"]["status"], "unavailable");
        assert_eq!(
            entry["pending_reload"]["image"]["reason"],
            "unsupported_platform"
        );
    }

    let output = ck_with_subc(&server.connection_file_path, ["module", "list"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    let expected_suffix = if cfg!(windows) {
        "pending (path+spec)  pipe"
    } else {
        "pending (path+spec)"
    };
    assert!(
        stdout.lines().any(|line| {
            line.starts_with(module_id) && line.trim_end().ends_with(expected_suffix)
        }),
        "{stdout}"
    );

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_inputs_change_pending_spec_until_restart() {
    for dimension in ["env", "args", "protocol"] {
        let server = TestServer::start().await;
        let supervisor = supervisor(&server);
        let module_id = "spec-change";
        let mut spec = stub_spec(module_id);
        if dimension != "env" {
            spec.env.push(("FAKE_AFT_NEVER_CONNECT".into(), "1".into()));
        }
        if dimension == "args" {
            spec.protocol = ModuleProtocol::None;
        }
        let module = supervisor.spawn(spec.clone()).unwrap();
        let before = assert_json_success(ck_with_subc(
            &server.connection_file_path,
            ["module", "list", "--json"],
        ));
        assert_eq!(
            before["modules"][0]["pending_reload"]["spec"]["status"], "match",
            "{dimension}"
        );
        match dimension {
            "env" => spec
                .env
                .push(("FAKE_AFT_TOOLCALL_RESULT".into(), "updated".into())),
            "args" => spec.args.push("--different-launch-input".into()),
            "protocol" => spec.protocol = ModuleProtocol::None,
            _ => unreachable!(),
        }
        module.update_spec_for_test(spec).await.unwrap();
        let pending = assert_json_success(ck_with_subc(
            &server.connection_file_path,
            ["module", "list", "--json"],
        ));
        assert_eq!(
            pending["modules"][0]["pending_reload"]["spec"]["status"], "mismatch",
            "{dimension}"
        );
        let before_generation = module.status().unwrap().spawn_generation;
        module.restart(None).await.unwrap();
        wait_for_supervisor_entry(&server.connection_file_path, module_id, |entry| {
            entry.state == "running"
                && entry
                    .spawn_generation
                    .is_some_and(|generation| generation > before_generation)
        })
        .await;
        let after = assert_json_success(ck_with_subc(
            &server.connection_file_path,
            ["module", "list", "--json"],
        ));
        assert_eq!(
            after["modules"][0]["pending_reload"]["spec"]["status"], "match",
            "{dimension}"
        );
        module.stop().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn distinct_connection_files_and_fresh_nonces_do_not_pending_reload() {
    let first = TestServer::start().await;
    let second = TestServer::start().await;
    assert_ne!(first.connection_file_path, second.connection_file_path);
    let first_supervisor = supervisor(&first);
    let second_supervisor = supervisor(&second);
    let first_module = spawn_stub(&first, &first_supervisor, "same-spec").await;
    let second_module = spawn_stub(&second, &second_supervisor, "same-spec").await;
    for server in [&first, &second] {
        let list = assert_json_success(ck_with_subc(
            &server.connection_file_path,
            ["module", "list", "--json"],
        ));
        assert_eq!(
            list["modules"][0]["pending_reload"]["spec"]["status"],
            "match"
        );
    }
    let before_generation = first_module.status().unwrap().spawn_generation;
    first_module.restart(None).await.unwrap();
    wait_for_supervisor_entry(&first.connection_file_path, "same-spec", |entry| {
        entry.state == "running"
            && entry
                .spawn_generation
                .is_some_and(|generation| generation > before_generation)
    })
    .await;
    let list = assert_json_success(ck_with_subc(
        &first.connection_file_path,
        ["module", "list", "--json"],
    ));
    assert_eq!(
        list["modules"][0]["pending_reload"]["spec"]["status"],
        "match"
    );
    first_module.stop().await.unwrap();
    second_module.stop().await.unwrap();
}

/// What an operator is told about a module that speaks no subc wire.
///
/// `live` stays a boolean on the wire, but for this module it answers a weaker
/// question than it does for every other row on the screen: the daemon can say
/// the process it launched is alive and nothing more, because there is no
/// registration to check. Rendering that as the same `running` an ordinary
/// module gets would quietly upgrade the claim, so the gap is named instead --
/// beside the declaration that explains it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_status_names_the_protocol_and_refuses_to_render_live_as_a_boolean() {
    let server = TestServer::start().await;
    let supervisor = supervisor_with_fast_health(&server);
    let module_id = "nats";
    let mut spec = stub_spec_with_env(module_id, vec![("FAKE_AFT_NEVER_CONNECT", "1")]);
    spec.protocol = ModuleProtocol::None;
    let module = supervisor.spawn(spec).unwrap();
    wait_for_supervisor_entry(&server.connection_file_path, module_id, |entry| {
        entry.state == "running" && entry.protocol == ModuleProtocol::None && entry.live
    })
    .await;

    let output = ck_with_subc(
        &server.connection_file_path,
        ["module", "status", module_id, "--verbose"],
    );
    assert_exit(&output, 0);
    let rendered = text(&output.stdout);
    assert!(
        rendered.contains("\n  protocol: none\n"),
        "the declaration must appear on its own line: {rendered}"
    );
    assert!(
        rendered.contains("n/a (no protocol)"),
        "live must not render as a liveness word for a module with no wire: {rendered}"
    );
    assert!(
        !rendered.contains("supervision: enabled \u{b7} running"),
        "live rendered as if the daemon had checked a registration it never had: {rendered}"
    );

    let listed = ck_with_subc(
        &server.connection_file_path,
        ["module", "list", "--verbose"],
    );
    assert_exit(&listed, 0);
    let listed = text(&listed.stdout);
    assert!(
        listed.contains("n/a (no protocol)"),
        "the list's live column must carry the same caveat as status: {listed}"
    );

    // `ck --json` is the machine surface and stays the wire verbatim: the
    // renderer's caveat is a rendering, never a rewrite of the field.
    let status_json = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["module", "status", module_id, "--json"],
    ));
    assert_eq!(status_json["module"]["protocol"], "none");
    assert_eq!(status_json["module"]["live"], true);
    assert_eq!(
        status_json["module"]["launch_nonce_env"],
        !cfg!(any(unix, windows))
    );

    module.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_status_reports_launch_nonce_env_false() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let module_id = "nonce-policy-status";
    let mut spec = stub_spec(module_id);
    for name in ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"] {
        spec.env.push((
            name.to_string(),
            server.temp_dir.join(name).display().to_string(),
        ));
    }
    let module = supervisor.spawn(spec).unwrap();
    wait_for_supervisor_entry(&server.connection_file_path, module_id, |entry| entry.live).await;
    let output = ck_with_subc(
        &server.connection_file_path,
        ["module", "status", module_id],
    );
    assert_exit(&output, 0);
    assert!(text(&output.stdout).contains("\n  launch_nonce_env: false\n"));
    let status = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["module", "status", module_id, "--json"],
    ));
    assert_eq!(status["module"]["launch_nonce_env"], false);
    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_status_reports_stopped_tree_as_not_running_byte_for_byte() {
    let server = TestServer::start().await;
    let supervisor = supervisor_with_fast_health(&server);
    // A disabled module has no process to measure, which is distinct from a
    // live module waiting for its first resource observation.
    let _module = supervisor
        .supervise_configured(stub_spec("first-tree"), false)
        .unwrap();

    let output = ck_with_subc(
        &server.connection_file_path,
        ["module", "status", "first-tree"],
    );
    assert_exit(&output, 0);
    let rendered = text(&output.stdout);
    let line = rendered
        .split_inclusive('\n')
        .find(|line| line.starts_with("  memory including child processes: "))
        .expect("the first status includes the tree measurement line");
    assert_eq!(line, "  memory including child processes: not running\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_status_renders_key_value_block_byte_for_byte() {
    let server = TestServer::start().await;
    let supervisor = supervisor_with_fast_health(&server);
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        "aft",
        vec![
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
            ("FAKE_AFT_HEALTH_STATUS", "degraded"),
        ],
    )
    .await;
    wait_for_health_status(
        &server.connection_file_path,
        "aft",
        SupervisorHealthStatus::Degraded,
    )
    .await;

    let mut client = wait_for_client(&server.connection_file_path).await;
    let ready_deadline = Instant::now() + SETUP_TIMEOUT;
    let mut corr = 29_100;
    loop {
        let response =
            control_rpc_on_stream(&mut client, corr, ClientControlRequest::SupervisorList {}).await;
        let ClientControlResponse::SupervisorList { modules, .. } = response else {
            panic!("unexpected status setup response: {response:?}");
        };
        let entry = modules
            .iter()
            .find(|entry| entry.module_id == "aft")
            .unwrap();
        let image = serde_json::to_value(&entry.pending_reload).unwrap();
        let image_ready = image.pointer("/image/status").and_then(Value::as_str) == Some("match")
            || image.pointer("/image/reason").and_then(Value::as_str)
                == Some("unsupported_platform");
        let resources = serde_json::to_value(&entry.resources).unwrap();
        if entry.tree.is_some() && resources["status"] == "measured" && image_ready {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "the status fixture never obtained complete diagnostics: {entry:?}"
        );
        sleep(Duration::from_millis(20)).await;
        corr += 1;
    }

    let status_json = assert_json_success(
        module_status_with_tree_using(
            || {
                ck_with_subc(
                    &server.connection_file_path,
                    ["module", "status", "aft", "--json"],
                )
            },
            true,
        )
        .await,
    );
    assert_eq!(status_json["module"]["module_id"], "aft");
    assert_eq!(
        status_json["module"]["pending_reload"]["spec"]["status"],
        "match"
    );
    assert_eq!(status_json["health"]["status"], "degraded");
    if cfg!(windows) {
        assert_eq!(status_json["module"]["launch_nonce_source"], "pipe");
    }

    let provenance = control_rpc_value_on_stream_within(
        &mut wait_for_client(&server.connection_file_path).await,
        92,
        ClientControlRequest::SupervisorProvenance {
            module_id: Some("aft".to_string()),
        },
        Duration::from_secs(120),
    )
    .await;
    let observed = &provenance["modules"][0]["daemon_observed"];
    let pid = observed["pid"].as_u64().unwrap();
    let started = age_from_ms(observed["spawned_at_ms"].as_u64().unwrap());
    // `ck` shortens paths under its own home folder to `~`. Every test `ck` runs
    // with a throwaway HOME (see isolate_ck_command), so the build folder is never
    // under it and the path is printed in full.
    let binary = observed["spawned_from"].as_str().unwrap().to_string();
    let image = match observed["running_image"]["status"].as_str() {
        Some("match") => "running image matches".to_string(),
        Some("mismatch") => "running image differs: running vs disk".to_string(),
        Some("unavailable") => format!(
            "running image differs: {}",
            observed["running_image"]["reason"]
                .as_str()
                .unwrap_or("none")
        ),
        status => format!("running image status {}", status.unwrap_or("unknown")),
    };

    let output = module_status_with_tree_using(
        || ck_with_subc(&server.connection_file_path, ["module", "status", "aft"]),
        false,
    )
    .await;
    assert_exit(&output, 0);
    // The age is computed twice from two clocks a few hundred milliseconds
    // apart, so on a slow runner `5s ago` becomes `6s ago` across the second
    // boundary; the rendered age is checked for form, everything else for
    // bytes.
    let rendered = text(&output.stdout);
    let (before, after) = rendered
        .split_once(" · started ")
        .expect("status line carries a start age");
    let (rendered_age, rest) = after
        .split_once(" · restarts ")
        .expect("start age is followed by the restart budget");
    assert!(
        looks_like_age(rendered_age) && looks_like_age(&started),
        "start age renders as an age: {rendered_age:?} vs {started:?}"
    );
    assert_eq!(before, format!("aft — running, degraded\n  pid {pid}"));
    let image_verdict = if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        "matches file at spawned path"
    } else {
        "not checked on this platform (unsupported_platform)"
    };
    // The resources line carries live memory and CPU figures that change from
    // read to read, so it too is checked for form and cut out before the
    // byte comparison of everything around it.
    let (policy, rest) = rest
        .split_once("\n  resources: ")
        .expect("status carries a resources line after the policy line");
    let (resources, rest) = rest
        .split_once('\n')
        .expect("resources line is followed by more status");
    if cfg!(windows) {
        let (memory, cpu) = resources
            .split_once(" windows working set · cpu ")
            .expect("a Windows resources line names the working-set measurement");
        assert!(memory.starts_with("memory "), "{resources:?}");
        assert!(
            cpu.contains(" (user ") && cpu.contains(", kernel ") && cpu.ends_with(')'),
            "{resources:?}"
        );
    } else if cfg!(any(target_os = "linux", target_os = "macos")) {
        assert!(
            resources.starts_with("memory ") && resources.contains(" · cpu "),
            "a running module renders its memory and cpu: {resources:?}"
        );
    } else {
        assert_eq!(resources, "unavailable (unsupported platform)");
    }
    let (tree_cpu, rest) = rest
        .strip_prefix("  cpu including child processes: ")
        .expect("status labels cumulative tree CPU separately from own-process CPU")
        .split_once('\n')
        .expect("tree CPU is followed by the memory reading");
    assert_eq!(
        tree_cpu.starts_with('≥'),
        status_json["module"]["tree"]["bound"] == "lower"
    );
    assert!(!tree_cpu.trim_start_matches('≥').is_empty());
    let (subtree, rest) = rest
        .strip_prefix("  memory including child processes: ")
        .expect("status labels memory including child processes separately")
        .split_once('\n')
        .expect("subtree reading is followed by more status");
    let source = if cfg!(windows) { "job" } else { "process_tree" };
    assert!(
        subtree.ends_with(&format!("[source: {source}]")),
        "{subtree:?}"
    );
    assert!(subtree.contains(" processes"), "{subtree:?}");
    assert!(
        !subtree.contains("swap"),
        "tree readings report memory without process-only swap: {subtree:?}"
    );
    assert_eq!(status_json["module"]["tree"]["source"], source);
    let rest = format!("{policy}\n{}", status_without_provenance_wait(rest));
    // The budget renders with the window it is counted over (`in 10m`), because
    // the count alone reads as a lifetime total and stopped being one.
    assert_eq!(
        rest,
        format!(
            "0 of 1 in 10m · drain 25 ms · restart backoff 10 ms to 30s\n  launch_nonce_env: {nonce_env}{nonce_source}\n  last exit: none\n  drain gauges: 0 drains with undeclared gauge\n  binary: {binary} ({image})\n  configured program: matches running process\n  running image: {image_verdict}\n  launch spec: matches running process\n",
            nonce_env = !cfg!(any(unix, windows)),
            nonce_source = if cfg!(windows) { "\n  launch nonce source (service): pipe" } else { "" },
        )
    );

    module.stop().await.unwrap();
}

fn status_without_provenance_wait(rest: &str) -> &str {
    // Earlier requests can increment the live counter before status takes its
    // snapshot. Check the diagnostic separately from the fixed status bytes.
    let Some((status, diagnostic)) = rest.split_once("  reader waits and refusals:\n") else {
        return rest;
    };
    let count = diagnostic
        .strip_prefix("    direct: supervisor.provenance waited over 5 s ")
        .and_then(|line| line.strip_suffix(" times\n"))
        .and_then(|count| count.parse::<u64>().ok());
    assert!(count.is_some_and(|count| count > 0), "{diagnostic:?}");
    status
}

#[test]
fn module_status_byte_fixture_checks_the_provenance_wait_separately() {
    let fixed = "  launch spec: matches running process\n";
    let slow = format!(
        "{fixed}  reader waits and refusals:\n    direct: supervisor.provenance waited over 5 s 1 times\n"
    );
    assert_eq!(status_without_provenance_wait(&slow), fixed);
    assert_eq!(status_without_provenance_wait(fixed), fixed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_terminals_renders_empty_history_byte_for_byte() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let module = spawn_stub(&server, &supervisor, "aft").await;
    let json = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["module", "terminals", "aft", "--json"],
    ));
    let started = age_from_ms(json["daemon_started_at_ms"].as_u64().unwrap());

    let output = ck_with_subc(&server.connection_file_path, ["module", "terminals", "aft"]);
    assert_exit(&output, 0);
    // Same two-clock age as the status test: form-checked, not byte-matched.
    let rendered = text(&output.stdout);
    let age = rendered
        .strip_prefix("no retained exits (current service started ")
        .and_then(|rest| rest.strip_suffix(")\n"))
        .expect("one sentence naming the daemon start age");
    assert!(
        looks_like_age(age) && looks_like_age(&started),
        "start age renders as an age: {age:?} vs {started:?}"
    );

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_terminals_renders_one_record_byte_for_byte() {
    let server = TestServer::start().await;
    let supervisor = supervisor_with_restart_limit(&server, 0);
    let module = supervisor
        .spawn(stub_spec_with_env("aft", vec![("FAKE_AFT_EXIT_CODE", "7")]))
        .unwrap();
    wait_for_supervisor_entry(&server.connection_file_path, "aft", |entry| {
        entry.state == "failed" && !entry.live
    })
    .await;
    let json = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["module", "terminals", "aft", "--json"],
    ));
    let entry = &json["entries"][0];
    assert_eq!(json["entries"].as_array().unwrap().len(), 1);
    let at_ms = entry["at_ms"].as_u64().unwrap();
    let fixed_now_ms = at_ms - 7 * 24 * 60 * 60 * 1_000;
    let disposition = entry["disposition"]
        .as_str()
        .unwrap()
        .replace(['_', '-'], " ");

    let output = ck_with_subc_at_now(
        &server.connection_file_path,
        ["module", "terminals", "aft"],
        fixed_now_ms,
    );
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        single_row_table(
            ["when", "exit", "disposition", "daemon"],
            ["in 7d", "exit 7", &disposition, "-"]
        )
    );

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_restart_stop_start_json_drive_supervisor() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let module_id = "ck-control-stub";
    let module = spawn_stub(&server, &supervisor, module_id).await;

    let restart = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["module", "restart", module_id, "--json"],
    ));
    assert_eq!(restart["module_id"], module_id);
    assert_eq!(restart["applied"], true);
    wait_for_supervisor_entry(&server.connection_file_path, module_id, |entry| {
        entry.state == "running" && entry.enabled && entry.live
    })
    .await;

    let stop = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["module", "stop", module_id, "--json"],
    ));
    assert_eq!(stop["module_id"], module_id);
    assert_eq!(stop["applied"], true);
    wait_for_supervisor_entry(&server.connection_file_path, module_id, |entry| {
        entry.state == "disabled" && !entry.enabled && !entry.live
    })
    .await;

    let start = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["module", "start", module_id, "--json"],
    ));
    assert_eq!(start["module_id"], module_id);
    assert_eq!(start["applied"], true);
    wait_for_supervisor_entry(&server.connection_file_path, module_id, |entry| {
        entry.state == "running" && entry.enabled && entry.live
    })
    .await;

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_stop_waits_past_ten_seconds_within_running_drain_budget() {
    let server = TestServer::start().await;
    let module_id = "ck-long-real-drain";
    let drain_timeout = Duration::from_millis(14_000);
    let supervisor = Supervisor::new(
        Arc::clone(&server.registry),
        RestartPolicy::new(3, Duration::from_millis(137))
            .with_max_backoff(Duration::from_millis(7_321)),
    )
    .with_privacy_trampoline(common::ckdev_subc())
    .with_process_liveness(Arc::clone(&server.process_liveness))
    .with_forwarding(Arc::clone(&server.forwarding))
    .with_handle(server.supervisor_handle.clone())
    .with_drain_timeout(drain_timeout)
    .with_connection_file_path(server.connection_file_path.clone());
    let events_path = server.temp_dir.join("ck-long-real-drain-events.jsonl");
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        module_id,
        vec![
            ("FAKE_AFT_DELAY_FROM_BODY", "1"),
            ("FAKE_AFT_EVENTS_PATH", events_path.to_str().unwrap()),
        ],
    )
    .await;
    let entry = wait_for_supervisor_entry(&server.connection_file_path, module_id, |_| true).await;
    assert_eq!(entry.drain_timeout_ms, Some(14_000));

    let mut route_client = wait_for_client(&server.connection_file_path).await;
    let route = open_tool_route(&mut route_client, module_id, 45_000).await;
    let request_corr = 45_001;
    let request = serde_json::to_vec(&json!({
        "uncancellable": true,
        "delay_ms": 12_500
    }))
    .unwrap();
    write_frame(
        &mut route_client,
        &data_request(route, request_corr, &request),
    )
    .await
    .unwrap();
    route_client.flush().await.unwrap();
    wait_for_stub_request(&events_path, route.channel, request_corr).await;

    let started = Instant::now();
    let stop = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["module", "stop", module_id, "--json"],
    ));
    assert!(
        started.elapsed() > Duration::from_secs(10),
        "the real drain must cross the former flat 10s deadline"
    );
    assert_eq!(stop["module_id"], module_id);
    assert_eq!(stop["applied"], true);
    let status = module.status().unwrap();
    assert!(!status.enabled && !status.live);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_start_stop_print_exact_drift_lines_and_preserve_matching_bytes() {
    for enabled in [true, false] {
        for configured_enabled in [None, Some(false), Some(true)] {
            for listed in [true, false] {
                for json_output in [false, true] {
                    let module_id = "drift";
                    let verb = if enabled { "start" } else { "stop" };
                    let state = if enabled { "running" } else { "disabled" };
                    let entry = SupervisorEntry::new(
                        module_id,
                        state,
                        enabled,
                        enabled,
                        SupervisorHealthStatus::Unknown,
                    )
                    .with_configured_enabled(configured_enabled);
                    let before = ClientControlResponse::SupervisorList {
                        generation: 1,
                        modules: vec![entry
                            .clone()
                            .with_configured_enabled(configured_enabled.map(|value| !value))],
                        daemon: None,
                        agent_commands: None,
                    };
                    let unrelated = SupervisorEntry::new(
                        "another-module",
                        state,
                        enabled,
                        enabled,
                        SupervisorHealthStatus::Unknown,
                    )
                    .with_configured_enabled(Some(!enabled));
                    let mut modules = vec![unrelated];
                    if listed {
                        modules.push(entry);
                    }
                    let after = ClientControlResponse::SupervisorList {
                        generation: 1,
                        modules,
                        daemon: None,
                        agent_commands: None,
                    };
                    let daemon = ScriptedDaemon::start(
                        "ck-enabled-drift",
                        vec![
                            ScriptedControlStep {
                                expected: ClientControlRequest::SupervisorList {},
                                action: ScriptedControlAction::Reply(Box::new(before)),
                            },
                            ScriptedControlStep {
                                expected: ClientControlRequest::SupervisorSetEnabled {
                                    module_id: module_id.into(),
                                    enabled,
                                },
                                action: ScriptedControlAction::Reply(Box::new(
                                    ClientControlResponse::SupervisorAck {
                                        module_id: module_id.into(),
                                        applied: true,
                                    },
                                )),
                            },
                            ScriptedControlStep {
                                expected: ClientControlRequest::SupervisorList {},
                                action: ScriptedControlAction::Reply(Box::new(after)),
                            },
                        ],
                    )
                    .await;
                    let output = if json_output {
                        ck_with_subc(
                            &daemon.connection_file_path,
                            ["module", verb, module_id, "--json"],
                        )
                    } else {
                        ck_with_subc(&daemon.connection_file_path, ["module", verb, module_id])
                    };
                    assert_exit(&output, 0);
                    if json_output {
                        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
                        assert!(body.get("configured_enabled").is_none());
                        assert_eq!(
                            body["module"].get("configured_enabled"),
                            configured_enabled
                                .filter(|_| listed)
                                .map(Value::Bool)
                                .as_ref()
                        );
                        continue;
                    }
                    let notice = match (enabled, configured_enabled.filter(|_| listed)) {
                    (true, Some(false)) => "started; subc.jsonc has \"enabled\": false, so the next rescan or service restart stops it. Set \"enabled\": true to keep it running.\n",
                    (false, Some(true)) => "stopped; subc.jsonc has \"enabled\": true, so the next rescan or service restart starts it again. Set \"enabled\": false to keep it stopped.\n",
                    _ => "",
                };
                    assert_eq!(
                        text(&output.stdout),
                        format!(
                            "module  applied  {}\ndrift   true     {state}\nservice: {}\n{notice}",
                            if !listed {
                                "state"
                            } else if enabled {
                                "state  "
                            } else {
                                "state   "
                            },
                            daemon.connection_file_path.display(),
                            state = if listed { state } else { "-    " }
                        )
                    );
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutating_timeout_exits_outcome_unknown_and_names_status_verification() {
    let module_id = "scripted-stop-timeout";
    let daemon = ScriptedDaemon::start(
        "ck-mutating-timeout",
        vec![
            ScriptedControlStep {
                expected: ClientControlRequest::SupervisorList {},
                action: ScriptedControlAction::Reply(Box::new(
                    ClientControlResponse::SupervisorList {
                        generation: 1,
                        modules: vec![scripted_supervisor_entry(module_id, Some(0))],
                        daemon: None,
                        agent_commands: None,
                    },
                )),
            },
            ScriptedControlStep {
                expected: ClientControlRequest::SupervisorSetEnabled {
                    module_id: module_id.to_string(),
                    enabled: false,
                },
                action: ScriptedControlAction::NeverReply,
            },
        ],
    )
    .await;

    let output = ck_command()
        .env("CK_TEST_OPERATOR_RESPONSE_BUDGET_MS", "1000")
        .args(["module", "stop", module_id, "--subc"])
        .arg(&daemon.connection_file_path)
        .output()
        .unwrap();
    assert_exit(&output, 4);
    assert!(output.stdout.is_empty());
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains(&format!("outcome unknown: `ck module stop {module_id}`")),
        "stderr:\n{stderr}"
    );
    assert!(stderr.contains("timed out after 3s"), "stderr:\n{stderr}");
    assert!(
        stderr.contains(&format!("verify with: ck module status {module_id}")),
        "stderr:\n{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_timeout_remains_failure_not_outcome_unknown() {
    let daemon = ScriptedDaemon::start(
        "ck-read-only-timeout",
        vec![ScriptedControlStep {
            expected: ClientControlRequest::SupervisorList {},
            action: ScriptedControlAction::NeverReply,
        }],
    )
    .await;

    let output = ck_with_subc(&daemon.connection_file_path, ["module", "list"]);
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    let stderr = text(&output.stderr);
    assert_eq!(stderr, "timed out after 10s waiting for a frame\n");
    assert!(!stderr.contains("outcome unknown"));
}

#[test]
fn module_help_documents_failed_and_outcome_unknown_exit_codes() {
    let output = ck_command().args(["module"]).output().unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(stdout.contains("1  operation refused or failed"));
    assert!(stdout.contains("4  mutating operation timed out; outcome unknown"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_list_empty_result_has_a_next_step_and_json_has_no_footer() {
    let server = TestServer::start().await;

    let output = ck_with_subc(&server.connection_file_path, ["module", "list"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("no supervised modules"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("next:"), "stdout:\n{stdout}");
    assert!(stdout.contains("ck module rescan"), "stdout:\n{stdout}");

    let json_output = ck_with_subc(&server.connection_file_path, ["module", "list", "--json"]);
    let json_stdout = text(&json_output.stdout);
    let _ = assert_json_success(json_output);
    assert!(
        !json_stdout.contains("next:"),
        "JSON output must not gain human footer"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routes_empty_result_is_one_line_and_json_has_no_footer() {
    let server = TestServer::start().await;

    let output = ck_with_subc(&server.connection_file_path, ["routes"]);
    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), "no live routes\n");

    let json_output = ck_with_subc(&server.connection_file_path, ["routes", "--json"]);
    let json_stdout = text(&json_output.stdout);
    let _ = assert_json_success(json_output);
    assert!(
        !json_stdout.contains("next:"),
        "JSON output must not gain human footer"
    );
}

#[test]
fn provenance_requires_exactly_one_module_id_without_connecting() {
    for args in [
        vec!["provenance"],
        vec!["provenance", "--help"],
        vec!["provenance", "aft", "extra"],
    ] {
        let output = ck_command().args(args).output().unwrap();
        assert_exit(&output, 0);
        let stdout = text(&output.stdout);
        assert!(stdout.contains("ck provenance"), "stdout:\n{stdout}");
        assert!(stdout.contains("usage:"), "stdout:\n{stdout}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provenance_json_preserves_the_complete_daemon_response_without_a_footer() {
    let server =
        TestServer::start_named_with_image("ck-cli-provenance", TestDaemonImage::CurrentExecutable)
            .await;
    let supervisor = supervisor(&server);
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        "aft",
        vec![
            ("FAKE_AFT_BUILD_COMMIT", "declared-commit"),
            ("FAKE_AFT_BUILD_LOCK_DIGEST", "declared-lock"),
            ("FAKE_AFT_WIRE_CRATE_VERSION", "declared-wire"),
            ("FAKE_AFT_STORE_SCHEMA_VERSION", "declared-schema"),
        ],
    )
    .await;

    // This test compares the complete provenance response, including the
    // daemon's own observed image. Allow the first, cold observation to finish
    // before invoking the CLI with its ordinary frame timeout.
    let expected = control_rpc_value_on_stream_within(
        &mut wait_for_client(&server.connection_file_path).await,
        91,
        ClientControlRequest::SupervisorProvenance {
            module_id: Some("aft".to_string()),
        },
        Duration::from_secs(120),
    )
    .await;
    let output = ck_with_subc(
        &server.connection_file_path,
        ["--json", "provenance", "aft"],
    );
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(actual, expected);
    assert!(stdout.contains("\"module_declared\""), "stdout:\n{stdout}");
    assert!(stdout.contains("\"daemon_observed\""), "stdout:\n{stdout}");
    assert!(!stdout.contains("next:"), "stdout:\n{stdout}");

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provenance_human_output_keeps_declared_values_under_the_declared_label() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        "aft",
        vec![
            ("FAKE_AFT_BUILD_COMMIT", "declared-dirty-dirty"),
            ("FAKE_AFT_BUILD_LOCK_DIGEST", "declared-lock"),
            ("FAKE_AFT_WIRE_CRATE_VERSION", "declared-wire"),
            ("FAKE_AFT_STORE_SCHEMA_VERSION", "declared-schema"),
        ],
    )
    .await;

    let output = ck_with_subc(&server.connection_file_path, ["provenance", "aft"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    let declared_at = stdout
        .find("Module declared")
        .unwrap_or_else(|| panic!("stdout:\n{stdout}"));
    let observed_at = stdout
        .rfind("CortexKit service observed")
        .unwrap_or_else(|| panic!("stdout:\n{stdout}"));
    assert!(declared_at < observed_at, "stdout:\n{stdout}");
    let module_declared = &stdout[declared_at..observed_at];
    let module_observed = &stdout[observed_at..];
    let expected_observed_start = if cfg!(windows) {
        "CortexKit service observed\n  launch nonce source: pipe\n  pid:"
    } else {
        "CortexKit service observed\n  pid:"
    };
    assert!(
        module_observed.starts_with(expected_observed_start),
        "module-level observed section boundary was not verified:\n{module_observed}"
    );
    for declared in [
        "declared-dirty-dirty",
        "declared-lock",
        "declared-wire",
        "declared-schema",
    ] {
        let value_at = module_declared
            .find(declared)
            .unwrap_or_else(|| panic!("missing {declared:?} in:\n{stdout}"));
        assert!(
            value_at < module_declared.len(),
            "declared value {declared:?} escaped its source section:\n{stdout}"
        );
        assert!(
            !module_observed.contains(declared),
            "declared value {declared:?} leaked into module-level observed section:\n{module_observed}"
        );
    }
    // The launch nonce source is shown under the declared section with the same
    // value the JSON form carries, so an owner can read it without `--json`.
    let json_output = ck_with_subc(
        &server.connection_file_path,
        ["--json", "provenance", "aft"],
    );
    assert_exit(&json_output, 0);
    let json: Value = serde_json::from_slice(&json_output.stdout).unwrap();
    let source = json["modules"][0]["module_declared"]["build"]["launch_nonce_source"]
        .as_str()
        .unwrap_or_else(|| panic!("the stub declares a nonce source: {json}"));
    let expected_source = if cfg!(windows) {
        "pipe"
    } else if cfg!(unix) {
        "fd"
    } else {
        "env"
    };
    assert_eq!(source, expected_source);
    assert!(
        module_declared.contains(&format!("launch nonce source: {source}")),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("CortexKit service build"),
        "stdout:\n{stdout}"
    );
    assert_eq!(
        stdout.matches("CortexKit service build").count(),
        1,
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("Module: aft"), "stdout:\n{stdout}");
    assert!(stdout.contains("pid:"), "stdout:\n{stdout}");
    assert!(stdout.contains("started "), "stdout:\n{stdout}");
    assert!(stdout.contains("spawned from:"), "stdout:\n{stdout}");
    assert!(stdout.contains("running image "), "stdout:\n{stdout}");
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    assert!(
        module_observed.contains("running image matches the file it was spawned from"),
        "stdout:\n{stdout}"
    );
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    assert!(
        stdout.contains("running image could not be compared"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("commit match only"), "stdout:\n{stdout}");

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provenance_hostile_declared_values_are_refused_before_rendering() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let _module = supervisor
        .spawn(stub_spec_with_env(
            "aft",
            vec![
                ("FAKE_AFT_BUILD_COMMIT", "\u{1b}]52;c;AAAA\u{07}"),
                ("FAKE_AFT_BUILD_LOCK_DIGEST", "\u{1b}[2J"),
            ],
        ))
        .unwrap();
    wait_for_supervisor_entry(&server.connection_file_path, "aft", |entry| {
        entry.state == "failed" && !entry.live
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provenance_renders_unverifiable_and_lock_only_declarations() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let unverifiable = spawn_stub(&server, &supervisor, "unverifiable").await;
    let lock_only = spawn_stub_with_env(
        &server,
        &supervisor,
        "lock-only",
        vec![("FAKE_AFT_BUILD_LOCK_DIGEST", "declared-lock-only")],
    )
    .await;

    let absent = ck_with_subc(&server.connection_file_path, ["provenance", "unverifiable"]);
    assert_exit(&absent, 0);
    assert!(
        text(&absent.stdout).contains("unverifiable"),
        "stdout:\n{}",
        text(&absent.stdout)
    );

    let lock_only_output = ck_with_subc(&server.connection_file_path, ["provenance", "lock-only"]);
    assert_exit(&lock_only_output, 0);
    assert!(
        text(&lock_only_output.stdout).contains("change-detectable; commit identity unavailable"),
        "stdout:\n{}",
        text(&lock_only_output.stdout)
    );

    unverifiable.stop().await.unwrap();
    lock_only.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provenance_unknown_module_preserves_the_daemon_error_and_exit_code() {
    let server = TestServer::start().await;

    let output = ck_with_subc(
        &server.connection_file_path,
        ["provenance", "missing-module"],
    );
    assert_exit(&output, 1);
    let stderr = text(&output.stderr);
    assert!(stderr.contains("unknown_module"), "stderr:\n{stderr}");
    assert!(stderr.contains("missing-module"), "stderr:\n{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_status_and_health_unknown_module_errors_are_one_line() {
    let server = TestServer::start().await;

    let output = ck_with_subc(
        &server.connection_file_path,
        ["module", "status", "missing-module"],
    );
    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr),
        "no module named 'missing-module'. Run ck module list.\n"
    );

    let health = ck_with_subc(&server.connection_file_path, ["health", "missing-module"]);
    assert_exit(&health, 1);
    assert_eq!(
        text(&health.stderr),
        "no module named 'missing-module'. Run ck module list.\n"
    );

    let json_output = ck_with_subc(
        &server.connection_file_path,
        ["module", "status", "missing-module", "--json"],
    );
    let json_stderr = text(&json_output.stderr);
    assert_exit(&json_output, 1);
    assert!(
        !json_stderr.contains("next:"),
        "JSON error gained footer: {json_stderr}"
    );
}

#[test]
fn closed_setup_output_pipe_is_quiet_for_ck_and_ckni() {
    use std::process::Stdio;

    let fixture = SetupFixture::new("closed-setup-pipe", false);
    let index = serve_signed_index(|base| setup_index(base, None));
    let (_ckni_dir, ckni) = ckni_command(&platform_binary("ckni"));
    for command in [ck_command(), ckni] {
        let mut child = fixture
            .command_from(command, &index, &["setup", "--dry-run"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A downstream command can close its end before setup prints its plan.
        drop(child.stdout.take().unwrap());
        let output = child.wait_with_output().unwrap();
        let stderr = text(&output.stderr);
        assert_ne!(output.status.code(), Some(101), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
        assert!(stderr.is_empty(), "{stderr}");
        assert_exit(&output, 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_summarizes_provider_state_and_headline_metrics() {
    let server = TestServer::start().await;
    let supervisor = supervisor_with_fast_health(&server);
    let unconfigured = (0..36)
        .map(|index| format!("provider-{index}"))
        .collect::<Vec<_>>();
    let metrics = serde_json::json!({
        "degraded": ["antigravity"],
        "fetchBlackout": false,
        "lastTickAgeSecs": 2,
        "unconfigured": unconfigured,
    })
    .to_string();
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        "insula",
        vec![
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
            ("FAKE_AFT_HEALTH_STATUS", "degraded"),
            ("FAKE_AFT_HEALTH_METRICS", metrics.as_str()),
        ],
    )
    .await;
    wait_for_health_status(
        &server.connection_file_path,
        "insula",
        SupervisorHealthStatus::Degraded,
    )
    .await;

    let overview_json = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["health", "--json"],
    ));
    assert_eq!(overview_json["modules"][0]["module_id"], "insula");
    let detail_json = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["health", "insula", "--json"],
    ));
    assert_eq!(detail_json["metrics"]["lastTickAgeSecs"], 2);

    let overview = ck_with_subc(&server.connection_file_path, ["health"]);
    assert_exit(&overview, 0);
    assert_eq!(
        text(&overview.stdout),
        "insula  degraded  Working, with a problem\n"
    );
    // The operator detail moves behind --verbose rather than disappearing.
    let verbose = ck_with_subc(&server.connection_file_path, ["--verbose", "health"]);
    assert_exit(&verbose, 0);
    assert!(
        text(&verbose.stdout).starts_with(
            "insula  degraded  Working, with a problem · 1 provider degraded (antigravity); 36 not configured · "
        ),
        "{}",
        text(&verbose.stdout)
    );

    let detail = ck_with_subc(&server.connection_file_path, ["health", "insula"]);
    assert_exit(&detail, 0);
    assert_eq!(
        text(&detail.stdout),
        "insula: degraded\n  Working, with a problem\n  fetchBlackout: disabled\n  lastTickAgeSecs: 2s ago\n"
    );

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_status_shows_healthy_health_detail_and_headline_metrics() {
    let server = TestServer::start_named("ckdev-module-status-health").await;
    let supervisor = supervisor_with_fast_health(&server);
    let xdg_root = server.temp_dir.path().join("child-xdg");
    let xdg_paths = [
        ("XDG_DATA_HOME", xdg_root.join("data")),
        ("XDG_RUNTIME_DIR", xdg_root.join("runtime")),
        ("XDG_CONFIG_HOME", xdg_root.join("config")),
    ];
    for (_, path) in &xdg_paths {
        fs::create_dir_all(path).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&xdg_paths[1].1, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let xdg_data = xdg_paths[0].1.to_str().unwrap();
    let xdg_runtime = xdg_paths[1].1.to_str().unwrap();
    let xdg_config = xdg_paths[2].1.to_str().unwrap();

    let metrics = serde_json::json!({
        "headline": ["indexing"],
        "indexing": "view publication prefrontal 0/? files [preparing]",
        "roots_warming": 84,
    })
    .to_string();
    let with_health = spawn_stub_with_env(
        &server,
        &supervisor,
        "ckdev-status-detail",
        vec![
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
            ("FAKE_AFT_HEALTH_STATUS", "ok"),
            (
                "FAKE_AFT_HEALTH_DETAIL",
                "indexing view publication prefrontal 0/? files [preparing]",
            ),
            ("FAKE_AFT_HEALTH_METRICS", metrics.as_str()),
            ("XDG_DATA_HOME", xdg_data),
            ("XDG_RUNTIME_DIR", xdg_runtime),
            ("XDG_CONFIG_HOME", xdg_config),
        ],
    )
    .await;
    let without_health_detail = spawn_stub_with_env(
        &server,
        &supervisor,
        "ckdev-status-empty",
        vec![
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
            ("XDG_DATA_HOME", xdg_data),
            ("XDG_RUNTIME_DIR", xdg_runtime),
            ("XDG_CONFIG_HOME", xdg_config),
        ],
    )
    .await;
    wait_for_health_status(
        &server.connection_file_path,
        "ckdev-status-detail",
        SupervisorHealthStatus::Ok,
    )
    .await;
    wait_for_health_status(
        &server.connection_file_path,
        "ckdev-status-empty",
        SupervisorHealthStatus::Ok,
    )
    .await;

    let status = ck_with_subc(
        &server.connection_file_path,
        ["module", "status", "ckdev-status-detail"],
    );
    assert_exit(&status, 0);
    let stdout = text(&status.stdout);
    assert!(
        stdout.contains("  indexing view publication prefrontal 0/? files [preparing]\n"),
        "healthy detail missing from module status:\n{stdout}"
    );
    assert!(
        stdout.contains("  indexing: view publication prefrontal 0/? files [preparing]\n"),
        "headline metric missing from module status:\n{stdout}"
    );
    assert!(
        stdout.contains("metrics: run `ck health ckdev-status-detail`\n"),
        "the non-headline metrics hint should remain:\n{stdout}"
    );

    let empty = ck_with_subc(
        &server.connection_file_path,
        ["module", "status", "ckdev-status-empty"],
    );
    assert_exit(&empty, 0);
    let empty_stdout = text(&empty.stdout);
    assert!(
        !empty_stdout.contains("metrics: run `ck health ckdev-status-empty`"),
        "status without extra metrics should not print the health hint:\n{empty_stdout}"
    );
    assert!(
        !empty_stdout.contains("indexing view publication prefrontal 0/? files [preparing]"),
        "status without a health detail should omit its detail line:\n{empty_stdout}"
    );
    assert!(
        !empty_stdout.contains("indexing:"),
        "status without headline metrics should omit their lines:\n{empty_stdout}"
    );
    assert!(
        !empty_stdout.contains("  metrics: none\n"),
        "status without metrics should omit a headline line:\n{empty_stdout}"
    );

    with_health.stop().await.unwrap();
    without_health_detail.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_empty_result_has_a_next_step_and_json_has_no_footer() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let fixture = serde_json::json!([]);
    let module = spawn_quota_stub(&server, &supervisor, "insula", &fixture).await;

    let output = ck_with_subc(&server.connection_file_path, ["quota"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("no providers reported"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("next:"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("ck module status <module-id> --subc <connection-file>"),
        "stdout:\n{stdout}"
    );

    let json_output = ck_with_subc(&server.connection_file_path, ["quota", "--json"]);
    let json_stdout = text(&json_output.stdout);
    let _ = assert_json_success(json_output);
    assert!(
        !json_stdout.contains("next:"),
        "JSON output must not gain human footer"
    );

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_first_use_shows_how_to_connect_an_account() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let fixture = json!([
        {"provider": "claude", "errorClass": "credential_absent", "error": "no session"},
        {"provider": "codex", "errorClass": "credential_absent", "error": "no session"}
    ]);
    let module = spawn_quota_stub(&server, &supervisor, "insula", &fixture).await;

    for args in [["quota"].as_slice(), ["quota", "--verbose"].as_slice()] {
        let output = ck_command()
            .args(args)
            .arg("--subc")
            .arg(&server.connection_file_path)
            .output()
            .unwrap();
        assert_exit(&output, 0);
        let stdout = text(&output.stdout);
        let last = stdout.lines().last().unwrap();
        assert!(last.contains("ck auth login"), "stdout:\n{stdout}");
    }

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_reports_the_locked_vault_instead_of_missing_accounts() {
    let server = TestServer::start().await;
    let supervisor = supervisor_with_fast_health(&server);
    let vault = spawn_stub_with_env(
        &server,
        &supervisor,
        "claustrum",
        vec![
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
            ("FAKE_AFT_HEALTH_STATUS", "degraded"),
            ("FAKE_AFT_HEALTH_METRICS", r#"{"locked":"password_needed"}"#),
        ],
    )
    .await;
    wait_for_health_status(
        &server.connection_file_path,
        "claustrum",
        SupervisorHealthStatus::Degraded,
    )
    .await;
    let fixture = json!([
        {"provider": "claude", "errorClass": "credential_absent", "error": "no session"}
    ]);
    let module = spawn_quota_stub(&server, &supervisor, "insula", &fixture).await;

    let output = ck_with_subc(&server.connection_file_path, ["quota"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(stdout.contains("vault is locked"), "stdout:\n{stdout}");
    assert!(stdout.contains("ck auth unlock"), "stdout:\n{stdout}");
    assert!(
        !stdout.contains("no connected accounts"),
        "stdout:\n{stdout}"
    );
    assert!(!stdout.contains("ck auth login"), "stdout:\n{stdout}");

    let body = assert_json_success(ck_with_subc(
        &server.connection_file_path,
        ["quota", "--json"],
    ));
    assert_eq!(body["result"], fixture);

    module.stop().await.unwrap();
    vault.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_verbose_preserves_the_whole_unavailable_reason() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let head = "The provider did not recognize the saved credentials for this account, so Usage Limits could not read usage windows.";
    let advice = "Sign in again to restore the reading.";
    let error = format!("{head} {advice}");
    let fixture = json!([
        {"provider": "claude", "errorClass": "credential_unusable", "error": error},
        {"provider": "codex", "usage": {}, "error": error}
    ]);
    let module = spawn_quota_stub(&server, &supervisor, "insula", &fixture).await;

    let default = ck_with_subc(&server.connection_file_path, ["quota"]);
    assert_exit(&default, 0);
    let stdout = text(&default.stdout);
    assert!(stdout.contains(&format!("{head}…")), "stdout:\n{stdout}");
    assert!(!stdout.contains(advice), "stdout:\n{stdout}");

    let verbose = ck_with_subc(&server.connection_file_path, ["quota", "--verbose"]);
    assert_exit(&verbose, 0);
    let stdout = text(&verbose.stdout);
    assert_eq!(stdout.matches(&error).count(), 2, "stdout:\n{stdout}");
    assert!(!stdout.contains('…'), "stdout:\n{stdout}");

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_names_failed_accounts_by_email_or_credential_reference() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let fixture = json!([
        {
            "provider": "codex", "account": "01234567-aaaa-bbbb-cccc-000000000001",
            "credentialRef": "chatgpt:openai:work", "errorClass": "credential_unusable",
            "error": "Sign in again with chatgpt:openai:work."
        },
        {
            "provider": "codex", "account": "89abcdef-aaaa-bbbb-cccc-000000000001",
            "accountInfo": {"email": "team@example.test"}, "credentialRef": "chatgpt:openai:team",
            "errorClass": "credential_unusable", "error": "Sign in again as team@example.test."
        }
    ]);
    let module = spawn_quota_stub(&server, &supervisor, "insula", &fixture).await;

    let output = ck_with_subc(&server.connection_file_path, ["quota"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("○ chatgpt:openai:work ["),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("○ team@example.test ["),
        "stdout:\n{stdout}"
    );
    for hidden in ["01234567", "89abcdef", "chatgpt:openai:team"] {
        assert!(!stdout.contains(hidden), "stdout:\n{stdout}");
    }

    let output = ck_with_subc(&server.connection_file_path, ["quota", "--redact"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert_eq!(stdout.matches("○ account ").count(), 2, "stdout:\n{stdout}");
    for hidden in [
        "chatgpt:openai:",
        "team@example.test",
        "01234567",
        "89abcdef",
    ] {
        assert!(!stdout.contains(hidden), "stdout:\n{stdout}");
    }

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_shows_unavailable_no_plan_rows_on_request() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let reason = "This account has no subscription that reports usage.";
    let fixture = json!([
        {"provider": "copilot", "errorClass": "no_quota_reported", "error": reason}
    ]);
    let module = spawn_quota_stub(&server, &supervisor, "insula", &fixture).await;

    let default = ck_with_subc(&server.connection_file_path, ["quota"]);
    assert_exit(&default, 0);
    assert!(!text(&default.stdout).contains(reason));

    for arg in ["--verbose", "copilot"] {
        let output = ck_with_subc(&server.connection_file_path, ["quota", arg]);
        assert_exit(&output, 0);
        let stdout = text(&output.stdout);
        assert!(stdout.contains("Copilot — 1 key"), "stdout:\n{stdout}");
        assert!(stdout.contains(reason), "stdout:\n{stdout}");
    }

    module.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_credit_dates_follow_local_days() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let fixture = json!([{
        "provider": "claude-console", "usage": {},
        "spend": [{
            "label": "Credit", "remaining": {"minor": 5, "exponent": 0, "unit": "USD"},
            "expiresAt": "2027-01-01T00:00:00Z", "resetsAt": "2026-07-01T04:30:00Z"
        }]
    }]);
    let module = spawn_quota_stub(&server, &supervisor, "insula", &fixture).await;

    let output = ck_command()
        .env("TZ", "America/New_York")
        .args(["quota", "--subc"])
        .arg(&server.connection_file_path)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        "Claude Console — 1 key\n  ● Claude Console\n      Credit  5 USD left · resets 2026-07-01 · expires 2026-12-31\n"
    );

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_reports_local_provider_not_running_in_one_line() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let fixture = serde_json::json!([{
        "provider": "antigravity",
        "account": "local",
        "errorClass": "local_source_unavailable",
        "error": "no Antigravity language server or agy CLI process running"
    }]);
    let module = spawn_quota_stub(&server, &supervisor, "insula", &fixture).await;

    let output = ck_with_subc(&server.connection_file_path, ["quota"]);
    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), "Antigravity — not running locally\n");

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_table_renders_providers_and_used_percent() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let module_id = "insula";
    let fixture = quota_wire_fixture();
    let module = spawn_quota_stub(&server, &supervisor, module_id, &fixture).await;

    let output = ck_with_subc(&server.connection_file_path, ["quota"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(stdout.contains("Anthropic"), "stdout:\n{stdout}");
    assert!(stdout.contains("Openai"), "stdout:\n{stdout}");
    assert!(stdout.contains("work"), "account label, stdout:\n{stdout}");
    // The breakdown layout renders utilization as "42% used" in the window
    // detail string beside the progress bar.
    assert!(
        stdout.contains("42% used"),
        "expected usedPercent 42.0 in window details, stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("Bonus credits"),
        "extraRateWindows title should appear, stdout:\n{stdout}"
    );
    // The default view lists connected providers only; entries without a
    // usage object collapse into the summary line.
    assert!(
        stdout.contains("1 providers not configured"),
        "not-connected summary should appear, stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("cookie jar unreadable"),
        "error-only entry must stay out of the default view, stdout:\n{stdout}"
    );

    let verbose = ck_with_subc(&server.connection_file_path, ["quota", "--verbose"]);
    assert_exit(&verbose, 0);
    let verbose_stdout = text(&verbose.stdout);
    assert!(
        verbose_stdout.contains("rate limit probe failed for secondary account"),
        "degraded error should appear under --verbose, stdout:\n{verbose_stdout}"
    );
    assert!(
        verbose_stdout.contains("cookie jar unreadable"),
        "error-only entry should appear under --verbose, stdout:\n{verbose_stdout}"
    );

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_filters_by_provider_id() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let module_id = "insula";
    let fixture = quota_wire_fixture();
    let module = spawn_quota_stub(&server, &supervisor, module_id, &fixture).await;

    let output = ck_with_subc(&server.connection_file_path, ["quota", "anthropic"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(stdout.contains("Anthropic"), "stdout:\n{stdout}");
    // Provider sections are headed by the display name; the filtered view
    // must not contain the other provider's section at all.
    assert!(
        !stdout.contains("Openai"),
        "filtered view leaked openai section, stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("42% used"),
        "expected usedPercent 42.0, stdout:\n{stdout}"
    );

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_unknown_provider_lists_valid_ids_and_exits_nonzero() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let module_id = "insula";
    let fixture = quota_wire_fixture();
    let module = spawn_quota_stub(&server, &supervisor, module_id, &fixture).await;

    let output = ck_with_subc(
        &server.connection_file_path,
        ["quota", "unknown-id", "--verbose"],
    );
    assert_exit(&output, 1);
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("unknown provider 'unknown-id'"),
        "stderr:\n{stderr}"
    );
    assert!(stderr.contains("anthropic"), "stderr:\n{stderr}");
    assert!(stderr.contains("openai"), "stderr:\n{stderr}");
    assert!(stderr.contains("grok"), "stderr:\n{stderr}");
    assert!(stderr.contains("next:"), "stderr:\n{stderr}");
    assert!(stderr.contains("ck quota --verbose"), "stderr:\n{stderr}");

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_json_emits_wrapped_reply_verbatim() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server);
    let module_id = "insula";
    let fixture = quota_wire_fixture();
    let module = spawn_quota_stub(&server, &supervisor, module_id, &fixture).await;

    let output = ck_with_subc(&server.connection_file_path, ["quota", "--json"]);
    let value = assert_json_success(output);
    let result = value["result"].as_array().expect("result array");
    assert_eq!(result.len(), 3);
    assert_eq!(result[0]["provider"], "anthropic");
    assert!(result[0]["usage"]["primary"]["usedPercent"]
        .as_f64()
        .is_some());
    assert_eq!(result[2]["error"].as_str(), Some("cookie jar unreadable"));

    module.stop().await.unwrap();
}

#[test]
fn discovery_failure_without_a_service_suggests_setup_in_text_and_json() {
    let run = |args: &[&str]| {
        ck_command()
            .args(args)
            .env_remove("SUBC_CONNECTION_FILE")
            .output()
            .unwrap()
    };
    let message = "CortexKit isn't set up on this computer yet. Run `ck setup` to install it.";

    for command in [
        &["module", "list"][..],
        &["stack", "status"],
        &["stack", "start"],
        &["stack", "restart"],
        &["safety"],
        &["safety", "set", "balanced"],
        // On macOS the system opens Alfonso itself, without the service.
        &["app", "open", "another-app"],
    ] {
        let output = run(command);
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty(), "{command:?}");
        assert_eq!(text(&output.stderr), format!("{message}\n"), "{command:?}");
    }

    let output = run(&["module", "list", "--json"]);
    assert_exit(&output, 2);
    assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"code": "not_set_up", "message": message})
    );
}

#[test]
fn discovery_failure_for_a_named_daemon_does_not_suggest_local_setup() {
    let temp = TempDir::new("ck-named-daemon");
    let missing = temp.path().join("missing.json");
    for mut command in [
        {
            let mut command = ck_command();
            command.arg("--subc").arg(&missing);
            command
        },
        {
            let mut command = ck_command();
            command.env("SUBC_CONNECTION_FILE", &missing);
            command
        },
    ] {
        let output = command.args(["module", "list"]).output().unwrap();
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty());
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains("no usable subc connection file found"),
            "{stderr}"
        );
        assert!(stderr.contains(&missing.display().to_string()), "{stderr}");
        assert!(!stderr.contains("Run `ck setup`"), "{stderr}");
    }
}

#[test]
fn discovery_failure_when_the_installed_daemon_is_stopped_lists_tried_paths() {
    let runtime = TempDir::new("ck-empty-runtime");
    let home = TempDir::new("ck-empty-home");
    let tmp = TempDir::new("ck-empty-tmp");
    let data = home.path().join(".local/share");
    let definition = new_runtime_definition(home.path(), &data.join("cortexkit"));
    fs::create_dir_all(definition.parent().unwrap()).unwrap();
    fs::write(&definition, "Restart=on-failure\n").unwrap();

    #[cfg(unix)]
    let tools = TempDir::new("ck-stopped-service-manager");
    #[cfg(unix)]
    write_executable(
        &tools.path().join(service_manager_program()),
        "#!/bin/sh\ncase \"$*\" in *is-active*) echo inactive; exit 3;; esac\necho 'state = not running'\n",
    );

    let run = |args: &[&str]| {
        let mut command = ck_command();
        #[cfg(unix)]
        command.env("PATH", tools.path());
        command
            .args(args)
            .env_remove("SUBC_CONNECTION_FILE")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_DATA_HOME", &data)
            // Windows finds the data folder, and the service file in it, here.
            .env("LOCALAPPDATA", &data)
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("TMPDIR", tmp.path())
            .env("TMP", tmp.path())
            .env("TEMP", tmp.path())
            .output()
            .unwrap()
    };
    let output = run(&["module", "list", "--json"]);

    assert_exit(&output, 2);
    assert!(
        output.stdout.is_empty(),
        "discovery failures must not write data to stdout: {}",
        text(&output.stdout)
    );
    let stderr = text(&output.stderr);
    assert_eq!(
        stderr.lines().count(),
        1,
        "stderr should be one line: {stderr}"
    );
    assert!(stderr.contains("no usable subc connection file found"));
    assert!(stderr.contains(
        &runtime
            .path()
            .join("subc-connection.json")
            .display()
            .to_string()
    ));
    assert!(stderr.contains(&home_connection_file(home.path()).display().to_string()));
    assert!(stderr.contains(&tmp.path().display().to_string()));

    let text_output = run(&["module", "list"]);
    assert_exit(&text_output, 2);
    let text_stderr = text(&text_output.stderr);
    assert!(text_stderr.contains("next:"), "stderr:\n{text_stderr}");
    assert!(
        ["ck stack start", "Try again in a moment"]
            .iter()
            .any(|step| text_stderr.contains(step)),
        "stderr:\n{text_stderr}"
    );
}

/// The age vocabulary `ck` renders (`just now`, `5s ago`, `4h ago`), as
/// opposed to a raw timestamp leaking through.
fn looks_like_age(text: &str) -> bool {
    text == "just now" || text.ends_with(" ago")
}

/// The test CLI, run as `ckdev-under-test` (see `common::ck_under_test_command`).
fn ck_command() -> Command {
    let mut command = common::ck_under_test_command();
    isolate_ck_command(&mut command);
    command
}

#[cfg(unix)]
fn direct_ck_command() -> Command {
    // Setup fixtures use isolated user paths, so they can run Cargo's
    // `ck-under-test` binary without publishing `ckdev-under-test` into
    // `/tmp/cortexkit-ckdev-<uid>`.
    let mut command = Command::new(env!("CARGO_BIN_EXE_ck-under-test"));
    isolate_ck_command(&mut command);
    command
}

fn isolate_ck_command(command: &mut Command) {
    let home = kept_temp_dir("ck-home");
    let temp = kept_temp_dir("ck-tmp");
    // Every CLI test gets an isolated update cache and a closed local endpoint.
    // This proves dashboard output without reaching public release infrastructure.
    // Domain discovery checks the managed bin directory and then PATH, so a
    // test that pins rendered output must not inherit a host data home or user
    // PATH containing real domains. Every CLI test therefore runs with the
    // SYSTEM path only: `curl` and `sh` stay reachable (the update check shells
    // out, and a ck that cannot spawn curl never connects to a test's listener,
    // which wedges that test in `accept()` rather than failing it), while the
    // user-level directories that hold installed `ck-*` binaries are absent.
    // A test that wants a domain builds one in its own directory and prepends it.
    // The temp directory is ck's own too: connection-file discovery's last
    // candidate lives there, and it must not point to a daemon outside the test.
    command
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("TMPDIR", &temp)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .env(
            "CK_UPDATE_CACHE_PATH",
            kept_temp_dir("ck-update-cache").join("update-metadata.json"),
        )
        .env("XDG_DATA_HOME", kept_temp_dir("ck-data-home"))
        .env("XDG_CONFIG_HOME", kept_temp_dir("ck-config-home"))
        .env("XDG_RUNTIME_DIR", kept_temp_dir("ck-runtime-dir"))
        .env("LOCALAPPDATA", kept_temp_dir("ck-local-app-data"))
        .env("APPDATA", kept_temp_dir("ck-roaming-app-data"))
        .env("CK_PROFILE_PATH", home.join(".profile"))
        .env("CK_TEST_USER_PATH_FILE", home.join("user-path.json"))
        .env("CK_TEST_NO_DESKTOP_SESSION", "1")
        .env("CK_TEST_NO_WAIT_LINES", "1")
        .env("CK_RELEASE_INDEX_URL", "http://127.0.0.1:0/index.json")
        .env("PATH", system_path_only());
}

/// A scratch folder that stays on disk until this test process exits.
/// `isolate_ck_command` points a command at folders the command uses after
/// the function returns, so their guards are kept here rather than dropped,
/// which would delete the folders first. They live under this process's
/// scratch root, which a later test run removes once this process is gone.
fn kept_temp_dir(name: &str) -> PathBuf {
    static KEPT: std::sync::Mutex<Vec<TempDir>> = std::sync::Mutex::new(Vec::new());
    let dir = unique_temp_dir(name);
    let path = dir.path().to_path_buf();
    KEPT.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(dir);
    path
}

/// The platform's system tool directories and nothing else.
///
/// On Windows the release-index transport is `powershell.exe`, which lives
/// under `System32\WindowsPowerShell\v1.0`, not `System32` itself; without
/// that entry every setup and upgrade test fails with "program not found",
/// and the hanging-source test never connects, so its listener thread waits
/// on `accept()` forever and the whole suite hangs on the join.
fn system_path_only() -> std::ffi::OsString {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let root = Path::new(&root);
        std::env::join_paths([
            root.join("System32"),
            root.to_path_buf(),
            root.join("System32").join("WindowsPowerShell").join("v1.0"),
        ])
        .unwrap()
    }
    #[cfg(not(windows))]
    {
        "/usr/bin:/bin:/usr/sbin:/sbin".into()
    }
}

fn ck_with_subc<const N: usize>(connection_file: &Path, args: [&str; N]) -> Output {
    let mut command = ck_command();
    command.args(args).arg("--subc").arg(connection_file);
    command.output().unwrap()
}

fn ck_with_subc_at_now<const N: usize>(
    connection_file: &Path,
    args: [&str; N],
    now_ms: u64,
) -> Output {
    let mut command = ck_command();
    command
        .env("CK_TEST_TERMINALS_NOW_MS", now_ms.to_string())
        .args(args)
        .arg("--subc")
        .arg(connection_file);
    command.output().unwrap()
}

fn assert_json_success(output: Output) -> Value {
    assert_exit(&output, 0);
    assert!(
        output.stderr.is_empty(),
        "JSON command wrote stderr: {}",
        text(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("stdout was not JSON: {error}: {}", text(&output.stdout)));
    let expected = format!("{}\n", serde_json::to_string_pretty(&value).unwrap());
    assert_eq!(
        text(&output.stdout),
        expected,
        "--json bytes changed from the captured pretty-JSON renderer"
    );
    value
}

fn assert_exit(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "unexpected ck exit status\nstdout:\n{}\nstderr:\n{}",
        text(&output.stdout),
        text(&output.stderr)
    );
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The path as `ck` shows it to people: without Windows' `\\\\?\\` in front.
fn ordinary(path: &Path) -> String {
    let path = path.display().to_string();
    path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
}

fn home_connection_file(home: &Path) -> PathBuf {
    home.join(".local")
        .join("share")
        .join("cortexkit")
        .join("run")
        .join("subc-connection.json")
}

fn supervisor(server: &TestServer) -> Supervisor {
    supervisor_with_restart_limit(server, 1)
}

fn supervisor_with_restart_limit(server: &TestServer, max_restarts: u32) -> Supervisor {
    Supervisor::new(
        Arc::clone(&server.registry),
        RestartPolicy::new(max_restarts, Duration::from_millis(10)),
    )
    .with_privacy_trampoline(common::ckdev_subc())
    .with_process_liveness(Arc::clone(&server.process_liveness))
    .with_forwarding(Arc::clone(&server.forwarding))
    .with_handle(server.supervisor_handle.clone())
    .with_drain_timeout(Duration::from_millis(25))
    .with_connection_file_path(server.connection_file_path.clone())
}

fn supervisor_with_fast_health(server: &TestServer) -> Supervisor {
    supervisor(server).with_health_config(HealthConfig {
        cadence: Duration::from_millis(10),
        deadline: Duration::from_secs(1),
        ..HealthConfig::default()
    })
}

async fn spawn_stub(
    server: &TestServer,
    supervisor: &Supervisor,
    module_id: &str,
) -> SupervisedModule {
    let module = supervisor.spawn(stub_spec(module_id)).unwrap();
    wait_for_supervisor_entry(&server.connection_file_path, module_id, |entry| {
        entry.state == "running" && entry.enabled && entry.live
    })
    .await;
    module
}

async fn spawn_stub_with_env(
    server: &TestServer,
    supervisor: &Supervisor,
    module_id: &str,
    env: Vec<(&str, &str)>,
) -> SupervisedModule {
    let mut spec = stub_spec(module_id);
    spec.env.extend(
        env.into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string())),
    );
    let module = supervisor.spawn(spec).unwrap();
    wait_for_supervisor_entry(&server.connection_file_path, module_id, |entry| {
        entry.state == "running" && entry.enabled && entry.live
    })
    .await;
    module
}

fn stub_spec(module_id: &str) -> ModuleSpec {
    stub_spec_with_env(module_id, Vec::new())
}

fn stub_spec_with_env(module_id: &str, env: Vec<(&str, &str)>) -> ModuleSpec {
    ModuleSpec {
        script: None,
        carry_containment: false,
        module_id: module_id.to_string(),
        program: PathBuf::from(env!("CARGO_BIN_EXE_fake-aft-stub")),
        args: Vec::new(),
        env: std::iter::once(("FAKE_AFT_MODULE_ID".to_string(), module_id.to_string()))
            .chain(
                env.into_iter()
                    .map(|(key, value)| (key.to_string(), value.to_string())),
            )
            .collect(),
        reserved: false,
        reserved_prefixes: Vec::new(),
        protocol: ModuleProtocol::Subc,
        overlap: Default::default(),
    }
}

#[derive(Clone, Copy)]
struct CliTestRoute {
    channel: u16,
    epoch: u32,
}

async fn open_tool_route<S>(stream: &mut S, module_id: &str, corr: u64) -> CliTestRoute
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let response = control_rpc_on_stream(
        stream,
        corr,
        ClientControlRequest::RouteOpen {
            busy_refusals: None,
            target: RouteTarget::ToolProvider {
                module_id: module_id.to_string(),
            },
            identity: BindIdentity::new("ck-deadline-test".to_string(), format!("session-{corr}")),
            consumer_identity: None,
            consumer_capabilities: None,
            role_versions: None,
            admission_facts: None,
            scope: None,
        },
    )
    .await;
    match response {
        ClientControlResponse::RouteOpen {
            route_channel,
            route_epoch,
            ..
        } => CliTestRoute {
            channel: route_channel,
            epoch: route_epoch,
        },
        other => panic!("unexpected route.open response: {other:?}"),
    }
}

fn data_request(route: CliTestRoute, corr: u64, body: &[u8]) -> Frame {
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

async fn wait_for_stub_request(path: &Path, channel: u16, corr: u64) {
    let deadline = Instant::now() + SETUP_TIMEOUT;
    loop {
        let received = fs::read_to_string(path)
            .ok()
            .into_iter()
            .flat_map(|contents| {
                contents
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .collect::<Vec<_>>()
            })
            .any(|event| {
                event["kind"] == "request_received"
                    && event["channel"].as_u64() == Some(u64::from(channel))
                    && event["corr"].as_u64() == Some(corr)
            });
        if received {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "stub did not receive channel {channel} corr {corr} within {SETUP_TIMEOUT:?}"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

fn scripted_supervisor_entry(module_id: &str, drain_timeout_ms: Option<u64>) -> SupervisorEntry {
    SupervisorEntry::new(module_id, "running", true, true, SupervisorHealthStatus::Ok)
        .with_protocol(ModuleProtocol::Subc)
        .with_restart_count(Some(0))
        .with_max_restarts(Some(3))
        .with_lifetime_restarts(Some(0))
        .with_spawn_generation(Some(1))
        .with_restart_window_secs(Some(600))
        .with_drain_timeout_ms(drain_timeout_ms)
        .with_restart_backoff_ms(Some(100))
        .with_restart_max_backoff_ms(Some(30_000))
}

fn quota_wire_fixture() -> Value {
    serde_json::json!([
        {
            "provider": "anthropic",
            "account": "work",
            "source": "vault",
            "usage": {
                "primary": {
                    "usedPercent": 42.0,
                    "resetsAt": "2099-06-15T14:30:00Z",
                    "windowMinutes": 300
                },
                "secondary": {
                    "usedPercent": 17.5,
                    "resetsAt": "2099-06-22T08:00:00+00:00",
                    "windowMinutes": 10080
                },
                "extraRateWindows": [
                    {
                        "title": "Bonus credits",
                        "id": "bonus-1",
                        "window": {
                            "usedPercent": 5.0,
                            "resetsAt": "2099-07-01T00:00:00Z",
                            "windowMinutes": 43200
                        }
                    }
                ]
            }
        },
        {
            "provider": "openai",
            "account": "personal",
            "error": "rate limit probe failed for secondary account",
            "usage": {
                "primary": {
                    "usedPercent": 88.0,
                    "resetsAt": "2099-06-15T18:00:00Z",
                    "windowMinutes": 300
                }
            }
        },
        {
            "provider": "grok",
            "error": "cookie jar unreadable"
        }
    ])
}

async fn spawn_quota_stub(
    server: &TestServer,
    supervisor: &Supervisor,
    module_id: &str,
    fixture: &Value,
) -> SupervisedModule {
    let fixture_json = serde_json::to_string(fixture).unwrap();
    let module = supervisor
        .spawn(ModuleSpec {
            script: None,
            carry_containment: false,
            module_id: module_id.to_string(),
            program: PathBuf::from(env!("CARGO_BIN_EXE_fake-aft-stub")),
            args: Vec::new(),
            env: vec![
                ("FAKE_AFT_MODULE_ID".to_string(), module_id.to_string()),
                (
                    "FAKE_AFT_ROLE".to_string(),
                    "management_surface".to_string(),
                ),
                ("FAKE_AFT_USAGE_GET_FIXTURE".to_string(), fixture_json),
            ],
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: ModuleProtocol::Subc,
            overlap: Default::default(),
        })
        .unwrap();
    wait_for_supervisor_entry(&server.connection_file_path, module_id, |entry| {
        entry.state == "running" && entry.enabled && entry.live
    })
    .await;
    module
}

async fn wait_for_supervisor_entry(
    path: &Path,
    module_id: &str,
    predicate: impl Fn(&SupervisorEntry) -> bool,
) -> SupervisorEntry {
    let deadline = Instant::now() + SETUP_TIMEOUT;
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
            panic!("module {module_id} did not reach expected supervisor state within {SETUP_TIMEOUT:?}; modules: {modules:?}");
        }
        corr += 1;
        sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until the daemon counts exactly `expected` authenticated connections.
/// A connection that was just closed still counts until the daemon reads its
/// end of stream, so a test that prints `connected_clients` waits here first;
/// otherwise a slow runner reports one client too many. Reads the count
/// in-process, so waiting opens no connection of its own.
async fn wait_for_connected_clients(server: &TestServer, expected: u64) {
    let deadline = Instant::now() + SETUP_TIMEOUT;
    loop {
        let count = server.connected_clients.count();
        if count == expected {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "the daemon still counts {count} connections after {SETUP_TIMEOUT:?}; expected {expected}"
            );
        }
        sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_health_status(path: &Path, module_id: &str, expected: SupervisorHealthStatus) {
    let deadline = Instant::now() + SETUP_TIMEOUT;
    let mut corr = 30_000;
    loop {
        let mut client = wait_for_client(path).await;
        let response =
            control_rpc_on_stream(&mut client, corr, ClientControlRequest::SupervisorHealth {})
                .await;
        if let ClientControlResponse::SupervisorHealth { modules, .. } = response {
            if modules
                .iter()
                .any(|entry| entry.module_id == module_id && entry.status == expected)
            {
                return;
            }
        }
        if Instant::now() >= deadline {
            panic!("module {module_id} did not report {expected:?} within {SETUP_TIMEOUT:?}");
        }
        corr += 1;
        sleep(Duration::from_millis(20)).await;
    }
}

async fn supervisor_modules(path: &Path, corr: u64) -> Vec<SupervisorEntry> {
    let mut client = wait_for_client(path).await;
    match control_rpc_on_stream(&mut client, corr, ClientControlRequest::SupervisorList {}).await {
        ClientControlResponse::SupervisorList { modules, .. } => modules,
        other => panic!("unexpected supervisor.list response: {other:?}"),
    }
}

async fn wait_for_client(path: &Path) -> tokio::net::TcpStream {
    let deadline = Instant::now() + SETUP_TIMEOUT;
    loop {
        match connect_authed_client(path).await {
            Ok(client) => return client,
            Err(err) if Instant::now() < deadline => {
                let _ = err;
                sleep(Duration::from_millis(20)).await;
            }
            Err(err) => {
                panic!("daemon did not accept authenticated client within {SETUP_TIMEOUT:?}: {err}")
            }
        }
    }
}

async fn control_rpc_on_stream<S>(
    stream: &mut S,
    corr: u64,
    request: ClientControlRequest,
) -> ClientControlResponse
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_frame(stream, &control_request_frame(corr, request))
        .await
        .unwrap();
    stream.flush().await.unwrap();
    // A control reply can wait on the daemon's own work (a health probe, a
    // settings scan), which takes seconds on a loaded Windows runner, so it
    // gets the setup budget rather than the 2 s frame read.
    let frame = timeout(SETUP_TIMEOUT, async {
        read_frame(stream)
            .await
            .unwrap()
            .expect("connection should stay open")
    })
    .await
    .expect("timed out waiting for control RPC reply");
    assert_eq!(frame.header.channel, 0);
    assert_eq!(frame.header.corr, corr);
    match frame.header.ty {
        FrameType::Response => serde_json::from_slice(&frame.body).unwrap(),
        FrameType::Error => panic!(
            "control RPC returned error: {:?}",
            serde_json::from_slice::<Value>(&frame.body).unwrap()
        ),
        ty => panic!("unexpected control RPC frame type: {ty:?}"),
    }
}

/// Control RPC helper with a caller-sized reply window for cold provenance.
/// The Linux image probe caches digests by opened-file identity, so the running
/// and on-disk handles usually share one hash. The in-process daemon's own image
/// can be a large test binary, so tests that inspect it let the cold read finish.
async fn control_rpc_value_on_stream_within<S>(
    stream: &mut S,
    corr: u64,
    request: ClientControlRequest,
    reply_window: Duration,
) -> Value
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_frame(stream, &control_request_frame(corr, request))
        .await
        .unwrap();
    stream.flush().await.unwrap();
    let frame = timeout(reply_window, async {
        read_frame(stream)
            .await
            .unwrap()
            .expect("connection should stay open")
    })
    .await
    .expect("timed out waiting for control RPC reply");
    assert_eq!(frame.header.channel, 0);
    assert_eq!(frame.header.corr, corr);
    assert_eq!(frame.header.ty, FrameType::Response);
    serde_json::from_slice(&frame.body).unwrap()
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

fn unique_temp_dir(name: &str) -> TempDir {
    TempDir::new(name)
}
