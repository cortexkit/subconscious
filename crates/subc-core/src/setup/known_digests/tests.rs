use std::{
    cell::{Cell, RefCell},
    fs,
    path::PathBuf,
    time::Duration,
};

use super::*;
use cortexkit_test_support::ScratchDir;

thread_local! {
    static READ: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    static AHEAD: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

pub(super) fn note(path: &Path) {
    READ.with(|read| read.borrow_mut().push(path.to_owned()));
}

pub(super) fn ahead() -> Duration {
    AHEAD.get()
}

/// The names of the files that `run` hashes on this thread, in their order. To
/// it, every file was written an hour ago.
pub(crate) fn hashed<T>(run: impl FnOnce() -> T) -> (T, Vec<String>) {
    AHEAD.set(Duration::from_secs(3600));
    READ.take();
    let result = run();
    AHEAD.set(Duration::ZERO);
    let name = |path: PathBuf| path.file_name().unwrap().to_str().unwrap().to_owned();
    (result, READ.take().into_iter().map(name).collect())
}

/// Write `text` over a file of the same size and put its modification time
/// back. Only the time that the system keeps itself (`changed`) tells of it.
pub(crate) fn change_secretly(path: &Path, text: &[u8]) {
    let version = || Version::of(&File::open(path).unwrap()).unwrap();
    let before = version();
    assert_eq!(before.size, text.len() as u64);
    // The clock of the file system stands still for some milliseconds.
    while version().changed == before.changed {
        let modified = fs::metadata(path).unwrap().modified().unwrap();
        fs::write(path, text).unwrap();
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(modified).unwrap();
    }
    let after = version();
    assert_eq!(before.modified, after.modified);
    assert_eq!(before.file, after.file);
}

fn look(path: &Path) -> String {
    recall(path, &mut File::open(path).unwrap()).unwrap()
}

#[test]
fn a_file_is_read_again_only_after_a_change() {
    let root = ScratchDir::new("known-digests");
    let (file, other) = (root.join("file"), root.join("other"));
    fs::write(&file, "one").unwrap();
    fs::write(&other, "two").unwrap();
    let modified = fs::metadata(&file).unwrap().modified().unwrap();
    let writable = File::options().write(true).open(&other).unwrap();
    writable.set_modified(modified).unwrap();
    drop(writable);

    let ((), hashed) = hashed(|| {
        let one = look(&file);
        assert_eq!(look(&file), one);
        assert_eq!(READ.with(|read| read.borrow().len()), 1);

        change_secretly(&file, b"six");
        let six = look(&file);
        assert_ne!(six, one);

        // Another file with the same size and the same modification time.
        fs::rename(&other, &file).unwrap();
        let two = look(&file);
        assert!(two != one && two != six);

        // A check that must see the bytes always does.
        let read = read(&file, &mut File::open(&file).unwrap()).unwrap();
        assert_eq!(read, two);
    });
    assert_eq!(hashed, ["file"; 4]);
}

#[test]
fn only_a_file_whose_next_write_must_show_is_remembered() {
    let now = 1_800_000_000_000 * MILLISECOND;
    let settled = |modified_ms: i128, changed: i128| {
        let version = Version {
            device: 1,
            file: 2,
            size: 3,
            modified: now - modified_ms * MILLISECOND,
            changed: now - changed,
        };
        version.is_settled(now)
    };
    let fine = 5000 * MILLISECOND + 123_456;
    assert!(settled(2000, fine));
    assert!(!settled(1999, fine));
    assert!(
        !settled(-3_600_000, fine),
        "it says that it's from the future"
    );
    assert!(settled(5000, 100 * MILLISECOND + 1));
    assert!(!settled(5000, 99 * MILLISECOND + 1));
    // Clocks of 1 s, 2 s and 10 ms, however long ago the change was.
    for coarse in [1000, 2000, 86_400_000, 10] {
        assert!(!settled(86_400_000, coarse * MILLISECOND));
    }
}

#[test]
fn a_file_that_was_just_written_is_read_every_time() {
    let root = ScratchDir::new("known-digests-fresh");
    let path = root.join("file");
    fs::write(&path, "one").unwrap();
    // So that a slow computer doesn't let the two seconds pass.
    let file = File::options().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    drop(file);
    READ.take();
    assert_eq!(look(&path), look(&path));
    assert_eq!(READ.take().len(), 2);
}
