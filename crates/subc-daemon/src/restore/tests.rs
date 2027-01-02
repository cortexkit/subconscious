use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use serde_json::json;
use sha2::{Digest as _, Sha256};
use subc_control::restore::{
    manifest::RestoreMember, plan::Plan, Phase, RestoreAction, RestoreDoneRequest,
    RestoreDoneResult, RestoreModuleState, RestoreOpenStep, RestoreOutcome, RestoreRunStatus,
    RestoreStatusState, RunState, STEP_REMOVE_LOST, STEP_SETTINGS,
};

use crate::config_store::{ConfigStore, StoreRoot, TestStoreKey};

use super::{paths::Folders, plan::InstalledRelease, Launch, Live, Next, Records, Release};

const RUN: &str = "rr_0123456789abcdef0123456789abcdef";
const LATER: &str = "rr_0123456789abcdef0123456789abcdee";
const DAY: u64 = 24 * 60 * 60 * 1000;

type Row = (&'static str, serde_json::Value);

fn plan(rows: &[Row], more: serde_json::Value) -> Plan {
    let modules: Vec<_> = rows
        .iter()
        .map(|(module, rules)| {
            let mut row = json!({"module": module, "version": "1.0.0", "bytes": 1,
                "entries": [format!("{module}/store")]});
            for (key, value) in rules.as_object().unwrap() {
                row[key] = value.clone();
            }
            row
        })
        .collect();
    let mut plan = json!({
        "schema": "cortexkit.restore-plan/v1",
        "here": {"machine_id": "new-machine"},
        "backup": {"account_id": "01JTESTACCT00000000000000Q", "device": "0d".repeat(16),
            "manifest_id": "sample-backup", "commit_hash": "a".repeat(64), "made_at_ms": 1},
        "modules": modules,
    });
    for (key, value) in more.as_object().unwrap() {
        plan[key] = value.clone();
    }
    Plan::from_value(plan).unwrap()
}

fn released(rows: &[Row]) -> BTreeMap<String, InstalledRelease> {
    let current = |rules: &serde_json::Value, module: &str| InstalledRelease::Current {
        version: "1.0.0".into(),
        rules: Some(RestoreMember::from_value(rules, module).unwrap()),
    };
    rows.iter()
        .map(|(module, rules)| ((*module).into(), current(rules, module)))
        .collect()
}

/// The service's half without its processes: what the driver is told, step by step.
struct Rig {
    scratch: cortexkit_test_support::ScratchDir,
    records: Records,
    installed: BTreeMap<String, InstalledRelease>,
    enabled: BTreeSet<String>,
    run: &'static str,
    now: u64,
    /// What was last stopped and started.
    stopped: BTreeSet<String>,
    started: BTreeSet<String>,
}

fn names(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).into()).collect()
}

impl Rig {
    fn new(rows: &[Row]) -> Self {
        Self::with(rows, json!({}))
    }

    fn with(rows: &[Row], more: serde_json::Value) -> Self {
        let mut rig = Self {
            scratch: cortexkit_test_support::ScratchDir::new("restore-schedule"),
            records: Records::default(),
            installed: released(rows),
            enabled: rows.iter().map(|(module, _)| (*module).into()).collect(),
            run: RUN,
            now: 10,
            stopped: BTreeSet::new(),
            started: BTreeSet::new(),
        };
        rig.begin(RUN, &plan(rows, more)).unwrap();
        rig
    }

    fn begin(&mut self, run: &'static str, plan: &Plan) -> super::Result<()> {
        super::begin_folder(self.scratch.path())?;
        self.now += 1;
        let check_first = super::plan::check_first_parts(plan, &self.installed);
        self.records
            .confirm_with_checks(plan, &check_first, run.into(), self.now, self.now)?;
        self.run = run;
        self.drive();
        Ok(())
    }

    fn drive(&mut self) {
        self.records.drive(self.run, u64::MAX).unwrap();
    }

    /// The next thing for the driver, once every module that has to stop has stopped.
    fn next(&mut self) -> Next {
        for _ in 0..4 {
            self.now += 1;
            let next = self
                .records
                .next(self.run, self.scratch.path(), |_| None, self.now)
                .unwrap();
            match next {
                Next::Hold => self
                    .records
                    .hold(self.run, &self.installed, &self.enabled)
                    .unwrap(),
                Next::Stop(modules) => {
                    self.stopped = modules;
                    self.records.modules_stopped(self.run, true).unwrap();
                }
                next => return next,
            }
        }
        panic!("the service never gets past stopping modules");
    }

    fn step(&mut self, module: &str, phase: Phase) -> RestoreOpenStep {
        let next = self.next();
        let Next::Step { step, start } = next else {
            panic!("expected {module} {phase:?}, not {}", said(&next));
        };
        assert_eq!(
            (step.step.module.as_str(), step.step.phase),
            (module, phase)
        );
        assert_eq!(start.is_some(), phase == Phase::Start);
        *step
    }

    fn ready(&mut self) -> u64 {
        match self.next() {
            Next::Ready(opening) => opening,
            next => panic!("expected the backup to be asked for, not {}", said(&next)),
        }
    }

    fn end(&mut self) -> RestoreOutcome {
        match self.next() {
            Next::End(outcome, release) => {
                self.started = release.start;
                self.stopped = release.stop;
                outcome
            }
            next => panic!("expected the end, not {}", said(&next)),
        }
    }

    fn close(&mut self, opening: u64, result: RestoreDoneResult) -> super::Result<()> {
        self.now += 1;
        self.records.done(
            RestoreDoneRequest::new(self.run.into(), opening, result),
            self.now,
        )
    }

    fn refuse(&mut self, opening: u64, code: &str) {
        self.close(opening, refused(code)).unwrap();
    }

    fn backup_ready(&mut self) {
        let opening = self.ready();
        self.records
            .backup_ready(self.run, "sample-backup", &"a".repeat(64))
            .unwrap();
        self.close(opening, RestoreDoneResult::Done).unwrap();
    }

    /// Do a step as `ck`, Backup and Restore and the module do it together.
    fn does(&mut self, module: &str, phase: Phase) -> RestoreOpenStep {
        let step = self.step(module, phase);
        if phase == Phase::Prepare {
            self.prepare(module);
        }
        self.close(step.opening, RestoreDoneResult::Done).unwrap();
        step
    }

    fn prepare(&mut self, module: &str) {
        let folders = Folders::new(self.scratch.path(), self.run).unwrap();
        let folder = folders.prepared(module);
        let _ = subc_os::create_private_directory_exclusive(&folder);
        let path = folder.join("restore.json");
        let text = format!("{module} in {}", self.run);
        let _ = std::fs::remove_file(&path);
        #[cfg(unix)]
        {
            use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        }
        #[cfg(windows)]
        {
            use std::io::Write as _;
            subc_os::windows_acl::create_private_file(&path)
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        }
        let digest = format!("{:x}", Sha256::digest(text));
        self.records
            .prepared(self.run, module, &folder, digest)
            .unwrap();
    }

    fn does_all(&mut self, steps: &[(&str, Phase)]) {
        for (module, phase) in steps {
            self.does(module, *phase);
        }
    }

    fn status(&self) -> RestoreRunStatus {
        self.records
            .status(&Live::default())
            .unwrap()
            .status
            .run
            .expect("an open run")
    }

    fn state(&self, module: &str) -> RestoreModuleState {
        let status = self.status();
        let row = status.modules.into_iter().find(|row| row.module == module);
        row.unwrap().state
    }

    fn stop(&mut self) -> Release {
        self.records.stop(self.run, false, self.now).unwrap()
    }

    fn resume(&mut self) {
        self.records.resume(self.run, self.scratch.path()).unwrap();
        self.drive();
    }

    fn take_back(&mut self) {
        self.records.undo(self.run, &self.enabled).unwrap();
        self.drive();
    }

    fn held(&self) -> BTreeSet<String> {
        self.records.runs[self.run].holds.clone()
    }
}

fn said(next: &Next) -> String {
    match next {
        Next::Hold => "hold".into(),
        Next::Stop(modules) => format!("stop {modules:?}"),
        Next::Ready(_) => "ready".into(),
        Next::RetryStart(module) => format!("retry start {module}"),
        Next::Step { step, .. } => format!("{} {:?}", step.step.module, step.step.phase),
        Next::End(outcome, _) => format!("{outcome:?}"),
    }
}

fn refused(code: &str) -> RestoreDoneResult {
    RestoreDoneResult::Refused {
        code: code.into(),
        values: BTreeMap::new(),
        causes: None,
    }
}

fn copy(module: &'static str) -> Row {
    (module, json!({"how": "copy"}))
}

fn after(module: &'static str, before: &str) -> Row {
    (module, json!({"how": "command", "after": [before]}))
}

fn running(module: &'static str) -> Row {
    (module, json!({"how": "running"}))
}

use Phase::{Check, Here, Place, Prepare, Start, Undo};

#[test]
fn the_service_gives_every_step_in_order() {
    let removal = json!({
        "lost": {"machine_id": "old-machine", "name": "Fern Study",
            "account_device": "b".repeat(64)},
        "settings": {"plan_sha256": "c".repeat(64), "changes": 1},
    });
    let mut rig = Rig::with(
        &[copy("first"), after("second", "first"), running("third")],
        removal,
    );
    // One that the backup has nothing of may not run either while data comes back.
    rig.installed.extend(released(&[copy("elsewhere")]));
    let first = rig.does("first", Here);
    assert_eq!(rig.stopped, names(&["elsewhere", "first", "second"]));
    assert_eq!((first.opening, first.attempt), (1, 1));
    rig.does_all(&[("second", Here), ("third", Here)]);
    rig.backup_ready();
    let removal = rig.does(STEP_REMOVE_LOST, Place);
    assert!(removal.step.folder.is_none() && removal.step.undo.is_none());
    rig.does_all(&[("first", Prepare), ("second", Prepare), ("third", Prepare)]);
    rig.does(STEP_SETTINGS, Place);
    rig.does("first", Check);
    let place = rig.does("first", Place);
    let digest = format!("{:x}", Sha256::digest(format!("first in {RUN}")));
    assert_eq!(place.step.document_sha256, Some(digest));
    let folders = Folders::new(rig.scratch.path(), RUN).unwrap();
    assert_eq!(place.step.folder, Some(folders.prepared("first")));
    assert_eq!(place.step.undo, Some(folders.undo("first")));
    let start = rig.does("first", Start);
    assert!(start.step.folder.is_none() && start.step.undo.is_none());
    assert_eq!(rig.held(), names(&["elsewhere", "second"]));
    // A module that runs has nothing after `place`.
    rig.does_all(&[
        ("second", Check),
        ("second", Place),
        ("second", Start),
        ("third", Check),
        ("third", Place),
    ]);
    assert_eq!(rig.end(), RestoreOutcome::Done);
    assert_eq!(rig.started, names(&[]));
    assert!(rig.held().is_empty());
}

fn early(module: &'static str) -> Row {
    (module, json!({"how": "command", "check_first": true}))
}

fn early_rig() -> Rig {
    Rig::with(
        &[copy("first"), early("second"), early("third")],
        json!({"lost": {"machine_id": "old-machine", "name": "Fern Study",
                "account_device": "b".repeat(64)},
            "settings": {"plan_sha256": "c".repeat(64), "changes": 1}}),
    )
}

#[test]
fn check_first_asks_each_declared_part_before_other_downloads_and_checks_again_at_placement() {
    let mut rig = early_rig();
    rig.does_all(&[("first", Here), ("second", Here), ("third", Here)]);
    rig.backup_ready();
    rig.does_all(&[
        (STEP_REMOVE_LOST, Place),
        ("second", Prepare),
        ("second", Check),
        ("third", Prepare),
        ("third", Check),
        ("first", Prepare),
        (STEP_SETTINGS, Place),
        ("first", Check),
        ("first", Place),
        ("first", Start),
        ("second", Check),
        ("second", Place),
        ("second", Start),
        ("third", Check),
        ("third", Place),
        ("third", Start),
    ]);
    assert_eq!(rig.end(), RestoreOutcome::Done);
}

#[test]
fn check_first_requires_a_signed_boolean_and_something_to_place() {
    let early = early("early");
    let signed = [
        early.clone(),
        ("string", json!({"how":"command", "check_first":"true"})),
        ("empty", early.1.clone()),
        copy("unsigned"),
    ];
    let mut plan = plan(&signed, json!({}));
    plan.modules[2].entries.clear();
    plan.modules[3]
        .extra
        .insert("check_first".into(), json!(true));
    assert_eq!(
        super::validate_plan(&plan, &released(&signed)).unwrap(),
        names(&["early"])
    );
}

#[test]
fn check_first_refused_prepare_or_check_stops_without_changing_this_computer() {
    for (phase, lost) in [(Prepare, "Fern Study"), (Check, "")] {
        let rows = [copy("first"), early("second")];
        let mut rig = Rig::with(
            &rows,
            json!({"lost": {"machine_id": "old-machine", "name": lost,
                "account_device": "b".repeat(64)},
            "settings": {"plan_sha256": "c".repeat(64), "changes": 1}}),
        );
        rig.installed.extend(released(&[copy("elsewhere")]));
        rig.enabled.insert("elsewhere".into());
        rig.does_all(&[("first", Here), ("second", Here)]);
        rig.backup_ready();
        rig.does(STEP_REMOVE_LOST, Place);
        if phase == Check {
            rig.does("second", Prepare);
        }
        let step = rig.step("second", phase);
        rig.refuse(step.opening, "connect_first");
        assert_eq!(rig.end(), RestoreOutcome::Stopped);
        assert_eq!(rig.started, names(&["first", "second", "elsewhere"]));
        assert!(rig.held().is_empty());
        let status = rig.status();
        assert!(status.lost_removed);
        assert_eq!(status.causes[0].code, "connect_first");
        let lost = if lost.is_empty() {
            "The lost computer"
        } else {
            "‹Fern Study›"
        };
        assert_eq!(status.summary.unwrap(), format!("The restore stopped. Nothing on this computer changed. {lost} has left your account."));
        let run = &rig.records.runs[RUN];
        assert!(run.placed.is_empty() && !run.settings_applied);
    }
}

#[test]
fn check_first_defaults_when_reading_an_old_run_record() {
    let rig = early_rig();
    let mut wire = serde_json::to_value(&rig.records).unwrap();
    for part in wire["runs"][RUN]["parts"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        part.as_object_mut().unwrap().remove("check_first");
        part.as_object_mut().unwrap().remove("first_checked");
    }
    let mut rig = Rig {
        records: serde_json::from_value(wire).unwrap(),
        ..rig
    };
    rig.does_all(&[("first", Here), ("second", Here), ("third", Here)]);
    rig.backup_ready();
    rig.does_all(&[(STEP_REMOVE_LOST, Place), ("first", Prepare)]);
}

#[test]
fn check_first_sanitizes_even_an_untrimmed_driver_report_before_storing_it() {
    let mut rig = Rig::new(&[early("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does("example", Prepare);
    let check = rig.step("example", Check);
    let mut request = RestoreDoneRequest::new(RUN.into(), check.opening, refused("connect_first"));
    request.sentence = Some(format!(
        "\n ask\u{7}\u{202e}\r\n first {} ",
        "x".repeat(10_000)
    ));
    rig.records.done(request.clone(), rig.now).unwrap();
    rig.records.done(request, rig.now).unwrap();
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
    let records: Records =
        serde_json::from_slice(&serde_json::to_vec(&rig.records).unwrap()).unwrap();
    let status = records.status(&Live::default()).unwrap();
    let sentences = records.sentences(status.status.run.as_ref());
    let expected = format!("ask first {}", "x".repeat(590));
    assert_eq!(sentences.run.as_deref(), Some(expected.as_str()));
    assert_eq!(sentences.modules["example"], expected);
}

#[test]
fn an_open_step_comes_again_and_shows_the_prepared_document() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    let open = rig.step("example", Prepare);
    let done = rig.close(open.opening, RestoreDoneResult::Done);
    assert_eq!(done.unwrap_err().body().code, "folder_not_prepared");
    rig.prepare("example");
    let again = rig.step("example", Prepare);
    assert_eq!(again.opening, open.opening);
    // What `ck` reads right after Backup and Restore said that it's ready.
    let reply = rig.records.lookup(RUN, Some("example")).unwrap();
    let (_, step) = reply.verify_step_for(RUN, "example").unwrap();
    assert!(step.document_sha256.is_some());
    assert_eq!(step.document_sha256, again.step.document_sha256);
}

#[test]
fn a_result_belongs_to_its_opening() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check)]);
    let first = rig.step("example", Place);
    rig.drive();
    rig.does("example", Undo);
    let second = rig.step("example", Place);
    assert_eq!((first.attempt, second.attempt), (1, 2));
    assert!(second.opening > first.opening);
    // The first driver's result arrives while the second placement is open.
    let late = rig.close(first.opening, refused("interrupted"));
    assert_eq!(late.unwrap_err().body().code, "step_finished");
    let step = second.opening;
    rig.close(step, RestoreDoneResult::Done).unwrap();
    rig.close(step, RestoreDoneResult::Done).unwrap();
    let other = rig.close(step, refused("late"));
    assert_eq!(other.unwrap_err().body().code, "step_finished");
}

#[test]
fn a_new_driver_goes_on_by_the_phase_that_was_open() {
    let to = |rig: &mut Rig, phase: Phase| {
        let before = [Here, Prepare, Check, Place, Start];
        for at in before {
            if at == Prepare {
                if let Next::Ready(opening) = rig.next() {
                    rig.records
                        .backup_ready(RUN, "sample-backup", &"a".repeat(64))
                        .unwrap();
                    rig.close(opening, RestoreDoneResult::Done).unwrap();
                }
            }
            if at == phase {
                return rig.step("example", at);
            }
            rig.does("example", at);
        }
        unreachable!()
    };
    for phase in [Here, Prepare, Check, Start] {
        let mut rig = Rig::new(&[copy("example")]);
        let open = to(&mut rig, phase);
        rig.drive();
        if phase == Prepare {
            // The backup has to be there for this driver as well.
            rig.backup_ready();
        }
        let again = rig.step("example", phase);
        assert!(again.opening > open.opening, "{phase:?}");
    }
    // A stopped module is taken back before each new try, and there are two.
    let mut rig = Rig::new(&[copy("example")]);
    to(&mut rig, Place);
    rig.drive();
    rig.step("example", Undo);
    rig.drive();
    rig.does("example", Undo);
    rig.step("example", Place);
    rig.drive();
    rig.does("example", Undo);
    assert_eq!(rig.end(), RestoreOutcome::Partial);
    let status = rig.status();
    let causes = status.modules[0].causes.as_ref().unwrap();
    assert_eq!(causes.as_slice()[0].code, "interrupted");
    assert_eq!(status.modules[0].state, RestoreModuleState::AsBefore);
    assert!(rig.held().is_empty());
    // The module was released, so a new attempt checks what is currently here.
    rig.resume();
    rig.does_all(&[
        ("example", Here),
        ("example", Check),
        ("example", Place),
        ("example", Start),
    ]);
    assert_eq!(rig.end(), RestoreOutcome::Done);

    // A module that runs only gets the same step again.
    let mut rig = Rig::new(&[running("example")]);
    to(&mut rig, Place);
    rig.drive();
    rig.step("example", Place);
    rig.drive();
    assert_eq!(rig.end(), RestoreOutcome::Partial);
    assert!(rig.held().is_empty());
    assert!(!rig.status().can.contains(&RestoreAction::Undo));
}

#[test]
fn a_refused_module_is_taken_back_and_left_out_with_what_comes_after_it() {
    for phase in [Prepare, Check, Place, Start] {
        let rows = [copy("first"), after("second", "first"), copy("third")];
        let mut rig = Rig::new(&rows);
        rig.does_all(&[("first", Here), ("second", Here), ("third", Here)]);
        rig.backup_ready();
        if phase == Prepare {
            let open = rig.step("first", Prepare);
            rig.refuse(open.opening, "example_refused");
        } else {
            rig.does_all(&[("first", Prepare), ("second", Prepare)]);
        }
        rig.does("third", Prepare);
        for at in [Check, Place, Start] {
            if phase == Prepare {
                break;
            }
            if at == phase {
                let open = rig.step("first", at);
                rig.refuse(open.opening, "example_refused");
                break;
            }
            rig.does("first", at);
        }
        if matches!(phase, Place | Start) {
            // Whether a file moved is for `ck` to know. After a start the module
            // has to stop again first.
            rig.does("first", Undo);
            assert!(rig.stopped.contains("first"));
        }
        rig.does_all(&[("third", Check), ("third", Place), ("third", Start)]);
        assert_eq!(rig.end(), RestoreOutcome::Partial, "{phase:?}");
        assert_eq!(rig.held(), names(&["first", "second"]));
        let status = rig.status();
        let causes = status.modules[0].causes.as_ref().unwrap();
        assert_eq!(causes.as_slice()[0].code, "example_refused");
        assert!(status.causes.is_empty());
        // Only what is still in place can be taken back.
        rig.take_back();
        rig.does("third", Undo);
        assert_eq!(rig.end(), RestoreOutcome::Undone);
        assert_eq!(rig.started, names(&["first", "second", "third"]));
    }
}

#[test]
fn a_module_that_was_switched_off_stays_off() {
    let mut rig = Rig::new(&[copy("example"), copy("other")]);
    rig.enabled.remove("example");
    rig.does_all(&[("example", Here), ("other", Here)]);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("other", Prepare)]);
    rig.does_all(&[("example", Check), ("example", Place)]);
    assert_eq!(rig.state("example"), RestoreModuleState::Back);
    // The person may switch it on from now on.
    assert_eq!(rig.held(), names(&["other"]));
    rig.does_all(&[("other", Check), ("other", Place), ("other", Start)]);
    assert_eq!(rig.end(), RestoreOutcome::Done);
    rig.take_back();
    rig.does_all(&[("other", Undo), ("example", Undo)]);
    assert_eq!(rig.end(), RestoreOutcome::Undone);
    assert_eq!(rig.started, names(&["other"]));
}

#[test]
fn a_stop_before_the_first_placement_lets_every_module_go() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check)]);
    let release = rig.stop();
    assert_eq!(release.start, names(&["example"]));
    let status = rig.status();
    assert_eq!(status.state, RestoreStatusState::Stopped);
    assert!(!status.changed);
    assert_eq!(
        status.can,
        [RestoreAction::TryAgain, RestoreAction::Dismiss]
    );
    // It ran in between, so it's stopped and asked again. The download still counts,
    // and the backup isn't needed for the rest.
    rig.resume();
    rig.does("example", Here);
    assert_eq!(rig.stopped, names(&["example"]));
    rig.does_all(&[("example", Check), ("example", Place), ("example", Start)]);
    assert_eq!(rig.end(), RestoreOutcome::Done);
}

#[test]
fn a_stop_keeps_only_half_restored_modules_down() {
    let mut rig = Rig::new(&[copy("first"), copy("second"), copy("third")]);
    rig.does_all(&[("first", Here), ("second", Here), ("third", Here)]);
    rig.backup_ready();
    rig.does_all(&[("first", Prepare), ("second", Prepare), ("third", Prepare)]);
    rig.does_all(&[("first", Check), ("first", Place), ("first", Start)]);
    rig.does("second", Check);
    let open = rig.step("second", Place);
    rig.records.stop(RUN, true, rig.now).unwrap();
    assert!(rig.records.at_work(RUN, open.opening).unwrap().1);
    rig.close(open.opening, RestoreDoneResult::Done).unwrap();
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
    assert_eq!(rig.held(), names(&["second"]));
    assert_eq!(rig.started, names(&["third"]));
    let status = rig.status();
    assert!(status.changed);
    assert_eq!(status.can, [RestoreAction::TryAgain, RestoreAction::Undo]);
    rig.resume();
    rig.does("third", Here);
    assert_eq!(rig.stopped, names(&["second", "third"]));
    rig.does_all(&[("second", Start), ("third", Check)]);
    // The next one is stopped while it starts: it's put back first.
    rig.does("third", Place);
    let open = rig.step("third", Start);
    rig.records.stop(RUN, true, rig.now).unwrap();
    rig.refuse(open.opening, "stopped");
    rig.does("third", Undo);
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
    assert!(rig.held().is_empty());
    assert!(rig.status().modules.iter().all(|row| row.causes.is_none()));
}

#[test]
fn restore_stop_reaches_place_but_not_its_recovery_undo() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check)]);
    let place = rig.step("example", Place);
    rig.records.stop(RUN, true, rig.now).unwrap();
    assert!(rig.records.at_work(RUN, place.opening).unwrap().1);
    rig.refuse(place.opening, "stopped");
    let undo = rig.step("example", Undo);
    assert!(!rig.records.at_work(RUN, undo.opening).unwrap().1);
    rig.close(undo.opening, RestoreDoneResult::Done).unwrap();
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
    assert!(!rig.status().changed);
}

#[test]
fn a_stop_without_a_driver_keeps_a_module_down_that_was_just_starting() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check), ("example", Place)]);
    rig.step("example", Start);
    assert!(rig.held().is_empty());
    let release = rig.stop();
    assert_eq!(release.stop, names(&["example"]));
    assert_eq!(rig.held(), names(&["example"]));
    rig.take_back();
    rig.does("example", Undo);
    assert_eq!(rig.end(), RestoreOutcome::Undone);
}

#[test]
fn a_refused_check_of_what_is_lost_stops_the_run_unchanged() {
    let mut rig = Rig::new(&[copy("first"), copy("second")]);
    let open = rig.step("first", Here);
    rig.refuse(open.opening, "undelivered");
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
    assert_eq!(rig.started, names(&["first", "second"]));
    assert!(!rig.status().changed);
}

#[test]
fn a_backup_that_is_not_ready_stops_the_run_with_its_causes() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    let opening = rig.ready();
    let early = rig.close(opening, RestoreDoneResult::Done);
    assert_eq!(early.unwrap_err().body().code, "backup_not_ready");
    // A module sees no step meanwhile.
    assert!(rig.records.lookup(RUN, None).unwrap().step.is_none());
    let causes = json!([{"module":"claustrum","code":"needs_recovery_key","group":"sign_in"}]);
    let result = json!({"status":"refused","code":"needs_recovery_key","causes":causes});
    rig.close(opening, serde_json::from_value(result).unwrap())
        .unwrap();
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
    let status = rig.status();
    assert_eq!(serde_json::to_value(status.causes).unwrap(), causes);
    rig.resume();
    rig.does("example", Here);
    rig.backup_ready();
    rig.does("example", Prepare);
}

#[test]
fn a_lost_backup_stops_the_run_instead_of_leaving_out_every_module() {
    let mut rig = Rig::new(&[copy("first"), copy("second")]);
    rig.does_all(&[("first", Here), ("second", Here)]);
    rig.backup_ready();
    let open = rig.step("first", Prepare);
    rig.refuse(open.opening, "restore_pin_lost");
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
}

#[test]
fn a_finished_restore_is_taken_back_last_first_after_the_settings() {
    let settings = json!({"settings": {"plan_sha256": "c".repeat(64), "changes": 1}});
    let mut rig = Rig::with(&[copy("first"), copy("second"), running("third")], settings);
    rig.does_all(&[("first", Here), ("second", Here), ("third", Here)]);
    rig.backup_ready();
    rig.does_all(&[("first", Prepare), ("second", Prepare), ("third", Prepare)]);
    rig.does(STEP_SETTINGS, Place);
    // The settings are the lost computer's, and no module is yet.
    let waiting = |rig: &Rig| rig.records.waiting_modules().unwrap();
    assert_eq!(waiting(&rig), names(&["first", "second", "third"]));
    for module in ["first", "second"] {
        rig.does_all(&[(module, Check), (module, Place), (module, Start)]);
    }
    rig.does_all(&[("third", Check), ("third", Place)]);
    assert_eq!(rig.end(), RestoreOutcome::Done);
    assert_eq!(waiting(&rig), names(&[]));
    assert_eq!(
        rig.status().can,
        [RestoreAction::Undo, RestoreAction::Dismiss]
    );
    let question = rig.records.undo_question(RUN).unwrap().unwrap();
    assert!(question.contains("CortexKit keeps it for 30 days."));
    rig.take_back();
    assert!(rig.status().undoing);
    assert_eq!(rig.records.undo_question(RUN).unwrap(), None);
    rig.does(STEP_SETTINGS, Undo);
    assert_eq!(waiting(&rig), names(&[STEP_SETTINGS]));
    assert_eq!(rig.stopped, names(&["first", "second"]));
    // A refused undo stops there, and the person can ask for it again.
    let open = rig.step("second", Undo);
    rig.refuse(open.opening, "still_writing");
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
    assert_eq!(rig.held(), names(&["first", "second"]));
    rig.take_back();
    rig.does_all(&[("second", Undo), ("first", Undo)]);
    assert_eq!(rig.end(), RestoreOutcome::Undone);
    assert_eq!(rig.started, names(&["first", "second"]));
    let status = rig.records.status(&Live::default()).unwrap();
    assert_eq!(status.status.recent[0].state, RestoreStatusState::Undone);
}

#[test]
fn only_one_restore_runs_or_holds_modules() {
    let rows = [copy("example")];
    let mut rig = Rig::new(&rows);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check), ("example", Place)]);
    let plan = plan(&rows, json!({}));
    let open = |result: super::Result<()>| result.unwrap_err().body().code == "restore_open";
    assert!(open(rig.begin(LATER, &plan)), "one is running");
    rig.stop();
    assert!(open(rig.begin(LATER, &plan)), "one holds a module");
    rig.resume();
    rig.does("example", Start);
    // The last module is back, but a stop comes before the end.
    rig.stop();
    assert!(rig.held().is_empty());
    rig.begin(LATER, &plan).unwrap();
    assert!(open(rig.records.resume(RUN, rig.scratch.path())));
    assert!(open(rig.records.undo(RUN, &rig.enabled)));
    assert_eq!(rig.records.active_id(), Some(LATER));
}

#[test]
fn a_later_restore_ends_the_way_back_of_the_ones_before_it() {
    let rows = [copy("example")];
    let mut rig = Rig::new(&rows);
    let whole = [("example", Prepare), ("example", Check), ("example", Place)];
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&whole);
    rig.does("example", Start);
    assert_eq!(rig.end(), RestoreOutcome::Done);
    rig.begin(LATER, &plan(&rows, json!({}))).unwrap();
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&whole[..2]);
    assert!(rig.records.runs.contains_key(RUN), "nothing was placed yet");
    rig.does("example", Place);
    assert!(!rig.records.runs.contains_key(RUN));
    let refused = rig.records.undo_question(RUN).unwrap_err().body();
    assert_eq!(refused.code, "restore_open");
    // What it set aside stays as long as it was promised.
    assert_eq!(
        rig.records.undo_folders[RUN].cleanup.unwrap().wait_ms,
        30 * DAY
    );
}

#[test]
fn a_refused_first_placement_leaves_the_previous_restore_undoable() {
    let rows = [copy("example")];
    let mut rig = Rig::new(&rows);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[
        ("example", Prepare),
        ("example", Check),
        ("example", Place),
        ("example", Start),
    ]);
    assert_eq!(rig.end(), RestoreOutcome::Done);
    rig.begin(LATER, &plan(&rows, json!({}))).unwrap();
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check)]);
    let opening = rig.step("example", Place).opening;
    assert!(rig.records.runs.contains_key(RUN));
    rig.refuse(opening, "no_room");
    rig.does("example", Undo);
    assert_eq!(rig.end(), RestoreOutcome::Partial);
    assert!(rig.held().is_empty());
    assert!(rig.records.undo_question(RUN).unwrap().is_some());
}

#[test]
fn a_refused_undo_resumes_only_the_remaining_undo_without_asking() {
    let mut rig = Rig::new(&[copy("first"), copy("second")]);
    rig.does_all(&[("first", Here), ("second", Here)]);
    rig.backup_ready();
    rig.does_all(&[("first", Prepare), ("second", Prepare)]);
    for module in ["first", "second"] {
        rig.does_all(&[(module, Check), (module, Place), (module, Start)]);
    }
    assert_eq!(rig.end(), RestoreOutcome::Done);
    rig.take_back();
    rig.does("second", Undo);
    let open = rig.step("first", Undo);
    rig.refuse(open.opening, "still_writing");
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
    assert!(rig.status().undoing);
    assert_eq!(rig.status().can, [RestoreAction::Undo]);
    assert_eq!(rig.records.undo_question(RUN).unwrap(), None);
    rig.resume();
    rig.does("first", Undo);
    assert_eq!(rig.end(), RestoreOutcome::Undone);
}

#[test]
fn a_part_finds_its_empty_undo_folder_from_the_preparing_on() {
    let mut rig = Rig::new(&[copy("example")]);
    let empty = |step: &RestoreOpenStep| {
        let undo = step.step.undo.as_deref().unwrap();
        std::fs::read_dir(undo).unwrap().next().is_none()
    };
    rig.does("example", Here);
    rig.backup_ready();
    let prepare = rig.step("example", Prepare);
    assert!(empty(&prepare));
    rig.prepare("example");
    rig.close(prepare.opening, RestoreDoneResult::Done).unwrap();
    let check = rig.step("example", Check);
    assert!(empty(&check));
    let first = super::retention::folder_id(check.step.undo.as_deref().unwrap()).unwrap();
    rig.close(check.opening, RestoreDoneResult::Done).unwrap();
    let place = rig.step("example", Place);
    assert!(empty(&place));
    let undo = place.step.undo.unwrap();
    let folders = &rig.records.undo_folders[RUN].folders;
    assert!(folders.contains(&super::retention::folder_id(&undo).unwrap()));
    // The clean-up looks for one folder per module, no longer for the check's.
    assert_eq!(folders.len(), 1, "{first} is gone");
}

/// The number of a disk changes with the order in which disks are attached.
#[cfg(unix)]
#[test]
fn an_undo_folder_is_known_without_the_number_of_its_disk() {
    use std::os::unix::fs::MetadataExt as _;
    let scratch = cortexkit_test_support::ScratchDir::new("undo-folder-identity");
    // The folder is opened without following a link, and macOS's /tmp is one.
    let scratch = scratch.canonicalize().unwrap();
    let folder = scratch.join("example");
    std::fs::create_dir(&folder).unwrap();
    let facts = std::fs::metadata(&folder).unwrap();
    let id = super::retention::folder_id(&folder).unwrap();
    let (made, file) = id.split_once(':').unwrap();
    assert_eq!(file, format!("{:x}", facts.ino()));
    let since = facts.created().ok().map(|made| {
        let since = made.duration_since(std::time::UNIX_EPOCH).unwrap();
        since.as_nanos()
    });
    assert_eq!(made, format!("{:x}", since.unwrap_or(0)));
    std::fs::write(folder.join("data"), b"kept").unwrap();
    std::fs::rename(&folder, scratch.join("example.2")).unwrap();
    assert_eq!(
        super::retention::folder_id(&scratch.join("example.2")),
        Some(id)
    );
}

#[test]
fn a_replacement_undo_folder_is_not_learned_when_a_step_closes_or_a_driver_binds() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check)]);
    let step = rig.step("example", Place);
    let folder = step.step.undo.unwrap();
    assert!(std::fs::read_dir(&folder).unwrap().next().is_none());
    let original = super::retention::folder_id(&folder).unwrap();
    assert!(rig.records.undo_folders[RUN].folders.contains(&original));
    std::fs::rename(&folder, folder.with_file_name("original")).unwrap();
    subc_os::create_private_directory_exclusive(&folder).unwrap();
    let replacement = super::retention::folder_id(&folder).unwrap();
    std::fs::write(folder.join("own-data"), b"keep me").unwrap();
    rig.close(step.opening, RestoreDoneResult::Done).unwrap();
    rig.drive();
    assert_eq!(
        rig.records.undo_folders[RUN].folders,
        BTreeSet::from([original.clone()])
    );
    assert_ne!(replacement, original);
    let folders = Folders::new(rig.scratch.path(), RUN).unwrap();
    let error = folders
        .new_undo("example", step.opening + 1, Some(&original))
        .unwrap_err();
    assert_eq!(error.body().code, "undo_folder_unknown");
    assert_eq!(std::fs::read(folder.join("own-data")).unwrap(), b"keep me");
}

#[test]
fn status_blocks_updates_until_a_half_placed_module_is_whole() {
    let mut rig = Rig::new(&[copy("example")]);
    let blocks = |rig: &Rig| {
        rig.records
            .status(&Live::default())
            .unwrap()
            .facts
            .blocks_update
    };
    let half = BTreeSet::from(["example".to_owned()]);
    assert!(blocks(&rig));
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check)]);
    assert_eq!(rig.records.half_modules(), BTreeSet::new());
    rig.step("example", Place);
    assert_eq!(rig.records.half_modules(), half);
    rig.stop();
    assert!(blocks(&rig));
    // Named although no run is under way any more.
    assert_eq!(rig.records.active_id(), None);
    assert_eq!(rig.records.half_modules(), half);
    rig.take_back();
    rig.does("example", Undo);
    assert_eq!(rig.end(), RestoreOutcome::Undone);
    assert!(!blocks(&rig));
    assert_eq!(rig.records.half_modules(), BTreeSet::new());
}

#[test]
fn a_stopped_restore_names_the_modules_that_still_have_their_old_data() {
    let mut rig = Rig::new(&[copy("first"), copy("second"), copy("third")]);
    let waiting = |rig: &Rig| rig.records.waiting_modules().unwrap();
    let none = BTreeSet::new();
    rig.does_all(&[("first", Here), ("second", Here), ("third", Here)]);
    rig.backup_ready();
    rig.does_all(&[("first", Prepare), ("second", Prepare), ("third", Prepare)]);
    rig.does("first", Check);
    // Nothing is replaced yet, so this computer is still one whole state.
    assert_eq!(waiting(&rig), none);
    rig.does_all(&[("first", Place), ("first", Start)]);
    // One is back. Together with the two others its data belongs to no computer.
    assert_eq!(waiting(&rig), names(&["second", "third"]));
    rig.does("second", Check);
    rig.step("second", Place);
    assert_eq!(waiting(&rig), names(&["third"]));
    assert_eq!(rig.records.half_modules(), names(&["second"]));
    rig.stop();
    // Named although no run is under way any more and the module runs again.
    assert_eq!(rig.records.active_id(), None);
    assert!(!rig.held().contains("third"));
    assert_eq!(waiting(&rig), names(&["third"]));
    rig.take_back();
    rig.does("second", Undo);
    // The second one has its old data again, and the first one not yet.
    assert_eq!(waiting(&rig), names(&["second", "third"]));
    rig.does("first", Undo);
    assert_eq!(rig.end(), RestoreOutcome::Undone);
    assert_eq!(waiting(&rig), none);
}

#[test]
fn a_forced_stop_takes_back_at_most_the_interrupted_exchange() {
    let mut rig = Rig::new(&[copy("first"), copy("second")]);
    rig.does_all(&[("first", Here), ("second", Here)]);
    rig.backup_ready();
    rig.does_all(&[("first", Prepare), ("second", Prepare)]);
    rig.does_all(&[
        ("first", Check),
        ("first", Place),
        ("first", Start),
        ("second", Check),
    ]);
    rig.step("second", Place);
    rig.records.stop(RUN, true, rig.now).unwrap();
    rig.records.stopped_worker_ended().unwrap();
    assert!(matches!(
        rig.records.launch(true, rig.now).unwrap(),
        Launch::Worker(_)
    ));
    rig.drive();
    let recovery = rig.step("second", Undo);
    assert!(!rig.records.at_work(RUN, recovery.opening).unwrap().1);
    rig.close(recovery.opening, RestoreDoneResult::Done)
        .unwrap();
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
    assert_eq!(rig.records.runs[RUN].placed, ["first"]);

    // The person's explicit undo can be stopped too. A second unresponsive
    // worker must not leave the module unheld or start a third attempt.
    rig.take_back();
    rig.step("first", Undo);
    rig.records.stop(RUN, true, rig.now).unwrap();
    rig.records.stopped_worker_ended().unwrap();
    assert!(matches!(
        rig.records.launch(true, rig.now).unwrap(),
        Launch::Worker(_)
    ));
    rig.drive();
    rig.step("first", Undo);
    rig.records.stopped_worker_ended().unwrap();
    assert!(matches!(
        rig.records.launch(true, rig.now).unwrap(),
        Launch::Stopped(_)
    ));
    assert_eq!(rig.held(), names(&["first", "second"]));
    assert_eq!(rig.status().can, [RestoreAction::Undo]);
}

#[test]
fn a_forced_stop_during_start_does_not_take_back_complete_data() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check), ("example", Place)]);
    rig.step("example", Start);
    rig.records.stop(RUN, true, rig.now).unwrap();
    rig.records.stopped_worker_ended().unwrap();
    assert!(matches!(
        rig.records.launch(true, rig.now).unwrap(),
        Launch::Stopped(_)
    ));
    assert!(rig.held().is_empty());
    assert!(rig.status().changed);
    rig.resume();
    let Next::Step { step, start } = rig.next() else {
        panic!("expected a start check")
    };
    assert_eq!(step.step.phase, Start);
    assert!(start.is_none(), "the module is already running");
}

#[test]
fn waiting_for_vault_does_not_spend_the_restore_worker_budget() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    let openings = rig.records.runs[RUN].openings;
    for _ in 0..10 {
        assert!(matches!(
            rig.records.launch(true, rig.now).unwrap(),
            Launch::Worker(_)
        ));
        assert!(rig.records.waiting_for_vault(RUN, true).unwrap());
    }
    assert_eq!(rig.records.runs[RUN].openings, openings);
    assert!(rig.records.runs[RUN].open.is_none());
    rig.does("example", Prepare);
    assert!(rig.records.waiting_for_vault(RUN, true).unwrap());
    rig.does("example", Check);
    assert!(rig.records.waiting_for_vault(RUN, true).unwrap());
    rig.does("example", Place);
    assert!(rig.records.waiting_for_vault(RUN, true).unwrap());
    rig.does("example", Start);
    assert!(!rig.records.waiting_for_vault(RUN, true).unwrap());
}

#[test]
fn a_short_journal_is_remembered_even_when_the_next_worker_reports_more_rows() {
    let mut rig = Rig::new(&[copy("example")]);
    let step = rig.step("example", Here);
    rig.records
        .done(
            RestoreDoneRequest::new(RUN.into(), step.opening, RestoreDoneResult::Done)
                .with_journal_rows(17),
            rig.now,
        )
        .unwrap();
    rig.records.drive(RUN, 6).unwrap();
    assert!(rig.records.drive_reply(RUN).unwrap().record_lost);
    let bytes = serde_json::to_vec(&rig.records).unwrap();
    let mut restarted: Records = serde_json::from_slice(&bytes).unwrap();
    restarted.drive(RUN, 18).unwrap();
    assert!(restarted.drive_reply(RUN).unwrap().record_lost);
}

#[test]
fn review_says_what_is_set_aside_and_counts_unreadable_saved_keys() {
    let mut plan = plan(&[copy("example")], json!({}));
    plan.modules[0].comes_back =
        serde_json::from_value(json!([{"what":"credentials","count":38,"unreadable":3}])).unwrap();
    let facts = facts_for_presentation(&plan);
    let question = super::question(&plan, &facts, Some(1_735_689_600_000));
    assert!(question.contains(subc_control::restore::SET_ASIDE_NOTICE));
    assert!(question.contains("After this, the restore of "));
    assert!(question.ends_with(" can no longer be taken back."));
    let review = super::review_sections(&plan, &facts);
    assert!(review
        .iter()
        .flat_map(|section| &section.entries)
        .any(|entry| entry.detail.as_deref() == Some("38 saved keys, and 3 that can't be read")));
}

fn staged_opening(phase: Phase) -> (Rig, Records, RestoreOpenStep) {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check)]);
    if phase == Undo {
        rig.does_all(&[("example", Place), ("example", Start)]);
        assert_eq!(rig.end(), RestoreOutcome::Done);
        rig.take_back();
    }
    let previous = rig.records.clone();
    let step = rig.step("example", phase);
    rig.records.stage_new_marker(&previous);
    assert!(rig.records.marker_pending());
    (rig, previous, step)
}

fn reload(records: &Records) -> Records {
    serde_json::from_slice(&serde_json::to_vec(records).unwrap()).unwrap()
}

#[test]
fn a_cut_after_sealing_an_opening_before_its_marker_can_finish_opening() {
    for phase in [Place, Undo] {
        let (mut rig, _, step) = staged_opening(phase);
        rig.records = reload(&rig.records);
        let service = super::Service::new(rig.records.clone(), Some(rig.scratch.to_path_buf()));
        assert!(rig
            .records
            .lookup(RUN, Some("example"))
            .unwrap()
            .step
            .is_none());
        assert!(rig.status().step.is_none());
        rig.drive();
        service.write_restore_marker(&rig.records).unwrap();
        rig.records.confirm_marker();
        assert_eq!(rig.step("example", phase).opening, step.opening);
    }
}

#[test]
fn a_cut_after_syncing_the_marker_but_before_its_seal_leaves_the_opening_private() {
    for phase in [Place, Undo] {
        let (mut rig, _, step) = staged_opening(phase);
        let root = Some(rig.scratch.to_path_buf());
        let service = super::Service::new(rig.records.clone(), root.clone());
        service.write_restore_marker(&rig.records).unwrap();
        drop(service);
        rig.records = reload(&rig.records);
        let service = super::Service::new(rig.records.clone(), root);
        assert!(service.orphan("example").is_none());
        assert!(rig
            .records
            .lookup(RUN, Some("example"))
            .unwrap()
            .step
            .is_none());
        service.write_restore_marker(&rig.records).unwrap();
        rig.records.confirm_marker();
        assert_eq!(rig.step("example", phase).opening, step.opening);
    }
}

#[test]
fn a_cut_after_the_marker_seal_leaves_the_opening_known() {
    for phase in [Place, Undo] {
        let (mut rig, _, step) = staged_opening(phase);
        let root = Some(rig.scratch.to_path_buf());
        let service = super::Service::new(rig.records.clone(), root.clone());
        service.write_restore_marker(&rig.records).unwrap();
        rig.records.confirm_marker();
        let service = super::Service::new(reload(&rig.records), root);
        assert!(service.orphan("example").is_none());
        assert_eq!(
            rig.records
                .lookup(RUN, Some("example"))
                .unwrap()
                .step
                .unwrap()
                .phase,
            phase
        );
        assert_eq!(rig.step("example", phase).opening, step.opening);
    }
}

#[test]
fn a_cut_after_sealing_done_before_removing_the_marker_clears_a_closed_marker() {
    for phase in [Place, Undo] {
        let (mut rig, previous, step) = staged_opening(phase);
        let root = Some(rig.scratch.to_path_buf());
        let service = super::Service::new(rig.records.clone(), root.clone());
        service.write_restore_marker(&rig.records).unwrap();
        rig.records.confirm_marker();
        rig.close(step.opening, RestoreDoneResult::Done).unwrap();
        // The marker is still there until startup reads the sealed completion.
        assert!(super::Service::new(previous.clone(), root.clone())
            .orphan("example")
            .is_some());
        let _restart = super::Service::new(reload(&rig.records), root.clone());
        assert!(super::Service::new(previous, root)
            .orphan("example")
            .is_none());
    }
}

#[test]
fn a_cut_after_removing_the_marker_does_not_leave_an_orphan() {
    for phase in [Place, Undo] {
        let (mut rig, previous, step) = staged_opening(phase);
        let root = Some(rig.scratch.to_path_buf());
        let service = super::Service::new(rig.records.clone(), root.clone());
        service.write_restore_marker(&rig.records).unwrap();
        rig.records.confirm_marker();
        rig.close(step.opening, RestoreDoneResult::Done).unwrap();
        service.publish(rig.records.clone());
        assert!(super::Service::new(previous, root)
            .orphan("example")
            .is_none());
    }
}

#[test]
fn without_a_settings_record_only_the_list_of_unfinished_restores_stops_an_update() {
    let blocks = |root: &std::path::Path| {
        let body = super::without_records(Some(root.to_path_buf())).body();
        assert_eq!(body.code, "restore_unavailable");
        body.detail.unwrap()["blocks_update"].as_bool().unwrap()
    };
    let (rig, _, _) = staged_opening(Place);
    let root = rig.scratch.to_path_buf();
    assert!(!blocks(&root));
    super::Service::new(rig.records.clone(), Some(root.clone()))
        .write_restore_marker(&rig.records)
        .unwrap();
    assert!(blocks(&root));
    let restores = super::paths::restores(&root).unwrap();
    std::fs::write(restores.join("unfinished.json"), "{").unwrap();
    assert!(blocks(&root));
}

#[test]
fn a_damaged_list_of_unfinished_restores_stops_restores_but_no_module() {
    let (rig, previous, _) = staged_opening(Place);
    let root = rig.scratch.to_path_buf();
    super::Service::new(rig.records.clone(), Some(root.clone()))
        .write_restore_marker(&rig.records)
        .unwrap();
    let list = super::paths::restores(&root)
        .unwrap()
        .join("unfinished.json");
    std::fs::write(&list, "{").unwrap();
    let service = super::Service::new(previous.clone(), Some(root));
    assert!(service.orphan("example").is_none());
    assert!(!service.fence_blocks_update());
    let refused = service
        .guard_new_restore_marker(&previous, &rig.records)
        .unwrap_err()
        .body();
    assert!(refused.message.contains("unfinished.json"));
}

#[test]
fn rolling_back_settings_to_before_the_exchange_does_not_adopt_its_marker() {
    for phase in [Place, Undo] {
        let (mut rig, previous, _) = staged_opening(phase);
        let root = Some(rig.scratch.to_path_buf());
        let service = super::Service::new(rig.records.clone(), root.clone());
        service.write_restore_marker(&rig.records).unwrap();
        rig.records.confirm_marker();
        let service = super::Service::new(reload(&previous), root);
        assert!(service.orphan("example").is_some());
        assert_eq!(
            service
                .guard_new_restore_marker(&previous, &rig.records)
                .unwrap_err()
                .body()
                .code,
            super::unfinished::LOST
        );
    }
}

#[test]
fn a_run_with_a_half_done_module_can_only_be_taken_back_after_a_week() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check), ("example", Place)]);
    rig.stop();
    let refused = rig.records.dismiss(RUN, rig.now).unwrap_err().body();
    assert_eq!(refused.code, "dismiss_not_allowed");
    let expiry = rig.records.runs[RUN].expires_at_ms();
    for day in 1..=6 {
        rig.records.expire(rig.now + day * DAY).unwrap();
    }
    rig.records.expire(expiry - 1).unwrap();
    assert_eq!(rig.status().state, RestoreStatusState::Stopped);
    rig.records.expire(expiry).unwrap();
    assert_eq!(rig.status().state, RestoreStatusState::Expired);
    let state = rig.records.lookup(RUN, None).unwrap().state;
    assert_eq!(state, RunState::Expired);
    assert!(rig.records.resume(RUN, rig.scratch.path()).is_err());
    // Put away, it would leave a module that can't start and that nothing repairs.
    assert!(rig.records.holds("example"));
    assert_eq!(rig.status().can, [RestoreAction::Undo]);
    let refused = rig.records.dismiss(RUN, expiry).unwrap_err().body();
    assert_eq!(refused.code, "dismiss_not_allowed");
    rig.take_back();
    rig.does("example", Undo);
    assert_eq!(rig.end(), RestoreOutcome::Undone);
    assert_eq!(rig.started, names(&["example"]));
}

#[test]
fn a_run_that_a_person_left_can_be_put_away() {
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    rig.stop();
    assert!(rig.held().is_empty());
    let expiry = rig.records.runs[RUN].expires_at_ms();
    for day in 1..=7 {
        rig.records.expire(rig.now + day * DAY).unwrap();
    }
    assert_eq!(rig.status().state, RestoreStatusState::Expired);
    rig.records.dismiss(RUN, expiry).unwrap();
    // Asked once more, it's still put away.
    assert_eq!(
        rig.records.dismiss(RUN, expiry).unwrap(),
        Release::default()
    );
}

#[test]
fn a_worker_that_never_finishes_a_step_is_started_three_times() {
    let mut rig = Rig::new(&[copy("example")]);
    let launch = |rig: &mut Rig, wanted| rig.records.launch(wanted, rig.now).unwrap();
    assert!(matches!(launch(&mut rig, false), Launch::Nothing));
    for _ in 0..2 {
        assert!(matches!(launch(&mut rig, true), Launch::Worker(_)));
    }
    rig.does("example", Here);
    for _ in 0..3 {
        assert!(matches!(launch(&mut rig, true), Launch::Worker(_)));
        rig.drive();
    }
    let Launch::Stopped(release) = launch(&mut rig, true) else {
        panic!("a fourth worker was started");
    };
    assert_eq!(release.start, names(&["example"]));
    assert_eq!(rig.status().causes[0].code, "continue_no_progress");
}

#[test]
fn a_module_that_does_not_stop_ends_the_run() {
    let mut rig = Rig::new(&[copy("example")]);
    let root = rig.scratch.path().to_owned();
    let mut next = || rig.records.next(RUN, &root, |_| None, 1).unwrap();
    assert!(matches!(next(), Next::Hold));
    rig.records.hold(RUN, &rig.installed, &rig.enabled).unwrap();
    rig.records.modules_stopped(RUN, false).unwrap();
    assert_eq!(rig.end(), RestoreOutcome::Stopped);
    assert_eq!(rig.status().causes[0].code, "module_not_stopped");
    assert_eq!(rig.started, names(&["example"]));
}

#[test]
fn removal_participant_reads_only_the_removal_step_without_a_plan_row() {
    let lost = json!({"lost": {"machine_id": "old-machine", "name": "Fern Study",
        "account_device": "b".repeat(64)}});
    let mut rig = Rig::with(&[copy("example")], lost);
    rig.does("example", Here);
    rig.backup_ready();
    let open = rig.step(STEP_REMOVE_LOST, Place);
    let reply = rig.records.lookup(RUN, Some("entorhinal")).unwrap();
    assert!(reply.verify_step_for(RUN, STEP_REMOVE_LOST).is_ok());
    rig.close(open.opening, RestoreDoneResult::Done).unwrap();
    rig.step("example", Prepare);
    let refused = rig.records.lookup(RUN, Some("entorhinal")).unwrap_err();
    assert_eq!(refused.body().code, "not_in_plan");
}

#[test]
fn restore_repairs_status_names_an_unanswered_start_only_while_open() {
    let mut rig = Rig::new(&[copy("entorhinal")]);
    rig.does("entorhinal", Here);
    rig.backup_ready();
    rig.does_all(&[
        ("entorhinal", Prepare),
        ("entorhinal", Check),
        ("entorhinal", Place),
    ]);
    let open = rig.step("entorhinal", Start);
    let live = Live {
        waiting_for_start: Some((RUN.into(), open.opening)),
        ..Live::default()
    };
    assert_eq!(
        rig.records
            .status(&live)
            .unwrap()
            .status
            .run
            .unwrap()
            .summary
            .as_deref(),
        Some("Fonsos and Projects hasn't answered yet. CortexKit waits up to five minutes.")
    );
    // A notice about an earlier opening of a step says nothing about this one.
    let earlier = Live {
        waiting_for_start: Some((RUN.into(), open.opening - 1)),
        ..Live::default()
    };
    let status = rig.records.status(&earlier).unwrap().status;
    assert_eq!(status.run.unwrap().summary, None);
    assert_eq!(
        rig.records
            .status(&Live::default())
            .unwrap()
            .status
            .run
            .unwrap()
            .summary,
        None
    );
    rig.close(open.opening, RestoreDoneResult::Done).unwrap();
    assert_eq!(
        rig.records
            .status(&live)
            .unwrap()
            .status
            .run
            .unwrap()
            .summary,
        None
    );
}

#[test]
fn tasks_of_a_module_leave_with_its_data() {
    let mut rig = Rig::new(&[copy("example")]);
    let row = |id: &str, module: &str| {
        serde_json::from_value(json!({"id":id, "module":module, "code":"switch_on",
            "group":"settings", "values":{}, "done":false}))
        .unwrap()
    };
    rig.does("example", Here);
    rig.backup_ready();
    rig.does_all(&[("example", Prepare), ("example", Check), ("example", Place)]);
    let rows = vec![row("a", "example"), row("b", "ck")];
    rig.records
        .add_todo(
            RUN.into(),
            rows,
            BTreeMap::from([
                ("a".into(), "Turn on\nthe extra setting.".into()),
                ("b".into(), "Review the other setting.".into()),
                ("unknown".into(), "This sentence has no row.".into()),
            ]),
        )
        .unwrap();
    let restored: super::Records =
        serde_json::from_value(serde_json::to_value(&rig.records).unwrap()).unwrap();
    assert_eq!(
        restored.sentences(None).todo,
        BTreeMap::from([
            ("a".into(), "Turn on the extra setting.".into()),
            ("b".into(), "Review the other setting.".into()),
        ])
    );
    let stranger = rig
        .records
        .add_todo(RUN.into(), vec![row("c", "stranger")], BTreeMap::new());
    assert_eq!(stranger.unwrap_err().body().code, "invalid_todo");
    let open = rig.step("example", Start);
    rig.refuse(open.opening, "example_refused");
    rig.does("example", Undo);
    let left: Vec<_> = rig.records.todo.as_ref().unwrap().rows.iter().collect();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].module, "ck");
    assert_eq!(
        rig.records.sentences(None).todo,
        BTreeMap::from([("b".into(), "Review the other setting.".into())])
    );
}

#[test]
fn a_new_restore_puts_the_earlier_to_do_list_away() {
    let rows = [copy("example")];
    let mut rig = Rig::new(&rows);
    let row = |id: &str| {
        serde_json::from_value(json!({"id":id, "module":"ck", "code":"switch_on",
            "group":"settings", "values":{}, "done":false}))
        .unwrap()
    };
    rig.records
        .add_todo(RUN.into(), vec![row("old")], BTreeMap::new())
        .unwrap();
    rig.stop();
    rig.begin(LATER, &plan(&rows, json!({}))).unwrap();
    let shown = |rig: &Rig| rig.records.status(&Live::default()).unwrap().status.todo;
    assert_eq!(shown(&rig), None);
    rig.records
        .add_todo(LATER.into(), vec![row("new")], BTreeMap::new())
        .unwrap();
    let todo = shown(&rig).unwrap();
    assert_eq!(todo.run, LATER);
    let ids: Vec<_> = todo.rows.iter().map(|row| &row.id).collect();
    assert_eq!(ids, ["new"]);
}

#[test]
fn a_module_marks_only_its_own_rows() {
    let rows = [copy("example"), copy("other")];
    let mut rig = Rig::new(&rows);
    let row = |id: &str, module: &str, code: &str| {
        serde_json::from_value(json!({"id":id, "module":module, "code":code,
            "group":"settings", "values":{}, "done":false}))
        .unwrap()
    };
    let list = vec![
        row("1", "example", "switch_on"),
        row("2", "example", "look_through"),
        row("3", "other", "switch_on"),
    ];
    rig.records
        .add_todo(RUN.into(), list, BTreeMap::new())
        .unwrap();
    rig.records
        .mark_own_todo("example", RUN, "switch_on", true)
        .unwrap();
    let list = rig.records.todo.as_ref().unwrap();
    let done: Vec<_> = list.rows.iter().map(|row| row.done).collect();
    assert_eq!(done, [true, false, false]);
    // Another module's code, and a late try for another run.
    for (run, code) in [(RUN, "look_through"), (LATER, "switch_on")] {
        let missing = rig.records.mark_own_todo("other", run, code, true);
        assert_eq!(missing.unwrap_err().body().code, "run_unknown");
    }
}

#[test]
fn unsigned_secret_prefixes_are_refused() {
    let rows = [("example", json!({"how": "command", "secrets": ["sample."]}))];
    let installed = released(&rows);
    let mut plan = plan(&[("example", json!({"how": "command"}))], json!({}));
    plan.secrets
        .insert("example".into(), vec!["sample.".into()]);
    assert!(super::validate_plan(&plan, &installed).is_ok());
    plan.secrets.insert("example".into(), vec!["other.".into()]);
    let refusal = super::validate_plan(&plan, &installed).unwrap_err();
    assert_eq!(refusal.body().code, "plan_not_genuine");
}

fn facts_for_presentation(plan: &Plan) -> super::seen::Facts {
    super::seen::Facts {
        backup: plan.backup.clone(),
        source: subc_control::restore::RestoreSourceReply::new(
            plan.this_computer,
            plan.lost.clone(),
            plan.joined,
        ),
    }
}

#[test]
fn restore_question_and_review_count_distinct_ids_and_keep_unnamed_remainders() {
    let rows = [
        (
            "example",
            json!({"how": "copy", "lost_here": [
            {"what":"fonsos", "ids":["otter"], "names":["Otter"]}]}),
        ),
        (
            "entorhinal",
            json!({"how": "command", "lost_here": [
                {"what":"fonsos", "ids":["otter", "owl"], "names":["Otter", "Owl"]}]}),
        ),
        (
            "prefrontal",
            json!({"how": "running", "lost_here": [
            {"what":"fonsos", "ids":["otter", "puffin"], "names":["Otter", "Puffin"]},
            {"what":"profiles", "ids":["otter"]}]}),
        ),
    ];
    let mut plan = plan(&rows, json!({}));
    let facts = facts_for_presentation(&plan);
    let question = super::question(&plan, &facts, None);
    assert!(
        question.contains("This is deleted here: 3 Fonsos, 1 profile."),
        "{question}"
    );
    let sections = super::review_sections(&plan, &facts);
    let shown: Vec<_> = sections
        .last()
        .unwrap()
        .entries
        .iter()
        .map(|entry| (entry.label.as_str(), entry.detail.as_deref().unwrap()))
        .collect();
    assert_eq!(
        shown,
        [
            (
                "Otter",
                "Fonso, example, Fonsos and Projects and Agent Coordination"
            ),
            ("Owl", "Fonso, Fonsos and Projects"),
            ("Puffin", "Fonso, Agent Coordination"),
            ("otter", "profile, Agent Coordination"),
        ]
    );
    let ids = (0..202).map(|i| format!("profile_{i:03}")).collect();
    plan.modules[1]
        .lost_here
        .push(subc_control::restore::plan::LostHere::from_all("profiles", ids, None).unwrap());
    let question = super::question(&plan, &facts, None);
    assert!(
        question.contains("This is deleted here: 3 Fonsos, 203 profiles."),
        "{question}"
    );
    assert!(super::review_sections(&plan, &facts)
        .last()
        .unwrap()
        .entries
        .iter()
        .any(|entry| entry.label == "2 profiles more"
            && entry.detail.as_deref() == Some("Fonsos and Projects")));
}

#[test]
fn the_question_tells_two_backups_of_one_name_apart() {
    let question = |made_at_ms: u64| {
        let mut plan = plan(
            &[(
                "example",
                json!({"how": "copy", "lost_here": [
                    {"what": "fonsos", "ids": ["fon_1", "fon_2"], "names": ["Juniper", "Fern"]},
                    {"what": "profiles", "ids": ["p_1"]}]}),
            )],
            json!({"lost": {"machine_id": "old-machine", "name": "Study",
                "account_device": "b".repeat(64)}}),
        );
        plan.backup.made_at_ms = made_at_ms;
        let facts = facts_for_presentation(&plan);
        (
            super::question(&plan, &facts, None),
            super::review_sections(&plan, &facts),
        )
    };
    let (first, review) = question(1_735_689_600_000);
    assert_ne!(first, question(1_735_776_000_000).0);
    assert!(first.starts_with("Bring back the backup of Study from "));
    assert!(first.contains(":00, onto this computer? 1 part comes back. Study leaves your account"));
    assert!(
        first.contains("This is deleted here: 2 Fonsos, 1 profile."),
        "{first}"
    );
    let shown: Vec<_> = review
        .iter()
        .flat_map(|section| &section.entries)
        .map(|entry| (entry.label.as_str(), entry.detail.as_deref().unwrap()))
        .collect();
    assert_eq!(
        shown,
        [
            ("Backup", "sample-b"),
            ("Made on", &super::plan::local_time(1_735_689_600_000)),
            ("Computer", "Study"),
            ("Leaves your account", "bbbbbbbb"),
            ("Juniper", "Fonso, example"),
            ("Fern", "Fonso, example"),
            ("p_1", "profile, example"),
        ]
    );
}

#[test]
fn a_backup_of_this_computer_does_not_call_everything_newer_deleted() {
    let plan = plan(
        &[(
            "example",
            json!({"how": "copy", "lost_here": [{"what": "chats", "count": 2, "ids": ["chat-1", "chat-2"]}]}),
        )],
        json!({"this_computer": true}),
    );
    let mut facts = facts_for_presentation(&plan);
    let heading = |facts: &_| {
        super::review_sections(&plan, facts)
            .pop()
            .unwrap()
            .heading
            .to_string()
    };
    facts.source.this_computer = false;
    assert!(super::question(&plan, &facts, None).contains(" This is deleted here: 2 chats. "));
    assert_eq!(heading(&facts), "Deleted on this computer");
    facts.source.this_computer = true;
    let question = super::question(&plan, &facts, None);
    assert!(
        question.contains(
            " This may be newer than the backup, and goes back to how it was or is deleted: 2 chats. "
        ),
        "{question}"
    );
    assert_eq!(
        heading(&facts),
        "May be newer than the backup: back to how it was, or deleted"
    );
}

#[test]
fn restore_words_for_the_question_review_and_audit_use_only_confirmed_computer_facts() {
    use subc_control::restore::RestoreSourceReply;

    let mut plan = plan(
        &[],
        json!({"lost":{"name":"Unconfirmed computer", "machine_id":"old-machine",
        "account_device":"9".repeat(64)}}),
    );
    let mut facts = facts_for_presentation(&plan);
    let mut trusted = plan.lost.clone().unwrap();
    trusted.name = "Study".into();
    trusted.account_device = Some("b".repeat(64));
    let when = super::plan::local_time(facts.backup.made_at_ms);
    plan.backup.made_at_ms += 900_000;
    for (facts_reply, question_prefix, name) in [
        (
            RestoreSourceReply::new(false, Some(trusted), false),
            format!("Bring back the backup of Study from {when}, onto this computer?"),
            Some("Study"),
        ),
        (
            RestoreSourceReply::new(false, None, false),
            format!("Bring back the backup of {when}, onto this computer?"),
            None,
        ),
        (
            RestoreSourceReply::new(true, None, false),
            format!("Bring back this computer from its backup of {when}?"),
            None,
        ),
    ] {
        facts.source = facts_reply;
        let question = super::question(&plan, &facts, None);
        let review = serde_json::to_string(&super::review_sections(&plan, &facts)).unwrap();
        let record = super::confirmation_record(&facts);
        assert!(question.starts_with(&question_prefix), "{question}");
        for text in [&question, &review, &record] {
            assert!(!text.contains("Unconfirmed computer"));
            assert!(!text.contains("99999999"));
            assert!(text.contains(&when));
            assert_eq!(text.contains("Study"), name.is_some());
        }
        assert_eq!(record.contains(&"b".repeat(64)), name.is_some());
        assert_eq!(review.contains("Leaves your account"), name.is_some());
    }
}

#[test]
fn an_open_step_and_its_holds_survive_a_restart_of_the_service() {
    let scratch = cortexkit_test_support::ScratchDir::new("restore-sealed-step");
    let root = || StoreRoot::from_service_definition(scratch.join("settings")).unwrap();
    let key = TestStoreKey::default();
    let mut rig = Rig::new(&[copy("example")]);
    let open = rig.step("example", Here);
    let mut store = ConfigStore::open_sealed_for_tests(root(), key.clone());
    store.publish_restores(rig.records.clone()).unwrap();
    drop(store);
    let mut store = ConfigStore::open_sealed_for_tests(root(), key);
    let body = store.body().unwrap();
    assert!(
        !body.stamped,
        "confirming a restore must not turn on settings protection"
    );
    assert!(body.restores == rig.records);
    assert!(body.restores.holds("example"));
    rig.records = body.restores.clone();
    rig.close(open.opening, RestoreDoneResult::Done).unwrap();
}

/// The test below runs this in a process of its own and ends it after the
/// publication, before any reply could have been sent.
#[test]
#[ignore]
fn restore_commit_before_reply_fixture() {
    let Some(path) = std::env::var_os("SUBC_TEST_RESTORE_COMMIT") else {
        return;
    };
    let root = PathBuf::from(path);
    let mut store = ConfigStore::open_digest_only_for_tests(
        StoreRoot::from_service_definition(root.join("settings")).unwrap(),
    );
    let mut rig = Rig::new(&[copy("example")]);
    rig.does("example", Here);
    store.publish_restores(rig.records.clone()).unwrap();
    std::fs::write(root.join("committed"), []).unwrap();
    loop {
        std::thread::park();
    }
}

#[test]
fn restore_done_commit_survives_kill_before_reply() {
    let scratch = cortexkit_test_support::ScratchDir::new("restore-commit-cut");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "restore::tests::restore_commit_before_reply_fixture",
        ])
        .env("SUBC_TEST_RESTORE_COMMIT", scratch.to_path_buf())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let committed = scratch.join("committed");
    while !committed.is_file() && start.elapsed() < std::time::Duration::from_secs(8) {
        assert!(
            child.try_wait().unwrap().is_none(),
            "restore fixture exited before publication"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(committed.is_file());
    let mut store = ConfigStore::open_digest_only_for_tests(
        StoreRoot::from_service_definition(scratch.join("settings")).unwrap(),
    );
    let mut records = store.body().unwrap().restores.clone();
    let reply = records.lookup(RUN, None).unwrap();
    assert!(reply.step.is_none());
    assert_eq!(
        reply.extra["finished"],
        json!([{"module":"example","phase":"here","status":"done","counts":true}])
    );
    let again = RestoreDoneRequest::new(RUN.into(), 1, RestoreDoneResult::Done);
    records.done(again, 99).unwrap();
}

/// A person may keep `~/.local` on another disk. Nothing below CortexKit's own folder
/// may be a link, because the files of a restore would lie wherever it leads.
#[cfg(unix)]
#[test]
fn the_data_folder_may_lie_behind_a_link_and_the_restores_may_not() {
    use std::os::unix::fs::symlink;
    let scratch = cortexkit_test_support::ScratchDir::new("restore-behind-a-link");
    let make = |name: &str| {
        let folder = scratch.join(name);
        subc_os::create_private_directory_exclusive(&folder).unwrap();
        folder
    };
    let disk = make("disk");
    let home = scratch.join("home");
    symlink(&disk, &home).unwrap();
    super::begin_folder(&home).unwrap();
    let folders = Folders::new(&home, RUN).unwrap();
    folders.make().unwrap();
    assert!(folders
        .prepared("example")
        .starts_with(disk.canonicalize().unwrap()));

    let linked = make("linked");
    symlink(&disk, linked.join("restores")).unwrap();
    assert!(super::begin_folder(&linked).is_err());
}
