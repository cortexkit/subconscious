//! Deletes the copies of the programs and databases that an update replaced, once
//! nobody needs the way back any more.
//!
//! An update's copies go when every module it changed was seen healthy for a day
//! in total, or a week after the update if one of them is off or didn't work
//! before it either. While a module that worked before the update isn't well, the
//! copies stay, because the way back may be what helps. After a month they go all
//! the same: a module that never gets well would keep them for good, and the way
//! back would cost the person a month of data.
//!
//! Only time that was really seen counts. The service looks every ten minutes,
//! and the time between two looks counts if both found the module healthy. The
//! week needs a day in which the service was seen running, so that a computer
//! that was off all week doesn't lose the copies at its first start.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use subc_client_rs::{ConsumerOptions, SubcConsumer};
use subc_control::{CatalogEntry, SupervisorEntry, SupervisorHealthStatus};

use super::{
    journal::{self, durable, id, paths, Action, Activation, Locked, Owner, Role, Snapshot, State},
    undo::local_time,
    update::{Health, Look, Observation, UpdateMetadata},
    Windows,
};
use crate::setup::{
    self,
    install_journal::Journal,
    install_lock::InstallHold,
    presentation::{self, SetupLog},
};

pub(crate) const DAY_MS: u64 = 24 * 60 * 60 * 1000;
pub(crate) const LOW_SPACE_BYTES: u64 = 5 << 30;
const WEEK_MS: u64 = 7 * DAY_MS;
/// The longest that an update's copies stay.
const MONTH_MS: u64 = 30 * DAY_MS;
/// The most that the time between two looks counts. The service looks again after
/// ten minutes awake, so whatever is beyond that may be sleep.
const LOOK_MS: u64 = 10 * 60 * 1000;
/// After a longer gap between two looks, nothing of it counts: the computer or the
/// service was off.
const GAP_MS: u64 = 30 * 60 * 1000;
const DAEMON: &str = "daemon";
/// Why the sweep closed an update: every module ran well for a day, or a week has
/// passed.
const HEALTHY: &str = "healthy";
pub(super) const EXPIRED: &str = "expired";
pub(crate) const PROBE_BUDGET: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct SweepReport {
    pub(crate) low_space_blocked: Option<LowSpaceBlocked>,
    /// One line for each update whose copies were deleted, for the log.
    pub(crate) deleted: Vec<String>,
}

pub(crate) struct LowSpaceBlocked {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) free_bytes: u64,
    pub(crate) at_ms: u64,
    pub(crate) parts: Vec<String>,
}

type Roster = BTreeMap<String, Found>;

/// How one look found a module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Found {
    health: Health,
    /// It doesn't run or reports a failure. A module that is only degraded works,
    /// and one that also says what the person can do is healthy here.
    failing: bool,
    ready: Option<bool>,
}

/// What one look at the running service found.
struct Seen {
    look: Look,
    /// `None` when the service didn't answer.
    roster: Option<Roster>,
    /// The service looks by itself. Nobody asked, so this look leaves no note for
    /// `ck doctor`, which can offer to undo an update with such a note.
    unasked: bool,
}

struct Pending {
    snapshot: Snapshot,
    metadata: Option<UpdateMetadata>,
    finished: Option<u64>,
}

impl Windows {
    /// Run post-upgrade housekeeping without creating a missing installation.
    pub fn sweep_after_upgrade(connection: Option<&Path>) -> Result<(), String> {
        Self::sweep_install(connection, false)
    }

    /// `ck upgrade --clean-up`, which the service runs with every update check.
    pub fn clean_up(connection: Option<&Path>) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        setup::introduce_new_apps(&setup::data_directory()?);
        Self::sweep_install(connection, true)
    }

    fn sweep_install(connection: Option<&Path>, unasked: bool) -> Result<(), String> {
        let root = setup::data_directory()?;
        if !root
            .try_exists()
            .map_err(|error| paths::error_at(&root, error))?
        {
            return Ok(());
        }
        let windows = Self::at(&root, connection).map_err(|error| error.message)?;
        windows.sweep(PROBE_BUDGET, unasked).map(|_| ())
    }

    pub(crate) fn sweep(
        &self,
        probe_budget: Duration,
        unasked: bool,
    ) -> Result<SweepReport, String> {
        if self.connection.is_some() || !self.has_copies()? {
            return Ok(SweepReport::default());
        }
        // Ask before the lock is taken: a command that finds the lock taken may
        // refuse at once, and the service can take a moment to answer.
        let seen = Seen {
            look: Look {
                boot: journal::owner::boot()?,
                uptime_ms: uptime_ms(),
            },
            roster: sample_roster(None, probe_budget),
            unasked,
        };
        let report = self.sweep_if_free(seen)?;
        log_deleted(&report.deleted);
        Ok(report)
    }

    /// Sweep, unless a setup, an update or an undo runs: they all have this lock.
    fn sweep_if_free(&self, seen: Seen) -> Result<SweepReport, String> {
        let manifest = self.root.join("installer-manifest.json");
        match InstallHold::take_if_free(&manifest, "ck upgrade --clean-up")? {
            Some(_hold) => self.sweep_with(sweep_time, || free_space(&self.root), seen),
            None => Ok(SweepReport::default()),
        }
    }

    /// Whether an update still has copies that could go, now or later.
    fn has_copies(&self) -> Result<bool, String> {
        let rows = self.ensure_readable().map_err(|error| error.message)?;
        for snapshot in rows.into_iter().flatten() {
            if !snapshot.state(Owner::liveness).terminal() {
                return Ok(true);
            }
            if let Some((directory, _)) = self.left_over(&snapshot)? {
                if paths::info(&directory.join("saved"))?.is_some() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The folder and the title of a closed update that has no use for its copies.
    /// Some of them stay when they were open while the update was closed.
    fn left_over(&self, snapshot: &Snapshot) -> Result<Option<(PathBuf, String)>, String> {
        let directory = journal::dir(&self.root, &snapshot.id)?;
        let metadata = UpdateMetadata::read(&directory).ok().flatten();
        // An undone update has put its copies back already.
        let closed = matches!(
            snapshot.state(Owner::liveness),
            State::Kept | State::Reverted
        ) || metadata.as_ref().is_some_and(closed_by_sweep);
        let title = metadata.map_or_else(|| legacy_title(snapshot), |meta| meta.title);
        Ok(closed.then_some((directory, title)))
    }

    fn sweep_with(
        &self,
        clock: impl FnOnce() -> u64,
        mut free_space: impl FnMut() -> Option<u64>,
        seen: Seen,
    ) -> Result<SweepReport, String> {
        let mut report = SweepReport::default();
        if !paths::plain_dir(&self.root.join("windows"))? {
            return Ok(report);
        }
        let _lock = self.update_lock()?;
        if Journal::exists(&self.root.join("installer-manifest.json"))? {
            return Ok(report);
        }
        let now = clock();
        let rows = self.ensure_readable().map_err(|error| error.message)?;
        let mut pending = Vec::new();
        for snapshot in rows.into_iter().rev().flatten() {
            let state = snapshot.state(Owner::liveness);
            if state.terminal() {
                if let Some((directory, title)) = self.left_over(&snapshot)? {
                    report.delete(&directory, &snapshot, &title);
                }
                continue;
            }
            let directory = journal::dir(&self.root, &snapshot.id)?;
            let mut metadata = UpdateMetadata::read(&directory)?;
            let all_done = state == State::Open && snapshot.unfinished().is_none();
            if all_done && metadata.is_none() {
                let legacy = legacy_metadata(&snapshot, now);
                legacy.write(lock_snapshot(self, &snapshot)?.directory())?;
                metadata = Some(legacy);
            }
            let finished = all_done
                .then(|| metadata.as_ref().and_then(|meta| meta.finished_ms))
                .flatten();
            pending.push(Pending {
                snapshot,
                metadata,
                finished,
            });
        }

        // One look serves the whole sweep, including earlier updates that changed
        // the same module.
        for item in &mut pending {
            item.observe(self, now, &seen)?;
        }

        // Keeping a newer update would make the older ones unsafe to undo.
        for item in pending {
            if let Some(reason) = item.normal_reason(now) {
                item.close(self, now, reason, &mut report)?;
                continue;
            }
            if let Some(free_bytes) = free_space().filter(|free| *free < LOW_SPACE_BYTES) {
                report.low_space_blocked = Some(LowSpaceBlocked {
                    title: item
                        .metadata
                        .as_ref()
                        .map_or_else(|| legacy_title(&item.snapshot), |meta| meta.title.clone()),
                    at_ms: item
                        .metadata
                        .as_ref()
                        .and_then(UpdateMetadata::recorded_finish)
                        .unwrap_or(item.snapshot.began_ms),
                    parts: item.metadata.map(|meta| meta.parts).unwrap_or_default(),
                    id: item.snapshot.id,
                    free_bytes,
                });
            }
            break;
        }
        Ok(report)
    }
}

impl Pending {
    fn age(&self, now: u64) -> Option<u64> {
        now.checked_sub(self.finished?)
    }

    fn normal_reason(&self, now: u64) -> Option<&'static str> {
        self.finished?;
        let meta = self.metadata.as_ref()?;
        let ran_well = |module| {
            !meta.newly_not_ready.contains(module)
                && meta.health.get(module).is_some_and(|sample| {
                    sample.healthy_ms >= DAY_MS && sample.status != Health::Unhealthy
                })
        };
        if !meta.modules.is_empty() && meta.modules.iter().all(ran_well) {
            return Some(HEALTHY);
        }
        // Where nobody knows how the module was before, it may have worked.
        let troubled = meta.modules.iter().any(|module| {
            meta.newly_not_ready.contains(module)
                || (meta.was_better(module) != Some(false)
                    && meta
                        .health
                        .get(module)
                        .is_some_and(|sample| sample.failing || sample.status == Health::Unhealthy))
        });
        let limit = if troubled { MONTH_MS } else { WEEK_MS };
        (self.age(now)? >= limit && meta.seen_running_ms >= DAY_MS).then_some(EXPIRED)
    }

    fn observe(&mut self, windows: &Windows, now: u64, seen: &Seen) -> Result<(), String> {
        let (Some(_), Some(meta)) = (self.finished, &mut self.metadata) else {
            return Ok(());
        };
        if seen.unasked && seen.roster.is_none() {
            return Ok(());
        }
        let passed = match (&seen.roster, &meta.last_look) {
            (Some(_), Some(last)) => time_between(last, &seen.look),
            _ => 0,
        };
        for module in &meta.modules {
            let found = seen
                .roster
                .as_ref()
                .and_then(|roster| roster.get(module).copied());
            let status = found.map_or(Health::Unknown, |found| found.health);
            let was_newly_not_ready = meta.newly_not_ready.contains(module);
            // A missing catalog entry doesn't show that a module has become ready again.
            if let Some(ready) = found.and_then(|found| found.ready) {
                if !ready
                    && !meta.not_ready_before.contains(module)
                    && meta.was_better(module) != Some(false)
                {
                    meta.newly_not_ready.insert(module.clone());
                } else {
                    meta.newly_not_ready.remove(module);
                }
            }
            let sample = meta
                .health
                .entry(module.clone())
                .or_insert(Observation::first(Health::Unknown, now));
            // A module that somebody stopped because it failed is still a failed one.
            if let Some(found) = found.filter(|found| found.health != Health::Unknown) {
                sample.failing = found.failing;
            }
            if status == Health::Unhealthy && !seen.unasked {
                sample.first_unhealthy_ms.get_or_insert(now);
            }
            if status == Health::Healthy
                && sample.status == Health::Healthy
                && !was_newly_not_ready
                && !meta.newly_not_ready.contains(module)
            {
                sample.healthy_ms = sample.healthy_ms.saturating_add(passed);
            }
            sample.status = status;
            sample.sampled_ms = now;
        }
        if seen.roster.is_some() {
            meta.seen_running_ms = meta.seen_running_ms.saturating_add(passed);
            meta.last_look = Some(seen.look.clone());
        }
        meta.write(lock_snapshot(windows, &self.snapshot)?.directory())
    }

    fn close(
        self,
        windows: &Windows,
        now: u64,
        reason: &str,
        report: &mut SweepReport,
    ) -> Result<(), String> {
        let mut locked = lock_snapshot(windows, &self.snapshot)?;
        let mut meta = self.metadata.expect("finished updates have metadata");
        meta.closed_ms = Some(now);
        meta.close_reason = Some(reason.into());
        meta.write(locked.directory())?;
        let record = locked.snapshot().keeping();
        if let Some(warning) = locked.append(record)? {
            eprintln!("{warning}");
        }
        report.delete(locked.directory(), &self.snapshot, &meta.title);
        Ok(())
    }
}

impl SweepReport {
    /// Delete the copies of the closed update in `directory`. Windows can't delete
    /// a file that somebody has open. Such a file stays until the next sweep.
    fn delete(&mut self, directory: &Path, snapshot: &Snapshot, title: &str) {
        let saved = directory.join("saved");
        let before = files_in(&saved);
        let left = durable::remove_artifact(&saved).err();
        let after = files_in(&saved);
        let gone: Vec<_> = before
            .iter()
            .filter(|(path, _)| !after.contains_key(*path))
            .collect();
        if gone.is_empty() {
            return;
        }
        let bytes: u64 = gone.iter().map(|(_, size)| **size).sum();
        let names: Vec<_> = gone
            .iter()
            .map(|(path, _)| replaced_file(snapshot, path.strip_prefix(&saved).unwrap_or(path)))
            .collect();
        let rest = left.map_or_else(String::new, |error| {
            format!(" {} file(s) stay for the next time: {error}.", after.len())
        });
        let line = format!(
            "Deleted what the update “{title}” ({}) had replaced: {} file(s), {bytes} bytes.{rest} Files: {}",
            snapshot.id,
            gone.len(),
            names.join(", ")
        );
        self.deleted.push(line.replace(char::is_control, " "));
    }
}

/// The file of the installation of which `copy` is the copy. The copies lie in
/// folders and files that are named by the number of the step that replaced them.
fn replaced_file(snapshot: &Snapshot, copy: &Path) -> String {
    let mut parts = copy.components();
    let step = parts
        .next()
        .and_then(|part| part.as_os_str().to_str()?.parse::<usize>().ok())
        .and_then(|number| snapshot.steps.get(number.checked_sub(1)?));
    let rest = parts.as_path();
    match step {
        Some(entry) if rest.as_os_str().is_empty() => entry.step.target.display().to_string(),
        Some(entry) => entry.step.target.join(rest).display().to_string(),
        None => copy.display().to_string(),
    }
}

/// The files under `path` with their sizes. What can't be read is left out: this
/// is only for the log.
fn files_in(path: &Path) -> BTreeMap<PathBuf, u64> {
    let mut files = BTreeMap::new();
    let mut folders = vec![path.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            match entry.metadata() {
                Ok(info) if info.is_dir() => folders.push(entry.path()),
                Ok(info) => {
                    files.insert(entry.path(), info.len());
                }
                Err(_) => {}
            }
        }
    }
    files
}

/// How much of the time between two looks counts. The clock behind it goes on
/// through sleep and starts again with the computer, and nobody can set it.
fn time_between(last: &Look, now: &Look) -> u64 {
    let passed = (last.boot == now.boot)
        .then(|| now.uptime_ms.checked_sub(last.uptime_ms))
        .flatten()
        .filter(|passed| *passed <= GAP_MS);
    passed.unwrap_or(0).min(LOOK_MS)
}

/// Whether the sweep closed this update, so that its copies are gone or go.
pub(super) fn closed_by_sweep(metadata: &UpdateMetadata) -> bool {
    matches!(metadata.close_reason.as_deref(), Some(HEALTHY | EXPIRED))
}

fn log_deleted(lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    if presentation::is_listening() {
        lines.iter().for_each(presentation::log);
        return;
    }
    let written = SetupLog::create().and_then(|mut log| {
        lines
            .iter()
            .try_for_each(|line| log.line(line))
            .map_err(|error| error.to_string())
    });
    if let Err(error) = written {
        tracing::debug!(%error, "the deleted copies aren't in the log");
    }
}

fn lock_snapshot(windows: &Windows, snapshot: &Snapshot) -> Result<Locked, String> {
    let locked = Locked::open(windows.root(), &snapshot.id)?;
    if locked.snapshot().record_count != snapshot.record_count {
        return Err(format!("Update {} changed during the sweep", snapshot.id));
    }
    Ok(locked)
}

pub(crate) fn legacy_title(snapshot: &Snapshot) -> String {
    format!("Restart window from {}", local_time(snapshot.began_ms))
}

fn legacy_metadata(snapshot: &Snapshot, now: u64) -> UpdateMetadata {
    let mut meta = UpdateMetadata::new(legacy_title(snapshot), None);
    meta.legacy = true;
    meta.finished_ms = Some(now);
    meta.modules = journal_modules(snapshot);
    meta
}

pub(super) fn journal_modules(snapshot: &Snapshot) -> Vec<String> {
    let mut modules = Vec::new();
    for entry in &snapshot.steps {
        let step = &entry.step;
        let module = match &step.action {
            Action::Activation {
                before: Activation::Daemon { .. },
            } => Some(DAEMON),
            Action::Activation {
                before: Activation::Module { id, .. },
            } => Some(id.as_str()),
            _ if step.role == Some(Role::Binary) => step.module.as_deref(),
            _ => None,
        };
        if let Some(module) = module {
            if !modules.iter().any(|item| item == module) {
                modules.push(module.into());
            }
        }
    }
    modules
}

pub(crate) fn sweep_time() -> u64 {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var("CK_TEST_UPGRADE_NOW_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return ms;
    }
    id::now_ms()
}

fn uptime_ms() -> u64 {
    u64::try_from(subc_uptime::suspend_inclusive_now().as_millis()).unwrap_or(u64::MAX)
}

fn free_space(path: &Path) -> Option<u64> {
    #[cfg(feature = "test-support")]
    if let Some(value) = std::env::var_os("CK_TEST_UPGRADE_FREE_BYTES") {
        return value.to_str().and_then(|text| text.parse().ok());
    }
    subc_os::host::disk_space(path).map(|space| space.free_bytes)
}

fn sample_roster(connection: Option<&Path>, budget: Duration) -> Option<Roster> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(async {
        tokio::time::timeout(budget, async {
            let found = subc_transport::connection_file::discover(connection).ok()?;
            let client = SubcConsumer::connect(&found.path, ConsumerOptions::default())
                .await
                .ok()?;
            let list = client.supervisor_list().await.ok()?;
            let readiness = client.catalog_list().await.ok();
            let readiness = catalog_readiness(readiness.into_iter().flat_map(|list| list.modules));
            let degraded = |row: &SupervisorEntry| row.health == SupervisorHealthStatus::Degraded;
            // The list doesn't have the sentences of the modules.
            let mut sentences = BTreeMap::new();
            if list.modules.iter().any(degraded) {
                let reports = client.supervisor_health().await.ok();
                let reports = reports.into_iter().flat_map(|health| health.modules);
                sentences.extend(reports.map(|report| (report.module_id, report.summary)));
            }
            let mut roster: Roster = list
                .modules
                .into_iter()
                .map(|row| {
                    let sentence = sentences.get(&row.module_id).and_then(Option::as_deref);
                    let mut health = module_health(&row, sentence);
                    if row.live {
                        health.ready = readiness.get(&row.module_id).copied();
                    }
                    (row.module_id, health)
                })
                .collect();
            // The daemon isn't a child in the roster. A successful list is its health sample.
            let healthy = Found {
                health: Health::Healthy,
                failing: false,
                ready: None,
            };
            roster.insert(DAEMON.into(), healthy);
            Some(roster)
        })
        .await
        .ok()
        .flatten()
    })
}

fn catalog_readiness(entries: impl IntoIterator<Item = CatalogEntry>) -> BTreeMap<String, bool> {
    entries
        .into_iter()
        .map(|entry| (entry.module_id, entry.ready))
        .collect()
}

/// `summary` is what the module says about its health.
fn module_health(row: &SupervisorEntry, summary: Option<&str>) -> Found {
    let (health, failing) = match (row.state.as_str(), row.health) {
        _ if !row.enabled => (Health::Unknown, false),
        ("failed" | "unresponsive", _)
        | ("running", SupervisorHealthStatus::Failing | SupervisorHealthStatus::Unresponsive) => {
            (Health::Unhealthy, true)
        }
        // `ck upgrade` counts such a module as updated. It works, and an older
        // version of it would have the same trouble, for example with a login.
        ("running", SupervisorHealthStatus::Degraded)
            if row.live && setup::sentence_for_person(summary).is_some() =>
        {
            (Health::Healthy, false)
        }
        ("running", SupervisorHealthStatus::Degraded) => (Health::Unhealthy, false),
        ("running", SupervisorHealthStatus::Ok) if row.live => (Health::Healthy, false),
        _ => (Health::Unknown, false),
    };
    Found {
        health,
        failing,
        ready: None,
    }
}

#[cfg(test)]
mod tests;
