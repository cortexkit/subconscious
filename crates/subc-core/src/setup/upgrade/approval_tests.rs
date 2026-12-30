//! What an update does with the service's answers about its new programs.

use super::{switched_off_tests::Fixture, *};
use crate::setup::{execute_upgrade, owner_control::ProgramCheckError};
use std::sync::{Arc, Mutex};
use subc_control::{
    config::{ConfigProgramCheck, ConfigProgramVerdict},
    stopped_codes, StoppedReason,
};

type Answer = Result<bool, ProgramCheckError>;
type Asked = Arc<Mutex<Vec<Vec<ConfigProgramCheck>>>>;

/// A service that refuses the modules in `refused` and answers `approval` to
/// whether settings protection is on. Returns what it was asked.
fn service(fixture: &mut Fixture, refused: &'static [&str], approval: fn() -> Answer) -> Asked {
    let asked = Asked::default();
    let log = asked.clone();
    fixture.backend.approval.ask = Box::new(move |_, modules| {
        log.lock().unwrap().push(modules.clone());
        let stamped = approval()?;
        let verdict = |check: ConfigProgramCheck| {
            let reason = refused
                .contains(&check.module_id.as_str())
                .then(|| StoppedReason::new(stopped_codes::NEEDS_APPROVAL, "Approve it."));
            ConfigProgramVerdict::new(check.module_id, reason)
        };
        Ok((stamped, modules.into_iter().map(verdict).collect()))
    });
    asked
}

fn update(fixture: &mut Fixture) -> UpgradeExecutionReport {
    execute_upgrade(&fixture.plan(), &mut fixture.backend).unwrap()
}

fn check(fixture: &mut Fixture) {
    let (plan, observed) = (fixture.plan(), fixture.observed());
    fixture.backend.check_programs(&plan, &observed).unwrap();
}

#[test]
fn a_refused_module_keeps_running_and_the_others_are_updated() {
    let mut fixture = Fixture::new("running");
    let asked = service(&mut fixture, &["aft"], || Ok(true));
    check(&mut fixture);
    let questions = asked.lock().unwrap().clone();
    let [probe, question] = questions.as_slice() else {
        panic!("{questions:?}")
    };
    assert!(probe.is_empty());
    assert_eq!(question.len(), 2);
    for check in question {
        let [program] = check.programs.as_slice() else {
            panic!("{check:?}")
        };
        assert!(fs::read(&program.file).unwrap() != fs::read(&program.path).unwrap());
    }
    let plan = fixture.plan();
    assert!(fixture.backend.leaves_out_for_good(&plan));
    let rest = fixture.backend.without_refused(&plan);
    assert!(rest.operations.len() < plan.operations.len());

    let report = update(&mut fixture);
    let [left] = report.needs_approval() else {
        panic!("{report:?}")
    };
    assert_eq!(left.module_id, "aft");
    assert_eq!(left.code, "needs_approval");
    assert!(!report.nothing_changed());
    let (aft, mc) = (fixture.aft, fixture.mc);
    assert_ne!(fixture.bytes(aft), fixture.bytes(mc));
    assert_eq!(
        fs::read_to_string(fixture.root.join("aft")).unwrap(),
        "running"
    );
    assert!(!fixture.root.join("restart-aft").exists());
    assert!(!fixture.root.join("stop-aft").exists());
    assert!(fixture.root.join("restart-magic-context").exists());
    assert!(
        fixture.backend.prepared.is_empty(),
        "nothing stays unpacked"
    );
}

#[test]
fn upgrade_run_still_skips_a_part_when_the_service_has_no_current_list() {
    let mut fixture = Fixture::new("running");
    fixture.backend.approval.ask = Box::new(|_, modules| {
        let verdicts = modules.into_iter().map(|check| {
            let reason = (check.module_id == "magic-context").then(|| {
                StoppedReason::new(
                    stopped_codes::RELEASE_LIST_MISSING,
                    "The service has no list.",
                )
            });
            ConfigProgramVerdict::new(check.module_id, reason)
        });
        Ok((true, verdicts.collect()))
    });
    check(&mut fixture);

    let report = update(&mut fixture);
    let [part] = report.needs_approval() else {
        panic!("{report:?}")
    };
    assert_eq!(part.module_id, "magic-context");
    assert_eq!(part.code, "release_list_missing");
    assert_eq!(part.sentence, "Context and Memory Manager wasn't updated. Settings protection is on, and this computer has no current list of CortexKit releases to check the new version with. Update again later.");
    assert!(!fixture.root.join("restart-magic-context").exists());
    assert!(fixture.root.join("restart-aft").exists());
}

/// A service from before this question, and one without settings protection.
#[test]
fn an_older_service_or_approval_that_is_off_changes_nothing() {
    for approval in [
        (|| Err(ProgramCheckError::Unknown)) as fn() -> Answer,
        || Ok(false),
        || Err(ProgramCheckError::Failed("no service".into())),
    ] {
        let mut fixture = Fixture::new("running");
        let asked = service(&mut fixture, &["aft", "magic-context"], approval);
        check(&mut fixture);
        assert_eq!(asked.lock().unwrap().len(), 1);
        let report = update(&mut fixture);
        assert!(report.needs_approval().is_empty());
        assert!(fixture.root.join("restart-aft").exists());
        assert!(fixture.root.join("restart-magic-context").exists());
    }
}

/// The new service decides about everything that comes after its start.
#[test]
fn what_only_the_new_service_admits_is_updated_in_the_same_run() {
    let mut fixture = Fixture::new("running");
    service(&mut fixture, &["aft"], || Ok(true));
    check(&mut fixture);
    service(&mut fixture, &["magic-context"], || Ok(true));
    fixture.backend.ask_the_new_service();
    let report = update(&mut fixture);
    let left: Vec<_> = report.needs_approval().iter().collect();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].module_id, "magic-context");
    assert!(fixture.root.join("restart-aft").exists());
}

/// Half of a module's steps must never run.
#[test]
fn what_the_update_has_passed_over_stays_out() {
    let mut fixture = Fixture::new("running");
    service(&mut fixture, &["aft"], || Ok(true));
    check(&mut fixture);
    let aft = fixture.aft;
    assert!(fixture.backend.pass_over(aft).is_some());
    service(&mut fixture, &[], || Ok(true));
    fixture.backend.ask_the_new_service();
    assert!(fixture.backend.pass_over(aft).is_some());
}

#[test]
fn an_update_doesnt_start_when_the_service_cant_answer() {
    let mut fixture = Fixture::new("running");
    let asked = Arc::new(Mutex::new(0));
    let log = asked.clone();
    fixture.backend.approval.ask = Box::new(move |_, modules| {
        *log.lock().unwrap() += 1;
        if modules.is_empty() {
            Ok((true, Vec::new()))
        } else {
            Err(ProgramCheckError::Failed("it ended".into()))
        }
    });
    let (plan, observed) = (fixture.plan(), fixture.observed());
    let failure = fixture
        .backend
        .check_programs(&plan, &observed)
        .unwrap_err();
    assert!(failure.to_string().contains("it ended"), "{failure}");
    assert!(failure.report.nothing_changed());
    assert_eq!(*asked.lock().unwrap(), 2);
}

/// An update that downloaded nothing before unpacks one program while it
/// downloads the next. The person reads what the second program's own step says.
#[test]
fn a_program_that_cant_be_unpacked_stops_the_update_before_the_question() {
    use crate::setup::test_downloads::{archive, Server};

    let mut fixture = Fixture::new("running");
    let asked = service(&mut fixture, &[], || Ok(true));
    let (aft, mc) = (fixture.aft, fixture.mc);
    let archives = [
        archive(aft.component, aft.binary, aft.binary, b"new"),
        archive(mc.component, mc.binary, "another-name", b"new"),
    ];
    let server = Server::new(&archives, |_| ());
    fixture.backend.platform = components::host_alpha_target();
    fixture.backend.assets = ReleaseUpgradeAssetFetcher::from_index(server.index.clone());
    fixture.backend.prepared.clear();
    let (plan, observed) = (fixture.plan(), fixture.observed());
    let check = fixture.backend.check_programs(&plan, &observed);
    let failure = check.unwrap_err();
    let words = prepare_upgrade_asset(
        &mut fixture.backend.assets,
        mc,
        components::host_alpha_target(),
    );
    assert_eq!(failure.reason, words.unwrap_err().to_string());
    assert_eq!((failure.target, failure.stage), (mc, "download-and-verify"));
    assert!(failure.report.nothing_changed());
    let unpacked = fixture.backend.prepared[aft.label()].candidate.clone();
    assert!(unpacked.is_file());
    drop(fixture);
    assert!(
        !unpacked.exists(),
        "an update that ended early leaves nothing"
    );
    // Only whether settings protection is on.
    assert_eq!(asked.lock().unwrap().len(), 1);
    // Both downloads run at once, so either can be asked for first.
    let mut asked_for = server.asked()[..2].to_vec();
    asked_for.sort();
    assert_eq!(asked_for, [aft.binary, mc.binary]);
}

/// The service is asked about the new programs with the new release list, which
/// lies beside the kept ones for that. The update then makes the same copy the
/// current one instead of writing a second one.
#[cfg(feature = "test-support")]
#[test]
fn the_list_that_was_kept_for_the_question_becomes_the_current_one() {
    use crate::setup::index_publication::{
        self,
        release_index_publication::{isolated, signed},
    };
    use cortexkit_release_index::kept::generation_names;

    let test = concat!(
        module_path!(),
        "::the_list_that_was_kept_for_the_question_becomes_the_current_one"
    );
    isolated(test, || {
        let mut fixture = Fixture::new("running");
        let manifest = fixture.backend.inventory.manifest().to_owned();
        // An update has the lock before its inventory, which only shares it. The
        // fixture's inventory has it alone, so that one lets go first.
        let wait = crate::setup::install_lock::WAIT;
        fixture.backend.inventory = Inventory::load(manifest.clone(), "linux-x64").unwrap();
        let _hold = InstallHold::take(&manifest, "test", wait).unwrap();
        fixture.backend.inventory =
            Inventory::load_locked(manifest.clone(), "linux-x64", "test", wait).unwrap();
        fixture.backend.assets = ReleaseUpgradeAssetFetcher::from_signed_index(signed(1, &[]));
        service(&mut fixture, &[], || Ok(true));
        check(&mut fixture);
        let root = index_publication::root(&manifest);
        let kept = generation_names(&root).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(index_publication::current(&root).unwrap(), None);

        fixture.backend.publish_index_once().unwrap();
        assert_eq!(generation_names(&root).unwrap(), kept);
        assert_eq!(
            index_publication::current(&root).unwrap().as_ref(),
            kept.first()
        );
    });
}
