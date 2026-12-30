use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use super::{
    journal::{
        self, content, durable, id, paths, Action, Floor, Locked, Owner, RawSidecars, Record,
        Snapshot, SnapshotTransfer, State, Step, WindowLock,
    },
    update::{
        Change, ChangeAction, ChangeState, KeptApp, NativeStores, StoreAnchor, UpdateMetadata,
    },
    Windows,
};

const REFRESH_PREFIX: &str = ".before-refresh-";

pub(crate) struct UpdateSet {
    windows: Windows,
    _lock: WindowLock,
}

impl Windows {
    pub(crate) fn backup_protection(&self) -> Result<(), String> {
        self.check_protection(true).map_err(|error| error.message)
    }

    pub(crate) fn open_upgrade_updates(
        &self,
    ) -> Result<Vec<(Snapshot, Option<UpdateMetadata>)>, String> {
        self.open_update_rows(Owner::liveness)
            .map_err(|error| error.message)
    }

    pub(crate) fn lock_updates(self) -> Result<UpdateSet, String> {
        let lock = self.update_lock()?;
        Ok(UpdateSet {
            windows: self,
            _lock: lock,
        })
    }

    pub(super) fn update_lock(&self) -> Result<WindowLock, String> {
        let windows = self.root.join("windows");
        durable::ensure_dir(&self.root, &windows)?;
        journal::lock_file(&windows.join(".lock"))
    }

    /// Undo must read the timestamps and file list after a live refresh has
    /// finished, not show a prompt for the copies that are being replaced.
    pub(super) fn wait_for_store_refresh(&self) -> Result<(), String> {
        for (snapshot, metadata) in self.open_upgrade_updates()? {
            if metadata.is_none_or(|metadata| metadata.finished_ms.is_some()) {
                continue;
            }
            let saved = journal::dir(&self.root, &snapshot.id)?.join("saved");
            if !paths::plain_dir(&saved)?
                || !journal::entries(&saved)?
                    .iter()
                    .any(|path| refresh_directory_name(path).is_some())
            {
                continue;
            }
            let manifest = self.root.join("installer-manifest.json");
            let hold = loop {
                if let Some(hold) =
                    crate::setup::InstallHold::take_if_free(&manifest, "ck upgrade --undo")?
                {
                    break hold;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            };
            // An undo never recovers an open install transaction before the
            // person confirms that they want to undo the update.
            // If the install was committed, only the abandoned backup record is left.
            super::undo::require_installer_idle(&self.root)?;
            self.clone()
                .lock_updates()?
                .finish_stopped_halfway(id::now_ms())?;
            drop(hold);
            break;
        }
        Ok(())
    }
}

type OpenUpdate = (Snapshot, Option<UpdateMetadata>);

pub(crate) fn require_idle(updates: &[OpenUpdate]) -> Result<(), String> {
    for (snapshot, metadata) in updates {
        super::commands::refuse_unfinished(snapshot, metadata.as_ref(), Owner::liveness)
            .map_err(|error| error.message)?;
    }
    Ok(())
}

/// Whether an upgrade stopped between two parts: the process that wrote its
/// record is gone, and no undo has put anything back. Without an open install
/// journal, everything that it began is complete then. That isn't so for the
/// records that placement scripts write, because they use no install journal.
pub(crate) fn stopped_halfway(update: &OpenUpdate) -> bool {
    abandoned(update) && !without_backup(update)
}

/// The same for an update without a backup. There is nothing to undo, so the next
/// `ck upgrade` just closes its record.
pub(crate) fn stopped_without_backup(update: &OpenUpdate) -> bool {
    abandoned(update) && without_backup(update)
}

fn without_backup((_, metadata): &OpenUpdate) -> bool {
    metadata.as_ref().is_some_and(|metadata| metadata.unbacked)
}

fn abandoned((snapshot, metadata): &OpenUpdate) -> bool {
    metadata.as_ref().is_some_and(|metadata| {
        metadata.finished_ms.is_none()
            && !metadata.fleet
            && (snapshot.revert_owner.is_none() || snapshot.state(Owner::liveness) == State::Open)
            && metadata
                .owner
                .as_ref()
                .is_some_and(|owner| owner.liveness() == journal::Liveness::Gone)
    })
}

impl UpdateSet {
    /// Complete the records of updates that stopped between two parts, so that
    /// each can be undone on its own. The caller holds the install lock and has
    /// found no install journal. Returns whether there was one.
    pub(crate) fn finish_stopped_halfway(&self, now: u64) -> Result<bool, String> {
        let mut found = false;
        for update in self.open()?.into_iter().rev().filter(stopped_halfway) {
            let (snapshot, Some(metadata)) = update else {
                continue;
            };
            let locked = self
                .windows
                .lock(&snapshot.id, snapshot.record_count)
                .map_err(|error| error.message)?;
            self.finish(
                Recording {
                    locked,
                    root: self.windows.root.clone(),
                    metadata,
                    before: BTreeMap::new(),
                    binaries: BTreeSet::new(),
                    module_binaries: BTreeMap::new(),
                    settings: None,
                },
                now,
            )?;
            found = true;
        }
        Ok(found)
    }

    pub(crate) fn open(&self) -> Result<Vec<OpenUpdate>, String> {
        self.windows.open_upgrade_updates()
    }

    fn close_without_backup(&self, id: &str) -> Result<(), String> {
        let mut open = self.open()?.into_iter();
        if open.next().is_none_or(|(head, _)| head.id != id) {
            return Err("the unbacked update is no longer the newest update".into());
        }
        let updates: Vec<_> = open.collect();
        require_idle(&updates)?;
        for (snapshot, metadata) in updates.into_iter().rev() {
            let mut locked = self
                .windows
                .lock(&snapshot.id, snapshot.record_count)
                .map_err(|error| error.message)?;
            let mut metadata = metadata.unwrap_or_else(|| {
                UpdateMetadata::new(
                    snapshot.note.unwrap_or_else(|| "Restart window".into()),
                    None,
                )
            });
            metadata.close_reason = Some("no-backup".into());
            metadata.closed_ms = Some(id::now_ms());
            metadata.write(locked.directory())?;
            let record = locked.snapshot().keeping();
            warn(locked.append(record)?);
            durable::remove_artifact(&locked.directory().join("saved"))?;
        }
        Ok(())
    }

    pub(crate) fn stage(&self, title: String, now: u64) -> Result<Staging<'_>, String> {
        require_idle(&self.open()?)?;
        let owner = journal::owner::capture(std::process::id())?;
        let title = id::fit_note(&title);
        let windows = self.windows.root.join("windows");
        for path in journal::entries(&windows)? {
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".tmp-update-"))
                && paths::plain_dir(&path)?
            {
                durable::remove_artifact(&path)?;
            }
        }
        let (id, final_path) = free_id(&self.windows.root, now, id::suffix)?;
        let temp = windows.join(format!(".tmp-update-{id}"));
        subc_os::create_private_directory_exclusive(&temp)
            .map_err(|error| paths::error_at(&temp, error))?;
        let stage = Staging {
            set: self,
            id,
            temp,
            final_path,
            metadata: UpdateMetadata::new(title, Some(owner)),
            before: BTreeMap::new(),
            binaries: BTreeSet::new(),
            module_binaries: BTreeMap::new(),
            settings: None,
        };
        durable::parent(&stage.temp)?;
        warn(journal::create(
            &stage.temp,
            &stage.id,
            now,
            Some(stage.metadata.title.clone()),
        )?);
        self.windows.reserve_update_sequence(&stage.temp)?;
        Ok(stage)
    }

    pub(crate) fn resume(&self, transaction: &str) -> Result<Option<Recording>, String> {
        for (snapshot, metadata) in self.open()? {
            let Some(metadata) = metadata else { continue };
            if metadata.install_transaction.as_deref() == Some(transaction)
                && metadata.finished_ms.is_none()
            {
                if !metadata
                    .owner
                    .as_ref()
                    .is_some_and(|owner| owner.liveness() == journal::Liveness::Gone)
                    || snapshot.state(Owner::liveness) == State::Reverting
                    || snapshot.revert_owner.is_some()
                {
                    return Err(format!(
                        "Cannot recover installer transaction {transaction} while update {} may be active.",
                        snapshot.id
                    ));
                }
                let locked = self
                    .windows
                    .lock(&snapshot.id, snapshot.record_count)
                    .map_err(|error| error.message)?;
                return Ok(Some(Recording {
                    locked,
                    root: self.windows.root.clone(),
                    metadata,
                    before: BTreeMap::new(),
                    binaries: BTreeSet::new(),
                    module_binaries: BTreeMap::new(),
                    settings: None,
                }));
            }
        }
        Ok(None)
    }

    pub(crate) fn finish(&self, recording: Recording, now: u64) -> Result<Option<u64>, String> {
        if !recording.metadata.unbacked {
            return recording.finish(now);
        }
        if !recording.metadata.unbacked_committed {
            return recording.finish(now);
        }
        self.close_without_backup(&recording.locked.snapshot().id)?;
        let mut recording = recording;
        recording.metadata.finished_ms = Some(now);
        recording.metadata.closed_ms = Some(now);
        recording.metadata.close_reason = Some("no-backup".into());
        recording.save()?;
        warn(recording.locked.append(Record::Kept)?);
        Ok(None)
    }

    pub(crate) fn finish_unbacked_after_recovery(&self, now: u64) -> Result<(), String> {
        let Some((snapshot, Some(metadata))) = self.open()?.into_iter().next() else {
            return Ok(());
        };
        if !metadata.unbacked {
            return Ok(());
        }
        let locked = self
            .windows
            .lock(&snapshot.id, snapshot.record_count)
            .map_err(|error| error.message)?;
        self.finish(
            Recording {
                locked,
                root: self.windows.root.clone(),
                metadata,
                before: BTreeMap::new(),
                binaries: BTreeSet::new(),
                module_binaries: BTreeMap::new(),
                settings: None,
            },
            now,
        )?;
        Ok(())
    }
}

pub(crate) struct Staging<'a> {
    set: &'a UpdateSet,
    id: String,
    temp: PathBuf,
    final_path: PathBuf,
    metadata: UpdateMetadata,
    before: BTreeMap<PathBuf, SavedBefore>,
    binaries: BTreeSet<PathBuf>,
    module_binaries: BTreeMap<PathBuf, String>,
    settings: Option<Settings>,
}

struct SavedBefore {
    copy: PathBuf,
    digest: String,
    mode: Option<u32>,
}

struct Settings {
    path: PathBuf,
    names: BTreeMap<String, Option<&'static str>>,
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        if self.temp.as_os_str().is_empty() {
            return;
        }
        if let Err(error) = durable::remove_artifact(&self.temp) {
            eprintln!("Could not clean up update capture: {error}");
        }
    }
}

impl Staging<'_> {
    pub(crate) fn track_settings(&mut self, path: &Path) -> Result<(), String> {
        self.settings = Some(Settings {
            path: paths::placement(&self.set.windows.root, path)?,
            names: BTreeMap::new(),
        });
        Ok(())
    }

    pub(crate) fn parts(&mut self, parts: Vec<String>) {
        self.metadata.parts = parts;
    }

    pub(crate) fn native_stores(&mut self, stores: BTreeMap<String, NativeStores>) {
        self.metadata.native_stores = stores;
    }

    pub(crate) fn damaged_stores(&mut self, module: &str, paths: BTreeSet<String>) {
        if !paths.is_empty() {
            self.metadata.damaged_stores.insert(module.into(), paths);
        }
    }

    pub(crate) fn module_binary(&mut self, target: &Path, module: &str) -> Result<(), String> {
        let target = paths::placement(&self.set.windows.root, target)?;
        self.module_binaries.insert(target, module.into());
        Ok(())
    }

    pub(crate) fn without_backup(&mut self) {
        self.metadata.unbacked = true;
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.temp
    }

    pub(crate) fn capture_file_for_run(
        &mut self,
        target: &Path,
        bundle: bool,
        binary: bool,
        run: Option<&crate::setup::update_run::UpdateRun>,
        progress: Option<&crate::setup::backup_file_progress::FileProgress<'_, '_>>,
    ) -> Result<(), String> {
        if let Some(run) = run {
            run.check_stop()?;
        }
        let target = paths::placement(&self.set.windows.root, target)?;
        if binary {
            self.binaries.insert(target.clone());
        }
        let Some(info) = paths::info(&target)? else {
            return Ok(());
        };
        if self.before.contains_key(&target) {
            return Ok(());
        }
        durable::ensure_dir(&self.temp, &self.temp.join("saved"))?;
        let name = format!("saved/.before-{}", self.before.len());
        let copy = self.temp.join(&name);
        let digest =
            crate::setup::backup_file_progress::FileProgress::watch(progress, &copy, || {
                if bundle {
                    content::bundle_copy_checked_for_run(&target, &copy, run)
                } else {
                    content::copy_checked_for_run(&target, &copy, run)
                }
            })?;
        self.before.insert(
            target,
            SavedBefore {
                copy: self.final_path.join(name),
                digest,
                mode: content::mode(&info),
            },
        );
        Ok(())
    }

    pub(crate) fn snapshot(
        &mut self,
        module: &str,
        target: PathBuf,
        copy: &Path,
        captured_ms: u64,
    ) -> Result<(), String> {
        let mut locked = Locked::open_at(&self.set.windows.root, &self.temp, &self.id)?;
        let owner = self.metadata.owner.clone().expect("recording owner");
        let step = keep_copy(
            &self.set.windows.root,
            &self.temp,
            &locked,
            owner,
            module,
            &target,
            copy,
        )?;
        let index = locked.snapshot().steps.len() + 1;
        append_step(&mut locked, step)?;
        self.metadata.changes.push(Change {
            transaction: None,
            state: ChangeState::Planned,
            action: ChangeAction::Snapshot {
                index,
                captured_ms,
                module: module.into(),
            },
        });
        Ok(())
    }

    pub(crate) fn absent_store(
        &mut self,
        module: &str,
        data_folder: PathBuf,
        relative: String,
        captured_ms: u64,
        anchor: StoreAnchor,
    ) {
        self.metadata.changes.push(Change {
            transaction: None,
            state: ChangeState::Planned,
            action: ChangeAction::AbsentStore {
                module: module.into(),
                data_folder,
                relative,
                captured_ms,
                anchor: Some(anchor),
            },
        });
    }

    pub(crate) fn publish(mut self) -> Result<Recording, String> {
        self.metadata.write(&self.temp)?;
        match durable::try_rename_new(&self.temp, &self.final_path) {
            Ok(true) => self.temp.clear(),
            Ok(false) => {
                return Err("update staging and journal are on different filesystems".into())
            }
            Err(error) => {
                if error.renamed {
                    self.temp.clear();
                }
                return Err(error.message);
            }
        }
        let root = self.set.windows.root.clone();
        let locked = Locked::open(&root, &self.id)?;
        Ok(Recording {
            root,
            locked,
            metadata: self.metadata.clone(),
            before: std::mem::take(&mut self.before),
            binaries: std::mem::take(&mut self.binaries),
            module_binaries: std::mem::take(&mut self.module_binaries),
            settings: self.settings.take(),
        })
    }
}

pub(crate) struct Recording {
    root: PathBuf,
    locked: Locked,
    metadata: UpdateMetadata,
    before: BTreeMap<PathBuf, SavedBefore>,
    binaries: BTreeSet<PathBuf>,
    module_binaries: BTreeMap<PathBuf, String>,
    settings: Option<Settings>,
}

impl Recording {
    pub(crate) fn describe(&mut self, title: String, parts: Vec<String>) {
        self.metadata.title = id::fit_note(&title);
        self.metadata.parts = parts;
    }

    pub(crate) fn finish_settings(&mut self) -> BTreeMap<String, Option<&'static str>> {
        let Some(settings) = self.settings.take() else {
            return BTreeMap::new();
        };
        if let Some(change) = self.unchanged_settings(&settings.path) {
            // Keep the journal index and its copy: a stop before this metadata
            // is published still needs the ordinary interrupted-update record.
            self.metadata.changes[change].state = ChangeState::Undone;
            return BTreeMap::new();
        }
        settings.names
    }

    fn unchanged_settings(&self, path: &Path) -> Option<usize> {
        let mut steps = self
            .locked
            .snapshot()
            .steps
            .iter()
            .enumerate()
            .filter(|(_, entry)| paths::overlaps(path, &entry.step.target));
        let (index, entry) = steps.next()?;
        if !entry.done
            || entry.undone
            || steps.next().is_some()
            || !paths::same_path(path, &entry.step.target)
        {
            return None;
        }
        let Action::File {
            before: Some(before),
            mode,
            ..
        } = &entry.step.action
        else {
            return None;
        };
        if entry.step.role.is_some() || entry.step.module.is_some() {
            return None;
        }
        let mut change = None;
        for (i, item) in self.metadata.changes.iter().enumerate() {
            if item.state != ChangeState::Done {
                continue;
            }
            match &item.action {
                ChangeAction::Journal { index: n } if *n == index + 1 => {
                    if change.replace(i).is_some() {
                        return None;
                    }
                }
                ChangeAction::Inventory { path: other, .. }
                | ChangeAction::AbsentFile { path: other, .. }
                | ChangeAction::Symlink { path: other, .. }
                    if paths::overlaps(path, other) =>
                {
                    return None
                }
                ChangeAction::AbsentStore {
                    data_folder,
                    relative,
                    ..
                } if paths::overlaps(path, &data_folder.join(relative)) => return None,
                ChangeAction::Snapshot { index: n, .. } if *n == index + 1 => return None,
                _ => {}
            }
        }
        let (actual, actual_mode) = settings_stamp(path).ok().flatten()?;
        change.filter(|_| before == &actual && *mode == actual_mode)
    }

    pub(crate) fn id(&self) -> &str {
        &self.locked.snapshot().id
    }

    pub(crate) fn prepare_directory(
        &mut self,
        transaction: &str,
        target: &Path,
        staged: &Path,
    ) -> Result<(), String> {
        if self.metadata.unbacked {
            return Ok(());
        }
        let before = content::bundle_digest(target)?;
        let after = content::bundle_digest(staged)?.ok_or("missing staged directory")?;
        self.prepare_file(transaction, target, before.as_deref(), Some(&after), true)
    }

    fn save(&self) -> Result<(), String> {
        self.metadata.write(self.locked.directory())
    }

    pub(crate) fn begin_transaction(&mut self, transaction: &str) -> Result<(), String> {
        self.metadata.install_transaction = Some(transaction.into());
        self.save()
    }

    pub(crate) fn kept_app(&mut self, version: &str, archive_sha256: &str) -> Result<(), String> {
        self.metadata.kept_app = Some(KeptApp {
            version: version.into(),
            archive_sha256: archive_sha256.into(),
        });
        self.save()
    }

    pub(crate) fn add(
        &mut self,
        transaction: Option<&str>,
        action: ChangeAction,
    ) -> Result<(), String> {
        if self.metadata.unbacked {
            return Ok(());
        }
        self.metadata.changes.push(Change {
            transaction: transaction.map(str::to_owned),
            state: if transaction.is_some() {
                ChangeState::Planned
            } else {
                ChangeState::Done
            },
            action,
        });
        self.save()
    }

    pub(crate) fn prepare_file(
        &mut self,
        transaction: &str,
        target: &Path,
        before: Option<&str>,
        after: Option<&str>,
        bundle: bool,
    ) -> Result<(), String> {
        if self.metadata.unbacked || (before.is_none() && after.is_none()) {
            return Ok(());
        }
        let target = paths::placement(&self.root, target)?;
        self.prepare_placement(transaction, target, before, after, bundle)
    }

    pub(crate) fn prepare_optional_file(
        &mut self,
        transaction: &str,
        target: &Path,
        before: Option<&str>,
        after: Option<&str>,
    ) -> Result<(), String> {
        let start = self.metadata.changes.len();
        self.prepare_file(transaction, target, before, after, false)
            .inspect_err(|_| {
                // A failed capture may already have allocated an undo entry.
                // Don't let commit mark that entry as a published change.
                for change in &mut self.metadata.changes[start..] {
                    change.state = ChangeState::Undone;
                    change.transaction = None;
                }
            })
    }

    fn prepare_placement(
        &mut self,
        transaction: &str,
        target: PathBuf,
        before: Option<&str>,
        after: Option<&str>,
        bundle: bool,
    ) -> Result<(), String> {
        if before.is_none() && self.before.contains_key(&target) {
            return Err(paths::error_at(&target, "disappeared after backup capture"));
        }
        if !self.binaries.contains(&target) && before.is_none() && !bundle {
            return self.add(
                Some(transaction),
                ChangeAction::AbsentFile {
                    path: target,
                    after_sha256: after.expect("new file").into(),
                },
            );
        }
        let index = self.locked.snapshot().steps.len() + 1;
        let mut mode = None;
        if let Some(before) = before {
            let directory = self.locked.directory();
            let saved = directory.join("saved");
            durable::ensure_dir(directory, &saved)?;
            let copy = saved.join(index.to_string());
            if let Some(staged) = self.before.remove(&target) {
                if before != staged.digest {
                    return Err(paths::error_at(&target, "changed after backup capture"));
                }
                durable::rename_new(&staged.copy, &copy)?;
                mode = staged.mode;
            } else {
                let digest = if bundle {
                    content::bundle_copy_checked(&target, &copy)?
                } else {
                    content::copy_checked(&target, &copy)?
                };
                if before != digest {
                    return Err(paths::error_at(&target, "changed during backup capture"));
                }
                mode = paths::info(&target)?.as_ref().and_then(content::mode);
            }
        }
        let action = if bundle {
            Action::Bundle {
                before: before.map(str::to_owned),
                after: after.unwrap_or(journal::REMOVED_BUNDLE).into(),
            }
        } else {
            Action::File {
                before: before.map(str::to_owned),
                after: after.map(str::to_owned),
                mode,
            }
        };
        self.add(Some(transaction), ChangeAction::Journal { index })?;
        let module = self.module_binaries.get(&target).cloned();
        let role = module.as_ref().map(|_| journal::Role::Binary);
        append_step(
            &mut self.locked,
            Step {
                target,
                action,
                owner: self.metadata.owner.clone().expect("recording owner"),
                module,
                role,
                config_generation: None,
            },
        )
    }

    #[cfg(unix)]
    pub(crate) fn prepare_symlink(
        &mut self,
        transaction: &str,
        target: &Path,
        before: Option<PathBuf>,
        after: Option<PathBuf>,
    ) -> Result<(), String> {
        if self.metadata.unbacked {
            return Ok(());
        }
        let path = self.link_path(target)?;
        self.add(
            Some(transaction),
            ChangeAction::Symlink {
                path,
                before,
                after,
            },
        )
    }

    /// The place of a link itself, without following it.
    #[cfg(unix)]
    fn link_path(&self, target: &Path) -> Result<PathBuf, String> {
        let parent = target.parent().ok_or("link has no parent")?;
        let parent = paths::canonical(parent)?;
        let path = parent.join(target.file_name().ok_or("link has no name")?);
        paths::in_domain(&self.root, &path)?;
        Ok(path)
    }

    /// Record the replacement of a module's program at `bin/<program>`, where
    /// either side is a link to the program in an app or the digest of a plain
    /// file. A plain file that comes or goes is a file step like any other, and
    /// the link beside it a link step, so that an older `ck` can read both.
    /// Undoing the two together never leaves the name empty.
    #[cfg(unix)]
    pub(crate) fn prepare_program(
        &mut self,
        transaction: &str,
        target: &Path,
        (link_before, file_before): (Option<PathBuf>, Option<&str>),
        (link_after, file_after): (Option<PathBuf>, Option<&str>),
    ) -> Result<(), String> {
        if self.metadata.unbacked {
            return Ok(());
        }
        let path = self.link_path(target)?;
        let file_before = file_before.filter(|_| link_before.is_none());
        if file_before.is_some() {
            self.prepare_placement(transaction, path.clone(), file_before, None, false)?;
        }
        if link_before.is_some() || link_after.is_some() {
            self.prepare_symlink(transaction, target, link_before, link_after)?;
        }
        if file_after.is_some() {
            // Without this mark a new file would get no copy-free step, but a
            // note that only a file step can undo together with a link.
            self.binaries.insert(path.clone());
            self.prepare_placement(transaction, path, None, file_after, false)?;
        }
        Ok(())
    }

    pub(crate) fn complete_transaction(
        &mut self,
        transaction: &str,
        committed: bool,
        changed: bool,
    ) -> Result<(), String> {
        if self.metadata.unbacked && committed && changed {
            self.metadata.unbacked_committed = true;
        }
        for item in &mut self.metadata.changes {
            if item.transaction.as_deref() == Some(transaction) {
                // Its old version is back but can't use the data. The person
                // still gets the copy with an undo.
                let copy_is_needed = matches!(&item.action, ChangeAction::Snapshot { module, .. }
                    | ChangeAction::AbsentStore { module, .. }
                    if self.metadata.health.contains_key(module));
                if !committed && copy_is_needed {
                    continue;
                }
                item.state = if committed {
                    ChangeState::Done
                } else {
                    ChangeState::Undone
                };
            }
        }
        self.save()
    }

    pub(crate) fn prepare_release_index(
        &mut self,
        transaction: &str,
        root: &Path,
        before: Option<&Path>,
        after: &Path,
    ) -> Result<(), String> {
        if self.metadata.unbacked {
            return Ok(());
        }
        let backup =
            crate::setup::index_publication::backup_pair(root, before, self.locked.directory())?;
        self.add(
            Some(transaction),
            ChangeAction::ReleaseIndex {
                before: before.map(Path::to_owned),
                after: after.to_owned(),
                backup,
            },
        )
    }

    /// The new version of `module` is about to be placed. If the open install
    /// transaction is undone, it hasn't changed the databases, and undoing the
    /// rest of the update must leave them alone.
    pub(crate) fn stores_in_use(&mut self, module: &str) -> Result<(), String> {
        for item in &mut self.metadata.changes {
            if is_store_of(&item.action, module) && item.state != ChangeState::Undone {
                item.state = ChangeState::Done;
                item.transaction = self.metadata.install_transaction.clone();
            }
        }
        self.save()
    }

    /// An unused folder whose name also lets recovery identify an interrupted
    /// refresh without making the unchecked files part of the undo record.
    pub(crate) fn stopped_store_directory(&self, module: &str) -> Result<PathBuf, String> {
        let directory = self.locked.directory();
        let saved = directory.join("saved");
        durable::ensure_dir(directory, &saved)?;
        Ok(saved.join(format!(
            "{REFRESH_PREFIX}{}-{module}",
            self.metadata.changes.len()
        )))
    }

    /// Make space for a stopped copy on a filesystem that could not clone it.
    pub(crate) fn drop_copies(&mut self, module: &str) -> Result<(), String> {
        let dropped = retire_store_changes(&mut self.metadata.changes, module, |_| true);
        self.save()?;
        for index in dropped {
            self.remove_store_copy(index)?;
        }
        Ok(())
    }

    pub(crate) fn damaged_stores(&self, module: &str) -> Option<&BTreeSet<String>> {
        self.metadata.damaged_stores.get(module)
    }

    pub(crate) fn found_damage_after_start(&self, module: &str) -> bool {
        self.metadata
            .damaged_stores_after_start
            .contains_key(module)
    }

    pub(crate) fn note_damage_after_start(
        &mut self,
        module: &str,
        path: String,
    ) -> Result<(), String> {
        self.metadata
            .damaged_stores_after_start
            .entry(module.into())
            .or_default()
            .insert(path);
        self.save()
    }

    /// The module restarted before placement. Do not select any of the raw
    /// copies from that stop if it changes its databases and must stop again.
    pub(crate) fn discard_planned_damage(&mut self, module: &str) -> Result<(), String> {
        let snapshot = self.locked.snapshot();
        let mut discarded = Vec::new();
        for change in &mut self.metadata.changes {
            if let ChangeAction::Snapshot {
                index, module: id, ..
            } = &change.action
            {
                if id == module
                    && change.state == ChangeState::Planned
                    && is_damaged_copy(snapshot, *index)
                {
                    change.state = ChangeState::Undone;
                    discarded.push(*index);
                }
            }
        }
        if !discarded.is_empty() {
            self.save()?;
            for index in discarded {
                self.remove_store_copy(index)?;
            }
        }
        Ok(())
    }

    fn remove_store_copy(&self, index: usize) -> Result<(), String> {
        durable::remove_artifact(
            &self
                .locked
                .directory()
                .join("saved")
                .join(index.to_string()),
        )
    }

    pub(crate) fn store_refresh_notice(&self, module: &str, reason: &str) {
        let first = self
            .metadata
            .changes
            .iter()
            .filter_map(|change| {
                if change.state != ChangeState::Done || !is_store_of(&change.action, module) {
                    return None;
                }
                match change.action {
                    ChangeAction::Snapshot { captured_ms, .. }
                    | ChangeAction::AbsentStore { captured_ms, .. } => Some(captured_ms),
                    _ => None,
                }
            })
            .min();
        let name = crate::setup::Component::module_display_name(module).unwrap_or(module);
        let undo = match first {
            Some(time) => format!(
                "Undo still uses the earlier backup, from {}.",
                super::undo::local_time(time)
            ),
            None => "Undo has no backup of its databases.".into(),
        };
        crate::setup::messages::progress(format!(
            "The newer database backup for {name} was not saved: {reason}. {undo}"
        ));
    }

    pub(crate) fn has_active_store_backup(&self, module: &str) -> bool {
        self.metadata
            .changes
            .iter()
            .any(|change| change.state == ChangeState::Done && is_store_of(&change.action, module))
    }

    /// Publish all the checked copies together. A stop before the metadata save
    /// leaves only the previous copies selected, even if a new journal step is
    /// durable already. A stop after the save cannot select an older copy.
    pub(crate) fn replace_stores(
        &mut self,
        module: &str,
        folder: &Path,
        stage_checked: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        let first = self.metadata.changes.len();
        if let Err(error) = stage_checked(self) {
            // Nothing from this attempt was selected for undo, even if some
            // of its copies were moved to their journal paths before the error.
            for change in &self.metadata.changes[first..] {
                if let ChangeAction::Snapshot { index, .. } = change.action {
                    if let Err(error) = self.remove_store_copy(index) {
                        crate::setup::presentation::log(error);
                    }
                }
            }
            return Err(error);
        }
        let staged = self.metadata.clone();
        let (old, new) = self.metadata.changes.split_at_mut(first);
        let dropped = retire_store_changes(old, module, |index| {
            !is_damaged_copy(self.locked.snapshot(), index)
        });
        for change in new {
            change.state = ChangeState::Done;
            change.transaction = self.metadata.install_transaction.clone();
        }
        if let Some(stores) = self.metadata.native_stores.get_mut(module) {
            stores.folder = folder.to_owned();
        }
        if let Err(error) = self.save() {
            self.metadata = staged;
            return Err(error);
        }
        for index in dropped {
            if let Err(error) = self.remove_store_copy(index) {
                crate::setup::presentation::log(error);
            }
        }
        Ok(())
    }

    /// Stage a checked copy or the raw files of a damaged store, without
    /// selecting it for undo yet.
    pub(crate) fn stage_store(
        &mut self,
        module: &str,
        target: &Path,
        copy: &Path,
        captured_ms: u64,
        floors: Vec<Floor>,
        damaged: bool,
    ) -> Result<(), String> {
        let owner = self.metadata.owner.clone().expect("recording owner");
        let directory = self.locked.directory().to_owned();
        let index = self.locked.snapshot().steps.len() + 1;
        let target = paths::placement(&self.root, target)?;
        let saved = directory.join("saved").join(index.to_string());
        durable::ensure_dir(&directory, &saved)?;
        let step = (|| {
            if !floors.is_empty() {
                durable::rename_new(&copy.with_extension("floors"), &saved.join("floors"))?;
            }
            store_step(target, &saved, owner, module, copy, floors, damaged)
        })();
        let step = step.inspect_err(|_| {
            let _ = self.remove_store_copy(index);
        })?;
        let reservation = self.metadata.changes.len();
        if let Err(error) = self.planned_store(ChangeAction::Snapshot {
            index,
            captured_ms,
            module: module.into(),
        }) {
            self.metadata.changes.truncate(reservation);
            let _ = self.remove_store_copy(index);
            return Err(error);
        }
        append_step(&mut self.locked, step)
    }

    /// Note a copy of a database, or that there is none, before the new version
    /// of its module is placed.
    pub(crate) fn planned_store(&mut self, action: ChangeAction) -> Result<(), String> {
        self.metadata.changes.push(Change {
            transaction: None,
            state: ChangeState::Planned,
            action,
        });
        self.save()
    }

    /// The step of the install transaction that changed `target` was put back
    /// while the rest of the transaction stays.
    pub(crate) fn forget_step(&mut self, transaction: &str, target: &Path) -> Result<(), String> {
        let resolved = paths::placement(&self.root, target).ok();
        let is_target = |path: &Path| path == target || resolved.as_deref() == Some(path);
        for item in &mut self.metadata.changes {
            if item.transaction.as_deref() != Some(transaction) {
                continue;
            }
            let path = match &item.action {
                ChangeAction::Journal { index } => index
                    .checked_sub(1)
                    .and_then(|at| self.locked.snapshot().steps.get(at))
                    .map(|entry| entry.step.target.as_path()),
                ChangeAction::AbsentFile { path, .. } | ChangeAction::Symlink { path, .. } => {
                    Some(path.as_path())
                }
                _ => None,
            };
            if path.is_some_and(is_target) {
                item.state = ChangeState::Undone;
                item.transaction = None;
            }
        }
        self.save()
    }

    /// Get every database of `module` ready to go back, and check the copies. The
    /// module must be stopped. Nothing is changed so far.
    pub(crate) fn ready_data(&self, module: &str) -> Result<Vec<super::revert::Exchange>, String> {
        self.metadata
            .changes
            .iter()
            .enumerate()
            .filter(|(_, change)| {
                is_store_of(&change.action, module) && change.state == ChangeState::Done
            })
            .map(|(at, change)| {
                super::revert::ready_store(
                    &self.root,
                    self.locked.directory(),
                    self.locked.snapshot(),
                    at + 1,
                    &change.action,
                )
            })
            .collect()
    }

    /// Put the databases of `module` back that [`Self::ready_data`] got ready. Its
    /// old program must not have started yet.
    pub(crate) fn exchange_data(
        &mut self,
        module: &str,
        ready: Vec<super::revert::Exchange>,
    ) -> Result<(), String> {
        super::revert::exchange(self.locked.directory(), ready)?;
        for change in &mut self.metadata.changes {
            if is_store_of(&change.action, module) && change.state == ChangeState::Done {
                // The update has changed nothing about this database any more.
                change.state = ChangeState::Undone;
            }
        }
        self.save()
    }

    /// The ownership rows of `transaction` that were noted so far don't count. A
    /// new list of them follows.
    pub(crate) fn forget_inventory(&mut self, transaction: &str) {
        for item in &mut self.metadata.changes {
            if item.transaction.as_deref() == Some(transaction)
                && matches!(item.action, ChangeAction::Inventory { .. })
            {
                item.state = ChangeState::Undone;
                item.transaction = None;
            }
        }
    }

    pub(crate) fn has_armed_store(&self, module: &str) -> Result<bool, String> {
        for change in &self.metadata.changes {
            if let ChangeAction::Snapshot {
                index, module: id, ..
            } = &change.action
            {
                if id == module && change.state == ChangeState::Done {
                    let copy = self
                        .locked
                        .directory()
                        .join("saved")
                        .join(index.to_string())
                        .join("snapshot");
                    if content::file_info(&copy)?.is_some() {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// Notes which modules didn't run or weren't ready before the update.
    pub(crate) fn health_before(
        &mut self,
        down: BTreeSet<String>,
        not_ready: BTreeSet<String>,
    ) -> Result<(), String> {
        self.metadata.down_before = Some(down);
        self.metadata.not_ready_before = not_ready;
        self.save()
    }

    pub(crate) fn latch_failed_reactivation(&mut self, module: &str) -> Result<(), String> {
        use super::update::{Health, Observation};

        let now = id::now_ms();
        let mut sample = Observation::first(Health::Unhealthy, now);
        sample.first_unhealthy_ms = Some(now);
        sample.failing = true;
        sample.data_changed = true;
        self.metadata.health.insert(module.into(), sample);
        self.save()
    }

    pub(crate) fn finish(mut self, now: u64) -> Result<Option<u64>, String> {
        if self
            .metadata
            .changes
            .iter()
            .any(|item| item.transaction.is_some() && item.state == ChangeState::Planned)
        {
            return Err("the update still has a pending install transaction".into());
        }
        if let Some((index, _)) = self.locked.snapshot().unfinished() {
            // The install journal could not have acted before the backup step was written.
            warn(self.locked.append(Record::Done { index })?);
        }
        let mut unused = BTreeSet::new();
        let mut selected = BTreeSet::new();
        for item in &mut self.metadata.changes {
            if item.state == ChangeState::Planned {
                item.state = ChangeState::Undone;
            }
            if item.state == ChangeState::Done {
                if let ChangeAction::Snapshot { index, .. } = item.action {
                    selected.insert(index);
                }
                let module = match &item.action {
                    ChangeAction::Restart { module } | ChangeAction::Snapshot { module, .. } => {
                        Some(module)
                    }
                    ChangeAction::Journal { index } => self
                        .locked
                        .snapshot()
                        .steps
                        .get(index - 1)
                        .and_then(|entry| entry.step.module.as_ref()),
                    _ => None,
                };
                if let Some(module) =
                    module.filter(|module| !self.metadata.modules.contains(module))
                {
                    self.metadata.modules.push(module.clone());
                }
            }
        }
        let saved = self.locked.directory().join("saved");
        if paths::plain_dir(&saved)? {
            let entries = journal::entries(&saved)?;
            for path in &entries {
                if let Some((first, module)) = refresh_directory_name(path) {
                    let promoted = self.metadata.changes.iter().skip(first).any(|change| {
                        change.state == ChangeState::Done && is_store_of(&change.action, module)
                    });
                    if !promoted {
                        self.store_refresh_notice(module, "the update was interrupted");
                    }
                    for (at, change) in self.metadata.changes.iter().enumerate() {
                        if let ChangeAction::Snapshot {
                            index, module: id, ..
                        } = &change.action
                        {
                            if id == module
                                && change.state == ChangeState::Undone
                                && (at >= first || promoted)
                            {
                                unused.insert(*index);
                            }
                        }
                    }
                    // A checked file can be moved before its Step is durable.
                    // The index of that orphan cannot be part of this journal.
                    let written = self.locked.snapshot().steps.len();
                    unused.extend(
                        entries
                            .iter()
                            .filter_map(|path| path.file_name()?.to_str()?.parse::<usize>().ok())
                            .filter(|index| *index > written),
                    );
                    if let Err(error) = durable::remove_artifact(path) {
                        crate::setup::presentation::log(error);
                    }
                    continue;
                }
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".before-"))
                {
                    durable::remove_artifact(path)?;
                }
            }
            for index in unused.difference(&selected) {
                if let Err(error) = self.remove_store_copy(*index) {
                    crate::setup::presentation::log(error);
                }
            }
        }
        // A newer release list alone gives the person nothing to undo. With a record of it, the
        // next undo would restart everything to put back a list, instead of reaching the update
        // before this one.
        if !self.metadata.changes.iter().any(|item| {
            item.state == ChangeState::Done
                && !matches!(item.action, ChangeAction::ReleaseIndex { .. })
        }) {
            let directory = self.locked.directory().to_owned();
            let aside = directory.join("aside");
            if paths::info(&aside)?.is_some() {
                // Data that a rollback took out of the way can be the only copy
                // of what somebody saved during the update. The record closes
                // and stays with it.
                warn(self.locked.append(Record::Kept)?);
                self.metadata.finished_ms = Some(now);
                self.metadata.closed_ms = Some(now);
                self.metadata.close_reason = Some("put-back".into());
                self.save()?;
                durable::remove_artifact(&saved)?;
                crate::setup::presentation::log(format!(
                    "the data from before the rollback is kept in {}",
                    aside.display()
                ));
                return Ok(None);
            }
            let retired =
                directory.with_file_name(format!(".tmp-update-{}", self.locked.snapshot().id));
            drop(self.locked);
            durable::rename_new(&directory, &retired)?;
            durable::remove_artifact(&retired)?;
            return Ok(None);
        }
        #[cfg(feature = "test-support")]
        crate::setup::install_journal::crash_hook("update-record-before-finish");
        self.metadata.finished_ms = Some(now);
        self.save()?;
        Ok(Some(now))
    }
}

fn refresh_directory_name(path: &Path) -> Option<(usize, &str)> {
    let (first, module) = path
        .file_name()?
        .to_str()?
        .strip_prefix(REFRESH_PREFIX)?
        .split_once('-')?;
    Some((first.parse().ok()?, module))
}

fn retire_store_changes(
    changes: &mut [Change],
    module: &str,
    retire_snapshot: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let mut dropped = Vec::new();
    for item in changes
        .iter_mut()
        .filter(|item| is_store_of(&item.action, module) && item.state != ChangeState::Undone)
    {
        if let ChangeAction::Snapshot { index, .. } = item.action {
            if !retire_snapshot(index) {
                continue;
            }
            dropped.push(index);
        }
        item.state = ChangeState::Undone;
        item.transaction = None;
    }
    dropped
}

fn is_damaged_copy(snapshot: &Snapshot, index: usize) -> bool {
    matches!(
        index
            .checked_sub(1)
            .and_then(|at| snapshot.steps.get(at))
            .map(|entry| &entry.step.action),
        Some(Action::Store {
            damaged: Some(_),
            ..
        })
    )
}

fn is_store_of(action: &ChangeAction, module: &str) -> bool {
    matches!(action, ChangeAction::Snapshot { module: id, .. }
        | ChangeAction::AbsentStore { module: id, .. } if id == module)
}

/// Move `copy` of the database at `target` to its place in the update that lies
/// in `directory`. Returns the step to write down.
fn keep_copy(
    root: &Path,
    directory: &Path,
    locked: &Locked,
    owner: Owner,
    module: &str,
    target: &Path,
    copy: &Path,
) -> Result<Step, String> {
    let index = locked.snapshot().steps.len() + 1;
    let target = paths::placement(root, target)?;
    let saved = directory.join("saved").join(index.to_string());
    durable::ensure_dir(directory, &saved)?;
    let floors = capture_store_floors(&target, directory, &saved.join("floors"))?;
    store_step(target, &saved, owner, module, copy, floors, false)
}

pub(crate) fn capture_store_floors(
    target: &Path,
    directory: &Path,
    output: &Path,
) -> Result<Vec<Floor>, String> {
    let tree = target.parent().ok_or("store has no parent directory")?;
    let mut floors = Vec::new();
    for path in content::floor_paths(tree)? {
        let saved_floor = output.join(&path);
        durable::ensure_dir(directory, saved_floor.parent().expect("saved floor parent"))?;
        let sha256 = content::copy_checked(&tree.join(&path), &saved_floor)?;
        floors.push(Floor { path, sha256 });
    }
    Ok(floors)
}

fn store_step(
    target: PathBuf,
    saved: &Path,
    owner: Owner,
    module: &str,
    copy: &Path,
    floors: Vec<Floor>,
    damaged: bool,
) -> Result<Step, String> {
    let digest = content::move_snapshot(copy, &saved.join("snapshot"))
        .map_err(|error| error.message)?
        .ok_or("snapshot and update journal are on different filesystems")?;
    let damaged = if damaged {
        let keep_sidecar = |suffix: &str| {
            let mut source = copy.as_os_str().to_owned();
            source.push(suffix);
            let source = PathBuf::from(source);
            if content::file_info(&source)?.is_none() {
                return Ok(None);
            }
            content::move_snapshot(&source, &saved.join(format!("snapshot{suffix}")))
                .map_err(|error| error.message)?
                .map(Some)
                .ok_or_else(|| {
                    "snapshot sidecar and update journal are on different filesystems".to_owned()
                })
        };
        Some(RawSidecars {
            wal: keep_sidecar("-wal")?,
            journal: keep_sidecar("-journal")?,
        })
    } else {
        None
    };
    Ok(Step {
        target,
        action: Action::Store {
            snapshot_sha256: digest,
            snapshot_transfer: SnapshotTransfer::Moved,
            floors,
            damaged,
        },
        module: Some(module.into()),
        role: None,
        config_generation: None,
        owner,
    })
}

fn append_step(locked: &mut Locked, step: Step) -> Result<(), String> {
    let index = locked.snapshot().steps.len() + 1;
    warn(locked.append(Record::Step {
        step: Box::new(step),
    })?);
    // The legacy mark describes a captured copy. Upgrade execution is tracked
    // in update.json so an older ck can continue to read the journal format.
    warn(locked.append(Record::Done { index })?);
    Ok(())
}

fn warn(warning: Option<String>) {
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
}

thread_local! {
    static RECORDING: RefCell<Option<Recording>> = const { RefCell::new(None) };
}

/// Scope the hook to synchronous, locked upgrade work. Setup transactions and
/// their recovery do not capture copies unless invoked inside this scope.
pub(crate) fn record_during<T>(recording: Recording, f: impl FnOnce() -> T) -> (T, Recording) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            RECORDING.with(|slot| {
                slot.take();
            });
        }
    }
    RECORDING.with(|slot| assert!(slot.replace(Some(recording)).is_none()));
    let _reset = Reset;
    let result = f();
    (
        result,
        RECORDING.with(|slot| slot.take().expect("recording scope")),
    )
}

pub(crate) fn record(f: impl FnOnce(&mut Recording) -> Result<(), String>) -> Result<(), String> {
    RECORDING.with(|slot| slot.borrow_mut().as_mut().map_or(Ok(()), f))
}

fn settings_stamp(path: &Path) -> Result<Option<(String, Option<u32>)>, String> {
    let Some(info) = content::file_info(path)? else {
        return Ok(None);
    };
    Ok(content::file_digest(path)?.map(|digest| (digest, content::mode(&info))))
}

/// Attribute a settings edit to the operation that made it, not to another
/// operation that happened to plan a write to the same file.
pub(crate) fn named_settings_change<T>(
    name: &str,
    part: Option<&'static str>,
    apply: impl FnOnce() -> T,
) -> T {
    let path = RECORDING.with(|slot| {
        slot.borrow()
            .as_ref()?
            .settings
            .as_ref()
            .map(|settings| settings.path.clone())
    });
    let Some(path) = path else {
        return apply();
    };
    let before = settings_stamp(&path);
    let result = apply();
    if !matches!((before, settings_stamp(&path)), (Ok(before), Ok(after)) if before == after) {
        RECORDING.with(|slot| {
            if let Some(settings) = slot.borrow_mut().as_mut().and_then(|r| r.settings.as_mut()) {
                settings.names.insert(name.into(), part);
            }
        });
    }
    result
}

/// Run `f` without adding its changes to the update being recorded, for work
/// that undoing the update handles on its own.
pub(crate) fn unrecorded<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Recording>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RECORDING.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(RECORDING.with(|slot| slot.borrow_mut().take()));
    f()
}

pub(crate) fn backup_file_bytes(path: &Path) -> Result<u64, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => content::tree_size(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(paths::error_at(path, error)),
    }
}

/// An id for an update that begins now, and the folder it will have. Two updates
/// in one second can draw the same suffix. That's no reason to fail one of them,
/// so draw again.
fn free_id(
    root: &Path,
    now: u64,
    mut draw: impl FnMut() -> u16,
) -> Result<(String, PathBuf), String> {
    for _ in 0..=u16::MAX {
        let id = id::candidate(now, draw());
        let folder = journal::dir(root, &id)?;
        if paths::info(&folder)?.is_none() {
            return Ok((id, folder));
        }
    }
    Err("could not reserve an update id; rerun ck upgrade".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_that_is_taken_is_drawn_again() {
        let scratch = cortexkit_test_support::ScratchDir::new("update-id");
        let taken = journal::dir(scratch.path(), &id::candidate(1_000, 7)).unwrap();
        std::fs::create_dir_all(&taken).unwrap();
        let mut suffixes = [7, 7, 8].into_iter();
        let (id, folder) = free_id(scratch.path(), 1_000, || suffixes.next().unwrap()).unwrap();
        assert_eq!(id, id::candidate(1_000, 8));
        assert_eq!(folder, journal::dir(scratch.path(), &id).unwrap());
    }
}
