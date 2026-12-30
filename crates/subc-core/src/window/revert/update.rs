use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use super::{
    append,
    files::{self, Kind, Reading},
    journal::{durable, paths, Action, Locked, Record, Snapshot},
    placement, store_step, Environment, RevertResult,
};
use crate::{
    setup::{self, release_stores::resolve_store_path, UndoRow},
    window::update::{ChangeAction, ChangeState, StoreAnchor, UpdateMetadata},
};

pub(super) struct Restore<'a> {
    root: &'a Path,
    dir: &'a Path,
    snapshot: &'a Snapshot,
    metadata: UpdateMetadata,
    completed: BTreeSet<usize>,
    steps: Vec<Step>,
    self_steps: Vec<Step>,
    inventory: Vec<usize>,
    final_paths: BTreeMap<PathBuf, FileState>,
    definition: Option<PathBuf>,
    kept_definition: Option<FileState>,
}

enum Step {
    Journal(usize, Option<placement::Undo>),
    JournalMark(usize),
    Sidecar(usize, Sidecar),
    ReleaseIndex(usize),
    Program(Program),
}

/// A module's program changed between a plain file and a link into its app. The
/// update recorded the file and the link as two changes, and between the two the
/// name would be missing. Undoing them together takes one rename.
#[cfg_attr(not(unix), allow(dead_code))]
struct Program {
    /// The journal step of the file.
    file: usize,
    /// The one-based change of the link.
    link: usize,
    path: PathBuf,
    text: PathBuf,
    /// The file that comes back, or the placed one that goes.
    reading: Reading,
    to_file: bool,
}

enum Sidecar {
    File(PathBuf, FileState, FileState, subc_os::RetainedFileIdentity),
    AbsentStore(PathBuf, String, Box<StoreAnchor>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FileState {
    Absent,
    Artifact(Kind, Reading),
    Link(PathBuf),
}

impl FileState {
    fn artifact(kind: Kind, reading: Reading) -> Self {
        if reading.digest.is_some() {
            Self::Artifact(kind, reading)
        } else {
            Self::Absent
        }
    }

    fn read(path: &Path, kind: Kind) -> Result<Self, String> {
        files::check_parent(path)?;
        if paths::info(path)?.is_some_and(|info| info.is_symlink()) {
            return std::fs::read_link(path)
                .map(Self::Link)
                .map_err(|error| paths::error_at(path, error));
        }
        Ok(Self::artifact(kind, kind.snapshot(path)?))
    }

    fn reading(&self, target: &Path, kind: Kind) -> Result<Reading, String> {
        match self {
            Self::Absent => Ok(Reading::default()),
            Self::Artifact(what, reading) if *what == kind => Ok(reading.clone()),
            _ => Err(paths::error_at(
                target,
                "file type changed since the update",
            )),
        }
    }

    fn matches(&self, actual: &Self) -> bool {
        match (self, actual) {
            (Self::Artifact(kind, expected), Self::Artifact(other, actual)) => {
                kind == other
                    && expected.digest == actual.digest
                    && expected.mode.is_none_or(|mode| actual.mode == Some(mode))
            }
            _ => self == actual,
        }
    }

    fn check(&self, path: &Path) -> Result<(), String> {
        let kind = match self {
            Self::Artifact(kind, _) => *kind,
            // A module's app folder goes with the last app in it.
            Self::Absent if path.parent().is_some_and(|parent| !parent.exists()) => {
                return Ok(());
            }
            _ => Kind::File,
        };
        if !self.matches(&Self::read(path, kind)?) {
            return Err(paths::error_at(
                path,
                "restored content changed before stack start",
            ));
        }
        Ok(())
    }
}

impl<'a> Restore<'a> {
    pub(super) fn plan(
        root: &'a Path,
        dir: &'a Path,
        snapshot: &'a Snapshot,
        metadata: &UpdateMetadata,
        definition: Option<&Path>,
    ) -> Result<Self, String> {
        let mut plan = Self {
            root,
            dir,
            snapshot,
            metadata: metadata.clone(),
            completed: metadata.undo_done.clone(),
            steps: Vec::new(),
            self_steps: Vec::new(),
            inventory: Vec::new(),
            final_paths: BTreeMap::new(),
            definition: definition.map(paths::canonical).transpose()?,
            kept_definition: None,
        };
        let mut referenced = BTreeSet::new();
        let mut expected = BTreeMap::new();
        let mut paired = false;
        for (i, change) in metadata.changes.iter().enumerate().rev() {
            if std::mem::take(&mut paired) {
                continue;
            }
            let index = i + 1;
            if i > 0 {
                if let Some(program) = plan.program(i) {
                    referenced.insert(program.file);
                    plan.replace_program(program, &mut expected)?;
                    paired = true;
                    continue;
                }
            }
            let active = change.state == ChangeState::Done;
            let complete = plan.completed.contains(&index);
            match &change.action {
                ChangeAction::Journal { index } | ChangeAction::Snapshot { index, .. } => {
                    if !referenced.insert(*index) || *index == 0 {
                        return Err(format!("Invalid update step {index}"));
                    }
                    if *index > snapshot.steps.len() {
                        if active {
                            return Err(format!("Missing update step {index}"));
                        }
                        continue;
                    }
                    plan.journal(*index, active, &mut expected)?;
                }
                ChangeAction::Inventory { .. } if active => plan.inventory.push(index),
                ChangeAction::ReleaseIndex { .. } if active && !complete => {
                    plan.steps.push(Step::ReleaseIndex(index));
                }
                ChangeAction::AbsentFile { path, after_sha256 } if active => {
                    let file = FileState::Artifact(
                        Kind::File,
                        Reading {
                            digest: Some(after_sha256.clone()),
                            mode: None,
                        },
                    );
                    plan.file(
                        index,
                        path,
                        FileState::Absent,
                        file,
                        complete,
                        &mut expected,
                    )?;
                }
                ChangeAction::Symlink {
                    path,
                    before,
                    after,
                } if active => {
                    let link = |target: &Option<PathBuf>| {
                        target.clone().map_or(FileState::Absent, FileState::Link)
                    };
                    plan.file(
                        index,
                        path,
                        link(before),
                        link(after),
                        complete,
                        &mut expected,
                    )?;
                }
                ChangeAction::AbsentStore {
                    data_folder,
                    relative,
                    anchor,
                    ..
                } if active && !complete => {
                    let anchor = anchor.as_ref().ok_or(
                        "The update does not record the original location of the absent store",
                    )?;
                    absent_store_paths(root, data_folder, relative, anchor)?;
                    plan.steps.push(Step::Sidecar(
                        index,
                        Sidecar::AbsentStore(
                            data_folder.clone(),
                            relative.clone(),
                            Box::new(anchor.clone()),
                        ),
                    ));
                }
                _ => {}
            }
        }
        // Fleet journals can have legacy steps alongside sidecar metadata.
        for index in (1..=snapshot.steps.len())
            .rev()
            .filter(|index| !referenced.contains(index))
        {
            plan.journal(index, true, &mut expected)?;
        }
        if snapshot.restored.is_none() {
            setup::undo_rows(
                &root.join("installer-manifest.json"),
                &plan.rows(),
                plan.resuming(),
                false,
            )?;
        }
        Ok(plan)
    }

    /// The change at `i` and the one before it, if together they replaced a
    /// module's program and neither is undone yet.
    fn program(&self, i: usize) -> Option<Program> {
        let changes = &self.metadata.changes;
        let (earlier, later) = (&changes[i - 1], &changes[i]);
        if [earlier, later]
            .iter()
            .any(|change| change.state != ChangeState::Done)
        {
            return None;
        }
        let (file, link, path, text, to_file) = match (&earlier.action, &later.action) {
            (
                ChangeAction::Journal { index },
                ChangeAction::Symlink {
                    path,
                    before: None,
                    after: Some(text),
                },
            ) => (*index, i + 1, path, text, true),
            (
                ChangeAction::Symlink {
                    path,
                    before: Some(text),
                    after: None,
                },
                ChangeAction::Journal { index },
            ) => (*index, i, path, text, false),
            _ => return None,
        };
        let entry = self.snapshot.steps.get(file.checked_sub(1)?)?;
        if entry.undone || self.completed.contains(&link) || entry.step.target != *path {
            return None;
        }
        let reading = match &entry.step.action {
            Action::File {
                before: Some(before),
                after: None,
                mode,
            } if to_file => Reading {
                digest: Some(before.clone()),
                mode: *mode,
            },
            Action::File {
                before: None,
                after: Some(after),
                ..
            } if !to_file => Reading {
                digest: Some(after.clone()),
                mode: None,
            },
            _ => return None,
        };
        Some(Program {
            file,
            link,
            path: path.clone(),
            text: text.clone(),
            reading,
            to_file,
        })
    }

    fn replace_program(
        &mut self,
        program: Program,
        expected: &mut BTreeMap<PathBuf, FileState>,
    ) -> Result<(), String> {
        let path = &program.path;
        paths::in_domain(self.root, path)?;
        let (before, after) = program.states();
        if program.to_file {
            placement::verify_copy(self.dir, program.file, Kind::File, &program.reading)?;
        }
        let newer = expected.get(path);
        let live = newer
            .cloned()
            .map_or_else(|| FileState::read(path, Kind::File), Ok)?;
        if !(after.matches(&live) || newer.is_none() && self.resuming() && before.matches(&live)) {
            return Err(paths::error_at(
                path,
                "content changed since the update (expected recorded after-state)",
            ));
        }
        expected.insert(path.clone(), before.clone());
        self.final_paths.insert(path.clone(), before);
        self.steps.push(Step::Program(program));
        Ok(())
    }

    fn resuming(&self) -> bool {
        self.snapshot.revert_owner.is_some()
    }

    fn keep_definition(
        &mut self,
        target: &Path,
        after: &FileState,
        before: &FileState,
    ) -> Result<Option<FileState>, String> {
        if !self
            .definition
            .as_ref()
            .is_some_and(|definition| paths::same_path(target, definition))
        {
            return Ok(None);
        }
        if let Some(kept) = &self.kept_definition {
            return Ok(Some(kept.clone()));
        }
        if self.final_paths.contains_key(target) {
            return Ok(None);
        }
        // The stack lock already verified the program and arguments. Leave
        // additional user settings alone when that definition was edited.
        let live = FileState::read(target, Kind::File)?;
        if matches!(live, FileState::Artifact(Kind::File, _))
            && !after.matches(&live)
            && !(self.resuming() && before.matches(&live))
        {
            self.kept_definition = Some(live.clone());
            return Ok(Some(live));
        }
        Ok(None)
    }

    fn journal(
        &mut self,
        index: usize,
        active: bool,
        expected: &mut BTreeMap<PathBuf, FileState>,
    ) -> Result<(), String> {
        let entry = &self.snapshot.steps[index - 1];
        if matches!(entry.step.action, Action::Activation { .. }) {
            return Ok(());
        }
        let target = &entry.step.target;
        let mut placement = None;
        if active {
            if let Some((kind, prior, placed)) = placement::placement(&entry.step) {
                let before = FileState::artifact(kind, prior.clone());
                let after = FileState::artifact(
                    kind,
                    Reading {
                        digest: placed.map(str::to_owned),
                        mode: None,
                    },
                );
                let keep = self.keep_definition(target, &after, &before)?;
                self.final_paths
                    .insert(target.clone(), keep.clone().unwrap_or(before));
                if !entry.undone {
                    if let Some(kept) = keep {
                        placement::verify_copy(self.dir, index, kind, &prior)?;
                        expected.insert(target.clone(), kept);
                    } else {
                        let newer = expected.get(target);
                        let live = newer
                            .cloned()
                            .map_or_else(|| FileState::read(target, kind), Ok)?;
                        let removing_menu = prior.digest.is_none()
                            && setup::menu_lifecycle::program_at_removal(
                                target,
                                kind == Kind::Bundle,
                            )
                            .is_some();
                        if removing_menu
                            && kind == Kind::Bundle
                            && live != FileState::Absent
                            && !after.matches(&live)
                        {
                            return Err(format!(
                                "The CortexKit menu app at {} changed after installation. Undo stopped. Restore the original app or move the changed app aside, then run `ck upgrade --undo` again.",
                                target.display()
                            ));
                        }
                        let absent_menu = removing_menu && live == FileState::Absent;
                        placement = Some(placement::Undo::prepare(
                            self.dir,
                            index,
                            &entry.step,
                            live.reading(target, kind)?,
                            newer.is_none() && (self.resuming() || !entry.done || absent_menu),
                            self.resuming(),
                        )?);
                        expected.insert(target.clone(), FileState::artifact(kind, prior));
                    }
                }
            } else if !entry.undone {
                if let Some(store) = store_step(self.dir, index - 1, &entry.step) {
                    store.preflight()?;
                }
            }
        }
        if !entry.undone {
            let step = Step::Journal(index, placement);
            if active
                && matches!(entry.step.action, Action::File { .. })
                && target
                    .file_name()
                    .is_some_and(|name| name == "ck" || name.eq_ignore_ascii_case("ck.exe"))
            {
                self.self_steps.push(step);
            } else if active {
                self.steps.push(step);
            } else {
                // Mark the legacy record without restoring a step skipped or
                // rolled back by the installer.
                self.steps.push(Step::JournalMark(index));
            }
        }
        Ok(())
    }

    fn file(
        &mut self,
        index: usize,
        path: &Path,
        before: FileState,
        after: FileState,
        complete: bool,
        expected: &mut BTreeMap<PathBuf, FileState>,
    ) -> Result<(), String> {
        if !paths::normalized_absolute(path) {
            return Err(paths::error_at(path, "invalid update target"));
        }
        paths::in_domain(self.root, path)?;
        let keep = self.keep_definition(path, &after, &before)?;
        let before = keep.clone().unwrap_or(before);
        self.final_paths.insert(path.to_owned(), before.clone());
        if complete {
            return Ok(());
        }
        let newer = expected.get(path);
        let live = newer
            .cloned()
            .map_or_else(|| FileState::read(path, Kind::File), Ok)?;
        let absent_menu = before == FileState::Absent
            && live == FileState::Absent
            && matches!(after, FileState::Artifact(Kind::File, _))
            && setup::menu_lifecycle::program_at_removal(path, false).is_some();
        if !(after.matches(&live)
            || absent_menu
            || keep.is_some() && before.matches(&live)
            || newer.is_none() && self.resuming() && before.matches(&live))
        {
            return Err(paths::error_at(
                path,
                "content changed since the update (expected recorded after-state)",
            ));
        }
        let parent = files::parent_identity(path)?;
        expected.insert(path.to_owned(), before.clone());
        self.steps.push(Step::Sidecar(
            index,
            Sidecar::File(path.to_owned(), live, before, parent),
        ));
        Ok(())
    }

    fn rows(&self) -> Vec<UndoRow<'_>> {
        let mut rows = BTreeMap::<_, UndoRow<'_>>::new();
        for index in &self.inventory {
            if self.completed.contains(index) {
                continue;
            }
            let ChangeAction::Inventory {
                row_kind,
                path,
                before,
                after,
            } = &self.metadata.changes[index - 1].action
            else {
                unreachable!()
            };
            rows.entry((row_kind, path))
                .and_modify(|row| row.before = before.as_ref())
                .or_insert(UndoRow {
                    kind: row_kind,
                    path,
                    before: before.as_ref(),
                    after: after.as_ref(),
                });
        }
        rows.into_values().collect()
    }

    pub(super) fn forget_removed_menu(&self) -> Result<(), String> {
        for (path, state) in &self.final_paths {
            if *state != FileState::Absent {
                continue;
            }
            let kind = self.snapshot.steps.iter().find_map(|entry| {
                (entry.step.target == *path)
                    .then(|| placement::placement(&entry.step).map(|(kind, _, _)| kind))
                    .flatten()
            }).or_else(|| {
                self.metadata.changes.iter().any(|change| {
                    change.state == ChangeState::Done && matches!(&change.action, ChangeAction::AbsentFile { path: removed, .. } if removed == path)
                }).then_some(Kind::File)
            });
            if let Some(menu) = kind.and_then(|kind| {
                setup::menu_lifecycle::program_at_removal(path, kind == Kind::Bundle)
            }) {
                // This restore has already checked its paths, digests and
                // ownership rows, and still holds the install lock.
                setup::menu_lifecycle::forget(&menu)?;
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn replaced_menu(&self) -> Option<&placement::Undo> {
        self.steps.iter().find_map(|step| match step {
            Step::Journal(_, Some(undo))
                if matches!(
                    self.final_paths.get(&undo.target),
                    Some(FileState::Artifact(Kind::File, _))
                ) && undo.replaces_menu() =>
            {
                Some(undo)
            }
            _ => None,
        })
    }

    pub(super) fn restore(
        &mut self,
        locked: &mut Locked,
        env: &impl Environment,
        result: &mut RevertResult,
    ) -> Result<(), String> {
        // The inventory is put back in one write, even when it has several rows.
        let total = self
            .steps
            .iter()
            .filter(|step| !matches!(step, Step::JournalMark(_)))
            .count()
            + self.self_steps.len()
            + usize::from(
                self.inventory
                    .iter()
                    .any(|index| !self.completed.contains(index)),
            );
        let mut current = 0;
        let mut next = || {
            current += 1;
            env.progress(super::UndoStep::Restoring { current, total });
        };
        for step in std::mem::take(&mut self.steps) {
            if !matches!(step, Step::JournalMark(_)) {
                next();
            }
            self.apply(step, locked, env, result)?;
        }
        let rows = self.rows();
        if !rows.is_empty() {
            next();
            setup::undo_rows(
                &self.root.join("installer-manifest.json"),
                &rows,
                self.resuming(),
                true,
            )?;
            env.checkpoint("after-undo-inventory-write")?;
            self.completed.extend(&self.inventory);
            self.persist()?;
            env.checkpoint("after-undo-inventory-mark")?;
        }
        for step in std::mem::take(&mut self.self_steps) {
            next();
            self.apply(step, locked, env, result)?;
            env.checkpoint("after-undo-self-mark")?;
        }
        Ok(())
    }

    fn apply(
        &mut self,
        step: Step,
        locked: &mut Locked,
        env: &impl Environment,
        result: &mut RevertResult,
    ) -> Result<(), String> {
        match step {
            Step::Journal(index, undo) => {
                if let Some(undo) = undo {
                    undo.apply(self.dir)?;
                } else if let Some(store) =
                    store_step(self.dir, index - 1, &self.snapshot.steps[index - 1].step)
                {
                    store.undo(|path| env.integrity(path), |point| env.checkpoint(point))?;
                }
                env.checkpoint("before-undo-mark")?;
                append(locked, Record::Undone { index }, result)?;
            }
            Step::JournalMark(index) => {
                env.checkpoint("before-undo-mark")?;
                append(locked, Record::Undone { index }, result)?;
            }
            Step::Sidecar(index, sidecar) => {
                sidecar.apply(self.root, self.dir, index)?;
                env.checkpoint("before-undo-mark")?;
                self.completed.insert(index);
                self.persist()?;
            }
            Step::Program(program) => {
                program.apply(self.dir)?;
                env.checkpoint("before-undo-mark")?;
                // After the first mark alone, a later run sees only the other
                // change. That must be the one that matches what is there now.
                let file = Record::Undone {
                    index: program.file,
                };
                if program.to_file {
                    self.completed.insert(program.link);
                    self.persist()?;
                    env.checkpoint("between-undo-marks")?;
                    append(locked, file, result)?;
                } else {
                    append(locked, file, result)?;
                    env.checkpoint("between-undo-marks")?;
                    self.completed.insert(program.link);
                    self.persist()?;
                }
            }
            Step::ReleaseIndex(index) => {
                let ChangeAction::ReleaseIndex {
                    before,
                    after,
                    backup,
                } = &self.metadata.changes[index - 1].action
                else {
                    unreachable!()
                };
                if let Err(error) = setup::index_publication::undo_update(
                    self.root,
                    self.dir,
                    before.as_deref(),
                    after,
                    backup.as_deref(),
                ) {
                    result
                        .report
                        .warnings
                        .push(format!("Release index not restored: {error}"));
                }
                env.checkpoint("before-undo-mark")?;
                self.completed.insert(index);
                self.persist()?;
            }
        }
        env.checkpoint("after-undo-mark")
    }

    fn persist(&mut self) -> Result<(), String> {
        self.metadata.undo_done.clone_from(&self.completed);
        self.metadata.write(self.dir)
    }

    pub(super) fn check_restored(&self) -> Result<(), String> {
        for (path, prior) in &self.final_paths {
            prior.check(path)?;
        }
        Ok(())
    }
}

impl Program {
    /// What the undo leaves, and what the update left.
    fn states(&self) -> (FileState, FileState) {
        let file = FileState::Artifact(Kind::File, self.reading.clone());
        let link = FileState::Link(self.text.clone());
        if self.to_file {
            (file, link)
        } else {
            (link, file)
        }
    }

    #[cfg(unix)]
    fn apply(&self, dir: &Path) -> Result<(), String> {
        let (prior, placed) = self.states();
        let parent = files::parent_identity(&self.path)?;
        let live = FileState::read(&self.path, Kind::File)?;
        if !prior.matches(&live) {
            if !placed.matches(&live) {
                return Err(paths::error_at(&self.path, "changed after undo preflight"));
            }
            if self.to_file {
                files::replace_link(
                    &placement::saved(dir, self.file),
                    &self.path,
                    self.reading.digest.as_deref().expect("saved file digest"),
                    self.reading.mode,
                    &self.text,
                )?;
            } else {
                restore_link(&self.path, &self.text, &live, &parent)?;
            }
        }
        durable::parent(&self.path)?;
        files::require_parent(&self.path, &parent)?;
        prior.check(&self.path)
    }

    #[cfg(not(unix))]
    fn apply(&self, _: &Path) -> Result<(), String> {
        Err(paths::error_at(
            &self.path,
            "a module's app is not supported on this platform",
        ))
    }
}

impl Sidecar {
    /// Undo the one-based `change` of the update in `dir`.
    fn apply(self, root: &Path, dir: &Path, change: usize) -> Result<(), String> {
        match self {
            Self::File(path, expected, prior, parent) => {
                files::require_parent(&path, &parent)?;
                let live = FileState::read(&path, Kind::File)?;
                if live != expected {
                    return Err(paths::error_at(&path, "changed after undo preflight"));
                }
                if live != prior {
                    match &prior {
                        FileState::Absent => durable::remove(&path)?,
                        FileState::Link(link) => restore_link(&path, link, &live, &parent)?,
                        FileState::Artifact(..) => unreachable!(),
                    }
                }
                durable::parent(&path)?;
                files::require_parent(&path, &parent)?;
                prior.check(&path)
            }
            Self::AbsentStore(data_folder, relative, anchor) => {
                let paths = absent_store_paths(root, &data_folder, &relative, &anchor)?;
                let _lease = super::store::owner_lease(&anchor.target, None)?;
                let aside = new_store_aside(dir, change, &paths)?;
                for path in paths {
                    if paths::info(&path)?.is_some() {
                        let actual = Kind::File.snapshot(&path)?;
                        durable::ensure_dir(dir, &aside)?;
                        files::set_aside(
                            Kind::File,
                            &path,
                            &in_folder(&aside, &path)?,
                            actual
                                .digest
                                .as_deref()
                                .ok_or_else(|| paths::error_at(&path, "disappeared"))?,
                        )?;
                    } else if path
                        .parent()
                        .map(paths::plain_dir)
                        .transpose()?
                        .unwrap_or(false)
                    {
                        durable::parent(&path)?;
                    }
                }
                Ok(())
            }
        }
    }
}

/// The folder of the update that takes a database which was missing in its
/// backup. The old version may have made it after the backup was taken, so what
/// is in it can be the person's only copy, and an undo never deletes it.
///
/// An undo that was cut off goes on in the folder it began. Once other files
/// have the same names there, they get a folder of their own.
fn new_store_aside(dir: &Path, change: usize, live: &[PathBuf]) -> Result<PathBuf, String> {
    let stores = dir.join("aside").join(format!("new-{change}"));
    'attempts: for attempt in 1..=u32::MAX {
        let folder = stores.join(attempt.to_string());
        for path in live {
            let kept = in_folder(&folder, path)?;
            if paths::info(&kept)?.is_some()
                && paths::info(path)?.is_some()
                && Kind::File.digest(&kept)? != Kind::File.digest(path)?
            {
                continue 'attempts;
            }
        }
        return Ok(folder);
    }
    Err(paths::error_at(&stores, "no free name for the database"))
}

fn in_folder(folder: &Path, path: &Path) -> Result<PathBuf, String> {
    path.file_name()
        .map(|name| folder.join(name))
        .ok_or_else(|| paths::error_at(path, "no file name"))
}

fn absent_store_paths(
    root: &Path,
    folder: &Path,
    relative: &str,
    anchor: &StoreAnchor,
) -> Result<Vec<PathBuf>, String> {
    let target = resolve_store_path(folder, relative)?;
    anchor.verify(&target)?;
    ["-wal", "-shm", "-journal", ""]
        .into_iter()
        .map(|suffix| {
            let path = resolve_store_path(folder, &format!("{relative}{suffix}"))?;
            if !paths::same_path(&path, &files::suffix(&target, suffix)) {
                return Err(paths::error_at(&path, "store location changed during undo"));
            }
            paths::in_domain(root, &path)?;
            Kind::File.digest(&path)?;
            Ok(path)
        })
        .collect()
}

/// The place of a database that was missing when the update looked for it.
pub(super) fn check_absent_store(
    root: &Path,
    folder: &Path,
    relative: &str,
    anchor: &StoreAnchor,
) -> Result<PathBuf, String> {
    absent_store_paths(root, folder, relative, anchor)?;
    Ok(anchor.target.clone())
}

#[cfg(unix)]
fn restore_link(
    path: &Path,
    link: &Path,
    expected: &FileState,
    parent: &subc_os::RetainedFileIdentity,
) -> Result<(), String> {
    let scratch = files::scratch_directory(files::check_parent(path)?)?;
    let stage = scratch.join("link");
    let result = (|| {
        std::os::unix::fs::symlink(link, &stage).map_err(|error| paths::error_at(&stage, error))?;
        durable::parent(&stage)?;
        files::require_parent(path, parent)?;
        if FileState::read(path, Kind::File)? != *expected {
            return Err(paths::error_at(
                path,
                "changed while staging restored symlink",
            ));
        }
        if *expected == FileState::Absent {
            files::move_new(&stage, path)
        } else {
            subc_os::durable_replace(&stage, path).map_err(|error| paths::error_at(path, error))
        }
    })();
    let _ = durable::remove_artifact(&scratch);
    result
}

#[cfg(not(unix))]
fn restore_link(
    path: &Path,
    _: &Path,
    _: &FileState,
    _: &subc_os::RetainedFileIdentity,
) -> Result<(), String> {
    Err(paths::error_at(
        path,
        "symbolic link update steps are not supported on this platform",
    ))
}

/// Whether everything that an undo of the update in `dir` would exchange still
/// is what the update placed. A file that can't be read counts as exchanged.
///
/// `ck` up to 0.25.38 writes no record before it puts the first file back, so
/// an undo of its own that was cut off can have exchanged one without a trace.
/// The second file is exchanged only after the first one has its record.
pub(in crate::window) fn nothing_was_put_back(dir: &Path, snapshot: &Snapshot) -> bool {
    look_for_exchanged(dir, snapshot).unwrap_or(false)
}

fn look_for_exchanged(dir: &Path, snapshot: &Snapshot) -> Result<bool, String> {
    // An undo moves an app or a database here before it puts the older one back.
    let aside = dir.join("aside");
    if paths::plain_dir(&aside)? {
        let entries = super::journal::entries(&aside)?;
        let from_the_update = |path: &PathBuf| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(super::BACK))
        };
        if entries.is_empty() || !entries.iter().all(from_the_update) {
            return Ok(false);
        }
    }
    let metadata = UpdateMetadata::read(dir)?.filter(|metadata| !metadata.changes.is_empty());
    if metadata
        .as_ref()
        .is_some_and(|metadata| !metadata.undo_done.is_empty())
    {
        return Ok(false);
    }
    let mut left: BTreeSet<_> = (1..=snapshot.steps.len()).collect();
    let mut seen = BTreeSet::new();
    let changes = metadata.iter().flat_map(|metadata| &metadata.changes).rev();
    for change in changes {
        let active = change.state == ChangeState::Done;
        let (path, placed) = match &change.action {
            ChangeAction::Journal { index } | ChangeAction::Snapshot { index, .. } => {
                left.remove(index);
                let step = index.checked_sub(1).and_then(|at| snapshot.steps.get(at));
                match step.and_then(|entry| placed_by(&entry.step)) {
                    Some(placed) => placed,
                    None => continue,
                }
            }
            ChangeAction::AbsentFile { path, after_sha256 } => (
                path.as_path(),
                placed_state(Kind::File, Some(after_sha256.as_str())),
            ),
            ChangeAction::Symlink { path, after, .. } => (
                path.as_path(),
                after.clone().map_or(FileState::Absent, FileState::Link),
            ),
            // The module may not have made its database yet. It only tells
            // something if the undo would begin with it.
            ChangeAction::AbsentStore { anchor, .. } if active && seen.is_empty() => {
                let there = match anchor {
                    Some(anchor) => paths::info(&anchor.target)?.is_some(),
                    None => false,
                };
                if !there {
                    return Ok(false);
                }
                continue;
            }
            // The service starts with any release list.
            _ => continue,
        };
        if active && seen.insert(path.to_owned()) && !still_there(path, &placed)? {
            return Ok(false);
        }
    }
    for index in left.into_iter().rev() {
        if let Some((path, placed)) = placed_by(&snapshot.steps[index - 1].step) {
            if seen.insert(path.to_owned()) && !still_there(path, &placed)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn placed_by(step: &super::journal::Step) -> Option<(&Path, FileState)> {
    let (kind, _, placed) = placement::placement(step)?;
    Some((&step.target, placed_state(kind, placed)))
}

fn placed_state(kind: Kind, digest: Option<&str>) -> FileState {
    FileState::artifact(
        kind,
        Reading {
            digest: digest.map(str::to_owned),
            mode: None,
        },
    )
}

fn still_there(path: &Path, placed: &FileState) -> Result<bool, String> {
    // An app's folder goes with the last app in it.
    if *placed == FileState::Absent && path.parent().is_some_and(|parent| !parent.exists()) {
        return Ok(true);
    }
    let kind = match placed {
        FileState::Artifact(kind, _) => *kind,
        _ => Kind::File,
    };
    Ok(placed.matches(&FileState::read(path, kind)?))
}

pub(super) fn restored_paths(snapshot: &Snapshot, metadata: &UpdateMetadata) -> Vec<PathBuf> {
    let mut paths = BTreeSet::new();
    for (i, change) in metadata.changes.iter().enumerate() {
        if change.state != ChangeState::Done {
            continue;
        }
        match &change.action {
            ChangeAction::Journal { index } | ChangeAction::Snapshot { index, .. } => {
                if let Some(entry) = index.checked_sub(1).and_then(|i| snapshot.steps.get(i)) {
                    if entry.undone && !matches!(entry.step.action, Action::Activation { .. }) {
                        paths.insert(entry.step.target.clone());
                    }
                }
            }
            action if metadata.undo_done.contains(&(i + 1)) => match action {
                ChangeAction::AbsentFile { path, .. } | ChangeAction::Symlink { path, .. } => {
                    paths.insert(path.clone());
                }
                ChangeAction::AbsentStore {
                    data_folder,
                    relative,
                    ..
                } => {
                    paths.insert(data_folder.join(relative));
                }
                _ => {}
            },
            _ => {}
        }
    }
    paths.into_iter().collect()
}
