//! The update window that `supervisor.stop_for_update` records for a module.
//!
//! An operator who stops a module to replace its program starts it again
//! within minutes. While the window is open, a refused `route.open` tells the
//! caller the module is coming back, so callers wait for it instead of treating
//! it as gone. The window ends when the module is started or enabled again, or
//! at its deadline. At the deadline the module stays stopped, refusals say it
//! is not coming back, and the daemon logs one warning. The window lives only
//! in memory, so a daemon restart drops it.

use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle, time::Instant};
use tracing::warn;

use super::{
    EnabledOutcome, HelperStop, Principal, SuperviseError, SupervisedModule, SupervisedModuleInner,
};

#[derive(Debug, Clone, Copy)]
struct UpdateHold {
    /// Read from the tokio clock, so a test with a paused clock can move it.
    deadline: Instant,
    /// The same deadline as Unix milliseconds, for callers off this machine's
    /// monotonic clock.
    until_ms: u64,
    within: Duration,
    /// Tells an expiry timer whether the window it was started for is still
    /// the current one, or was ended or replaced since.
    generation: u64,
}

/// The current update window of one module, if any.
#[derive(Debug, Default)]
pub(super) struct UpdateHoldSlot {
    hold: Mutex<Option<UpdateHold>>,
    next_generation: AtomicU64,
    /// Held from the order to stop the module until it has stopped, which can
    /// take the ten minutes that running work may get.
    stopping: Arc<AsyncMutex<()>>,
}

impl UpdateHoldSlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<UpdateHold>> {
        // The guarded value is a plain copy type, so a panic elsewhere cannot
        // have left it half-written.
        self.hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn open(&self, within: Duration) -> UpdateHold {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_add(within);
        let hold = UpdateHold {
            deadline: Instant::now() + within,
            until_ms: u64::try_from(wall.as_millis()).unwrap_or(u64::MAX),
            within,
            generation: self.next_generation.fetch_add(1, Ordering::Relaxed),
        };
        *self.lock() = Some(hold);
        hold
    }

    fn clear(&self) {
        self.lock().take();
    }

    fn clear_generation(&self, generation: u64) {
        let mut hold = self.lock();
        if hold.is_some_and(|current| current.generation == generation) {
            hold.take();
        }
    }

    /// The deadline in Unix milliseconds while the window is open. A window
    /// found past its deadline is ended here, with its warning, so the answer
    /// never depends on whether the expiry timer has run yet.
    fn until_ms(&self, module_id: &str) -> Option<u64> {
        let mut hold = self.lock();
        let current = (*hold)?;
        if Instant::now() < current.deadline {
            return Some(current.until_ms);
        }
        hold.take();
        drop(hold);
        warn_expired(module_id, current);
        None
    }

    /// Ends the window started as `generation` if it is still current and past
    /// its deadline.
    fn expire(&self, module_id: &str, generation: u64) {
        let mut hold = self.lock();
        let Some(current) = *hold else {
            return;
        };
        if current.generation != generation || Instant::now() < current.deadline {
            return;
        }
        hold.take();
        drop(hold);
        warn_expired(module_id, current);
    }
}

fn warn_expired(module_id: &str, hold: UpdateHold) {
    warn!(
        %module_id,
        window_ms = u64::try_from(hold.within.as_millis()).unwrap_or(u64::MAX),
        "module was stopped for an update and not started within the window; it stays stopped, and route.open no longer reports it as coming back"
    );
}

/// Ends the window at its deadline even if nobody asks about the module, so
/// the warning is logged when the window runs out.
fn schedule_expiry(inner: Weak<SupervisedModuleInner>, hold: UpdateHold) {
    tokio::spawn(async move {
        tokio::time::sleep_until(hold.deadline).await;
        if let Some(inner) = inner.upgrade() {
            inner.update_hold.expire(&inner.module_id, hold.generation);
        }
    });
}

impl SupervisedModule {
    /// Stops the module after opening an update window of `within`. Its work,
    /// its clients and the hosts it carries are treated as in a restart, but
    /// only a request starts it again. Returns whether the stop changed anything
    /// and the window's deadline in Unix milliseconds. The window is recorded
    /// even when the module was already stopped or its helpers could not be ended.
    ///
    /// This returns as soon as the module's supervisor has the order. From then
    /// on, [`Self::update_stop_underway`] tells about the stop until its end,
    /// also when nobody waits for the task any more.
    pub(crate) async fn begin_stop_for_update(
        &self,
        within: Duration,
        requester: Option<Principal>,
        end_helpers: bool,
    ) -> JoinHandle<Result<(EnabledOutcome, u64), SuperviseError>> {
        let stopping = self.inner.update_hold.stopping.clone().lock_owned().await;
        // Opened before the stop, so any recovery verdict given while the
        // module stops already counts it as coming back.
        let hold = self.inner.update_hold.open(within);
        schedule_expiry(Arc::downgrade(&self.inner), hold);
        let helper_stop = if end_helpers {
            HelperStop::End
        } else {
            HelperStop::Keep
        };
        let sent = self
            .send_set_enabled(false, requester, true, true, helper_stop)
            .await;
        let module = self.clone();
        tokio::spawn(async move {
            let _stopping = stopping;
            let applied = match sent {
                Ok(answer) => module.enabled_outcome(answer).await,
                Err(err) => Err(err),
            };
            if matches!(applied, Err(ref err) if !matches!(err, SuperviseError::HelpersNotEnded { .. }))
            {
                module.inner.update_hold.clear_generation(hold.generation);
            }
            applied.map(|applied| (applied, hold.until_ms))
        })
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn stop_for_update(
        &self,
        within: Duration,
        requester: Option<Principal>,
    ) -> Result<(bool, u64), SuperviseError> {
        self.begin_stop_for_update(within, requester, false)
            .await
            .await
            .unwrap()
            .map(|(outcome, until_ms)| (outcome.applied, until_ms))
    }

    /// While the module stops for an update, what is locked until it has.
    pub(crate) fn update_stop_underway(&self) -> Option<Arc<AsyncMutex<()>>> {
        let stopping = &self.inner.update_hold.stopping;
        stopping.try_lock().is_err().then(|| Arc::clone(stopping))
    }

    /// How many operations wait for the end of the running stop.
    #[cfg(all(test, unix))]
    pub(super) fn waiting_for_update_stop(&self) -> usize {
        // One belongs to the module and one to the stop.
        Arc::strong_count(&self.inner.update_hold.stopping).saturating_sub(2)
    }

    /// The end of the module's update window in Unix milliseconds while one
    /// is open.
    pub(crate) fn update_hold_until_ms(&self) -> Option<u64> {
        self.inner.update_hold.until_ms(&self.inner.module_id)
    }

    /// Ends any update window: the module was started, enabled or stopped
    /// again by an ordinary request.
    pub(super) fn end_update_hold(&self) {
        self.inner.update_hold.clear();
    }
}
