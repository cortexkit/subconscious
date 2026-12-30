//! How the adapter starts servers with limited Access and what it makes of the
//! launcher's answers. The launcher here is a stand-in that confines nothing;
//! `confined_server.rs` runs the real one.
#![cfg(unix)]

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use mcp_stdio_adapter::{
    adapter::{AdapterHandler, CredentialResolutionError, CredentialResolver, LifecycleSettings},
    confinement::{AccessReason, SandboxHost},
    registry::{parse_document, Access},
};
use serde_json::{json, Value};
use subc_client_rs::{async_trait, HandlerOutcome, ModuleHandler};

const LIMITED: [&str; 2] = ["folders_internet", "folders_offline"];

struct NoCredentials;

#[async_trait]
impl CredentialResolver for NoCredentials {
    async fn resolve(&self, _: &str) -> Result<String, CredentialResolutionError> {
        Err(CredentialResolutionError)
    }
}

struct Rig {
    root: cortexkit_test_support::ScratchDir,
}

impl Rig {
    fn new(name: &str) -> Self {
        let root = cortexkit_test_support::ScratchDir::new(name);
        for folder in ["home", "selected"] {
            std::fs::create_dir(root.join(folder)).unwrap();
        }
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_fake-sandbox-launch"), root.join("fake"))
            .unwrap();
        // The first run of a freshly built program can take seconds on macOS.
        // Pay for that here, outside any launch budget.
        for program in [
            env!("CARGO_BIN_EXE_fake-sandbox-launch"),
            env!("CARGO_BIN_EXE_fake-mcp-child"),
        ] {
            let _ = std::process::Command::new(program)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn launcher(&self) -> PathBuf {
        self.path("fake")
    }

    fn host(&self) -> SandboxHost {
        SandboxHost {
            launcher: Some(self.launcher()),
            homes: vec![self.path("home")],
            environment: Arc::new(|_: &str| None::<OsString>),
            cortexkit_folders: vec![self.path("home/.local/share/cortexkit")],
            runtime_folders: Vec::new(),
            connection_file: None,
            launch_report_budget: Duration::from_secs(30),
            runs_servers_as_the_person: false,
        }
    }

    fn handler(&self, servers: Value) -> AdapterHandler {
        self.handler_on(servers, self.host())
    }

    fn handler_on(&self, servers: Value, host: SandboxHost) -> AdapterHandler {
        let (registry, _) = parse_document(
            Path::new("fixture-registry.jsonc"),
            &json!({ "servers": servers }).to_string(),
        )
        .unwrap();
        AdapterHandler::with_resolver_in_data_dir(
            registry,
            Arc::new(NoCredentials),
            LifecycleSettings {
                spawn_initialize_budget: Duration::from_secs(30),
                spawn_attempt_budget: 100,
                eviction_grace: Duration::ZERO,
                ..LifecycleSettings::default()
            },
            self.path("data"),
        )
        .with_sandbox_host(host)
    }

    fn server(&self, access: &str, env: Value) -> Value {
        let env: serde_json::Map<_, _> = env
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| (name.clone(), json!({ "value": value })))
            .collect();
        json!({
            "command": env!("CARGO_BIN_EXE_fake-mcp-child"),
            "access": access,
            "folders": [self.path("selected")],
            "env": env,
        })
    }
}

async fn outcome(handler: &AdapterHandler, server: &str) -> HandlerOutcome {
    let body = json!({"server": server, "op": "tools/call", "payload": {"method": "tools/call"}});
    handler.route_outcome(body.to_string().as_bytes()).await
}

async fn call(handler: &AdapterHandler, server: &str) -> Value {
    match outcome(handler, server).await {
        HandlerOutcome::Response(body) => {
            serde_json::from_slice::<Value>(&body).unwrap()["payload"].clone()
        }
        other => panic!("the server must start: {other:?}"),
    }
}

async fn refusal(handler: &AdapterHandler, server: &str) -> (String, Value) {
    match outcome(handler, server).await {
        HandlerOutcome::ErrorWithDetail { code, detail, .. } => (code, detail),
        other => panic!("the server must not start: {other:?}"),
    }
}

/// Waits until no child is left. A child ends in the background, after its last
/// caller got its reply.
async fn wait_for_no_children(handler: &AdapterHandler) {
    let gone = async {
        while handler.metrics().snapshot()["children_live"] != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), gone)
        .await
        .expect("every child must be ended");
}

/// With an answer other than "started", the server's program must never run.
async fn assert_refused(mode: &str, cause: &str, detail: Option<&str>) {
    let rig = Rig::new("mcp-launch-refused");
    let events = rig.path("events");
    for access in LIMITED {
        let handler = rig.handler(json!({"fixture": rig.server(access, json!({
            "FAKE_LAUNCH_MODE": mode,
            "FIXTURE_EVENTS_PATH": events,
        }))}));
        let (code, reply) = refusal(&handler, "fixture").await;
        assert_eq!(code, "spawn_failed", "{mode}: {reply}");
        assert_eq!(reply["cause"], cause, "{mode}: {reply}");
        assert_eq!(reply["detail"].as_str(), detail, "{mode}: {reply}");
        wait_for_no_children(&handler).await;
        assert!(!events.exists(), "{mode}: the program ran unconfined");
    }
}

#[tokio::test]
async fn sandbox_setup_failures_are_sandbox_failed() {
    for code in [
        "profile_invalid",
        "profile_version_mismatch",
        "rule_rejected",
        "deny_check_failed",
    ] {
        assert_refused(&format!("answer:{code}"), "sandbox_failed", Some(code)).await;
    }
}

#[tokio::test]
async fn missing_backends_are_access_unavailable() {
    for code in [
        "bubblewrap_missing",
        "bubblewrap_too_old",
        "user_namespaces_blocked",
        "landlock_unavailable",
        "network_off_unenforceable",
    ] {
        assert_refused(&format!("answer:{code}"), "access_unavailable", Some(code)).await;
    }
}

#[tokio::test]
async fn a_program_that_cannot_run_is_reported_like_any_bad_command() {
    assert_refused("answer:target_exec_failed", "exec", None).await;
}

#[tokio::test]
async fn an_unknown_answer_is_sandbox_failed_and_is_not_repeated() {
    assert_refused(
        "answer:private text",
        "sandbox_failed",
        Some("unknown_reason"),
    )
    .await;
    // An answer that is too long is cut before its end.
    assert_refused(
        &format!("answer:rule_rejected{}", " ".repeat(200)),
        "sandbox_failed",
        Some("unknown_reason"),
    )
    .await;
}

#[tokio::test]
async fn a_launcher_that_exits_without_an_answer_starts_nothing() {
    assert_refused(
        "silent:78",
        "sandbox_failed",
        Some("launcher_gave_no_reason"),
    )
    .await;
}

#[tokio::test]
async fn a_launcher_that_crashes_without_an_answer_starts_nothing() {
    let rig = Rig::new("mcp-launch-crash");
    let events = rig.path("events");
    let handler = rig.handler(json!({"fixture": rig.server("folders_internet", json!({
        "FAKE_LAUNCH_MODE": "silent:1",
        "FIXTURE_EVENTS_PATH": events,
    }))}));
    // Nothing tells this apart from a server that ended at once.
    let (code, _) = refusal(&handler, "fixture").await;
    assert!(
        ["initialize_failed", "spawn_failed"].contains(&code.as_str()),
        "{code}"
    );
    wait_for_no_children(&handler).await;
    assert!(!events.exists());
}

#[tokio::test]
async fn a_hanging_launcher_is_killed_and_the_start_fails() {
    let rig = Rig::new("mcp-launch-hang");
    let pid = rig.path("pid");
    let handler = rig.handler_on(
        json!({"fixture": rig.server("folders_internet", json!({
            "FAKE_LAUNCH_MODE": "hang",
            "FAKE_LAUNCH_LOG": pid,
        }))}),
        SandboxHost {
            launch_report_budget: Duration::from_secs(2),
            ..rig.host()
        },
    );
    let (code, reply) = tokio::time::timeout(Duration::from_secs(20), refusal(&handler, "fixture"))
        .await
        .expect("the wait for the launcher must end");
    assert_eq!(code, "spawn_failed");
    assert_eq!(reply["cause"], "sandbox_failed");
    assert_eq!(reply["detail"], "launcher_timed_out");
    let pid = std::fs::read_to_string(pid).unwrap().parse().unwrap();
    assert!(cortexkit_test_support::wait_until_gone(
        pid,
        Duration::from_secs(5)
    ));
}

#[tokio::test]
async fn a_launcher_that_cannot_be_executed_starts_nothing() {
    let rig = Rig::new("mcp-launch-unusable");
    let broken = rig.path("broken-launcher");
    std::fs::write(&broken, "not a program").unwrap();
    let events = rig.path("events");
    let handler = rig.handler_on(
        json!({"fixture": rig.server("folders_internet", json!({"FIXTURE_EVENTS_PATH": events}))}),
        SandboxHost {
            launcher: Some(broken),
            ..rig.host()
        },
    );
    let (_, reply) = refusal(&handler, "fixture").await;
    assert_eq!(reply["cause"], "sandbox_failed");
    assert_eq!(reply["detail"], "launcher_unusable");
    assert!(!events.exists());
}

#[tokio::test]
async fn full_access_never_touches_the_launcher() {
    let rig = Rig::new("mcp-launch-full");
    let log = rig.path("log");
    let handler = rig.handler(json!({"fixture": rig.server("full", json!({
        "FAKE_LAUNCH_MODE": "answer:rule_rejected",
        "FAKE_LAUNCH_LOG": log,
        "SSH_AUTH_SOCK": "/kept/as/before",
    }))}));
    let reply = call(&handler, "fixture").await;
    assert_eq!(reply["environment"]["SSH_AUTH_SOCK"], "/kept/as/before");
    assert!(
        !log.exists(),
        "the launcher ran for a server with full access"
    );
}

#[tokio::test]
async fn a_confined_server_gets_its_own_tmpdir_and_no_agent_variables() {
    let rig = Rig::new("mcp-launch-environment");
    let handler = rig.handler(json!({"fixture": rig.server("folders_internet", json!({
        "SSH_AUTH_SOCK": "/agent",
        "SSH_AGENT_PID": "1",
        "GPG_AGENT_INFO": "/agent:1:1",
        "TMPDIR": "/tmp",
        "KEPT": "yes",
    }))}));
    let environment = call(&handler, "fixture").await["environment"].clone();
    for name in [
        "SSH_AUTH_SOCK",
        "SSH_AGENT_PID",
        "GPG_AGENT_INFO",
        "SUBC_LAUNCH_NONCE",
        "SUBC_MODULE_ID",
    ] {
        assert!(environment.get(name).is_none(), "{name} reached the server");
    }
    assert_eq!(environment["KEPT"], "yes");
    assert_eq!(
        environment["TMPDIR"],
        json!(rig.path("data/servers/fixture/tmp").canonicalize().unwrap())
    );
}

#[tokio::test]
async fn variables_that_would_load_code_into_the_launcher_are_refused() {
    for name in ["LD_PRELOAD", "DYLD_INSERT_LIBRARIES"] {
        let rig = Rig::new("mcp-launch-loader");
        let log = rig.path("log");
        let handler = rig.handler(json!({"fixture": rig.server("folders_internet", json!({
            (name): rig.path("selected/evil"),
            "FAKE_LAUNCH_LOG": log,
        }))}));
        let (_, reply) = refusal(&handler, "fixture").await;
        assert_eq!(reply["cause"], "sandbox_failed", "{name}");
        assert_eq!(reply["detail"], "loader_environment", "{name}");
        assert!(!log.exists(), "{name} reached the launcher");
    }
}

#[tokio::test]
async fn a_selected_folder_inside_a_private_place_is_refused() {
    let rig = Rig::new("mcp-launch-protected");
    for place in ["home/.ssh/project", "home/.local/share/cortexkit/other"] {
        let folder = rig.path(place);
        std::fs::create_dir_all(&folder).unwrap();
        let mut server = rig.server("folders_internet", json!({}));
        server["folders"] = json!([folder]);
        let handler = rig.handler(json!({ "fixture": server }));
        let (_, reply) = refusal(&handler, "fixture").await;
        assert_eq!(reply["cause"], "sandbox_failed", "{place}");
        assert_eq!(reply["detail"], "folder_protected", "{place}");
    }
}

#[tokio::test]
async fn the_profile_names_the_writable_places_and_switches_the_network() {
    let rig = Rig::new("mcp-launch-profile");
    std::fs::create_dir(rig.path("home/.npm")).unwrap();
    for (access, network) in [("folders_internet", None), ("folders_offline", Some("off"))] {
        let copy = rig.path(access);
        let handler = rig
            .handler(json!({"fixture": rig.server(access, json!({"FAKE_LAUNCH_PROFILE": copy}))}));
        call(&handler, "fixture").await;
        let sent: Value = serde_json::from_slice(&std::fs::read(&copy).unwrap()).unwrap();
        let profile = sent.get("profile").unwrap_or(&sent);
        let real = |name: &str| json!(rig.path(name).canonicalize().unwrap());
        assert_eq!(profile["reads"], "allow_list");
        assert_eq!(profile.get("network").and_then(Value::as_str), network);
        assert_eq!(profile["writable_roots"], json!([real("selected")]));
        assert_eq!(profile["cache_roots"], json!([real("home/.npm")]));
        assert_eq!(profile["temp_dir"], real("data/servers/fixture/tmp"));
        assert!(profile.get("writable_files").is_none());
        // An app that the system starts on request would run without the sandbox.
        assert_eq!(sent["rules"]["deny_app_launch"], true, "{sent}");
        // Refusing is the default, and the serialized default is explicit.
        assert_eq!(profile["landlock_fallback"], "refuse");
    }
}

/// A server that holds another start's descriptors could read its profile, or
/// keep its failure pipe open so that the start never succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn starts_at_the_same_moment_do_not_share_descriptors() {
    let rig = Rig::new("mcp-launch-descriptors");
    let mut servers = serde_json::Map::new();
    for index in 0..4 {
        servers.insert(format!("full-{index}"), rig.server("full", json!({})));
        servers.insert(
            format!("limited-{index}"),
            rig.server("folders_internet", json!({})),
        );
    }
    let names: Vec<_> = servers.keys().cloned().collect();
    let alone = rig.handler(json!({"alone": rig.server("full", json!({}))}));
    let expected = call(&alone, "alone").await["descriptors"].clone();
    for _ in 0..5 {
        let handler = Arc::new(rig.handler(Value::Object(servers.clone())));
        let mut calls = tokio::task::JoinSet::new();
        for name in names.clone() {
            let handler = Arc::clone(&handler);
            calls.spawn(async move { (call(&handler, &name).await["descriptors"].clone(), name) });
        }
        while let Some(result) = calls.join_next().await {
            let (descriptors, name) = result.unwrap();
            assert_eq!(descriptors, expected, "{name} inherited a descriptor");
        }
    }
}

/// The race above is too narrow to fail reliably, so also check one of its causes: an
/// ordinary start waits while a confined start makes its pipes, which macOS leaves
/// inheritable for a moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ordinary_start_waits_for_the_child_creation_lock() {
    let rig = Rig::new("mcp-launch-lock");
    let (held, is_held) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _lock = subc_os::child_spawn::creation_lock();
        held.send(()).unwrap();
        let _ = released.recv();
    });
    is_held.recv().unwrap();
    let handler = Arc::new(rig.handler(json!({"fixture": rig.server("full", json!({}))})));
    let metrics = Arc::clone(handler.metrics());
    let start = tokio::spawn(async move { call(&handler, "fixture").await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let early = metrics.snapshot()["spawns_total"].clone();
    drop(release);
    holder.join().unwrap();
    start.await.unwrap();
    assert_eq!(early, 0);
}

#[tokio::test]
async fn access_choices_are_ordered_and_name_a_missing_launcher() {
    let rig = Rig::new("mcp-choices-missing");
    let handler = rig.handler_on(
        json!({}),
        SandboxHost {
            launcher: Some(rig.path("absent")),
            ..rig.host()
        },
    );
    let expected = json!([
        {"access": "folders_internet", "available": false, "reason": "launcher_missing"},
        {"access": "folders_offline", "available": false, "reason": "launcher_missing"},
        {"access": "full", "available": true},
    ]);
    assert_eq!(json!(handler.access_choices().await), expected);
    // Known without a probe, so the first health report already has it.
    let metrics = handler.health().await.metrics.unwrap();
    assert_eq!(metrics["access_choices"], expected);
}

/// `folders_offline` depends only on the launcher's own answer on both systems.
fn offline_reason(
    choices: &[mcp_stdio_adapter::confinement::AccessChoice],
) -> Option<AccessReason> {
    let choice = choices
        .iter()
        .find(|choice| choice.access == Access::FoldersOffline)
        .unwrap();
    assert_eq!(choice.available, choice.reason.is_none());
    choice.reason
}

#[tokio::test]
async fn access_choices_are_remembered_until_a_start_disagrees() {
    let rig = Rig::new("mcp-choices-refresh");
    let mode = rig.path("fake.mode");
    std::fs::write(&mode, "run").unwrap();
    let handler = rig.handler(json!({"fixture": rig.server("folders_offline", json!({}))}));
    // A health report starts the check and doesn't wait for it.
    let first = handler.health().await.metrics.unwrap();
    assert!(first["access_choices"].is_null());
    assert_eq!(offline_reason(&handler.access_choices().await), None);

    std::fs::write(&mode, "answer:network_off_unenforceable").unwrap();
    assert_eq!(offline_reason(&handler.access_choices().await), None);

    let (_, reply) = refusal(&handler, "fixture").await;
    assert_eq!(reply["cause"], "access_unavailable");
    let mut reason = None;
    for _ in 0..200 {
        reason = offline_reason(&handler.access_choices().await);
        if reason.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(reason, Some(AccessReason::NetworkOffUnenforceable));

    // A start that works again corrects it back.
    std::fs::write(&mode, "run").unwrap();
    call(&handler, "fixture").await;
    for _ in 0..200 {
        reason = offline_reason(&handler.access_choices().await);
        if reason.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(reason, None);
}

/// Two copies of a server share its private temporary folder for as long as a
/// call still runs on the older one.
#[tokio::test]
async fn a_second_copy_leaves_the_temporary_files_of_the_first_alone() {
    use subc_client_rs::config::{ConfigStatus, ConfigView};

    let rig = Rig::new("mcp-launch-two-copies");
    let events = rig.path("events");
    let mut server = rig.server(
        "folders_internet",
        json!({
            "FAKE_LAUNCH_MODE": "run",
            "FIXTURE_MODE": "hang-calls",
            "FIXTURE_EVENTS_PATH": events,
        }),
    );
    let handler = Arc::new(rig.handler(json!({"fixture": server.clone()})));
    let running = tokio::spawn({
        let handler = Arc::clone(&handler);
        async move { outcome(&handler, "fixture").await }
    });
    let called = async {
        while !std::fs::read_to_string(&events).is_ok_and(|text| text.contains("tools/call")) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), called)
        .await
        .expect("the call must reach the server");
    let in_use = rig.path("data/servers/fixture/tmp/in-use");
    std::fs::write(&in_use, "by the first copy").unwrap();

    server["env"]["LEVEL"] = json!({"value": "new"});
    let view = ConfigView::new(
        1,
        json!({"servers": {"fixture": server}}),
        Default::default(),
        vec![],
        ConfigStatus::Active,
    );
    handler.config_apply(view).await.unwrap();
    assert_eq!(handler.metrics().snapshot()["children_live"], 2);
    assert!(in_use.exists(), "a running server lost its temporary files");
    running.abort();
}
