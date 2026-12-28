use std::{fs, path::PathBuf};

use serde_json::json;
use subc_control::restore::{
    plan::{LostHere, Plan},
    RestoreStatusState,
};

use super::*;
use std::path::Path;

const RUN: &str = "rr_0123456789abcdef0123456789abcdef";
const MODULE: &str = "sample-reader";
const ENDED: u64 = 10;

/// A run that placed one module and then ended as `state`.
fn run(unreadable: bool, state: RestoreStatusState) -> Records {
    let rows = if unreadable {
        vec![LostHere::unreadable_store()]
    } else {
        Vec::new()
    };
    let plan = Plan::from_value(json!({
        "schema":"cortexkit.restore-plan/v1", "here":{"machine_id":"sample-machine"},
        "backup":{"account_id":"01JTESTACCT00000000000000Q", "device":"0d".repeat(16),
            "manifest_id":"sample-backup", "commit_hash":"a".repeat(64), "made_at_ms":1},
        "modules":[{"module":MODULE, "how":"copy", "version":"1.0.0", "bytes":0,
            "entries":["sample-reader/store"], "lost_here":rows}],
    }))
    .unwrap();
    let mut records = Records::default();
    records.confirm(&plan, RUN.into(), 1, 2).unwrap();
    let run = records.runs.get_mut(RUN).unwrap();
    run.state = state;
    run.placed = vec![MODULE.into()];
    run.ended_at_ms = Some(ENDED);
    run.age = Age::new(ENDED);
    let folders = BTreeSet::from(["1:2".into()]);
    records.undo_folders.insert(
        RUN.into(),
        UndoFolders {
            folders,
            cleanup: None,
        },
    );
    records
}

fn assert_deadline(records: &mut Records, deadline: u64) {
    let start = records.undo_folders[RUN].cleanup.unwrap().age.looked_at_ms;
    for now in (start + DAY_MS..deadline - 1).step_by(DAY_MS as usize) {
        records.expire(now).unwrap();
    }
    records.expire(deadline - 1).unwrap();
    assert!(records.due().is_empty());
    records.expire(deadline).unwrap();
    assert_eq!(records.due().len(), 1);
}

#[test]
fn a_finished_restore_can_be_taken_back_for_thirty_days() {
    let mut records = run(false, RestoreStatusState::Done);
    for day in 1..30 {
        records.expire(ENDED + day * DAY_MS).unwrap();
    }
    records.expire(ENDED + RETENTION_MS - 1).unwrap();
    assert!(records.undo_question(RUN).unwrap().is_some());
    assert!(records.due().is_empty(), "it can still be asked for");
    let last = ENDED + RETENTION_MS;
    records.expire(last).unwrap();
    assert!(records.undo_question(RUN).is_err());
    // Whoever looked at the last moment still has a day.
    assert_deadline(&mut records, last + DAY_MS);
}

#[test]
fn a_clock_jump_and_restart_do_not_spend_the_undo_window() {
    let mut records = run(false, RestoreStatusState::Done);
    let jump = ENDED + 365 * DAY_MS;
    records.expire(jump).unwrap();
    assert!(records.undo_question(RUN).unwrap().is_some());
    assert!(records.due().is_empty());
    records.expire(jump - DAY_MS).unwrap();
    let mut records: Records =
        serde_json::from_slice(&serde_json::to_vec(&records).unwrap()).unwrap();
    assert_eq!(records.runs[RUN].age.elapsed_ms, DAY_MS);
    for day in 0..28 {
        records.expire(jump + day * DAY_MS).unwrap();
    }
    assert!(records.undo_question(RUN).unwrap().is_some());
    let last = jump + 28 * DAY_MS;
    records.expire(last).unwrap();
    assert!(records.undo_question(RUN).is_err());
    assert_deadline(&mut records, last + DAY_MS);
}

#[test]
fn putting_a_finished_restore_away_leaves_a_day() {
    let mut records = run(false, RestoreStatusState::Done);
    records.dismiss(RUN, 20).unwrap();
    assert_deadline(&mut records, 20 + DAY_MS);
    // The question promised thirty days for a store that nobody could read.
    let mut records = run(true, RestoreStatusState::Done);
    records.dismiss(RUN, 20).unwrap();
    assert_deadline(&mut records, 20 + RETENTION_MS);
}

#[test]
fn an_unfinished_restore_keeps_what_it_set_aside_for_thirty_days() {
    for state in [RestoreStatusState::Partial, RestoreStatusState::Expired] {
        let mut records = run(false, state);
        assert!(records.due().is_empty());
        records.dismiss(RUN, 20).unwrap();
        assert_deadline(&mut records, 20 + RETENTION_MS);
    }
}

struct Folders {
    root: cortexkit_test_support::ScratchDir,
    undo: PathBuf,
}

impl Folders {
    fn new() -> Self {
        let root = cortexkit_test_support::ScratchDir::new("restore-retention");
        let restores = super::super::paths::restores(&root).unwrap();
        let run = restores.join(RUN);
        let undo = run.join("undo");
        for folder in [&restores, &run, &undo] {
            subc_os::create_private_directory_exclusive(folder).unwrap();
        }
        Self { root, undo }
    }

    fn make(&self, name: &str) -> PathBuf {
        let folder = self.undo.join(name);
        subc_os::create_private_directory_exclusive(&folder).unwrap();
        subc_os::create_private_directory_exclusive(&folder.join("deeper")).unwrap();
        fs::write(folder.join("deeper/file"), name).unwrap();
        folder
    }

    fn clean(&self, known: &BTreeSet<String>) -> std::io::Result<usize> {
        remove::known_folders(
            &super::super::paths::restores(&self.root).unwrap(),
            RUN,
            known,
        )
    }
}

#[test]
fn the_clean_up_deletes_only_the_folders_that_the_restore_used() {
    let folders = Folders::new();
    let first = folders.make(MODULE);
    let kept_aside = folders.make("sample-reader.12");
    let known: BTreeSet<_> = [&first, &kept_aside]
        .into_iter()
        .map(|folder| folder_id(folder).unwrap())
        .collect();
    // Another folder has taken the first one's name.
    let elsewhere = folders.root.join("moved-away");
    fs::rename(&first, &elsewhere).unwrap();
    let other = folders.make(MODULE);
    assert_eq!(folders.clean(&known).unwrap(), 1);
    assert_eq!(
        fs::read_to_string(other.join("deeper/file")).unwrap(),
        MODULE
    );
    assert!(elsewhere.join("deeper/file").exists());
    assert!(!kept_aside.exists());
    // Without an identity nothing is deleted at all.
    assert_eq!(folders.clean(&BTreeSet::new()).unwrap(), 1);
    assert!(other.exists());
}

fn link(outside: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside, link).unwrap();
    // A junction, because a symbolic link needs a right that few accounts have.
    #[cfg(windows)]
    assert!(std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/j"])
        .args([link, outside])
        .status()
        .unwrap()
        .success());
}

#[test]
fn the_clean_up_removes_a_link_and_not_what_it_names() {
    let folders = Folders::new();
    let folder = folders.make(MODULE);
    let known = BTreeSet::from([folder_id(&folder).unwrap()]);
    let outside = folders.undo.with_file_name("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), b"not restore data").unwrap();
    link(&outside, &folder.join("link"));
    assert_eq!(folders.clean(&known).unwrap(), 0);
    assert!(!folder.exists());
    assert!(outside.join("keep").exists());
    // A link in the folder's place isn't followed either.
    link(&outside, &folder);
    let known = BTreeSet::from([folder_id(&outside).unwrap()]);
    assert_eq!(folders.clean(&known).unwrap(), 1);
    assert!(outside.join("keep").exists());
}
