use std::{collections::BTreeMap, path::Path, time::Duration};

use subc_client_rs::{ConsumerOptions, SubcConsumer};
use subc_control::{SupervisorEntry, SupervisorHealthStatus};

use super::{
    journal::{self, durable, id, paths, Action, Activation, Locked, Owner, Role, Snapshot, State},
    undo::local_time,
    update::{Health, Observation, UpdateMetadata},
    Windows,
};
use crate::setup::{self, install_journal::Journal};

pub(crate) const DAY_MS: u64 = 24 * 60 * 60 * 1000;
pub(crate) const LOW_SPACE_BYTES: u64 = 5 << 30;
const WEEK_MS: u64 = 7 * DAY_MS;
const DAEMON: &str = "daemon";
pub(crate) const PROBE_BUDGET: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct SweepReport {
    pub(crate) low_space_blocked: Option<LowSpaceBlocked>,
}

pub(crate) struct LowSpaceBlocked {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) free_bytes: u64,
}

type Roster = BTreeMap<String, Health>;

struct Pending {
    snapshot: Snapshot,
    metadata: Option<UpdateMetadata>,
    finished: Option<u64>,
}

impl Windows {
    /// Run post-upgrade housekeeping without creating a missing installation.
    pub fn sweep_after_upgrade(connection: Option<&Path>) -> Result<(), String> {
        let root = setup::data_directory()?;
        if !root
            .try_exists()
            .map_err(|error| paths::error_at(&root, error))?
        {
            return Ok(());
        }
        let windows = Self::at(&root, connection).map_err(|error| error.message)?;
        windows.sweep(PROBE_BUDGET).map(|_| ())
    }

    pub(crate) fn sweep(&self, probe_budget: Duration) -> Result<SweepReport, String> {
        if self.connection.is_some() {
            return Ok(SweepReport::default());
        }
        self.sweep_with(
            sweep_time,
            || free_space(&self.root),
            || sample_roster(self.connection.as_deref(), probe_budget),
        )
    }

    fn sweep_with(
        &self,
        clock: impl FnOnce() -> u64,
        mut free_space: impl FnMut() -> Option<u64>,
        sample: impl FnOnce() -> Roster,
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
            if state == State::Kept {
                let directory = journal::dir(&self.root, &snapshot.id)?;
                durable::remove_artifact(&directory.join("saved"))?;
            }
            if state.terminal() {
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

        // One roster reply serves the whole sweep, including earlier updates that
        // changed the same module. A failed read produces unknown observations.
        if pending.iter().any(|item| {
            item.finished.is_some()
                && item
                    .metadata
                    .as_ref()
                    .is_some_and(|meta| !meta.modules.is_empty())
        }) {
            let roster = sample();
            for item in &mut pending {
                item.observe(self, now, &roster)?;
            }
        }

        // Keeping a newer update would make the older ones unsafe to undo.
        for item in pending {
            if let Some(reason) = item.normal_reason(now) {
                item.close(self, now, reason)?;
                continue;
            }
            if let Some(free_bytes) = free_space().filter(|free| *free < LOW_SPACE_BYTES) {
                report.low_space_blocked = Some(LowSpaceBlocked {
                    title: item
                        .metadata
                        .as_ref()
                        .map_or_else(|| legacy_title(&item.snapshot), |meta| meta.title.clone()),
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

    fn unhealthy_latched(&self) -> bool {
        self.metadata.as_ref().is_some_and(|meta| {
            meta.health
                .values()
                .any(|sample| sample.first_unhealthy_ms.is_some())
        })
    }

    fn normal_reason(&self, now: u64) -> Option<&'static str> {
        if self.age(now)? >= WEEK_MS {
            return Some("expired");
        }
        let meta = self.metadata.as_ref()?;
        let finished = self.finished?;
        (!meta.modules.is_empty()
            && !self.unhealthy_latched()
            && meta.modules.iter().all(|module| {
                meta.health.get(module).is_some_and(|sample| {
                    sample.status == Health::Healthy
                        && sample.healthy_since_ms.is_some_and(|since| {
                            since >= finished && sample.sampled_ms.saturating_sub(since) >= DAY_MS
                        })
                })
            }))
        .then_some("healthy")
    }

    fn observe(&mut self, windows: &Windows, now: u64, roster: &Roster) -> Result<(), String> {
        if self.age(now).is_none() {
            return Ok(());
        }
        let Some(meta) = &mut self.metadata else {
            return Ok(());
        };
        if meta.modules.is_empty() {
            return Ok(());
        }
        for module in &meta.modules {
            let status = roster.get(module).copied().unwrap_or(Health::Unknown);
            let sample = meta.health.entry(module.clone()).or_insert(Observation {
                status,
                sampled_ms: now,
                first_unhealthy_ms: None,
                healthy_since_ms: None,
            });
            if status == Health::Unhealthy {
                sample.first_unhealthy_ms.get_or_insert(now);
            }
            if status != Health::Healthy || now < sample.sampled_ms {
                sample.healthy_since_ms = None;
            }
            if status == Health::Healthy {
                sample.healthy_since_ms.get_or_insert(now);
            }
            sample.status = status;
            sample.sampled_ms = now;
        }
        meta.write(lock_snapshot(windows, &self.snapshot)?.directory())
    }

    fn close(self, windows: &Windows, now: u64, reason: &str) -> Result<(), String> {
        let mut locked = lock_snapshot(windows, &self.snapshot)?;
        let mut meta = self.metadata.expect("finished updates have metadata");
        meta.closed_ms = Some(now);
        meta.close_reason = Some(reason.into());
        meta.write(locked.directory())?;
        let record = locked.snapshot().keeping();
        if let Some(warning) = locked.append(record)? {
            eprintln!("{warning}");
        }
        durable::remove_artifact(&locked.directory().join("saved"))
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

fn free_space(path: &Path) -> Option<u64> {
    #[cfg(feature = "test-support")]
    if let Some(value) = std::env::var_os("CK_TEST_UPGRADE_FREE_BYTES") {
        return value.to_str().and_then(|text| text.parse().ok());
    }
    subc_os::host::disk_space(path).map(|space| space.free_bytes)
}

fn sample_roster(connection: Option<&Path>, budget: Duration) -> Roster {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Roster::new();
    };
    runtime.block_on(async {
        tokio::time::timeout(budget, async {
            let found = subc_transport::connection_file::discover(connection).ok()?;
            let client = SubcConsumer::connect(&found.path, ConsumerOptions::default())
                .await
                .ok()?;
            let list = client.supervisor_list().await.ok()?;
            let mut roster: Roster = list
                .modules
                .into_iter()
                .map(|row| {
                    let health = module_health(&row);
                    (row.module_id, health)
                })
                .collect();
            // The daemon isn't a child in the roster. A successful list is its health sample.
            roster.insert(DAEMON.into(), Health::Healthy);
            Some(roster)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
    })
}

fn module_health(row: &SupervisorEntry) -> Health {
    if !row.enabled {
        return Health::Unknown;
    }
    match (row.state.as_str(), row.health) {
        ("failed" | "unresponsive", _)
        | (
            "running",
            SupervisorHealthStatus::Degraded
            | SupervisorHealthStatus::Failing
            | SupervisorHealthStatus::Unresponsive,
        ) => Health::Unhealthy,
        ("running", SupervisorHealthStatus::Ok) if row.live => Health::Healthy,
        _ => Health::Unknown,
    }
}

#[cfg(test)]
mod tests;
