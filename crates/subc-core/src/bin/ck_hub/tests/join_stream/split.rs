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
    split_start_for(peer_hub(), "pending_review")
}

fn split_start_for(hub: Value, state: &str) -> Calls {
    let mut calls = Calls::default();
    calls.roster(hub, "established");
    calls.expect(
        REGISTRY,
        protocol::STATUS,
        json!({}),
        Ok(json!({"result":{"state":state, "incident_id": INCIDENT}})),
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
    assert_eq!(
        run.one("split")["added"][0]["from_computer"],
        json!({"name":"Meadow", "fingerprint":MISSING})
    );
    assert_eq!(
        run.one("split")["not_kept"][0]["from_computer"],
        json!({"name":"Meadow", "fingerprint":MISSING})
    );
    assert_eq!(run.one("done")["result"], "joined_again");
    assert_eq!(run.one("done")["offline"], json!(["Work Desk"]));
    assert_eq!(run.one("done")["permissions"], "paused");
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_writer_needs_a_report_fingerprint_even_when_the_name_matches() {
    let mut calls = split_start();
    let mut report = report();
    let rows = report["result"]["hub_added"]["items"]
        .as_array_mut()
        .unwrap();
    rows[0].as_object_mut().unwrap().remove("writer");
    rows[0]["writer_name"] = json!("Studio");
    rows[1]["writer"] = json!("f".repeat(5000));
    rows[1]["writer_name"] = json!("Studio");
    rows[2]["writer_name"] = json!(format!("Shed\u{1b}[2J\n`rm` {}", "x".repeat(5000)));
    split_report(&mut calls, &report);
    let run = play(calls, join(false), &[Answer::Null]).await;
    let rows = run.one("split")["added"].as_array().unwrap();
    for row in &rows[..2] {
        assert_eq!(row["from"], "Studio");
        assert!(row.get("from_computer").is_none());
    }
    let name = format!("Shed[2J rm {}…", "x".repeat(148));
    assert_eq!(rows[2]["from"], name);
    assert_eq!(
        rows[2]["from_computer"],
        json!({"name":name, "fingerprint":MISSING})
    );
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_this_main_computer_goes_straight_to_a_pending_review() {
    let mut calls = split_start_for(self_hub(), "pending_review");
    let mut report = report();
    report["result"]["cause"] = json!("lists_parted");
    let origin = report["result"]["origin"].clone();
    report["result"]["hub_added"]["items"][0]["writer"] = origin;
    report["result"]["hub_added"]["items"][0]["writer_name"] = json!("Desk");
    split_report(&mut calls, &report);
    let request = Request {
        computer: Some("Desk".into()),
        ..join(false)
    };
    let run = sample("split-earlier-state", calls, request, &[Answer::Null]).await;
    assert_eq!(
        run.types(),
        ["start", "phase", "split", "question", "not_now", "end"]
    );
    let split = run.one("split");
    assert!(split["text"]
        .as_str()
        .unwrap()
        .contains("out of sync with an earlier state of this computer"));
    assert_eq!(
        split["added"][0]["from"],
        "an earlier state of this computer"
    );
    assert_eq!(run.outcome()["changed"], false);
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_this_main_computer_refuses_without_a_pending_review() {
    for state in ["none", "running", "done"] {
        let calls = split_start_for(self_hub(), state);
        let request = Request {
            computer: Some(LOCAL.into()),
            ..join(false)
        };
        let run = play(calls, request, &[]).await;
        assert_eq!(run.types(), ["start", "failed", "end"]);
        assert_eq!(run.outcome()["code"], "not_paired");
        assert_eq!(run.outcome()["changed"], false);
        assert_eq!(
            run.outcome()["sentence"],
            "This computer is your main computer already."
        );
    }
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
    assert_eq!(
        run.one("split")["blocker_details"],
        json!([{
            "kind":"future_blocker", "sentence":"Another review is in the way."
        }])
    );
    assert_eq!(run.outcome()["code"], "split_blocked");
    assert!(run.all("question").is_empty());

    let mut calls = split_start();
    let mut report = self::report();
    report["result"]["blockers"] = json!([{"kind":format!("\u{1b}{}", "x".repeat(5000))}]);
    split_report(&mut calls, &report);
    let run = play(calls, join(false), &[]).await;
    assert_eq!(
        run.one("split")["blocker_details"][0]["kind"],
        format!("{}…", "x".repeat(159))
    );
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
        let run = if code == 0 {
            sample("split-remove-again", calls, join(false), &answers).await
        } else {
            play(calls, join(false), &answers).await
        };
        assert_eq!(run.all("question")[0]["kind"], "remove_again");
        assert_eq!(run.all("question")[0]["selected"], 1);
        assert_eq!(
            run.all("question")[0]["title"],
            "Remove \"Work Desk\" again now?"
        );
        assert_eq!(
            run.all("question")[0]["computer"],
            json!({"name":"Work Desk", "fingerprint":"75877bb41d393b5fb8455ce60ecd8dda"})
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
    assert!(run.one("split")["blocker_details"][0]
        .get("computers")
        .is_none());
    assert_eq!(run.outcome()["code"], "split_blocked");
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_details_keep_the_computer_blocker_before_the_parts() {
    let mut calls = split_start();
    let mut blocked = report();
    let fingerprint = "75877bb41d393b5fb8455ce60ecd8dda";
    blocked["result"]["blockers"] = json!([{
        "removed_box_id":MISSING, "kind":"member_removed_reopened", "action":"remove_again_now"
    }]);
    split_report(&mut calls, &blocked);
    witnesses(&mut calls);
    calls.expect(
        "callosum",
        "devices remove",
        json!({"fingerprint":fingerprint,"stream":true}),
        Ok(json!({"exit_code":0})),
    );
    // The computer reappeared. Don't ask to remove it twice in the same run.
    split_report(
        &mut calls,
        &blocked_by(blocked, json!(["claustrum", "sample-part"])),
    );
    witnesses(&mut calls);
    let run = sample(
        "split-blocker-details",
        calls,
        join(false),
        &[Answer::Choice(JOIN)],
    )
    .await;
    let split = run.all("split")[1];
    assert_eq!(
        split["blocker_details"],
        json!([
            {"kind":"member_removed_reopened", "sentence":split["blockers"][0],
                "computers":[{"name":"Work Desk", "fingerprint":fingerprint}]},
            {"kind":"permission_recovery.blocked_modules",
                "sentence":"Not synced yet: Credential Vault and sample-part on this computer haven't paused their shared permissions.",
                "modules":[{"id":"claustrum","name":"Credential Vault"}, {"id":"sample-part","name":"sample-part"}]}
        ])
    );
    assert_eq!(split["blockers"].as_array().unwrap().len(), 1);
    assert_eq!(run.all("question").len(), 1);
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
        served(include_str!("../split-wire/status-done-restarted.json")),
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

    async fn own_id(&mut self) -> Option<String> {
        self.0.own_id().await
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

/// A row that needs a decision but offers none, as a later version may send it.
fn row_without_choices() -> Value {
    let mut row = report()["result"]["items"][1].clone();
    row["entry_id"] = json!("000000000000000000000000000000aa");
    row["subject"]["name"] = json!("Settled by itself");
    row.as_object_mut().unwrap().remove("choices");
    row
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_rows_that_settle_themselves_are_not_shown_or_asked_about() {
    let mut runs = Vec::new();
    for automatic in [Some(json!([row_without_choices()])), None] {
        let mut calls = split_start();
        let mut report = report();
        match automatic {
            Some(rows) => report["result"]["automatic"] = rows,
            None => {
                report["result"]
                    .as_object_mut()
                    .unwrap()
                    .remove("automatic");
            }
        }
        split_report(&mut calls, &report);
        split_apply(
            &mut calls,
            &report,
            json!({(REMOVE):"leave_untouched"}),
            Ok(applying()),
        );
        calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(done()));
        runs.push(play(calls, join(false), &[ACCEPT]).await);
    }
    assert_eq!(runs[0].outcome()["result"], "joined_again");
    assert_eq!(runs[0].lines, runs[1].lines);

    // The same row among the ones to decide still stops the join.
    let mut calls = split_start();
    let mut report = report();
    let items = report["result"]["items"].as_array_mut().unwrap();
    items.push(row_without_choices());
    split_report(&mut calls, &report);
    let run = play(calls, join(false), &[]).await;
    assert_eq!(run.outcome()["code"], "split_blocked");
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_names_the_computers_that_are_too_old() {
    let message = "Update CortexKit first on: Garden shed. Then try again.";
    let served = |computers: Value| json!([{"kind":"computers_too_old", "computers":computers, "message":message}]);
    for (name, blockers, sentence) in [
        (
            Some("split-computers-too-old"),
            served(json!(["Garden shed", "Attic"])),
            r#"CortexKit is too old on "Garden shed", "Attic"."#,
        ),
        (None, served(json!([])), message),
        (
            None,
            json!([{"kind":"computers_too_old", "message":message}]),
            message,
        ),
        (
            None,
            json!([{"kind":"computers_too_old"}]),
            "CortexKit is too old on one of your other computers.",
        ),
        (
            None,
            served(json!(["Shed\u{1b}[2J\n`rm`", " \n"])),
            r#"CortexKit is too old on "Shed[2J rm"."#,
        ),
    ] {
        let mut calls = split_start();
        let mut report = report();
        report["result"]["blockers"] = blockers;
        split_report(&mut calls, &report);
        let run = match name {
            Some(name) => sample(name, calls, join(false), &[]).await,
            None => play(calls, join(false), &[]).await,
        };
        assert!(run.all("question").is_empty());
        assert_eq!(run.one("split")["blockers"], json!([sentence]));
        let detail = &run.one("split")["blocker_details"][0];
        assert_eq!(detail["kind"], "computers_too_old");
        assert_eq!(detail["sentence"], sentence);
        if name.is_some() {
            assert_eq!(
                detail["computers"],
                json!([{"name":"Garden shed"}, {"name":"Attic"}])
            );
        }
        assert_eq!(run.outcome()["code"], "split_blocked");
        assert_eq!(run.outcome()["changed"], false);
        assert_eq!(run.outcome()["sentence"], sentence);
        assert_eq!(
            run.outcome()["next"],
            "Update CortexKit there, then try again."
        );
    }

    // An endless name is cut, and what comes after it is still there.
    let mut calls = split_start();
    let mut report = report();
    report["result"]["blockers"] = served(json!(["x".repeat(5000)]));
    split_report(&mut calls, &report);
    let run = play(calls, join(false), &[]).await;
    assert_eq!(
        run.outcome()["sentence"],
        format!("CortexKit is too old on \"{}…\".", "x".repeat(159))
    );
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_names_the_parts_that_have_not_paused_their_permissions() {
    let general =
        "Not synced yet: a part of CortexKit on this computer hasn't paused its shared permissions.";
    for (name, detail, sentence) in [
        (
            Some("split-guards-pending"),
            Some(json!({"modules":["claustrum", "sample-part"]})),
            "Not synced yet: Credential Vault and sample-part on this computer haven't paused their shared permissions.",
        ),
        (
            None,
            Some(json!({"modules":["claustrum"]})),
            "Not synced yet: Credential Vault on this computer hasn't paused its shared permissions.",
        ),
        (None, Some(json!({"modules":[]})), general),
        (None, None, general),
    ] {
        let mut calls = split_start();
        let report = report();
        split_report(&mut calls, &report);
        split_apply(
            &mut calls,
            &report,
            json!({(REMOVE):"leave_untouched"}),
            Err(refusal("guards_pending", detail)),
        );
        let run = match name {
            Some(name) => sample(name, calls, join(false), &[ACCEPT]).await,
            None => play(calls, join(false), &[ACCEPT]).await,
        };
        assert_eq!(run.exit_code, 1);
        let failed = run.outcome();
        assert_eq!(failed["code"], "guards_pending");
        assert_eq!(failed["changed"], false);
        assert_eq!(failed["retry"], true);
        assert_eq!(failed["sentence"], sentence);
        let detail = &failed["blocker_details"][0];
        assert_eq!(detail["kind"], "guards_pending");
        assert_eq!(detail["sentence"], sentence);
        if name.is_some() {
            assert_eq!(detail["modules"], json!([
                {"id":"claustrum", "name":"Credential Vault"},
                {"id":"sample-part", "name":"sample-part"}
            ]));
        } else if sentence == general {
            assert!(detail.get("modules").is_none());
        }
        assert_eq!(
            failed["next"],
            "Update CortexKit on this computer, then try again."
        );
        assert_eq!(
            failed["causes"],
            json!([{"code":"guards_pending", "group":"update", "module":"ck", "started":"no"}])
        );
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_names_parts_here_that_hold_up_the_permissions() {
    for (name, modules, parts) in [
        (
            Some("split-paused-blocked-parts"),
            Some(json!(["claustrum"])),
            json!(["Credential Vault"]),
        ),
        (None, Some(json!([])), Value::Null),
        (None, None, Value::Null),
    ] {
        let mut calls = Calls::default();
        calls.roster(peer_hub(), "established");
        let mut status = waiting();
        if let Some(modules) = modules {
            status["result"]["permission_recovery"]["blocked_modules"] = modules;
        }
        calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(status));
        witnesses(&mut calls);
        let run = match name {
            Some(name) => sample(name, calls, resume(), &[]).await,
            None => play(calls, resume(), &[]).await,
        };
        let done = run.one("done");
        assert_eq!(done["permissions"], "paused");
        assert_eq!(done["offline"], json!(["Work Desk"]));
        assert_eq!(done.get("blocked_parts").is_some(), !parts.is_null());
        assert_eq!(done["blocked_parts"], parts);
        let waits =
            "In sync again. Permissions stay paused until the other computers have reported.";
        assert_eq!(
            done["text"],
            if parts.is_null() {
                waits.to_owned()
            } else {
                format!("{waits} Credential Vault on this computer hasn't paused its shared permissions yet, so update CortexKit here.")
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_gives_the_computers_a_moment_to_report() {
    let own = "1".repeat(32);
    let others = "In sync again. Permissions stay paused until the other computers have reported.";
    let here = "In sync again. Permissions stay paused until this computer has reported too.";
    for (missing, offline, text) in [
        (json!([MISSING]), json!(["Work Desk"]), others),
        (json!([own, MISSING]), json!(["Work Desk"]), others),
        (json!([own]), json!([]), here),
    ] {
        for reports in [true, false] {
            let mut status = waiting();
            status["result"]["permission_recovery"]["missing_witnesses"] = missing.clone();
            let mut calls = Calls::default();
            calls.roster(peer_hub(), "established");
            calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(status.clone()));
            witnesses(&mut calls);
            if reports {
                calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(done()));
            } else {
                for _ in 0..10 {
                    calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(status.clone()));
                }
            }
            let started = tokio::time::Instant::now();
            let run = play(calls, resume(), &[]).await;
            assert_eq!(run.phases(), ["waiting_permissions"]);
            assert_eq!(run.exit_code, 0);
            let end = run.one("done");
            if reports {
                assert_eq!(started.elapsed().as_secs(), 2);
                assert_eq!(end["permissions"], "on");
                assert_eq!(end.get("offline"), None);
                assert_eq!(
                    end["text"],
                    "In sync again. A copy of what this computer had before is kept."
                );
            } else {
                assert_eq!(started.elapsed().as_secs(), 20);
                assert_eq!(end["permissions"], "paused");
                assert_eq!(end["offline"], offline);
                assert_eq!(end["text"], text);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_refusals_say_that_nothing_was_joined() {
    let moment = "Wait a moment, then try again.";
    for (name, error, code, refused_with, sentence, next) in [
        (
            Some("split-devices-not-ready"),
            said(
                "fed_not_ready",
                "Connected Devices is not ready for permission recovery",
            ),
            "devices_unavailable",
            None,
            "Not synced: Connected Devices on this computer isn't ready yet.",
            "Wait a minute, then try again.",
        ),
        (
            Some("split-unknown-refusal"),
            said("later_code", "Another part has to finish first"),
            "split_blocked",
            Some("later_code"),
            "Not synced: Another part has to finish first.",
            moment,
        ),
        (
            None,
            said("later_code", " "),
            "split_blocked",
            Some("later_code"),
            "Not synced: Fonsos and Projects on this computer refused it.",
            moment,
        ),
        (
            None,
            refusal("operator_confirmation_busy", None),
            "cannot_verify",
            None,
            "Not synced: this computer is asking another question right now.",
            "Answer that one first, then try again.",
        ),
        (
            None,
            CallFailure::RouteRefused(None),
            "split_blocked",
            None,
            "Not synced: a part of CortexKit on this computer didn't answer.",
            moment,
        ),
        // Without the real answer, nobody knows.
        (
            None,
            refusal("frame_too_large", None),
            "join_unconfirmed",
            None,
            "It isn't clear whether the join has begun.",
            "Wait a moment, then try again. It goes on where it stopped.",
        ),
        (
            None,
            CallFailure::NoReply,
            "join_unconfirmed",
            None,
            "It isn't clear whether the join has begun.",
            "Wait a moment, then try again. It goes on where it stopped.",
        ),
    ] {
        let mut calls = split_start();
        let report = report();
        split_report(&mut calls, &report);
        split_apply(
            &mut calls,
            &report,
            json!({(REMOVE):"leave_untouched"}),
            Err(error),
        );
        let run = match name {
            Some(name) => sample(name, calls, join(false), &[ACCEPT]).await,
            None => play(calls, join(false), &[ACCEPT]).await,
        };
        let failed = run.outcome();
        assert_eq!(failed["sentence"], sentence);
        assert_eq!(failed["next"], next);
        assert_eq!(failed["code"], code);
        assert_eq!(
            failed.get("refused_with").and_then(Value::as_str),
            refused_with
        );
        assert_eq!(failed["changed"], false);
    }
}

fn blocked_by(mut report: Value, modules: Value) -> Value {
    report["result"]["permission_recovery"]["blocked_modules"] = modules;
    report
}

const WAITS_FOR_VAULT: &str = "Waiting for Credential Vault to pause its shared permissions.";

#[tokio::test(start_paused = true)]
async fn join_stream_split_waits_for_parts_and_goes_on_with_the_newest_report() {
    let mut calls = split_start();
    let blocked = blocked_by(report(), json!(["claustrum"]));
    split_report(&mut calls, &blocked);
    split_report(&mut calls, &blocked);
    let mut newest = blocked_by(report(), json!([]));
    newest["result"]["report_digest"] = json!("newest-report");
    newest["result"]["items"][0]["subject"]["name"] = json!("Newest work");
    split_report(&mut calls, &newest);
    split_apply(
        &mut calls,
        &newest,
        json!({(REMOVE):"leave_untouched"}),
        Ok(applying()),
    );
    calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(done()));
    let run = play(calls, join(false), &[ACCEPT]).await;
    assert_eq!(
        run.phases(),
        [
            "comparing_lists",
            "comparing_lists",
            "joining_lists",
            "joining_lists"
        ]
    );
    assert_eq!(run.all("phase")[1]["text"], WAITS_FOR_VAULT);
    // Nobody sees the reports from before, so the newest isn't a changed one.
    assert_eq!(run.one("split")["keep"][0]["name"], "Newest work");
    assert_eq!(run.one("split")["changed"], Value::Null);
    assert_eq!(run.all("question").len(), 1);
    assert_eq!(run.outcome()["result"], "joined_again");
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_ends_when_parts_stay_unpaused() {
    let mut calls = split_start();
    let blocked = blocked_by(report(), json!(["claustrum", "sample-part"]));
    for _ in 0..6 {
        split_report(&mut calls, &blocked);
    }
    let started = tokio::time::Instant::now();
    let run = sample("split-parts-not-paused", calls, join(false), &[]).await;
    assert_eq!(started.elapsed().as_secs(), 10);
    assert_eq!(run.phases(), ["comparing_lists", "comparing_lists"]);
    assert_eq!(
        run.all("phase")[1]["text"],
        "Waiting for Credential Vault and sample-part to pause their shared permissions."
    );
    assert!(run.all("split").is_empty());
    assert!(run.all("question").is_empty());
    assert_eq!(run.exit_code, 1);

    // It ends like a join that the service refused for the same parts.
    let mut calls = split_start();
    let report = report();
    split_report(&mut calls, &report);
    split_apply(
        &mut calls,
        &report,
        json!({(REMOVE):"leave_untouched"}),
        Err(refusal(
            "guards_pending",
            Some(json!({"modules":["claustrum", "sample-part"]})),
        )),
    );
    let refused = play(calls, join(false), &[ACCEPT]).await;
    let ending = |run: &Recording| {
        let mut line = run.outcome().clone();
        let fields = line.as_object_mut().unwrap();
        fields.remove("seq");
        fields.remove("blocker_details");
        line
    };
    assert_eq!(ending(&run)["code"], "guards_pending");
    assert_eq!(ending(&run)["changed"], false);
    assert_eq!(ending(&run), ending(&refused));
    let before = &run.outcome()["blocker_details"][0];
    let after = &refused.outcome()["blocker_details"][0];
    assert_eq!(before["kind"], "permission_recovery.blocked_modules");
    assert_eq!(after["kind"], "guards_pending");
    assert_eq!(before["modules"], after["modules"]);
    assert_eq!(before["sentence"], after["sentence"]);
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_does_not_wait_without_ids_of_parts() {
    let mut reports: Vec<_> = [
        json!([]),
        Value::Null,
        json!({"claustrum":true}),
        json!("claustrum"),
        json!(7),
        json!([7, null, ["claustrum"], " "]),
    ]
    .into_iter()
    .map(|modules| blocked_by(report(), modules))
    .collect();
    for recovery in [None, Some(Value::Null)] {
        let mut report = report();
        let fields = report["result"].as_object_mut().unwrap();
        fields.remove("permission_recovery");
        if let Some(recovery) = recovery {
            fields.insert("permission_recovery".into(), recovery);
        }
        reports.push(report);
    }
    for report in reports {
        let mut calls = split_start();
        split_report(&mut calls, &report);
        let run = play(calls, join(false), &[Answer::Null]).await;
        assert_eq!(run.phases(), ["comparing_lists"]);
        assert_eq!(run.all("split").len(), 1);
        assert_eq!(run.outcome()["type"], "not_now");
    }

    // A report without a usable state of the permissions can't be reviewed.
    let mut calls = split_start();
    let mut report = report();
    report["result"]["permission_recovery"] = json!("holding");
    split_report(&mut calls, &report);
    let run = play(calls, join(false), &[]).await;
    assert_eq!(run.phases(), ["comparing_lists"]);
    assert!(run.all("question").is_empty());
    assert_eq!(run.outcome()["type"], "failed");
    assert_ne!(run.outcome()["code"], "guards_pending");
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_shows_what_ends_the_join_instead_of_waiting_for_parts() {
    let other = json!({"kind":"future_blocker", "message":"Another review is in the way."});
    let gone = json!({
        "removed_box_id":MISSING, "kind":"member_removed_reopened", "action":"remove_again_now"
    });
    for (blockers, needs_unknown_choice) in [
        (json!([other]), false),
        (json!([gone, other]), false),
        // Nobody can remove a computer that isn't on the list of computers.
        (json!([gone]), false),
        (json!([]), true),
    ] {
        // Once at the first look, and once while it already waits.
        for waits in [false, true] {
            let mut calls = split_start();
            let mut blocked = blocked_by(report(), json!(["claustrum"]));
            if waits {
                split_report(&mut calls, &blocked);
            }
            blocked["result"]["blockers"] = blockers.clone();
            if needs_unknown_choice {
                let items = blocked["result"]["items"].as_array_mut().unwrap();
                items.push(row_without_choices());
            }
            split_report(&mut calls, &blocked);
            if blockers.as_array().unwrap().contains(&gone) {
                calls.expect(
                    "callosum",
                    "callosum.computers_read",
                    json!({}),
                    Ok(json!({"result":{"computers":[]}})),
                );
            }
            let run = play(calls, join(false), &[]).await;
            assert_eq!(run.phases().len(), if waits { 2 } else { 1 });
            assert_eq!(
                run.one("split")["blockers"].as_array().unwrap().len(),
                blockers.as_array().unwrap().len()
            );
            assert!(run.all("question").is_empty());
            assert_eq!(run.outcome()["code"], "split_blocked");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_split_waits_for_parts_again_at_a_later_look() {
    // After a report that had changed when it was confirmed.
    let mut calls = split_start();
    let first = report();
    split_report(&mut calls, &first);
    split_apply(
        &mut calls,
        &first,
        json!({(REMOVE):"leave_untouched"}),
        Err(refusal("reconcile_report_stale", None)),
    );
    let blocked = blocked_by(report(), json!(["claustrum"]));
    split_report(&mut calls, &blocked);
    let mut second = report();
    second["result"]["report_digest"] = json!("second-report");
    split_report(&mut calls, &second);
    split_apply(
        &mut calls,
        &second,
        json!({(REMOVE):"leave_untouched"}),
        Ok(applying()),
    );
    calls.expect(REGISTRY, protocol::STATUS, json!({}), Ok(done()));
    let run = play(calls, join(false), &[ACCEPT, Answer::Choice(JOIN)]).await;
    assert_eq!(run.all("phase")[2]["text"], WAITS_FOR_VAULT);
    assert_eq!(run.all("split").len(), 2);
    assert_eq!(run.all("split")[1]["changed"], true);
    assert_eq!(
        run.all("question")[1]["retained"],
        json!({(REMOVE):"leave"})
    );
    assert_eq!(run.outcome()["result"], "joined_again");

    // Before the question about a computer, and after that computer was removed.
    let mut calls = split_start();
    let mut reopened = blocked_by(report(), json!(["claustrum"]));
    reopened["result"]["blockers"] = json!([{
        "removed_box_id":MISSING, "kind":"member_removed_reopened", "action":"remove_again_now"
    }]);
    split_report(&mut calls, &reopened);
    witnesses(&mut calls);
    reopened["result"]["permission_recovery"]["blocked_modules"] = json!([]);
    split_report(&mut calls, &reopened);
    witnesses(&mut calls);
    calls.expect(
        "callosum",
        "devices remove",
        json!({"fingerprint":"75877bb41d393b5fb8455ce60ecd8dda", "stream":true}),
        Ok(json!({"exit_code":0})),
    );
    for _ in 0..6 {
        split_report(&mut calls, &blocked);
    }
    let run = play(calls, join(false), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.all("phase")[1]["text"], WAITS_FOR_VAULT);
    assert_eq!(run.all("phase")[3]["text"], WAITS_FOR_VAULT);
    assert_eq!(run.phases().len(), 4);
    assert_eq!(run.one("question")["kind"], "remove_again");
    assert_eq!(run.all("split").len(), 1);
    assert_eq!(run.outcome()["code"], "guards_pending");
}
