use super::*;
use crate::setup::install_journal::{open_journal, FileStep, JournalKind, Record, Recovery};
use cortexkit_test_support::ScratchDir;
use std::io::Write as _;

const VERSION_TEXT: &str = "1.2.3";

struct Fixture {
    scratch: ScratchDir,
    root: PathBuf,
    source: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let scratch = ScratchDir::new("first-install-freshness");
        let parent = scratch.path().canonicalize().unwrap();
        let root = parent.join("install-root");
        subc_os::create_private_directory_exclusive(&root).unwrap();
        let source = parent.join("verified-candidate");
        fs::write(&source, b"verified fixture executable").unwrap();
        Self {
            scratch,
            root,
            source,
        }
    }

    fn manifest(&self) -> PathBuf {
        self.root.join("installer-manifest.json")
    }

    fn target(&self) -> PathBuf {
        super::super::destination(&self.root)
    }

    fn make_cmd(&self) {
        subc_os::create_private_directory_exclusive(self.target().parent().unwrap()).unwrap();
    }

    fn refuse(&self) -> String {
        let expected = preflight(&self.root).unwrap_err();
        let FreshInstallError::Refused(error) = FreshInstall::acquire(&self.root).unwrap_err()
        else {
            panic!("a dirty root must be refused without recovery");
        };
        assert_eq!(error, expected);
        assert!(!self.root.join(install_lock::LOCK_NAME).exists());
        error.to_string()
    }

    fn refuse_journal(&self) {
        let journal = Journal::path(&self.manifest());
        let before = fs::read(&journal).unwrap();
        self.refuse();
        assert_eq!(fs::read(journal).unwrap(), before);
    }
}

#[test]
fn empty_root_and_regular_lock_controls_are_accepted() {
    let fixture = Fixture::new();
    let new_root = fixture
        .scratch
        .path()
        .canonicalize()
        .unwrap()
        .join("absent");
    preflight(&new_root).unwrap();
    assert!(!new_root.exists());
    assert!(FreshInstall::acquire(&new_root).is_ok());

    fixture.make_cmd();
    let lock = fixture.root.join(install_lock::LOCK_NAME);
    let holder = fixture.root.join(install_lock::HOLDER_NAME);
    fs::write(&lock, b"persistent lock").unwrap();
    fs::write(&holder, b"stale holder").unwrap();
    preflight(&fixture.root).unwrap();
    assert_eq!(fs::read(&holder).unwrap(), b"stale holder");
    let hold = FreshInstall::acquire(&fixture.root).unwrap();
    assert_eq!(hold.manifest(), fixture.manifest());
    drop(hold);
    assert_eq!(fs::read(&lock).unwrap(), b"persistent lock");
    assert!(!holder.exists());
}

#[test]
fn refuses_manifest_identical_ck_orphan_and_legacy_entries_untouched() {
    for location in ["manifest", "identical", "unrelated", "legacy", "orphan"] {
        let fixture = Fixture::new();
        let (path, content) = match location {
            "manifest" => (fixture.manifest(), b"".to_vec()),
            "identical" => {
                fixture.make_cmd();
                (fixture.target(), fs::read(&fixture.source).unwrap())
            }
            "unrelated" => {
                fixture.make_cmd();
                (fixture.target().with_file_name("another-program"), vec![3])
            }
            "legacy" => {
                fs::create_dir(fixture.root.join("bin")).unwrap();
                (fixture.root.join("bin/ck.exe"), vec![4])
            }
            "orphan" => (
                fixture.root.join("installer-manifest.bootstrap.json"),
                vec![5],
            ),
            _ => unreachable!(),
        };
        fs::write(&path, &content).unwrap();
        fixture.refuse();
        assert_eq!(fs::read(path).unwrap(), content, "{location}");
    }
}

/// A computer that already has the Magic Context and AFT plugins: they made the
/// folder readable for everybody and keep their data in it.
#[test]
fn a_folder_with_data_of_plugins_is_a_first_install_and_becomes_private() {
    let fixture = Fixture::new();
    let scratch = fixture.scratch.path().canonicalize().unwrap();
    let root = scratch.join("made-by-a-plugin");
    fs::create_dir(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o775)).unwrap();
    }
    #[cfg(windows)]
    subc_os::windows_acl::test_support::grant_everyone_read(&root);
    assert!(install_lock::check_existing_root(&root).is_err());
    for folder in ["magic-context", "aft", "run"] {
        fs::create_dir(root.join(folder)).unwrap();
    }
    let data = root.join("magic-context/context.db");
    fs::write(&data, b"years of chats").unwrap();
    fs::write(root.join(".DS_Store"), b"Finder").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(scratch.join("other-disk"), root.join("alfonso")).unwrap();

    preflight(&root).unwrap();
    assert!(
        install_lock::check_existing_root(&root).is_err(),
        "looking at the folder must not change it"
    );
    drop(FreshInstall::acquire(&root).unwrap());
    install_lock::check_existing_root(&root).unwrap();
    assert_eq!(fs::read(&data).unwrap(), b"years of chats");

    // An installation without its record is still not a first install, and a
    // refusal leaves the folder as it was.
    let refused = scratch.join("damaged");
    fs::create_dir(&refused).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&refused, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::create_dir(refused.join("magic-context")).unwrap();
    fs::create_dir(refused.join("apps")).unwrap();
    assert!(preflight(&refused)
        .unwrap_err()
        .to_string()
        .contains("unexpected entry"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert!(FreshInstall::acquire(&refused).is_err());
        let mode = fs::metadata(&refused).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }
}

#[test]
fn refuses_directory_at_holder_before_creating_the_lock() {
    let fixture = Fixture::new();
    let holder = fixture.root.join(install_lock::HOLDER_NAME);
    fs::create_dir(&holder).unwrap();
    fs::write(holder.join("sentinel"), b"not an installer note").unwrap();
    assert!(fixture.refuse().contains("not a regular file"));
    assert_eq!(
        fs::read(holder.join("sentinel")).unwrap(),
        b"not an installer note"
    );
}

#[test]
fn refuses_links_in_root_cmd_and_holder_without_following_them() {
    let fixture = Fixture::new();
    let outside = fixture
        .scratch
        .path()
        .canonicalize()
        .unwrap()
        .join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("sentinel"), b"outside root").unwrap();
    for path in [
        fixture.root.join("bin"),
        fixture.root.join("cmd"),
        fixture.root.join(install_lock::HOLDER_NAME),
    ] {
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&path)
            .arg(&outside)
            .output()
            .unwrap()
            .status
            .success());
        fixture.refuse();
        assert!(is_reparse_point(&fs::symlink_metadata(&path).unwrap()));
        assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"outside root");
        #[cfg(unix)]
        fs::remove_file(path).unwrap();
        #[cfg(windows)]
        fs::remove_dir(path).unwrap();
    }
}

#[test]
fn refuses_when_the_root_cannot_be_inspected_as_a_directory() {
    let fixture = Fixture::new();
    fs::remove_dir(&fixture.root).unwrap();
    fs::write(&fixture.root, b"not an install root").unwrap();
    assert!(fixture.refuse().contains("not a regular directory"));
    assert_eq!(fs::read(fixture.root).unwrap(), b"not an install root");
}

fn handover(fixture: &Fixture, journal: &mut Journal) -> usize {
    let target = fixture.target();
    let dir = target.with_file_name(format!(".ck-install-{}-0", journal.id()));
    journal
        .prepare(Step {
            target,
            action: Action::Bootstrap {
                file: FileStep {
                    before: None,
                    after: files::digest(&fixture.source).unwrap(),
                    previous: None,
                    staged: Some(dir.join("next")),
                    staging_directory: dir,
                },
                archive_sha256: "a".repeat(64),
                version: VERSION_TEXT.into(),
            },
        })
        .unwrap()
}

#[test]
fn preserves_removal_and_install_journals_next_to_existing_state() {
    for (kind, handover_exists, neighbor) in [
        (JournalKind::Removal, false, ""),
        (JournalKind::Install, false, "manifest"),
        (JournalKind::Install, false, "target"),
        (JournalKind::Install, true, "manifest"),
    ] {
        let fixture = Fixture::new();
        let mut journal = Journal::create_with_kind(&fixture.manifest(), kind).unwrap();
        if handover_exists {
            handover(&fixture, &mut journal);
        }
        drop(journal);
        let neighbor = match neighbor {
            "manifest" => Some(fixture.manifest()),
            "target" => {
                fixture.make_cmd();
                Some(fixture.target())
            }
            _ => None,
        };
        if let Some(path) = &neighbor {
            fs::write(path, b"pre-existing").unwrap();
        }
        fixture.refuse_journal();
        if let Some(path) = neighbor {
            assert_eq!(fs::read(path).unwrap(), b"pre-existing");
        }
    }
}

#[test]
fn refuses_torn_journal_records_without_trimming_any_bytes() {
    for (begin, suffix) in [
        (false, "not a journal"),
        (false, r#"{"record":"begin","ver"#),
        (true, r#"{"record":"undo","phase":"qui"#),
    ] {
        let fixture = Fixture::new();
        let path = Journal::path(&fixture.manifest());
        if begin {
            drop(Journal::create(&fixture.manifest()).unwrap());
        } else {
            drop(open_journal(&path, true).unwrap());
        }
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(suffix.as_bytes())
            .unwrap();
        assert!(preflight(&fixture.root)
            .unwrap_err()
            .detail()
            .contains("incomplete final journal record"));
        fixture.refuse_journal();
        assert!(!fixture.target().exists());
        assert!(!fixture.manifest().exists());
        assert!(!fixture.root.join(install_lock::HOLDER_NAME).exists());
    }
}

#[test]
fn discards_an_empty_journal_left_before_begin() {
    let fixture = Fixture::new();
    let path = Journal::path(&fixture.manifest());
    drop(open_journal(&path, true).unwrap());
    preflight(&fixture.root).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"");
    let _hold = FreshInstall::acquire(&fixture.root).unwrap();
    assert!(!path.exists());
    assert!(!fixture.target().exists());
    assert!(!fixture.manifest().exists());
}

#[test]
fn preserves_handover_that_replaced_a_previous_target() {
    let fixture = Fixture::new();
    fixture.make_cmd();
    let target = fixture.target();
    fs::write(&target, b"previous image").unwrap();
    let mut journal = Journal::create(&fixture.manifest()).unwrap();
    files::bootstrap(
        &mut journal,
        &target,
        &fixture.source,
        "a".repeat(64),
        VERSION_TEXT.into(),
        None,
    )
    .unwrap();
    let previous = journal
        .step(0)
        .action
        .file()
        .unwrap()
        .previous
        .clone()
        .unwrap();
    drop(journal);
    fs::remove_file(target).unwrap();
    fixture.refuse_journal();
    assert_eq!(fs::read(previous).unwrap(), b"previous image");
}

#[test]
fn refuses_unrelated_stage_entries_before_appending_undo_records() {
    for artifact in ["previous", "unrelated"] {
        let fixture = Fixture::new();
        let mut journal = Journal::create(&fixture.manifest()).unwrap();
        fixture.make_cmd();
        let index = handover(&fixture, &mut journal);
        let dir = &journal.step(index).action.file().unwrap().staging_directory;
        files::create_stage(journal.id(), dir).unwrap();
        let leftover = dir.join(artifact);
        fs::write(&leftover, b"not this transaction's data").unwrap();
        drop(journal);
        fixture.refuse_journal();
        assert_eq!(fs::read(leftover).unwrap(), b"not this transaction's data");
    }
}

#[test]
fn resumes_rollback_only_when_its_published_target_matches() {
    for matches in [false, true] {
        let fixture = Fixture::new();
        let mut journal = Journal::create(&fixture.manifest()).unwrap();
        let index = handover(&fixture, &mut journal);
        files::act(&journal, index, files::Content::File(&fixture.source)).unwrap();
        journal
            .append(Record::Undo {
                phase: Undo::Quiesce,
            })
            .unwrap();
        drop(journal);
        let target = fixture.target();
        if matches {
            let hold = FreshInstall::acquire(&fixture.root).unwrap();
            assert!(!target.exists());
            assert!(!Journal::path(hold.manifest()).exists());
        } else {
            fs::write(&target, b"different bytes").unwrap();
            fixture.refuse_journal();
            assert_eq!(fs::read(&target).unwrap(), b"different bytes");
        }
    }
}

#[test]
fn discards_closed_undone_journal_and_its_verified_staging_data() {
    let fixture = Fixture::new();
    let mut journal = Journal::create(&fixture.manifest()).unwrap();
    let index = handover(&fixture, &mut journal);
    files::act(&journal, index, files::Content::File(&fixture.source)).unwrap();
    for phase in [Undo::Quiesce, Undo::Restore, Undo::Reactivate] {
        journal.append(Record::Undo { phase }).unwrap();
        FileRecovery
            .undo(journal.id(), phase, journal.step(index))
            .unwrap();
        journal.append(Record::Undone { phase, index }).unwrap();
    }
    journal
        .append(Record::Close {
            outcome: Outcome::Undone,
        })
        .unwrap();
    drop(journal);

    let hold = FreshInstall::acquire(&fixture.root).unwrap();
    assert!(!fixture.target().exists());
    assert!(!Journal::path(hold.manifest()).exists());
    assert!(entries(fixture.target().parent().unwrap())
        .unwrap()
        .next()
        .is_none());
}

#[cfg(feature = "test-support")]
mod process;

#[test]
fn foreign_ck_class_comes_from_the_real_preflight_without_changes() {
    let fixture = Fixture::new();
    fixture.make_cmd();
    fs::write(fixture.target(), b"someone else's ck").unwrap();
    let before = fs::read(fixture.target()).unwrap();

    let error = preflight(&fixture.root).unwrap_err();
    assert_eq!(error.class(), BootstrapErrorClass::OtherCk);
    assert_eq!(error.code(), "other_ck");
    assert!(error.retry(), "it works once the person has moved it aside");
    assert_eq!(fs::read(fixture.target()).unwrap(), before);
    assert!(!fixture.root.join(install_lock::LOCK_NAME).exists());
}
