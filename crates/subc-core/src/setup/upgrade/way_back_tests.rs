//! An old version comes back only where it finds the data that it knows.

use super::{switched_off_tests::Fixture, *};
use crate::{
    setup::{
        execute_upgrade,
        install_journal::{system::recover_with_module_control, Journal, CUT_OFF_AFTER},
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
/// root it goes on running.
struct Watching {
    service: Box<dyn CommandRunner>,
    root: PathBuf,
    starts: Starts,
    refresh: Option<RefreshAtStart>,
}

enum RefreshAtStart {
    Observe,
    Damage,
    Pause(PathBuf),
}

impl CommandRunner for Watching {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        let called = switched_off_tests::without_connection(args);
        let data = self.root.join("data/cortexkit/aft");
        let old = fs::read(self.root.join("bin/ck-aft")).unwrap() == switched_off_tests::OLD;
        let reported = self.root.join("new-health-aft");
        let restarts = called == ["module", "restart", "aft"];
        let starts = called == ["module", "start", "aft"];
        if (restarts || starts) && !reported.exists() {
            let found = format(&data.join("state.db"));
            self.starts.lock().unwrap().push(Start { old, data: found });
            if !old && found == 1 {
                bring_data_forward(&self.root);
                if self.root.join("works").exists() {
                    fs::write(self.root.join("aft"), "new").unwrap();
                    if let Some(action) = &self.refresh {
                        let record = only_record(&self.root);
                        let pending = pending_refresh(&record)
                            .expect("new program started before the refresh was checked");
                        let earlier = selected_copies(&record);
                        assert_eq!(earlier.len(), 1);
                        assert_eq!(notes(&earlier[0].0), ["before the update"]);
                        let copy = pending.join("files/1.db");
                        assert_eq!(&fs::read(&copy).unwrap()[18..20], &[2, 2], "checking the copy switches its journal mode out of WAL, but the start has just happened");
                        assert_eq!(notes(&copy), ["before the update", "when it was stopped"]);
                        match action {
                            RefreshAtStart::Observe => (),
                            RefreshAtStart::Damage => fs::write(copy, b"not sqlite").unwrap(),
                            RefreshAtStart::Pause(marker) => {
                                let complete = marker.with_extension("ready");
                                fs::write(&complete, self.root.to_str().unwrap()).unwrap();
                                fs::rename(complete, marker).unwrap();
                                loop {
                                    std::thread::park();
                                }
                            }
                        }
                    }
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
            if self.refresh.is_some() {
                assert!(
                    pending_refresh(&only_record(&self.root)).is_none(),
                    "the old module was still running"
                );
            }
            if self.root.join("never-ends").exists() {
                fs::write(self.root.join("aft"), "draining").unwrap();
                return Ok(CommandResult {
                    success: true,
                    ..Default::default()
                });
            }
            if !reported.exists() && data.join("state.db").exists() {
                note(&data.join("state.db"), "when it was stopped");
            }
        }
        if restarts || (starts && !old) {
            fs::write(self.root.join("aft"), "new").unwrap();
            return Ok(CommandResult {
                success: true,
                ..Default::default()
            });
        }
        let mut reply = self.service.run(program, args)?;
        if !old
            && reported.exists()
            && reply.success
            && called == ["--json", "module", "status", "aft"]
        {
            let mut status: Value = serde_json::from_str(&reply.stdout).unwrap();
            status["health"] = serde_json::from_slice(&fs::read(reported).unwrap()).unwrap();
            reply.stdout = status.to_string();
        }
        Ok(reply)
    }
}

/// What the new program does to the data at its first start.
fn bring_data_forward(root: &Path) {
    let data = root.join("data/cortexkit/aft");
    fs::create_dir_all(&data).unwrap();
    for name in ["state.db", "fresh.db"] {
        let database = data.join(name);
        if database.exists() {
            Connection::open(database)
                .unwrap()
                .pragma_update(None, "user_version", 2)
                .unwrap();
        } else {
            fs::copy(root.join("updated.db"), database).unwrap();
        }
    }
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
    /// `ck` ended before its work was done.
    cut_off: bool,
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
cd '{}' || exit 1
if [ "$*" = "--json module restart magic-context" ]; then echo new > magic-context; echo '{{"applied":true}}'; exit 0; fi
[ "$*" = "--json module restart aft" ] || exit 2
if [ -e works ] || [ -e new-health-aft ]; then echo new > aft; echo '{{"applied":true}}'; exit 0; fi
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
            refresh: None,
        });
        Self { fixture, starts }
    }

    fn watch_refresh(&mut self, refresh: RefreshAtStart) {
        let root = self.fixture.root.path().to_owned();
        Connection::open(root.join("data/cortexkit/aft/state.db"))
            .unwrap()
            .pragma_update(None, "journal_mode", "WAL")
            .unwrap();
        fs::write(root.join("works"), []).unwrap();
        self.fixture.backend.runner = Box::new(Watching {
            service: switched_off_tests::service(&root),
            root,
            starts: self.starts.clone(),
            refresh: Some(refresh),
        });
    }

    fn new_health(&mut self, health: Value) {
        fs::write(self.fixture.root.join("new-health-aft"), health.to_string()).unwrap();
        self.fixture.backend.health_before.settle = Duration::ZERO;
    }

    fn store(&self, suffix: &str) -> PathBuf {
        self.fixture
            .root
            .join(format!("data/cortexkit/aft/state.db{suffix}"))
    }

    fn declared_stores(&mut self, stores: Value) {
        self.fixture.backend.assets = ReleaseUpgradeAssetFetcher::from_index(
            serde_json::from_value(json!({
                "schema": 1, "channel": "alpha", "generated_at_ms": 0,
                "components":{"aft":{"release":"v0.2.0","version":"0.2.0","stores":stores}}
            }))
            .unwrap(),
        );
    }

    fn plan(&self) -> UpgradePlan {
        let mut observed = self.fixture.observed();
        if !self.fixture.root.join("update-magic-context").exists() {
            observed.roster = vec![self.fixture.aft];
        }
        let mut plan = plan_upgrade(&observed);
        plan.operations
            .retain(|op| !matches!(op, UpgradeOperation::DownloadAndVerify { .. }));
        plan
    }

    /// `ck` ends if `execute` asks for it with [`CUT_OFF_AFTER`].
    pub(in crate::setup) fn update(
        self,
        keeps: Keeps,
        execute: impl FnOnce(&UpgradePlan, SystemUpgradeBackend),
    ) -> After {
        let plan = self.plan();
        let Fixture {
            root, mut backend, ..
        } = self.fixture;
        let mut after = After {
            ck: backend.executable.clone(),
            paths: backend.runtime_paths().unwrap(),
            starts: self.starts,
            root,
            cut_off: false,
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
        let run = std::panic::AssertUnwindSafe(|| {
            if keeps == Keeps::Nothing {
                execute(&plan, backend);
            } else {
                backup
                    .apply(None, keeps == Keeps::Backup, || execute(&plan, backend))
                    .unwrap();
            }
        });
        if let Err(why) = std::panic::catch_unwind(run) {
            after.cut_off = why.downcast_ref() == Some(&"cut off");
            if !after.cut_off {
                std::panic::resume_unwind(why);
            }
        }
        CUT_OFF_AFTER.set(None);
        after
    }
}

fn declare_carried_writers(world: &World) {
    let path = &world.fixture.backend.config_path;
    let mut document: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    document["modules"]["aft"] = json!({
        "program": world.fixture.root.join("bin/ck-aft"), "carry_containment": true
    });
    fs::write(path, document.to_string()).unwrap();
}

#[test]
fn store_update_without_helper_proof_leaves_program_and_store_unchanged() {
    let world = World::new();
    declare_carried_writers(&world);
    let program = world.fixture.root.join("bin/ck-aft");
    let store = world.fixture.root.join("data/cortexkit/aft/state.db");
    let before = (fs::read(&program).unwrap(), fs::read(&store).unwrap());
    world.update(Keeps::Backup, |plan, mut backend| {
        let failure = execute_upgrade(plan, &mut backend).unwrap_err();
        assert!(
            failure
                .reason
                .contains("wasn't updated: this version of CortexKit can't check"),
            "{failure:?}"
        );
        assert_eq!(fs::read(&program).unwrap(), before.0);
        assert_eq!(fs::read(&store).unwrap(), before.1);
    });
}

#[test]
fn helper_proof_is_planned_only_for_carrying_modules_with_a_changed_store() {
    for (carries, changed) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut world = World::new();
        if carries {
            declare_carried_writers(&world);
        }
        let plan = world.plan();
        let backend = &mut world.fixture.backend;
        if !changed {
            backend.assets = ReleaseUpgradeAssetFetcher::from_index(
                serde_json::from_value(json!({
                    "schema": 1, "channel": "alpha", "generated_at_ms": 0,
                    "components":{"aft":{"release":"v0.2.0","version":"0.2.0","stores":{"state.db":1}}}
                })).unwrap()
            );
        }
        let targets = backend.targets.values().cloned().collect::<Vec<_>>();
        let backup = upgrade_backup::plan_backup_at(
            world.fixture.root.path().to_owned(),
            &backend.inventory,
            &plan,
            &targets,
            &backend.assets.signed_index().index,
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            backup.helpers_before_stores().contains("aft"),
            carries && changed
        );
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
            refresh: None,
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
        let state = fs::read_to_string(self.root.join("aft")).unwrap();
        state.trim().to_owned()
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

fn only_record(root: &Path) -> PathBuf {
    let rows = fs::read_dir(root.join("windows"))
        .unwrap()
        .map(|entry| entry.unwrap().path());
    let mut records = rows.filter(|path| path.is_dir());
    let record = records.next().unwrap();
    assert!(records.next().is_none());
    record
}

fn pending_refresh(record: &Path) -> Option<PathBuf> {
    fs::read_dir(record.join("saved"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".before-refresh-")
        })
}

fn selected_copies(record: &Path) -> Vec<(PathBuf, u64)> {
    use crate::window::update::{ChangeAction, ChangeState, UpdateMetadata};
    let update = UpdateMetadata::read(record).unwrap().unwrap();
    update
        .changes
        .iter()
        .filter_map(|change| match (change.state, &change.action) {
            (
                ChangeState::Done,
                ChangeAction::Snapshot {
                    index, captured_ms, ..
                },
            ) => Some((
                record
                    .join("saved")
                    .join(index.to_string())
                    .join("snapshot"),
                *captured_ms,
            )),
            _ => None,
        })
        .collect()
}

fn successful_refresh(plan: &UpgradePlan, mut backend: SystemUpgradeBackend) {
    execute_upgrade(plan, &mut backend).unwrap();
}

const DAMAGED_SENTENCE: &str = "The database with its notes is damaged. Run ck doctor.";

fn says_damaged(with_cause: bool) -> Value {
    let causes = if with_cause {
        json!([{"code":"database_damaged", "group":"database", "module":"cortexkit-store"}])
    } else {
        json!([])
    };
    json!({"status":"failing", "summary":DAMAGED_SENTENCE, "causes":causes})
}

fn without_restart_wait(plan: &UpgradePlan) -> UpgradePlan {
    let mut plan = plan.clone();
    plan.operations.retain(|operation| {
        !matches!(
            operation,
            UpgradeOperation::PollModuleRestartCompletion { .. }
        )
    });
    plan
}

fn damaged_before_update() -> World {
    let mut world = World::new();
    fs::write(world.store(""), b"not a SQLite database").unwrap();
    world.new_health(says_damaged(false));
    world
}

#[test]
fn a_failing_part_with_proven_old_damage_stays_updated_and_repeats_its_advice() {
    let world = damaged_before_update();
    fs::write(world.fixture.root.join("update-magic-context"), []).unwrap();
    let after = world.update(Keeps::Backup, |plan, mut backend| {
        let report = execute_upgrade(plan, &mut backend).unwrap();
        assert!(report
            .evidence
            .iter()
            .any(|entry| entry.target.label() == "ck-mc" && entry.stage == "post-verification"));
        assert!(backend.lines.printed.contains(&format!(
            "Agent Foundational Toolkit is updated. It says: {DAMAGED_SENTENCE}"
        )));
    });
    assert!(!after.has_old_program());
    assert!(after.root.join("stop-aft").exists());
    assert_eq!(
        fs::read(after.data("state.db")).unwrap(),
        b"not a SQLite database"
    );
    let update = crate::window::update::UpdateMetadata::read(&after.record().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        update.damaged_stores["aft"],
        BTreeSet::from(["state.db".into()])
    );
}

#[test]
fn reporting_database_damage_over_a_whole_store_does_not_save_the_update() {
    let mut world = World::new();
    world.new_health(says_damaged(true));
    let after = world.update(Keeps::Backup, |plan, mut backend| {
        let target = tests::upgrade_target("ck-aft");
        let failure = execute_upgrade(&without_restart_wait(plan), &mut backend).unwrap_err();
        assert_eq!(failure.stage, "post-verification");
        assert_eq!(failure.target, target);
    });
    assert!(after.has_old_program());
    assert_eq!(after.state(), "running");
}

#[test]
fn a_healthy_part_needs_no_database_reads_beyond_the_existing_backup_checks() {
    use super::super::store_snapshot::SQLITE_READS;

    for (keeps, format, counts) in [
        (Keeps::Backup, 2, (2, 2)),
        (Keeps::Backup, 1, (0, 0)),
        (Keeps::NoBackup, 2, (0, 0)),
    ] {
        let mut world = World::new();
        world.declared_stores(json!({"state.db": format}));
        world.new_health(json!({"status": "ok"}));
        SQLITE_READS.set((0, 0));
        let after = world.update(keeps, successful_refresh);
        assert!(!after.has_old_program());
        assert_eq!(SQLITE_READS.get(), counts, "{keeps:?}, format {format}");
    }
}

#[test]
fn an_uncopied_store_needs_both_damage_and_the_modules_diagnosis() {
    for (keeps, declared, damaged, cause) in [
        (Keeps::Backup, json!({"state.db": 1}), true, true),
        (Keeps::Backup, json!({"state.db": 1}), false, true),
        (Keeps::Backup, json!({"state.db": 1}), true, false),
        (Keeps::Backup, json!({"fresh.db": 1}), true, true),
        (Keeps::NoBackup, json!({"state.db": 2}), true, true),
        (Keeps::NoBackup, json!({"state.db": 2}), false, true),
    ] {
        let mut world = World::new();
        world.declared_stores(declared);
        world.new_health(says_damaged(cause));
        if damaged {
            fs::write(world.store(""), b"already damaged").unwrap();
        }
        let accepted = damaged && cause;
        let after = world.update(keeps, |plan, mut backend| {
            let no_wait = without_restart_wait(plan);
            let result = execute_upgrade(if accepted { plan } else { &no_wait }, &mut backend);
            assert_eq!(
                result.is_ok(),
                accepted,
                "{keeps:?} {damaged} {cause}: {result:?}"
            );
        });
        if accepted {
            assert!(!after.has_old_program());
            let update = crate::window::update::UpdateMetadata::read(&after.record().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(
                update.damaged_stores_after_start["aft"],
                BTreeSet::from(["state.db".into()])
            );
            assert!(update.damaged_stores.is_empty());
        }
    }
}

#[test]
fn without_proof_that_writers_stopped_only_the_damaged_part_is_skipped() {
    let mut world = damaged_before_update();
    world
        .fixture
        .backend
        .set_supervised_modules(BTreeSet::from(["magic-context".into()]));
    fs::write(world.fixture.root.join("update-magic-context"), []).unwrap();
    let after = world.update(Keeps::Backup, |plan, mut backend| {
        let report = execute_upgrade(plan, &mut backend).unwrap_err().report;
        assert!(
            report.evidence.iter().any(|entry| {
                entry.target.label() == "ck-aft"
                    && entry.detail.contains("Start CortexKit, then update again.")
            }),
            "{report:?}"
        );
        assert!(report
            .evidence
            .iter()
            .any(|entry| entry.target.label() == "ck-mc" && entry.stage == "post-verification"));
    });
    assert!(after.has_old_program());
    assert_eq!(
        fs::read(after.data("state.db")).unwrap(),
        b"not a SQLite database"
    );
}

#[test]
fn a_damaged_store_is_copied_raw_and_undo_restores_its_exact_files() {
    use crate::window::journal::{Action, Floor, SnapshotTransfer};

    // Released ck doesn't know the raw marker and denies unknown store fields.
    #[derive(serde::Deserialize)]
    #[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
    enum ReleasedAction {
        Store {
            #[serde(rename = "snapshot_sha256")]
            _sha: String,
            #[serde(rename = "snapshot_transfer")]
            _transfer: SnapshotTransfer,
            #[serde(rename = "floors")]
            _floors: Vec<Floor>,
        },
    }

    for (wal, journal) in [
        (Some(&b"old WAL"[..]), None),
        (None, Some(&b"\0old journal"[..])),
    ] {
        let world = damaged_before_update();
        let members = [
            ("", Some(&b"not a SQLite database"[..])),
            ("-wal", wal),
            ("-journal", journal),
            ("-shm", None),
        ];
        for (suffix, bytes) in members {
            if let Some(bytes) = bytes {
                fs::write(world.store(suffix), bytes).unwrap();
            }
        }
        let after = world.update(Keeps::Backup, |plan, mut backend| {
            if journal.is_some() {
                // Leave the install transaction open just after the program was
                // placed, before the refresh or health poll ran.
                let target = tests::upgrade_target("ck-aft");
                backend.create_rollback_copy(target).unwrap();
                backend.replace_destination(target).unwrap();
            } else {
                successful_refresh(plan, backend);
            }
        });
        if journal.is_some() {
            assert!(after.is_unfinished());
            after.recover();
        }
        let record = after.record().unwrap();
        let [(copy, _)]: [(PathBuf, u64); 1] = selected_copies(&record).try_into().unwrap();
        let windows = Windows::at(after.root.path(), None).unwrap();
        let snapshot = windows
            .snapshot(record.file_name().unwrap().to_str().unwrap())
            .unwrap();
        let action = snapshot
            .steps
            .iter()
            .find_map(|step| match &step.step.action {
                action @ Action::Store {
                    damaged: Some(_), ..
                } => Some(action),
                _ => None,
            })
            .expect("damaged snapshot is marked");
        let mut raw = serde_json::to_value(action).unwrap();
        let refused = serde_json::from_value::<ReleasedAction>(raw.clone())
            .err()
            .unwrap();
        assert!(
            refused.to_string().contains("unknown field `damaged`"),
            "{refused}"
        );
        raw.as_object_mut().unwrap().remove("damaged");
        serde_json::from_value::<ReleasedAction>(raw).unwrap();

        for (suffix, bytes) in members {
            assert_eq!(
                fs::read(copy.with_file_name(format!("snapshot{suffix}")))
                    .ok()
                    .as_deref(),
                bytes
            );
            fs::write(
                after.data(&format!("state.db{suffix}")),
                b"different bytes since the update",
            )
            .unwrap();
        }
        if let Some(wal) = wal {
            let saved = copy.with_file_name("snapshot-wal");
            fs::write(&saved, b"changed copy of the WAL").unwrap();
            let refused = windows.undo_with_test_stack();
            assert_ne!(refused.outcome, crate::window::RevertOutcome::Reverted);
            assert!(
                refused.human().contains("expected sha256"),
                "{}",
                refused.human()
            );
            assert!(!after.has_old_program());
            fs::write(saved, wal).unwrap();
        }
        let undone = windows.undo_with_test_stack();
        assert_eq!(
            undone.outcome,
            crate::window::RevertOutcome::Reverted,
            "{}",
            undone.human()
        );
        assert!(after.has_old_program());
        for (suffix, bytes) in members {
            assert_eq!(
                fs::read(after.data(&format!("state.db{suffix}")))
                    .ok()
                    .as_deref(),
                bytes,
                "{suffix}"
            );
        }
    }
}

#[test]
fn an_uncopied_store_is_probed_only_at_the_first_failing_report() {
    let mut world = World::new();
    world.declared_stores(json!({"state.db": 1}));
    world.new_health(says_damaged(true));
    world.update(Keeps::Backup, |_, mut backend| {
        let target = tests::upgrade_target("ck-aft");
        backend.create_rollback_copy(target).unwrap();
        backend.replace_destination(target).unwrap();
        backend.initiate_module_restart(target).unwrap();
        let mut settling = health::Settling::default();
        assert!(!backend
            .module_restarted(target, Duration::ZERO, &mut settling)
            .unwrap());
        let store = backend
            .inventory
            .manifest()
            .parent()
            .unwrap()
            .join("data/cortexkit/aft/state.db");
        fs::write(store, b"damaged since the first report").unwrap();
        assert!(!backend
            .module_restarted(target, Duration::ZERO, &mut settling)
            .unwrap());
        backend.close_upgrade_journal(true).unwrap();
    });
}

#[test]
fn stopped_store_refresh_uses_the_stop_then_starts_before_checking() {
    let mut world = World::new();
    world.watch_refresh(RefreshAtStart::Observe);
    let after = world.update(Keeps::Backup, successful_refresh);
    let record = after.record().unwrap();
    let [(copy, _)]: [(PathBuf, u64); 1] = selected_copies(&record).try_into().unwrap();
    assert_eq!(notes(&copy), ["before the update", "when it was stopped"]);
    assert!(pending_refresh(&record).is_none());
    assert_eq!(after.state(), "new");
}

#[test]
fn stopped_store_refresh_damage_keeps_the_earlier_copy_and_does_not_fail_upgrade() {
    let mut world = World::new();
    world.watch_refresh(RefreshAtStart::Damage);
    let (after, notices) =
        super::super::messages::keep(|| world.update(Keeps::Backup, successful_refresh));
    let record = after.record().unwrap();
    let [(copy, _)]: [(PathBuf, u64); 1] = selected_copies(&record).try_into().unwrap();
    assert_eq!(notes(&copy), ["before the update"]);
    assert!(pending_refresh(&record).is_none());
    assert_eq!(after.state(), "new");
    assert_eq!(
        notices
            .iter()
            .filter(|line| line.contains("Undo still uses the earlier backup, from"))
            .count(),
        1,
        "{notices:?}"
    );
}

#[test]
fn stopped_store_refresh_after_kill_recovers_with_the_earlier_copy() {
    const MARKER: &str = "CK_TEST_STOPPED_STORE_REFRESH_MARKER";
    if let Some(marker) = std::env::var_os(MARKER) {
        let mut world = World::new();
        world.watch_refresh(RefreshAtStart::Pause(marker.into()));
        world.update(Keeps::Backup, successful_refresh);
        panic!("the update did not pause after the new program started");
    }
    let scratch = cortexkit_test_support::ScratchDir::new("refresh-kill");
    let marker = scratch.join("started");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(
                module_path!(),
                "::stopped_store_refresh_after_kill_recovers_with_the_earlier_copy"
            )
            .trim_start_matches("subc_core::"),
            "--nocapture",
        ])
        .env(MARKER, &marker)
        .env("TMPDIR", scratch.path())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !marker.exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "update ended before it started the new program"
        );
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("update did not reach the new program");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    let root = PathBuf::from(fs::read_to_string(marker).unwrap());
    assert_eq!(fs::read_to_string(root.join("aft")).unwrap(), "new");
    let record = only_record(&root);
    let earlier = selected_copies(&record);
    assert_eq!(earlier.len(), 1);
    let pending = pending_refresh(&record).unwrap();
    let manifest = root.join("installer-manifest.json");
    let _hold = InstallHold::take(&manifest, "upgrade test recovery", WAIT).unwrap();
    let paths = super::super::runtime::session_runtime_paths(
        super::super::runtime::RuntimePlatform::current(),
        &root.join("bin"),
        &root,
    )
    .unwrap();
    let mut service = Watching {
        service: switched_off_tests::service(&root),
        root: root.clone(),
        starts: Starts::default(),
        refresh: None,
    };
    let (recovered, notices) = super::super::messages::keep(|| {
        upgrade_backup::recover(&root, || {
            recover_with_module_control(
                &manifest,
                &root.join("ck"),
                || None,
                &paths,
                &mut service,
                None,
                None,
            )
            .map(drop)
        })
    });
    assert!(recovered.unwrap().flatten().is_some());
    assert!(!Journal::exists(&manifest).unwrap());
    assert!(!pending.exists());
    assert_eq!(selected_copies(&record), earlier);
    assert_eq!(notes(&earlier[0].0), ["before the update"]);
    assert_eq!(
        notices
            .iter()
            .filter(|line| line.contains("Undo still uses the earlier backup, from"))
            .count(),
        1,
        "{notices:?}"
    );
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
            .stop_module_for_update(aft, "old", Duration::ZERO)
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

/// `ck upgrade` in a terminal asks nobody and is told nothing, and goes back all
/// the same.
#[test]
fn a_failed_update_in_a_terminal_puts_the_old_version_back_by_itself() {
    let after = World::new().update(Keeps::Backup, |plan, backend| {
        let (result, _) = crate::setup::wizard::execute_reported(plan, backend, &mut |_| ());
        let end = result.unwrap_err().report.evidence.pop().unwrap();
        assert_eq!(end.stage, "rollback", "{end}");
        assert!(!end.detail.starts_with("failed: "), "{end}");
    });
    assert!(after.has_old_program() && !after.is_unfinished());
    assert_eq!(after.starts(), NEW_THEN_OLD);
    assert_eq!(
        notes(&after.data("state.db")),
        ["before the update", "when it was stopped"]
    );
}

/// The person reads about permissions only when the database that holds them went
/// back, and only once: in a terminal right away, in an app with the result.
#[test]
fn an_update_that_goes_back_says_what_happens_to_permissions() {
    const SAID: &str = "The data of Agent Foundational Toolkit is again as it was before the update. Permissions you removed since then may count again, and new ones may be gone. Look at Permissions.";
    for (keeps, capability, in_app, said) in [
        (Keeps::Backup, "grant-revoke/v1", false, true),
        (Keeps::Backup, "grant-revoke/v1", true, true),
        (Keeps::Backup, "doctor/v1", false, false),
        (Keeps::NoBackup, "grant-revoke/v1", false, false),
        (Keeps::NoBackup, "grant-revoke/v1", true, false),
    ] {
        let mut result = None;
        let ((), notices) = crate::setup::messages::keep(|| {
            World::new().update(keeps, |plan, mut backend| {
                let root = backend.inventory.manifest().parent().unwrap();
                crate::window::permissions::write_manifests(root, &[("aft", &[capability])]);
                if in_app {
                    backend.set_unattended();
                }
                execute_upgrade(plan, &mut backend).unwrap_err();
                result = backend.permissions_for_run();
            });
        });
        let case = format!("{keeps:?} {capability} {in_app}: {notices:?} {result:?}");
        let told = notices.iter().filter(|line| *line == SAID).count();
        assert_eq!(told, usize::from(said && !in_app), "{case}");
        assert_eq!(
            result.as_deref(),
            (said && in_app).then_some(SAID),
            "{case}"
        );
    }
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
            assert!(!after.is_unfinished(), "{keeps:?}");
            assert_eq!(after.starts(), [], "{keeps:?}");
        });
        let why = "Agent Foundational Toolkit keeps its new version, because that one may have changed data that the old version can't use any more. Run `ck doctor` to see why it doesn't work, then start the update again.";
        assert!(said.iter().any(|line| line == why), "{said:?}");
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

/// The copy is checked before anything goes back. Then nothing goes back, and the
/// next command finishes the update.
#[test]
fn a_way_back_with_a_damaged_copy_changes_no_data_and_no_program() {
    let after = World::new().update(Keeps::Backup, |_, mut backend| {
        let root = backend.inventory.manifest().parent().unwrap().to_owned();
        let aft = place_and_start(&mut backend);
        note(&root.join("data/cortexkit/aft/state.db"), "by the new one");
        fs::write(saved_copy(&root), "damaged").unwrap();
        backend.rollback(aft).unwrap_err();
    });
    assert!(!after.has_old_program());
    for _ in 0..2 {
        assert_eq!(
            notes(&after.data("state.db")).last().unwrap(),
            "by the new one"
        );
        assert!(after.data("fresh.db").exists());
        after.recover();
    }
    assert_eq!(after.state(), "new");
}

/// The copy of `state.db` in the only update below `root`.
fn saved_copy(root: &Path) -> PathBuf {
    fs::read_dir(root.join("windows"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("saved"))
        .filter(|saved| saved.is_dir())
        .flat_map(|saved| fs::read_dir(saved).unwrap())
        .map(|entry| entry.unwrap().path().join("snapshot"))
        .find(|copy| copy.exists())
        .unwrap()
}

/// What the way back has kept of `name`.
fn kept(after: &After, name: &str) -> Vec<PathBuf> {
    let Ok(folders) = fs::read_dir(after.record().unwrap().join("aside")) else {
        return Vec::new();
    };
    folders
        .flat_map(|entry| fs::read_dir(entry.unwrap().path()).unwrap())
        .map(|attempt| attempt.unwrap().path().join(name))
        .filter(|path| path.exists())
        .collect()
}

/// The new version has damaged its database, which can be why it doesn't work. A
/// log of that database must not lie beside the copy that takes its place.
#[test]
fn a_damaged_database_does_not_stop_the_way_back() {
    let mut damaged_header = b"no database any more".to_vec();
    let mut damaged_pages = b"SQLite format 3\0".to_vec();
    damaged_header.resize(8192, 7);
    damaged_pages.resize(8192, 7);
    for damaged in [damaged_header, damaged_pages, Vec::new()] {
        let mut cut_after = Some(0);
        while let Some(points) = cut_after {
            let after = World::new().update(Keeps::Backup, |_, mut backend| {
                let root = backend.inventory.manifest().parent().unwrap().to_owned();
                let aft = place_and_start(&mut backend);
                let data = root.join("data/cortexkit/aft");
                fs::write(data.join("state.db"), &damaged).unwrap();
                fs::write(data.join("state.db-wal"), "left over").unwrap();
                fs::write(data.join("state.db-journal"), "").unwrap();
                CUT_OFF_AFTER.set(Some(points));
                backend.rollback(aft).unwrap();
            });
            let present = fs::read(after.data("state.db")).unwrap();
            if present == damaged {
                assert!(after.cut_off && !after.has_old_program());
            } else {
                for log in ["state.db-wal", "state.db-journal"] {
                    assert!(!after.data(log).exists(), "{log} after {points}");
                }
                assert_eq!(kept(&after, "state.db").len(), 1);
                assert_eq!(fs::read(&kept(&after, "state.db")[0]).unwrap(), damaged);
                assert_eq!(
                    fs::read(&kept(&after, "state.db-wal")[0]).unwrap(),
                    b"left over"
                );
                assert_eq!(
                    notes(&after.data("state.db")),
                    ["before the update", "when it was stopped"]
                );
            }
            if !after.cut_off {
                assert!(after.has_old_program() && present != damaged);
            }
            cut_after = after.cut_off.then_some(points + 1);
        }
    }
}

/// The new version was killed, so what it saved last is only in the log.
#[test]
fn the_way_back_keeps_what_the_new_version_had_only_in_its_log() {
    let after = World::new().update(Keeps::Backup, |_, mut backend| {
        let root = backend.inventory.manifest().parent().unwrap().to_owned();
        let aft = place_and_start(&mut backend);
        let database = root.join("data/cortexkit/aft/state.db");
        let log = database.with_file_name("state.db-wal");
        let writer = Connection::open(&database).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; INSERT INTO notes VALUES ('only in the log');",
            )
            .unwrap();
        let files = [database, log].map(|path| (fs::read(&path).unwrap(), path));
        drop(writer);
        for (bytes, path) in files {
            fs::write(path, bytes).unwrap();
        }
        backend.rollback(aft).unwrap();
    });
    assert!(!after.data("state.db-wal").exists());
    assert_eq!(
        notes(&after.data("state.db")),
        ["before the update", "when it was stopped"]
    );
    assert_eq!(
        notes(&kept(&after, "state.db")[0]).last().unwrap(),
        "only in the log"
    );
}

/// The person says no to the way back, which the full-screen `ck` asks about.
/// Then the new version stays for good: it can get well, and what it saves until
/// the next command must stay.
#[test]
fn an_update_that_may_not_go_back_leaves_nothing_open() {
    let after = World::new().update(Keeps::Backup, |plan, backend| {
        let mut keep = |_| Some(ck_ui::upgrade::RollbackChoice::Keep);
        let (result, _) =
            crate::setup::wizard::execute_with(plan, backend, &mut |_| (), Some(&mut keep));
        let failure = result.unwrap_err();
        let offer = failure.report.evidence.last().unwrap();
        assert!(offer.detail.starts_with("offered; declined; "), "{offer}");
    });
    assert!(!after.has_old_program() && !after.is_unfinished());
    note(&after.data("state.db"), "days later");
    fs::write(after.root.join("aft"), "stopped").unwrap();
    after.recover();
    assert!(!after.has_old_program());
    assert_eq!(after.state(), "stopped");
    assert_eq!(notes(&after.data("state.db")).last().unwrap(), "days later");
    // The person can still take the update back.
    after.undo();
}

/// The service isn't running, and nobody has stopped it on purpose. The next
/// command needs no answer from it: it starts its modules by itself.
#[test]
fn an_update_is_finished_also_while_the_service_does_not_run() {
    for going_back in [false, true] {
        let after = World::new().update(Keeps::Backup, |_, mut backend| {
            let aft = place_and_start(&mut backend);
            if going_back {
                CUT_OFF_AFTER.set(Some(0));
                let _ = backend.rollback(aft);
            }
        });
        assert_eq!(after.cut_off, going_back);
        note(&after.data("state.db"), "by the new one");
        fs::write(after.root.join(switched_off_tests::SERVICE_OFF), "").unwrap();
        after.recover();
        assert!(!after.has_old_program());
        assert_eq!(
            notes(&after.data("state.db")).last().unwrap(),
            "by the new one"
        );
    }
}

/// What the module did before the update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Before {
    Runs,
    SwitchedOff,
    /// The person has stopped the whole service.
    ServiceStopped,
}

/// How the update ends if nothing cuts it off.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Ends {
    Works,
    /// The new version changes the data and then ends.
    BreaksAtTheStart,
    /// The new program doesn't answer to `--version`.
    BreaksBeforeTheStart,
}

const LATER: &str = "after the cut-off";

impl After {
    /// The computer starts again. The service starts what lies there, because it
    /// remembers no switch, and the module saves something.
    fn service_starts_again(&self) {
        for off in [
            switched_off_tests::SERVICE_OFF,
            crate::stack::STOPPED_MARKER,
        ] {
            let _ = fs::remove_file(self.root.join(off));
        }
        if !self.has_old_program() && format(&self.data("state.db")) == 1 {
            bring_data_forward(self.root.path());
        }
        note(&self.data("state.db"), LATER);
        fs::write(self.root.join("aft"), "again").unwrap();
    }

    /// `ck upgrade --undo` finds everything that it needs.
    fn undo(&self) {
        let windows = Windows::at(self.root.path(), None).unwrap();
        let result = windows.undo_with_test_stack();
        assert_eq!(
            result.outcome,
            crate::window::RevertOutcome::Reverted,
            "{}",
            result.human()
        );
        assert!(self.has_old_program());
        assert_eq!(format(&self.data("state.db")), 1);
    }
}

fn cut_off_at(before: Before, keeps: Keeps, ends: Ends, points: usize) -> After {
    let mut world = World::new();
    let root = world.fixture.root.path().to_owned();
    let backend = &mut world.fixture.backend;
    if ends == Ends::Works {
        fs::write(root.join("works"), "").unwrap();
    }
    if ends == Ends::BreaksBeforeTheStart {
        write_executable(
            &root.join("candidate-workspace-ck-aft/candidate"),
            b"#!/bin/sh\nexit 3\n",
        );
    }
    if before != Before::Runs {
        fs::write(root.join("aft"), "stopped").unwrap();
    }
    if before == Before::ServiceStopped {
        fs::write(root.join(switched_off_tests::SERVICE_OFF), "").unwrap();
        fs::write(root.join(crate::stack::STOPPED_MARKER), "").unwrap();
        backend.set_supervised_modules(BTreeSet::new());
        let paths = backend.runtime_paths().unwrap();
        let decision = crate::setup::protected::Decision::read(
            &root,
            crate::setup::runtime::RuntimePlatform::current(),
            &paths,
            &mut *backend.runner,
        )
        .unwrap();
        backend.set_lifecycle_decision(decision);
        assert!(backend.person_stopped());
    }
    world.update(keeps, |plan, mut backend| {
        backend.set_unattended();
        CUT_OFF_AFTER.set(Some(points));
        let _ = crate::setup::wizard::execute_reported(plan, backend, &mut |_| ());
    })
}

/// Wherever an update is cut off, and whatever happens until the next command.
fn check_cut_offs(before: Before, keeps: Keeps, ends: Ends) {
    for starts_again in [false, true] {
        for points in 0.. {
            let case = format!("{before:?}, {keeps:?}, {ends:?}, {starts_again}, {points}");
            let after = cut_off_at(before, keeps, ends, points);
            if !after.cut_off {
                assert!(points > 10, "{case}: nothing was cut off");
                break;
            }
            assert!(after.data("state.db").exists(), "{case}");
            if starts_again {
                after.service_starts_again();
            }
            let had_new_program = !after.has_old_program();
            // From now on, the new version would work.
            fs::write(after.root.join("works"), "").unwrap();
            after.recover();

            let old = after.has_old_program();
            assert!(!(old && had_new_program), "{case}: it was taken back");
            let data = format(&after.data("state.db"));
            assert!(!old || data == 1, "{case}: the old version finds new data");
            let saved = notes(&after.data("state.db"));
            assert_eq!(saved.contains(&LATER.into()), starts_again, "{case}");
            let is_on = after.state() != "stopped";
            assert_eq!(is_on, before == Before::Runs || starts_again, "{case}");
            if starts_again && !had_new_program && before != Before::Runs {
                assert_eq!(after.state(), "again", "{case}: it was stopped");
            }
            if !old && keeps == Keeps::Backup && !starts_again {
                after.undo();
            }
        }
    }
}

#[test]
fn an_update_that_was_cut_off_is_never_taken_back() {
    let mut cases = Vec::new();
    for before in [Before::Runs, Before::SwitchedOff, Before::ServiceStopped] {
        for keeps in [Keeps::Backup, Keeps::NoBackup] {
            for ends in [
                Ends::Works,
                Ends::BreaksAtTheStart,
                Ends::BreaksBeforeTheStart,
            ] {
                // Nothing starts a module that is off.
                if before == Before::Runs || ends != Ends::BreaksAtTheStart {
                    cases.push((before, keeps, ends));
                }
            }
        }
    }
    std::thread::scope(|scope| {
        for (before, keeps, ends) in cases {
            scope.spawn(move || check_cut_offs(before, keeps, ends));
        }
    });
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
        assert!(!after.is_unfinished());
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
            // It has never saved anything. The new version works, and the update
            // goes on with the other parts.
            fs::write(root.join("works"), "").unwrap();
            execute_upgrade(plan, &mut backend).unwrap();
        });
        assert_eq!(after.has_old_program(), appears);
        if appears {
            assert_eq!(after.starts(), NEW_THEN_OLD);
            assert_eq!(
                notes(&after.data("state.db")),
                ["before the update", "when it was stopped"]
            );
        } else {
            let first = Start {
                old: false,
                data: 0,
            };
            assert_eq!(after.starts(), [first]);
            assert!(!after.is_unfinished());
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
        assert!(!after.has_old_program());
        assert_eq!(
            (after.state().as_str(), after.starts()),
            ("stopped", vec![])
        );
    }
}
