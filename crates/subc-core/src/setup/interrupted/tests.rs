use super::*;
use crate::setup::install_journal::with_plan_digest;
use cortexkit_test_support::ScratchDir;
use std::{fs, path::PathBuf};

fn install(name: &str) -> (ScratchDir, PathBuf) {
    let root = ScratchDir::new(name);
    crate::setup::file_modes::create_private_directory(&root.join("root")).unwrap();
    let folder = root.join("root");
    (root, folder)
}

fn begin(root: &Path, digest: Option<&str>) {
    with_plan_digest(digest, || {
        Journal::create(&root.join("installer-manifest.json")).unwrap()
    });
}

#[test]
fn a_cut_off_update_names_its_plan_and_a_setup_does_not() {
    let (_scratch, root) = install("cut-off-kinds");
    assert_eq!(unfinished(&root), Ok(None));
    begin(&root, None);
    let journal = root.join("installer.journal");
    // An older `ck` reads such a journal, because it has nothing new.
    assert!(!fs::read_to_string(&journal).unwrap().contains("plan"));
    let left = unfinished(&root).unwrap().unwrap();
    assert_eq!(left, Unfinished::CutOff(CutOff::Setup));
    assert_eq!(left.error()["code"], "recovery_needed");
    assert_eq!(left.error()["plan_digest"], Value::Null);

    fs::remove_file(&journal).unwrap();
    let digest = "ab".repeat(32);
    begin(&root, Some(&digest));
    let left = unfinished(&root).unwrap().unwrap();
    assert_eq!(left.plan_digest(), Some(digest.as_str()));
    assert_eq!(left.error()["plan_digest"], digest.as_str());
    // No run file tells how far it came, so nothing is claimed about that.
    assert_eq!(left.error().get("installed"), None);

    // Looking changed nothing, so it says the same again.
    assert_eq!(unfinished(&root), Ok(Some(left)));

    // The update ended by itself, with a part left as it was.
    let sentence = "Automations still has the old version. Start the update again to finish it.";
    let run = [
        json!({"type": "start", "plan_digest": digest, "at_ms": 5}),
        json!({"type": "error", "code": "partly_updated", "sentence": sentence}),
        json!({"type": "end", "exit_code": 1, "at_ms": 9, "upgrade": {"result": "partly"}}),
    ];
    let file = update_runs::file(&root, "20261222T160000Z-4f9a");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, run.map(|line| format!("{line}\n")).concat()).unwrap();
    let left = unfinished(&root).unwrap().unwrap();
    assert_eq!(left.sentence(), sentence);
    assert_eq!(left.code(), "recovery_needed");
}

#[test]
fn a_journal_with_a_living_writer_is_busy_and_one_without_is_cut_off() {
    let (_scratch, root) = install("cut-off-busy");
    let digest = "ab".repeat(32);
    begin(&root, Some(&digest));
    let lock = crate::setup::install_lock::open_lock_file(&root.join("installer.lock")).unwrap();
    lock.lock().unwrap();
    let left = unfinished(&root).unwrap().unwrap();
    assert_eq!(left, Unfinished::Busy);
    assert_eq!(left.error().get("plan_digest"), None);
    // As setup does it. A closed file alone would keep the lock while a program that
    // another test starts at this moment still has a copy of it.
    lock.unlock().unwrap();
    assert_eq!(
        unfinished(&root).unwrap().unwrap().code(),
        "recovery_needed"
    );
}
