use super::{
    assert_exit, assert_json_success, ck_command, ck_with_subc, ckni_command, platform_binary,
    scripted_supervisor_entry, text, ClientControlRequest, ClientControlResponse, Output,
    ScriptedControlAction, ScriptedControlStep, ScriptedDaemon, TempDir,
};
use serde_json::{json, Value};
use subc_protocol::ErrorBody;

const MODULE_ID: &str = "fixture-module";
const READ_TIMEOUT: &str = "timed out after 10s waiting for a frame";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observed_health_is_visible_in_health_list_and_status_and_passes_through_json() {
    let detail = "no replies for 1 minute; 5 calls waiting";
    let observed = json!({"state":"unhealthy", "reason":"no_replies", "detail":detail,
        "since_ms":60000, "module_status":"ok", "counts":subc_control::ObservedReplyCounts::default()});
    let health_step = || {
        ScriptedControlStep {
        expected: ClientControlRequest::SupervisorHealth {},
        action: ScriptedControlAction::ReplyHealthReports(serde_json::from_value(json!({
            "op":"supervisor.health", "generation":1, "modules":[{
                "module_id":MODULE_ID, "status":"failing", "consecutive_failures":0, "observed":observed
            }]
        })).unwrap()),
    }
    };
    let list_step_with_observation = || {
        let mut row = scripted_supervisor_entry(MODULE_ID, Some(0));
        row.health = subc_control::SupervisorHealthStatus::Failing;
        row.observed = Some(serde_json::from_value(observed.clone()).unwrap());
        list_step(ScriptedControlAction::Reply(Box::new(
            ClientControlResponse::SupervisorList {
                generation: 1,
                modules: vec![row],
                daemon: None,
                agent_commands: None,
            },
        )))
    };
    let reply = |expected, value| ScriptedControlStep {
        expected,
        action: ScriptedControlAction::Reply(Box::new(serde_json::from_value(value).unwrap())),
    };
    let status_steps = || {
        vec![
            list_step_with_observation(),
            health_step(),
            reply(
                ClientControlRequest::ServerDescribe {},
                json!({
                    "op":"server.describe", "protocol_ver":subc_protocol::PROTOCOL_VERSION,
                    "subc_ops":[], "capabilities":[], "connected_clients":1
                }),
            ),
            reply(
                ClientControlRequest::CatalogList { module_id: None },
                json!({
                    "op":"catalog.list", "generation":1, "modules":[], "subc_ops":[]
                }),
            ),
        ]
    };
    let mut plain_status = status_steps();
    plain_status.push(reply(ClientControlRequest::SupervisorProvenance { module_id: Some(MODULE_ID.into()) }, json!({
        "op":"supervisor.provenance", "modules":[],
        "daemon":{"daemon_build":{}, "daemon_observed":{"running_image":{"status":"unavailable", "reason":"not_running"}}}
    })));
    let mut daemon = ScriptedDaemon::start_sessions(
        "observed-health",
        vec![
            vec![health_step()],
            vec![health_step()],
            vec![list_step_with_observation()],
            vec![list_step_with_observation()],
            plain_status,
            status_steps(),
        ],
    )
    .await;
    let path = &daemon.connection_file_path;
    let health = ck_with_subc(path, ["health"]);
    assert_exit(&health, 0);
    let health = text(&health.stdout);
    assert!(
        health
            .lines()
            .any(|line| line.trim() == format!("observed: {detail}")),
        "{health}"
    );
    let health = assert_json_success(ck_with_subc(path, ["--json", "health"]));
    assert_eq!(health["modules"][0]["status"], "failing");
    assert_eq!(health["modules"][0]["observed"], observed);
    let list = ck_with_subc(path, ["module", "list"]);
    assert_exit(&list, 0);
    let list = text(&list.stdout);
    assert!(list.contains(&format!("failing: {detail}")), "{list}");
    let list = assert_json_success(ck_with_subc(path, ["--json", "module", "list"]));
    assert_eq!(list["modules"][0]["health"], "failing");
    assert_eq!(list["modules"][0]["observed"], observed);
    let status = ck_with_subc(path, ["module", "status", MODULE_ID]);
    assert_exit(&status, 0);
    assert!(text(&status.stdout).contains(&format!("observed: {detail}")));
    let status = assert_json_success(ck_with_subc(
        path,
        ["--json", "module", "status", MODULE_ID],
    ));
    assert_eq!(status["module"]["observed"], observed);
    assert_eq!(status["health"]["observed"], observed);
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ck_health_causes_are_json_only() {
    let causes =
        json!([{"code":"queue_growing","group":"wait","module":MODULE_ID,"values":{"queued":3}}]);
    let health_step = |summary: Option<&str>, include_causes| {
        let mut row = json!({"module_id":MODULE_ID,"status":"degraded","consecutive_failures":0});
        if let Some(summary) = summary {
            row["summary"] = json!(summary);
        }
        if include_causes {
            row["causes"] = causes.clone();
        }
        ScriptedControlStep {
            expected: ClientControlRequest::SupervisorHealth {},
            action: ScriptedControlAction::ReplyHealthReports(
                serde_json::from_value(json!({
                    "op":"supervisor.health","generation":1,"modules":[row]
                }))
                .unwrap(),
            ),
        }
    };
    let reply = |expected, value| ScriptedControlStep {
        expected,
        action: ScriptedControlAction::Reply(Box::new(serde_json::from_value(value).unwrap())),
    };
    let summary = Some("Replies are slow.");
    let mut daemon = ScriptedDaemon::start_sessions(
        "health-causes",
        vec![
            vec![health_step(summary, true)],
            vec![health_step(summary, false)],
            vec![health_step(None, true)],
            vec![health_step(None, false)],
            vec![health_step(summary, true)],
            vec![
                list_reply(&[MODULE_ID]),
                health_step(summary, true),
                reply(
                    ClientControlRequest::ServerDescribe {},
                    json!({
                        "op":"server.describe","protocol_ver":subc_protocol::PROTOCOL_VERSION,
                        "subc_ops":[],"capabilities":[],"connected_clients":1
                    }),
                ),
                reply(
                    ClientControlRequest::CatalogList { module_id: None },
                    json!({
                        "op":"catalog.list","generation":1,"modules":[],"subc_ops":[]
                    }),
                ),
            ],
        ],
    )
    .await;
    let path = &daemon.connection_file_path;
    for expected in ["Replies are slow.", "Working, with a problem"] {
        let with_causes = ck_with_subc(path, ["health"]);
        assert_exit(&with_causes, 0);
        let legacy = ck_with_subc(path, ["health"]);
        assert_exit(&legacy, 0);
        assert_eq!(with_causes.stdout, legacy.stdout);
        assert!(text(&legacy.stdout).contains(expected), "{legacy:?}");
    }
    let health = assert_json_success(ck_with_subc(path, ["health", "--json"]));
    assert_eq!(health["modules"][0]["causes"], causes);
    let status = assert_json_success(ck_with_subc(
        path,
        ["module", "status", MODULE_ID, "--json"],
    ));
    assert_eq!(status["health"]["causes"], causes);
    daemon.assert_complete().await;
}

fn list_step(action: ScriptedControlAction) -> ScriptedControlStep {
    ScriptedControlStep {
        expected: ClientControlRequest::SupervisorList {},
        action,
    }
}

fn list_reply(ids: &[&str]) -> ScriptedControlStep {
    list_step(ScriptedControlAction::Reply(Box::new(
        ClientControlResponse::SupervisorList {
            generation: 1,
            modules: ids
                .iter()
                .map(|id| scripted_supervisor_entry(id, Some(0)))
                .collect(),
            daemon: None,
            agent_commands: None,
        },
    )))
}

fn stop_step(action: ScriptedControlAction) -> ScriptedControlStep {
    ScriptedControlStep {
        expected: ClientControlRequest::SupervisorSetEnabled {
            module_id: MODULE_ID.into(),
            enabled: false,
        },
        action,
    }
}

fn assert_json_error(output: &Output, code: Option<&str>, message: &str, exit: i32) {
    assert_exit(output, exit);
    assert_eq!(text(&output.stderr), format!("{message}\n"));
    let body: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("expected one JSON error: {error}; output: {output:?}"));
    assert_eq!(
        body,
        json!({"schema": "ck.error/v1", "code": code, "message": message, "exit": exit})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_list_display_names_are_identical_on_both_json_faces() {
    let mut daemon = ScriptedDaemon::start_sessions(
        "module-list-display-names",
        vec![
            vec![list_reply(&["synapse", MODULE_ID])],
            vec![list_reply(&["synapse", MODULE_ID])],
        ],
    )
    .await;
    let plain = assert_json_success(ck_with_subc(
        &daemon.connection_file_path,
        ["--json", "module", "list"],
    ));
    assert!(plain.get("schema").is_none());
    assert_eq!(plain["modules"][0]["module_id"], "synapse");
    assert_eq!(plain["modules"][0]["display_name"], "Local AI Engine");
    assert_eq!(plain["modules"][1]["module_id"], MODULE_ID);
    assert!(plain["modules"][1].get("display_name").is_none());

    let (_link, mut command) = ckni_command(&platform_binary("ckni"));
    let mut versioned = assert_json_success(
        command
            .arg("--subc")
            .arg(&daemon.connection_file_path)
            .args(["--json", "module", "list"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        versioned.as_object_mut().unwrap().remove("schema"),
        Some(json!("ck.module.list/v1"))
    );
    assert_eq!(versioned, plain);
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_stop_json_keeps_declined_prompt_code() {
    let mut daemon = ScriptedDaemon::start(
        "module-stop-declined",
        vec![
            list_reply(&[MODULE_ID]),
            stop_step(ScriptedControlAction::Error(ErrorBody {
                code: "operator_declined".into(),
                message: "The operator declined the module control request.".into(),
                detail: Some(json!({"reason": "person"})),
            })),
        ],
    )
    .await;
    let output = ck_with_subc(
        &daemon.connection_file_path,
        ["--json", "module", "stop", MODULE_ID],
    );
    assert_json_error(
        &output,
        Some("operator_declined"),
        "operator_declined — declined at the Verify it's you prompt",
        1,
    );
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_stop_json_exits_four_when_the_mutation_times_out() {
    let daemon = ScriptedDaemon::start(
        "module-stop-mutation-timeout",
        vec![
            list_reply(&[MODULE_ID]),
            stop_step(ScriptedControlAction::NeverReply),
        ],
    )
    .await;
    let output = ck_command()
        .env("CK_TEST_OPERATOR_RESPONSE_BUDGET_MS", "1000")
        .arg("--subc")
        .arg(&daemon.connection_file_path)
        .args(["--json", "module", "stop", MODULE_ID])
        .output()
        .unwrap();
    assert_json_error(
        &output,
        None,
        "outcome unknown: `ck module stop fixture-module` timed out after 3s waiting for the service reply; it may have completed\nverify with: ck module status fixture-module",
        4,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_stop_json_exits_one_when_the_preflight_list_times_out() {
    let daemon = ScriptedDaemon::start(
        "module-stop-preflight-timeout",
        vec![list_step(ScriptedControlAction::NeverReply)],
    )
    .await;
    let output = ck_with_subc(
        &daemon.connection_file_path,
        ["--json", "module", "stop", MODULE_ID],
    );
    assert_json_error(&output, None, READ_TIMEOUT, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_stop_json_exits_one_when_the_post_ack_list_times_out() {
    let daemon = ScriptedDaemon::start(
        "module-stop-post-ack-timeout",
        vec![
            list_reply(&[MODULE_ID]),
            stop_step(ScriptedControlAction::Reply(Box::new(
                ClientControlResponse::SupervisorAck {
                    module_id: MODULE_ID.into(),
                    applied: true,
                },
            ))),
            list_step(ScriptedControlAction::NeverReply),
        ],
    )
    .await;
    let output = ck_with_subc(
        &daemon.connection_file_path,
        ["--json", "module", "stop", MODULE_ID],
    );
    assert_json_error(&output, None, READ_TIMEOUT, 1);
}

#[test]
fn module_stop_json_preserves_the_not_set_up_response() {
    let output = ck_command()
        .env_remove("SUBC_CONNECTION_FILE")
        .args(["--json", "module", "stop", MODULE_ID])
        .output()
        .unwrap();
    assert_exit(&output, 2);
    assert!(output.stderr.is_empty(), "{output:?}");
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        body,
        json!({
            "code": "not_set_up",
            "message": "CortexKit isn't set up on this computer yet. Run `ck setup` to install it."
        })
    );
}

#[test]
fn app_open_json_reports_an_unreachable_daemon() {
    let temp = TempDir::new("app-open-no-daemon");
    let connection = temp.join("missing.json");
    let output = ck_with_subc(&connection, ["--json", "app", "open", "alfonso-desktop"]);
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    let message = body["message"].as_str().unwrap();
    assert!(message.starts_with("Could not reach the local CortexKit service:"));
    assert_json_error(&output, None, message, 1);

    // On a Mac, the command without `--json` asks the system and not the service,
    // so it would open the Alfonso of whoever runs this test.
    if cfg!(not(target_os = "macos")) {
        let plain = ck_with_subc(&connection, ["app", "open", "alfonso-desktop"]);
        assert_exit(&plain, 1);
        assert!(plain.stdout.is_empty(), "{plain:?}");
        assert_eq!(text(&plain.stderr).trim_end_matches('\n'), message);
    }
}
