use super::*;
use crate::setup::install_journal::{
    files::{self, Content, Kind},
    CleanupRefusal, FileStep, JournalKind, NextManifest, Recovery, Step, Undo, UndoPlan,
};

mod released;

/// Puts files back and finds every backup in use.
struct Busy;

impl Recovery for Busy {
    fn is_applied(&mut self, step: &Step) -> Result<bool, String> {
        files::verify(step)
    }

    fn can_replay(&mut self, id: &str, step: &Step) -> Result<bool, String> {
        files::can_replay(id, step)
    }

    fn replay(&mut self, id: &str, step: &Step) -> Result<(), String> {
        files::replay(id, step)
    }

    fn undo(&mut self, id: &str, phase: Undo, step: &Step) -> Result<(), String> {
        if phase == Undo::Restore && step.action.file().is_some() {
            files::restore(id, step)?;
        }
        Ok(())
    }

    fn discard(
        &mut self,
        _id: &str,
        _step: &Step,
        path: &Path,
        _identity: &str,
    ) -> Result<Vec<PathBuf>, CleanupRefusal> {
        Ok(vec![path.join("previous")])
    }
}

/// An update of a module that writes all that a released `ck` doesn't know, up to
/// where its new files are in place.
fn update(manifest: &Path) -> Journal {
    let program = manifest.with_file_name("ck-worker");
    fs::write(&program, b"old program").unwrap();
    let mut journal =
        super::super::with_plan_digest(Some(&"d".repeat(64)), || Journal::create(manifest))
            .unwrap();
    journal.note_update_stop("worker", true).unwrap();
    journal
        .append(Record::KeepNew {
            manifest: Some(NextManifest {
                path: manifest.to_owned(),
                contents: "owned".into(),
            }),
            program: vec![0],
        })
        .unwrap();
    files::place(
        &mut journal,
        &program,
        Kind::File,
        Content::Bytes(b"new program", 0o755),
    )
    .unwrap();
    journal
}

fn own(journal: &mut Journal, manifest: &Path) {
    files::place(
        journal,
        manifest,
        Kind::Inventory,
        Content::Bytes(b"owned", 0o600),
    )
    .unwrap();
}

/// A retired journal of an update of a module whose old program still ran, and
/// the folder with that program.
pub(crate) fn left_by_an_update(manifest: &Path) -> (PathBuf, PathBuf) {
    let mut journal = update(manifest);
    own(&mut journal, manifest);
    let stage = journal
        .step(0)
        .action
        .file()
        .unwrap()
        .staging_directory
        .clone();
    journal.commit(&mut Busy).unwrap();
    (only_entry(manifest), stage)
}

fn only_entry(manifest: &Path) -> PathBuf {
    assert!(!Journal::exists(manifest).unwrap());
    let found = entries(manifest).unwrap();
    assert_eq!(found.len(), 1);
    // Nothing else is in the folder either.
    assert_eq!(fs::read_dir(path(manifest)).unwrap().count(), 1);
    found.into_iter().next().unwrap()
}

/// What a `ck` from before this one makes of the journal in `file`.
#[track_caller]
fn assert_released_reads(file: &Path, committed: bool, steps: usize) {
    let found = released::read(&fs::read(file).unwrap()).unwrap();
    assert_eq!(found.id, file.file_stem().unwrap().to_str().unwrap());
    assert_eq!(found.committed, Some(committed));
    let (indexes, stages): (Vec<_>, Vec<_>) = found.cleanup.into_iter().unzip();
    assert_eq!(indexes, (0..steps).collect::<Vec<_>>());
    assert!(stages.iter().all(|stage| stage.is_dir()), "{stages:?}");
}

#[test]
fn a_released_ck_reads_what_an_update_leaves_behind() {
    let fixture = cortexkit_test_support::ScratchDir::new("retired-released");
    let manifest = fixture.join("installer-manifest.json");
    let (file, stage) = left_by_an_update(&manifest);
    assert_released_reads(&file, true, 2);

    // The next command finds the program still in use, and the one after it not.
    let (journal, outcome) = open(file.clone()).unwrap();
    let before = fs::read(&file).unwrap();
    journal.discard(&mut Busy, outcome).unwrap();
    assert_eq!(fs::read(only_entry(&manifest)).unwrap(), before);
    assert!(stage.exists());
    sweep(&manifest).unwrap();
    assert!(!file.exists() && !stage.exists());
}

/// Recovery had begun to take the update back when it found that the new version
/// has to stay.
#[test]
fn a_released_ck_reads_an_undo_that_turned_into_an_update() {
    let fixture = cortexkit_test_support::ScratchDir::new("retired-turned");
    let manifest = fixture.join("installer-manifest.json");
    let mut journal = update(&manifest);
    for record in [
        Record::UndoPlan {
            plan: UndoPlan::default(),
        },
        Record::Undo {
            phase: Undo::Quiesce,
        },
        Record::Undone {
            phase: Undo::Quiesce,
            index: 0,
        },
        Record::KeepNew {
            manifest: None,
            program: Vec::new(),
        },
    ] {
        journal.append(record).unwrap();
    }
    journal.done(0).unwrap();
    own(&mut journal, &manifest);
    journal.commit(&mut Busy).unwrap();
    assert_released_reads(&only_entry(&manifest), true, 2);
}

#[test]
fn a_released_ck_reads_an_update_that_was_taken_back() {
    let fixture = cortexkit_test_support::ScratchDir::new("retired-undone");
    let manifest = fixture.join("installer-manifest.json");
    let mut journal = update(&manifest);
    journal
        .append(Record::UndoPlan {
            plan: UndoPlan::default(),
        })
        .unwrap();
    assert_eq!(
        journal.recover_with(&mut Busy, true).unwrap(),
        Outcome::Undone
    );
    assert_eq!(fs::read(fixture.join("ck-worker")).unwrap(), b"old program");
    assert_released_reads(&only_entry(&manifest), false, 1);
}

/// The kinds of transaction that begin or end in another way than an update of a
/// module.
#[test]
fn a_released_ck_reads_a_removal_and_a_first_placement() {
    for kind in [JournalKind::Install, JournalKind::Removal] {
        let fixture = cortexkit_test_support::ScratchDir::new("retired-kinds");
        let manifest = fixture.join("installer-manifest.json");
        let program = fixture.join("ck");
        let mut journal = Journal::create_with_kind(&manifest, kind).unwrap();
        if kind == JournalKind::Install {
            let stage = fixture.join("stage");
            files::create_stage(journal.id(), &stage).unwrap();
            let index = journal
                .prepare(Step {
                    target: program,
                    action: Action::Bootstrap {
                        file: FileStep {
                            before: None,
                            after: Some("a".repeat(64)),
                            previous: None,
                            staged: None,
                            staging_directory: stage,
                        },
                        archive_sha256: "b".repeat(64),
                        version: "1.2.3".into(),
                    },
                })
                .unwrap();
            journal.done(index).unwrap();
        } else {
            fs::write(&program, b"old program").unwrap();
            files::place(&mut journal, &program, Kind::File, Content::Absent).unwrap();
        }
        own(&mut journal, &manifest);
        journal.commit(&mut Busy).unwrap();
        assert_released_reads(&only_entry(&manifest), true, 2);
    }
}

/// The open journal of an update has to be finished by the `ck` that wrote it or
/// a later one. A released one refuses it before it can change anything.
#[test]
fn a_released_ck_refuses_the_open_journal_of_an_update() {
    let fixture = cortexkit_test_support::ScratchDir::new("open-released");
    let manifest = fixture.join("installer-manifest.json");
    drop(update(&manifest));
    let error = released::read(&fs::read(Journal::path(&manifest)).unwrap()).unwrap_err();
    assert!(error.contains("unknown variant `update-stop`"), "{error}");
}

/// The command was cut off after the retired journal was there and before the open
/// one was gone.
#[test]
fn a_journal_that_was_retired_halfway_is_retired_again() {
    let fixture = cortexkit_test_support::ScratchDir::new("retired-halfway");
    let manifest = fixture.join("installer-manifest.json");
    let mut journal = update(&manifest);
    own(&mut journal, &manifest);
    journal.close_committed().unwrap();
    let closed = fs::read(Journal::path(&manifest)).unwrap();
    journal.cleanup_committed(&mut Busy).unwrap();
    let file = only_entry(&manifest);
    fs::write(path(&manifest).join("next"), b"half a jour").unwrap();
    let mut open = open_journal(&Journal::path(&manifest), true).unwrap();
    open.write_all(&closed).unwrap();
    drop(open);
    let recovered = Journal::open(&manifest)
        .unwrap()
        .unwrap()
        .recover(&mut Busy)
        .unwrap();
    assert_eq!(recovered, Outcome::Committed);
    assert!(!Journal::exists(&manifest).unwrap());
    assert_released_reads(&file, true, 2);
}

/// Windows doesn't delete a program that runs, nor a file that somebody has open
/// without sharing it.
#[cfg(windows)]
#[test]
fn a_backup_in_use_leaves_a_journal_that_a_released_ck_reads() {
    use std::os::windows::fs::OpenOptionsExt;

    let fixture = cortexkit_test_support::ScratchDir::new("retired-in-use");
    let manifest = fixture.join("installer-manifest.json");
    let mut journal = update(&manifest);
    own(&mut journal, &manifest);
    let stage = journal
        .step(0)
        .action
        .file()
        .unwrap()
        .staging_directory
        .clone();
    let in_use = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(stage.join("previous"))
        .unwrap();
    journal.commit(&mut FileRecovery).unwrap();
    let file = only_entry(&manifest);
    let found = released::read(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(found.committed, Some(true));
    assert_eq!(found.cleanup[0], (0, stage.clone()));
    sweep(&manifest).unwrap();
    assert_eq!(only_entry(&manifest), file);
    drop(in_use);
    sweep(&manifest).unwrap();
    assert!(!file.exists() && !stage.exists());
}

#[test]
fn retired_refusals_name_the_journal_to_inspect_and_move() {
    for case in ["bad-name", "wrong-id", "open"] {
        let fixture = cortexkit_test_support::ScratchDir::new("retired-journal-refusal");
        let manifest = fixture.join("manifest");
        let journal = Journal::create(&manifest).unwrap();
        let id = journal.id().to_owned();
        drop(journal);
        let dirname = path(&manifest);
        subc_os::create_private_directory_exclusive(&dirname).unwrap();
        let file = dirname.join(match case {
            "bad-name" => "wrong-name.journal".into(),
            "wrong-id" => "0-0.journal".into(),
            _ => format!("{id}.journal"),
        });
        fs::rename(Journal::path(&manifest), &file).unwrap();
        let before = fs::read(&file).unwrap();
        let error = sweep(&manifest).unwrap_err();
        assert!(
            error.contains(&format!(
                "inspect {} and move it out of installer.retired, then rerun",
                file.display()
            )),
            "{case}: {error}"
        );
        assert_eq!(
            fs::read(file).unwrap(),
            before,
            "a retired journal must never be undone"
        );
    }
}

#[test]
fn retired_refusal_explains_how_to_move_an_invalid_directory_aside() {
    let fixture = cortexkit_test_support::ScratchDir::new("retired-directory-refusal");
    let manifest = fixture.join("manifest");
    let dir = path(&manifest);
    fs::write(&dir, b"unexpected file").unwrap();
    let error = sweep(&manifest).unwrap_err();
    assert!(
        error.contains(&format!(
            "inspect {} and move it aside, then rerun",
            dir.display()
        )),
        "{error}"
    );
    assert_eq!(fs::read(dir).unwrap(), b"unexpected file");
}
