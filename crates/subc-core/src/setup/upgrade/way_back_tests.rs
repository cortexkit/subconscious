//! An old version comes back only where it finds the data that it knows.

use super::{switched_off_tests::Fixture, *};
use crate::{
    setup::{
        execute_upgrade,
        install_journal::{system::recover_with_module_control, Journal},
        install_lock::WAIT,
        planner::{plan_upgrade, UpgradePlan},
        runtime::{CommandResult, CommandRunner, RuntimePaths},
        test_exec::write_executable,
        upgrade_backup, UpgradeOperation,
    },
    window::Windows,
};
use rusqlite::Connection;
use serde_json::json;
use std::sync::{Arc, Mutex};

/// A start of the module: whether the old program ran, and the format of the
/// data that it found.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::setup) struct Start {
    pub(in crate::setup) old: bool,
    pub(in crate::setup) data: u32,
}

type Starts = Arc<Mutex<Vec<Start>>>;

/// The service of the other fixture, which also notes each start. The old
/// program saves something when it is told to stop. The new one, at its first
/// start, brings the data to its format and then ends. With a file `works` in the
/// root it goes on running. With `cut-off`, `ck` ends with the next stop.
struct Watching {
    service: Box<dyn CommandRunner>,
    root: PathBuf,
    starts: Starts,
}

impl CommandRunner for Watching {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        let called = switched_off_tests::without_connection(args);
        let data = self.root.join("data/cortexkit/aft");
        let old = fs::read(self.root.join("bin/ck-aft")).unwrap() == switched_off_tests::OLD;
        let restarts = called == ["module", "restart", "aft"];
        if restarts || called == ["module", "start", "aft"] {
            let found = format(&data.join("state.db"));
            self.starts.lock().unwrap().push(Start { old, data: found });
            if !old && found == 1 {
                bring_data_forward(&self.root);
                if self.root.join("works").exists() {
                    fs::write(self.root.join("aft"), "new").unwrap();
                    return Ok(CommandResult {
                        success: true,
                        ..Default::default()
                    });
                }
                fs::write(self.root.join("aft"), "broken").unwrap();
                return Ok(CommandResult {
                    stderr: "it ended".into(),
                    ..Default::default()
                });
            }
        }
        if called == ["module", "stop", "aft"] && old {
            if self.root.join("never-ends").exists() {
                fs::write(self.root.join("aft"), "draining").unwrap();
                return Ok(CommandResult {
                    success: true,
                    ..Default::default()
                });
            }
            if data.join("state.db").exists() {
                note(&data.join("state.db"), "when it was stopped");
            }
        }
        if called == ["module", "stop", "aft"] && self.root.join("cut-off").exists() {
            self.service.run(program, args)?;
            return Err("ck was cut off".into());
        }
        if restarts {
            fs::write(self.root.join("aft"), "new").unwrap();
            return Ok(CommandResult {
                success: true,
                ..Default::default()
            });
        }
        self.service.run(program, args)
    }
}

/// What the new program does to the data at its first start.
fn bring_data_forward(root: &Path) {
    let data = root.join("data/cortexkit/aft");
    for name in ["state.db", "fresh.db"] {
        fs::copy(root.join("updated.db"), data.join(name)).unwrap();
    }
}

/// The new program runs although the update hasn't started it: the service does
/// that when the old process ends by itself, and a person can do it as well.
fn starts_by_itself(root: &Path) {
    bring_data_forward(root);
    fs::write(root.join("aft"), "new").unwrap();
}

pub(in crate::setup) fn format(database: &Path) -> u32 {
    if !database.exists() {
        return 0;
    }
    Connection::open(database)
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap()
}

fn create(database: &Path, format: u32) {
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    Connection::open(database)
        .unwrap()
        .execute_batch(&format!(
            "PRAGMA user_version = {format}; CREATE TABLE notes (value TEXT);"
        ))
        .unwrap();
}

fn note(database: &Path, value: &str) {
    Connection::open(database)
        .unwrap()
        .execute("INSERT INTO notes VALUES (?1)", [value])
        .unwrap();
}

fn notes(database: &Path) -> Vec<String> {
    let database = Connection::open(database).unwrap();
    let mut rows = database.prepare("SELECT value FROM notes").unwrap();
    let notes = rows.query_map([], |row| row.get(0)).unwrap();
    notes.collect::<Result<_, _>>().unwrap()
}

/// How the update keeps the data from before it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::setup) enum Keeps {
    Backup,
    NoBackup,
    /// Not even a record of the update is written, as in the full-screen `ck`.
    Nothing,
}

/// A module that runs, and an update of it whose new version brings the data to
/// format 2, makes one more database and then fails.
pub(in crate::setup) struct World {
    fixture: Fixture,
    starts: Starts,
}

/// What is there after the update, or after `ck` was cut off in it.
pub(in crate::setup) struct After {
    root: cortexkit_test_support::ScratchDir,
    ck: PathBuf,
    paths: RuntimePaths,
    starts: Starts,
}

impl World {
    pub(in crate::setup) fn new() -> Self {
        let mut fixture = Fixture::new("running");
        let root = fixture.root.path().to_owned();
        let data = root.join("data/cortexkit/aft");
        create(&data.join("state.db"), 1);
        note(&data.join("state.db"), "before the update");
        create(&root.join("updated.db"), 2);
        let backend = &mut fixture.backend;
        // Without a copy to take, the update restarts the module.
        write_executable(
            &backend.executable,
            format!(
                r#"#!/bin/sh
[ "$*" = "--json module restart aft" ] || exit 2
cd '{}' || exit 1
cp updated.db data/cortexkit/aft/state.db
cp updated.db data/cortexkit/aft/fresh.db
echo broken > aft
echo '{{"schema":"ck.error/v1","code":"target_unavailable","message":"it ended"}}'
exit 1
"#,
                root.display()
            )
            .as_bytes(),
        );
        backend.assets = ReleaseUpgradeAssetFetcher::from_index(
            serde_json::from_value(json!({
                "schema": 1, "channel": "alpha", "generated_at_ms": 0,
                "components": {"aft": {
                    "release": "v0.2.0", "version": "0.2.0",
                    "stores": {"state.db": 2, "fresh.db": 1},
                }},
            }))
            .unwrap(),
        );
        backend
            .inventory
            .update_owned_field(
                "managed-binary",
                &root.join("bin/ck-aft"),
                "stores",
                Some(json!({"state.db": 1})),
            )
            .unwrap();
        let starts = Starts::default();
        backend.runner = Box::new(Watching {
            service: switched_off_tests::service(&root),
            root,
            starts: starts.clone(),
        });
        Self { fixture, starts }
    }

    fn plan(&self) -> UpgradePlan {
        let mut observed = self.fixture.observed();
        observed.roster = vec![self.fixture.aft];
        let mut plan = plan_upgrade(&observed);
        plan.operations
            .retain(|op| !matches!(op, UpgradeOperation::DownloadAndVerify { .. }));
        plan
    }

    pub(in crate::setup) fn update(
        self,
        keeps: Keeps,
        execute: impl FnOnce(&UpgradePlan, SystemUpgradeBackend),
    ) -> After {
        let plan = self.plan();
        let Fixture {
            root, mut backend, ..
        } = self.fixture;
        let after = After {
            ck: backend.executable.clone(),
            paths: backend.runtime_paths().unwrap(),
            starts: self.starts,
            root,
        };
        // `ck` holds the install lock for the whole update.
        backend.rollback.holds_lock = true;
        let targets: Vec<_> = backend.targets.values().cloned().collect();
        let backup = upgrade_backup::plan_backup_at(
            after.root.path().to_owned(),
            &backend.inventory,
            &plan,
            &targets,
            &backend.assets.signed_index().index,
            None,
            false,
        )
        .unwrap();
        backend.set_data_changes(&backup, keeps == Keeps::Backup);
        if keeps == Keeps::Nothing {
            execute(&plan, backend);
        } else {
            backup
                .apply(None, keeps == Keeps::Backup, || execute(&plan, backend))
                .unwrap();
        }
        after
    }
}

impl After {
    pub(in crate::setup) fn data(&self, name: &str) -> PathBuf {
        self.root.join("data/cortexkit/aft").join(name)
    }

    pub(in crate::setup) fn starts(&self) -> Vec<Start> {
        self.starts.lock().unwrap().clone()
    }

    pub(in crate::setup) fn has_old_program(&self) -> bool {
        fs::read(self.root.join("bin/ck-aft")).unwrap() == switched_off_tests::OLD
    }

    /// The folder of the only update that was written down.
    fn record(&self) -> Option<PathBuf> {
        let mut folders = fs::read_dir(self.root.join("windows"))
            .ok()?
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir());
        let record = folders.next();
        assert_eq!(folders.next(), None);
        record
    }

    /// What the next command does first after this one was cut off.
    pub(in crate::setup) fn recover(&self) {
        self.try_to_recover().unwrap();
        assert!(!self.is_unfinished());
    }

    fn is_unfinished(&self) -> bool {
        Journal::exists(&self.root.join("installer-manifest.json")).unwrap()
    }

    fn try_to_recover(&self) -> Result<(), String> {
        if let Some(folder) = self.record() {
            let mut metadata = crate::window::update::UpdateMetadata::read(&folder)
                .unwrap()
                .unwrap();
            // The process of this test is still there. With another start time,
            // the one that wrote the record counts as ended.
            metadata.owner.as_mut().unwrap().start_time += 1;
            metadata.write(&folder).unwrap();
        }
        let manifest = self.root.join("installer-manifest.json");
        let _hold = InstallHold::take(&manifest, "upgrade test recovery", WAIT).unwrap();
        let mut service = Watching {
            service: switched_off_tests::service(self.root.path()),
            root: self.root.path().to_owned(),
            starts: self.starts.clone(),
        };
        upgrade_backup::recover(self.root.path(), || {
            recover_with_module_control(
                &manifest,
                &self.ck,
                || None,
                &self.paths,
                &mut service,
                None,
                None,
            )
            .map(drop)
        })
        .map(drop)
    }

    fn state(&self) -> String {
        fs::read_to_string(self.root.join("aft")).unwrap()
    }
}

const NEW_THEN_OLD: [Start; 2] = [
    Start {
        old: false,
        data: 1,
    },
    Start { old: true, data: 1 },
];

/// The path of an app's update, which decides alone.
fn unattended(plan: &UpgradePlan, mut backend: SystemUpgradeBackend) {
    backend.set_unattended();
    let (result, _) = crate::setup::wizard::execute_reported(plan, backend, &mut |_| ());
    let failure = result.unwrap_err();
    assert_eq!(failure.stage, "restart-initiation", "{failure}");
}

#[test]
fn the_old_version_starts_again_on_the_data_from_before_the_update() {
    let after = World::new().update(Keeps::Backup, unattended);
    assert!(after.has_old_program());
    assert_eq!(after.starts(), NEW_THEN_OLD);
    assert_eq!(
        notes(&after.data("state.db")),
        ["before the update", "when it was stopped"]
    );
}

/// The old version works until its turn comes. What it saves by then, also in a
/// database that the backup didn't find, is there after a rollback.
#[test]
fn what_the_old_version_saves_during_the_update_survives_a_rollback() {
    let after = World::new().update(Keeps::Backup, |plan, backend| {
        let root = backend.inventory.manifest().parent().unwrap().to_owned();
        let data = root.join("data/cortexkit/aft");
        note(&data.join("state.db"), "during the update");
        create(&data.join("fresh.db"), 1);
        note(&data.join("fresh.db"), "in a new database");
        unattended(plan, backend);
    });
    assert_eq!(after.starts(), NEW_THEN_OLD);
    assert_eq!(
        notes(&after.data("state.db")),
        [
            "before the update",
            "during the update",
            "when it was stopped"
        ]
    );
    assert_eq!(notes(&after.data("fresh.db")), ["in a new database"]);
}

/// `ck` ends after it has stopped the module and before the new version runs.
/// The module isn't switched off by the person, so it comes back.
#[test]
fn a_module_that_a_cut_off_update_had_stopped_runs_again_with_its_data() {
    let after = World::new().update(Keeps::Backup, |_, mut backend| {
        let aft = tests::upgrade_target("ck-aft");
        backend.create_rollback_copy(aft).unwrap();
        backend.replace_destination(aft).unwrap();
    });
    assert_eq!(after.starts(), []);
    after.recover();
    assert!(after.has_old_program());
    assert_eq!(after.starts(), [Start { old: true, data: 1 }]);
    assert_eq!(
        notes(&after.data("state.db")),
        ["before the update", "when it was stopped"]
    );
    // Nothing of the update is left that an undo would put back.
    let windows = Windows::at(after.root.path(), None).unwrap();
    assert!(windows.open_upgrade_updates().unwrap().is_empty());
}

/// A process that doesn't end keeps its old program and its data.
#[test]
fn a_module_that_does_not_end_in_time_is_not_updated() {
    let after = World::new().update(Keeps::Backup, |_, mut backend| {
        let root = backend.inventory.manifest().parent().unwrap().to_owned();
        fs::write(root.join("never-ends"), "").unwrap();
        let aft = tests::upgrade_target("ck-aft");
        backend.create_rollback_copy(aft).unwrap();
        let candidate = backend.prepared[aft.label()].candidate.clone();
        backend.prepare_journal_target(aft, &candidate).unwrap();
        let error = backend
            .stop_module_for_update(aft, Duration::ZERO)
            .unwrap_err();
        assert_eq!(
            error,
            "Agent Foundational Toolkit didn't end in time, so it keeps its old version. Start the update again later."
        );
        backend.close_upgrade_journal(false).unwrap();
    });
    assert!(after.has_old_program());
    // It still ends some time, and the service starts it again then.
    assert_eq!(after.starts(), [Start { old: true, data: 1 }]);
    assert_eq!(notes(&after.data("state.db")), ["before the update"]);
    assert_eq!(after.record(), None);
}

/// The backup knew nothing of the database that is there now. That doesn't say
/// who made it, so the way back keeps it, also when it ends the whole update.
#[test]
fn a_database_that_the_backup_did_not_find_is_set_aside_and_not_deleted() {
    let after = World::new().update(Keeps::Backup, unattended);
    assert!(!after.data("fresh.db").exists());
    let record = after.record().expect("the update keeps what it set aside");
    let kept = fs::read_dir(record.join("aside"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("1/fresh.db"))
        .filter(|path| path.exists())
        .collect::<Vec<_>>();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(format(&kept[0]), 2);
    // Nothing of that update is left to undo.
    let windows = Windows::at(after.root.path(), None).unwrap();
    assert!(windows.open_upgrade_updates().unwrap().is_empty());
}

#[test]
fn without_a_copy_the_new_version_stays_and_the_person_reads_why() {
    for keeps in [Keeps::NoBackup, Keeps::Nothing] {
        let ((), said) = crate::setup::messages::keep(|| {
            let after = World::new().update(keeps, |plan, mut backend| {
                let failure = execute_upgrade(plan, &mut backend).unwrap_err();
                let offer = failure.report.evidence.last().unwrap();
                assert_eq!(offer.stage, "rollback-offer");
                assert!(offer.detail.starts_with("not offered: "), "{offer}");
                assert!(backend.kept_new_because_of_data());
            });
            assert!(!after.has_old_program(), "{keeps:?}");
            assert_eq!(after.starts(), [], "{keeps:?}");
            after.recover();
            assert!(!after.has_old_program(), "{keeps:?}");
            assert_eq!(
                after.starts(),
                [Start {
                    old: false,
                    data: 2
                }],
                "{keeps:?}"
            );
        });
        let why = "Agent Foundational Toolkit keeps its new version, because that one may have changed data that the old version can't use any more. Start the update again.";
        assert!(said.iter().any(|line| line == why), "{said:?}");
    }
}

/// `ck` ends after the new version has changed the data and before it knows
/// whether that version works.
#[test]
fn a_command_that_was_cut_off_starts_no_old_version_on_new_data() {
    for keeps in [Keeps::Backup, Keeps::NoBackup, Keeps::Nothing] {
        let after = World::new().update(keeps, |_, mut backend| {
            let aft = tests::upgrade_target("ck-aft");
            backend.create_rollback_copy(aft).unwrap();
            backend.replace_destination(aft).unwrap();
            backend.warm_execute(aft).unwrap();
            backend.initiate_module_restart(aft).unwrap_err();
        });
        assert_eq!(format(&after.data("state.db")), 2);
        after.recover();
        let goes_back = keeps == Keeps::Backup;
        assert_eq!(after.has_old_program(), goes_back, "{keeps:?}");
        if goes_back {
            assert_eq!(after.starts(), NEW_THEN_OLD);
        } else {
            assert_eq!(
                after.starts(),
                [Start {
                    old: false,
                    data: 2
                }],
                "{keeps:?}"
            );
        }
        // The installation records the version that is there.
        let manifest = after.root.join("installer-manifest.json");
        let inventory = Inventory::load_snapshot(manifest, "linux-x64").unwrap();
        let row = inventory
            .entry_for_path("managed-binary", &after.root.join("bin/ck-aft"))
            .unwrap();
        assert_eq!(
            row["stores"]["state.db"] == json!(2),
            !goes_back,
            "{keeps:?}: {row}"
        );
    }
}

/// A new program that never answers `--version` ends the update of its part, and
/// the old one is back.
#[test]
fn a_new_program_that_hangs_ends_the_update_instead_of_holding_it() {
    components::PLACED_BOUND.set(Some(Duration::from_millis(300)));
    let mut fixture = Fixture::new("running");
    write_executable(
        &fixture.root.join("candidate-workspace-ck-aft/candidate"),
        b"#!/bin/sh\nexec sleep 600\n",
    );
    fixture.backend.set_unattended();
    let failure = execute_upgrade(&fixture.plan(), &mut fixture.backend).unwrap_err();
    assert_eq!(failure.stage, "warm-execution");
    assert_eq!(failure.target, fixture.aft);
    assert!(failure.reason.contains("timed out"), "{failure}");
    assert_eq!(fixture.bytes(fixture.aft), switched_off_tests::OLD);
    assert!(!fixture.root.join("restart-aft").exists());
}

/// Place the new version up to its first start. That start succeeds, and the
/// new version changes the data.
fn place_and_start(backend: &mut SystemUpgradeBackend) -> UpgradeTarget {
    let root = backend.inventory.manifest().parent().unwrap().to_owned();
    fs::write(root.join("works"), "").unwrap();
    let aft = tests::upgrade_target("ck-aft");
    backend.create_rollback_copy(aft).unwrap();
    backend.replace_destination(aft).unwrap();
    backend.warm_execute(aft).unwrap();
    backend.initiate_module_restart(aft).unwrap();
    assert_eq!(format(&root.join("data/cortexkit/aft/state.db")), 2);
    aft
}

/// `ck` ends in the middle of going back, right after it has stopped the new
/// version. That stop isn't the person's.
#[test]
fn a_rollback_that_was_cut_off_still_puts_the_data_back_and_starts_the_old_version() {
    let after = World::new().update(Keeps::Backup, |_, mut backend| {
        let root = backend.inventory.manifest().parent().unwrap().to_owned();
        let aft = place_and_start(&mut backend);
        fs::write(root.join("cut-off"), "").unwrap();
        backend.rollback(aft).unwrap_err();
        fs::remove_file(root.join("cut-off")).unwrap();
    });
    assert!(!after.has_old_program() && after.state() == "stopped");
    after.recover();
    assert!(after.has_old_program());
    assert_eq!(after.starts(), NEW_THEN_OLD);
    assert_eq!(
        notes(&after.data("state.db")),
        ["before the update", "when it was stopped"]
    );
}

/// The switch only says that the module doesn't start. Its old version has to
/// find its data whenever the person starts it again.
#[test]
fn the_data_goes_back_also_for_a_module_or_a_service_that_the_person_stopped() {
    for service in [false, true] {
        let after = World::new().update(Keeps::Backup, |_, mut backend| {
            place_and_start(&mut backend);
        });
        if service {
            fs::write(after.root.join(switched_off_tests::SERVICE_OFF), "").unwrap();
            fs::write(after.root.join(crate::stack::STOPPED_MARKER), "").unwrap();
        }
        fs::write(after.root.join("aft"), "stopped").unwrap();
        after.recover();
        assert!(after.has_old_program(), "service: {service}");
        assert_eq!(after.starts(), NEW_THEN_OLD[..1], "service: {service}");
        assert_eq!(after.state(), "stopped", "service: {service}");
        assert_eq!(
            notes(&after.data("state.db")),
            ["before the update", "when it was stopped"],
            "service: {service}"
        );
    }
}

#[test]
fn a_rollback_stays_open_until_the_data_is_back() {
    let after = World::new().update(Keeps::Backup, |_, mut backend| {
        place_and_start(&mut backend);
    });
    let copies = || {
        fs::read_dir(after.record().unwrap().join("saved"))
            .unwrap()
            .map(|entry| entry.unwrap().path().join("snapshot"))
            .find(|copy| copy.exists())
    };
    let copy = copies().unwrap();
    let hidden = after.root.join("hidden-copy");
    fs::rename(&copy, &hidden).unwrap();
    for _ in 0..2 {
        after.try_to_recover().unwrap_err();
        assert!(after.is_unfinished());
        assert_eq!(
            after.starts(),
            NEW_THEN_OLD[..1],
            "nothing starts meanwhile"
        );
    }
    fs::rename(&hidden, &copy).unwrap();
    after.recover();
    assert_eq!(after.starts(), NEW_THEN_OLD);
    assert_eq!(format(&after.data("state.db")), 1);
}

/// The new version ran before `ck` started it, and then `ck` was cut off.
#[test]
fn a_new_version_that_started_by_itself_never_leaves_its_data_to_the_old_one() {
    for keeps in [Keeps::Backup, Keeps::NoBackup, Keeps::Nothing] {
        let after = World::new().update(keeps, |_, mut backend| {
            let root = backend.inventory.manifest().parent().unwrap().to_owned();
            let aft = tests::upgrade_target("ck-aft");
            backend.create_rollback_copy(aft).unwrap();
            backend.replace_destination(aft).unwrap();
            starts_by_itself(&root);
        });
        after.recover();
        let goes_back = keeps == Keeps::Backup;
        assert_eq!(after.has_old_program(), goes_back, "{keeps:?}");
        assert_eq!(
            format(&after.data("state.db")),
            if goes_back { 1 } else { 2 },
            "{keeps:?}"
        );
        // The installation says what is there, and that this part isn't complete.
        let manifest = after.root.join("installer-manifest.json");
        let inventory = Inventory::load_snapshot(manifest, "linux-x64").unwrap();
        let program = after.root.join("bin/ck-aft");
        let row = inventory
            .entry_for_path("managed-binary", &program)
            .unwrap();
        if !goes_back {
            assert_eq!(row["sha256"], sha256_file(&program).unwrap(), "{keeps:?}");
            assert_eq!(row["stores"]["state.db"], 2, "{keeps:?}");
            assert!(row.get("archive_sha256").is_none(), "{keeps:?}");
        }
    }
}

/// The new program doesn't answer to `--version`. Without a copy of the data, the
/// old one comes back only if the new one can't have run.
#[test]
fn a_failed_first_look_at_the_new_program_brings_the_old_one_back_only_without_a_start() {
    for ran in [false, true] {
        let world = World::new();
        let root = world.fixture.root.path().to_owned();
        let run = if ran {
            format!(
                "cd '{}' && cp updated.db data/cortexkit/aft/state.db && echo new > aft\n",
                root.display()
            )
        } else {
            String::new()
        };
        write_executable(
            &root.join("candidate-workspace-ck-aft/candidate"),
            format!("#!/bin/sh\n{run}exit 3\n").as_bytes(),
        );
        let after = world.update(Keeps::NoBackup, |plan, mut backend| {
            let failure = execute_upgrade(plan, &mut backend).unwrap_err();
            assert_eq!(failure.stage, "warm-execution", "{failure}");
        });
        assert_eq!(after.has_old_program(), !ran);
        assert_eq!(format(&after.data("state.db")), if ran { 2 } else { 1 });
        assert_eq!(after.starts(), []);
        assert_eq!(after.is_unfinished(), ran);
        if ran {
            after.recover();
            assert!(!after.has_old_program());
        }
    }
}

/// Somebody starts the module between the last copy of its data and the new
/// program.
fn started_before_the_last_look(times: usize) -> After {
    let world = World::new();
    let root = world.fixture.root.path().to_owned();
    let mut left = times;
    journal::BEFORE_LAST_LOOK.set(Some(Box::new(move || {
        if left > 0 {
            left -= 1;
            note(
                &root.join("data/cortexkit/aft/state.db"),
                "after it was started again",
            );
            fs::write(root.join("aft"), "running").unwrap();
        }
    })));
    let after = world.update(Keeps::Backup, |plan, mut backend| {
        backend.set_unattended();
        let failure = execute_upgrade(plan, &mut backend).unwrap_err();
        if times == 1 {
            assert_eq!(failure.stage, "restart-initiation", "{failure}");
        } else {
            assert_eq!(failure.stage, "destination-replacement", "{failure}");
            assert!(
                failure.reason.contains("was started again")
                    && failure.reason.contains("old version"),
                "{failure}"
            );
        }
    });
    journal::BEFORE_LAST_LOOK.set(None);
    after
}

#[test]
fn what_a_module_saves_after_it_was_started_again_is_copied_as_well() {
    let after = started_before_the_last_look(1);
    assert_eq!(after.starts(), NEW_THEN_OLD);
    assert_eq!(
        notes(&after.data("state.db")),
        [
            "before the update",
            "when it was stopped",
            "after it was started again",
            "when it was stopped",
        ]
    );
}

#[test]
fn a_module_that_is_started_again_twice_keeps_its_old_version_and_its_data() {
    let after = started_before_the_last_look(2);
    assert!(after.has_old_program() && !after.is_unfinished());
    assert_eq!(after.state(), "running");
    // The last copy is older than what the module has saved since.
    assert_eq!(
        notes(&after.data("state.db")).last().unwrap(),
        "after it was started again"
    );
}

/// The settings name no data folder, and the terminal has another one than the
/// service. The module makes its first database only after the backup was taken.
#[test]
fn the_last_copy_is_taken_where_the_service_keeps_the_data() {
    for appears in [true, false] {
        let world = World::new();
        let root = world.fixture.root.path().to_owned();
        let settings = json!({"version": 1, "modules": {}, "storage": {"backend": "sqlite"}});
        fs::write(&world.fixture.backend.config_path, settings.to_string()).unwrap();
        let (data, not_yet) = (root.join("data/cortexkit/aft"), root.join("not-yet"));
        fs::rename(&data, &not_yet).unwrap();
        upgrade_backup::set_test_homes(root.join("terminal"), root.join("data"));
        let after = world.update(Keeps::Backup, |plan, mut backend| {
            if appears {
                fs::rename(&not_yet, &data).unwrap();
                unattended(plan, backend);
                return;
            }
            backend.set_unattended();
            let failure = execute_upgrade(plan, &mut backend).unwrap_err();
            assert_eq!(failure.stage, "destination-replacement", "{failure}");
            assert!(
                failure.reason.contains("keeps its old version"),
                "{failure}"
            );
        });
        assert!(after.has_old_program());
        if appears {
            assert_eq!(after.starts(), NEW_THEN_OLD);
            assert_eq!(
                notes(&after.data("state.db")),
                ["before the update", "when it was stopped"]
            );
        } else {
            assert_eq!(after.starts(), [Start { old: true, data: 0 }]);
        }
    }
}

/// The person switches the module off before the update asks for its stop. The
/// service then answers that it has changed nothing.
#[test]
fn a_module_that_the_person_stopped_just_before_the_update_stays_off() {
    use crate::setup::owner_control::tests::{update_service, ModuleControl};

    for cut_off in [false, true] {
        let world = World::new();
        let root = world.fixture.root.path().to_owned();
        let switch = root.join("aft");
        let connection = root.join("c.json");
        let service = update_service(&connection, &root.join("s"), move |request| {
            assert_eq!(request["op"], "supervisor.stop_for_update", "{request}");
            fs::write(&switch, "stopped").unwrap();
            json!({"applied": false})
        });
        let after = world.update(Keeps::Backup, |_, mut backend| {
            let control = ModuleControl::new(Some(&connection), "ck upgrade").unwrap();
            backend.set_module_control(Some(control));
            let aft = tests::upgrade_target("ck-aft");
            backend.create_rollback_copy(aft).unwrap();
            backend.replace_destination(aft).unwrap();
            if cut_off {
                return;
            }
            backend.warm_execute(aft).unwrap();
            backend.initiate_module_restart(aft).unwrap();
            assert!(backend.module_left_stopped(aft));
            backend.post_verify(aft).unwrap();
            backend.finish_verified(aft).unwrap();
        });
        service.join().unwrap();
        if cut_off {
            after.recover();
        }
        assert_eq!(after.has_old_program(), cut_off);
        assert_eq!(
            (after.state().as_str(), after.starts()),
            ("stopped", vec![])
        );
    }
}
