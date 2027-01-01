//! Supervisor operations for handing child ownership to a replacement image.
//!
//! Lock order: acquire `operation_lock` before inspecting pending adoptions;
//! never acquire `operation_lock` from inside the pending-adoptions lock.

#[cfg(unix)]
pub(crate) mod output {
    use std::{
        fs::File,
        io::{self, Read, Write},
        net::Shutdown,
        os::{fd::OwnedFd, unix::net::UnixStream},
        sync::{Arc, Condvar, Mutex},
    };

    use rustix::{
        event::{poll, PollFd, PollFlags},
        io::fcntl_dupfd_cloexec,
    };
    use tokio::sync::Notify;

    #[derive(Debug)]
    pub(crate) struct OpenPipe {
        pub(crate) fd: OwnedFd,
        pub(crate) tail: Vec<u8>,
    }

    pub(crate) type ParkResult = Result<Arc<OpenPipe>, String>;

    #[derive(Debug, Default)]
    struct State {
        stopped: bool,
        next_request: u64,
        request: Option<u64>,
        ended: [bool; 2],
        drained: [Option<ParkResult>; 2],
    }

    #[derive(Debug)]
    pub(crate) struct Control {
        signal: UnixStream,
        wake: UnixStream,
        state: Mutex<State>,
        resume: Condvar,
        changed: Notify,
    }

    impl Control {
        pub(crate) fn new() -> io::Result<Arc<Self>> {
            let (signal, wake) = UnixStream::pair()?;
            Ok(Arc::new(Self {
                signal,
                wake,
                state: Mutex::default(),
                resume: Condvar::new(),
                changed: Notify::new(),
            }))
        }

        pub(crate) fn stop(&self) {
            let mut state = self.state.lock().unwrap();
            state.stopped = true;
            let _ = self.signal.shutdown(Shutdown::Write);
            self.resume.notify_all();
            self.changed.notify_waiters();
        }

        pub(crate) fn park(self: &Arc<Self>) -> io::Result<Park> {
            let mut state = self.state.lock().unwrap();
            if state.stopped || state.request.is_some() {
                return Err(io::Error::other("capture already stopped or parked"));
            }
            (&self.signal).write_all(&[1])?;
            state.next_request += 1;
            let request = state.next_request;
            state.request = Some(request);
            Ok(Park {
                control: self.clone(),
                request,
            })
        }

        pub(crate) fn read(
            &self,
            file: &mut File,
            buf: &mut [u8],
            tail: &[u8],
            mut queue_barrier: impl FnMut(u64, ParkResult),
        ) -> io::Result<usize> {
            loop {
                let mut fds = [
                    PollFd::new(&*file, PollFlags::IN),
                    PollFd::new(&self.wake, PollFlags::IN),
                ];
                poll(&mut fds, None)?;
                if fds[1].revents().is_empty() {
                    // This thread is the only reader. Readiness means this read
                    // cannot block waiting on the child.
                    return file.read(buf);
                }
                let mut state = self.state.lock().unwrap();
                while !state.stopped {
                    let Some(request) = state.request else { break };
                    let parked = fcntl_dupfd_cloexec(&*file, 3)
                        .map(|fd| {
                            Arc::new(OpenPipe {
                                fd,
                                tail: tail.to_vec(),
                            })
                        })
                        .map_err(|error| error.to_string());
                    queue_barrier(request, parked);
                    state = self
                        .resume
                        .wait_while(state, |state| {
                            !state.stopped && state.request == Some(request)
                        })
                        .unwrap();
                }
                if state.stopped {
                    return Err(io::Error::other(
                        "late child output lost: capture pipe did not close",
                    ));
                }
            }
        }

        /// Called only after earlier lines from this stream reached the log.
        pub(crate) fn drained(&self, stream: usize, request: u64, result: ParkResult) {
            let mut state = self.state.lock().unwrap();
            if state.request == Some(request) {
                state.drained[stream] = Some(result);
                self.changed.notify_waiters();
            }
        }

        /// An absent stream, or an EOF whose final line reached the log.
        pub(crate) fn ended(&self, stream: usize) {
            let mut state = self.state.lock().unwrap();
            state.ended[stream] = true;
            self.changed.notify_waiters();
        }
    }

    /// Keeps both readers suspended at a read boundary. Dropping the lease
    /// resumes the original readers without replaying their buffered tails.
    #[derive(Debug)]
    pub(crate) struct Park {
        control: Arc<Control>,
        request: u64,
    }

    impl Park {
        pub(crate) async fn streams(&self) -> io::Result<[Option<Arc<OpenPipe>>; 2]> {
            loop {
                let changed = self.control.changed.notified();
                {
                    let state = self.control.state.lock().unwrap();
                    if state.stopped || state.request != Some(self.request) {
                        return Err(io::Error::other("capture stopped while parking"));
                    }
                    let stream = |index: usize| {
                        if state.ended[index] {
                            Ok(Some(None))
                        } else {
                            state.drained[index]
                                .as_ref()
                                .map(|result| result.clone().map(Some).map_err(io::Error::other))
                                .transpose()
                        }
                    };
                    if let (Some(stdout), Some(stderr)) = (stream(0)?, stream(1)?) {
                        return Ok([stdout, stderr]);
                    }
                }
                changed.await;
            }
        }
    }

    impl Drop for Park {
        fn drop(&mut self) {
            let mut state = self.control.state.lock().unwrap();
            if state.request != Some(self.request) {
                return;
            }
            if !state.stopped {
                // Only this lease consumes the single wake byte. Readers poll
                // it but never read it; both see the same request.
                let _ = (&self.control.wake).read_exact(&mut [0]);
            }
            state.request = None;
            state.drained = Default::default();
            self.control.resume.notify_all();
        }
    }
}

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{watch, OwnedMutexGuard};

use super::SupervisorHandle;
use subc_protocol::ErrorBody;

#[allow(clippy::too_many_arguments)]
pub(super) async fn paused_command(
    command: super::SupervisorCommand,
    _key: &Arc<()>,
    _spec: &super::ModuleSpec,
    _runtime: &super::SupervisorRuntimeConfig,
    _registry: &super::Registry,
    _liveness: &super::SupervisorProcessLiveness,
    _snapshot: &super::SharedSnapshot,
    _child: &mut Option<super::SupervisedChild>,
    deferred: &mut std::collections::VecDeque<super::SupervisorCommand>,
) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let super::SupervisorCommand::Upgrade { key, request } = command {
        if Arc::ptr_eq(&key, _key) {
            unix::actor_request(
                request, _spec, _runtime, _registry, _liveness, _snapshot, _child,
            )
            .await;
        } else {
            request.refuse_inactive();
        }
        return;
    }
    refuse_and_defer(command, deferred);
}

pub(super) fn refuse_and_defer(
    command: super::SupervisorCommand,
    deferred: &mut std::collections::VecDeque<super::SupervisorCommand>,
) {
    use super::{SuperviseError::UpgradeInProgress, SupervisorCommand::*};
    match command {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Upgrade { request, .. } => request.refuse_inactive(),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        command @ HeldAdoptionResolved { .. } => deferred.push_back(command),
        command @ (ConfigPolicyProbe { .. }
        | ConfigApplyRestart { .. }
        | ConfigUnstampedRestart(_)
        | ConfigDeliveryFailed { .. }) => deferred.push_back(command),
        ApprovedConfiguration { reply, .. }
        | ConfigExitHold { reply }
        | Drain { reply, .. }
        | Retire { reply, .. }
        | Restart { reply, .. }
        | Reload { reply, .. }
        | UpdateConfiguration { reply, .. } => {
            let _ = reply.send(Err(UpgradeInProgress));
        }
        SetEnabled { reply, .. } => {
            let _ = reply.send(Err(UpgradeInProgress));
        }
        Swap { reply, .. } => {
            let _ = reply.send(Err(UpgradeInProgress));
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn defer_exit_publication_command(
    command: super::SupervisorCommand,
    deferred: &mut std::collections::VecDeque<super::SupervisorCommand>,
) -> Option<super::SupervisorCommand> {
    if matches!(
        command,
        super::SupervisorCommand::Upgrade { .. }
            | super::SupervisorCommand::HeldAdoptionResolved { .. }
    ) {
        deferred.push_back(command);
        None
    } else {
        Some(command)
    }
}

#[derive(Debug, Clone)]
pub(super) struct UpgradeState(Arc<UpgradeStateInner>);

#[derive(Debug)]
struct UpgradeStateInner {
    attempt: watch::Sender<Option<Arc<()>>>,
    background: Mutex<usize>,
    dispositions: Mutex<Option<UpgradeReport>>,
    /// Set by a cold boot that found an unfinished resume; reported as
    /// `last_upgrade` when this image ran no resume of its own.
    unfinished_resume: Mutex<Option<serde_json::Value>>,
    #[cfg(test)]
    disposition_changed: tokio::sync::Notify,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    replacements: Mutex<BTreeMap<String, ReplacementTicket>>,
}

impl Default for UpgradeState {
    fn default() -> Self {
        Self(Arc::new(UpgradeStateInner {
            attempt: watch::channel(None).0,
            background: Mutex::default(),
            dispositions: Mutex::new(None),
            unfinished_resume: Mutex::new(None),
            #[cfg(test)]
            disposition_changed: tokio::sync::Notify::new(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            replacements: Mutex::default(),
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    Pending,
    Replacing,
    Resumed,
    Restarted,
    Stopped,
    Blocked,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Clone, Default)]
pub(super) struct ReplacementTicket(Arc<Mutex<Option<ReplacementLaunch>>>);

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
struct ReplacementLaunch {
    spawn: std::sync::Weak<super::RegistrationSpawn>,
    generation: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ReplacementTicket {
    pub(super) fn bind(&self, launch: &Arc<super::RegistrationSpawn>) {
        let mut bound = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if bound.is_none() {
            *bound = Some(ReplacementLaunch {
                spawn: Arc::downgrade(launch),
                generation: launch.authority.spawn_number(),
            });
        }
    }

    fn matches(&self, launch: &Arc<super::RegistrationSpawn>) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|expected| {
                expected.spawn.ptr_eq(&Arc::downgrade(launch))
                    && expected.generation == launch.authority.spawn_number()
            })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Replacing {
    state: UpgradeState,
    module: String,
    ticket: ReplacementTicket,
    outcome: Disposition,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for Replacing {
    fn drop(&mut self) {
        self.state.update(&self.module, self.outcome);
        self.state
            .0
            .replacements
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.module);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Replacing {
    fn restarted(&mut self) {
        self.outcome = Disposition::Restarted;
    }

    /// The module has no process yet, but its actor still tries to start one.
    fn pending(&mut self) {
        self.outcome = Disposition::Pending;
    }
}

/// How long an upgrade report waits for a start that is tried again and again.
/// While a module is pending, the daemon refuses every rescan, every further
/// upgrade and every command for this module, so the report can't wait for a
/// start that never succeeds. The actor goes on trying after this time.
const PENDING_START_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug)]
struct UpgradeReport {
    attempt_id: String,
    started_at_ms: u64,
    modules: BTreeMap<String, Disposition>,
}

impl UpgradeState {
    pub(super) fn background_work(&self) -> Option<BackgroundWork> {
        let mut count = self.0.background.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_active() {
            return None;
        }
        *count += 1;
        Some(BackgroundWork(self.clone()))
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn begin_replacement(&self, module: &str) -> Replacing {
        let ticket = ReplacementTicket::default();
        self.0
            .replacements
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(module.to_owned(), ticket.clone());
        self.update(module, Disposition::Replacing);
        Replacing {
            state: self.clone(),
            module: module.to_owned(),
            ticket,
            // A spawn error is a stopped replacement, not evidence that a new
            // process started. Only a successful launch changes this outcome.
            outcome: Disposition::Stopped,
        }
    }
    pub(super) fn subscribe(&self) -> watch::Receiver<Option<Arc<()>>> {
        self.0.attempt.subscribe()
    }

    fn is_active(&self) -> bool {
        self.0.attempt.borrow().is_some()
    }

    fn disposition(&self, module: &str) -> Option<Disposition> {
        self.0
            .dispositions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()?
            .modules
            .get(module)
            .copied()
    }

    /// Take a pending module without a process out of the report's open entries
    /// once its actor no longer tries to start it, or has tried for too long.
    /// `limit` is the actor's own note of that time.
    pub(super) fn settle_pending_start(
        &self,
        module: &str,
        has_child: bool,
        respawn_pending: bool,
        limit: &mut Option<tokio::time::Instant>,
    ) {
        if has_child || self.disposition(module) != Some(Disposition::Pending) {
            *limit = None;
            return;
        }
        let now = tokio::time::Instant::now();
        let until = *limit.get_or_insert(now + PENDING_START_LIMIT);
        if !respawn_pending || now >= until {
            *limit = None;
            self.update(module, Disposition::Stopped);
        }
    }

    #[allow(dead_code)] // The resume bootstrap owns the report's initial cohort.
    pub(super) fn update(&self, module: &str, disposition: Disposition) {
        if let Some(report) = self
            .0
            .dispositions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            report.modules.insert(module.to_owned(), disposition);
        }
        #[cfg(test)]
        self.0.disposition_changed.notify_waiters();
    }
}

pub(super) struct BackgroundWork(UpgradeState);

impl Drop for BackgroundWork {
    fn drop(&mut self) {
        *self
            .0
             .0
            .background
            .lock()
            .unwrap_or_else(|p| p.into_inner()) -= 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LifecycleRefusal {
    UpgradeBusy,
    AwaitingAdoption,
}

impl LifecycleRefusal {
    pub(crate) fn body(self) -> ErrorBody {
        let (code, reason, message) = match self {
            Self::UpgradeBusy => ("upgrade_busy", "upgrade", "daemon upgrade is in progress"),
            Self::AwaitingAdoption => (
                "module_reloading",
                "daemon_upgrade",
                "module is awaiting daemon upgrade recovery",
            ),
        };
        ErrorBody {
            code: code.into(),
            message: message.into(),
            detail: Some(serde_json::json!({"reason": reason})),
        }
    }
}

impl SupervisorHandle {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn upgrade_active(&self) -> bool {
        self.upgrade_state.is_active()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn restart_announcements(&self) -> super::restart_intent::RestartAnnouncements {
        let intent = self.restart_intent();
        intent.for_upgrade(intent.now())
    }

    /// Ends the series of restart announcements for an upgrade that starts now.
    /// `false`, and nothing changed, if one came after the `seen` ones.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn end_restart_announcements(&self, seen: u64) -> bool {
        self.restart_intent().upgrade_starts(seen)
    }
    pub(crate) fn adoption_blocks(&self, module: &str) -> bool {
        self.pending_adoptions.contains(module)
            || matches!(
                self.upgrade_state.disposition(module),
                Some(Disposition::Blocked | Disposition::Pending | Disposition::Replacing)
            )
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn adoption_hello_allowed(
        &self,
        module: &str,
        channel: Option<&Arc<super::RegistrationSpawn>>,
        nonce: Option<&str>,
    ) -> bool {
        if !self.adoption_blocks(module) {
            return true;
        }
        if self.upgrade_state.disposition(module) == Some(Disposition::Replacing) {
            let ticket = self
                .upgrade_state
                .0
                .replacements
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(module)
                .cloned();
            let launch = channel
                .cloned()
                .or_else(|| nonce.and_then(|nonce| self.nonce_hello_spawn(module, nonce)));
            return ticket
                .zip(launch)
                .is_some_and(|(ticket, launch)| ticket.matches(&launch));
        }
        false
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn adoption_hello_allowed(
        &self,
        module: &str,
        _: Option<&Arc<super::RegistrationSpawn>>,
        _: Option<&str>,
    ) -> bool {
        !self.adoption_blocks(module)
    }

    pub(crate) fn lifecycle_refusal(&self, module: Option<&str>) -> Option<LifecycleRefusal> {
        if self.upgrade_state.is_active() {
            return Some(LifecycleRefusal::UpgradeBusy);
        }
        let adopting = match module {
            Some(module) => self.adoption_blocks(module),
            None => !self.pending_adoptions.is_empty() || self.unresolved_dispositions(),
        };
        adopting.then_some(LifecycleRefusal::AwaitingAdoption)
    }

    fn unresolved_dispositions(&self) -> bool {
        self.upgrade_state
            .0
            .dispositions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|report| {
                report.modules.values().any(|disposition| {
                    matches!(
                        disposition,
                        Disposition::Blocked | Disposition::Pending | Disposition::Replacing
                    )
                })
            })
    }

    /// Preserve normal operation serialization, but do not queue behind an
    /// upgrade or admit an operation that would touch a pending/held child.
    ///
    /// An operation on a module that stops for an update waits here for the end
    /// of the stop. It doesn't have the lock meanwhile, so that the operations on
    /// other modules go on.
    pub(crate) async fn lifecycle_operation(
        &self,
        module: Option<&str>,
    ) -> Result<OwnedMutexGuard<()>, LifecycleRefusal> {
        loop {
            let guard = self.next_lifecycle_operation(module).await?;
            let Some(stopping) = module
                .and_then(|module| self.get(module))
                .and_then(|module| module.update_stop_underway())
            else {
                return Ok(guard);
            };
            drop(guard);
            drop(stopping.lock().await);
        }
    }

    async fn next_lifecycle_operation(
        &self,
        module: Option<&str>,
    ) -> Result<OwnedMutexGuard<()>, LifecycleRefusal> {
        let mut attempts = self.upgrade_state.subscribe();
        let lock = self.operation_lock().lock_owned();
        tokio::pin!(lock);
        loop {
            if let Some(refusal) = self.lifecycle_refusal(module) {
                return Err(refusal);
            }
            tokio::select! {
                biased;
                _ = attempts.changed() => {},
                guard = &mut lock => return match self.lifecycle_refusal(module) {
                    Some(refusal) => Err(refusal),
                    None => Ok(guard),
                },
            }
        }
    }

    /// A cold boot that found a fresh record of an unfinished resume reports
    /// it here, so `server.describe` can name the attempt as `last_upgrade`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn record_unfinished_resume(&self, report: serde_json::Value) {
        *self
            .upgrade_state
            .0
            .unfinished_resume
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(report);
    }

    /// The resume bootstrap initializes the whole cohort before accepting traffic.
    #[allow(dead_code)]
    pub(crate) fn begin_resume_report(
        &self,
        attempt_id: String,
        started_at_ms: u64,
        modules: impl IntoIterator<Item = String>,
    ) {
        *self
            .upgrade_state
            .0
            .dispositions
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(UpgradeReport {
            attempt_id,
            started_at_ms,
            modules: modules
                .into_iter()
                .map(|module| (module, Disposition::Pending))
                .collect(),
        });
    }

    /// The describe operation reads this report from the replacement image.
    #[allow(dead_code)]
    pub(crate) fn resume_report(&self) -> Option<serde_json::Value> {
        let report = self
            .upgrade_state
            .0
            .dispositions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(report) = report.as_ref() else {
            return self
                .upgrade_state
                .0
                .unfinished_resume
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
        };
        let pending = report
            .modules
            .values()
            .any(|d| matches!(d, Disposition::Pending | Disposition::Replacing));
        let modules: Vec<_> = report
            .modules
            .iter()
            .map(|(id, disposition)| {
                let disposition = if *disposition == Disposition::Replacing {
                    Disposition::Pending
                } else {
                    *disposition
                };
                serde_json::json!({"id": id, "disposition": disposition})
            })
            .collect();
        Some(serde_json::json!({
            "attempt_id": report.attempt_id,
            "started_at_ms": report.started_at_ms,
            "outcome": if pending { "pending" } else { "upgraded" },
            "modules": modules,
        }))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl super::Supervisor {
    pub(crate) fn retained_children(&self) -> crate::child_roster::RetainedView {
        self.child_roster.retained_view()
    }

    /// The roster a cold boot's hold on an unfinished resume's carried
    /// children settles its rows through.
    pub(crate) fn roster(&self) -> crate::child_roster::ChildRoster {
        self.child_roster.clone()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    // The upgrade control operation and the resume bootstrap call this module.
    #![allow(dead_code)]
    use super::{output, Disposition};
    use crate::{
        child_output, live_children,
        supervise::{spawn::RegisteredConfiguredModule, *},
    };
    use handover::{
        CarriedContainerWitness, ChildWitness, ContainmentWitness, FileIdentity, HexBytes,
        ProgramKey, RegistrationSpawnKind, StreamWitness,
    };
    use rustix::process::{Pid, Signal, WaitOptions};
    #[cfg(any(target_os = "linux", test))]
    use std::path::Path;
    use std::{
        collections::BTreeMap,
        io,
        os::fd::{AsRawFd, OwnedFd},
        task::{Context, Poll, Waker},
    };
    use tokio::{
        io::{unix::AsyncFd, Interest},
        sync::OwnedMutexGuard,
        task::JoinSet,
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum UpgradeBusy {
        ModuleLifecycle,
        Upgrade,
    }

    /// The old-image upgrade operation owns this token from admission through
    /// exec or unwind. Queued actor commands carry its identity, not its guard.
    pub(crate) struct UpgradeAttempt {
        supervisor: SupervisorHandle,
        key: Arc<()>,
        _guard: OwnedMutexGuard<()>,
    }

    impl Drop for UpgradeAttempt {
        fn drop(&mut self) {
            self.supervisor.upgrade_state.0.attempt.send_replace(None);
        }
    }

    impl SupervisorHandle {
        /// Whether `begin_upgrade` would refuse now. It changes nothing and
        /// keeps no lock after it returns.
        pub(crate) fn check_upgrade(&self) -> Result<(), UpgradeBusy> {
            self.upgrade_exclusivity().map(drop)
        }

        pub(crate) fn begin_upgrade(&self) -> Result<UpgradeAttempt, UpgradeBusy> {
            let (background, guard) = self.upgrade_exclusivity()?;
            let key = Arc::new(());
            self.upgrade_state.0.attempt.send_replace(Some(key.clone()));
            drop(background);
            Ok(UpgradeAttempt {
                supervisor: self.clone(),
                key,
                _guard: guard,
            })
        }

        /// The one list of module activity that refuses an upgrade. The caller
        /// publishes its attempt while still holding the background count, so
        /// no background work can start in between.
        fn upgrade_exclusivity(
            &self,
        ) -> Result<(std::sync::MutexGuard<'_, usize>, OwnedMutexGuard<()>), UpgradeBusy> {
            let guard = self.operation_lock().try_lock_owned().map_err(|_| {
                if self.upgrade_state.is_active() {
                    UpgradeBusy::Upgrade
                } else {
                    UpgradeBusy::ModuleLifecycle
                }
            })?;
            if !self.pending_adoptions.is_empty() || self.unresolved_dispositions() {
                return Err(UpgradeBusy::Upgrade);
            }
            // A stop for an update goes on without the lock.
            if self
                .list()
                .iter()
                .any(|module| module.update_stop_underway().is_some())
            {
                return Err(UpgradeBusy::ModuleLifecycle);
            }
            let background = self
                .upgrade_state
                .0
                .background
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if *background != 0 {
                return Err(UpgradeBusy::ModuleLifecycle);
            }
            if !self
                .swaps
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
            {
                return Err(UpgradeBusy::ModuleLifecycle);
            }
            Ok((background, guard))
        }
    }

    #[derive(Debug)]
    pub(in crate::supervise) enum ActorRequest {
        /// `None` keeps the module out of the handover. The new image then
        /// treats it as at a cold start: it follows the settings.
        Select(oneshot::Sender<io::Result<Option<Selection>>>),
        Stop(oneshot::Sender<io::Result<()>>),
        Park(oneshot::Sender<io::Result<output::Park>>),
        Restart(oneshot::Sender<io::Result<bool>>),
        Exited(oneshot::Sender<io::Result<bool>>),
        RestartAnnounced {
            deadline: Instant,
            reply: oneshot::Sender<io::Result<AnnouncedRestart>>,
        },
    }

    #[derive(Debug)]
    pub(crate) struct AnnouncedRestart {
        pub(crate) release_failed: Option<io::Error>,
        /// As the answer of `restart_stopped`.
        pub(crate) replacement: io::Result<bool>,
    }

    impl ActorRequest {
        pub(in crate::supervise) fn refuse_running_swap(self, module: &str) {
            self.refuse(format!("upgrade busy: module '{module}' is swapping"));
        }

        pub(in crate::supervise) fn refuse_inactive(self) {
            self.refuse("upgrade attempt no longer owns the supervisor".into());
        }

        fn refuse(self, detail: String) {
            let busy = || io::Error::new(io::ErrorKind::WouldBlock, detail);
            match self {
                Self::Select(reply) => {
                    let _ = reply.send(Err(busy()));
                }
                Self::Stop(reply) => {
                    let _ = reply.send(Err(busy()));
                }
                Self::RestartAnnounced { reply, .. } => {
                    let _ = reply.send(Err(busy()));
                }
                Self::Restart(reply) => {
                    let _ = reply.send(Err(busy()));
                }
                Self::Park(reply) => {
                    let _ = reply.send(Err(busy()));
                }
                Self::Exited(reply) => {
                    let _ = reply.send(Err(busy()));
                }
            }
        }
    }

    #[derive(Debug)]
    pub(in crate::supervise) enum Selection {
        Carried(Box<ChildWitness>),
        Restarting,
        Stopped,
    }

    #[derive(Default)]
    pub(crate) struct SelectedCohort {
        pub(crate) carried: BTreeMap<String, ChildWitness>,
        pub(crate) restarting: Vec<String>,
        pub(crate) stopped: Vec<String>,
        pub(crate) config_enabled: BTreeMap<String, bool>,
    }

    pub(crate) struct ParkedChild {
        pub(crate) witness: ChildWitness,
        // Keep descriptors and the suspension lease alive until exec, or drop
        // them to resume the original readers during unwind.
        _streams: [Option<Arc<output::OpenPipe>>; 2],
        _park: output::Park,
    }

    impl UpgradeAttempt {
        fn fan_out<T: Send + 'static>(
            &self,
            ids: impl IntoIterator<Item = String>,
            request: impl Fn(oneshot::Sender<T>) -> ActorRequest,
        ) -> JoinSet<(String, io::Result<T>)> {
            let mut tasks = JoinSet::new();
            for id in ids {
                let module = self.supervisor.get(&id);
                let key = self.key.clone();
                let (reply, received) = oneshot::channel();
                let request = request(reply);
                tasks.spawn(async move {
                    let result = async {
                        let Some(module) = module else {
                            return Err(io::Error::other("module left supervision"));
                        };
                        module
                            .inner
                            .commands
                            .send(SupervisorCommand::Upgrade { key, request })
                            .await
                            .map_err(|_| io::Error::other("module supervisor is closed"))?;
                        received.await.map_err(|_| {
                            io::Error::other("module supervisor did not answer upgrade")
                        })
                    }
                    .await;
                    (id, result)
                });
            }
            tasks
        }

        /// The upgrade operation snapshots the actors before any notices or stops.
        pub(crate) async fn select(&self) -> io::Result<SelectedCohort> {
            let modules = self
                .supervisor
                .modules
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .values()
                .cloned()
                .collect::<Vec<_>>();
            let mut selected = SelectedCohort::default();
            let mut ids = Vec::new();
            for module in modules {
                let id = module.module_id().to_owned();
                let stopped = module.inner.commands.is_closed()
                    && lock_snapshot(&module.inner.snapshot).is_ok_and(|state| {
                        !state.process_alive
                            && !state.respawn_pending
                            && matches!(
                                state.state,
                                ModuleState::Stopped | ModuleState::Disabled | ModuleState::Failed
                            )
                    });
                if stopped {
                    selected.config_enabled.insert(
                        id.clone(),
                        module.configured_enabled().map_err(io::Error::other)?,
                    );
                    selected.stopped.push(id);
                } else {
                    ids.push(id);
                }
            }
            let mut tasks = self.fan_out(ids, ActorRequest::Select);
            while let Some(result) = tasks.join_next().await {
                let (id, selection) = result?;
                let selection = selection??;
                if selection.is_some() {
                    let module = self
                        .supervisor
                        .get(&id)
                        .ok_or_else(|| io::Error::other("selected module left supervision"))?;
                    selected.config_enabled.insert(
                        id.clone(),
                        module.configured_enabled().map_err(io::Error::other)?,
                    );
                }
                match selection {
                    Some(Selection::Carried(witness)) => {
                        selected.carried.insert(id, *witness);
                    }
                    Some(Selection::Restarting) => selected.restarting.push(id),
                    Some(Selection::Stopped) => selected.stopped.push(id),
                    None => {}
                }
            }
            selected.restarting.sort();
            selected.stopped.sort();
            Ok(selected)
        }

        async fn operate(
            &self,
            ids: Vec<String>,
            request: impl Fn(oneshot::Sender<io::Result<()>>) -> ActorRequest,
        ) -> BTreeMap<String, io::Result<()>> {
            self.fan_out(ids, request)
                .join_all()
                .await
                .into_iter()
                .map(|(id, result)| (id, result.and_then(|result| result)))
                .collect()
        }

        /// The old image stops the whole restarting cohort concurrently.
        pub(crate) async fn stop_restarting(
            &self,
            ids: Vec<String>,
        ) -> BTreeMap<String, io::Result<()>> {
            self.operate(ids, ActorRequest::Stop).await
        }

        /// The old image restarts stopped modules on unwind without counting
        /// these starts toward their crash-restart limit. `true` means that the
        /// module runs, or that its actor starts it as soon as the settings
        /// owner is free. `false` means that it stays off for now: it is
        /// disabled or waits for an approval.
        pub(crate) async fn restart_stopped(
            &self,
            ids: Vec<String>,
        ) -> BTreeMap<String, io::Result<bool>> {
            self.fan_out(ids, ActorRequest::Restart)
                .join_all()
                .await
                .into_iter()
                .map(|(id, result)| (id, result.and_then(|result| result)))
                .collect()
        }

        /// During unwind, wait for announced modules to exit, using their
        /// original deadline if any do not react to the closed connection.
        pub(crate) async fn restart_announced(
            &self,
            ids: Vec<String>,
            deadline: Instant,
        ) -> BTreeMap<String, io::Result<AnnouncedRestart>> {
            self.fan_out(ids, |reply| ActorRequest::RestartAnnounced {
                deadline,
                reply,
            })
            .join_all()
            .await
            .into_iter()
            .map(|(id, result)| (id, result.and_then(|result| result)))
            .collect()
        }

        /// Immediately before writing the handover, reap children which exited
        /// after selection. The writer adds these ids to `restarting`.
        pub(crate) async fn remove_exited(
            &self,
            parked: &mut Vec<ParkedChild>,
        ) -> io::Result<Vec<String>> {
            let mut requests = self.fan_out(
                parked
                    .iter()
                    .map(|child| child.witness.module_id.clone())
                    .collect::<Vec<_>>(),
                ActorRequest::Exited,
            );
            let mut exited = Vec::new();
            while let Some(result) = requests.join_next().await {
                let (id, result) = result?;
                if result?? {
                    exited.push(id);
                }
            }
            exited.sort();
            parked.retain(|child| exited.binary_search(&child.witness.module_id).is_err());
            for result in self.stop_restarting(exited.clone()).await.into_values() {
                result?;
            }
            Ok(exited)
        }

        /// The old image gets a single two-second budget for every reader and writer barrier.
        /// Dropping the returned leases, including on error, unconditionally resumes capture.
        pub(crate) async fn park(
            &self,
            mut carried: BTreeMap<String, ChildWitness>,
        ) -> io::Result<Vec<ParkedChild>> {
            tokio::time::timeout(Duration::from_secs(2), async {
                let mut requests = self.fan_out(
                    carried.keys().cloned().collect::<Vec<_>>(),
                    ActorRequest::Park,
                );
                let mut drains = JoinSet::<io::Result<ParkedChild>>::new();
                while let Some(result) = requests.join_next().await {
                    let (id, park) = result?;
                    let park = park??;
                    let mut witness = carried.remove(&id).expect("one park request per actor");
                    drains.spawn(async move {
                        let streams = park.streams().await?;
                        let stream = |index: usize| {
                            streams[index]
                                .as_ref()
                                .map_or(StreamWitness::Ended {}, |open| StreamWitness::Open {
                                    fd: open.fd.as_raw_fd(),
                                    tail: open.tail.clone(),
                                })
                        };
                        witness.stdout = stream(0);
                        witness.stderr = stream(1);
                        Ok(ParkedChild {
                            witness,
                            _streams: streams,
                            _park: park,
                        })
                    });
                }
                let mut parked = Vec::new();
                while let Some(result) = drains.join_next().await {
                    parked.push(result??);
                }
                parked.sort_by(|a, b| a.witness.module_id.cmp(&b.witness.module_id));
                Ok(parked)
            })
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "child output did not park within two seconds",
                )
            })?
        }
    }

    /// An approved digest as the handover carries it: the 64 hex characters
    /// without the `sha256:` in front of them. The writer and the reader both
    /// use this form.
    fn admission_base_digest(base: &subc_config::Digest) -> Option<HexBytes<32>> {
        HexBytes::from_hex(base.as_str().strip_prefix("sha256:")?.as_bytes())
    }

    fn select_child(
        child: &SupervisedChild,
        registry: &Registry,
        supervisor: Option<&SupervisorHandle>,
    ) -> Option<ChildWitness> {
        let registration = child.registration_spawn.as_ref()?;
        // A module that registered by presenting its launch nonce, rather
        // than over the inherited registration channel, has closed that
        // unused channel. Its durable token and current registry slot still
        // identify a registered primary.
        if child.capture_stop.is_none()
            || registry
                .get_module(&registration.module_id)
                .ok()
                .flatten()
                .is_none()
        {
            return None;
        }
        let unstamped_origin = registration.authority.carried_launch_origin();
        let witnesses = registration.resume_witnesses.lock().ok()?;
        let witnesses = witnesses.as_ref().filter(|witnesses| witnesses.opted_in)?;
        let start_time = child.process_start_time?;
        let pid = child.pid;
        #[cfg(target_os = "linux")]
        let _pidfd = open_watch(pid).ok()?;
        #[cfg(target_os = "linux")]
        let cgroup = match &child.subtree_target {
            crate::subtree_resources::Target::Cgroup(path) => {
                // The next image finds a carried cgroup container by its
                // recorded row, so its witness is that of any other cgroup.
                let container = child
                    .child
                    .container()
                    .filter(|container| container.cgroup().is_some());
                if container
                    .as_ref()
                    .is_some_and(|container| !container.cgroup_can_be_handed_over())
                {
                    return None;
                }
                match child.child.verified_adoptee() {
                    Some(verified) if container.is_none() => match &verified.containment {
                        Containment::Cgroup(target) => target.witness(pid),
                        _ => None,
                    },
                    _ => CgroupTarget::capture(path)
                        .ok()
                        .and_then(|target| target.witness(pid)),
                }
            }
            _ => None,
        };
        #[cfg(target_os = "macos")]
        let cgroup = None;
        // A module that keeps its container across restarts runs in the
        // container's pinned process group, not in a group of its own.
        let carried_container = cgroup
            .is_none()
            .then(|| child.child.container())
            .flatten()
            .filter(|container| container.group().is_some())
            .map(|container| container.handover_witness(pid));
        let containment = match &carried_container {
            Some(None) => return None,
            Some(Some(carried)) => ContainmentWitness::ProcessGroup {
                leader_pid: carried.pin_pid,
                leader_start_time: carried.created_start_time,
            },
            None => cgroup.or_else(|| {
                child
                    .child
                    .plain_group
                    .as_ref()
                    .filter(|_| subc_os::process_group::pgid(pid).ok().flatten() == Some(pid))
                    .map(|_| ContainmentWitness::ProcessGroup {
                        leader_pid: pid,
                        leader_start_time: start_time,
                    })
            })?,
        };
        let carried_container = carried_container.flatten();
        Some(ChildWitness {
            module_id: registration.module_id.clone(),
            pid,
            start_time,
            spawn_generation: registration.authority.spawn_number(),
            containment,
            resume_token_sha256: HexBytes(witnesses.resume_token_sha256),
            launch_nonce_sha256: witnesses
                .handover_nonce_hash(supervisor, registration)
                .map(HexBytes),
            launch_spec_digest: HexBytes(child.launch_spec_digest.0),
            // The nonce's use isn't handed over, so neither is the rest of what
            // would let the next image take this process under an approval.
            start_digest: child
                .start_digest
                .filter(|_| !registration.has_nonce_consumer())
                .map(|digest| HexBytes(digest.0)),
            first_settings_digest: None,
            spawned_file_identity: child.spawned_file_identity.as_ref().map(|identity| {
                FileIdentity {
                    device: identity.device,
                    inode: identity.inode,
                }
            }),
            program_key: ProgramKey {
                incarnation: registration.binding_key.incarnation.clone(),
                channel_launch_seq: registration.binding_key.channel_launch_seq,
            },
            admission_base_digest: child
                .admission_base
                .as_ref()
                .and_then(admission_base_digest),
            store_gated: child.live_program_binding.is_some(),
            // Selection runs only on the actor's current child, after any
            // promoted candidate has replaced the incumbent and the swap ended.
            registration_spawn_kind: RegistrationSpawnKind::Plain,
            provider_declarations: witnesses.provider_declarations.clone(),
            spawned_at_ms: child.spawned_at_ms,
            stdout: StreamWitness::Ended {},
            stderr: StreamWitness::Ended {},
            carried_container,
            unstamped_origin,
        })
    }

    /// The digest of the settings that this process was given first, by
    /// whichever service started it.
    async fn first_settings(
        child: &SupervisedChild,
        runtime: &SupervisorRuntimeConfig,
        registry: &Registry,
    ) -> Option<[u8; 32]> {
        let spawn = child.registration_spawn.as_ref()?;
        if let Some(handed_over) = spawn.handed_over_settings() {
            return handed_over;
        }
        let connection = registry
            .get_module(&spawn.module_id)
            .ok()
            .flatten()?
            .connection_id;
        let owner = &runtime.config_delivery.as_ref()?.0;
        owner
            .on_blocking(move |owner| owner.first_settings(connection))
            .await
            .ok()
            .flatten()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn actor_request(
        request: ActorRequest,
        spec: &ModuleSpec,
        runtime: &SupervisorRuntimeConfig,
        registry: &Registry,
        liveness: &SupervisorProcessLiveness,
        snapshot: &SharedSnapshot,
        child: &mut Option<SupervisedChild>,
    ) {
        match request {
            ActorRequest::Select(reply) => {
                let settings = match child {
                    Some(child) => first_settings(child, runtime, registry).await,
                    None => None,
                };
                let selected = child
                    .as_mut()
                    .map(|child| match child.child.try_wait() {
                        // The new image wouldn't know that the module still
                        // waits for a restart, so this upgrade does it.
                        Ok(None) if runtime.self_restart.waits_for(child.spawned_at) => {
                            Selection::Restarting
                        }
                        Ok(None) => {
                            match select_child(child, registry, runtime.supervisor_handle.as_ref())
                            {
                                Some(mut witness) => {
                                    witness.first_settings_digest = settings.map(HexBytes);
                                    Selection::Carried(Box::new(witness))
                                }
                                None => Selection::Restarting,
                            }
                        }
                        _ => Selection::Restarting,
                    })
                    .or_else(|| {
                        lock_snapshot(snapshot).ok().and_then(|state| {
                            if state.enabled && state.respawn_pending {
                                Some(Selection::Restarting)
                            } else if state.waits_to_start_later() {
                                None
                            } else {
                                Some(Selection::Stopped)
                            }
                        })
                    });
                let _ = reply.send(Ok(selected));
            }
            ActorRequest::Park(reply) => {
                let result = child
                    .as_ref()
                    .and_then(|child| child.capture_stop.as_ref())
                    .ok_or_else(|| io::Error::other("carried child has no capture control"))
                    .and_then(child_output::StopReaders::park);
                let _ = reply.send(result);
            }
            ActorRequest::Exited(reply) => {
                let result = child.as_mut().map_or(Ok(true), |child| {
                    child.child.try_wait().map(|status| status.is_some())
                });
                let _ = reply.send(result);
            }
            ActorRequest::Stop(reply) => {
                let result = async {
                    let notice = begin_forwarding_drain_if_configured(
                        spec,
                        runtime,
                        registry,
                        snapshot,
                        None,
                        RouteCloseReason::DaemonShutdown,
                    )
                    .await?;
                    drain::drain_for_upgrade(spec, runtime, registry, snapshot, child, notice).await
                }
                .await;
                if child.is_none() {
                    containment::terminate(&runtime.child_roster.containment).await;
                    liveness.untrack_if_current(&spec.module_id, snapshot);
                }
                let _ = reply.send(result.map_err(io::Error::other));
            }
            ActorRequest::Restart(reply) => {
                let result = if child.is_none()
                    && lock_snapshot(snapshot).is_ok_and(|state| state.enabled)
                {
                    start_after_unwind(spec, runtime, liveness, snapshot, child).await
                } else {
                    Ok(false)
                };
                let _ = reply.send(result);
            }
            ActorRequest::RestartAnnounced { deadline, reply } => {
                let result: io::Result<AnnouncedRestart> = async {
                    if let Some(active) = child.as_mut() {
                        match tokio::time::timeout_at(deadline, active.wait()).await {
                            Ok(status) => {
                                status?;
                            }
                            Err(_) => {
                                let recorded = active
                                    .roster_guard
                                    .as_ref()
                                    .and_then(|guard| guard.recorded_identity())
                                    .ok_or_else(|| {
                                        io::Error::other("announced child has no recorded identity")
                                    })?;
                                if let Some(verified) = active.child.verified_adoptee() {
                                    verified.signal(Signal::KILL)?;
                                } else {
                                    let containment = if active.child.plain_group.is_some() {
                                        Containment::Group
                                    } else { Containment::LeaderOnly };
                                    VerifiedChild { recorded: recorded.child, containment, reaped: Mutex::default(), #[cfg(test)] signal_attempts: Default::default(), #[cfg(test)] kill_identity_sample: Mutex::default(), #[cfg(test)] signal_refusal: Mutex::default() }.signal(Signal::KILL)?;
                                }
                                 timeout(drain::UPGRADE_KILL_GRACE, active.wait()).await
                                     .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "announced child did not exit within the kill grace; child remains owned"))??;
                            }
                        }
                    }
                    let release_failed = drain::drain_for_upgrade(spec, runtime, registry, snapshot, child, StopNotice::SentOverConnection)
                        .await.err().map(io::Error::other);
                    if child.is_some() {
                        return Err(release_failed.unwrap_or_else(|| io::Error::other("announced child is still owned")));
                    }
                    let replacement = start_after_unwind(spec, runtime, liveness, snapshot, child).await;
                    Ok(AnnouncedRestart { release_failed, replacement })
                }
                .await;
                if result
                    .as_ref()
                    .is_err_and(|error| error.kind() != io::ErrorKind::TimedOut)
                    && child
                        .as_ref()
                        .is_some_and(|child| child.child.verified_adoptee().is_some())
                {
                    *child = None;
                }
                let _ = reply.send(result);
            }
        }
    }

    /// Start a module that a failed upgrade had stopped. The answer is that of
    /// `restart_stopped`. It doesn't wait for a start that was put off.
    async fn start_after_unwind(
        spec: &ModuleSpec,
        runtime: &SupervisorRuntimeConfig,
        liveness: &SupervisorProcessLiveness,
        snapshot: &SharedSnapshot,
        child: &mut Option<SupervisedChild>,
    ) -> io::Result<bool> {
        let failure = runtime.failure_context(true);
        match restart::start_child(spec, runtime, liveness, snapshot, child, &failure).await {
            Ok(()) => Ok(true),
            Err(SuperviseError::ConfigHeld { .. }) => Ok(respawn_still_pending(snapshot)),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    /// Start the replacement of a carried module and report what became of it.
    async fn spawn_replacement(
        spec: &ModuleSpec,
        runtime: &SupervisorRuntimeConfig,
        liveness: &SupervisorProcessLiveness,
        snapshot: &SharedSnapshot,
        child: &mut Option<SupervisedChild>,
        failure: &FailureContext,
    ) -> Result<(), SuperviseError> {
        let mut replacing = runtime
            .supervisor_handle
            .as_ref()
            .map(|handle| handle.upgrade_state.begin_replacement(&spec.module_id));
        let mut runtime = runtime.clone();
        runtime.replacement_ticket = replacing.as_ref().map(|replacing| replacing.ticket.clone());
        let result = restart::start_child(spec, &runtime, liveness, snapshot, child, failure).await;
        if let Some(replacing) = &mut replacing {
            if child.is_some() {
                replacing.restarted();
            } else if respawn_still_pending(snapshot) {
                replacing.pending();
            }
        }
        result
    }

    /// Make a scheduled start. If an upgrade report still waits for this module,
    /// only the process started here may register, and the report learns of it.
    pub(in crate::supervise) async fn admit_scheduled_child(
        spec: &ModuleSpec,
        runtime: &SupervisorRuntimeConfig,
        snapshot: &SharedSnapshot,
        kind: RespawnKind,
    ) -> Result<SupervisedChild, SuperviseError> {
        let id = &spec.module_id;
        let Some(mut replacing) = runtime
            .supervisor_handle
            .as_ref()
            .filter(|handle| handle.upgrade_state.disposition(id) == Some(Disposition::Pending))
            .map(|handle| handle.upgrade_state.begin_replacement(id))
        else {
            return admit_running_child_async(spec, runtime, snapshot, kind).await;
        };
        let mut runtime = runtime.clone();
        runtime.replacement_ticket = Some(replacing.ticket.clone());
        let result = admit_running_child_async(spec, &runtime, snapshot, kind).await;
        if result.is_ok() {
            replacing.restarted();
        } else {
            // The actor may try again. If it doesn't, it settles the entry.
            replacing.pending();
        }
        result
    }

    pub(in crate::supervise) async fn held_resolved(
        spec: &ModuleSpec,
        runtime: &SupervisorRuntimeConfig,
        snapshot: &SharedSnapshot,
        liveness: &SupervisorProcessLiveness,
        child: &mut Option<SupervisedChild>,
        restart: bool,
    ) {
        let Some(handle) = &runtime.supervisor_handle else {
            return;
        };
        let id = &spec.module_id;
        if handle.upgrade_state.disposition(id) != Some(Disposition::Blocked) || child.is_some() {
            return;
        }
        let enabled = lock_snapshot(snapshot).is_ok_and(|state| state.enabled);
        let failure = runtime.failure_context(true);
        if restart
            && enabled
            && !runtime.child_roster.is_closed()
            && release_dead_registration(
                &runtime.registry,
                runtime.forwarding.as_deref(),
                snapshot,
                id,
                &failure,
            )
            .await
            .is_ok()
        {
            if let Err(error) =
                spawn_replacement(spec, runtime, liveness, snapshot, child, &failure).await
            {
                warn!(module_id = %id, %error, "planned restart after Held child failed");
            }
        } else {
            let _ = update_snapshot(snapshot, Some(id), |state| {
                state.state = if state.enabled {
                    ModuleState::Stopped
                } else {
                    ModuleState::Disabled
                };
                clear_current_process_facts(state);
            });
            handle.upgrade_state.update(id, Disposition::Stopped);
        }
    }

    fn open_watch(pid: u32) -> io::Result<OwnedFd> {
        #[cfg(target_os = "linux")]
        {
            use rustix::process::{pidfd_open, Pid, PidfdFlags};
            Ok(pidfd_open(
                Pid::from_raw(i32::try_from(pid).map_err(io::Error::other)?)
                    .ok_or_else(|| io::Error::other("invalid child pid"))?,
                PidfdFlags::empty(),
            )?)
        }
        #[cfg(target_os = "macos")]
        subc_os::child_exit::watch_owned_child(pid)
    }

    fn async_watch(pid: u32) -> io::Result<Arc<AsyncFd<OwnedFd>>> {
        // A macOS kernel event queue can itself be watched for reads, not writes.
        AsyncFd::with_interest(open_watch(pid)?, Interest::READABLE).map(Arc::new)
    }

    /// Read the exit status after the watcher reported the exit. macOS sends that
    /// report up to about 10 ms before the status can be read, and sends it only
    /// once: whoever goes back to waiting for a report waits forever. So this asks
    /// again until the status is there, less and less often in case the report
    /// was a false one.
    async fn exit_after_report(
        mut observe: impl FnMut() -> io::Result<Option<ExitStatus>>,
    ) -> io::Result<ExitStatus> {
        let mut pause = Duration::from_millis(1);
        loop {
            if let Some(status) = observe()? {
                return Ok(status);
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(Duration::from_millis(250));
        }
    }

    #[derive(Debug)]
    enum Containment {
        Group,
        #[cfg(target_os = "linux")]
        Cgroup(CgroupTarget),
        /// A member of a carried container's group or cgroup. Signals reach
        /// only this process; the rebuilt container owns the others. When
        /// `pin` is set the process is the group's first module process, which
        /// only the container may reap, because its pid reserves the group id.
        Carried {
            pin: bool,
        },
        LeaderOnly,
    }

    #[cfg(target_os = "linux")]
    #[derive(Debug)]
    struct CgroupTarget {
        path: PathBuf,
        identity: FileIdentity,
        directory: Option<std::fs::File>,
    }

    #[cfg(target_os = "linux")]
    impl CgroupTarget {
        fn open(path: &Path) -> io::Result<std::fs::File> {
            use rustix::fs::{open, Mode, OFlags};
            Ok(open(
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?
            .into())
        }

        fn identity(directory: &std::fs::File) -> io::Result<FileIdentity> {
            use std::os::unix::fs::MetadataExt;
            let stat = directory.metadata()?;
            Ok(FileIdentity {
                device: stat.dev(),
                inode: stat.ino(),
            })
        }

        fn capture(path: &Path) -> io::Result<Self> {
            let directory = Self::open(path)?;
            let identity = Self::identity(&directory)?;
            Ok(Self {
                path: path.to_owned(),
                identity,
                directory: Some(directory),
            })
        }

        fn from_witness(path: PathBuf, identity: FileIdentity) -> Self {
            let directory = Self::open(&path)
                .ok()
                .filter(|dir| Self::identity(dir).ok() == Some(identity.clone()));
            Self {
                path,
                identity,
                directory,
            }
        }

        fn witness(&self, pid: u32) -> Option<ContainmentWitness> {
            let directory = Self::open(&self.path).ok()?;
            if Self::identity(&directory).ok()? != self.identity || !cgroup_matches(pid, &self.path)
            {
                return None;
            }
            Some(ContainmentWitness::Cgroup {
                path: self.path.to_str()?.into(),
                device: self.identity.device,
                inode: self.identity.inode,
            })
        }

        fn kill_through(directory: &std::fs::File) -> io::Result<()> {
            use rustix::fs::{openat, Mode, OFlags};
            use std::io::Write;
            let fd = openat(
                directory,
                "cgroup.kill",
                OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            std::fs::File::from(fd).write_all(b"1")
        }

        fn kill_with_leader(&self, still_member: impl FnOnce(&Path) -> bool) -> io::Result<()> {
            if self.directory.is_none() {
                return Err(io::Error::other("adopted cgroup was not pinned"));
            }
            let directory = Self::open(&self.path)?;
            if Self::identity(&directory)? != self.identity || !still_member(&self.path) {
                return Err(io::Error::other(
                    "adopted cgroup identity or membership changed",
                ));
            }
            Self::kill_through(&directory)
        }

        fn empty(directory: &std::fs::File) -> io::Result<bool> {
            use rustix::fs::{openat, Mode, OFlags};
            use std::io::Read;
            let fd = match openat(
                directory,
                "cgroup.events",
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                // ENOENT through the pinned directory is how a removed cgroup
                // reports that it is empty. Failure to look up its path again
                // is not equivalent and never settles an unpinned target.
                Err(rustix::io::Errno::NOENT) => return Ok(true),
                Err(error) => return Err(error.into()),
            };
            let mut events = String::new();
            std::fs::File::from(fd)
                .take(4096)
                .read_to_string(&mut events)?;
            events
                .lines()
                .find_map(|line| match line {
                    "populated 0" => Some(true),
                    "populated 1" => Some(false),
                    _ => None,
                })
                .ok_or_else(|| io::Error::other("adopted cgroup has no population state"))
        }

        fn settle(&self, may_signal: bool) -> io::Result<()> {
            let directory = self
                .directory
                .as_ref()
                .ok_or_else(|| io::Error::other("adopted cgroup was not pinned"))?;
            if Self::empty(directory)? {
                return Ok(());
            }
            if may_signal {
                Self::kill_through(directory)?;
            }
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "adopted cgroup remains populated",
            ))
        }

        /// Kill what is left in the cgroup and wait until it is empty.
        async fn end(&self) -> io::Result<()> {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match self.settle(true) {
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    result => return result,
                }
            }
        }
    }

    /// An identity that may be signalled only while it is still our unreaped
    /// child and all of the roster's identity witnesses still match.
    #[derive(Debug)]
    pub(crate) struct VerifiedChild {
        recorded: live_children::LiveChild,
        containment: Containment,
        reaped: Mutex<ReapState>,
        #[cfg(test)]
        signal_attempts: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        kill_identity_sample: Mutex<Option<KillIdentitySample>>,
        #[cfg(test)]
        signal_refusal: Mutex<Option<String>>,
    }

    #[cfg(test)]
    #[derive(Debug)]
    struct KillIdentitySample {
        observed_alive: oneshot::Sender<()>,
        sample_identity: std::sync::mpsc::Receiver<()>,
    }

    #[derive(Debug, Default)]
    struct ReapState {
        reaped: bool,
        settled: bool,
        /// Set when a settled container reaped this process as its pin.
        pin_reaped: bool,
    }

    impl VerifiedChild {
        fn check_identity(&self, process: &subc_os::Process) -> io::Result<()> {
            use live_children::IdentityVerdict;
            let observed = process.observe().ok_or_else(|| {
                io::Error::other("child identity facts unreadable: process observation failed")
            })?;
            let verdict =
                live_children::identity_verdict(&self.recorded, self.recorded.pid, &observed);
            let reason = match verdict {
                IdentityVerdict::Matches => return Ok(()),
                IdentityVerdict::PidDiffers => "child pid differs from the live roster".into(),
                IdentityVerdict::StartTimeUnrecorded => format!(
                    "child identity facts unreadable: no start time was recorded; observed {}",
                    observed.start_time
                ),
                IdentityVerdict::StartTimeDiffers => format!(
                    "child start time differs from the live roster: recorded {:?}, observed {}",
                    self.recorded.start_time, observed.start_time
                ),
                IdentityVerdict::ExecutableUnrecorded => format!(
                    "child identity facts unreadable: no executable was recorded; observed start time {}",
                    observed.start_time
                ),
                IdentityVerdict::ExecutableUnreadable => format!(
                    "child identity facts unreadable: executable observation failed; recorded {:?}, observed start time {}",
                    self.recorded.executable, observed.start_time
                ),
                IdentityVerdict::ExecutableDiffers => format!(
                    "child executable differs from the live roster: recorded {:?}, observed {:?}",
                    self.recorded.executable, observed.executable
                ),
                #[cfg(target_os = "linux")]
                IdentityVerdict::MatchesWithExecutablePermissionDenied => format!(
                    "child identity facts unreadable: executable permission was denied; recorded {:?}, observed start time {}",
                    self.recorded.executable, observed.start_time
                ),
                #[cfg(target_os = "linux")]
                IdentityVerdict::ProcessHidden => format!(
                    "child identity facts unreadable: procfs entry is hidden; observed start time {}",
                    observed.start_time
                ),
            };
            Err(io::Error::other(reason))
        }

        pub(crate) fn signal(&self, signal: Signal) -> io::Result<()> {
            let result = self.signal_checked(signal);
            #[cfg(test)]
            {
                *self
                    .signal_refusal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) =
                    result.as_ref().err().map(|error| error.to_string());
            }
            result
        }

        #[cfg(test)]
        fn signal_refusal(&self) -> Option<String> {
            self.signal_refusal
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }

        fn signal_checked(&self, signal: Signal) -> io::Result<()> {
            #[cfg(test)]
            self.signal_attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let reaped = self.reaped.lock().unwrap_or_else(|p| p.into_inner());
            if reaped.reaped || subc_os::child_exit::observe(self.recorded.pid)?.is_some() {
                return Ok(());
            }
            #[cfg(test)]
            if signal == Signal::KILL {
                let sample = self.kill_identity_sample.lock().unwrap().take();
                if let Some(sample) = sample {
                    tokio::task::block_in_place(|| {
                        sample.observed_alive.send(()).unwrap();
                        sample
                            .sample_identity
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                    });
                }
            }
            // The identity sample and the signal are separate operations; the
            // process could exec in between. The sample cannot cover that gap.
            let process = match subc_os::Process::open(self.recorded.pid) {
                Ok(Some(process)) => match self.check_identity(&process) {
                    Ok(()) => process,
                    Err(error) => return self.exit_or_refusal(error),
                },
                Ok(None) => {
                    return self.exit_or_refusal(io::Error::other(
                        "child identity facts unreadable: process could not be opened",
                    ))
                }
                Err(error) => return self.exit_or_refusal(error),
            };
            match &self.containment {
                Containment::Group => {
                    let pid = raw_pid(self.recorded.pid)?;
                    match subc_os::process_group::pgid(self.recorded.pid) {
                        Ok(Some(leader)) if leader == self.recorded.pid => {}
                        Ok(actual) => {
                            return self.exit_or_refusal(io::Error::other(format!(
                                "child process group differs from its recorded leadership: recorded {}, observed {:?}",
                                self.recorded.pid, actual
                            )))
                        }
                        Err(error) => return self.exit_or_refusal(error),
                    }
                    match rustix::process::kill_process_group(pid, signal) {
                        Ok(()) | Err(rustix::io::Errno::SRCH) => return Ok(()),
                        Err(error) => return Err(error.into()),
                    }
                }
                #[cfg(target_os = "linux")]
                Containment::Cgroup(target)
                    if signal == Signal::KILL
                        && target
                            .kill_with_leader(|path| cgroup_matches(self.recorded.pid, path))
                            .is_ok() =>
                {
                    return Ok(())
                }
                _ => {}
            }
            let signal = match signal {
                Signal::KILL => subc_os::Signal::Kill,
                Signal::TERM => subc_os::Signal::Terminate,
                _ => return Err(io::Error::other("unsupported adopted child signal")),
            };
            process.signal(signal).map(|_| ())
        }

        // The caller still holds the reap lock. An owned child can exit after
        // the first observation and lose its executable or process-group info.
        // Only a confirmed exit makes the signal unnecessary; an unreadable
        // or mismatched live process remains a refusal.
        fn exit_or_refusal(&self, refusal: io::Error) -> io::Result<()> {
            if matches!(subc_os::child_exit::observe(self.recorded.pid), Ok(Some(_))) {
                Ok(())
            } else {
                Err(refusal)
            }
        }

        fn reap(&self) -> io::Result<()> {
            let mut reaped = self.reaped.lock().unwrap_or_else(|p| p.into_inner());
            if reaped.settled {
                return Ok(());
            }
            if !reaped.reaped {
                if matches!(self.containment, Containment::Group) {
                    plain_group::settle_pinned_exited_group(self.recorded.pid, true)?;
                }
                if matches!(self.containment, Containment::Carried { pin: true }) {
                    // Leave the exited pin for its container to reap: a
                    // settled container reaps it through `reap_as_pin`, which
                    // marks this child reaped under the same lock.
                    if subc_os::child_exit::observe(self.recorded.pid)?.is_none() {
                        return Err(io::Error::other("child has not exited"));
                    }
                } else {
                    reap_owned(self.recorded.pid)?;
                }
                reaped.reaped = true;
            } else if matches!(self.containment, Containment::Group) {
                return Err(io::Error::other(
                    "process-group leader is no longer held; group emptiness cannot be proven",
                ));
            }
            #[cfg(target_os = "linux")]
            if let Containment::Cgroup(target) = &self.containment {
                target.settle(true)?;
            }
            reaped.settled = true;
            Ok(())
        }

        fn settled(&self) -> bool {
            self.reaped
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .settled
        }

        /// Reap this process as a settled carried container's pin. `reap`
        /// runs under the lock that every check-and-signal of this process
        /// holds, so no signal can straddle the reap, and once it succeeds the
        /// process can no longer be signalled.
        pub(crate) fn reap_as_pin(&self, reap: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
            let mut state = self.reaped.lock().unwrap_or_else(|p| p.into_inner());
            if state.pin_reaped {
                return Ok(());
            }
            reap()?;
            state.reaped = true;
            state.pin_reaped = true;
            Ok(())
        }
    }

    fn raw_pid(pid: u32) -> io::Result<Pid> {
        i32::try_from(pid)
            .ok()
            .filter(|pid| *pid > 1)
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("invalid handover child pid"))
    }

    fn reap_owned(pid: u32) -> io::Result<()> {
        let pid = raw_pid(pid)?;
        loop {
            match rustix::process::waitpid(Some(pid), WaitOptions::NOHANG) {
                Ok(Some(_)) => return Ok(()),
                Ok(None) => return Err(io::Error::other("child has not exited")),
                Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(in crate::supervise) fn cgroup_matches(pid: u32, path: &Path) -> bool {
        #[cfg(test)]
        if let Some(member) = crate::supervise::fake_cgroups::is_member(pid, path) {
            return member;
        }
        let Ok(relative) = path.strip_prefix("/sys/fs/cgroup") else {
            return false;
        };
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return false;
        }
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).is_ok_and(|entry| {
            entry
                .lines()
                .filter_map(|line| line.strip_prefix("0::/"))
                .any(|member| Path::new(member) == relative)
        })
    }

    #[derive(Debug)]
    pub(in crate::supervise) struct AdoptedProcess {
        watcher: Arc<AsyncFd<OwnedFd>>,
        verified: Arc<VerifiedChild>,
        observed: Option<ExitStatus>,
        pub(in crate::supervise) resume: Option<AwaitingResume>,
        #[cfg(test)]
        wait_test: TestWait,
    }

    #[cfg(test)]
    #[derive(Debug, Default)]
    enum TestWait {
        #[default]
        Normal,
        Error,
        Stuck,
        Held(watch::Receiver<bool>),
    }

    impl AdoptedProcess {
        pub(in crate::supervise) fn verified(&self) -> &Arc<VerifiedChild> {
            &self.verified
        }

        pub(in crate::supervise) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            if self.observed.is_none() {
                let mut cx = Context::from_waker(Waker::noop());
                if let Poll::Ready(ready) = self.watcher.poll_read_ready(&mut cx) {
                    // An early report stays set, for the reason in `exit_after_report`.
                    ready?.retain_ready();
                    self.observed = self.observe_exit()?;
                }
            }
            Ok(self.observed)
        }

        pub(in crate::supervise) async fn wait(&mut self) -> io::Result<ExitStatus> {
            #[cfg(test)]
            match &mut self.wait_test {
                TestWait::Error => return Err(io::Error::other("forced watcher error")),
                TestWait::Stuck => return std::future::pending().await,
                TestWait::Held(release) => {
                    release
                        .wait_for(|released| *released)
                        .await
                        .expect("test owns the release");
                }
                TestWait::Normal => {}
            }
            if let Some(status) = self.observed {
                return Ok(status);
            }
            self.watcher.readable().await?.retain_ready();
            let status = exit_after_report(|| self.observe_exit()).await?;
            self.observed = Some(status);
            Ok(status)
        }

        fn observe_exit(&self) -> io::Result<Option<ExitStatus>> {
            subc_os::child_exit::observe(self.verified.recorded.pid)
        }

        pub(in crate::supervise) fn kill(
            &self,
            group: Option<&plain_group::PlainGroup>,
        ) -> io::Result<()> {
            group.map_or_else(
                || self.verified.signal(Signal::KILL),
                |group| group.signal(Signal::KILL),
            )
        }

        pub(in crate::supervise) fn reap(&self) -> io::Result<()> {
            self.verified.reap()
        }
    }

    /// Classify before the resume bootstrap runs the orphan sweep. A listed
    /// pid is either protected from the sweep or already reaped by this image.
    pub(crate) enum ReconciledChild {
        Adopt(Box<PreparedAdoption>),
        Held(Box<UnresolvedChild>),
        Exited,
    }

    pub(crate) struct PreparedAdoption {
        witness: ChildWitness,
        recorded: live_children::RecordedChild,
        /// The proven carried container, rebuilt when the module is installed
        /// or stopped.
        carried: Option<ProvenContainer>,
        /// The recorded row of a carried cgroup container, until the rebuilt
        /// container owns that row.
        cgroup_row: Option<live_children::RecordedChild>,
        process: AdoptedProcess,
    }

    enum ProvenContainer {
        Group(CarriedContainerWitness, live_children::RecordedChild),
        #[cfg(target_os = "linux")]
        Cgroup(live_children::RecordedChild, subc_cgroup::Placement),
    }

    pub(crate) struct UnresolvedChild {
        witness: ChildWitness,
        exit: HeldExit,
        ending: bool,
        /// A rebuilt carried container to end once the module process has
        /// exited, before any replacement starts.
        container: Option<containment::Slot>,
        /// The recorded row of a carried cgroup container that was not
        /// rebuilt. It is ended by that row before any replacement starts.
        cgroup_row: Option<live_children::RecordedChild>,
    }

    struct HeldExit {
        pid: u32,
        start_time: u64,
        watcher: Option<Arc<AsyncFd<OwnedFd>>>,
        verified: Option<Arc<VerifiedChild>>,
        unverified_group: Option<u32>,
        /// The child is a handed-over container's pin. Its exit is observed
        /// but never reaped here: the container's settlement reaps it.
        pin_reserved: bool,
        #[cfg(target_os = "linux")]
        unverified_cgroup: Option<CgroupTarget>,
    }

    fn is_no_child(error: &io::Error) -> bool {
        error.raw_os_error() == Some(rustix::io::Errno::CHILD.raw_os_error())
    }

    fn proven_gone(pid: u32, start_time: u64) -> bool {
        raw_pid(pid).is_ok_and(|raw| {
            rustix::process::test_kill_process(raw) == Err(rustix::io::Errno::SRCH)
        }) || crate::provenance::process_start_time(pid).is_some_and(|actual| actual != start_time)
    }

    pub(crate) fn reconcile_child(
        witness: ChildWitness,
        record: Option<&live_children::RecordedChild>,
    ) -> io::Result<ReconciledChild> {
        reconcile_child_with_container(witness, record, None)
    }

    /// Every fact a carried container needs before this image takes over its
    /// process group: the recorded container row, this boot and session, the
    /// pin still this daemon's unreaped child with the recorded birth, and the
    /// module process still in that group. Reads never reap, and any failure
    /// or mismatch refuses.
    fn prove_carried_container(
        witness: &ChildWitness,
        carried: &CarriedContainerWitness,
        record: Option<&live_children::RecordedChild>,
    ) -> io::Result<bool> {
        let pgid = carried.pgid;
        let recorded_container = live_children::ContainerIdentity {
            pgid: Some(pgid),
            created_start_time: Some(carried.created_start_time),
            boot_id: Some(carried.boot_id.clone()),
            session_id: Some(carried.session_id),
            cgroup_path: None,
        };
        let record_matches = record.is_some_and(|record| {
            record.child.module_id == witness.module_id
                && record.child.pid == pgid
                && record.child.start_time == Some(carried.created_start_time)
                && record.child.container.as_ref() == Some(&recorded_container)
        });
        if pgid <= 1
            || carried.pin_pid != pgid
            || !record_matches
            || (witness.pid == pgid && witness.start_time != carried.created_start_time)
            || witness.containment
                != (ContainmentWitness::ProcessGroup {
                    leader_pid: pgid,
                    leader_start_time: carried.created_start_time,
                })
        {
            return Ok(false);
        }
        if subc_os::boot_id::current()? != carried.boot_id
            || subc_os::process_group::session_id(std::process::id())? != Some(carried.session_id)
        {
            return Ok(false);
        }
        // Observing the pin without reaping it proves it is still this
        // daemon's own child, so its pid cannot have been reused.
        subc_os::child_exit::observe(pgid)?;
        Ok(
            containment::group_pin_birth(pgid)? == carried.created_start_time
                && subc_os::process_group::pgid(witness.pid)? == Some(pgid),
        )
    }

    /// Every fact a carried cgroup container needs before this image takes it
    /// over. The previous image hands over the module's cgroup but not that it
    /// is a container, so the recorded row must prove it: this boot and
    /// session, and exactly the cgroup that was handed over, which must be one
    /// of this daemon's own and still hold the module process. `Err` says what
    /// is not proven.
    #[cfg(target_os = "linux")]
    fn prove_carried_cgroup(
        witness: &ChildWitness,
        process: Option<&live_children::RecordedChild>,
        row: &live_children::RecordedChild,
        placement: Option<&subc_cgroup::Placement>,
    ) -> Result<subc_cgroup::Placement, String> {
        let ContainmentWitness::Cgroup {
            path,
            device,
            inode,
        } = &witness.containment
        else {
            return Err("the module was not handed over in a cgroup".into());
        };
        let path = Path::new(path);
        let facts = row.child.container.as_ref();
        if !row.child.is_cgroup_container()
            || row.child.module_id != witness.module_id
            || facts.and_then(|facts| facts.cgroup_path.as_deref()) != Some(path)
            || row.child.cgroup_name.is_none()
            || process.map(|process| &process.child.cgroup_name) != Some(&row.child.cgroup_name)
        {
            return Err("the recorded container is not the cgroup that was handed over".into());
        }
        let boot = facts
            .and_then(|facts| facts.boot_id.as_deref())
            .unwrap_or("");
        if !subc_os::boot_id::is_current(boot).map_err(|error| error.to_string())? {
            return Err("the container was recorded in another boot".into());
        }
        let session = subc_os::process_group::session_id(std::process::id())
            .map_err(|error| error.to_string())?;
        if session.is_none() || facts.and_then(|facts| facts.session_id) != session {
            return Err("the container was recorded in another session".into());
        }
        // The first process in the cgroup can have exited, but no process in
        // it can be older than the cgroup.
        if row
            .child
            .start_time
            .is_none_or(|created| created > witness.start_time)
            || row.child.start_time != facts.and_then(|facts| facts.created_start_time)
        {
            return Err("the container's recorded start time is wrong".into());
        }
        let placement =
            placement.ok_or_else(|| "the service has no cgroup folder of its own".to_owned())?;
        match crate::cgroup_recovery::trusted_path(Some(placement), path) {
            Ok(Some(_)) => {}
            Ok(None) => return Err("the cgroup is gone".into()),
            Err(live_children::RetainedReason::ContainerUnverifiable(error)) => return Err(error),
            Err(reason) => return Err(reason.waiting_message(witness.pid)),
        }
        let handed_over = FileIdentity {
            device: *device,
            inode: *inode,
        };
        if CgroupTarget::from_witness(path.to_owned(), handed_over)
            .directory
            .is_none()
        {
            return Err("the cgroup folder is not the one that was handed over".into());
        }
        if !cgroup_matches(witness.pid, path) {
            return Err("the module process is not in the cgroup".into());
        }
        Ok(placement.clone())
    }

    pub(crate) fn reconcile_child_with_container(
        witness: ChildWitness,
        record: Option<&live_children::RecordedChild>,
        container_record: Option<&live_children::RecordedChild>,
    ) -> io::Result<ReconciledChild> {
        reconcile_child_with_fence(
            witness,
            record,
            container_record,
            true,
            #[cfg(target_os = "linux")]
            None,
        )
    }

    /// Reconcile a module whose handed-over cgroup is recorded as a carried
    /// container in `row`. It is taken over together with that container or
    /// not at all.
    #[cfg(target_os = "linux")]
    pub(crate) fn reconcile_child_with_cgroup(
        witness: ChildWitness,
        record: Option<&live_children::RecordedChild>,
        row: &live_children::RecordedChild,
        placement: Option<&subc_cgroup::Placement>,
    ) -> io::Result<ReconciledChild> {
        reconcile_child_with_fence(witness, record, Some(row), true, placement)
    }

    pub(crate) fn reconcile_child_with_unrecorded_fence(
        witness: ChildWitness,
        record: Option<&live_children::RecordedChild>,
    ) -> io::Result<ReconciledChild> {
        reconcile_child_with_fence(
            witness,
            record,
            None,
            false,
            #[cfg(target_os = "linux")]
            None,
        )
    }

    fn reconcile_child_with_fence(
        witness: ChildWitness,
        record: Option<&live_children::RecordedChild>,
        container_record: Option<&live_children::RecordedChild>,
        fence_recorded: bool,
        #[cfg(target_os = "linux")] placement: Option<&subc_cgroup::Placement>,
    ) -> io::Result<ReconciledChild> {
        let mut watcher = async_watch(witness.pid).ok();
        let owned = subc_os::child_exit::observe(witness.pid);
        let roster = record.filter(|record| {
            record.child.module_id == witness.module_id
                && record.child.pid == witness.pid
                && record.child.start_time == Some(witness.start_time)
        });
        let token = witness.resume_token_sha256.to_string();
        let authenticated_launch =
            roster.is_some_and(|record| record.resume_token_sha256.as_deref() == Some(&token));
        let gone =
            owned.as_ref().is_err_and(is_no_child) && proven_gone(witness.pid, witness.start_time);
        let exited_owned = matches!(owned, Ok(Some(_)));
        let matches = roster.is_some_and(|record| {
            subc_os::Process::open(witness.pid)
                .ok()
                .flatten()
                .and_then(|process| process.observe())
                .is_some_and(|observed| {
                    live_children::identity_verdict(&record.child, witness.pid, &observed)
                        == live_children::IdentityVerdict::Matches
                })
        });
        // A carried container is taken over only together with a running,
        // verified module process; otherwise its row stays held for settlement.
        let adoptable = matches!(owned, Ok(None))
            && matches
            && authenticated_launch
            && witness.spawn_generation != 0
            && watcher.is_some();
        let carried = witness
            .carried_container
            .as_ref()
            .filter(|_| adoptable)
            .filter(|carried| {
                prove_carried_container(&witness, carried, container_record).unwrap_or(false)
            })
            .cloned()
            .zip(container_record.cloned())
            .map(|(carried, row)| ProvenContainer::Group(carried, row));
        let cgroup_row = container_record
            .filter(|row| row.child.is_cgroup_container())
            .cloned();
        #[cfg(target_os = "linux")]
        let carried = match &cgroup_row {
            None => carried,
            Some(row) => {
                let proof = if adoptable {
                    prove_carried_cgroup(&witness, roster, row, placement)
                } else {
                    Err("its module process has exited or could not be verified".into())
                };
                match proof {
                    Ok(placement) => Some(ProvenContainer::Cgroup(row.clone(), placement)),
                    Err(reason) => {
                        warn!(module_id = %witness.module_id, pid = witness.pid, %reason,
                            "could not take over a module's carried cgroup; ending the module with everything in it, and starting it again");
                        None
                    }
                }
            }
        };
        let in_container = witness.carried_container.is_some() || cgroup_row.is_some();
        // The handed-over pin reserves the group id until its container is
        // settled, so no module path may reap it, proven takeover or not.
        let carried_pin = witness
            .carried_container
            .as_ref()
            .is_some_and(|carried| carried.pin_pid == witness.pid);
        let mut containment = match &witness.containment {
            _ if in_container => Some(Containment::Carried { pin: carried_pin }),
            ContainmentWitness::ProcessGroup {
                leader_pid,
                leader_start_time,
            } if *leader_pid == witness.pid
                && *leader_start_time == witness.start_time
                && (subc_os::process_group::pgid(witness.pid).ok().flatten()
                    == Some(witness.pid)
                    || (exited_owned || gone)
                        && authenticated_launch
                        && crate::provenance::process_start_time(witness.pid)
                            .is_none_or(|start| start == witness.start_time)) =>
            {
                Some(Containment::Group)
            }
            #[cfg(target_os = "linux")]
            ContainmentWitness::Cgroup {
                path,
                device,
                inode,
            } => Some(Containment::Cgroup(CgroupTarget::from_witness(
                PathBuf::from(path),
                FileIdentity {
                    device: *device,
                    inode: *inode,
                },
            ))),
            _ => None,
        };
        let is_contained = match &containment {
            Some(Containment::Group) => true,
            Some(Containment::Carried { .. }) => carried.is_some(),
            #[cfg(target_os = "linux")]
            Some(Containment::Cgroup(target)) => {
                target.directory.is_some() && cgroup_matches(witness.pid, &target.path)
            }
            _ => false,
        };
        // A zombie no longer exposes its executable. Its unreaped pid, start
        // time and authenticated launch still identify the group pin we inherited.
        let verified = roster
            .filter(|_| {
                (matches && matches!(owned, Ok(None)))
                    || (authenticated_launch && (exited_owned || gone))
            })
            .map(|record| {
                Arc::new(VerifiedChild {
                    recorded: record.child.clone(),
                    containment: if in_container {
                        Containment::Carried { pin: carried_pin }
                    } else if is_contained || authenticated_launch && (exited_owned || gone) {
                        containment.take().unwrap_or(Containment::LeaderOnly)
                    } else {
                        Containment::LeaderOnly
                    },
                    reaped: Mutex::new(ReapState {
                        reaped: gone,
                        ..ReapState::default()
                    }),
                    #[cfg(test)]
                    signal_attempts: Default::default(),
                    #[cfg(test)]
                    kill_identity_sample: Mutex::default(),
                    #[cfg(test)]
                    signal_refusal: Mutex::default(),
                })
            });
        if let Some(verified) = &verified {
            // An exited module with a handed-over container still waits for
            // that container to be settled, as a held child.
            if exited_owned || gone {
                if !in_container && verified.reap().is_ok() {
                    return Ok(ReconciledChild::Exited);
                }
            } else if matches!(owned, Ok(None))
                && matches
                && is_contained
                && authenticated_launch
                && witness.spawn_generation != 0
            {
                if let Some(watcher) = watcher.take() {
                    return Ok(ReconciledChild::Adopt(Box::new(PreparedAdoption {
                        witness,
                        recorded: roster.expect("verified roster").clone(),
                        carried,
                        cgroup_row,
                        process: AdoptedProcess {
                            watcher,
                            verified: verified.clone(),
                            observed: None,
                            resume: None,
                            #[cfg(test)]
                            wait_test: TestWait::Normal,
                        },
                    })));
                }
            }
        }
        let ending = fence_recorded
            && matches!(owned, Ok(None))
            && verified
                .as_ref()
                .is_some_and(|verified| verified.signal(Signal::KILL).is_ok())
            // Ending a recorded cgroup container ends the module with it.
            || cgroup_row.is_some();
        #[cfg(target_os = "linux")]
        let unverified_cgroup = match containment {
            Some(Containment::Cgroup(target)) => Some(target),
            _ => None,
        };
        let unverified_group = if verified.is_some() || in_container {
            None
        } else {
            match &witness.containment {
                ContainmentWitness::ProcessGroup {
                    leader_pid,
                    leader_start_time,
                } if *leader_pid == witness.pid && *leader_start_time == witness.start_time => {
                    Some(*leader_pid)
                }
                _ => None,
            }
        };
        let mut exit = HeldExit {
            pid: witness.pid,
            start_time: witness.start_time,
            watcher,
            verified,
            unverified_group,
            pin_reserved: carried_pin,
            #[cfg(target_os = "linux")]
            unverified_cgroup,
        };
        if !in_container
            && (exited_owned || gone)
            && exit.try_resolution().is_ok_and(|resolved| resolved)
        {
            return Ok(ReconciledChild::Exited);
        }
        Ok(ReconciledChild::Held(Box::new(UnresolvedChild {
            witness,
            exit,
            ending,
            container: None,
            cgroup_row,
        })))
    }

    #[derive(Debug)]
    pub(in crate::supervise) struct AwaitingResume {
        attempt: [u8; 16],
        deadline: Instant,
        accepted: oneshot::Receiver<resume_hello::AdoptionOutcome>,
    }

    /// The roster guard owns a watcher even if the normal actor loses its child
    /// on a failed drain, wait, or containment cleanup.
    pub(crate) struct AdoptionRecovery {
        exit: HeldExit,
        attempt: [u8; 16],
        handle: SupervisorHandle,
        roster: ChildRoster,
        module: String,
        restart: bool,
    }

    impl std::fmt::Debug for AdoptionRecovery {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("AdoptionRecovery")
                .field("module", &self.module)
                .field("pid", &self.exit.pid)
                .finish()
        }
    }

    impl AdoptionRecovery {
        pub(crate) fn no_restart(&mut self) {
            self.restart = false;
        }
        pub(crate) fn settled(&self) -> bool {
            self.exit
                .verified
                .as_ref()
                .is_some_and(|child| child.settled())
        }
        pub(crate) fn block(&self) {
            self.handle
                .upgrade_state
                .update(&self.module, Disposition::Blocked);
            self.handle
                .pending_adoptions
                .remove_pending(&self.module, self.attempt);
        }
        pub(crate) fn observe(self) {
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                return;
            };
            runtime.spawn(async move {
                let pid = self.exit.pid;
                let start_time = self.exit.start_time;
                let result = tokio::select! {
                    result = self.exit.observe_until_resolved() => result,
                    _ = self.roster.closed() => return,
                };
                let result = result.and_then(|()| {
                    self.roster
                        .remove_reaped_adoption(&self.module, pid, start_time)
                        .map(|_| ())
                });
                if let Err(error) = result {
                    warn!(module_id = %self.module, %error, "adopted child remains held");
                    return;
                }
                if let Some(module) = self.handle.get(&self.module) {
                    if module
                        .inner
                        .commands
                        .send(SupervisorCommand::HeldAdoptionResolved {
                            restart: self.restart,
                        })
                        .await
                        .is_ok()
                    {
                        return;
                    }
                }
                self.handle
                    .upgrade_state
                    .update(&self.module, Disposition::Stopped);
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::supervise) async fn drive_pending_child(
        spec: &ModuleSpec,
        runtime: &SupervisorRuntimeConfig,
        registry: &Registry,
        liveness: &SupervisorProcessLiveness,
        snapshot: &SharedSnapshot,
        child: &mut Option<SupervisedChild>,
        commands: &mut mpsc::Receiver<SupervisorCommand>,
        deferred: &mut VecDeque<SupervisorCommand>,
    ) -> bool {
        let Some(active) = child.as_mut() else {
            return false;
        };
        let containment::ProcessChild::Adopted(_, process) = &mut active.child else {
            return false;
        };
        let Some(mut resume) = process.resume.take() else {
            return false;
        };
        let handle = runtime
            .supervisor_handle
            .as_ref()
            .expect("adopted child needs its supervisor");
        let id = &spec.module_id;
        let mut deadline_fired = false;
        let mut accepted_open = true;
        let status = loop {
            tokio::select! {
                biased;
                accepted = &mut resume.accepted, if accepted_open => {
                    if let Ok(Ok(delivery)) = accepted {
                        active.registration_deadline = None;
                        active.config_delivery = delivery;
                        handle.upgrade_state.update(id, Disposition::Resumed);
                        return true;
                    }
                    accepted_open = false;
                    if matches!(accepted, Ok(Err(resume_hello::CarriedGroupChanged))) {
                        warn!(module_id = %id, "the carried container no longer holds the module at resume HELLO; stopping it");
                        if let Err(error) = active.start_kill() {
                            warn!(module_id = %id, %error, "the resumed child could not be safely signalled");
                            *child = None; // The roster guard transfers ownership to Held.
                            return true;
                        }
                    }
                }
                status = active.wait() => break status,
                _ = sleep_until(resume.deadline), if !deadline_fired => {
                    deadline_fired = true;
                    if handle.pending_adoptions.take_expired(id, resume.attempt).is_some() {
                        active.registration_deadline = None;
                        if let Err(error) = active.start_kill() {
                            warn!(module_id = %id, %error, "expired adopted child could not be safely signalled");
                            *child = None; // The roster guard transfers ownership to Held.
                            return true;
                        }
                    }
                }
                command = commands.recv(), if !commands.is_closed() => {
                    if let Some(command) = command {
                        super::refuse_and_defer(command, deferred);
                    }
                }
            }
        };
        handle.pending_adoptions.remove_pending(id, resume.attempt);
        if let Ok(status) = status {
            let report = classify_reaped_child_exit(snapshot, active, &status);
            active.drain_stderr(id).await;
            if active.finish_exit(false).await.is_ok() {
                record_terminal_with_detail(
                    id,
                    &runtime.terminal_ring,
                    &runtime.spawn_events,
                    &report,
                    TerminalDisposition::Restarting,
                    Some("daemon_upgrade".into()),
                );
                *child = None;
                let failure = runtime.failure_context(true);
                let _ = release_dead_registration(
                    registry,
                    runtime.forwarding.as_deref(),
                    snapshot,
                    id,
                    &failure,
                )
                .await;
                if !runtime.child_roster.is_closed() {
                    if let Err(error) =
                        spawn_replacement(spec, runtime, liveness, snapshot, child, &failure).await
                    {
                        warn!(module_id = %id, %error, "planned adoption restart could not launch");
                    }
                } else {
                    handle.upgrade_state.update(id, Disposition::Stopped);
                }
                return true;
            }
        }
        // A watcher or reap error transfers both the durable row and observer.
        *child = None;
        true
    }

    pub(crate) type InheritedStreams = [Option<(OwnedFd, Vec<u8>)>; 2];

    impl PreparedAdoption {
        pub(crate) fn begin_preparation(
            &self,
            supervisor: &SupervisorHandle,
            deadline: Instant,
        ) -> Result<resume_hello::Preparation, &'static str> {
            supervisor
                .pending_adoptions
                .begin_preparation(&self.witness, deadline)
        }

        /// The resume bootstrap uses this pid to protect the durable row from sweep.
        pub(crate) fn pid(&self) -> u32 {
            self.witness.pid
        }

        /// The group id of the proven carried container this adoption takes
        /// over, whose recorded row the resume bootstrap protects from sweep.
        pub(crate) fn carried_pgid(&self) -> Option<u32> {
            match &self.carried {
                Some(ProvenContainer::Group(carried, _)) => Some(carried.pgid),
                _ => None,
            }
        }

        /// Rebuild the proven carried container into `slot`. On failure the
        /// module is not adopted with it; the caller stops the module instead.
        fn rebuild_container(
            &mut self,
            roster: &ChildRoster,
            slot: &containment::Slot,
        ) -> Option<io::Result<Arc<containment::CarriedContainment>>> {
            let container = match self.carried.take()? {
                ProvenContainer::Group(carried, record) => {
                    let owner = (carried.pin_pid == self.witness.pid)
                        .then(|| self.process.verified.clone());
                    containment::adopt_after_upgrade(
                        &self.witness.module_id,
                        self.witness.pid,
                        roster,
                        slot,
                        &carried,
                        &record,
                        owner,
                    )
                }
                #[cfg(target_os = "linux")]
                ProvenContainer::Cgroup(row, placement) => containment::adopt_cgroup_after_upgrade(
                    &self.witness.module_id,
                    self.witness.pid,
                    roster,
                    slot,
                    placement,
                    &row,
                ),
            };
            if container.is_ok() {
                self.cgroup_row = None;
            }
            Some(container)
        }

        /// What is needed to end this child if its takeover panics.
        pub(crate) fn abandoned(&self) -> UnresolvedChild {
            UnresolvedChild {
                exit: HeldExit::for_adopted(&self.process),
                ending: false,
                witness: self.witness.clone(),
                container: None,
                cgroup_row: self.cgroup_row.clone(),
            }
        }

        /// Stop a module that will not be adopted. A proven carried container
        /// is first rebuilt into a slot of its own, so it can be ended with
        /// its pin as proof once the module process has exited.
        pub(crate) fn stop_with_container(mut self, roster: &ChildRoster) -> UnresolvedChild {
            // After exec the selected child has lost its old connection and
            // has not registered with the new daemon. There is no connection
            // on which to send module.draining if the child is rejected.
            let slot = containment::Slot::default();
            let container = match self.rebuild_container(roster, &slot) {
                Some(Ok(_)) => Some(slot),
                Some(Err(error)) => {
                    warn!(module_id = %self.witness.module_id, %error,
                        "could not take over the carried container of a stopped module");
                    None
                }
                None => None,
            };
            let mut stopped = self.stop();
            stopped.container = container;
            stopped
        }

        /// The resume bootstrap calls this for a disabled child or a refused binding.
        pub(crate) fn stop(self) -> UnresolvedChild {
            let ending = self.process.verified.signal(Signal::KILL).is_ok();
            UnresolvedChild {
                exit: HeldExit::for_adopted(&self.process),
                ending,
                witness: self.witness,
                container: None,
                cgroup_row: self.cgroup_row,
            }
        }
    }

    impl UnresolvedChild {
        pub(crate) fn pid(&self) -> u32 {
            self.witness.pid
        }

        async fn reap(self) -> io::Result<()> {
            self.exit.observe_until_resolved().await
        }
    }

    impl HeldExit {
        fn for_adopted(process: &AdoptedProcess) -> Self {
            Self {
                pid: process.verified.recorded.pid,
                start_time: process
                    .verified
                    .recorded
                    .start_time
                    .expect("adoptee has a birth time"),
                watcher: Some(process.watcher.clone()),
                verified: Some(process.verified.clone()),
                unverified_group: None,
                pin_reserved: false,
                #[cfg(target_os = "linux")]
                unverified_cgroup: None,
            }
        }

        // `Ok(false)` needs another exit notification. An error after exit
        // (for example, a populated cgroup) keeps the row fenced as well.
        fn try_resolution(&mut self) -> io::Result<bool> {
            let already_reaped = self.verified.as_ref().is_some_and(|verified| {
                verified
                    .reaped
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .reaped
            });
            if !already_reaped {
                match subc_os::child_exit::observe(self.pid) {
                    Ok(Some(_)) => {
                        if self.verified.is_none() {
                            if let Some(leader) = self.unverified_group {
                                plain_group::settle_pinned_exited_group(leader, false)?;
                            }
                            if !self.pin_reserved {
                                reap_owned(self.pid)?;
                            }
                        }
                    }
                    Err(error) if is_no_child(&error) && proven_gone(self.pid, self.start_time) => {
                        if self.unverified_group.is_some() {
                            return Err(io::Error::other(
                                "process-group leader is no longer held; group emptiness cannot be proven",
                            ));
                        }
                        if let Some(verified) = &self.verified {
                            if matches!(verified.containment, Containment::Group) {
                                return Err(io::Error::other(
                                    "process-group leader is no longer held; group emptiness cannot be proven",
                                ));
                            }
                            verified
                                .reaped
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .reaped = true;
                        }
                    }
                    Ok(None) | Err(_) => return Ok(false),
                }
            }
            if let Some(verified) = &self.verified {
                verified.reap()?;
            }
            #[cfg(target_os = "linux")]
            if let Some(target) = &self.unverified_cgroup {
                target.settle(false)?;
            }
            Ok(true)
        }

        async fn observe_until_resolved(mut self) -> io::Result<()> {
            use tokio::signal::unix::{signal, SignalKind};
            let mut child_events = signal(SignalKind::child())?;
            let mut last_cleanup_error = None;
            loop {
                let needs_cleanup = match self.try_resolution() {
                    Ok(true) => return Ok(()),
                    Ok(false) => false,
                    Err(error) => {
                        let detail = error.to_string();
                        if last_cleanup_error.as_deref() != Some(detail.as_str()) {
                            warn!(pid = self.pid, %error, "held child containment is not proven empty");
                        }
                        last_cleanup_error = Some(detail);
                        true
                    }
                };
                tokio::select! {
                    event = child_events.recv() => { if event.is_none() { return Err(io::Error::other("child exit signal closed")); } },
                    _ = tokio::time::sleep(Duration::from_millis(100)), if needs_cleanup => {},
                    _ = async { match &self.watcher { Some(watcher) => { let _ = watcher.readable().await; }, None => std::future::pending().await } } => {
                        // Exit readiness is permanent; subsequent observations
                        // use SIGCHLD so an unobservable pid cannot spin.
                        self.watcher = None;
                    }
                }
            }
        }
    }

    impl Supervisor {
        /// Start one resolved cohort member as a planned startup. The resume
        /// bootstrap supplies the decision from both configurations, not cold autostart.
        pub(crate) async fn start_planned_after_upgrade(
            &self,
            module: &str,
            registered: Option<RegisteredConfiguredModule>,
            allow_start: bool,
        ) -> Result<(), SuperviseError> {
            // A held module keeps its enable intent for when it can run, but
            // this upgrade must finish without waiting for its registration.
            let starts_now = allow_start
                && self
                    .supervisor_handle
                    .as_ref()
                    .is_none_or(|handle| handle.module_hold(module).is_none());
            if let Some(mut registered) = registered {
                update_snapshot(&registered.module.inner.snapshot, Some(module), |state| {
                    state.enabled = allow_start;
                    if !allow_start {
                        state.state = ModuleState::Disabled;
                    }
                    state.waiting_for_previous_pid = None;
                    state.waiting_for_previous_detail = None;
                })?;
                let mut replacing = self
                    .supervisor_handle
                    .as_ref()
                    .filter(|_| starts_now)
                    .map(|handle| handle.upgrade_state.begin_replacement(module));
                registered.runtime.replacement_ticket =
                    replacing.as_ref().map(|replacing| replacing.ticket.clone());
                self.start_registered_configured_async(registered, None, true)
                    .await?;
                if let Some(replacing) = &mut replacing {
                    replacing.restarted();
                }
            }
            if let Some(handle) = &self.supervisor_handle {
                handle.upgrade_state.update(
                    module,
                    if starts_now {
                        Disposition::Restarted
                    } else {
                        Disposition::Stopped
                    },
                );
            }
            Ok(())
        }

        /// Hold a module's replacement until the container it handed over, but
        /// this image did not take over, is proven empty and its pin reaped.
        /// A container that cannot be proven keeps the module held and
        /// reported; it never restarts beside a possibly surviving group.
        async fn settle_carried_fence(
            &self,
            module: &str,
            fence: &CarriedContainerWitness,
            owner: containment::PinOwner,
        ) -> io::Result<()> {
            let pin = containment::InheritedPin::from_witness(fence, owner);
            let held =
                self.child_roster
                    .held_container_row(module, fence.pgid, fence.created_start_time);
            let handle = self.supervisor_handle.clone();
            let settled = containment::hold_until_settled(module, &pin, held, |_| {
                if let Some(handle) = &handle {
                    handle.upgrade_state.update(module, Disposition::Blocked);
                }
            })
            .await;
            if settled {
                Ok(())
            } else {
                Err(io::Error::other(
                    "the daemon stopped before the carried container settled",
                ))
            }
        }

        /// End a handed-over cgroup container that this image did not take
        /// over, and with it a module process that is still in it. Its row
        /// proves it as a cold start would; if this service has no cgroup of
        /// its own, the verified module's handed-over folder does. What can't
        /// be ended keeps its row, which holds the module back.
        async fn settle_carried_cgroup(
            &self,
            row: &live_children::RecordedChild,
            #[cfg(target_os = "linux")] unresolved: &UnresolvedChild,
        ) {
            let module = &row.child.module_id;
            #[cfg(target_os = "linux")]
            let placement = self.child_roster.cgroup_placement();
            let reason = live_children::end_containers(
                vec![row.clone()],
                live_children::SweepBounds::default(),
                #[cfg(target_os = "linux")]
                placement.as_ref(),
                #[cfg(target_os = "linux")]
                self.child_roster
                    .record_path()
                    .unwrap_or(Path::new(live_children::LIVE_CHILDREN_FILE_NAME)),
            )
            .await
            .pop()
            .and_then(|(_, reason)| reason);
            #[cfg(target_os = "linux")]
            let reason = match (&unresolved.witness.containment, reason) {
                (
                    ContainmentWitness::Cgroup {
                        path,
                        device,
                        inode,
                    },
                    reason @ (None | Some(live_children::RetainedReason::ContainerUnverifiable(_))),
                ) if unresolved.exit.verified.is_some() => {
                    let handed_over = FileIdentity {
                        device: *device,
                        inode: *inode,
                    };
                    let target = CgroupTarget::from_witness(PathBuf::from(path), handed_over);
                    if target.directory.is_none() {
                        reason
                    } else {
                        target.end().await.err().map(|error| {
                            reason.unwrap_or_else(|| {
                                live_children::RetainedReason::ContainerUnverifiable(
                                    error.to_string(),
                                )
                            })
                        })
                    }
                }
                (_, reason) => reason,
            };
            if let Some(reason) = reason.as_ref().filter(|reason| reason.blocks_fresh_copy()) {
                warn!(module_id = %module, reason = %reason.waiting_message(row.child.pid),
                    "could not end a module's carried cgroup; the module starts once it is empty");
                if let Some(handle) = &self.supervisor_handle {
                    handle.upgrade_state.update(module, Disposition::Blocked);
                }
            }
            if let Err(error) = self.child_roster.settle_held_row(&row.child, reason) {
                warn!(module_id = %module, %error, "could not record the end of a module's carried cgroup");
            }
        }

        /// End a child whose takeover panicked. Its module's supervisor is
        /// lost with the panic, so the module can't be started again before
        /// the next start of the service or its next configuration rescan.
        pub(crate) fn stop_after_failed_takeover(&self, mut abandoned: UnresolvedChild) {
            if let Some(verified) = &abandoned.exit.verified {
                abandoned.ending = verified.signal(Signal::KILL).is_ok();
            }
            if let Some(module) = self
                .supervisor_handle
                .as_ref()
                .and_then(|handle| handle.get(&abandoned.witness.module_id))
            {
                let _ =
                    update_snapshot(&module.inner.snapshot, Some(module.module_id()), |state| {
                        state.state = ModuleState::Failed;
                        clear_current_process_facts(state);
                    });
            }
            self.watch_unresolved_after_upgrade(abandoned, None, false);
        }

        /// Wait until no recorded previous instance holds the module back,
        /// such as a carried container still being settled after it ended.
        async fn await_no_previous_instance(&self, module: &str) -> io::Result<()> {
            while self.child_roster.previous_instance(module).is_some() {
                if self.child_roster.is_closed() {
                    return Err(io::Error::other(
                        "the daemon stopped before the carried container settled",
                    ));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(())
        }

        /// Stop a verified child whose module is no longer configured, ending
        /// any carried container it handed over once the child has exited.
        pub(crate) fn stop_unconfigured_after_upgrade(&self, prepared: PreparedAdoption) {
            let stopped = prepared.stop_with_container(&self.child_roster);
            self.watch_unresolved_after_upgrade(stopped, None, false);
        }

        /// Observe a Held child without signalling it. A bootstrap rejection
        /// whose verified kill was already sent uses the same one-reap path.
        pub(crate) fn watch_unresolved_after_upgrade(
            &self,
            unresolved: UnresolvedChild,
            registered: Option<RegisteredConfiguredModule>,
            allow_start: bool,
        ) -> tokio::task::JoinHandle<()> {
            self.watch_unresolved_with_fence(unresolved, registered, allow_start, None)
        }

        pub(crate) fn watch_unresolved_with_fence(
            &self,
            mut unresolved: UnresolvedChild,
            registered: Option<RegisteredConfiguredModule>,
            allow_start: bool,
            unrecorded_fence: Option<live_children::RecordedChild>,
        ) -> tokio::task::JoinHandle<()> {
            let supervisor = self.clone();
            let module = unresolved.witness.module_id.clone();
            if let Some(handle) = &self.supervisor_handle {
                handle.upgrade_state.update(
                    &module,
                    if unresolved.ending {
                        Disposition::Pending
                    } else {
                        Disposition::Blocked
                    },
                );
            }
            let pid = unresolved.witness.pid;
            let start = unresolved.witness.start_time;
            let container = unresolved.container.take();
            // A handed-over container that was not rebuilt is settled from the
            // handover's own facts, whether or not its row was recorded.
            let fence = container
                .is_none()
                .then(|| unresolved.witness.carried_container.clone())
                .flatten();
            let cgroup_row = unresolved.cgroup_row.take().filter(|_| container.is_none());
            let carried = container.is_some() || fence.is_some() || cgroup_row.is_some();
            let owner = unresolved.exit.verified.clone().filter(|verified| {
                matches!(verified.containment, Containment::Carried { pin: true })
            });
            let unrecorded_fence = unrecorded_fence.map(|row| {
                let budget = registered
                    .as_ref()
                    .map_or(self.drain_limit, |entry| entry.runtime.drain_limit)
                    .resolve(false);
                (
                    row.child.pid,
                    self.child_roster.hold_unrecorded_fence(row, budget),
                )
            });
            tokio::spawn(async move {
                let result = async {
                    if let Some((pgid, held)) = unrecorded_fence {
                        if !containment::record_held_fence(&module, pgid, &held).await {
                            return Ok(());
                        }
                        if let Some(verified) = &unresolved.exit.verified {
                            if let Err(error) = verified.signal(Signal::KILL) {
                                warn!(module_id = %module, pid, %error,
                                    "the held child could not be safely signalled");
                            }
                        }
                    }
                    if let Some(row) = &cgroup_row {
                        supervisor
                            .settle_carried_cgroup(
                                row,
                                #[cfg(target_os = "linux")]
                                &unresolved,
                            )
                            .await;
                    }
                    unresolved.reap().await?;
                    supervisor
                        .child_roster
                        .remove_reaped_adoption(&module, pid, start)?;
                    if let Some(slot) = &container {
                        containment::terminate(slot).await;
                    }
                    if let Some(fence) = &fence {
                        supervisor
                            .settle_carried_fence(&module, fence, owner)
                            .await?;
                    }
                    if carried {
                        supervisor.await_no_previous_instance(&module).await?;
                    }
                    if !supervisor.child_roster.is_closed() {
                        supervisor
                            .start_planned_after_upgrade(&module, registered, allow_start)
                            .await
                            .map_err(io::Error::other)?;
                    }
                    Ok::<_, io::Error>(())
                }
                .await;
                if let Err(error) = result {
                    tracing::warn!(module_id = %module, pid, %error, "could not resolve held child");
                }
            })
        }

        /// Install a verified child and its pending HELLO before releasing that
        /// child's preparation guard. Consume only validated, owned pipe fds.
        ///
        /// If this module cannot be taken over, it is ended with its container
        /// and started again, and the result is still `Ok`. `Err` means that
        /// this service cannot take over any module.
        pub(crate) async fn start_adopted_after_upgrade(
            &self,
            registered: RegisteredConfiguredModule,
            prepared: PreparedAdoption,
            streams: InheritedStreams,
            attempt: [u8; 16],
            deadline: Instant,
            allow_start: bool,
        ) -> io::Result<()> {
            let handle = self
                .supervisor_handle
                .as_ref()
                .ok_or_else(|| io::Error::other("adoption requires a supervisor handle"))?;
            if !allow_start {
                let stopped = prepared.stop_with_container(&registered.runtime.child_roster);
                self.watch_unresolved_after_upgrade(stopped, Some(registered), false);
                return Ok(());
            }
            let mut prepared = prepared;
            // Take over a carried container before anything else, so every
            // later failure ends it through the module's own slot.
            let container = match prepared.rebuild_container(
                &registered.runtime.child_roster,
                &registered.runtime.child_roster.containment,
            ) {
                Some(Ok(container)) => Some(container),
                Some(Err(error)) => {
                    warn!(module_id = %registered.spec.module_id, %error,
                        "could not take over the carried container; restarting the module");
                    self.watch_unresolved_after_upgrade(prepared.stop(), Some(registered), true);
                    return Ok(());
                }
                None => None,
            };
            let container_slot = container
                .as_ref()
                .map(|_| registered.runtime.child_roster.containment.clone());
            let RegisteredConfiguredModule {
                spec,
                runtime,
                module,
                commands,
            } = registered;
            let PreparedAdoption {
                witness,
                recorded,
                carried: _,
                cgroup_row: _,
                process,
            } = prepared;
            let verified = process.verified.clone();
            let module_id = &spec.module_id;
            let pid = witness.pid;
            let start = witness.start_time;
            let owner = runtime
                .config_delivery
                .as_ref()
                .map(|delivery| delivery.0.clone());
            let preparation_expired = || {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "carried program preparation expired",
                )
            };
            let admission = tokio::time::timeout_at(deadline, async {
                let admission = match &owner {
                    Some(owner) => Some(loop {
                        if Instant::now() >= deadline {
                            return Err(preparation_expired());
                        }
                        let spec = spec.clone();
                        match owner
                            .on_blocking(move |owner| owner.prepare_spawn(&spec))
                            .await
                        {
                            Ok(admission) => break admission,
                            Err(error) if error.code == "config_delivery_deferred" => {
                                // The owner can be busy with other modules starting up.
                                // A deferred check hasn't ruled out the carried program.
                                tokio::time::sleep(CONFIG_ADMISSION_RETRY_DELAY).await;
                            }
                            Err(error) => return Err(io::Error::other(error)),
                        }
                    }),
                    None => None,
                };
                let base = admission
                    .as_ref()
                    .and_then(|admission| admission.approved_base())
                    .cloned();
                let gated = admission
                    .as_ref()
                    .is_some_and(|admission| admission.gated());
                // A gated child without a digest is never accepted, also if
                // the approved digest can't be written in the handover's form.
                if gated != witness.store_gated
                    || gated && witness.admission_base_digest.is_none()
                    || base.as_ref().and_then(admission_base_digest)
                        != witness.admission_base_digest
                {
                    return Err(io::Error::other(
                        "carried program binding does not match the active configuration",
                    ));
                }
                Ok((admission, base))
            })
            .await
            .unwrap_or_else(|_| Err(preparation_expired()));
            #[cfg(test)]
            let _ = runtime.child_roster.admission_event_for_test(
                module_id,
                "after_resume_preparation",
                Some(pid),
            );
            // Preparation can wait on the configuration owner. Prove the
            // carried container again at this final admission boundary.
            let admission = admission.and_then(|admission| match &container {
                Some(container) if !container.still_holds_member(pid) => Err(io::Error::other(
                    "the carried container's pin or the module's membership in its group changed before installation",
                )),
                _ => Ok(admission),
            });
            let key = program_binding::ProgramBindingKey::adopted_from_handover(
                witness.program_key.incarnation.clone(),
                witness.program_key.channel_launch_seq,
            );
            let admission = admission.and_then(|(admission, base)| {
                let publication = witness
                    .store_gated
                    .then(|| {
                        handle
                            .publish_adopted_program_binding(module_id, key.clone())
                            .ok_or_else(|| {
                                io::Error::other("could not publish adopted program binding")
                            })
                    })
                    .transpose()?;
                Ok((admission, base, publication))
            });
            let (mut admission, admission_base, publication) = match admission {
                Ok(admission) => admission,
                Err(error) => {
                    tracing::info!(%module_id, %error, "carried program needs a fresh admission");
                    let mut stopped = PreparedAdoption {
                        witness,
                        recorded,
                        carried: None,
                        cgroup_row: None,
                        process,
                    }
                    .stop();
                    stopped.container = container_slot;
                    self.watch_unresolved_after_upgrade(
                        stopped,
                        Some(RegisteredConfiguredModule {
                            spec,
                            runtime,
                            module,
                            commands,
                        }),
                        true,
                    );
                    return Ok(());
                }
            };
            let group = if matches!(verified.containment, Containment::Group) {
                plain_group::PlainGroup::from_adopted(pid, &verified).map(Arc::new)
            } else {
                None
            };
            let role = match witness.registration_spawn_kind {
                RegistrationSpawnKind::Plain => SpawnRole::Plain,
                RegistrationSpawnKind::SwapCandidate => SpawnRole::SwapCandidate,
            };
            let registration = RegistrationSpawn::adopted_from_handover(
                handle,
                module_id,
                role,
                publication.clone(),
                key,
                witness.spawn_generation,
            );
            registration.note_handed_over_settings(
                witness
                    .first_settings_digest
                    .as_ref()
                    .map(|digest| digest.0),
            );
            let registration_declaration = admission
                .as_ref()
                .and_then(|admission| admission.registration_declaration(module_id));
            let launch = admission.as_mut().and_then(|admission| {
                if let Some(launch) = &admission.launch {
                    if let Ok(origin) = crate::program_origin::LaunchWitness::capture(&launch.spec)
                    {
                        admission.initialize_origin(&registration.authority, &origin);
                    }
                }
                admission.launch.take()
            });
            let exec = Arc::new(crate::activity::ExecOutcome::new());
            exec.finish(crate::activity::ExecState::CommittedExec);
            #[cfg(target_os = "linux")]
            let subtree_target = match &verified.containment {
                Containment::Cgroup(target) => {
                    crate::subtree_resources::Target::Cgroup(target.path.clone())
                }
                _ => container
                    .as_ref()
                    .and_then(|container| container.cgroup_path())
                    .map_or(
                        crate::subtree_resources::Target::Unavailable("no_cgroup"),
                        |path| crate::subtree_resources::Target::Cgroup(path.to_owned()),
                    ),
            };
            #[cfg(target_os = "macos")]
            let subtree_target =
                crate::subtree_resources::Target::Unavailable("unsupported_platform");
            let (accepted, accepted_rx) = oneshot::channel();
            let mut process = process;
            process.resume = Some(AwaitingResume {
                attempt,
                deadline,
                accepted: accepted_rx,
            });
            let mut child = SupervisedChild {
                registration_spawn: Some(registration.clone()),
                registration_channel: None,
                live_program_binding: None,
                registered_config_connection: None,
                swap_ready_connection: None,
                admission_base: admission_base.clone(),
                registration_declaration,
                _program_binding: publication,
                subtree_target,
                child: containment::ProcessChild::adopted(pid, process, group.clone()),
                exec: crate::activity::ExecOwner(exec),
                #[cfg(target_os = "macos")]
                privacy_exec: None,
                #[cfg(target_os = "macos")]
                report_ready: Arc::new(OnceLock::from(())),
                spawn_failure: None,
                admission_kill_sent: false,
                protocol: recorded.child.protocol,
                #[cfg(target_os = "linux")]
                module_id: recorded.child.cgroup_name.clone().unwrap_or_default(),
                #[cfg(target_os = "linux")]
                cgroup_placement: None,
                #[cfg(target_os = "linux")]
                unresolved_cgroup: None,
                stdout_pump: None,
                stderr_pump: None,
                capture_stop: None,
                late_output_lost: false,
                stderr_ring: runtime.stderr_ring.clone(),
                spawned_at: Instant::now(),
                config_delivery: None,
                registration_deadline: Some(deadline),
                registration_watch: watch_registration(&self.registry, &spec),
                spawned_at_ms: witness.spawned_at_ms,
                spawned_from: spec.program.clone(),
                launch_spec_digest: LaunchSpecDigest(witness.launch_spec_digest.0),
                start_digest: witness
                    .start_digest
                    .as_ref()
                    .map(|digest| take_over::StartDigest(digest.0)),
                spawned_file_identity: witness.spawned_file_identity.as_ref().map(|identity| {
                    SpawnedFileIdentity {
                        device: identity.device,
                        inode: identity.inode,
                    }
                }),
                #[cfg(target_os = "linux")]
                image_at_start: recorded.child.executable.as_ref().map(|image| {
                    subc_os::FileIdentity {
                        device: image.device,
                        inode: image.inode,
                    }
                }),
                process_start_time: Some(start),
                process_identity: Some(ProcessIdentity {
                    pid,
                    start_time: start,
                }),
                pid,
                roster_guard: None,
            };
            if let Some(container) = &container {
                containment::attach_after_upgrade(&mut child, container, &runtime.child_roster);
            }
            if witness.store_gated {
                child.live_program_binding =
                    launch
                        .zip(owner)
                        .zip(admission_base)
                        .and_then(|((launch, owner), base)| {
                            content_binding::LiveProgramBinding::new(launch, &child, owner, base)
                        });
                let binding = child._program_binding.as_ref().expect("gated publication");
                let verified_binding = child.live_program_binding.as_ref().is_some_and(|live| {
                    if live.verdict().is_err() {
                        return false;
                    }
                    binding.attach(live);
                    binding.verify().is_ok()
                });
                if !verified_binding {
                    let ending = verified.signal(Signal::KILL).is_ok();
                    self.watch_unresolved_after_upgrade(
                        UnresolvedChild {
                            exit: match &child.child {
                                containment::ProcessChild::Adopted(_, process) => {
                                    HeldExit::for_adopted(process)
                                }
                                _ => unreachable!("built an adopted child"),
                            },
                            witness,
                            ending,
                            container: container_slot,
                            cgroup_row: None,
                        },
                        Some(RegisteredConfiguredModule {
                            spec,
                            runtime,
                            module,
                            commands,
                        }),
                        true,
                    );
                    return Ok(());
                }
            }
            let containment::ProcessChild::Adopted(_, process) = &child.child else {
                unreachable!("built an adopted child")
            };
            let abandoned = UnresolvedChild {
                exit: HeldExit::for_adopted(process),
                witness: witness.clone(),
                ending: false,
                container: container_slot,
                cgroup_row: None,
            };
            let recovery = AdoptionRecovery {
                exit: HeldExit::for_adopted(process),
                attempt,
                handle: handle.clone(),
                roster: runtime.child_roster.clone(),
                module: module_id.clone(),
                restart: true,
            };
            let snapshot = &module.inner.snapshot;
            let installed = (|| {
                let mut guard = runtime.child_roster.admit_adopted(
                    &recorded,
                    crate::child_roster::RecordedIdentity {
                        plain_group: group.as_ref().map(Arc::downgrade),
                        ..Default::default()
                    },
                )?;
                guard.bind_adopted_signal(&verified, recovery);
                let token = guard.resume_token_record();
                child.roster_guard = Some(guard);
                registration
                    .resume_token_record
                    .set(
                        token
                            .ok_or_else(|| io::Error::other("adopted child has no token record"))?,
                    )
                    .map_err(|_| io::Error::other("adopted token already bound"))?;
                let pumps = child_output::resume(
                    streams,
                    super::super::spawn::capture_sink(&spec, runtime.capture_logs_dir.as_deref()),
                    &runtime.stderr_ring,
                    module_id,
                    false,
                );
                child.stdout_pump = pumps.stdout;
                child.stderr_pump = pumps.stderr;
                child.capture_stop = pumps.stop;
                set_running(snapshot, &child, module_id, &runtime).map_err(io::Error::other)?;
                self.process_liveness
                    .track(module_id.clone(), snapshot.clone());
                registration.ready();
                handle
                    .pending_adoptions
                    .insert_pending(resume_hello::PendingAdoption {
                        spawn: registration.clone(),
                        pid,
                        start_time: start,
                        resume_token_sha256: witness.resume_token_sha256.0,
                        attempt_id: attempt,
                        deadline,
                        provider_declarations: witness.provider_declarations,
                        launch_nonce_sha256: witness.launch_nonce_sha256.map(|hash| hash.0),
                        delivery: admission.map(|admission| resume_hello::PendingDelivery {
                            admission,
                            register: runtime.register_timeout,
                            health: runtime.health.deadline,
                            unstamped_origin: witness.unstamped_origin,
                        }),
                        carried: container.as_ref().map(Arc::downgrade),
                        accepted,
                    })
                    .map_err(io::Error::other)
            })();
            if let Err(error) = installed {
                warn!(module_id = %spec.module_id, pid, %error,
                    "could not take over a module; ending it and starting it again");
                child.retire_registration();
                if let Some(guard) = child.roster_guard.take() {
                    guard.hold_adoption();
                }
                drop(child);
                self.process_liveness
                    .untrack_if_current(&spec.module_id, snapshot);
                let _ = update_snapshot(snapshot, Some(&spec.module_id), |state| {
                    state.state = ModuleState::Restarting;
                    clear_current_process_facts(state);
                });
                let abandoned = UnresolvedChild {
                    ending: verified.signal(Signal::KILL).is_ok(),
                    ..abandoned
                };
                self.watch_unresolved_after_upgrade(
                    abandoned,
                    Some(RegisteredConfiguredModule {
                        spec,
                        runtime,
                        module,
                        commands,
                    }),
                    true,
                );
                return Ok(());
            }
            self.start_monitor(spec, runtime, &module, Some(child), commands);
            Ok(())
        }
    }
    #[cfg(test)]
    mod tests {
        #[cfg(target_os = "linux")]
        mod carried_cgroup;

        use super::*;
        use cortexkit_test_support::ScratchDir;
        use std::io::Write;
        use tokio::time::timeout;

        struct AdoptionTestChild(std::process::Child);

        impl Drop for AdoptionTestChild {
            fn drop(&mut self) {
                match subc_os::child_exit::observe(self.0.id()) {
                    Ok(None) => {
                        let _ = self.0.kill();
                    }
                    Ok(Some(_)) => {}
                    Err(_) => return, // The adopted monitor already reaped it.
                }
                let _ = self.0.wait();
            }
        }

        fn spec(id: &str, dir: &ScratchDir) -> ModuleSpec {
            ModuleSpec {
                script: None,
                carry_containment: false,
                module_id: id.into(),
                program: "/bin/sleep".into(),
                args: vec!["60".into()],
                env: ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"]
                    .into_iter()
                    .map(|key| (key.into(), dir.path().display().to_string()))
                    .collect(),
                reserved: false,
                reserved_prefixes: vec![],
                protocol: ModuleProtocol::None,
                overlap: Default::default(),
            }
        }

        fn recorded(pid: u32, id: &str) -> live_children::RecordedChild {
            // On Linux, a spawn can return while the child still shows the
            // test's own program. Such a record would not match the child later.
            let observed = crate::supervise::spawn::observe_spawned_image(pid).unwrap();
            live_children::RecordedChild {
                child: live_children::LiveChild {
                    module_id: id.into(),
                    pid,
                    protocol: ModuleProtocol::Subc,
                    start_time: Some(observed.start_time),
                    executable: observed.executable.map(Into::into),
                    cgroup_name: None,
                    container: None,
                },
                resume_token_sha256: Some(HexBytes([9; 32]).to_string()),
            }
        }

        fn witness(record: &live_children::RecordedChild) -> ChildWitness {
            let pid = record.child.pid;
            let start_time = record.child.start_time.unwrap();
            ChildWitness {
                module_id: record.child.module_id.clone(),
                pid,
                start_time,
                spawn_generation: 7,
                containment: ContainmentWitness::ProcessGroup {
                    leader_pid: pid,
                    leader_start_time: start_time,
                },
                resume_token_sha256: HexBytes([9; 32]),
                launch_nonce_sha256: None,
                launch_spec_digest: HexBytes([3; 32]),
                start_digest: None,
                first_settings_digest: None,
                spawned_file_identity: None,
                program_key: ProgramKey {
                    incarnation: "old-image".into(),
                    channel_launch_seq: 4,
                },
                admission_base_digest: None,
                store_gated: false,
                registration_spawn_kind: RegistrationSpawnKind::Plain,
                provider_declarations: None,
                spawned_at_ms: 140,
                stdout: StreamWitness::Ended {},
                stderr: StreamWitness::Ended {},
                carried_container: None,
                unstamped_origin: None,
            }
        }

        #[tokio::test]
        async fn upgrade_refuses_restart_and_reconcile_and_releases_on_drop() {
            let handle = SupervisorHandle::new();
            let attempt = handle.begin_upgrade().unwrap();
            for module in [Some("sample"), None] {
                let result = timeout(Duration::from_secs(1), handle.lifecycle_operation(module))
                    .await
                    .unwrap();
                assert_eq!(
                    result.unwrap_err(),
                    super::super::LifecycleRefusal::UpgradeBusy
                );
            }
            assert!(matches!(handle.begin_upgrade(), Err(UpgradeBusy::Upgrade)));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _attempt = attempt;
                panic!("attempt aborted before exec");
            }));
            assert!(result.is_err());
            let guard = handle.lifecycle_operation(Some("sample")).await.unwrap();
            assert!(matches!(
                handle.begin_upgrade(),
                Err(UpgradeBusy::ModuleLifecycle)
            ));
            drop(guard);
            assert!(handle.begin_upgrade().is_ok());
        }

        #[tokio::test]
        async fn stopping_the_cohort_submits_each_stop_before_waiting() {
            let scratch = ScratchDir::new("upgrade-stop-fanout");
            let handle = SupervisorHandle::new();
            let supervisor =
                Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default())
                    .with_handle(handle.clone());
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let ids = vec!["first".to_owned(), "second".to_owned()];
            let mut tasks = JoinSet::new();
            for id in &ids {
                let mut module = supervisor
                    .register_configured_with_health(
                        spec(id, &scratch),
                        true,
                        HealthConfig::default(),
                        None,
                        RestartPolicy::default(),
                        Duration::from_secs(1),
                    )
                    .unwrap();
                let barrier = barrier.clone();
                tasks.spawn(async move {
                    let Some(SupervisorCommand::Upgrade {
                        request: ActorRequest::Stop(reply),
                        ..
                    }) = module.commands.recv().await
                    else {
                        panic!("expected attempt-owned stop");
                    };
                    barrier.wait().await;
                    reply.send(Ok(())).unwrap();
                });
            }
            let attempt = handle.begin_upgrade().unwrap();
            let stopped = timeout(Duration::from_secs(2), attempt.stop_restarting(ids.clone()))
                .await
                .unwrap();
            assert_eq!(stopped.keys().cloned().collect::<Vec<_>>(), ids);
            assert!(stopped.into_values().all(|result| result.is_ok()));
            tasks.join_all().await;
        }

        async fn confirmed_pid(module: &SupervisedModule) -> u32 {
            // A successful start owns the child, but macOS hides its PID until
            // the actor confirms the trampoline has exec'd the module image.
            let exec = lock_snapshot(&module.inner.snapshot)
                .unwrap()
                .exec_outcome
                .clone()
                .expect("the launch must have an exec outcome");
            let outcome =
                tokio::task::spawn_blocking(move || exec.wait_for_test(Duration::from_secs(5)))
                    .await
                    .unwrap();
            assert_eq!(
                outcome,
                crate::activity::ExecState::CommittedExec,
                "{} must confirm exec",
                module.module_id()
            );
            module.status().unwrap().pid.expect("confirmed module PID")
        }

        #[tokio::test]
        async fn lingering_registration_after_reap_does_not_strand_partial_stop_cohort() {
            let scratch = ScratchDir::new("upgrade-lingering-registration");
            let registry = Arc::new(Registry::default());
            let handle = SupervisorHandle::new();
            let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
                .with_handle(handle.clone());
            let ids = vec!["lingering".to_owned(), "ordinary".to_owned()];
            let mut incumbent = BTreeMap::new();
            for id in &ids {
                let mut spec = spec(id, &scratch);
                if id == "lingering" {
                    spec.protocol = ModuleProtocol::Subc;
                }
                let registered = supervisor
                    .register_configured_with_health(
                        spec,
                        true,
                        HealthConfig::default(),
                        Some(0),
                        RestartPolicy::default(),
                        Duration::from_secs(10),
                    )
                    .unwrap();
                let module = supervisor
                    .start_registered_configured_async(registered, None, true)
                    .await
                    .unwrap();
                incumbent.insert(id.clone(), confirmed_pid(&module).await);
            }
            // Keep a real, authenticated HELLO connection open independently
            // of the supervised child's lifetime.
            let (router, auth, info) = wire_router(&registry, &handle);
            let (socket, mut peer) = tokio::net::UnixStream::pair().unwrap();
            let connection = tokio::spawn(crate::server::handle_connection_with_origin(
                socket,
                router,
                auth,
                crate::server::LocalOrigin::Tcp,
            ));
            subc_transport::authenticate_client(&mut peer, &info, Duration::from_secs(2))
                .await
                .unwrap();
            assert_eq!(
                offer_hello(&mut peer, "lingering", None)
                    .await
                    .unwrap()
                    .header
                    .ty,
                subc_protocol::FrameType::HelloAck
            );

            let attempt = handle.begin_upgrade().unwrap();
            let stopped = attempt.stop_restarting(ids.clone()).await;
            assert!(stopped["ordinary"].is_ok());
            let failure = stopped["lingering"].as_ref().unwrap_err();
            assert!(
                failure
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<SuperviseError>())
                    .is_some_and(|error| matches!(
                        error,
                        SuperviseError::RegistrationStillActive { .. }
                    )),
                "{failure}"
            );
            assert!(registry.get_module("lingering").unwrap().is_some());
            drop(peer);
            connection.await.unwrap().unwrap();
            assert!(registry.get_module("lingering").unwrap().is_none());

            let restarted = attempt.restart_stopped(ids.clone()).await;
            // Release the paused actors so they can confirm the replacement execs.
            drop(attempt);
            for id in &ids {
                assert!(
                    matches!(restarted[id], Ok(true)),
                    "{id} must be replaced: {restarted:?}"
                );
                assert_ne!(confirmed_pid(&handle.get(id).unwrap()).await, incumbent[id]);
            }
            for id in ids {
                handle.get(&id).unwrap().set_enabled(false).await.unwrap();
            }
        }

        #[tokio::test]
        async fn announced_reaped_child_is_replaced_despite_lingering_registration() {
            let scratch = ScratchDir::new("announced-lingering-registration");
            let registry = Arc::new(Registry::default());
            let handle = SupervisorHandle::new();
            let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
                .with_handle(handle.clone());
            let id = "announced";
            let mut spec = spec(id, &scratch);
            spec.protocol = ModuleProtocol::Subc;
            let registered = supervisor
                .register_configured_with_health(
                    spec,
                    true,
                    HealthConfig::default(),
                    Some(0),
                    RestartPolicy::default(),
                    Duration::from_secs(10),
                )
                .unwrap();
            let module = supervisor
                .start_registered_configured_async(registered, None, true)
                .await
                .unwrap();
            let old = confirmed_pid(&module).await;
            let (router, auth, info) = wire_router(&registry, &handle);
            let (socket, mut peer) = tokio::net::UnixStream::pair().unwrap();
            let server = tokio::spawn(crate::server::handle_connection_with_origin(
                socket,
                router,
                auth,
                crate::server::LocalOrigin::Tcp,
            ));
            subc_transport::authenticate_client(&mut peer, &info, Duration::from_secs(2))
                .await
                .unwrap();
            assert_eq!(
                offer_hello(&mut peer, id, None).await.unwrap().header.ty,
                subc_protocol::FrameType::HelloAck
            );
            let attempt = handle.begin_upgrade().unwrap();
            rustix::process::kill_process(Pid::from_raw(old as i32).unwrap(), Signal::TERM)
                .unwrap();
            let restarted = attempt
                .restart_announced(vec![id.into()], Instant::now() + Duration::from_secs(5))
                .await;
            assert!(
                restarted[id].is_ok(),
                "release error must not skip spawning: {restarted:?}"
            );
            let outcome = restarted[id].as_ref().unwrap();
            assert!(outcome.release_failed.is_some() && outcome.replacement.is_ok());
            drop(peer);
            server.await.unwrap().unwrap();
            drop(attempt);
            assert_ne!(confirmed_pid(&module).await, old);
            module.set_enabled(false).await.unwrap();
        }

        #[tokio::test]
        async fn launch_allocations_do_not_reuse_a_carried_generation() {
            let handle = SupervisorHandle::new();
            let first = RegistrationSpawn::new(&handle, "sample", SpawnRole::Plain, None);
            let key = program_binding::ProgramBindingKey::adopted_from_handover("old".into(), 25);
            let adopted = RegistrationSpawn::adopted_from_handover(
                &handle,
                "sample",
                SpawnRole::Plain,
                None,
                key,
                19,
            );
            let next = RegistrationSpawn::new(&handle, "sample", SpawnRole::Plain, None);
            assert_eq!(first.authority.spawn_number(), 1);
            assert_eq!(adopted.authority.spawn_number(), 19);
            assert_eq!(next.authority.spawn_number(), 20);
            assert_ne!(first.binding_key, next.binding_key);
        }

        async fn running_child() -> (ScratchDir, SupervisedChild) {
            let scratch = ScratchDir::new("upgrade-real-child");
            let supervisor =
                Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default());
            let child = spawn_child_async(&spec("sample", &scratch), &supervisor.runtime_config())
                .await
                .unwrap();
            (scratch, child)
        }

        fn false_identity(child: &SupervisedChild) -> containment::ProcessChild {
            let pid = child.pid;
            let mut record = recorded(pid, "sample").child;
            record.start_time = record.start_time.map(|start| start + 1);
            let verified = Arc::new(VerifiedChild {
                recorded: record,
                containment: Containment::LeaderOnly,
                reaped: Mutex::default(),
                signal_attempts: Default::default(),
                kill_identity_sample: Mutex::default(),
                signal_refusal: Mutex::default(),
            });
            containment::ProcessChild::adopted(
                pid,
                AdoptedProcess {
                    watcher: async_watch(pid).unwrap(),
                    verified,
                    observed: None,
                    resume: None,
                    wait_test: TestWait::Normal,
                },
                None,
            )
        }

        #[tokio::test]
        async fn supervisor_kill_routes_adopted_children_through_identity_check() {
            let (_scratch, mut child) = running_child().await;
            let invalid = false_identity(&child);
            let ordinary = std::mem::replace(&mut child.child, invalid);
            assert!(child
                .start_kill()
                .unwrap_err()
                .to_string()
                .contains("start time differs"));
            assert!(subc_os::child_exit::observe(child.pid).unwrap().is_none());
            child.child = ordinary;
            child.start_kill().unwrap();
            assert!(!timeout(Duration::from_secs(5), child.wait())
                .await
                .unwrap()
                .unwrap()
                .success());
            child.finish_exit(false).await.unwrap();
        }

        #[tokio::test]
        async fn content_refusal_routes_adopted_children_through_identity_check() {
            let (scratch, mut child) = running_child().await;
            let (_fixture, owner, _supervisor, _handler, _) =
                crate::config_gate::runtime::RuntimeOwner::unactivated_supervisor_fixture_for_test(
                );
            let spec = spec("sample", &scratch);
            let invalid = false_identity(&child);
            let verification = invalid.verified_adoptee().unwrap().clone();
            let ordinary = std::mem::replace(&mut child.child, invalid);
            let launch = crate::config_gate::program::capture(&spec, &[]).unwrap();
            let binding = content_binding::LiveProgramBinding::new(
                launch,
                &child,
                owner.clone(),
                subc_config::raw_digest(b"base"),
            )
            .unwrap();
            binding.kill_for_test();
            assert_eq!(
                verification
                    .signal_attempts
                    .load(std::sync::atomic::Ordering::Relaxed),
                1,
                "content refusal must use the checked signal path"
            );
            assert!(subc_os::child_exit::observe(child.pid).unwrap().is_none());
            child.child = ordinary;
            let launch = crate::config_gate::program::capture(&spec, &[]).unwrap();
            let binding = content_binding::LiveProgramBinding::new(
                launch,
                &child,
                owner,
                subc_config::raw_digest(b"base"),
            )
            .unwrap();
            binding.kill_for_test();
            assert!(!timeout(Duration::from_secs(5), child.wait())
                .await
                .unwrap()
                .unwrap()
                .success());
            child.finish_exit(false).await.unwrap();
        }

        #[tokio::test]
        async fn adopted_watcher_observes_exit_and_reap_is_idempotent() {
            let (_scratch, mut child) = running_child().await;
            let recorded = recorded(child.pid, "sample");
            let ReconciledChild::Adopt(prepared) =
                reconcile_child(witness(&recorded), Some(&recorded)).unwrap()
            else {
                panic!("owned child should be verified");
            };
            let mut process = prepared.process;
            assert!(process.try_wait().unwrap().is_none());
            process.verified.signal(Signal::KILL).unwrap();
            assert!(!timeout(Duration::from_secs(5), process.wait())
                .await
                .unwrap()
                .unwrap()
                .success());
            assert!(subc_os::child_exit::observe(child.pid).unwrap().is_some());
            process.reap().unwrap();
            process.reap().unwrap();
            assert!(subc_os::child_exit::observe(child.pid).is_err());
            child.release_roster();
        }

        /// macOS reports an exit a moment before its status can be read. No
        /// second report comes, so the wait has to ask again by itself.
        #[tokio::test]
        async fn an_exit_that_is_reported_too_early_is_still_noticed() {
            use std::os::unix::process::ExitStatusExt;
            let mut looks = 0;
            let status = timeout(
                Duration::from_secs(5),
                exit_after_report(|| {
                    looks += 1;
                    Ok((looks > 3).then(|| ExitStatus::from_raw(9)))
                }),
            )
            .await
            .expect("the exit was never noticed")
            .unwrap();
            assert_eq!(status.signal(), Some(9));
            assert_eq!(looks, 4);
        }

        /// The same through a real watcher: its only report comes while the child
        /// still runs. Another child's exit stands for the early report.
        #[tokio::test]
        async fn an_adopted_child_whose_report_came_early_is_still_waited_for() {
            use std::os::unix::fs::MetadataExt;
            let (_scratch, mut child) = running_child().await;
            // The child is recorded only once it runs its own program: until then it can
            // still show the program that started it, and this test lets it run on.
            let program = std::fs::metadata("/bin/sleep").unwrap().ino();
            wait_until(|| {
                crate::supervise::spawn::observe_spawned_image(child.pid)
                    .and_then(|image| image.executable)
                    .is_some_and(|file| file.inode == program)
            })
            .await;
            let recorded = recorded(child.pid, "sample");
            let ReconciledChild::Adopt(prepared) =
                reconcile_child(witness(&recorded), Some(&recorded)).unwrap()
            else {
                panic!("owned child should be verified");
            };
            let mut process = prepared.process;
            let mut other = std::process::Command::new("/bin/sh")
                .args(["-c", "read line"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            process.watcher = async_watch(other.id()).unwrap();
            other.kill().unwrap();
            assert!(
                timeout(Duration::from_millis(500), process.wait())
                    .await
                    .is_err(),
                "a report alone doesn't prove that the child ended"
            );
            assert!(process.try_wait().unwrap().is_none());
            process.verified.signal(Signal::KILL).unwrap();
            assert!(!timeout(Duration::from_secs(5), process.wait())
                .await
                .expect("the exit was never noticed")
                .unwrap()
                .success());
            process.reap().unwrap();
            other.wait().unwrap();
            child.release_roster();
        }

        #[tokio::test]
        async fn carried_container_is_adopted_only_with_every_proof() {
            use std::os::unix::process::CommandExt;
            let scratch = ScratchDir::new("carried-container-proof");
            let env = spec("sample", &scratch).env;
            let spawn = || {
                AdoptionTestChild(
                    std::process::Command::new("/bin/sleep")
                        .arg("60")
                        .envs(env.clone())
                        .process_group(0)
                        .spawn()
                        .unwrap(),
                )
            };
            // The module is still its container's first process, so the
            // group id is its own pid.
            let proven = |pid: u32| {
                let record = recorded(pid, "sample");
                let start = record.child.start_time.unwrap();
                let carried = CarriedContainerWitness {
                    pgid: pid,
                    pin_pid: pid,
                    created_start_time: start,
                    boot_id: subc_os::boot_id::current().unwrap(),
                    session_id: subc_os::process_group::session_id(std::process::id())
                        .unwrap()
                        .unwrap(),
                };
                let container = live_children::RecordedChild {
                    child: live_children::LiveChild {
                        module_id: "sample".into(),
                        pid,
                        protocol: ModuleProtocol::Subc,
                        start_time: Some(start),
                        executable: None,
                        cgroup_name: None,
                        container: Some(live_children::ContainerIdentity {
                            pgid: Some(pid),
                            created_start_time: Some(start),
                            boot_id: Some(carried.boot_id.clone()),
                            session_id: Some(carried.session_id),
                            cgroup_path: None,
                        }),
                    },
                    resume_token_sha256: None,
                };
                let mut witness = witness(&record);
                witness.carried_container = Some(carried);
                (record, container, witness)
            };

            let child = spawn();
            let pid = child.0.id();
            let (record, container, witness) = proven(pid);
            let ReconciledChild::Adopt(prepared) =
                reconcile_child_with_container(witness, Some(&record), Some(&container)).unwrap()
            else {
                panic!("a fully proven carried container should be adopted");
            };
            assert_eq!(prepared.carried_pgid(), Some(pid));
            let mut process = prepared.process;
            assert!(matches!(
                process.verified.containment,
                Containment::Carried { pin: true }
            ));
            process.verified.signal(Signal::KILL).unwrap();
            timeout(Duration::from_secs(5), process.wait())
                .await
                .unwrap()
                .unwrap();
            process.reap().unwrap();
            assert!(
                subc_os::child_exit::observe(pid).unwrap().is_some(),
                "the exited pin stays unreaped for its container"
            );
            drop(child);

            type Forgery = fn(&mut ChildWitness, &mut live_children::RecordedChild);
            let forgeries: [(&str, Forgery); 7] = [
                ("session", |witness, _| {
                    witness.carried_container.as_mut().unwrap().session_id += 1
                }),
                ("birth", |witness, _| {
                    witness
                        .carried_container
                        .as_mut()
                        .unwrap()
                        .created_start_time += 1
                }),
                ("boot", |witness, _| {
                    witness
                        .carried_container
                        .as_mut()
                        .unwrap()
                        .boot_id
                        .push('x')
                }),
                ("pin", |witness, _| {
                    witness.carried_container.as_mut().unwrap().pin_pid += 1
                }),
                ("group", |witness, _| {
                    let carried = witness.carried_container.as_mut().unwrap();
                    carried.pgid = std::process::id();
                    carried.pin_pid = std::process::id();
                }),
                ("leader", |witness, _| {
                    witness.containment = ContainmentWitness::ProcessGroup {
                        leader_pid: witness.pid,
                        leader_start_time: witness.start_time + 1,
                    }
                }),
                ("recorded row", |_, container| {
                    let row = container.child.container.as_mut().unwrap();
                    row.session_id = row.session_id.map(|session| session.wrapping_add(1));
                }),
            ];
            for (name, forge) in forgeries {
                let child = spawn();
                let (record, mut container, mut witness) = proven(child.0.id());
                forge(&mut witness, &mut container);
                let reconciled =
                    reconcile_child_with_container(witness, Some(&record), Some(&container))
                        .unwrap();
                assert!(
                    !matches!(reconciled, ReconciledChild::Adopt(_)),
                    "a forged {name} must not be adopted"
                );
            }
            let child = spawn();
            let (record, _, witness) = proven(child.0.id());
            assert!(
                !matches!(
                    reconcile_child_with_container(witness, Some(&record), None).unwrap(),
                    ReconciledChild::Adopt(_)
                ),
                "a carried container without its recorded row must not be adopted"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn carried_witness_without_its_row_holds_the_pin_until_the_group_is_proven_empty() {
            use std::{os::unix::process::CommandExt, process::Stdio};
            let scratch = ScratchDir::new("carried-fence-without-row");
            let env = spec("sample", &scratch).env;
            let mut pin = AdoptionTestChild(
                std::process::Command::new("/bin/sh")
                    .args(["-c", "read line"])
                    .envs(env.clone())
                    .process_group(0)
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let pid = pin.0.id();
            let mut helper = std::process::Command::new("/bin/sleep")
                .arg("60")
                .envs(env)
                .process_group(i32::try_from(pid).unwrap())
                .spawn()
                .unwrap();
            let helper_pid = helper.id();
            let record = recorded(pid, "sample");
            let fence = CarriedContainerWitness {
                pgid: pid,
                pin_pid: pid,
                created_start_time: record.child.start_time.unwrap(),
                boot_id: subc_os::boot_id::current().unwrap(),
                session_id: subc_os::process_group::session_id(std::process::id())
                    .unwrap()
                    .unwrap(),
            };
            let mut witness = witness(&record);
            witness.carried_container = Some(fence.clone());
            drop(pin.0.stdin.take());
            wait_until(|| subc_os::child_exit::observe(pid).unwrap().is_some()).await;

            // The signed handover names a container, but the roster has no row
            // for it: missing evidence does not prove the container empty.
            let ReconciledChild::Held(held) =
                reconcile_child_with_container(witness, Some(&record), None).unwrap()
            else {
                panic!("an exited module with an unsettled handed-over container must stay held");
            };
            assert!(subc_os::child_exit::observe(pid).unwrap().is_some());
            timeout(Duration::from_secs(5), held.reap())
                .await
                .unwrap()
                .unwrap();
            assert!(
                subc_os::child_exit::observe(pid).unwrap().is_some(),
                "the module's own resolution never reaps the pin"
            );

            // A pin that is not exactly the recorded one is refused, and
            // nothing waits on it.
            let mut forged = fence.clone();
            forged.created_start_time += 1;
            assert!(
                containment::settle_inherited_group(&containment::InheritedPin::from_witness(
                    &forged, None
                ))
                .is_err()
            );
            assert!(subc_os::child_exit::observe(pid).unwrap().is_some());
            assert!(subc_os::Process::open(helper_pid)
                .unwrap()
                .and_then(|process| process.observe())
                .is_some());

            // The exact pin proves the group is the daemon's: the helper is
            // ended, the scan proves the group empty, and only then is the pin
            // reaped. The test reaps its own helper, as its real parent would.
            let helper_exit = std::thread::spawn(move || helper.wait());
            #[cfg(target_os = "linux")]
            let _view = containment::settle_faults::complete_view(pid);
            containment::settle_inherited_group(&containment::InheritedPin::from_witness(
                &fence, None,
            ))
            .unwrap();
            assert!(
                subc_os::child_exit::observe(pid).is_err(),
                "the pin was reaped"
            );
            assert!(!helper_exit.join().unwrap().unwrap().success());
        }

        #[tokio::test]
        async fn carried_container_rebuild_rechecks_membership_and_reaps_only_a_settled_pin() {
            use std::os::unix::process::CommandExt;
            let scratch = ScratchDir::new("carried-container-rebuild");
            let env = spec("sample", &scratch).env;
            let spawn = || {
                AdoptionTestChild(
                    std::process::Command::new("/bin/sleep")
                        .arg("60")
                        .envs(env.clone())
                        .process_group(0)
                        .spawn()
                        .unwrap(),
                )
            };
            let pin = spawn();
            let outsider = spawn();
            let pid = pin.0.id();
            let start = recorded(pid, "sample").child.start_time.unwrap();
            let witness = CarriedContainerWitness {
                pgid: pid,
                pin_pid: pid,
                created_start_time: start,
                boot_id: subc_os::boot_id::current().unwrap(),
                session_id: subc_os::process_group::session_id(std::process::id())
                    .unwrap()
                    .unwrap(),
            };
            let row = live_children::RecordedChild {
                child: live_children::LiveChild {
                    module_id: "sample".into(),
                    pid,
                    protocol: ModuleProtocol::Subc,
                    start_time: Some(start),
                    executable: None,
                    cgroup_name: None,
                    container: Some(live_children::ContainerIdentity {
                        pgid: Some(pid),
                        created_start_time: Some(start),
                        boot_id: Some(witness.boot_id.clone()),
                        session_id: Some(witness.session_id),
                        cgroup_path: None,
                    }),
                },
                resume_token_sha256: None,
            };
            let path = scratch.join("live-children.json");
            live_children::write_record_with_reasons(
                &path,
                std::slice::from_ref(&row),
                Default::default(),
            )
            .unwrap();
            let roster = crate::child_roster::ChildRoster::default();
            roster.record_to_with_adopted(
                path.clone(),
                &live_children::AdoptedPids::from_classes([pid], []),
            );
            let slot = containment::Slot::default();

            // A module process outside the pinned group is refused right
            // before publication, and the container's row stays recorded.
            assert!(containment::adopt_after_upgrade(
                "sample",
                outsider.0.id(),
                &roster,
                &slot,
                &witness,
                &row,
                None
            )
            .is_err());
            assert!(containment::current(&slot).is_none());
            assert_eq!(
                live_children::read_record_entries(&path).unwrap().0,
                std::slice::from_ref(&row)
            );

            containment::adopt_after_upgrade("sample", pid, &roster, &slot, &witness, &row, None)
                .unwrap();
            assert!(containment::current(&slot).is_some());
            // Ending the rebuilt container stops the group, proves it empty,
            // and only then reaps the inherited pin.
            #[cfg(target_os = "linux")]
            let _view = containment::settle_faults::complete_view(pid);
            timeout(Duration::from_secs(30), containment::terminate(&slot))
                .await
                .unwrap();
            assert!(
                subc_os::child_exit::observe(pid).is_err(),
                "the settled pin was reaped"
            );
            assert!(live_children::read_record_entries(&path)
                .unwrap()
                .0
                .is_empty());
            drop(outsider);
        }

        /// A `/bin/sleep 60` in process group `group`, or in a new group of
        /// its own when `group` is 0.
        fn group_child(scratch: &ScratchDir, group: u32) -> AdoptionTestChild {
            use std::os::unix::process::CommandExt;
            AdoptionTestChild(
                std::process::Command::new("/bin/sleep")
                    .arg("60")
                    .envs(spec("sample", scratch).env)
                    .process_group(i32::try_from(group).unwrap())
                    .spawn()
                    .unwrap(),
            )
        }

        /// The handover facts and recorded row of a carried container whose
        /// pin is the running process `pin`.
        fn carried_facts(pin: u32) -> (CarriedContainerWitness, live_children::RecordedChild) {
            let start = recorded(pin, "sample").child.start_time.unwrap();
            let witness = CarriedContainerWitness {
                pgid: pin,
                pin_pid: pin,
                created_start_time: start,
                boot_id: subc_os::boot_id::current().unwrap(),
                session_id: subc_os::process_group::session_id(std::process::id())
                    .unwrap()
                    .unwrap(),
            };
            let row = live_children::RecordedChild {
                child: live_children::LiveChild {
                    module_id: "sample".into(),
                    pid: pin,
                    protocol: ModuleProtocol::Subc,
                    start_time: Some(start),
                    executable: None,
                    cgroup_name: None,
                    container: Some(live_children::ContainerIdentity {
                        pgid: Some(pin),
                        created_start_time: Some(start),
                        boot_id: Some(witness.boot_id.clone()),
                        session_id: Some(witness.session_id),
                        cgroup_path: None,
                    }),
                },
                resume_token_sha256: None,
            };
            (witness, row)
        }

        /// When the pin is also the adopted module process, that process can
        /// be signalled by pid. Its reap must wait for any check-and-signal
        /// in flight, and end the signal authority once it happens.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_inherited_pin_is_reaped_only_under_its_signal_lock() {
            let scratch = ScratchDir::new("carried-pin-signal-lock");
            let pin = group_child(&scratch, 0);
            let pid = pin.0.id();
            let record = recorded(pid, "sample");
            let (carried, row) = carried_facts(pid);
            let mut witness = witness(&record);
            witness.carried_container = Some(carried.clone());
            let ReconciledChild::Adopt(prepared) =
                reconcile_child_with_container(witness, Some(&record), Some(&row)).unwrap()
            else {
                panic!("a fully proven carried container should be adopted");
            };
            let verified = prepared.process.verified.clone();
            verified.signal(Signal::KILL).unwrap();
            wait_until(|| subc_os::child_exit::observe(pid).unwrap().is_some()).await;

            // Hold the signal lock as an in-flight check-and-signal would.
            let (locked, is_locked) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let holder = {
                let verified = verified.clone();
                std::thread::spawn(move || {
                    let _signal = verified.reaped.lock().unwrap();
                    locked.send(()).unwrap();
                    released.recv().unwrap();
                })
            };
            is_locked.recv().unwrap();
            #[cfg(target_os = "linux")]
            let _view = containment::settle_faults::complete_view(pid);
            let pin_facts =
                containment::InheritedPin::from_witness(&carried, Some(verified.clone()));
            let settle =
                std::thread::spawn(move || containment::settle_inherited_group(&pin_facts));
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                subc_os::child_exit::observe(pid).unwrap().is_some(),
                "the pin was reaped while a signal check held its lock"
            );
            release.send(()).unwrap();
            holder.join().unwrap();
            settle.join().unwrap().unwrap();
            assert!(
                subc_os::child_exit::observe(pid).is_err(),
                "the settled pin was reaped"
            );
            let state = verified.reaped.lock().unwrap();
            assert!(
                state.pin_reaped && state.reaped,
                "signal authority ended with the reap"
            );
        }

        #[test]
        fn proc_restrictions_that_hide_processes_are_recognized() {
            let line = |mount: &str, superblock: &str| {
                format!("25 1 0:23 / /proc {mount} shared:13 - proc proc {superblock}\n")
            };
            assert_eq!(
                containment::proc_view_restriction(&line("rw,nosuid", "rw")),
                None
            );
            assert_eq!(
                containment::proc_view_restriction(&line("rw", "rw,hidepid=0")),
                None
            );
            assert_eq!(
                containment::proc_view_restriction(&line("rw", "rw,hidepid=off")),
                None
            );
            for restricted in ["hidepid=2", "hidepid=invisible", "hidepid=1", "subset=pid"] {
                assert!(
                    containment::proc_view_restriction(&line("rw", &format!("rw,{restricted}")))
                        .is_some_and(|reason| reason.contains(restricted)),
                    "{restricted}"
                );
            }
            // The last mount on /proc decides.
            let stacked = line("rw", "rw") + &line("rw", "rw,hidepid=2");
            assert!(containment::proc_view_restriction(&stacked).is_some());
            assert!(containment::proc_view_restriction("").is_some());
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn carried_group_settlement_checks_the_real_proc_mount() {
            let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
            let own = std::fs::read_link("/proc/self").unwrap();
            let restriction = containment::proc_view_restriction(&mountinfo).or_else(|| {
                (own.as_os_str() != std::process::id().to_string().as_str())
                    .then(|| "another PID namespace".into())
            });
            match restriction {
                Some(reason) => {
                    let error =
                        containment::require_complete_process_view(std::process::id()).unwrap_err();
                    assert!(error.to_string().contains(&reason), "{error}");
                }
                None => containment::require_complete_process_view(std::process::id()).unwrap(),
            }
        }

        /// A zombie member has exited and cannot fork, so it does not keep the
        /// group from settling. An incomplete process list never proves the
        /// group empty: the fence holds, reports why once, and the module's
        /// waiting reason says so, until the list is complete again.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn settlement_ignores_zombies_and_holds_on_an_incomplete_process_list() {
            let scratch = ScratchDir::new("carried-settle-visibility");
            let pin = group_child(&scratch, 0);
            let pid = pin.0.id();
            let mut helper = group_child(&scratch, pid);
            let (carried, row) = carried_facts(pid);
            let path = scratch.join("live-children.json");
            live_children::write_record_with_reasons(
                &path,
                std::slice::from_ref(&row),
                Default::default(),
            )
            .unwrap();
            let roster = crate::child_roster::ChildRoster::default();
            roster.record_to_with_adopted(
                path.clone(),
                &live_children::AdoptedPids::from_classes([], [pid]),
            );
            // The helper exits but stays an unreaped zombie in the group.
            helper.0.kill().unwrap();
            wait_until(|| {
                subc_os::child_exit::observe(helper.0.id())
                    .unwrap()
                    .is_some()
            })
            .await;
            rustix::process::kill_process(raw_pid(pid).unwrap(), Signal::KILL).unwrap();
            wait_until(|| subc_os::child_exit::observe(pid).unwrap().is_some()).await;

            #[cfg(target_os = "linux")]
            containment::settle_faults::set_mountinfo(
                pid,
                Some("25 1 0:23 / /proc rw - proc proc rw,hidepid=2\n"),
            );
            #[cfg(target_os = "linux")]
            {
                let reports = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let held = roster.held_container_row("sample", pid, carried.created_start_time);
                let facts = containment::InheritedPin::from_witness(&carried, None);
                let counted = reports.clone();
                let holding = tokio::spawn(async move {
                    containment::hold_until_settled("sample", &facts, held, |_| {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    })
                    .await
                });
                tokio::time::sleep(Duration::from_millis(600)).await;
                assert!(
                    !holding.is_finished(),
                    "an incomplete process list proved nothing"
                );
                assert_eq!(reports.load(std::sync::atomic::Ordering::SeqCst), 1);
                assert!(subc_os::child_exit::observe(pid).unwrap().is_some());
                let (_, reason) = roster.previous_instance("sample").unwrap();
                assert!(
                    reason.waiting_message(pid).contains("hidepid=2"),
                    "{reason:?}"
                );
                let _view = containment::settle_faults::complete_view(pid);
                assert!(timeout(Duration::from_secs(10), holding)
                    .await
                    .unwrap()
                    .unwrap());
            }
            #[cfg(not(target_os = "linux"))]
            {
                let held = roster.held_container_row("sample", pid, carried.created_start_time);
                let facts = containment::InheritedPin::from_witness(&carried, None);
                assert!(timeout(
                    Duration::from_secs(10),
                    containment::hold_until_settled("sample", &facts, held, |_| {})
                )
                .await
                .unwrap());
            }
            assert!(
                subc_os::child_exit::observe(pid).is_err(),
                "the settled pin was reaped"
            );
            assert!(roster.previous_instance("sample").is_none());
            assert!(live_children::read_record_entries(&path)
                .unwrap()
                .0
                .is_empty());
            helper.0.wait().unwrap();
        }

        /// When ending a rebuilt container cannot reap its pin yet, the row is
        /// held with the reap authority and retried; it is never dropped while
        /// the pin is unreaped.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_unreaped_inherited_pin_keeps_its_row_until_a_retry_reaps_it() {
            let scratch = ScratchDir::new("carried-pin-retry");
            let pin = group_child(&scratch, 0);
            let pid = pin.0.id();
            let (carried, row) = carried_facts(pid);
            let path = scratch.join("live-children.json");
            live_children::write_record_with_reasons(
                &path,
                std::slice::from_ref(&row),
                Default::default(),
            )
            .unwrap();
            let roster = crate::child_roster::ChildRoster::default();
            roster.record_to_with_adopted(
                path.clone(),
                &live_children::AdoptedPids::from_classes([pid], []),
            );
            let slot = containment::Slot::default();
            containment::adopt_after_upgrade("sample", pid, &roster, &slot, &carried, &row, None)
                .unwrap();
            #[cfg(target_os = "linux")]
            let _view = containment::settle_faults::complete_view(pid);
            containment::settle_faults::fail_reaps(pid, 3);
            timeout(Duration::from_secs(30), containment::terminate(&slot))
                .await
                .unwrap();
            let (_, reason) = roster
                .previous_instance("sample")
                .expect("an unreaped pin keeps its container's row");
            assert!(
                reason
                    .waiting_message(pid)
                    .contains("injected transient pin wait failure"),
                "{reason:?}"
            );
            assert_eq!(
                live_children::read_record_entries(&path).unwrap().0.len(),
                1
            );
            timeout(Duration::from_secs(10), async {
                while roster.previous_instance("sample").is_some() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the retry reaps the pin and releases the row");
            assert!(
                subc_os::child_exit::observe(pid).is_err(),
                "the retry reaped the pin"
            );
            assert!(live_children::read_record_entries(&path)
                .unwrap()
                .0
                .is_empty());
        }

        #[tokio::test]
        async fn a_carried_fence_write_failure_holds_the_module_until_the_row_is_durable() {
            let scratch = ScratchDir::new("carried-fence-write-retry");
            let pin = group_child(&scratch, 0);
            let pid = pin.0.id();
            let record = recorded(pid, "sample");
            let (carried, row) = carried_facts(pid);
            let mut witness = witness(&record);
            witness.carried_container = Some(carried);
            let ReconciledChild::Held(held) =
                reconcile_child_with_unrecorded_fence(witness, Some(&record)).unwrap()
            else {
                panic!("a missing row must hold the module");
            };
            let path = scratch.join("live-children.json");
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, ["sample".to_owned()]);
            let restart = RestartPolicy::default();
            let supervisor = Supervisor::new_for_test(Arc::new(Registry::default()), restart)
                .with_handle(handle.clone());
            supervisor.child_roster.record_to_with_adopted(
                path.clone(),
                &live_children::AdoptedPids::from_classes([], [pid]),
            );
            // Atomic replacement cannot replace a directory with a file.
            std::fs::create_dir(&path).unwrap();
            let mut launch = spec("sample", &scratch);
            launch.carry_containment = true;
            let registered = supervisor
                .register_configured_with_health(
                    launch,
                    false,
                    HealthConfig::default(),
                    None,
                    restart,
                    Duration::from_secs(60),
                )
                .unwrap();
            let watcher = supervisor.watch_unresolved_with_fence(
                *held,
                Some(registered),
                true,
                Some(row.clone()),
            );
            tokio::time::sleep(Duration::from_millis(220)).await;
            let module = handle.get("sample").unwrap();
            let status = module.status().unwrap();
            assert!(
                status
                    .waiting_for_previous_detail
                    .as_deref()
                    .is_some_and(|detail| {
                        detail.contains("carried container fence has not been recorded yet")
                    }),
                "{status:?}"
            );
            assert_eq!(status.spawn_generation, 0);
            assert_eq!(supervisor.child_roster.live_count_for_test(), 0);
            assert_eq!(
                handle.resume_report().unwrap()["modules"][0]["disposition"],
                "blocked"
            );

            #[cfg(target_os = "linux")]
            let _view = containment::settle_faults::complete_view(pid);
            containment::settle_faults::fail_reaps(pid, usize::MAX);
            assert!(subc_os::child_exit::observe(pid).unwrap().is_none());
            std::fs::remove_dir(&path).unwrap();
            wait_until(|| {
                live_children::read_record_entries(&path).is_ok_and(|(rows, _)| rows.contains(&row))
            })
            .await;
            assert_eq!(module.status().unwrap().waiting_for_previous_pid, Some(pid));
            assert_eq!(module.status().unwrap().spawn_generation, 0);
            watcher.abort();
            assert!(watcher.await.unwrap_err().is_cancelled());
            containment::settle_faults::fail_reaps(pid, 0);
        }

        /// Configuration preparation can wait. If the carried container stops
        /// proving its pin meanwhile, installation refuses the module instead
        /// of adopting it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn installation_rechecks_the_carried_container_after_preparation() {
            let scratch = ScratchDir::new("carried-final-recheck");
            let pin = group_child(&scratch, 0);
            let pin_pid = pin.0.id();
            let module_child = group_child(&scratch, pin_pid);
            let module_pid = module_child.0.id();
            let (carried, container_row) = carried_facts(pin_pid);
            // The module restarted inside its container: the pin has exited.
            rustix::process::kill_process(raw_pid(pin_pid).unwrap(), Signal::KILL).unwrap();
            wait_until(|| subc_os::child_exit::observe(pin_pid).unwrap().is_some()).await;
            let record = recorded(module_pid, "sample");
            let mut witness = witness(&record);
            witness.containment = ContainmentWitness::ProcessGroup {
                leader_pid: pin_pid,
                leader_start_time: carried.created_start_time,
            };
            witness.carried_container = Some(carried);
            let ReconciledChild::Adopt(prepared) =
                reconcile_child_with_container(witness, Some(&record), Some(&container_row))
                    .unwrap()
            else {
                panic!("a fully proven carried container should be adopted");
            };

            let path = scratch.join("live-children.json");
            live_children::write_record_with_reasons(
                &path,
                &[record, container_row],
                BTreeMap::new(),
            )
            .unwrap();
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, ["sample".to_owned()]);
            let restart = RestartPolicy::new(0, Duration::from_secs(60));
            let supervisor = Supervisor::new_for_test(Arc::new(Registry::default()), restart)
                .with_handle(handle.clone());
            supervisor.child_roster.record_to_with_adopted(
                path,
                &live_children::AdoptedPids::from_classes([module_pid, pin_pid], []),
            );
            // Break the pin proof while preparation is in progress: something
            // other than the container reaps the pin.
            supervisor
                .child_roster
                .set_admission_hook_for_test(move |_, stage, _| {
                    if stage == "after_resume_preparation" {
                        let _ = rustix::process::waitpid(
                            Some(raw_pid(pin_pid).unwrap()),
                            WaitOptions::empty(),
                        );
                    }
                    true
                });
            let mut launch = spec("sample", &scratch);
            launch.carry_containment = true;
            let registered = supervisor
                .register_configured_with_health(
                    launch,
                    false,
                    HealthConfig::default(),
                    None,
                    restart,
                    Duration::from_secs(60),
                )
                .unwrap();
            supervisor
                .start_adopted_after_upgrade(
                    registered,
                    *prepared,
                    [None, None],
                    [1; 16],
                    Instant::now() + Duration::from_secs(60),
                    true,
                )
                .await
                .unwrap();
            timeout(Duration::from_secs(10), async {
                while subc_os::child_exit::observe(module_pid).is_ok_and(|exit| exit.is_none()) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the module was refused instead of waiting to resume");
            assert_ne!(
                handle.resume_report().unwrap()["modules"][0]["disposition"],
                "resumed"
            );
        }

        #[test]
        #[ignore = "subprocess of carried_resume_hello_refuses_a_module_that_left_its_group"]
        fn leave_group_on_stdin() {
            let mut line = String::new();
            assert!(std::io::stdin().read_line(&mut line).unwrap() > 0);
            rustix::process::setpgid(None, None).unwrap();
            // Do not exit: the daemon must refuse HELLO and stop this child.
            let _ = std::io::stdin().read_line(&mut line);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn carried_resume_hello_refuses_a_module_that_left_its_group() {
            use std::{os::unix::process::CommandExt, process::Stdio};
            let scratch = ScratchDir::new("carried-resume-hello-left-group");
            let pin = group_child(&scratch, 0);
            let pin_pid = pin.0.id();
            let mut module = AdoptionTestChild(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--ignored",
                        "--exact",
                        "supervise::live_upgrade::unix::tests::leave_group_on_stdin",
                    ])
                    .envs(spec("sample", &scratch).env)
                    .process_group(i32::try_from(pin_pid).unwrap())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let pid = module.0.id();
            let (carried, container_row) = carried_facts(pin_pid);
            #[cfg(target_os = "linux")]
            let _view = containment::settle_faults::complete_view(pin_pid);
            let mut record = recorded(pid, "sample");
            let hello = serde_json::json!({
                "manifest": {"module_id": "sample"},
                "resume_token": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            });
            let hash = HexBytes(resume_hello::parse_resume_hash(&hello).unwrap());
            record.resume_token_sha256 = Some(hash.to_string());
            let mut witness = witness(&record);
            witness.resume_token_sha256 = hash;
            witness.containment = ContainmentWitness::ProcessGroup {
                leader_pid: pin_pid,
                leader_start_time: carried.created_start_time,
            };
            witness.carried_container = Some(carried);
            let ReconciledChild::Adopt(prepared) =
                reconcile_child_with_container(witness, Some(&record), Some(&container_row))
                    .unwrap()
            else {
                panic!("a fully proven carried container should be adopted");
            };
            let path = scratch.join("live-children.json");
            live_children::write_record_with_reasons(
                &path,
                &[record, container_row],
                BTreeMap::new(),
            )
            .unwrap();
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, ["sample".to_owned()]);
            let restart = RestartPolicy::default();
            let supervisor = Supervisor::new_for_test(Arc::new(Registry::default()), restart)
                .with_handle(handle.clone());
            supervisor.child_roster.record_to_with_adopted(
                path,
                &live_children::AdoptedPids::from_classes([pid, pin_pid], []),
            );
            let mut launch = spec("sample", &scratch);
            launch.carry_containment = true;
            let registered = supervisor
                .register_configured_with_health(
                    launch,
                    false,
                    HealthConfig::default(),
                    None,
                    restart,
                    Duration::from_secs(60),
                )
                .unwrap();
            supervisor
                .start_adopted_after_upgrade(
                    registered,
                    *prepared,
                    [None, None],
                    [1; 16],
                    Instant::now() + Duration::from_secs(60),
                    true,
                )
                .await
                .unwrap();

            module
                .0
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"leave\n")
                .unwrap();
            wait_until(|| subc_os::process_group::pgid(pid).unwrap() == Some(pid)).await;
            let attempt = handle.pending_adoptions.verify(&hello, pid).unwrap();
            assert_eq!(
                attempt.accept(|_, _| Ok(((), None))),
                Err(resume_hello::REFUSED)
            );
            assert!(!handle.pending_adoptions.contains("sample"));
            wait_until(|| subc_os::child_exit::observe(pid).is_err()).await;
            wait_until(|| subc_os::child_exit::observe(pin_pid).is_err()).await;
            assert_ne!(
                handle.resume_report().unwrap()["modules"][0]["disposition"],
                "resumed"
            );
        }

        #[tokio::test]
        async fn held_child_is_left_unsignalled_and_resolved_only_after_its_exit() {
            let (_scratch, mut child) = running_child().await;
            let mut recorded = recorded(child.pid, "sample");
            recorded.child.executable = None;
            let ReconciledChild::Held(held) =
                reconcile_child(witness(&recorded), Some(&recorded)).unwrap()
            else {
                panic!("unverified child should be held");
            };
            assert!(!held.ending);
            assert!(subc_os::child_exit::observe(child.pid).unwrap().is_none());
            let child_watch = tokio::spawn(held.reap());
            child.start_kill().unwrap();
            timeout(Duration::from_secs(5), child_watch)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(subc_os::child_exit::observe(child.pid).is_err());
            child.release_roster();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
        async fn held_group_scan_waits_without_signalling_or_blocking_runtime() {
            use std::{os::unix::process::CommandExt, process::Stdio};
            let scratch = ScratchDir::new("held-group-empty-proof");
            let env = spec("sample", &scratch).env;
            let mut old = AdoptionTestChild(
                std::process::Command::new("/bin/sh")
                    .args(["-c", "read line"])
                    .envs(env.clone())
                    .process_group(0)
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let mut helper = std::process::Command::new("/bin/sleep")
                .arg("60")
                .envs(env)
                .process_group(i32::try_from(old.0.id()).unwrap())
                .spawn()
                .unwrap();
            let mut record = recorded(old.0.id(), "sample");
            record.child.executable = None;
            let ReconciledChild::Held(held) =
                reconcile_child(witness(&record), Some(&record)).unwrap()
            else {
                panic!("unverified group should be held");
            };
            assert!(!held.ending);
            drop(old.0.stdin.take());
            let pid = old.0.id();
            wait_until(|| subc_os::child_exit::observe(pid).unwrap().is_some()).await;
            let resolution = tokio::spawn(held.reap());
            let (served, served_rx) = oneshot::channel();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = served.send(());
            });
            timeout(Duration::from_secs(1), served_rx)
                .await
                .expect("one Tokio worker stayed responsive while the group scan waited")
                .unwrap();
            assert!(!resolution.is_finished());
            assert!(subc_os::child_exit::observe(pid).unwrap().is_some());
            assert!(subc_os::process_group::inspect(helper.id())
                .unwrap()
                .is_some_and(|member| !member.exited));
            helper.kill().unwrap();
            let helper_reaper = tokio::task::spawn_blocking(move || helper.wait());
            timeout(Duration::from_secs(5), resolution)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            helper_reaper.await.unwrap().unwrap();
            assert!(subc_os::child_exit::observe(pid).is_err());
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn cgroup_kill_uses_the_fstat_checked_directory_not_its_replacement() {
            let scratch = ScratchDir::new("adopted-cgroup-pin");
            let path = scratch.join("group");
            let moved = scratch.join("moved");
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("cgroup.kill"), b"0").unwrap();
            std::fs::write(path.join("cgroup.events"), b"populated 1\n").unwrap();
            let target = CgroupTarget::capture(&path).unwrap();
            target
                .kill_with_leader(|_| {
                    std::fs::rename(&path, &moved).unwrap();
                    std::fs::create_dir(&path).unwrap();
                    std::fs::write(path.join("cgroup.kill"), b"0").unwrap();
                    true
                })
                .unwrap();
            assert_eq!(std::fs::read(moved.join("cgroup.kill")).unwrap(), b"1");
            assert_eq!(std::fs::read(path.join("cgroup.kill")).unwrap(), b"0");
            assert!(target.kill_with_leader(|_| true).is_err());
            assert_eq!(
                target.settle(true).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(std::fs::read(path.join("cgroup.kill")).unwrap(), b"0");
            std::fs::write(moved.join("cgroup.events"), b"populated 0\n").unwrap();
            target.settle(true).unwrap();
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn cgroup_settles_only_removal_observed_through_its_pinned_descriptor() {
            let scratch = ScratchDir::new("adopted-cgroup-removal");
            let path = scratch.join("group");
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("cgroup.events"), b"populated 1\n").unwrap();
            let pinned = CgroupTarget::capture(&path).unwrap();
            let identity = pinned.identity.clone();
            std::fs::remove_file(path.join("cgroup.events")).unwrap();
            std::fs::remove_dir(&path).unwrap();
            pinned.settle(false).unwrap();

            let missing = CgroupTarget::from_witness(path, identity);
            assert!(missing.directory.is_none());
            assert!(missing.settle(false).is_err());
        }

        #[tokio::test]
        async fn exited_adopted_leader_pins_the_group_through_final_signal() {
            use std::{
                io::{BufRead, BufReader},
                os::unix::process::CommandExt,
                process::Stdio,
            };
            let scratch = ScratchDir::new("adopted-group-pin");
            let env = spec("sample", &scratch).env;
            let mut old = AdoptionTestChild(
                std::process::Command::new("/bin/sh")
                    .args(["-c", "sleep 60 & echo $!; read line"])
                    .envs(env)
                    .process_group(0)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let mut helper = String::new();
            BufReader::new(old.0.stdout.take().unwrap())
                .read_line(&mut helper)
                .unwrap();
            let helper: u32 = helper.trim().parse().unwrap();
            let record = recorded(old.0.id(), "sample");
            let ReconciledChild::Adopt(child) =
                reconcile_child(witness(&record), Some(&record)).unwrap()
            else {
                panic!("group was not adopted");
            };
            let mut process = child.process;
            drop(old.0.stdin.take());
            timeout(Duration::from_secs(5), process.wait())
                .await
                .unwrap()
                .unwrap();
            assert!(subc_os::process_group::inspect(helper)
                .unwrap()
                .is_some_and(|member| !member.exited));
            process.reap().unwrap();
            assert!(
                subc_os::process_group::inspect(helper).unwrap().is_none(),
                "reap returned before the adopted group helper was reaped"
            );
        }

        #[tokio::test]
        async fn gone_group_leader_stays_held_without_container_proof() {
            const REUSED_PID: &str = "SUBC_TEST_STALE_REUSED_PID";
            if let Ok(pid) = std::env::var(REUSED_PID) {
                let mut reused = recorded(pid.parse().unwrap(), "sample");
                reused.child.start_time = reused.child.start_time.map(|start| start + 1);
                assert!(matches!(
                    reconcile_child(witness(&reused), Some(&reused)).unwrap(),
                    ReconciledChild::Exited
                ));
                return;
            }
            let (scratch, mut child) = running_child().await;
            let record = recorded(child.pid, "sample");
            child.start_kill().unwrap();
            child.wait().await.unwrap();
            child.finish_exit(false).await.unwrap();
            assert!(matches!(
                reconcile_child(witness(&record), Some(&record)).unwrap(),
                ReconciledChild::Held(_)
            ));
            // A sibling can inspect this nonleader PID without owning it or using the test runner's PID.
            let nonleader = AdoptionTestChild(
                std::process::Command::new("/bin/sleep")
                    .arg("60")
                    .envs(spec("sample", &scratch).env)
                    .spawn()
                    .unwrap(),
            );
            let checked = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "supervise::live_upgrade::unix::tests::gone_group_leader_stays_held_without_container_proof",
                ])
                .envs(spec("sample", &scratch).env)
                .env(REUSED_PID, nonleader.0.id().to_string())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&checked.stdout);
            assert!(
                checked.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&checked.stderr)
            );
        }

        async fn wait_until(mut condition: impl FnMut() -> bool) {
            // A start alone may wait five seconds for the settings owner.
            timeout(Duration::from_secs(20), async {
                while !condition() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("upgrade condition did not hold");
        }

        /// Begins an upgrade once the started modules can be stopped by their
        /// records and the service has finished with their start.
        async fn begin_upgrade(
            supervisor: &Supervisor,
            handle: &SupervisorHandle,
        ) -> UpgradeAttempt {
            wait_until(|| supervisor.child_roster.programs_recorded_for_test()).await;
            let mut attempt = None;
            wait_until(|| {
                attempt = handle.begin_upgrade().ok();
                attempt.is_some()
            })
            .await;
            attempt.unwrap()
        }

        async fn install_test_adoptee(
            wait_test: TestWait,
            invalid_image: bool,
            sample: Option<KillIdentitySample>,
        ) -> (ScratchDir, AdoptionTestChild, SupervisorHandle, Supervisor) {
            use std::{io::Read, os::unix::process::CommandExt, process::Stdio};
            let scratch = ScratchDir::new("upgrade-held-child");
            let id = "sample";
            let spec = spec(id, &scratch);
            // A program that already ended by TERM can't be killed any more, so where the
            // kill matters, it has to live through TERM.
            let outlives_term = sample.is_some() || matches!(wait_test, TestWait::Held(_));
            let mut command = if outlives_term {
                let mut command = std::process::Command::new("/bin/sh");
                // Stay alive through TERM and notify the test after installing
                // the trap. Closing stdin then gives the test control of exit.
                command
                    .args(["-c", "trap '' TERM; printf r; read line"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped());
                command
            } else {
                let mut command = std::process::Command::new(&spec.program);
                command.args(&spec.args);
                command
            };
            let mut old = AdoptionTestChild(
                command
                    .envs(spec.env.iter().cloned())
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            if outlives_term {
                let mut ready = [0];
                old.0.stdout.take().unwrap().read_exact(&mut ready).unwrap();
                assert_eq!(ready, *b"r");
            }
            let record = recorded(old.0.id(), id);
            let ReconciledChild::Adopt(mut prepared) =
                reconcile_child(witness(&record), Some(&record)).unwrap()
            else {
                panic!("child was not adopted");
            };
            prepared.process.wait_test = wait_test;
            *prepared
                .process
                .verified
                .kill_identity_sample
                .lock()
                .unwrap() = sample;
            if invalid_image {
                Arc::get_mut(&mut prepared.process.verified)
                    .unwrap()
                    .recorded
                    .executable = None;
            }
            let path = scratch.join("live-children.json");
            live_children::write_record_with_reasons(&path, &[record], BTreeMap::new()).unwrap();
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, [id.to_owned()]);
            let supervisor =
                Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default())
                    .with_handle(handle.clone());
            supervisor.child_roster.record_to_with_adopted(
                path,
                &live_children::AdoptedPids::from_classes([old.0.id()], []),
            );
            let registered = supervisor
                .register_configured_with_health(
                    spec,
                    true,
                    HealthConfig::default(),
                    Some(10),
                    RestartPolicy::default(),
                    Duration::from_secs(1),
                )
                .unwrap();
            supervisor
                .start_adopted_after_upgrade(
                    registered,
                    *prepared,
                    [None, None],
                    [1; 16],
                    Instant::now() + Duration::from_secs(60),
                    true,
                )
                .await
                .unwrap();
            (scratch, old, handle, supervisor)
        }

        #[tokio::test]
        async fn refused_adoptee_stop_fences_start_until_held_child_exits() {
            let (_scratch, mut old, handle, supervisor) =
                install_test_adoptee(TestWait::Normal, true, None).await;
            let id = "sample";
            let pid = old.0.id();
            handle
                .pending_adoptions
                .remove_pending(id, [1; 16])
                .unwrap()
                .accepted
                .send(Ok(None))
                .unwrap();
            wait_until(|| handle.upgrade_state.disposition(id) == Some(Disposition::Resumed)).await;
            let module = handle.get(id).unwrap();
            let error = module.stop().await.unwrap_err();
            assert!(matches!(error, SuperviseError::Kill { .. }));
            assert!(
                handle.lifecycle_operation(Some(id)).await.is_err(),
                "a following start must be refused"
            );
            assert_eq!(supervisor.child_roster.previous_instance_pid(id), Some(pid));
            let generation = module.status().unwrap().spawn_generation;
            let _ = module.set_enabled(true).await;
            assert_eq!(module.status().unwrap().spawn_generation, generation);
            assert!(subc_os::child_exit::observe(pid).unwrap().is_none());
            old.0.kill().unwrap();
            wait_until(|| !handle.adoption_blocks(id)).await;
            assert_eq!(
                handle.upgrade_state.disposition(id),
                Some(Disposition::Stopped)
            );
            assert!(subc_os::child_exit::observe(pid).is_err());
        }

        #[tokio::test]
        async fn pending_watch_error_transfers_to_a_held_observer() {
            let (_scratch, mut old, handle, supervisor) =
                install_test_adoptee(TestWait::Error, false, None).await;
            let id = "sample";
            let pid = old.0.id();
            wait_until(|| handle.upgrade_state.disposition(id) == Some(Disposition::Blocked)).await;
            assert_eq!(supervisor.child_roster.previous_instance_pid(id), Some(pid));
            old.0.kill().unwrap();
            let module = handle.get(id).unwrap();
            wait_until(|| module.status().unwrap().pid.is_some_and(|new| new != pid)).await;
            assert_eq!(
                handle.upgrade_state.disposition(id),
                Some(Disposition::Restarted)
            );
            assert!(subc_os::child_exit::observe(pid).is_err());
            module.stop().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn upgrade_returns_stuck_without_dropping_the_child_after_kill_grace() {
            let (observed_alive, checked) = oneshot::channel();
            let (proceed, sample_identity) = std::sync::mpsc::channel();
            let (_scratch, mut old, handle, supervisor) = install_test_adoptee(
                TestWait::Stuck,
                false,
                Some(KillIdentitySample {
                    observed_alive,
                    sample_identity,
                }),
            )
            .await;
            let pid = old.0.id();
            let exit = async_watch(pid).unwrap();
            let id = "sample";
            handle
                .pending_adoptions
                .remove_pending(id, [1; 16])
                .unwrap()
                .accepted
                .send(Ok(None))
                .unwrap();
            wait_until(|| handle.upgrade_state.disposition(id) == Some(Disposition::Resumed)).await;
            let attempt = handle.begin_upgrade().unwrap();
            let stop = tokio::spawn(async move {
                let result = attempt.stop_restarting(vec![id.into()]).await;
                (attempt, result)
            });
            timeout(Duration::from_secs(5), checked)
                .await
                .unwrap()
                .unwrap();
            drop(old.0.stdin.take());
            let _ready = timeout(Duration::from_secs(5), exit.readable())
                .await
                .unwrap()
                .unwrap();
            assert!(subc_os::child_exit::observe(pid).unwrap().is_some());
            proceed.send(()).unwrap();
            let (attempt, result) =
                timeout(drain::UPGRADE_KILL_GRACE + Duration::from_secs(1), stop)
                    .await
                    .unwrap()
                    .unwrap();
            let error = result[id]
                .as_ref()
                .expect_err("a stuck child must prevent exec");
            assert!(
                error.to_string().contains("child remains owned"),
                "expected the owned-child kill-grace timeout, got: {error} ({error:?})"
            );
            assert_eq!(supervisor.child_roster.live_count_for_test(), 1);
            assert!(handle.upgrade_state.disposition(id) == Some(Disposition::Resumed));
            drop(attempt);
        }

        /// The kill works, but the service doesn't see the process end.
        #[tokio::test]
        async fn a_long_wait_after_the_kill_is_logged_once_a_minute() {
            #[derive(Clone, Default)]
            struct Log(Arc<Mutex<Vec<u8>>>);
            impl std::io::Write for Log {
                fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> io::Result<()> {
                    Ok(())
                }
            }
            let log = Log::default();
            let writer = log.clone();
            // The test's runtime has one thread, so every task logs here.
            let _capture = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(move || writer.clone())
                    .with_ansi(false)
                    .finish(),
            );
            let lines = || {
                String::from_utf8_lossy(&log.0.lock().unwrap())
                    .lines()
                    .filter(|line| line.contains("still waiting"))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            };
            let (release, held) = tokio::sync::watch::channel(false);
            let (_scratch, old, handle, _supervisor) =
                install_test_adoptee(TestWait::Held(held), false, None).await;
            let id = "sample";
            handle
                .pending_adoptions
                .remove_pending(id, [1; 16])
                .unwrap()
                .accepted
                .send(Ok(None))
                .unwrap();
            wait_until(|| handle.upgrade_state.disposition(id) == Some(Disposition::Resumed)).await;
            let module = handle.get(id).unwrap();
            let stopping = module.clone();
            // With the clock paused, the minutes pass as soon as nothing else runs.
            tokio::time::pause();
            let stop = tokio::spawn(async move { stopping.stop().await });
            // Stopping takes real time, in which the paused clock can run far ahead. So the test waits for the two
            // lines and reads from them how long each one had waited.
            let give_up = std::time::Instant::now() + Duration::from_secs(30);
            while lines().len() < 2 && std::time::Instant::now() < give_up {
                assert!(!stop.is_finished(), "the stop ended: {:?}", stop.await);
                std::thread::sleep(Duration::from_millis(1));
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            let said = lines();
            assert_eq!(said.len(), 2, "{said:?}");
            for (line, waited) in said.iter().zip([60, 120]) {
                assert!(line.contains("WARN"), "{line}");
                for part in [
                    format!("module_id=\"{id}\""),
                    format!("pid={}", old.0.id()),
                    format!("waited_secs={waited}"),
                ] {
                    assert!(line.contains(&part), "{part} is missing in {line}");
                }
            }
            assert_eq!(module.state().unwrap(), ModuleState::Draining);
            tokio::time::resume();
            release.send(true).unwrap();
            stop.await.unwrap().unwrap();
        }

        #[tokio::test]
        async fn wake_pair_emfile_keeps_ordinary_pipes_capturing_without_park() {
            let scratch = ScratchDir::new("capture-emfile");
            let path = scratch.join("capture.log");
            let sink = ChildOutputSink::open(&path, cortexkit_log::Retention::default()).unwrap();
            let ring = Arc::new(Mutex::new(StderrRing::new(StderrTailConfig::default())));
            let (stdout, mut out) = std::io::pipe().unwrap();
            let (stderr, mut err) = std::io::pipe().unwrap();
            child_output::fail_next_pair_for_test();
            let pumps = child_output::resume(
                [
                    Some((stdout.into(), Vec::new())),
                    Some((stderr.into(), Vec::new())),
                ],
                sink,
                &ring,
                "sample",
                false,
            );
            assert!(pumps.stop.is_none());
            out.write_all(b"ordinary stdout\n").unwrap();
            err.write_all(b"ordinary stderr\n").unwrap();
            drop((out, err));
            wait_for_log(&path, "ordinary stdout").await;
            wait_for_log(&path, "ordinary stderr").await;
        }

        /// The new image treats a module that the handover file doesn't list as at
        /// a cold start: only the settings decide, also if a person had started a
        /// module that the settings have disabled.
        #[tokio::test]
        async fn a_failed_module_that_waits_for_its_retry_is_left_out_of_a_handover() {
            let scratch = ScratchDir::new("upgrade-failed-module");
            let handle = SupervisorHandle::new();
            let supervisor = Supervisor::new_for_test(
                Arc::new(Registry::default()),
                RestartPolicy::new(0, Duration::ZERO),
            )
            .with_handle(handle.clone());
            let crashing = ModuleSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "exit 17".into()],
                ..spec("sample", &scratch)
            };
            let module = supervisor.supervise_configured(crashing, true).unwrap();
            wait_until(|| module.state().unwrap() == ModuleState::Failed).await;
            let retry = module.retry_deadline_for_test();
            assert!(retry.is_some());

            let attempt = handle.begin_upgrade().unwrap();
            let selected = attempt.select().await.unwrap();
            assert!(selected.stopped.is_empty() && selected.restarting.is_empty());
            assert!(selected.config_enabled.is_empty());
            drop(attempt);
            // An upgrade that ends here leaves the module and its retry alone.
            assert_eq!(module.state().unwrap(), ModuleState::Failed);
            assert_eq!(module.retry_deadline_for_test(), retry);

            // A person's stop counts, whatever the module waited for.
            module.set_enabled(false).await.unwrap();
            let attempt = handle.begin_upgrade().unwrap();
            assert_eq!(attempt.select().await.unwrap().stopped, ["sample"]);
        }

        #[tokio::test]
        async fn a_module_waiting_for_its_approval_still_waits_for_it_after_an_upgrade() {
            let (_store, owner, supervisor, _, spec) =
                crate::config_gate::runtime::RuntimeOwner::unactivated_supervisor_fixture_for_test(
                );
            let handle = SupervisorHandle::new();
            let supervisor = supervisor.with_handle(handle.clone());
            std::fs::remove_file(&spec.program).unwrap();
            std::fs::write(&spec.program, "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
            let parked = |module: &SupervisedModule| {
                let state = lock_snapshot(&module.inner.snapshot).unwrap();
                state.config_hold_parked && state.enabled && !state.process_alive
            };
            let module = supervisor.supervise_configured(spec.clone(), true).unwrap();
            assert!(parked(&module), "{:?}", module.status());
            let attempt = handle.begin_upgrade().unwrap();
            let selected = attempt.select().await.unwrap();
            assert!(selected.stopped.is_empty() && selected.restarting.is_empty());
            drop(attempt);
            assert!(parked(&module));

            // The new image starts a module that the handover file doesn't list
            // as at a cold start.
            let supervisor =
                Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default())
                    .with_handle(SupervisorHandle::new())
                    .with_config_runtime(owner);
            let registered = supervisor
                .register_configured_with_health(
                    spec,
                    true,
                    HealthConfig::default(),
                    None,
                    RestartPolicy::default(),
                    Duration::from_secs(60),
                )
                .unwrap();
            let module = supervisor
                .start_registered_configured_async(registered, None, true)
                .await
                .unwrap();
            assert!(parked(&module), "{:?}", module.status());
            assert_eq!(module.status().unwrap().spawn_generation, 0);
        }

        #[tokio::test]
        async fn unchanged_configured_true_module_stays_stopped_in_handover() {
            let scratch = ScratchDir::new("upgrade-stopped");
            let handle = SupervisorHandle::new();
            let supervisor =
                Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default())
                    .with_handle(handle.clone());
            let module = supervisor
                .supervise_configured(spec("sample", &scratch), true)
                .unwrap();
            module.set_enabled(false).await.unwrap();
            let closed = supervisor
                .supervise_configured(spec("closed", &scratch), true)
                .unwrap();
            closed.stop().await.unwrap();
            wait_until(|| closed.inner.commands.is_closed()).await;
            let attempt = handle.begin_upgrade().unwrap();
            let selected = attempt.select().await.unwrap();
            assert_eq!(selected.stopped, ["closed", "sample"]);
            assert_eq!(selected.config_enabled.get("sample"), Some(&true));
            let cohort = handover::Cohort {
                carried: selected.carried.into_keys().collect(),
                restarting: selected.restarting,
                stopped: selected.stopped,
                config_enabled: selected.config_enabled,
            };
            assert!(!cohort.allow_start("sample", Some(true)));
            assert!(!cohort.allow_start("closed", Some(true)));
        }

        #[tokio::test]
        async fn upgrade_barrier_serializes_background_dispatch_in_both_directions() {
            let handle = SupervisorHandle::new();
            let already_dispatched = handle.upgrade_state.background_work().unwrap();
            assert!(matches!(
                handle.begin_upgrade(),
                Err(UpgradeBusy::ModuleLifecycle)
            ));
            drop(already_dispatched);
            let attempt = handle.begin_upgrade().unwrap();
            assert!(handle.upgrade_state.background_work().is_none());
            drop(attempt);
            assert!(handle.upgrade_state.background_work().is_some());
        }

        #[tokio::test]
        async fn queued_registration_config_work_holds_the_upgrade_barrier() {
            let handle = SupervisorHandle::new();
            let (started, started_rx) = oneshot::channel();
            let (release, release_rx) = oneshot::channel();
            let (finished, finished_rx) = oneshot::channel();
            assert!(crate::supervise::config_delivery::dispatch_registered_work(
                &handle.upgrade_state,
                async move {
                    let _ = started.send(());
                    let _ = release_rx.await;
                    let _ = finished.send(());
                }
            ));
            started_rx.await.unwrap();
            assert!(matches!(
                handle.begin_upgrade(),
                Err(UpgradeBusy::ModuleLifecycle)
            ));
            release.send(()).unwrap();
            finished_rx.await.unwrap();
            assert!(handle.begin_upgrade().is_ok());
        }

        #[tokio::test]
        async fn select_waiting_behind_exit_publication_keeps_its_reply() {
            let scratch = ScratchDir::new("upgrade-exit-publication");
            let handle = SupervisorHandle::new();
            let registry = Arc::new(Registry::default());
            let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
                .with_handle(handle.clone());
            let attempt = handle.begin_upgrade().unwrap();
            let (reply, received) = oneshot::channel();
            let mut deferred = VecDeque::new();
            let request = SupervisorCommand::Upgrade {
                key: attempt.key.clone(),
                request: ActorRequest::Select(reply),
            };
            assert!(super::super::defer_exit_publication_command(request, &mut deferred).is_none());
            super::super::paused_command(
                deferred.pop_front().unwrap(),
                &attempt.key,
                &spec("sample", &scratch),
                &supervisor.runtime_config(),
                &registry,
                &supervisor.process_liveness,
                &Arc::new(Mutex::new(SupervisorSnapshot::disabled())),
                &mut None,
                &mut deferred,
            )
            .await;
            assert!(matches!(
                received.await.unwrap().unwrap(),
                Some(Selection::Stopped)
            ));
        }

        fn wire_router(
            registry: &Arc<Registry>,
            handle: &SupervisorHandle,
        ) -> (
            Arc<crate::Router>,
            crate::server::ServerAuth,
            subc_transport::ConnectionInfo,
        ) {
            wire_router_with(
                crate::ControlHandler::new(registry.clone()).with_supervisor(handle.clone()),
            )
        }
        fn wire_router_with(
            handler: crate::ControlHandler,
        ) -> (
            Arc<crate::Router>,
            crate::server::ServerAuth,
            subc_transport::ConnectionInfo,
        ) {
            let router = Arc::new(crate::Router::with_control_handler(Arc::new(handler)));
            let info = subc_transport::ConnectionInfo {
                schema: subc_transport::SCHEMA_VERSION,
                wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                endpoints: vec![],
                key: subc_transport::generate_key().unwrap(),
                daemon_id: subc_transport::generate_daemon_id().unwrap(),
                pid: std::process::id(),
                daemon_ver: "test".into(),
            };
            let auth = crate::server::ServerAuth::new(info.key.clone(), info.daemon_id, "test");
            (router, auth, info)
        }

        async fn wire_registration(
            router: &Arc<crate::Router>,
            auth: &crate::server::ServerAuth,
            info: &subc_transport::ConnectionInfo,
            launch: Arc<RegistrationSpawn>,
        ) -> tokio::net::UnixStream {
            launch.set_wire_deadline_for_test(Instant::now() + Duration::from_secs(5));
            let (server, mut peer) = tokio::net::UnixStream::pair().unwrap();
            let router = router.clone();
            let auth = auth.clone();
            tokio::spawn(async move {
                let _ = crate::server::handle_connection_with_origin(
                    server,
                    router,
                    auth,
                    crate::server::LocalOrigin::RegistrationChannel(launch),
                )
                .await;
            });
            subc_transport::authenticate_client(&mut peer, info, Duration::from_secs(5))
                .await
                .unwrap();
            peer
        }

        async fn offer_hello(
            peer: &mut tokio::net::UnixStream,
            id: &str,
            token: Option<&str>,
        ) -> Option<Frame> {
            let manifest = subc_protocol::manifest::ModuleManifest::builder(id, "1.0.0").build();
            let mut hello = serde_json::json!({"protocol_ver": subc_protocol::PROTOCOL_VERSION,
                "manifest": manifest, "module_capabilities": ["live-upgrade/v1"]});
            if let Some(token) = token {
                hello["resume_token"] = serde_json::json!(token);
            }
            let frame = Frame::build(
                subc_protocol::FrameType::Hello,
                control_flags(),
                0,
                0,
                19,
                serde_json::to_vec(&hello).unwrap(),
            )
            .unwrap();
            subc_transport::write_frame(peer, &frame).await.unwrap();
            timeout(Duration::from_secs(5), subc_transport::read_frame(peer))
                .await
                .unwrap()
                .unwrap()
        }

        async fn wire_hello(
            peer: &mut tokio::net::UnixStream,
            id: &str,
            token: Option<&str>,
        ) -> Frame {
            offer_hello(peer, id, token)
                .await
                .expect("the authorized HELLO must receive an answer")
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn only_the_ticketed_replacement_can_hello_before_spawn_returns() {
            use subc_protocol::{ErrorBody, FrameType};
            let scratch = ScratchDir::new("upgrade-fast-hello");
            let id = "sample";
            let registry = Arc::new(Registry::default());
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, [id.to_owned()]);
            handle.capture_registration_channels_for_test();
            let (router, auth, info) = wire_router(&registry, &handle);
            let mut supervisor =
                Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
                    .with_handle(handle.clone());
            let (arrived, before_return) = oneshot::channel();
            let (release, unblock) = std::sync::mpsc::channel();
            let gate = Mutex::new(Some((arrived, unblock)));
            supervisor.test_after_first_spawn =
                spawn::AfterFirstSpawnHook(Some(Arc::new(move |_| {
                    let (arrived, unblock) = gate.lock().unwrap().take().unwrap();
                    arrived.send(()).unwrap();
                    unblock.recv_timeout(Duration::from_secs(10)).unwrap();
                })));
            let mut spec = spec(id, &scratch);
            spec.protocol = ModuleProtocol::Subc;
            let registered = supervisor
                .register_configured_with_health(
                    spec,
                    false,
                    HealthConfig::default(),
                    Some(0),
                    RestartPolicy::default(),
                    Duration::from_secs(3),
                )
                .unwrap();
            let launched = tokio::spawn(async move {
                supervisor
                    .start_planned_after_upgrade(id, Some(registered), true)
                    .await
            });
            timeout(Duration::from_secs(5), before_return)
                .await
                .unwrap()
                .unwrap();
            assert!(!launched.is_finished());
            assert_eq!(
                handle.upgrade_state.disposition(id),
                Some(Disposition::Replacing)
            );
            let other = RegistrationSpawn::new(&handle, id, SpawnRole::Plain, None);
            other.ready();
            let mut offered = wire_registration(&router, &auth, &info, other).await;
            // A refused inherited channel can retire before its ERROR reaches
            // the writer. It must not publish a registration in either case.
            if let Some(refusal) = offer_hello(&mut offered, id, None).await {
                assert_eq!(refusal.header.ty, FrameType::Error);
                assert_eq!(
                    serde_json::from_slice::<ErrorBody>(&refusal.body)
                        .unwrap()
                        .code,
                    "reserved_module"
                );
            }
            assert!(registry.get_module(id).unwrap().is_none());
            let launch = handle
                .registration_for_test(id)
                .expect("spawn prepared its registered launch");
            // The fixture pauses before starting the actor, which normally
            // confirms a macOS launch image and opens its registration latch.
            launch.ready();
            let mut replacement = wire_registration(&router, &auth, &info, launch).await;
            assert_eq!(
                wire_hello(&mut replacement, id, None).await.header.ty,
                FrameType::HelloAck
            );
            release.send(()).unwrap();
            launched.await.unwrap().unwrap();
            handle.get(id).unwrap().stop().await.unwrap();
        }

        #[tokio::test]
        #[ignore = "subprocess for the promoted-child resume test"]
        async fn promoted_resume_wire_child() {
            let dir = std::env::current_dir().unwrap();
            if !dir.join("promoted-resume-fixture").is_file() {
                return;
            }
            std::fs::write(dir.join("started"), []).unwrap();
            wait_until(|| dir.join("resume").is_file()).await;
            let (info, token): (subc_transport::ConnectionInfo, String) =
                serde_json::from_slice(&std::fs::read(dir.join("resume")).unwrap()).unwrap();
            let mut peer = tokio::net::UnixStream::connect(dir.join("s"))
                .await
                .unwrap();
            subc_transport::authenticate_client(&mut peer, &info, Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(
                wire_hello(&mut peer, "sample", Some(&token))
                    .await
                    .header
                    .ty,
                subc_protocol::FrameType::HelloAck
            );
            std::fs::write(dir.join("ack"), b"ok").unwrap();
            wait_until(|| dir.join("finish").is_file()).await;
        }

        #[tokio::test]
        async fn a_promoted_candidate_is_carried_as_primary_and_resumes_after_retirement() {
            promoted_candidate_resumes(None).await;
        }

        #[tokio::test]
        async fn a_carried_child_does_not_regain_a_withdrawn_nonce() {
            promoted_candidate_resumes(Some("candidate-launch-nonce")).await;
        }

        async fn promoted_candidate_resumes(nonce: Option<&str>) {
            use crate::{local_listener::BoundLocalListener, server::serve_local_listener};
            use subc_protocol::{FrameType, ModuleHelloAckBody};
            let scratch = ScratchDir::new("pu");
            let id = "sample";
            let old_handle = SupervisorHandle::new();
            let old_registry = Arc::new(Registry::default());
            let (router, auth, info) = wire_router(&old_registry, &old_handle);
            let old_supervisor =
                Supervisor::new_for_test(old_registry.clone(), RestartPolicy::default())
                    .with_handle(old_handle.clone());
            let mut helper = spec(id, &scratch);
            std::fs::write(scratch.join("promoted-resume-fixture"), []).unwrap();
            helper.program = "/bin/sh".into();
            // Only the child enters the scratch folder. The shell execs the
            // helper in place, retaining the candidate's pid and process group.
            helper.args = vec![
                "-c".into(),
                r#"cd "$1" && exec "$2" --ignored --exact "$3""#.into(),
                "promoted-resume-fixture".into(),
                scratch.path().display().to_string(),
                std::env::current_exe().unwrap().display().to_string(),
                "supervise::live_upgrade::unix::tests::promoted_resume_wire_child".into(),
            ];
            let mut child = spawn_child_async(&helper, &old_supervisor.runtime_config())
                .await
                .unwrap();
            #[cfg(target_os = "macos")]
            child.confirm_privacy_exec().await;
            wait_until(|| scratch.join("started").is_file()).await;
            let authenticated = recorded(child.pid, id);
            let incumbent = RegistrationSpawn::new(&old_handle, id, SpawnRole::Plain, None);
            incumbent.ready();
            let mut incumbent_peer =
                wire_registration(&router, &auth, &info, incumbent.clone()).await;
            assert_eq!(
                wire_hello(&mut incumbent_peer, id, None).await.header.ty,
                FrameType::HelloAck
            );
            old_handle.open_swap(id, nonce.unwrap_or_default().into());
            let candidate = RegistrationSpawn::new(&old_handle, id, SpawnRole::SwapCandidate, None);
            old_handle.record_nonce_launch(&candidate);
            let old_path = scratch.join("old-roster");
            let old_roster = ChildRoster::default();
            old_roster.record_to(old_path.clone());
            let token_guard = old_roster
                .admit(
                    id.into(),
                    child.pid,
                    ModuleProtocol::Subc,
                    authenticated.child.start_time,
                    crate::child_roster::RecordedIdentity {
                        start_time: authenticated.child.start_time,
                        executable: authenticated.child.executable,
                        ..Default::default()
                    },
                )
                .unwrap();
            candidate
                .resume_token_record
                .set(token_guard.resume_token_record().unwrap())
                .unwrap();
            candidate.ready();
            let mut candidate_peer =
                wire_registration(&router, &auth, &info, candidate.clone()).await;
            let ack = wire_hello(&mut candidate_peer, id, None).await;
            assert_eq!(ack.header.ty, FrameType::HelloAck);
            let token = serde_json::from_slice::<ModuleHelloAckBody>(&ack.body)
                .unwrap()
                .resume_token
                .unwrap();
            old_registry.promote_candidate(id).unwrap().unwrap();
            old_handle.promote_swap_nonce(id, false);
            incumbent.retire();
            drop(incumbent_peer);
            old_handle.close_swap(id);
            child.registration_spawn = Some(candidate);
            let selected = select_child(&child, &old_registry, Some(&old_handle))
                .expect("a promoted, running child remains carryable");
            assert_eq!(selected.launch_nonce_sha256.is_some(), nonce.is_some());
            let replacement_nonce = "replacement-launch-nonce";
            let _replacement = nonce.map(|nonce| {
                // Rotate authority to a different generation without stopping the child.
                old_handle.set_spawn_nonce(id, replacement_nonce.into());
                let replacement = RegistrationSpawn::new(&old_handle, id, SpawnRole::Plain, None);
                old_handle.record_nonce_launch(&replacement);
                assert!(old_handle.spawned_consumer_authorized(id, replacement_nonce));
                assert!(!old_handle.spawned_consumer_authorized(id, nonce));
                replacement
            });
            let carried = select_child(&child, &old_registry, Some(&old_handle))
                .expect("a promoted, running child remains carryable");
            assert!(carried.launch_nonce_sha256.is_none());
            assert_eq!(
                carried.registration_spawn_kind,
                RegistrationSpawnKind::Plain
            );
            // The new image couldn't know of a restart the module waits for.
            let runtime = old_supervisor.runtime_config();
            let mut current = Some(child);
            for waits in [false, true] {
                if waits {
                    assert!(runtime.self_restart.ask("declaration_changed".into()));
                }
                let (reply, selected) = oneshot::channel();
                actor_request(
                    ActorRequest::Select(reply),
                    &helper,
                    &runtime,
                    &old_registry,
                    &old_supervisor.process_liveness,
                    &Arc::new(Mutex::new(SupervisorSnapshot::starting())),
                    &mut current,
                )
                .await;
                let selected = selected.await.unwrap().unwrap().unwrap();
                assert_eq!(matches!(selected, Selection::Restarting), waits);
            }
            let child = current.unwrap();
            let row = live_children::read_record_entries(&old_path)
                .unwrap()
                .0
                .remove(0);
            drop(candidate_peer);

            let ReconciledChild::Adopt(prepared) = reconcile_child(carried, Some(&row)).unwrap()
            else {
                panic!("promoted child should be adopted");
            };
            let roster_path = scratch.join("roster");
            live_children::write_record_with_reasons(&roster_path, &[row], BTreeMap::new())
                .unwrap();
            let registry = Arc::new(Registry::default());
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, [id.into()]);
            let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
                .with_handle(handle.clone());
            supervisor.child_roster.record_to_with_adopted(
                roster_path,
                &live_children::AdoptedPids::from_classes([child.pid], []),
            );
            helper.protocol = ModuleProtocol::Subc;
            let registered = supervisor
                .register_configured_with_health(
                    helper,
                    true,
                    HealthConfig::default(),
                    Some(0),
                    RestartPolicy::default(),
                    Duration::from_secs(1),
                )
                .unwrap();
            supervisor
                .start_adopted_after_upgrade(
                    registered,
                    *prepared,
                    [None, None],
                    [1; 16],
                    Instant::now() + Duration::from_secs(5),
                    true,
                )
                .await
                .unwrap();
            let adopted = handle.get(id).unwrap().status().unwrap();
            let observed = handle
                .observed_health(id, adopted.spawned_at_ms, adopted.spawn_generation)
                .unwrap();
            assert_eq!(observed.state, subc_control::ObservedHealthState::Ok);
            assert_eq!(
                observed.counts,
                subc_control::ObservedReplyCounts::default()
            );
            let (router, auth, info) = wire_router(&registry, &handle);
            let path = scratch.join("s");
            let listener = BoundLocalListener::Unix {
                listener: std::os::unix::net::UnixListener::bind(&path).unwrap(),
                path,
            };
            let listener = tokio::spawn(serve_local_listener(listener, router, auth));
            let staged = scratch.join("resume-staged");
            std::fs::write(&staged, serde_json::to_vec(&(info, token)).unwrap()).unwrap();
            std::fs::rename(staged, scratch.join("resume")).unwrap();
            wait_until(|| scratch.join("ack").is_file()).await;
            assert!(registry.get_module(id).unwrap().is_some());
            for refused in [nonce.unwrap_or("no-launch-nonce"), replacement_nonce] {
                assert!(matches!(
                    handle.attest_spawned_consumer(id, refused),
                    NonceAttestation::Refused
                ));
            }
            assert_eq!(
                handle.get(id).unwrap().status().unwrap().pid,
                Some(child.pid)
            );
            std::fs::write(scratch.join("finish"), []).unwrap();
            listener.abort();
        }

        /// What the next image gets to read about a child.
        enum HandedOver {
            AsWritten,
            AnotherBase,
            NoBase,
        }

        /// Hand a running child over with the real writer, and let the next
        /// image take it with the real reader. `None` when that image refuses
        /// the child, else whether the same process resumed.
        async fn hand_over(protected: bool, handed_over: HandedOver) -> Option<bool> {
            use crate::{local_listener::BoundLocalListener, server::serve_local_listener};
            use subc_protocol::{FrameType, ModuleHelloAckBody};

            let scratch = ScratchDir::new("gu");
            let log_path = scratch.join("adoption.log");
            let _trace = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(Mutex::new(std::fs::File::create(&log_path).unwrap()))
                    .finish(),
            );
            let id = "sample";
            let mut spec = spec(id, &scratch);
            spec.program = crate::config_gate::program::native_fixture_for_test();
            spec.args = vec!["relay".into(), scratch.path().display().to_string()];
            spec.protocol = ModuleProtocol::Subc;
            let owner = gated_owner_tests::gated_owner(scratch.path(), &spec, protected);

            let old_handle = SupervisorHandle::new();
            old_handle.capture_registration_channels_for_test();
            let old_registry = Arc::new(Registry::default());
            let (router, auth, info) = wire_router(&old_registry, &old_handle);
            let old_path = scratch.join("old-roster");
            let old_supervisor =
                Supervisor::new_for_test(old_registry.clone(), RestartPolicy::default())
                    .with_handle(old_handle.clone())
                    .with_config_runtime(owner.clone())
                    .with_live_children_record(&old_path);
            let child = spawn_child_async(&spec, &old_supervisor.runtime_config()).await;
            #[allow(unused_mut)]
            let mut child = child.unwrap();
            #[cfg(target_os = "macos")]
            child.confirm_privacy_exec().await;
            assert_eq!(child.spawn_failure, None);
            wait_until(|| scratch.join("started").is_file()).await;
            let registration = old_handle.registration_for_test(id).unwrap();
            let mut peer = wire_registration(&router, &auth, &info, registration).await;
            let ack = wire_hello(&mut peer, id, None).await;
            assert_eq!(ack.header.ty, FrameType::HelloAck);
            let token = serde_json::from_slice::<ModuleHelloAckBody>(&ack.body)
                .unwrap()
                .resume_token
                .unwrap();

            let carried = select_child(&child, &old_registry, Some(&old_handle)).unwrap();
            assert_eq!(carried.store_gated, protected);
            assert_eq!(carried.admission_base_digest.is_some(), protected);
            let wire = serde_json::to_vec(&carried).unwrap();
            let mut carried: ChildWitness = serde_json::from_slice(&wire).unwrap();
            match handed_over {
                HandedOver::AsWritten => {}
                HandedOver::AnotherBase => {
                    carried.admission_base_digest = Some(HexBytes([4; 32]));
                }
                HandedOver::NoBase => carried.admission_base_digest = None,
            }
            let row = live_children::read_record_entries(&old_path)
                .unwrap()
                .0
                .remove(0);
            drop(peer);
            let ReconciledChild::Adopt(prepared) = reconcile_child(carried, Some(&row)).unwrap()
            else {
                panic!("a running child should be adopted");
            };

            let roster_path = scratch.join("roster");
            live_children::write_record_with_reasons(&roster_path, &[row], BTreeMap::new())
                .unwrap();
            let registry = Arc::new(Registry::default());
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, [id.into()]);
            let restart = RestartPolicy::new(0, Duration::from_secs(60));
            let supervisor = Supervisor::new_for_test(registry.clone(), restart)
                .with_handle(handle.clone())
                .with_config_runtime(owner.clone());
            supervisor.child_roster.record_to_with_adopted(
                roster_path,
                &live_children::AdoptedPids::from_classes([child.pid], []),
            );
            let registered = supervisor
                .register_configured_with_health(
                    spec,
                    true,
                    HealthConfig::default(),
                    Some(0),
                    restart,
                    Duration::from_secs(30),
                )
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            supervisor
                .start_adopted_after_upgrade(
                    registered,
                    *prepared,
                    [None, None],
                    [1; 16],
                    deadline,
                    true,
                )
                .await
                .unwrap();
            let log = std::fs::read_to_string(&log_path).unwrap();
            let module = handle.get(id).unwrap();
            if log.contains("carried program binding does not match the active configuration") {
                wait_until(|| module.status().unwrap().pid != Some(child.pid)).await;
                let _ = module.stop().await;
                return None;
            }
            assert!(!log.contains("needs a fresh admission"), "{log}");

            let (router, auth, info) = wire_router_with(
                crate::ControlHandler::new(registry.clone())
                    .with_supervisor(handle.clone())
                    .with_config_runtime(owner),
            );
            let path = scratch.join("s");
            let listener = BoundLocalListener::Unix {
                listener: std::os::unix::net::UnixListener::bind(&path).unwrap(),
                path,
            };
            let listener = tokio::spawn(serve_local_listener(listener, router, auth));
            // The program itself connects, because the service looks at who
            // resumes. It passes on what this test says.
            let speaks = tokio::net::UnixListener::bind(scratch.join("t")).unwrap();
            let (mut peer, _) = timeout(Duration::from_secs(5), speaks.accept())
                .await
                .unwrap()
                .unwrap();
            subc_transport::authenticate_client(&mut peer, &info, Duration::from_secs(5))
                .await
                .unwrap();
            let ack = wire_hello(&mut peer, id, Some(&token)).await;
            let resumed = ack.header.ty == FrameType::HelloAck
                && registry.get_module(id).unwrap().is_some()
                && module.status().unwrap().pid == Some(child.pid);
            listener.abort();
            let _ = module.stop().await;
            Some(resumed)
        }

        #[tokio::test]
        async fn a_child_under_an_approval_resumes_in_the_next_image() {
            assert_eq!(hand_over(true, HandedOver::AsWritten).await, Some(true));
        }

        #[tokio::test]
        async fn a_child_under_another_approval_starts_again() {
            assert_eq!(hand_over(true, HandedOver::AnotherBase).await, None);
        }

        #[tokio::test]
        async fn a_child_whose_approval_was_not_handed_over_starts_again() {
            assert_eq!(hand_over(true, HandedOver::NoBase).await, None);
        }

        #[tokio::test]
        async fn a_child_without_an_approval_resumes_as_before() {
            assert_eq!(hand_over(false, HandedOver::AsWritten).await, Some(true));
        }

        #[test]
        fn a_handed_over_approval_is_a_plain_sha256() {
            let base = subc_config::raw_digest(b"program");
            let hex = admission_base_digest(&base).unwrap().to_string();
            assert_eq!(format!("sha256:{hex}"), base.as_str());
        }

        #[tokio::test]
        async fn an_adopted_child_keeps_its_pid_when_config_publication_is_busy() {
            use crate::config_gate::runtime::RuntimeOwner;
            use std::os::unix::process::CommandExt;

            let scratch = ScratchDir::new("upgrade-busy-publication");
            let log_path = scratch.join("adoption.log");
            let _trace = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(Mutex::new(std::fs::File::create(&log_path).unwrap()))
                    .finish(),
            );
            let id = "sample";
            let spec = spec(id, &scratch);
            let old = AdoptionTestChild(
                std::process::Command::new(&spec.program)
                    .args(&spec.args)
                    .envs(spec.env.iter().cloned())
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            let old_pid = old.0.id();
            let record = recorded(old_pid, id);
            let ReconciledChild::Adopt(prepared) =
                reconcile_child(witness(&record), Some(&record)).unwrap()
            else {
                panic!("expected verified adoption");
            };
            let path = scratch.join("live-children.json");
            live_children::write_record_with_reasons(&path, &[record], BTreeMap::new()).unwrap();
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, [id.to_owned()]);
            let restart = RestartPolicy::new(0, Duration::from_secs(60));
            let (_store, owner) = RuntimeOwner::unstamped_for_test();
            let supervisor = Supervisor::new_for_test(Arc::new(Registry::default()), restart)
                .with_handle(handle.clone())
                .with_config_runtime(owner.clone());
            supervisor.child_roster.record_to_with_adopted(
                path,
                &live_children::AdoptedPids::from_classes([old_pid], []),
            );
            let registered = supervisor
                .register_configured_with_health(
                    spec,
                    false,
                    HealthConfig::default(),
                    None,
                    restart,
                    Duration::from_secs(60),
                )
                .unwrap();

            let (entered, busy) = oneshot::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let publisher = std::thread::spawn(move || {
                owner.with_owner_lock_for_test(|| {
                    entered.send(()).unwrap();
                    let _ = released.recv();
                });
            });
            busy.await.unwrap();
            // A paused clock lets the blocking preparation finish while the
            // lock is held, without spending the adoption deadline. Hold the
            // lock on a regular thread so it doesn't prevent auto-advance.
            tokio::time::pause();
            let admission = supervisor.start_adopted_after_upgrade(
                registered,
                *prepared,
                [None, None],
                [1; 16],
                Instant::now() + Duration::from_secs(10),
                true,
            );
            tokio::pin!(admission);
            let while_busy = timeout(Duration::from_millis(20), &mut admission).await;
            drop(release);
            publisher.join().unwrap();
            tokio::time::resume();
            match while_busy {
                Ok(result) => result,
                Err(_) => admission.await,
            }
            .unwrap();

            let log = std::fs::read_to_string(&log_path).unwrap();
            assert!(
                !log.contains("carried program needs a fresh admission"),
                "adoption fell back to fresh admission: {log}"
            );
            handle
                .pending_adoptions
                .remove_pending(id, [1; 16])
                .expect("the carried process should be awaiting resume HELLO")
                .accepted
                .send(Ok(None))
                .unwrap();
            wait_until(|| handle.upgrade_state.disposition(id) == Some(Disposition::Resumed)).await;
            let module = handle.get(id).unwrap();
            let status = module.status().unwrap();
            assert_eq!(status.pid, Some(old_pid));
            assert_eq!(status.restart_count, 0);
            module.stop().await.unwrap();
        }

        /// Keeps the settings owner busy until it is dropped.
        struct BusyOwner {
            release: std::sync::mpsc::Sender<()>,
            thread: Option<std::thread::JoinHandle<()>>,
        }

        impl BusyOwner {
            async fn new(owner: &Arc<crate::config_gate::runtime::RuntimeOwner>) -> Self {
                let owner = owner.clone();
                let (entered, busy) = oneshot::channel();
                let (release, released) = std::sync::mpsc::channel();
                let thread = std::thread::spawn(move || {
                    owner.with_owner_lock_for_test(|| {
                        let _ = entered.send(());
                        let _ = released.recv();
                    });
                });
                busy.await.unwrap();
                Self {
                    release,
                    thread: Some(thread),
                }
            }
        }

        impl Drop for BusyOwner {
            fn drop(&mut self) {
                let _ = self.release.send(());
                let _ = self.thread.take().unwrap().join();
            }
        }

        fn disposition(handle: &SupervisorHandle) -> serde_json::Value {
            handle.resume_report().unwrap()["modules"][0]["disposition"].clone()
        }

        fn respawn_pending(module: &SupervisedModule) -> bool {
            lock_snapshot(&module.inner.snapshot)
                .unwrap()
                .respawn_pending
        }

        #[tokio::test]
        async fn a_failed_upgrade_starts_its_modules_once_the_settings_owner_is_free() {
            let scratch = ScratchDir::new("unwind-busy-owner");
            let handle = SupervisorHandle::new();
            let (_store, owner) = crate::config_gate::runtime::RuntimeOwner::unstamped_for_test();
            let supervisor =
                Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default())
                    .with_handle(handle.clone())
                    .with_config_runtime(owner.clone());
            let ids = ["one", "two", "told"].map(String::from);
            let modules = ids.clone().map(|id| {
                supervisor
                    .supervise_configured(spec(&id, &scratch), true)
                    .unwrap()
            });
            wait_until(|| modules.iter().all(|m| m.status().unwrap().process_alive)).await;
            let attempt = begin_upgrade(&supervisor, &handle).await;
            for result in attempt.stop_restarting(ids[..2].to_vec()).await.values() {
                result.as_ref().unwrap();
            }
            let busy = BusyOwner::new(&owner).await;
            let stopped = attempt.restart_stopped(ids[..2].to_vec()).await;
            let told = attempt
                .restart_announced(ids[2..].to_vec(), Instant::now())
                .await;
            assert!(
                stopped.values().all(|result| matches!(result, Ok(true))),
                "a start that comes later is no failed start: {stopped:?}"
            );
            assert!(
                matches!(told["told"].as_ref().unwrap().replacement, Ok(true)),
                "{told:?}"
            );
            // Both answers came while no module could start yet.
            assert!(modules
                .iter()
                .all(|m| !m.status().unwrap().process_alive && respawn_pending(m)));
            drop(attempt);
            drop(busy);
            wait_until(|| modules.iter().all(|m| m.status().unwrap().process_alive)).await;
            for module in modules {
                assert_eq!(module.status().unwrap().restart_count, 0);
                module.set_enabled(false).await.unwrap();
            }
        }

        #[tokio::test]
        async fn a_failed_start_after_a_failed_upgrade_is_tried_again_later() {
            let scratch = ScratchDir::new("unwind-failed-start");
            let program = scratch.join("module");
            // Without `exec`, the process stays the program that was recorded.
            std::fs::write(
                &program,
                "#!/bin/sh\necho >> \"$0.started\"\n/bin/sleep 60\nexit 0\n",
            )
            .unwrap();
            std::fs::set_permissions(
                &program,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .unwrap();
            let handle = SupervisorHandle::new();
            let supervisor =
                Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default())
                    .with_handle(handle.clone());
            let ids = ["stopped", "told"].map(String::from);
            let modules = ids.clone().map(|id| {
                let spec = ModuleSpec {
                    program: program.clone(),
                    args: vec![],
                    ..spec(&id, &scratch)
                };
                supervisor.supervise_configured(spec, true).unwrap()
            });
            wait_until(|| modules.iter().all(|m| m.status().unwrap().process_alive)).await;
            // A shell that hasn't opened its script yet would end when the script is removed below.
            let started = scratch.join("module.started");
            wait_until(|| std::fs::read(&started).is_ok_and(|lines| lines.len() == 2)).await;
            let attempt = begin_upgrade(&supervisor, &handle).await;
            attempt.stop_restarting(vec!["stopped".into()]).await["stopped"]
                .as_ref()
                .unwrap();
            std::fs::remove_file(&program).unwrap();
            let stopped = attempt.restart_stopped(vec!["stopped".into()]).await;
            let told = attempt
                .restart_announced(vec!["told".into()], Instant::now())
                .await;
            assert!(stopped["stopped"].is_err(), "{stopped:?}");
            assert!(
                told["told"].as_ref().unwrap().replacement.is_err(),
                "{told:?}"
            );
            for module in modules {
                assert_eq!(module.state().unwrap(), ModuleState::Failed);
                assert!(module.next_retry_at_ms().unwrap().is_some());
            }
        }

        #[tokio::test]
        async fn a_failed_upgrade_leaves_a_module_waiting_for_its_approval() {
            let (_store, owner, supervisor, handler, spec) =
                crate::config_gate::runtime::RuntimeOwner::unactivated_supervisor_fixture_for_test(
                );
            let handle = SupervisorHandle::new();
            let supervisor = supervisor.with_handle(handle.clone());
            // This stand-in ends itself at its first start unless this file exists, and a module
            // that ended itself waits for more than its approval.
            std::fs::write(&spec.args[1], b"keep running").unwrap();
            let program = spec.program.clone();
            let module = supervisor.supervise_configured(spec, true).unwrap();
            wait_until(|| module.status().unwrap().process_alive).await;
            let attempt = begin_upgrade(&supervisor, &handle).await;
            let started = module.status().unwrap().spawn_generation;
            attempt.stop_restarting(vec!["a".into()]).await["a"]
                .as_ref()
                .unwrap();
            // The program in place is no longer the approved one.
            std::fs::remove_file(&program).unwrap();
            std::fs::write(&program, "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
            // No start before the end of the last process is recorded. The running service does
            // that beside the upgrade.
            for exited in owner.delivery_exits().unwrap() {
                assert!(handler.record_config_exit_for_test(exited).await);
            }
            let restarted = attempt.restart_stopped(vec!["a".into()]).await;
            assert!(matches!(restarted["a"], Ok(false)), "{restarted:?}");
            drop(attempt);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let status = module.status().unwrap();
            assert!(!status.process_alive && status.enabled, "{status:?}");
            assert_eq!(status.spawn_generation, started);
            assert!(
                lock_snapshot(&module.inner.snapshot)
                    .unwrap()
                    .config_hold_parked
            );
        }

        #[tokio::test]
        async fn a_carried_module_stays_pending_until_its_deferred_replacement_runs() {
            use std::os::unix::process::CommandExt;
            let scratch = ScratchDir::new("upgrade-deferred-replacement");
            let id = "sample";
            let spec = spec(id, &scratch);
            let mut old = AdoptionTestChild(
                std::process::Command::new(&spec.program)
                    .args(&spec.args)
                    .envs(spec.env.iter().cloned())
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            let old_pid = old.0.id();
            // For a moment after the start, Linux still names the test's own program.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let record = recorded(old_pid, id);
            let ReconciledChild::Adopt(prepared) =
                reconcile_child(witness(&record), Some(&record)).unwrap()
            else {
                panic!("expected verified adoption");
            };
            let path = scratch.join("live-children.json");
            live_children::write_record_with_reasons(&path, &[record], BTreeMap::new()).unwrap();
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, [id.to_owned()]);
            let (_store, owner) = crate::config_gate::runtime::RuntimeOwner::unstamped_for_test();
            let restart = RestartPolicy::default();
            let supervisor = Supervisor::new_for_test(Arc::new(Registry::default()), restart)
                .with_handle(handle.clone())
                .with_config_runtime(owner.clone());
            supervisor.child_roster.record_to_with_adopted(
                path,
                &live_children::AdoptedPids::from_classes([old_pid], []),
            );
            let registered = supervisor
                .register_configured_with_health(
                    spec,
                    false,
                    HealthConfig::default(),
                    None,
                    restart,
                    Duration::from_secs(60),
                )
                .unwrap();
            supervisor
                .start_adopted_after_upgrade(
                    registered,
                    *prepared,
                    [None, None],
                    [1; 16],
                    Instant::now() + Duration::from_secs(60),
                    true,
                )
                .await
                .unwrap();
            let module = handle.get(id).unwrap();
            let busy = BusyOwner::new(&owner).await;
            old.0.kill().unwrap();
            wait_until(|| respawn_pending(&module)).await;
            assert_eq!(module.state().unwrap(), ModuleState::Restarting);
            assert_eq!(disposition(&handle), "pending");
            assert!(handle.adoption_blocks(id));
            drop(busy);
            wait_until(|| !handle.adoption_blocks(id)).await;
            assert_eq!(disposition(&handle), "restarted");
            assert!(module.status().unwrap().process_alive);
            module.set_enabled(false).await.unwrap();
        }

        /// Resolve a held child of the module `a` and start its replacement, with
        /// the settings owner busy or the program no longer the approved one.
        async fn replace_after_held_child(busy: bool) {
            let (_store, owner, supervisor, _, spec) =
                crate::config_gate::runtime::RuntimeOwner::unactivated_supervisor_fixture_for_test(
                );
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, ["a".to_owned()]);
            handle.upgrade_state.update("a", Disposition::Blocked);
            let supervisor = supervisor.with_handle(handle.clone());
            let RegisteredConfiguredModule {
                spec,
                runtime,
                module,
                ..
            } = supervisor
                .register_configured_with_health(
                    spec,
                    true,
                    HealthConfig::default(),
                    None,
                    RestartPolicy::default(),
                    Duration::from_secs(60),
                )
                .unwrap();
            let snapshot = &module.inner.snapshot;
            let mut child = None;
            let busy = if busy {
                Some(BusyOwner::new(&owner).await)
            } else {
                std::fs::remove_file(&spec.program).unwrap();
                std::fs::write(&spec.program, "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
                None
            };
            let liveness = &supervisor.process_liveness;
            held_resolved(&spec, &runtime, snapshot, liveness, &mut child, true).await;
            assert!(child.is_none(), "{:?}", module.status());
            if busy.is_none() {
                assert!(lock_snapshot(snapshot).unwrap().config_hold_parked);
                // Rescans and approvals must not wait for this module's approval.
                assert_eq!(disposition(&handle), "stopped");
                assert!(!handle.adoption_blocks("a"));
                return;
            }
            assert!(respawn_pending(&module));
            assert_eq!(disposition(&handle), "pending");
            drop(busy);
            let mut replacement =
                admit_scheduled_child(&spec, &runtime, snapshot, RespawnKind::Spawn)
                    .await
                    .unwrap();
            assert_eq!(disposition(&handle), "restarted");
            replacement.start_kill().unwrap();
            replacement.wait().await.unwrap();
            replacement.finish_exit(false).await.unwrap();
        }

        #[tokio::test]
        async fn a_deferred_replacement_of_a_held_child_stays_pending_until_it_runs() {
            replace_after_held_child(true).await;
        }

        /// A module can say HELLO before the daemon has finished its start. While an
        /// upgrade waits for a module, every HELLO for it is refused except that of
        /// the process started for it.
        #[cfg(target_os = "linux")]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_deferred_replacement_can_register_before_its_start_returns() {
            let scratch = ScratchDir::new("upgrade-deferred-hello");
            let id = "sample";
            let registry = Arc::new(Registry::default());
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, [id.to_owned()]);
            handle.capture_registration_channels_for_test();
            let (router, auth, info) = wire_router(&registry, &handle);
            let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
                .with_handle(handle.clone());
            // Hold the start once its process exists.
            let (launched, process_exists) = oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let gate = Mutex::new(Some((launched, released)));
            supervisor.set_admission_hook_for_test(move |_, stage, _| {
                if stage == "before_image_binding" {
                    if let Some((launched, released)) = gate.lock().unwrap().take() {
                        let _ = launched.send(());
                        let _ = released.recv_timeout(Duration::from_secs(10));
                    }
                }
                true
            });
            let mut spec = spec(id, &scratch);
            spec.protocol = ModuleProtocol::Subc;
            let RegisteredConfiguredModule {
                spec,
                runtime,
                module,
                ..
            } = supervisor
                .register_configured_with_health(
                    spec,
                    true,
                    HealthConfig::default(),
                    None,
                    RestartPolicy::default(),
                    Duration::from_secs(60),
                )
                .unwrap();

            let snapshot = module.inner.snapshot.clone();
            let start = tokio::spawn(async move {
                admit_scheduled_child(&spec, &runtime, &snapshot, RespawnKind::Spawn).await
            });
            timeout(Duration::from_secs(5), process_exists)
                .await
                .unwrap()
                .unwrap();
            let launch = handle.registration_for_test(id).unwrap();
            // The launch itself opens the channel at its end.
            launch.ready();
            let mut replacement = wire_registration(&router, &auth, &info, launch).await;
            // A refusal can also close the channel before its answer is written.
            let answer = offer_hello(&mut replacement, id, None).await;
            assert!(!start.is_finished());
            assert_eq!(
                answer.map(|answer| answer.header.ty),
                Some(subc_protocol::FrameType::HelloAck),
                "the daemon refused the process that it had just started"
            );
            assert!(registry.get_module(id).unwrap().is_some());

            release.send(()).unwrap();
            let mut child = start.await.unwrap().unwrap();
            assert_eq!(disposition(&handle), "restarted");
            child.start_kill().unwrap();
            child.wait().await.unwrap();
            child.finish_exit(false).await.unwrap();
        }

        #[tokio::test]
        async fn a_replacement_of_a_held_child_waits_for_its_approval() {
            replace_after_held_child(false).await;
        }

        #[tokio::test(start_paused = true)]
        async fn an_upgrade_report_stops_waiting_for_a_start_that_never_succeeds() {
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, ["a".to_owned()]);
            let state = &handle.upgrade_state;
            let mut limit = None;
            state.settle_pending_start("a", false, true, &mut limit);
            tokio::time::advance(super::super::PENDING_START_LIMIT / 2).await;
            state.settle_pending_start("a", false, true, &mut limit);
            assert_eq!(disposition(&handle), "pending");
            tokio::time::advance(super::super::PENDING_START_LIMIT).await;
            state.settle_pending_start("a", false, true, &mut limit);
            assert_eq!(disposition(&handle), "stopped");
            assert!(!handle.adoption_blocks("a"));

            // Without a start to come, there is nothing to wait for.
            state.update("a", Disposition::Pending);
            state.settle_pending_start("a", false, false, &mut limit);
            assert_eq!(disposition(&handle), "stopped");
        }

        #[tokio::test]
        async fn an_adopted_child_misses_its_carried_deadline_and_restarts_without_a_charge() {
            use std::os::unix::process::CommandExt;

            let _trace = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_test_writer()
                    .with_max_level(tracing::Level::DEBUG)
                    .finish(),
            );
            let scratch = ScratchDir::new("upgrade-missed-deadline");
            let id = "sample";
            let spec = spec(id, &scratch);
            // A standard child owns no async reaper. The adopted monitor is
            // the only waiter and must claim the exit before starting another.
            let mut old = std::process::Command::new(&spec.program);
            let old = AdoptionTestChild(
                old.args(&spec.args)
                    .envs(spec.env.iter().cloned())
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            let old_pid = old.0.id();
            let recorded = recorded(old_pid, id);
            let ReconciledChild::Adopt(prepared) =
                reconcile_child(witness(&recorded), Some(&recorded)).unwrap()
            else {
                panic!("expected verified adoption");
            };
            let verified = prepared.process.verified.clone();

            let path = scratch.join("live-children.json");
            live_children::write_record_with_reasons(&path, &[recorded], BTreeMap::new()).unwrap();
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, [id.to_owned()]);
            let restart = RestartPolicy::new(0, Duration::from_secs(60));
            let supervisor = Supervisor::new_for_test(Arc::new(Registry::default()), restart)
                .with_handle(handle.clone());
            supervisor.child_roster.record_to_with_adopted(
                path,
                &live_children::AdoptedPids::from_classes([old_pid], []),
            );
            let registered = supervisor
                .register_configured_with_health(
                    spec,
                    false,
                    HealthConfig::default(),
                    None,
                    restart,
                    Duration::from_secs(60),
                )
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(1);
            supervisor
                .start_adopted_after_upgrade(
                    registered,
                    *prepared,
                    [None, None],
                    [1; 16],
                    deadline,
                    true,
                )
                .await
                .unwrap();
            assert_eq!(handle.get(id).unwrap().status().unwrap().pid, Some(old_pid));
            assert!(handle.adoption_blocks(id));
            assert_eq!(
                handle
                    .lifecycle_operation(Some(id))
                    .await
                    .unwrap_err()
                    .body()
                    .detail
                    .unwrap()["reason"],
                "daemon_upgrade"
            );
            assert!(matches!(handle.begin_upgrade(), Err(UpgradeBusy::Upgrade)));
            let module = handle.get(id).unwrap();
            timeout(Duration::from_secs(30), async {
                // macOS reports the replacement pid only after the launch
                // helper confirms it has executed the module image, which
                // takes seconds on a busy computer.
                while handle.adoption_blocks(id)
                    || module
                        .status()
                        .unwrap()
                        .pid
                        .is_none_or(|pid| pid == old_pid)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "replacement not reportable: {:?}; prior child: {:?}; upgrade: {:?}; stop refusal: {:?}",
                    module.status(),
                    subc_os::child_exit::observe(old_pid),
                    handle.resume_report(),
                    verified.signal_refusal()
                )
            });
            assert!(Instant::now() >= deadline);
            assert!(subc_os::child_exit::observe(old_pid).is_err());
            let status = module.status().unwrap();
            assert!(status.pid.is_some_and(|pid| pid != old_pid));
            assert_eq!(status.restart_count, 0);
            assert_eq!(
                handle.resume_report().unwrap()["modules"][0]["disposition"],
                "restarted"
            );
            module.stop().await.unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn failed_pending_replacement_is_reported_as_stopped_not_restarted() {
            use std::os::unix::process::CommandExt;
            let scratch = ScratchDir::new("upgrade-failed-replacement");
            let id = "sample";
            let launch = spec(id, &scratch);
            let old = AdoptionTestChild(
                std::process::Command::new(&launch.program)
                    .args(&launch.args)
                    .envs(launch.env.iter().cloned())
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            let old_pid = old.0.id();
            let record = recorded(old_pid, id);
            let ReconciledChild::Adopt(mut prepared) =
                reconcile_child(witness(&record), Some(&record)).unwrap()
            else {
                panic!("expected verified adoption");
            };
            let verified = prepared.process.verified.clone();
            let (release, held) = watch::channel(false);
            prepared.process.wait_test = TestWait::Held(held);
            let path = scratch.join("live-children.json");
            live_children::write_record_with_reasons(&path, &[record], BTreeMap::new()).unwrap();
            let handle = SupervisorHandle::new();
            handle.begin_resume_report("attempt".into(), 1, [id.to_owned()]);
            let supervisor =
                Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default())
                    .with_handle(handle.clone());
            supervisor.child_roster.record_to_with_adopted(
                path,
                &live_children::AdoptedPids::from_classes([old_pid], []),
            );
            let mut replacement = spec(id, &scratch);
            replacement.program = scratch.join("missing-module");
            let registered = supervisor
                .register_configured_with_health(
                    replacement,
                    false,
                    HealthConfig::default(),
                    None,
                    RestartPolicy::default(),
                    Duration::from_secs(60),
                )
                .unwrap();
            supervisor
                .start_adopted_after_upgrade(
                    registered,
                    *prepared,
                    [None, None],
                    [1; 16],
                    Instant::now() + Duration::from_millis(50),
                    true,
                )
                .await
                .unwrap();
            let module = handle.get(id).unwrap();
            let reported_stopped = async {
                loop {
                    let changed = handle.upgrade_state.0.disposition_changed.notified();
                    if handle.upgrade_state.disposition(id) == Some(Disposition::Stopped) {
                        return;
                    }
                    changed.await;
                }
            };
            tokio::pin!(reported_stopped);
            // Expiring the reconnect window sends SIGKILL, but the supervisor
            // cannot start the replacement until it observes and reaps the
            // exit. Hold the observation past the old five-second test budget.
            assert!(timeout(Duration::from_secs(5), &mut reported_stopped)
                .await
                .is_err());
            assert_eq!(
                verified
                    .signal_attempts
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            assert_eq!(verified.signal_refusal(), None);
            assert_eq!(
                handle.upgrade_state.disposition(id),
                Some(Disposition::Pending)
            );

            // Reaping and launching use real OS events; stop advancing the
            // virtual clock and let the report notification drive the check.
            tokio::time::resume();
            release.send_replace(true);
            timeout(Duration::from_secs(30), reported_stopped)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "replacement never settled: {:?}; child: {:?}; signal refusal: {:?}",
                        handle.resume_report(),
                        subc_os::child_exit::observe(old_pid),
                        verified.signal_refusal()
                    );
                });
            assert!(subc_os::child_exit::observe(old_pid).is_err());
            assert!(module.status().unwrap().pid.is_none());
            assert_eq!(module.status().unwrap().state, ModuleState::Failed);
            assert!(!handle.adoption_blocks(id));
            assert_eq!(
                handle.resume_report().unwrap()["modules"][0]["disposition"],
                "stopped"
            );
        }

        async fn wait_for_log(path: &Path, line: &str) {
            timeout(Duration::from_secs(5), async {
                loop {
                    if std::fs::read_to_string(path).is_ok_and(|log| log.contains(line)) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn park_preserves_an_open_tail_and_never_replays_an_ended_stream() {
            for unwind in [true, false] {
                let scratch = ScratchDir::new("upgrade-capture");
                let path = scratch.join("capture.log");
                let sink =
                    ChildOutputSink::open(&path, cortexkit_log::Retention::default()).unwrap();
                let ring = Arc::new(Mutex::new(StderrRing::new(StderrTailConfig::default())));
                let (stdout, mut stdout_writer) = std::io::pipe().unwrap();
                let (stderr, mut stderr_writer) = std::io::pipe().unwrap();
                let pumps = child_output::resume(
                    [
                        Some((stdout.into(), Vec::new())),
                        Some((stderr.into(), Vec::new())),
                    ],
                    sink.clone(),
                    &ring,
                    "sample",
                    true,
                );
                stdout_writer.write_all(b"queued on stdout\nleft-").unwrap();
                stderr_writer
                    .write_all(b"queued on stderr\nclosed-suffix")
                    .unwrap();
                drop(stderr_writer);
                wait_for_log(&path, "queued on stdout").await;
                wait_for_log(&path, "closed-suffix").await;
                let park = pumps.stop.as_ref().unwrap().park().unwrap();
                let [stdout, stderr] = timeout(Duration::from_secs(2), park.streams())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(stderr.is_none());
                let stdout = stdout.unwrap();
                assert_eq!(stdout.tail, b"left-");
                stdout_writer.write_all(b"right\n").unwrap();
                let resumed = if unwind {
                    drop(park);
                    pumps
                } else {
                    let fd = rustix::io::fcntl_dupfd_cloexec(&stdout.fd, 3).unwrap();
                    drop(pumps);
                    drop(park);
                    child_output::resume(
                        [Some((fd, stdout.tail.clone())), None],
                        sink,
                        &ring,
                        "sample",
                        true,
                    )
                };
                drop(stdout_writer);
                timeout(Duration::from_secs(2), resumed.stdout.unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                let log = std::fs::read_to_string(path).unwrap();
                for line in [
                    "left-right",
                    "queued on stdout",
                    "queued on stderr",
                    "closed-suffix",
                ] {
                    assert_eq!(log.matches(line).count(), 1, "{line}: {log}");
                }
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(unused_imports)] // Bootstrap and the upgrade control operation use these entry points.
pub(crate) use unix::*;
