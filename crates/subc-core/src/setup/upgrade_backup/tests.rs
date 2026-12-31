use super::*;
use crate::{
    setup::{
        install_journal::{bootstrap::FileRecovery, open_journal, Journal},
        UpgradeTarget,
    },
    window::{
        journal::Action,
        update::{ChangeAction, ChangeState, UpdateMetadata},
    },
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_release_index::kept;
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};
use std::{fs, io::Write};

fn record_fixture(root: &Path) -> UpgradeBackupPlan {
    let mut plan = UpgradeBackupPlan {
        root: root.into(),
        files: BTreeMap::new(),
        stores: Vec::new(),
        store_probes: BTreeMap::new(),
        helpers_before_stores: BTreeSet::new(),
        native_stores: BTreeMap::new(),
        data_changes: BTreeMap::new(),
        capture_error: None,
        names: BTreeSet::from(["Fixture".into()]),
        parts: BTreeSet::new(),
        settings: None,
        bytes: 0,
        kept_app_bytes: 0,
        nvidia_part_bytes: 0,
    };
    plan.file(root.join("module"), false, true);
    plan.file(root.join("companion"), false, true);
    plan
}

/// The kept app isn't in the backup, but the disk has to hold it as well.
#[test]
fn space_for_the_kept_app_counts_beside_the_backup() {
    let root = ScratchDir::new("upgrade-kept-app-space");
    let mut plan = record_fixture(root.path());
    plan.bytes = 10;
    assert_eq!(plan.needed_bytes(), 10);
    plan.kept_app_bytes = 32;
    assert_eq!(plan.needed_bytes(), 42);
    plan.nvidia_part_bytes = 100;
    assert_eq!(plan.needed_bytes(), 142);
    plan.kept_app_bytes = u64::MAX;
    assert_eq!(plan.needed_bytes(), u64::MAX);
    assert!(!plan.fits());
}

fn inventory(root: &Path) -> Inventory {
    Inventory::load_locked(
        root.join("installer-manifest.json"),
        "test",
        "fixture test",
        super::super::install_lock::WAIT,
    )
    .unwrap()
}

fn record_files(root: &Path, inventory: &mut Inventory, bytes: &[u8]) {
    let module = root.join("module");
    inventory.start_transaction().unwrap();
    inventory
        .transaction()
        .unwrap()
        .write(&module, bytes, 0o755)
        .unwrap();
    inventory.record(
        "managed-binary",
        &module,
        serde_json::Map::from_iter([("version".into(), "new".into())]),
    );
}

fn read_update(root: &Path) -> (PathBuf, UpdateMetadata) {
    let dir = fs::read_dir(root.join("windows"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    let update = UpdateMetadata::read(&dir).unwrap().unwrap();
    (dir, update)
}

const SETTINGS_BEFORE: &[u8] = b"{\"version\":1}\n";
const SETTINGS_AFTER: &[u8] = b"{\"version\":1,\"modules\":{}}\n";

fn settings_plan(
    root: &Path,
    inventory: &mut Inventory,
    replace_program: bool,
) -> UpgradeBackupPlan {
    let path = root.join("subc.jsonc");
    super::super::file_modes::write_atomic(&path, SETTINGS_BEFORE, 0o600, 0o600).unwrap();
    inventory.record("configuration", &path, serde_json::Map::new());
    inventory.save().unwrap();
    let bus = UpgradeTarget {
        component: Component::Core,
        binary: "ck-bus",
        module_id: Some("ckbus"),
    };
    let program = UpgradeTarget {
        component: Component::Core,
        binary: "ck-script-runner-python",
        module_id: None,
    };
    let destination = root.join("python-runner");
    let mut operations = vec![UpgradeOperation::ConfigureMessageBus { target: bus }];
    if replace_program {
        fs::write(&destination, b"old program").unwrap();
        operations.push(UpgradeOperation::ReplaceDestination { target: program });
    }
    let index = serde_json::from_value(json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": 1, "components": {},
    }))
    .unwrap();
    plan_backup_at(
        root.to_owned(),
        inventory,
        &UpgradePlan {
            operations,
            outcomes: Vec::new(),
        },
        &[ManagedUpgradeTarget {
            target: program,
            destination,
            installed_version: "1.0.0".into(),
            installed_archive_sha256: None,
            registration_channel_missing: false,
            waiting_archive_sha256: None,
        }],
        &index,
        None,
        false,
    )
    .unwrap()
}

fn write_bus_settings(root: &Path, inventory: &mut Inventory, bytes: &[u8], mode: u32) {
    upgrade_recording::named_settings_change("message bus", None, || {
        inventory.start_transaction().unwrap();
        inventory
            .transaction()
            .unwrap()
            .write(&root.join("subc.jsonc"), bytes, mode)
            .unwrap();
        inventory.commit_transaction(&mut FileRecovery).unwrap();
    });
}

#[test]
fn finished_upgrade_undo_does_not_touch_unchanged_bus_settings() {
    let dir = ScratchDir::new("unchanged-bus-with-program");
    let root = dir.path();
    let mut inventory = inventory(root);
    let backup = settings_plan(root, &mut inventory, true);
    backup
        .apply(None, true, || {
            assert!(read_update(root).1.title.contains("message bus"));
            write_bus_settings(root, &mut inventory, SETTINGS_BEFORE, 0o600);
            inventory.start_transaction().unwrap();
            inventory
                .transaction()
                .unwrap()
                .write(&root.join("python-runner"), b"new program", 0o755)
                .unwrap();
            inventory.commit_transaction(&mut FileRecovery).unwrap();
        })
        .unwrap();
    let (_, record) = read_update(root);
    assert!(record.finished_ms.is_some());
    assert!(
        record.title.starts_with("Updated CortexKit at "),
        "{}",
        record.title
    );
    let windows = Windows::at(root, None).unwrap();
    assert_eq!(
        windows.list().unwrap().windows[0].note.as_deref(),
        Some(record.title.as_str())
    );
    // A settings edit made after the update is not part of this undo at all.
    drop(inventory);
    let config = root.join("subc.jsonc");
    fs::write(&config, SETTINGS_AFTER).unwrap();
    let result = windows.undo_with_test_stack();
    assert_eq!(result.exit(), 0, "{}", result.human());
    assert_eq!(fs::read(config).unwrap(), SETTINGS_AFTER);
    assert_eq!(
        fs::read(root.join("python-runner")).unwrap(),
        b"old program"
    );
    assert_eq!(
        record
            .changes
            .iter()
            .filter(|change| change.state == ChangeState::Undone)
            .count(),
        1
    );
}

#[test]
fn finished_upgrade_retires_the_record_if_only_the_release_list_changed() {
    let dir = ScratchDir::new("unchanged-bus-and-release-list");
    let root = dir.path();
    let mut inventory = inventory(root);
    let backup = settings_plan(root, &mut inventory, false);
    let execution = backup
        .apply(None, true, || {
            write_bus_settings(root, &mut inventory, SETTINGS_BEFORE, 0o600);
            upgrade_recording::record(|recording| {
                recording.add(
                    None,
                    ChangeAction::ReleaseIndex {
                        before: None,
                        after: root.join("release-index/new"),
                        backup: None,
                    },
                )
            })
            .unwrap();
        })
        .unwrap();
    assert!(!execution.recorded);
    assert_eq!(execution.update_id, None);
    assert!(Windows::at(root, None)
        .unwrap()
        .open_upgrade_updates()
        .unwrap()
        .is_empty());
}

#[cfg(feature = "test-support")]
#[test]
fn release_only_refused_upgrade_leaves_the_previous_undo_available() {
    use super::super::index_publication::{
        publish,
        release_index_publication::{isolated, signed},
    };

    isolated(
        concat!(
            module_path!(),
            "::release_only_refused_upgrade_leaves_the_previous_undo_available"
        ),
        || {
            for backup in [true, false] {
                let root = ScratchDir::new("upgrade-release-only-refused");
                let root = root.path();
                fs::write(root.join("module"), b"old executable").unwrap();
                let plan = record_fixture(root);
                let hold = super::super::InstallHold::take(
                    &root.join("installer-manifest.json"),
                    "test",
                    std::time::Duration::ZERO,
                )
                .unwrap();
                let mut inventory = inventory(root);
                let first = plan
                    .apply(None, true, || {
                        record_files(root, &mut inventory, b"new executable");
                        inventory.commit_transaction(&mut FileRecovery).unwrap();
                    })
                    .unwrap();
                let first_id = first.update_id.unwrap();
                let newer = signed(2, &[]);
                let refused = plan
                    .apply(None, backup, || {
                        publish(&mut inventory, &newer).unwrap();
                        Err::<(), _>("the service refused the part before it changed")
                    })
                    .unwrap();
                assert!(refused.result.is_err());
                assert!(!refused.recorded);
                assert_eq!(refused.update_id, None);

                drop(inventory);
                drop(hold);
                let windows = Windows::at(root, None).unwrap();
                let list = windows.list().unwrap().windows;
                assert_eq!(list.len(), 1, "backup={backup}");
                assert_eq!(list[0].id, first_id);
                let undo = windows.undo_with_test_stack();
                assert_eq!(undo.exit(), 0, "{}", undo.human());
                assert_eq!(fs::read(root.join("module")).unwrap(), b"old executable");
                assert_eq!(
                    kept::read_kept_pair(&root.join("release-index"))
                        .unwrap()
                        .bytes,
                    newer.bytes
                );
            }
        },
    );
}

#[cfg(feature = "test-support")]
#[test]
fn release_only_filter_keeps_an_upgrade_with_one_real_change() {
    use super::super::index_publication::{
        publish,
        release_index_publication::{isolated, signed},
    };

    isolated(
        concat!(
            module_path!(),
            "::release_only_filter_keeps_an_upgrade_with_one_real_change"
        ),
        || {
            let root = ScratchDir::new("upgrade-release-and-part");
            let root = root.path();
            fs::write(root.join("module"), b"old executable").unwrap();
            let plan = record_fixture(root);
            let _hold = super::super::InstallHold::take(
                &root.join("installer-manifest.json"),
                "test",
                std::time::Duration::ZERO,
            )
            .unwrap();
            let mut inventory = inventory(root);
            let execution = plan
                .apply(None, true, || {
                    publish(&mut inventory, &signed(2, &[])).unwrap();
                    record_files(root, &mut inventory, b"new executable");
                    inventory.commit_transaction(&mut FileRecovery).unwrap();
                })
                .unwrap();
            assert!(execution.recorded);
            let (_, record) = read_update(root);
            assert!(record.changes.iter().any(|change| {
                change.state == ChangeState::Done
                    && matches!(change.action, ChangeAction::ReleaseIndex { .. })
            }));
            assert!(record.changes.iter().any(|change| {
                change.state == ChangeState::Done
                    && matches!(change.action, ChangeAction::Journal { .. })
            }));
        },
    );
}

#[test]
fn finished_upgrade_undo_keeps_changes_to_settings_content_or_mode() {
    let cases: &[(&[u8], u32)] = if cfg!(unix) {
        &[(SETTINGS_AFTER, 0o600), (SETTINGS_BEFORE, 0o640)]
    } else {
        &[(SETTINGS_AFTER, 0o600)]
    };
    for &(contents, mode) in cases {
        let dir = ScratchDir::new("changed-bus-settings");
        let root = dir.path();
        let mut inventory = inventory(root);
        let backup = settings_plan(root, &mut inventory, false);
        let execution = backup
            .apply(None, true, || {
                write_bus_settings(root, &mut inventory, contents, mode);
            })
            .unwrap();
        assert!(execution.recorded);
        assert!(read_update(root)
            .1
            .title
            .starts_with("Updated message bus at "));
        drop(inventory);
        let result = Windows::at(root, None).unwrap().undo_with_test_stack();
        assert_eq!(result.exit(), 0, "{}", result.human());
        let config = root.join("subc.jsonc");
        assert_eq!(fs::read(&config).unwrap(), SETTINGS_BEFORE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(config).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}

#[test]
fn interrupted_upgrade_undo_keeps_the_captured_settings_even_if_unchanged() {
    let dir = ScratchDir::new("interrupted-bus-settings");
    let root = dir.path();
    let mut inventory = inventory(root);
    let backup = settings_plan(root, &mut inventory, false);
    let execution = backup
        .apply(None, true, || {
            let contents = if cfg!(unix) {
                SETTINGS_BEFORE
            } else {
                SETTINGS_AFTER
            };
            write_bus_settings(root, &mut inventory, contents, 0o600);
            // A later operation has an open install journal. The update has not
            // reached its normal finish, so it must keep the original settings.
            inventory.start_transaction().unwrap();
        })
        .unwrap();
    assert_eq!(execution.finished_ms, None);
    let (window, record) = read_update(root);
    assert_eq!(record.changes[0].state, ChangeState::Done);
    assert_eq!(fs::read(window.join("saved/1")).unwrap(), SETTINGS_BEFORE);
    inventory.undo_transaction(&mut FileRecovery).unwrap();
    drop(inventory);
    let config = root.join("subc.jsonc");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The interrupted record still has the original mode, even though its
        // write set the same mode and bytes. Make restoration observable.
        fs::set_permissions(&config, fs::Permissions::from_mode(0o640)).unwrap();
    }
    let result = Windows::at(root, None).unwrap().undo_with_test_stack();
    assert_eq!(result.exit(), 0, "{}", result.human());
    assert_eq!(fs::read(&config).unwrap(), SETTINGS_BEFORE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(config).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn upgrade_backup_records_part_labels_before_running_the_update() {
    let root = ScratchDir::new("upgrade-record-parts");
    let mut plan = record_fixture(&root);
    plan.name_part(Component::Core);
    plan.name_part(Component::Mc);
    plan.apply(None, true, || {
        let (_, update) = read_update(&root);
        assert_eq!(update.parts, ["core", "mc"]);
        assert_eq!(update.finished_ms, None);
    })
    .unwrap();
}

#[test]
fn update_stop_removes_the_half_copied_backup() {
    use crate::setup::update_run::{accept_stop_for_test, Begin, STOPPED_SENTENCE};
    use std::{
        thread,
        time::{Duration, Instant},
    };

    let root = ScratchDir::new("upgrade-stop-backup");
    let source = fs::File::create(root.join("module")).unwrap();
    let size = 128 * 1024 * 1024;
    source.set_len(size).unwrap();
    drop(source);
    let plan = record_fixture(&root);
    let Begin::Started(run) = UpdateRun::begin_stoppable(&root).unwrap() else {
        panic!("a new run")
    };
    run.phase(crate::setup::update_run::Phase::Backup);
    let windows = root.join("windows");
    thread::scope(|scope| {
        let copying = scope.spawn(|| {
            plan.apply_for_run(None, true, Some(&run), || {
                panic!("a stopped update cannot apply")
            })
        });
        let partial = || {
            fs::read_dir(&windows)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .any(|entry| {
                    let copied = entry.path().join("saved/.before-0");
                    fs::metadata(copied).is_ok_and(|info| info.len() > 0 && info.len() < size)
                })
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if partial() {
                break;
            }
            assert!(
                !copying.is_finished() && Instant::now() < deadline,
                "saw staging with a partial backup file"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(accept_stop_for_test(&root, run.id()).unwrap(), Ok(()));
        assert!(copying
            .join()
            .unwrap()
            .unwrap_err()
            .contains(STOPPED_SENTENCE));
    });
    assert!(!fs::read_dir(windows)
        .unwrap()
        .flatten()
        .any(|entry| entry.path().is_dir()));
    assert!(!Journal::exists(&root.join("installer-manifest.json")).unwrap());
}

#[test]
fn upgrade_backup_preserves_files_stores_and_only_changed_inventory_rows() {
    let root = ScratchDir::new("upgrade-record-fixture");
    fs::write(root.join("module"), "old executable").unwrap();
    let data_folder = root.join("module-data");
    fs::create_dir(&data_folder).unwrap();
    let wal_db = data_folder.join("state.db");
    let sqlite = rusqlite::Connection::open(&wal_db).unwrap();
    sqlite.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE records (value TEXT); INSERT INTO records VALUES ('only in WAL');").unwrap();
    let store_plan = store_snapshot::plan(
        &data_folder,
        &BTreeMap::new(),
        &BTreeMap::from([("state.db".into(), 2), ("new.db".into(), 2)]),
    )
    .unwrap();
    let mut plan = record_fixture(&root);
    plan.stores.push(("module".into(), store_plan));
    let mut inventory = inventory(&root);
    let unrelated = root.join("unrelated");
    inventory.record("managed-binary", &unrelated, serde_json::Map::new());
    inventory.save().unwrap();
    let execution = plan
        .apply(None, true, || {
            record_files(&root, &mut inventory, b"next executable");
            inventory
                .transaction()
                .unwrap()
                .write(&root.join("companion"), b"new companion", 0o755)
                .unwrap();
            upgrade_recording::record(|recording| recording.stores_in_use("module")).unwrap();
            inventory.commit_transaction(&mut FileRecovery).unwrap();
        })
        .unwrap();
    let (dir, update) = read_update(&root);
    assert_eq!(update.finished_ms, execution.finished_ms);
    assert!(execution.finished_ms.is_some());
    assert!(execution.recorded);
    assert!(update
        .changes
        .iter()
        .all(|item| item.state == ChangeState::Done));
    let rows = update
        .changes
        .iter()
        .filter_map(|item| match &item.action {
            ChangeAction::Inventory {
                path,
                before,
                after,
                ..
            } => Some((path.clone(), before.clone(), after.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, root.join("module"));
    assert_eq!(rows[0].1, None);
    assert_eq!(rows[0].2.as_ref().unwrap()["version"], "new");
    assert!(update.changes.iter().any(|item| matches!(&item.action, ChangeAction::AbsentStore { relative, .. } if relative == "new.db")));
    let windows = Windows::at(&root, None).unwrap();
    let snapshot = windows
        .snapshot(dir.file_name().unwrap().to_str().unwrap())
        .unwrap();
    assert_eq!(snapshot.steps.len(), 3);
    assert!(matches!(
        snapshot.steps[0].step.action,
        Action::Store {
            snapshot_transfer: crate::window::journal::SnapshotTransfer::Moved,
            ..
        }
    ));
    assert!(matches!(
        snapshot.steps[2].step.action,
        Action::File {
            before: None,
            after: Some(_),
            ..
        }
    ));
    let saved = rusqlite::Connection::open(dir.join("saved/1/snapshot")).unwrap();
    assert_eq!(
        saved
            .query_row("SELECT value FROM records", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "only in WAL"
    );
    assert_eq!(
        fs::read_to_string(dir.join("saved/2")).unwrap(),
        "old executable"
    );
}

#[test]
fn upgrade_undo_restores_the_renamed_mc_release_store_and_binary() {
    check_mc_release_rename_undo(false);
}

#[test]
fn upgrade_undo_discards_the_new_mc_store_floor_without_a_binary_format_map() {
    check_mc_release_rename_undo(true);
}

#[test]
fn upgrade_undo_checks_named_formats_and_store_floors_against_the_prior_release() {
    for (prior, store_floor, refusal) in [
        (Some(2), 3, None),
        (Some(3), 3, None),
        (
            Some(1),
            3,
            Some("agent-grants floor 2, restored image reads 1"),
        ),
        (
            None,
            3,
            Some("agent-grants floor 2, restored image reads nothing"),
        ),
        (
            Some(2),
            4,
            Some("state.sqlite floor 4, restored image reads 3"),
        ),
    ] {
        check_prior_formats(prior, store_floor, None, refusal);
    }
}

/// A signed list that names the prior program, and where it is found.
#[derive(Clone, Copy, PartialEq)]
enum List {
    /// The current list when the update began.
    AtTheUpdate,
    /// Only the update's folder has it. An older `ck` made that update.
    InTheWindow,
    /// It lists the same release with another program.
    OfAnotherProgram,
}

fn list_key() -> SigningKey {
    SigningKey::from_bytes(&[0x35; 32])
}

fn keep_list(root: &Path, program: &str) {
    let platform = super::super::PlatformObservation::current().to_string();
    let name = format!("ck-synapse-worker-llama{}", std::env::consts::EXE_SUFFIX);
    let asset = |name: &str, sha256: &str| {
        json!({(name): {
            "url": "https://example.invalid/part.zip", "sha256": "0".repeat(64),
            "executable_sha256": sha256,
        }})
    };
    let bytes = serde_json::to_vec(&json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": 1,
        "components": {
            "aft": {
                "version": "1.0.0", "release": "v1.0.0", "formats": {"agent-grants": 9},
                "assets": {(platform.as_str()): asset("ck-aft", &"1".repeat(64))},
            },
            "synapse": {
                "version": "1.0.0", "release": "v1.0.0", "formats": {"agent-grants": 2},
                "assets": {(platform.as_str()): asset(&name, program)},
            },
        }
    }))
    .unwrap();
    let signature = STANDARD.encode(list_key().sign(&bytes).to_bytes());
    fs::create_dir_all(root).unwrap();
    let staged = kept::stage_generation(root, &bytes, &signature).unwrap();
    kept::swap_current(root, &staged).unwrap();
}

/// A program that an older `ck` installed has no formats in its row. The signed
/// lists on this computer know them, and only for exactly that program.
#[test]
fn upgrade_undo_takes_missing_formats_from_the_list_that_names_the_prior_program() {
    const CHILD: &str = "CK_UNDO_LISTED_FORMATS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let test = format!(
            "{}::upgrade_undo_takes_missing_formats_from_the_list_that_names_the_prior_program",
            module_path!()
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                test.strip_prefix("subc_core::").unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(
                "CK_TEST_RELEASE_INDEX_PUBKEY",
                STANDARD.encode(list_key().verifying_key()),
            )
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && said.contains("1 passed"),
            "{said}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let unknown = Some("agent-grants floor 2, restored image reads nothing");
    check_prior_formats(None, 3, Some(List::AtTheUpdate), None);
    check_prior_formats(None, 3, Some(List::InTheWindow), None);
    check_prior_formats(None, 3, Some(List::OfAnotherProgram), unknown);
    // What the row says counts, not a list.
    let older = Some("agent-grants floor 2, restored image reads 1");
    check_prior_formats(Some(1), 3, Some(List::InTheWindow), older);
}

fn check_prior_formats(
    prior: Option<u32>,
    store_floor: u32,
    list: Option<List>,
    refusal: Option<&str>,
) {
    use crate::{
        setup::{Component, UpgradeTarget},
        window::RevertOutcome,
    };

    let root = ScratchDir::new("upgrade-undo-named-formats");
    let bin = root.join("bin");
    subc_os::create_private_directory_exclusive(&bin).unwrap();
    let module = "synapse";
    let data_home = root.join("data");
    let folder = data_home.join("cortexkit").join(module);
    fs::create_dir_all(folder.parent().unwrap()).unwrap();
    subc_os::create_private_directory_exclusive(&folder).unwrap();
    let config = root.join("subc.jsonc");
    fs::write(
        &config,
        json!({"version":1,"storage":{"backend":"sqlite","data_home":data_home}}).to_string(),
    )
    .unwrap();

    let target = |binary, module_id| ManagedUpgradeTarget {
        target: UpgradeTarget {
            component: Component::Synapse,
            binary,
            module_id,
        },
        destination: bin.join(format!("{binary}{}", std::env::consts::EXE_SUFFIX)),
        installed_version: "1.0.0".into(),
        installed_archive_sha256: None,
        registration_channel_missing: false,
        waiting_archive_sha256: None,
    };
    let primary = target("ck-synapse", Some(module));
    let companion = target("ck-synapse-worker-llama", None);
    let destination = &companion.destination;
    write_owned_fixture_file(destination, b"prior executable");
    let mut inventory = inventory(&root);
    let program = super::super::components::digest_file(destination).unwrap();
    let mut row = json!({"stores":{"state.sqlite":3},"sha256":program});
    if let Some(prior) = prior {
        row["formats"] = json!({"agent-grants":prior});
    }
    inventory.record(
        "managed-binary",
        &primary.destination,
        row.as_object().unwrap().clone(),
    );
    inventory.record(
        "managed-binary",
        destination,
        json!({"formats":{"agent-grants":9}})
            .as_object()
            .unwrap()
            .clone(),
    );
    inventory.save().unwrap();

    let next: ReleaseIndex = serde_json::from_value(json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": 1,
        "components": {"synapse": {"release": "v2.0.0", "formats": {"agent-grants": 3}}}
    }))
    .unwrap();
    let grants = folder.join("agent-grants");
    write_owned_fixture_file(&grants, br#"{"data":"not SQLite"}"#);
    if list == Some(List::AtTheUpdate) {
        keep_list(&root.join("release-index"), &program);
    }
    let mut plan = record_fixture(&root);
    plan.files.clear();
    plan.plan_binary(&companion, super::super::components::host_alpha_target())
        .unwrap();
    plan.plan_module_stores(
        &next,
        &inventory,
        &companion,
        Some(&primary),
        &config,
        module,
    )
    .unwrap();
    assert!(
        plan.stores.is_empty(),
        "named formats must not plan snapshots"
    );

    plan.apply(None, true, || {
        inventory.start_transaction().unwrap();
        inventory
            .transaction()
            .unwrap()
            .write(destination, b"next executable", 0o755)
            .unwrap();
        inventory.commit_transaction(&mut FileRecovery).unwrap();
    })
    .unwrap();
    drop(inventory);
    let saved = || read_update(&root).0.join("saved").join("release-index");
    match list {
        Some(List::InTheWindow) => keep_list(&saved(), &program),
        Some(List::OfAnotherProgram) => keep_list(&saved(), &"2".repeat(64)),
        Some(List::AtTheUpdate) => {
            // The record has them, so the undo doesn't need the list any more.
            fs::remove_dir_all(root.join("release-index")).unwrap();
        }
        None => {}
    }
    #[cfg(windows)]
    replace_with_owned_fixture_file(destination);
    write_owned_fixture_file(
        &folder.join("format-floor.json"),
        json!({"floors":{"agent-grants":2,"state.sqlite":store_floor}})
            .to_string()
            .as_bytes(),
    );

    let result = Windows::at(&root, None).unwrap().undo_with_test_stack();
    if let Some(refusal) = refusal {
        assert_eq!(
            result.outcome,
            RevertOutcome::RefusedBeforeChange,
            "{}",
            result.human()
        );
        assert!(result.human().contains(refusal), "{}", result.human());
        assert_eq!(fs::read(destination).unwrap(), b"next executable");
    } else {
        assert_eq!(
            result.outcome,
            RevertOutcome::Reverted,
            "{}",
            result.human()
        );
        assert_eq!(fs::read(destination).unwrap(), b"prior executable");
    }
    assert_eq!(fs::read(&grants).unwrap(), br#"{"data":"not SQLite"}"#);
}

fn write_owned_fixture_file(path: &Path, bytes: &[u8]) {
    open_journal(path, true).unwrap().write_all(bytes).unwrap();
}

#[cfg(windows)]
fn replace_with_owned_fixture_file(path: &Path) {
    let staging = path.with_extension("owned-fixture");
    write_owned_fixture_file(&staging, &fs::read(path).unwrap());
    fs::rename(staging, path).unwrap();
}

fn check_mc_release_rename_undo(write_floor: bool) {
    use crate::{
        setup::{Component, UpgradeTarget},
        window::{journal::Role, RevertOutcome},
    };

    let root = ScratchDir::new("upgrade-undo-mc-rename");
    let binary = "ck-mc";
    // Undo checks that the binary's folder belongs to the current user. On an
    // elevated Windows runner the scratch folder itself belongs to
    // Administrators, so the binary goes in a private folder of its own.
    let bin = root.join("bin");
    subc_os::create_private_directory_exclusive(&bin).unwrap();
    let destination = bin.join(format!("{binary}{}", std::env::consts::EXE_SUFFIX));
    write_owned_fixture_file(&destination, b"old mc executable");
    let component = Component::Mc;
    let module = "magic-context";
    let data_home = root.join("data");
    let data_folder = data_home.join("cortexkit").join(module);
    fs::create_dir_all(data_folder.parent().unwrap()).unwrap();
    subc_os::create_private_directory_exclusive(&data_folder).unwrap();
    let config = root.join("subc.jsonc");
    fs::write(
        &config,
        json!({"version":1,"storage":{"backend":"sqlite","data_home":data_home}}).to_string(),
    )
    .unwrap();
    let context = data_folder.join("context.db");
    write_owned_fixture_file(&context, b"");
    let sqlite = rusqlite::Connection::open(&context).unwrap();
    // Keep the committed data in the WAL when the old module closes its database.
    sqlite
        .set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
    sqlite
        .execute_batch(
            "PRAGMA journal_mode=WAL;
         CREATE TABLE records (value TEXT);
         INSERT INTO records VALUES ('original chat in WAL');",
        )
        .unwrap();
    let sessions = data_folder.join("sessions.db");
    write_owned_fixture_file(&sessions, b"");
    rusqlite::Connection::open(&sessions)
        .unwrap()
        .execute_batch(
            "CREATE TABLE sessions (id INTEGER PRIMARY KEY); INSERT INTO sessions VALUES (1);",
        )
        .unwrap();
    let sessions_before = fs::read(&sessions).unwrap();

    let release = |version: &str, stores: Value| -> ReleaseIndex {
        serde_json::from_value(json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": 1,
            "components": {"mc": {"release": format!("mc-v{version}"), "version": version, "stores": stores}}
        })).unwrap()
    };
    let installed = release("1.0.0", json!({"context.db":114,"sessions.db":8}));
    let next = release("2.0.0", json!({"context.db":115,"mc.db":1,"sessions.db":8}));
    let installed_formats = installed
        .data_formats_for(component)
        .unwrap()
        .unwrap()
        .stores
        .unwrap();
    let next_formats = next
        .data_formats_for(component)
        .unwrap()
        .unwrap()
        .stores
        .unwrap();
    let mut inventory = inventory(&root);
    inventory.record(
        "managed-binary",
        &destination,
        json!({"component":"mc","version":"1.0.0","stores":installed_formats})
            .as_object()
            .unwrap()
            .clone(),
    );
    inventory.save().unwrap();

    let found = ManagedUpgradeTarget {
        target: UpgradeTarget {
            component,
            binary,
            module_id: Some(module),
        },
        destination: destination.clone(),
        installed_version: "1.0.0".into(),
        installed_archive_sha256: None,
        registration_channel_missing: false,
        waiting_archive_sha256: None,
    };
    let mut plan = UpgradeBackupPlan {
        root: root.path().to_owned(),
        files: BTreeMap::new(),
        stores: Vec::new(),
        store_probes: BTreeMap::new(),
        helpers_before_stores: BTreeSet::new(),
        native_stores: BTreeMap::new(),
        data_changes: BTreeMap::new(),
        capture_error: None,
        names: BTreeSet::from(["Magic Context".into()]),
        parts: BTreeSet::new(),
        settings: None,
        bytes: 0,
        kept_app_bytes: 0,
        nvidia_part_bytes: 0,
    };
    plan.file(destination.clone(), false, true);
    plan.files.get_mut(&destination).unwrap().module = Some(module.into());
    plan.plan_module_stores(&next, &inventory, &found, Some(&found), &config, module)
        .unwrap();
    assert!(plan.bytes > 0);
    plan.apply(None, true, || {
        inventory.start_transaction().unwrap();
        inventory
            .transaction()
            .unwrap()
            .write(&destination, b"new mc executable", 0o755)
            .unwrap();
        inventory
            .update_owned_string("managed-binary", &destination, "version", "2.0.0".into())
            .unwrap();
        inventory
            .update_owned_field(
                "managed-binary",
                &destination,
                "stores",
                Some(json!(next_formats)),
            )
            .unwrap();
        upgrade_recording::record(|recording| recording.stores_in_use(module)).unwrap();
        inventory.commit_transaction(&mut FileRecovery).unwrap();
    })
    .unwrap();
    drop(inventory);
    sqlite.close().unwrap();

    // An elevated Windows token can assign Administrators ownership to the
    // installer transaction's new binary and to SQLite's sidecars. Keep the
    // recorded bytes but use the current user's ownership for undo.
    #[cfg(windows)]
    {
        replace_with_owned_fixture_file(&destination);
        for sidecar in ["context.db-wal", "context.db-shm"] {
            replace_with_owned_fixture_file(&data_folder.join(sidecar));
        }
    }

    let windows = Windows::at(&root, None).unwrap();
    let (dir, update) = read_update(&root);
    let snapshot = windows
        .snapshot(dir.file_name().unwrap().to_str().unwrap())
        .unwrap();
    assert_eq!(
        snapshot.steps.len(),
        2,
        "only the changed store and binary are saved"
    );
    // The journal records the canonical store path: /private/tmp on macOS and a
    // \\?\ long path on Windows, where the test built a plain temporary path.
    let canonical_context = std::fs::canonicalize(context.parent().unwrap())
        .unwrap()
        .join(context.file_name().unwrap());
    assert_eq!(snapshot.steps[0].step.target, canonical_context);
    assert!(matches!(
        snapshot.steps[0].step.action,
        Action::Store { .. }
    ));
    assert_eq!(snapshot.steps[1].step.role, Some(Role::Binary));
    assert_eq!(snapshot.steps[1].step.module.as_deref(), Some(module));
    let absent = update
        .changes
        .iter()
        .filter_map(|change| match &change.action {
            ChangeAction::AbsentStore { relative, .. } => Some((relative.as_str(), change.state)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(absent, [("mc.db", ChangeState::Done)]);
    assert_eq!(update.native_stores[module].formats, installed_formats);
    assert_eq!(fs::read(&destination).unwrap(), b"new mc executable");

    for suffix in ["", "-wal", "-shm"] {
        fs::rename(
            data_folder.join(format!("context.db{suffix}")),
            data_folder.join(format!("mc.db{suffix}")),
        )
        .unwrap();
    }
    assert!(!context.exists());
    let floor = data_folder.join("format-floor.json");
    if write_floor {
        write_owned_fixture_file(&floor, br#"{"floors":{"mc.db":1}}"#);
    }

    let result = windows.undo_with_test_stack();
    assert_eq!(
        result.outcome,
        RevertOutcome::Reverted,
        "{}",
        result.human()
    );
    let restored =
        rusqlite::Connection::open_with_flags(&context, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    assert_eq!(
        restored
            .query_row("SELECT value FROM records", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "original chat in WAL"
    );
    for suffix in ["", "-wal", "-shm"] {
        assert!(!data_folder.join(format!("mc.db{suffix}")).exists());
    }
    assert!(!floor.exists());
    assert_eq!(fs::read(&sessions).unwrap(), sessions_before);
    assert_eq!(fs::read(&destination).unwrap(), b"old mc executable");
    let disk = Inventory::load_snapshot(root.join("installer-manifest.json"), "test").unwrap();
    let row = disk.entry_for_path("managed-binary", &destination).unwrap();
    assert_eq!(row["version"], "1.0.0");
    assert_eq!(row["stores"], json!(installed_formats));
}

#[test]
fn upgrade_backup_inline_rollback_marks_only_the_rolled_back_transaction_undone() {
    let root = ScratchDir::new("upgrade-record-inline");
    fs::write(root.join("module"), "old executable").unwrap();
    let mut inventory = inventory(&root);
    let plan = record_fixture(&root);
    let execution = plan
        .apply(None, true, || {
            inventory.start_transaction().unwrap();
            inventory
                .transaction()
                .unwrap()
                .write(&root.join("companion"), b"new companion", 0o755)
                .unwrap();
            inventory.commit_transaction(&mut FileRecovery).unwrap();
            record_files(&root, &mut inventory, b"failing executable");
            inventory.undo_transaction(&mut FileRecovery).unwrap();
        })
        .unwrap();
    let (_, update) = read_update(&root);
    assert!(execution.finished_ms.is_some());
    assert_eq!(
        update
            .changes
            .iter()
            .map(|item| item.state)
            .collect::<Vec<_>>(),
        [ChangeState::Done, ChangeState::Undone]
    );
    assert_eq!(
        fs::read_to_string(root.join("module")).unwrap(),
        "old executable"
    );
    assert!(!Journal::exists(inventory.manifest()).unwrap());
}

#[test]
fn upgrade_backup_declined_transaction_finishes_at_recovery_but_unrelated_recovery_continues() {
    let root = ScratchDir::new("upgrade-record-declined");
    fs::write(root.join("module"), "old executable").unwrap();
    let mut inventory = inventory(&root);
    let mut recovery = FileRecovery;
    inventory.start_transaction().unwrap();
    assert!(recover(&root, || Journal::open(inventory.manifest())
        .unwrap()
        .unwrap()
        .recover(&mut recovery)
        .map(|_| ()))
    .unwrap()
    .is_none());
    inventory.suspend_transaction();
    let plan = record_fixture(&root);
    let execution = plan
        .apply(None, true, || {
            inventory.start_transaction().unwrap();
            inventory
                .transaction()
                .unwrap()
                .write(&root.join("companion"), b"new companion", 0o755)
                .unwrap();
            inventory.commit_transaction(&mut recovery).unwrap();
            record_files(&root, &mut inventory, b"unconfirmed executable");
            inventory.leave_transaction_unconfirmed().unwrap();
        })
        .unwrap();
    let (dir, mut update) = read_update(&root);
    assert_eq!(execution.finished_ms, None);
    assert!(execution.recorded);
    assert_eq!(update.finished_ms, None);
    assert!(Journal::exists(inventory.manifest()).unwrap());
    assert!(update
        .changes
        .iter()
        .any(|item| item.state == ChangeState::Planned));
    // Model a process that has exited before the next locked invocation.
    update.owner.as_mut().unwrap().start_time += 1;
    update.write(&dir).unwrap();
    let finished = recover(&root, || {
        Journal::open(inventory.manifest())
            .unwrap()
            .unwrap()
            .recover(&mut recovery)
            .map(|_| ())
    })
    .unwrap()
    .unwrap();
    assert!(finished.is_some());
    assert!(!Journal::exists(inventory.manifest()).unwrap());
    assert_eq!(read_update(&root).1.finished_ms, finished);
}

#[test]
fn upgrade_backup_records_damage_before_applying_without_selecting_a_copy() {
    let root = ScratchDir::new("upgrade-record-bad-store");
    fs::write(root.join("module"), "old executable").unwrap();
    fs::write(root.join("bad.db"), "not SQLite").unwrap();
    let mut plan = record_fixture(&root);
    plan.stores.push((
        "module".into(),
        store_snapshot::plan(
            &root,
            &BTreeMap::new(),
            &BTreeMap::from([("bad.db".into(), 1)]),
        )
        .unwrap(),
    ));
    let result = plan
        .apply(None, true, || {
            let (_, update) = read_update(root.path());
            assert_eq!(
                update.damaged_stores["module"],
                BTreeSet::from(["bad.db".into()])
            );
            assert!(update.changes.is_empty());
        })
        .unwrap();
    assert!(!result.recorded);
    assert!(fs::read_dir(root.join("windows"))
        .unwrap()
        .all(|entry| !entry.unwrap().path().is_dir()));
    assert_eq!(
        fs::read_to_string(root.join("module")).unwrap(),
        "old executable"
    );
}

#[test]
fn upgrade_backup_keeps_the_exact_reserve_and_refuses_unknown_space() {
    assert!(fits(Some(RESERVE + 83), 83));
    assert!(!fits(Some(RESERVE + 82), 83));
    assert!(!fits(Some(3), u64::MAX));
    assert!(!fits(None, 0));
}

#[test]
fn upgrade_backup_unbacked_attempt_preserves_old_copies_until_commit() {
    let root = ScratchDir::new("upgrade-backup-after-commit");
    fs::write(root.join("module"), "old executable").unwrap();
    let plan = record_fixture(&root);
    let mut inventory = inventory(&root);
    plan.apply(None, true, || {
        record_files(&root, &mut inventory, b"backed update");
        inventory.commit_transaction(&mut FileRecovery).unwrap();
    })
    .unwrap();
    let (first, _) = read_update(&root);
    let saved = first.join("saved/1");
    plan.apply(None, false, || {
        assert_eq!(fs::read(&saved).unwrap(), b"old executable");
        record_files(&root, &mut inventory, b"rolled back");
        inventory.undo_transaction(&mut FileRecovery).unwrap();
    })
    .unwrap();
    assert_eq!(fs::read(&saved).unwrap(), b"old executable");
    plan.apply(None, false, || {
        assert!(saved.is_file());
        record_files(&root, &mut inventory, b"unbacked update");
        inventory.commit_transaction(&mut FileRecovery).unwrap();
    })
    .unwrap();
    assert!(!saved.exists());
    assert!(Windows::at(&root, None)
        .unwrap()
        .open_upgrade_updates()
        .unwrap()
        .is_empty());
    let closed = fs::read_dir(root.join("windows"))
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            path.is_dir()
                .then(|| UpdateMetadata::read(&path).unwrap().unwrap())
        })
        .collect::<Vec<_>>();
    assert_eq!(closed.len(), 2);
    assert_eq!(
        closed.iter().filter(|meta| meta.unbacked_committed).count(),
        1
    );
}

/// After a few weeks nearly every part has an update at once. How many there are
/// must not decide whether an update starts.
#[test]
fn an_update_of_every_part_is_recorded_under_a_short_title() {
    let every: BTreeSet<String> = crate::setup::Component::ALL
        .into_iter()
        .map(|component| component.person_name().into())
        .collect();
    let root = ScratchDir::new("upgrade-every-part");
    fs::write(root.join("module"), "old executable").unwrap();
    let mut plan = record_fixture(&root);
    plan.names = every.clone();
    let mut inventory = inventory(&root);
    plan.apply(None, true, || {
        record_files(&root, &mut inventory, b"new executable");
        inventory.commit_transaction(&mut FileRecovery).unwrap();
    })
    .unwrap();
    let (_, update) = read_update(&root);
    let rest = format!(" and {} more at ", every.len() - 4);
    assert!(update.title.contains(&rest), "{}", update.title);

    let titled = |names: &[&str]| {
        let names = names.iter().map(|name| (*name).to_owned()).collect();
        title(&names, "10:24")
    };
    assert_eq!(titled(&[]), "Updated CortexKit at 10:24");
    assert_eq!(titled(&["A"]), "Updated A at 10:24");
    assert_eq!(
        titled(&["A", "B", "C", "D", "E"]),
        "Updated A, B, C, D and E at 10:24"
    );
    assert_eq!(
        titled(&["A", "B", "C", "D", "E", "F"]),
        "Updated A, B, C, D and 2 more at 10:24"
    );
}

#[test]
fn a_long_title_is_cut_and_the_update_still_starts() {
    let root = ScratchDir::new("upgrade-long-title");
    let windows = Windows::at(&root, None).unwrap();
    let set = windows.lock_updates().unwrap();
    let title = format!("Updated\n{} at 10:24", "ä".repeat(300));
    let mut recording = set
        .stage(title, 1_700_000_000_000)
        .unwrap()
        .publish()
        .unwrap();
    recording
        .add(
            None,
            ChangeAction::Restart {
                module: "worker".into(),
            },
        )
        .unwrap();
    set.finish(recording, 1_700_000_000_000).unwrap();
    // The reader of the journal checks the length again.
    let title = set.open().unwrap()[0].1.as_ref().unwrap().title.clone();
    assert_eq!(title.chars().count(), 200, "{title}");
    assert!(title.starts_with("Updatedää") && title.ends_with("ä…"));
}

#[test]
fn upgrade_backup_sequence_orders_later_publication_even_when_wall_time_goes_back() {
    let root = ScratchDir::new("upgrade-sequence");
    let windows = Windows::at(&root, None).unwrap();
    let set = windows.lock_updates().unwrap();
    let publish = |title: &str, time| {
        let mut recording = set.stage(title.into(), time).unwrap().publish().unwrap();
        recording
            .add(
                None,
                ChangeAction::Restart {
                    module: "worker".into(),
                },
            )
            .unwrap();
        set.finish(recording, time).unwrap();
    };
    publish("first", 1_700_000_100_000);
    publish("second", 1_700_000_000_000);
    assert_eq!(
        set.open()
            .unwrap()
            .into_iter()
            .map(|(_, meta)| meta.unwrap().title)
            .collect::<Vec<_>>(),
        ["second", "first"]
    );
}

#[test]
fn upgrade_backup_matching_live_owner_prevents_unrecorded_recovery() {
    let root = ScratchDir::new("upgrade-backup-active-owner");
    let plan = record_fixture(&root);
    let mut inventory = inventory(&root);
    plan.apply(None, true, || {
        record_files(&root, &mut inventory, b"pending update");
        inventory.leave_transaction_unconfirmed().unwrap();
    })
    .unwrap();
    let error = recover(&root, || panic!("must not recover outside the recorder")).unwrap_err();
    assert!(error.contains("may be active"), "{error}");
    assert!(Journal::exists(inventory.manifest()).unwrap());
}

#[test]
fn upgrade_backup_journals_existing_and_new_catalog_directories() {
    for existing in [false, true] {
        let root = ScratchDir::new("upgrade-backup-catalog");
        let target = root.join("plexus/catalog");
        let candidate = root.join("candidate");
        fs::create_dir(&candidate).unwrap();
        fs::write(candidate.join("catalog.json"), "new catalog").unwrap();
        if existing {
            fs::create_dir_all(&target).unwrap();
            fs::write(target.join("catalog.json"), "old catalog").unwrap();
        }
        let mut plan = record_fixture(&root);
        plan.file(target.clone(), true, false);
        let mut inventory = inventory(&root);
        plan.apply(None, true, || {
            use crate::setup::install_journal::directory;
            inventory.start_transaction().unwrap();
            let before = directory::digest(&target).unwrap();
            directory::place(
                inventory.transaction().unwrap().journal(),
                &target,
                &candidate,
                before,
            )
            .unwrap();
            inventory.commit_transaction(&mut FileRecovery).unwrap();
        })
        .unwrap();
        let (dir, _) = read_update(&root);
        let snapshot = Windows::at(&root, None)
            .unwrap()
            .snapshot(dir.file_name().unwrap().to_str().unwrap())
            .unwrap();
        assert!(
            matches!(&snapshot.steps[0].step.action, Action::Bundle { before, .. } if before.is_some() == existing)
        );
        if existing {
            assert_eq!(
                fs::read(dir.join("saved/1/catalog.json")).unwrap(),
                b"old catalog"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn macos_menu_upgrade_undo_restores_the_entire_bundle_and_inventory() {
    use crate::setup::{
        install_journal::{
            bundle::{self, tests::Runner},
            system::SystemRecovery,
        },
        model::{AlphaTarget, Component, UpgradeTarget},
        runtime::{session_runtime_paths, RuntimePlatform},
    };

    let scratch = ScratchDir::new("upgrade-backup-menu");
    let root = fs::canonicalize(scratch.path()).unwrap();
    let target = root.join("bin/CortexKit.app");
    let candidate = root.join("candidate");
    let executable = "Contents/MacOS/ck-menu";
    let destination = target.join(executable);
    for (tree, icon) in [(&target, b"old"), (&candidate, b"new")] {
        fs::create_dir_all(tree.join("Contents/MacOS")).unwrap();
        fs::write(tree.join(executable), b"same executable in both releases").unwrap();
        fs::write(tree.join("Contents/icon.icns"), icon).unwrap();
    }
    let mut inventory = inventory(&root);
    let old_archive = "01".repeat(32);
    let new_archive = "02".repeat(32);
    inventory.record(
        "managed-binary",
        &destination,
        serde_json::Map::from_iter([
            ("component".into(), "core".into()),
            ("archive_sha256".into(), old_archive.clone().into()),
        ]),
    );
    inventory.save().unwrap();
    let mut plan = record_fixture(&root);
    plan.files.clear();
    plan.plan_binary(
        &ManagedUpgradeTarget {
            target: UpgradeTarget {
                component: Component::Core,
                binary: "ck-menu",
                module_id: None,
            },
            destination: destination.clone(),
            installed_version: "1.0.0".into(),
            installed_archive_sha256: None,
            registration_channel_missing: false,
            waiting_archive_sha256: None,
        },
        AlphaTarget::DarwinArm64,
    )
    .unwrap();
    let before = bundle::tree_digest(&target).unwrap();
    let after = bundle::tree_digest(&candidate).unwrap();
    assert_ne!(
        before, after,
        "the resources changed even though the executable did not"
    );
    let execution = plan
        .apply(None, true, || {
            let platform = RuntimePlatform::Macos;
            let paths = session_runtime_paths(platform, &root.join("bin"), &root).unwrap();
            let mut recovery = SystemRecovery {
                module_control: None,
                lifecycle: Default::default(),
                executable: &paths.daemon,
                connection: None,
                platform,
                paths: &paths,
                runner: &mut Runner,
            };
            inventory.start_transaction().unwrap();
            bundle::place(
                inventory.transaction().unwrap().journal(),
                &target,
                &candidate,
                recovery.runner,
            )
            .unwrap();
            inventory
                .update_owned_string(
                    "managed-binary",
                    &destination,
                    "archive_sha256",
                    new_archive,
                )
                .unwrap();
            inventory.commit_transaction(&mut recovery).unwrap();
        })
        .unwrap();
    assert!(execution.recorded);
    drop(inventory);
    let (dir, _) = read_update(&root);
    let windows = Windows::at(&root, None).unwrap();
    let snapshot = windows
        .snapshot(dir.file_name().unwrap().to_str().unwrap())
        .unwrap();
    assert_eq!(snapshot.steps.len(), 1);
    let step = &snapshot.steps[0].step;
    assert_eq!(step.target, target);
    assert!(
        matches!(&step.action, Action::Bundle { before: old, after: new }
        if *old == before && Some(new.as_str()) == after.as_deref())
    );
    assert_eq!(
        fs::read(dir.join("saved/1/Contents/icon.icns")).unwrap(),
        b"old"
    );
    assert_eq!(fs::read(target.join("Contents/icon.icns")).unwrap(), b"new");
    let result = windows.undo_with_test_stack();
    assert_eq!(
        result.outcome,
        crate::window::RevertOutcome::Reverted,
        "{}",
        result.human()
    );
    assert_eq!(fs::read(target.join("Contents/icon.icns")).unwrap(), b"old");
    let disk = Inventory::load_snapshot(root.join("installer-manifest.json"), "test").unwrap();
    let row = disk.entry_for_path("managed-binary", &destination).unwrap();
    assert_eq!(row["archive_sha256"], old_archive);
}

#[test]
fn upgrade_backup_labels_the_primary_binary_for_store_floor_checks() {
    let root = ScratchDir::new("upgrade-backup-module-role");
    let module = root.join("module");
    fs::write(&module, "old executable").unwrap();
    let mut plan = record_fixture(&root);
    plan.files.get_mut(&module).unwrap().module = Some("worker".into());
    let mut inventory = inventory(&root);
    plan.apply(None, true, || {
        record_files(&root, &mut inventory, b"new executable");
        inventory.commit_transaction(&mut FileRecovery).unwrap();
    })
    .unwrap();
    let (dir, _) = read_update(&root);
    let snapshot = Windows::at(&root, None)
        .unwrap()
        .snapshot(dir.file_name().unwrap().to_str().unwrap())
        .unwrap();
    assert_eq!(snapshot.steps[0].step.module.as_deref(), Some("worker"));
    assert_eq!(
        snapshot.steps[0].step.role,
        Some(crate::window::journal::Role::Binary)
    );
}

#[cfg(unix)]
#[test]
fn a_backup_takes_the_data_that_the_service_uses_not_the_terminals() {
    let root = cortexkit_test_support::ScratchDir::new("backup-data-home");
    let (here, usual) = (root.join("here"), root.join("usual"));
    let look = |of_service: Option<&Path>, certain| {
        super::data_home_with(
            "claustrum",
            of_service.map(Path::to_path_buf),
            here.clone(),
            usual.clone(),
            certain,
        )
    };
    let chosen = |of_service| look(of_service, false).map(Option::unwrap);
    assert_eq!(chosen(None).unwrap(), here, "without data, as before");
    assert_eq!(look(None, true).unwrap(), None);
    assert_eq!(look(Some(&usual), true).unwrap(), Some(usual.clone()));
    std::fs::create_dir_all(usual.join("cortexkit/claustrum")).unwrap();
    assert_eq!(chosen(None).unwrap(), usual);
    assert_eq!(chosen(Some(&here)).unwrap(), here);
    std::fs::create_dir_all(here.join("cortexkit/claustrum")).unwrap();
    assert!(chosen(None).unwrap_err().contains("two folders"));
    assert_eq!(chosen(Some(&usual)).unwrap(), usual);
}

/// The settings that setup writes choose SQLite and name no folder. The folder
/// of the service counts then, and never the one of the terminal that updates.
#[test]
fn a_planned_backup_holds_the_data_of_the_service_not_of_the_terminal() {
    use crate::setup::{Component, UpgradeTarget};

    const TEST: &str = "setup::upgrade_backup::tests::a_planned_backup_holds_the_data_of_the_service_not_of_the_terminal";
    const CASE: &str = "CK_TEST_BACKUP_OF_THE_SERVICE";
    let Ok(case) = std::env::var(CASE) else {
        let mut cases = vec!["usual", "both", "settings"];
        // A Windows task names no folders.
        cases.extend(cfg!(unix).then_some("definition"));
        for case in cases {
            let home = ScratchDir::new("backup-of-the-service");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CASE, case)
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("LOCALAPPDATA", home.join("usual"))
                .env("XDG_DATA_HOME", home.join("terminal"))
                .env_remove("XDG_CONFIG_HOME")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{case}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    };

    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let usual = if cfg!(windows) {
        home.join("usual")
    } else {
        home.join(".local").join("share")
    };
    let terminal = home.join("terminal");
    let elsewhere = home.join("elsewhere");
    let module = "magic-context";
    let store = |data_home: &Path, value: &str| {
        let folder = data_home.join("cortexkit").join(module);
        fs::create_dir_all(&folder).unwrap();
        rusqlite::Connection::open(folder.join("context.db"))
            .unwrap()
            .execute_batch(&format!(
                "CREATE TABLE records (value TEXT); INSERT INTO records VALUES ('{value}');"
            ))
            .unwrap();
    };
    // The installation is in the terminal's folder, as setup placed it there.
    let root = terminal.join("cortexkit");
    fs::create_dir_all(&terminal).unwrap();
    subc_os::create_private_directory_exclusive(&root).unwrap();
    let bin = root.join("bin");
    subc_os::create_private_directory_exclusive(&bin).unwrap();
    let mut settings = json!({"version": 1, "storage": {"backend": "sqlite"}});
    let service = match case.as_str() {
        "usual" => &usual,
        "both" => {
            store(&terminal, "old");
            &usual
        }
        "settings" => {
            store(&usual, "old");
            settings["storage"]["data_home"] = json!(elsewhere);
            &elsewhere
        }
        _ => {
            store(&usual, "old");
            store(&terminal, "old");
            let folder = elsewhere.display();
            let (place, text) = if cfg!(target_os = "macos") {
                (
                    "Library/LaunchAgents/cortexkit.subc.plist",
                    format!("<plist><dict><key>EnvironmentVariables</key><dict><key>XDG_DATA_HOME</key><string>{folder}</string></dict></dict></plist>"),
                )
            } else {
                (
                    ".config/systemd/user/cortexkit-subc.service",
                    format!("[Service]\nEnvironment=\"XDG_DATA_HOME={folder}\"\n"),
                )
            };
            let definition = home.join(place);
            fs::create_dir_all(definition.parent().unwrap()).unwrap();
            fs::write(definition, text).unwrap();
            &elsewhere
        }
    };
    store(service, "of the service");
    let config = home.join("subc.jsonc");
    fs::write(&config, settings.to_string()).unwrap();

    let destination = bin.join(format!("ck-mc{}", std::env::consts::EXE_SUFFIX));
    write_owned_fixture_file(&destination, b"old executable");
    let mut inventory = inventory(&root);
    inventory.record("configuration", &config, serde_json::Map::new());
    inventory.record(
        "managed-binary",
        &destination,
        serde_json::Map::from_iter([("stores".into(), json!({"context.db": 114}))]),
    );
    inventory.save().unwrap();
    let target = UpgradeTarget {
        component: Component::Mc,
        binary: "ck-mc",
        module_id: Some(module),
    };
    let found = ManagedUpgradeTarget {
        target,
        destination: destination.clone(),
        installed_version: "1.0.0".into(),
        installed_archive_sha256: None,
        registration_channel_missing: false,
        waiting_archive_sha256: None,
    };
    let index: ReleaseIndex = serde_json::from_value(json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": 1,
        "components": {"mc": {
            "release": "mc-v2.0.0", "version": "2.0.0", "stores": {"context.db": 115},
        }},
    }))
    .unwrap();
    let plan = UpgradePlan {
        operations: vec![UpgradeOperation::ReplaceDestination { target }],
        outcomes: Vec::new(),
    };
    let backup = plan_backup_at(
        root.clone(),
        &inventory,
        &plan,
        &[found],
        &index,
        None,
        false,
    )
    .unwrap();
    if case == "both" {
        let error = backup
            .apply(None, true, || panic!("the data to back up isn't known"))
            .unwrap_err();
        assert!(error.contains("two folders"), "{error}");
        return;
    }
    assert_eq!(backup.capture_error(), None);
    assert_eq!(
        backup.native_stores[module].folder,
        service.join("cortexkit").join(module)
    );
    backup
        .apply(None, true, || {
            inventory.start_transaction().unwrap();
            inventory
                .transaction()
                .unwrap()
                .write(&destination, b"new executable", 0o755)
                .unwrap();
            inventory.commit_transaction(&mut FileRecovery).unwrap();
        })
        .unwrap();
    let (dir, update) = read_update(&root);
    assert!(!update
        .changes
        .iter()
        .any(|change| matches!(change.action, ChangeAction::AbsentStore { .. })));
    let value: String = rusqlite::Connection::open(dir.join("saved/1/snapshot"))
        .unwrap()
        .query_row("SELECT value FROM records", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "of the service", "{case}");
}

/// One floor file covers a database, which goes back, and a named format, which
/// has no copy. It goes back as a whole.
#[test]
fn upgrade_undo_never_lowers_the_floor_of_data_that_it_leaves_as_it_is() {
    use crate::{
        setup::{Component, UpgradeTarget},
        window::RevertOutcome,
    };

    for grants_change in [true, false] {
        let root = ScratchDir::new("upgrade-undo-shared-floor");
        let bin = root.join("bin");
        subc_os::create_private_directory_exclusive(&bin).unwrap();
        let module = "synapse";
        let data_home = root.join("data");
        let folder = data_home.join("cortexkit").join(module);
        fs::create_dir_all(folder.parent().unwrap()).unwrap();
        subc_os::create_private_directory_exclusive(&folder).unwrap();
        let config = root.join("subc.jsonc");
        fs::write(
            &config,
            json!({"version":1,"storage":{"backend":"sqlite","data_home":data_home}}).to_string(),
        )
        .unwrap();
        let store = folder.join("state.sqlite");
        write_owned_fixture_file(&store, b"");
        rusqlite::Connection::open(&store)
            .unwrap()
            .execute_batch("CREATE TABLE records (value TEXT);")
            .unwrap();
        let floor = folder.join("format-floor.json");
        let floors = |store: u32, grants: u32| {
            json!({"floors":{"state.sqlite":store,"grants":grants}}).to_string()
        };
        write_owned_fixture_file(&floor, floors(1, 1).as_bytes());

        let destination = bin.join(format!("ck-synapse{}", std::env::consts::EXE_SUFFIX));
        write_owned_fixture_file(&destination, b"prior executable");
        let found = ManagedUpgradeTarget {
            target: UpgradeTarget {
                component: Component::Synapse,
                binary: "ck-synapse",
                module_id: Some(module),
            },
            destination: destination.clone(),
            installed_version: "1.0.0".into(),
            installed_archive_sha256: None,
            registration_channel_missing: false,
            waiting_archive_sha256: None,
        };
        let mut inventory = inventory(&root);
        let row = json!({"stores":{"state.sqlite":1},"formats":{"grants":1}});
        inventory.record(
            "managed-binary",
            &destination,
            row.as_object().unwrap().clone(),
        );
        inventory.save().unwrap();
        let next: ReleaseIndex = serde_json::from_value(json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": 1,
            "components": {"synapse": {
                "release": "v2.0.0", "stores": {"state.sqlite": 2}, "formats": {"grants": 2},
            }}
        }))
        .unwrap();
        let mut plan = record_fixture(&root);
        plan.files.clear();
        plan.plan_binary(&found, super::super::components::host_alpha_target())
            .unwrap();
        plan.plan_module_stores(&next, &inventory, &found, Some(&found), &config, module)
            .unwrap();
        plan.apply(None, true, || {
            inventory.start_transaction().unwrap();
            inventory
                .transaction()
                .unwrap()
                .write(&destination, b"next executable", 0o755)
                .unwrap();
            upgrade_recording::record(|recording| recording.stores_in_use(module)).unwrap();
            inventory.commit_transaction(&mut FileRecovery).unwrap();
        })
        .unwrap();
        drop(inventory);
        #[cfg(windows)]
        replace_with_owned_fixture_file(&destination);
        let raised = floors(2, if grants_change { 2 } else { 1 });
        fs::write(&floor, &raised).unwrap();
        let after_update = fs::read(&store).unwrap();

        let result = Windows::at(&root, None).unwrap().undo_with_test_stack();
        let said = result.human();
        if grants_change {
            assert_eq!(result.outcome, RevertOutcome::RefusedBeforeChange, "{said}");
            for part in [
                Component::module_name(None, module),
                "this update can't be undone",
                "grants floor 2 would become 1",
            ] {
                assert!(said.contains(part), "{said}");
            }
            assert_eq!(fs::read(&destination).unwrap(), b"next executable");
            assert_eq!(fs::read_to_string(&floor).unwrap(), raised);
            assert_eq!(fs::read(&store).unwrap(), after_update);
        } else {
            assert_eq!(result.outcome, RevertOutcome::Reverted, "{said}");
            assert_eq!(fs::read(&destination).unwrap(), b"prior executable");
            assert_eq!(fs::read_to_string(&floor).unwrap(), floors(1, 1));
        }
    }
}
