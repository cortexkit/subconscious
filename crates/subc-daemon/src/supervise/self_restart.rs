//! The restart that a module asked for with `module.restart_self`.
//!
//! A module declares its settings once, at its start. When they change while it
//! runs, it asks for a planned restart, and the daemon decides when. This file
//! keeps what one module asked for; `control::self_restart` waits for the right
//! moment and sends the ordinary restart or swap command to the module's actor.
//!
//! All of it lives in memory. A daemon that stops ends its modules as well, so
//! each of them declares again. An in-place upgrade restarts a module with a
//! waiting request instead of carrying it over (see [`Slot::waits_for`]).

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use tokio::{sync::Notify, time::Instant};

use super::{
    lock_snapshot, ChildRoster, ModuleOverlap, ModuleState, Principal, SuperviseError,
    SupervisedModule, SwapOutcome,
};

/// At most one restart of a module by its own request within this time.
pub(crate) const INTERVAL: Duration = Duration::from_secs(10 * 60);

/// What a module's terminal record says about a restart it asked for. The
/// reason is quoted because it is the module's own text.
pub(super) fn detail(reason: &str) -> String {
    format!("the module asked for this restart: {reason:?}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub(crate) reason: String,
    pub(crate) asked_at: Instant,
}

#[derive(Debug, Default)]
struct State {
    waiting: Option<Waiting>,
    /// The end of the last restart or swap that a request of this module caused.
    last: Option<Instant>,
    /// A task watches over the waiting request.
    watched: bool,
}

/// The restart request of one module. It outlives the module's processes.
#[derive(Debug)]
pub(crate) struct Slot {
    state: Mutex<State>,
    changed: Notify,
    roster: ChildRoster,
}

impl Slot {
    pub(super) fn new(roster: ChildRoster) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            changed: Notify::new(),
            roster,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Keep a request, in place of an earlier one that still waits. `true`
    /// tells the caller to start the task that watches over it.
    #[must_use]
    pub(crate) fn ask(&self, reason: String) -> bool {
        let mut state = self.lock();
        state.waiting = Some(Waiting {
            reason,
            asked_at: Instant::now(),
        });
        self.changed.notify_one();
        !std::mem::replace(&mut state.watched, true)
    }

    /// The waiting request. `None` ends the watching task, because there is
    /// none left or the daemon shuts down.
    pub(crate) fn next(&self) -> Option<Waiting> {
        let mut state = self.lock();
        if self.roster.is_closed() {
            state.waiting = None;
        }
        state.watched = state.waiting.is_some();
        state.waiting.clone()
    }

    /// The waiting request, without ending the watching task.
    pub(crate) fn current(&self) -> Option<Waiting> {
        self.lock().waiting.clone()
    }

    /// When the waiting request may be done at the earliest.
    pub(crate) fn due(&self) -> Option<Instant> {
        self.lock().last.map(|last| last + INTERVAL)
    }

    /// `request` is over. `caused` says that it led to a restart or a swap,
    /// from which the next [`INTERVAL`] counts. A later request stays.
    pub(crate) fn finish(&self, request: &Waiting, caused: bool) {
        let mut state = self.lock();
        if caused {
            state.last = Some(Instant::now());
        }
        if state
            .waiting
            .as_ref()
            .is_some_and(|waiting| waiting.asked_at <= request.asked_at)
        {
            state.waiting = None;
        }
    }

    /// Somebody stops the module: that wins over its own request.
    pub(super) fn forget(&self) {
        self.lock().waiting = None;
        self.changed.notify_one();
    }

    /// Whether a request still waits for the process started at `spawned_at`.
    /// A process that started after the request has declared itself anew, no
    /// matter what started it, so it fulfils the request.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn waits_for(&self, spawned_at: Instant) -> bool {
        self.lock()
            .waiting
            .as_ref()
            .is_some_and(|waiting| waiting.asked_at >= spawned_at)
    }

    /// Wait until `until`, a change of the request or the daemon's shutdown.
    pub(crate) async fn wait(&self, until: Instant) {
        tokio::select! {
            _ = tokio::time::sleep_until(until) => {}
            _ = self.changed.notified() => {}
            _ = self.roster.closed() => {}
        }
    }
}

/// What the supervisor's view of a module means for its waiting request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
    /// The process that asked is running.
    Running,
    /// A newer process has started since the request.
    Replaced,
    /// The module starts, restarts, drains or has stopped answering.
    Busy,
    /// The module is stopped, disabled or failed.
    Down,
}

impl SupervisedModule {
    pub(crate) fn self_restart(&self) -> &Arc<Slot> {
        &self.inner.self_restart
    }

    pub(crate) fn self_restart_standing(
        &self,
        request: &Waiting,
    ) -> Result<Standing, SuperviseError> {
        let state = lock_snapshot(&self.inner.snapshot)?;
        Ok(
            if !state.enabled
                || matches!(
                    state.state,
                    ModuleState::Stopped | ModuleState::Failed | ModuleState::Disabled
                )
            {
                Standing::Down
            } else if state
                .observed_spawned_at
                .is_some_and(|spawned_at| spawned_at > request.asked_at)
            {
                Standing::Replaced
            } else if state.state == ModuleState::Running && !state.respawn_pending {
                Standing::Running
            } else {
                Standing::Busy
            },
        )
    }

    /// Why this module may not ask for a restart right now, as `detail.reason`.
    pub(crate) fn self_restart_refusal(&self) -> Result<Option<&'static str>, SuperviseError> {
        let state = lock_snapshot(&self.inner.snapshot)?;
        Ok(if !state.enabled {
            Some("stopping")
        } else {
            match state.state {
                ModuleState::Draining => Some("draining"),
                ModuleState::Stopped | ModuleState::Failed | ModuleState::Disabled => {
                    Some("stopping")
                }
                // A process can register before its start is recorded.
                ModuleState::Starting
                | ModuleState::Restarting
                | ModuleState::Running
                | ModuleState::Unresponsive => None,
            }
        })
    }

    pub(crate) fn allows_overlap(&self) -> Result<bool, SuperviseError> {
        Ok(self.configuration()?.0.overlap == ModuleOverlap::Safe)
    }

    /// The restart of `supervisor.restart`, except that it leaves the crash
    /// budget as it is.
    pub(crate) async fn restart_for_module(&self, reason: &str) -> Result<(), SuperviseError> {
        self.send_restart(None, Some(self.own_name()), Some(reason.to_owned()))
            .await
    }

    /// The swap of `supervisor.swap`.
    pub(crate) async fn swap_for_module(
        &self,
        reason: &str,
    ) -> Result<SwapOutcome, SuperviseError> {
        self.send_swap(None, Some(self.own_name()), Some(reason.to_owned()))
            .await
    }

    fn own_name(&self) -> Principal {
        Principal::Reserved {
            module_id: self.module_id().to_owned(),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        supervise::{update_snapshot, ModuleSpec, RestartPolicy, Supervisor},
        Registry,
    };
    use subc_control::ModuleProtocol;

    #[tokio::test]
    async fn a_module_on_its_way_out_may_not_ask() {
        let supervisor = Supervisor::new_for_test(
            Arc::new(Registry::default()),
            RestartPolicy::new(1, Duration::ZERO),
        );
        let module = supervisor
            .spawn_async(ModuleSpec {
                script: None,
                module_id: "sleeps".into(),
                program: "/bin/sleep".into(),
                args: vec!["60".into()],
                env: vec![],
                reserved: false,
                reserved_prefixes: vec![],
                protocol: ModuleProtocol::None,
                overlap: Default::default(),
                carry_containment: false,
            })
            .await
            .unwrap();
        assert_eq!(module.self_restart_refusal().unwrap(), None);
        let set = |state, enabled| {
            update_snapshot(&module.inner.snapshot, None, |snapshot| {
                snapshot.state = state;
                snapshot.enabled = enabled;
            })
            .unwrap();
            module.self_restart_refusal().unwrap()
        };
        assert_eq!(set(ModuleState::Draining, true), Some("draining"));
        assert_eq!(set(ModuleState::Draining, false), Some("stopping"));
        assert_eq!(set(ModuleState::Stopped, true), Some("stopping"));
        assert_eq!(set(ModuleState::Running, true), None);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_process_started_after_the_request_fulfils_it() {
        let slot = Slot::new(ChildRoster::default());
        let before = Instant::now();
        assert!(!slot.waits_for(before));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(slot.ask("one".into()));
        assert!(!slot.ask("two".into()), "one task watches over both");
        assert!(slot.waits_for(before));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!slot.waits_for(Instant::now()));

        let served = slot.next().unwrap();
        assert_eq!(served.reason, "two");
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!slot.ask("three".into()));
        slot.finish(&served, true);
        assert_eq!(slot.next().unwrap().reason, "three");
        assert_eq!(slot.due(), Some(Instant::now() + INTERVAL));
        slot.forget();
        assert_eq!(slot.next(), None);
        assert!(slot.ask("four".into()), "the first task has ended");
    }
}
