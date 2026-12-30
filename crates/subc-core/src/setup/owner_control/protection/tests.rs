use super::*;
use crate::setup::owner_control::tests::{exchange, script};
use cortexkit_test_support::ScratchDir;
use serde_json::json;

const DIGEST: &str = "sha256:0a139b1c92dc2f20e91d7bc0dcc2db023c72729474779ca63472774518e6e3a1";

type Script = Vec<(Value, FrameType, Value)>;

/// Runs `run` against a service that expects exactly these requests.
fn against<T>(exchanges: Script, run: impl FnOnce(&Path) -> T) -> T {
    let root = ScratchDir::new("oc-prot");
    let connection = root.join("connection.json");
    let worker = script(&connection, &root.join("s.sock"), |mut stream| {
        Box::pin(async move {
            for (request, ty, reply) in exchanges {
                exchange(&mut stream, request, ty, reply).await;
            }
            assert!(
                read_frame(&mut stream).await.unwrap().is_none(),
                "another request came"
            );
        })
    });
    let result = run(&connection);
    worker.join().unwrap();
    result
}

fn status(approval: Value) -> (Value, FrameType, Value) {
    (
        json!({"op": "config.status"}),
        FrameType::Response,
        json!({"op": "config.status", "status": {"approval": approval, "pending_proposals": 2}}),
    )
}

fn never_on() -> (Value, FrameType, Value) {
    status(json!({"on": false, "since_ms": null, "channel": null}))
}

fn stamp(mut view: Value) -> (Value, FrameType, Value) {
    view["digest"] = json!(DIGEST);
    (
        json!({"op": "config.stamp"}),
        FrameType::Response,
        json!({"op": "config.stamp", "view": view}),
    )
}

fn discard() -> (Value, FrameType, Value) {
    (
        json!({"op": "config.plan_discard", "digest": DIGEST}),
        FrameType::Response,
        json!({"op": "config.plan_discard"}),
    )
}

fn plan(fields: Value) -> (Value, FrameType, Value) {
    (
        json!({"op": "config.plan"}),
        FrameType::Response,
        json!({"op": "config.plan", "view": {"digest": DIGEST, "plan": {"changeset": {
            "fields": [], "affected_projects": [], "policy_changes": [],
            "launch_manifests": fields, "apply_plan": {}}}}}),
    )
}

/// A plan that leaves out the changed settings of a module that is off.
fn plan_without(module: &str, entries: Value) -> (Value, FrameType, Value) {
    let mut exchange = plan(entries);
    exchange.2["view"]["waiting_modules"] = json!([{"module_id": module, "name": "Example",
        "state": "off", "files": ["/home/example/.config/cortexkit/example.jsonc"],
        "message": "Example is off, so its changed settings wait until it runs again."}]);
    exchange
}

fn apply(ty: FrameType, reply: Value) -> (Value, FrameType, Value) {
    (json!({"op": "config.apply", "digest": DIGEST}), ty, reply)
}

fn refused(code: &str) -> (Value, FrameType, Value) {
    apply(FrameType::Error, json!({"code": code, "message": "no"}))
}

fn applied() -> (Value, FrameType, Value) {
    apply(
        FrameType::Response,
        json!({"op": "config.apply", "generation": 1}),
    )
}

fn turn_on_at(connection: &Path, nobody_to_ask: Option<String>) -> TurnOn {
    with_client(Some(connection), |client| {
        Box::pin(client.turn_on(nobody_to_ask, None))
    })
    .unwrap()
}

#[test]
fn a_standard_installation_is_protected_without_a_question() {
    let outcome = against(
        vec![never_on(), stamp(json!({"standard": true})), applied()],
        |connection| turn_on_at(connection, None),
    );
    assert_eq!(outcome, TurnOn::TurnedOn);
    assert_eq!(outcome.state(), Some((true, None)));
}

#[test]
fn a_plan_that_got_stale_is_made_again() {
    let outcome = against(
        vec![
            never_on(),
            stamp(json!({"standard": true})),
            refused("plan_stale"),
            stamp(json!({"standard": true})),
            applied(),
        ],
        |connection| turn_on_at(connection, None),
    );
    assert_eq!(outcome, TurnOn::TurnedOn);
}

/// Modules are still taking in the safety level that Setup chose just before.
#[test]
fn settings_that_change_while_the_plan_is_made_are_looked_at_again() {
    let outcome = against(
        vec![
            never_on(),
            (
                json!({"op": "config.stamp"}),
                FrameType::Error,
                json!({"code": "plan_stale", "message": "plan again"}),
            ),
            stamp(json!({"standard": true})),
            applied(),
        ],
        |connection| turn_on_at(connection, None),
    );
    assert_eq!(outcome, TurnOn::TurnedOn);
}

#[test]
fn an_installation_that_is_not_standard_says_why() {
    let row = |message| json!({"module_id": "aft", "code": "entry_differs", "message": message});
    let outcome = against(
        vec![
            never_on(),
            stamp(json!({"standard": false, "not_standard": [
                row("First."), row("Second."), row("Third."), row("Fourth."), row("First.")]})),
            discard(),
        ],
        |connection| turn_on_at(connection, None),
    );
    assert_eq!(
        outcome.line().unwrap(),
        "Settings protection is off. Turn it on in Alfonso: Settings, Settings protection. First. Second. There are 2 more."
    );
    assert_eq!(
        outcome.state(),
        Some((false, Some("First. Second. There are 2 more.".into())))
    );
}

#[test]
fn a_process_that_is_not_checked_yet_is_worth_asking_again() {
    let not_yet = json!({"standard": false, "not_standard": [
        {"module_id": "aft", "code": "process_not_checked", "message": "Not yet."}]});
    let outcome = against(
        vec![
            never_on(),
            stamp(not_yet),
            discard(),
            stamp(json!({"standard": true})),
            applied(),
        ],
        |connection| turn_on_at(connection, None),
    );
    assert_eq!(outcome, TurnOn::TurnedOn);
}

/// `ck doctor` only looks, so it must not keep the service busy with the same plan.
#[test]
fn a_look_makes_one_plan() {
    let not_yet = json!({"standard": false, "not_standard": [
        {"module_id": "aft", "code": "process_not_checked", "message": "Not yet."}]});
    let standing = against(vec![never_on(), stamp(not_yet), discard()], |connection| {
        with_client(Some(connection), |client| Box::pin(client.standing(None))).unwrap()
    });
    assert_eq!(standing, Standing::NotStandard(vec!["Not yet.".into()]));
    let busy = (
        json!({"op": "config.stamp"}),
        FrameType::Error,
        json!({"code": "config_busy", "message": "Busy."}),
    );
    let standing = against(vec![never_on(), busy], |connection| {
        with_client(Some(connection), |client| Box::pin(client.standing(None))).unwrap()
    });
    assert_eq!(standing, Standing::Unknown);
}

/// Right after an update the modules are still starting. What only says that
/// passes by itself, also when the service can't make a plan at all yet.
#[test]
fn an_update_waits_for_modules_that_are_still_starting() {
    let starting = |code: &str| {
        json!({"standard": false, "not_standard": [
            {"module_id": "aft", "code": code, "message": "Not yet."},
            {"module_id": "ckbus", "code": "process_not_checked", "message": "Not yet."}]})
    };
    let outcome = against(
        vec![
            never_on(),
            (
                json!({"op": "config.stamp"}),
                FrameType::Error,
                json!({"code": "module_review_unavailable", "message": "aft: no active target"}),
            ),
            stamp(starting("settings_not_declared")),
            discard(),
            stamp(starting("projects_unknown")),
            discard(),
            stamp(json!({"standard": true})),
            applied(),
        ],
        |connection| turn_on_at(connection, None),
    );
    assert_eq!(outcome, TurnOn::TurnedOn);
}

/// `ck doctor` looks at a computer in peace, where a module that never ran is a
/// lasting state. It doesn't wait for it.
#[test]
fn doctor_doesnt_wait_for_a_module_that_never_ran() {
    let found = against(
        vec![
            never_on(),
            stamp(json!({"standard": false, "not_standard": [
                {"module_id": "aft", "code": "settings_not_declared", "message": "Never ran."}]})),
            discard(),
        ],
        |connection| {
            with_client(Some(connection), |client| Box::pin(client.standing(None))).unwrap()
        },
    );
    assert_eq!(found, Standing::NotStandard(vec!["Never ran.".into()]));
}

/// The line on the screen names two reasons at most. The log has all of them,
/// and says something for every outcome.
#[test]
fn the_log_has_every_outcome_with_all_reasons() {
    let reasons = ["First.", "Second.", "Third."].map(String::from).to_vec();
    let line = TurnOn::NotStandard(reasons).for_log();
    assert!(line.ends_with("First. Second. Third."), "{line}");
    for (outcome, says) in [
        (TurnOn::TurnedOn, "turned on"),
        (TurnOn::AlreadyOn, "on already"),
        (TurnOn::TurnedOff, "somebody turned it off"),
        (
            TurnOn::NobodyToAsk("Set a password.".into()),
            "Set a password.",
        ),
        (TurnOn::Failed("plan_expired".into()), "plan_expired"),
        (TurnOn::Unknown, "didn't answer"),
        (TurnOn::NotStandard(vec![]), "no reason"),
    ] {
        let line = outcome.for_log();
        assert!(
            line.starts_with("settings protection: ") && line.contains(says),
            "{line}"
        );
    }
}

/// `since_ms` is null when the service doesn't know when protection was turned
/// off. The service's history of approved settings can still tell that it was.
#[test]
fn the_service_can_know_that_somebody_turned_it_off() {
    let outcome = against(
        vec![
            never_on(),
            stamp(json!({"standard": false, "not_standard": [
                {"code": "turned_off_before", "message": "Off."}]})),
            discard(),
        ],
        |connection| turn_on_at(connection, None),
    );
    assert_eq!(outcome, TurnOn::TurnedOff);
}

#[test]
fn what_somebody_turned_off_stays_off() {
    let outcome = against(
        vec![status(
            json!({"on": false, "since_ms": 7, "channel": "os_prompt"}),
        )],
        |connection| turn_on_at(connection, None),
    );
    assert_eq!(outcome, TurnOn::TurnedOff);
    assert_eq!(outcome.line(), None, "the person knows");
}

#[test]
fn without_anybody_to_ask_it_stays_off_and_says_what_helps() {
    let outcome = against(vec![never_on()], |connection| {
        turn_on_at(connection, Some("Set it up with `ck x`.".into()))
    });
    assert_eq!(
        outcome.line().unwrap(),
        "Settings protection is off for now. Set it up with `ck x`."
    );
    let (on, reason) = outcome.state().unwrap();
    assert!(!on && !reason.unwrap().contains('`'), "an app shows this");
}

#[test]
fn an_older_service_is_left_alone() {
    // It doesn't say whether the installation is a standard one.
    let outcome = against(vec![never_on(), stamp(json!({}))], |connection| {
        turn_on_at(connection, None)
    });
    assert_eq!(outcome, TurnOn::Unknown);
    assert_eq!((outcome.line(), outcome.state()), (None, None));
    // It doesn't say either whether protection was ever on.
    let outcome = against(vec![status(Value::Null)], |connection| {
        turn_on_at(connection, None)
    });
    assert_eq!(outcome, TurnOn::Unknown);
}

fn approve(exchanges: Script) -> Approval {
    against(exchanges, |connection| {
        ModuleControl::new(Some(connection), "ck setup")
            .unwrap()
            .approve_files(None, &["broca"])
    })
}

#[test]
fn files_that_hold_nothing_new_need_no_question() {
    assert_eq!(approve(vec![plan(json!({}))]), Approval::Nothing);
}

#[test]
fn new_versions_that_looked_at_the_approved_settings_need_no_question() {
    let looked = json!({"module_id": "aft", "path": "reviewed_program", "old": "a", "new": "b"});
    let with = |rows: Value| {
        let mut exchange = plan(json!({}));
        exchange.2["view"]["plan"]["changeset"]["policy_changes"] = rows;
        exchange
    };
    // The script ends here: Setup doesn't ask the service to apply this plan.
    assert_eq!(approve(vec![with(json!([looked]))]), Approval::Nothing);
    // Beside them, a change that a person decides about still counts.
    let file = json!({"path": "subc.jsonc", "old": "a", "new": "b"});
    assert_eq!(
        approve(vec![with(json!([looked, file])), applied()]),
        Approval::Approved {
            restart_required: false
        }
    );
}

#[test]
fn a_module_that_is_off_and_has_nothing_to_do_with_the_step_holds_nothing_up() {
    let entries = json!({"aft": {}});
    assert_eq!(
        approve(vec![plan_without("occipital", entries), applied()]),
        Approval::Approved {
            restart_required: false
        }
    );
    // The service keeps no such plan, whatever rows it has.
    let mut nothing = plan_without("occipital", json!({}));
    nothing.2["view"]["nothing_to_approve"] = json!(true);
    nothing.2["view"]["plan"]["changeset"]["policy_changes"] = json!([{"kind": "layer_file"}]);
    assert_eq!(approve(vec![nothing]), Approval::Nothing);
    let waits = against(vec![plan_without("occipital", json!({}))], |connection| {
        ModuleControl::new(Some(connection), "ck upgrade")
            .unwrap()
            .files_wait()
    });
    assert!(!waits, "an update can bring its own lines into force");
}

#[test]
fn a_step_whose_own_module_is_off_is_no_success() {
    for entries in [json!({}), json!({"aft": {}})] {
        assert_eq!(
            approve(vec![plan_without("broca", entries), discard()]),
            Approval::Refused("Example is off, so its changed settings wait until it runs again. Run the same command again then.".into())
        );
    }
}

#[test]
fn a_file_that_changes_meanwhile_is_planned_again() {
    let added = json!({"aft": {}});
    assert_eq!(
        approve(vec![
            plan(added.clone()),
            refused("config_changed_since_review"),
            plan(added),
            applied()
        ]),
        Approval::Approved {
            restart_required: false
        }
    );
}

#[test]
fn a_change_from_a_program_waits_for_the_card() {
    let added = json!({"aft": {}});
    for answer in [
        refused("waiting_for_approval"),
        apply(
            FrameType::Response,
            json!({"op": "config.apply", "waiting": true, "applied": false}),
        ),
    ] {
        assert_eq!(approve(vec![plan(added.clone()), answer]), Approval::Waits);
    }
}

#[test]
fn a_no_is_told_in_words() {
    let added = json!({"aft": {}});
    for (code, words) in [
        ("approval_declined", "It wasn't confirmed that it's you."),
        (
            "approval_surface_unavailable",
            "Look at them with ck config plan",
        ),
    ] {
        let Approval::Refused(reason) = approve(vec![plan(added.clone()), refused(code)]) else {
            panic!("{code}")
        };
        assert!(reason.contains(words), "{reason}");
        assert!(!reason.contains(code), "{reason}");
    }
}

#[test]
fn an_unanswered_settings_question_keeps_the_services_sentence() {
    let answer = apply(
        FrameType::Error,
        json!({
            "code": "approval_declined",
            "message": "Nobody answered before the question ended.",
            "detail": {"reason": "timeout"},
        }),
    );
    assert_eq!(
        approve(vec![plan(json!({"aft": {}})), answer]),
        Approval::Refused("Nobody answered before the question ended.".into())
    );
}

#[test]
fn a_refused_rescan_becomes_an_approval() {
    let list = || {
        (
            json!({"op": "supervisor.list"}),
            FrameType::Response,
            json!({"op": "supervisor.list", "modules": []}),
        )
    };
    let reply = against(
        vec![
            (
                json!({"op": "supervisor.authorize_module_control"}),
                FrameType::Response,
                serde_json::to_value(SupervisorAuthorizeModuleControlReply::not_required())
                    .unwrap(),
            ),
            list(),
            (
                json!({"op": "supervisor.rescan"}),
                FrameType::Error,
                json!({"code": "config_gated", "message": "plan and apply"}),
            ),
            status(json!({"on": true, "since_ms": 7, "channel": "standard_installation"})),
            plan(json!({"aft": {}})),
            applied(),
        ],
        |connection| {
            ModuleControl::new(Some(connection), "ck setup")
                .unwrap()
                .rescan()
                .map_err(|error| error.text)
        },
    );
    assert_eq!(reply.unwrap()["added"], json!([]));
}

/// The service makes no plan then, so its refusal is the only place that says why.
#[test]
fn a_module_of_ones_own_that_keeps_protection_off_is_named() {
    let why = "word-guard can't start with Settings protection on: why.";
    let refusal = || {
        (
            json!({"op": "config.stamp"}),
            FrameType::Error,
            json!({"code": subc_control::REGISTRATION_CHANNEL_UNSUPPORTED, "message": why}),
        )
    };
    let outcome = against(vec![never_on(), refusal()], |connection| {
        turn_on_at(connection, None)
    });
    assert_eq!(outcome, TurnOn::NotStandard(vec![why.into()]));
    let standing = against(vec![never_on(), refusal()], |connection| {
        with_client(Some(connection), |client| Box::pin(client.standing(None))).unwrap()
    });
    assert_eq!(standing, Standing::NotStandard(vec![why.into()]));
}

#[test]
fn doctor_looks_and_leaves_no_plan_behind() {
    let standing = |exchanges| {
        against(exchanges, |connection| {
            with_client(Some(connection), |client| Box::pin(client.standing(None))).unwrap()
        })
    };
    assert_eq!(
        standing(vec![
            never_on(),
            stamp(json!({"standard": true})),
            discard()
        ]),
        Standing::Ready
    );
    assert_eq!(
        standing(vec![status(json!({"on": true, "since_ms": 7}))]),
        Standing::On { waiting: 2 }
    );
    // The service doesn't say then whether protection is on.
    for state in ["store_missing", "store_unverified"] {
        let mut exchange = status(json!(null));
        exchange.2["status"]["state"] = json!(state);
        assert_eq!(standing(vec![exchange]), Standing::Unreadable);
    }
}
