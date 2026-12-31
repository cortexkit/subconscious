//! Setup's last step: settings protection. A small service of the test's own
//! answers what the real one would, and notes every request.

use super::*;
use std::{
    os::unix::net::UnixListener,
    sync::{Arc, Mutex},
};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::{
    authenticate_server,
    connection_file::{
        write_atomic_with_local_endpoint, ConnectionInfo, Endpoint, LocalEndpoint, SCHEMA_VERSION,
    },
    read_frame, write_frame,
};

const DIGEST: &str = "sha256:0a139b1c92dc2f20e91d7bc0dcc2db023c72729474779ca63472774518e6e3a1";

struct Service {
    connection: PathBuf,
    requests: Arc<Mutex<Vec<String>>>,
}

/// `standard` is the service's judgement, with the reasons against it.
fn service(standard: Result<(), &'static str>, offer_safety: bool) -> Service {
    scripted(move |op, seen| {
        let protected = seen.iter().any(|op| op == "config.apply");
        if offer_safety {
            safety_answer(op, protected).unwrap_or_else(|| answer(op, standard))
        } else {
            answer(op, standard)
        }
    })
}

fn scripted(respond: impl Fn(&str, &[String]) -> Value + Send + Sync + 'static) -> Service {
    // A socket's path must be short, and a fixture's folder isn't.
    let folder = tempfile::Builder::new()
        .prefix("ckp")
        .tempdir_in("/tmp")
        .unwrap()
        .keep();
    let (socket, connection) = (folder.join("s"), folder.join("c.json"));
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let info = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: Some(subc_protocol::PROTOCOL_VERSION),
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: 43219,
        }],
        key: subc_transport::generate_key().unwrap(),
        daemon_id: subc_transport::generate_daemon_id().unwrap(),
        pid: std::process::id(),
        daemon_ver: "fixture".into(),
    };
    write_atomic_with_local_endpoint(
        &connection,
        &info,
        Some(&LocalEndpoint::Unix { path: socket }),
    )
    .unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let respond = Arc::new(respond);
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let listener = tokio::net::UnixListener::from_std(listener).unwrap();
                while let Ok((mut stream, _)) = listener.accept().await {
                    let (seen, info, respond) = (seen.clone(), info.clone(), respond.clone());
                    tokio::spawn(async move {
                        let limit = Duration::from_secs(5);
                        if authenticate_server(
                            &mut stream,
                            &info.key,
                            &info.daemon_id,
                            &info.daemon_ver,
                            limit,
                        )
                        .await
                        .is_err()
                        {
                            return;
                        }
                        while let Ok(Some(request)) = read_frame(&mut stream).await {
                            let body: Value = serde_json::from_slice(&request.body).unwrap();
                            let op = body["op"].as_str().unwrap_or_default().to_owned();
                            let reply = {
                                let mut seen = seen.lock().unwrap();
                                let reply = respond(&op, &seen);
                                seen.push(op);
                                reply
                            };
                            let kind = if reply.get("code").is_some() {
                                FrameType::Error
                            } else {
                                FrameType::Response
                            };
                            let frame = Frame::build(
                                kind,
                                Flags::new(false, Priority::Interactive, false),
                                0,
                                0,
                                request.header.corr,
                                serde_json::to_vec(&reply).unwrap(),
                            )
                            .unwrap();
                            if write_frame(&mut stream, &frame).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            });
    });
    Service {
        connection,
        requests,
    }
}

const BEFORE: &str = "Without settings protection, any program of yours can change it, too.";
const AFTER: &str = "A settings change that widens what an agent can do asks you first.";

fn safety_answer(op: &str, protected: bool) -> Option<Value> {
    Some(match op {
        "server.describe" => json!({"op":op, "subc_ops":["config.safety_question"]}),
        "config.safety_levels" => {
            json!({"op":op, "stamped":false, "matches":null, "nearest":null, "differs":[], "entries":[]})
        }
        "config.plan_level_all" => json!({"op":op, "plans":[]}),
        "config.safety_asked" => json!({"op":op, "asked":true}),
        "config.safety_question" => json!({"op":op, "asked":false, "texts":{
            "balanced":{"sentence":"Choose Balanced.", "nutshell":[if protected { AFTER } else { BEFORE }], "headline":[]}
        }}),
        _ => return None,
    })
}

pub(super) fn answer(op: &str, standard: Result<(), &'static str>) -> Value {
    match op {
        "config.status" => json!({"op": op, "status": {"state": "unstamped",
            "approval": {"on": false, "since_ms": null, "channel": null}}}),
        "config.stamp" => json!({"op": op, "view": {"digest": DIGEST, "standard": standard.is_ok(),
            "not_standard": standard.err().map(|message| json!({
                "module_id": "aft", "file": "subc.jsonc", "code": "entry_differs",
                "message": message})).into_iter().collect::<Vec<_>>()}}),
        "config.apply" => json!({"op": op, "generation": 1}),
        "config.plan_discard" => json!({"op": op}),
        "config.safety_question" => json!({"op": op, "asked": true, "texts": {}}),
        _ => json!({"code": "unknown_control_op", "message": "not in this test"}),
    }
}

/// A full setup of an installation that has everything already. Returns its
/// summary and what it asked the service.
fn run(name: &str, prompt: &str, standard: Result<(), &'static str>) -> (Value, Vec<String>) {
    let (lines, requests) = run_with_safety(name, prompt, standard, false, None);
    let summary = lines
        .into_iter()
        .find(|line| line["type"] == "summary")
        .unwrap();
    (summary, requests)
}

fn run_with_safety(
    name: &str,
    prompt: &str,
    standard: Result<(), &'static str>,
    offer_safety: bool,
    down: Option<&str>,
) -> (Vec<Value>, Vec<String>) {
    let fixture = installed(&format!("setup-stream-{name}"));
    let service = service(standard, offer_safety);
    let index = serve_signed_index(|base| setup_index(base, None));
    let mut command = stream_command(&fixture, &index, &["setup", "--stream"]);
    command
        .env("SUBC_CONNECTION_FILE", &service.connection)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .env("CK_TEST_OPERATOR_PROMPT", prompt);
    if let Some(module) = down {
        command.env("CK_TEST_SETUP_DOWN_PART", module);
    }
    let mut run = SetupRun::new(&mut command);
    loop {
        let event = run.next();
        match (event["type"].as_str().unwrap(), event["kind"].as_str()) {
            ("question", Some("confirm_plan")) => run.answer(&event, Some(0)),
            ("question", Some("safety_level")) if offer_safety => run.answer(&event, Some(1)),
            ("question", _) => run.answer(&event, None),
            ("secret_needed", _) => {
                run.send(json!({"type":"secret", "id":event["id"], "words":null}));
            }
            ("summary", _) => break,
            ("end", _) => panic!("ended early: {:?}", run.captured),
            _ => {}
        }
    }
    let lines = run.finish(0, (!offer_safety).then_some(name));
    let requests = service.requests.lock().unwrap().clone();
    (lines, requests)
}

#[test]
fn setup_stream_safety_summary_describes_protection_at_the_end() {
    for (name, standard, state, expected, reads) in [
        (
            "safety-stays-off",
            Err("A part is not standard."),
            "off",
            BEFORE,
            1,
        ),
        ("safety-turns-on", Ok(()), "on", AFTER, 2),
    ] {
        let (lines, requests) = run_with_safety(name, "ready", standard, true, None);
        let safety = lines
            .iter()
            .find(|row| row["kind"] == "safety_level" && row["type"] == "summary_note")
            .unwrap();
        let summary = lines.iter().find(|row| row["type"] == "summary").unwrap();
        assert_eq!(safety["lines"], json!([expected]));
        assert_eq!(summary["settings_protection"]["state"], state);
        assert_eq!(
            requests
                .iter()
                .filter(|op| *op == "config.safety_question")
                .count(),
            reads
        );
    }
}

#[test]
fn setup_stream_enables_protection_with_a_standard_part_that_is_down() {
    let (events, requests) =
        run_with_safety("protection-part-down", "ready", Ok(()), false, Some("aft"));
    let summary = events
        .iter()
        .find(|line| line["type"] == "summary")
        .unwrap();
    assert_eq!(summary["settings_protection"], json!({"state": "on"}));
    assert!(requests.iter().any(|op| op == "config.apply"));
    let sentence = "Agent Foundational Toolkit isn't running. Its process exited with code 7.";
    assert!(events
        .iter()
        .any(|line| line["type"] == "summary_note" && line["text"] == sentence));
    assert_eq!(
        events.last().unwrap()["installed_with_problems"],
        json!([
            {"component": "aft", "running": false, "sentence": sentence}
        ])
    );
}

#[test]
fn setup_stream_enables_protection_after_a_failed_install_and_retries_only_the_missing_part() {
    let fixture = installed("setup-missing-part-protection-retry");
    let mc = fixture_archive(fixture._root.path(), "ck-mc", "ck-mc-alpha.22464bf2", 0);
    let browser = fixture_archive(fixture._root.path(), "ck-occipital", "1.0.0", 0);
    let release = |damaged: bool| {
        serve_signed_index(|base| {
            let (mut index, mut assets) = setup_index(base, Some(&mc));
            if damaged {
                index["components"]["mc"]["assets"][host_target()]["ck-mc"]["sha256"] =
                    json!("0".repeat(64));
            }
            index["components"]["occipital"] = index_component(
                "v1.0.0",
                Some("1.0.0"),
                &host_target(),
                [(
                    "ck-occipital",
                    fixture_asset(
                        format!("{base}/ck-occipital.zip"),
                        sha256_hex(&browser),
                        browser.len() as u64,
                        Some("1.0.0"),
                    ),
                )],
            );
            assets.insert("/ck-occipital.zip".into(), browser.clone());
            (index, assets)
        })
    };
    let service = service(Ok(()), false);
    for (damaged, sample) in [(true, Some("protection-missing-part")), (false, None)] {
        let index = release(damaged);
        let mut command = stream_command(
            &fixture,
            &index,
            &[
                "setup",
                "--with",
                "mc,occipital",
                "--stream",
                "--add-computer",
            ],
        );
        command
            .env("SUBC_CONNECTION_FILE", &service.connection)
            .env("CK_TEST_OPERATOR_PROMPT", "ready")
            .env_remove("CK_TEST_SERVICE_WAIT_MS");
        let mut run = SetupRun::new(&mut command);
        let question = run.question("confirm_plan");
        run.answer(&question, Some(0));
        let events = run.finish(0, sample);
        let summary = events
            .iter()
            .find(|line| line["type"] == "summary")
            .unwrap();
        assert_eq!(summary["settings_protection"], json!({"state":"on"}));
        assert_eq!(events.last().unwrap()["failed_parts"].is_array(), damaged);
        assert_eq!(downloads(&index, "/ck-mc.zip"), if damaged { 2 } else { 1 });
        assert_eq!(downloads(&index, "/ck-occipital.zip"), usize::from(damaged));
        assert!(manifest_rows(&fixture, "managed-binary")
            .iter()
            .any(|row| row["component"] == "occipital"));
        assert_eq!(
            manifest_rows(&fixture, "managed-binary")
                .iter()
                .any(|row| row["component"] == "mc"),
            !damaged
        );
    }
}

#[test]
fn setup_stream_says_at_its_end_that_settings_protection_is_on() {
    let (summary, requests) = run("protection-on", "ready", Ok(()));
    assert_eq!(summary["settings_protection"], json!({"state": "on"}));
    // The opening check discards its plan. Setup applies only the final plan,
    // which the service judges to be standard at the end of the run.
    let config: Vec<_> = requests
        .iter()
        .filter(|op| {
            matches!(
                op.as_str(),
                "config.stamp" | "config.plan_discard" | "config.apply"
            )
        })
        .collect();
    assert_eq!(
        config,
        [
            "config.stamp",
            "config.plan_discard",
            "config.stamp",
            "config.apply"
        ],
        "{requests:?}"
    );
}

#[test]
fn setup_stream_says_why_settings_protection_stays_off() {
    let (summary, requests) = run(
        "protection-not-standard",
        "ready",
        Err("Agent Foundational Toolkit starts with settings that somebody added by hand."),
    );
    let member = &summary["settings_protection"];
    assert_eq!(member["state"], "off");
    assert!(member["reason"].as_str().unwrap().contains("added by hand"));
    assert!(
        !requests.iter().any(|op| op == "config.apply"),
        "{requests:?}"
    );

    let (summary, requests) = run("protection-nobody-to-ask", "polkit", Ok(()));
    let member = &summary["settings_protection"];
    assert_eq!(member["state"], "off");
    assert_eq!(app_text_problem(member["reason"].as_str().unwrap()), None);
    assert!(
        !requests.iter().any(|op| op == "config.stamp"),
        "{requests:?}"
    );
}

const AFT_WAITING: &[u8] =
    b"{\n  // Leave my edit here\n  \"file_access\": {\"outside_project\": \"allow\"}\n}\n";
const FOREIGN_LINE: &str =
    "Agent Foundational Toolkit (aft): Files outside the project: Ask → Allow";

fn waiting_plan(staged_before: bool) -> Value {
    let mut changes = json!({
        "fields": [{"module_id": "aft", "path": "/file_access/outside_project",
            "old": {"kind": "value", "value": "ask"}, "old_source": "user",
            "new": {"kind": "value", "value": "allow"}, "new_source": "user",
            "apply": "live", "reasons": []}],
        "policy_changes": [{"module_id": "aft", "path": "reviewed_program", "old": "a", "new": "b"}],
        "affected_projects": [], "launch_manifests": {}, "apply_plan": {"operation": "change"},
    });
    if staged_before {
        changes["launch_manifests"]["occipital"] = json!({"origin": "other", "entry": {
            "old": null, "new": {"kind": "value", "value": {"program": "ck-occipital"}},
        }});
    }
    json!({"op": "config.plan", "view": {"digest": DIGEST,
        "field_texts": [{"module_id": "aft", "module_name": "Agent Foundational Toolkit",
            "path": "/file_access/outside_project", "title": "Files outside the project", "from": "Ask", "to": "Allow"}],
        "plan": {"changeset": changes}}})
}

fn setup_app_with_waiting_settings(staged_before: bool) -> (Vec<Value>, Vec<String>) {
    let fixture = installed("settings-wait-during-setup");
    let config = fixture.config_home.join("cortexkit/subc.jsonc");
    let foreign = config.with_file_name("aft.jsonc");
    fs::write(&foreign, AFT_WAITING).unwrap();
    if staged_before {
        // An earlier Setup put the entry on disk, but never got to apply it.
        let (_, mut document) = subc_jsonc::read_document(&config).unwrap();
        document["modules"]["occipital"] = json!({"program": "ck-occipital"});
        fs::write(&config, document.to_string()).unwrap();
    }
    let service = scripted(move |op, _| match op {
        "config.status" => {
            json!({"op":op, "status":{"state":"stamped", "approval":{"on":true,"since_ms":1}}})
        }
        "config.plan" => waiting_plan(staged_before),
        _ => answer(op, Ok(())),
    });
    let index = super::super::setup_desktop_app::app_index();
    let mut command = stream_command(&fixture, &index, &["setup", "alfonso-desktop", "--stream"]);
    command
        .env("SUBC_CONNECTION_FILE", &service.connection)
        .env("CK_TEST_SETUP_CONTROL_OK", "except-settings")
        .env_remove("CK_TEST_SERVICE_WAIT_MS");
    let mut run = SetupRun::new(&mut command);
    let question = run.question("confirm_plan");
    run.answer(&question, Some(0));
    let events = run.finish(0, None);
    assert_eq!(fs::read(&foreign).unwrap(), AFT_WAITING);
    assert!(manifest_rows(&fixture, "managed-binary")
        .iter()
        .any(|row| row["component"] == "alfonso-desktop"));
    let requests = service.requests.lock().unwrap().clone();
    (events, requests)
}

#[test]
fn app_setup_leaves_a_foreign_setting_waiting_and_names_it_in_the_summary() {
    let (events, requests) = setup_app_with_waiting_settings(false);
    assert!(
        requests.iter().any(|op| op == "config.plan_discard"),
        "{requests:?}"
    );
    assert!(
        !requests.iter().any(|op| op == "config.apply"),
        "{requests:?}"
    );
    assert!(
        !events.iter().any(|event| event["type"] == "prompt"),
        "{events:?}"
    );
    let notes: Vec<_> = events
        .iter()
        .filter(|event| event["kind"] == "settings_approval_waiting")
        .collect();
    assert_eq!(notes.len(), 1, "{events:?}");
    assert_eq!(notes[0]["type"], "summary_note");
    assert_eq!(
        notes[0]["text"],
        "1 change to CortexKit's settings waits for your approval."
    );
}

#[test]
fn app_setup_asks_for_an_entry_left_by_an_interrupted_setup_and_discloses_the_foreign_change() {
    let (events, requests) = setup_app_with_waiting_settings(true);
    assert_eq!(
        requests.iter().filter(|&op| op == "config.apply").count(),
        1,
        "{requests:?}"
    );
    let prompts: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "prompt")
        .collect();
    assert_eq!(prompts.len(), 1, "{events:?}");
    assert_eq!(prompts[0]["sentence"], "Verify it's you, so that setup can repair CortexKit's settings. Changes that somebody else made to CortexKit's settings wait as well. Your approval counts for them, too; the question names them.");
    assert_eq!(prompts[0]["other_changes"], json!([FOREIGN_LINE]));
}
