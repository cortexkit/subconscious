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
