use super::*;
use crate::window::update::{Change, ChangeAction, ChangeState, UpdateMetadata};
use serde_json::{json, Value};

const NEWER: &str = "19700101-000001-0001";

fn change(action: ChangeAction, state: ChangeState) -> Change {
    Change {
        action,
        state,
        transaction: None,
    }
}

fn journaled(index: usize, state: ChangeState) -> Change {
    change(ChangeAction::Journal { index }, state)
}

fn update(rig: &Rig, changes: Vec<Change>) {
    let mut metadata = UpdateMetadata::new("Updated Worker".into(), None);
    metadata.finished_ms = Some(100);
    metadata.changes = changes;
    metadata.write(&rig.dir).unwrap();
}

fn run(rig: &Rig) -> super::super::RevertResult {
    let plan = rig.windows.undo_candidates().unwrap().remove(0);
    rig.windows
        .undo_revert_with(&plan, &rig.env, &mut Vec::new())
}

fn inventory_rows(rig: &Rig, rows: &[Value]) {
    fs::write(
        rig.windows.root().join("installer-manifest.json"),
        json!({"schema_version": 1, "mutations": rows, "extra": "keep"}).to_string(),
    )
    .unwrap();
}

#[cfg(unix)]
fn daemon_update(rig: &Rig, saved_version: Option<&str>) -> (PathBuf, PathBuf) {
    fn build_info(daemon_version: Option<&str>) -> String {
        let body = daemon_version.map_or(
            json!({"core_version":"0.24.99"}),
            |version| json!({"daemon_version":version}),
        );
        format!("#!/bin/sh\n[ \"$1\" = --build-info ] || exit 1\nprintf '%s\\n' '{body}'\n")
    }
    let daemon = rig.windows.root().join("bin/ck-subc");
    fs::create_dir(daemon.parent().unwrap()).unwrap();
    let saved = build_info(saved_version);
    let installed = build_info(Some("0.60.0"));
    let step = rig.file(
        &daemon,
        Some(saved.as_bytes()),
        Some(installed.as_bytes()),
        None,
        None,
    );
    update(rig, vec![journaled(step, ChangeState::Done)]);
    let store = rig.windows.root().join("config-store/approved.json");
    fs::create_dir(store.parent().unwrap()).unwrap();
    (daemon, store)
}

#[cfg(unix)]
#[test]
fn upgrade_undo_version_floor_uses_the_saved_daemon_and_needs_no_store_key() {
    for (prior, allowed) in [
        (None, false),
        (Some("0.58.9"), false),
        (Some("0.59.0"), true),
        (Some("0.60.1"), true),
    ] {
        let rig = Rig::new();
        let (daemon, store) = daemon_update(&rig, prior);
        let installed = fs::read(&daemon).unwrap();
        fs::write(
            store,
            json!({"integrity":"sealed","mac":[0],"body":{"min_daemon_version":"0.59.0"}})
                .to_string(),
        )
        .unwrap();
        rig.env.skip_undo_prompt.set(!allowed);
        let result = run(&rig);
        if allowed {
            assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
            assert!(rig.env.happened("prompt"));
            assert_ne!(fs::read(daemon).unwrap(), installed);
        } else {
            assert_eq!(
                result.outcome,
                Outcome::RefusedBeforeChange,
                "{}",
                result.human()
            );
            assert_eq!(result.report.message.as_deref(), Some("The settings on this computer need version 0.59.0 of the CortexKit service or a later one, so this update can't be undone"));
            assert_eq!(fs::read(daemon).unwrap(), installed);
            assert!(!rig.env.happened("prompt"));
            assert!(!rig.env.happened("lock"));
            assert!(!rig.env.happened("stop/restart"));
        }
    }
}

/// The update that has just ended names its way back only if there is one.
#[cfg(unix)]
#[test]
fn an_undo_that_would_be_refused_is_known_before_anybody_asks_for_it() {
    let rig = Rig::new();
    let (_, store) = daemon_update(&rig, Some("0.58.9"));
    let id = rig.windows.undo_candidates().unwrap()[0]
        .snapshot
        .id
        .clone();
    let refusal = |id| rig.windows.undo_refusal_with(id, &rig.env);
    assert_eq!(refusal(Some(id.as_str())), None);
    fs::write(
        store,
        json!({"body":{"min_daemon_version":"0.59.0"}}).to_string(),
    )
    .unwrap();
    let expected = "The settings on this computer need version 0.59.0 of the CortexKit service or a later one, so this update can't be undone.";
    assert_eq!(refusal(Some(id.as_str())).as_deref(), Some(expected));
    assert_eq!(refusal(None).as_deref(), Some(expected));
    // Another update is the newest by now, so this says nothing about ours.
    assert_eq!(refusal(Some("20000101-000000-0000")), None);
    assert!(!rig.env.happened("prompt") && !rig.env.happened("lock"));
}

#[test]
fn data_that_the_old_version_cannot_read_refuses_before_the_question() {
    let rig = Rig::new();
    let binary = rig.windows.root().join("bin/worker");
    fs::create_dir(binary.parent().unwrap()).unwrap();
    let step = rig.file(
        &binary,
        Some(b"old"),
        Some(b"new"),
        Some("worker"),
        Some(Role::Binary),
    );
    update(&rig, vec![journaled(step, ChangeState::Done)]);
    let floor = rig.env.data.join("worker/format-floor.json");
    let refusal = || rig.windows.undo_refusal_with(None, &rig.env);
    assert_eq!(refusal(), None);

    put(&floor, FLOOR_2);
    // Without a list of what the old version reads, the sentence stays general.
    assert_eq!(refusal().as_deref(), Some("This update can't be undone."));
    rig.env.skip_undo_prompt.set(true);
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::RefusedBeforeChange);
    assert!(!rig.env.happened("prompt"));
    assert_eq!(fs::read(&binary).unwrap(), b"new");
}

#[cfg(unix)]
#[test]
fn upgrade_undo_rechecks_a_new_version_floor_after_the_stack_stops() {
    let rig = Rig::new();
    let (daemon, store) = daemon_update(&rig, Some("0.58.9"));
    let installed = fs::read(&daemon).unwrap();
    rig.env.change_on_stop.replace(Some(Box::new(move || {
        fs::write(
            store,
            json!({"body":{"min_daemon_version":"0.59.0"}}).to_string(),
        )
        .unwrap();
    })));
    rig.env.skip_undo_prompt.set(true);
    let result = run(&rig);
    assert_eq!(
        result.outcome,
        Outcome::StoppedPartWay,
        "{}",
        result.human()
    );
    assert!(result
        .human()
        .contains("need version 0.59.0 of the CortexKit service"));
    assert!(!rig.env.happened("prompt"));
    assert!(rig.env.happened("stop/restart"));
    assert!(!rig.env.happened("start"));
    assert_eq!(fs::read(daemon).unwrap(), installed);
}

#[cfg(unix)]
#[test]
fn upgrade_undo_refuses_an_unreadable_settings_store_but_not_an_absent_floor() {
    for (contents, allowed) in [
        (None, true),
        (Some("{\"body\":{}}"), true),
        (Some("[]"), false),
        (Some("truncated"), false),
    ] {
        let rig = Rig::new();
        let (_, store) = daemon_update(&rig, None);
        if let Some(contents) = contents {
            fs::write(store, contents).unwrap();
        }
        let result = run(&rig);
        if allowed {
            assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
        } else {
            assert_eq!(result.outcome, Outcome::RefusedBeforeChange);
            assert_eq!(
                result.report.message.as_deref(),
                Some("Can't read the settings store to check which versions of the service can read it")
            );
            assert!(!rig.env.happened("prompt"));
        }
    }
}

#[test]
fn upgrade_undo_retry_checks_the_running_daemon_without_stopping_it() {
    for platform in [
        RuntimePlatform::Macos,
        RuntimePlatform::Windows,
        RuntimePlatform::Linux,
    ] {
        let rig = Rig::new();
        rig.env.platform.set(Some(platform));
        let target = rig.work.join("worker");
        let step = rig.file(&target, Some(b"old"), Some(b"new"), None, None);
        update(&rig, vec![journaled(step, ChangeState::Done)]);
        let mut start = StackResult::default();
        start.exit = 1;
        start.daemon_unreachable = true;
        rig.env.start_reply.replace(Some(start));
        let failed = run(&rig);
        assert_eq!(failed.outcome, Outcome::StoppedPartWay);
        assert!(failed.human().contains("only retries starting the stack"));
        assert_eq!(fs::read(&target).unwrap(), b"old");

        rig.env.live.set(true);
        rig.env.events.borrow_mut().clear();
        let resumed = run(&rig);
        assert_eq!(resumed.outcome, Outcome::Reverted, "{}", resumed.human());
        assert!(rig.env.happened("running-health"));
        assert!(!rig.env.happened("stop/restart"));
        assert!(!rig.env.happened("start"));
        assert!(rig.env.live.get());
    }
}

#[test]
fn upgrade_undo_stop_failure_reports_the_surviving_process() {
    let rig = Rig::new();
    let target = rig.work.join("worker");
    let step = rig.file(&target, Some(b"old"), Some(b"new"), None, None);
    update(&rig, vec![journaled(step, ChangeState::Done)]);
    rig.env.fail_stop.set(true);
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::StoppedPartWay);
    let message = result.report.message.unwrap();
    assert!(
        message.starts_with("could not stop the stack: worker (process 123) is still running."),
        "{message}"
    );
    assert_eq!(fs::read(&target).unwrap(), b"new");
}

#[cfg(unix)]
#[test]
fn upgrade_undo_cannot_delete_an_absent_store_through_a_redirected_ancestor() {
    let rig = Rig::new();
    let original = rig.work.join("original/module");
    let elsewhere = rig.work.join("elsewhere/module");
    fs::create_dir_all(&original).unwrap();
    fs::create_dir_all(&elsewhere).unwrap();
    let folder_alias = rig.work.join("alias");
    std::os::unix::fs::symlink(original.parent().unwrap(), &folder_alias).unwrap();
    let anchor = crate::window::update::StoreAnchor::capture(&original.join("store.db")).unwrap();
    update(
        &rig,
        vec![change(
            ChangeAction::AbsentStore {
                data_folder: folder_alias.join("module"),
                relative: "store.db".into(),
                module: "worker".into(),
                captured_ms: 100,
                anchor: Some(anchor),
            },
            ChangeState::Done,
        )],
    );
    fs::remove_file(&folder_alias).unwrap();
    std::os::unix::fs::symlink(elsewhere.parent().unwrap(), &folder_alias).unwrap();
    let untouched = elsewhere.join("store.db");
    fs::write(&untouched, "unrelated store").unwrap();
    let result = run(&rig);
    assert_ne!(result.exit(), 0);
    assert!(result
        .report
        .message
        .unwrap()
        .contains("Store location changed since capture"));
    assert_eq!(fs::read(&untouched).unwrap(), b"unrelated store");
}

#[test]
fn upgrade_undo_preserves_other_rows_and_resumes_after_each_native_step() {
    for stop_at in [
        None,
        Some("before-undo-mark"),
        Some("after-undo-mark"),
        Some("after-undo-inventory-write"),
        Some("after-undo-inventory-mark"),
        Some("after-undo-self-mark"),
        Some("after-start"),
    ] {
        let rig = Rig::new();
        let worker = rig.work.join("worker");
        let ck = rig.work.join(if cfg!(windows) { "ck.exe" } else { "ck" });
        let absent = rig.work.join("new.db");
        let worker_step = rig.file(&worker, Some(b"worker N"), Some(b"worker N+1"), None, None);
        let self_step = rig.file(&ck, Some(b"ck N"), Some(b"ck N+1"), None, None);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            fs::write(rig.work.join(format!("new.db{suffix}")), b"new store").unwrap();
        }
        let before =
            json!({"kind":"managed-binary", "path": worker, "version":"1", "stores":{"new.db":1}});
        let after =
            json!({"kind":"managed-binary", "path": worker, "version":"2", "stores":{"new.db":2}});
        let unrelated = json!({"kind":"unrelated", "path":worker, "version":"other"});
        inventory_rows(&rig, &[after.clone(), unrelated.clone()]);
        let changes = vec![
            change(
                ChangeAction::AbsentStore {
                    data_folder: rig.work.clone(),
                    relative: "new.db".into(),
                    module: "worker".into(),
                    captured_ms: 100,
                    anchor: Some(crate::window::update::StoreAnchor::capture(&absent).unwrap()),
                },
                ChangeState::Done,
            ),
            journaled(worker_step, ChangeState::Done),
            journaled(self_step, ChangeState::Done),
            change(
                ChangeAction::Inventory {
                    row_kind: "managed-binary".into(),
                    path: worker.clone(),
                    before: Some(before.clone()),
                    after: Some(after),
                },
                ChangeState::Done,
            ),
        ];
        update(&rig, changes);
        rig.env.fail_store_at.set(stop_at);
        let result = run(&rig);
        if let Some(point) = stop_at {
            assert_eq!(
                result.outcome,
                Outcome::StoppedPartWay,
                "{point}: {}",
                result.human()
            );
            if matches!(
                point,
                "after-undo-inventory-write" | "after-undo-inventory-mark"
            ) {
                assert_eq!(fs::read(&worker).unwrap(), b"worker N");
                assert!(!absent.exists());
                assert_eq!(
                    fs::read(&ck).unwrap(),
                    b"ck N+1",
                    "ck must be restored last"
                );
            }
            let resumed = run(&rig);
            assert_eq!(
                resumed.outcome,
                Outcome::Reverted,
                "{point}: {}",
                resumed.human()
            );
        } else {
            assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
        }
        assert_eq!(fs::read(&ck).unwrap(), b"ck N");
        assert_eq!(fs::read(&worker).unwrap(), b"worker N");
        for suffix in ["", "-wal", "-shm", "-journal"] {
            assert!(!rig.work.join(format!("new.db{suffix}")).exists());
        }
        let disk: Value = serde_json::from_slice(
            &fs::read(rig.windows.root().join("installer-manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(disk["mutations"], json!([before, unrelated]));
        assert_eq!(disk["extra"], "keep");
    }
}

#[test]
fn upgrade_undo_checks_the_after_state_and_refuses_install_recovery() {
    let rig = Rig::new();
    let target = rig.work.join("changed-by-setup");
    let index = rig.file(&target, Some(b"old"), Some(b"updated"), None, None);
    update(&rig, vec![journaled(index, ChangeState::Done)]);
    fs::write(&target, b"setup changed the target").unwrap();
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::RefusedBeforeChange);
    assert!(result.human().contains("changed-by-setup"));
    assert!(result.human().contains("expected placed sha256"));
    assert!(!rig.env.happened("stop/restart"));
    let manifest = rig.windows.root().join("installer-manifest.json");
    let journal = crate::setup::install_journal::Journal::create(&manifest).unwrap();
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::RefusedBeforeChange);
    assert!(result
        .human()
        .contains("An install transaction needs recovery"));
    assert_eq!(fs::read(&target).unwrap(), b"setup changed the target");
    drop(journal);
}

#[test]
fn upgrade_undo_checks_for_install_recovery_again_after_confirmation() {
    let rig = Rig::new();
    let target = rig.work.join("worker");
    let index = rig.file(&target, Some(b"old"), Some(b"new"), None, None);
    update(&rig, vec![journaled(index, ChangeState::Done)]);
    let manifest = rig.windows.root().join("installer-manifest.json");
    rig.env.change_on_prompt.replace(Some(Box::new(move || {
        crate::setup::install_journal::Journal::create(&manifest).unwrap();
    })));
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::RefusedBeforeChange);
    assert!(result
        .human()
        .contains("An install transaction needs recovery"));
    assert!(!rig.env.happened("stop/restart"));
    assert_eq!(fs::read(&target).unwrap(), b"new");
}

#[test]
fn upgrade_undo_preserves_custom_definition_but_refuses_a_changed_program() {
    for platform in [
        RuntimePlatform::Macos,
        RuntimePlatform::Linux,
        RuntimePlatform::Windows,
    ] {
        check_custom_definition(platform);
    }
}

#[test]
fn windows_definition_location_committed_upgrade_undo_restores_home_xml() {
    let mut rig = Rig::new();
    let root = rig.windows.root();
    let platform = RuntimePlatform::Windows;
    let old = rig.work.join("cortexkit-subc-daemon.xml");
    let default = runtime::runtime_paths(platform, &root.join("bin"), &rig.work);
    inventory_rows(
        &rig,
        &[json!({"kind": "runtime-registration", "path": old})],
    );
    let paths = runtime::session_runtime_paths(platform, &root.join("bin"), &rig.work).unwrap();
    assert_eq!(paths.definition, old);

    let upgraded = runtime::desired_definition_checked(platform, &paths).unwrap();
    let original = upgraded.replace("<Count>255</Count>", "<Count>10</Count>");
    assert_ne!(original, upgraded);
    let step = rig.file(
        &old,
        Some(original.as_bytes()),
        Some(upgraded.as_bytes()),
        None,
        None,
    );
    update(&rig, vec![journaled(step, ChangeState::Done)]);
    rig.env.platform.set(Some(platform));
    rig.env.real_stack = Some(Stack::with_test_paths(root, platform, paths));

    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
    assert_eq!(fs::read_to_string(&old).unwrap(), original);
    assert!(!default.definition.exists());
    assert!(rig.env.happened("stop/restart"));
}

fn check_custom_definition(platform: RuntimePlatform) {
    for tamper in [false, true] {
        let mut rig = Rig::new();
        let root = rig.windows.root();
        let paths = runtime::runtime_paths(platform, &root.join("bin"), &rig.work);
        let path = paths.definition.clone();
        let after = runtime::desired_definition_checked(platform, &paths).unwrap();
        let (before, custom) = match platform {
            RuntimePlatform::Macos => (
                after.replace("<integer>10</integer>", "<integer>11</integer>"),
                after.replace(
                    "<key>ThrottleInterval</key><integer>10</integer>",
                    "<key>ProcessType</key><string>Interactive</string>",
                ),
            ),
            RuntimePlatform::Linux => (
                after.replace("TimeoutStopSec=35", "TimeoutStopSec=34"),
                after.replace("KillMode=mixed", "KillMode=mixed\nNice=5"),
            ),
            RuntimePlatform::Windows => (
                after.replace("<Count>255</Count>", "<Count>10</Count>"),
                after.replace(
                    "<RegistrationInfo>",
                    "<RegistrationInfo><Description>Operator task notes</Description>",
                ),
            ),
        };
        assert_ne!(before, after, "{platform:?}");
        assert_ne!(custom, after, "{platform:?}");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let index = rig.file(
            &path,
            Some(before.as_bytes()),
            Some(after.as_bytes()),
            None,
            None,
        );
        update(&rig, vec![journaled(index, ChangeState::Done)]);
        let custom = if tamper {
            let changed = custom.replace("ck-subc", "other-program");
            assert_ne!(changed, custom, "{platform:?}");
            changed
        } else {
            custom
        };
        fs::write(&path, &custom).unwrap();
        rig.env.platform.set(Some(platform));
        rig.env.real_stack = Some(Stack::with_test_paths(root, platform, paths));
        let result = run(&rig);
        let expected = if tamper {
            Outcome::RefusedBeforeChange
        } else {
            Outcome::Reverted
        };
        assert_eq!(result.outcome, expected, "{platform:?}: {}", result.human());
        assert_eq!(fs::read_to_string(&path).unwrap(), custom);
        assert_eq!(rig.env.happened("stop/restart"), !tamper);
    }
}

#[test]
fn upgrade_undo_skips_inline_rollback_and_marks_the_legacy_step() {
    let rig = Rig::new();
    let failed = rig.work.join("crashed-module");
    let other = rig.work.join("other-module");
    let failed_step = rig.file(
        &failed,
        Some(b"old failed"),
        Some(b"new failed"),
        None,
        None,
    );
    let other_step = rig.file(&other, Some(b"old other"), Some(b"new other"), None, None);
    fs::write(&failed, b"old failed").unwrap();
    update(
        &rig,
        vec![
            journaled(failed_step, ChangeState::Undone),
            journaled(other_step, ChangeState::Done),
        ],
    );
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
    assert_eq!(fs::read(&failed).unwrap(), b"old failed");
    assert_eq!(fs::read(&other).unwrap(), b"old other");
    assert_eq!(rig.edit().snapshot().steps_undone(), 2);
}

#[test]
fn upgrade_undo_revalidates_newest_after_confirmation_and_resumes_newer_first() {
    let rig = Rig::new();
    let target = rig.work.join("target");
    rig.file(&target, Some(b"old"), Some(b"new"), None, None);
    let newer = rig.windows.root().join("windows").join(NEWER);
    let dir = newer.clone();
    rig.env.change_on_prompt.replace(Some(Box::new(move || {
        fs::create_dir(&dir).unwrap();
        journal::create(&dir, NEWER, 1_000, Some("newer".into())).unwrap();
    })));
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::RefusedBeforeChange);
    assert!(result.human().contains("newest update changed"));
    assert!(!rig.env.happened("stop/restart"));

    let mut locked = Locked::open(rig.windows.root(), NEWER).unwrap();
    locked
        .append(Record::RevertStart {
            owner: rig.env.owner().unwrap(),
        })
        .unwrap();
    drop(locked);
    assert_eq!(
        rig.windows.snapshot(NEWER).unwrap().state(Owner::liveness),
        State::RevertInterrupted
    );
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
    assert_eq!(
        rig.windows.snapshot(NEWER).unwrap().state(Owner::liveness),
        State::Reverted
    );
    assert_eq!(rig.edit().snapshot().state(Owner::liveness), State::Open);
    assert_eq!(fs::read(&target).unwrap(), b"new");
}

#[cfg(unix)]
#[test]
fn upgrade_undo_restores_a_symlink_removed_before_a_binary_placement() {
    let rig = Rig::new();
    let target = rig.work.join("shared");
    let index = rig.file(&target, None, Some(b"new regular file"), None, None);
    let prior = PathBuf::from("local-target");
    update(
        &rig,
        vec![
            change(
                ChangeAction::Symlink {
                    path: target.clone(),
                    before: Some(prior.clone()),
                    after: None,
                },
                ChangeState::Done,
            ),
            journaled(index, ChangeState::Done),
        ],
    );
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
    assert_eq!(fs::read_link(target).unwrap(), prior);
}

/// The service starts only approved programs while settings approval is on.
/// An undo that ends with another one must not stop anything first.
#[test]
fn upgrade_undo_refuses_a_version_that_settings_approval_would_not_start() {
    use sha2::Digest as _;
    use subc_config::{InputState, RecordedValue};
    use subc_daemon::{
        config_gate::{CapturedInput, GateSnapshot, InputKey},
        config_store::StoreBody,
    };
    let (old, new) = (&b"old program"[..], &b"new program"[..]);
    for (case, stamped, approved, allowed) in [
        ("approval is off", false, new, true),
        ("the earlier version is the approved one", true, old, true),
        ("the earlier version isn't approved", true, new, false),
    ] {
        let rig = Rig::new();
        let program = rig.windows.root().join("bin/ck-aft");
        fs::create_dir(program.parent().unwrap()).unwrap();
        let step = rig.file(
            &program,
            Some(old),
            Some(new),
            Some("aft"),
            Some(Role::Binary),
        );
        update(&rig, vec![journaled(step, ChangeState::Done)]);
        let path = fs::canonicalize(&program).unwrap();
        let input = CapturedInput {
            state: InputState::Absent,
            value: RecordedValue::new(json!({
                "path": path, "length": approved.len(),
                "raw": format!("sha256:{:x}", sha2::Sha256::digest(approved)),
            })),
        };
        let key = InputKey::Program {
            module: "aft".into(),
            path: path.to_string_lossy().into_owned(),
        };
        let mut body = StoreBody::default();
        body.stamped = stamped;
        body.approved = GateSnapshot {
            inputs: [(key, input)].into(),
        }
        .to_store()
        .unwrap();
        let store = rig.windows.root().join("config-store/approved.json");
        fs::create_dir(store.parent().unwrap()).unwrap();
        fs::write(&store, json!({"body": body}).to_string()).unwrap();
        rig.env.skip_undo_prompt.set(!allowed);
        let result = run(&rig);
        if allowed {
            assert_eq!(
                result.outcome,
                Outcome::Reverted,
                "{case}: {}",
                result.human()
            );
            assert_eq!(fs::read(&program).unwrap(), old);
            continue;
        }
        assert_eq!(result.outcome, Outcome::RefusedBeforeChange, "{case}");
        // No release list here names either version.
        assert_eq!(
            result.report.message.as_deref(),
            Some("Nothing was changed. Agent Foundational Toolkit wouldn't start with the earlier version. Settings approval is on, and this computer has no current list of CortexKit releases to check that version with.")
        );
        assert_eq!(fs::read(&program).unwrap(), new);
        assert!(!rig.env.happened("prompt"));
        assert!(!rig.env.happened("stop/restart"));
    }
}

/// Files that a running service holds, or that a module runs from, need a stop.
#[cfg(unix)]
#[test]
fn an_undo_leaves_the_service_running_only_for_programs_of_its_own_release() {
    let earlier = |more: Option<&str>, change_too: Option<ChangeAction>| {
        let rig = Rig::new();
        let (daemon, _) = daemon_update(&rig, Some("0.60.1"));
        let saved = format!("{:x}", {
            use sha2::{Digest, Sha256};
            let plan = rig.windows.undo_candidates().unwrap().remove(0);
            let dir = journal::dir(rig.windows.root(), &plan.snapshot.id).unwrap();
            Sha256::digest(fs::read(super::super::placement::saved(&dir, 1)).unwrap())
        });
        if let Some(more) = more {
            let path = rig.windows.root().join(more);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let step = rig.file(&path, Some(b"old"), Some(b"new"), None, None);
            update(
                &rig,
                vec![
                    journaled(1, ChangeState::Done),
                    // Every update of the service writes this down.
                    change(
                        ChangeAction::Restart {
                            module: "daemon".into(),
                        },
                        ChangeState::Done,
                    ),
                    journaled(step, ChangeState::Done),
                ],
            );
        }
        if let Some(action) = change_too {
            update(
                &rig,
                vec![
                    journaled(1, ChangeState::Done),
                    change(action, ChangeState::Done),
                ],
            );
        }
        let plan = rig.windows.undo_candidates().unwrap().remove(0);
        let dir = journal::dir(rig.windows.root(), &plan.snapshot.id).unwrap();
        let earlier = super::super::in_place::earlier(
            rig.windows.root(),
            &dir,
            &plan.snapshot,
            plan.metadata.as_ref(),
            &daemon,
        );
        earlier.map(|earlier| {
            assert_eq!(earlier.sha256, saved);
        })
    };
    for own in [
        None,
        Some("bin/ck"),
        Some("bin/ck-nats-server"),
        Some("licenses/core/ck-subc.md"),
    ] {
        assert!(earlier(own, None).is_some(), "{own:?}");
    }
    for other in [
        "bin/ck-aft",
        "aft/state.sqlite",
        "config-store/approved.json",
        "subc.jsonc",
        "licenses/aft/ck-aft.md",
        "elsewhere/ck",
    ] {
        assert!(earlier(Some(other), None).is_none(), "{other}");
    }
    // A database that comes back, or one that the update made and that goes.
    for database in [
        ChangeAction::Snapshot {
            index: 1,
            captured_ms: 0,
            module: "aft".into(),
        },
        ChangeAction::AbsentStore {
            data_folder: "/kit".into(),
            relative: "aft/state.sqlite".into(),
            module: "aft".into(),
            captured_ms: 0,
            anchor: None,
        },
    ] {
        assert!(earlier(None, Some(database)).is_none());
    }
}

#[cfg(unix)]
#[test]
fn an_undo_in_place_stops_nothing_and_says_that_chats_go_on() {
    let rig = Rig::new();
    let (daemon, _) = daemon_update(&rig, Some("0.60.1"));
    let installed = fs::read(&daemon).unwrap();
    rig.env.hand_over.set(Some(Ended::Done));
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
    assert_ne!(fs::read(daemon).unwrap(), installed);
    assert!(rig.env.happened("hand-back"));
    assert!(!rig.env.happened("stop/restart"));
    assert!(!rig.env.happened("start"));
    let prompt = rig.env.prompt.borrow().clone().unwrap();
    assert!(prompt.contains("Your chats go on."), "{prompt}");
    assert!(!prompt.contains("restart"), "{prompt}");

    // The same undo where the service can't take the earlier version.
    let rig = Rig::new();
    daemon_update(&rig, Some("0.60.1"));
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
    assert!(!rig.env.happened("ask-in-place"));
    assert!(rig.env.happened("stop/restart"));
    let prompt = rig.env.prompt.borrow().clone().unwrap();
    assert!(!prompt.contains("chats go on"), "{prompt}");
}

#[cfg(unix)]
#[test]
fn an_undo_whose_hand_over_fails_restarts_once_and_an_unknown_one_starts_nothing() {
    let rig = Rig::new();
    daemon_update(&rig, Some("0.60.1"));
    rig.env.hand_over.set(Some(Ended::Restart));
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
    let events = rig.env.events.borrow().clone();
    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "stop/restart")
            .count(),
        1,
        "{events:?}"
    );

    let rig = Rig::new();
    daemon_update(&rig, Some("0.60.1"));
    rig.env.hand_over.set(Some(Ended::Unknown));
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::StoppedPartWay);
    assert!(!rig.env.happened("stop/restart"));
    assert!(!rig.env.happened("start"));

    // The next undo finds the newer version running beside the older files.
    rig.env.hand_over.set(None);
    rig.env.runs_earlier.set(Some(false));
    rig.env.events.borrow_mut().clear();
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
    assert!(!rig.env.happened("ask-in-place"));
    assert!(rig.env.happened("stop/restart"));
}
