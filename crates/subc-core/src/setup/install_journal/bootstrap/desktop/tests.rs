use super::*;
use crate::setup::{install_lock::InstallHold, Component};
use cortexkit_test_support::ScratchDir;
use std::{cell::Cell, io::Write as _};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::setup::install_journal) enum Fault {
    BootstrapAct,
    JournalDiskFull,
    ProgramDiskFull,
    BootstrapDone,
    InventoryAct,
    Commit,
    RemoveBeforeAdoption,
    ChangeBeforeAdoption,
}

thread_local! {
    static FAULT: Cell<Option<Fault>> = const { Cell::new(None) };
}

pub(in crate::setup::install_journal) fn failing(point: Fault) -> bool {
    FAULT.get() == Some(point)
}

pub(in crate::setup::install_journal) fn fail_publication(
    target: &Path,
) -> Result<(), BootstrapError> {
    let filename = target.file_name().and_then(std::ffi::OsStr::to_str);
    if failing(Fault::ProgramDiskFull) && matches!(filename, Some("ck" | "ck.exe")) {
        let error = crate::setup::bootstrap_error::disk_full_error();
        return Err(BootstrapError::from_io(
            format!("injected install error; rerun the installer: {error}"),
            &error,
        ));
    }
    if failing(Fault::BootstrapAct) && matches!(filename, Some("ck" | "ck.exe"))
        || failing(Fault::InventoryAct) && filename == Some("installer-manifest.json")
    {
        return Err(BootstrapError::local(
            "injected install error; rerun the installer",
        ));
    }
    Ok(())
}

pub(super) fn alter_published_file(target: &Path) -> Result<(), String> {
    match FAULT.get() {
        Some(Fault::RemoveBeforeAdoption) => fs::remove_file(target),
        Some(Fault::ChangeBeforeAdoption) => fs::write(target, b"unexpected executable"),
        _ => return Ok(()),
    }
    .map_err(|error| error.to_string())
}

struct Fixture {
    _scratch: ScratchDir,
    root: PathBuf,
    source: PathBuf,
    metadata: ArchiveMetadata,
}

impl Fixture {
    fn new() -> Self {
        let scratch = ScratchDir::new("desktop-bootstrap-placement");
        let parent = scratch.path().canonicalize().unwrap();
        let source = parent.join("verified-candidate");
        let bytes = b"verified bootstrap fixture executable";
        fs::write(&source, bytes).unwrap();
        Self {
            _scratch: scratch,
            root: parent.join("install-root"),
            source,
            metadata: ArchiveMetadata {
                version: "1.2.3".into(),
                root_name: if cfg!(windows) { "ck.exe" } else { "ck" },
                archive_sha256: "a".repeat(64),
                executable_sha256: format!("{:x}", Sha256::digest(bytes)),
                lists_app: false,
                preserve_test_source: false,
            },
        }
    }

    fn manifest(&self) -> PathBuf {
        self.root.join("installer-manifest.json")
    }

    fn journal(&self) -> PathBuf {
        Journal::path(&self.manifest())
    }

    fn target(&self) -> PathBuf {
        destination(&self.root)
    }

    fn place(&self) -> Result<PathBuf, DesktopBootstrapError> {
        place_prepared(&self.root, &self.source, &self.metadata)
    }

    fn fail(&self, fault: Fault) -> DesktopBootstrapError {
        assert!(FAULT.replace(Some(fault)).is_none());
        let result = self.place();
        FAULT.set(None);
        result.unwrap_err()
    }

    fn lock_for_recovery(&self) -> InstallHold {
        InstallHold::take(&self.manifest(), "fixture recovery", install_lock::WAIT).unwrap()
    }
}

fn assert_no_retry_advice(message: &str) {
    assert!(!message.contains("ck setup"), "{message}");
    assert!(!message.contains("rerun"), "{message}");
}

#[test]
fn returns_a_path_only_after_committed_adoption() {
    let fixture = Fixture::new();
    let texts = fixture.source.with_file_name(release_notices::NAME);
    fs::write(texts, "license texts").unwrap();
    let target = fixture.place().unwrap();
    assert_eq!(target, fixture.target());
    let kept = release_notices::path(&fixture.root, Component::Core, "ck").unwrap();
    assert_eq!(fs::read_to_string(kept).unwrap(), "license texts");
    assert!(!fixture.journal().exists());
    assert!(!fixture.root.join(install_lock::HOLDER_NAME).exists());
    assert_eq!(
        fs::read(&target).unwrap(),
        fs::read(&fixture.source).unwrap()
    );
    let inventory = read_inventory(&fixture.manifest()).unwrap();
    let row = inventory.entry_for_path("managed-binary", &target).unwrap();
    assert_eq!(row["sha256"], fixture.metadata.executable_sha256);
    assert_eq!(row["archive_sha256"], fixture.metadata.archive_sha256);
    assert_eq!(row["version"], fixture.metadata.version);
    assert_eq!(fixture.place().unwrap_err().exit_code(), 2);
}

#[test]
fn classifies_returned_act_done_inventory_and_commit_errors_by_disk_state() {
    let fixture = Fixture::new();
    let error = fixture.fail(Fault::BootstrapAct);
    assert_eq!(error.exit_code(), 1);
    assert!(error
        .to_string()
        .contains("ck setup --stream --bootstrap-desktop"));
    assert!(!fixture.target().exists());
    assert!(fixture.journal().exists());
    assert_eq!(fixture.place().unwrap(), fixture.target());

    for (fault, end, inventory_published) in [
        (Fault::BootstrapDone, End::Handover, false),
        (Fault::InventoryAct, End::Sealed, false),
        (Fault::Commit, End::Sealed, true),
    ] {
        let fixture = Fixture::new();
        let error = fixture.fail(fault);
        assert_eq!(error.exit_code(), 1);
        let message = error.to_string();
        assert!(
            message.contains("Run installed `ck setup --stream`"),
            "{message}"
        );
        assert!(!message.contains("--bootstrap-desktop"));
        assert_eq!(
            fs::read(fixture.target()).unwrap(),
            fs::read(&fixture.source).unwrap()
        );
        assert_eq!(fixture.manifest().exists(), inventory_published);
        let (state, torn) = freshness::journal_prefix(&fixture.journal()).unwrap();
        assert!(state.end == end && torn.is_none());
        assert!(state.outcome.is_none());
    }
}

#[test]
fn adoption_verification_error_that_rolls_back_is_no_change() {
    let fixture = Fixture::new();
    let error = fixture.fail(Fault::RemoveBeforeAdoption);
    assert_eq!(error.exit_code(), 2);
    assert_no_retry_advice(&error.to_string());
    assert!(!fixture.target().exists());
    assert!(!fixture.manifest().exists());
    assert!(!fixture.journal().exists());
}

#[test]
fn adopted_destination_must_be_verified_before_giving_any_retry_advice() {
    let fixture = Fixture::new();
    let error = fixture.fail(Fault::ChangeBeforeAdoption);
    assert_eq!(error.exit_code(), 1);
    let message = error.to_string();
    assert!(message.contains(&fixture.target().display().to_string()));
    assert!(message.contains(&fixture.journal().display().to_string()));
    assert_no_retry_advice(&message);
    assert_eq!(
        fs::read(fixture.target()).unwrap(),
        b"unexpected executable"
    );
}

#[test]
fn matching_handover_with_replaced_ck_gets_no_retry_advice() {
    let fixture = Fixture::new();
    let error = fixture.fail(Fault::BootstrapDone);
    assert!(error
        .to_string()
        .contains("Run installed `ck setup --stream`"));

    let _hold = fixture.lock_for_recovery();
    let journal = fixture.journal();
    let target = fixture.target();
    let before = fs::read(&journal).unwrap();
    assert!(!fixture.manifest().exists());

    // Leave the valid handover and all its staging data unchanged. The only
    // difference from the recoverable state is the bytes at the public path.
    let replacement = b"different bytes at the published ck path";
    fs::write(&target, replacement).unwrap();
    let error = classify_failure(&fixture.manifest(), &fixture.metadata);

    assert_eq!(error.exit_code(), 1);
    let message = error.to_string();
    assert!(message.contains(&target.display().to_string()), "{message}");
    assert!(
        message.contains(&journal.display().to_string()),
        "{message}"
    );
    assert_no_retry_advice(&message);
    assert_eq!(fs::read(&target).unwrap(), replacement);
    assert_eq!(fs::read(&journal).unwrap(), before);
    assert!(!fixture.manifest().exists());
}

#[test]
fn a_torn_done_or_commit_only_guides_installed_recovery_for_matching_state() {
    for (fault, tail) in [
        (
            Fault::BootstrapDone,
            br#"{"record":"done","index":0"#.as_slice(),
        ),
        (
            Fault::Commit,
            br#"{"record":"close","outcome":"comm"#.as_slice(),
        ),
    ] {
        let mut fixture = Fixture::new();
        fixture.fail(fault);
        let _hold = fixture.lock_for_recovery();
        fs::OpenOptions::new()
            .append(true)
            .open(fixture.journal())
            .unwrap()
            .write_all(tail)
            .unwrap();
        let before = fs::read(fixture.journal()).unwrap();
        let manifest_before = fs::read(fixture.manifest()).ok();
        let target_before = fs::read(fixture.target()).unwrap();
        let manifest = fixture.manifest();
        let inspect = |metadata: &ArchiveMetadata| classify_failure(&manifest, metadata);
        let error = inspect(&fixture.metadata);
        assert_eq!(error.exit_code(), 1);
        assert!(
            error
                .to_string()
                .contains("Run installed `ck setup --stream`"),
            "{error}"
        );
        assert!(!error.to_string().contains("--bootstrap-desktop"));

        let archive = std::mem::replace(&mut fixture.metadata.archive_sha256, "b".repeat(64));
        assert_no_retry_advice(&inspect(&fixture.metadata).to_string());
        fixture.metadata.archive_sha256 = archive;
        let version = std::mem::replace(&mut fixture.metadata.version, "2.0.0".into());
        assert_no_retry_advice(&inspect(&fixture.metadata).to_string());
        fixture.metadata.version = version;

        assert_eq!(fs::read(fixture.journal()).unwrap(), before);
        assert_eq!(fs::read(fixture.manifest()).ok(), manifest_before);
        assert_eq!(fs::read(fixture.target()).unwrap(), target_before);

        fs::remove_file(fixture.target()).unwrap();
        let error = inspect(&fixture.metadata);
        assert_eq!(error.exit_code(), 1);
        assert_no_retry_advice(&error.to_string());
        assert_eq!(fs::read(fixture.journal()).unwrap(), before);
        assert!(!fixture.target().exists());
    }
}

#[test]
fn disk_full_during_journal_write_and_program_placement_is_no_space() {
    let journal = Fixture::new();
    let error = journal.fail(Fault::JournalDiskFull);
    assert_eq!(error.code(), "no_space");
    assert_eq!(error.exit_code(), 1);
    assert_eq!(
        fs::read(journal.target()).unwrap(),
        fs::read(&journal.source).unwrap()
    );
    assert!(!journal.manifest().exists());
    let (state, torn) = freshness::journal_prefix(&journal.journal()).unwrap();
    assert_eq!(state.end, End::Handover);
    assert_eq!(state.done, [false]);
    assert!(
        torn.is_none(),
        "the failed append must be truncated as before"
    );

    let program = Fixture::new();
    let error = program.fail(Fault::ProgramDiskFull);
    assert_eq!(error.code(), "no_space");
    assert_eq!(error.exit_code(), 1);
    assert!(!program.target().exists());
    assert!(!program.manifest().exists());
    let (state, torn) = freshness::journal_prefix(&program.journal()).unwrap();
    assert_eq!(state.end, End::Handover);
    assert_eq!(state.done, [false]);
    assert!(torn.is_none());
}
