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

/// The usual safety level doesn't ask who sits there, but what gets lost is said
/// all the same, and before anything stops.
#[cfg(unix)]
#[test]
fn an_undo_says_what_it_does_also_where_nobody_has_to_prove_who_they_are() {
    for refusal in [None, Some("you didn't say yes")] {
        let rig = Rig::new();
        let (daemon, _) = daemon_update(&rig, Some("0.58.9"));
        let installed = fs::read(&daemon).unwrap();
        let plan = rig.windows.undo_candidates().unwrap().remove(0);
        rig.env.skip_undo_prompt.set(true);
        rig.env.refusal.set(refusal);
        let result = run(&rig);
        assert!(!rig.env.happened("prompt"));
        assert_eq!(
            rig.env.prompt.take(),
            Some(plan.prompt(false, false, false)),
            "the same text as with the question"
        );
        let undone = fs::read(&daemon).unwrap() != installed;
        assert_eq!(undone, refusal.is_none(), "{}", result.human());
        assert_eq!(rig.env.happened("stop/restart"), refusal.is_none());
        if refusal.is_none() {
            let events = rig.env.events.borrow();
            let at = |name: &str| events.iter().position(|event| event == name).unwrap();
            assert!(at("plain question") < at("stop/restart"), "{events:?}");
        }
    }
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
        Outcome::RefusedBeforeChange,
        "{}",
        result.human()
    );
    let text = result.human();
    assert!(text.contains("Nothing was undone."), "{text}");
    assert!(
        text.contains("need version 0.59.0 of the CortexKit service"),
        "{text}"
    );
    assert!(!rig.env.happened("prompt"));
    assert!(rig.env.happened("stop/restart"));
    assert!(rig.env.happened("start"));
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

/// An update of two files, of which an undo puts `last` back first.
fn two_files() -> (Rig, PathBuf, PathBuf) {
    let rig = Rig::new();
    let first = rig.work.join("first");
    let last = rig.work.join("last");
    let changes = [&first, &last].map(|target| {
        let step = rig.file(target, Some(b"old"), Some(b"new"), None, None);
        journaled(step, ChangeState::Done)
    });
    update(&rig, changes.into());
    (rig, first, last)
}

/// What `ck stack start` asks before it starts the service.
fn may_start(rig: &Rig) -> bool {
    match rig.windows.stack_check(None) {
        WindowCheck::NoWindow | WindowCheck::Open => true,
        WindowCheck::RevertInterrupted { id } => {
            assert_eq!(id, ID);
            false
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_undo_that_cannot_stop_a_part_changes_nothing_and_starts_the_service_again() {
    let (rig, first, last) = two_files();
    rig.env.fail_stop.set(true);
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::RefusedBeforeChange);
    assert_eq!(
        result.report.message.as_deref(),
        Some(
            "Nothing was undone. CortexKit didn't stop completely: worker (process 123) is still running.\n\
             CortexKit runs again as it was. To try once more, run ck upgrade --undo."
        )
    );
    assert!(rig.env.live.get());
    for target in [&first, &last] {
        assert_eq!(fs::read(target).unwrap(), b"new");
    }
    assert!(may_start(&rig));
    let updates = rig.windows.open_upgrade_updates().unwrap();
    crate::window::upgrade_recording::require_idle(&updates).unwrap();

    // The next undo begins anew, also in the same process.
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
    for target in [&first, &last] {
        assert_eq!(fs::read(target).unwrap(), b"old");
    }
}

#[test]
fn an_undo_whose_service_does_not_start_again_says_how_to_start_it() {
    let (rig, ..) = two_files();
    rig.env.fail_stop.set(true);
    let mut start = StackResult::default();
    start.exit = 1;
    start.manager_error = Some("no answer".into());
    rig.env.start_reply.replace(Some(start));
    let message = run(&rig).report.message.unwrap();
    assert!(message.starts_with("Nothing was undone."), "{message}");
    assert!(message.contains("no answer"), "{message}");
    assert!(message.ends_with("run ck stack start."), "{message}");
    assert!(may_start(&rig));
}

#[test]
fn an_undo_that_was_cut_off_blocks_a_start_only_once_it_puts_files_back() {
    for (point, put_back, may) in [
        ("after-revert-start", 0, true),
        // It was about to exchange the first file.
        ("before-first-put-back", 0, false),
        ("before-undo-mark", 1, false),
        ("after-undo-mark", 1, false),
    ] {
        let (rig, first, last) = two_files();
        rig.env.fail_store_at.set(Some(point));
        run(&rig);
        let old = [&first, &last]
            .into_iter()
            .filter(|target| fs::read(target).unwrap() == b"old");
        assert_eq!(old.count(), put_back, "{point}");
        assert_eq!(may_start(&rig), may, "{point}");
        let result = run(&rig);
        assert_eq!(result.outcome, Outcome::Reverted, "{point}");
        assert!(may_start(&rig), "{point}");
    }
}

/// `ck` up to 0.25.38 wrote one record before the stop and no other one before
/// the first file was exchanged.
#[test]
fn a_begun_undo_of_an_older_version_blocks_a_start_only_if_a_file_was_exchanged() {
    let begin = |rig: &Rig| {
        let owner = rig.env.owner().unwrap();
        rig.edit().append(Record::RevertStart { owner }).unwrap();
    };
    let (rig, ..) = two_files();
    begin(&rig);
    assert!(may_start(&rig));

    let (rig, _, last) = two_files();
    begin(&rig);
    fs::write(&last, b"old").unwrap();
    assert!(!may_start(&rig), "exchanged without a record");
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());

    let (rig, _, last) = two_files();
    begin(&rig);
    fs::remove_file(&last).unwrap();
    fs::create_dir(&last).unwrap();
    assert!(!may_start(&rig), "unreadable");

    let (rig, ..) = two_files();
    begin(&rig);
    fs::create_dir(rig.dir.join("aside")).unwrap();
    assert!(!may_start(&rig), "a database was moved away");
    fs::remove_dir(rig.dir.join("aside")).unwrap();
    let mut metadata = UpdateMetadata::read(&rig.dir).unwrap().unwrap();
    metadata.undo_done.insert(2);
    metadata.write(&rig.dir).unwrap();
    assert!(!may_start(&rig), "a change is marked as undone");
}

/// The copies are back in their places and only take space then. What the newer
/// version saved can be the only copy, so it stays and the last line says where.
#[test]
fn a_complete_undo_deletes_its_copies_and_names_the_newer_data_that_it_keeps() {
    for with_data in [false, true] {
        let (rig, ..) = two_files();
        let folder = rig.work.join("data/cortexkit/aft");
        fs::create_dir_all(&folder).unwrap();
        let store = folder.join("fresh.db");
        if with_data {
            let mut metadata = UpdateMetadata::read(&rig.dir).unwrap().unwrap();
            metadata.changes.push(change(
                ChangeAction::AbsentStore {
                    data_folder: folder.clone(),
                    relative: "fresh.db".into(),
                    module: "aft".into(),
                    captured_ms: 100,
                    anchor: Some(crate::window::update::StoreAnchor::capture(&store).unwrap()),
                },
                ChangeState::Done,
            ));
            metadata.write(&rig.dir).unwrap();
            fs::write(&store, "saved by the newer version").unwrap();
        }
        let (saved, aside) = (rig.dir.join("saved"), rig.dir.join("aside"));

        // The files are back, but the service didn't start.
        let mut start = StackResult::default();
        start.exit = 1;
        start.daemon_unreachable = true;
        rig.env.start_reply.replace(Some(start));
        let unfinished = run(&rig);
        assert_eq!(unfinished.outcome, Outcome::StoppedPartWay);
        assert!(saved.join("1").is_file() && saved.join("2").is_file());
        assert!(!unfinished.human().contains(aside.to_str().unwrap()));

        rig.env.live.set(true);
        let result = run(&rig);
        assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
        assert!(!saved.exists());
        let message = result.report.message.unwrap_or_default();
        if with_data {
            assert!(!store.exists());
            assert!(aside.join("new-3/1/fresh.db").is_file());
            let kept = format!(
                "What the newer version of Agent Foundational Toolkit saved is still in this folder. Delete it when you don't need it any more: {}",
                crate::setup::path_for_people(&aside)
            );
            assert_eq!(message.lines().last(), Some(kept.as_str()));
        } else {
            assert!(!message.contains("still in this folder"), "{message}");
        }
    }
}

/// The records of an undo are the ones that `ck` 0.25.38 knows, in an order that
/// it accepts: only these can follow `revert-start` there.
#[test]
fn an_older_version_reads_what_an_undo_writes() {
    let records = |rig: &Rig| -> Vec<String> {
        fs::read_to_string(rig.dir.join("journal"))
            .unwrap()
            .lines()
            .map(|line| {
                let record: Value = serde_json::from_str(line).unwrap();
                record["record"].as_str().unwrap().to_owned()
            })
            .skip_while(|record| record != "revert-start")
            .collect()
    };
    let (rig, ..) = two_files();
    rig.env.fail_stop.set(true);
    run(&rig);
    assert_eq!(records(&rig), ["revert-start"]);
    run(&rig);
    assert_eq!(
        records(&rig),
        [
            "revert-start",
            "revert-start",
            "undone",
            "undone",
            "restored",
            "revert-end"
        ]
    );

    // Closing an update that an undo left as it was.
    let (rig, ..) = two_files();
    rig.env.fail_stop.set(true);
    run(&rig);
    let record = rig.edit().snapshot().keeping();
    rig.edit().append(record).unwrap();
    assert_eq!(records(&rig), ["revert-start", "abandoned"]);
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
        // The database is out of the way and still there.
        let aside = rig.dir.join("aside/new-1/1");
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let name = format!("new.db{suffix}");
            assert!(!rig.work.join(&name).exists());
            assert_eq!(fs::read(aside.join(&name)).unwrap(), b"new store");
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

/// On Windows an update leaves a program that still runs. The older `ck` would
/// find its journal otherwise.
#[test]
fn upgrade_undo_first_deletes_what_the_update_could_not() {
    let (rig, first, _) = two_files();
    let manifest = rig.windows.root().join("installer-manifest.json");
    let (journal, stage) = crate::setup::install_journal::left_by_an_update(&manifest);
    let owned = fs::read(&manifest).unwrap();
    rig.env.fail_stop.set(true);
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::RefusedBeforeChange);
    assert!(!journal.exists() && !stage.exists(), "{}", result.human());
    assert_eq!(fs::read(&manifest).unwrap(), owned);
    assert_eq!(fs::read(&first).unwrap(), b"new");

    // A journal that nobody can read stays, and so does the way back.
    fs::write(&journal, b"{}\n").unwrap();
    let result = run(&rig);
    assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
    assert!(result.report.warnings[0].contains("installer.retired"));
    assert_eq!(fs::read(&first).unwrap(), b"old");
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
    let begun = rig.windows.snapshot(NEWER).unwrap();
    assert!(begun.revert_owner.is_some());
    assert_eq!(begun.state(Owner::liveness), State::Open);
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

/// The service starts only approved programs while settings protection is on.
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
        .unwrap()
        .into();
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
            Some("Nothing was changed. Agent Foundational Toolkit wouldn't start with the earlier version. Settings protection is on, and this computer has no current list of CortexKit releases to check that version with.")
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
            None,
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
    assert!(prompt.contains("Your chats go on if"), "{prompt}");
    // The hand-over can still fail, and then the undo restarts CortexKit.
    assert!(prompt.contains("CortexKit restarts"), "{prompt}");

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
fn macos_process_type_undo_restores_the_plist_and_ownership_without_reloading() {
    use crate::setup::runtime;

    for (reverse, edited) in [(false, false), (true, false), (false, true)] {
        let mut rig = Rig::new();
        let (daemon, _) = daemon_update(&rig, Some("0.60.1"));
        let root = rig.windows.root();
        let mut paths = runtime::runtime_paths(RuntimePlatform::Macos, &root.join("bin"), root);
        paths.daemon = daemon;
        let homes = format!(
            "<key>EnvironmentVariables</key><dict><key>XDG_DATA_HOME</key><string>{}</string></dict>",
            root.join("service-data").display(),
        );
        let seed = format!("<plist version=\"1.0\"><dict>{homes}</dict></plist>");
        let (old, new) = runtime::macos_process_type_templates(&paths, &seed).unwrap();
        assert!(old.contains(&homes));
        let (before, mut after) = if reverse { (new, old) } else { (old, new) };
        if edited {
            after = after.replace("<true/>", "<false/>");
        }
        fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
        let step = rig.file(
            &paths.definition,
            Some(before.as_bytes()),
            Some(after.as_bytes()),
            None,
            None,
        );
        let row = |policy: &str| {
            json!({
                "state": "applied", "kind": "runtime-definition", "path": paths.definition,
                "definition_semantics": policy,
            })
        };
        let before_row = row(&before);
        let after_row = row(&after);
        inventory_rows(&rig, std::slice::from_ref(&after_row));
        update(
            &rig,
            vec![
                journaled(1, ChangeState::Done),
                journaled(step, ChangeState::Done),
                change(
                    ChangeAction::Inventory {
                        row_kind: "runtime-definition".into(),
                        path: paths.definition.clone(),
                        before: Some(before_row.clone()),
                        after: Some(after_row),
                    },
                    ChangeState::Done,
                ),
            ],
        );
        rig.env.hand_over.set(Some(Ended::Done));
        rig.env.platform.set(Some(RuntimePlatform::Macos));
        rig.env.launch_agent = Some(paths.clone());

        let result = run(&rig);
        assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
        assert_eq!(fs::read_to_string(&paths.definition).unwrap(), before);
        let inventory: Value = serde_json::from_slice(
            &fs::read(rig.windows.root().join("installer-manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(inventory["mutations"], json!([before_row]));
        assert_eq!(rig.env.happened("hand-back"), !edited);
        assert_eq!(rig.env.happened("stop/restart"), edited);
        assert_eq!(rig.env.happened("start"), edited);
    }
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

/// A module's program and its app, as an update leaves them.
#[cfg(unix)]
struct ModuleApp {
    rig: Rig,
    launch: PathBuf,
    home: PathBuf,
}

#[cfg(unix)]
impl ModuleApp {
    const OLD: &'static [u8] = b"old program";
    const NEW: &'static [u8] = b"new program";

    fn new() -> Self {
        let rig = Rig::new();
        let root = rig.windows.root().to_owned();
        let launch = root.join("bin/ck-callosum");
        let home = root.join("apps/callosum");
        fs::create_dir(launch.parent().unwrap()).unwrap();
        fs::create_dir_all(&home).unwrap();
        Self { rig, launch, home }
    }

    fn text(name: &str) -> PathBuf {
        format!("../apps/callosum/{name}/Contents/MacOS/ck-callosum").into()
    }

    fn write_app(bundle: &Path, program: &[u8]) -> String {
        let program_path = bundle.join("Contents/MacOS/ck-callosum");
        fs::create_dir_all(program_path.parent().unwrap()).unwrap();
        fs::write(program_path, program).unwrap();
        content::bundle_digest(bundle).unwrap().unwrap()
    }

    /// Record the app at `name` with what was there before and what is now.
    fn app(&self, name: &str, before: Option<&[u8]>, after: Option<&[u8]>) -> usize {
        let index = self.rig.edit().snapshot().steps.len() + 1;
        let saved = self.rig.dir.join("saved").join(index.to_string());
        let target = self.home.join(name);
        let before = before.map(|program| Self::write_app(&saved, program));
        let after = after.map(|program| Self::write_app(&target, program));
        self.rig.step(
            &target,
            Action::Bundle {
                before,
                after: after.unwrap_or(journal::REMOVED_BUNDLE.into()),
            },
            Some("callosum"),
            Some(Role::Binary),
            true,
        )
    }

    fn link(&self, before: Option<&str>, after: Option<&str>) -> Change {
        if let Some(after) = after {
            let _ = fs::remove_file(&self.launch);
            std::os::unix::fs::symlink(Self::text(after), &self.launch).unwrap();
        }
        change(
            ChangeAction::Symlink {
                path: self.launch.clone(),
                before: before.map(Self::text),
                after: after.map(Self::text),
            },
            ChangeState::Done,
        )
    }

    fn file(&self, before: Option<&[u8]>, after: Option<&[u8]>) -> usize {
        self.rig.file(
            &self.launch,
            before,
            after,
            Some("callosum"),
            Some(Role::Binary),
        )
    }

    /// The four ways of an update, and what must be there after its undo.
    fn update(way: &str) -> (Self, Option<&'static str>) {
        const A: &str = "Connected Devices.app";
        const B: &str = "Paired Computers.app";
        let this = Self::new();
        let (changes, prior) = match way {
            "plain to app" => {
                let app = this.app(A, None, Some(Self::NEW));
                let file = this.file(Some(Self::OLD), None);
                (
                    vec![
                        journaled(app, ChangeState::Done),
                        journaled(file, ChangeState::Done),
                        this.link(None, Some(A)),
                    ],
                    None,
                )
            }
            "app to app" => {
                let app = this.app(A, Some(Self::OLD), Some(Self::NEW));
                this.link(None, Some(A));
                (vec![journaled(app, ChangeState::Done)], Some(A))
            }
            "another name" => {
                let app = this.app(B, None, Some(Self::NEW));
                let link = this.link(Some(A), Some(B));
                let old = this.app(A, Some(Self::OLD), None);
                (
                    vec![
                        journaled(app, ChangeState::Done),
                        link,
                        journaled(old, ChangeState::Done),
                    ],
                    Some(A),
                )
            }
            "app to plain" => {
                let link = this.link(Some(A), None);
                let file = this.file(None, Some(Self::NEW));
                let old = this.app(A, Some(Self::OLD), None);
                // The folder went with the last app in it.
                fs::remove_dir_all(this.home.parent().unwrap()).unwrap();
                (
                    vec![
                        link,
                        journaled(file, ChangeState::Done),
                        journaled(old, ChangeState::Done),
                    ],
                    Some(A),
                )
            }
            other => panic!("unknown way {other}"),
        };
        update(&this.rig, changes);
        (this, prior)
    }

    fn assert_undone(&self, prior: Option<&str>, context: &str) {
        assert_eq!(fs::read(&self.launch).unwrap(), Self::OLD, "{context}");
        assert_eq!(
            fs::read_link(&self.launch).ok(),
            prior.map(Self::text),
            "{context}"
        );
        let apps = fs::read_dir(&self.home)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        assert_eq!(apps, Vec::from_iter(prior.map(str::to_owned)), "{context}");
        assert_eq!(
            self.rig.windows.root().join("apps").exists(),
            prior.is_some(),
            "{context}"
        );
    }
}

#[cfg(unix)]
const MODULE_APP_WAYS: [&str; 4] = ["plain to app", "app to app", "another name", "app to plain"];

#[cfg(unix)]
#[test]
fn undoing_a_module_app_that_is_cut_off_anywhere_ends_with_the_old_form() {
    for way in MODULE_APP_WAYS {
        for point in ["before-undo-mark", "between-undo-marks", "after-undo-mark"] {
            for nth in 1..=3 {
                let (app, prior) = ModuleApp::update(way);
                let context = format!("{way}, cut off {point} {nth}");
                // Cut off at the nth time that the undo comes by.
                app.rig.env.fail_store_at.set(Some(point));
                app.rig.env.skip_failures.set(nth - 1);
                let first = run(&app.rig);
                // The name in bin/ leads to a whole program at every moment.
                let now = fs::read(&app.launch)
                    .unwrap_or_else(|error| panic!("{context}: no program: {error}"));
                assert!(
                    now == ModuleApp::OLD || now == ModuleApp::NEW,
                    "{context}: {now:?}"
                );
                if first.outcome != Outcome::Reverted {
                    let second = run(&app.rig);
                    assert_eq!(
                        second.outcome,
                        Outcome::Reverted,
                        "{context}: {}",
                        second.human()
                    );
                }
                app.assert_undone(prior, &context);
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn undoing_a_module_app_refuses_when_its_program_was_changed() {
    for way in MODULE_APP_WAYS {
        let (app, _) = ModuleApp::update(way);
        fs::remove_file(&app.launch).unwrap();
        fs::write(&app.launch, "somebody else's").unwrap();
        let result = run(&app.rig);
        if way == "app to app" {
            // The link itself was no part of that update. The app goes back, and
            // the foreign file stays for the person to decide about.
            assert_eq!(result.outcome, Outcome::Reverted, "{}", result.human());
        } else {
            assert_eq!(result.outcome, Outcome::RefusedBeforeChange, "{way}");
        }
        assert_eq!(fs::read(&app.launch).unwrap(), b"somebody else's", "{way}");
    }
}

/// A module notes the lowest data format that a program must read to use its
/// saved data. An older program that can't must not come back, in an app either.
#[cfg(unix)]
#[test]
fn undoing_a_module_app_respects_the_floors_of_its_saved_data() {
    for way in MODULE_APP_WAYS {
        let (app, _) = ModuleApp::update(way);
        let data = app.rig.env.data.join("callosum");
        fs::create_dir(&data).unwrap();
        fs::write(
            data.join("format-floor.json"),
            r#"{"floors":{"devices.db":7}}"#,
        )
        .unwrap();
        let mut metadata = UpdateMetadata::read(&app.rig.dir).unwrap().unwrap();
        metadata.native_stores.insert(
            "callosum".into(),
            crate::window::update::NativeStores {
                folder: data,
                formats: [("devices.db".to_owned(), 6)].into(),
                named_formats: Default::default(),
            },
        );
        metadata.write(&app.rig.dir).unwrap();
        let result = run(&app.rig);
        assert_eq!(result.outcome, Outcome::RefusedBeforeChange, "{way}");
        assert!(result.human().contains("can't be undone"), "{way}");
    }
}
