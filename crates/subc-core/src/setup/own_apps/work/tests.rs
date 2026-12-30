use std::collections::VecDeque;

use serde_json::{json, Value};

use super::*;

struct InventoryStub {
    running: VecDeque<Value>,
    calls: Vec<&'static str>,
    paths: Vec<Option<Value>>,
}

impl InventoryStub {
    fn new(running: impl Into<VecDeque<Value>>) -> Self {
        Self {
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
                    json!({"apps": [{"harness": "pi", "version": "1.12.0", "config_dir": "/pi", "supported": true, "entry": {"file": "/pi/settings.json", "key": "packages", "value": "/loader/pi"}, "running": running}]}),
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

fn open() -> Value {
    json!([{"pid": 1, "folder": "folder\nwith\u{001b} controls", "kind": "window"}])
}

#[tokio::test(start_paused = true)]
async fn waiting_only_reads_and_displays_safe_folder_names_until_the_app_is_closed() {
    let mut parts = InventoryStub::new([open(), json!([])]);
    let mut showed = 0;
    wait_closed(&mut parts, &[App::Pi], true, true, 10, |blocked| {
        assert!(matches!(blocked, [Waiting::Open { app: App::Pi, names }] if names == &["folder?with? controls"]));
        showed += 1;
    }).await.unwrap();
    assert_eq!(showed, 1);
    assert_eq!(parts.calls, ["personal.apps", "personal.apps"]);
}

#[tokio::test(start_paused = true)]
async fn unknown_running_state_never_becomes_permission_even_without_legacy_plugins() {
    let mut parts = InventoryStub::new([Value::Null]);
    let error = wait_closed(&mut parts, &[App::Pi], false, false, 10, |_| {
        panic!("no terminal")
    })
    .await
    .unwrap_err();
    assert_eq!(error.code, "app_running_unknown");
    assert_eq!(parts.calls, ["personal.apps"]);
}

#[tokio::test(start_paused = true)]
async fn wait_expires_with_a_distinct_code_and_does_not_signal_apps() {
    let mut parts = InventoryStub::new([open()]);
    let error = wait_closed(&mut parts, &[App::Pi], false, true, 1, |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code, "apps_open_timeout");
    assert!(parts.calls.len() > 1);
    assert!(parts.calls.iter().all(|method| *method == "personal.apps"));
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
