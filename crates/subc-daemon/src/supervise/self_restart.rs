//! The restart that a module asked for with `module.restart_self`.
//!
//! A module asks for a planned restart when it needs a fresh process. This file
//! keeps what one module asked for; `control::self_restart` waits for the right
//! moment and sends the ordinary restart or swap command to the module's actor.
//!
//! All of it lives in memory. A daemon that stops ends its modules as well, so
//! each of them starts anew. An in-place upgrade restarts a module with a
//! waiting request instead of carrying it over (see [`Slot::waits_for`]).

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use subc_protocol::session::RESTART_SELF_OS_PERMISSION_GRANTED;
use tokio::{sync::Notify, time::Instant};

use super::{
    lock_snapshot, ChildRoster, ModuleOverlap, ModuleState, Principal, SuperviseError,
    SupervisedModule, SwapOutcome,
};

/// Each limit uses the same rolling window, measured from the end of the restart.
const INTERVAL: Duration = Duration::from_secs(10 * 60);
const PERMISSION_LIMIT: usize = 3;

/// What a module's terminal record says about a restart it asked for. The
/// reason is quoted because it is the module's own text.
pub(super) fn detail(reason: &str) -> String {
    format!("the module asked for this restart: {reason:?}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    reason: String,
    asked_at: Instant,
    // Two requests can arrive at the same clock reading.
    order: u64,
}

impl Request {
    fn for_permission(&self) -> bool {
        self.reason == RESTART_SELF_OS_PERMISSION_GRANTED
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waiting {
    latest: Request,
    /// The latest request for the other limit, if any.
    other: Option<Request>,
}

impl Waiting {
    pub(crate) fn reason(&self) -> &str {
        &self.latest.reason
    }

    pub(crate) fn drop_fulfilled_by(&mut self, spawned_at: Instant) {
        if self.other.as_ref().is_some_and(|r| r.asked_at < spawned_at) {
            self.other = None;
        }
    }

    fn uses_limit(&self, for_permission: bool) -> bool {
        self.other.is_some() || self.latest.for_permission() == for_permission
    }
}

#[derive(Debug, Default)]
struct State {
    waiting: Option<Waiting>,
    order: u64,
    /// Free-text reasons still share the original limit with declaration changes.
    last_other: Option<Instant>,
    /// The ends of up to three permission restarts, oldest first.
    permission_restarts: VecDeque<Instant>,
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

    /// Keep the latest request for each limit. `true` tells the caller to start
    /// the task that watches over them.
    #[must_use]
    pub(crate) fn ask(&self, reason: String) -> bool {
        let mut state = self.lock();
        state.order += 1;
        let latest = Request {
            reason,
            asked_at: Instant::now(),
            order: state.order,
        };
        let other = state.waiting.take().and_then(|waiting| {
            if latest.for_permission() == waiting.latest.for_permission() {
                waiting.other
            } else {
                Some(waiting.latest)
            }
        });
        state.waiting = Some(Waiting { latest, other });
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

    /// A shared restart has to fit all the limits it will count toward.
    pub(crate) fn due(&self, request: &Waiting) -> Option<Instant> {
        let state = self.lock();
        let declaration = state.last_other.filter(|_| request.uses_limit(false));
        let permission =
            if request.uses_limit(true) && state.permission_restarts.len() == PERMISSION_LIMIT {
                state.permission_restarts.front().copied()
            } else {
                None
            };
        declaration.max(permission).map(|at| at + INTERVAL)
    }

    /// `request` is over. `caused` says that it led to a restart or a swap,
    /// from which the next [`INTERVAL`] counts. A later request stays.
    pub(crate) fn finish(&self, request: &Waiting, caused: bool) {
        let mut state = self.lock();
        if caused {
            let now = Instant::now();
            if request.uses_limit(false) {
                state.last_other = Some(now);
            }
            if request.uses_limit(true) {
                if state.permission_restarts.len() == PERMISSION_LIMIT {
                    state.permission_restarts.pop_front();
                }
                state.permission_restarts.push_back(now);
            }
        }
        if let Some(waiting) = &mut state.waiting {
            let served_through = request.latest.order;
            if waiting.latest.order <= served_through {
                state.waiting = None;
            } else if waiting
                .other
                .as_ref()
                .is_some_and(|r| r.order <= served_through)
            {
                waiting.other = None;
            }
        }
    }

    /// Somebody stops the module: that wins over its own request.
    pub(super) fn forget(&self) {
        self.lock().waiting = None;
        self.changed.notify_one();
    }

    /// Whether a request still waits for the process started at `spawned_at`.
    /// A process that started after the request fulfils it, no matter what
    /// started it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn waits_for(&self, spawned_at: Instant) -> bool {
        self.lock()
            .waiting
            .as_ref()
            .is_some_and(|waiting| waiting.latest.asked_at >= spawned_at)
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
    Running { spawned_at: Option<Instant> },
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
                .is_some_and(|spawned_at| spawned_at > request.latest.asked_at)
            {
                Standing::Replaced
            } else if state.state == ModuleState::Running && !state.respawn_pending {
                Standing::Running {
                    spawned_at: state.observed_spawned_at,
                }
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
    use subc_protocol::session::RESTART_SELF_DECLARATION_CHANGED;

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
        assert_eq!(served.reason(), "two");
        assert!(!slot.ask("three".into()));
        slot.finish(&served, true);
        let next = slot.next().unwrap();
        assert_eq!(next.reason(), "three");
        assert_eq!(slot.due(&next), Some(Instant::now() + INTERVAL));
        slot.forget();
        assert_eq!(slot.next(), None);
        assert!(slot.ask("four".into()), "the first task has ended");
    }

    #[tokio::test(start_paused = true)]
    async fn a_shared_restart_counts_once_toward_each_limit() {
        let declaration = RESTART_SELF_DECLARATION_CHANGED;
        let permission = RESTART_SELF_OS_PERMISSION_GRANTED;
        for reasons in [[permission, declaration], [declaration, permission]] {
            let slot = Slot::new(ChildRoster::default());
            let serve = || {
                let waiting = slot.next().unwrap();
                assert!(slot.due(&waiting).is_none());
                slot.finish(&waiting, true);
                assert!(slot.next().is_none());
            };
            assert!(slot.ask(permission.into()));
            serve();
            assert!(slot.ask(permission.into()));
            serve();

            assert!(slot.ask(reasons[0].into()));
            assert!(!slot.ask(reasons[1].into()));
            assert_eq!(slot.current().unwrap().reason(), reasons[1]);
            serve();

            for reason in reasons {
                assert!(slot.ask(reason.into()));
                assert_eq!(
                    slot.due(&slot.next().unwrap()),
                    Some(Instant::now() + INTERVAL)
                );
                slot.forget();
                assert!(slot.next().is_none());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_process_fulfils_only_the_requests_made_before_it_started() {
        let slot = Slot::new(ChildRoster::default());
        assert!(slot.ask(RESTART_SELF_DECLARATION_CHANGED.into()));
        slot.finish(&slot.next().unwrap(), true);
        assert!(!slot.ask(RESTART_SELF_DECLARATION_CHANGED.into()));
        tokio::time::advance(Duration::from_secs(1)).await;
        let spawned_at = Instant::now();
        assert!(!slot.ask(RESTART_SELF_OS_PERMISSION_GRANTED.into()));

        let mut waiting = slot.next().unwrap();
        assert!(slot.due(&waiting).is_some());
        waiting.drop_fulfilled_by(spawned_at);
        assert_eq!(waiting.reason(), RESTART_SELF_OS_PERMISSION_GRANTED);
        assert!(slot.due(&waiting).is_none());
    }
}
