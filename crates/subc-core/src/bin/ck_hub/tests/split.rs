use super::super::{
    join::Stop,
    split::{self, permissions, report::Report, terminal, Paused, Phase, Preview},
};
use super::*;

const INCIDENT: &str = "fafafafafafafafafafafafafafafafa";
const REMOVAL: &str = "00000000000000000000000000000005";

fn report() -> Value {
    serde_json::from_str::<Value>(include_str!("split-wire/report.json")).unwrap()[0]["reply"]
        .clone()
}

fn begin_review() -> Calls {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.expect(
        REGISTRY,
        split::STATUS,
        json!({}),
        Ok(json!({"result":{"state":"pending_review", "incident_id":INCIDENT}})),
    );
    calls.expect(REGISTRY, split::REPORT, json!({}), Ok(report()));
    calls
}

#[tokio::test]
async fn join_split_ckni_json_and_pipes_only_read_the_report() {
    for (enabled, ckni) in [(true, false), (true, true), (false, true), (false, false)] {
        let mut calls = begin_review();
        let command = super::super::Command::Hub(Action::Join {
            computer: "Studio".into(),
            after_pairing: false,
        });
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let output = JsonOutput::for_command(&command, enabled, ckni).unwrap();
        let super::super::Command::Hub(action) = command else {
            unreachable!()
        };
        let result = run_with(&mut calls, action, output, false, &mut stdout, &mut stderr).await;
        let error = result.unwrap_err();
        assert_eq!(error.exit_code(), 1);
        assert!(error.to_string().contains("needs a terminal"));
        assert!(calls.0.is_empty());
        if enabled || ckni {
            let value: Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(value["split"]["removals"][0]["item"], REMOVAL);
            if enabled && ckni {
                assert_eq!(value["schema"], "ck.hub.join/v1");
            }
        } else {
            let preview = String::from_utf8(stdout).unwrap();
            assert!(preview.contains("Removals made here"), "{preview}");
            assert!(preview.contains("Your files and folders on this computer stay untouched."));
        }
    }
}

#[tokio::test]
async fn join_split_to_this_main_computer_only_previews_a_pending_review() {
    for target in ["Desk", LOCAL] {
        for state in ["none", "running", "pending_review"] {
            let mut calls = Calls::default();
            calls.roster(self_hub(), "established");
            calls.expect(
                REGISTRY,
                split::STATUS,
                json!({}),
                Ok(json!({"result":{"state":state, "incident_id":INCIDENT}})),
            );
            if state == "pending_review" {
                calls.expect(REGISTRY, split::REPORT, json!({}), Ok(report()));
            }
            let action = Action::Join {
                computer: target.into(),
                after_pairing: false,
            };
            let (result, out, err) = calls.run(action, false).await;
            let error = result.unwrap_err().to_string();
            if state == "pending_review" {
                assert!(
                    out.contains("Added from an earlier state of this computer"),
                    "{out}"
                );
                assert!(error.contains("needs a terminal"), "{error}");
            } else {
                assert_eq!(error, "This computer is your main computer already.");
                assert!(out.is_empty() && err.is_empty());
            }
        }
    }
}

#[test]
fn join_split_terminal_removal_has_no_empty_default_and_eof_does_not_confirm() {
    let mut value = report();
    value["result"]["items"][1]["op"] = json!("agent.dispose");
    value["result"]["items"][1]["subject"] =
        json!({"kind":"fonso", "id":"old", "name":"Old Helper"});
    let report: Report = serde_json::from_value(value["result"].clone()).unwrap();
    let mut out = Vec::new();
    let answers = terminal::ask_split(
        &mut &b"\n\nno\ny\n"[..],
        &mut out,
        &report,
        Default::default(),
        &[],
    )
    .ok()
    .unwrap();
    let out = String::from_utf8(out).unwrap();
    let question = "Retire Fonso \"Old Helper\" on all your computers? Its chats are deleted for good. [yes/no]";
    assert_eq!(out.matches(question).count(), 2);
    assert_eq!(answers[REMOVAL], "leave");
    assert!(matches!(
        terminal::ask_split(
            &mut &b"\n\n"[..],
            &mut Vec::new(),
            &report,
            Default::default(),
            &[]
        ),
        Err(Stop::NotNow)
    ));
}

#[test]
fn join_split_terminal_escapes_names_and_surplus_rows() {
    let mut value = report();
    let items = value["result"]["items"].as_array_mut().unwrap();
    items[0]["subject"]["name"] = json!("Bill\u{001b}[2J\nInjected");
    items[1]["subject"]["name"] = Value::Null;
    let sample = items[0].clone();
    for n in 0..30 {
        let mut row = sample.clone();
        row["entry_id"] = json!(format!("extra-{n}"));
        row["subject"]["name"] = json!(format!("extra-{n}"));
        items.push(row);
    }
    let report: Report = serde_json::from_value(value["result"].clone()).unwrap();
    let mut out = Vec::new();
    terminal::preview(
        &mut out,
        Preview {
            report: &report,
            previous: None,
            blockers: &[],
            blocker_details: &[],
            offline: &[],
            earlier: false,
        },
    )
    .unwrap();
    let preview = String::from_utf8(out).unwrap();
    assert!(
        !preview.contains('\u{001b}') && !preview.contains("\nInjected"),
        "{preview}"
    );
    assert!(preview.contains("Project without a name"));
    assert!(preview.contains("and 12 more"));
    assert!(!preview.contains("extra-29"));
}

fn callosum_status(name: &str) -> Value {
    let data: Value =
        serde_json::from_str(include_str!("split-wire/permission-status.json")).unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == name)
        .unwrap();
    case["reply"].clone()
}

fn recovery_calls(state: &str, phase: &str) -> Calls {
    let mut calls = Calls::default();
    calls.expect(
        REGISTRY,
        split::STATUS,
        json!({}),
        Ok(json!({"result":{"state":state, "incident_id":INCIDENT}})),
    );
    calls.expect(
        "callosum",
        permissions::STATUS,
        json!({"incident_id":INCIDENT}),
        Ok(callosum_status(phase)),
    );
    calls
}

#[tokio::test]
async fn join_split_override_only_calls_release_while_permissions_wait() {
    for phase in [
        "completed_non_witness",
        "overridden",
        "non_witness_with_blockers",
    ] {
        let mut calls = recovery_calls("waiting_permissions", phase);
        let mut stdout = Vec::new();
        if phase == "non_witness_with_blockers" {
            for digest in ["preview-one", "preview-two"] {
                // Hand-made preview and override replies; the status is recorded.
                let id = "22222222222222222222222222222222";
                calls.expect("callosum", permissions::PREVIEW, json!({"incident_id":INCIDENT}), Ok(json!({
                    "result":{"incident_id":INCIDENT,"recovery_id":"recovery","missing":[{"machine_id":id,"state":"offline"}],"preview_digest":digest}
                })));
                calls.expect(
                    "callosum",
                    "callosum.computers_read",
                    json!({}),
                    Err(CallFailure::NoReply),
                );
                calls.expect(
                    "callosum",
                    permissions::OVERRIDE,
                    json!({"incident_id":INCIDENT,"preview_digest":digest}),
                    if digest == "preview-one" {
                        Err(refusal("recovery_preview_changed", None))
                    } else {
                        Ok(json!({"result":{}}))
                    },
                );
                if digest == "preview-one" {
                    calls.expect(
                        "callosum",
                        permissions::STATUS,
                        json!({"incident_id":INCIDENT}),
                        Ok(callosum_status(phase)),
                    );
                }
            }
        }
        permissions::resume(
            &mut calls,
            Output {
                json_output: false.into(),
                out: &mut stdout,
                err: &mut Vec::new(),
            },
            true,
        )
        .await
        .unwrap();
        assert!(calls.0.is_empty());
        let text = String::from_utf8(stdout).unwrap();
        if phase == "non_witness_with_blockers" {
            assert!(text.contains("22222222 (offline)"));
            assert!(text.contains("Nothing was released"));
            assert!(text.contains("\ntest-guard on this computer hasn't paused its shared permissions yet, so update CortexKit here with `ck upgrade`.\n"));
            assert!(text.contains("Permissions resumed on this computer."));
        } else {
            assert!(text.contains("No permissions are waiting to resume"));
        }
    }
    let mut calls = recovery_calls("pending_review", "non_witness_with_blockers");
    assert!(permissions::resume(
        &mut calls,
        Output {
            json_output: false.into(),
            out: &mut Vec::new(),
            err: &mut Vec::new()
        },
        true
    )
    .await
    .is_err());
    assert!(calls.0.is_empty());
}

#[tokio::test]
async fn join_split_resume_says_that_a_part_here_is_in_the_way_as_well() {
    let mut calls = recovery_calls("waiting_permissions", "non_witness_with_blockers");
    calls.expect(
        "callosum",
        permissions::PREVIEW,
        json!({"incident_id":INCIDENT}),
        Err(refusal("recovery_not_ready", None)),
    );
    calls.expect(
        "callosum",
        "callosum.computers_read",
        json!({}),
        Err(CallFailure::NoReply),
    );
    let mut stderr = Vec::new();
    let error = permissions::resume(
        &mut calls,
        Output {
            json_output: false.into(),
            out: &mut Vec::new(),
            err: &mut stderr,
        },
        true,
    )
    .await
    .unwrap_err();
    assert!(calls.0.is_empty());
    assert_eq!(
        String::from_utf8(stderr).unwrap(),
        "Permissions stay paused until these computers have reported: 00000000, 00000000.\n\
         test-guard on this computer hasn't paused its shared permissions yet, so update CortexKit here with `ck upgrade`.\n"
    );
    assert_eq!(
        error.to_string(),
        "The other computers may still be reporting. Wait for them, then try again."
    );
}

/// A person at a terminal who leaves the removal undone and says yes.
struct AtTerminal(Vec<u8>);

impl split::Front for AtTerminal {
    fn preview_split(&mut self, preview: Preview<'_>) -> Result<(), Stop> {
        terminal::preview(&mut self.0, preview).map_err(Stop::Output)
    }
    fn ask_split(
        &mut self,
        _: &Report,
        _: std::collections::BTreeMap<String, String>,
        _: &[String],
    ) -> Result<std::collections::BTreeMap<String, String>, Stop> {
        Ok([(REMOVAL.to_owned(), "leave".to_owned())].into())
    }
    fn ask_remove_again(&mut self, _: &str, _: &str) -> Result<(), Stop> {
        unreachable!("no computer has to be removed again")
    }
    fn split_phase(&mut self, _: Phase<'_>, _: Option<(u64, u64)>) -> Result<(), Stop> {
        Ok(())
    }
    fn split_done(&mut self, _: &str, _: Option<Paused<'_>>) -> Result<(), Stop> {
        unreachable!("these joins are refused")
    }
    fn split_read_only(&self) -> bool {
        false
    }
}

/// The preview of `report`, and what the person reads when the join is refused.
async fn refused_at_terminal(report: Value, apply: Option<CallFailure>) -> (String, String) {
    let mut calls = Calls::default();
    calls.expect(
        REGISTRY,
        split::STATUS,
        json!({}),
        Ok(json!({"result":{"state":"pending_review", "incident_id":INCIDENT}})),
    );
    calls.expect(REGISTRY, split::REPORT, json!({}), Ok(report.clone()));
    if let Some(error) = apply {
        calls.expect(
            REGISTRY,
            split::APPLY,
            json!({
                "report_digest":report["result"]["report_digest"],
                "choices":{(REMOVAL):"leave_untouched"}
            }),
            Err(error),
        );
    }
    let mut person = AtTerminal(Vec::new());
    let stop = split::try_join(&mut calls, &mut person, true)
        .await
        .err()
        .unwrap();
    assert!(calls.0.is_empty());
    (
        String::from_utf8(person.0).unwrap(),
        stop.into_terminal().to_string(),
    )
}

#[tokio::test]
async fn join_split_terminal_names_computers_that_are_too_old() {
    let message = "Update CortexKit first on: Garden shed. Then try again.";
    for (computers, sentence) in [
        (
            json!(["Garden shed"]),
            r#"CortexKit is too old on "Garden shed"."#,
        ),
        (json!([]), message),
        (
            json!(["Shed\u{1b}[2J\nInjected\u{202e}"]),
            r#"CortexKit is too old on "Shed[2J Injected\u{202e}"."#,
        ),
    ] {
        let mut report = report();
        report["result"]["blockers"] =
            json!([{"kind":"computers_too_old", "computers":computers, "message":message}]);
        let (preview, error) = refused_at_terminal(report, None).await;
        assert!(preview.ends_with(&format!("\n{sentence}\n")), "{preview}");
        assert_eq!(
            error,
            format!("{sentence} Nothing was changed. Update CortexKit there with `ck upgrade`, then try again.")
        );
    }
}

#[tokio::test]
async fn join_split_terminal_names_parts_that_have_not_paused() {
    for (detail, who) in [
        (
            Some(json!({"modules":["claustrum", "sample-part"]})),
            "Credential Vault and sample-part on this computer haven't paused their shared permissions",
        ),
        (
            Some(json!({"modules":["claustrum"]})),
            "Credential Vault on this computer hasn't paused its shared permissions",
        ),
        (
            None,
            "a part of CortexKit on this computer hasn't paused its shared permissions",
        ),
    ] {
        let refused = refusal("guards_pending", detail);
        let (_, error) = refused_at_terminal(report(), Some(refused)).await;
        assert_eq!(
            error,
            format!("Not synced yet: {who}. Update CortexKit here with `ck upgrade`, then try again.")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn join_split_terminal_ends_before_the_preview_when_parts_stay_unpaused() {
    let mut report = report();
    report["result"]["permission_recovery"]["blocked_modules"] =
        json!(["claustrum", "sample-part"]);
    let mut calls = Calls::default();
    calls.expect(
        REGISTRY,
        split::STATUS,
        json!({}),
        Ok(json!({"result":{"state":"pending_review", "incident_id":INCIDENT}})),
    );
    for _ in 0..6 {
        calls.expect(REGISTRY, split::REPORT, json!({}), Ok(report.clone()));
    }
    let mut person = AtTerminal(Vec::new());
    let stop = split::try_join(&mut calls, &mut person, true)
        .await
        .err()
        .unwrap();
    assert!(calls.0.is_empty());
    assert!(person.0.is_empty());
    assert_eq!(
        stop.into_terminal().to_string(),
        "Not synced yet: Credential Vault and sample-part on this computer haven't paused their shared permissions. Update CortexKit here with `ck upgrade`, then try again."
    );
}

#[tokio::test(start_paused = true)]
async fn join_split_without_a_terminal_does_not_wait_for_parts() {
    for json in [false, true] {
        let mut calls = begin_review();
        let Ok(reply) = &mut calls.0.back_mut().unwrap().reply else {
            unreachable!()
        };
        reply["result"]["permission_recovery"]["blocked_modules"] = json!(["claustrum"]);
        let action = Action::Join {
            computer: "Studio".into(),
            after_pairing: false,
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let error = run_with(
            &mut calls,
            action,
            json.into(),
            false,
            &mut stdout,
            &mut stderr,
        )
        .await
        .unwrap_err();
        assert!(calls.0.is_empty());
        assert!(error.to_string().contains("needs a terminal"));
        assert!(!stdout.is_empty());
        assert!(!String::from_utf8(stderr).unwrap().contains("Waiting for"));
    }
}

#[tokio::test]
async fn join_split_terminal_ignores_rows_that_settle_themselves() {
    let blocked = |automatic: bool| {
        let mut report = report();
        if automatic {
            let mut row = report["result"]["items"][1].clone();
            row["entry_id"] = json!("000000000000000000000000000000aa");
            row.as_object_mut().unwrap().remove("choices");
            report["result"]["automatic"] = json!([row]);
        }
        report
    };
    let apply = || Some(refusal("guards_pending", None));
    assert_eq!(
        refused_at_terminal(blocked(true), apply()).await,
        refused_at_terminal(blocked(false), apply()).await
    );
}

#[tokio::test(start_paused = true)]
async fn join_split_terminal_says_what_paused_permissions_wait_for() {
    let blocked = "Credential Vault and sample-part on this computer haven't paused their shared permissions yet, so update CortexKit here with `ck upgrade`. ";
    for (modules, added) in [
        (Some(json!(["claustrum", "sample-part"])), blocked),
        (Some(json!([])), ""),
        (None, ""),
    ] {
        for json in [false, true] {
            let mut status: Value =
                serde_json::from_str(include_str!("split-wire/status-waiting-permissions.json"))
                    .unwrap();
            let status = &mut status[0]["reply"];
            if let Some(modules) = &modules {
                status["result"]["permission_recovery"]["blocked_modules"] = modules.clone();
            }
            let mut calls = Calls::default();
            calls.roster(peer_hub(), "established");
            calls.expect(REGISTRY, split::STATUS, json!({}), Ok(status.clone()));
            // Once when the wait begins, and once more for the missing name.
            for _ in 0..2 {
                calls.expect(
                    "callosum",
                    "callosum.computers_read",
                    json!({}),
                    Err(CallFailure::NoReply),
                );
            }
            let action = Action::Join {
                computer: "Studio".into(),
                after_pairing: false,
            };
            let mut stdout = Vec::new();
            run_with(
                &mut calls,
                action,
                json.into(),
                false,
                &mut stdout,
                &mut Vec::new(),
            )
            .await
            .unwrap();
            assert!(calls.0.is_empty());
            let stdout = String::from_utf8(stdout).unwrap();
            if json {
                let mut expected = json!({
                    "result":"joined_again", "permissions":"paused", "offline":["fedcba98"],
                    "backup_path":"/example/registry/store.db.pre-reconcile-123456-0adfa591",
                });
                if !added.is_empty() {
                    expected["blocked_parts"] = json!(["Credential Vault", "sample-part"]);
                }
                let value: Value = serde_json::from_str(&stdout).unwrap();
                assert_eq!(value, expected);
            } else {
                assert_eq!(
                    stdout,
                    format!("In sync again. Permissions stay paused until fedcba98 has reported. {added}Resume now: ck hub join --resume-permissions\n")
                );
            }
        }
    }
}

const OWN: &str = "11111111111111111111111111111111";
const WORK: &str = "22222222222222222222222222222222";
const SHED: &str = "33333333333333333333333333333333";
const JOINED_AGAIN: &str = "In sync again. What this computer had before is kept at /example/registry/store.db.pre-reconcile-123456-0adfa591.\n";

/// The service's answer while the computers in `missing` haven't reported.
fn waits_for(missing: &[&str]) -> Value {
    let mut status: Value =
        serde_json::from_str(include_str!("split-wire/status-waiting-permissions.json")).unwrap();
    let mut reply = status[0]["reply"].take();
    reply["result"]["permission_recovery"]["missing_witnesses"] = json!(missing);
    reply
}

fn with(mut reply: Value, member: &str, value: Value) -> Value {
    reply["result"][member] = value;
    reply
}

fn done() -> Value {
    let status: Value = serde_json::from_str(include_str!("split-wire/status-done.json")).unwrap();
    status[0]["reply"].clone()
}

/// The recorded list of computers with one more, "Garden shed".
fn computers() -> Value {
    let data: Value = serde_json::from_str(include_str!("split-wire/computers-read.json")).unwrap();
    let mut reply = data["cases"][0]["reply"].clone();
    reply["computers"].as_array_mut().unwrap().push(
        json!({"machine_id":SHED, "fingerprint":"648aa5c579fb30f38af744d97d6ec840", "name":"Garden shed"}),
    );
    json!({"result":reply})
}

fn expect_computers(calls: &mut Calls, reply: Result<Value, CallFailure>) {
    calls.expect("callosum", "callosum.computers_read", json!({}), reply);
}

fn joined(first: Value, computers: Option<Result<Value, CallFailure>>) -> Calls {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.expect(REGISTRY, split::STATUS, json!({}), Ok(first));
    if let Some(reply) = computers {
        expect_computers(&mut calls, reply);
    }
    calls
}

/// What `ck hub join` prints at its end, and after how many seconds.
async fn ending(mut calls: Calls, json: bool) -> (Result<(), CkError>, String, u64) {
    let started = Instant::now();
    let action = Action::Join {
        computer: "Studio".into(),
        after_pairing: false,
    };
    let (result, out, err) = calls.run(action, json).await;
    let phase = if json {
        ""
    } else {
        "Waiting for permissions. 4 of 4\n"
    };
    assert_eq!(err, phase);
    (result, out, started.elapsed().as_secs())
}

fn paused(until: &str) -> String {
    format!("In sync again. Permissions stay paused until {until} reported. Resume now: ck hub join --resume-permissions\n")
}

#[tokio::test(start_paused = true)]
async fn join_split_says_nothing_about_paused_permissions_that_count_again() {
    let released = json!({"phase":"complete"});
    for next in [
        done(),
        // What the service says once it has forgotten the finished recovery.
        with(done(), "permission_recovery", Value::Null),
        with(waits_for(&[]), "permission_recovery", released.clone()),
    ] {
        let mut calls = joined(waits_for(&[OWN, WORK]), Some(Ok(computers())));
        calls.expect(REGISTRY, split::STATUS, json!({}), Ok(next));
        let (result, out, seconds) = ending(calls, false).await;
        result.unwrap();
        assert_eq!((out.as_str(), seconds), (JOINED_AGAIN, 2));
    }

    // Nobody has to wait if the first answer says so already.
    let first = with(waits_for(&[WORK]), "permission_recovery", released);
    let (result, out, seconds) = ending(joined(first, None), false).await;
    result.unwrap();
    assert_eq!((out.as_str(), seconds), (JOINED_AGAIN, 0));
}

#[tokio::test(start_paused = true)]
async fn join_split_names_the_computers_of_the_newest_answer() {
    let mut newest = waits_for(&[SHED, OWN]);
    newest["result"]["permission_recovery"]["blocked_modules"] = json!(["claustrum"]);
    for unread in [false, true] {
        for json in [false, true] {
            let mut calls = joined(waits_for(&[WORK]), Some(Ok(computers())));
            if unread {
                calls.expect(REGISTRY, split::STATUS, json!({}), Ok(newest.clone()));
                for _ in 0..9 {
                    calls.expect(
                        REGISTRY,
                        split::STATUS,
                        json!({}),
                        Err(CallFailure::NoReply),
                    );
                }
            } else {
                for _ in 0..9 {
                    calls.expect(REGISTRY, split::STATUS, json!({}), Ok(waits_for(&[WORK])));
                }
                calls.expect(REGISTRY, split::STATUS, json!({}), Ok(newest.clone()));
            }
            let (result, out, seconds) = ending(calls, json).await;
            result.unwrap();
            assert_eq!(seconds, 20);
            if json {
                let out: Value = serde_json::from_str(&out).unwrap();
                assert_eq!(out["permissions"], "paused");
                assert_eq!(out["offline"], json!(["Garden shed"]));
                assert_eq!(out["blocked_parts"], json!(["Credential Vault"]));
            } else {
                assert_eq!(out, "In sync again. Permissions stay paused until Garden shed has reported. Credential Vault on this computer hasn't paused its shared permissions yet, so update CortexKit here with `ck upgrade`. Resume now: ck hub join --resume-permissions\n");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn join_split_goes_on_looking_after_an_answer_that_did_not_come() {
    let mut calls = joined(waits_for(&[WORK]), Some(Ok(computers())));
    for _ in 0..4 {
        calls.expect(
            REGISTRY,
            split::STATUS,
            json!({}),
            Err(CallFailure::NoReply),
        );
    }
    // A service that has just started may say this before the join's real state.
    let running = with(waits_for(&[WORK]), "state", json!("running"));
    calls.expect(REGISTRY, split::STATUS, json!({}), Ok(running));
    calls.expect(REGISTRY, split::STATUS, json!({}), Ok(done()));
    let (result, out, seconds) = ending(calls, false).await;
    result.unwrap();
    assert_eq!((out.as_str(), seconds), (JOINED_AGAIN, 12));
}

#[tokio::test(start_paused = true)]
async fn join_split_never_waits_for_this_computer_by_number() {
    for (missing, until, offline) in [
        (&[OWN][..], "this computer has reported too", json!([])),
        (&[OWN, WORK], "Work Desk has reported", json!(["Work Desk"])),
        (
            &[WORK, OWN, SHED],
            "Work Desk, Garden shed have reported",
            json!(["Work Desk", "Garden shed"]),
        ),
        // Nobody gave this one a name.
        (
            &[OWN, INCIDENT],
            "fafafafa has reported",
            json!(["fafafafa"]),
        ),
        // The service doesn't say who is missing.
        (&[], "the other computers have reported", json!([])),
    ] {
        for json in [false, true] {
            let first = (!missing.is_empty()).then(|| Ok(computers()));
            let mut calls = joined(waits_for(missing), first);
            for _ in 0..10 {
                calls.expect(REGISTRY, split::STATUS, json!({}), Ok(waits_for(missing)));
            }
            if missing.contains(&INCIDENT) {
                expect_computers(&mut calls, Ok(computers()));
            }
            let (result, out, _) = ending(calls, json).await;
            result.unwrap();
            if json {
                let out: Value = serde_json::from_str(&out).unwrap();
                assert_eq!(out["offline"], offline);
            } else {
                assert_eq!(out, format!("In sync again. Permissions stay paused until {until}. Resume now: ck hub join --resume-permissions\n"));
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn join_split_knows_this_computer_without_connected_devices() {
    let mut calls = joined(waits_for(&[OWN, WORK]), Some(Err(CallFailure::NoReply)));
    let describe = Ok(json!({"machine_id":OWN}));
    calls.expect("subc", "server.describe", json!({}), describe);
    // At the end Connected Devices answers, and the other computer has a name.
    expect_computers(&mut calls, Ok(computers()));
    let (result, out, _) = ending(calls, false).await;
    result.unwrap();
    assert_eq!(out, paused("Work Desk has"));
}

#[tokio::test(start_paused = true)]
async fn join_split_stays_joined_when_the_service_turns_to_something_else() {
    for next in [
        with(done(), "incident_id", json!("0".repeat(32))),
        with(waits_for(&[SHED]), "incident_id", json!("0".repeat(32))),
        with(waits_for(&[SHED]), "state", json!("pending_review")),
        json!({"result":{"state":"none"}}),
    ] {
        let mut calls = joined(waits_for(&[WORK]), Some(Ok(computers())));
        calls.expect(REGISTRY, split::STATUS, json!({}), Ok(next));
        let (result, out, seconds) = ending(calls, false).await;
        result.unwrap();
        assert_eq!((out, seconds), (paused("Work Desk has"), 2));
    }

    // But the service may also find that this join failed after all.
    let mut calls = joined(waits_for(&[WORK]), Some(Ok(computers())));
    let failed = with(waits_for(&[WORK]), "state", json!("failed"));
    calls.expect(REGISTRY, split::STATUS, json!({}), Ok(failed));
    let (result, out, _) = ending(calls, false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Your computers could not be synced again. Ask for help with: ck doctor --issue"
    );
    assert_eq!(out, "");
}

#[tokio::test]
async fn join_split_resume_does_not_list_this_computer() {
    for (missing, lines, offline, error) in [
        (
            &[OWN][..],
            "Permissions are waiting for this computer.\n",
            json!([]),
            "This computer hasn't reported yet. Wait a moment, then try again.",
        ),
        (
            &[OWN, WORK],
            "Permissions are waiting for:\n  Work Desk (offline)\n",
            json!(["Work Desk"]),
            "The other computers may still be reporting. Wait for them, then try again.",
        ),
    ] {
        for (ready, json) in [(true, false), (true, true), (false, false)] {
            let mut calls = Calls::default();
            calls.expect(REGISTRY, split::STATUS, json!({}), Ok(waits_for(missing)));
            calls.expect(
                "callosum",
                permissions::STATUS,
                json!({"incident_id":INCIDENT}),
                Ok(json!({"result":{"phase":"waiting", "missing_witnesses":missing}})),
            );
            let rows: Vec<_> = missing
                .iter()
                .map(|id| json!({"machine_id":id, "state":"offline"}))
                .collect();
            calls.expect(
                "callosum",
                permissions::PREVIEW,
                json!({"incident_id":INCIDENT}),
                if ready {
                    Ok(json!({"result":{"incident_id":INCIDENT, "missing":rows, "preview_digest":"one"}}))
                } else {
                    Err(refusal("recovery_not_ready", None))
                },
            );
            expect_computers(&mut calls, Ok(computers()));
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            let output = Output {
                json_output: json.into(),
                out: &mut stdout,
                err: &mut stderr,
            };
            let refused = permissions::resume(&mut calls, output, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(calls.0.is_empty());
            let stdout = String::from_utf8(stdout).unwrap();
            let stderr = String::from_utf8(stderr).unwrap();
            if json {
                let value: Value = serde_json::from_str(&stdout).unwrap();
                assert_eq!(value["split"]["offline"], offline);
            } else if ready {
                assert_eq!(stdout, lines);
            } else {
                assert_eq!(refused, error);
                assert_eq!(stdout, "");
                let line =
                    "Permissions stay paused until these computers have reported: Work Desk.\n";
                assert_eq!(stderr, if missing.len() == 1 { "" } else { line });
            }
        }
    }
}

#[tokio::test]
async fn join_split_terminal_says_that_a_refused_join_has_not_begun() {
    for (error, text) in [
        (
            said(
                "fed_not_ready",
                "Connected Devices is not ready for permission recovery",
            ),
            "Not synced: Connected Devices on this computer isn't ready yet. Wait a minute, then try again.",
        ),
        (
            said("later_code", "Another part\u{1b}[2J has to finish first."),
            r"Not synced: Another part\x1b[2J has to finish first. Wait a moment, then try again.",
        ),
        (
            refusal("operator_confirmation_busy", None),
            "Not synced: this computer is asking another question right now. Answer that one first, then try again.",
        ),
        (
            CallFailure::RouteRefused(None),
            "Not synced: a part of CortexKit on this computer didn't answer. Wait a moment, then try again.",
        ),
        (
            CallFailure::NoReply,
            "Could not confirm the join. Check `ck hub status` before retrying.",
        ),
    ] {
        assert_eq!(refused_at_terminal(report(), Some(error)).await.1, text);
    }
}
