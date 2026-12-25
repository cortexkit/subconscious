//! The configured servers as rows of the app's Connectors page: what a row
//! says, who may read it, and when a watcher is told to read again.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use cortexkit_test_support::ScratchDir;
use mcp_stdio_adapter::{
    adapter::{AdapterHandler, CredentialResolutionError, CredentialResolver, LifecycleSettings},
    confinement::{AccessChoice, AccessReason, SandboxHost},
    registry::{parse_document, Access},
};
use serde_json::{json, Value};
use subc_client_rs::{
    async_trait,
    config::{ConfigStatus, ConfigView},
    HandlerOutcome, ModuleHandler, RouteBindRequest, RouteHandle,
};
use subc_protocol::{
    peer::{OperatorApp, RouteBindPeer},
    scope::{FederatedAttributes, FederatedPeerClass, ScopeAttributes, ScopeKind, ScopeStamp},
    BindIdentity, ErrorBody, Principal, RouteTarget,
};
use tokio::sync::Semaphore;

const LIST: &[u8] = br#"{"op":"connectors.list"}"#;
const LIST_AS_METHOD: &[u8] = br#"{"method":"connectors.list","params":{}}"#;
const WATCH: &[u8] = br#"{"op":"connectors.watch"}"#;
const DEVICE: &str = "0123456789abcdef0123456789abcdef";
const SECRET: &str = "planted-credential-value";

/// Gives every credential the same value, once the test lets it.
struct Vault {
    open: Semaphore,
}

impl Vault {
    fn open() -> Arc<Self> {
        Arc::new(Self {
            open: Semaphore::new(1),
        })
    }

    fn closed() -> Arc<Self> {
        Arc::new(Self {
            open: Semaphore::new(0),
        })
    }
}

#[async_trait]
impl CredentialResolver for Vault {
    async fn resolve(&self, id: &str) -> Result<String, CredentialResolutionError> {
        let _open = self.open.acquire().await.unwrap();
        if id == "apikey:missing" {
            return Err(CredentialResolutionError);
        }
        Ok(SECRET.to_string())
    }
}

fn fixture() -> &'static str {
    static WARM: std::sync::Once = std::sync::Once::new();
    // The first run of a freshly built program can take seconds on macOS. Pay
    // for that here, outside any start budget.
    WARM.call_once(|| {
        let _ = std::process::Command::new(env!("CARGO_BIN_EXE_fake-mcp-child"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
    env!("CARGO_BIN_EXE_fake-mcp-child")
}

fn choice(access: Access, reason: Option<AccessReason>) -> AccessChoice {
    AccessChoice {
        access,
        available: reason.is_none(),
        reason,
    }
}

fn choices(limited: Option<AccessReason>) -> Vec<AccessChoice> {
    vec![
        choice(Access::FoldersInternet, limited),
        choice(Access::FoldersOffline, limited),
        choice(Access::Full, None),
    ]
}

struct Rig {
    root: ScratchDir,
}

impl Rig {
    fn new(name: &str) -> Self {
        let root = ScratchDir::new(name);
        fs::create_dir(root.join("home")).unwrap();
        Self { root }
    }

    /// A computer with a launcher. Any file will do where nothing starts it.
    fn host(&self) -> SandboxHost {
        SandboxHost {
            launcher: Some(PathBuf::from(fixture())),
            homes: vec![self.root.join("home")],
            environment: Arc::new(|_: &str| None::<OsString>),
            cortexkit_folders: vec![self.root.join("home/.local/share/cortexkit")],
            runtime_folders: Vec::new(),
            connection_file: None,
            launch_report_budget: Duration::from_secs(30),
            runs_servers_as_the_person: false,
        }
    }

    fn handler_on(
        &self,
        servers: &Value,
        host: SandboxHost,
        vault: Arc<Vault>,
    ) -> Arc<AdapterHandler> {
        let (registry, _) = parse_document(
            Path::new("fixture-registry.jsonc"),
            &json!({ "servers": servers }).to_string(),
        )
        .unwrap();
        let handler = AdapterHandler::with_resolver_in_data_dir(
            registry,
            vault,
            LifecycleSettings {
                spawn_initialize_budget: Duration::from_secs(30),
                eviction_grace: Duration::ZERO,
                ..LifecycleSettings::default()
            },
            self.root.join("data"),
        )
        .with_sandbox_host(host)
        .with_watch_epoch(&"c".repeat(32));
        Arc::new(handler)
    }

    /// A handler on a computer where every Access choice works.
    fn handler(&self, servers: &Value) -> Arc<AdapterHandler> {
        let handler = self.handler_on(servers, self.host(), Vault::open());
        handler.remember_access_choices(choices(None));
        handler
    }
}

fn reserved(module: &str) -> Principal {
    Principal::Reserved {
        module_id: module.to_string(),
    }
}

fn bind_request(channel: u16, principal: Principal, harness: &str) -> RouteBindRequest {
    RouteBindRequest::new(
        RouteHandle::detached(channel, 1),
        RouteTarget::ManagementSurface {
            module_id: "mcp-stdio-adapter".to_string(),
        },
        BindIdentity::new(harness, "connectors-test"),
    )
    .with_principal(principal)
}

/// A route that may read the rows.
async fn reader(handler: &AdapterHandler) -> RouteHandle {
    let request = bind_request(1, reserved("cingulate"), "cingulate");
    handler.on_bind(&request).await;
    request.handle
}

fn response(outcome: HandlerOutcome) -> Vec<u8> {
    match outcome {
        HandlerOutcome::Response(body) => body,
        other => panic!("expected a reply, got {other:?}"),
    }
}

fn error(outcome: HandlerOutcome) -> ErrorBody {
    match outcome {
        HandlerOutcome::Error { code, message } => ErrorBody::new(code, message),
        HandlerOutcome::ErrorWithDetail {
            code,
            message,
            detail,
        } => ErrorBody {
            code,
            message,
            detail: Some(detail),
        },
        other => panic!("expected a refusal, got {other:?}"),
    }
}

async fn list(handler: &AdapterHandler) -> Value {
    let route = reader(handler).await;
    serde_json::from_slice(&response(handler.route_outcome_on(route, LIST).await)).unwrap()
}

/// `{"state": …, "reason": …}` of one server's row.
async fn status(handler: &AdapterHandler, server: &str) -> Value {
    let reply = list(handler).await;
    let rows = reply["rows"].as_array().unwrap();
    rows.iter().find(|row| row["name"] == server).unwrap()["status"].clone()
}

async fn call(handler: &AdapterHandler, server: &str, method: &str) -> HandlerOutcome {
    let request = json!({"server": server, "op": method, "payload": {"method": method}});
    handler.route_outcome(request.to_string().as_bytes()).await
}

async fn apply(handler: &AdapterHandler, servers: &Value) {
    let view = ConfigView::new(
        1,
        json!({ "servers": servers }),
        Default::default(),
        vec![],
        ConfigStatus::Active,
    );
    handler.config_apply(view).await.unwrap();
}

fn server(mode: &str) -> Value {
    json!({"command": fixture(), "env": {"FIXTURE_MODE": {"value": mode}}})
}

// ---- Samples ----

fn check_vector(name: &str, body: &[u8]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/connectors-local-mcp-v1")
        .join(name);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(&path, body).unwrap();
    } else {
        assert_eq!(
            String::from_utf8_lossy(body),
            String::from_utf8_lossy(&fs::read(&path).unwrap()),
            "bytes changed: {name}"
        );
    }
}

#[tokio::test]
async fn samples_match_handler_bytes() {
    check_vector("list-request.json", LIST);
    check_vector("list-request-method.json", LIST_AS_METHOD);
    check_vector("watch-request.json", WATCH);

    let rig = Rig::new("mcp-connector-samples");
    let handler = rig.handler(&json!({
        "issue-tracker": {
            "command": fixture(),
            "env": {
                "FIXTURE_MODE": {"value": "annotated"},
                "TRACKER_TOKEN": {"credential_ref": {"vault_ref": "apikey:issue-tracker"}},
            },
        },
        "notes": {
            "command": "example-notes-server",
            "access": "folders_internet",
            "folders": ["/Users/sam/Projects/notes", "/Users/sam/Projects/journal"],
        },
        "old-calendar": {
            "command": "example-calendar-server",
            "disabled": true,
        },
        "scratchpad": {
            "command": "example-scratchpad-server",
            "access": "folders_offline",
            "cwd": "/Users/sam/Projects/scratch",
        },
    }));
    response(call(&handler, "issue-tracker", "tools/list").await);
    let route = reader(&handler).await;
    let body = response(handler.route_outcome_on(route, LIST).await);
    check_vector("list.json", &body);
    assert_eq!(
        body,
        response(handler.route_outcome_on(route, LIST_AS_METHOD).await),
        "both request forms get the same reply"
    );
    let watch = serde_json::from_slice(WATCH).unwrap();
    let notice = handler
        .watch_connectors(route, &watch)
        .unwrap()
        .next()
        .await;
    check_vector("watch-notice.json", &notice);

    let empty = rig.handler(&json!({}));
    empty.remember_access_choices(choices(Some(AccessReason::BubblewrapMissing)));
    let route = reader(&empty).await;
    check_vector(
        "list-no-servers.json",
        &response(empty.route_outcome_on(route, LIST).await),
    );

    let windows = rig.handler_on(
        &json!({
            "issue-tracker": {
                "command": "example-tracker-server.exe",
                "cwd": r"C:\Users\sam\Projects\tracker",
            },
            "notes": {
                "command": "example-notes-server.exe",
                "access": "folders_internet",
                "folders": [r"C:\Users\sam\Projects\notes"],
            },
        }),
        SandboxHost {
            runs_servers_as_the_person: true,
            ..rig.host()
        },
        Vault::open(),
    );
    let route = reader(&windows).await;
    check_vector(
        "list-windows.json",
        &response(windows.route_outcome_on(route, LIST).await),
    );

    let stranger = bind_request(2, reserved("other-module"), "other-module");
    handler.on_bind(&stranger).await;
    let refusal = error(handler.route_outcome_on(stranger.handle, LIST).await);
    check_vector(
        "caller-refused.json",
        &serde_json::to_vec(&refusal).unwrap(),
    );
}

// ---- Status ----

#[tokio::test]
async fn a_server_is_ready_then_starting_then_running() {
    let rig = Rig::new("mcp-connector-start");
    let vault = Vault::closed();
    let mut tracker = server("normal");
    tracker["env"]["TOKEN"] = json!({"credential_ref": {"vault_ref": "apikey:tracker"}});
    let handler = rig.handler_on(&json!({ "tracker": tracker }), rig.host(), vault.clone());
    handler.remember_access_choices(choices(None));
    assert_eq!(status(&handler, "tracker").await, json!({"state": "ready"}));

    let start = tokio::spawn({
        let handler = Arc::clone(&handler);
        async move { call(&handler, "tracker", "tools/call").await }
    });
    // The start waits for the vault, and reading the rows doesn't wait for it.
    wait_for_status(&handler, "tracker", json!({"state": "starting"})).await;
    vault.open.add_permits(1);
    response(start.await.unwrap());
    assert_eq!(
        status(&handler, "tracker").await,
        json!({"state": "running"})
    );
}

async fn wait_for_status(handler: &AdapterHandler, server: &str, expected: Value) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let current = status(handler, server).await;
        if current == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{server}: {current}, not {expected}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_caller_that_gives_up_does_not_leave_the_server_starting() {
    let rig = Rig::new("mcp-connector-abandoned");
    let mut tracker = server("normal");
    tracker["env"]["TOKEN"] = json!({"credential_ref": {"vault_ref": "apikey:tracker"}});
    let handler = rig.handler_on(&json!({ "tracker": tracker }), rig.host(), Vault::closed());
    handler.remember_access_choices(choices(None));
    let start = tokio::spawn({
        let handler = Arc::clone(&handler);
        async move { call(&handler, "tracker", "tools/call").await }
    });
    wait_for_status(&handler, "tracker", json!({"state": "starting"})).await;
    start.abort();
    wait_for_status(&handler, "tracker", json!({"state": "ready"})).await;
}

#[tokio::test]
async fn failed_starts_name_the_adapters_own_cause() {
    let rig = Rig::new("mcp-connector-failed");
    let mut unresolved = server("normal");
    unresolved["env"]["TOKEN"] = json!({"credential_ref": {"vault_ref": "apikey:missing"}});
    let handler = rig.handler(&json!({
        "bad-command": {"command": rig.root.join("no-such-program")},
        "bad-handshake": server("initialize-error"),
        "bad-credential": unresolved,
        "quits-early": server("early-exit"),
    }));
    for (server, reason) in [
        ("bad-command", "exec"),
        ("bad-handshake", "initialize_timeout"),
        ("bad-credential", "credential_resolution"),
        ("quits-early", "early_exit"),
    ] {
        error(call(&handler, server, "tools/call").await);
        assert_eq!(
            status(&handler, server).await,
            json!({"state": "failed", "reason": reason}),
            "{server}"
        );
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

#[tokio::test]
async fn a_server_that_ends_between_calls_is_noticed_without_another_call() {
    let rig = Rig::new("mcp-connector-idle-exit");
    let handler = rig.handler(&json!({"quitter": server("answer-once")}));
    response(call(&handler, "quitter", "tools/call").await);
    wait_for_status(
        &handler,
        "quitter",
        json!({"state": "failed", "reason": "early_exit"}),
    )
    .await;
    wait_for_no_children(&handler).await;
    // The next call starts it again, as before.
    response(call(&handler, "quitter", "tools/call").await);
}

#[tokio::test]
async fn an_idle_stop_leaves_the_server_ready() {
    let rig = Rig::new("mcp-connector-idle-stop");
    let mut short_lived = server("normal");
    short_lived["idle_ttl_ms"] = json!(50);
    let handler = rig.handler(&json!({ "short-lived": short_lived }));
    response(call(&handler, "short-lived", "tools/call").await);
    wait_for_status(&handler, "short-lived", json!({"state": "ready"})).await;
}

#[tokio::test]
async fn settings_alone_settle_some_refusals() {
    let rig = Rig::new("mcp-connector-settled");
    let servers = json!({
        "disabled": {"command": "unused", "disabled": true, "access": "folders_offline"},
        "homeless": {"command": "unused", "access": "folders_internet", "cwd": "/somewhere"},
        "limited": {"command": "unused", "access": "folders_internet", "folders": ["/a"]},
        "open": {"command": "unused"},
    });
    let handler = rig.handler(&servers);
    assert_eq!(
        status(&handler, "disabled").await,
        json!({"state": "disabled"})
    );
    assert_eq!(
        status(&handler, "homeless").await,
        json!({"state": "refused", "reason": "cwd_outside_folders"})
    );
    assert_eq!(status(&handler, "limited").await, json!({"state": "ready"}));

    handler.remember_access_choices(choices(Some(AccessReason::UserNamespacesBlocked)));
    assert_eq!(
        status(&handler, "limited").await,
        json!({"state": "refused", "reason": "access_unavailable"})
    );
    assert_eq!(status(&handler, "open").await, json!({"state": "ready"}));
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 0);
}

#[tokio::test]
async fn windows_refuses_a_limited_access_and_still_shows_it() {
    let rig = Rig::new("mcp-connector-windows");
    let handler = rig.handler_on(
        &json!({"notes": {
            "command": "unused", "access": "folders_offline", "folders": [r"D:\notes"],
        }}),
        SandboxHost {
            runs_servers_as_the_person: true,
            ..rig.host()
        },
        Vault::open(),
    );
    let reply = list(&handler).await;
    assert_eq!(
        reply["rows"][0]["status"],
        json!({"state": "refused", "reason": "access_unavailable"})
    );
    assert_eq!(
        reply["rows"][0]["access"],
        json!({"effective": "folders_offline", "folders": [r"D:\notes"], "working_folder": r"D:\notes"})
    );
    assert_eq!(
        reply["access_choices"],
        json!([
            {"access": "folders_internet", "available": false, "reason": "windows_runs_as_you"},
            {"access": "folders_offline", "available": false, "reason": "windows_runs_as_you"},
            {"access": "full", "available": true},
        ])
    );
}

/// Starts that a stand-in launcher answers in different ways.
#[cfg(unix)]
mod launcher {
    use super::*;

    fn limited(rig: &Rig, mode: &str) -> Value {
        let folder = rig.root.join("selected");
        fs::create_dir_all(&folder).unwrap();
        json!({
            "command": fixture(),
            "access": "folders_internet",
            "folders": [folder],
            "env": {"FAKE_LAUNCH_MODE": {"value": mode}},
        })
    }

    fn with_launcher(rig: &Rig) -> SandboxHost {
        let launcher = rig.root.join("fake");
        if !launcher.exists() {
            std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_fake-sandbox-launch"), &launcher)
                .unwrap();
            let _ = std::process::Command::new(&launcher)
                .stderr(std::process::Stdio::null())
                .status();
        }
        SandboxHost {
            launcher: Some(launcher),
            ..rig.host()
        }
    }

    #[tokio::test]
    async fn refused_starts_name_the_refusal_until_one_succeeds() {
        let rig = Rig::new("mcp-connector-refused");
        let mut outside = limited(&rig, "run");
        outside["cwd"] = json!(rig.root.join("home"));
        let handler = rig.handler_on(
            &json!({
                "confined": limited(&rig, "run"),
                "outside": outside,
                "unsupported": limited(&rig, "answer:user_namespaces_blocked"),
                "broken": limited(&rig, "answer:rule_rejected"),
                "bad-program": limited(&rig, "answer:target_exec_failed"),
            }),
            with_launcher(&rig),
            Vault::open(),
        );
        handler.remember_access_choices(choices(None));
        response(call(&handler, "confined", "tools/call").await);
        assert_eq!(
            status(&handler, "confined").await,
            json!({"state": "running"})
        );
        for (server, state, reason) in [
            ("outside", "refused", "cwd_outside_folders"),
            ("broken", "refused", "sandbox_failed"),
            // The sandbox worked; the command is what's wrong.
            ("bad-program", "failed", "exec"),
            // Last, because this answer makes the adapter check the computer
            // again. A test computer that really can't confine a server would
            // then show every limited one as refused.
            ("unsupported", "refused", "access_unavailable"),
        ] {
            error(call(&handler, server, "tools/call").await);
            assert_eq!(
                status(&handler, server).await,
                json!({"state": state, "reason": reason}),
                "{server}"
            );
        }
    }

    #[tokio::test]
    async fn a_missing_launcher_refuses_until_it_is_installed() {
        let rig = Rig::new("mcp-connector-no-launcher");
        let host = with_launcher(&rig);
        let launcher = host.launcher.clone().unwrap();
        let aside = rig.root.join("aside");
        fs::rename(&launcher, &aside).unwrap();
        let handler = rig.handler_on(&json!({"notes": limited(&rig, "run")}), host, Vault::open());
        handler.remember_access_choices(choices(None));
        let refused = json!({"state": "refused", "reason": "launcher_missing"});
        assert_eq!(status(&handler, "notes").await, refused);
        error(call(&handler, "notes", "tools/call").await);
        assert_eq!(status(&handler, "notes").await, refused);
        fs::rename(&aside, &launcher).unwrap();
        assert_eq!(status(&handler, "notes").await, json!({"state": "ready"}));
    }

    /// The launcher here never answers the check, so it takes several seconds.
    #[tokio::test]
    async fn a_slow_first_check_is_left_out_and_announced_when_it_ends() {
        let rig = Rig::new("mcp-connector-slow-check");
        fs::write(rig.root.join("fake.mode"), "hang").unwrap();
        fs::create_dir_all(rig.root.join("selected")).unwrap();
        // Not run beforehand like the other launchers: it would hang.
        let launcher = rig.root.join("fake");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_fake-sandbox-launch"), &launcher).unwrap();
        let host = SandboxHost {
            launcher: Some(launcher),
            ..rig.host()
        };
        let handler = rig.handler_on(&json!({"notes": limited(&rig, "run")}), host, Vault::open());
        let asked = Instant::now();
        let reply = list(&handler).await;
        let waited = asked.elapsed();
        assert!(reply.get("access_choices").is_none(), "{reply}");
        assert_eq!(reply["rows"][0]["status"], json!({"state": "ready"}));
        assert!(
            (Duration::from_millis(1900)..Duration::from_secs(4)).contains(&waited),
            "{waited:?}"
        );

        let route = reader(&handler).await;
        let request = serde_json::from_slice(WATCH).unwrap();
        let mut watch = handler.watch_connectors(route, &request).unwrap();
        let first = notice(&mut watch).await;
        let known = notice(&mut watch).await;
        assert_ne!(first["version"], known["version"]);
        let reply = list(&handler).await;
        assert_eq!(reply["version"], known["version"]);
        assert_eq!(reply["access_choices"][0]["available"], false);
        assert_eq!(handler.metrics().snapshot()["spawns_total"], 0);
    }
}

// ---- What the tools can do ----

#[tokio::test]
async fn tools_are_counted_only_from_a_complete_annotated_list() {
    let rig = Rig::new("mcp-connector-tools");
    let mut uncached = server("annotated");
    uncached["cache_tools_list"] = json!(false);
    let handler = rig.handler(&json!({
        "annotated": server("annotated"),
        "silent": server("normal"),
        "paged": server("paginated"),
        "uncached": uncached,
    }));
    let can = |reply: &Value| -> Vec<Value> {
        let rows = reply["rows"].as_array().unwrap();
        rows.iter()
            .map(|row| row.get("can").cloned().unwrap_or(Value::Null))
            .collect()
    };
    assert_eq!(can(&list(&handler).await), vec![Value::Null; 4]);
    for server in ["annotated", "silent", "paged", "uncached"] {
        response(call(&handler, server, "tools/list").await);
    }
    assert_eq!(
        can(&list(&handler).await),
        [
            json!({"reads": 2, "writes": 1, "highestRisk": "destructive"}),
            Value::Null,
            Value::Null,
            Value::Null,
        ]
    );
}

// ---- Version ----

#[tokio::test]
async fn the_version_names_the_facts() {
    let rig = Rig::new("mcp-connector-version");
    let base = json!({"notes": {
        "command": "unused", "access": "folders_internet", "folders": ["/a", "/b"],
    }});
    let version = |servers: Value| {
        let handler = rig.handler(&servers);
        async move { list(&handler).await["version"].clone() }
    };
    let first = version(base.clone()).await;
    assert_eq!(first, version(base.clone()).await, "a restart changed it");

    // A row says nothing about these, so they aren't a change to it.
    let mut unseen = base.clone();
    unseen["notes"]["args"] = json!(["--verbose"]);
    unseen["notes"]["env"] = json!({"MODE": {"value": "x"}});
    assert_eq!(first, version(unseen).await);

    let mut seen = vec![first];
    for (field, value) in [
        ("disabled", json!(true)),
        ("access", json!("folders_offline")),
        ("folders", json!(["/a"])),
        ("cwd", json!("/a/inner")),
        (
            "env",
            json!({"TOKEN": {"credential_ref": {"vault_ref": "apikey:x"}}}),
        ),
    ] {
        let mut changed = base.clone();
        changed["notes"][field] = value;
        let version = version(changed).await;
        assert!(!seen.contains(&version), "{field} kept the version");
        seen.push(version);
    }
    let mut added = base.clone();
    added["other"] = json!({"command": "unused"});
    let version = version(added).await;
    assert!(!seen.contains(&version), "a new server kept the version");
}

#[tokio::test]
async fn the_version_follows_the_status_and_the_choices() {
    let rig = Rig::new("mcp-connector-version-live");
    let handler = rig.handler(&json!({"tracker": server("annotated")}));
    let ready = list(&handler).await["version"].clone();
    response(call(&handler, "tracker", "tools/call").await);
    let running = list(&handler).await["version"].clone();
    response(call(&handler, "tracker", "tools/list").await);
    let counted = list(&handler).await["version"].clone();
    handler.remember_access_choices(choices(Some(AccessReason::LandlockUnavailable)));
    let limited = list(&handler).await["version"].clone();
    let mut versions = vec![ready, running, counted, limited];
    versions.dedup();
    assert_eq!(versions.len(), 4);
}

// ---- Watch ----

async fn notice(watch: &mut mcp_stdio_adapter::adapter::ConnectorsWatch<'_>) -> Value {
    let notice = tokio::time::timeout(Duration::from_secs(40), watch.next())
        .await
        .expect("a notice must come");
    serde_json::from_slice(&notice).unwrap()
}

async fn assert_quiet(watch: &mut mcp_stdio_adapter::adapter::ConnectorsWatch<'_>) {
    let extra = tokio::time::timeout(Duration::from_millis(1500), watch.next()).await;
    assert!(
        extra.is_err(),
        "{}",
        String::from_utf8_lossy(&extra.unwrap())
    );
}

#[tokio::test]
async fn a_settings_edit_reaches_a_watcher_once() {
    let rig = Rig::new("mcp-connector-watch");
    let before = json!({"notes": {"command": "unused"}, "other": {"command": "unused"}});
    let handler = rig.handler(&before);
    let route = reader(&handler).await;
    let request = serde_json::from_slice(WATCH).unwrap();
    let mut watch = handler.watch_connectors(route, &request).unwrap();
    let opened = notice(&mut watch).await;
    assert_eq!(opened["seq"], 1);
    assert_eq!(opened["version"], list(&handler).await["version"]);
    assert_quiet(&mut watch).await;

    let after = json!({"notes": {"command": "unused", "disabled": true}});
    apply(&handler, &after).await;
    let edited = notice(&mut watch).await;
    assert_eq!(
        edited,
        json!({
            "epoch": "c".repeat(32),
            "kind": "changed",
            "seq": 2,
            "version": list(&handler).await["version"],
        })
    );
    assert_quiet(&mut watch).await;

    // The same settings again, and a change no row shows, are not news.
    apply(&handler, &after).await;
    let mut unseen = after.clone();
    unseen["notes"]["args"] = json!(["--other"]);
    apply(&handler, &unseen).await;
    assert_quiet(&mut watch).await;
}

#[tokio::test]
async fn status_and_choices_reach_a_watcher() {
    let rig = Rig::new("mcp-connector-watch-status");
    let handler = rig.handler(&json!({"tracker": server("normal")}));
    let route = reader(&handler).await;
    let request = serde_json::from_slice(WATCH).unwrap();
    let mut watch = handler.watch_connectors(route, &request).unwrap();
    notice(&mut watch).await;

    response(call(&handler, "tracker", "tools/call").await);
    let mut version = list(&handler).await["version"].clone();
    // A slow start can be announced as starting first.
    while notice(&mut watch).await["version"] != version {}
    assert_quiet(&mut watch).await;

    // A burst: only the end of it is worth reading.
    for reason in [
        AccessReason::LauncherMissing,
        AccessReason::BubblewrapMissing,
        AccessReason::LandlockUnavailable,
    ] {
        handler.remember_access_choices(choices(Some(reason)));
    }
    version = list(&handler).await["version"].clone();
    assert_eq!(notice(&mut watch).await["version"], version);
    assert_quiet(&mut watch).await;
}

// ---- Who may read ----

fn federated(kind: FederatedPeerClass) -> ScopeStamp {
    let facts = FederatedAttributes::new(
        kind,
        DEVICE.to_string(),
        "pairing-1".to_string(),
        "Example Phone".to_string(),
    );
    ScopeStamp::new(
        reserved("callosum"),
        format!("fed-base:{DEVICE}:pairing-1"),
        1,
        ScopeKind::Federated,
    )
    .with_attributes(ScopeAttributes::new().with_federated(Some(facts)))
}

fn from_app(app: &str) -> RouteBindPeer {
    RouteBindPeer::new().with_operator_app(Some(OperatorApp::new(app, 4242)))
}

/// Binds the route and says whether both operations admit it. A route that is
/// refused by one must be refused by the other.
async fn admitted(handler: &AdapterHandler, request: &RouteBindRequest) -> bool {
    handler.on_bind(request).await;
    let listed = handler.route_outcome_on(request.handle, LIST).await;
    let watch = serde_json::from_slice(WATCH).unwrap();
    let watched = handler.watch_connectors(request.handle, &watch);
    let admitted = matches!(listed, HandlerOutcome::Response(_));
    assert_eq!(admitted, watched.is_ok());
    if let Err(refusal) = watched {
        assert_eq!(error(listed).code, "not admitted");
        assert_eq!(error(refusal).code, "not admitted");
    }
    admitted
}

#[tokio::test]
async fn only_the_desktop_app_the_phone_and_cingulate_are_admitted() {
    let rig = Rig::new("mcp-connector-callers");
    let handler = rig.handler(&json!({"notes": {"command": "unused"}}));
    let phone = format!("fed-phone:{DEVICE}");
    let direct = || bind_request(9, Principal::Direct, "alfonso-desktop");
    let callosum = |harness: &str| bind_request(9, reserved("callosum"), harness);

    for (who, request) in [
        (
            "desktop app",
            direct().with_peer(from_app("alfonso-desktop")),
        ),
        ("phone", callosum(&phone)),
        (
            "cingulate",
            bind_request(9, reserved("cingulate"), "cingulate"),
        ),
    ] {
        assert!(admitted(&handler, &request).await, "{who}");
        handler.on_route_gone(&request.handle).await;
        let gone = handler.route_outcome_on(request.handle, LIST).await;
        assert_eq!(error(gone).code, "not admitted", "{who} after its route");
    }

    let stamped = |request: RouteBindRequest, class| request.with_scope(federated(class));
    for (who, request) in [
        ("another app", direct().with_peer(from_app("other-app"))),
        (
            "phone under a federated scope",
            stamped(callosum(&phone), FederatedPeerClass::Phone),
        ),
        ("simulator", callosum(&format!("fed-sim:{DEVICE}"))),
        (
            "paired computer",
            callosum(&format!("fed-computer:{DEVICE}")),
        ),
        ("callosum itself", callosum("callosum-self")),
        ("phone without a device", callosum("fed-phone:")),
        (
            "phone harness from another module",
            bind_request(9, reserved("other-module"), &phone),
        ),
        (
            "unverified caller with the phone's harness",
            bind_request(9, Principal::Unverified, &phone),
        ),
        ("plexus", bind_request(9, reserved("plexus"), "plexus")),
        (
            "desktop app under a scope",
            stamped(
                direct().with_peer(from_app("alfonso-desktop")),
                FederatedPeerClass::App,
            ),
        ),
        (
            "cingulate under a scope",
            stamped(
                bind_request(9, reserved("cingulate"), "cingulate"),
                FederatedPeerClass::Computer,
            ),
        ),
    ] {
        // A development build admits any local program, whatever app it is.
        if who == "another app" && cfg!(feature = "dev-connectors-direct") {
            continue;
        }
        assert!(!admitted(&handler, &request).await, "{who}");
        handler.on_route_gone(&request.handle).await;
    }

    assert_eq!(
        admitted(&handler, &direct()).await,
        cfg!(feature = "dev-connectors-direct"),
        "a plain local program"
    );
}

/// Federated stamps must not change what paired computers can do with tools.
#[tokio::test]
async fn tool_routes_do_not_look_at_the_caller() {
    let rig = Rig::new("mcp-connector-tool-routes");
    let handler = rig.handler(&json!({"tracker": server("normal")}));
    let request = bind_request(9, reserved("callosum"), &format!("fed-computer:{DEVICE}"));
    handler.on_bind(&request).await;
    let tools = br#"{"op":"tools/list","payload":{"method":"tools/list"},"server":"tracker"}"#;
    response(handler.route_outcome_on(request.handle, tools).await);
}

#[tokio::test]
async fn requests_with_anything_else_in_them_are_refused() {
    let rig = Rig::new("mcp-connector-requests");
    let handler = rig.handler(&json!({}));
    let route = reader(&handler).await;
    for request in [
        json!({"op": "connectors.list", "params": {}}),
        json!({"op": "connectors.list", "server": "notes"}),
        json!({"method": "connectors.list"}),
        json!({"method": "connectors.list", "params": {"kind": "mcp_server"}}),
        json!({"method": "connectors.list", "op": "connectors.list", "params": {}}),
    ] {
        let refusal = error(
            handler
                .route_outcome_on(route, request.to_string().as_bytes())
                .await,
        );
        assert_eq!(refusal.code, "invalid_params", "{request}");
        assert_eq!(refusal.detail, Some(json!({"field": "params"})));
    }
}

// ---- Privacy ----

#[tokio::test]
async fn no_reply_carries_a_command_argument_value_or_server_output() {
    let rig = Rig::new("mcp-connector-private");
    let mut servers = json!({
        "running": server("annotated"),
        "failed": server("initialize-error"),
        "ready": server("normal"),
    });
    for (name, server) in servers.as_object_mut().unwrap() {
        server["args"] = json!(["--token", format!("planted-argument-{name}")]);
        server["env"]["PLANTED_NAME"] = json!({"value": "planted-literal-value"});
        server["env"]["TOKEN"] = json!({"credential_ref": {"vault_ref": "apikey:visible-id"}});
    }
    let handler = rig.handler(&servers);
    response(call(&handler, "running", "tools/list").await);
    error(call(&handler, "failed", "tools/list").await);

    let route = reader(&handler).await;
    let listed = response(handler.route_outcome_on(route, LIST).await);
    let watch = serde_json::from_slice(WATCH).unwrap();
    let noticed = handler
        .watch_connectors(route, &watch)
        .unwrap()
        .next()
        .await;
    let told = format!(
        "{}{}",
        String::from_utf8(listed).unwrap(),
        String::from_utf8(noticed).unwrap()
    );
    assert!(told.contains("apikey:visible-id"));
    for private in [
        "planted-argument",
        "--token",
        "planted-literal-value",
        "PLANTED_NAME",
        SECRET,
        "FIXTURE_MODE",
        "fake-mcp-child",
        "delete_issue",
        "invalid",
    ] {
        assert!(!told.contains(private), "{private} is in {told}");
    }
}
