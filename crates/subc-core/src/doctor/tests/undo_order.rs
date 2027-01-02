//! A part's own repair comes before the undo of an update, and a part that explains
//! its trouble itself is no reason for that undo.

use super::{programs::*, *};
use crate::doctor::{run::check_progress_on, window_checks::explained_by_part};

const TITLE: &str = "Updated AI Model Routing, Backup and Restore and 4 more at 05:53";

/// An update that finished with every part well, after which `parts` fail.
fn update_then_failing(rig: &mut Rig, parts: &[&str]) -> String {
    let row = rig.host.add_window(0, 1, WindowPhase::Idle);
    let id = row.0.as_ref().unwrap().id.clone();
    let health: serde_json::Map<_, _> = parts
        .iter()
        .map(|part| {
            let sample = json!({
                "status": "unhealthy", "sampled_ms": now_ms(), "first_unhealthy_ms": now_ms(),
                "failing": true,
            });
            ((*part).to_owned(), sample)
        })
        .collect();
    let update = json!({
        "title": TITLE, "finished_ms": now_ms() - 1_440_000, "down_before": [], "health": health,
    });
    let host = rig.host_mut();
    host.windows.get_mut().unwrap().push(row);
    host.updates
        .get_mut()
        .unwrap()
        .insert(id.clone(), serde_json::from_value(update).unwrap());
    host.outcome = RevertOutcome::Reverted;
    id
}

fn damaged_database(more: Value) -> Value {
    let mut scenario = json!({"finding": "store.corrupt", "severity": "error"});
    scenario
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    scenario
}

/// A tester's computer: the update went through, and later a database was destroyed. Its
/// undo helped nobody and left a program that couldn't repair the database any more.
#[test]
fn a_damaged_database_is_repaired_by_its_part_and_never_leads_to_an_undo() {
    for (answer, fix) in [
        (true, "fixed"),
        (true, "failed"),
        (true, "refused"),
        (false, ""),
    ] {
        let mut rig = Rig::new();
        rig.program(
            "engram",
            damaged_database(json!({"fix": fix, "clean_after_fix": fix == "fixed"})),
        );
        rig.write_config();
        update_then_failing(&mut rig, &["engram"]);

        let looked = rig.run(false, &NoTerminal).run.document;
        assert!(looked.offer.is_none(), "ck doctor alone offers it neither");

        let asked = Mutex::new(Vec::new());
        let run = rig.run(
            true,
            &Prompt(|part: &str| {
                assert!(rig.host.reverts.lock().unwrap().is_empty());
                asked.lock().unwrap().push(part.to_owned());
                answer
            }),
        );
        assert_eq!(*asked.lock().unwrap(), ["engram"], "{fix}");
        let row = first_fix(&run);
        assert_eq!(row.skip_reason, None);
        assert_eq!(
            row.result.as_ref().map(|result| result.outcome),
            match (answer, fix) {
                (false, _) => None,
                (_, "fixed") => Some(ModuleFixOutcome::Fixed),
                (_, "failed") => Some(ModuleFixOutcome::Failed),
                _ => Some(ModuleFixOutcome::Refused),
            }
        );
        assert_eq!(*rig.host.reverts.lock().unwrap(), Vec::<String>::new());
        let document = &run.run.document;
        assert!(document.offer.is_none(), "{fix}");
        assert_eq!(
            document.fix.as_ref().unwrap().skipped,
            Some(FixSkip::NothingToFix)
        );
        // The update isn't called a problem beside the finding that says what to do.
        let note = finding(&run.run, "window.unhealthy_update");
        assert_eq!(note.severity, Severity::Info);
    }
}

#[test]
fn an_undo_is_offered_after_the_repairs_if_another_part_still_fails() {
    let mut rig = Rig::new();
    rig.program("engram", damaged_database(json!({"clean_after_fix": true})));
    rig.write_config();
    // Nothing explains why Service Connections fails.
    let update = update_then_failing(&mut rig, &["engram", "plexus"]);

    let offer = rig.run(false, &NoTerminal).run.document.offer;
    assert_eq!(offer.expect("for plexus").window_id, update);

    let run = rig.run(
        true,
        &Prompt(|_: &str| {
            assert!(
                rig.host.reverts.lock().unwrap().is_empty(),
                "the repair comes first"
            );
            true
        }),
    );
    assert_eq!(result(first_fix(&run)), ModuleFixOutcome::Fixed);
    assert_eq!(*rig.host.reverts.lock().unwrap(), [update]);
    let fix = run.run.document.fix.as_ref().unwrap();
    assert!(fix.result.is_some());
    assert!(
        fix.findings_before
            .iter()
            .any(|finding| finding.id == "store.corrupt"),
        "what was found at the start"
    );
}

/// The health counts as it is after the repair, not as it was before.
#[test]
fn a_part_that_is_well_after_the_repair_of_another_needs_no_undo() {
    let mut rig = Rig::new();
    rig.program("engram", damaged_database(json!({"clean_after_fix": true})));
    rig.write_config();
    update_then_failing(&mut rig, &["engram", "plexus"]);
    let run = rig.run(
        true,
        &Prompt(|_: &str| {
            for update in rig.host.updates.lock().unwrap().values_mut() {
                let sample = update.health.get_mut("plexus").unwrap();
                sample.failing = false;
                sample.status = crate::window::update::Health::Healthy;
            }
            true
        }),
    );
    assert_eq!(result(first_fix(&run)), ModuleFixOutcome::Fixed);
    assert_eq!(*rig.host.reverts.lock().unwrap(), Vec::<String>::new());
    assert!(run.run.document.offer.is_none());
}

/// A repair of a warning can end the failure, too. Right after it the part may still be
/// starting, and then its last known health is the one from before.
#[test]
fn a_part_that_was_just_repaired_is_no_reason_for_an_undo() {
    for answer in [true, false] {
        let mut rig = Rig::new();
        rig.program("engram", json!({"clean_after_fix": true}));
        rig.write_config();
        update_then_failing(&mut rig, &["engram"]);
        rig.run(true, &Prompt(|_: &str| answer));
        assert_eq!(rig.host.reverts.lock().unwrap().is_empty(), answer);
    }
}

#[test]
fn only_what_lies_outside_its_program_keeps_a_part_from_being_a_reason() {
    use cortexkit_causes::{Cause, Causes, Group};
    let row = |part: &str, layer, severity, group: Option<&str>| {
        let mut row =
            Finding::new("store.trouble", layer, severity, "Trouble", json!({})).for_module(part);
        row.causes = group.map(|group| {
            Causes::new(vec![
                Cause::new("module_unhealthy", Group::DEFECT).with_module("ck"),
                Cause::new("trouble", group),
            ])
            .unwrap()
        });
        row
    };
    for (group, explained) in [
        (Some(Group::DISK), true),
        (Some(Group::VAULT_LOCKED), true),
        (Some(Group::SIGN_IN), true),
        (Some(Group::UPDATE), false),
        (Some(Group::SETTINGS), false),
        (Some(Group::DEFECT), false),
        (None, false),
    ] {
        for layer in [Layer::Module, Layer::ModuleProgram] {
            let found = |severity| explained_by_part(&[row("engram", layer, severity, group)]);
            assert_eq!(
                found(Severity::Error).contains("engram"),
                explained,
                "{group:?}"
            );
            assert!(found(Severity::Warning).is_empty(), "{group:?}");
        }
    }
    let vault = Finding::new(
        "vault.locked",
        Layer::Service,
        Severity::Error,
        "Locked",
        json!({}),
    );
    let waits = row("broca", Layer::Module, Severity::Error, None);
    let works_alone = row("insula", Layer::Module, Severity::Error, None);
    assert_eq!(
        explained_by_part(&[vault, waits, works_alone]),
        ["broca".to_owned()].into()
    );
}

/// The stream tells about the update before the parts' own checks have ended. It
/// waits for those that decide about the undo.
#[test]
fn the_stream_offers_an_undo_only_after_the_failing_parts_were_asked() {
    for (severity, offered) in [("error", false), ("warning", true)] {
        let mut rig = Rig::new();
        rig.program(
            "engram",
            damaged_database(json!({"severity": severity, "check_sleep_ms": 400})),
        );
        rig.write_config();
        update_then_failing(&mut rig, &["engram"]);
        let host: Arc<dyn DoctorHost> = rig.host.clone();
        let mut offers = Vec::new();
        let mut finished = Vec::new();
        check_progress_on(
            host,
            None,
            None,
            Arc::new(FakeLogs::default()),
            &rig.limits,
            &rig.config,
            |event| {
                match event {
                    CheckProgress::Stack(report, _) => {
                        assert!(finished.is_empty(), "the stack comes first");
                        offers.push(report.offer.is_some());
                    }
                    CheckProgress::ModuleFinished(row, _) => finished.push(row.id),
                    _ => {}
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(offers, [offered], "{severity}");
        assert_eq!(finished, ["engram"]);
    }
}
