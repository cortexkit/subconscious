//! A module that answers its health check before anybody can use it.

use super::{
    still_down_tests::{begun_with, State, Update, BUDGET, DEGRADED, FAILED, HEALTHY, SETTLE},
    *,
};
use crate::setup::execute_upgrade;
use serde_json::json;

const NAME: &str = "Agent Foundational Toolkit";
const VAULT_LOCKED: Option<&str> = Some("Waiting for the vault to open.");

fn ready() -> Value {
    json!({"ready": true})
}

/// The module hasn't said that it is ready.
fn starting() -> Value {
    json!({"ready": false, "not_ready": {"reason": "declared_not_ready"}})
}

/// The module is ready and no running module has what it requires.
fn needs(capability: &str) -> Value {
    json!({"ready": false, "not_ready": {
        "reason": "required_capability_unprovided", "capability": capability,
    }})
}

/// An update of a module that was so when it began.
fn update(before: State, entry: Value, summary: Option<&'static str>) -> Update {
    begun_with(&[(0, Some(before))], |service| {
        service.lists(&[(0, entry)], summary);
    })
}

/// How the wait ends for a new program in the state `after`, whether it still
/// counts at the last check, and how long the wait took.
fn restarted(
    update: &mut Update,
    after: State,
    entries: &[(u64, Value)],
    summary: Option<&'static str>,
) -> (Result<String, String>, bool, Duration) {
    update.service.lists(entries, summary);
    let (waited, took) = update.restarted(&[(0, Some(after))]);
    let counts = update.backend.final_fitness(update.target).unwrap() == health::Fitness::Fit;
    (waited, counts, took)
}

fn printed(update: &Update) -> &[String] {
    &update.backend.lines.printed
}

#[test]
fn a_new_program_that_says_ok_and_never_becomes_ready_has_failed() {
    // Also where the old one had another trouble, or none that anybody knows of.
    for (before, entry, summary) in [
        (HEALTHY, ready(), None),
        (HEALTHY, needs("project-identity/v1"), None),
        (DEGRADED, starting(), VAULT_LOCKED),
        (DEGRADED, ready(), Some("A sign-in is missing.")),
    ] {
        let mut update = update(before, entry.clone(), summary);
        let (waited, counts, took) = restarted(&mut update, HEALTHY, &[(0, starting())], None);
        let error = waited.expect_err(&entry.to_string());
        assert!(error.contains("did not become ready"), "{error}");
        assert!(took >= BUDGET, "{took:?}");
        assert!(!counts);
    }
}

/// The new program can't open its store and exits.
#[test]
fn a_new_program_that_fails_after_its_first_ok_has_failed() {
    let mut update = update(HEALTHY, ready(), None);
    update.service.lists(&[(0, starting())], None);
    let (waited, _) = update.restarted(&[(0, Some(HEALTHY)), (400, Some(FAILED))]);
    let error = waited.unwrap_err();
    assert!(error.contains("did not become healthy"), "{error}");
}

#[test]
fn a_module_may_become_ready_late() {
    let mut update = update(HEALTHY, ready(), None);
    let late = BUDGET * 2 / 3;
    let entries = [(0, starting()), (late.as_millis() as u64, ready())];
    let (waited, counts, took) = restarted(&mut update, HEALTHY, &entries, None);
    assert!(waited.unwrap().contains("is live and healthy"));
    assert!(took >= late, "{took:?}");
    assert!(counts);
}

#[test]
fn an_entry_that_does_not_say_whether_the_module_is_ready_counts_as_ready() {
    let mut update = update(HEALTHY, json!({}), None);
    let (waited, counts, took) = restarted(&mut update, HEALTHY, &[(0, json!({}))], None);
    assert!(waited.unwrap().contains("is live and healthy"));
    assert!(took < SETTLE, "{took:?}");
    assert!(counts);
}

/// The computer was started again and nobody has entered the password yet.
#[test]
fn a_module_that_waits_for_the_locked_vault_is_updated() {
    let mut update = update(HEALTHY, ready(), None);
    let (waited, counts, _) = restarted(&mut update, DEGRADED, &[(0, starting())], VAULT_LOCKED);
    assert!(waited.unwrap().contains("reports something"));
    assert!(counts);
    assert_eq!(
        printed(&update),
        [format!(
            "{NAME} is updated and runs. It says: Waiting for the vault to open."
        )]
    );
}

#[test]
fn a_module_that_was_not_ready_for_the_same_reason_may_stay_so() {
    for (state, entry, summary) in [
        (HEALTHY, starting(), None),
        (HEALTHY, needs("project-identity/v1"), None),
        (DEGRADED, starting(), VAULT_LOCKED),
    ] {
        let mut update = update(state, entry.clone(), summary);
        let (waited, counts, took) = restarted(&mut update, state, &[(0, entry.clone())], summary);
        let detail = waited.unwrap();
        assert!(detail.contains("as before the update"), "{detail}");
        assert!(took >= SETTLE && took < BUDGET, "{took:?}");
        assert!(counts, "{entry}");
        assert!(printed(&update).is_empty());
        assert!(update.backend.cannot_be_used_yet().is_empty());
    }
}

/// Without a sentence nobody knows what the module waits for.
#[test]
fn a_module_that_was_degraded_and_ready_must_be_ready_again() {
    let mut update = update(DEGRADED, ready(), None);
    let (waited, counts, _) = restarted(&mut update, DEGRADED, &[(0, starting())], None);
    waited.unwrap_err();
    assert!(!counts);
}

#[test]
fn a_module_that_did_not_run_before_gets_all_the_time_to_become_ready() {
    let mut update = update(FAILED, starting(), None);
    let (waited, _, took) = restarted(&mut update, HEALTHY, &[(0, starting())], None);
    assert!(waited
        .unwrap()
        .contains("isn't working properly, as before the update"));
    assert!(took >= BUDGET && update.is_down(), "{took:?}");
}

#[test]
fn a_module_that_misses_another_one_is_updated_and_named_at_the_end() {
    for (capability, trouble) in [
        (
            "project-identity/v1",
            "because Fonsos and Projects isn't running.",
        ),
        ("unknown/v1", "because a part that it needs is missing."),
    ] {
        let mut update = update(HEALTHY, ready(), None);
        let (waited, counts, took) =
            restarted(&mut update, HEALTHY, &[(0, needs(capability))], None);
        waited.unwrap();
        assert!(counts);
        assert!(took >= SETTLE, "the other one gets time to come: {took:?}");
        assert_eq!(
            printed(&update),
            [format!(
                "{NAME} is updated and runs. It can't be used yet, {trouble}"
            )]
        );
        assert_eq!(
            update.backend.cannot_be_used_yet(),
            [format!("{NAME} can't be used yet, {trouble}")]
        );
        update.service.lists(&[(0, ready())], None);
        assert!(update.backend.cannot_be_used_yet().is_empty());
    }
}

/// `catalog-aft` is what the service says of the first part once the second one
/// has started again.
fn alone_until(
    end: Value,
) -> (
    switched_off_tests::Fixture,
    crate::setup::UpgradeExecutionReport,
) {
    let mut fixture = switched_off_tests::Fixture::new("running");
    fixture.backend.health_before.settle = SETTLE;
    fixture.backend.health_before.report_stays = SETTLE;
    // As it is before the update.
    fixture.backend.note_health_before();
    let write = |name: &str, entry: Value| {
        fs::write(fixture.root.join(name), entry.to_string()).unwrap();
    };
    write("catalog-aft-until-restart", needs("notes/v1"));
    write("catalog-aft", end);
    write(
        "catalog-magic-context",
        json!({"capabilities": {"provides": ["notes/v1"]}}),
    );
    let report = execute_upgrade(&fixture.plan(), &mut fixture.backend).unwrap();
    (fixture, report)
}

#[test]
fn the_other_part_may_come_later_in_the_same_update() {
    let (fixture, report) = alone_until(ready());
    assert_eq!(report.cannot_be_used_yet(), <[String; 0]>::default());
    assert_eq!(report.advice(), <[String; 0]>::default());
    // Nothing went back.
    assert_ne!(fixture.bytes(fixture.aft), switched_off_tests::OLD);
    assert_eq!(fixture.bytes(fixture.mc), fixture.bytes(fixture.aft));

    let (_, report) = alone_until(needs("notes/v1"));
    assert_eq!(
        report.advice(),
        [format!(
            "{NAME} can't be used yet, because Context and Memory Manager isn't running. Run ck doctor to see why and what you can do."
        )]
    );
}

#[test]
fn the_last_check_wants_a_ready_module() {
    let mut fixture = switched_off_tests::Fixture::new("running");
    let target = fixture.aft;
    let backend = &mut fixture.backend;
    backend.health_before.settle = SETTLE;
    backend.create_rollback_copy(target).unwrap();
    backend.replace_destination(target).unwrap();
    backend.initiate_module_restart(target).unwrap();
    backend
        .poll_module_restart_completion(target, BUDGET, &mut |_| {})
        .unwrap();
    fs::write(fixture.root.join("catalog-aft"), starting().to_string()).unwrap();
    let error = fixture.backend.post_verify(target).unwrap_err();
    assert!(error.contains("did not become ready"), "{error}");
    fs::write(fixture.root.join("catalog-aft"), ready().to_string()).unwrap();
    fixture.backend.post_verify(target).unwrap();
}
