//! `ck stack restart` as real processes, with a stand-in for systemd.

use super::{assert_exit, runtime_definition, text, write_executable, SetupFixture};
use crate::common::scripted_daemon::{ScriptedControlAction, ScriptedControlStep, ScriptedDaemon};
use rustix::process::{kill_process, kill_process_group, Pid, Signal};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::{Duration, Instant},
};
use subc_control::{ClientControlRequest, ClientControlResponse, DaemonResources};
use tokio::process::{Child, Command};

/// The stop returns only once the test lets it, like that of a busy service.
const SYSTEMCTL: &str = r#"#!/bin/sh
case "$*" in
  '--user is-enabled cortexkit-subc.service')
    if [ -f "$FIXTURE_FOLDER/remove" ]; then /bin/rm -f "$(/bin/cat "$FIXTURE_FOLDER/remove")"; fi
    echo enabled ;;
  '--user is-active cortexkit-subc.service')
    if [ -f "$SUBC_CONNECTION_FILE" ]; then echo active; else echo inactive; exit 3; fi ;;
  '--user show -p FragmentPath cortexkit-subc.service')
    printf 'FragmentPath=%s\n' "$FIXTURE_UNIT" ;;
  '--user stop cortexkit-subc.service')
    /bin/rm -f "$SUBC_CONNECTION_FILE"
    echo stop >> "$FIXTURE_FOLDER/log"
    while [ ! -f "$FIXTURE_FOLDER/go" ]; do /bin/sleep 0.05; done ;;
  '--user start cortexkit-subc.service')
    echo start >> "$FIXTURE_FOLDER/log"
    exec /bin/cp "$FIXTURE_DAEMON" "$SUBC_CONNECTION_FILE" ;;
  *) printf 'unexpected systemctl arguments: %s\n' "$*" >&2; exit 1 ;;
esac
"#;
pub(super) const PATIENCE: Duration = Duration::from_secs(60);

pub(super) struct Service {
    pub(super) fixture: SetupFixture,
    pub(super) folder: PathBuf,
    pub(super) connection: PathBuf,
    daemon: ScriptedDaemon,
}

impl Service {
    /// A service that runs, without modules, and answers after its next start.
    pub(super) async fn running(name: &str) -> Self {
        let fixture = SetupFixture::fresh(name);
        fixture.write_runtime_definition(false);
        write_executable(&fixture.tools.join("systemctl"), SYSTEMCTL);
        let folder = fixture._root.path().join("service");
        fs::create_dir(&folder).unwrap();
        let connection = fixture.home.join("subc-conn.json");
        fs::write(&connection, "the running service").unwrap();
        let daemon = ScriptedDaemon::start_repeating(name, || {
            vec![ScriptedControlStep {
                expected: ClientControlRequest::SupervisorList {},
                action: ScriptedControlAction::Reply(Box::new(
                    ClientControlResponse::SupervisorList {
                        generation: 1,
                        modules: Vec::new(),
                        daemon: Some(DaemonResources::new(42, 1234, "1.2.3")),
                        agent_commands: None,
                    },
                )),
            }]
        })
        .await;
        Self {
            fixture,
            folder,
            connection,
            daemon,
        }
    }

    fn restart(&self, agreed: bool, more: &[&str]) -> Child {
        let mut command = self.command(Path::new(env!("CARGO_BIN_EXE_ck-under-test")));
        command.args(["stack", "restart"]).args(more);
        if agreed {
            command.env("CK_TEST_STACK_VECTOR_PRESENCE", "1");
        }
        command.spawn().unwrap()
    }

    /// `ck` in a process group of its own, as a shell starts it.
    pub(super) fn command(&self, ck: &Path) -> Command {
        let fixture = &self.fixture;
        let mut command = Command::new(ck);
        command
            .env_clear()
            .env("HOME", &fixture.home)
            .env("XDG_DATA_HOME", &fixture.data_home)
            .env("XDG_CONFIG_HOME", &fixture.config_home)
            .env("XDG_RUNTIME_DIR", fixture._root.path().join("runtime"))
            .env("TMPDIR", fixture._root.path())
            .env("PATH", &fixture.tools)
            .env("SUBC_CONNECTION_FILE", &self.connection)
            .env("CK_TEST_OPERATOR_PROMPT", "ready")
            .env("FIXTURE_UNIT", runtime_definition(&fixture.home))
            .env("FIXTURE_FOLDER", &self.folder)
            .env("FIXTURE_DAEMON", &self.daemon.connection_file_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        command
    }

    pub(super) fn log(&self) -> String {
        fs::read_to_string(self.folder.join("log")).unwrap_or_default()
    }

    pub(super) fn let_the_stop_end(&self) {
        fs::write(self.folder.join("go"), "").unwrap();
    }

    /// Every process that this fixture started, also one that nobody waits for.
    fn processes(&self) -> Vec<String> {
        let folder = self.folder.to_str().unwrap().as_bytes();
        fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter(|entry| {
                fs::read(entry.path().join("environ"))
                    .is_ok_and(|all| all.windows(folder.len()).any(|part| part == folder))
            })
            .map(|entry| {
                let line = fs::read(entry.path().join("cmdline")).unwrap_or_default();
                text(&line).replace('\0', " ")
            })
            .collect()
    }

    pub(super) async fn nothing_is_left(&self) {
        until("no process is left", || self.processes().is_empty()).await;
        let left: Vec<_> = fs::read_dir(self.fixture.data_home.join("cortexkit"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("stack-restart-") || name.starts_with("upgrade-undo-"))
            .collect();
        assert_eq!(left, Vec::<String>::new());
    }
}

pub(super) async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub(super) async fn output(child: Child) -> Output {
    tokio::time::timeout(PATIENCE, child.wait_with_output())
        .await
        .expect("ck ends")
        .unwrap()
}

pub(super) fn pid(child: &Child) -> Pid {
    Pid::from_raw(child.id().unwrap() as i32).unwrap()
}

#[tokio::test]
async fn the_service_runs_after_the_command_was_killed_at_the_stop() {
    let service = Service::running("stack-restart-killed").await;
    let mut ck = service.restart(true, &[]);
    until("the service stops", || service.log() == "stop\n").await;
    // A closed terminal takes everything in the command's process group along.
    kill_process_group(pid(&ck), Signal::KILL).unwrap();
    ck.wait().await.unwrap();
    assert!(!service.connection.exists());
    service.let_the_stop_end();
    until("the service starts", || service.connection.exists()).await;
    assert_eq!(service.log(), "stop\nstart\n");
    service.nothing_is_left().await;
}

#[tokio::test]
async fn ctrl_c_ends_only_the_waiting() {
    let service = Service::running("stack-restart-interrupted").await;
    let ck = service.restart(true, &[]);
    until("the service stops", || service.log() == "stop\n").await;
    kill_process(pid(&ck), Signal::INT).unwrap();
    let output = output(ck).await;
    assert_exit(&output, 130);
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr).trim(),
        "The restart goes on. Run ck stack status to see how CortexKit is."
    );
    service.let_the_stop_end();
    until("the service starts", || service.connection.exists()).await;
    service.nothing_is_left().await;
}

#[tokio::test]
async fn a_restart_that_nobody_disturbs_says_how_it_went() {
    let service = Service::running("stack-restart-text").await;
    service.let_the_stop_end();
    let plain = output(service.restart(true, &[])).await;
    assert_exit(&plain, 0);
    assert_eq!(text(&plain.stdout), "Stack restarted.\n");
    assert_eq!(text(&plain.stderr), "");
    assert_eq!(service.log(), "stop\nstart\n");
    service.nothing_is_left().await;

    let service = Service::running("stack-restart-json").await;
    service.let_the_stop_end();
    let json = output(service.restart(true, &["--json", "--timeout", "30"])).await;
    assert_exit(&json, 0);
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["schema"], "ck.stack.result/v1");
    assert_eq!(json["login_start"], "on");
    assert_eq!(json["exit"], 0);
    service.nothing_is_left().await;
}

#[tokio::test]
async fn a_second_restart_meanwhile_is_refused() {
    let service = Service::running("stack-restart-twice").await;
    let first = service.restart(true, &[]);
    until("the service stops", || service.log() == "stop\n").await;
    let second = output(service.restart(true, &[])).await;
    assert_exit(&second, 2);
    assert!(
        text(&second.stdout).contains("ck stack restart"),
        "it names who holds the lock: {}",
        text(&second.stdout)
    );
    service.let_the_stop_end();
    assert_exit(&output(first).await, 0);
    assert_eq!(service.log(), "stop\nstart\n");
    service.nothing_is_left().await;
}

#[tokio::test]
async fn a_no_and_a_refusal_stop_nothing_and_leave_no_process() {
    let service = Service::running("stack-restart-refused").await;
    service.let_the_stop_end();
    // A test build of `ck` can't ask anybody, which counts like a "no".
    let refused = output(service.restart(false, &[])).await;
    assert_exit(&refused, 2);
    let said = text(&refused.stdout);
    assert!(said.contains("Nothing was done"), "{said}");
    service.nothing_is_left().await;

    let marker = service.fixture.data_home.join("cortexkit/stack-stopped");
    fs::write(&marker, "").unwrap();
    fs::remove_file(&service.connection).unwrap();
    let refused = output(service.restart(true, &[])).await;
    assert_exit(&refused, 2);
    let said = text(&refused.stdout);
    assert!(
        said.contains("CortexKit was stopped by you; use ck stack start."),
        "{said}"
    );
    service.nothing_is_left().await;
    assert!(Path::new(&marker).exists());
    assert_eq!(service.log(), "");
}
