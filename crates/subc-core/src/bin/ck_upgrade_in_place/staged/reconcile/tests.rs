use serde_json::json;
use subc_protocol::{Flags, Priority};
use subc_transport::write_frame;
use tokio::io::duplex;

use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const D: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const PID: u32 = 4321;
const CALLED: u64 = 10_000;
const CORR: u64 = 3;

fn startup() -> StartupIdentity {
    read(&json!({
        "pid": PID, "executable": "/private/fixture/daemon", "core_version": "1.0.0",
        "build_git_sha": null, "executable_sha256": "0".repeat(64),
    }))
    .unwrap()
}

fn commit(original: &StartupIdentity) -> Commit<'_> {
    Commit {
        attempt_id: A,
        digest: D,
        original,
        called_at_ms: CALLED,
        promise: None,
    }
}

fn described() -> Value {
    json!({
        "op": "server.describe", "pid": PID, "uptime_ms": 100,
        "counters": {
            "daemon_identity": {
                "pid": PID, "executable": "/private/fixture/daemon", "executable_sha256": D,
                "core_version": "1.1.0", "build_git_sha": null,
            },
            "last_upgrade": {
                "attempt_id": A, "started_at_ms": CALLED, "outcome": "upgraded",
                "modules": [
                    {"id": "active", "disposition": "resumed"},
                    {"id": "inactive", "disposition": "stopped"},
                ],
            },
        },
    })
}

fn receipt() -> Value {
    json!({
        "outcome": "exec_started", "attempt_id": A,
        "expected": {"core_version": "1.1.0", "build_git_sha": null},
        "carried": ["active"], "restarting": [], "refusals_tracked": 0,
        "refusals_unconfirmed": 0, "settled_in_time": true,
        "unacknowledged_connections": 0, "unacknowledged_tasks": 0,
    })
}

fn promise(receipt: Value) -> Promise {
    let Some(ReplyEvidence::Receipt(promise)) =
        reply_evidence(&frame(FrameType::Response, 0, CORR, receipt), A)
    else {
        panic!("expected a receipt, not completion");
    };
    promise
}

fn frame(ty: FrameType, channel: u16, corr: u64, body: Value) -> Frame {
    raw_frame(ty, channel, corr, &serde_json::to_string(&body).unwrap())
}

fn raw_frame(ty: FrameType, channel: u16, corr: u64, body: &str) -> Frame {
    Frame::build(
        ty,
        Flags::new(false, Priority::Interactive, false),
        channel,
        u32::from(channel != 0),
        corr,
        body.as_bytes().to_vec(),
    )
    .unwrap()
}

#[test]
fn staged_reconciliation_rejects_duplicate_commit_error_evidence() {
    let duplicate_id = format!(
        r#"{{"code":"upgrade_executable_mismatch","message":"fixture","detail":{{"attempt_id":"{OTHER}","\u0061ttempt_id":"{A}"}}}}"#
    );
    let duplicate_code = format!(
        r#"{{"code":"upgrade_executable_mismatch","code":"upgrade_failed","message":"fixture","detail":{{"attempt_id":"{A}","stage":"resume"}}}}"#
    );
    for (field, body) in [("attempt_id", duplicate_id), ("code", duplicate_code)] {
        assert!(
            reply_evidence(&raw_frame(FrameType::Error, 0, CORR, &body), A).is_none(),
            "duplicate {field} must not establish a rejection or handover failure"
        );
    }
}

#[test]
fn staged_reconciliation_rejects_duplicate_describe_evidence() {
    let original = startup();
    let commit = commit(&original);
    let valid = described().to_string();
    let duplicate_id = valid.replace(
        &format!(r#""attempt_id":"{A}""#),
        &format!(r#""attempt_id":"{OTHER}","attempt_id":"{A}""#),
    );
    let duplicate_outcome = valid.replace(
        r#""outcome":"upgraded""#,
        r#""outcome":"upgraded","outcome":"failed""#,
    );
    for (field, body) in [("attempt_id", duplicate_id), ("outcome", duplicate_outcome)] {
        let frame = raw_frame(FrameType::Response, 0, 1, &body);
        let evidence = observation_body(&frame)
            .and_then(|description| describe_evidence(&description, &commit, CALLED));
        assert!(
            evidence.is_none(),
            "duplicate {field} must not establish a handover result"
        );
    }
}

#[test]
fn staged_reconciliation_rejects_ambiguous_module_evidence() {
    let original = startup();
    let commit = commit(&original);
    let Some(PollEvidence::CheckRoster(cohort)) = describe_evidence(&described(), &commit, CALLED)
    else {
        panic!("expected a roster check for the matching upgraded attempt");
    };
    for body in [
        r#"{"op":"supervisor.list","modules":[{"module_id":"active","state":"running","live":false,"live":true}]}"#,
        r#"{"op":"supervisor.list","modules":[{"module_id":"active","state":"running","live":false},{"module_id":"active","state":"running","live":true}]}"#,
    ] {
        let frame = raw_frame(FrameType::Response, 0, 2, body);
        assert!(!observation_body(&frame).is_some_and(|roster| roster_live(&cohort, &roster)));
    }
    let mut description = described();
    description["counters"]["last_upgrade"]["modules"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "active", "disposition": "blocked"}));
    assert!(describe_evidence(&description, &commit, CALLED).is_none());
}

#[test]
fn staged_reconciliation_requires_digest_and_expected_build_even_with_receipt() {
    let original = startup();
    let mut commit = commit(&original);
    let promise = promise(receipt());
    assert_eq!(promise.build.core_version, "1.1.0");
    assert_eq!(promise.build.build_git_sha, None);
    commit.promise = Some(promise);
    assert!(matches!(
        describe_evidence(&described(), &commit, CALLED),
        Some(PollEvidence::CheckRoster(_))
    ));

    for (field, wrong) in [
        ("executable_sha256", json!("0".repeat(64))),
        ("core_version", json!("1.2.0")),
        ("build_git_sha", json!("c".repeat(40))),
        ("executable", json!("/other/daemon")),
        ("pid", json!(PID + 1)),
    ] {
        let mut reply = described();
        reply["counters"]["daemon_identity"][field] = wrong;
        assert!(
            describe_evidence(&reply, &commit, CALLED).is_none(),
            "wrong {field}"
        );
        let mut reply = described();
        reply["counters"]["daemon_identity"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(
            describe_evidence(&reply, &commit, CALLED).is_none(),
            "missing {field}"
        );
    }
}

#[test]
fn staged_reconciliation_never_adopts_receipt_or_poll_ids() {
    let original = startup();
    let commit = commit(&original);
    for wrong in [json!(OTHER), Value::Null] {
        let mut reply = receipt();
        reply["attempt_id"] = wrong.clone();
        assert!(reply_evidence(&frame(FrameType::Response, 0, CORR, reply), A).is_none());

        for (started_at, outcome) in [
            (CALLED - 1, "upgraded"),
            (CALLED + 1, "upgraded"),
            (CALLED + 1, "failed"),
        ] {
            let mut reply = described();
            let attempt = &mut reply["counters"]["last_upgrade"];
            attempt["attempt_id"] = wrong.clone();
            attempt["started_at_ms"] = json!(started_at);
            attempt["outcome"] = json!(outcome);
            assert!(describe_evidence(&reply, &commit, CALLED).is_none());
        }
    }

    let mut incomplete = receipt();
    incomplete["expected"]
        .as_object_mut()
        .unwrap()
        .remove("build_git_sha");
    assert!(reply_evidence(&frame(FrameType::Response, 0, CORR, incomplete), A).is_none());
}

#[test]
fn staged_reconciliation_distinguishes_rejection_handover_and_blocked_health() {
    for (code, expected) in [
        (
            "upgrade_executable_mismatch",
            Completion::Rejected {
                code: "upgrade_executable_mismatch".into(),
                detail: None,
            },
        ),
        (
            UPGRADE_FAILED,
            Completion::HandoverFailed("handover_write".into()),
        ),
    ] {
        for id in [json!(A), json!(OTHER), Value::Null] {
            let error = frame(
                FrameType::Error,
                0,
                CORR,
                json!({
                    "code": code, "message": "fixture", "detail": {"attempt_id": id, "stage": "handover_write"},
                }),
            );
            match reply_evidence(&error, A) {
                Some(ReplyEvidence::Final(completion)) if id == A => {
                    assert_eq!(completion, expected)
                }
                None if id != A => (),
                _ => panic!("bad classification for {code} with id {id}"),
            }
        }
    }

    let original = startup();
    let commit = commit(&original);
    let mut reply = described();
    reply["counters"]["last_upgrade"]["modules"][0]["disposition"] = json!("blocked");
    assert!(matches!(
        describe_evidence(&reply, &commit, CALLED),
        Some(PollEvidence::Blocked)
    ));
    reply["counters"]["last_upgrade"]["outcome"] = json!("failed");
    reply["counters"]["last_upgrade"]["stage"] = json!("resume");
    assert!(
        matches!(describe_evidence(&reply, &commit, CALLED), Some(PollEvidence::Final(Completion::HandoverFailed(stage))) if stage == "resume")
    );
}

#[test]
fn only_refusals_known_to_precede_the_handover_are_final() {
    let evidence = |code: &str, detail: Value| {
        let mut detail = detail;
        detail["attempt_id"] = json!(A);
        reply_evidence(
            &frame(
                FrameType::Error,
                0,
                CORR,
                json!({"code": code, "message": "fixture", "detail": detail}),
            ),
            A,
        )
    };
    for (code, reason) in [
        (UPGRADE_BUSY, Some("settings")),
        (UPGRADE_BUSY, Some("module_lifecycle")),
        (UPGRADE_BUSY, Some("retained_children")),
        (UPGRADE_BUSY, Some("correlation")),
        (UPGRADE_NOT_PREPARED, None),
        (UPGRADE_IN_PLACE_UNSUPPORTED, None),
        (UPGRADE_EXECUTABLE_MISMATCH, None),
        (UPGRADE_SIGNATURE_MISMATCH, None),
        (UPGRADE_TARGET_INCOMPATIBLE, None),
        ("unsupported_control_frame", None),
        ("config_gated", None),
    ] {
        let detail = reason.map_or(json!({}), |reason| json!({"reason": reason}));
        let Some(ReplyEvidence::Final(completion)) = evidence(code, detail) else {
            panic!("{code}/{reason:?} must be final");
        };
        assert_eq!(
            completion,
            Completion::Rejected {
                code: code.into(),
                detail: reason.map(str::to_owned),
            }
        );
    }
    // Another upgrade or a shutdown is already changing what runs, and nobody
    // knows what the others mean.
    for (code, detail) in [
        (UPGRADE_BUSY, json!({"reason": "upgrade"})),
        (UPGRADE_BUSY, json!({"reason": "shutdown"})),
        (UPGRADE_BUSY, json!({"reason": "added_in_a_later_version"})),
        (UPGRADE_BUSY, json!({})),
        ("added_in_a_later_version", json!({"reason": "settings"})),
    ] {
        assert!(
            evidence(code, detail.clone()).is_none(),
            "{code} {detail} must be polled for"
        );
    }
}

#[test]
fn every_module_of_the_receipt_must_come_back_running() {
    let original = startup();
    let mut commit = commit(&original);
    let mut wider = receipt();
    wider["restarting"] = json!(["other"]);
    commit.promise = Some(promise(wider));
    let report = |rows: Value| {
        let mut reply = described();
        reply["counters"]["last_upgrade"]["modules"] = rows;
        describe_evidence(&reply, &commit, CALLED)
    };
    let row = |id: &str, disposition: &str| json!({"id": id, "disposition": disposition});
    for active in ["resumed", "restarted"] {
        let Some(PollEvidence::CheckRoster(cohort)) =
            report(json!([row("active", active), row("other", "restarted")]))
        else {
            panic!("a complete report must go on to the live list");
        };
        // The live list must have all of them too.
        let live = |ids: &[&str]| {
            let modules: Vec<_> = ids
                .iter()
                .map(|id| json!({"module_id": id, "state": "running", "live": true}))
                .collect();
            roster_live(
                &cohort,
                &json!({"op": "supervisor.list", "modules": modules}),
            )
        };
        assert!(live(&["active", "other"]));
        assert!(!live(&["active"]));
        assert!(!live(&["other"]));
    }
    for rows in [
        json!([]),
        json!([row("active", "resumed")]),
        json!([row("other", "restarted")]),
        json!([row("active", "resumed"), row("other", "stopped")]),
    ] {
        assert!(report(rows.clone()).is_none(), "{rows}");
    }
}

#[test]
fn module_health_is_ignored_until_the_running_program_is_identified() {
    let original = startup();
    let mut commit = commit(&original);
    commit.promise = Some(promise(receipt()));
    let mut blocked = described();
    blocked["counters"]["last_upgrade"]["modules"][0]["disposition"] = json!("blocked");
    assert!(matches!(
        describe_evidence(&blocked, &commit, CALLED),
        Some(PollEvidence::Blocked)
    ));
    for (field, wrong) in [
        ("executable_sha256", json!("0".repeat(64))),
        ("executable_sha256", Value::Null),
        ("core_version", json!("1.0.0")),
        ("pid", json!(PID + 1)),
    ] {
        let mut reply = blocked.clone();
        reply["counters"]["daemon_identity"][field] = wrong;
        assert!(
            describe_evidence(&reply, &commit, CALLED).is_none(),
            "wrong {field}"
        );
    }
}

#[test]
fn staged_reconciliation_cold_failure_requires_new_pid_qualifying_start_and_exact_failed_record() {
    let original = startup();
    let commit = commit(&original);
    let now = CALLED + 100;
    let mut reply = described();
    reply["pid"] = json!(PID + 1);
    reply["counters"] = json!({});
    assert!(describe_evidence(&reply, &commit, now).is_none());

    reply["counters"]["last_upgrade"] =
        json!({"outcome": "failed", "stage": "daemon_restarted_cold", "attempt_id": A});
    assert!(
        matches!(describe_evidence(&reply, &commit, now), Some(PollEvidence::Final(Completion::HandoverFailed(stage))) if stage == "daemon_restarted_cold")
    );
    for (field, wrong) in [
        ("pid", json!(PID)),
        ("uptime_ms", json!(101)),
        ("uptime_ms", Value::Null),
    ] {
        let mut reply = reply.clone();
        reply[field] = wrong;
        assert!(describe_evidence(&reply, &commit, now).is_none(), "{field}");
    }
    for (field, wrong) in [
        ("attempt_id", json!(OTHER)),
        ("attempt_id", Value::Null),
        ("outcome", json!("upgraded")),
        ("stage", json!("resume")),
    ] {
        let mut reply = reply.clone();
        reply["counters"]["last_upgrade"][field] = wrong;
        assert!(describe_evidence(&reply, &commit, now).is_none(), "{field}");
    }
}

#[tokio::test(start_paused = true)]
async fn staged_reconciliation_ignores_unrelated_envelopes_and_stops_waiting_for_receipt() {
    let start = Instant::now();
    let (mut client, mut peer) = duplex(4096);
    for (channel, corr) in [(1, CORR), (0, CORR - 1)] {
        write_frame(
            &mut peer,
            &frame(FrameType::Response, channel, corr, receipt()),
        )
        .await
        .unwrap();
    }
    assert!(receive_reply(&mut client, CORR, A).await.is_none());
    assert_eq!(start.elapsed(), time::Duration::from_secs(120));
}

#[cfg(target_os = "linux")]
mod polling;
