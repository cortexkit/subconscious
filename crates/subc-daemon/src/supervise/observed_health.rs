//! Derive health from forwarded route headers and supervisor decisions.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{
    AtomicU64,
    Ordering::{AcqRel, Acquire, Relaxed},
};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use subc_control::{
    ObservedHealth, ObservedHealthReason as Reason, ObservedHealthState, ObservedReplyCounts,
};
use subc_protocol::{BindIdentity, FrameType};
use tokio::time::Instant;

use crate::forwarding::{ChannelFlow, ForwardingTable, ModuleEndpointId};
use crate::registry::{Registry, RouteRegistration};

use super::{
    lock_snapshot, unix_ms_now, SharedSnapshot, SupervisorHandle, SupervisorRuntimeConfig,
};

pub(crate) const PERIOD: Duration = Duration::from_secs(10);
const RECOVERY: Duration = Duration::from_secs(120);
const NOT_READY: Duration = Duration::from_secs(120);
const REPLY_WINDOW: Duration = Duration::from_secs(120);
const USUAL_WINDOW: Duration = Duration::from_secs(6 * 60 * 60);
const MIN_REPLIES: u64 = 20;
const MIN_CALLERS: usize = 3;
const MIN_ERROR_SHARE: f64 = 0.25;
const MIN_ABOVE_USUAL: f64 = 0.25;
const ENFORCE_CALL_FAILURES: bool = false;
const SILENCE: Duration = Duration::from_secs(60);
const MIN_IN_FLIGHT: usize = 5;
const MIN_NEW_IN_FLIGHT: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(15 * 60);
const MIN_RESTARTS: usize = 2;

type Caller = Arc<(String, String)>;

#[derive(Debug, Default)]
pub(crate) struct RouteSignal {
    endpoint: Arc<EndpointProgress>,
    terminals: AtomicU64,
}

#[derive(Debug)]
struct EndpointProgress {
    origin: Instant,
    terminal: AtomicU64,
    admission: AtomicU64,
    closes: AtomicU64,
}

impl Default for EndpointProgress {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            terminal: AtomicU64::new(0),
            admission: AtomicU64::new(0),
            closes: AtomicU64::new(0),
        }
    }
}

impl EndpointProgress {
    // Reserve zero for no event; the clock and its values belong to one endpoint.
    fn stamp(&self, now: Instant) -> u64 {
        u64::try_from(now.saturating_duration_since(self.origin).as_nanos())
            .unwrap_or(u64::MAX)
            .saturating_add(1)
    }

    fn at(&self, stamp: u64) -> Option<Instant> {
        stamp
            .checked_sub(1)
            .map(|ns| self.origin + Duration::from_nanos(ns))
    }
}

impl RouteSignal {
    pub(crate) fn admit_ordinary(&self) -> Instant {
        let now = Instant::now();
        self.endpoint
            .admission
            .fetch_max(self.endpoint.stamp(now), Relaxed);
        now
    }

    pub(crate) fn close(&self) {
        self.endpoint.closes.fetch_add(1, AcqRel);
    }

    pub(crate) fn module_frame(&self, ty: FrameType) {
        // Pack the two counters so a tick cannot split a terminal and its error
        // across buckets. A route cannot send 2^32 replies between samples.
        let increment = match ty {
            FrameType::Error => 1 << 32,
            FrameType::Response | FrameType::StreamEnd => 1,
            _ => return,
        };
        self.endpoint
            .terminal
            .fetch_max(self.endpoint.stamp(Instant::now()), AcqRel);
        self.terminals.fetch_add(increment, Relaxed);
    }
}

#[derive(Clone, Debug)]
struct TrackedRoute {
    signal: Arc<RouteSignal>,
    flow: Weak<ChannelFlow>,
    caller: Caller,
}

#[derive(Debug, Default)]
struct EndpointTraffic {
    progress: Arc<EndpointProgress>,
    routes: Vec<TrackedRoute>,
}

/// Route counters outlive closed routes just until the next sample. Keeping
/// only a weak reference to the flow lets queues and credits go on close.
#[derive(Debug, Default)]
pub(crate) struct Traffic(Mutex<HashMap<ModuleEndpointId, EndpointTraffic>>);

#[derive(Debug, Default)]
pub(crate) struct WaitingCredits {
    pub(crate) in_flight: usize,
    pub(crate) after_terminal: usize,
    pub(crate) oldest_after_terminal: Option<Instant>,
}

#[derive(Debug)]
struct SilenceSample {
    progress: Arc<EndpointProgress>,
    terminal_stamp: u64,
    close_count: u64,
    waiting: WaitingCredits,
}

impl SilenceSample {
    fn valid(&self) -> bool {
        self.progress.terminal.load(Acquire) == self.terminal_stamp
            && self.progress.closes.load(Acquire) == self.close_count
    }
}

#[derive(Debug, Default)]
pub(crate) struct TrafficSample {
    silence: Option<SilenceSample>,
    replies: u64,
    errors: u64,
    callers: HashSet<Caller>,
}

impl Traffic {
    pub(crate) fn track_route(
        &self,
        endpoint: ModuleEndpointId,
        identity: BindIdentity,
        make_flow: impl FnOnce(Arc<RouteSignal>) -> ChannelFlow,
    ) -> Arc<ChannelFlow> {
        let mut modules = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let entry = modules.entry(endpoint).or_default();
        let signal = Arc::new(RouteSignal {
            endpoint: entry.progress.clone(),
            terminals: AtomicU64::new(0),
        });
        let flow = Arc::new(make_flow(signal.clone()));
        entry.routes.push(TrackedRoute {
            signal,
            flow: Arc::downgrade(&flow),
            caller: Arc::new((identity.harness, identity.session)),
        });
        flow
    }

    fn sample(
        &self,
        active: &HashSet<ModuleEndpointId>,
    ) -> HashMap<ModuleEndpointId, TrafficSample> {
        self.sample_with(active, || {})
    }

    fn sample_with(
        &self,
        active: &HashSet<ModuleEndpointId>,
        mut after_flow: impl FnMut(),
    ) -> HashMap<ModuleEndpointId, TrafficSample> {
        let snapshot = {
            let mut endpoints = self.0.lock().unwrap_or_else(|p| p.into_inner());
            let mut snapshot = Vec::new();
            endpoints.retain(|id, entry| {
                if !active.contains(id) && entry.routes.is_empty() {
                    return false;
                }
                snapshot.push((*id, entry.progress.clone(), entry.routes.clone()));
                // Dead flows are kept in the snapshot for their final reply counts.
                entry.routes.retain(|route| route.flow.strong_count() != 0);
                active.contains(id) || !entry.routes.is_empty()
            });
            snapshot
        };
        let mut traffic = HashMap::new();
        for (endpoint, progress, routes) in snapshot {
            let mut sample = TrafficSample::default();
            let terminal_stamp = progress.terminal.load(Acquire);
            let close_count = progress.closes.load(Acquire);
            let mut waiting = WaitingCredits::default();
            for route in routes {
                if let Some(flow) = route.flow.upgrade() {
                    let credits = flow.observed_in_flight(progress.at(terminal_stamp));
                    waiting.in_flight += credits.in_flight;
                    waiting.after_terminal += credits.after_terminal;
                    if let Some(oldest) = credits.oldest_after_terminal {
                        waiting.oldest_after_terminal = Some(
                            waiting
                                .oldest_after_terminal
                                .map_or(oldest, |other| oldest.min(other)),
                        );
                    }
                }
                let counts = route.signal.terminals.swap(0, Relaxed);
                if counts != 0 {
                    let errors = counts >> 32;
                    sample.errors += errors;
                    sample.replies += (counts & u64::from(u32::MAX)) + errors;
                    if errors != 0 {
                        sample.callers.insert(route.caller);
                    }
                }
                after_flow();
            }
            sample.silence = Some(SilenceSample {
                progress,
                terminal_stamp,
                close_count,
                waiting,
            });
            traffic.insert(endpoint, sample);
        }
        traffic
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RestartCause {
    Crash,
    CleanExit,
    ProbeUnresponsive,
    ReportedHealth,
    ConfigurationDelivery,
    RegistrationTimeout,
    FailedRetry,
}

impl RestartCause {
    pub(super) fn after_exit(
        kind: super::ExitKind,
        spawn_failure: Option<&str>,
        deferred_spawn: bool,
    ) -> Option<Self> {
        use super::ExitKind;
        if deferred_spawn {
            return None;
        }
        match (kind, spawn_failure) {
            (ExitKind::DeliberateSeverance, _) => None,
            (_, Some("registration_timeout")) => Some(Self::RegistrationTimeout),
            (ExitKind::Crash, _) => Some(Self::Crash),
            (ExitKind::Clean, _) => Some(Self::CleanExit),
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::Crash => "process crashed",
            Self::CleanExit => "process exited",
            Self::ProbeUnresponsive => "stopped answering health checks",
            Self::ReportedHealth => "reported a health problem",
            Self::ConfigurationDelivery => "configuration delivery failed",
            Self::RegistrationTimeout => "did not register in time",
            Self::FailedRetry => "retried after exhausting the restart budget",
        }
    }
}

#[derive(Debug)]
struct ReplyBucket {
    end: Instant,
    replies: u64,
    errors: u64,
    callers: HashSet<Caller>,
}

#[derive(Debug)]
struct Failure {
    reason: Reason,
    detail: String,
    absent_since: Option<Instant>,
}

#[derive(Debug, Default)]
struct ModuleHealth {
    since_ms: Option<u64>,
    failures: [Option<Failure>; 4],
    not_ready: Option<(Instant, u64)>,
    refusals: Vec<Instant>,
    running_since: Option<Instant>,
    checked_readiness: bool,
    spawn_generation: u64,
    replies: VecDeque<ReplyBucket>,
    restarts: VecDeque<(Instant, RestartCause)>,
    unreported_restart_loop: Option<String>,
    /// Whether the module has replied since "no replies" was found.
    replied: bool,
    report: Option<ObservedHealth>,
}

#[derive(Debug, Default)]
pub(super) struct Observations(Mutex<HashMap<String, ModuleHealth>>);

impl Observations {
    fn modules(&self) -> std::sync::MutexGuard<'_, HashMap<String, ModuleHealth>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn restart(&self, id: &str, cause: Option<RestartCause>, now: Instant) {
        if let Some(cause) = cause {
            let mut modules = self.modules();
            let state = modules.entry(id.into()).or_default();
            state.restarts.push_back((now, cause));
            // A qualifying pair near the edge of the window may stop
            // qualifying before the next tick can see it.
            if let Some(detail) = state.restart_loop(now) {
                state.unreported_restart_loop = Some(detail);
            }
        }
    }

    pub(super) fn refusal(&self, id: &str) {
        self.modules()
            .entry(id.into())
            .or_default()
            .refusals
            .push(Instant::now());
    }

    fn report(&self, id: &str, spawn_generation: u64) -> Option<ObservedHealth> {
        let modules = self.modules();
        let health = modules.get(id)?;
        (health.spawn_generation == spawn_generation)
            .then(|| health.report.clone())
            .flatten()
    }

    fn start_process(
        &self,
        id: &str,
        generation: u64,
        started: Instant,
        now: Instant,
        now_ms: u64,
        replaced_program: bool,
    ) -> Vec<Transition> {
        let mut modules = self.modules();
        let state = modules.entry(id.into()).or_default();
        let was_unhealthy = state.unhealthy();
        state.running_since = Some(started);
        state.spawn_generation = generation;
        state.checked_readiness = false;
        state.not_ready = None;
        state.refusals.retain(|at| *at >= started);
        state
            .replies
            .retain(|bucket| now.saturating_duration_since(bucket.end) >= REPLY_WINDOW);
        if replaced_program {
            state.clear_restart_history();
        }
        let clears =
            state.clear_failures(|reason| replaced_program || *reason != Reason::RestartLoop);
        let counts = state.reply_counts::<ENFORCE_CALL_FAILURES>(now, TrafficSample::default());
        state.publish(now_ms, was_unhealthy, counts);
        clears
    }

    fn operator_action(&self, id: &str, now_ms: u64) -> Vec<Transition> {
        let mut modules = self.modules();
        let Some(state) = modules.get_mut(id) else {
            return Vec::new();
        };
        let was_unhealthy = state.unhealthy();
        state.clear_restart_history();
        let clears = state.clear_failures(|reason| *reason == Reason::RestartLoop);
        if let Some(report) = &state.report {
            state.publish(now_ms, was_unhealthy, report.counts);
        }
        clears
    }
}

impl SupervisorHandle {
    #[cfg(all(test, unix))]
    pub(crate) fn record_crash_restart_for_observation_test(&self, id: &str) {
        self.observed_health
            .restart(id, Some(RestartCause::Crash), Instant::now());
    }

    pub(crate) fn observe_warming_refusal(&self, id: &str) {
        if self.is_configured(id) {
            self.observed_health.refusal(id);
        }
    }

    pub(crate) fn observed_health(
        &self,
        id: &str,
        spawned_at_ms: Option<u64>,
        spawn_generation: u64,
    ) -> Option<ObservedHealth> {
        self.observed_health
            .report(id, spawn_generation)
            .or_else(|| {
                // A recorded spawn is already an observation, even before the
                // first periodic check has measured any route traffic.
                Some(ObservedHealth {
                    state: ObservedHealthState::Ok,
                    reason: None,
                    detail: None,
                    since_ms: spawned_at_ms?,
                    counts: ObservedReplyCounts {
                        enforced: ENFORCE_CALL_FAILURES,
                        ..ObservedReplyCounts::default()
                    },
                    module_status: None,
                })
            })
    }

    pub(crate) fn check_observed_health(
        &self,
        traffic: &Traffic,
        forwarding: &ForwardingTable,
        registry: &Registry,
    ) {
        let modules: Vec<_> = self
            .list()
            .into_iter()
            .filter_map(|module| {
                let generation = lock_snapshot(&module.inner.snapshot).ok()?.spawn_generation;
                Some((module, generation))
            })
            .collect();
        let Some(endpoints) = forwarding.observed_endpoints() else {
            return;
        };
        let mut traffic = traffic.sample(&endpoints.values().copied().collect());
        let Some(_work) = self.upgrade_state.background_work() else {
            return;
        };
        // A serving endpoint may have changed while the flow snapshots were read.
        let Some(current_endpoints) = forwarding.observed_endpoints() else {
            return;
        };
        let Ok(registrations) = registry.route_admission_snapshot() else {
            return;
        };
        let now = Instant::now();
        let now_ms = unix_ms_now();
        for (module, generation) in modules {
            let id = module.module_id();
            let Ok(register_timeout) = module.configured_register_timeout() else {
                continue;
            };
            let registration = crate::scopes::admission::registered_target(&registrations, id);
            let registered_connection = registration.map(|entry| entry.connection_id);
            let mut ready = declared_readiness(registration);
            let endpoint = endpoints.get(id);
            if endpoint != current_endpoints.get(id)
                || endpoint
                    .is_some_and(|endpoint| Some(endpoint.connection_id) != registered_connection)
            {
                continue;
            }
            let Ok(snapshot) = lock_snapshot(&module.inner.snapshot) else {
                continue;
            };
            if snapshot.spawn_generation != generation {
                continue;
            }
            let running_since = snapshot
                .process_alive
                .then_some(snapshot.observed_spawned_at)
                .flatten();
            if snapshot.spawned_protocol == Some(subc_control::ModuleProtocol::None) {
                // A process configured without the wire never needs to register.
                ready = Readiness::Ready;
            }
            let transitions = {
                let mut observations = self.observed_health.modules();
                let state = observations.entry(id.into()).or_default();
                state.spawn_generation = generation;
                state.evaluate::<ENFORCE_CALL_FAILURES>(
                    now,
                    now_ms,
                    running_since,
                    ready,
                    register_timeout,
                    endpoint
                        .and_then(|id| traffic.remove(id))
                        .unwrap_or_default(),
                )
            };
            drop(snapshot);
            self.publish_observed_transitions(id, transitions);
        }
        self.observed_health
            .modules()
            .retain(|id, _| self.is_configured(id));
    }

    pub(super) fn start_observed_process(
        &self,
        id: &str,
        generation: u64,
        started: Instant,
        replaced_program: bool,
    ) -> Vec<Transition> {
        self.observed_health.start_process(
            id,
            generation,
            started,
            Instant::now(),
            unix_ms_now(),
            replaced_program,
        )
    }

    pub(super) fn publish_observed_transitions(&self, id: &str, transitions: Vec<Transition>) {
        for transition in transitions {
            if transition.entering {
                tracing::warn!(module_id = id, reason = transition.reason.as_str(), detail = %transition.detail, "observed module failure");
            } else {
                tracing::info!(module_id = id, reason = transition.reason.as_str(), detail = %transition.detail, "observed module failure cleared");
            }
            if let Some(ledger) = self.activity() {
                ledger.observed_health_transition(
                    id,
                    transition.entering,
                    transition.reason.as_str(),
                    &transition.detail,
                );
            }
        }
    }
}

impl SupervisorRuntimeConfig {
    pub(super) fn observe_restart(
        &self,
        id: &str,
        snapshot: &SharedSnapshot,
        cause: Option<RestartCause>,
    ) {
        let (Some(handle), Some(cause)) = (&self.supervisor_handle, cause) else {
            return;
        };
        if lock_snapshot(snapshot).is_ok_and(|state| !state.replaced_program_on_spawn) {
            handle
                .observed_health
                .restart(id, Some(cause), Instant::now());
        }
    }

    pub(super) fn observe_operator_action(&self, id: &str) {
        if let Some(handle) = &self.supervisor_handle {
            let transitions = handle.observed_health.operator_action(id, unix_ms_now());
            handle.publish_observed_transitions(id, transitions);
        }
    }
}

pub(super) struct Transition {
    entering: bool,
    reason: Reason,
    detail: String,
}

#[derive(Clone, Copy)]
pub(crate) enum Readiness {
    Ready,
    NotReady { since: Option<Instant> },
}

fn declared_readiness(registration: Option<&RouteRegistration>) -> Readiness {
    match registration {
        // A missing required provider blocks routes without making the
        // dependent module itself unready.
        Some(entry) if entry.ready => Readiness::Ready,
        entry => Readiness::NotReady {
            since: entry.and_then(|entry| entry.readiness_changed_at),
        },
    }
}

impl ModuleHealth {
    fn clear_restart_history(&mut self) {
        self.restarts.clear();
        self.unreported_restart_loop = None;
    }

    fn evaluate<const ENFORCE: bool>(
        &mut self,
        now: Instant,
        now_ms: u64,
        running_since: Option<Instant>,
        readiness: Readiness,
        register_timeout: Duration,
        traffic: TrafficSample,
    ) -> Vec<Transition> {
        let first_check = !self.checked_readiness || self.running_since != running_since;
        self.checked_readiness = running_since.is_some();
        self.running_since = running_since;
        let refusals = std::mem::take(&mut self.refusals);
        self.not_ready = match (running_since, readiness) {
            (Some(start), Readiness::NotReady { since }) => {
                let first_evidence = since.or_else(|| refusals.first().copied());
                let (began, count) = self.not_ready.unwrap_or((
                    if first_check {
                        start
                    } else {
                        first_evidence.unwrap_or(now).max(start)
                    },
                    0,
                ));
                let (began, count) = match since {
                    // A declared readiness change can land twice between ticks.
                    Some(at) if at > began => (at, 0),
                    _ => (began, count),
                };
                Some((
                    began,
                    count + refusals.iter().filter(|at| **at >= began).count() as u64,
                ))
            }
            _ => None,
        };
        let not_ready = self.not_ready.and_then(|(at, count)| {
            let age = now.saturating_duration_since(at);
            (age > NOT_READY.max(register_timeout))
                .then(|| format!("not ready for {}; {count} calls refused", elapsed(age)))
        });

        let no_replies = running_since.and(
            traffic
                .silence
                .as_ref()
                .and_then(|sample| sample.no_replies(now)),
        );
        let comparable_silence = traffic.silence.as_ref().is_none_or(SilenceSample::valid);
        self.replied |= traffic.replies != 0;
        let counts = self.reply_counts::<ENFORCE>(now, traffic);
        let calls_failing = (counts.enforced && counts.exceeds_threshold).then(|| {
            format!(
                "{} of {} calls failed in the last {} (usually {:.0}%)",
                counts.window_errors,
                counts.window_replies,
                elapsed(REPLY_WINDOW),
                counts.usual_error_share * 100.0
            )
        });
        let unreported = self.unreported_restart_loop.take();
        let restart_loop = self.restart_loop(now).or(unreported);
        if self.since_ms.is_none() {
            if running_since.is_none() && counts.window_replies == 0 && self.restarts.is_empty() {
                return Vec::new();
            }
            self.since_ms = Some(now_ms);
        }

        let mut transitions = Vec::new();
        let was_unhealthy = self.unhealthy();
        for ((slot, reason), condition) in self
            .failures
            .iter_mut()
            .zip([
                Reason::NotReady,
                Reason::CallsFailing,
                Reason::NoReplies,
                Reason::RestartLoop,
            ])
            .zip([not_ready, calls_failing, no_replies, restart_loop])
        {
            // A close or terminal crossing the flow walk makes this tick
            // neither evidence of a stall nor evidence of recovery.
            if reason == Reason::NoReplies && !comparable_silence {
                continue;
            }
            if let Some(detail) = condition {
                match slot {
                    Some(failure) => {
                        failure.absent_since = None;
                        failure.detail = detail;
                    }
                    None => {
                        if reason == Reason::NoReplies {
                            self.replied = false;
                        }
                        transitions.push(Transition {
                            entering: true,
                            reason: reason.clone(),
                            detail: detail.clone(),
                        });
                        *slot = Some(Failure {
                            reason,
                            detail,
                            absent_since: None,
                        });
                    }
                }
            } else if let Some(failure) = slot {
                let absent_since = *failure.absent_since.get_or_insert(now);
                // That a module is ready, or that it has replied, is a fact, and the
                // opposite would be wrong from then on. Without a reply the waiting
                // calls can just have been given up. Failing calls come and go.
                if failure.reason == Reason::NotReady
                    || (failure.reason == Reason::NoReplies && self.replied)
                    || now.duration_since(absent_since) >= RECOVERY
                {
                    let Failure { reason, detail, .. } = slot.take().expect("active failure");
                    transitions.push(Transition {
                        entering: false,
                        reason,
                        detail,
                    });
                }
            }
        }
        self.publish(now_ms, was_unhealthy, counts);
        transitions
    }

    fn unhealthy(&self) -> bool {
        self.failures.iter().any(Option::is_some)
    }

    fn clear_failures(&mut self, clear: impl Fn(&Reason) -> bool) -> Vec<Transition> {
        self.failures
            .iter_mut()
            .filter(|slot| slot.as_ref().is_some_and(|f| clear(&f.reason)))
            .filter_map(Option::take)
            .map(|Failure { reason, detail, .. }| Transition {
                entering: false,
                reason,
                detail,
            })
            .collect()
    }

    fn publish(&mut self, now_ms: u64, was_unhealthy: bool, counts: ObservedReplyCounts) {
        let failure = self
            .failures
            .iter()
            .flatten()
            .find(|f| f.absent_since.is_none())
            .or_else(|| self.failures.iter().flatten().next());
        if was_unhealthy != failure.is_some() || self.since_ms.is_none() {
            self.since_ms = Some(now_ms);
        }
        self.report = Some(ObservedHealth {
            state: if failure.is_some() {
                ObservedHealthState::Unhealthy
            } else {
                ObservedHealthState::Ok
            },
            reason: failure.map(|it| it.reason.clone()),
            detail: failure.map(|it| it.detail.clone()),
            since_ms: self.since_ms.unwrap_or(now_ms),
            counts,
            module_status: None,
        });
    }

    fn reply_counts<const ENFORCE: bool>(
        &mut self,
        now: Instant,
        traffic: TrafficSample,
    ) -> ObservedReplyCounts {
        if traffic.replies != 0 {
            self.replies.push_back(ReplyBucket {
                end: now,
                replies: traffic.replies,
                errors: traffic.errors,
                callers: traffic.callers,
            });
        }
        while self
            .replies
            .front()
            .is_some_and(|bucket| now.duration_since(bucket.end) >= USUAL_WINDOW)
        {
            self.replies.pop_front();
        }
        let (mut recent_replies, mut recent_errors, mut usual_replies, mut usual_errors) =
            (0, 0, 0, 0);
        let mut callers = HashSet::new();
        for bucket in &mut self.replies {
            if now.duration_since(bucket.end) < REPLY_WINDOW {
                recent_replies += bucket.replies;
                recent_errors += bucket.errors;
                callers.extend(bucket.callers.iter());
            } else {
                usual_replies += bucket.replies;
                usual_errors += bucket.errors;
                // Caller identities aren't needed for the six-hour baseline.
                bucket.callers = HashSet::new();
            }
        }
        let share = |errors, replies| {
            if replies == 0 {
                0.0
            } else {
                errors as f64 / replies as f64
            }
        };
        let usual_error_share = share(usual_errors, usual_replies);
        let recent_share = share(recent_errors, recent_replies);
        ObservedReplyCounts {
            window_replies: recent_replies,
            window_errors: recent_errors,
            distinct_callers: callers.len(),
            usual_error_share,
            enforced: ENFORCE,
            exceeds_threshold: recent_replies >= MIN_REPLIES
                && callers.len() >= MIN_CALLERS
                && recent_share >= MIN_ERROR_SHARE
                && recent_share >= usual_error_share + MIN_ABOVE_USUAL,
        }
    }

    fn restart_loop(&mut self, now: Instant) -> Option<String> {
        while self
            .restarts
            .front()
            .is_some_and(|(time, _)| now.duration_since(*time) > RESTART_WINDOW)
        {
            self.restarts.pop_front();
        }
        for &(newest, cause) in self.restarts.iter().rev() {
            let mut matching = self.restarts.iter().filter(|(_, other)| *other == cause);
            let Some(&(first, _)) = matching.next() else {
                continue;
            };
            let count = matching.count() + 1;
            if count >= MIN_RESTARTS {
                return Some(format!(
                    "restarted {count} times in {}: {}",
                    elapsed(newest.duration_since(first)),
                    cause.detail()
                ));
            }
        }
        None
    }
}

impl SilenceSample {
    fn no_replies(&self, now: Instant) -> Option<String> {
        let oldest = self.waiting.oldest_after_terminal?;
        let age = now.saturating_duration_since(oldest);
        let latest = self.progress.at(self.progress.admission.load(Relaxed))?;
        let no_recent_terminal = self
            .progress
            .at(self.terminal_stamp)
            .is_none_or(|last| now.saturating_duration_since(last) >= SILENCE);
        (self.valid()
            && no_recent_terminal
            && age >= SILENCE
            && self.waiting.in_flight >= MIN_IN_FLIGHT
            && self.waiting.after_terminal >= MIN_NEW_IN_FLIGHT
            && now.saturating_duration_since(latest) < SILENCE)
            .then(|| {
                format!(
                    "no replies for {}; {} calls waiting",
                    elapsed(age),
                    self.waiting.in_flight
                )
            })
    }
}

fn elapsed(age: Duration) -> String {
    let seconds = age.as_secs();
    let (value, unit) = if seconds >= 60 {
        (seconds / 60, "minute")
    } else {
        (seconds, "second")
    };
    format!("{value} {unit}{}", if value == 1 { "" } else { "s" })
}

#[cfg(test)]
#[path = "observed_health_tests.rs"]
mod tests;
