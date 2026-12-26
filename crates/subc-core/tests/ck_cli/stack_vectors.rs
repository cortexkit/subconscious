use super::{assert_exit, runtime_definition, write_executable, SetupFixture};
use crate::common::scripted_daemon::{ScriptedControlAction, ScriptedControlStep, ScriptedDaemon};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};
use subc_control::{
    ClientControlRequest, ClientControlResponse, DaemonResources, SupervisorEntry,
    SupervisorHealthStatus,
};
use tokio::process::{Child, Command};

const SYSTEMCTL: &str = r#"#!/bin/sh
case "$*" in
  '--user is-enabled cortexkit-subc.service')
    if [ ! -f "$FIXTURE_UNIT" ]; then echo not-found; exit 1
    elif [ -f "$FIXTURE_LOGIN_DISABLED" ]; then echo disabled; exit 1
    else echo enabled; fi ;;
  '--user is-active cortexkit-subc.service')
    if [ -f "$SUBC_CONNECTION_FILE" ]; then echo active
    elif [ -f "$FIXTURE_UNIT" ]; then echo inactive; exit 3
    else echo unknown; exit 4; fi ;;
  '--user show -p FragmentPath cortexkit-subc.service')
    printf 'FragmentPath=%s\n' "$FIXTURE_UNIT" ;;
  '--user enable cortexkit-subc.service')
    exec /bin/rm -f "$FIXTURE_LOGIN_DISABLED" ;;
  '--user start cortexkit-subc.service')
    [ ! -f "$FIXTURE_LOGIN_DISABLED" ] || exit 1
    exec /bin/cp "$FIXTURE_DAEMON" "$SUBC_CONNECTION_FILE" ;;
  *) printf 'unexpected systemctl arguments: %s\n' "$*" >&2; exit 1 ;;
esac
"#;

fn fixture(name: &str, registered: bool) -> SetupFixture {
    let fixture = SetupFixture::fresh(name);
    if registered {
        fixture.write_runtime_definition(false);
    }
    write_executable(&fixture.tools.join("systemctl"), SYSTEMCTL);
    fixture
}

fn daemon_connection(fixture: &SetupFixture) -> PathBuf {
    fixture.home.join("subc-conn.json")
}

fn login_disabled(fixture: &SetupFixture) -> PathBuf {
    fixture.home.join("login-disabled")
}

pub(super) fn sample(
    name: &str,
    output: Output,
    exit: i32,
    normalize: impl FnOnce(String) -> String,
) {
    assert_exit(&output, exit);
    assert!(output.stderr.is_empty(), "{}", super::text(&output.stderr));
    let stdout = normalize(String::from_utf8(output.stdout).unwrap());
    // `ck --json` prints a `serde_json::Value`, whose key order follows
    // serde_json's `preserve_order` feature: a workspace build turns it on
    // through another crate, a build of this package alone (and a release
    // build) does not. Check the bytes are the pretty-printed value, then pin
    // the value with sorted keys, which is what a release `ck` prints.
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        stdout,
        format!("{}\n", serde_json::to_string_pretty(&value).unwrap()),
        "{name}: stdout is not one pretty-printed JSON value"
    );
    let stdout = format!(
        "{}\n",
        serde_json::to_string_pretty(&sorted(&value)).unwrap()
    );
    let exit = format!("{}\n", output.status.code().unwrap());
    let record = std::env::var_os("CK_RECORD_STACK").map(PathBuf::from);
    let directory = record
        .clone()
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/ck-stack-v1"));
    for (extension, actual) in [("json", stdout.as_bytes()), ("exit", exit.as_bytes())] {
        let path = directory.join(format!("{name}.{extension}"));
        if record.is_some() {
            fs::write(&path, actual).unwrap();
        } else {
            let expected =
                fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            assert!(
                actual == expected,
                "{} differs\nexpected:\n{}\nactual:\n{}",
                path.display(),
                super::text(&expected),
                super::text(actual),
            );
        }
    }
}

fn sorted(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(object) => {
            let mut entries: Vec<_> = object.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(key, child)| (key.clone(), sorted(child)))
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(sorted).collect())
        }
        other => other.clone(),
    }
}

fn normalize_field(stdout: String, key: &str, actual: u64, placeholder: u64) -> String {
    let field = format!("\"{key}\": {actual},");
    assert!(stdout.contains(&field), "missing {field} in {stdout}");
    stdout.replace(&field, &format!("\"{key}\": {placeholder},"))
}

async fn run(fixture: &SetupFixture, args: &[&str], daemon: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ck-under-test"));
    command
        .env_clear()
        .env("HOME", &fixture.home)
        .env("XDG_DATA_HOME", &fixture.data_home)
        .env("XDG_CONFIG_HOME", &fixture.config_home)
        .env("XDG_RUNTIME_DIR", fixture._root.path().join("runtime"))
        .env("TMPDIR", fixture._root.path())
        .env("PATH", &fixture.tools)
        .env("SUBC_CONNECTION_FILE", daemon_connection(fixture))
        .env("CK_TEST_STACK_VECTOR_PRESENCE", "1")
        .env("CK_TEST_OPERATOR_PROMPT", "ready")
        .env("FIXTURE_UNIT", runtime_definition(&fixture.home))
        .env("FIXTURE_LOGIN_DISABLED", login_disabled(fixture))
        .args(args)
        .kill_on_drop(true);
    if let Some(connection) = daemon {
        command.env("FIXTURE_DAEMON", connection);
    }
    tokio::time::timeout(Duration::from_secs(15), command.output())
        .await
        .expect("ck stack exits before the test deadline")
        .expect("run ck stack")
}

fn write_roster(fixture: &SetupFixture, entries: &[(&str, u32, u64)]) {
    let run = fixture.data_home.join("cortexkit/run");
    fs::create_dir_all(&run).unwrap();
    let children: Vec<_> = entries
        .iter()
        .map(|(name, pid, start_time)| {
            json!({"module_id": name, "pid": pid, "start_time": start_time, "protocol": "subc"})
        })
        .collect();
    fs::write(
        run.join("live-children.json"),
        serde_json::to_vec(&json!({"version": 2, "children": children})).unwrap(),
    )
    .unwrap();
}

fn live_child() -> Child {
    Command::new("/bin/sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn start_time(pid: u32) -> u64 {
    subc_os::process_group::inspect(pid)
        .unwrap()
        .expect("fixture child is running")
        .start_time
}

fn write_live_roster(fixture: &SetupFixture, aft: &Child, claustrum: &Child) {
    let aft = aft.id().unwrap();
    let claustrum = claustrum.id().unwrap();
    write_roster(
        fixture,
        &[
            ("aft", aft, start_time(aft)),
            ("claustrum", claustrum, start_time(claustrum)),
        ],
    );
}

fn list_step(
    daemon: DaemonResources,
    claustrum_health: SupervisorHealthStatus,
) -> ScriptedControlStep {
    let aft = super::scripted_supervisor_entry("aft", None).with_last_probe_ms(Some(1));
    let claustrum = SupervisorEntry::new("claustrum", "running", true, true, claustrum_health)
        .with_last_probe_ms((claustrum_health != SupervisorHealthStatus::Unknown).then_some(1));
    ScriptedControlStep {
        expected: ClientControlRequest::SupervisorList {},
        action: ScriptedControlAction::Reply(Box::new(ClientControlResponse::SupervisorList {
            generation: 1,
            modules: vec![aft, claustrum],
            daemon: Some(daemon),
            agent_commands: None,
        })),
    }
}

#[tokio::test]
async fn status_running() {
    let fixture = fixture("stack-status-running", true);
    let (aft, claustrum) = (live_child(), live_child());
    write_live_roster(&fixture, &aft, &claustrum);
    let pid = std::process::id();
    let started = subc_os::process_start_time_ms(pid).unwrap();
    let mut daemon = ScriptedDaemon::start(
        "stack-status-running-daemon",
        vec![list_step(
            DaemonResources::new(pid, started, "1.2.3"),
            SupervisorHealthStatus::Ok,
        )],
    )
    .await;
    fs::copy(&daemon.connection_file_path, daemon_connection(&fixture)).unwrap();
    let output = run(&fixture, &["stack", "status", "--json"], None).await;
    daemon.assert_complete().await;
    sample("status-running", output, 0, |stdout| {
        let stdout = normalize_field(stdout, "daemon_pid", pid.into(), 4242);
        normalize_field(stdout, "daemon_start_time", started, 1_700_000_000_000)
    });
}

/// The menu asks this way every few minutes. One question to the service has to
/// be enough for it; the plain form has no such view (`status-running`).
#[tokio::test]
async fn a_quick_status_has_the_modules_as_the_list_has_them() {
    let fixture = fixture("stack-status-quick", true);
    let (aft, claustrum) = (live_child(), live_child());
    write_live_roster(&fixture, &aft, &claustrum);
    let module = |name: &str, state: &str, enabled, health| {
        SupervisorEntry::new(name, state, enabled, enabled, health)
    };
    let modules = vec![
        module("aft", "running", true, SupervisorHealthStatus::Degraded)
            .with_configured_enabled(Some(true)),
        module(
            "claustrum",
            "disabled",
            false,
            SupervisorHealthStatus::Unknown,
        ),
        module("my-own", "restarting", true, SupervisorHealthStatus::Ok),
    ];
    let mut daemon = ScriptedDaemon::start(
        "stack-status-quick-daemon",
        vec![ScriptedControlStep {
            expected: ClientControlRequest::SupervisorList {},
            action: ScriptedControlAction::Reply(Box::new(ClientControlResponse::SupervisorList {
                generation: 1,
                modules,
                daemon: Some(DaemonResources::new(42, 1234, "1.2.3")),
                agent_commands: None,
            })),
        }],
    )
    .await;
    fs::copy(&daemon.connection_file_path, daemon_connection(&fixture)).unwrap();
    let output = run(&fixture, &["stack", "status", "--quick", "--json"], None).await;
    daemon.assert_complete().await;
    assert_exit(&output, 0);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["source"], "daemon");
    assert_eq!(
        report["menu"],
        json!({ "modules": [
            { "module_id": "aft", "display_name": "Agent Foundational Toolkit",
              "state": "running", "enabled": true, "configured_enabled": true,
              "health": "degraded" },
            { "module_id": "claustrum", "display_name": "Credential Vault",
              "state": "disabled", "enabled": false, "health": "unknown" },
            { "module_id": "my-own", "state": "restarting", "enabled": true, "health": "ok" },
        ]})
    );
}

#[tokio::test]
async fn status_offline() {
    let fixture = fixture("stack-status-offline", true);
    fs::write(login_disabled(&fixture), b"").unwrap();
    let pid = std::process::id();
    // A reused PID is not evidence that the recorded modules are still running.
    let old_start = start_time(pid) + 1;
    write_roster(
        &fixture,
        &[("aft", pid, old_start), ("claustrum", pid, old_start)],
    );
    fs::write(fixture.data_home.join("cortexkit/stack-stopped"), b"").unwrap();
    let output = run(&fixture, &["stack", "status", "--json"], None).await;
    sample("status-offline", output, 0, |stdout| stdout);
}

#[tokio::test]
async fn status_not_set_up() {
    let fixture = fixture("stack-status-not-set-up", false);
    let output = run(&fixture, &["stack", "status", "--json"], None).await;
    sample("status-not-set-up", output, 0, |stdout| stdout);
}

#[tokio::test]
async fn start_refusal() {
    let fixture = fixture("stack-start-refusal", false);
    let output = run(&fixture, &["stack", "start", "--json"], None).await;
    sample("start-refusal", output, 2, |stdout| {
        let home = serde_json::to_string(fixture._root.path()).unwrap();
        let escaped_path = home.trim_matches('"');
        assert!(
            stdout.contains(escaped_path),
            "not a missing start file: {stdout}"
        );
        stdout.replace(escaped_path, "/example")
    });
}

async fn start(name: &str, health: SupervisorHealthStatus, exit: i32) {
    let fixture = fixture(name, true);
    fs::write(login_disabled(&fixture), b"").unwrap();
    let (aft, claustrum) = (live_child(), live_child());
    write_live_roster(&fixture, &aft, &claustrum);
    fs::write(fixture.data_home.join("cortexkit/stack-stopped"), b"").unwrap();
    let mut daemon = if health == SupervisorHealthStatus::Ok {
        ScriptedDaemon::start(
            name,
            vec![list_step(DaemonResources::new(42, 1234, "1.2.3"), health)],
        )
        .await
    } else {
        ScriptedDaemon::start_repeating(name, move || {
            vec![list_step(DaemonResources::new(42, 1234, "1.2.3"), health)]
        })
        .await
    };
    let output = run(
        &fixture,
        &["stack", "start", "--json", "--timeout", "2"],
        Some(&daemon.connection_file_path),
    )
    .await;
    if health == SupervisorHealthStatus::Ok {
        daemon.assert_complete().await;
    }
    assert!(!login_disabled(&fixture).exists());
    sample(name, output, exit, |stdout| stdout);
}

#[tokio::test]
async fn start_success() {
    start("start-success", SupervisorHealthStatus::Ok, 0).await;
}

#[tokio::test]
async fn start_failure() {
    start("start-failure", SupervisorHealthStatus::Failing, 1).await;
}

#[tokio::test]
async fn start_timeout() {
    start("start-timeout", SupervisorHealthStatus::Unknown, 0).await;
}
