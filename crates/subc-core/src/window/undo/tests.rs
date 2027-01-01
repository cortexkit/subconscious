use super::*;
use crate::window::journal::{self, Locked};
use cortexkit_test_support::ScratchDir;
use std::fs;

const OLDER: &str = "19700101-000000-0001";
const NEWER: &str = "19700101-000001-0002";

#[test]
fn doctor_undo_refuses_an_offer_superseded_by_a_newer_update() {
    let root = ScratchDir::new("doctor-stale-undo-offer");
    let windows = Windows::at(&root, None).unwrap();
    for (id, began_ms) in [(OLDER, 0), (NEWER, 1000)] {
        let dir = windows.root().join("windows").join(id);
        fs::create_dir_all(&dir).unwrap();
        journal::create(&dir, id, began_ms, None).unwrap();
    }
    let result = windows.undo_offered_update(OLDER);
    assert_eq!(result.exit(), 2);
    assert_eq!(
        result.report.message.as_deref(),
        Some("The newest update changed; run `ck doctor` again.")
    );
    assert!(windows
        .undo_candidates()
        .unwrap()
        .iter()
        .all(|item| item.snapshot.record_count == 1));
}

#[test]
fn undo_warns_about_the_recovery_key_only_when_restoring_a_vault_copy() {
    use crate::window::{
        journal::{Entry, SnapshotTransfer, Step},
        update::Change,
    };

    let root = ScratchDir::new("undo-vault-recovery-key");
    let windows = Windows::at(&root, None).unwrap();
    let dir = windows.root().join("windows").join(OLDER);
    fs::create_dir_all(&dir).unwrap();
    journal::create(&dir, OLDER, 0, None).unwrap();
    let target = root.join("store.db");
    fs::write(&target, b"new store").unwrap();
    let mut candidate = UndoCandidate {
        snapshot: windows.snapshot(OLDER).unwrap(),
        metadata: None,
        holders: permissions::Holders::default(),
        last_app: None,
    };
    candidate.snapshot.steps.push(Entry {
        step: Step {
            target,
            action: Action::Store {
                snapshot_sha256: "00".repeat(32),
                snapshot_transfer: SnapshotTransfer::Copied,
                damaged: None,
                floors: Vec::new(),
            },
            owner: Owner::current().unwrap(),
            module: Some("broca".into()),
            role: None,
            config_generation: None,
        },
        done: true,
        undone: false,
    });
    assert!(!candidate
        .prompt(false, false, false)
        .contains("recovery key"));
    candidate.snapshot.steps[0].step.module = Some("claustrum".into());
    assert!(candidate.prompt(false, false, false).contains(
        "If you made a new recovery key since the update, the old one counts again. Make a new one afterwards."
    ));

    candidate.snapshot.steps.clear();
    let mut metadata = UpdateMetadata::new("Update".into(), None);
    metadata.changes.push(Change {
        transaction: None,
        state: ChangeState::Done,
        action: ChangeAction::AbsentStore {
            data_folder: root.to_path_buf(),
            relative: "store.db".into(),
            module: "claustrum".into(),
            captured_ms: 0,
            anchor: None,
        },
    });
    candidate.metadata = Some(metadata);
    let prompt = candidate.prompt(false, false, false);
    assert!(prompt.contains(CHANGES_UNDONE));
    assert!(!prompt.contains("recovery key"));
    assert!(prompt.contains("store.db"));
    // There was no database, and there is none: nothing goes away.
    fs::remove_file(root.join("store.db")).unwrap();
    let prompt = candidate.prompt(false, false, false);
    assert_eq!(prompt.lines().count(), 1, "{prompt}");
}

/// The process that does the undo reads the setting anew. It can have been
/// switched on while the question was open.
#[test]
fn a_plain_yes_is_not_enough_once_the_person_has_to_verify() {
    let answer = |verified| Confirmed {
        own_apps: None,
        update: OLDER.into(),
        question: "Undo Update?".into(),
        verified,
    };
    assert!(answer(false).covers("Undo Update?", false).is_ok());
    let refused = answer(false).covers("Undo Update?", true).unwrap_err();
    assert_eq!(refused, MUST_VERIFY_NOW);
    assert!(answer(true).covers("Undo Update?", true).is_ok());
    assert!(answer(true).covers("Undo Update?", false).is_ok());
    let changed = answer(true).covers("Undo another one?", true).unwrap_err();
    assert_eq!(changed, CHANGED);
}

/// The service is stopped here: only its file says who keeps permissions.
#[test]
fn undo_says_once_which_permissions_and_questions_come_back() {
    let root = ScratchDir::new("undo-permissions");
    permissions::write_manifests(
        &root,
        &[
            ("lists", &["doctor/v1", "permissions/v1"]),
            ("revokes", &["grant-revoke/v1"]),
            ("plain", &["bind-no-project/v1"]),
            ("callosum", &["grant-revoke/v1"]),
        ],
    );
    fs::write(root.join("store.db"), b"new store").unwrap();
    let windows = Windows::at(&root, None).unwrap();
    let dir = windows.root().join("windows").join(OLDER);
    fs::create_dir_all(&dir).unwrap();
    journal::create(&dir, OLDER, 0, None).unwrap();
    // `unchanged` had no store and still has none, so nothing of it goes back.
    let say = |modules: &[&str], unchanged: &[&str]| {
        let mut metadata = UpdateMetadata::new("Update".into(), None);
        metadata.finished_ms = Some(1);
        let stores = modules.iter().map(|module| (module, "store.db"));
        let absent = unchanged.iter().map(|module| (module, "none.db"));
        for (module, store) in stores.chain(absent) {
            metadata.changes.push(crate::window::update::Change {
                transaction: None,
                state: ChangeState::Done,
                action: ChangeAction::AbsentStore {
                    data_folder: root.to_path_buf(),
                    relative: store.into(),
                    module: module.to_string(),
                    captured_ms: 0,
                    anchor: None,
                },
            });
        }
        metadata.write(&dir).unwrap();
        let candidate = windows.undo_candidates().unwrap().remove(0);
        let mut report = UndoReport::new(UndoAction::Undo);
        report.updates.push(candidate.summary());
        (candidate.prompt(false, false, false), report.human())
    };
    const COUNT_AGAIN: &str = "Permissions you removed since then may count again, and new ones may be gone. Look at Permissions.";
    const ASKED_AGAIN: &str = "Questions you answered since then may be asked again. To take back a yes, remove it under Permissions.";
    for (modules, unchanged, end) in [
        (
            &["plain", "lists", "revokes"][..],
            &["cingulate"][..],
            format!("\n{CHANGES_UNDONE}\n{COUNT_AGAIN}"),
        ),
        (
            &["lists", "cingulate"],
            &[],
            format!("\n{CHANGES_UNDONE}\n{COUNT_AGAIN}\n{ASKED_AGAIN}"),
        ),
        (
            &["callosum"],
            &[],
            format!("\n{CHANGES_UNDONE} {PAIR_AGAIN}\n{COUNT_AGAIN}"),
        ),
        // The service never heard from this one, so nobody knows.
        (
            &["silent"],
            &[],
            format!("\n{CHANGES_UNDONE}\n{COUNT_AGAIN}"),
        ),
        // The pairings stay, so nothing needs doing again.
        (
            &["plain"],
            &["lists", "callosum"],
            format!("\n{CHANGES_UNDONE}"),
        ),
    ] {
        let (question, answer) = say(modules, unchanged);
        assert_eq!(question.matches(WAITING_AGAIN).count(), 1, "{question}");
        for text in [question, answer] {
            assert!(text.ends_with(&end), "{modules:?}: {text}");
            assert_eq!(text.matches("are undone, too").count(), 1, "{text}");
            assert!(text.matches(COUNT_AGAIN).count() <= 1, "{text}");
        }
    }
    // No database goes back, so no queue does either.
    let (question, _) = say(&[], &["lists"]);
    assert!(!question.contains(WAITING_AGAIN), "{question}");
}

#[test]
fn forget_closes_older_open_updates_and_only_keeps_abandoned_copies() {
    for (begun, interrupted) in [(false, false), (true, false), (true, true)] {
        let root = ScratchDir::new("upgrade-forget");
        let windows = Windows::at(&root, Some(&root.join("no-daemon.json"))).unwrap();
        for (id, title, time) in [(OLDER, "Old update", 0), (NEWER, "New update", 1000)] {
            let dir = windows.root().join("windows").join(id);
            fs::create_dir_all(dir.join("saved")).unwrap();
            journal::create(&dir, id, time, None).unwrap();
            let mut metadata = UpdateMetadata::new(title.into(), None);
            metadata.finished_ms = Some(time);
            metadata.write(&dir).unwrap();
        }
        if begun {
            let mut owner = Owner::current().unwrap();
            owner.start_time += 1;
            let mut locked = Locked::open(windows.root(), NEWER).unwrap();
            // The second one says that files are about to be put back.
            for _ in 0..1 + usize::from(interrupted) {
                let owner = owner.clone();
                locked.append(Record::RevertStart { owner }).unwrap();
            }
        }
        let updates = windows.undo_candidates().unwrap();
        let newest = &updates[0];
        assert_eq!(newest.snapshot.id, NEWER);
        let mut report = UndoReport::new(UndoAction::Forget);
        let refused = report.forget(&windows, newest, |text| {
            assert!(text.contains("[y/N]"));
            assert!(text.contains("Older open updates will close too"));
            Err("No".into())
        });
        assert_eq!(refused.unwrap_err(), "No");
        assert_eq!(windows.undo_candidates().unwrap().len(), 2);
        report.updates.push(newest.summary());
        report.forget(&windows, newest, |_| Ok(())).unwrap();
        let state = if interrupted {
            "revert-interrupted"
        } else {
            "open"
        };
        assert_eq!(report.exit(), 0);
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "schema": "ck.upgrade.undo/v1", "action": "forget", "error": null, "restored": [],
                "updates": [
                    {"id": NEWER, "title": "New update", "finished": 1000,
                     "state": state, "modules": [], "stores": []},
                    {"id": OLDER, "title": "Old update", "finished": 0,
                     "state": "open", "modules": [], "stores": []}
                ]
            })
        );
        assert!(windows.undo_candidates().unwrap().is_empty());
        let older = windows.root().join("windows").join(OLDER);
        let newer = windows.root().join("windows").join(NEWER);
        assert!(!older.join("saved").exists());
        assert_eq!(newer.join("saved").exists(), interrupted);
        assert_eq!(
            windows.snapshot(OLDER).unwrap().state(Owner::liveness),
            State::Kept
        );
        assert_eq!(
            windows.snapshot(NEWER).unwrap().state(Owner::liveness),
            if begun { State::Abandoned } else { State::Kept }
        );
    }
}

/// Only what CortexKit deleted by itself gets a reason. After an undo, or after
/// the person gave the copies up, there is just nothing to undo.
#[test]
fn only_the_clean_up_explains_why_the_newest_update_cannot_be_undone() {
    for (reason, begun, said) in [
        (
            "healthy",
            false,
            Some("the new version has run well for a day"),
        ),
        (
            "healthy",
            true,
            Some("the new version has run well for a day"),
        ),
        ("expired", false, Some("it is more than a week old")),
        ("forgotten", false, None),
        ("no-backup", false, None),
    ] {
        let root = ScratchDir::new("upgrade-undo-too-late");
        let windows = Windows::at(&root, None).unwrap();
        for (id, time, reason) in [(OLDER, 0, "healthy"), (NEWER, 1000, reason)] {
            let dir = windows.root().join("windows").join(id);
            fs::create_dir_all(&dir).unwrap();
            journal::create(&dir, id, time, None).unwrap();
            let mut metadata = UpdateMetadata::new(id.into(), None);
            metadata.finished_ms = Some(time);
            metadata.close_reason = Some(reason.into());
            metadata.write(&dir).unwrap();
            let mut locked = Locked::open(windows.root(), id).unwrap();
            if begun {
                let mut owner = Owner::current().unwrap();
                owner.start_time += 1;
                locked.append(Record::RevertStart { owner }).unwrap();
            }
            let record = locked.snapshot().keeping();
            locked.append(record).unwrap();
        }
        let deleted = windows.copies_deleted();
        assert_eq!(deleted.is_some(), said.is_some(), "{reason}: {deleted:?}");
        if let Some(said) = said {
            assert!(deleted.unwrap().contains(said));
        }
    }
}
