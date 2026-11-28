use super::*;

const FLEET: &str = "dddddddddddddddddddddddddddddddd";
const FIRST_DIGEST: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const SECOND_DIGEST: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn join_target(computer: &str) -> Action {
    Action::Join {
        computer: computer.into(),
    }
}

fn changes() -> Value {
    json!([
        {"kind":"project", "old_id":"project-old", "new_id":"project-new"},
        {"kind":"agent", "old_id":"head-old", "new_id":"head-new"},
        {"kind":"project", "old_id":"other-old", "new_id":"other-new"}
    ])
}

fn report(state: &str, digest: &str, lines: &[&str]) -> Value {
    json!({
        "state":state, "hub_id":NEW, "report_digest":digest, "summary":lines,
        "agents":[], "projects":[], "workspaces":[], "profile_differs":false
    })
}

impl Calls {
    fn inventory(&mut self, devices: Value) {
        self.expect("callosum", "callosum.devices_read", json!({}), Ok(devices));
    }

    fn join_bus(&mut self, value: Value) {
        self.expect("ckbus", "ckbus.hub_status", json!({}), Ok(value));
    }

    fn join_report(&mut self, reply: Result<Value, CallFailure>) {
        self.expect(
            "entorhinal",
            "hub.join_report",
            json!({}),
            reply.map(|body| json!({"result":body})),
        );
    }

    fn join_apply(&mut self, digest: &str, reply: Result<Value, CallFailure>) {
        self.expect(
            "entorhinal",
            "hub.join_apply",
            json!({"report_digest":digest}),
            reply.map(|body| json!({"result":body})),
        );
    }

    fn join_status(&mut self, state: &str, id: Option<&str>, changes: Value) {
        self.expect(
            "entorhinal",
            "hub.join_status",
            json!({}),
            Ok(json!({"result": {
                "state":state, "hub_id":id, "id_changes":changes
            }})),
        );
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
        "Joining the hub on Workshop:\nProject ID changes: 0; agent ID changes: 0.\ndone\n"
    );
    assert!(err.is_empty());
}

#[tokio::test]
async fn join_refuses_an_already_selected_hub_without_a_join_to_resume() {
    for state in ["none", "done"] {
        let mut calls = Calls::default();
        calls.roster(self_hub(), "established");
        calls.join_bus(bus(Some(OLD), "ok"));
        calls.join_status(state, (state == "done").then_some(OLD), json!([]));
        let (result, _, _) = calls.run(join_target("Studio"), false).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Not joined: already on the same hub."
        );
    }
}

#[tokio::test]
async fn join_does_not_refuse_the_same_hub_while_it_is_still_connecting() {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.join_bus(bus(Some(NEW), "moving"));
    let (result, _, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "This computer is still connecting to the hub. Try again shortly."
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
    for index in 0..30 {
        calls.join_report(match index % 3 {
            0 => Err(refusal("join_keys_pending", None)),
            1 => Err(refusal("no_join_pending", None)),
            _ => Ok(json!({"state":"none"})),
        });
    }
    let (result, out, err) = calls.run(join_target("Studio"), true).await;
    assert!(matches!(
        result,
        Err(CkError::RenderedExit { exit_code: 2 })
    ));
    assert_eq!(err, concat!(
        "A computer that's already in the fleet must be awake and connected. Run `ck hub join` again then.\n",
        "This computer stays on the fleet's hub.\n",
    ));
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
    assert!(out.ends_with("Project ID changes: 2; agent ID changes: 1.\ndone\n"));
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
            "Joining the hub on Studio:\n  Keep spacing  \nSecond line\n",
            "Joining the hub on Studio:\nNew report\n",
            "Project ID changes: 2; agent ID changes: 1.\ndone\n",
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
    assert_eq!(out.matches("Joining the hub on Studio:").count(), 2);
}

#[tokio::test(start_paused = true)]
async fn join_decline_keeps_the_hub_and_can_resume_without_switching() {
    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report(Ok(report("review", FIRST_DIGEST, &["Add the workspace."])));
    calls.join_apply(FIRST_DIGEST, Err(refusal("operator_declined", None)));
    let (result, out, err) = calls.run(join_target("Studio"), false).await;
    assert!(matches!(result, Err(CkError::Message(_))));
    assert_eq!(result.unwrap_err().to_string(), "Not joined. This computer is on the fleet's hub, but its shared records wait until you run `ck hub join` again.");
    assert_eq!(out, "Joining the hub on Studio:\nAdd the workspace.\n");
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
    assert_eq!(out, "Joining the hub on Studio:\nAdd the workspace.\nProject ID changes: 2; agent ID changes: 1.\ndone\n");
}

#[tokio::test(start_paused = true)]
async fn join_stops_when_the_report_refuses_an_unavailable_hub() {
    let mut calls = Calls::default();
    calls.join_linked();
    calls.join_report(Err(refusal("hub_unavailable", None)));
    let (result, out, _) = calls.run(join_target("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "The fleet's hub did not answer. Try again when it reconnects."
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
        assert_eq!(result.unwrap_err().to_string(), format!("This computer has 2 changes its previous hub hasn't confirmed yet. Switch back to it with `ck callosum hub set {previous}`, wait a moment, then run `ck hub join` again."));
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
    assert_eq!(result.unwrap_err().to_string(), "This computer has 3 changes its previous hub hasn't confirmed yet. Switch back to the computer that was its hub before with `ck callosum hub set`, wait a moment, then run `ck hub join` again.");
    assert_eq!(out, "Joining the hub on Studio:\n");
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
        "No join is waiting for confirmation. Run `ck hub status` to check the hub."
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
    assert_eq!(result.unwrap_err().to_string(), "The join confirmation prompt couldn't be shown. Try again when you can confirm the join on this computer.");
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
