use std::{collections::BTreeMap, fs, path::Path};

use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_control::restore::*;
use subc_protocol::{error_codes, session::Causes, ErrorBody};

const RUN: &str = "rr_9da95001c17845e88500869270afb3aa";
const START: u64 = 1798290000000;
const MODULE: &str = "example";

fn sample_plan() -> plan::Plan {
    plan::Plan::from_value(json!({
        "schema": "cortexkit.restore-plan/v1",
        "this_computer": false,
        "lost": {"name": "Fern Study", "machine_id": "01JTESTACCT00000000000000M", "account_device": "a".repeat(64)},
        "here": {"machine_id": "01JTESTACCT00000000000000N"},
        "joined": false,
        "backup": {"account_id": "01JTESTACCT00000000000000Q", "device": "0d".repeat(16), "manifest_id": "ac".repeat(16), "commit_hash": "b".repeat(64), "made_at_ms": START - 60000},
        "modules": [
            {"module": MODULE, "version": "0.2.0", "how": "copy", "replaces": "folder", "bytes": 1048576,
                "entries": ["example/store"], "comes_back": [{"what": "chats", "count": 2}],
                "lost_here": [{"what": "profiles", "ids": ["profile_example"], "names": ["Juniper"]}]},
            {"module": "astrocyte", "version": "1.0.0", "how": "running", "bytes": 0},
        ],
        "secrets": {},
        "settings": {"plan_sha256": "c".repeat(64), "changes": 2}
    })).unwrap()
}

fn mutation(op: &str) -> RestoreMutationReply {
    RestoreMutationReply { op: op.into() }
}

fn body(body: impl Serialize) -> Value {
    serde_json::to_value(body).unwrap()
}

fn active(run: Option<&str>, half_placed: &[&str], waiting: &[&str]) -> Value {
    let mut reply = RestoreActiveReply::new(run.map(str::to_owned));
    reply
        .extra
        .insert("half_placed".into(), half_placed.iter().copied().collect());
    reply
        .extra
        .insert("waiting".into(), waiting.iter().copied().collect());
    body(reply)
}

fn control_samples(plan: &plan::Plan) -> BTreeMap<&'static str, Value> {
    // The daemon records both outcomes of the question.
    let undo_confirmation: Value =
        serde_json::from_slice(&fs::read(vector_dir().join("undo-confirmation.json")).unwrap())
            .unwrap();
    let storage = json!({"backend": {"backend": "sqlite",
            "path": "/example/data/cortexkit/example/store.db"},
        "isolation": {"kind": "module"}, "module_id": MODULE, "storage_namespace": "default"});
    let begin = RestoreBeginRequest::new(plan.clone());
    let digest = plan.canonical_digest().unwrap();
    let mut samples = BTreeMap::from([
        (
            "source.json",
            json!({"request": RestoreSourceRequest::new(plan.backup.clone()),
                "response": RestoreSourceReply::new(plan.this_computer, plan.lost.clone(), plan.joined)}),
        ),
        (
            "source-plan-not-confirmed.json",
            json!({"request": RestoreSourceRequest::new(plan.backup.clone()),
            "error": ErrorBody::new("plan_not_confirmed", "Connected Devices hasn't sent your account's list of computers yet.").with_detail(json!({
                "module": "callosum",
                "causes": [Cause::new("plan_not_confirmed", "connection").with_module("callosum")],
            }))}),
        ),
        (
            "begin-yes.json",
            json!({"request": begin, "response": RestoreBeginReply { run: RUN.into(), plan_sha256: digest.clone() }}),
        ),
        (
            "begin-no.json",
            json!({"request": begin, "error": ErrorBody::new(error_codes::OPERATOR_DECLINED, "The restore wasn't confirmed.")}),
        ),
        (
            "begin-plan-refused.json",
            json!({"request": begin, "error": ErrorBody::new("plan_not_genuine", "The restore plan disagrees with the signed release.").with_detail(json!({"module": MODULE}))}),
        ),
        (
            "formats.json",
            json!({"request": RestoreFormatsRequest::new(), "response": RestoreFormatsReply::new(vec![RestoreModuleFormats {
                module: MODULE.into(), version: "0.2.0".into(), stores: [("store.db".into(), 14)].into(), formats: [("sessions".into(), 3)].into(),
            }])}),
        ),
        (
            "active.json",
            json!({"request": RestoreActiveRequest::new(), "response": active(Some(RUN), &[], &[]), "idle_response": active(None, &[], &[]), "stopped_response": active(None, &[MODULE], &["other"])}),
        ),
    ]);
    samples.insert("undo-confirmation.json", undo_confirmation.clone());
    let asks = |op: &str, request: Value| json!({"request": request, "response": mutation(op)});
    samples.insert(
        "operator.json",
        json!([
            asks(RESTORE_STOP, body(RestoreStopRequest::new(RUN.into()))),
            asks(RESTORE_RESUME, body(RestoreResumeRequest::new(RUN.into()))),
            asks(
                RESTORE_DISMISS,
                body(RestoreDismissRequest::new(RUN.into()))
            ),
        ]),
    );
    let drive = |record_lost| RestoreDriveAnswer {
        drive: RestoreDriveReply {
            run: RUN.into(),
            plan: plan.clone(),
            plan_sha256: digest.clone(),
            undoing: record_lost,
            installed_check: !record_lost,
        },
        record_lost,
    };
    samples.insert("drive.json", json!({
        "request": RestoreDriveRequest::new(RUN.into()).with_worker("12".repeat(32), 7),
        "response": drive(false),
        "record_lost": drive(true),
        "driven_already": ErrorBody::new("restore_running", "Another connection already drives this restore."),
        "without_drive": {"request": RestoreNextRequest::new(RUN.into()),
            "error": ErrorBody::new("not_the_driver", "This connection doesn't drive the restore.")},
    }));
    let folder = format!("/example/restores/{RUN}/prepared/{MODULE}");
    let undo = format!("/example/restores/{RUN}/undo/{MODULE}");
    let document_sha256 = "d".repeat(64);
    let next = |step| json!({"request": RestoreNextRequest::new(RUN.into()), "response": step});
    let steps: Vec<_> = [
        (MODULE, Phase::Here),
        (STEP_REMOVE_LOST, Phase::Place),
        (MODULE, Phase::Prepare),
        (STEP_SETTINGS, Phase::Place),
        (MODULE, Phase::Check),
        (MODULE, Phase::Place),
        (MODULE, Phase::Start),
        (MODULE, Phase::Undo),
    ].into_iter().enumerate().map(|(index, (module, phase))| {
        let is_data = module == MODULE;
        let has_folder = is_data && matches!(phase, Phase::Prepare | Phase::Check | Phase::Place);
        let step = Step {
            module: module.into(), phase,
            folder: has_folder.then(|| folder.clone().into()),
            undo: (has_folder || phase == Phase::Undo).then(|| undo.clone().into()),
            document_sha256: (has_folder && phase != Phase::Prepare).then(|| document_sha256.clone()),
            storage: is_data.then(|| storage.clone()),
            ..Default::default()
        };
        let opening = index as u64 + 1;
        let open = RestoreOpenStep { opening, attempt: 1, how: is_data.then_some(manifest::How::Copy),
            undo_exists: matches!(phase, Phase::Place | Phase::Undo) && is_data, step };
        let mut sample = next(RestoreNext::Step { step: Box::new(open) });
        sample["done"] = json!({"request": RestoreDoneRequest::new(RUN.into(), opening, RestoreDoneResult::Done).with_journal_rows(opening * 5),
            "response": mutation(RESTORE_DONE)});
        sample
    }).collect();
    samples.insert("next.json", json!({
        "ready": next(RestoreNext::Ready { opening: 2 }),
        "wait": next(RestoreNext::Wait { ms: 250, why: "stopping".into() }),
        "end": next(RestoreNext::End { outcome: RestoreOutcome::Partial }),
        "progress": {"request": RestoreProgressRequest::new(RUN.into(), 3, Some(262144), Some(1048576), Some("bytes".into())),
            "response": RestoreProgressReply { stop: false }},
        "stop_wanted": {"request": RestoreProgressRequest::new(RUN.into(), 3, None, None, None),
            "response": RestoreProgressReply { stop: true }},
        "refused": {"request": RestoreDoneRequest::new(RUN.into(), 3, RestoreDoneResult::Refused {
                code: "no_room".into(), values: BTreeMap::from([("free_bytes".into(), json!(1024))]),
                causes: Causes::new(vec![Cause::new("no_room", "disk").with_module(MODULE)]).ok() })
               .with_journal_rows(15).with_sentence("Free some room for this part's backup, then continue."),
            "response": mutation(RESTORE_DONE)},
        "closed": {"request": RestoreDoneRequest::new(RUN.into(), 1, RestoreDoneResult::Done).with_journal_rows(5),
            "error": ErrorBody::new("step_finished", "This opening has already closed.").with_detail(json!({"opening": 1}))},
    }));
    let check: RestoreOpenStep =
        serde_json::from_value(steps[4]["response"]["step"].clone()).unwrap();
    let run = RestoreRunReply {
        op: RESTORE_RUN.into(),
        run: RUN.into(),
        state: RunState::Running,
        confirmed_at_ms: Some(START),
        plan_sha256: Some(digest),
        plan: Some(plan.clone()),
        step: Some(check.step),
        extra: BTreeMap::from([(
            "finished".into(),
            body([
                RestoreFinishedStep {
                    module: MODULE.into(),
                    phase: Phase::Here,
                    counts: true,
                    result: RestoreFinishedResult::Done,
                },
                RestoreFinishedStep {
                    module: STEP_REMOVE_LOST.into(),
                    phase: Phase::Place,
                    counts: true,
                    result: RestoreFinishedResult::Done,
                },
                RestoreFinishedStep {
                    module: MODULE.into(),
                    phase: Phase::Prepare,
                    counts: false,
                    result: RestoreFinishedResult::Refused {
                        code: "example_folder_unavailable".into(),
                    },
                },
                RestoreFinishedStep {
                    module: MODULE.into(),
                    phase: Phase::Prepare,
                    counts: true,
                    result: RestoreFinishedResult::Done,
                },
                RestoreFinishedStep {
                    module: STEP_SETTINGS.into(),
                    phase: Phase::Place,
                    counts: true,
                    result: RestoreFinishedResult::Done,
                },
            ]),
        )]),
    };
    samples.insert("steps.json", body(steps));
    samples.insert(
        "run.json",
        json!({"request": RestoreRunRequest::new(RUN), "response": run_reply_body(&run).unwrap()}),
    );
    samples.insert("backup-and-prepared.json", json!([
        {"request": RestoreBackupReadyRequest::new(RUN.into(), plan.backup.manifest_id.clone(), plan.backup.commit_hash.clone()), "response": mutation(RESTORE_BACKUP_READY)},
        {"request": RestorePreparedRequest::new(RUN.into(), MODULE.into(), folder.into(), document_sha256), "response": mutation(RESTORE_PREPARED)},
    ]));
    samples
}

fn status_samples() -> BTreeMap<&'static str, Value> {
    let active = RestoreRunStatus {
        run: RUN.into(),
        state: RestoreStatusState::Running,
        lost: RestoreLostComputer {
            name: "Fern Study".into(),
            this_computer: false,
        },
        started_at_ms: START - 1000,
        confirmed_at_ms: START,
        ended_at_ms: None,
        expires_at_ms: START + 7 * 86_400_000,
        step: Some(RestoreStatusStep {
            phase: "prepare".into(),
            module: Some(MODULE.into()),
        }),
        changed: true,
        lost_removed: true,
        alive: true,
        undoing: false,
        can: vec![RestoreAction::Stop],
        modules: vec![
            RestoreModuleStatus {
                module: MODULE.into(),
                state: RestoreModuleState::Preparing,
                done_bytes: Some(262144),
                total_bytes: Some(1048576),
                causes: None,
            },
            RestoreModuleStatus {
                module: "astrocyte".into(),
                state: RestoreModuleState::Waiting,
                done_bytes: None,
                total_bytes: None,
                causes: None,
            },
        ],
        causes: vec![],
        summary: None,
    };
    let cut = RestoreRunStatus {
        alive: false,
        ..active.clone()
    };
    let cause = Cause::new("spending_history_here", "limit").with_module("astrocyte");
    let refused = RestoreRunStatus {
        state: RestoreStatusState::Stopped,
        changed: false,
        lost_removed: false,
        step: None,
        alive: false,
        ended_at_ms: Some(START + 1000),
        can: vec![RestoreAction::TryAgain, RestoreAction::Dismiss],
        summary: Some("The restore stopped. Nothing changed.".into()),
        causes: vec![cause.clone()],
        modules: vec![
            RestoreModuleStatus {
                state: RestoreModuleState::AsBefore,
                done_bytes: None,
                total_bytes: None,
                ..active.modules[0].clone()
            },
            RestoreModuleStatus {
                state: RestoreModuleState::LeftOut,
                causes: Causes::new(vec![cause]).ok(),
                ..active.modules[1].clone()
            },
        ],
        ..active.clone()
    };
    let stopped = RestoreRunStatus {
        state: RestoreStatusState::Stopped,
        alive: false,
        ended_at_ms: Some(START + 120000),
        can: vec![RestoreAction::TryAgain, RestoreAction::Dismiss],
        causes: vec![Cause::new("backup_not_ready", "connection").with_module("subc")],
        summary: Some("The restore stopped. Nothing on this computer changed. ‹Fern Study› has left your account.".into()),
        step: None,
        ..active.clone()
    };
    let partial = RestoreRunStatus {
        state: RestoreStatusState::Partial,
        can: vec![
            RestoreAction::TryAgain,
            RestoreAction::Undo,
            RestoreAction::Dismiss,
        ],
        modules: vec![
            RestoreModuleStatus {
                state: RestoreModuleState::Held,
                done_bytes: Some(1048576),
                causes: Causes::new(vec![
                    Cause::new("update_required", "update").with_module(MODULE)
                ])
                .ok(),
                ..active.modules[0].clone()
            },
            RestoreModuleStatus {
                state: RestoreModuleState::Back,
                ..active.modules[1].clone()
            },
        ],
        causes: vec![],
        summary: Some("Some modules weren't brought back.".into()),
        step: None,
        ..stopped.clone()
    };
    let expired = RestoreRunStatus {
        state: RestoreStatusState::Expired,
        can: vec![RestoreAction::Undo, RestoreAction::Dismiss],
        summary: Some("The restore expired.".into()),
        ..partial.clone()
    };
    let undoing = RestoreRunStatus {
        state: RestoreStatusState::Running,
        undoing: true,
        alive: true,
        can: vec![RestoreAction::Stop],
        ended_at_ms: None,
        step: Some(RestoreStatusStep {
            phase: "undo".into(),
            module: Some(MODULE.into()),
        }),
        summary: None,
        ..partial.clone()
    };
    let todo = RestoreTodoRow {
        id: "todo_1".into(),
        module: MODULE.into(),
        code: "switch_on".into(),
        group: "settings".into(),
        values: [("count".into(), CauseValue::Integer(3))].into(),
        done: false,
    };
    let done = RestoreRunStatus {
        state: RestoreStatusState::Done,
        alive: false,
        ended_at_ms: Some(START + 180000),
        can: vec![RestoreAction::Undo, RestoreAction::Dismiss],
        step: None,
        modules: active
            .modules
            .iter()
            .map(|row| RestoreModuleStatus {
                state: RestoreModuleState::Back,
                done_bytes: None,
                total_bytes: None,
                ..row.clone()
            })
            .collect(),
        ..active.clone()
    };
    let done = RestoreStatus {
        recent: vec![RestoreRecentRun {
            run: RUN.into(),
            state: RestoreStatusState::Done,
            lost: RestoreRecentComputer {
                name: active.lost.name.clone(),
            },
            started_at_ms: START - 1000,
            ended_at_ms: START + 180000,
            changed: true,
            lost_removed: true,
        }],
        todo: Some(RestoreTodoList {
            run: RUN.into(),
            rows: vec![todo.clone()],
        }),
        run: Some(done),
    };
    let done = RestoreStatusNow {
        facts: RestoreStatusFacts {
            blocks_update: false,
            prior_undo_confirmed_at_ms: Some(START),
        },
        status: done,
    };
    // A program that knows only the published type still reads what the service sends.
    let watched = |status: &RestoreStatusNow| {
        let event = json!({"kind": "status", "status": status});
        let RestoreWatchEvent::Status { status: read } =
            serde_json::from_value(event.clone()).unwrap()
        else {
            panic!("another event")
        };
        assert_eq!(read, status.status);
        let mut event = event;
        with_backup_day(&mut event["status"]);
        event
    };
    let cases = [
        ("status-running.json", active),
        ("status-cut.json", cut),
        ("status-refused.json", refused),
        ("status-stopped.json", stopped),
        ("status-partial.json", partial),
        ("status-expired.json", expired),
        ("status-undoing.json", undoing),
    ];
    let reply = |status: RestoreStatusNow| {
        let mut reply = body(RestoreStatusReply::from(status));
        with_backup_day(&mut reply);
        reply
    };
    let mut samples = BTreeMap::new();
    let mut events = Vec::new();
    for (name, run) in cases {
        let status = RestoreStatusNow {
            facts: RestoreStatusFacts {
                blocks_update: matches!(
                    run.state,
                    RestoreStatusState::Running
                        | RestoreStatusState::Stopped
                        | RestoreStatusState::Expired
                ),
                ..Default::default()
            },
            status: RestoreStatus {
                run: Some(run),
                ..Default::default()
            },
        };
        let mut event = watched(&status);
        let mut reply = reply(status);
        if name == "status-refused.json" {
            let sentence = json!("This computer already has spending history.");
            for status in [&mut event["status"], &mut reply] {
                status["run"]["sentence"] = sentence.clone();
                status["run"]["modules"][1]["sentence"] = sentence.clone();
            }
        }
        events.push(event);
        samples.insert(name, reply);
    }
    events.push(watched(&done));
    samples.insert("status-done-unnamed.json", reply(unnamed(&done)));
    samples.insert("status-done.json", reply(done));
    samples.insert(
        "watch.json",
        json!({"request": RestoreWatchRequest::new(), "events": events}),
    );
    samples.insert("todo.json", json!([
        {"request": RestoreTodoAddRequest::new(RUN.into(), vec![todo]), "response": mutation(RESTORE_TODO_ADD)},
        {"request": RestoreTodoRequest::new("todo_1".into(), true), "response": mutation(RESTORE_TODO)},
        // A module marks its own rows by their code. In the second example the run's
        // list is gone, so there is no row to mark.
        {"request": RestoreOwnTodoRequest::new(RUN.into(), "switch_on".into(), true), "response": mutation(RESTORE_TODO)},
        {"request": RestoreOwnTodoRequest::new(format!("rr_{}", "0".repeat(32)), "switch_on".into(), true),
            "response": {"code": "run_unknown", "message": "The restore run is unknown."}},
    ]));
    samples
}

/// The service writes this member into the JSON of a run; the published types don't have it.
/// A finished run whose backup doesn't say which computer it came from: no name, nothing
/// removed from the account, and a task that asks the person to do that.
fn unnamed(done: &RestoreStatusNow) -> RestoreStatusNow {
    let mut now = done.clone();
    let status = &mut now.status;
    let run = status.run.as_mut().unwrap();
    run.lost.name.clear();
    run.lost_removed = false;
    for run in &mut status.recent {
        run.lost.name.clear();
        run.lost_removed = false;
    }
    let row = |number: u8, code: &str| RestoreTodoRow {
        id: format!("todo_{number}"),
        module: "ck".into(),
        code: code.into(),
        group: "sign_in".into(),
        values: Default::default(),
        done: false,
    };
    status.todo.as_mut().unwrap().rows = vec![row(1, "pair_phone"), row(2, "remove_lost_computer")];
    now
}

fn with_backup_day(status: &mut Value) {
    if let Some(run) = status.get_mut("run") {
        run["backup_made_at_ms"] = json!(START - 60_000);
    }
    for run in status["recent"].as_array_mut().unwrap() {
        run["backup_made_at_ms"] = json!(START - 60_000);
    }
}

#[test]
fn restore_vectors_match_wire_types() {
    let root =
        std::env::var_os("RESTORE_VECTOR_DIR").map_or_else(vector_dir, std::path::PathBuf::from);
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let mut sums = String::new();
    for (name, value) in control_samples(&sample_plan())
        .into_iter()
        .chain(status_samples())
    {
        let mut bytes = serde_json::to_vec_pretty(&sorted(value)).unwrap();
        bytes.push(b'\n');
        use std::fmt::Write as _;
        writeln!(sums, "{:x}  {name}", Sha256::digest(&bytes)).unwrap();
        record_or_compare(&root.join(name), &bytes, update);
    }
    record_or_compare(&root.join("SHA256SUMS"), sums.as_bytes(), update);
}

/// The samples have their keys in order, also in a build where another crate turns on
/// serde_json's `preserve_order`.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let map: std::collections::BTreeMap<_, _> = map
                .into_iter()
                .map(|(key, value)| (key, sorted(value)))
                .collect();
            Value::Object(map.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

fn vector_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/restore-run-v1")
}

fn record_or_compare(path: &Path, bytes: &[u8], update: bool) {
    if update {
        fs::write(path, bytes).unwrap();
    } else {
        assert_eq!(
            fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
            bytes,
            "{}",
            path.display()
        );
    }
}

#[test]
fn restore_roundtrip_keeps_the_confirmed_digest_and_open_words() {
    let plan = sample_plan();
    let bytes = serde_json::to_vec(&RestoreBeginRequest::new(plan.clone())).unwrap();
    let decoded: RestoreBeginRequest = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        decoded.plan.canonical_digest().unwrap(),
        plan.canonical_digest().unwrap()
    );
    let run: RestoreRunReply =
        serde_json::from_value(control_samples(&plan)["run.json"]["response"].clone()).unwrap();
    run.verify_running(RUN).unwrap();
    let mut status = status_samples()["status-running.json"].clone();
    status["run"]["state"] = json!("future_state");
    status["run"]["can"][0] = json!("future_action");
    status["run"]["modules"][0]["state"] = json!("future_module_state");
    let reply: RestoreStatusReply = serde_json::from_value(status.clone()).unwrap();
    // The published type passes over what it doesn't know, here the backup's day.
    let run = status["run"].as_object_mut().unwrap();
    assert!(run.remove("backup_made_at_ms").is_some());
    assert_eq!(body(reply), status);
    let mut plan = body(RestoreBeginRequest::new(plan));
    plan["plan"]["modules"][0]["comes_back"][0]["what"] = json!("future_kind");
    plan["plan"]["modules"][0]["lost_here"][0]["what"] = json!("another_future_kind");
    assert_eq!(
        body(serde_json::from_value::<RestoreBeginRequest>(plan.clone()).unwrap()),
        plan
    );
}
