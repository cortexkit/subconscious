use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, TryLockError},
    io::{self, BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{cut::cut, Refusal};

const SCHEMA: &str = "ck.restore.event/v1";

/// A durable local record says only what might have happened to files. The
/// service's own history decides which authorized steps are closed.
pub(super) struct Journal {
    file: File,
    rows: Vec<Value>,
    seq: u64,
}

impl Drop for Journal {
    fn drop(&mut self) {
        // A module spawned on another thread can briefly inherit the file
        // descriptor until exec. Release this writer's lock here regardless.
        let _ = self.file.unlock();
    }
}

/// The folders that a restore of one module moves files between.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Root {
    Data,
    Undo,
    Stage,
}

pub(super) struct Roots {
    pub data: PathBuf,
    pub undo: PathBuf,
    pub stage: PathBuf,
}

/// A place below one of the folders. An empty path is the folder itself. Whoever
/// changes a row of the journal can't name a place anywhere else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Place {
    root: Root,
    #[serde(deserialize_with = "ordinary")]
    path: String,
}

fn ordinary<'de, D: serde::Deserializer<'de>>(row: D) -> Result<String, D::Error> {
    let path = String::deserialize(row)?;
    if path.is_empty() || plain(&path) {
        Ok(path)
    } else {
        Err(serde::de::Error::custom("not an ordinary relative path"))
    }
}

/// Whether every part of a relative path is an ordinary name on this system.
pub(super) fn plain(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && !part.contains(['\\', ':'])
            && !part.chars().any(char::is_control)
            && (!cfg!(windows)
                || !(part.ends_with(['.', ' '])
                    || part.contains(['<', '>', '"', '|', '?', '*'])
                    || super::copy::windows_device(part)))
    })
}

impl Place {
    pub fn new(root: Root, path: impl Into<String>) -> Self {
        Self {
            root,
            path: path.into(),
        }
    }

    fn inside(&self, roots: &Roots) -> PathBuf {
        let root = match self.root {
            Root::Data => &roots.data,
            Root::Undo => &roots.undo,
            Root::Stage => &roots.stage,
        };
        let parts = self.path.split('/').filter(|part| !part.is_empty());
        parts.fold(root.clone(), |at, part| at.join(part))
    }
}

/// Where a new file of the module waits in the stage, as `new/<path>`.
pub(super) fn fresh(path: &str) -> Place {
    let path = if path.is_empty() {
        "new".into()
    } else {
        format!("new/{path}")
    };
    Place::new(Root::Stage, path)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Move {
    pub from: Place,
    pub to: Place,
    /// The module may delete it at its start, when it has taken it over.
    #[serde(default)]
    pub consumed_on_start: bool,
}

impl Move {
    pub fn new(from: Place, to: Place) -> Self {
        Self {
            from,
            to,
            consumed_on_start: false,
        }
    }

    /// A placement only ever sets the module's old files aside and puts the
    /// staged ones where they belong, each under the same path.
    fn places(&self) -> bool {
        match (self.from.root, self.to.root) {
            (Root::Data, Root::Undo) => self.from.path == self.to.path,
            (Root::Stage, Root::Data) => self.from == fresh(&self.to.path),
            _ => false,
        }
    }
}

struct Paths {
    from: PathBuf,
    to: PathBuf,
}

impl Paths {
    fn of(movement: &Move, roots: &Roots) -> Self {
        Self {
            from: movement.from.inside(roots),
            to: movement.to.inside(roots),
        }
    }

    fn back(self) -> Self {
        Self {
            from: self.to,
            to: self.from,
        }
    }
}

impl Journal {
    pub fn open(root: &Path, run: &str) -> Result<Self, Refusal> {
        if !valid_run(run) {
            return Err(Refusal::new(
                "run_unknown",
                "CortexKit could not find that restore. Check its restore ID.",
            ));
        }
        let directory = root.join("restores");
        crate::setup::file_modes::create_private_directory(&directory)
            .map_err(|_| journal_failed())?;
        let file_path = directory.join(format!("{run}.jsonl"));
        let mut file =
            crate::setup::install_lock::open_lock_file(&file_path).map_err(|_| journal_failed())?;
        match file.try_lock() {
            Ok(()) => (),
            Err(TryLockError::WouldBlock) => {
                return Err(Refusal::new(
                    "restore_running",
                    "This restore is already running.",
                ))
            }
            Err(TryLockError::Error(_)) => return Err(journal_failed()),
        }
        // A synced intent is only useful after a power cut if the name of the
        // record, and the directory that holds it, are durable too.
        #[cfg(unix)]
        for parent in [&directory, root] {
            subc_os::open_directory_nofollow_all(parent)
                .map_err(|_| journal_failed())?
                .sync_all()
                .map_err(|_| journal_failed())?;
        }
        let mut rows = Vec::new();
        let mut seq = 0u64;
        let mut valid = 0u64;
        let mut reader = BufReader::new(&file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let size = reader
                .read_until(b'\n', &mut line)
                .map_err(|_| journal_failed())?;
            if size == 0 || !line.ends_with(b"\n") {
                break;
            }
            let row: Value = serde_json::from_slice(&line).map_err(|_| journal_failed())?;
            if row["schema"] != SCHEMA || row["seq"].as_u64() != seq.checked_add(1) {
                return Err(journal_failed());
            }
            valid += size as u64;
            seq += 1;
            rows.push(row);
        }
        // A crash can split an append. No rename followed a partial intent:
        // do not append until the log ends at its last complete event again.
        file.set_len(valid).map_err(|_| journal_failed())?;
        file.seek(SeekFrom::Start(valid))
            .map_err(|_| journal_failed())?;
        Ok(Self { file, rows, seq })
    }

    pub fn event(&mut self, kind: &str, fields: Value) -> Result<u64, Refusal> {
        cut();
        let seq = self.seq.checked_add(1).ok_or_else(journal_failed)?;
        let mut row = fields;
        row["schema"] = SCHEMA.into();
        row["seq"] = seq.into();
        row["type"] = kind.into();
        let mut bytes = serde_json::to_vec(&row).map_err(|_| journal_failed())?;
        bytes.push(b'\n');
        self.file
            .write_all(&bytes)
            .and_then(|()| self.file.sync_all())
            .map_err(|_| journal_failed())?;
        self.seq = seq;
        self.rows.push(row);
        cut();
        Ok(seq)
    }

    pub fn is_new(&self) -> bool {
        self.rows.is_empty()
    }

    /// Whether rows of this restore are missing, so nobody can say what was moved.
    pub fn was_lost(&self) -> bool {
        self.rows.iter().any(|row| row["type"] == "record_lost")
    }

    pub fn next(&self) -> u64 {
        self.seq + 1
    }

    pub fn placement(&mut self, module: &str) -> Result<u64, Refusal> {
        self.event("placing", json!({"module": module}))
    }

    pub fn active_placement(&self, module: &str) -> Option<u64> {
        self.rows
            .iter()
            .rev()
            .filter(|row| row["module"] == module)
            .find_map(|row| match row["type"].as_str() {
                Some("placing") => Some(row["seq"].as_u64()),
                Some("placement_undone") => Some(None),
                _ => None,
            })
            .flatten()
    }

    pub fn checked_bytes(&self, module: &str) -> Option<u64> {
        self.rows
            .iter()
            .rev()
            .find(|row| row["type"] == "checked" && row["module"] == module)
            .and_then(|row| row["needs_bytes"].as_u64())
    }

    /// The digest of the module's program when this restore first dealt with it.
    pub fn program(&self, module: &str) -> Option<&str> {
        self.rows
            .iter()
            .find(|row| row["type"] == "program" && row["module"] == module)
            .and_then(|row| row["sha256"].as_str())
    }

    pub fn rename(
        &mut self,
        placement: u64,
        roots: &Roots,
        movement: &Move,
    ) -> Result<(), Refusal> {
        let paths = Paths::of(movement, roots);
        if !movement.places() || !exists(&paths.from)? || exists(&paths.to)? {
            return Err(journal_failed());
        }
        let id = self.event("rename", json!({"placement":placement, "move":movement}))?;
        perform(&paths)?;
        self.event("renamed", json!({"rename":id}))?;
        Ok(())
    }

    /// Make a folder in the module's data, and its parents.
    pub fn mkdir(&mut self, placement: u64, roots: &Roots, path: &str) -> Result<(), Refusal> {
        let parts = path.match_indices('/').map(|(end, _)| end);
        let ends = [0].into_iter().chain(parts).chain([path.len()]);
        for end in ends.collect::<BTreeSet<_>>() {
            let folder = Place::new(Root::Data, &path[..end]);
            let at = folder.inside(roots);
            if exists(&at)? {
                subc_os::open_directory_nofollow_all(&at).map_err(|_| journal_failed())?;
                continue;
            }
            self.event("mkdir", json!({"placement":placement, "folder":folder}))?;
            private_folder(&at)?;
        }
        Ok(())
    }

    /// Put back what a placement moved. What the module has by now goes into
    /// `taken-back` inside its undo folder. Everything the journal says is read
    /// before the first file moves.
    pub fn undo_placement(
        &mut self,
        module: &str,
        placement: u64,
        roots: &Roots,
    ) -> Result<(), Refusal> {
        let read = |row: &Value| -> Result<Move, Refusal> {
            serde_json::from_value(row["move"].clone()).map_err(|_| journal_failed())
        };
        let id = |value: &Value| value.as_u64().ok_or_else(journal_failed);
        let mut moves = BTreeMap::new();
        let mut folders = Vec::new();
        let mut absent = Vec::new();
        let mut reversed = BTreeSet::new();
        let mut reversing = BTreeSet::new();
        let mut placed = BTreeSet::new();
        for row in &self.rows {
            let own = row["placement"] == placement;
            match row["type"].as_str() {
                Some("rename") if own => {
                    let movement = read(row)?;
                    if !movement.places() {
                        return Err(journal_failed());
                    }
                    moves.insert(id(&row["seq"])?, movement);
                }
                Some("mkdir") if own => {
                    let folder: Place = serde_json::from_value(row["folder"].clone())
                        .map_err(|_| journal_failed())?;
                    if folder.root != Root::Data {
                        return Err(journal_failed());
                    }
                    folders.push(folder.inside(roots));
                }
                Some("absent") if own => {
                    absent = serde_json::from_value::<Vec<Place>>(row["places"].clone())
                        .map_err(|_| journal_failed())?;
                    if absent.iter().any(|place| place.root != Root::Data) {
                        return Err(journal_failed());
                    }
                }
                Some("retaining") if own => drop(read(row)?),
                Some("renamed") => drop(placed.insert(id(&row["rename"])?)),
                Some("reverse_rename") => drop(reversing.insert(id(&row["rename"])?)),
                Some("reverse_renamed") => drop(reversed.insert(id(&row["rename"])?)),
                _ => (),
            }
        }
        private_folder(&roots.stage)?;
        // What wasn't there before the placement, such as a database's side file
        // or the module's answer to this restore, leaves with the new data.
        for place in absent {
            if exists_below(&place.inside(roots))? {
                let to = fresh(&place.path);
                private_parent(&to.inside(roots))?;
                self.retain(placement, roots, &Move::new(place, to))?;
            }
        }
        for (id, movement) in moves.into_iter().rev() {
            if reversed.contains(&id) {
                continue;
            }
            let paths = Paths::of(&movement, roots);
            private_parent(&paths.from)?;
            let begun = reversing.contains(&id);
            match (exists(&paths.from)?, exists_below(&paths.to)?) {
                // The worker didn't finish moving this file, or the reverse
                // move finished before the worker could acknowledge it.
                (true, false) if begun || !placed.contains(&id) => {}
                (false, false) if movement.consumed_on_start && placed.contains(&id) => (),
                (from, true) if !from || placed.contains(&id) => {
                    if from {
                        // The module made a file of this name again after it
                        // started. Keep that before the old one comes back.
                        if movement.from.root != Root::Data {
                            return Err(journal_failed());
                        }
                        let aside = fresh(&movement.from.path);
                        private_parent(&aside.inside(roots))?;
                        self.retain(placement, roots, &Move::new(movement.from, aside))?;
                    }
                    if !begun {
                        self.event("reverse_rename", json!({"rename":id}))?;
                    }
                    perform(&paths.back())?;
                }
                // Never guess which of two files is authoritative.
                _ => return Err(journal_failed()),
            }
            self.event("reverse_renamed", json!({"rename":id}))?;
        }
        for folder in folders.into_iter().rev() {
            // A module may have written something new after it was started.
            // Only empty directories made during placement can be removed.
            remove_empty(&folder).map_err(|_| journal_failed())?;
        }
        if exists(&fresh("").inside(roots))? {
            private_folder(&roots.undo)?;
            let taken_back = Place::new(Root::Undo, "taken-back");
            self.retain(placement, roots, &Move::new(fresh(""), taken_back))?;
        }
        remove_empty(&roots.stage).map_err(|_| journal_failed())?;
        self.event(
            "placement_undone",
            json!({"module":module, "placement":placement}),
        )?;
        Ok(())
    }

    fn retain(&mut self, placement: u64, roots: &Roots, movement: &Move) -> Result<(), Refusal> {
        let row = json!({"placement":placement, "move":movement});
        let begun = self.rows.iter().any(|known| {
            known["type"] == "retaining"
                && known["placement"] == row["placement"]
                && known["move"] == row["move"]
        });
        let paths = Paths::of(movement, roots);
        if exists(&paths.to)? {
            return Err(journal_failed());
        }
        if !begun {
            self.event("retaining", row)?;
        }
        perform(&paths)
    }
}

fn private_folder(path: &Path) -> Result<(), Refusal> {
    crate::setup::file_modes::create_private_directory(path).map_err(|_| journal_failed())
}

fn private_parent(path: &Path) -> Result<(), Refusal> {
    let parent = path.parent().ok_or_else(journal_failed)?;
    if fs::symlink_metadata(parent).is_ok() {
        return Ok(());
    }
    private_folder(parent)
}

/// Remove a folder and the folders in it, as long as they hold nothing else.
pub(super) fn remove_empty(folder: &Path) -> io::Result<()> {
    let found = match fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        found => found?,
    };
    for entry in found {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty(&entry.path())?;
        }
    }
    match fs::remove_dir(folder) {
        Err(error) if error.kind() != io::ErrorKind::DirectoryNotEmpty => Err(error),
        _ => Ok(()),
    }
}

/// As [`exists`], but the folder above may be gone as well.
fn exists_below(path: &Path) -> Result<bool, Refusal> {
    let parent = path.parent().ok_or_else(journal_failed)?;
    match fs::symlink_metadata(parent) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        _ => exists(path),
    }
}

fn exists(path: &Path) -> Result<bool, Refusal> {
    let parent = path.parent().ok_or_else(journal_failed)?;
    subc_os::open_directory_nofollow_all(parent).map_err(|_| journal_failed())?;
    match fs::symlink_metadata(path) {
        Ok(meta) if crate::setup::install_journal::is_reparse_point(&meta) => Err(journal_failed()),
        Ok(meta) if meta.is_file() || meta.is_dir() => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        _ => Err(journal_failed()),
    }
}

fn perform(movement: &Paths) -> Result<(), Refusal> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if !exists(&movement.from)? || exists(&movement.to)? {
            return Err(journal_failed());
        }
        match rename_filesystem(movement) {
            Ok(()) => break,
            Err(error)
                if cfg!(windows)
                    && matches!(error.raw_os_error(), Some(5 | 32 | 33))
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return Err(journal_failed()),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn rename_filesystem(movement: &Paths) -> io::Result<()> {
    use rustix::fs::{renameat, statat, AtFlags, FileType};
    let bad_path = || io::Error::other("not a plain restore path");
    let from = movement.from.file_name().ok_or_else(bad_path)?;
    let to = movement.to.file_name().ok_or_else(bad_path)?;
    let from_dir =
        subc_os::open_directory_nofollow_all(movement.from.parent().ok_or_else(bad_path)?)
            .map_err(io::Error::other)?;
    let to_dir = subc_os::open_directory_nofollow_all(movement.to.parent().ok_or_else(bad_path)?)
        .map_err(io::Error::other)?;
    let metadata = statat(&from_dir, from, AtFlags::SYMLINK_NOFOLLOW)?;
    if !matches!(
        FileType::from_raw_mode(metadata.st_mode),
        FileType::Directory | FileType::RegularFile
    ) {
        return Err(bad_path());
    }
    match statat(&to_dir, to, AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => (),
        _ => return Err(bad_path()),
    }
    renameat(&from_dir, from, &to_dir, to)?;
    from_dir.sync_all()?;
    to_dir.sync_all()
}

#[cfg(windows)]
fn rename_filesystem(movement: &Paths) -> io::Result<()> {
    fs::rename(&movement.from, &movement.to)
}

pub(super) fn valid_run(run: &str) -> bool {
    run.strip_prefix("rr_").is_some_and(|id| {
        !id.is_empty()
            && id.len() <= 80
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    })
}

fn journal_failed() -> Refusal {
    Refusal::new("restore_record_unreadable", "CortexKit could not record or check what changed. Leave the data folders where they are and try continuing this restore.")
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN: &str = "rr_11111111111111111111111111111111";

    fn roots(root: &Path) -> Roots {
        Roots {
            data: root.join("data"),
            undo: root.join("undo"),
            stage: root.join("stage"),
        }
    }

    fn folder_with(path: &Path, text: &str) {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("store"), text).unwrap();
    }

    #[test]
    fn restore_recovers_before_and_after_each_rename_and_receipt() {
        for boundary in 0..=6 {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let roots = roots(&root);
            folder_with(&roots.data, "what was here");
            folder_with(&roots.stage.join("new"), "what came back");
            let mut journal = Journal::open(&root, RUN).unwrap();
            let placement = journal.placement("example").unwrap();
            let moves = [
                Move::new(Place::new(Root::Data, ""), Place::new(Root::Undo, "")),
                Move::new(fresh(""), Place::new(Root::Data, "")),
            ];
            for (index, movement) in moves.iter().enumerate() {
                let base = index * 3;
                let paths = Paths::of(movement, &roots);
                if boundary > base {
                    let id = journal
                        .event("rename", json!({"placement":placement, "move":movement}))
                        .unwrap();
                    if boundary > base + 1 {
                        fs::rename(&paths.from, &paths.to).unwrap();
                        if boundary > base + 2 {
                            journal.event("renamed", json!({"rename":id})).unwrap();
                        }
                    }
                }
            }
            // A partial event must not hide an earlier complete rename intent.
            journal.file.write_all(b"{\"seq\":").unwrap();
            drop(journal);
            let mut journal = Journal::open(&root, RUN).unwrap();
            journal
                .undo_placement("example", placement, &roots)
                .unwrap();
            let read = |path: PathBuf| fs::read_to_string(path.join("store")).unwrap();
            assert_eq!(read(roots.data), "what was here", "cut {boundary}");
            let kept = roots.undo.join("taken-back");
            assert_eq!(read(kept), "what came back", "cut {boundary}");
            assert!(!roots.stage.exists(), "cut {boundary}");
            assert!(journal.active_placement("example").is_none());
        }
    }

    #[test]
    fn restore_a_changed_journal_moves_nothing() {
        let good =
            json!({"from":{"root":"data","path":"store"}, "to":{"root":"undo","path":"store"}});
        for (at, value) in [
            ("/from/path", json!("../elsewhere")),
            ("/to/path", json!("/etc/passwd")),
            ("/to/path", json!("other")),
            ("/to/root", json!("anywhere")),
            ("/from", json!("/data/store")),
            // The same way out of both folders, so the two places still match.
            (
                "",
                json!({"from":{"root":"data","path":"../x"}, "to":{"root":"undo","path":"../x"}}),
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let roots = roots(&root);
            folder_with(&roots.data, "restored");
            folder_with(&roots.undo, "old");
            fs::write(root.join("x"), "somebody else's").unwrap();
            let mut journal = Journal::open(&root, RUN).unwrap();
            let placement = journal.placement("example").unwrap();
            for changed in [false, true] {
                let mut movement = good.clone();
                if changed {
                    *movement.pointer_mut(at).unwrap() = value.clone();
                }
                let row = json!({"placement":placement, "move":movement});
                let id = journal.event("rename", row).unwrap();
                journal.event("renamed", json!({"rename":id})).unwrap();
            }
            let refused = journal
                .undo_placement("example", placement, &roots)
                .unwrap_err();
            assert_eq!(refused.code, "restore_record_unreadable", "{at} {value}");
            assert_eq!(fs::read(roots.data.join("store")).unwrap(), b"restored");
            assert_eq!(fs::read(roots.undo.join("store")).unwrap(), b"old");
            assert!(root.join("x").exists(), "{at} {value}");
        }
    }

    #[test]
    fn restore_a_second_writer_cannot_take_the_run_record() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let first = Journal::open(&root, RUN).unwrap();
        assert_eq!(
            Journal::open(&root, RUN).err().unwrap().code,
            "restore_running"
        );
        drop(first);
        Journal::open(&root, RUN).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn restore_retries_a_rename_while_windows_holds_the_file() {
        use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let roots = roots(&root);
        folder_with(&roots.data, "keep these bytes");
        fs::create_dir(&roots.undo).unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(roots.data.join("store"))
            .unwrap();
        let dropper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        let mut journal = Journal::open(&root, RUN).unwrap();
        let placement = journal.placement("example").unwrap();
        let movement = Move::new(
            Place::new(Root::Data, "store"),
            Place::new(Root::Undo, "store"),
        );
        journal.rename(placement, &roots, &movement).unwrap();
        dropper.join().unwrap();
        assert_eq!(
            fs::read(roots.undo.join("store")).unwrap(),
            b"keep these bytes"
        );
    }
}
