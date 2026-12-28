//! The service-owned restore record and its transition checks.

mod inventory;
mod lifecycle;
mod paths;
mod plan;
mod record;
mod retention;
mod schedule;
mod status;
#[cfg(test)]
mod tests;

pub(crate) use inventory::{installed_formats, installed_releases};
pub(crate) use lifecycle::{Launch, Release};
pub(crate) use paths::{begin_folder, verify_prepared};
#[cfg(test)]
pub(crate) use plan::InstalledRelease;
pub(crate) use plan::{question, review_sections, validate_plan, PLAN_FORM};
pub(crate) use record::Records;
pub(crate) use retention::UndoCleanup;
pub(crate) use schedule::Next;
pub(crate) use status::Live;

use crate::ConnectionId;

pub(crate) struct Service {
    /// Begin and undo share one place for the person's answer.
    pub(crate) confirmation: tokio::sync::Mutex<()>,
    /// A change of the holds also stops or starts real processes outside the store lock.
    pub(crate) lifecycle: tokio::sync::Mutex<()>,
    /// Launch checks only need a quick view of holds. Keep it separate from disk IO.
    records: std::sync::RwLock<CachedRecords>,
    changes: tokio::sync::watch::Sender<()>,
    /// What only matters while the service runs: a new service starts without it.
    now: std::sync::Mutex<Now>,
    /// Wakes the one place that starts the worker of `ck`.
    pub(crate) wake: tokio::sync::Notify,
    #[cfg(test)]
    pub(crate) status_reads: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct Now {
    driver: Option<(ConnectionId, String)>,
    /// Ends when every module that has to be down is down; false if one isn't.
    stopping: Option<tokio::task::JoinHandle<bool>>,
    launch: bool,
    progress: Live,
}

struct CachedRecords {
    committed: Records,
    // A rename can succeed before the seal is acknowledged. Until verified,
    // neither the old nor the new set of holds can be safely disregarded.
    awaiting_seal: Option<Records>,
}

impl Service {
    pub(crate) fn new(records: Records) -> Self {
        Self {
            confirmation: Default::default(),
            lifecycle: Default::default(),
            records: CachedRecords {
                committed: records,
                awaiting_seal: None,
            }
            .into(),
            changes: tokio::sync::watch::channel(()).0,
            now: Default::default(),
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

    /// The driver's connection has ended, and with it its hold on the run.
    pub(crate) fn connection_closed(&self, connection: ConnectionId) {
        let driver = self
            .now()
            .driver
            .as_ref()
            .is_some_and(|(driver, _)| *driver == connection);
        if driver {
            self.release_driver();
            self.wake.notify_one();
        }
    }

    pub(crate) fn progress(&self, module: String, done: Option<u64>, total: Option<u64>) {
        let before = self.now().progress.bytes.insert(module, (done, total));
        if before != Some((done, total)) {
            self.changes.send_replace(());
        }
    }

    pub(crate) fn live(&self) -> Live {
        self.now().progress.clone()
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

    pub(crate) fn publish_if_waiting(&self, records: &Records) {
        let mut cached = self
            .records
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cached.awaiting_seal.take().is_some() {
            cached.committed = records.clone();
            drop(cached);
            self.changes.send_replace(());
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

    fn with_detail(mut self, detail: Value) -> Self {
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

const UNKNOWN: Refusal = Refusal::new("run_unknown", "The restore run is unknown.");
