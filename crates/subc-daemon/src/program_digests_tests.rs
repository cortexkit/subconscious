use super::*;
use cortexkit_test_support::ScratchDir;
use std::{fs, path::Path};

impl ProgramDigests {
    pub(super) fn count(&self, file: &File) {
        *self.entries().reads.entry(identity(file)).or_default() += 1;
    }

    /// How often the file at `path` was read whole. A file that another test
    /// deleted can have had the same number, so only compare two answers.
    pub(crate) fn reads_of(&self, path: &Path) -> usize {
        let file = File::open(path).unwrap();
        self.entries()
            .reads
            .get(&identity(&file))
            .copied()
            .unwrap_or_default()
    }

    /// As after a start of the service: nothing is known about this file.
    #[cfg(all(target_os = "linux", feature = "test-support"))]
    pub(crate) fn forget(&self, path: &Path) {
        let version = FileVersion::from_handle(&File::open(path).unwrap()).unwrap();
        self.entries().known.retain(|(known, _)| *known != version);
    }

    /// Remember `bytes` for the file at `path`, although its contents are
    /// different now. No program can bring this about; a test shows with it what still
    /// holds if one could.
    pub(crate) fn pretend(&self, path: &Path, bytes: ProgramBytes) {
        let version = FileVersion::from_handle(&File::open(path).unwrap()).unwrap();
        remember(&mut self.entries().known, version, bytes);
    }
}

fn identity(file: &File) -> String {
    format!("{:?}", subc_os::retained_file_identity(file).unwrap())
}

/// Wait until what is read from `path` can be remembered.
pub(crate) fn settle(path: &Path) {
    let version = FileVersion::from_handle(&File::open(path).unwrap()).unwrap();
    let ready = version.changed_at().unwrap() + SETTLED + Duration::from_millis(50);
    if let Ok(wait) = ready.duration_since(SystemTime::now()) {
        std::thread::sleep(wait);
    }
}

struct Rig {
    folder: ScratchDir,
    digests: ProgramDigests,
}

impl Rig {
    fn new(name: &str) -> Self {
        Self {
            folder: ScratchDir::new(name),
            digests: ProgramDigests::new(),
        }
    }

    fn write(&self, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = self.folder.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    /// The bytes that the memory gives for `path`, as their checksum.
    fn digest(&self, path: &Path) -> String {
        self.digests
            .known_or_read(&File::open(path).unwrap(), u64::MAX, &|| Ok(()))
            .unwrap()
            .hex_digest()
    }
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

#[test]
fn an_unchanged_program_is_read_once() {
    let rig = Rig::new("digest-once");
    let path = rig.write("program", b"#!first");
    settle(&path);
    for _ in 0..3 {
        assert_eq!(rig.digest(&path), sha256(b"#!first"));
    }
    assert_eq!(rig.digests.reads_of(&path), 1);
    let known = rig.digests.known(&File::open(&path).unwrap()).unwrap();
    assert!(known.script);
    assert_eq!(known.length, 7);
    // Reading it all the same is always possible.
    let file = File::open(&path).unwrap();
    rig.digests.read(&file, u64::MAX, &|| Ok(())).unwrap();
    assert_eq!(rig.digests.reads_of(&path), 2);
}

#[test]
fn another_file_at_the_same_path_is_read() {
    let rig = Rig::new("digest-replaced");
    let path = rig.write("program", b"approved");
    settle(&path);
    assert_eq!(rig.digest(&path), sha256(b"approved"));
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let new = rig.write("new", b"replaced");
    File::options()
        .write(true)
        .open(&new)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::rename(new, &path).unwrap();
    settle(&path);
    assert_eq!(rig.digest(&path), sha256(b"replaced"));
}

#[test]
fn a_rewrite_with_its_old_modification_time_put_back_is_read() {
    let rig = Rig::new("digest-rewritten");
    let path = rig.write("program", b"approved");
    settle(&path);
    assert_eq!(rig.digest(&path), sha256(b"approved"));
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, b"replaced").unwrap();
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    settle(&path);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
    assert_eq!(rig.digest(&path), sha256(b"replaced"));
}

/// Two writes within one tick can leave the same times. So a file that changed
/// a moment ago is read each time, although nothing about it differs.
#[test]
fn a_program_written_a_moment_ago_is_not_remembered() {
    let rig = Rig::new("digest-young");
    let path = rig.write("program", b"approved");
    assert_eq!(rig.digest(&path), sha256(b"approved"));
    assert!(rig.digests.known(&File::open(&path).unwrap()).is_none());
    assert_eq!(rig.digest(&path), sha256(b"approved"));
    assert_eq!(rig.digests.reads_of(&path), 2);
    fs::write(&path, b"replaced").unwrap();
    assert_eq!(rig.digest(&path), sha256(b"replaced"));
}

#[test]
fn a_program_that_changes_while_it_is_read_is_not_remembered() {
    let rig = Rig::new("digest-race");
    let path = rig.write("program", b"approved");
    settle(&path);
    let file = File::open(&path).unwrap();
    let changed = std::cell::Cell::new(false);
    rig.digests
        .read(&file, u64::MAX, &|| {
            if !changed.replace(true) {
                fs::write(&path, b"replaced")?;
            }
            Ok(())
        })
        .unwrap();
    // Not under the version from before the change either.
    assert!(rig.digests.entries().known.is_empty());
}

#[test]
fn the_oldest_program_is_forgotten_first() {
    let rig = Rig::new("digest-bound");
    let paths: Vec<_> = (0..=LIMIT)
        .map(|index| rig.write(&index.to_string(), index.to_string().as_bytes()))
        .collect();
    settle(paths.last().unwrap());
    for path in &paths {
        rig.digest(path);
    }
    let known = |path| rig.digests.known(&File::open(path).unwrap()).is_some();
    assert_eq!(rig.digests.entries().known.len(), LIMIT);
    assert!(!known(&paths[0]) && known(&paths[1]) && known(&paths[LIMIT]));
}

/// A program maps the file, writes back a byte that is there already, and waits.
/// Its next write changes none of the file's times.
#[cfg(target_os = "linux")]
#[test]
fn a_file_that_somebody_can_change_unseen_is_not_remembered() {
    use std::os::unix::fs::MetadataExt;

    let times = |path: &Path| {
        let now = fs::metadata(path).unwrap();
        (now.mtime(), now.mtime_nsec(), now.ctime(), now.ctime_nsec())
    };
    // When the system saves the file between the two writes, the second one
    // shows after all, and this must be tried again.
    let unseen = (0..5).any(|_| {
        let rig = Rig::new("digest-mapped");
        let path = rig.write("program", b"approved");
        let mut writer = subc_os::MappedForWriting::new(&path).unwrap();
        writer.set_last(writer.last());
        settle(&path);
        let before = times(&path);
        assert_eq!(rig.digest(&path), sha256(b"approved"));
        assert!(rig.digests.known(&File::open(&path).unwrap()).is_none());
        writer.set_last(b'!');
        drop(writer);
        let unseen = times(&path) == before;
        assert_eq!(rig.digest(&path), sha256(b"approve!"));
        unseen
    });
    assert!(unseen, "each write showed, so this test says nothing");
}

/// The module list may be wrong about a file that somebody can change unseen,
/// and only the list.
#[cfg(target_os = "linux")]
#[test]
fn only_the_module_list_remembers_such_a_file() {
    let rig = Rig::new("digest-shown");
    let path = rig.write("program", b"approved");
    settle(&path);
    let writer = subc_os::MappedForWriting::new(&path).unwrap();
    let file = File::open(&path).unwrap();
    let shown = rig.digests.digest_to_show(&file).unwrap();
    assert_eq!(shown.clone().into_text(), sha256(b"approved"));
    assert_eq!(rig.digests.digest_to_show(&file).unwrap(), shown);
    assert_eq!(rig.digests.reads_of(&path), 1);
    assert!(rig.digests.known(&file).is_none());
    drop(writer);
}
