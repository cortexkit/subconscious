use std::cell::{Cell, RefCell};

use serde::Deserialize;

use super::super::join::{write_id_changes, IdChange, Stop};
use super::*;

const FLEET: &str = "dddddddddddddddddddddddddddddddd";
pub(super) const FIRST_DIGEST: &str =
    "1111111111111111111111111111111111111111111111111111111111111111";
pub(super) const SECOND_DIGEST: &str =
    "2222222222222222222222222222222222222222222222222222222222222222";

pub(super) fn join_target(computer: &str) -> Action {
    Action::Join {
        computer: computer.into(),
        after_pairing: false,
    }
}

pub(super) fn join_target_after_pairing(computer: &str) -> Action {
    Action::Join {
        computer: computer.into(),
        after_pairing: true,
    }
}

#[tokio::test(start_paused = true)]
async fn join_waits_for_the_bus_through_sign_in_and_startup() {
    let mut calls = Calls::default();
    let mut devices = roster(self_hub(), "established");
    devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint":PEER});
    calls.inventory(devices);
    for (code, detail) in [
        (
            "target_unavailable",
            json!({"reason":"computer_needs_sign_in", "expected_back":false}),
        ),
        ("target_unavailable", switched_off_bus()),
        (
            "module_warming",
            json!({"reason":"starting", "expected_back":true}),
        ),
    ] {
        let body = subc_protocol::ErrorBody::new(code, "Not up yet.").with_detail(detail);
        calls.expect(
            "ckbus",
            "ckbus.hub_status",
            json!({}),
            Err(CallFailure::RouteRefused(Some(body))),
        );
    }
    calls.join_bus(bus(Some(OLD), "ok"));
    calls.expect(
        "callosum",
        "callosum.hub_set",
        json!({"fingerprint":PEER}),
        Err(refusal("fed_operator_confirmation_refused", None)),
    );
    let (result, _, _) = calls.run(join_target("Studio"), true).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Not joined: the change was declined."
    );
}

fn switched_off_bus() -> Value {
    json!({"expected_back":false,"causes":[{"code":"part_switched_off","group":"other","module":"subc"}]})
}

#[tokio::test(start_paused = true)]
async fn join_names_the_bus_wait_before_giving_up_after_ten_seconds() {
    let mut calls = Calls::default();
    let mut devices = roster(self_hub(), "established");
    devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint":PEER});
    calls.inventory(devices);
    for _ in 0..5 {
        let body = subc_protocol::ErrorBody::new("target_unavailable", "Switched off.")
            .with_detail(switched_off_bus());
        calls.expect(
            "ckbus",
            "ckbus.hub_status",
            json!({}),
            Err(CallFailure::RouteRefused(Some(body))),
        );
    }
    let before = Instant::now();
    let (result, _, err) = calls.run(join_target("Studio"), true).await;
    assert_eq!(before.elapsed(), Duration::from_secs(10));
    assert_eq!(
        err,
        "Waiting for this computer to say which main computer it uses.\n"
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "Not joined: the Message Bus did not say which main computer this one uses now. Try again shortly."
    );
}

pub(super) fn changes() -> Value {
    json!([
        {"kind":"project", "old_id":"project-old", "new_id":"project-new"},
        {"kind":"agent", "old_id":"head-old", "new_id":"head-new"},
        {"kind":"project", "old_id":"other-old", "new_id":"other-new"}
    ])
}

pub(super) fn report(state: &str, digest: &str, lines: &[&str]) -> Value {
    json!({
        "state":state, "hub_id":NEW, "report_digest":digest, "summary":lines,
        "agents":[], "projects":[], "workspaces":[], "profile_differs":false
    })
}

impl Calls {
    fn join_cancel(&mut self, code: Option<&str>) {
        let reply = match code {
            // Neither the connection refusal nor an unrecognized code was recorded.
            Some(code @ ("hub_unavailable" | "unknown_refusal")) => Err(refusal(code, None)),
            _ => {
                let file = if code == Some("join_not_cancellable") {
                    "join-cancel-not-cancellable.json"
                } else {
                    "join-cancel.json"
                };
                let entry = hub_join_samples(file)
                    .into_iter()
                    .find(|entry| match code {
                        None => entry["reply"].get("result").is_some(),
                        Some(code) => entry["reply"]["code"] == code,
                    })
                    .unwrap_or_else(|| panic!("{file} has no cancel sample for {code:?}"));
                hub_join_reply(&entry)
            }
        };
        // Replay only the reply: ck sends no parameters, even though the
        // invalid_params sample was recorded with an unexpected field.
        self.can_leave_hub(false);
        self.expect("entorhinal", "hub.join_cancel", json!({}), reply);
    }

    fn leave_hub(&mut self, reply: Result<Value, CallFailure>) {
        self.can_leave_hub(true);
        self.expect("callosum", "callosum.hub_leave", json!({}), reply);
    }

    pub(super) fn inventory(&mut self, devices: Value) {
        self.expect("callosum", "callosum.devices_read", json!({}), Ok(devices));
    }

    pub(super) fn join_bus(&mut self, value: Value) {
        self.expect("ckbus", "ckbus.hub_status", json!({}), Ok(value));
    }

    pub(super) fn join_report(&mut self, reply: Result<Value, CallFailure>) {
        self.expect(
            "entorhinal",
            "hub.join_report",
            json!({}),
            reply.map(|body| json!({"result":body})),
        );
    }

    pub(super) fn join_apply(&mut self, digest: &str, reply: Result<Value, CallFailure>) {
        self.expect(
            "entorhinal",
            "hub.join_apply",
            json!({"report_digest":digest}),
            reply.map(|body| json!({"result":body})),
        );
    }

    pub(super) fn join_status(&mut self, state: &str, id: Option<&str>, changes: Value) {
        self.expect(
            "entorhinal",
            "hub.join_status",
            json!({}),
            Ok(json!({"result": {
                "state":state, "hub_id":id, "id_changes":changes
            }})),
        );
    }

    pub(super) fn join_records(&mut self, id: Option<&str>) {
        self.join_registry(id, "installed");
    }

    pub(super) fn join_registry(&mut self, id: Option<&str>, state: &str) {
        let registry = registry(id, state);
        self.expect("entorhinal", "hub.move_status", json!({}), Ok(registry));
    }

    fn join_switch(&mut self, reply: Result<Value, CallFailure>) {
        let mut devices = roster(self_hub(), "established");
        devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint":PEER});
        self.inventory(devices);
        self.join_bus(bus(Some(OLD), "ok"));
        self.expect(
            "callosum",
            "callosum.hub_set",
            json!({"fingerprint":PEER}),
            reply,
        );
    }

    fn join_linked(&mut self) {
        self.join_switch(Ok(json!({})));
        self.join_bus(bus(Some(NEW), "ok"));
    }

    fn join_resume(&mut self, state: &str) {
        self.roster(peer_hub(), "established");
        self.join_bus(bus(Some(NEW), "ok"));
        self.join_status(state, Some(NEW), json!([]));
    }
}

async fn run_join_cancel(
    argv: &[&str],
    code: Option<&str>,
) -> (Result<(), CkError>, String, String) {
    let args = super::super::super::parse_args(argv.iter().map(OsString::from)).unwrap();
    let Command::Hub(action) = args.command else {
        panic!("expected a hub command");
    };
    let mut calls = Calls::default();
    calls.join_cancel(code);
    calls.run_verbose(action, args.json, args.verbose).await
}

#[tokio::test(start_paused = true)]
async fn join_and_cancel_name_what_keeps_the_person_from_being_asked() {
    let setup = "ck setup operator-prompt";
    // The module that asked passes on the daemon's reason.
    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report(Ok(report("review", FIRST_DIGEST, &[])));
    calls.join_apply(
        FIRST_DIGEST,
        Err(refusal(
            "operator_presence_unavailable",
            Some(json!({"reason": "operator_prompt_setup_required"})),
        )),
    );
    let (result, _, _) = calls.run(join_target("Studio"), false).await;
    let error = result.unwrap_err().to_string();
    assert!(
        error.starts_with("Not joined: ") && error.contains(setup),
        "{error}"
    );

    // The module leaves the reason out of its refusal; this computer knows it.
    super::super::super::ck_terminal_confirm::MISSING_HERE.set(Some(
        subc_control::operator_prompt::OperatorPrompt::rule_missing(),
    ));
    let (result, _, _) = run_join_cancel(
        &["ck", "hub", "join", "--cancel"],
        Some("operator_presence_unavailable"),
    )
    .await;
    let error = result.unwrap_err().to_string();
    assert!(
        error.starts_with("Nothing was cancelled: ") && error.contains(setup),
        "{error}"
    );
}

#[tokio::test]
async fn join_cancel_reports_success_in_text_and_json() {
    let (result, out, err) = run_join_cancel(&["ck", "hub", "join", "--cancel"], None).await;
    result.unwrap();
    assert_eq!(out, "The pending join was forgotten. If `ck hub status` still shows no main computer, update CortexKit to make this computer its own main computer again.\n");
    assert!(err.is_empty());

    let (result, out, err) =
        run_join_cancel(&["ck", "hub", "join", "--cancel", "--json"], None).await;
    result.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({"cancelled":true,"hub_id":JOIN_HUB})
    );
    assert!(err.is_empty());
}

#[tokio::test]
async fn join_cancel_with_capability_restores_own_hub() {
    let mut calls = Calls::default();
    calls.leave_hub(Ok(json!({})));
    let (result, out, err) = calls.run(Action::CancelJoin, true).await;
    result.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({"cancelled": true, "hub": "own"})
    );
    assert!(err.is_empty());

    let mut calls = Calls::default();
    calls.leave_hub(Ok(json!({})));
    let (result, out, err) = calls.run(Action::CancelJoin, false).await;
    result.unwrap();
    assert_eq!(
        out,
        "Join cancelled. This computer is its own main computer again.\n"
    );
    assert!(err.is_empty());
}

#[tokio::test]
async fn join_cancel_with_capability_explains_refusals_without_falling_back() {
    for (code, cause, started, hint) in [
        (
            "no_join_pending",
            "nothing_to_cancel",
            "no",
            "nothing to cancel",
        ),
        (
            "join_not_cancellable",
            "join_not_cancellable",
            "no",
            "can only finish",
        ),
        (
            "hub_has_other_members",
            "cancel_hub_has_other_members",
            "no",
            "Check which computers",
        ),
        (
            "join_report_changed",
            "cancel_join_changed",
            "no",
            "Run `ck hub join --cancel` again",
        ),
        (
            "hub_move_held",
            "cancel_hub_move_held",
            "no",
            "Wait for that to finish",
        ),
        (
            "hub_not_ready",
            "cancel_hub_unavailable",
            "no",
            "Wait a moment",
        ),
        (
            "hub_leave_unavailable",
            "cancel_unavailable",
            "no",
            "Update CortexKit",
        ),
        (
            "operator_declined",
            "cancel_verify_declined",
            "no",
            "wasn't confirmed",
        ),
        (
            "operator_presence_unavailable",
            "cancel_verify_unavailable",
            "no",
            "Verifying it's you",
        ),
        (
            "unrecognized",
            "cancel_unconfirmed",
            "unknown",
            "Could not confirm",
        ),
    ] {
        let mut calls = Calls::default();
        calls.leave_hub(Err(refusal(code, None)));
        let (result, out, err) = calls.run(Action::CancelJoin, true).await;
        assert!(
            matches!(result, Err(CkError::RenderedExit { exit_code: 1 })),
            "{code}"
        );
        let report: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(report["code"], code);
        assert!(
            report["message"].as_str().unwrap().contains(hint),
            "{report}"
        );
        let causes = cortexkit_causes::Causes::from_detail(&report["detail"]).unwrap();
        assert_eq!(causes.len(), 1);
        assert_eq!(causes.first().code, cause);
        assert_eq!(causes.first().started.as_ref().unwrap().as_str(), started);
        assert!(err.is_empty(), "{code}");
    }
}

#[tokio::test]
async fn join_cancel_while_returning_to_own_hub_reports_progress_not_failure() {
    let setup_error = "Another program is using a port that the main computer needs.\n";
    for (detail, expected_error) in [
        (None, None),
        (
            Some(json!({"hub_setup_error": setup_error})),
            Some(setup_error),
        ),
        (Some(json!({"hub_setup_error": 42})), None),
    ] {
        for json in [false, true] {
            let mut calls = Calls::default();
            calls.leave_hub(Err(refusal("hub_leave_pending", detail.clone())));
            let (result, out, err) = calls.run(Action::CancelJoin, json).await;
            assert!(matches!(
                result,
                Err(CkError::RenderedExit { exit_code: 2 })
            ));
            if json {
                let report: Value = serde_json::from_str(&out).unwrap();
                assert_eq!(report["code"], "hub_leave_pending");
                assert!(report.get("cancelled").is_none());
                assert_eq!(report["detail"]["hub_setup_error"].as_str(), expected_error);
                let causes = cortexkit_causes::Causes::from_detail(&report["detail"]).unwrap();
                assert_eq!(causes.first().code, "cancel_pending");
                assert_eq!(causes.first().started.as_ref().unwrap().as_str(), "yes");
                assert!(err.is_empty());
            } else {
                assert!(out.is_empty());
                assert!(err.contains("It continues on its own. Run `ck hub join --cancel` again"));
                if expected_error.is_some() {
                    assert!(err.ends_with(
                        "Another program is using a port that the main computer needs.\\n\n"
                    ));
                } else {
                    assert_eq!(err.lines().count(), 1, "{err}");
                }
            }
        }
    }
}

#[tokio::test]
async fn join_cancel_with_a_lost_or_invalid_reply_is_unconfirmed() {
    for reply in [
        Err(CallFailure::NoReply),
        Ok(json!({"result": {}})),
        Ok(Value::Null),
    ] {
        let mut calls = Calls::default();
        calls.leave_hub(reply);
        let (result, out, err) = calls.run(Action::CancelJoin, true).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Could not confirm the cancellation; check `ck hub status` before retrying."
        );
        assert!(out.is_empty() && err.is_empty());
    }
}

#[tokio::test]
async fn join_cancel_explains_refusals_and_preserves_codes_in_json() {
    for (code, reason, cause, started) in [
        (
            "no_join_pending",
            "No join is waiting, so there is nothing to cancel.",
            "nothing_to_cancel", "no",
        ),
        (
            "join_not_cancellable",
            "The join has already started changing keys or records and can only finish now. Run `ck hub status` to follow it.",
            "join_not_cancellable", "no",
        ),
        ("operator_declined", "The join continues: it wasn't confirmed that it's you (the question was declined or closed, or the password was wrong).", "cancel_verify_declined", "no"),
        (
            "operator_presence_unavailable",
            "Nothing was cancelled. Verifying it's you didn't complete.",
            "cancel_verify_unavailable", "no",
        ),
        ("hub_unavailable", "The connection to your main computer isn't ready yet; try again shortly.", "cancel_hub_unavailable", "no"),
        (
            "invalid_params",
            "Could not confirm the cancellation; check `ck hub status` before retrying.",
            "cancel_unconfirmed", "unknown",
        ),
        (
            "unknown_refusal",
            "Could not confirm the cancellation; check `ck hub status` before retrying.",
            "cancel_unconfirmed", "unknown",
        ),
    ] {
        let (result, out, err) = run_join_cancel(&["ck", "hub", "join", "--cancel"], Some(code)).await;
        let error = result.unwrap_err();
        assert_eq!(error.exit_code(), 1);
        assert_eq!(error.to_string(), reason, "{code}");
        assert!(out.is_empty() && err.is_empty(), "{code}");

        let (result, out, err) =
            run_join_cancel(&["ck", "hub", "join", "--cancel", "--json"], Some(code)).await;
        assert!(matches!(result, Err(CkError::RenderedExit { exit_code: 1 })));
        let mut report: Value = serde_json::from_str(&out).unwrap();
        let detail = report.as_object_mut().unwrap().remove("detail").unwrap();
        assert_eq!(report, json!({"code":code,"message":reason}));
        let causes = cortexkit_causes::Causes::from_detail(&detail).unwrap();
        assert_eq!(causes.len(), 1);
        assert_eq!(causes.first().code, cause);
        assert_eq!(causes.first().started.as_ref().unwrap().as_str(), started);
        assert!(err.is_empty(), "{code}");
    }
}

#[tokio::test]
async fn join_cancel_prints_the_refusal_code_with_either_placement_of_verbose() {
    for args in [
        ["ck", "--verbose", "hub", "join", "--cancel"],
        ["ck", "hub", "join", "--cancel", "--verbose"],
    ] {
        let (result, out, err) = run_join_cancel(&args, Some("operator_declined")).await;
        assert!(matches!(
            result,
            Err(CkError::RenderedExit { exit_code: 1 })
        ));
        assert!(out.is_empty());
        assert_eq!(
            err,
            "The join continues: it wasn't confirmed that it's you (the question was declined or closed, or the password was wrong).\nRefusal code: operator_declined\n"
        );
    }
}

#[test]
fn join_cancel_requires_no_computer_and_appears_in_help() {
    let parse_args =
        |argv: &[&str]| super::super::super::parse_args(argv.iter().map(OsString::from));
    for args in [
        ["ck", "hub", "join", "--cancel", "Studio"],
        ["ck", "hub", "join", "Studio", "--cancel"],
    ] {
        assert!(matches!(parse_args(&args), Err(CkError::Usage(_))));
    }
    assert!(matches!(
        parse_args(&["ck", "hub", "--help"]).unwrap().command,
        Command::Help(text) if text.contains("ck hub join --cancel [--json]")
            && text.contains("makes this computer its own main computer again")
    ));
}

#[tokio::test]
async fn join_refuses_targets_other_than_paired_computers() {
    for target in ["Workshop", "Desk", "Phone", LOCAL] {
        let mut calls = Calls::default();
        calls.roster(self_hub(), "established");
        let (result, out, err) = calls.run(join_target(target), false).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Not joined: {target} is not a paired computer.")
        );
        assert!(out.is_empty() && err.is_empty());
    }
}

#[tokio::test]
async fn join_requires_pairing_with_the_fleet_hub() {
    let mut calls = Calls::default();
    let mut devices = roster(Value::Null, "established");
    devices["unpaired_hub"] = json!({"fingerprint":FLEET, "name":"Workshop"});
    calls.inventory(devices);
    let (result, _, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(result.unwrap_err().to_string(), "Pair with Workshop first.");
}

#[tokio::test]
async fn join_switches_to_the_reported_hub_instead_of_the_selected_computer() {
    let mut calls = Calls::default();
    let mut devices = roster(self_hub(), "established");
    devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint":FLEET});
    devices["devices"].as_array_mut().unwrap().push(json!({
        "fingerprint": FLEET, "name": "Workshop", "device_class":"computer", "trust":"verified"
    }));
    calls.inventory(devices);
    calls.join_bus(bus(Some(OLD), "ok"));
    calls.expect(
        "callosum",
        "callosum.hub_set",
        json!({"fingerprint":FLEET}),
        Ok(json!({})),
    );
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_report(Ok(report("done", FIRST_DIGEST, &[])));
    calls.join_status("done", Some(NEW), json!([]));
    let (result, out, err) = calls.run(join_target(PEER), false).await;
    result.unwrap();
    assert_eq!(
        out,
        "Syncing this computer with Workshop:\nProject ID changes: 0; Fonso ID changes: 0.\ndone\n"
    );
    assert!(err.is_empty());
}

#[tokio::test]
async fn join_tells_the_terminal_it_already_uses_the_named_hub_and_preserves_json() {
    for state in ["none", "done"] {
        for json in [false, true] {
            let mut calls = Calls::default();
            calls.roster(self_hub(), "established");
            calls.join_bus(bus(Some(OLD), "ok"));
            calls.join_status(state, (state == "done").then_some(OLD), json!([]));
            calls.join_records(Some(OLD));
            let (result, out, err) = calls.run(join_target("Studio"), json).await;
            if json {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "Not joined: both computers already use the same main computer."
                );
                assert!(out.is_empty());
            } else {
                result.unwrap();
                assert_eq!(
                    out,
                    "This computer already uses Desk as its main computer.\n"
                );
            }
            assert!(err.is_empty());
        }
    }
}

/// Connected Devices chooses the hub by itself after a pairing, and the message
/// bus gets there up to a minute later.
#[tokio::test(start_paused = true)]
async fn join_waits_while_this_computer_connects_to_the_chosen_hub() {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    for _ in 0..30 {
        calls.join_bus(bus(Some(NEW), "moving"));
    }
    // A join of an earlier hub isn't this one.
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_status("join_pending", Some(OLD), json!([]));
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_status("none", None, json!([]));
    calls.join_records(None);
    calls.join_report(Err(refusal("no_join_pending", None)));
    calls.join_records(Some(NEW));
    let (result, out, err) = calls.run(join_target("Studio"), false).await;
    result.unwrap();
    assert!(out.contains("are here now."), "{out}");
    assert_eq!(err, "Connecting to your main computer, Studio…\n");

    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    for _ in 0..90 {
        calls.join_bus(bus(Some(NEW), "moving"));
    }
    let (result, _, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "This computer is still connecting to your main computer. Try again shortly."
    );
}

#[tokio::test]
async fn join_switch_refusal_does_not_wait_for_a_link_or_request_a_report() {
    let mut calls = Calls::default();
    calls.join_switch(Err(refusal("fed_operator_confirmation_refused", None)));
    let (result, out, err) = calls.run(join_target("Studio"), true).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Not joined: the change was declined."
    );
    assert!(out.is_empty() && err.is_empty());
}

#[tokio::test(start_paused = true)]
async fn join_times_out_waiting_for_the_report_and_can_resume() {
    let mut calls = Calls::default();
    calls.join_linked();
    for index in 0..90 {
        calls.join_report(match index % 3 {
            0 => Err(refusal("join_keys_pending", None)),
            1 => Err(refusal("no_join_pending", None)),
            _ => Ok(json!({"state":"none"})),
        });
        if index % 3 != 0 {
            calls.join_records(None);
        }
    }
    let (result, out, err) = calls.run(join_target("Studio"), true).await;
    assert!(matches!(
        result,
        Err(CkError::RenderedExit { exit_code: 2 })
    ));
    assert_eq!(
        err,
        concat!(
        "Waiting until Studio has let this computer in. This can take three minutes…\n",
        "One of your other computers must be awake and connected. Run `ck hub join` again then.\n",
        "This computer keeps Studio as its main computer.\n",
    )
    );
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "hub_id":NEW, "report":null, "id_changes":[], "state":"join_pending"
        })
    );

    calls.join_resume("join_pending");
    calls.join_report(Ok(report("review", FIRST_DIGEST, &["Add the workspace."])));
    calls.join_apply(FIRST_DIGEST, Ok(json!({"id_changes":[]})));
    calls.join_status("done", Some(NEW), json!([]));
    let (result, out, err) = calls.run(join_target("Studio"), false).await;
    result.unwrap();
    assert!(out.ends_with("done\n") && err.is_empty());
}

const PARTED: &str = "This computer is out of sync with your other computers, because Fonsos and projects were changed on both sides. Nothing is lost. Update CortexKit as soon as there's a new version, then try again.";

/// Both sides went on alone after a common beginning. No report comes then, however long
/// the command waits. A computer that joined another hub earlier still shows that report.
#[tokio::test(start_paused = true)]
async fn join_stops_at_once_when_the_shared_lists_were_changed_separately() {
    for earlier_join in [false, true] {
        for selected in [false, true] {
            let mut calls = Calls::default();
            if selected {
                calls.join_resume("none");
                calls.join_registry(Some(OLD), "fenced");
            } else {
                calls.join_linked();
            }
            // Agents and Projects needs a moment to compare the lists.
            for state in ["seeding", "fenced", "fenced", "fenced"] {
                calls.join_report(if earlier_join {
                    let mut report = report("done", FIRST_DIGEST, &[]);
                    report["hub_id"] = json!(OLD);
                    Ok(report)
                } else {
                    Err(refusal("no_join_pending", None))
                });
                calls.join_registry(Some(OLD), state);
            }
            let started = Instant::now();
            let (result, out, _) = calls.run(join_target("Studio"), false).await;
            let error = result.unwrap_err();
            assert_eq!((error.to_string().as_str(), error.exit_code()), (PARTED, 1));
            assert!(out.is_empty(), "{out}");
            assert!(started.elapsed() < Duration::from_secs(10));
        }
    }
}

/// Right after the change to another hub, an ordinary join can look like that for a moment.
/// A stop for another cause isn't this one.
#[tokio::test(start_paused = true)]
async fn join_goes_on_when_the_shared_lists_only_seem_to_be_apart() {
    let mut calls = Calls::default();
    calls.join_linked();
    for (id, state) in [
        (OLD, "fenced"),
        (OLD, "fenced"),
        (OLD, "join_pending"),
        (OLD, "fenced"),
        (OLD, "fenced"),
        (NEW, "fenced"),
        (NEW, "fenced"),
        (NEW, "fenced"),
        (NEW, "installed"),
    ] {
        calls.join_report(Err(refusal("no_join_pending", None)));
        calls.join_registry(Some(id), state);
    }
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    result.unwrap();
    assert!(
        out.starts_with("This computer is in sync with Studio."),
        "{out}"
    );
}

/// A computer without projects or Fonsos never gets a report: its records
/// arrive by themselves, also when the hub was selected without this command.
#[tokio::test(start_paused = true)]
async fn join_of_an_empty_computer_ends_when_the_records_are_here() {
    for selected in [false, true] {
        let mut calls = Calls::default();
        if selected {
            calls.roster(peer_hub(), "established");
            calls.join_bus(bus(Some(NEW), "ok"));
            calls.join_status("none", None, json!([]));
            calls.join_records(None);
        } else {
            calls.join_linked();
        }
        calls.join_report(Err(refusal("no_join_pending", None)));
        calls.join_records(None);
        calls.join_report(Ok(json!({"state":"none"})));
        // Records of another hub are not these.
        calls.join_records(Some(OLD));
        calls.join_report(Ok(json!({"state":"none"})));
        calls.join_records(Some(NEW));
        let (result, out, err) = calls.run(join_target("Studio"), false).await;
        result.unwrap();
        assert_eq!(out, "This computer is in sync with Studio. The projects and Fonsos of your other computers are here now.\n");
        assert!(err.is_empty(), "{err}");
    }
}

#[tokio::test(start_paused = true)]
async fn join_right_after_a_pairing_waits_until_the_other_computer_names_its_hub() {
    let unnamed = || roster(Value::Null, "established");
    let mut calls = Calls::default();
    calls.inventory(unnamed());
    calls.inventory(unnamed());
    calls.roster(peer_hub(), "established");
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_status("none", None, json!([]));
    calls.join_records(None);
    calls.join_report(Ok(json!({"state":"none"})));
    calls.join_records(Some(NEW));
    let (result, out, err) = calls.run(join_target("Studio"), false).await;
    result.unwrap();
    assert!(
        out.starts_with("This computer is in sync with Studio."),
        "{out}"
    );
    assert_eq!(err, "Waiting for Studio…\n");

    let mut calls = Calls::default();
    for _ in 0..30 {
        calls.inventory(unnamed());
    }
    calls.expect(
        format!("fed:{PEER}:ckbus"),
        "ckbus.hub_status",
        json!({}),
        Err(CallFailure::NoReply),
    );
    let (result, _, _) = calls.run(join_target("Studio"), false).await;
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("hasn't said yet which main computer it uses"),
        "{error}"
    );
}

#[tokio::test(start_paused = true)]
async fn join_distinguishes_a_computer_that_replied_it_has_no_hub() {
    let mut calls = Calls::default();
    for _ in 0..30 {
        calls.roster(Value::Null, "established");
    }
    calls.expect(
        format!("fed:{PEER}:ckbus"),
        "ckbus.hub_status",
        json!({}),
        Ok(bus(None, "not_set_up")),
    );
    let (result, _, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Studio isn't set up as your first computer yet."
    );
}

#[tokio::test(start_paused = true)]
async fn join_waits_for_a_live_link_on_a_different_hub() {
    let mut calls = Calls::default();
    calls.join_switch(Ok(json!({})));
    calls.join_bus(bus(Some(OLD), "ok"));
    calls.join_bus(bus(Some(NEW), "moving"));
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_report(Ok(report("review", FIRST_DIGEST, &[])));
    calls.join_apply(FIRST_DIGEST, Ok(json!({"id_changes":changes()})));
    calls.join_status("done", Some(OLD), json!([]));
    calls.join_status("done", Some(NEW), changes());
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    result.unwrap();
    assert!(out.ends_with("Project ID changes: 2; Fonso ID changes: 1.\ndone\n"));
}

#[tokio::test(start_paused = true)]
async fn join_displays_and_applies_one_refreshed_report() {
    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report(Ok(report(
        "review",
        FIRST_DIGEST,
        &["  Keep spacing  ", "Second line"],
    )));
    calls.join_apply(FIRST_DIGEST, Err(refusal("join_report_changed", None)));
    calls.join_report(Ok(report("review", SECOND_DIGEST, &["New report"])));
    calls.join_apply(SECOND_DIGEST, Ok(json!({"id_changes":changes()})));
    calls.join_status("applying", Some(NEW), json!([]));
    calls.join_status("done", Some(NEW), changes());
    let (result, out, err) = calls.run(join_target("Studio"), false).await;
    result.unwrap();
    assert_eq!(
        out,
        concat!(
            "Syncing this computer with Studio:\n  Keep spacing  \nSecond line\n",
            "Syncing this computer with Studio:\nNew report\n",
            "Project ID changes: 2; Fonso ID changes: 1.\ndone\n",
        )
    );
    assert!(err.is_empty());
}

#[tokio::test(start_paused = true)]
async fn join_stops_if_the_refreshed_report_also_changes() {
    let mut calls = Calls::default();
    calls.join_linked();
    for digest in [FIRST_DIGEST, SECOND_DIGEST] {
        calls.join_report(Ok(report("review", digest, &[])));
        calls.join_apply(digest, Err(refusal("join_report_changed", None)));
    }
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "The join report changed again. Run `ck hub join` again to review it."
    );
    assert_eq!(out.matches("Syncing this computer with Studio:").count(), 2);
}

#[tokio::test(start_paused = true)]
async fn join_decline_keeps_the_hub_and_can_resume_without_switching() {
    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report(Ok(report("review", FIRST_DIGEST, &["Add the workspace."])));
    calls.join_apply(FIRST_DIGEST, Err(refusal("operator_declined", None)));
    let (result, out, err) = calls.run(join_target("Studio"), false).await;
    assert!(matches!(result, Err(CkError::Message(_))));
    assert_eq!(result.unwrap_err().to_string(), "Not joined. This computer uses the other main computer already, but its own projects and Fonsos wait until you run `ck hub join` again.");
    assert_eq!(
        out,
        "Syncing this computer with Studio:\nAdd the workspace.\n"
    );
    assert!(err.is_empty());

    calls.join_resume("join_pending");
    calls.join_report(Ok(report(
        "review",
        SECOND_DIGEST,
        &["Keep the fleet profile."],
    )));
    calls.join_apply(SECOND_DIGEST, Ok(json!({"id_changes":[]})));
    calls.join_status("done", Some(NEW), json!([]));
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    result.unwrap();
    assert!(out.ends_with("done\n"));
}

#[tokio::test(start_paused = true)]
async fn join_can_resume_while_applying_without_asking_for_confirmation_again() {
    let mut calls = Calls::default();
    calls.join_resume("applying");
    calls.join_report(Ok(report(
        "applying",
        FIRST_DIGEST,
        &["Add the workspace."],
    )));
    calls.join_status("applying", Some(NEW), json!([]));
    calls.join_status("done", Some(NEW), changes());
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    result.unwrap();
    assert_eq!(out, "Syncing this computer with Studio:\nAdd the workspace.\nProject ID changes: 2; Fonso ID changes: 1.\ndone\n");
}

#[tokio::test(start_paused = true)]
async fn join_stops_when_the_report_refuses_an_unavailable_hub() {
    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report(Err(refusal("hub_unavailable", None)));
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Studio did not answer. Try again when it reconnects."
    );
    assert!(out.is_empty());
}

#[tokio::test(start_paused = true)]
async fn join_report_refuses_pending_writes_and_names_the_previous_hub() {
    for (account_name, previous) in [(json!("Desk"), "Desk"), (Value::Null, LOCAL)] {
        let mut calls = Calls::default();
        let mut devices = roster(self_hub(), "established");
        devices["self"]["account_name"] = account_name;
        devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint":PEER});
        calls.inventory(devices);
        calls.join_bus(bus(Some(OLD), "ok"));
        calls.expect(
            "callosum",
            "callosum.hub_set",
            json!({"fingerprint":PEER}),
            Ok(json!({})),
        );
        calls.join_bus(bus(Some(NEW), "ok"));
        calls.join_report(Err(refusal("pending_writes", Some(json!({"count":2})))));
        let (result, out, _) = calls.run(join_target("Studio"), false).await;
        assert_eq!(result.unwrap_err().to_string(), format!("This computer has 2 changes that its previous main computer hasn't confirmed yet. Switch back to it with `ck callosum hub set {previous}`, wait a moment, then run `ck hub join` again."));
        assert!(out.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn join_apply_refuses_pending_writes_without_guessing_the_previous_hub_on_resume() {
    let mut calls = Calls::default();
    calls.join_resume("join_pending");
    calls.join_report(Ok(report("review", FIRST_DIGEST, &[])));
    calls.join_apply(
        FIRST_DIGEST,
        Err(refusal("pending_writes", Some(json!({"count":3})))),
    );
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(result.unwrap_err().to_string(), "This computer has 3 changes that its previous main computer hasn't confirmed yet. Switch back to the computer that was its main computer before with `ck callosum hub set`, wait a moment, then run `ck hub join` again.");
    assert_eq!(out, "Syncing this computer with Studio:\n");
}

#[tokio::test(start_paused = true)]
async fn join_stops_when_apply_refuses_a_missing_join() {
    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report(Ok(report("review", FIRST_DIGEST, &[])));
    calls.join_apply(FIRST_DIGEST, Err(refusal("no_join_pending", None)));
    let (result, _, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "No join is waiting for confirmation. Run `ck hub status` to see your main computer."
    );
}

#[tokio::test(start_paused = true)]
async fn join_stops_when_the_confirmation_prompt_cannot_be_shown() {
    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report(Ok(report("review", FIRST_DIGEST, &[])));
    calls.join_apply(
        FIRST_DIGEST,
        Err(refusal("operator_presence_unavailable", None)),
    );
    let (result, _, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(result.unwrap_err().to_string(), "Not joined. Verifying it's you didn't complete. Try again when you can verify it's you on this computer.");
}

async fn assert_join_refusal_messages(code: &str, report_message: &str, apply_message: &str) {
    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report(Err(refusal(code, None)));
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(result.unwrap_err().to_string(), report_message);
    assert!(out.is_empty());

    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report(Ok(report("review", FIRST_DIGEST, &[])));
    calls.join_apply(FIRST_DIGEST, Err(refusal(code, None)));
    let (result, _, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(result.unwrap_err().to_string(), apply_message);
}

macro_rules! join_refusal_test {
    ($code:ident, $message:literal) => {
        #[tokio::test(start_paused = true)]
        async fn $code() {
            assert_join_refusal_messages(stringify!($code), $message, $message).await;
        }
    };
}

join_refusal_test!(
    join_residence_unknown,
    "This computer hasn't confirmed where its Fonsos run yet, so run `ck hub join` again shortly."
);

#[test]
fn join_names_the_fonsos_without_a_known_place() {
    let says = |fonsos: Value| {
        // As Fonsos and Projects 0.1.193 answers, with a member that `ck` doesn't know.
        let body = ErrorBody::new(
            "join_residence_unknown",
            "Nobody can say any more where \"Keys\" runs: this computer's former main computer can't be reached.",
        )
        .with_detail(json!({
            "causes": [{"code": "join_residence_unknown", "group": "other", "module": "entorhinal"}],
            "fonsos": fonsos,
            "place_from": "nobody",
        }));
        let Some(Stop::Refused { terminal, app }) = refusal::join_refusal(&body) else {
            panic!("the refusal has words");
        };
        assert_eq!(app.code, "join_residence_unknown");
        assert!(app.retry);
        assert_eq!(app.causes("no")[0]["module"], "entorhinal");
        (terminal.to_string(), app.sentence, app.next)
    };
    let fonso = |name: &str| json!({"agent_id": "agent_0000000000000052", "name": name});

    let sentence = "This Fonso has no known place, and the computer that was your main one before can't be reached: Keys.";
    let next = "Turn that computer on and try again.";
    assert_eq!(
        says(json!([fonso("Keys")])),
        (format!("{sentence} {next}"), sentence.into(), next.into())
    );

    let (terminal, sentence, _) = says(json!([fonso("garden\u{1b}[2J"), fonso("keys")]));
    assert!(
        sentence.ends_with("can't be reached: garden[2J, keys."),
        "{sentence}"
    );
    assert!(terminal.starts_with("These Fonsos have no known place"));

    let many: Vec<_> = (1..=7).map(|n| fonso(&format!("F{n}"))).collect();
    let (_, sentence, _) = says(json!(many));
    assert!(
        sentence.ends_with("F1, F2, F3, F4, F5, and 2 more."),
        "{sentence}"
    );
    let (_, sentence, _) = says(json!([fonso(&"x".repeat(1_000))]));
    assert!(sentence.chars().count() < 300, "{sentence}");

    for unnamed in [json!([]), json!("?"), json!([{"agent_id": "a"}])] {
        let (_, sentence, _) = says(unnamed);
        assert_eq!(
            sentence,
            "This computer hasn't confirmed yet where its Fonsos run."
        );
    }
}

join_refusal_test!(
    join_agent_retired_in_fleet,
    "A Fonso that's live on this computer is already retired on your other computers."
);
join_refusal_test!(
    join_archived_agents_present,
    "A Fonso is archived on this computer. Restore it first, then join. Its archive couldn't be restored afterwards."
);
join_refusal_test!(
    join_agent_archived_in_fleet,
    "A Fonso of this computer is archived on one of your other computers. Restore it there first, then join."
);
join_refusal_test!(
    join_agent_conflict,
    "A Fonso has another role or other relationships here than on your other computers."
);
join_refusal_test!(
    join_agent_held_in_fleet,
    "A Fonso that would come along runs on another of your computers already."
);
join_refusal_test!(
    join_agent_name_unavailable,
    "One of this computer's Fonsos has a name that your other computers use too, and no free one was found."
);
join_refusal_test!(
    join_record_refused,
    "Your other computers wouldn't accept something that this computer brings along."
);
join_refusal_test!(
    join_hub_replaced,
    "This computer uses another main computer now than the one that this join was for. Choose the earlier one again, then try once more."
);
join_refusal_test!(
    join_not_cancellable,
    "The join has already started changing this computer and can only finish."
);

#[tokio::test(start_paused = true)]
async fn join_unknown_refusals_keep_the_generic_messages() {
    assert_join_refusal_messages(
        "some_future_refusal",
        "Could not read the join report. Try again shortly.",
        "Could not confirm the join. Check `ck hub status` before retrying.",
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn join_json_prints_only_one_final_object_with_the_structured_report() {
    let mut calls = Calls::default();
    calls.join_linked();
    let mut report = report("review", FIRST_DIGEST, &["  Keep spacing  "]);
    report["projects"] = json!([{
        "old_id":"project-old", "new_id":"project-new", "name":"Project",
        "matched":true, "placement_changed":false
    }]);
    calls.join_report(Ok(report.clone()));
    calls.join_apply(FIRST_DIGEST, Ok(json!({"id_changes":changes()})));
    calls.join_status("done", Some(NEW), changes());
    let (result, out, err) = calls.run(join_target("Studio"), true).await;
    result.unwrap();
    assert!(err.is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "hub_id":NEW, "report":report, "id_changes":changes(), "state":"done"
        })
    );
}

pub(super) const JOIN_HUB: &str =
    "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

pub(super) fn join_review_report() -> Value {
    hub_join_samples("join-report.json")
        .into_iter()
        .find(|entry| entry["reply"]["result"]["state"] == "review")
        .expect("join-report.json records a review report")
}

pub(super) fn join_sample(file: &str, state: &str) -> Value {
    hub_join_samples(file)
        .into_iter()
        .find(|entry| entry["reply"]["result"]["state"] == state)
        .unwrap_or_else(|| panic!("{file} records a {state} reply"))
}

pub(super) fn join_apply_success() -> Value {
    hub_join_samples("join-apply.json")
        .into_iter()
        .find(|entry| entry["reply"].get("result").is_some())
        .expect("join-apply.json records a confirmed apply")
}

fn join_apply_refusal(code: &str) -> Value {
    hub_join_samples("join-apply.json")
        .into_iter()
        .find(|entry| entry["reply"]["code"] == code)
        .unwrap_or_else(|| panic!("join-apply.json records a {code} refusal"))
}

impl Calls {
    fn join_linked_to(&mut self, hub_id: &str) {
        self.join_switch(Ok(json!({})));
        self.join_bus(bus(Some(hub_id), "ok"));
    }

    pub(super) fn join_report_sample(&mut self, entry: &Value) {
        self.expect(
            "entorhinal",
            "hub.join_report",
            json!({}),
            hub_join_reply(entry),
        );
    }

    pub(super) fn join_apply_sample(&mut self, digest: &str, entry: &Value) {
        // The recorded refusal replies were captured with a zero request
        // digest; the command always sends the digest of the report it just
        // reviewed, so the caller supplies the reviewed digest and the
        // sample only provides the reply body.
        self.expect(
            "entorhinal",
            "hub.join_apply",
            json!({"report_digest": digest}),
            hub_join_reply(entry),
        );
    }

    pub(super) fn join_status_sample(&mut self, entry: &Value) {
        self.expect(
            "entorhinal",
            "hub.join_status",
            json!({}),
            hub_join_reply(entry),
        );
    }

    fn join_resume_sample(&mut self, hub_id: &str, entry: &Value) {
        self.roster(peer_hub(), "established");
        self.join_bus(bus(Some(hub_id), "ok"));
        self.join_status_sample(entry);
    }
}

#[derive(Default)]
struct ReportOutput {
    bytes: RefCell<Vec<u8>>,
    flushed: Cell<usize>,
}

impl Write for &ReportOutput {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes.borrow_mut().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flushed.set(self.bytes.borrow().len());
        Ok(())
    }
}

struct CheckReportBeforeApply<'a> {
    calls: Calls,
    out: &'a ReportOutput,
}

impl ModuleCalls for CheckReportBeforeApply<'_> {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CallFailure> {
        if method == "hub.join_apply" {
            let bytes = self.out.bytes.borrow();
            let visible = std::str::from_utf8(&bytes[..self.out.flushed.get()]).unwrap();
            assert!(
                visible.contains("Fonsos carried (location checked "),
                "{visible}"
            );
            assert!(
                visible.ends_with(concat!(
                    "  Local head\n  Robin\n  Retired\n",
                    "These Fonsos stay behind:\n",
                    "  Wren (held by fedcba9876543210fedcba9876543210)\n",
                )),
                "{visible}"
            );
        }
        self.calls.call(module, method, params).await
    }

    async fn provides(&mut self, module: &str, capability: &str) -> bool {
        self.calls.provides(module, capability).await
    }

    async fn own_id(&mut self) -> Option<String> {
        self.calls.own_id().await
    }

    async fn read_within(
        &mut self,
        limit: Duration,
        module: &str,
        method: &str,
        params: Value,
    ) -> Option<Value> {
        self.calls.read_within(limit, module, method, params).await
    }
}

#[tokio::test(start_paused = true)]
async fn entorhinal_join_vectors_review_report_applies_recorded_id_changes() {
    let review = join_review_report();
    let report = &review["reply"]["result"];
    assert_eq!(report["hub_id"], JOIN_HUB);
    let digest = report["report_digest"]
        .as_str()
        .expect("recorded report carries its digest");
    let summary = report["summary"]
        .as_array()
        .expect("recorded report carries its summary");
    assert_eq!(summary.len(), 10);
    let renamed = report["agents"]
        .as_array()
        .expect("recorded report lists its agents")
        .iter()
        .find(|agent| agent["name"] == "Robin")
        .expect("recorded report renames Robin");
    assert_eq!(renamed["renamed_to"], "Robin-Workshop-2");
    assert!(report["agents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|agent| agent["merged_into"] == "agent_0000000000000014"));
    // The apply the command sends must echo the digest of the report it
    // reviewed, not a fresh value.
    let applied = join_apply_success();
    assert_eq!(applied["request"]["report_digest"], digest);
    let changes = applied["reply"]["result"]["id_changes"].clone();
    assert!(changes.as_array().unwrap().iter().any(|change| {
        change["kind"] == "project"
            && change["old_id"] == "pj-0000000000000001"
            && change["new_id"] == "pj-0000000000000002"
    }));
    assert!(changes.as_array().unwrap().iter().any(|change| {
        change["kind"] == "agent"
            && change["old_id"] == "agent_000000000000000a"
            && change["new_id"] == "agent_0000000000000014"
    }));
    let done = join_sample("join-status.json", "done");
    assert_eq!(done["reply"]["result"]["hub_id"], JOIN_HUB);
    assert_eq!(done["reply"]["result"]["id_changes"], changes);

    let mut calls = Calls::default();
    calls.join_linked_to(JOIN_HUB);
    calls.join_report_sample(&review);
    calls.join_apply_sample(digest, &applied);
    calls.join_status_sample(&done);
    let stdout = ReportOutput::default();
    let mut calls = CheckReportBeforeApply {
        calls,
        out: &stdout,
    };
    let mut err = Vec::new();
    let result = run_with(
        &mut calls,
        join_target("Studio"),
        false.into(),
        false,
        &mut &stdout,
        &mut err,
    )
    .await;
    result.unwrap();
    assert!(calls.calls.0.is_empty());
    assert!(err.is_empty());
    let out = String::from_utf8(stdout.bytes.into_inner()).unwrap();
    println!("{out}");
    let (summary, lists) = out.split_once("Fonsos carried (location checked ").unwrap();
    assert_eq!(
        summary,
        concat!(
            "Syncing this computer with Studio:\n",
            "Add this computer's 3 agents and 2 projects to the fleet with Studio? 1 agent stays in the old fleet.\n",
            "Merge workspace Work; keep the fleet's document\n",
            "Match project Local project (pj-0000000000000001) to pj-0000000000000002 in the fleet's workspace\n",
            "Add project Side project (pj-0000000000000003)\n",
            "Merge head Local head into Fleet head\n",
            "1 packages of Local head aren't carried over; install them on Fleet head if they're needed\n",
            "Rename agent Robin to Robin-Workshop-2\n",
            "Carry retired agent Retired\n",
            "Leave agent Wren in the old fleet\n",
            "Keep the fleet's profile\n",
        )
    );
    let (age, lists) = lists.split_once("):\n").unwrap();
    assert!(age.ends_with(" ago"), "{age}");
    assert_eq!(
        lists,
        concat!(
            "  Local head\n  Robin\n  Retired\n",
            "These Fonsos stay behind:\n",
            "  Wren (held by fedcba9876543210fedcba9876543210)\n",
            "Project ID changes: 1; Fonso ID changes: 1.\n",
            "done\n",
        )
    );
}

#[tokio::test(start_paused = true)]
async fn entorhinal_join_vectors_report_marks_returning_agents_and_named_holders() {
    let mut review = join_review_report();
    // The sample has no returning agent and knows its holder only by ID.
    let report = &mut review["reply"]["result"];
    report["agents"][1]["returning"] = json!(true);
    report["staying"][0]["holder_name"] = json!("Desk");
    let digest = report["report_digest"].as_str().unwrap().to_owned();

    let mut calls = Calls::default();
    calls.join_linked_to(JOIN_HUB);
    calls.join_report_sample(&review);
    calls.join_apply_sample(&digest, &join_apply_success());
    calls.join_status_sample(&join_sample("join-status.json", "done"));
    let (result, out, err) = calls.run(join_target("Studio"), false).await;
    result.unwrap();
    assert!(err.is_empty());
    assert!(
        out.contains("  Local head\n  Robin (returning)\n  Retired\n"),
        "{out}"
    );
    assert!(
        out.contains("These Fonsos stay behind:\n  Wren (held by Desk)\n"),
        "{out}"
    );
}

#[tokio::test(start_paused = true)]
async fn entorhinal_join_vectors_removed_member_must_be_readmitted() {
    let samples = hub_join_samples("join-report-removed.json");
    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report_sample(&samples[0]);
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "This computer was removed from your other computers earlier. Let it in again on one of them, then try again."
    );
    assert!(out.is_empty());
}

const RENAME_OUTPUTS: [&str; 2] = [
    "Project ID changes: 1; Fonso ID changes: 1.\nFonso Robin is renamed Robin-Workshop\n",
    "Project ID changes: 0; Fonso ID changes: 0.\nFonso Robin-Workshop is renamed Robin-Workshop-Workshop\n",
];

#[tokio::test(start_paused = true)]
async fn entorhinal_join_vectors_status_displays_agent_name_changes() {
    let samples = hub_join_samples("join-status-agent-names.json");
    assert_eq!(samples.len(), RENAME_OUTPUTS.len());
    for (sample, expected) in samples.iter().zip(RENAME_OUTPUTS) {
        let hub = sample["reply"]["result"]["hub_id"].as_str().unwrap();
        let mut calls = Calls::default();
        calls.join_linked_to(hub);
        let mut report = report("applying", FIRST_DIGEST, &[]);
        report["hub_id"] = json!(hub);
        calls.join_report(Ok(report));
        calls.join_status_sample(sample);
        let (result, out, err) = calls.run(join_target("Studio"), false).await;
        result.unwrap();
        assert!(err.is_empty());
        assert_eq!(
            out,
            format!("Syncing this computer with Studio:\n{expected}done\n")
        );
    }
}

#[test]
fn entorhinal_join_vectors_history_displays_agent_name_changes_in_order() {
    let samples = hub_join_samples("join-history-agent-names.json");
    let reply = hub_join_reply(&samples[0]).ok().unwrap();
    let joins = reply["result"]["joins"].as_array().unwrap();
    assert_eq!(joins.len(), RENAME_OUTPUTS.len());
    let mut out = Vec::new();
    for join in joins {
        let wire = &join["id_changes"];
        let decoded = Vec::<IdChange>::deserialize(wire).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), *wire);
        write_id_changes(&mut out, &decoded).unwrap();
    }
    assert_eq!(String::from_utf8(out).unwrap(), RENAME_OUTPUTS.concat());
}

#[tokio::test(start_paused = true)]
async fn entorhinal_join_vectors_empty_report_finishes_without_a_review() {
    let samples = hub_join_samples("join-report-empty.json");
    assert_eq!(samples.len(), 1);
    let empty = &samples[0]["reply"]["result"];
    assert_eq!(empty["state"], "done");
    assert_eq!(empty["hub_id"], JOIN_HUB);
    assert_eq!(empty["summary"].as_array().unwrap().len(), 0);
    assert_eq!(empty["agents"].as_array().unwrap().len(), 0);
    assert_eq!(empty["projects"].as_array().unwrap().len(), 0);
    assert_eq!(empty["profile_differs"], false);

    let mut calls = Calls::default();
    calls.join_linked_to(JOIN_HUB);
    calls.join_report_sample(&samples[0]);
    // No apply is queued: a report already at done must not ask for
    // confirmation, so any apply call fails the double here. The empty id
    // changes come from the follow-up status read, whose durable done shape
    // is pinned by the join-status test below.
    calls.join_status("done", Some(JOIN_HUB), json!([]));
    let (result, out, err) = calls.run(join_target("Studio"), false).await;
    result.unwrap();
    assert!(err.is_empty());
    assert_eq!(
        out,
        "Syncing this computer with Studio:\nProject ID changes: 0; Fonso ID changes: 0.\ndone\n"
    );
}

#[tokio::test(start_paused = true)]
async fn entorhinal_join_vectors_apply_refusals_stop_with_advice() {
    let review = join_review_report();
    let digest = review["reply"]["result"]["report_digest"]
        .as_str()
        .expect("recorded report carries its digest")
        .to_owned();
    // The recorded refusal replies were captured with a zero request digest;
    // the pending writes refusal still names its unsettled count.
    assert_eq!(
        join_apply_refusal("pending_writes")["reply"]["detail"]["count"],
        1
    );
    for (code, line) in [
        (
            "no_join_pending",
            "No join is waiting for confirmation. Run `ck hub status` to see your main computer.",
        ),
        (
            "pending_writes",
            "This computer has 1 change that its previous main computer hasn't confirmed yet. Switch back to it with `ck callosum hub set Desk`, wait a moment, then run `ck hub join` again.",
        ),
        (
            "operator_declined",
            "Not joined. This computer uses the other main computer already, but its own projects and Fonsos wait until you run `ck hub join` again.",
        ),
        (
            "operator_presence_unavailable",
            "Not joined. Verifying it's you didn't complete. Try again when you can verify it's you on this computer.",
        ),
    ] {
        let entry = join_apply_refusal(code);
        let mut calls = Calls::default();
        calls.join_linked_to(JOIN_HUB);
        calls.join_report_sample(&review);
        calls.join_apply_sample(&digest, &entry);
        let (result, out, _) = calls.run(join_target("Studio"), false).await;
        assert_eq!(result.unwrap_err().to_string(), line, "{code}");
        assert!(out.starts_with("Syncing this computer with Studio:\n"), "{code}");
    }
    let changed = join_apply_refusal("join_report_changed");
    let mut calls = Calls::default();
    calls.join_linked_to(JOIN_HUB);
    calls.join_report_sample(&review);
    calls.join_apply_sample(&digest, &changed);
    calls.join_report_sample(&review);
    calls.join_apply_sample(&digest, &changed);
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "The join report changed again. Run `ck hub join` again to review it."
    );
    assert_eq!(out.matches("Syncing this computer with Studio:").count(), 2);
}

#[tokio::test(start_paused = true)]
async fn entorhinal_join_vectors_status_states_gate_resume() {
    // A settled join has nothing to resume: the command stops without
    // switching or reading a report.
    for state in ["none", "done"] {
        let entry = join_sample("join-status.json", state);
        let mut calls = Calls::default();
        calls.join_resume_sample(JOIN_HUB, &entry);
        calls.join_records(Some(JOIN_HUB));
        let (result, out, _) = calls.run(join_target("Studio"), false).await;
        result.unwrap();
        assert_eq!(
            out, "This computer already uses Studio as its main computer.\n",
            "{state}"
        );
    }
    // A pending join, including one whose review was cancelled, can start a
    // fresh review and finish without switching hubs again.
    let review = join_review_report();
    let digest = review["reply"]["result"]["report_digest"]
        .as_str()
        .expect("recorded report carries its digest")
        .to_owned();
    let applied = join_apply_success();
    let done = join_sample("join-status.json", "done");
    for file in ["join-status.json", "join-status-after-cancel.json"] {
        let pending = join_sample(file, "join_pending");
        assert_eq!(pending["reply"]["result"]["hub_id"], JOIN_HUB, "{file}");
        assert_eq!(
            pending["reply"]["result"]["id_changes"],
            json!([]),
            "{file}"
        );
        let mut calls = Calls::default();
        calls.join_resume_sample(JOIN_HUB, &pending);
        calls.join_report_sample(&review);
        calls.join_apply_sample(&digest, &applied);
        calls.join_status_sample(&done);
        let (result, out, err) = calls.run(join_target("Studio"), false).await;
        result.unwrap();
        assert!(err.is_empty(), "{file}");
        assert!(
            out.contains("Rename agent Robin to Robin-Workshop-2\n"),
            "{file}"
        );
        assert!(
            out.ends_with("Project ID changes: 1; Fonso ID changes: 1.\ndone\n"),
            "{file}"
        );
    }
}

#[tokio::test]
async fn entorhinal_join_vectors_move_status_join_pending_waits_for_confirmation() {
    // hub-join-v1 ships no move_status sample; Entorhinal documents that
    // hub.move_status reads join_pending while a join waits. The reply body
    // follows the hub-move-v1 move-status.json shape, with the hub id taken
    // from the vendored join_pending status entry. The applying report state
    // and the applying join status stay covered by the existing synthetic
    // resume test, which needs no recorded sample.
    let pending = join_sample("join-status.json", "join_pending");
    let hub_id = pending["reply"]["result"]["hub_id"]
        .as_str()
        .expect("recorded pending join carries its hub id");
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "away");
    calls.sample(
        false,
        bus(Some(JOIN_HUB), "ok"),
        json!({"result":{"installed_hub_id":hub_id,"state":"join_pending"}}),
    );
    calls.can_leave_hub(false);
    let (result, out, err) = calls.run(Action::Status, true).await;
    result.unwrap();
    assert!(err.is_empty());
    let progress: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(progress["computers"][0]["state"], "join_pending");
    assert_eq!(progress["computers"][0]["entorhinal_state"], "join_pending");
    assert_eq!(progress["computers"][0]["hub_id"], hub_id);
}

#[tokio::test]
async fn hub_status_shows_a_pending_join_as_waiting_for_confirmation() {
    for json in [false, true] {
        let mut calls = Calls::default();
        calls.roster(peer_hub(), "away");
        calls.sample(
            false,
            bus(Some(NEW), "ok"),
            registry(Some(OLD), "join_pending"),
        );
        calls.can_leave_hub(false);
        let (result, out, err) = calls.run(Action::Status, json).await;
        result.unwrap();
        assert!(err.is_empty());
        if json {
            let progress: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(progress["computers"][0]["state"], "join_pending");
            assert_eq!(progress["computers"][0]["entorhinal_state"], "join_pending");
        } else {
            assert!(out.contains("Desk (this computer) | waiting for join confirmation"));
        }
    }
}
