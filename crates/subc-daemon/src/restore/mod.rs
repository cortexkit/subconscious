//! The service-owned restore record and its transition checks.

mod inventory;
mod lifecycle;
mod paths;
mod plan;
mod record;
mod retention;
mod schedule;
pub(crate) mod seen;
mod status;
#[cfg(test)]
mod tests;
mod unfinished;

pub(crate) use inventory::{installed_formats, installed_releases};
pub(crate) use lifecycle::{Launch, Release};
pub(crate) use paths::{begin_folder, verify_prepared};
#[cfg(test)]
pub(crate) use plan::InstalledRelease;
pub(crate) use plan::{confirmation_record, question, review_sections, validate_plan, PLAN_FORM};
pub(crate) use record::Records;
pub(crate) use retention::UndoCleanup;
pub(crate) use schedule::Next;
pub(crate) use status::{Live, Sentences};
pub(crate) use unfinished::{Marker, LOST as RECORD_LOST};

use crate::ConnectionId;
use subc_control::restore::{
    RestoreProgressRequest, WAITING_FOR_RESTORE_COMMAND, WAITING_FOR_RESTORE_START,
};

pub(crate) const STOPPED_AT_VAULT: &str =
    "The restore stopped while the Credential Vault was locked.";
pub(crate) const CREDENTIAL_VAULT: &str = "claustrum";

pub(crate) struct Service {
    /// Begin and undo share one place for the person's answer.
    pub(crate) confirmation: tokio::sync::Mutex<()>,
    /// A change of the holds also stops or starts real processes outside the store lock.
    pub(crate) lifecycle: tokio::sync::Mutex<()>,
    /// Launch checks only need a quick view of holds. Keep it separate from disk IO.
    records: std::sync::RwLock<CachedRecords>,
    unfinished: std::sync::Mutex<unfinished::Unfinished>,
    changes: tokio::sync::watch::Sender<()>,
    /// What only matters while the service runs: a new service starts without it.
    now: std::sync::Mutex<Now>,
    pub(crate) started_at: std::time::Instant,
    seen: std::sync::Mutex<seen::Seen>,
    /// Wakes the one place that starts the worker of `ck`.
    pub(crate) wake: tokio::sync::Notify,
    #[cfg(test)]
    pub(crate) status_reads: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct Now {
    driver: Option<(ConnectionId, String)>,
    worker: Option<(String, String)>,
    /// Ends when every module that has to be down is down; false if one isn't.
    stopping: Option<tokio::task::JoinHandle<bool>>,
    launch: bool,
    progress: Live,
    /// Blocks ordinary boot launches until we've checked the durable Start.
    boot_start: Option<String>,
}

struct CachedRecords {
    committed: Records,
    // A rename can succeed before the seal is acknowledged. Until verified,
    // neither the old nor the new set of holds can be safely disregarded.
    awaiting_seal: Option<Records>,
}

impl Service {
    pub(crate) fn new(records: Records, root: Option<std::path::PathBuf>) -> Self {
        let mut unfinished = unfinished::Unfinished::load(root);
        let _ = unfinished.after(&records);
        let boot_start = records.open_start().map(str::to_owned);
        Self {
            confirmation: Default::default(),
            lifecycle: Default::default(),
            records: CachedRecords {
                committed: records,
                awaiting_seal: None,
            }
            .into(),
            unfinished: unfinished.into(),
            changes: tokio::sync::watch::channel(()).0,
            now: Now {
                boot_start,
                ..Now::default()
            }
            .into(),
            started_at: std::time::Instant::now(),
            seen: Default::default(),
            wake: Default::default(),
            #[cfg(test)]
            status_reads: Default::default(),
        }
    }

    fn now(&self) -> std::sync::MutexGuard<'_, Now> {
        self.now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn seen(&self) -> std::sync::MutexGuard<'_, seen::Seen> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Give the run to this connection. False while another connection has it.
    pub(crate) fn bind_driver(&self, connection: ConnectionId, run: &str) -> bool {
        let mut now = self.now();
        if now
            .driver
            .as_ref()
            .is_some_and(|(driver, _)| *driver != connection)
        {
            return false;
        }
        now.driver = Some((connection, run.into()));
        now.progress = Live {
            driven: true,
            ..Live::default()
        };
        drop(now);
        self.changes.send_replace(());
        true
    }

    pub(crate) fn drives(&self, connection: ConnectionId, run: &str) -> bool {
        self.now()
            .driver
            .as_ref()
            .is_some_and(|(driver, driven)| *driver == connection && driven == run)
    }

    pub(crate) fn driven(&self) -> bool {
        self.now().driver.is_some()
    }

    pub(crate) fn release_driver(&self) {
        let mut now = self.now();
        now.driver = None;
        now.progress = Live::default();
        drop(now);
        self.changes.send_replace(());
    }

    /// The secret belongs to the child, not to one connection to the service.
    pub(crate) fn new_worker(&self, run: String, secret: String) {
        self.now().worker = Some((run, secret));
    }

    pub(crate) fn worker_authenticates(&self, run: &str, secret: &str) -> bool {
        use subtle::ConstantTimeEq as _;
        self.now()
            .worker
            .as_ref()
            .is_some_and(|(active, expected)| {
                active == run && bool::from(expected.as_bytes().ct_eq(secret.as_bytes()))
            })
    }

    pub(crate) fn worker_ended(&self) {
        let mut now = self.now();
        now.worker = None;
        now.driver = None;
        now.progress = Live::default();
        drop(now);
        self.changes.send_replace(());
    }

    pub(crate) fn has_worker(&self, run: &str) -> bool {
        self.now()
            .worker
            .as_ref()
            .is_some_and(|(active, _)| active == run)
    }

    /// The driver's connection has ended, and with it its hold on the run.
    pub(crate) fn connection_closed(&self, connection: ConnectionId) {
        let mut now = self.now();
        if now
            .driver
            .as_ref()
            .is_some_and(|(driver, _)| *driver == connection)
        {
            now.driver = None;
            now.progress = Live::default();
            drop(now);
            self.changes.send_replace(());
            self.wake.notify_one();
        }
    }

    pub(crate) fn progress(&self, module: String, request: RestoreProgressRequest) {
        let mut now = self.now();
        let bytes = (request.done, request.total);
        let before = now.progress.bytes.insert(module.clone(), bytes);
        let command =
            (request.what.as_deref() == Some(WAITING_FOR_RESTORE_COMMAND)).then_some(module);
        let start = (request.what.as_deref() == Some(WAITING_FOR_RESTORE_START))
            .then_some((request.run, request.opening));
        let changed =
            now.progress.waiting_for_command != command || now.progress.waiting_for_start != start;
        now.progress.waiting_for_command = command;
        now.progress.waiting_for_start = start;
        drop(now);
        if changed || before != Some(bytes) {
            self.changes.send_replace(());
        }
    }

    pub(crate) fn live(&self) -> Live {
        self.now().progress.clone()
    }

    pub(crate) fn vault_wait(&self, wait: Option<(String, String)>) {
        let mut now = self.now();
        if now.progress.waiting_for_vault != wait {
            now.progress.waiting_for_vault = wait;
            self.changes.send_replace(());
        }
    }

    pub(crate) fn boot_start(&self) -> Option<String> {
        self.now().boot_start.clone()
    }

    pub(crate) fn boot_start_checked(&self) {
        self.now().boot_start = None;
    }

    pub(crate) fn want_worker(&self) {
        self.now().launch = true;
        self.wake.notify_one();
    }

    pub(crate) fn worker_wanted(&self) -> bool {
        std::mem::take(&mut self.now().launch)
    }

    /// The end of a stop that has been started, if there is one: None while it's
    /// still going on.
    pub(crate) async fn stopping(&self) -> Option<Option<bool>> {
        let task = {
            let mut now = self.now();
            if !now.stopping.as_ref()?.is_finished() {
                return Some(None);
            }
            now.stopping.take()?
        };
        Some(Some(task.await.unwrap_or(false)))
    }

    pub(crate) fn stop_in_background(&self, task: tokio::task::JoinHandle<bool>) {
        self.now().stopping = Some(task);
    }

    pub(crate) fn held(&self, module: &str) -> bool {
        if self.now().boot_start.as_deref() == Some(module) {
            return true;
        }
        let cached = self
            .records
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cached.committed.holds(module)
            || cached
                .awaiting_seal
                .as_ref()
                .is_some_and(|records| records.holds(module))
    }

    fn unfinished(&self) -> std::sync::MutexGuard<'_, unfinished::Unfinished> {
        self.unfinished
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn set_fence_root(&self, root: std::path::PathBuf) {
        let cached = self.records.read().unwrap();
        let mut unfinished = unfinished::Unfinished::load(Some(root));
        let _ = unfinished.after(&cached.committed);
        *self.unfinished() = unfinished;
    }

    pub(crate) fn write_restore_marker(&self, records: &Records) -> Result<()> {
        self.unfinished().before(records)
    }

    pub(crate) fn guard_new_restore_marker(
        &self,
        previous: &Records,
        records: &Records,
    ) -> Result<()> {
        if let Some((module, _)) = records.data_opening() {
            self.unfinished().allow_opening(previous, &module)?;
        }
        Ok(())
    }

    pub(crate) fn orphan(&self, module: &str) -> Option<(Marker, String)> {
        let cached = self.records.read().ok()?;
        let unfinished = self.unfinished();
        let marker = unfinished.orphan(&cached.committed, module)?;
        let message = unfinished.describe(module, &marker)?;
        Some((marker, message))
    }

    /// The modules whose data a restore or its undo has begun to replace and not finished.
    /// A mark counts too when the record of its restore is lost.
    pub(crate) fn half_placed(
        &self,
        records: &Records,
    ) -> Result<std::collections::BTreeSet<String>> {
        let mut modules = self.unfinished().orphans(records)?;
        modules.extend(records.half_modules());
        Ok(modules)
    }

    pub(crate) fn fence_blocks_update(&self) -> bool {
        self.records
            .read()
            .map_or(true, |cached| self.unfinished().blocks(&cached.committed))
    }

    pub(crate) fn release_orphan(&self, module: &str, marker: &Marker) -> Result<()> {
        let cached = self.records.read().map_err(|_| UNAVAILABLE)?;
        self.unfinished()
            .release(&cached.committed, module, marker)?;
        self.changes.send_replace(());
        Ok(())
    }

    pub(crate) fn running(&self) -> bool {
        let cached = self
            .records
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cached.committed.active_id().is_some()
            || cached
                .awaiting_seal
                .as_ref()
                .is_some_and(|records| records.active_id().is_some())
    }

    pub(crate) fn publish(&self, records: Records) {
        let _ = self.unfinished().after(&records);
        *self
            .records
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = CachedRecords {
            committed: records,
            awaiting_seal: None,
        };
        self.changes.send_replace(());
    }

    pub(crate) fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.changes.subscribe()
    }

    pub(crate) fn awaiting_seal(&self, records: Records) {
        self.records
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .awaiting_seal = Some(records);
    }

    pub(crate) fn refresh_sealed(&self, records: &Records) {
        let mut cached = self
            .records
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cached.awaiting_seal.take().is_some() || cached.committed != *records {
            cached.committed = records.clone();
            drop(cached);
            let _ = self.unfinished().after(records);
            self.changes.send_replace(());
            self.wake.notify_one();
        }
    }
}

use serde_json::Value;
use subc_protocol::ErrorBody;

pub(crate) type Result<T> = std::result::Result<T, Refusal>;

#[derive(Debug)]
pub(crate) struct Refusal {
    code: &'static str,
    message: &'static str,
    detail: Option<Value>,
}

impl Refusal {
    pub(crate) const fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            detail: None,
        }
    }

    pub(crate) fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }

    pub(crate) fn body(self) -> ErrorBody {
        let body = ErrorBody::new(self.code, self.message);
        match self.detail {
            Some(detail) => body.with_detail(detail),
            None => body,
        }
    }
}

pub(crate) const UNAVAILABLE: Refusal = Refusal::new(
    "restore_unavailable",
    "The service can't read or keep the restore record right now.",
);

/// The refusal of a service that runs without its settings record. Only the mark of a
/// half-done module, which lies outside of that record, says whether programs may change.
pub(crate) fn without_records(root: Option<std::path::PathBuf>) -> Refusal {
    let blocks = unfinished::Unfinished::load(root).may_have_any();
    UNAVAILABLE.with_detail(serde_json::json!({ "blocks_update": blocks }))
}

const UNKNOWN: Refusal = Refusal::new("run_unknown", "The restore run is unknown.");
