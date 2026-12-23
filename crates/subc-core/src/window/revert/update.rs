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
    Sidecar(usize, Sidecar),
    ReleaseIndex(usize),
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
        for (i, change) in metadata.changes.iter().enumerate().rev() {
            let index = i + 1;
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
                self.steps.push(Step::Journal(index, None));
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

    pub(super) fn restore(
        &mut self,
        locked: &mut Locked,
        env: &impl Environment,
        result: &mut RevertResult,
    ) -> Result<(), String> {
        for step in std::mem::take(&mut self.steps) {
            self.apply(step, locked, env, result)?;
        }
        let rows = self.rows();
        if !rows.is_empty() {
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
                let active = self.metadata.changes.iter().find(|item| matches!(item.action, ChangeAction::Journal { index: i } | ChangeAction::Snapshot { index: i, .. } if i == index)).is_none_or(|item| item.state == ChangeState::Done);
                if let Some(undo) = undo {
                    undo.apply(self.dir)?;
                } else if active {
                    if let Some(store) =
                        store_step(self.dir, index - 1, &self.snapshot.steps[index - 1].step)
                    {
                        store.undo(|path| env.integrity(path), |point| env.checkpoint(point))?;
                    }
                }
                env.checkpoint("before-undo-mark")?;
                append(locked, Record::Undone { index }, result)?;
            }
            Step::Sidecar(index, sidecar) => {
                sidecar.apply(self.root)?;
                env.checkpoint("before-undo-mark")?;
                self.completed.insert(index);
                self.persist()?;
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

impl Sidecar {
    fn apply(self, root: &Path) -> Result<(), String> {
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
                for path in paths {
                    if paths::info(&path)?.is_some() {
                        let actual = Kind::File.snapshot(&path)?;
                        #[cfg(unix)]
                        files::remove_checked(Kind::File, &path, &actual)?;
                        #[cfg(windows)]
                        {
                            // A write-through rename makes absence durable on the store volume
                            // before the undo mark is written on the update volume.
                            let quarantine = files::scratch_directory(files::check_parent(&path)?)?;
                            files::require_reading(Kind::File, &path, &actual)?;
                            files::move_new(&path, &quarantine.join("store"))?;
                            durable::remove_artifact(&quarantine)?;
                        }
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

/// Remove a database that didn't exist before the update.
pub(super) fn remove_new_store(
    root: &Path,
    data_folder: &Path,
    relative: &str,
    anchor: &StoreAnchor,
) -> Result<(), String> {
    Sidecar::AbsentStore(
        data_folder.into(),
        relative.into(),
        Box::new(anchor.clone()),
    )
    .apply(root)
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
