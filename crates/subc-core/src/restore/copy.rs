//! `ck`'s own way of putting a module's data into place.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use cortexkit_restore::{
    folder::{self, Destination, Handoff},
    manifest::Replaces,
    plan::{Plan, PlanModule},
};

use super::{
    journal::{fresh, Journal, Move, MoveSet, Place, Root, Roots},
    Refusal,
};

#[cfg(test)]
mod tests;

/// What a module writes beside its data to answer a restore. The files belong to
/// one attempt: the next one must never read the last one's answer.
pub(super) const ANSWERS: [&str; 4] = [
    folder::RESTORED_NAME,
    folder::REFUSED_NAME,
    folder::PROGRESS_NAME,
    folder::UNDONE_NAME,
];

#[derive(Clone, Copy)]
enum Shape {
    File,
    Folder,
}

struct CopyEntry {
    source: PathBuf,
    target: String,
    shape: Shape,
    digest: String,
}

pub(super) struct Checked {
    handoff: Handoff,
    entries: Vec<CopyEntry>,
    aside: Vec<String>,
    replaces: Replaces,
}

/// Open a prepared folder and check that it's exactly what the service
/// authorized. Every file is compared with its digest, whoever takes it over.
pub(super) fn handoff(
    folder: &Path,
    undo: &Path,
    run: &str,
    row: &PlanModule,
    digest: &str,
) -> Result<Handoff, Refusal> {
    let bad = || refusal(&row.module, "folder_unreadable");
    subc_os::open_directory_nofollow_all(folder).map_err(|_| bad())?;
    let handoff = Handoff::open(folder, &row.module).map_err(|_| bad())?;
    let expected: BTreeSet<_> = row.entries.iter().collect();
    let actual: BTreeSet<_> = handoff.entries.iter().map(|entry| &entry.id).collect();
    if handoff.restore_run.as_deref() != Some(run)
        || handoff.undo.as_deref().map(Path::new) != Some(undo)
        || handoff.document_sha256().map_err(|_| bad())? != digest
        || expected != actual
        || handoff.entries.iter().any(|entry| entry.digest.is_none())
    {
        return Err(bad());
    }
    handoff.verify().map_err(|_| bad())?;
    Ok(handoff)
}

pub(super) fn check_source(handoff: &Handoff, plan: &Plan) -> Result<(), Refusal> {
    let computer = handoff
        .computer
        .as_ref()
        .and_then(|computer| computer.machine_id.as_deref());
    let expected = plan.lost.as_ref().map(|lost| lost.machine_id.as_str());
    if handoff.this_computer == plan.this_computer && (plan.this_computer || computer == expected) {
        Ok(())
    } else {
        Err(refusal(&handoff.module, "folder_unreadable"))
    }
}

pub(super) fn check(
    handoff: Handoff,
    row: &PlanModule,
    formats: &BTreeMap<String, u64>,
) -> Result<Checked, Refusal> {
    let bad = || refusal(&row.module, "folder_unreadable");
    let mut entries = Vec::new();
    for entry in &handoff.entries {
        let newer = |(name, number): (&String, &u64)| {
            formats.get(name).is_none_or(|installed| number > installed)
        };
        if entry.formats.iter().any(newer) {
            return Err(refusal(&row.module, "update_required"));
        }
        let source = handoff.entry(&entry.id).map_err(|_| bad())?;
        let (source, target, shape) = match entry.destination().ok_or_else(bad)? {
            Destination::File(path) => (one_file(&source).map_err(|_| bad())?, path, Shape::File),
            Destination::Folder(path) => (source, path, Shape::Folder),
            _ => return Err(bad()),
        };
        entries.push(CopyEntry {
            source,
            target: relative(target)?,
            shape,
            digest: entry.digest.clone().ok_or_else(bad)?,
        });
    }
    let aside: Vec<String> = match row.extra.get("aside") {
        Some(paths) => serde_json::from_value(paths.clone()).map_err(|_| bad())?,
        None => Vec::new(),
    };
    for path in &aside {
        relative(path)?;
    }
    let all: Vec<_> = entries
        .iter()
        .map(|entry| &entry.target)
        .chain(&aside)
        .collect();
    let overlap = |(index, path): (usize, &&String)| {
        all[index + 1..].iter().any(|other| overlaps(path, other))
    };
    if all.iter().enumerate().any(overlap)
        || (row.replaces == Replaces::Folder && !aside.is_empty())
    {
        return Err(bad());
    }
    Ok(Checked {
        handoff,
        entries,
        aside,
        replaces: row.replaces,
    })
}

/// Where the old data lies in the undo folder. It has a folder of its own there, so
/// that none of its names can meet `taken-back`, which an undo makes beside it.
pub(super) const UNDO_WHOLE: &str = "whole";
pub(super) const UNDO_ENTRIES: &str = "entries";

impl Checked {
    pub fn place(
        &self,
        journal: &mut Journal,
        run: &str,
        data: &Path,
        undo: &Path,
    ) -> Result<(), Refusal> {
        let module = &self.handoff.module;
        let bad = || refusal(module, "folder_unreadable");
        let parent = data.parent().ok_or_else(bad)?;
        if super::host::volume_id(parent).map_err(|_| bad())?
            != super::host::volume_id(undo).map_err(|_| bad())?
        {
            return Err(Refusal::new(
                "data_on_other_disk",
                "This part uses another disk. Its data stays as it is.",
            )
            .in_module(module));
        }
        let old_present = present(data).map_err(|_| bad())?;
        if old_present && !plain_metadata(data).map_err(|_| bad())?.is_dir() {
            return Err(bad());
        }
        let whole = self.replaces == Replaces::Folder;
        let companions = self.companions();
        // What has to leave the data folder, if it's there.
        let id = journal.placement(module)?;
        let roots = roots(data, undo, run, id)?;
        if fs::symlink_metadata(&roots.stage).is_ok() {
            return Err(bad());
        }
        let new = roots.stage.join("new");
        journal.stage_directory(id, &roots, &new)?;
        let leaving = self.leaving(&roots.stage, &companions).map_err(|_| bad())?;
        let leaving = if whole {
            check_parents(data, "")?;
            super::host::old_bytes(data).map_err(|_| bad())?;
            Vec::new()
        } else {
            for (path, _) in &leaving {
                check_parents(data, path)?;
                super::host::old_bytes(&data.join(path)).map_err(|_| bad())?;
            }
            leaving
        };
        for entry in &self.entries {
            let destination = new.join(&entry.target);
            journal.stage_directory(id, &roots, destination.parent().ok_or_else(bad)?)?;
            let old = data.join(&entry.target);
            copy_data(&entry.source, &destination, &old, entry.shape).map_err(|_| bad())?;
        }
        for entry in &self.entries {
            if staged_digest(entry, &new.join(&entry.target)).map_err(|_| bad())? != entry.digest {
                return Err(bad());
            }
        }
        let mut set_aside = whole && old_present;
        for (path, _) in &leaving {
            set_aside |= present(&data.join(path)).map_err(|_| bad())?;
        }
        let kept = if whole { UNDO_WHOLE } else { UNDO_ENTRIES };
        let before = if set_aside {
            undo.join(kept)
        } else {
            // The empty folder that the service made.
            undo.to_path_buf()
        };
        let restored_at_ms = write_marker(&self.handoff, &new, &before).map_err(|_| bad())?;
        let mut moves = MoveSet::default();
        let mut absent = Vec::new();
        if whole {
            copy_mode(data, &new, true).map_err(|_| bad())?;
            if old_present {
                let old = Move::new(
                    Place::new(Root::Data, ""),
                    Place::new(Root::Undo, UNDO_WHOLE),
                );
                moves.forward(&roots, old)?;
            }
            let all = Move::new(fresh(""), Place::new(Root::Data, ""));
            moves.forward(&roots, all)?;
        } else {
            // Undo goes the other way round: the new companions leave before the
            // old database comes back, even when both sets had some.
            for (path, keep_if_created) in leaving {
                let from = Place::new(Root::Data, path.clone());
                if present(&data.join(&path)).map_err(|_| bad())? {
                    let path = format!("{UNDO_ENTRIES}/{path}");
                    let to = Place::new(Root::Undo, path);
                    moves.forward(&roots, Move::new(from, to))?;
                } else if keep_if_created {
                    absent.push(from);
                }
            }
            let targets = self.entries.iter().map(|entry| entry.target.as_str());
            for path in targets.chain([folder::RESTORED_NAME]) {
                let movement = Move {
                    from: fresh(path),
                    to: Place::new(Root::Data, path),
                    consumed_on_start: true,
                };
                moves.forward(&roots, movement)?;
            }
            journal.mkdir(id, &roots, "")?;
            for entry in &self.entries {
                if let Some((folder, _)) = entry.target.rsplit_once('/') {
                    journal.mkdir(id, &roots, folder)?;
                }
            }
        }
        moves.run(journal, id, &roots)?;
        journal.event(
            "absent",
            serde_json::json!({"placement":id,"places":absent,"restored_at_ms":restored_at_ms}),
        )?;
        journal.clean_stage(id, &roots)
    }

    /// The files that a database keeps beside itself, unless they come from the
    /// backup themselves.
    fn companions(&self) -> Vec<String> {
        let files = self
            .entries
            .iter()
            .filter(|entry| matches!(entry.shape, Shape::File));
        let companions: BTreeSet<_> = files
            .flat_map(|entry| {
                ["-wal", "-shm", "-journal"].map(|suffix| format!("{}{suffix}", entry.target))
            })
            .filter(|path| {
                let targets = self.entries.iter().map(|entry| &entry.target);
                !targets.into_iter().any(|other| overlaps(path, other))
            })
            .collect();
        companions.into_iter().collect()
    }

    /// Ask this volume about the actual names rather than guessing how it folds
    /// case or normalizes Unicode. Two distinct payloads cannot share one name.
    /// An aside and a companion can: there is only one old file to set aside.
    fn leaving(&self, stage: &Path, companions: &[String]) -> io::Result<Vec<(String, bool)>> {
        let mut probe = NameProbe::new(&stage.join("names"))?;
        let entries = self
            .entries
            .iter()
            .map(|entry| (entry.target.as_str(), true, false));
        let asides = self.aside.iter().map(|path| (path.as_str(), false, false));
        let companions = companions.iter().map(|path| (path.as_str(), false, true));
        let answers = ANSWERS
            .into_iter()
            .map(|path| (path, true, path != folder::RESTORED_NAME));
        for (path, exclusive, keep) in entries.chain(asides).chain(companions).chain(answers) {
            probe.add(path, exclusive, keep)?;
        }
        Ok(probe
            .names
            .iter()
            .map(|(name, _, _, keep)| (name.clone(), *keep))
            .collect())
    }
}

struct NameProbe {
    root: PathBuf,
    folders: Vec<PathBuf>,
    names: Vec<(String, subc_os::RetainedFileIdentity, bool, bool)>,
}

impl NameProbe {
    fn new(root: &Path) -> io::Result<Self> {
        subc_os::create_private_directory_exclusive(root)?;
        Ok(Self {
            root: root.into(),
            folders: vec![root.into()],
            names: Vec::new(),
        })
    }

    fn add(&mut self, name: &str, exclusive: bool, keep: bool) -> io::Result<()> {
        let mut path = self.root.clone();
        let mut parts = name.split('/').peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            if parts.peek().is_none() {
                break;
            }
            match subc_os::create_private_directory_exclusive(&path) {
                Ok(()) => self.folders.push(path.clone()),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => (),
                Err(error) => return Err(error),
            }
        }
        match create_file(&path) {
            Ok(file) => {
                let id = subc_os::retained_file_identity(&file)?;
                self.names.push((name.into(), id, exclusive, keep));
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let id = file_id(&path)?;
                if let Some((_, _, false, keep_existing)) =
                    self.names.iter_mut().find(|(_, known, _, _)| *known == id)
                {
                    if !exclusive {
                        *keep_existing |= keep;
                        return Ok(());
                    }
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }
}

impl Drop for NameProbe {
    fn drop(&mut self) {
        for (name, _, _, _) in &self.names {
            let _ = fs::remove_file(self.root.join(name));
        }
        for folder in self.folders.iter().rev() {
            let _ = fs::remove_dir(folder);
        }
    }
}

fn staged_digest(entry: &CopyEntry, staged: &Path) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    let bad_name = || io::Error::other("not a plain prepared file name");
    let mut files = BTreeMap::new();
    match entry.shape {
        Shape::File => {
            let name = entry
                .source
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(bad_name)?;
            files.insert(
                name.to_owned(),
                crate::setup::upgrade_assets::sha256_file(staged).map_err(io::Error::other)?,
            );
        }
        Shape::Folder => staged_files(staged, "", &mut files)?,
    }
    let mut digest = Sha256::new();
    for (name, hash) in files {
        digest.update(format!("{hash}  {name}\n"));
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn staged_files(at: &Path, prefix: &str, files: &mut BTreeMap<String, String>) -> io::Result<()> {
    for child in fs::read_dir(at)? {
        let child = child?;
        let name = child
            .file_name()
            .into_string()
            .map_err(|_| io::Error::other("not a UTF-8 prepared file name"))?;
        if name.contains(['\n', '\r']) {
            return Err(io::Error::other("not a plain prepared file name"));
        }
        let name = format!("{prefix}{name}");
        let at = child.path();
        if plain_metadata(&at)?.is_dir() {
            staged_files(&at, &format!("{name}/"), files)?;
        } else {
            files.insert(
                name,
                crate::setup::upgrade_assets::sha256_file(&at).map_err(io::Error::other)?,
            );
        }
    }
    Ok(())
}

fn file_id(path: &Path) -> io::Result<subc_os::RetainedFileIdentity> {
    let file = if plain_metadata(path)?.is_dir() {
        subc_os::open_directory_nofollow_all(path)
    } else {
        subc_os::open_regular_nofollow_all(path)
    };
    subc_os::retained_file_identity(&file.map_err(io::Error::other)?)
}

/// Where the files of one placement are. The new ones wait beside the data
/// folder, so that they only need a rename.
pub(super) fn roots(data: &Path, undo: &Path, run: &str, placement: u64) -> Result<Roots, Refusal> {
    let parent = data
        .parent()
        .ok_or_else(|| refusal("ck", "folder_unreadable"))?;
    Ok(Roots {
        data: data.into(),
        undo: undo.into(),
        stage: parent.join(format!(".ck-restore-{run}-{placement}")),
    })
}

/// Whether the module took the restored data over, so that it may have done work on
/// it. It deletes the document when it has.
pub(super) fn was_taken_over(data: &Path) -> io::Result<bool> {
    Ok(present(data)? && !present(&data.join(folder::RESTORED_NAME))?)
}

/// Tell the module at its next start that its old data came back. Data that wasn't
/// there before the restore has nothing that could be due.
pub(super) fn leave_undone(data: &Path, run: &str, restored_at_ms: u64) -> io::Result<()> {
    if !present(data)? {
        return Ok(());
    }
    let now = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default();
    folder::Undone::write(data, run, restored_at_ms, now).map_err(io::Error::other)?;
    sync_directory(data)
}

/// After a module's own program took its data back: what the module answered to
/// this attempt goes with it.
pub(super) fn put_answers_aside(data: &Path, undo: &Path) -> io::Result<()> {
    for name in ANSWERS {
        if !present(&data.join(name))? {
            continue;
        }
        let aside = undo.join("taken-back");
        undo_subdirectories(undo, &aside)?;
        super::journal::rename_filesystem(&data.join(name), &aside.join(name))?;
    }
    Ok(())
}

fn undo_subdirectories(undo: &Path, destination: &Path) -> io::Result<()> {
    let relative = destination.strip_prefix(undo).map_err(io::Error::other)?;
    subc_os::open_directory_nofollow_all(undo).map_err(io::Error::other)?;
    let mut at = undo.to_path_buf();
    for component in relative.components() {
        at.push(component);
        match subc_os::create_private_directory_exclusive(&at) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                subc_os::open_directory_nofollow_all(&at).map_err(io::Error::other)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn present(path: &Path) -> io::Result<bool> {
    match plain_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn check_parents(root: &Path, target: &str) -> Result<(), Refusal> {
    let mut at = root.to_path_buf();
    let folders = target.rsplit_once('/').map(|(folders, _)| folders);
    for part in folders.into_iter().flat_map(|folders| folders.split('/')) {
        at.push(part);
        match plain_metadata(&at) {
            Ok(metadata) if metadata.is_dir() => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            _ => {
                return Err(Refusal::new(
                    "folder_unreadable",
                    "The destination is not a plain data folder. Nothing outside it was moved.",
                ))
            }
        }
    }
    Ok(())
}

fn create_file(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(windows)]
    subc_os::windows_acl::create_private_file(path)
}

fn copy_data(source: &Path, destination: &Path, old: &Path, shape: Shape) -> io::Result<()> {
    let metadata = plain_metadata(source)?;
    match shape {
        Shape::File if metadata.is_file() => {
            let mut reader =
                subc_os::open_regular_nofollow_all(source).map_err(io::Error::other)?;
            let mut writer = create_file(destination)?;
            io::copy(&mut reader, &mut writer)?;
            copy_mode(old, destination, false)?;
            writer.sync_all()
        }
        Shape::Folder if metadata.is_dir() => {
            subc_os::open_directory_nofollow_all(source).map_err(io::Error::other)?;
            crate::setup::file_modes::create_private_directory(destination)
                .map_err(io::Error::other)?;
            for child in fs::read_dir(source)? {
                let child = child?;
                let kind = if plain_metadata(&child.path())?.is_dir() {
                    Shape::Folder
                } else {
                    Shape::File
                };
                copy_data(
                    &child.path(),
                    &destination.join(child.file_name()),
                    &old.join(child.file_name()),
                    kind,
                )?;
            }
            copy_mode(old, destination, true)?;
            sync_directory(destination)
        }
        _ => Err(io::Error::other(
            "entry does not match the confirmed destination type",
        )),
    }
}

fn copy_mode(old: &Path, destination: &Path, directory: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let default = if directory { 0o700 } else { 0o600 };
        let mode = plain_metadata(old)
            .ok()
            .filter(|old| old.is_dir() == directory)
            .map_or(default, |old| old.permissions().mode() & 0o700);
        fs::set_permissions(destination, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(windows)]
    let _ = (old, destination, directory);
    Ok(())
}

/// The module's note about the restore. Its `undo` is the folder that has what was
/// here before under the same relative paths, because a module puts the two together
/// at its first start: a chat that read private content here has to go on counting.
fn write_marker(handoff: &Handoff, fresh: &Path, before: &Path) -> io::Result<i64> {
    let restored = chrono::Utc::now().timestamp_millis();
    let mut document = serde_json::to_value(handoff)?;
    document["restored_at_ms"] = restored.into();
    let before = before.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    document["undo"] = before.into();
    let mut file = create_file(&fresh.join(folder::RESTORED_NAME))?;
    serde_json::to_writer(&mut file, &document)?;
    file.sync_all()?;
    sync_directory(fresh)?;
    Ok(restored)
}

fn sync_directory(path: &Path) -> io::Result<()> {
    subc_os::sync_directory(path)
}

fn one_file(directory: &Path) -> io::Result<PathBuf> {
    let mut children = fs::read_dir(directory)?;
    let only = children
        .next()
        .transpose()?
        .ok_or_else(|| io::Error::other("empty entry"))?;
    if children.next().is_some() || !plain_metadata(&only.path())?.is_file() {
        return Err(io::Error::other(
            "file entry does not contain exactly one plain file",
        ));
    }
    Ok(only.path())
}

fn overlaps(a: &str, b: &str) -> bool {
    let inside = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    inside(a, b) || inside(b, a)
}

/// Store destinations must not be interpreted by the host as drive names,
/// alternate streams, parent components, or restore acknowledgement files.
fn relative(path: &str) -> Result<String, Refusal> {
    let first = path.split('/').next().unwrap_or_default();
    let reserved = ANSWERS
        .iter()
        .chain(&[folder::DOCUMENT_NAME, "taken-back"])
        .any(|name| first.eq_ignore_ascii_case(name));
    if reserved || !super::journal::plain(path) {
        return Err(Refusal::new(
            "folder_unreadable",
            "The backup contains a place CortexKit can't use. Nothing was moved.",
        ));
    }
    Ok(path.into())
}

pub(super) fn windows_device(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn plain_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if crate::setup::install_journal::is_reparse_point(&metadata)
        || !(metadata.is_file() || metadata.is_dir())
    {
        return Err(io::Error::other("not a plain file or directory"));
    }
    Ok(metadata)
}

fn refusal(module: &str, code: &str) -> Refusal {
    Refusal::new(
        code,
        match code {
            "update_required" => "This backup needs a newer version. Update CortexKit first.",
            _ => "CortexKit could not check the prepared backup files. Nothing was moved.",
        },
    )
    .in_module(module)
}
