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
    /// Held as long as this writer works. It's a file of its own because Windows
    /// lets nobody read a locked file, and `ck restore` reads the journal while
    /// another process writes it.
    lock: File,
    rows: Vec<Value>,
    seq: u64,
    incomplete_at: Option<u64>,
}

impl Drop for Journal {
    fn drop(&mut self) {
        // A module spawned on another thread can briefly inherit the file
        // descriptor until exec. Release this writer's lock here regardless.
        let _ = self.lock.unlock();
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

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DataBinding {
    path: PathBuf,
    parent: String,
}

impl DataBinding {
    pub fn read(path: &Path) -> io::Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("no data parent"))?;
        let parent = subc_os::open_directory_nofollow_all(parent).map_err(io::Error::other)?;
        let id = subc_os::retained_file_identity(&parent)?;
        #[cfg(unix)]
        let parent = format!("{:x}:{:x}", id.device, id.inode);
        #[cfg(windows)]
        let parent = format!(
            "{:x}:{:x}",
            id.volume_serial_number,
            u128::from_le_bytes(id.file_id)
        );
        Ok(Self {
            path: path.into(),
            parent,
        })
    }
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
            (Root::Data, Root::Undo) if self.from.path.is_empty() => self.to.path == "whole",
            (Root::Data, Root::Undo) => {
                self.to.path.strip_prefix("entries/") == Some(&self.from.path)
            }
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

enum Change {
    Forward(Move),
    Reverse {
        id: u64,
        paths: Option<Paths>,
        begun: bool,
    },
    Retain {
        movement: Move,
        paths: Option<Paths>,
        begun: bool,
    },
    SyncParents(Paths),
    Unlink(Paths),
}

/// Plan against the state left by earlier moves in this same set. A name can
/// be occupied now yet vacant when a later move reaches it.
#[derive(Default)]
pub(super) struct MoveSet {
    names: BTreeMap<PathBuf, bool>,
    changes: Vec<Change>,
}

impl MoveSet {
    fn contains(&mut self, path: &Path) -> Result<bool, Refusal> {
        if let Some(present) = self.names.get(path) {
            return Ok(*present);
        }
        exists_below(path)
    }

    fn transfer(&mut self, paths: &Paths) -> Result<(), Refusal> {
        if !self.contains(&paths.from)? {
            return Err(journal_failed());
        }
        if self.contains(&paths.to)? {
            return Err(occupied(&paths.to));
        }
        if parent_volume(&paths.from)? != parent_volume(&paths.to)? {
            return Err(journal_failed());
        }
        self.names.insert(paths.from.clone(), false);
        self.names.insert(paths.to.clone(), true);
        Ok(())
    }

    pub fn forward(&mut self, roots: &Roots, movement: Move) -> Result<(), Refusal> {
        if !movement.places() {
            return Err(journal_failed());
        }
        self.transfer(&Paths::of(&movement, roots))?;
        self.changes.push(Change::Forward(movement));
        Ok(())
    }

    fn keep(&mut self, movement: Move, paths: Paths, begun: bool) -> Result<(), Refusal> {
        let paths = if begun && self.contains(&paths.to)? && !self.contains(&paths.from)? {
            self.changes.push(Change::SyncParents(paths));
            None
        } else if begun
            && self.contains(&paths.from)?
            && self.contains(&paths.to)?
            && same_link(&paths)?
        {
            self.unlink_source(paths);
            None
        } else {
            self.transfer(&paths)?;
            Some(paths)
        };
        self.changes.push(Change::Retain {
            movement,
            paths,
            begun,
        });
        Ok(())
    }

    fn unlink_source(&mut self, paths: Paths) {
        self.names.insert(paths.from.clone(), false);
        self.changes.push(Change::Unlink(paths));
    }

    fn reverse(&mut self, id: u64, paths: Option<Paths>, begun: bool) -> Result<(), Refusal> {
        if let Some(paths) = paths.as_ref() {
            self.transfer(paths)?;
        }
        self.changes.push(Change::Reverse { id, paths, begun });
        Ok(())
    }

    pub fn run(self, journal: &mut Journal, placement: u64, roots: &Roots) -> Result<(), Refusal> {
        for change in self.changes {
            match change {
                Change::Forward(movement) => {
                    let paths = Paths::of(&movement, roots);
                    if movement.to.root == Root::Undo {
                        private_parent(&paths.to)?;
                    }
                    journal.rename(placement, roots, &movement)?;
                }
                Change::Reverse { id, paths, begun } => {
                    if let Some(paths) = paths {
                        journal.move_parent(placement, roots, &paths.to)?;
                        if !begun {
                            journal.event("reverse_rename", json!({"rename":id}))?;
                        }
                        perform(&paths)?;
                    }
                    journal.event("reverse_renamed", json!({"rename":id}))?;
                }
                Change::Retain {
                    movement,
                    paths,
                    begun,
                } => {
                    let fields = json!({"placement":placement,"move":movement});
                    if let Some(paths) = paths {
                        journal.move_parent(placement, roots, &paths.to)?;
                        if !begun {
                            journal.event("retaining", fields.clone())?;
                        }
                        perform(&paths)?;
                    }
                    journal.event("retained", fields)?;
                }
                Change::Unlink(paths) => {
                    unlink_duplicate(&paths).map_err(|_| journal_failed())?;
                }
                Change::SyncParents(paths) => {
                    // The last worker may have moved the name but not flushed it.
                    // Flush both sides before we record its receipt.
                    for path in [&paths.from, &paths.to] {
                        let directory = path.parent().ok_or_else(journal_failed)?;
                        subc_os::sync_directory(directory).map_err(|_| journal_failed())?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn parent_volume(path: &Path) -> Result<u64, Refusal> {
    for parent in path.ancestors().skip(1) {
        match parent.symlink_metadata() {
            Ok(_) => return super::host::volume_id(parent).map_err(|_| journal_failed()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(_) => return Err(journal_failed()),
        }
    }
    Err(journal_failed())
}

// Exclusive rename can fall back to link/unlink on Unix. An interruption between them
// leaves two directory entries for the same file, not two versions of it.
fn same_link(paths: &Paths) -> Result<bool, Refusal> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = |path: &Path| fs::symlink_metadata(path).map_err(|_| journal_failed());
        let (from, to) = (meta(&paths.from)?, meta(&paths.to)?);
        Ok(from.is_file() && to.is_file() && from.ino() == to.ino() && from.dev() == to.dev())
    }
    #[cfg(windows)]
    {
        let _ = paths;
        Ok(false)
    }
}

#[cfg(unix)]
fn unlink_duplicate(paths: &Paths) -> io::Result<()> {
    use rustix::fs::{statat, unlinkat, AtFlags, FileType};
    let bad = || io::Error::other("not a plain restore entry");
    let open = |path: &Path| {
        subc_os::open_directory_nofollow_all(path.parent().ok_or_else(bad)?)
            .map_err(io::Error::other)
    };
    let from = open(&paths.from)?;
    let to = open(&paths.to)?;
    let old_name = paths.from.file_name().ok_or_else(bad)?;
    let new_name = paths.to.file_name().ok_or_else(bad)?;
    let old = statat(&from, old_name, AtFlags::SYMLINK_NOFOLLOW)?;
    let new = statat(&to, new_name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(old.st_mode) != FileType::RegularFile
        || FileType::from_raw_mode(new.st_mode) != FileType::RegularFile
        || old.st_ino != new.st_ino
        || old.st_dev != new.st_dev
    {
        return Err(bad());
    }
    to.sync_all()?;
    unlinkat(&from, old_name, AtFlags::empty())?;
    from.sync_all()
}

#[cfg(windows)]
fn unlink_duplicate(_: &Paths) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// A present row with no sentence means the part found nothing to do and left no task.
pub(super) fn place_notes(root: &Path, run: &str) -> BTreeMap<String, Option<String>> {
    let mut notes = BTreeMap::new();
    if !valid_run(run) {
        return notes;
    }
    let path = root.join("restores").join(format!("{run}.jsonl"));
    if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
        return notes;
    }
    let Ok(file) = File::open(path) else {
        return notes;
    };
    // The writer can be appending the last line. An incomplete line doesn't count.
    if read_events(&file, |row| {
        if row["type"] != "place_answer" {
            return;
        }
        if let Some(module) = row["module"].as_str() {
            if row["nothing"] == true {
                notes.insert(
                    module.to_owned(),
                    row["sentence"].as_str().map(super::one_line),
                );
            } else {
                notes.remove(module);
            }
        }
    })
    .is_err()
    {
        notes.clear();
    }
    notes
}

fn read_events(
    file: &File,
    mut keep: impl FnMut(Value),
) -> Result<(u64, u64, Option<u64>), Refusal> {
    let mut seq = 0u64;
    let mut valid = 0u64;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let incomplete_at = loop {
        line.clear();
        let size = reader
            .read_until(b'\n', &mut line)
            .map_err(|_| journal_failed())?;
        if size == 0 || !line.ends_with(b"\n") {
            break (size != 0).then_some(valid);
        }
        let row: Value = serde_json::from_slice(&line).map_err(|_| journal_failed())?;
        if row["schema"] != SCHEMA || row["seq"].as_u64() != seq.checked_add(1) {
            return Err(journal_failed());
        }
        valid += size as u64;
        seq += 1;
        keep(row);
    };
    Ok((seq, valid, incomplete_at))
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
        let open = |path: &Path| {
            crate::setup::install_lock::open_lock_file(path).map_err(|_| journal_failed())
        };
        let lock = open(&directory.join(format!("{run}.lock")))?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(TryLockError::WouldBlock) => {
                return Err(Refusal::new(
                    "restore_running",
                    "This restore is already running.",
                ))
            }
            Err(TryLockError::Error(_)) => return Err(journal_failed()),
        }
        let mut file = open(&file_path)?;
        // A synced intent is only useful after a power cut if the name of the
        // record, and the directory that holds it, are durable too.
        for parent in [&directory, root] {
            subc_os::sync_directory(parent).map_err(|_| journal_failed())?;
        }
        let mut rows = Vec::new();
        let (seq, valid, incomplete_at) = read_events(&file, |row| rows.push(row))?;
        file.seek(SeekFrom::Start(valid))
            .map_err(|_| journal_failed())?;
        Ok(Self {
            file,
            lock,
            rows,
            seq,
            incomplete_at,
        })
    }

    pub fn event(&mut self, kind: &str, fields: Value) -> Result<u64, Refusal> {
        cut();
        // A crash can split a journal append. No rename followed an incomplete entry.
        // Leave the journal untouched until the service has accepted its length.
        if let Some(valid) = self.incomplete_at {
            self.file.set_len(valid).map_err(|_| journal_failed())?;
            self.incomplete_at = None;
        }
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

    pub fn rows(&self) -> u64 {
        self.seq
    }

    pub fn bind_data(
        &mut self,
        run: &str,
        plan_digest: &str,
        bindings: &BTreeMap<&str, Option<DataBinding>>,
    ) -> Result<(), Refusal> {
        if self.rows.is_empty() {
            self.event(
                "start",
                json!({"run":run,"plan_sha256":plan_digest,"data":bindings}),
            )?;
        }
        Ok(())
    }

    pub fn check_data(&self, module: &str, path: Option<&Path>) -> Result<(), Refusal> {
        let current = path.map(DataBinding::read).transpose();
        let recorded = self
            .rows
            .first()
            .and_then(|row| row["data"].get(module).cloned())
            .and_then(|value| serde_json::from_value::<Option<DataBinding>>(value).ok());
        if let (Ok(current), Some(recorded)) = (current, recorded) {
            if recorded == current {
                match path.map(subc_os::open_directory_nofollow_all).transpose() {
                    Ok(_) => return Ok(()),
                    Err(subc_os::OpenRegularError::Io(error))
                        if error.kind() == io::ErrorKind::NotFound =>
                    {
                        return Ok(())
                    }
                    Err(_) => (),
                }
            }
        }
        Err(data_moved(module))
    }

    pub fn command_undone(&self, placement: u64) -> bool {
        self.rows
            .iter()
            .any(|row| row["type"] == "command_undone" && row["placement"] == placement)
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

    /// When the data of a finished placement was put in place.
    pub fn restored_at(&self, placement: u64) -> Option<u64> {
        self.rows
            .iter()
            .find(|row| row["type"] == "absent" && row["placement"] == placement)
            .and_then(|row| row["restored_at_ms"].as_u64())
    }

    /// The time of the restore that this module still has to be told is undone.
    pub fn untold_undo(&self, module: &str) -> Option<u64> {
        self.rows
            .iter()
            .rev()
            .filter(|row| row["module"] == module)
            .find_map(|row| match row["type"].as_str() {
                Some("undo_to_tell") => Some(row["restored_at_ms"].as_u64()),
                Some("undo_told") => Some(None),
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
        if !movement.places() || !exists(&paths.from)? {
            return Err(journal_failed());
        }
        if exists(&paths.to)? {
            return Err(occupied(&paths.to));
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
            private_folder(&at)?;
            self.event("mkdir", json!({"placement":placement, "folder":folder}))?;
        }
        Ok(())
    }

    pub fn stage_directory(
        &mut self,
        placement: u64,
        roots: &Roots,
        path: &Path,
    ) -> Result<(), Refusal> {
        let relative = path
            .strip_prefix(&roots.stage)
            .map_err(|_| journal_failed())?;
        let mut at = roots.stage.clone();
        let mut name = String::new();
        for component in std::iter::once(None).chain(relative.iter().map(Some)) {
            if let Some(component) = component {
                if !name.is_empty() {
                    name.push('/');
                }
                name.push_str(component.to_str().ok_or_else(journal_failed)?);
                at.push(component);
            }
            if !exists(&at)? {
                let folder = Place::new(Root::Stage, &name);
                self.event(
                    "stage_directory",
                    json!({"placement":placement, "folder":folder}),
                )?;
                private_folder(&at)?;
            } else {
                subc_os::open_directory_nofollow_all(&at).map_err(|_| journal_failed())?;
            }
        }
        Ok(())
    }

    fn move_parent(&mut self, placement: u64, roots: &Roots, path: &Path) -> Result<(), Refusal> {
        let parent = path.parent().ok_or_else(journal_failed)?;
        if parent.starts_with(&roots.stage) {
            self.stage_directory(placement, roots, parent)
        } else {
            private_parent(path)
        }
    }

    pub fn clean_stage(&self, placement: u64, roots: &Roots) -> Result<(), Refusal> {
        for row in self
            .rows
            .iter()
            .rev()
            .filter(|row| row["placement"] == placement && row["type"] == "stage_directory")
        {
            let folder: Place =
                serde_json::from_value(row["folder"].clone()).map_err(|_| journal_failed())?;
            if folder.root != Root::Stage {
                return Err(journal_failed());
            }
            remove_empty(&folder.inside(roots)).map_err(|_| journal_failed())?;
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
        let mut moving = false;
        self.take_back(module, placement, roots, &mut moving)
            .map_err(|error| {
                if error.code == "restore_record_unreadable" || error.code == "restore_name_taken" {
                    undo_failed(error, module, roots, moving)
                } else {
                    error
                }
            })
    }

    fn take_back(
        &mut self,
        module: &str,
        placement: u64,
        roots: &Roots,
        moving: &mut bool,
    ) -> Result<(), Refusal> {
        let parent = roots.data.parent().ok_or_else(journal_failed)?;
        let volume = |path: &Path| super::host::volume_id(path).map_err(|_| journal_failed());
        if volume(&roots.undo)? != volume(parent)? {
            return Err(journal_failed());
        }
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
        let mut retaining = Vec::new();
        let mut retained = Vec::new();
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
                Some("retaining") if own => retaining.push(read(row)?),
                Some("retained") if own => retained.push(read(row)?),
                Some("renamed") => drop(placed.insert(id(&row["rename"])?)),
                Some("reverse_rename") => drop(reversing.insert(id(&row["rename"])?)),
                Some("reverse_renamed") => drop(reversed.insert(id(&row["rename"])?)),
                _ => (),
            }
        }
        let mut set = MoveSet::default();
        // What wasn't there before the placement, such as a database's side file
        // or the module's answer to this restore, leaves with the new data.
        for place in absent {
            let to = fresh(&place.path);
            let movement = Move::new(place, to);
            if retained.contains(&movement) {
                continue;
            }
            let paths = Paths::of(&movement, roots);
            let begun = retaining.contains(&movement);
            if set.contains(&paths.from)? || begun {
                set.keep(movement, paths, begun)?;
            } else {
                set.changes.push(Change::Retain {
                    movement,
                    paths: None,
                    begun: false,
                });
            }
        }
        for (id, movement) in moves.into_iter().rev() {
            if reversed.contains(&id) {
                continue;
            }
            let paths = Paths::of(&movement, roots);
            let begun = reversing.contains(&id);
            match (set.contains(&paths.from)?, set.contains(&paths.to)?) {
                (true, true) if (begun || !placed.contains(&id)) && same_link(&paths)? => {
                    // Finish an interrupted reversal, or remove the extra link
                    // from a forward move that never got as far as unlinking.
                    set.unlink_source(paths.back());
                    set.reverse(id, None, begun)?;
                }
                // The worker didn't finish moving this file, or the reverse
                // move finished before the worker could acknowledge it.
                (true, false) if begun => {
                    set.changes.push(Change::SyncParents(paths));
                    set.reverse(id, None, begun)?;
                }
                (true, false) if !placed.contains(&id) => set.reverse(id, None, begun)?,
                (false, false) if movement.consumed_on_start && placed.contains(&id) => {
                    set.reverse(id, None, begun)?
                }
                (from, true) if !from || placed.contains(&id) => {
                    if from {
                        // The module made a file of this name again after it
                        // started. Keep that before the old one comes back.
                        if movement.from.root != Root::Data {
                            return Err(journal_failed());
                        }
                        let aside = fresh(&movement.from.path);
                        let keep = Move::new(movement.from, aside);
                        if retained.contains(&keep) {
                            return Err(occupied(&paths.from));
                        }
                        let keep_paths = Paths::of(&keep, roots);
                        let begun = retaining.contains(&keep);
                        set.keep(keep, keep_paths, begun)?;
                    } else if movement.from.root == Root::Data {
                        let keep = Move::new(
                            movement.from,
                            fresh(movement.to.path.strip_prefix("entries/").unwrap_or("")),
                        );
                        if retaining.contains(&keep) && !retained.contains(&keep) {
                            let keep_paths = Paths::of(&keep, roots);
                            set.keep(keep, keep_paths, true)?;
                        }
                    }
                    set.reverse(id, Some(paths.back()), begun)?;
                }
                // Never guess which of two files is authoritative.
                _ => return Err(journal_failed()),
            }
        }
        let movement = Move::new(fresh(""), Place::new(Root::Undo, "taken-back"));
        let paths = Paths::of(&movement, roots);
        // Moving an entry back into the stage creates its parent directory.
        if set
            .names
            .iter()
            .any(|(path, present)| *present && path.starts_with(&paths.from))
        {
            set.names.insert(paths.from.clone(), true);
        }
        if !retained.contains(&movement)
            && (set.contains(&paths.from)? || retaining.contains(&movement))
        {
            let begun = retaining.contains(&movement);
            set.keep(movement, paths, begun)?;
        }
        *moving = true;
        set.run(self, placement, roots)?;
        for folder in folders.into_iter().rev() {
            // A module may have written something new after it was started.
            // Only empty directories made during placement can be removed.
            remove_empty(&folder).map_err(|_| journal_failed())?;
        }
        self.clean_stage(placement, roots)?;
        remove_empty(&roots.stage).map_err(|_| journal_failed())?;
        self.event(
            "placement_undone",
            json!({"module":module, "placement":placement}),
        )?;
        Ok(())
    }
}

fn private_folder(path: &Path) -> Result<(), Refusal> {
    if exists_below(path)? {
        subc_os::open_directory_nofollow_all(path).map_err(|_| journal_failed())?;
        return Ok(());
    }
    let parent = path.parent().ok_or_else(journal_failed)?;
    if !exists_below(parent)? {
        private_folder(parent)?;
    }
    subc_os::create_private_directory_exclusive(path).map_err(|_| journal_failed())?;
    subc_os::sync_directory(path)
        .and_then(|()| subc_os::sync_directory(parent))
        .map_err(|_| journal_failed())
}

fn private_parent(path: &Path) -> Result<(), Refusal> {
    let parent = path.parent().ok_or_else(journal_failed)?;
    if fs::symlink_metadata(parent).is_ok() {
        return Ok(());
    }
    private_folder(parent)
}

/// Remove a single known directory. An empty child the person created is data
/// too, and is enough to keep its parent in place.
pub(super) fn remove_empty(folder: &Path) -> io::Result<()> {
    let parent = folder
        .parent()
        .ok_or_else(|| io::Error::other("no directory parent"))?;
    let parent = match subc_os::open_directory_nofollow_all(parent) {
        Ok(parent) => parent,
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(())
        }
        Err(error) => return Err(io::Error::other(error)),
    };
    match folder.symlink_metadata() {
        Ok(meta) if meta.is_dir() && !crate::setup::install_journal::is_reparse_point(&meta) => (),
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    #[cfg(unix)]
    let removal = {
        use rustix::fs::{unlinkat, AtFlags};
        let name = folder
            .file_name()
            .ok_or_else(|| io::Error::other("no directory name"))?;
        unlinkat(&parent, name, AtFlags::REMOVEDIR).map_err(io::Error::from)
    };
    #[cfg(windows)]
    let removal = {
        let _pin = parent;
        fs::remove_dir(folder)
    };
    match removal {
        Err(error)
            if !matches!(
                error.kind(),
                io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
            ) =>
        {
            Err(error)
        }
        _ => Ok(()),
    }
}

/// As [`exists`], but the folder above may be gone as well.
fn exists_below(path: &Path) -> Result<bool, Refusal> {
    let parent = path.parent().ok_or_else(journal_failed)?;
    match fs::symlink_metadata(parent) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if exists_below(parent)? {
                return Err(journal_failed());
            }
            Ok(false)
        }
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
        if !exists(&movement.from)? {
            return Err(journal_failed());
        }
        if exists(&movement.to)? {
            return Err(occupied(&movement.to));
        }
        match rename_filesystem(&movement.from, &movement.to) {
            Ok(()) => break,
            Err(error)
                if cfg!(windows)
                    && matches!(error.raw_os_error(), Some(5 | 32 | 33))
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(occupied(&movement.to))
            }
            Err(_) => return Err(journal_failed()),
        }
    }
    Ok(())
}

pub(super) fn rename_filesystem(from: &Path, to: &Path) -> io::Result<()> {
    durable_move(from, to, subc_os::sync_directory, subc_os::rename_noreplace)
}

fn durable_move(
    from: &Path,
    to: &Path,
    mut sync: impl FnMut(&Path) -> io::Result<()>,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = |path: &Path| {
        path.parent()
            .map(Path::to_owned)
            .ok_or_else(|| io::Error::other("no move parent"))
    };
    let source = parent(from)?;
    let target = parent(to)?;
    sync(&target)?;
    sync(&parent(&target)?)?;
    rename(from, to)?;
    sync(&source)?;
    sync(&target)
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

pub(super) fn data_moved(module: &str) -> Refusal {
    let mut refusal = Refusal::new("restore_data_moved", "The data folder has moved since the restore. Nothing was moved. Put the setting back, then try again.");
    refusal.values.insert(
        "module".into(),
        json!(subc_control::restore::CauseValue::thing(module)),
    );
    refusal
}

fn occupied(path: &Path) -> Refusal {
    let mut error = Refusal::new(
        "restore_name_taken",
        "Something else already uses a name the restore needs.",
    );
    error.values.insert("path".into(), shown_path(path));
    error
}

fn shown_path(path: &Path) -> Value {
    let path = crate::terminal_text::one_line(&crate::setup::display_home_path(path));
    let shown = match path.char_indices().nth(399) {
        Some((end, _)) if path[end..].chars().count() > 1 => format!("{}…", &path[..end]),
        _ => path,
    };
    json!(subc_control::restore::CauseValue::name(shown))
}

fn undo_failed(mut error: Refusal, module: &str, roots: &Roots, moving: bool) -> Refusal {
    error.values.insert("undo".into(), shown_path(&roots.undo));
    if moving {
        error
            .values
            .insert("stage".into(), shown_path(&roots.stage));
    }
    error.values.insert(
        "module".into(),
        json!(subc_control::restore::CauseValue::thing(module)),
    );
    error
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
    fn restore_binds_the_original_data_name_and_its_parent_across_workers() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let mut journal = Journal::open(&root, RUN).unwrap();
        let original = first.join("data");
        let other = second.join("data");
        journal
            .bind_data(
                RUN,
                "plan",
                &BTreeMap::from([("example", Some(DataBinding::read(&original).unwrap()))]),
            )
            .unwrap();
        drop(journal);
        let journal = Journal::open(&root, RUN).unwrap();
        journal.check_data("example", Some(&original)).unwrap();
        assert_eq!(
            journal
                .check_data("example", Some(&other))
                .unwrap_err()
                .code,
            "restore_data_moved"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&second, &original).unwrap();
            assert_eq!(
                journal
                    .check_data("example", Some(&original))
                    .unwrap_err()
                    .code,
                "restore_data_moved"
            );
            fs::remove_file(&original).unwrap();
        }
        fs::rename(&first, root.join("removed")).unwrap();
        fs::create_dir(&first).unwrap();
        assert_eq!(
            journal
                .check_data("example", Some(&original))
                .unwrap_err()
                .code,
            "restore_data_moved"
        );
    }

    #[test]
    fn restore_syncs_the_new_parent_before_moving_the_only_copy() {
        let ops = std::cell::RefCell::new(Vec::new());
        durable_move(
            Path::new("/old/parent/source"),
            Path::new("/new/nested/target"),
            |path| {
                ops.borrow_mut().push(path.to_string_lossy().into_owned());
                Ok(())
            },
            |_, _| {
                ops.borrow_mut().push("move".into());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            ops.into_inner(),
            ["/new/nested", "/new", "move", "/old/parent", "/new/nested"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn restore_takes_back_an_interrupted_link_unlink_move() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let roots = roots(&root);
        folder_with(&roots.data, "old");
        fs::create_dir_all(roots.undo.join("entries")).unwrap();
        let mut journal = Journal::open(&root, RUN).unwrap();
        let placement = journal.placement("example").unwrap();
        let movement = Move::new(
            Place::new(Root::Data, "store"),
            Place::new(Root::Undo, "entries/store"),
        );
        journal
            .event("rename", json!({"placement":placement,"move":movement}))
            .unwrap();
        fs::hard_link(roots.data.join("store"), roots.undo.join("entries/store")).unwrap();
        journal
            .undo_placement("example", placement, &roots)
            .unwrap();
        assert_eq!(fs::read(roots.data.join("store")).unwrap(), b"old");
        assert!(!roots.undo.join("entries/store").exists());
    }

    #[test]
    fn restore_a_receipted_absent_entry_is_not_taken_back_again() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let roots = roots(&root);
        fs::create_dir(&roots.undo).unwrap();
        folder_with(&roots.data, "re-created since receipt");
        folder_with(&roots.stage.join("new"), "first file taken back");
        let mut journal = Journal::open(&root, RUN).unwrap();
        let placement = journal.placement("example").unwrap();
        let absent = Place::new(Root::Data, "store");
        journal
            .event("absent", json!({"placement":placement, "places":[absent]}))
            .unwrap();
        let movement = Move::new(absent, fresh("store"));
        let fields = json!({"placement":placement,"move":movement});
        journal.event("retaining", fields.clone()).unwrap();
        journal.event("retained", fields).unwrap();
        journal
            .undo_placement("example", placement, &roots)
            .unwrap();
        assert_eq!(
            fs::read(roots.data.join("store")).unwrap(),
            b"re-created since receipt"
        );
        assert_eq!(
            fs::read(roots.undo.join("taken-back/store")).unwrap(),
            b"first file taken back"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restore_a_relocated_undo_volume_cannot_empty_live_data() {
        let Ok(other_disk) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut roots = roots(&root);
        roots.undo = other_disk.path().canonicalize().unwrap();
        if super::super::host::volume_id(&root).unwrap()
            == super::super::host::volume_id(&roots.undo).unwrap()
        {
            return;
        }
        folder_with(&roots.data, "restored");
        folder_with(&roots.undo.join("whole"), "old");
        let mut journal = Journal::open(&root, RUN).unwrap();
        let placement = journal.placement("example").unwrap();
        for movement in [
            Move::new(Place::new(Root::Data, ""), Place::new(Root::Undo, "whole")),
            Move::new(fresh(""), Place::new(Root::Data, "")),
        ] {
            let id = journal
                .event("rename", json!({"placement":placement,"move":movement}))
                .unwrap();
            journal.event("renamed", json!({"rename":id})).unwrap();
        }
        assert!(journal
            .undo_placement("example", placement, &roots)
            .is_err());
        assert_eq!(fs::read(roots.data.join("store")).unwrap(), b"restored");
        assert_eq!(fs::read(roots.undo.join("whole/store")).unwrap(), b"old");
    }

    #[test]
    fn restore_recovers_before_and_after_each_rename_and_receipt() {
        for boundary in 0..=6 {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let roots = roots(&root);
            folder_with(&roots.data, "what was here");
            folder_with(&roots.stage.join("new"), "what came back");
            fs::create_dir(&roots.undo).unwrap();
            let mut journal = Journal::open(&root, RUN).unwrap();
            let placement = journal.placement("example").unwrap();
            let moves = [
                Move::new(Place::new(Root::Data, ""), Place::new(Root::Undo, "whole")),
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
        let good = json!({"from":{"root":"data","path":"store"}, "to":{"root":"undo","path":"entries/store"}});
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

    #[test]
    fn restore_reads_a_note_while_the_writer_works() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut writer = Journal::open(&root, RUN).unwrap();
        writer
            .event(
                "place_answer",
                json!({"module": "example", "nothing": true, "sentence": "It can't come back."}),
            )
            .unwrap();
        assert_eq!(
            place_notes(&root, RUN),
            BTreeMap::from([("example".into(), Some("It can't come back.".into()))])
        );
    }

    #[cfg(windows)]
    #[test]
    fn restore_retries_a_rename_while_windows_holds_the_file() {
        use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let roots = roots(&root);
        folder_with(&roots.data, "keep these bytes");
        fs::create_dir_all(roots.undo.join("entries")).unwrap();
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
            Place::new(Root::Undo, "entries/store"),
        );
        journal.rename(placement, &roots, &movement).unwrap();
        dropper.join().unwrap();
        assert_eq!(
            fs::read(roots.undo.join("entries/store")).unwrap(),
            b"keep these bytes"
        );
    }
}
