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
