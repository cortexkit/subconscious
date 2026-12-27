use std::time::Duration;

use cortexkit_test_support::ScratchDir;
use subc_config::{ApplyKind, Changeset, FieldChange, InputVector, Plan, RecordedValue};
use subc_control::config::ConfigPlanRefusal;
use subc_protocol::FrameType;
use subc_transport::{
    authenticate_server,
    connection_file::{self, ConnectionInfo, Endpoint, LocalEndpoint, SCHEMA_VERSION},
    read_frame, write_frame,
};
use tokio::{net::UnixListener, task::JoinHandle, time::timeout};

use super::*;

const LOCKED: SafetyLevel = SafetyLevel::Locked;
type Step = (Value, Option<(FrameType, Value)>);

fn script(root: &ScratchDir, streams: Vec<Vec<Step>>) -> (PathBuf, JoinHandle<()>) {
    let path = root.join("connection.json");
    let socket = root.join("local.sock");
    let local = UnixListener::bind(&socket).unwrap();
    let info = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: Some(subc_protocol::PROTOCOL_VERSION),
        // There is no TCP server. All requests, including recovery reads, must
        // use the owner-local endpoint even though both are advertised.
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: 1,
        }],
        key: subc_transport::generate_key().unwrap(),
        daemon_id: subc_transport::generate_daemon_id().unwrap(),
        pid: std::process::id(),
        daemon_ver: "fixture".into(),
    };
    connection_file::write_atomic_with_local_endpoint(
        &path,
        &info,
        Some(&LocalEndpoint::Unix { path: socket }),
    )
    .unwrap();
    let task = tokio::spawn(async move {
        timeout(Duration::from_secs(8), async {
            for steps in streams {
                let (mut stream, _) = local.accept().await.unwrap();
                authenticate_server(
                    &mut stream,
                    &info.key,
                    &info.daemon_id,
                    &info.daemon_ver,
                    Duration::from_secs(4),
                )
                .await
                .unwrap();
                let mut lost = false;
                for (expected, reply) in steps {
                    let request = read_frame(&mut stream)
                        .await
                        .unwrap()
                        .expect("expected a request");
                    assert_eq!(
                        (request.header.ty, request.header.channel),
                        (FrameType::Request, 0)
                    );
                    assert_eq!(
                        serde_json::from_slice::<Value>(&request.body).unwrap(),
                        expected
                    );
                    let Some((ty, body)) = reply else {
                        lost = true;
                        break;
                    };
                    let frame = subc_protocol::Frame::build_with_version(
                        request.header.ver,
                        ty,
                        request.header.flags,
                        0,
                        0,
                        request.header.corr,
                        serde_json::to_vec(&body).unwrap(),
                    )
                    .unwrap();
                    write_frame(&mut stream, &frame).await.unwrap();
                }
                if !lost {
                    assert!(
                        read_frame(&mut stream).await.unwrap().is_none(),
                        "unexpected extra request"
                    );
                }
            }
        })
        .await
        .expect("CLI fixture did not finish, or expected request was not sent");
    });
    (path, task)
}

fn reply(request: Value, response: Value) -> Step {
    (request, Some((FrameType::Response, response)))
}

fn refuse(request: Value, code: &str) -> Step {
    (
        request,
        Some((
            FrameType::Error,
            json!({"code":code, "message":"fixture refusal"}),
        )),
    )
}

fn read_request() -> Value {
    json!({"op":"config.safety_levels"})
}

fn script_offer(
    root: &ScratchDir,
    mut streams: Vec<Vec<Step>>,
    advertised: bool,
) -> (PathBuf, JoinHandle<()>) {
    for steps in &mut streams {
        if matches!(&steps[0].1, Some((FrameType::Response, _))) {
            let ops = if advertised {
                vec!["config.safety_question", "config.safety_asked"]
            } else {
                vec![]
            };
            steps.insert(
                1,
                reply(
                    json!({"op":"server.describe"}),
                    json!({"op":"server.describe", "subc_ops":ops}),
                ),
            );
        }
    }
    script(root, streams)
}

fn plan_request(level: SafetyLevel) -> Value {
    json!({"op":"config.plan_level_all", "level":level})
}

fn plan_reply(plans: &[Value]) -> Value {
    json!({"op":"config.plan_level_all", "plans":plans})
}

fn view(module: &str, old: i64) -> Value {
    let mut changes = Changeset::new();
    changes.apply_plan = json!({"level_plan":"locked"});
    changes.fields.push(FieldChange::new(
        module,
        "/setting",
        RecordedValue::new(json!(old)),
        RecordedValue::new(json!(3)),
        ApplyKind::Live,
    ));
    let plan = Plan::new(0, 0, "fixture", InputVector::default(), changes);
    json!({"digest":plan.digest().unwrap(), "unstamped":true, "base_revision":0, "plan":plan})
}

fn apply(view: &Value) -> Value {
    json!({"op":"config.apply", "digest":view["digest"]})
}

fn ack(view: &Value) -> Step {
    reply(apply(view), json!({"op":"config.apply", "generation":0}))
}

fn discard(view: &Value) -> Step {
    reply(
        json!({"op":"config.plan_discard", "digest":view["digest"]}),
        json!({"op":"config.plan_discard"}),
    )
}

fn setting(module: &str, value: i64) -> Value {
    row(
        module,
        "/setting",
        json!(value),
        json!(3),
        if value == 3 { &[LOCKED] } else { &[] },
    )
}

async fn run_set(path: &Path) -> Outcome {
    let mut client = connect(Some(path)).await.unwrap();
    let (shown, _) = read(&mut client).await.unwrap();
    batch::run(&mut client, &shown, LOCKED, false, &|_| {})
        .await
        .outcome()
}

#[tokio::test]
async fn safety_set_falls_back_to_plan_level_only_when_service_is_older() {
    let plan = view("daemon", 1);
    let root = ScratchDir::new("safety-older-service");
    let (path, task) = script(
        &root,
        vec![vec![
            reply(read_request(), levels(vec![setting("daemon", 1)], None)),
            refuse(plan_request(LOCKED), "unknown_control_op"),
            reply(
                json!({"op":"config.plan_level","level":"locked"}),
                json!({"op":"config.plan_level","plans":[plan]}),
            ),
            ack(&plan),
        ]],
    );
    assert_eq!(
        run_set(&path).await.json(),
        json!({"safety_level":"locked","safety_level_changed":true})
    );
    task.await.unwrap();
}

/// An older service sends no texts; then the setting's own name is shown.
#[test]
fn the_changes_of_a_level_are_shown_in_words() {
    let mut plan = view("example", 1);
    let lines = |plan: &Value| {
        let plan: ConfigPlanView = serde_json::from_value(plan.clone()).unwrap();
        let shown = std::cell::RefCell::new(Vec::new());
        text::plans(&[plan], &|line| shown.borrow_mut().push(line.to_owned()));
        shown.into_inner()
    };
    assert_eq!(lines(&plan), ["  example /setting: 1 → 3"]);
    plan["field_texts"] = json!([{"module_id":"example", "path":"/setting",
        "module_name":"Example Part", "title":"Ask before a visit", "from":"Never", "to":"Always"}]);
    assert_eq!(
        lines(&plan),
        ["  Example Part, Ask before a visit: Never → Always"]
    );
}

#[tokio::test]
async fn setup_accepts_level_rows_that_only_write_the_current_value() {
    let root = ScratchDir::new("safety-write-only");
    let mut plan: ConfigPlanView = serde_json::from_value(view("daemon", 3)).unwrap();
    plan.plan.changeset.fields[0].new_source = subc_config::Layer::User;
    plan.digest = plan.plan.digest().unwrap();
    plan.level_written = Some(LOCKED);
    text::plans(std::slice::from_ref(&plan), &|line| {
        panic!("a saved default isn't a change to print: {line}")
    });
    let plan = json!(plan);
    let (path, task) = script(
        &root,
        vec![vec![
            reply(
                read_request(),
                levels(vec![setting("daemon", 3)], Some(LOCKED)),
            ),
            reply(
                plan_request(LOCKED),
                plan_reply(std::slice::from_ref(&plan)),
            ),
            ack(&plan),
        ]],
    );
    let mut client = connect(Some(&path)).await.unwrap();
    let (shown, _) = read(&mut client).await.unwrap();
    let outcome = batch::run(&mut client, &shown, LOCKED, true, &|_| {})
        .await
        .outcome();
    assert_eq!(
        outcome.json(),
        json!({"safety_level":"locked","safety_level_changed":false})
    );
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn safety_set_approval_timeout_is_unanswered() {
    let plan = view("daemon", 1);
    let root = ScratchDir::new("safety-unanswered");
    let (path, task) = script(
        &root,
        vec![vec![
            reply(read_request(), levels(vec![setting("daemon", 1)], None)),
            reply(
                plan_request(LOCKED),
                plan_reply(std::slice::from_ref(&plan)),
            ),
            (
                apply(&plan),
                Some((
                    FrameType::Error,
                    json!({
                        "code": "approval_declined",
                        "message": "Nobody answered before the question ended.",
                        "detail": {"reason": "timeout"},
                    }),
                )),
            ),
            discard(&plan),
        ]],
    );
    let result = run_set(&path).await;
    assert_eq!(result.json()["safety_level_reason"], "timeout");
    assert!(!result.answered());
    assert!(result.unfinished());
    let lines = std::cell::RefCell::new(Vec::new());
    result.finish(&|line| lines.borrow_mut().push(line.to_owned()));
    assert_eq!(
        lines.borrow()[0],
        "Nobody answered before the question ended."
    );
    assert!(result
        .app_sentence()
        .starts_with("Nobody answered before the question ended."));
    task.await.unwrap();
}

#[tokio::test]
async fn safety_set_wire_outcomes_keep_refusal_codes_distinct() {
    let initial = levels(vec![setting("daemon", 1)], None);
    for (code, reason) in [
        ("approval_declined", "declined"),
        ("approval_surface_unavailable", "unavailable"),
        ("plan_unknown", "failed"),
        ("plan_refused", "failed"),
        ("config_changed_since_review", "failed"),
        ("config_busy", "failed"),
        ("config_gated", "failed"),
        ("config_unavailable", "failed"),
    ] {
        let plan = view("daemon", 1);
        let root = ScratchDir::new("safety-outcome");
        let mut steps = vec![reply(read_request(), initial.clone())];
        if matches!(code, "config_busy" | "config_gated" | "config_unavailable") {
            steps.push(refuse(plan_request(LOCKED), code));
        } else {
            steps.extend([
                reply(
                    plan_request(LOCKED),
                    plan_reply(std::slice::from_ref(&plan)),
                ),
                refuse(apply(&plan), code),
                discard(&plan),
            ]);
        }
        let (path, task) = script(&root, vec![steps]);
        let result = run_set(&path).await;
        assert_eq!(
            result.json(),
            json!({"safety_level":null, "safety_level_changed":false, "safety_level_reason":reason}),
            "{code}"
        );
        task.await.unwrap();
    }
    let root = ScratchDir::new("safety-empty");
    let (path, task) = script(
        &root,
        vec![vec![
            reply(
                read_request(),
                levels(vec![setting("daemon", 3)], Some(LOCKED)),
            ),
            reply(plan_request(LOCKED), plan_reply(&[])),
        ]],
    );
    assert_eq!(
        run_set(&path).await.json(),
        json!({"safety_level":"locked", "safety_level_changed":false})
    );
    task.await.unwrap();
}

#[tokio::test]
async fn safety_lost_reply_is_never_retried_and_checks_the_entire_batch() {
    let first = view("daemon", 1);
    let second = view("module", 2);
    let first_old = setting("daemon", 1);
    let second_old = setting("module", 2);
    let first_new = setting("daemon", 3);
    let second_new = setting("module", 3);
    let mut invalid = first_new.clone();
    invalid["file_error"] = json!({"code":"invalid_file", "message":"file changed"});

    for (name, batch, lost, reread, reason, changed) in [
        (
            "committed",
            vec![first.clone()],
            0,
            Some(levels(vec![first_new.clone()], Some(LOCKED))),
            None,
            Some(true),
        ),
        (
            "untouched changed",
            vec![first.clone()],
            0,
            Some(levels(vec![first_new.clone(), second_old.clone()], None)),
            Some(Reason::Failed),
            Some(true),
        ),
        (
            "nothing committed",
            vec![first.clone()],
            0,
            Some(levels(vec![first_old.clone()], None)),
            Some(Reason::Failed),
            Some(false),
        ),
        (
            "only module disconnected",
            vec![first.clone()],
            0,
            Some(levels(vec![second_new.clone()], Some(LOCKED))),
            Some(Reason::Failed),
            None,
        ),
        (
            "only file became invalid",
            vec![first.clone()],
            0,
            Some(levels(vec![invalid], None)),
            Some(Reason::Failed),
            None,
        ),
        (
            "unapplied module disconnected",
            vec![first.clone(), second.clone()],
            0,
            Some(levels(vec![first_new.clone()], Some(LOCKED))),
            Some(Reason::Failed),
            None,
        ),
        (
            "first reply lost and reread failed",
            vec![first.clone(), second.clone()],
            0,
            None,
            Some(Reason::Failed),
            None,
        ),
        (
            "ack before lost and reread failed",
            vec![first.clone(), second.clone()],
            1,
            None,
            Some(Reason::Failed),
            Some(true),
        ),
        (
            "ack before lost with all entries matching",
            vec![first.clone(), second.clone()],
            1,
            Some(levels(vec![first_new.clone(), second_new], Some(LOCKED))),
            None,
            Some(true),
        ),
    ] {
        let root = ScratchDir::new("safety-lost");
        let mut responses = vec![
            reply(
                read_request(),
                levels(
                    vec![
                        first_old.clone(),
                        if batch.len() == 1 {
                            setting("module", 3)
                        } else {
                            second_old.clone()
                        },
                    ],
                    None,
                ),
            ),
            reply(plan_request(LOCKED), plan_reply(&batch)),
        ];
        responses.extend(batch[..lost].iter().map(ack));
        responses.push((apply(&batch[lost]), None));
        let mut cleanup: Vec<_> = batch[lost + 1..].iter().map(discard).collect();
        cleanup.push(match reread {
            Some(status) => reply(read_request(), status),
            None => refuse(read_request(), "config_unavailable"),
        });
        let (path, task) = script(&root, vec![responses, cleanup]);
        let result = run_set(&path).await;
        assert_eq!((result.reason, result.changed), (reason, changed), "{name}");
        task.await.unwrap();
    }
}

#[tokio::test]
async fn safety_partial_batch_stops_and_reads_approved_result() {
    let root = ScratchDir::new("safety-partial");
    let first = view("daemon", 1);
    let second = view("module", 2);
    let third = view("third", 2);
    let (path, task) = script(
        &root,
        vec![vec![
            reply(
                read_request(),
                levels(
                    vec![
                        setting("daemon", 1),
                        setting("module", 2),
                        setting("third", 2),
                    ],
                    None,
                ),
            ),
            reply(
                plan_request(LOCKED),
                plan_reply(&[first.clone(), second.clone(), third.clone()]),
            ),
            ack(&first),
            refuse(apply(&second), "config_changed_since_review"),
            discard(&second),
            discard(&third),
            reply(
                read_request(),
                levels(
                    vec![
                        setting("daemon", 3),
                        setting("module", 2),
                        setting("third", 2),
                    ],
                    None,
                ),
            ),
        ]],
    );
    let result = run_set(&path).await;
    assert_eq!(
        (result.reason, result.changed),
        (Some(Reason::Failed), Some(true))
    );
    task.await.unwrap();
}

#[tokio::test]
async fn safety_setup_discards_changed_plan_then_applies_tagged_values_after_new_pick() {
    let root = ScratchDir::new("safety-redisplay");
    let changed = view("daemon", 2);
    let added = view("module", 1);
    let plans = plan_reply(&[changed.clone(), added.clone()]);
    let (path, task) = script_offer(
        &root,
        vec![vec![
            reply(read_request(), levels(vec![setting("daemon", 1)], None)),
            reply(plan_request(LOCKED), plans.clone()),
            discard(&changed),
            discard(&added),
            reply(
                read_request(),
                levels(vec![setting("daemon", 2), setting("module", 1)], None),
            ),
            reply(plan_request(LOCKED), plans),
            ack(&changed),
            ack(&added),
        ]],
        false,
    );
    let data = Ok(root.join("data"));
    let mut shown = Vec::new();
    let result = offer(
        Some(&path),
        &data,
        None,
        false,
        true,
        |choices, index, _| {
            shown.push((index, choices[3].details.clone()));
            assert!(shown.len() <= 2);
            Pick::Level(3)
        },
        &|_| {},
    )
    .await
    .unwrap();
    assert_eq!(result.reason, None);
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[0].0, 1);
    assert_eq!(shown[1].0, 3);
    assert!(shown[0].1[0].contains("1 → 3"));
    assert!(shown[1].1[0].contains("2 → 3"));
    assert!(shown[1].1[1].starts_with("module"));
    assert!(root.join("data/safety-level-asked").exists());
    task.await.unwrap();
}

#[tokio::test]
async fn safety_setup_refusal_and_redaction_do_not_redisplay() {
    let mut refused = view("daemon", 2);
    let refusal = ConfigPlanRefusal {
        module_id: "daemon".into(),
        path: "/setting".into(),
        code: "invalid_file".into(),
        message: "unreadable".into(),
        workspace_id: None,
        project_id: None,
    };
    refused["refusals"] = json!([refusal]);
    let mut redacted = view("daemon", 1);
    redacted["plan"]["changeset"]["fields"][0]["old"] =
        json!(RecordedValue::redacted(&json!(1)).unwrap());
    for view in [refused, redacted] {
        let root = ScratchDir::new("safety-refused");
        let (path, task) = script_offer(
            &root,
            vec![vec![
                reply(read_request(), levels(vec![setting("daemon", 1)], None)),
                reply(
                    plan_request(LOCKED),
                    plan_reply(std::slice::from_ref(&view)),
                ),
                discard(&view),
            ]],
            false,
        );
        let data = Ok(root.join("data"));
        let mut picks = 0;
        let result = offer(
            Some(&path),
            &data,
            None,
            false,
            true,
            |_, _, _| {
                picks += 1;
                Pick::Level(3)
            },
            &|_| {},
        )
        .await
        .unwrap();
        assert_eq!(
            (result.reason, result.changed, picks),
            (Some(Reason::Failed), Some(false), 1)
        );
        assert!(!root.join("data/safety-level-asked").exists());
        task.await.unwrap();
    }
}

#[tokio::test]
async fn safety_offer_skip_records_answer_without_changing_settings() {
    let root = ScratchDir::new("safety-skip");
    let data = Ok(root.join("data"));
    let before = levels(vec![setting("daemon", 1)], None);
    let question = json!({"op":"config.safety_question"});
    let (path, task) = script_offer(
        &root,
        vec![
            vec![
                reply(read_request(), before.clone()),
                reply(
                    question.clone(),
                    json!({"op":"config.safety_question", "asked":false, "texts":{}}),
                ),
                reply(
                    json!({"op":"config.safety_asked"}),
                    json!({"op":"config.safety_asked", "asked":true}),
                ),
            ],
            vec![
                reply(read_request(), before),
                reply(
                    question,
                    json!({"op":"config.safety_question", "asked":true, "texts":{}}),
                ),
            ],
        ],
        true,
    );
    let mut picks = 0;
    assert!(offer(
        Some(&path),
        &data,
        None,
        false,
        true,
        |_, _, _| {
            picks += 1;
            Pick::Skip
        },
        &|line| panic!("{line}"),
    )
    .await
    .is_none());
    assert_eq!(picks, 1);
    assert!(offer(
        Some(&path),
        &data,
        None,
        false,
        true,
        |_, _, _| panic!("prompt after skip"),
        &|line| panic!("{line}"),
    )
    .await
    .is_none());
    task.await.unwrap();
}

#[tokio::test]
async fn safety_offer_only_records_an_intentional_skip_in_the_local_marker() {
    let root = ScratchDir::new("safety-local-skip");
    let directory = root.join("data");
    let marker = safety_asked_path(&directory);
    let data = Ok(directory);
    let unchanged = reply(read_request(), levels(vec![setting("daemon", 1)], None));
    let (path, task) = script_offer(&root, vec![vec![unchanged.clone()], vec![unchanged]], false);
    for (answer, recorded) in [(Pick::Unavailable, false), (Pick::Skip, true)] {
        let mut answer = Some(answer);
        assert!(offer(
            Some(&path),
            &data,
            None,
            false,
            true,
            |_, _, _| answer.take().expect("only one prompt"),
            &|line| panic!("{line}"),
        )
        .await
        .is_none());
        assert!(
            answer.is_none(),
            "offer must ask before it can record an answer"
        );
        assert_eq!(marker.exists(), recorded);
    }
    task.await.unwrap();
}

#[tokio::test]
async fn safety_bare_question_decline_and_marker() {
    let root = ScratchDir::new("safety-question");
    let data = Ok(root.join("data"));
    let marker = root.join("data/safety-level-asked");
    let before = levels(vec![setting("daemon", 1)], None);
    let plan = view("daemon", 1);
    let (path, task) = script_offer(
        &root,
        vec![
            vec![
                reply(read_request(), before.clone()),
                reply(
                    plan_request(LOCKED),
                    plan_reply(std::slice::from_ref(&plan)),
                ),
                refuse(apply(&plan), "approval_declined"),
                discard(&plan),
            ],
            vec![reply(read_request(), before.clone())],
            vec![reply(read_request(), before)],
        ],
        false,
    );
    assert!(offer(
        Some(&path),
        &data,
        None,
        false,
        false,
        |_, _, _| panic!("nonterminal prompt"),
        &|_| {}
    )
    .await
    .is_none());
    assert!(!marker.exists());
    let result = offer(
        Some(&path),
        &data,
        None,
        false,
        true,
        |_, _, _| Pick::Level(3),
        &|_| {},
    )
    .await
    .unwrap();
    assert_eq!(result.reason, Some(Reason::Declined));
    assert!(marker.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(marker).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(offer(
        Some(&path),
        &data,
        None,
        false,
        true,
        |_, _, _| panic!("prompt after decline"),
        &|_| {}
    )
    .await
    .is_none());
    assert!(offer(
        Some(&path),
        &data,
        None,
        true,
        false,
        |_, _, _| panic!("prompt after decline"),
        &|_| {}
    )
    .await
    .is_none());
    task.await.unwrap();
}

#[tokio::test]
async fn safety_setup_uses_daemon_answer_state_and_prints_card_copy_before_review() {
    let root = ScratchDir::new("safety-daemon-answer");
    let directory = root.join("data");
    record_safety_asked(&directory).unwrap();
    let data = Ok(directory.clone());
    let levels = levels(vec![setting("daemon", 1)], None);
    let question = json!({"op":"config.safety_question"});
    let before = json!({"op":"config.safety_question", "asked":false, "texts":{"locked":{
        "sentence":"The setting\u{202e} is reviewed.",
        "nutshell":["First item.", "A second\nitem.", "Third item.", "Fourth item.", "Last item."],
        "headline":[{"module_id":"daemon","path":"/setting"}]
    }}});
    let mut answered = before.clone();
    answered["asked"] = json!(true);
    let plan = view("daemon", 1);
    let (path, task) = script_offer(
        &root,
        vec![
            vec![
                reply(read_request(), levels.clone()),
                reply(question.clone(), before),
                reply(
                    plan_request(LOCKED),
                    plan_reply(std::slice::from_ref(&plan)),
                ),
                ack(&plan),
                reply(
                    json!({"op":"config.safety_asked"}),
                    json!({"op":"config.safety_asked","asked":true}),
                ),
            ],
            vec![reply(read_request(), levels), reply(question, answered)],
        ],
        true,
    );
    let shown = std::cell::RefCell::new(Vec::new());
    let result = offer(
        Some(&path),
        &data,
        None,
        false,
        true,
        |choices, _, _| {
            assert_eq!(choices[3].sentence, r"The setting\u202E is reviewed.");
            Pick::Level(3)
        },
        &|line| shown.borrow_mut().push(line.to_owned()),
    )
    .await
    .unwrap();
    assert_eq!(result.reason, None);
    assert_eq!(
        shown.into_inner(),
        [
            "Locked in a nutshell",
            "  First item.",
            r"  A second\u000Aitem.",
            "  Third item.",
            "  Fourth item.",
            "  Last item.",
        ]
    );
    let marker = safety_asked_path(&directory);
    std::fs::remove_file(&marker).unwrap();
    assert!(offer(
        Some(&path),
        &data,
        None,
        false,
        true,
        |_, _, _| panic!("already answered"),
        &|_| {}
    )
    .await
    .is_none());
    assert!(!marker.exists());
    task.await.unwrap();
}

#[tokio::test]
async fn safety_bare_skips_old_and_recovery_daemons_and_records_an_existing_match() {
    for (response, answered) in [
        (refuse(read_request(), "unknown_control_op"), false),
        (refuse(read_request(), "config_gated"), false),
        (
            reply(
                read_request(),
                levels(vec![setting("daemon", 3)], Some(LOCKED)),
            ),
            true,
        ),
    ] {
        let root = ScratchDir::new("safety-quiet");
        let data = Ok(root.join("data"));
        let (path, task) = script_offer(&root, vec![vec![response]], false);
        assert!(offer(
            Some(&path),
            &data,
            None,
            false,
            true,
            |_, _, _| panic!("unexpected prompt"),
            &|_| {}
        )
        .await
        .is_none());
        assert_eq!(root.join("data/safety-level-asked").exists(), answered);
        task.await.unwrap();
    }
    let root = ScratchDir::new("safety-offline");
    let data = Ok(root.join("data"));
    let offline = root.join("missing-connection.json");
    assert!(offer(
        Some(&offline),
        &data,
        None,
        false,
        true,
        |_, _, _| panic!("offline prompt"),
        &|_| {}
    )
    .await
    .is_none());
    let result = offer(
        Some(&offline),
        &data,
        Some(LOCKED),
        false,
        false,
        |_, _, _| panic!("explicit prompt"),
        &|_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        (result.reason, result.changed),
        (Some(Reason::Failed), Some(false))
    );
    assert!(!root.join("data/safety-level-asked").exists());
}

/// Nobody named a level, so other failures to read stay quiet. This one means
/// that no level can ever be set here: setup says it, each start of `ck` doesn't.
#[tokio::test]
async fn safety_setup_names_a_refusal_for_good_also_without_an_explicit_level() {
    let root = ScratchDir::new("safety-refused");
    let data = Ok(root.join("data"));
    let refusal = || vec![refuse(read_request(), "owner_required")];
    let (path, task) = script(
        &root,
        vec![
            refusal(),
            refusal(),
            vec![refuse(read_request(), "config_busy")],
        ],
    );
    let no_pick = |_: &[SafetyChoice], _, _| panic!("there is nothing to choose");
    for expected in [Some(Reason::Refused), None, None] {
        let outcome = if expected.is_some() {
            offer_with(
                Some(&path),
                &data,
                None,
                true,
                false,
                no_pick,
                &|_| {},
                &|_, _| {},
            )
            .await
        } else {
            offer(Some(&path), &data, None, true, false, no_pick, &|_| {}).await
        };
        assert_eq!(outcome.and_then(|outcome| outcome.reason), expected);
    }
    task.await.unwrap();
}

#[tokio::test]
async fn safety_setup_yes_defaults_to_balanced_but_explicit_level_ignores_marker() {
    let root = ScratchDir::new("safety-yes");
    let data = Ok(root.join("data"));
    let before = levels(vec![setting("daemon", 1)], None);
    let plan = view("daemon", 1);
    let (path, task) = script_offer(
        &root,
        vec![
            vec![
                reply(read_request(), before.clone()),
                reply(plan_request(SafetyLevel::Balanced), plan_reply(&[])),
            ],
            vec![reply(read_request(), before.clone())],
            vec![
                reply(read_request(), before),
                reply(
                    plan_request(LOCKED),
                    plan_reply(std::slice::from_ref(&plan)),
                ),
                ack(&plan),
            ],
        ],
        false,
    );
    let no_pick = |_: &[SafetyChoice], _, _| panic!("--yes or explicit level must not prompt");
    let balanced = offer(Some(&path), &data, None, true, false, no_pick, &|_| {})
        .await
        .unwrap();
    assert_eq!(
        (balanced.level, balanced.reason),
        (SafetyLevel::Balanced, None)
    );
    assert!(
        offer(Some(&path), &data, None, true, false, no_pick, &|_| {})
            .await
            .is_none()
    );
    let locked = offer(
        Some(&path),
        &data,
        Some(LOCKED),
        true,
        false,
        no_pick,
        &|_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        (locked.level, locked.reason, locked.changed),
        (LOCKED, None, Some(true))
    );
    task.await.unwrap();
}

const AFT_FILE: &str = "/srv/cortexkit/aft.jsonc";
const AFT_SENTENCE: &str = "Agent Foundational Toolkit isn't included: CortexKit doesn't accept `format_on_edits` in /srv/cortexkit/aft.jsonc.";
const WHAT_HELPS: &str = "Correct the file or remove that entry, then run: ck safety set locked";

/// A setting of a module whose settings file the service refuses.
fn refused_setting(path: &str) -> Value {
    let mut entry = row("aft", path, Value::Null, json!(3), &[]);
    entry["file_error"] = json!({"code":"value_invalid", "message":"aft: /format_on_edits",
        "path":AFT_FILE, "pointer":"/format_on_edits"});
    entry
}

/// The plan that the service makes for such a module: a refusal and nothing to
/// change.
fn refused_plan() -> Value {
    let mut plan = view("aft", 1);
    plan["plan"]["changeset"]["fields"] = json!([]);
    plan["refusals"] = json!([{"module_id":"aft", "path":"/format_on_edits",
        "code":"value_invalid", "message":"aft: /format_on_edits"}]);
    plan
}

fn finished(outcome: &Outcome) -> Vec<String> {
    let lines = RefCell::new(Vec::new());
    outcome.finish(&|line| lines.borrow_mut().push(line.to_owned()));
    lines.into_inner()
}

/// People who already use a plugin have its settings file, and it can hold a
/// line that CortexKit doesn't know. The other modules get the level.
#[tokio::test]
async fn safety_set_leaves_out_a_module_with_a_refused_settings_file() {
    let root = ScratchDir::new("safety-left-out");
    let (first, refused, last) = (view("daemon", 1), refused_plan(), view("module", 2));
    let (path, task) = script(
        &root,
        vec![vec![
            reply(
                read_request(),
                levels(
                    vec![
                        setting("daemon", 1),
                        refused_setting("/a"),
                        refused_setting("/b"),
                        setting("module", 2),
                    ],
                    None,
                ),
            ),
            reply(
                plan_request(LOCKED),
                plan_reply(&[first.clone(), refused.clone(), last.clone()]),
            ),
            discard(&refused),
            ack(&first),
            ack(&last),
        ]],
    );
    let outcome = run_set(&path).await;
    task.await.unwrap();
    assert_eq!((outcome.reason, outcome.changed), (None, Some(true)));
    assert!(outcome.answered() && !outcome.unfinished());
    assert_eq!(
        outcome.json(),
        json!({"safety_level":"locked", "safety_level_changed":true, "safety_level_left_out":[
            {"module_id":"aft", "file":AFT_FILE, "setting":"/format_on_edits"}]})
    );
    assert_eq!(
        finished(&outcome),
        ["Safety level: Locked (applied)", AFT_SENTENCE, WHAT_HELPS]
    );
    let SetupEvent::StreamNote { line, lines, .. } = outcome.app_note(vec!["Of the level.".into()])
    else {
        panic!("expected the closing note")
    };
    assert_eq!(
        line,
        "Safety level: Locked. You can change it later in Settings."
    );
    assert_eq!(lines, ["Of the level.", AFT_SENTENCE, WHAT_HELPS]);
}

/// The list that the person chose from has the refused module, and the plans
/// don't. That is no change since then, so nobody is asked again.
#[tokio::test]
async fn safety_choice_goes_through_beside_a_refused_settings_file() {
    let root = ScratchDir::new("safety-left-out-choice");
    let (plan, refused) = (view("daemon", 1), refused_plan());
    let (path, task) = script_offer(
        &root,
        vec![vec![
            reply(
                read_request(),
                levels(vec![setting("daemon", 1), refused_setting("/a")], None),
            ),
            reply(
                plan_request(LOCKED),
                plan_reply(&[plan.clone(), refused.clone()]),
            ),
            discard(&refused),
            ack(&plan),
        ]],
        false,
    );
    let data = Ok(root.join("data"));
    let mut picks = 0;
    let pick = |_: &[SafetyChoice], _, _| {
        picks += 1;
        Pick::Level(3)
    };
    let outcome = offer(Some(&path), &data, None, false, true, pick, &|_| {})
        .await
        .unwrap();
    task.await.unwrap();
    assert_eq!((outcome.reason, outcome.left_out.len()), (None, 1));
    assert_eq!(picks, 1);
    assert!(root.join("data/safety-level-asked").exists());
}

/// A plan is applied as a whole or not at all, and a level that changes nothing
/// isn't set. The person still reads which file it is.
#[tokio::test]
async fn safety_set_fails_when_a_refusal_leaves_nothing_to_apply() {
    let mut mixed = refused_plan();
    mixed["plan"]["changeset"]["fields"] = view("daemon", 1)["plan"]["changeset"]["fields"].clone();
    for plans in [vec![refused_plan()], vec![view("module", 2), mixed]] {
        let root = ScratchDir::new("safety-nothing-left");
        let shown = levels(vec![setting("daemon", 1), refused_setting("/a")], None);
        let mut steps = vec![
            reply(read_request(), shown),
            reply(plan_request(LOCKED), plan_reply(&plans)),
        ];
        steps.extend(plans.iter().map(discard));
        let (path, task) = script(&root, vec![steps]);
        let outcome = run_set(&path).await;
        task.await.unwrap();
        assert!(!outcome.answered() && outcome.unfinished());
        assert_eq!(
            outcome.json(),
            json!({"safety_level":null, "safety_level_changed":false, "safety_level_reason":"failed"})
        );
        assert_eq!(
            finished(&outcome),
            ["Safety level Locked: failed", AFT_SENTENCE, WHAT_HELPS]
        );
    }
}

/// The service names no level while a module is left out, so the settings of
/// the others tell whether the lost request was carried out.
#[tokio::test]
async fn safety_lost_reply_counts_beside_a_left_out_module() {
    for (other, reason) in [(3, None), (2, Some(Reason::Failed))] {
        let root = ScratchDir::new("safety-left-out-lost");
        let (plan, refused) = (view("daemon", 1), refused_plan());
        let shown = |value| {
            let entries = vec![
                setting("daemon", value),
                refused_setting("/a"),
                setting("module", other),
            ];
            reply(read_request(), levels(entries, None))
        };
        let (path, task) = script(
            &root,
            vec![
                vec![
                    shown(1),
                    reply(
                        plan_request(LOCKED),
                        plan_reply(&[plan.clone(), refused.clone()]),
                    ),
                    discard(&refused),
                    (apply(&plan), None),
                ],
                vec![shown(3)],
            ],
        );
        let outcome = run_set(&path).await;
        task.await.unwrap();
        assert_eq!((outcome.reason, outcome.changed), (reason, Some(true)));
    }
}

#[test]
fn safety_names_a_refused_settings_file_once_for_all_its_settings() {
    let entries = ["/a", "/b", "/c"].map(refused_setting);
    let status = Levels::new(
        entries
            .into_iter()
            .map(|entry| serde_json::from_value(entry).unwrap())
            .collect(),
        false,
        None,
        None,
        vec![],
    );
    let shown = RefCell::new(Vec::new());
    text::status(&status, &|line| shown.borrow_mut().push(line.to_owned()));
    assert_eq!(
        shown.into_inner(),
        [
            "Safety level: Custom",
            "Settings protection: off",
            "  CortexKit doesn't accept `format_on_edits` in /srv/cortexkit/aft.jsonc.",
        ]
    );
}
