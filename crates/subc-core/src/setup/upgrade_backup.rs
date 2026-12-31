use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Local};
use serde_json::Value;

use super::{
    inventory::Inventory,
    listed_formats,
    model::Component,
    release_index::{ReleaseIndex, ReleaseIndexStores},
    release_stores::{installed_named_formats, NamedFormats},
    store_snapshot,
    synapse::{cuda_bundle, nvidia_driver},
    update_run::UpdateRun,
    upgrade::{self, ManagedUpgradeTarget},
    PlanOutcome, UpgradeOperation, UpgradePlan,
};
use crate::window::{
    journal::{durable, id, Floor},
    update::{ChangeAction, NativeStores, StoreAnchor},
    upgrade_recording::{self, backup_file_bytes, UpdateSet},
    Windows,
};

const RESERVE: u64 = 1024 * 1024 * 1024;

#[path = "upgrade/backup_progress.rs"]
pub(crate) mod progress;
#[cfg(test)]
mod tests;
use progress::{BackupProgress, FileProgress, Reporter};

struct File {
    bundle: bool,
    binary: bool,
    module: Option<String>,
    component: Option<Component>,
    bytes: u64,
}

/// What an update does to the databases of a module, from the formats that the
/// installation and the release list name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DataChange {
    /// The new version uses every database as the old one left it.
    Same,
    /// A backup has a copy of everything that changes.
    InBackup,
    /// Not everything is known, or it has no copy.
    Unknown,
}

pub struct UpgradeBackupPlan {
    root: PathBuf,
    files: BTreeMap<PathBuf, File>,
    stores: Vec<(String, store_snapshot::StorePlan)>,
    store_probes: BTreeMap<String, StoreProbes>,
    helpers_before_stores: BTreeSet<String>,
    native_stores: BTreeMap<String, NativeStores>,
    data_changes: BTreeMap<String, DataChange>,
    capture_error: Option<String>,
    names: BTreeSet<String>,
    parts: BTreeSet<&'static str>,
    settings: Option<SettingsPlan>,
    pub bytes: u64,
    /// The size of a new version of the desktop app that is kept until the app
    /// is closed. It isn't part of the backup but needs space too.
    kept_app_bytes: u64,
    /// What a new program for NVIDIA cards takes while it is installed. Every
    /// other program fits into the space that stays free anyway.
    nvidia_part_bytes: u64,
}

struct SettingsPlan {
    path: PathBuf,
    names: BTreeMap<String, Option<&'static str>>,
}

#[derive(Debug)]
pub struct BackupExecution<T> {
    pub result: T,
    pub recorded: bool,
    pub finished_ms: Option<u64>,
    /// The id under which `ck upgrade --undo` finds this update.
    pub update_id: Option<String>,
}

impl UpgradeBackupPlan {
    pub fn changes_install(&self) -> bool {
        !self.files.is_empty()
    }

    pub fn fits(&self) -> bool {
        fits(self.free_bytes(), self.minimum_needed_bytes())
    }

    /// The free space on the disk that takes the backup, if the system says it.
    pub fn free_bytes(&self) -> Option<u64> {
        free_bytes(&self.root)
    }

    /// What the update does to the databases of each module that it replaces.
    /// Without a backup there is no copy of anything.
    pub(super) fn data_changes(&self, backup: bool) -> BTreeMap<String, DataChange> {
        let mut changes = self.data_changes.clone();
        for change in changes.values_mut() {
            if *change == DataChange::InBackup && !backup {
                *change = DataChange::Unknown;
            }
        }
        changes
    }

    /// The databases that are copied once more when their module has stopped: the
    /// copy of the backup lacks whatever the module saves until then.
    pub(super) fn final_copies(&self, backup: bool) -> BTreeMap<String, store_snapshot::StorePlan> {
        self.stores
            .iter()
            .filter(|(_, plan)| backup && plan.changes_a_format())
            .cloned()
            .collect()
    }

    pub(super) fn helpers_before_stores(&self) -> BTreeSet<String> {
        self.helpers_before_stores.clone()
    }

    pub(super) fn store_probes(&self, backup: bool) -> BTreeMap<String, StoreProbes> {
        let mut probes = self.store_probes.clone();
        if !backup {
            for probe in probes.values_mut() {
                probe.include_all();
            }
        }
        probes
    }

    /// Why the files or databases to back up couldn't be read.
    pub(super) fn capture_error(&self) -> Option<&str> {
        self.capture_error.as_deref()
    }

    /// The space that the upgrade needs besides what has to stay free.
    pub fn needed_bytes(&self) -> u64 {
        let overlap = self
            .stores
            .iter()
            .filter(|(module, _)| !self.helpers_before_stores.contains(module))
            .map(|(_, plan)| plan.backup_bytes)
            .max()
            .unwrap_or(0);
        let minimum = self.minimum_needed_bytes();
        let peak = minimum.saturating_add(overlap);
        // A non-cloning filesystem may need both copies of a part at once.
        // If both copies wouldn't fit, the update can make room by deleting
        // the earlier copy before copying again.
        if fits(self.free_bytes(), peak) {
            peak
        } else {
            minimum
        }
    }

    fn minimum_needed_bytes(&self) -> u64 {
        self.bytes
            .saturating_add(self.kept_app_bytes)
            .saturating_add(self.nvidia_part_bytes)
    }

    pub fn protection(&self, connection: Option<&Path>) -> Result<(), String> {
        #[cfg(feature = "test-support")]
        if let Some(value) = std::env::var_os("CK_TEST_UPGRADE_PROTECTION") {
            return if value == "unstamped" {
                Ok(())
            } else {
                Err("configuration is protected".into())
            };
        }
        self.windows(connection)?.backup_protection()
    }

    pub fn open_update_count(&self, connection: Option<&Path>) -> Result<usize, String> {
        match self.windows(connection) {
            Ok(windows) => {
                let updates = windows.open_upgrade_updates()?;
                upgrade_recording::require_idle(&updates)?;
                Ok(updates.len())
            }
            Err(_) if !self.root.exists() => Ok(0),
            Err(error) => Err(error),
        }
    }

    /// The same check for a review, which finds out as well whether the next run
    /// first has to complete the record of an update that stopped between two
    /// parts.
    pub(super) fn check_open_updates(&self, connection: Option<&Path>) -> Result<bool, String> {
        let updates = match self.windows(connection) {
            Ok(windows) => windows.open_upgrade_updates()?,
            Err(_) if !self.root.exists() => return Ok(false),
            Err(error) => return Err(error),
        };
        let (halfway, others): (Vec<_>, Vec<_>) = updates
            .into_iter()
            .filter(|update| !upgrade_recording::stopped_without_backup(update))
            .partition(upgrade_recording::stopped_halfway);
        upgrade_recording::require_idle(&others)?;
        Ok(!halfway.is_empty())
    }

    pub fn apply<T>(
        &self,
        connection: Option<&Path>,
        backup: bool,
        apply: impl FnOnce() -> T,
    ) -> Result<BackupExecution<T>, String> {
        self.apply_for_run(connection, backup, None, apply)
    }

    #[doc(hidden)]
    pub fn apply_for_run<T>(
        &self,
        connection: Option<&Path>,
        backup: bool,
        run: Option<&UpdateRun>,
        apply: impl FnOnce() -> T,
    ) -> Result<BackupExecution<T>, String> {
        self.apply_with_progress(connection, backup, run, |_| {}, apply)
    }

    #[doc(hidden)]
    pub fn apply_with_progress<T>(
        &self,
        connection: Option<&Path>,
        backup: bool,
        run: Option<&UpdateRun>,
        output: impl FnMut(BackupProgress) + Send,
        apply: impl FnOnce() -> T,
    ) -> Result<BackupExecution<T>, String> {
        if !self.changes_install() {
            if let Some(run) = run {
                run.before_change()?;
                super::first_app::discard_for_run(&self.root, run)?;
            }
            return Ok(BackupExecution {
                result: apply(),
                recorded: false,
                finished_ms: None,
                update_id: None,
            });
        }
        let stores = self.stores.iter().enumerate().filter(|(_, (module, _))| {
            // These stores must not even be copied until the supervisor has
            // proved that the programs started by the module have ended.
            !self.helpers_before_stores.contains(module)
        });
        let progress = backup.then(|| {
            let total = self
                .files
                .values()
                .map(|file| file.bytes)
                .chain(stores.clone().map(|(_, (_, store))| store.backup_bytes))
                .fold(0_u64, u64::saturating_add);
            let component = self
                .files
                .values()
                .find_map(|file| (file.bytes > 0).then_some(file.component).flatten())
                .or_else(|| {
                    stores.clone().find_map(|(_, (module, store))| {
                        (store.backup_bytes > 0)
                            .then(|| progress::component_for_module(module))
                            .flatten()
                    })
                });
            Reporter::new(total, component, run, output)
        });
        let set = self.windows(connection)?.lock_updates()?;
        if let Some(error) = self.capture_error.as_ref().filter(|_| backup) {
            return Err(error.clone());
        }
        let now = now_ms();
        let time = local_time(now, "%H:%M");
        let planned_settings = self.settings.iter().flat_map(|settings| &settings.names);
        let mut stage = set.stage(self.title(planned_settings.clone(), &time), now)?;
        stage.parts(self.parts_with_settings(planned_settings));
        if !backup {
            stage.without_backup();
        } else {
            stage.native_stores(self.native_stores.clone());
            if self.parts.contains("cerebellum") {
                if let Err(error) =
                    super::upgrade_chrome::save_for_undo(&self.root, stage.directory())
                {
                    tracing::debug!(%error, "could not keep the earlier Chrome extension with the update");
                }
            }
        }
        for (path, file) in self.files.iter().filter(|_| backup) {
            if path.is_symlink() && !file.binary {
                continue;
            }
            let item = progress
                .as_ref()
                .map(|progress| progress.item(file.component, file.bytes));
            stage.capture_file_for_run(path, file.bundle, file.binary, run, item.as_ref())?;
            if let Some(item) = item {
                item.complete();
            }
            if let Some(module) = &file.module {
                stage.module_binary(path, module)?;
            }
        }
        for (index, (module, plan)) in stores.filter(|_| backup) {
            let directory = stage.directory().join(format!("store-{index}"));
            let item = progress.as_ref().map(|progress| {
                progress.item(progress::component_for_module(module), plan.backup_bytes)
            });
            let capture = FileProgress::watch(item.as_ref(), &directory, || {
                plan.capture_for_run(&directory, run)
            })?;
            if let Some(item) = item {
                item.complete();
            }
            for store in &capture.stores {
                if let Some(path) = &store.snapshot {
                    stage.snapshot(module, store.target.clone(), path, store.captured_ms)?;
                } else {
                    stage.absent_store(
                        module,
                        plan.data_folder().to_owned(),
                        store.relative.clone(),
                        store.captured_ms,
                        StoreAnchor::capture(&store.target)?,
                    );
                }
            }
            stage.damaged_stores(module, capture.damaged.clone());
        }
        if let Some(run) = run {
            // Until this point the backup lives in a private staging directory.
            // Publishing it creates the update's undo record.
            run.before_change()?;
            super::first_app::discard_for_run(&self.root, run)?;
        }
        let track_settings = self
            .settings
            .as_ref()
            .filter(|s| backup && !s.path.is_symlink());
        if let Some(settings) = track_settings {
            stage.track_settings(&settings.path)?;
        }
        let recording = stage.publish()?;
        if let Some(progress) = progress {
            progress.complete();
        }
        let (result, mut recording) = upgrade_recording::record_during(recording, apply);
        let update_id = recording.id().to_owned();
        let pending =
            super::install_journal::Journal::exists(&self.root.join("installer-manifest.json"))?;
        let finished_ms = if pending {
            None
        } else {
            if track_settings.is_some() {
                let changed = recording.finish_settings();
                recording.describe(
                    self.title(changed.iter(), &time),
                    self.parts_with_settings(changed.iter()),
                );
            }
            set.finish(recording, now_ms())?
        };
        Ok(BackupExecution {
            result,
            recorded: backup && (pending || finished_ms.is_some()),
            finished_ms,
            update_id: finished_ms.map(|_| update_id),
        })
    }

    fn windows(&self, connection: Option<&Path>) -> Result<Windows, String> {
        Windows::at(&self.root, connection).map_err(|error| error.message)
    }

    fn title<'a>(
        &self,
        settings: impl Iterator<Item = (&'a String, &'a Option<&'static str>)>,
        time: &str,
    ) -> String {
        let names = self.names.iter().chain(settings.map(|(name, _)| name));
        title(&names.cloned().collect(), time)
    }

    fn parts_with_settings<'a>(
        &self,
        settings: impl Iterator<Item = (&'a String, &'a Option<&'static str>)>,
    ) -> Vec<String> {
        let mut parts = self.parts.clone();
        parts.extend(settings.filter_map(|(_, part)| *part));
        parts.into_iter().map(str::to_owned).collect()
    }
}

#[derive(Clone, Debug)]
pub(super) struct StoreProbes {
    all: BTreeSet<String>,
    pub(super) uncopied: BTreeSet<String>,
}

impl StoreProbes {
    pub(super) fn include_all(&mut self) {
        self.uncopied.clone_from(&self.all);
    }
}

#[derive(Debug)]
pub(super) struct StoppedRefresh {
    staging: PathBuf,
    stores: Option<store_snapshot::RefreshCopies>,
    floors: Vec<Vec<Floor>>,
}

impl StoppedRefresh {
    fn new(recording: &upgrade_recording::Recording, module: &str) -> Result<Self, String> {
        let staging =
            store_snapshot::canonical_store_file(&recording.stopped_store_directory(module)?)?;
        subc_os::create_private_directory_exclusive(&staging)
            .map_err(|error| format!("{}: {error}", staging.display()))?;
        let refresh = Self {
            staging,
            stores: None,
            floors: Vec::new(),
        };
        // Recovery needs to see this directory even if the command is cut off
        // right after it makes room by retiring the earlier backup.
        durable::parent(&refresh.staging)?;
        Ok(refresh)
    }

    fn prepare(&mut self, capture: store_snapshot::RefreshCopies) -> Result<(), String> {
        for store in &capture.capture.stores {
            self.floors.push(match &store.snapshot {
                Some(copy) => upgrade_recording::capture_store_floors(
                    &store.target,
                    &self.staging,
                    &copy.with_extension("floors"),
                )?,
                None => Vec::new(),
            });
        }
        self.stores = Some(capture);
        Ok(())
    }

    fn stage_damage(
        &mut self,
        recording: &mut upgrade_recording::Recording,
        module: &str,
    ) -> Result<(), String> {
        let stores = self.stores.as_ref().expect("capture completed");
        for (store, floors) in stores.capture.stores.iter().zip(&mut self.floors) {
            if let Some(copy) = store.snapshot.as_ref().filter(|_| store.damaged) {
                recording.stage_store(
                    module,
                    &store.target,
                    copy,
                    store.captured_ms,
                    std::mem::take(floors),
                    true,
                )?;
            }
        }
        Ok(())
    }

    fn publish(
        &mut self,
        recording: &mut upgrade_recording::Recording,
        module: &str,
    ) -> Result<(), String> {
        let stores = self
            .stores
            .as_ref()
            .expect("capture completed before promotion");
        let floors = std::mem::take(&mut self.floors);
        recording.replace_stores(module, &stores.folder, |recording| {
            for ((store, anchor), floors) in
                stores.capture.stores.iter().zip(&stores.absent).zip(floors)
            {
                match &store.snapshot {
                    Some(_) if store.damaged => (),
                    Some(copy) => recording.stage_store(
                        module,
                        &store.target,
                        copy,
                        store.captured_ms,
                        floors,
                        false,
                    )?,
                    None => recording.planned_store(ChangeAction::AbsentStore {
                        module: module.into(),
                        data_folder: stores.folder.clone(),
                        relative: store.relative.clone(),
                        captured_ms: store.captured_ms,
                        anchor: anchor.clone(),
                    })?,
                }
            }
            Ok(())
        })
    }
}

impl Drop for StoppedRefresh {
    fn drop(&mut self) {
        // Release the inner staging directory before removing its parent.
        drop(self.stores.take());
        let _ = durable::remove_artifact(&self.staging);
    }
}

/// Copy the files, not the contents through SQLite. The caller has proved that
/// the old program and any writers it launched have stopped.
pub(super) fn capture_stopped_stores(
    module: &str,
    plan: &store_snapshot::StorePlan,
    helpers: bool,
) -> Result<Option<StoppedRefresh>, String> {
    let mut pending = None;
    upgrade_recording::record(|recording| {
        let mut refresh = StoppedRefresh::new(recording, module)?;
        let files = refresh.staging.join("files");
        let damaged = recording
            .damaged_stores(module)
            .cloned()
            .unwrap_or_default();
        let capture = plan.capture_stopped(&files, &damaged, |bytes| {
            helpers || fits(free_bytes(&refresh.staging), bytes)
        })?;
        let capture = match capture {
            Some(capture) => capture,
            None => {
                recording.drop_copies(module)?;
                plan.capture_stopped(&files, &damaged, |_| true)?
                    .expect("ordinary copy allowed")
            }
        };
        refresh.prepare(capture)?;
        // A cut-off after placing the new program must leave the raw copy for
        // undo. Unlike the other stopped copies, it needs no SQLite check.
        refresh.stage_damage(recording, module)?;
        pending = Some(refresh);
        Ok(())
    })?;
    Ok(pending)
}

/// If the supervisor cannot observe this module, a SQLite snapshot is the
/// only safe way to refresh its backup. Nobody was stopped for this copy.
pub(super) fn refresh_stores_with_sqlite(
    module: &str,
    plan: &store_snapshot::StorePlan,
) -> Result<bool, String> {
    let mut copied = true;
    upgrade_recording::record(|recording| {
        if recording.damaged_stores(module).is_some() {
            copied = false;
            return Ok(());
        }
        let mut refresh = StoppedRefresh::new(recording, module)?;
        if !fits(free_bytes(&refresh.staging), plan.backup_bytes) {
            recording.drop_copies(module)?;
        }
        let capture = plan.capture_checked(&refresh.staging.join("files"))?;
        if !capture.capture.damaged.is_empty() {
            copied = false;
            return Ok(());
        }
        refresh.prepare(capture)?;
        refresh.publish(recording, module)
    })?;
    Ok(copied)
}

/// Finish a copy in its private directory, after asking the new program to
/// start. An error here cannot undo a running update.
pub(super) fn finish_stopped_stores(module: &str, mut refresh: StoppedRefresh) -> bool {
    let mut has_backup = false;
    let checked = refresh
        .stores
        .as_ref()
        .expect("raw capture completed")
        .check();
    let recorded = upgrade_recording::record(|recording| {
        if let Err(error) = checked.and_then(|()| refresh.publish(recording, module)) {
            super::messages::log_only(error);
            recording.store_refresh_notice(module, "the newer copy couldn't be checked and kept");
        }
        has_backup = recording.has_active_store_backup(module);
        Ok(())
    });
    debug_assert!(recorded.is_ok());
    has_backup
}

pub fn with_upgrade_output<T>(json: bool, apply: impl FnOnce() -> T) -> T {
    if !json {
        return apply();
    }
    let (result, notices) = super::messages::keep(apply);
    for message in notices {
        eprintln!("{message}");
    }
    result
}

fn fits(free: Option<u64>, bytes: u64) -> bool {
    free.and_then(|free| free.checked_sub(bytes))
        .is_some_and(|left| left >= RESERVE)
}

fn free_bytes(path: &Path) -> Option<u64> {
    #[cfg(feature = "test-support")]
    if let Some(value) = std::env::var_os("CK_TEST_UPGRADE_FREE_BYTES") {
        return value.to_str().and_then(|text| text.parse().ok());
    }
    subc_os::host::disk_space(path).map(|space| space.free_bytes)
}

pub(super) fn recover(
    root: &Path,
    recover: impl FnOnce() -> Result<(), String>,
) -> Result<Option<Option<u64>>, String> {
    let active = super::install_journal::Journal::active_id(&root.join("installer-manifest.json"))?;
    if !root.join("windows").exists() {
        return recover().map(|()| None);
    }
    let windows = Windows::at(root, None).map_err(|error| error.message)?;
    let set: UpdateSet = windows.lock_updates()?;
    let Some(active) = active else {
        set.finish_unbacked_after_recovery(now_ms())?;
        return recover().map(|()| None);
    };
    let Some(recording) = set.resume(&active)? else {
        return recover().map(|()| None);
    };
    let (result, recording) = upgrade_recording::record_during(recording, recover);
    result?;
    set.finish(recording, now_ms()).map(Some)
}

/// A new run that will recover an earlier one cannot promise an unchanged
/// installation. Look without taking the locks or writing any recovery files.
pub(super) fn recovery_pending(root: &Path) -> Result<bool, String> {
    if super::install_journal::Journal::exists(&root.join("installer-manifest.json"))? {
        return Ok(true);
    }
    if !root.join("windows").exists() {
        return Ok(false);
    }
    let updates = Windows::at(root, None)
        .map_err(|error| error.message)?
        .open_upgrade_updates()?;
    Ok(updates.iter().any(|update| {
        upgrade_recording::stopped_halfway(update)
            || upgrade_recording::stopped_without_backup(update)
    }))
}

/// Complete the record of an update that stopped between two parts. The caller
/// holds the install lock and has dealt with every install journal.
pub(super) fn finish_stopped_halfway(root: &Path) -> Result<bool, String> {
    let journal = super::install_journal::Journal::exists(&root.join("installer-manifest.json"))?;
    if journal || !root.join("windows").exists() {
        return Ok(false);
    }
    Windows::at(root, None)
        .map_err(|error| error.message)?
        .lock_updates()?
        .finish_stopped_halfway(now_ms())
}

pub(super) fn now_ms() -> u64 {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var("CK_TEST_UPGRADE_NOW_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return ms;
    }
    id::now_ms()
}

pub fn plan_backup(
    plan: &UpgradePlan,
    discovered: &[ManagedUpgradeTarget],
    index: &ReleaseIndex,
    connection: Option<&Path>,
    check: bool,
) -> Result<UpgradeBackupPlan, String> {
    let root = upgrade::load_current_inventory_root()?;
    let inventory = upgrade::load_current_inventory()?;
    plan_backup_at(root, &inventory, plan, discovered, index, connection, check)
}

pub(super) fn plan_backup_at(
    root: PathBuf,
    inventory: &Inventory,
    plan: &UpgradePlan,
    discovered: &[ManagedUpgradeTarget],
    index: &ReleaseIndex,
    connection: Option<&Path>,
    check: bool,
) -> Result<UpgradeBackupPlan, String> {
    let config = upgrade::upgrade_config_path(inventory);
    let mut backup = UpgradeBackupPlan {
        root,
        files: BTreeMap::new(),
        stores: Vec::new(),
        store_probes: BTreeMap::new(),
        helpers_before_stores: BTreeSet::new(),
        native_stores: BTreeMap::new(),
        data_changes: BTreeMap::new(),
        bytes: 0,
        kept_app_bytes: 0,
        nvidia_part_bytes: 0,
        names: BTreeSet::new(),
        parts: BTreeSet::new(),
        settings: None,
        capture_error: None,
    };
    let mut sized_stores = BTreeSet::new();
    let platform = super::components::host_alpha_target();
    for found in discovered {
        let target = found.target;
        if target.component == super::model::Component::AlfonsoDesktop {
            // Its files stay as they are. Undo has nothing to put back.
            if plan
                .operations
                .contains(&UpgradeOperation::KeepApp { target })
            {
                backup.kept_app_bytes = index
                    .components
                    .get(target.component.label())
                    .and_then(|entry| entry.assets.get(platform.label())?.get(target.label()))
                    .map_or(0, |asset| asset.bytes);
            }
            continue;
        }
        let replaced = plan.operations.iter().any(|operation| match operation {
            UpgradeOperation::ReplaceDestination { target: candidate } => *candidate == target,
            UpgradeOperation::InstallLocalMcp { .. } => target.is_local_mcp(),
            _ => false,
        });
        let available = check && plan.outcomes.iter().any(|outcome| matches!(outcome, PlanOutcome::UpgradeAvailable { target: candidate, .. } if *candidate == target));
        if !replaced && !available {
            continue;
        }
        backup.name_part(target.component);
        backup.plan_binary(found, platform)?;
        backup.file_for(
            super::release_notices::path(&backup.root, target.component, target.label())?,
            false,
            false,
            Some(target.component),
        );
        if target.component == super::model::Component::Synapse {
            backup.plan_nvidia_part(found, inventory, index, platform);
        }
        if target.is_local_mcp() {
            // The adapter keeps no stores, and its settings entry may be added.
            backup.file(config.clone(), false, false);
            continue;
        }
        if target.is_self_replacing() {
            backup.file(super::ckni::link_path(&found.destination), false, false);
        }
        if let Some(module) = target.component.module_id() {
            if sized_stores.insert(module) {
                let primary = discovered.iter().find(|candidate| {
                    candidate.target.component == target.component
                        && candidate.target.module_id() == Some(module)
                });
                if let Err(error) =
                    backup.plan_module_stores(index, inventory, found, primary, &config, module)
                {
                    backup.capture_error.get_or_insert(error);
                }
            }
        }
    }
    let mut settings_names = BTreeMap::new();
    for operation in &plan.operations {
        match operation {
            UpgradeOperation::ConfigureMessageHub { target } => {
                if let Some(found) = discovered.iter().find(|found| found.target == *target) {
                    let home = super::daemon_bundle::binary_home(&found.destination)?;
                    let connection = connection
                        .map(Path::to_owned)
                        .unwrap_or_else(subc_daemon::bootstrap::connection_file_path);
                    if super::message_plane::plan_hub(&config, &home, &backup.root, &connection)?
                        .is_some()
                    {
                        settings_names.insert("settings".into(), None);
                        backup.file(config.clone(), false, false);
                    }
                }
            }
            UpgradeOperation::AddRegistrationChannel { target } => {
                settings_names.insert(
                    target.component.person_name().into(),
                    Some(target.component.label()),
                );
                backup.file(config.clone(), false, false);
            }
            UpgradeOperation::ConfigureMessageBus { .. } => {
                if super::bus::may_write_config(inventory, &backup.root.join("nats"), &config)? {
                    settings_names.insert("message bus".into(), None);
                    backup.file(config.clone(), false, false);
                }
            }
            UpgradeOperation::RefreshPlexusCatalog { .. } => {
                backup.name_part(Component::Plexus);
                backup.file_for(
                    super::plexus_catalog::path(&backup.root),
                    true,
                    false,
                    Some(Component::Plexus),
                );
                backup.file_for(
                    super::release_notices::path(
                        &backup.root,
                        super::model::Component::Plexus,
                        super::plexus_catalog::ASSET,
                    )?,
                    false,
                    false,
                    Some(Component::Plexus),
                );
            }
            UpgradeOperation::RestartDaemonViaServiceManager { .. } => {
                let platform = super::runtime::RuntimePlatform::current();
                let paths = super::runtime::session_runtime_paths(
                    platform,
                    &backup.root.join("bin"),
                    &super::user_home()?,
                )?;
                backup.file_for(
                    paths.definition.clone(),
                    false,
                    false,
                    Some(Component::Core),
                );
                #[cfg(unix)]
                if platform == super::runtime::RuntimePlatform::Linux {
                    if let Some(old) =
                        super::systemd_unit::recorded_elsewhere(&paths.definition, inventory)
                    {
                        backup.file_for(old, false, false, Some(Component::Core));
                    }
                }
                backup.file(config.clone(), false, false);
            }
            _ => {}
        }
    }
    if backup
        .files
        .get(&config)
        .is_some_and(|file| !file.binary && !file.bundle)
    {
        backup.settings = Some(SettingsPlan {
            path: config,
            names: settings_names,
        });
    }
    for (path, file) in &mut backup.files {
        match backup_file_bytes(path) {
            Ok(bytes) => {
                file.bytes = bytes;
                backup.bytes = backup.bytes.saturating_add(bytes);
            }
            Err(error) => {
                backup.capture_error.get_or_insert(error);
            }
        }
    }
    Ok(backup)
}

impl UpgradeBackupPlan {
    fn name_part(&mut self, component: Component) {
        self.names.insert(component.person_name().into());
        self.parts.insert(component.label());
    }

    fn plan_binary(
        &mut self,
        found: &ManagedUpgradeTarget,
        platform: super::model::AlphaTarget,
    ) -> Result<(), String> {
        if let Some(kind) = super::app_bundle::AppBundle::for_release(platform, found.target.binary)
        {
            let new = if found.target.is_daemon() {
                kind.destination(&super::daemon_bundle::binary_home(&found.destination)?)
            } else {
                found.destination.clone()
            };
            let bundle = kind
                .containing_bundle(&new)
                .ok_or("executable is not in its managed app bundle")?;
            self.file_for(bundle.to_owned(), true, true, Some(found.target.component));
            if new == found.destination {
                return Ok(());
            }
        }
        // The link says only which app it leads to. The app is what is replaced.
        let binary = match super::app_bundle::linked_app(&found.destination) {
            Some(installed) => installed.bundle,
            None => found.destination.clone(),
        };
        let bundle = binary != found.destination;
        self.file_for(binary.clone(), bundle, true, Some(found.target.component));
        self.files.get_mut(&binary).expect("planned binary").module =
            if found.target.is_local_mcp() {
                found.target.module_id()
            } else {
                found.target.component.module_id()
            }
            .map(str::to_owned);
        Ok(())
    }

    /// The engine's program for NVIDIA cards has side files of hundreds of
    /// megabytes. They change with it, or go when the engine is replaced on a
    /// computer without the driver.
    fn plan_nvidia_part(
        &mut self,
        found: &ManagedUpgradeTarget,
        inventory: &Inventory,
        index: &ReleaseIndex,
        platform: super::model::AlphaTarget,
    ) {
        let target = found.target;
        let worker = cuda_bundle::is_worker(target.component, target.binary);
        if worker {
            let archive = index
                .components
                .get(target.component.label())
                .and_then(|entry| entry.assets.get(platform.label())?.get(target.label()))
                .map_or(0, |asset| asset.bytes);
            // Beside the unpacked files lies first the download and then,
            // without it, their placed copies.
            self.nvidia_part_bytes = cuda_bundle::UNPACKED_BYTES
                .saturating_add(archive.max(cuda_bundle::UNPACKED_BYTES));
        } else if target.module_id().is_none() || nvidia_driver::present() {
            return;
        }
        let Some(home) = found.destination.parent() else {
            return;
        };
        // Files that aren't known stay as they are, so they need no backup.
        let files = cuda_bundle::installed_files(home, platform, inventory).unwrap_or_default();
        if files.is_empty() {
            return;
        }
        for path in files {
            self.file_for(path, false, false, Some(target.component));
        }
        if let Ok(notices) =
            super::release_notices::path(&self.root, target.component, cuda_bundle::WORKER)
        {
            self.file_for(notices, false, false, Some(target.component));
        }
    }

    fn file(&mut self, path: PathBuf, bundle: bool, binary: bool) {
        self.file_for(path, bundle, binary, None);
    }

    fn file_for(
        &mut self,
        path: PathBuf,
        bundle: bool,
        binary: bool,
        component: Option<Component>,
    ) {
        self.files.entry(path).or_insert(File {
            bundle,
            binary,
            module: None,
            component,
            bytes: 0,
        });
    }

    /// What the kept lists say about an installed program whose `row` was written
    /// before rows named their formats.
    fn listed_formats(&self, row: &Value) -> Option<NamedFormats> {
        let is = |field: &str, listed: Option<&str>| {
            listed.is_some() && row.get(field).and_then(Value::as_str) == listed
        };
        let lists = self.root.join("release-index");
        listed_formats::of_program(&lists, &[&lists], |_, asset| {
            is("archive_sha256", Some(&asset.sha256))
                || is("sha256", asset.executable_sha256.as_deref())
        })
    }

    fn plan_module_stores(
        &mut self,
        index: &ReleaseIndex,
        inventory: &Inventory,
        found: &ManagedUpgradeTarget,
        primary: Option<&ManagedUpgradeTarget>,
        config: &Path,
        module: &str,
    ) -> Result<(), String> {
        let mut rows = primary.into_iter().chain([found]).filter_map(|asset| {
            super::components::OWNED_BINARY_KINDS
                .into_iter()
                .find_map(|kind| inventory.entry_for_path(kind, &asset.destination))
        });
        // A companion may have been upgraded separately. Its declarations
        // cannot fill in names missing from an owned primary binary's row.
        let named_formats = rows
            .clone()
            .next()
            .map(|row| match row.get("formats") {
                Some(_) => installed_named_formats(row),
                None => self.listed_formats(row).unwrap_or_default(),
            })
            .unwrap_or_default();
        let installed = rows
            .find_map(|row| {
                let formats = store_snapshot::installed_formats(row);
                (!formats.is_empty()).then_some(formats)
            })
            .unwrap_or_default();
        let declared_formats = index.data_formats_for(found.target.component).transpose()?;
        let declared_stores = declared_formats
            .as_ref()
            .and_then(|formats| formats.stores.as_ref());
        self.store_probes.insert(
            module.into(),
            StoreProbes {
                all: installed
                    .keys()
                    .chain(declared_stores.into_iter().flatten().map(|(path, _)| path))
                    .cloned()
                    .collect(),
                uncopied: installed
                    .iter()
                    .filter(|(path, number)| {
                        declared_stores
                            .and_then(|stores| stores.get(*path))
                            .is_none_or(|new| new == *number)
                    })
                    .map(|(path, _)| path.clone())
                    .collect(),
            },
        );
        if declared_formats
            .as_ref()
            .and_then(|formats| formats.stores.as_ref())
            .is_some_and(|declared| {
                declared
                    .iter()
                    .any(|(path, number)| installed.get(path) != Some(number))
            })
            && carries_helpers(config, module)?
        {
            self.helpers_before_stores.insert(module.into());
        }
        // The module can still make its first database before it is replaced, so
        // this folder is only checked for the last copies.
        let Some(folder) = data_folder(config, module, |homes| homes.data_home(module, false))?
        else {
            return Ok(());
        };
        self.native_stores.insert(
            module.into(),
            NativeStores {
                folder: folder.clone(),
                formats: installed.clone(),
                named_formats: named_formats.clone(),
            },
        );
        self.data_changes.insert(module.into(), DataChange::Unknown);
        let Some(formats) = declared_formats else {
            return Ok(());
        };
        let Some(declared) = formats.stores else {
            return Ok(());
        };
        if formats.named == named_formats
            && installed.keys().all(|store| declared.contains_key(store))
        {
            let change = if installed == declared {
                DataChange::Same
            } else {
                DataChange::InBackup
            };
            self.data_changes.insert(module.into(), change);
        }
        let plan = store_snapshot::plan(&folder, &installed, &declared)?;
        self.bytes = self.bytes.saturating_add(plan.backup_bytes);
        self.stores.push((module.into(), plan));
        Ok(())
    }
}

pub(crate) fn carries_helpers(config: &Path, module: &str) -> Result<bool, String> {
    let Some((_, document)) = super::config::read_registration_config(config)? else {
        return Ok(false);
    };
    match document["modules"][module].get("carry_containment") {
        None => Ok(false),
        Some(value) => value.as_bool().ok_or_else(|| {
            format!(
                "CortexKit's settings do not say whether {} carries programs over a restart.",
                Component::module_name(None, module)
            )
        }),
    }
}

/// The folder with the data of `module`, looked up once more now that the module
/// has ended. Everything that its old version has saved is on the disk by now.
/// Without a sure answer there is no copy that a rollback could trust. `None`
/// means that there is no data and that nothing says where it would be.
pub(super) fn final_data_folder(
    config: &Path,
    module: &str,
    runner: &mut dyn super::runtime::CommandRunner,
) -> Result<Option<PathBuf>, String> {
    data_folder(config, module, |homes| {
        homes.ask_service_manager(runner);
        homes.data_home(module, true)
    })
    .map_err(|error| {
        format!(
            "{} keeps its old version. {error}",
            Component::module_name(None, module)
        )
    })
}

fn data_folder(
    config: &Path,
    module: &str,
    of_service: impl FnOnce(&mut Homes) -> Result<Option<PathBuf>, String>,
) -> Result<Option<PathBuf>, String> {
    // Older configurations may omit a version and still be edited by setup.
    // Only a declared storage override needs the daemon's strict decoder.
    let document = super::config::read_registration_config(config)?
        .map(|(_, document)| document)
        .unwrap_or_default();
    let storage = if document["storage"].is_null() {
        None
    } else {
        subc_daemon::daemon_config::load(config)
            .map_err(|error| error.to_string())?
            .and_then(|config| config.storage)
    };
    let data_home = match storage {
        // Where the settings name no folder, the decoder fills in the one of
        // this process, which can differ from the service's.
        Some(subc_daemon::daemon_config::StorageConfig::Sqlite { data_home })
            if !document["storage"]["data_home"].is_null() =>
        {
            Some(data_home)
        }
        _ => of_service(&mut Homes::current()?)?,
    };
    Ok(data_home.map(|data_home| data_home.join("cortexkit").join(module)))
}

/// What is known about the folder in which the service keeps its data. The
/// terminal can name another one than the service uses, and a backup must hold
/// the data that the new version is about to change.
#[derive(Clone, Debug)]
struct Homes {
    /// The texts of the definitions that the service may have been started from.
    definitions: Vec<String>,
    here: PathBuf,
    usual: PathBuf,
}

#[cfg(test)]
thread_local! {
    static TEST_HOMES: std::cell::RefCell<Option<Homes>> = const { std::cell::RefCell::new(None) };
}

/// Look for data below `here` or `usual`, as if no definition of the service
/// said which one it uses.
#[cfg(all(test, unix))]
pub(super) fn set_test_homes(here: PathBuf, usual: PathBuf) {
    TEST_HOMES.set(Some(Homes {
        definitions: Vec::new(),
        here,
        usual,
    }));
}

impl Homes {
    fn current() -> Result<Self, String> {
        #[cfg(test)]
        if let Some(homes) = TEST_HOMES.with_borrow(Clone::clone) {
            return Ok(homes);
        }
        let config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let home = super::user_home()?;
        let first =
            subc_transport::ServiceHomes::installed_definition(&home, config_home.as_deref());
        // With another settings folder, Linux can have two unit files.
        let usual = subc_transport::ServiceHomes::installed_definition(&home, None);
        let mut definitions: Vec<_> = first.into_iter().chain(usual).collect();
        definitions.dedup();
        Ok(Self {
            definitions,
            here: subc_daemon::daemon_config::default_data_home(),
            usual: super::runtime::usual_homes()?.0,
        })
    }

    /// Only the unit file that systemd has loaded counts, not another one that lies
    /// where this terminal looks first.
    fn ask_service_manager(&mut self, runner: &mut dyn super::runtime::CommandRunner) {
        if !cfg!(target_os = "linux") {
            return;
        }
        let loaded = super::systemd_unit::loaded_fragment(runner)
            .ok()
            .flatten()
            .and_then(|path| std::fs::read_to_string(path).ok());
        if let Some(loaded) = loaded {
            self.definitions = vec![loaded];
        }
    }

    /// With `certain`, a guess between folders with data is an error, and without
    /// any data the answer is `None`.
    fn data_home(&self, module: &str, certain: bool) -> Result<Option<PathBuf>, String> {
        let mut named = Vec::new();
        for definition in &self.definitions {
            let homes = subc_transport::ServiceHomes::read_definition(definition).map_err(|name| {
                format!("{name} in the definition of the CortexKit service can't be read, so the data of {module} can't be found. Correct that line, then try again.")
            })?;
            named.push(homes.data);
        }
        if certain && named.windows(2).any(|two| two[0] != two[1]) {
            return Err("There are two definitions of the CortexKit service with different data folders, and the system doesn't say which one it uses. Remove the old one, then try again.".into());
        }
        data_home_with(
            module,
            named.into_iter().next().flatten(),
            self.here.clone(),
            self.usual.clone(),
            certain,
        )
    }
}

fn data_home_with(
    module: &str,
    of_service: Option<PathBuf>,
    here: PathBuf,
    usual: PathBuf,
    certain: bool,
) -> Result<Option<PathBuf>, String> {
    if of_service.is_some() {
        return Ok(of_service);
    }
    if here == usual {
        return Ok(Some(here));
    }
    // The service manager can have the terminal's variable, too, so a service
    // without a named folder may use either.
    let has_data = |data_home: &Path| data_home.join("cortexkit").join(module).exists();
    match (has_data(&here), has_data(&usual)) {
        (true, true) => Err(format!(
            "The data of {module} is in two folders below {} and {}, and nothing says which one the service uses. Move the old one away, then try again.",
            here.display(),
            usual.display()
        )),
        (false, true) => Ok(Some(usual)),
        (false, false) if certain => Ok(None),
        _ => Ok(Some(here)),
    }
}

pub(crate) fn write_update_metadata(path: &Path, data: &[u8]) -> Result<(), String> {
    super::file_modes::SyncedTemporary::write(path, data, 0o600)?
        .replace(path)
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// How an update is called in the list of updates and in the question before it
/// is undone. Both show it in one line, so only a few parts are named.
fn title(names: &BTreeSet<String>, time: &str) -> String {
    const NAMED: usize = 5;
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    let what = match names.as_slice() {
        [] => "CortexKit".into(),
        [one] => (*one).to_owned(),
        [first @ .., last] if names.len() <= NAMED => format!("{} and {last}", first.join(", ")),
        _ => {
            let named = &names[..NAMED - 1];
            format!(
                "{} and {} more",
                named.join(", "),
                names.len() - named.len()
            )
        }
    };
    format!("Updated {what} at {time}")
}

fn local_time(ms: u64, format: &str) -> String {
    DateTime::from_timestamp_millis(i64::try_from(ms).unwrap_or_default())
        .map(|time| time.with_timezone(&Local).format(format).to_string())
        .unwrap_or_default()
}

/// Why `ck upgrade --undo` would refuse the update that has just finished. `id`
/// is its id, where the caller knows it.
pub fn undo_refusal(id: Option<&str>) -> Option<String> {
    let root = super::data_directory().ok()?;
    Windows::at(&root, None).ok()?.undo_refusal(id)
}

pub fn undo_deadline(finished_ms: u64) -> String {
    local_time(finished_ms.saturating_add(24 * 60 * 60 * 1000), "%A %H:%M")
}
