//! `ck`'s own way of putting a module's data into place.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use cortexkit_restore::{
    folder::{self, Destination, Handoff},
    manifest::Replaces,
    plan::PlanModule,
};

use super::{
    journal::{fresh, remove_empty, Journal, Move, Place, Root, Roots},
    Refusal,
};

#[cfg(test)]
mod tests;

/// What a module writes beside its data to answer a restore. The files belong to
/// one attempt: the next one must never read the last one's answer.
pub(super) const ANSWERS: [&str; 3] = [
    folder::RESTORED_NAME,
    folder::REFUSED_NAME,
    folder::PROGRESS_NAME,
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
        let leaving: Vec<_> = if whole {
            vec![String::new()]
        } else {
            let entries = self.entries.iter().map(|entry| entry.target.clone());
            let answers = ANSWERS.map(str::to_owned);
            entries
                .chain(self.aside.clone())
                .chain(companions.clone())
                .chain(answers)
                .collect()
        };
        for path in &leaving {
            check_parents(data, path)?;
            super::host::old_bytes(&data.join(path)).map_err(|_| bad())?;
        }
        let id = journal.placement(module)?;
        let roots = roots(data, undo, run, id)?;
        if fs::symlink_metadata(&roots.stage).is_ok() {
            return Err(bad());
        }
        let new = roots.stage.join("new");
        crate::setup::file_modes::create_private_directory(&new).map_err(|_| bad())?;
        for entry in &self.entries {
            let destination = new.join(&entry.target);
            crate::setup::file_modes::create_private_directory(
                destination.parent().ok_or_else(bad)?,
            )
            .map_err(|_| bad())?;
            let old = data.join(&entry.target);
            copy_data(&entry.source, &destination, &old, entry.shape).map_err(|_| bad())?;
        }
        if self.aliased(&new, &companions).map_err(|_| bad())? {
            return Err(bad());
        }
        write_marker(&self.handoff, &new).map_err(|_| bad())?;
        if whole {
            copy_mode(data, &new, true).map_err(|_| bad())?;
            if old_present {
                // The old folder itself becomes the undo folder, so the module
                // sees its old entries there under the same relative paths.
                fs::remove_dir(undo).map_err(|_| bad())?;
                let old = Move::new(Place::new(Root::Data, ""), Place::new(Root::Undo, ""));
                journal.rename(id, &roots, &old)?;
            }
            let all = Move::new(fresh(""), Place::new(Root::Data, ""));
            journal.rename(id, &roots, &all)?;
        } else {
            journal.mkdir(id, &roots, "")?;
            for entry in &self.entries {
                if let Some((folder, _)) = entry.target.rsplit_once('/') {
                    journal.mkdir(id, &roots, folder)?;
                }
            }
            let mut absent = Vec::new();
            // Undo goes the other way round: the new companions leave before the
            // old database comes back, even when both sets had some.
            for path in leaving {
                let from = Place::new(Root::Data, path.clone());
                if present(&data.join(&path)).map_err(|_| bad())? {
                    let backup = undo.join(&path);
                    crate::setup::file_modes::create_private_directory(
                        backup.parent().ok_or_else(bad)?,
                    )
                    .map_err(|_| bad())?;
                    let to = Place::new(Root::Undo, path);
                    journal.rename(id, &roots, &Move::new(from, to))?;
                } else if companions.contains(&path)
                    || (ANSWERS.contains(&path.as_str()) && path != folder::RESTORED_NAME)
                {
                    absent.push(from);
                }
            }
            journal.event(
                "absent",
                serde_json::json!({"placement":id,"places":absent}),
            )?;
            let targets = self.entries.iter().map(|entry| entry.target.as_str());
            for path in targets.chain([folder::RESTORED_NAME]) {
                let movement = Move {
                    from: fresh(path),
                    to: Place::new(Root::Data, path),
                    consumed_on_start: true,
                };
                journal.rename(id, &roots, &movement)?;
            }
        }
        // Only empty folders are left of it.
        remove_empty(&roots.stage).map_err(|_| bad())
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
                !targets
                    .chain(&self.aside)
                    .any(|other| overlaps(path, other))
            })
            .collect();
        companions.into_iter().collect()
    }

    /// Whether two of the places are one place on this volume, for example names
    /// that differ only in case. The staged files tell: they are on the volume of
    /// the data, so it answers by its own rules.
    fn aliased(&self, new: &Path, companions: &[String]) -> io::Result<bool> {
        let mut targets = Vec::new();
        for entry in &self.entries {
            let mut at = new.to_path_buf();
            let mut ids = Vec::new();
            for part in entry.target.split('/') {
                at.push(part);
                ids.push(file_id(&at)?);
            }
            targets.push(ids);
        }
        for (index, ids) in targets.iter().enumerate() {
            let own = ids.last();
            let mut others = targets.iter().enumerate().filter(|(at, _)| *at != index);
            if others.any(|(_, ids)| ids.iter().any(|id| Some(id) == own)) {
                return Ok(true);
            }
        }
        for path in companions.iter().chain(&self.aside) {
            if present(&new.join(path))? {
                return Ok(true);
            }
        }
        Ok(false)
    }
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

/// After a module's own program took its data back: what the module answered to
/// this attempt goes with it.
pub(super) fn put_answers_aside(data: &Path, undo: &Path) -> io::Result<()> {
    for name in ANSWERS {
        if !present(&data.join(name))? {
            continue;
        }
        let aside = undo.join("taken-back");
        crate::setup::file_modes::create_private_directory(&aside).map_err(io::Error::other)?;
        fs::rename(data.join(name), aside.join(name))?;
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

fn write_marker(handoff: &Handoff, fresh: &Path) -> io::Result<()> {
    let restored = chrono::Utc::now().timestamp_millis();
    let mut document = serde_json::to_value(handoff)?;
    document["restored_at_ms"] = restored.into();
    let mut file = create_file(&fresh.join(folder::RESTORED_NAME))?;
    serde_json::to_writer(&mut file, &document)?;
    file.sync_all()?;
    sync_directory(fresh)
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    subc_os::open_directory_nofollow_all(path)
        .map_err(io::Error::other)?
        .sync_all()?;
    #[cfg(windows)]
    let _ = path;
    Ok(())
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
