use std::collections::VecDeque;

use super::*;

struct Part {
    replies: VecDeque<(&'static str, Value)>,
}

impl OwnAppsParts for Part {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        _: Duration,
    ) -> Result<Value, Refusal> {
        let (expected, reply) = self.replies.pop_front().unwrap();
        assert_eq!(module, CONTEXT);
        assert_eq!(method, expected);
        assert_eq!(params, json!({"move_id": "mv_example"}));
        Ok(reply)
    }
}

fn state(state: &str, checked: Option<u64>) -> Value {
    json!({"move": {"move_id": "mv_example", "state": state, "checked_at_ms": checked}})
}

fn look() -> (&'static str, Value) {
    ("app_move.look_again", state("running", None))
}

#[tokio::test]
async fn old_settings_reads_recorded_replies_before_and_after_the_move() {
    struct SettingsResponse<'a> {
        response: &'a Value,
        id: Option<&'a str>,
    }
    impl OwnAppsParts for SettingsResponse<'_> {
        async fn call(
            &mut self,
            module: &str,
            method: &str,
            params: Value,
            _: Duration,
        ) -> Result<Value, Refusal> {
            assert_eq!(module, CONTEXT);
            assert_eq!(method, "app_move.settings");
            let mut expected = json!({"apps":["opencode2","pi"]});
            if let Some(id) = self.id {
                expected["move_id"] = json!(id);
            }
            assert_eq!(params, expected);
            if let Some(code) = self.response["error"]["code"].as_str() {
                Err(Refusal::with_code(code))
            } else {
                Ok(self.response.clone())
            }
        }
    }
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../../../../vectors/ck-connect-v1/settings.recorded.json"
    ))
    .unwrap();
    for (name, id) in [
        ("settings.before", None),
        ("settings.ready", Some("mv_example")),
        ("settings.none", None),
        ("settings.unreadable", None),
        ("refusal.settings_not_ready", Some("mv_example")),
    ] {
        let response = &vectors[name];
        let result = old_settings(
            &mut SettingsResponse { response, id },
            &[App::OpenCode, App::Pi],
            id,
        )
        .await;
        if name.starts_with("refusal") {
            assert!(matches!(result, Err(error) if error.code == "not_ready"));
            continue;
        }
        let result = result.unwrap();
        assert_eq!(result.report, response["report"]);
        if name == "settings.ready" {
            assert_eq!(result.projects[0].project_id, "pj-0000000000000001");
            assert_eq!(
                result.projects[0].folders[0],
                PathBuf::from("/synthetic/clockwork")
            );
            assert_eq!(
                result.report["choices"]["projects"][0]["set_by"],
                "project_file"
            );
        } else {
            assert!(result.projects.is_empty());
        }
        assert_eq!(result.unreadable.is_some(), name == "settings.unreadable");
    }
}

#[tokio::test]
async fn unchecked_ready_requires_another_look_followed_by_status() {
    let mut parts = Part {
        replies: [
            look(),
            ("app_move.status", state("running", None)),
            ("app_move.status", state("ready", None)),
            look(),
            ("app_move.status", state("ready", Some(123))),
        ]
        .into(),
    };
    let ready = checked_move(&mut parts, "mv_example", Duration::ZERO, |_| {})
        .await
        .unwrap();
    assert_eq!(ready.checked_at_ms, Some(123));
    assert!(parts.replies.is_empty());
}

#[tokio::test]
async fn unchecked_ready_stops_at_ten_looks() {
    let mut parts = Part {
        replies: (0..10)
            .flat_map(|_| [look(), ("app_move.status", state("ready", None))])
            .collect(),
    };
    let result = checked_move(&mut parts, "mv_example", Duration::ZERO, |_| {}).await;
    assert!(matches!(result, Err(error) if error.code == "apps_still_writing"));
    assert!(parts.replies.is_empty());
}

#[tokio::test]
async fn checked_ready_cannot_cover_up_an_open_account() {
    let mut reply = state("ready", Some(123));
    reply["move"]["account"] = json!([{"kind": "memory", "old": 8, "brought": 2, "left": 5}]);
    let mut parts = Part {
        replies: [look(), ("app_move.status", reply)].into(),
    };
    let result = checked_move(&mut parts, "mv_example", Duration::ZERO, |_| {}).await;
    assert!(matches!(result, Err(error) if error.code == "account_open"));
}

#[tokio::test]
async fn look_again_cannot_claim_ready_directly() {
    let mut parts = Part {
        replies: [("app_move.look_again", state("ready", Some(123)))].into(),
    };
    let result = checked_move(&mut parts, "mv_example", Duration::ZERO, |_| {}).await;
    assert!(matches!(result, Err(error) if error.is_unconfirmed()));
}

#[test]
fn remote_names_are_kept_to_one_terminal_line() {
    assert_eq!(
        terminal_name("test\n\x1b]title\x07\u{202e}!"),
        "test??]title??!"
    );
}

#[test]
fn a_new_report_kind_or_reason_is_still_counted_as_left_behind() {
    let row = |kind, reason| ReportRow {
        kind,
        reason,
        name: None,
        folder: None,
        count: 2,
    };
    assert_eq!(
        row("chat".into(), "not_in_app".into()).group(),
        "not in the app"
    );
    assert_eq!(
        row("unknown".into(), "not_in_app".into()).group(),
        "left behind"
    );
    assert_eq!(row("chat".into(), "unknown".into()).group(), "left behind");
}

#[test]
fn an_apps_default_model_is_written_as_the_old_plugins_write_a_model() {
    let row = json!({
        "harness": "opencode2", "version": "2.7.0", "supported": true, "config_dir": "/c",
        "store": "/s", "entry": {"file": "/c/opencode.json", "key": "plugins", "value": "/v"},
        "running": [], "default_model": {"provider": "openai", "model": "gpt-6.3"},
    });
    let app: super::PersonalApp = serde_json::from_value(row).unwrap();
    assert_eq!(app.default_model.unwrap().name(), "openai/gpt-6.3");
}
