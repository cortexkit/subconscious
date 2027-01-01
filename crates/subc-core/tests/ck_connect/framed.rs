use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use subc_control::ClientControlResponse;
use subc_protocol::{Frame, FrameType};
use subc_transport::{connection_file as cf, read_frame, write_frame};
use tokio::net::UnixListener;

#[cfg(target_os = "linux")]
#[path = "removal.rs"]
mod removal;
#[path = "rules.rs"]
mod rules;
#[cfg(target_os = "linux")]
#[path = "setup_terminal.rs"]
mod setup_terminal;

const FIXTURE: &str = "CK_CONNECT_TEST_SERVICE";
const BEFORE: &str = r#"{"packages":["npm:@cortexkit/pi-magic-context"],"preserved":true}"#;
const OPENCODE_BEFORE: &str = r#"{"plugins":["@cortexkit/aft-opencode"],"preserved":true}"#;
const SERVICE_PROGRAM: &str = "OpenCode's own program";
const SERVICE_ARG: &str = "a literal 'argument'; $HOME";
const PRIVATE: &str = "private-folder-or-chat-text";
const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CHECK_MESSAGE: &str =
    "Your version of Code Tools is too old for your own Pi. Update CortexKit and try again.";

struct Rig {
    root: tempfile::TempDir,
    service: Child,
    ck_program: PathBuf,
}

impl Rig {
    fn start(method: &str, mode: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("pi")).unwrap();
        fs::write(root.path().join("pi/settings.json"), BEFORE).unwrap();
        // Search by meaning is off, so connecting asks nothing about its engine.
        let folder = root.path().join("cortexkit");
        fs::create_dir_all(&folder).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            root.path().join("cortexkit/aft.jsonc"),
            r#"{"indexes":{"semantic":false}}"#,
        )
        .unwrap();
        let service = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "framed::stand_in_service", "--nocapture"])
            .env_clear()
            .env("HOME", root.path())
            .env("XDG_DATA_HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path())
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
            .env(FIXTURE, root.path())
            .env("CK_CONNECT_TEST_FAIL", method)
            .env("CK_CONNECT_TEST_MODE", mode)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let rig = Self {
            root,
            service,
            ck_program: PathBuf::from(env!("CARGO_BIN_EXE_ck-under-test")),
        };
        let started = Instant::now();
        while !rig.connection().exists()
            || (matches!(mode, "removal" | "setup")
                && !rig.root.path().join("release-index-key").exists())
        {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "stand-in did not publish its connection"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        rig
    }

    fn connection(&self) -> PathBuf {
        self.root.path().join("connection.json")
    }

    fn ck(&self, args: &[&str]) -> Output {
        self.ck_with_output(args, true)
    }

    fn ck_with_output(&self, args: &[&str], json: bool) -> Output {
        let mut command = self.command();
        command.arg("connect");
        if json {
            command.arg("--json");
        }
        let output = command.args(args).output().unwrap();
        assert!(!String::from_utf8_lossy(&output.stdout).contains(PRIVATE));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(PRIVATE));
        output
    }

    fn command(&self) -> Command {
        let home = self.root.path();
        let mut command = Command::new(&self.ck_program);
        command
            .env_clear()
            .env("HOME", home)
            .env("XDG_DATA_HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .env("XDG_STATE_HOME", home.join("state"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_RUNTIME_DIR", home.join("runtime"))
            .arg("--subc")
            .arg(self.connection());
        command
    }

    fn settings(&self) -> String {
        fs::read_to_string(self.root.path().join("pi/settings.json")).unwrap()
    }

    fn journal(&self) -> Value {
        let bytes = fs::read(
            self.root
                .path()
                .join("cortexkit/setup/own-apps/journal.json"),
        )
        .unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(PRIVATE));
        serde_json::from_slice(&bytes).unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.service.kill();
        let _ = self.service.wait();
    }
}

fn json_reply(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)))
}

fn open_code_service(rig: &Rig) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let root = rig.root.path();
    let folder = root.join("opencode");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("opencode.jsonc"), OPENCODE_BEFORE).unwrap();
    let program = root.join(SERVICE_PROGRAM);
    fs::write(
        &program,
        r#"#!/bin/sh
test "$#" -eq 3 && test "$1" = service || exit 1
test "$3" = "a literal 'argument'; \$HOME" || exit 2
test "$XDG_STATE_HOME" = "$HOME/state" || exit 3
case "$2" in
  stop) printf '%s\n' stop >> "$HOME/service-actions"; : > "$HOME/service-stopped" ;;
  start) printf '%s\n' start >> "$HOME/service-actions"; /bin/rm "$HOME/service-stopped" ;;
  *) exit 4 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    folder.join("opencode.jsonc")
}

#[test]
fn connect_service_stop_passes_literal_argv_and_restarts_after_a_failure() {
    let rig = Rig::start("personal.ensure_profile", "refuse");
    let settings = open_code_service(&rig);
    fs::write(rig.root.path().join("delay-service-stop"), "").unwrap();
    let output = rig.ck(&["opencode", "--yes"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let reply = json_reply(&output);
    assert_eq!(reply["code"], "move_refused");
    assert!(
        !reply["notices"]
            .to_string()
            .contains("still running in the background"),
        "{reply}"
    );
    assert_eq!(fs::read_to_string(settings).unwrap(), OPENCODE_BEFORE);
    assert_eq!(
        fs::read_to_string(rig.root.path().join("service-actions")).unwrap(),
        "stop\nstart\n"
    );
    assert_eq!(rig.journal()["restart_services"], Value::Null);
}

#[test]
fn connect_service_restart_survives_a_killed_connect() {
    let rig = Rig::start("personal.ensure_profile", "hold_after_stop");
    open_code_service(&rig);
    let mut child = rig
        .command()
        .args(["connect", "opencode", "--yes"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !rig.root.path().join("profile-before-kill").exists() {
        if started.elapsed() > Duration::from_secs(10) || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("connect did not reach profile creation after stopping OpenCode");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(
        fs::read_to_string(rig.root.path().join("service-actions")).unwrap(),
        "stop\n"
    );
    assert!(rig.journal()["restart_services"][0]["start"].is_array());

    let output = rig
        .command()
        .args(["disconnect", "opencode", "--yes", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(
        fs::read_to_string(rig.root.path().join("service-actions")).unwrap(),
        "stop\nstart\n"
    );
    assert_eq!(rig.journal()["restart_services"], Value::Null);
}

#[test]
fn frame_refusal_and_lost_write_reply_leave_recoverable_state() {
    for method in [
        "app_move.start",
        "personal.ensure_profile",
        "app_move.look_again",
        "app_move.switched",
    ] {
        for mode in ["refuse", "lost"] {
            let rig = Rig::start(method, mode);
            let output = rig.ck(&["pi", "--yes"]);
            assert_eq!(output.status.code(), Some(4), "{method} {mode}: {output:?}");
            let reply = json_reply(&output);
            if mode == "refuse" {
                assert_eq!(reply["code"], "move_refused", "{method}");
                assert_eq!(reply["state"], "rolled_back");
                assert!(rig.journal()["active"].is_null());
                assert_eq!(rig.settings(), BEFORE);
            } else {
                assert_eq!(reply["code"], "connect_outcome_unknown", "{method}");
                assert_eq!(reply["state"], "pending");
                let id = rig.journal()["active"]["id"].clone();
                let output = rig.ck(&["pi", "--yes"]);
                assert_eq!(output.status.code(), Some(0), "{method}: {output:?}");
                assert_eq!(rig.journal()["completed"][0]["id"], id);
                assert!(rig.settings().contains("thalamus-harness/personal/app/pi"));
            }
        }
    }
}

#[test]
fn a_part_that_is_still_starting_is_waited_for() {
    let rig = Rig::start("route.open", "starting");
    let output = rig.ck(&["pi", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[test]
fn frame_timeout_is_not_a_definitive_move_refusal() {
    let rig = Rig::start("app_move.start", "timeout");
    let output = rig.ck(&["pi", "--yes"]);
    assert_eq!(json_reply(&output)["code"], "connect_outcome_unknown");
    assert_eq!(rig.settings(), BEFORE);
    assert!(rig.journal()["active"]["id"].is_string());
    assert!(rig.ck(&["pi", "--yes"]).status.success());
}

#[test]
fn lost_settings_apply_reply_is_recovered_from_history_over_control_frames() {
    let rig = Rig::start("config.apply", "lost");
    let output = rig.ck(&["pi", "--yes"]);
    assert_eq!(json_reply(&output)["code"], "connect_outcome_unknown");
    assert_eq!(rig.settings(), BEFORE);
    let journal = rig.journal();
    assert_eq!(journal["active"]["position"], json!({"before":"settings"}));
    let output = rig.ck(&["pi", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(rig.journal()["approved_settings"]["generation"], 3);
}

#[test]
fn rollback_stops_on_lost_give_up_reply_then_resumes_without_touching_app() {
    let rig = Rig::start("app_move.give_up", "lost");
    let output = rig.ck(&["pi", "--yes"]);
    assert_eq!(json_reply(&output)["state"], "pending");
    assert_eq!(rig.journal()["active"]["position"], json!({"undo":"move"}));
    assert_eq!(rig.settings(), BEFORE);
    let output = rig.ck(&["pi", "--yes"]);
    assert_eq!(json_reply(&output)["state"], "rolled_back");
    assert!(rig.journal()["active"].is_null());
    assert_eq!(rig.settings(), BEFORE);
}

#[test]
fn an_old_plugin_without_a_data_store_still_connects() {
    let rig = Rig::start("app_move.start", "no_old_store");
    let output = rig.ck(&["pi", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(rig.journal()["completed"][0]["moved_data"], false);
    let record = fs::read(rig.root.path().join("cortexkit/setup/own-apps/pi.json")).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&record).unwrap()["data"],
        "none"
    );
    assert!(rig.settings().contains("thalamus-harness/personal/app/pi"));

    // Asked again, it says so and changes nothing.
    let (settings, journal) = (rig.settings(), rig.journal());
    let output = rig.ck(&["pi", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let reply = json_reply(&output);
    assert_eq!(reply["state"], "unchanged");
    assert_eq!(
        reply["sentence"],
        "Pi already uses the new CortexKit plugin."
    );
    assert_eq!(rig.settings(), settings);
    assert_eq!(rig.journal()["completed"], journal["completed"]);

    // The service of this test has no installed programs, so nothing can be cleaned
    // up. The person reads one sentence, and the log says what was in the way.
    let output = rig.ck(&["--clean-up", "--yes"]);
    assert_eq!(json_reply(&output)["code"], "clean_up_unavailable");
    let logs = rig.root.path().join("state/cortexkit/setup");
    let logs: String = fs::read_dir(&logs)
        .unwrap()
        .map(|log| fs::read_to_string(log.unwrap().path()).unwrap())
        .collect();
    assert!(
        logs.contains("clean-up: the installation doesn't name the program exactly once"),
        "{output:?} {logs}"
    );
}

#[test]
fn app_check_returns_the_ready_message_even_for_an_unknown_reason_then_undoes() {
    let rig = Rig::start("personal.check_app", "new_reason");
    let output = rig.ck(&["pi", "--yes"]);
    let reply = json_reply(&output);
    assert_eq!(reply["code"], "new_reason");
    let sentence = reply["sentence"].as_str().unwrap();
    assert!(sentence.contains(CHECK_MESSAGE), "{sentence}");
    assert!(sentence.starts_with("Third-Party Harnesses:"), "{sentence}");
    assert_eq!(rig.settings(), BEFORE);
    assert!(rig.journal()["active"].is_null());
}

#[test]
fn connect_preflight_refuses_before_creating_move_work() {
    let rig = Rig::start("", "");
    fs::write(rig.root.path().join("old-projects-part"), "").unwrap();
    let out = rig.ck(&["pi", "--yes"]);
    let reply = json_reply(&out);
    assert_eq!(reply["code"], "connect_parts_too_old");
    assert_eq!(
        reply["message"],
        "Fonsos and Projects is too old for this. Run ck upgrade, then try again."
    );
    assert_eq!(rig.settings(), BEFORE);
    assert!(!rig
        .root
        .path()
        .join("cortexkit/setup/own-apps/journal.json")
        .exists());
}

#[test]
fn harnesses_that_lock_own_chats_stop_connect_before_anything_changes() {
    let rig = Rig::start("", "");
    fs::write(rig.root.path().join("harness-version"), "0.1.11").unwrap();
    let out = rig.ck(&["pi", "--yes"]);
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let reply = json_reply(&out);
    assert_eq!(reply["code"], "connect_parts_too_old");
    assert_eq!(
        reply["message"],
        "Third-Party Harnesses is too old for this. Run ck upgrade, then try again."
    );
    assert_eq!(rig.settings(), BEFORE);
    assert!(!rig
        .root
        .path()
        .join("cortexkit/setup/own-apps/journal.json")
        .exists());
}

#[test]
fn locked_own_chats_never_blame_the_part_that_passed_them_on() {
    let rig = Rig::start("app_move.start", "locked_chats");
    let out = rig.ck(&["pi", "--yes"]);
    let reply = json_reply(&out);
    assert_eq!(reply["code"], "personal_chats_off");
    let sentence = reply["sentence"].as_str().unwrap();
    assert!(
        sentence.starts_with("Third-Party Harnesses needs an update. Run ck upgrade, then try again. Your apps still use their old plugins. Nothing was lost."),
        "{sentence}"
    );
    assert!(
        !sentence.contains("Context and Memory Manager"),
        "{sentence}"
    );
    assert_eq!(rig.settings(), BEFORE);
}

#[test]
fn finished_move_says_which_memories_stayed_and_why() {
    const SENTENCE: &str =
        "1 memory stayed in Magic Context's old database, because its folder no longer exists.";
    for json in [false, true] {
        let rig = Rig::start("", "");
        fs::write(rig.root.path().join("left-memory"), "").unwrap();
        let out = rig.ck_with_output(&["pi", "--yes"], json);
        assert!(out.status.success(), "{out:?}");
        if json {
            let reply = json_reply(&out);
            assert_eq!(
                reply["left_behind"],
                json!([{"kind":"memory","reason":"folder_not_found","count":1}])
            );
            let notices = reply["notices"].as_array().unwrap();
            assert!(notices.contains(&json!(SENTENCE)), "{reply}");
        } else {
            let lines = String::from_utf8_lossy(&out.stderr);
            assert!(lines.contains("12 memories."), "{lines}");
            assert!(lines.lines().any(|line| line == SENTENCE), "{lines}");
        }
    }
}

#[test]
fn a_report_longer_than_one_page_is_read_to_its_end() {
    let rig = Rig::start("", "");
    fs::write(rig.root.path().join("two-page-report"), "").unwrap();
    assert!(rig.ck(&["pi", "--yes"]).status.success());
    let out = rig.ck(&["--report"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        json_reply(&out)["pages"],
        json!([
            [{"reason":"folder not found","count":100}],
            [{"reason":"could not read","count":1}],
        ])
    );
}

#[test]
fn finished_move_names_only_chats_really_left_behind() {
    let rig = Rig::start("", "");
    fs::write(rig.root.path().join("unmoved-chats"), "").unwrap();
    let out = rig.ck_with_output(&["pi", "--yes"], false);
    assert!(out.status.success(), "{out:?}");
    let lines = String::from_utf8_lossy(&out.stderr);
    assert!(
        lines.contains("2 chats of Pi couldn't be moved."),
        "{lines}"
    );
    assert!(
        lines.contains(
            "Where the logs went (/synthetic/first-project): The chat wasn't found in the app."
        ),
        "{lines}"
    );
    assert!(
        lines.contains(
            "Another old chat (/synthetic/second-project): The old chat couldn't be read."
        ),
        "{lines}"
    );
    assert!(!lines.contains("Ignored"), "{lines}");
}

#[test]
fn move_refusal_names_the_part_and_links_its_step_in_the_log() {
    let rig = Rig::start("app_move.start", "human_refusal");
    let out = rig.ck(&["pi", "--yes"]);
    let reply = json_reply(&out);
    let sentence = reply["sentence"].as_str().unwrap();
    assert!(
        sentence.starts_with("Context and Memory Manager: The old notes database is locked."),
        "{sentence}"
    );
    assert!(
        sentence.contains("Your apps still use their old plugins. Nothing was lost."),
        "{sentence}"
    );
    let Some((_, path)) = sentence.split_once(" Details: ") else {
        panic!("{sentence}")
    };
    let log = fs::read_to_string(path).unwrap();
    assert!(
        log.contains("step 5 (Move), magic-context app_move.start: move_refused"),
        "{log}"
    );
    assert_eq!(rig.settings(), BEFORE);
}

#[test]
fn status_and_report_do_not_echo_remote_folder_or_chat_text() {
    let rig = Rig::start("", "");
    let status = rig.ck(&[]);
    assert_eq!(
        json_reply(&status)["status"]["apps"][0]["state"],
        "old_plugins"
    );
    assert!(rig.ck(&["pi", "--yes"]).status.success());
    let report = rig.ck(&["--report"]);
    assert_eq!(
        json_reply(&report)["pages"],
        json!([[{"reason":"not in the app","count":1}]])
    );
}

#[tokio::test]
async fn stand_in_service() {
    let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
        return;
    };
    let socket = root.join("socket");
    let listener = UnixListener::bind(&socket).unwrap();
    let info = cf::ConnectionInfo {
        schema: cf::SCHEMA_VERSION,
        wire_version: Some(subc_protocol::PROTOCOL_VERSION),
        endpoints: vec![cf::Endpoint {
            host: "127.0.0.1".into(),
            port: 9,
        }],
        key: cf::generate_key().unwrap(),
        daemon_id: cf::generate_daemon_id().unwrap(),
        pid: std::process::id(),
        daemon_ver: "fixture".into(),
    };
    cf::write_atomic_with_local_endpoint(
        root.join("connection.json"),
        &info,
        Some(&cf::LocalEndpoint::Unix { path: socket }),
    )
    .unwrap();
    let method = std::env::var("CK_CONNECT_TEST_FAIL").unwrap();
    let mode = std::env::var("CK_CONNECT_TEST_MODE").unwrap();
    #[cfg(target_os = "linux")]
    if matches!(mode.as_str(), "removal" | "setup") {
        removal::start_release_index(&root, mode == "setup").await;
    }
    let state = std::rc::Rc::new(std::cell::RefCell::new(State::default()));
    tokio::task::LocalSet::new()
        .run_until(async {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                tokio::task::spawn_local(serve(
                    socket,
                    info.clone(),
                    root.clone(),
                    method.clone(),
                    mode.clone(),
                    state.clone(),
                ));
            }
        })
        .await;
}

#[derive(Default)]
struct State {
    fired: bool,
    move_id: Option<Value>,
    move_state: &'static str,
    checked: bool,
    settings_approved: bool,
    removal_probes: usize,
    service_stop_probes: usize,
}

async fn serve(
    mut socket: tokio::net::UnixStream,
    info: cf::ConnectionInfo,
    root: PathBuf,
    fail_method: String,
    mode: String,
    state: std::rc::Rc<std::cell::RefCell<State>>,
) {
    subc_transport::authenticate_server(
        &mut socket,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        Duration::from_secs(3),
    )
    .await
    .unwrap();
    let mut late = None;
    let mut target = Value::Null;
    while let Ok(Some(frame)) = read_frame(&mut socket).await {
        if frame.header.ty == FrameType::Goodbye {
            continue;
        }
        assert_eq!(frame.header.ty, FrameType::Request);
        if let Some(late) = late.take() {
            // Only a new request on the original connection can cause the
            // client to read the outstanding response before its own answer.
            fs::write(root.join("reused-expired-socket"), b"yes").unwrap();
            if write_frame(&mut socket, &late).await.is_err() {
                return;
            }
        }
        let request: Value = serde_json::from_slice(&frame.body).unwrap();
        let control = frame.header.channel == 0;
        let starting = mode == "starting"
            && request["op"] == fail_method.as_str()
            && !std::mem::replace(&mut state.borrow_mut().fired, true);
        let (kind, body) = if starting {
            (
                FrameType::Error,
                json!({"code":"module_warming","message":"starting"}),
            )
        } else if control && request["op"] == "route.open" {
            assert!(request["scope"].is_null());
            assert!(request["consumer_identity"].is_null());
            target = request["target"].clone();
            let ack = ClientControlResponse::RouteOpen {
                route_channel: 42,
                route_epoch: 7,
                request_window: Some(1),
                watch_window: None,
            };
            (FrameType::Response, serde_json::to_value(ack).unwrap())
        } else {
            let method = if control {
                request["op"].as_str().unwrap()
            } else {
                assert_eq!((frame.header.channel, frame.header.epoch), (42, 7));
                let method = request["method"].as_str().unwrap();
                assert_eq!(
                    target["service_id"],
                    if method.starts_with("app_move.") {
                        json!("mc-app-move/v1")
                    } else {
                        Value::Null
                    },
                    "{method} on {target}"
                );
                method
            };
            let first_fault =
                method == fail_method && !std::mem::replace(&mut state.borrow_mut().fired, true);
            if first_fault && mode == "hold_after_stop" {
                assert!(root.join("service-stopped").exists());
                fs::write(root.join("profile-before-kill"), "").unwrap();
                std::future::pending::<()>().await;
            }
            if method == "personal.apps" {
                fs::write(root.join("apps-asked"), "").unwrap();
                if root.join("apps-silent").exists() {
                    std::future::pending::<()>().await;
                }
            }
            if first_fault && mode == "human_refusal" {
                (
                    FrameType::Error,
                    json!({"code":"move_refused","message":"The old notes database is locked."}),
                )
            } else if first_fault && mode == "locked_chats" {
                (
                    FrameType::Error,
                    json!({"code":"personal_chats_off","message":"Personal chats are switched off."}),
                )
            } else if first_fault && mode == "refuse" {
                (
                    FrameType::Error,
                    json!({"code":"move_refused","message":PRIVATE}),
                )
            } else if first_fault && mode == "no_old_store" {
                (
                    FrameType::Error,
                    json!({"code":"no_old_store","message":"There is no Magic Context data to move."}),
                )
            } else if first_fault && mode == "new_reason" {
                (
                    FrameType::Response,
                    json!({"result":{"ok":false,"reason":"new_reason","message":CHECK_MESSAGE}}),
                )
            } else {
                let result = if control {
                    make_control_reply(&root, &mut state.borrow_mut(), method, &request)
                } else {
                    make_reply(
                        &root,
                        &mut state.borrow_mut(),
                        method,
                        &request["params"],
                        &fail_method,
                    )
                };
                if first_fault && mode == "lost" {
                    return;
                }
                if first_fault && mode == "timeout" {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    return;
                }
                if first_fault && mode == "late_reply" {
                    fs::write(root.join("late-reply-sent"), b"yes").unwrap();
                    late = Some(reply_frame(
                        &frame,
                        result.0,
                        serde_json::to_vec(&result.1).unwrap(),
                    ));
                    // This error frame is in sync on the wire, but cannot be
                    // decoded as a refusal. The actual reply is still outstanding.
                    if write_frame(
                        &mut socket,
                        &reply_frame(&frame, FrameType::Error, b"null".to_vec()),
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                    continue;
                }
                result
            }
        };
        let reply = reply_frame(&frame, kind, serde_json::to_vec(&body).unwrap());
        if write_frame(&mut socket, &reply).await.is_err() {
            return;
        }
    }
}

fn reply_frame(request: &Frame, kind: FrameType, body: Vec<u8>) -> Frame {
    let header = &request.header;
    Frame::build_with_version(
        header.ver,
        kind,
        header.flags,
        header.channel,
        header.epoch,
        header.corr,
        body,
    )
    .unwrap()
}

fn make_control_reply(
    root: &Path,
    state: &mut State,
    op: &str,
    body: &Value,
) -> (FrameType, Value) {
    let cfg = root.join("cortexkit");
    let setup = root.join("setup-session").exists();
    if setup {
        let response = match op {
            "supervisor.authorize_module_control" => Some(json!({"op":op,"required":false})),
            "supervisor.list" => Some(json!({"op":op,"generation":1,"modules":[]})),
            "supervisor.health_probe" => {
                Some(json!({"op":op,"module_id":body["module_id"],"status":"ok"}))
            }
            "restore.status" => Some(json!({"op":op,"recent":[]})),
            "server.describe" => {
                Some(json!({"op":op,"subc_ops":["config.safety_question","config.safety_asked"]}))
            }
            "config.safety_levels" => Some(
                json!({"op":op,"stamped":true,"matches":"balanced","nearest":"balanced","differs":[],"entries":[]}),
            ),
            "config.safety_question" => Some(json!({"op":op,"asked":true,"texts":{}})),
            "config.status" => Some(
                json!({"op":op,"status":{"state":"unstamped","approval":{"on":false,"since_ms":1},"declaration_pending":{"magic-context":{}}}}),
            ),
            _ => None,
        };
        if let Some(response) = response {
            return (FrameType::Response, response);
        }
    }
    if op == "catalog.list" {
        let rows: Vec<_> = [
            ("entorhinal", &["project.ensure_unmanaged", "project.remove_unmanaged", "project.unmanaged_root"][..]),
            ("magic-context", &["app_move.start", "app_move.status", "app_move.look_again", "app_move.report", "app_move.settings", "app_move.switched", "app_move.went_back", "app_move.give_up"]),
            ("thalamus-harness", &["personal.apps", "personal.ensure_profile", "personal.check_app"]),
        ].into_iter().map(|(id, methods)| json!({
            "module_id": id,
            "module_version": if id == "thalamus-harness" {
                fs::read_to_string(root.join("harness-version")).unwrap_or_else(|_| "0.1.12".into())
            } else {
                "0.1.8".into()
            },
            "roles": [if id == "magic-context" {
                // Only the installer may bind it, so it stands on no management surface.
                json!({"role":"internal_service", "service_id":"mc-app-move/v1", "transport":"bulk",
                    "agent_facing":false, "operations":methods})
            } else {
                json!({"role":"management_surface", "config_schema":{}, "observability":[], "identity_scope":[],
                    "operations": methods.iter().filter(|method| {
                        **method != "project.ensure_unmanaged" || !root.join("old-projects-part").exists()
                    }).map(|name| json!({"name":name,"kind":"query"})).collect::<Vec<_>>()})
            }],
            "control_ops": []
        })).collect();
        return (
            FrameType::Response,
            json!({"op":op,"generation":1,"modules":rows,"subc_ops":[],"catalog_complete":true}),
        );
    }
    if let Some(modules) = rules::fixture_modules(root) {
        let response = match op {
            "config.status" => {
                json!({"op":op,"status":{"approval":{"on":false},"declaration_pending":{"magic-context":{}}}})
            }
            "config.modules" => {
                json!({"op":op,"stamped":true,"modules":modules.into_iter().map(|module_id| json!({
                "module_id":module_id, "gated":false, "status":"active", "approved_generation":0,"active_generation":0,
            })).collect::<Vec<_>>()})
            }
            _ if setup => return unsupported_control(),
            _ => panic!("unexpected settings control request {op}"),
        };
        return (FrameType::Response, response);
    }
    let response = match op {
        "config.status" if cfg.join("installer-manifest.json").exists() => {
            let mut status = subc_control::config::ConfigStatus::default();
            status.state = "unstamped".into();
            serde_json::to_value(subc_control::config::ConfigControlResponse::Status { status })
                .unwrap()
        }
        "config.status" => {
            json!({"op":op,"status":{"approval":{"on":true},"declaration_pending":{"magic-context":{}}}})
        }
        "config.plan" => json!({"op":op,"view":{"digest":DIGEST,"settings_file_change":{"files":[
            {"layer":"user","module_id":"striatum","path":cfg.join("striatum.jsonc")},
            {"layer":"user","module_id":"magic-context","path":cfg.join("magic-context.module.jsonc")},
        ]}}}),
        "config.apply" => {
            assert!(!state.settings_approved, "approval must not be sent twice");
            assert_eq!(body["digest"], DIGEST);
            state.settings_approved = true;
            json!({"op":op,"generation":3,"restart_required":false})
        }
        "config.history" => {
            assert!(state.settings_approved);
            json!({"op":op,"generations":[{"id":3,"plan_digest":DIGEST}],"pruned":[]})
        }
        "config.modules" => json!({"op":op,"stamped":true,"modules":[
            {"module_id":"striatum","gated":true,"status":"active","approved_generation":3,"active_generation":3},
            {"module_id":"magic-context","gated":true,"status":"active","approved_generation":3,"active_generation":3},
        ]}),
        "restore.status" | "config.show" => return unsupported_control(),
        _ if setup => return unsupported_control(),
        _ => panic!("unexpected control request {op}"),
    };
    (FrameType::Response, response)
}

fn unsupported_control() -> (FrameType, Value) {
    (
        FrameType::Error,
        json!({"code":"unknown_control_op","message":"not implemented"}),
    )
}

fn make_reply(
    root: &Path,
    state: &mut State,
    method: &str,
    params: &Value,
    fail_method: &str,
) -> (FrameType, Value) {
    // Magic Context refuses a request with a member that it doesn't know.
    let known: Option<&[&str]> = match method {
        "app_move.start" => Some(&["move_id", "apps", "after_switch"]),
        "app_move.settings" | "app_move.went_back" => Some(&["move_id", "apps"]),
        "app_move.report" => Some(&["move_id", "after", "limit"]),
        method if method.starts_with("app_move.") => Some(&["move_id"]),
        _ => None,
    };
    if let (Some(known), Some(params)) = (known, params.as_object()) {
        for name in params.keys() {
            assert!(
                known.contains(&name.as_str()),
                "{method} doesn't take {name}"
            );
        }
    }
    let result = match method {
        "personal.apps" if root.join(SERVICE_PROGRAM).is_file() => {
            if params["env"].is_object() {
                assert_eq!(params["env"]["XDG_STATE_HOME"], json!(root.join("state")));
            }
            let program = root.join(SERVICE_PROGRAM);
            let stopped = root.join("service-stopped").exists();
            if stopped {
                state.service_stop_probes += 1;
            }
            let delayed =
                root.join("delay-service-stop").exists() && state.service_stop_probes <= 2;
            let running = if stopped && !delayed {
                json!([])
            } else {
                json!([{
                    "pid":4711,"kind":"service","folder":root.join("workshop"),"busy":false,
                    "stop":[program,"service","stop",SERVICE_ARG],"start":[program,"service","start",SERVICE_ARG]
                }])
            };
            json!({"apps":[{"harness":"opencode2", "version":"2.0.0", "config_dir":root.join("opencode"), "supported":true,
                "entry":{"file":root.join("opencode/opencode.jsonc"),"key":"plugins","value":root.join("cortexkit/thalamus-harness/personal/app/opencode2")},
                "running":running,
            }]})
        }
        "personal.apps" if root.join("apps-refused").exists() => {
            return (
                FrameType::Error,
                json!({"code":"unknown_method","message":"not known here"}),
            );
        }
        "personal.apps" => {
            let running = if root.join("hold-app-open").exists() {
                state.removal_probes += 1;
                if state.removal_probes >= 4 {
                    fs::write(root.join("open-app-wait-failed"), "").unwrap();
                    return (
                        FrameType::Error,
                        json!({"code":"fixture_inventory_lost","message":"The inventory stopped answering while Pi was still open."}),
                    );
                }
                json!([{"kind":"window"}])
            } else {
                json!([])
            };
            json!({"apps":[{
            "harness":"pi", "version":"1.0", "supported":true, "config_dir":root.join("pi"),
            "entry":{"file":root.join("pi/settings.json"),"key":"packages","value":root.join("cortexkit/thalamus-harness/personal/app/pi")},
            "running":running,
            }]})
        }
        "personal.ensure_profile" => json!({"profile_id":"pi-profile"}),
        "personal.check_app" if fail_method == "app_move.give_up" => {
            json!({"ok":false,"reason":"not_loaded"})
        }
        "personal.check_app" => json!({"ok":true}),
        "app_move.settings" if fail_method == "config.apply" => {
            json!({"report":{"settings":{},"choices":{"apps":[],"projects":[]},"nightly":[]}})
        }
        "app_move.settings" => rules::fixture_report(root, params["move_id"].is_string()),
        "models.catalog" if root.join("processor-catalog.json").exists() => {
            assert_eq!(params, &json!({"runnable_here":true}));
            serde_json::from_slice(&fs::read(root.join("processor-catalog.json")).unwrap()).unwrap()
        }
        "models.download" if root.join("processor-catalog.json").exists() => {
            assert_eq!(params, &json!({"catalog_id":"bekko-embedding-a25m"}));
            fs::write(root.join("processor-download"), "bekko-embedding-a25m").unwrap();
            json!({"job_id":"processor-model"})
        }
        "model.status" if root.join("processor-download").exists() => {
            assert_eq!(params, &json!({"job_id":"processor-model"}));
            json!({"state":"committed"})
        }
        // No engine for this computer, so the old search stays as it is.
        "models.catalog" => json!({"models":[]}),
        "app_move.report" if root.join("unmoved-chats").exists() => json!({"left":[
            {"kind":"chat","reason":"not_in_app","name":"Where the logs went","folder":"/synthetic/first-project","count":1},
            {"kind":"chat","reason":"cannot_read","name":"Another old chat","folder":"/synthetic/second-project","count":1},
            {"kind":"chat","reason":"other_app","name":"Ignored chat in another app","count":1},
            {"kind":"chat","reason":"subagent","name":"Ignored subagent chat","count":1},
        ]}),
        "app_move.report" if root.join("left-memory").exists() => json!({"left":[
            {"kind":"memory","reason":"folder_not_found","folder":PRIVATE,"count":1},
        ]}),
        "app_move.report" if root.join("two-page-report").exists() => {
            match params["after"].as_str() {
                None => {
                    json!({"left":[{"kind":"memory","reason":"folder_not_found","count":100}],"next":"page-2"})
                }
                Some("page-2") => {
                    json!({"left":[{"kind":"memory","reason":"cannot_read","count":1}]})
                }
                other => panic!("unknown page {other:?}"),
            }
        }
        "app_move.report" => {
            json!({"left":[{"kind":"chat","reason":"not_in_app","name":PRIVATE,"folder":PRIVATE,"count":1}]})
        }
        "app_move.went_back" => {
            let program = fs::read(root.join("cortexkit/bin/ck-thalamus-harness")).unwrap();
            fs::write(root.join("program-during-went-back"), program).unwrap();
            json!({"move":{"move_id":params["move_id"],"state":"switched"}})
        }
        "app_move.start"
        | "app_move.status"
        | "app_move.look_again"
        | "app_move.give_up"
        | "app_move.switched" => {
            let id = &params["move_id"];
            match method {
                "app_move.start" if state.move_id.is_none() => {
                    assert_eq!(params["apps"], json!(["pi"]));
                    state.move_id = Some(id.clone());
                    state.move_state = "ready";
                }
                "app_move.give_up" if state.move_id.is_none() => {
                    return (
                        FrameType::Error,
                        json!({"code":"unknown_move","message":"not found"}),
                    )
                }
                _ => assert_eq!(state.move_id.as_ref(), Some(id)),
            }
            match method {
                "app_move.look_again" => {
                    state.checked = true;
                    return (
                        FrameType::Response,
                        json!({"result":{"move":{"move_id":id,"state":"running"}}}),
                    );
                }
                "app_move.switched" => {
                    assert!(state.checked);
                    state.move_state = "switched";
                }
                "app_move.give_up" => state.move_state = "given_up",
                _ => (),
            }
            let mut reply = json!({"move":{"move_id":id,"state":state.move_state,"checked_at_ms":state.checked.then_some(42)}});
            if state.move_state == "switched" && root.join("unmoved-chats").exists() {
                reply["move"]["account"] = json!([{"kind":"chat","old":17,"brought":13,"left":4}]);
            }
            if state.move_state == "switched" && root.join("left-memory").exists() {
                reply["move"]["account"] =
                    json!([{"kind":"memory","old":13,"brought":12,"left":1}]);
            }
            reply
        }
        _ => panic!("unexpected method {method}"),
    };
    (FrameType::Response, json!({"result":result}))
}
