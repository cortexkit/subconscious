//! Servers with limited Access, confined by the real sandbox launcher.
//!
//! The launcher is this crate's `ck-sandbox-launch`, the program setup installs
//! beside the adapter. Where the kernel can't confine a process the tests print
//! why and pass; set `CORTEXKIT_REQUIRE_SANDBOX=1` to make that a failure.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::{
    ffi::OsString,
    net::TcpListener,
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use mcp_stdio_adapter::{
    adapter::{AdapterHandler, CredentialResolutionError, CredentialResolver, LifecycleSettings},
    confinement::SandboxHost,
    registry::parse_document,
};
use serde_json::{json, Value};
use subc_client_rs::{
    async_trait,
    config::{ConfigStatus, ConfigView},
    HandlerOutcome, ModuleHandler,
};

const LAUNCHER: &str = env!("CARGO_BIN_EXE_ck-sandbox-launch");
const LIMITED: [&str; 2] = ["folders_internet", "folders_offline"];

/// Whether this computer can confine a server. Both limited choices need the
/// same support on Linux, so one answer covers every test here.
fn can_confine() -> bool {
    let probed = cortexkit_sandbox::probe(Path::new(LAUNCHER));
    let Err(reason) = probed.network_on.and(probed.network_off) else {
        return true;
    };
    assert!(
        std::env::var_os("CORTEXKIT_REQUIRE_SANDBOX").is_none_or(|value| value != "1"),
        "this computer must confine servers and can't: {reason}"
    );
    println!("SKIPPED: this computer can't confine a server: {reason}");
    false
}

struct NoCredentials;

#[async_trait]
impl CredentialResolver for NoCredentials {
    async fn resolve(&self, _: &str) -> Result<String, CredentialResolutionError> {
        Err(CredentialResolutionError)
    }
}

/// A person's folders with keys, sign-ins and CortexKit data in them.
struct Rig {
    _root: cortexkit_test_support::ScratchDir,
    real_root: PathBuf,
    /// A short link to the same folder. A Unix socket's path has room for about
    /// 100 bytes, and a test folder can use nearly all of them. Connecting
    /// through a link also shows that the rules follow the real file.
    link: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.link);
    }
}

/// A new link to `folder`, directly in the system's temp folder. Only the link
/// is there; every file of the test stays in its own scratch folder.
fn short_link(folder: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let link = std::env::temp_dir().join(format!(
        "mc{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(folder, &link).unwrap();
    link
}

impl Rig {
    fn new() -> Self {
        let root = cortexkit_test_support::ScratchDir::new("mcp-confined");
        let real_root = root.path().canonicalize().unwrap();
        let rig = Self {
            _root: root,
            link: short_link(&real_root),
            real_root,
        };
        rig.fill();
        rig
    }

    fn fill(&self) {
        for folder in [
            "selected",
            "neighbour",
            "agent",
            "h/.npm",
            "h/.gnupg",
            "h/.local/share/cortexkit/run",
        ] {
            std::fs::create_dir_all(self.path(folder)).unwrap();
        }
        for file in [
            "neighbour/open.txt",
            "h/open.txt",
            "h/.ssh/id_ed25519",
            "h/.netrc",
            "h/.cargo/credentials.toml",
            "h/.config/gh/hosts.yml",
            "h/.config/cortexkit/subc.jsonc",
            "h/.local/share/cortexkit/other/store.db",
            "h/.local/share/cortexkit/mcp-stdio-adapter/servers/second/tmp/secret",
        ] {
            self.write(file);
        }
        // The adapter keeps its server folders private and refuses others.
        let servers = "h/.local/share/cortexkit/mcp-stdio-adapter/servers";
        std::fs::set_permissions(
            self.path(servers),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.real_root.join(name)
    }

    fn listen(&self, name: &str) -> UnixListener {
        UnixListener::bind(self.link.join(name)).unwrap()
    }

    fn write(&self, name: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "original").unwrap();
    }

    fn unchanged(&self, name: &str) -> bool {
        std::fs::read(self.path(name)).is_ok_and(|text| text == b"original")
    }

    fn server(&self, access: &str) -> Value {
        json!({
            "command": env!("CARGO_BIN_EXE_fake-mcp-child"),
            "access": access,
            "folders": [self.path("selected")],
            "env": {"HOME": {"value": self.path("h")}},
        })
    }

    fn handler(&self, server: Value) -> AdapterHandler {
        self.handler_with(server, Vec::new())
    }

    fn handler_with(&self, server: Value, runtime_folders: Vec<PathBuf>) -> AdapterHandler {
        let (registry, _) = parse_document(
            Path::new("fixture-registry.jsonc"),
            &json!({"servers": {"fixture": server}}).to_string(),
        )
        .unwrap();
        let agent = self.path("agent/ssh.sock");
        let data = self.path("h/.local/share/cortexkit");
        AdapterHandler::with_resolver_in_data_dir(
            registry,
            Arc::new(NoCredentials),
            LifecycleSettings {
                eviction_grace: Duration::from_millis(200),
                ..LifecycleSettings::default()
            },
            data.join("mcp-stdio-adapter"),
        )
        .with_sandbox_host(SandboxHost {
            launcher: Some(PathBuf::from(LAUNCHER)),
            homes: vec![self.path("h")],
            environment: Arc::new(move |name: &str| {
                (name == "SSH_AUTH_SOCK").then(|| OsString::from(&agent))
            }),
            cortexkit_folders: vec![data],
            runtime_folders,
            connection_file: Some(self.path("agent/connection.json")),
            launch_report_budget: Duration::from_secs(60),
            runs_servers_as_the_person: false,
        })
    }
}

async fn call(handler: &AdapterHandler, params: Value) -> Value {
    let body = json!({
        "server": "fixture",
        "op": "tools/call",
        "payload": {"method": "tools/call", "params": params},
    });
    match handler.route_outcome(body.to_string().as_bytes()).await {
        HandlerOutcome::Response(body) => {
            serde_json::from_slice::<Value>(&body).unwrap()["payload"].clone()
        }
        other => panic!("the confined server must answer: {other:?}"),
    }
}

/// Ask the confined server to try something, and return whether it worked.
async fn allowed(handler: &AdapterHandler, kind: &str, target: impl AsRef<Path>) -> bool {
    let target = target.as_ref();
    let reply = call(
        handler,
        json!({"attempt": {"kind": kind, "path": target, "address": target}}),
    )
    .await;
    reply["allowed"]
        .as_bool()
        .unwrap_or_else(|| panic!("no answer to {kind} {}: {reply}", target.display()))
}

#[tokio::test]
async fn a_confined_server_writes_only_to_its_own_places() {
    if !can_confine() {
        return;
    }
    let rig = Rig::new();
    for access in LIMITED {
        let handler = rig.handler(rig.server(access));
        let started = call(&handler, json!({})).await;
        let temporary = PathBuf::from(started["environment"]["TMPDIR"].as_str().unwrap());
        for place in [rig.path("selected"), temporary, rig.path("h/.npm")] {
            let file = place.join(access);
            assert!(
                allowed(&handler, "write", &file).await,
                "{access}: {}",
                file.display()
            );
            assert!(allowed(&handler, "read", &file).await, "{access}");
            assert!(file.exists(), "{access}: the write went somewhere else");
        }
        for file in [
            "beside.txt",
            "neighbour/new.txt",
            "neighbour/open.txt",
            "h/new.txt",
            "h/.ssh/authorized_keys",
            "h/.local/share/cortexkit/run/new",
        ] {
            assert!(
                !allowed(&handler, "write", rig.path(file)).await,
                "{access} wrote {file}"
            );
        }
        assert!(rig.unchanged("neighbour/open.txt"));
        assert!(!rig.path("beside.txt").exists());
        // Reading stays open outside the private places.
        for file in ["neighbour/open.txt", "h/open.txt"] {
            assert!(
                allowed(&handler, "read", rig.path(file)).await,
                "{access}: {file}"
            );
        }
    }
}

#[tokio::test]
async fn a_confined_server_cannot_read_keys_or_cortexkit_data() {
    if !can_confine() {
        return;
    }
    let rig = Rig::new();
    rig.write("agent/connection.json");
    for access in LIMITED {
        let handler = rig.handler(rig.server(access));
        for file in [
            "h/.ssh/id_ed25519",
            "h/.netrc",
            "h/.cargo/credentials.toml",
            "h/.config/gh/hosts.yml",
            "h/.config/cortexkit/subc.jsonc",
            "h/.local/share/cortexkit/other/store.db",
            "h/.local/share/cortexkit/mcp-stdio-adapter/servers/second/tmp/secret",
            "agent/connection.json",
        ] {
            assert!(
                !allowed(&handler, "read", rig.path(file)).await,
                "{access} read {file}"
            );
            assert!(
                !allowed(&handler, "write", rig.path(file)).await,
                "{access} wrote {file}"
            );
            assert!(rig.unchanged(file), "{access} changed {file}");
        }
    }
}

/// On a computer with systemd, the person who signed in has a folder in /run/user,
/// with sockets of the session and CortexKit's own connection file.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_server_starts_for_a_signed_in_person_and_sees_nothing_of_the_session() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if !can_confine() {
        return;
    }
    let rig = Rig::new();
    let user = std::fs::metadata(rig.path("h")).unwrap().uid();
    let session = PathBuf::from(format!("/run/user/{user}"));
    if !session.is_dir() {
        // Only root can make this folder. CI does, before it runs these tests.
        assert!(
            std::env::var_os("CORTEXKIT_REQUIRE_SANDBOX").is_none_or(|value| value != "1"),
            "{} has to be there for this test",
            session.display()
        );
        println!("SKIPPED: this person has no folder in /run/user");
        return;
    }
    // A second one, for a computer where XDG_RUNTIME_DIR names another folder.
    let named = rig.path("runtime");
    std::fs::create_dir(&named).unwrap();
    std::fs::set_permissions(&named, std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = session.join(format!("cortexkit-test-{}.json", std::process::id()));
    std::fs::write(&file, b"original").unwrap();
    std::fs::write(named.join("connection.json"), b"original").unwrap();

    for folders in [vec![session.clone()], vec![named.clone(), session.clone()]] {
        for access in LIMITED {
            let handler = rig.handler_with(rig.server(access), folders.clone());
            let started = call(&handler, json!({})).await;
            assert!(started["environment"].is_object(), "{access}: {started}");
            for closed in [&file, &named.join("connection.json")] {
                let secret = folders.iter().any(|folder| closed.starts_with(folder));
                assert!(
                    !(secret && allowed(&handler, "read", closed).await),
                    "{access} read {}",
                    closed.display()
                );
            }
        }
    }
    std::fs::remove_file(&file).unwrap();
}

/// The person can sign in somewhere while the server keeps running.
#[tokio::test]
async fn private_files_created_after_the_start_are_unreadable_too() {
    if !can_confine() {
        return;
    }
    let rig = Rig::new();
    for access in LIMITED {
        let handler = rig.handler(rig.server(access));
        call(&handler, json!({})).await;
        let later = [
            // Neither the file nor its folder existed.
            "h/.aws/credentials",
            "h/.kube/config",
            "h/.codex/auth.json",
            // The folder existed and the file did not.
            "h/.npmrc",
            "h/.claude.json",
            "h/.cargo/credentials",
            "h/.config/op/config",
            "h/Library/Application Support/Google/Chrome/Default/Cookies",
        ];
        for file in later {
            rig.write(file);
            assert!(
                !allowed(&handler, "read", rig.path(file)).await,
                "{access} read {file}"
            );
        }
        for file in later {
            std::fs::remove_file(rig.path(file)).unwrap();
        }
        for folder in ["h/.aws", "h/.kube", "h/.codex", "h/.config/op", "h/Library"] {
            std::fs::remove_dir_all(rig.path(folder)).unwrap();
        }
    }
}

#[tokio::test]
async fn a_confined_server_cannot_connect_to_agents_or_the_daemon() {
    if !can_confine() {
        return;
    }
    let rig = Rig::new();
    let denied = [
        "agent/ssh.sock",
        "h/.gnupg/S.gpg-agent",
        "h/.gnupg/own-name",
        "h/.local/share/cortexkit/run/subc.sock",
        "h/.local/share/cortexkit/run/other",
    ];
    let mut listeners: Vec<_> = denied.iter().map(|name| rig.listen(name)).collect();
    // An ordinary socket shows that a refusal above comes from its own rule.
    listeners.push(rig.listen("selected/own.sock"));
    for access in LIMITED {
        let handler = rig.handler(rig.server(access));
        for name in denied {
            assert!(
                !allowed(&handler, "connect_unix", rig.link.join(name)).await,
                "{access} connected to {name}"
            );
        }
        // On macOS, switching the network off covers every Unix socket.
        let ordinary = allowed(&handler, "connect_unix", rig.link.join("selected/own.sock")).await;
        if access == "folders_internet" || cfg!(target_os = "linux") {
            assert!(ordinary, "{access} can't use its own socket");
        }
    }
}

/// CortexKit's runtime folder is denied as a whole on both systems. On macOS
/// the agents' socket names are denied as well before they exist; on Linux an
/// agent socket outside that folder can only be hidden once it exists.
#[tokio::test]
async fn sockets_created_after_the_start_are_refused_too() {
    if !can_confine() {
        return;
    }
    let rig = Rig::new();
    let handler = rig.handler(rig.server("folders_internet"));
    call(&handler, json!({})).await;
    let mut denied = vec![
        "h/.local/share/cortexkit/run/subc.sock",
        "h/.local/share/cortexkit/run/later.sock",
    ];
    if cfg!(target_os = "macos") {
        denied.extend(["agent/ssh.sock", "h/.gnupg/S.gpg-agent"]);
    }
    for name in denied {
        let _listener = rig.listen(name);
        assert!(
            !allowed(&handler, "connect_unix", rig.link.join(name)).await,
            "connected to {name}"
        );
    }
}

#[tokio::test]
async fn only_offline_access_blocks_a_loopback_listener() {
    if !can_confine() {
        return;
    }
    let rig = Rig::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let online = rig.handler(rig.server("folders_internet"));
    assert!(allowed(&online, "connect_tcp", &address).await);
    let offline = rig.handler(rig.server("folders_offline"));
    assert!(!allowed(&offline, "connect_tcp", &address).await);
}

#[tokio::test]
async fn stopping_a_confined_server_ends_the_real_process_and_its_children() {
    if !can_confine() {
        return;
    }
    let rig = Rig::new();
    for access in LIMITED {
        let mut server = rig.server(access);
        let handler = rig.handler(server.clone());
        let pid = call(&handler, json!({})).await["pid"].as_i64().unwrap() as i32;
        disable(&handler, &mut server).await;
        assert!(
            cortexkit_test_support::wait_until_gone(pid, Duration::from_secs(10)),
            "{access}: the server outlived its stop"
        );

        // A helper that ignores SIGTERM and doesn't watch its input.
        let mut server = rig.server(access);
        server["env"]["FIXTURE_MODE"] = json!({"value": "tree"});
        let handler = rig.handler(server.clone());
        let helper = call(&handler, json!({})).await["grandchild_pid"]
            .as_i64()
            .unwrap() as i32;
        disable(&handler, &mut server).await;
        assert!(
            cortexkit_test_support::wait_until_gone(helper, Duration::from_secs(10)),
            "{access}: a helper outlived the stop"
        );
        assert_eq!(handler.metrics().snapshot()["children_live"], 0);
    }
}

async fn disable(handler: &AdapterHandler, server: &mut Value) {
    server["disabled"] = json!(true);
    let view = ConfigView::new(
        1,
        json!({"servers": {"fixture": server}}),
        Default::default(),
        vec![],
        ConfigStatus::Active,
    );
    handler.config_apply(view).await.unwrap();
}

#[tokio::test]
async fn a_missing_program_is_a_bad_command_not_a_sandbox_failure() {
    if !can_confine() {
        return;
    }
    let rig = Rig::new();
    for access in LIMITED {
        let mut server = rig.server(access);
        server["command"] = json!("/definitely/not/a/program");
        let handler = rig.handler(server);
        let body =
            json!({"server": "fixture", "op": "tools/list", "payload": {"method": "tools/list"}});
        let HandlerOutcome::ErrorWithDetail { code, detail, .. } =
            handler.route_outcome(body.to_string().as_bytes()).await
        else {
            panic!("a missing program can't start");
        };
        assert_eq!(code, "spawn_failed", "{access}");
        assert_eq!(detail["cause"], "exec", "{access}: {detail}");
    }
}

#[tokio::test]
async fn a_computer_that_confines_offers_every_access_choice() {
    if !can_confine() {
        return;
    }
    let rig = Rig::new();
    let handler = rig.handler(rig.server("folders_internet"));
    assert_eq!(
        json!(handler.access_choices().await),
        json!([
            {"access": "folders_internet", "available": true},
            {"access": "folders_offline", "available": true},
            {"access": "full", "available": true},
        ])
    );
}
