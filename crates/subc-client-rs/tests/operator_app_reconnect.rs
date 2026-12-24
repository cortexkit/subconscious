//! A real daemon marks a connection as the desktop app's when the connection is
//! made. This test shows that a consumer whose app is trusted later gets the mark
//! by reconnecting, without being replaced.
//!
//! The daemon starts the app itself and checks the running file, so this test
//! binary plays both parts: the test, and the app the daemon launches. Launched
//! with no arguments it runs every test it contains, so keep only one here.
#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

use cortexkit_test_support::ScratchDir;
use rustix::process::{getuid, set_dumpable_behavior, DumpableBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::UnixStream as StdUnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
use subc_client_rs::{ConsumerOptions, SubcConsumer};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufStream},
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};

const BUDGET: Duration = Duration::from_secs(30);
const APP: &str = "alfonso-desktop";
/// Reaches the launched app because the daemon passes this variable on.
const APP_ENV: &str = "RUNE_LINUX_FRAME";
const APP_ROLE: &str = "reconnect-test-app";

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn daemon_binary(into: &Path) {
    if let Some(root) = std::env::var_os("SUBC_TEST_FIXTURE_ROOT") {
        fs::copy(PathBuf::from(root).join("test-support/ck-subc"), into).unwrap();
        return;
    }
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // The same lock the other daemon tests hold from build to copy, because each
    // feature set replaces the same file.
    let locks = workspace.join("target/real-daemon-fixtures");
    fs::create_dir_all(&locks).unwrap();
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(locks.join("build.lock"))
        .unwrap();
    lock.lock().unwrap();
    let output = Command::new("cargo")
        .args(["build", "--locked", "-p", "subc-core", "--bin", "ck-subc"])
        .args(["--features", "test-support", "--message-format=json"])
        .current_dir(&workspace)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let built = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["target"]["name"] == "ck-subc")
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .expect("cargo names the daemon it built");
    fs::copy(built, into).unwrap();
}

/// Record the app's file as one the person may launch and trust. The recorded
/// approval only names the build; the daemon still asks before it trusts a launch.
fn offer_app(data: &Path, app: &Path) {
    let store = data.join("cortexkit/app-trust");
    fs::create_dir_all(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    let records = vec![subc_control::ChecksumAppBuild::new(
        format!("{:x}", Sha256::digest(fs::read(app).unwrap())),
        app.to_str().unwrap().into(),
        None,
        1,
    )];
    let digest = Sha256::digest(serde_json::to_vec(&records).unwrap());
    let file = store.join("trusted-builds.json");
    fs::write(
        &file,
        json!({"digest": format!("{digest:x}"), "records": records}).to_string(),
    )
    .unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

/// The launched app: one consumer for its whole life, told what to do over a socket.
async fn run_app() {
    // The daemon never marks a process that others can inspect.
    set_dumpable_behavior(DumpableBehavior::NotDumpable).unwrap();
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let consumer = SubcConsumer::connect_local(
        &runtime.join("subc-connection.json"),
        ConsumerOptions::default(),
    )
    .await
    .unwrap();
    let mut test = BufStream::new(
        UnixStream::connect(runtime.join("test.sock"))
            .await
            .unwrap(),
    );
    let mut command = String::new();
    loop {
        command.clear();
        if test.read_line(&mut command).await.unwrap() == 0 {
            return;
        }
        if command.trim() == "reconnect" {
            consumer.reconnect().await.unwrap();
        }
        let facts = consumer.describe_connection().await.unwrap().unwrap();
        let app = facts.operator_app().map(|app| (app.app.clone(), app.pid));
        let reply = json!({"app": app, "epoch": consumer.current_epoch()});
        test.write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
        test.flush().await.unwrap();
    }
}

async fn ask(app: &mut BufStream<UnixStream>, command: &str) -> Value {
    app.write_all(format!("{command}\n").as_bytes())
        .await
        .unwrap();
    app.flush().await.unwrap();
    let mut reply = String::new();
    timeout(BUDGET, app.read_line(&mut reply))
        .await
        .expect("the app answers")
        .unwrap();
    serde_json::from_str(&reply).expect("the app is still running")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trusting_the_app_marks_the_same_consumer_after_reconnect() {
    if std::env::var(APP_ENV).as_deref() == Ok(APP_ROLE) {
        return run_app().await;
    }
    if getuid().is_root() {
        eprintln!("skipping: the daemon can't check a root-owned app process");
        return;
    }
    let (one_end, _other) = StdUnixStream::pair().unwrap();
    let peer = subc_os::local_peer::capture_unix_peer(&one_end);
    if peer.linux_socket_peer().unwrap().pidfd().is_none() {
        eprintln!("skipping: this kernel can't identify the process behind a socket");
        return;
    }

    let root = ScratchDir::new("app-rc");
    let path = |name: &str| root.join(name);
    for dir in ["home", "run", "config/cortexkit", "data/cortexkit"] {
        fs::create_dir_all(path(dir)).unwrap();
    }
    // The daemon refuses to keep approvals where other users could write.
    for dir in [root.path().to_path_buf(), path("run")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(
        path("config/cortexkit/subc.jsonc"),
        r#"{"version":1,"modules":{}}"#,
    )
    .unwrap();
    let app_file = path("alfonso-desktop-test");
    fs::copy(std::env::current_exe().unwrap(), &app_file).unwrap();
    offer_app(&path("data"), &app_file);
    // The person refuses at the launch and agrees when asked again.
    fs::write(path("answers"), "decline\napprove\n").unwrap();
    // Only a daemon under this name reads scripted answers.
    let daemon_file = path("ckdev-subc");
    daemon_binary(&daemon_file);
    let from_app = UnixListener::bind(path("run/test.sock")).unwrap();
    // The display server without which the service opens no app.
    let _screen = UnixListener::bind(path("run/screen")).unwrap();
    let log = fs::File::create(path("daemon.log")).unwrap();
    let _daemon = Daemon(
        Command::new(&daemon_file)
            .arg("--config-store-root")
            .arg(path("authority"))
            .env_clear()
            .env("HOME", path("home"))
            .env("XDG_DATA_HOME", path("data"))
            .env("XDG_RUNTIME_DIR", path("run"))
            .env("XDG_CONFIG_HOME", path("config"))
            .env("SUBC_PORT", "0")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .env("SUBC_TEST_YAMA_PTRACE_SCOPE", "1")
            .env("WAYLAND_DISPLAY", "screen")
            .env("SUBC_TEST_OPERATOR_SCRIPT", path("answers"))
            .env(APP_ENV, APP_ROLE)
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let connection_file = path("run/subc-connection.json");
    timeout(BUDGET, async {
        while !connection_file.exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{}", fs::read_to_string(path("daemon.log")).unwrap()));

    let person = SubcConsumer::connect_local(&connection_file, ConsumerOptions::default())
        .await
        .unwrap();
    let launched = person.app_open(APP).await.unwrap();
    let (app, _) = timeout(BUDGET, from_app.accept()).await.unwrap().unwrap();
    // The app runs until this connection ends.
    let mut app = BufStream::new(app);
    let readable = fs::metadata(format!("/proc/{}/status", launched.pid));
    if !readable.is_ok_and(|status| status.uid() == 0) {
        eprintln!("skipping: /proc hides the protected app process from the daemon");
        return;
    }
    assert_eq!(
        ask(&mut app, "describe").await,
        json!({"app": null, "epoch": 1})
    );

    let trusted = person.app_open(APP).await.unwrap();
    assert_eq!(trusted.pid, launched.pid, "trusting must not relaunch");
    assert_eq!(
        ask(&mut app, "describe").await,
        json!({"app": null, "epoch": 1}),
        "an open connection never gains the mark"
    );
    assert_eq!(
        ask(&mut app, "reconnect").await,
        json!({"app": [APP, launched.pid], "epoch": 2})
    );
    println!("the reconnected consumer is marked");
}
