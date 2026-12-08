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

fn plan_request(level: SafetyLevel) -> Value {
    json!({"op":"config.plan_level", "level":level})
}

fn plan_reply(plans: &[Value]) -> Value {
    json!({"op":"config.plan_level", "plans":plans})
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
        ("unknown_control_op", "failed"),
    ] {
        let plan = view("daemon", 1);
        let root = ScratchDir::new("safety-outcome");
        let mut steps = vec![reply(read_request(), initial.clone())];
        if matches!(
            code,
            "config_busy" | "config_gated" | "config_unavailable" | "unknown_control_op"
        ) {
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
    let (path, task) = script(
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
    );
    let marker = Ok(root.join("safety-level-asked"));
    let mut shown = Vec::new();
    let result = offer(
        Some(&path),
        &marker,
        None,
        false,
        true,
        |choices, index| {
            shown.push((index, choices[3].details.clone()));
            assert!(shown.len() <= 2);
            Some(3)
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
    result.finish(&marker, &|_| {});
    assert!(marker.as_ref().unwrap().exists());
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
        let (path, task) = script(
            &root,
            vec![vec![
                reply(read_request(), levels(vec![setting("daemon", 1)], None)),
                reply(
                    plan_request(LOCKED),
                    plan_reply(std::slice::from_ref(&view)),
                ),
                discard(&view),
            ]],
        );
        let marker = Ok(root.join("safety-level-asked"));
        let mut picks = 0;
        let result = offer(
            Some(&path),
            &marker,
            None,
            false,
            true,
            |_, _| {
                picks += 1;
                Some(3)
            },
            &|_| {},
        )
        .await
        .unwrap();
        assert_eq!(
            (result.reason, result.changed, picks),
            (Some(Reason::Failed), Some(false), 1)
        );
        result.finish(&marker, &|_| {});
        assert!(!marker.as_ref().unwrap().exists());
        task.await.unwrap();
    }
}

#[tokio::test]
async fn safety_bare_question_dismissal_decline_and_marker() {
    let root = ScratchDir::new("safety-question");
    let marker = Ok(root.join("safety-level-asked"));
    let before = levels(vec![setting("daemon", 1)], None);
    let plan = view("daemon", 1);
    let (path, task) = script(
        &root,
        vec![
            vec![reply(read_request(), before.clone())],
            vec![
                reply(read_request(), before),
                reply(
                    plan_request(LOCKED),
                    plan_reply(std::slice::from_ref(&plan)),
                ),
                refuse(apply(&plan), "approval_declined"),
                discard(&plan),
            ],
        ],
    );
    assert!(offer(
        Some(&path),
        &marker,
        None,
        false,
        false,
        |_, _| panic!("nonterminal prompt"),
        &|_| {}
    )
    .await
    .is_none());
    let mut picks = 0;
    assert!(offer(
        Some(&path),
        &marker,
        None,
        false,
        true,
        |_, _| {
            picks += 1;
            None
        },
        &|_| {}
    )
    .await
    .is_none());
    assert_eq!(picks, 1);
    assert!(!marker.as_ref().unwrap().exists());
    let result = offer(
        Some(&path),
        &marker,
        None,
        false,
        true,
        |_, _| Some(3),
        &|_| {},
    )
    .await
    .unwrap();
    assert_eq!(result.reason, Some(Reason::Declined));
    result.finish(&marker, &|_| {});
    assert!(marker.as_ref().unwrap().exists());
    assert!(offer(
        Some(&path),
        &marker,
        None,
        false,
        true,
        |_, _| panic!("prompt after decline"),
        &|_| {}
    )
    .await
    .is_none());
    assert!(offer(
        Some(&path),
        &marker,
        None,
        true,
        false,
        |_, _| panic!("prompt after decline"),
        &|_| {}
    )
    .await
    .is_none());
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
        let marker = Ok(root.join("safety-level-asked"));
        let (path, task) = script(&root, vec![vec![response]]);
        assert!(offer(
            Some(&path),
            &marker,
            None,
            false,
            true,
            |_, _| panic!("unexpected prompt"),
            &|_| {}
        )
        .await
        .is_none());
        assert_eq!(marker.as_ref().unwrap().exists(), answered);
        task.await.unwrap();
    }
    let root = ScratchDir::new("safety-offline");
    let marker = Ok(root.join("safety-level-asked"));
    let offline = root.join("missing-connection.json");
    assert!(offer(
        Some(&offline),
        &marker,
        None,
        false,
        true,
        |_, _| panic!("offline prompt"),
        &|_| {}
    )
    .await
    .is_none());
    let result = offer(
        Some(&offline),
        &marker,
        Some(LOCKED),
        false,
        false,
        |_, _| panic!("explicit prompt"),
        &|_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        (result.reason, result.changed),
        (Some(Reason::Failed), Some(false))
    );
    result.finish(&marker, &|_| {});
    assert!(!marker.as_ref().unwrap().exists());
}

#[tokio::test]
async fn safety_setup_yes_defaults_to_balanced_but_explicit_level_ignores_marker() {
    let root = ScratchDir::new("safety-yes");
    let marker = Ok(root.join("safety-level-asked"));
    let before = levels(vec![setting("daemon", 1)], None);
    let plan = view("daemon", 1);
    let (path, task) = script(
        &root,
        vec![
            vec![
                reply(read_request(), before.clone()),
                reply(plan_request(SafetyLevel::Balanced), plan_reply(&[])),
            ],
            vec![
                reply(read_request(), before),
                reply(
                    plan_request(LOCKED),
                    plan_reply(std::slice::from_ref(&plan)),
                ),
                ack(&plan),
            ],
        ],
    );
    let no_pick =
        |_: &[ck_ui::setup::SafetyChoice], _| panic!("--yes or explicit level must not prompt");
    let balanced = offer(Some(&path), &marker, None, true, false, no_pick, &|_| {})
        .await
        .unwrap();
    assert_eq!(
        (balanced.level, balanced.reason),
        (SafetyLevel::Balanced, None)
    );
    balanced.finish(&marker, &|_| {});
    assert!(
        offer(Some(&path), &marker, None, true, false, no_pick, &|_| {})
            .await
            .is_none()
    );
    let locked = offer(
        Some(&path),
        &marker,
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
