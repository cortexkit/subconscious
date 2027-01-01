use std::{collections::VecDeque, path::Path};

use serde_json::{json, Value};

use super::*;

struct InventoryStub {
    app: App,
    running: VecDeque<Value>,
    calls: Vec<&'static str>,
    paths: Vec<Option<Value>>,
}

impl InventoryStub {
    fn new(running: impl Into<VecDeque<Value>>) -> Self {
        Self {
            app: App::Pi,
            running: running.into(),
            calls: Vec::new(),
            paths: Vec::new(),
        }
    }
}

impl OwnAppsParts for InventoryStub {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        _: Duration,
    ) -> Result<Value, Refusal> {
        assert_eq!(module, "thalamus-harness");
        self.paths.push(params.pointer("/env/PATH").cloned());
        match method {
            "personal.apps" => {
                self.calls.push("personal.apps");
                let running = if self.running.len() > 1 {
                    self.running.pop_front().unwrap()
                } else {
                    self.running[0].clone()
                };
                Ok(
                    json!({"apps": [{"harness": self.app.wire(), "version": "1.12.0", "config_dir": "/app", "supported": true, "entry": {"file": "/app/settings.json", "key": "packages", "value": "/loader/app"}, "running": running}]}),
                )
            }
            "personal.check_app" => {
                self.calls.push("personal.check_app");
                assert_eq!(params["profile_id"], "piProfile");
                Ok(json!({"ok": true, "version": "1.12.0"}))
            }
            _ => panic!("a wait must not act on an app: {method}"),
        }
    }
}

#[derive(Default)]
struct Ui {
    terminal: bool,
    yes: bool,
    questions: usize,
    waiting: Vec<Vec<Waiting>>,
}

impl Interaction for Ui {
    fn terminal(&self) -> bool {
        self.terminal
    }

    async fn choose(
        &mut self,
        _: &[super::super::record::Claim],
        _: Option<super::super::Search>,
        _: super::super::pages::Survey,
    ) -> Result<super::super::Search, Refusal> {
        unreachable!("waiting only asks about the background service")
    }

    async fn ask_to_stop(&mut self) -> bool {
        self.questions += 1;
        self.yes
    }

    fn waiting(&mut self, rows: &[Waiting]) {
        self.waiting.push(rows.to_vec());
    }

    fn progress(&mut self, _: &Movement) {}
    fn changed(&mut self, _: &Path) {}
}

async fn wait(parts: &mut InventoryStub, ui: &mut Ui) -> Result<(), Refusal> {
    let temp = tempfile::tempdir().unwrap();
    let mut lock = Locked::acquire(temp.path()).ok().unwrap();
    let app = parts.app;
    let result = wait_closed(parts, &[app], &mut lock, ui, 1, "ck connect").await;
    assert!(
        lock.current().restart_services.is_empty(),
        "the wait must not have attempted stop"
    );
    result
}

fn open() -> Value {
    json!([{"pid": 1, "folder": "folder\nwith\u{001b} controls", "kind": "window"}])
}

#[tokio::test(start_paused = true)]
async fn waiting_only_reads_and_displays_safe_folder_names_until_the_app_is_closed() {
    let mut parts = InventoryStub::new([open(), json!([])]);
    let mut ui = Ui {
        terminal: true,
        ..Ui::default()
    };
    wait(&mut parts, &mut ui).await.unwrap();
    assert_eq!(ui.waiting.len(), 1);
    let [Waiting::Open(App::Pi, _)] = ui.waiting[0].as_slice() else {
        panic!("expected an open Pi window")
    };
    assert_eq!(
        ui.waiting[0][0].running_app().unwrap().folder.as_deref(),
        Some("folder?with? controls")
    );
    assert_eq!(parts.calls, ["personal.apps", "personal.apps"]);
}

#[tokio::test(start_paused = true)]
async fn unknown_running_state_never_becomes_permission_even_without_legacy_plugins() {
    let mut parts = InventoryStub::new([Value::Null]);
    let error = require_closed(&mut parts, &[App::Pi], false, false)
        .await
        .unwrap_err();
    assert_eq!(error.code, "app_reopened");
    let mut ui = Ui::default();
    let error = wait(&mut parts, &mut ui).await.unwrap_err();
    assert!(ui.waiting.is_empty());
    assert_eq!(error.code, "app_running_unknown");
    assert_eq!(parts.calls, ["personal.apps", "personal.apps"]);
}

#[tokio::test(start_paused = true)]
async fn wait_expires_with_a_distinct_code_and_does_not_signal_apps() {
    let mut parts = InventoryStub::new([open()]);
    let error = wait(&mut parts, &mut Ui::default()).await.unwrap_err();
    assert_eq!(error.code, "apps_open_timeout");
    assert!(parts.calls.len() > 1);
    assert!(parts.calls.iter().all(|method| *method == "personal.apps"));
}

async fn background(
    kind: &str,
    busy: Option<bool>,
    with_stop: bool,
    with_start: bool,
    yes: bool,
) -> (Ui, Refusal) {
    let temp = tempfile::tempdir().unwrap();
    let program = temp.path().join("Open Code's service");
    let mut row = json!({"pid":42,"kind":kind,"busy":busy,"folder":"workshop"});
    if with_stop {
        row["stop"] = json!([program, "service", "stop"]);
    }
    if with_start {
        row["start"] = json!([program, "service", "start"]);
    }
    let mut parts = InventoryStub::new([json!([row])]);
    parts.app = App::OpenCode;
    let mut ui = Ui {
        terminal: true,
        yes,
        ..Ui::default()
    };
    let error = wait(&mut parts, &mut ui).await.unwrap_err();
    assert_eq!(error.code, "apps_open_timeout");
    (ui, error)
}

#[tokio::test(start_paused = true)]
async fn busy_service_is_not_stopped_even_with_yes() {
    let (ui, _) = background("service", Some(true), true, true, true).await;
    assert_eq!(ui.questions, 0);
    assert_eq!(entries(&ui.waiting[0]), ["OpenCode is working in workshop"]);
}

#[tokio::test(start_paused = true)]
async fn service_with_unknown_activity_is_not_stopped_even_with_yes() {
    let (ui, error) = background("service", None, true, true, true).await;
    assert_eq!(ui.questions, 0);
    assert!(error.sentence.contains("run this in a terminal:"));
}

#[tokio::test(start_paused = true)]
async fn user_started_server_is_not_stopped_even_with_yes() {
    let (ui, _) = background("server", Some(false), true, true, true).await;
    assert_eq!(ui.questions, 0);
    assert_eq!(
        entries(&ui.waiting[0]),
        ["OpenCode, a server that you started yourself in workshop"]
    );
}

#[tokio::test(start_paused = true)]
async fn unknown_kind_and_service_without_stop_are_still_open() {
    for (kind, with_stop) in [("service", false), ("other", true)] {
        let (ui, error) = background(kind, Some(false), with_stop, true, true).await;
        assert_eq!(ui.questions, 0);
        assert!(!error.sentence.contains("run this in a terminal:"));
    }
}

#[tokio::test(start_paused = true)]
async fn missing_start_leaves_the_service_open_and_names_the_manual_stop() {
    let (ui, error) = background("service", Some(false), true, false, true).await;
    assert_eq!(ui.questions, 0);
    assert!(error.sentence.contains("run this in a terminal:"));
}

#[tokio::test(start_paused = true)]
async fn not_now_does_not_repeat_the_question_while_the_service_is_unchanged() {
    let (ui, error) = background("service", Some(false), true, true, false).await;
    assert_eq!(ui.questions, 1);
    assert!(ui.waiting.len() > 1, "the process was checked again");
    let quoted_name = if cfg!(windows) {
        "Open Code''s service' 'service' 'stop'"
    } else {
        "Open Code'\\''s service' 'service' 'stop'"
    };
    assert!(error.sentence.contains(quoted_name), "{}", error.sentence);
}

#[tokio::test(start_paused = true)]
async fn consent_does_not_stop_a_service_that_became_busy() {
    let temp = tempfile::tempdir().unwrap();
    let program = temp.path().join("opencode");
    let mut row = json!({"pid":42,"kind":"service","busy":false,"stop":[program,"service","stop"],"start":[program,"service","start"]});
    let idle = json!([row]);
    row["busy"] = json!(true);
    let mut parts = InventoryStub::new([idle, json!([row]), json!([])]);
    parts.app = App::OpenCode;
    let mut ui = Ui {
        terminal: true,
        yes: true,
        ..Ui::default()
    };
    wait(&mut parts, &mut ui).await.unwrap();
    assert_eq!(ui.questions, 1);
}

#[test]
fn an_app_with_a_window_and_its_service_is_one_entry() {
    let rows = |kinds: Value| -> Vec<Waiting> {
        serde_json::from_value::<Vec<protocol::Running>>(kinds)
            .unwrap()
            .into_iter()
            .map(|row| Waiting::Open(App::OpenCode, row))
            .collect()
    };
    // A command is shown only with an absolute path, and `/synthetic` isn't one on Windows.
    let program = if cfg!(windows) {
        r"C:\synthetic\opencode.exe"
    } else {
        "/synthetic/opencode"
    };
    let stop = CommandLine(vec![program.into(), "service".into(), "stop".into()]);
    let command = format!(
        "To end OpenCode, run this in a terminal: {}",
        stop.display()
    );
    let window = json!({"pid":1, "kind":"window"});
    for (busy, sentence) in [
        (
            json!(false),
            "OpenCode is open, and its service runs in the background.",
        ),
        (
            Value::Null,
            "OpenCode is open, and its service runs in the background. CortexKit can't tell whether it is working.",
        ),
    ] {
        let service = json!({"pid":2, "kind":"service", "busy":busy, "stop":stop.0});
        let mut blocked = rows(json!([window, window, service]));
        blocked.push(Waiting::Unknown(App::Pi));
        assert_eq!(
            entries(&blocked),
            [
                format!("{sentence} {command}"),
                "CortexKit can't see whether Pi is still open.".into()
            ]
        );
    }
    assert_eq!(entries(&rows(json!([window, window]))), ["OpenCode"]);
    assert_eq!(
        entries(&rows(json!([
            {"pid":1, "kind":"window", "busy":true, "folder":"a"},
            {"pid":2, "kind":"window", "busy":true, "folder":"b"},
        ]))),
        ["OpenCode is working in a. OpenCode is working in b"]
    );
}

#[tokio::test(start_paused = true)]
async fn opening_the_app_during_an_otherwise_successful_proof_is_a_failure() {
    let mut parts = InventoryStub::new([json!([]), open()]);
    let error = prove(&mut parts, &[(App::Pi, "piProfile".into())], false, true)
        .await
        .unwrap_err();
    assert_eq!(error.code, "app_reopened");
    assert_eq!(
        parts.calls,
        ["personal.apps", "personal.check_app", "personal.apps"]
    );
}

/// The module starts the app for the proof, so it needs the same `PATH` with which it found the app.
#[tokio::test(start_paused = true)]
async fn the_proof_looks_for_the_app_where_the_terminal_finds_it() {
    let path = json!(std::env::var("PATH").unwrap());
    for (terminal, expected) in [(true, Some(path)), (false, None)] {
        let mut parts = InventoryStub::new([json!([])]);
        let profiles = [(App::Pi, "piProfile".into())];
        prove(&mut parts, &profiles, terminal, true).await.unwrap();
        assert_eq!(
            parts.calls,
            ["personal.apps", "personal.check_app", "personal.apps"]
        );
        assert_eq!(parts.paths, vec![expected; 3], "terminal: {terminal}");
    }
}
