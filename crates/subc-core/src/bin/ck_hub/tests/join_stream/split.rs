use super::*;
use crate::ck_hub::{split as protocol, REGISTRY};

const INCIDENT: &str = "fafafafafafafafafafafafafafafafa";
const KEEP: &str = "00000000000000000000000000000004";
const REMOVE: &str = "00000000000000000000000000000005";
const MISSING: &str = "fedcba9876543210fedcba9876543210";

fn served(text: &str) -> Value {
    serde_json::from_str::<Value>(text).unwrap()[0]["reply"].clone()
}

fn report() -> Value {
    served(include_str!("../split-wire/report.json"))
}
fn applying() -> Value {
    served(include_str!("../split-wire/apply-running.json"))
}
fn waiting() -> Value {
    served(include_str!(
        "../split-wire/status-waiting-permissions.json"
    ))
}
fn done() -> Value {
    served(include_str!("../split-wire/status-done.json"))
}

fn split_start() -> Calls {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.expect(
        REGISTRY,
        protocol::STATUS,
        json!({}),
        Ok(json!({"result":{"state":"pending_review", "incident_id": INCIDENT}})),
    );
    calls
}

fn split_report(calls: &mut Calls, report: &Value) {
    calls.expect(REGISTRY, protocol::REPORT, json!({}), Ok(report.clone()));
}

fn split_apply(
    calls: &mut Calls,
    report: &Value,
    choices: Value,
    result: Result<Value, CallFailure>,
) {
    calls.expect(
        REGISTRY,
        protocol::APPLY,
        json!({"report_digest":report["result"]["report_digest"], "choices":choices}),
        result,
    );
}

fn witnesses(calls: &mut Calls) {
    let data: Value =
        serde_json::from_str(include_str!("../split-wire/computers-read.json")).unwrap();
    let direct = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["caller"] == "direct")
        .unwrap();
    let mut computers = direct["reply"].clone();
    computers["computers"][0]["machine_id"] = json!(MISSING);
    calls.expect(
        "callosum",
        "callosum.computers_read",
        json!({}),
        Ok(json!({"result":computers})),
    );
}

const ACCEPT: Answer = Answer::Lines(&[
    r#"{"type":"answer","id":ID,"choice":0,"choices":{"00000000000000000000000000000005":"leave"}}"#,
]);

#[tokio::test(start_paused = true)]
async fn join_stream_split_refuses_four_bad_choice_lines_before_accepting() {
    let mut calls = split_start();
    let report = report();
    split_report(&mut calls, &report);
    split_apply(
        &mut calls,
        &report,
        json!({(REMOVE):"leave_untouched"}),
        Ok(applying()),
    );
    calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(waiting()));
    witnesses(&mut calls);
    let bad_then_valid = Answer::Lines(&[
        r#"{"type":"answer","id":ID,"choice":0}"#,
        r#"{"type":"answer","id":ID,"choice":0,"choices":{"00000000000000000000000000000005":"keep"}}"#,
        r#"{"type":"answer","id":ID,"choice":0,"choices":{"00000000000000000000000000000005":"leave","not-an-item":"keep"}}"#,
        r#"{"type":"answer","id":ID,"choice":0,"choices":[0]}"#,
        r#"{"type":"answer","id":ID,"choice":0,"choices":{"00000000000000000000000000000005":"leave"}}"#,
    ]);
    let run = sample("split-paused", calls, join(true), &[bad_then_valid]).await;
    assert_eq!(run.exit_code, 0);
    assert_eq!(run.one("question")["kind"], "confirm_split");
    assert_eq!(run.all("error").len(), 4);
    assert!(run
        .all("error")
        .iter()
        .all(|line| line["code"] == "bad_command"));
    assert_eq!(run.one("split")["removals"][0]["default"], Value::Null);
    assert_eq!(run.one("done")["result"], "joined_again");
    assert_eq!(run.one("done")["offline"], json!(["Work Desk"]));
    assert_eq!(run.one("done")["permissions"], "paused");
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_removal_without_answer_never_applies() {
    let mut calls = split_start();
    split_report(&mut calls, &report());
    let run = play(calls, join(true), &[Answer::CloseStdin]).await;
    assert_eq!(run.one("question")["kind"], "confirm_split");
    assert_eq!(run.outcome()["type"], "not_now");
    assert_eq!(run.outcome()["changed"], false);
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_resume_does_not_confirm_a_pending_review() {
    let run = play(split_start(), resume(), &[]).await;
    assert_eq!(run.outcome()["type"], "nothing_to_join");
    assert!(run.all("question").is_empty());
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_unknown_category_needs_a_choice_or_blocks() {
    for offered in [true, false] {
        let mut calls = split_start();
        let mut report = report();
        report["result"]["items"][0]["category"] = json!("future_category");
        if !offered {
            report["result"]["items"][0]
                .as_object_mut()
                .unwrap()
                .remove("choices");
        }
        split_report(&mut calls, &report);
        let run = if offered {
            let missing_review = Answer::Lines(&[
                r#"{"type":"answer","id":ID,"choice":0,"choices":{"00000000000000000000000000000005":"leave"}}"#,
                r#"{"type":"answer","id":ID,"choice":null}"#,
            ]);
            play(calls, join(false), &[missing_review]).await
        } else {
            play(calls, join(false), &[]).await
        };
        assert_eq!(run.one("split")["review"][0]["item"], KEEP);
        assert!(run.one("split")["review"][0].get("default").is_none());
        if offered {
            assert_eq!(run.one("error")["code"], "bad_command");
            assert_eq!(run.outcome()["type"], "not_now");
        } else {
            assert_eq!(run.outcome()["code"], "split_blocked");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_unknown_blocker_stops_before_any_question() {
    let mut calls = split_start();
    let mut report = report();
    report["result"]["blockers"] =
        json!([{"kind":"future_blocker", "message":"Another review is in the way."}]);
    split_report(&mut calls, &report);
    let run = sample("split-blocked", calls, join(false), &[]).await;
    assert_eq!(
        run.one("split")["blockers"],
        json!(["Another review is in the way."])
    );
    assert_eq!(run.outcome()["code"], "split_blocked");
    assert!(run.all("question").is_empty());
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_removes_a_reopened_computer_by_fingerprint_then_refreshes() {
    for code in [0, 17] {
        let mut calls = split_start();
        let mut blocked = report();
        // Hand-made: the recorded report has no removal blocker.
        blocked["result"]["blockers"] = json!([{
            "entry_id":"abcdef", "position":9, "writer":"this-computer", "op":"member.removed",
            "removed_box_id":MISSING, "kind":"member_removed_reopened", "action":"remove_again_now"
        }]);
        split_report(&mut calls, &blocked);
        witnesses(&mut calls);
        calls.expect(
            "callosum",
            "devices remove",
            json!({"fingerprint":"75877bb41d393b5fb8455ce60ecd8dda", "stream":true}),
            Ok(json!({"exit_code":code})),
        );
        let mut answers = vec![Answer::Choice(JOIN)];
        if code == 0 {
            split_report(&mut calls, &report());
            answers.push(Answer::Null);
        }
        let run = play(calls, join(false), &answers).await;
        assert_eq!(run.all("question")[0]["kind"], "remove_again");
        assert_eq!(run.all("question")[0]["selected"], 1);
        assert_eq!(
            run.all("question")[0]["title"],
            "Remove \"Work Desk\" again now?"
        );
        assert_eq!(run.exit_code, code);
        if code == 0 {
            assert_eq!(run.all("split")[1]["blockers"], json!([]));
            assert_eq!(run.outcome()["type"], "not_now");
        } else {
            assert_eq!(run.outcome()["code"], "split_blocked");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_does_not_choose_between_two_computers_with_one_id() {
    let mut calls = split_start();
    let mut blocked = report();
    blocked["result"]["blockers"] = json!([{
        "entry_id":"abcdef", "position":9, "writer":"this-computer", "op":"member.removed",
        "removed_box_id":MISSING, "kind":"member_removed_reopened", "action":"remove_again_now"
    }]);
    split_report(&mut calls, &blocked);
    let row = |fingerprint: &str| json!({"machine_id":MISSING, "fingerprint":fingerprint, "name":"Work Desk"});
    calls.expect(
        "callosum",
        "callosum.computers_read",
        json!({}),
        Ok(json!({"result":{"computers":[
            row("75877bb41d393b5fb8455ce60ecd8dda"),
            row("648aa5c579fb30f38af744d97d6ec840"),
        ]}})),
    );
    let run = play(calls, join(false), &[]).await;
    assert!(run.all("question").is_empty());
    assert_eq!(run.outcome()["code"], "split_blocked");
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_stops_when_the_service_answers_for_another_split() {
    let mut calls = split_start();
    let report = report();
    split_report(&mut calls, &report);
    let mut other = applying();
    other["result"]["incident_id"] = json!("0".repeat(32));
    split_apply(
        &mut calls,
        &report,
        json!({(REMOVE):"leave_untouched"}),
        Ok(other),
    );
    let run = play(calls, join(false), &[ACCEPT]).await;
    assert_eq!(run.outcome()["code"], "split_blocked");
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_stale_keeps_only_unchanged_answers_then_stops_on_second_stale() {
    for second_stale in [false, true] {
        let mut calls = split_start();
        let mut report = report();
        split_report(&mut calls, &report);
        let stale = || Err(refusal("reconcile_report_stale", None));
        split_apply(
            &mut calls,
            &report,
            json!({(KEEP):"drop",(REMOVE):"leave_untouched"}),
            stale(),
        );
        report["result"]["report_digest"] = json!("second-report");
        report["result"]["items"][0]["subject"]["name"] = json!("New work");
        split_report(&mut calls, &report);
        split_apply(
            &mut calls,
            &report,
            json!({(REMOVE):"leave_untouched"}),
            if second_stale {
                stale()
            } else {
                Ok(applying())
            },
        );
        if !second_stale {
            calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(done()));
        }
        let first = Answer::Lines(&[
            r#"{"type":"answer","id":ID,"choice":0,"choices":{"00000000000000000000000000000004":"leave","00000000000000000000000000000005":"leave"}}"#,
        ]);
        let run = sample(
            if second_stale {
                "split-stale-twice"
            } else {
                "split-changed"
            },
            calls,
            join(false),
            &[first, Answer::Choice(JOIN)],
        )
        .await;
        assert_eq!(run.all("split")[1]["keep"][0]["name"], "New work");
        assert_eq!(run.all("split")[1]["removals"], json!([]));
        assert_eq!(
            run.all("question")[1]["retained"],
            json!({(REMOVE):"leave"})
        );
        if second_stale {
            assert_eq!(run.outcome()["code"], "split_report_changed");
        } else {
            assert_eq!(run.outcome()["permissions"], "on");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_restart_bypasses_review_once_apply_was_accepted() {
    for initial in [
        applying(),
        waiting(),
        done(),
        served(include_str!("../split-wire/status-failed.json")),
    ] {
        let mut calls = Calls::default();
        calls.roster(peer_hub(), "established");
        calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(initial.clone()));
        if initial["result"]["state"] == "running" {
            let mut in_progress = initial.clone();
            in_progress["result"]["phase"] = json!("carry");
            in_progress["result"]["done"] = json!(3);
            calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(in_progress));
            calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(waiting()));
            witnesses(&mut calls);
        } else if initial["result"]["state"] == "waiting_permissions" {
            witnesses(&mut calls);
        } else if initial["result"]["state"] == "done" {
            calls.join_status("none", None, json!([]));
        }
        let run = play(calls, resume(), &[]).await;
        assert!(run.all("question").is_empty());
        match initial["result"]["state"].as_str().unwrap() {
            "running" => {
                assert_eq!(
                    run.phases(),
                    ["joining_lists", "joining_lists", "waiting_permissions"]
                );
                assert_eq!(run.all("phase")[1]["done"], 3);
            }
            "failed" => assert_eq!(run.outcome()["code"], "split_blocked"),
            _ => assert_eq!(run.one("done")["result"], "joined_again"),
        }
    }
}

/// Leaves the next service call in flight so the reader can stop the command at
/// a known phase without depending on which thread runs first.
struct StopAtCall(Calls, &'static str);

impl ModuleCalls for StopAtCall {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CallFailure> {
        if self.0 .0.is_empty() {
            assert_eq!(method, self.1);
            return std::future::pending().await;
        }
        self.0.call(module, method, params).await
    }

    async fn provides(&mut self, module: &str, capability: &str) -> bool {
        self.0.provides(module, capability).await
    }

    async fn read_within(
        &mut self,
        limit: Duration,
        module: &str,
        method: &str,
        params: Value,
    ) -> Option<Value> {
        self.0.read_within(limit, module, method, params).await
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_stop_and_restart_at_every_public_phase() {
    for (phase, method, initial) in [
        ("comparing_lists", protocol::REPORT, None),
        ("joining_lists", protocol::STATUS, Some(applying())),
        (
            "waiting_permissions",
            "callosum.computers_read",
            Some(waiting()),
        ),
    ] {
        let script = || {
            if let Some(reply) = &initial {
                let mut calls = Calls::default();
                calls.roster(peer_hub(), "established");
                calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(reply.clone()));
                calls
            } else {
                split_start()
            }
        };
        let captured = Arc::new(Mutex::new(Vec::new()));
        let (input, lines) = mpsc::channel();
        let (stopped, when_stopped) = tokio::sync::oneshot::channel();
        let out = Out {
            captured: Arc::clone(&captured),
            answers: VecDeque::new(),
            input: Some(input),
            line: Vec::new(),
            stop_on_phase: Some(phase),
        };
        let stream = SetupStream::for_command(out, "ck.hub.join.event/v1", json!({}));
        let reader = stream.clone();
        let reading = std::thread::spawn(move || {
            reader.read_commands(
                BufReader::new(Input {
                    lines,
                    rest: VecDeque::new(),
                }),
                true,
                |defer| {
                    assert!(!defer);
                    stopped.send(()).unwrap();
                },
            );
        });
        let mut calls = StopAtCall(script(), method);
        let request = join(false);
        tokio::select! {
            code = stream::run(&mut calls, &request, &stream) => panic!("ended with {code} before stopping at {phase}"),
            stop = when_stopped => stop.unwrap(),
        }
        reading.join().unwrap();
        let bytes = captured.lock().unwrap().clone();
        let events: Vec<Value> = String::from_utf8_lossy(&bytes)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.last().unwrap()["exit_code"], 130);
        assert_eq!(events[events.len() - 2]["type"], "stopping");
        assert_eq!(
            events[events.len() - 2]["text"]
                .as_str()
                .is_some_and(|text| text.contains("goes on")),
            initial.is_some()
        );

        let mut restarted = script();
        if let Some(reply) = initial {
            if reply["result"]["state"] == "running" {
                restarted.expect(REGISTRY, protocol::STATUS, json!({}), Ok(done()));
            } else {
                witnesses(&mut restarted);
            }
            assert_eq!(
                play(restarted, join(false), &[]).await.outcome()["result"],
                "joined_again"
            );
        } else {
            split_report(&mut restarted, &report());
            assert_eq!(
                play(restarted, join(false), &[Answer::Null])
                    .await
                    .outcome()["type"],
                "not_now"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_missing_connected_devices_stops_without_a_join() {
    let mut calls = split_start();
    let report = report();
    split_report(&mut calls, &report);
    let reply: Value =
        serde_json::from_str(include_str!("../split-wire/unadvertised.json")).unwrap();
    split_apply(
        &mut calls,
        &report,
        json!({(REMOVE):"leave_untouched"}),
        Err(refusal(reply[0]["reply"]["code"].as_str().unwrap(), None)),
    );
    let run = sample(
        "split-permission-recovery-unavailable",
        calls,
        join(false),
        &[ACCEPT],
    )
    .await;
    assert_eq!(run.outcome()["code"], "permission_recovery_unavailable");
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_kept_result_does_not_hide_a_later_join() {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(done()));
    calls.join_status_sample(&join_sample("join-status.json", "join_pending"));
    calls.join_bus(bus(Some(JOIN_HUB), "ok"));
    calls.join_status_sample(&join_sample("join-status.json", "join_pending"));
    let review = join_review_report();
    calls.join_report_sample(&review);
    let digest = review["reply"]["result"]["report_digest"].as_str().unwrap();
    calls.join_apply_sample(digest, &join_apply_success());
    calls.join_status_sample(&join_sample("join-status.json", "done"));
    let run = play(calls, resume(), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.outcome()["type"], "done");
    assert_ne!(run.outcome()["result"], "joined_again");
}
