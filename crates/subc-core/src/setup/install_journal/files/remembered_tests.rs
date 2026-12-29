//! Placing a program reads each file as rarely as it can, and still notices
//! every change between two steps.

use super::*;
use crate::setup::known_digests::tests::{change_secretly, hashed};
use crate::window::journal::content::copy_checked;
use cortexkit_test_support::ScratchDir;

type Hook = Box<dyn FnOnce(&Path)>;

thread_local! {
    static BEFORE_REPLACING: std::cell::RefCell<Option<Hook>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn before_replacing(target: &Path) {
    if let Some(hook) = BEFORE_REPLACING.take() {
        hook(target);
    }
}

struct Fixture {
    root: ScratchDir,
    journal: Journal,
    target: PathBuf,
    candidate: PathBuf,
}

const OLD: &[u8] = b"old program";
const NEW: &[u8] = b"new program";
const FOREIGN: &[u8] = b"not of ours";

impl Fixture {
    fn new() -> Self {
        let root = ScratchDir::new("remembered-digests");
        let (target, candidate) = (root.join("ck-aft"), root.join("candidate"));
        fs::write(&target, OLD).unwrap();
        fs::write(&candidate, NEW).unwrap();
        Self {
            journal: Journal::create(&root.join("inventory.json")).unwrap(),
            root,
            target,
            candidate,
        }
    }

    /// What an update looks at before it places a program: which file runs, and
    /// which one is going to.
    fn before(&self) {
        assert_eq!(
            remembered_program_digest(&self.target),
            digest(&self.target)
        );
        remembered_digest(&self.candidate).unwrap().unwrap();
    }

    fn prepare(&mut self) -> usize {
        let content = Content::File(&self.candidate);
        prepare(&mut self.journal, &self.target, Kind::File, &content).unwrap()
    }

    fn act(&self, index: usize) -> Result<(), String> {
        act(&self.journal, index, Content::File(&self.candidate))
    }
}

fn sha256(bytes: &[u8]) -> Option<String> {
    Some(format!("{:x}", Sha256::digest(bytes)))
}

#[test]
fn macos_process_type_write_errors_follow_the_public_digest() {
    let old = std::str::from_utf8(OLD).unwrap();
    let new = std::str::from_utf8(NEW).unwrap();
    for (visible, applied) in [(OLD, false), (FOREIGN, false), (NEW, true)] {
        let mut fixture = Fixture::new();
        let next = fixture
            .root
            .join(format!(".ck-install-{}-0/next", fixture.journal.id()));
        BEFORE_REPLACING.set(Some(Box::new(move |target| {
            // Make publication fail. The public file can be unchanged, edited
            // by another process, or already have the exact intended bytes.
            fs::remove_file(next).unwrap();
            if visible != OLD {
                fs::write(target, visible).unwrap();
            }
        })));
        assert_eq!(
            replace_optional(&mut fixture.journal, &fixture.target, old, new).unwrap(),
            applied
        );
        assert_eq!(fs::read(&fixture.target).unwrap(), visible);
        let reopened = Journal::open(&fixture.root.join("inventory.json"))
            .unwrap()
            .unwrap();
        assert_eq!(reopened.state.done, vec![true; usize::from(applied)]);
    }
}

/// Each name is one reading of a whole file.
#[test]
fn placing_a_program_reads_each_file_once() {
    let mut fixture = Fixture::new();
    let ((), read) = hashed(|| {
        remembered_program_digest(&fixture.target).unwrap();
        remembered_digest(&fixture.candidate).unwrap();
        let index = fixture.prepare();
        copy_checked(&fixture.target, &fixture.root.join("saved")).unwrap();
        fixture.act(index).unwrap();
        // The new program under its final name, for the inventory.
        assert_eq!(digest(&fixture.target).unwrap(), sha256(NEW));
        // Which program the service runs now, and the end of the transaction.
        remembered_program_digest(&fixture.target).unwrap();
        assert!(verify(fixture.journal.step(index)).unwrap());
    });
    assert_eq!(
        read,
        ["ck-aft", "candidate", "saved", "previous", "next", "ck-aft"]
    );
}

#[test]
fn a_program_that_changes_between_two_steps_isnt_replaced() {
    // After the journal has its digest.
    let mut fixture = Fixture::new();
    hashed(|| {
        fixture.before();
        let index = fixture.prepare();
        change_secretly(&fixture.target, FOREIGN);
        let error = fixture.act(index).unwrap_err();
        assert!(error.contains("changed after write-ahead"), "{error}");
        assert_eq!(fs::read(&fixture.target).unwrap(), FOREIGN);
    });

    // While the new one is copied beside it.
    let mut fixture = Fixture::new();
    hashed(|| {
        fixture.before();
        let index = fixture.prepare();
        BEFORE_REPLACING.set(Some(Box::new(|target| change_secretly(target, FOREIGN))));
        let error = fixture.act(index).unwrap_err();
        assert!(error.contains("recorded in the journal"), "{error}");
        assert_eq!(fs::read(&fixture.target).unwrap(), FOREIGN);
    });

    // Before the old one is kept for a replacement that comes later.
    let mut fixture = Fixture::new();
    hashed(|| {
        fixture.before();
        let index = fixture.prepare();
        change_secretly(&fixture.target, FOREIGN);
        let error = retain_previous(&fixture.journal, index).unwrap_err();
        assert!(error.contains("recorded in the journal"), "{error}");
    });

    // Before a file is only removed.
    let mut fixture = Fixture::new();
    hashed(|| {
        fixture.before();
        let step = Content::Absent;
        let index = prepare(&mut fixture.journal, &fixture.target, Kind::File, &step).unwrap();
        change_secretly(&fixture.target, FOREIGN);
        act(&fixture.journal, index, Content::Absent).unwrap_err();
        assert_eq!(fs::read(&fixture.target).unwrap(), FOREIGN);
    });
}

#[test]
fn every_step_records_what_a_changed_file_holds_now() {
    let mut fixture = Fixture::new();
    hashed(|| {
        fixture.before();
        change_secretly(&fixture.target, FOREIGN);
        change_secretly(&fixture.candidate, OLD);
        assert_eq!(
            remembered_program_digest(&fixture.target).unwrap(),
            sha256(FOREIGN)
        );
        let index = fixture.prepare();
        let file = fixture.journal.step(index).action.file().unwrap();
        assert_eq!(file.before, sha256(FOREIGN));
        assert_eq!(file.after, sha256(OLD));

        change_secretly(&fixture.target, NEW);
        let saved = copy_checked(&fixture.target, &fixture.root.join("saved"));
        assert_eq!(saved.ok(), sha256(NEW));
    });
}

#[test]
fn a_candidate_that_changes_before_it_is_copied_isnt_placed() {
    let mut fixture = Fixture::new();
    hashed(|| {
        fixture.before();
        let index = fixture.prepare();
        change_secretly(&fixture.candidate, FOREIGN);
        fixture.act(index).unwrap_err();
        assert_eq!(fs::read(&fixture.target).unwrap(), OLD);
    });
}

#[test]
fn a_new_program_that_changes_after_it_was_placed_isnt_accepted() {
    let mut fixture = Fixture::new();
    hashed(|| {
        fixture.before();
        let index = fixture.prepare();
        fixture.act(index).unwrap();
        assert!(verify(fixture.journal.step(index)).unwrap());
        change_secretly(&fixture.target, FOREIGN);
        assert!(!verify(fixture.journal.step(index)).unwrap());
    });
}

/// Undo reads what it takes away and what it brings back.
#[test]
fn undo_remembers_nothing() {
    let mut fixture = Fixture::new();
    let (index, _) = hashed(|| {
        fixture.before();
        let index = fixture.prepare();
        fixture.act(index).unwrap();
        assert!(verify(fixture.journal.step(index)).unwrap());
        index
    });
    let step = fixture.journal.step(index);
    let previous = step.action.file().unwrap().previous.clone().unwrap();
    let ((), read) = hashed(|| {
        remembered_digest(&fixture.target).unwrap();
        remembered_digest(&previous).unwrap();
        restore(fixture.journal.id(), step).unwrap();
    });
    // Its own two readings come after the two that only look.
    assert!(
        read.ends_with(&["ck-aft".into(), "previous".into()]),
        "{read:?}"
    );
    assert_eq!(fs::read(&fixture.target).unwrap(), OLD);
}
