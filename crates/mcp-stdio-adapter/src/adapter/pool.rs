//! The configured servers and their children: which child a call goes to, and
//! when a child is started, replaced or ended.
//!
//! A server's state is locked only while it is looked at or changed, never
//! while something is waited for. Lock it before a child's conversation, never
//! after.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    path::PathBuf,
    sync::{atomic::Ordering, Arc, Mutex, MutexGuard, RwLock, Weak},
    time::{Duration, Instant},
};

use futures_util::future::{BoxFuture, FutureExt, Shared, WeakShared};
use serde_json::{json, Value};
use tokio::{
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{oneshot, OwnedSemaphorePermit},
    time::{sleep_until, timeout, timeout_at, Instant as TokioInstant},
};
use tokio_util::sync::CancellationToken;

use super::{
    child_payload,
    conversation::{CallEnd, Conversation, OutputEnd, Queues, RunningCall},
    elapsed_since, epoch_millis,
    process::{set_child_surroundings, spawn_contained, ProcessTree},
    remaining_ms,
    room::Room,
    server_status::{ServerStatus, ServerStatuses},
    tools_cache::{CacheBytes, ToolsCache},
    Changes, CredentialResolver, ForwardedResponse, HealthMetrics, LifecycleError,
    LifecycleSettings, Operation, RouteRequest, SpawnFailureCause,
};
use crate::{
    access::{self, StartPreparation, StartRefusal},
    confinement::{self, Confinement, Refusal, SandboxHost},
    constants::{BASE_ENV_KEYS, CHILD_EARLY_EXIT_MS, DEFAULT_MAX_CHILDREN},
    registry::{EnvironmentValue, ServerConfig},
};

pub(super) type Servers = Arc<RwLock<BTreeMap<String, Arc<ConfiguredServer>>>>;

/// One server as the settings name it. A change of its settings replaces it, so
/// a call, the child it runs on and the entry it was checked against always
/// belong together.
pub(super) struct ConfiguredServer {
    name: String,
    pub(super) config: ServerConfig,
    state: Mutex<ServerState>,
    /// Successful `tools/list` answers by the cursor of the request.
    tools: Mutex<ToolsCache>,
    /// Cancelled when changed settings replaced this entry. Set with the state
    /// locked.
    replaced: CancellationToken,
}

#[derive(Default)]
struct ServerState {
    /// The initialized child that gets the calls.
    child: Option<Arc<Conversation>>,
    /// The start in progress. It goes on as long as somebody waits for it.
    starting: Option<WeakShared<StartFuture>>,
    /// Tells a start that was given up from the one that came after it.
    start_id: u64,
    /// The start in progress waits until another child has ended.
    awaiting_room: bool,
    /// Calls that still look for a child to run on.
    arriving: usize,
    /// Concurrent fresh requests share the first one's decision to replace or
    /// reuse the child, even if it is briefly idle between their calls.
    refreshing: Weak<()>,
    /// When the last child was initialized, if it ended by itself between calls.
    idle_exit: Option<Instant>,
    consecutive_failures: u64,
    cooldown_until: Option<Instant>,
    last_failure_cause: Option<SpawnFailureCause>,
    last_failure_code: Option<&'static str>,
}

/// How long the start took, or why it failed.
type StartFuture = BoxFuture<'static, Result<u64, LifecycleError>>;

impl ConfiguredServer {
    pub(super) fn new(name: &str, config: ServerConfig) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_string(),
            config,
            state: Mutex::default(),
            tools: Mutex::default(),
            replaced: CancellationToken::new(),
        })
    }

    fn state(&self) -> MutexGuard<'_, ServerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn tools(&self) -> MutexGuard<'_, ToolsCache> {
        self.tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn cached_tools(
        &self,
        now: Duration,
        changes: &Changes,
    ) -> MutexGuard<'_, ToolsCache> {
        let mut tools = self.tools();
        if tools.expire(now) {
            changes.note();
        }
        tools
    }

    /// Keeps a page of the tools list for the next request with this cursor, if
    /// it fits. Returns whether the kept pages have changed. If the settings turn
    /// the cache off, nothing is kept: no request would read the page, and a
    /// server may name new cursors each time.
    pub(super) fn keep_tools(
        &self,
        cursor: Option<String>,
        page: &ForwardedResponse,
        all: &CacheBytes,
        now: Duration,
    ) -> bool {
        if !self.config.cache_tools_list {
            return false;
        }
        let mut tools = self.tools();
        let expired = tools.expire(now);
        tools.keep(cursor, page, all, now) || expired
    }
}

impl ServerState {
    fn has_child(&self, child: &Arc<Conversation>) -> bool {
        self.child
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, child))
    }

    /// Since when the child has had nothing to do. `None` without a child, and
    /// while a call runs or is about to.
    fn idle_since(&self) -> Option<Instant> {
        self.child
            .as_ref()
            .filter(|_| self.arriving == 0)
            .and_then(|child| child.idle_since())
    }
}

/// A call that looks for a child. Until it found one, the child isn't idle.
struct Arrival<'a>(&'a ConfiguredServer);

impl<'a> Arrival<'a> {
    fn new(server: &'a ConfiguredServer) -> Self {
        server.state().arriving += 1;
        Self(server)
    }
}

impl Drop for Arrival<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.arriving -= 1;
        if state.idle_since().is_some() {
            state.child.as_ref().expect("an idle child exists").touch();
        }
    }
}

/// Why a call has no answer.
pub(super) enum NotForwarded {
    Refused(LifecycleError),
    /// The settings changed before the call was sent. It must be checked
    /// against the new entry.
    Replaced,
}

impl From<LifecycleError> for NotForwarded {
    fn from(error: LifecycleError) -> Self {
        Self::Refused(error)
    }
}

enum Begun {
    Call(RunningCall, u64),
    /// Wait for this start. `mine` if this caller began it.
    Starting {
        start: Shared<StartFuture>,
        mine: bool,
    },
}

/// What a change of settings has to wait for.
pub(super) struct Replacement {
    server: String,
    ended: Option<Arc<Conversation>>,
    start: Option<Shared<StartFuture>>,
}

impl Replacement {
    pub(super) async fn finish(self) {
        if let Some(child) = &self.ended {
            child.ended.cancelled().await;
        }
        if let Some(start) = self.start {
            if start.await.is_err() {
                tracing::warn!(
                    server = self.server,
                    "MCP child could not restart with the applied settings"
                );
            }
        }
    }
}

pub(super) struct ChildLifecycle {
    metrics: Arc<HealthMetrics>,
    resolver: Arc<dyn CredentialResolver>,
    settings: LifecycleSettings,
    data_dir: PathBuf,
    pub(super) confinement: Arc<Confinement>,
    pub(super) statuses: ServerStatuses,
    changes: Changes,
    servers: Servers,
    room: Arc<Room>,
    /// Children by server name, the retired and ending ones included.
    copies: Mutex<BTreeMap<String, usize>>,
}

impl ChildLifecycle {
    pub(super) fn new(
        metrics: Arc<HealthMetrics>,
        resolver: Arc<dyn CredentialResolver>,
        settings: LifecycleSettings,
        data_dir: PathBuf,
        changes: Changes,
        servers: Servers,
    ) -> Self {
        Self {
            metrics,
            resolver,
            settings,
            data_dir,
            confinement: Arc::new(Confinement::new(SandboxHost::current(), changes.clone())),
            statuses: ServerStatuses::new(changes.clone()),
            changes,
            servers,
            room: Arc::new(Room::new(DEFAULT_MAX_CHILDREN as usize)),
            copies: Mutex::default(),
        }
    }

    // ---- Calls ----

    pub(super) async fn forward(
        self: &Arc<Self>,
        server: &Arc<ConfiguredServer>,
        request: &RouteRequest,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Result<ForwardedResponse, NotForwarded> {
        let mut may_repeat = request.op == Operation::ToolsList;
        let mut refresh = None;
        loop {
            let (mut call, spawn_elapsed_ms, tools_revision) = self
                .begin_call(server, request, &mut refresh, cancel, deadline)
                .await?;
            let given_up = tokio::select! {
                biased;
                end = call.ended() => Ok(end),
                () = cancel.cancelled() => Err(()),
                () = sleep_until(TokioInstant::from_std(deadline)) => Err(()),
            };
            let end = match given_up {
                Ok(end) => end,
                Err(()) => call.give_up().await,
            };
            let refusal = match end {
                Ok(response) => {
                    let (kind, payload) =
                        child_payload(response).expect("the answer was checked when it was read");
                    return Ok(ForwardedResponse {
                        kind,
                        payload,
                        observed_at_ms: epoch_millis(),
                        spawn_elapsed_ms,
                        tools_revision,
                    });
                }
                Err(CallEnd::NotSent) => continue,
                // Listing tools changes nothing, so it may be asked once more. A
                // cancelled caller is gone for good: starting a child for a retry
                // nobody waits on would only churn processes.
                Err(CallEnd::OutcomeUnknown) if may_repeat && !cancel.is_cancelled() => {
                    may_repeat = false;
                    continue;
                }
                Err(CallEnd::OutcomeUnknown) if request.op == Operation::ToolsList => {
                    LifecycleError::ChildUnresponsive { sent: true }
                }
                Err(CallEnd::OutcomeUnknown) => LifecycleError::CallOutcomeUnknown,
                Err(CallEnd::Framing { observed_bytes }) => LifecycleError::ChildFraming {
                    observed_bytes,
                    ceiling_bytes: server.config.frame_ceiling_bytes,
                },
                Err(CallEnd::GivenUp { sent }) => LifecycleError::ChildUnresponsive { sent },
            };
            return Err(refusal.into());
        }
    }

    /// Hands the call to the server's child, which is started if need be. Also
    /// returns how long the start took if this call began it.
    async fn begin_call(
        self: &Arc<Self>,
        server: &Arc<ConfiguredServer>,
        request: &RouteRequest,
        refresh: &mut Option<Arc<()>>,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Result<(RunningCall, Option<u64>, u64), NotForwarded> {
        let _arrival = Arrival::new(server);
        let mut spawn_elapsed_ms = None;
        loop {
            if cancel.is_cancelled() || Instant::now() >= deadline {
                return Err(LifecycleError::ChildUnresponsive { sent: false }.into());
            }
            let (start, mine) = match self.begin_or_start(server, request, refresh, deadline)? {
                Begun::Call(call, revision) => return Ok((call, spawn_elapsed_ms, revision)),
                Begun::Starting { start, mine } => (start, mine),
            };
            let started = tokio::select! {
                biased;
                () = server.replaced.cancelled() => return Err(NotForwarded::Replaced),
                started = start => started,
                () = cancel.cancelled() => {
                    return Err(LifecycleError::ChildUnresponsive { sent: false }.into())
                }
                () = sleep_until(TokioInstant::from_std(deadline)) => {
                    return Err(if server.state().awaiting_room {
                        LifecycleError::ChildCapacity
                    } else {
                        LifecycleError::InitializeFailed
                    }
                    .into())
                }
            };
            let elapsed_ms = started?;
            spawn_elapsed_ms = mine.then_some(elapsed_ms);
        }
    }

    fn begin_or_start(
        self: &Arc<Self>,
        server: &Arc<ConfiguredServer>,
        request: &RouteRequest,
        refresh: &mut Option<Arc<()>>,
        deadline: Instant,
    ) -> Result<Begun, NotForwarded> {
        let mut state = server.state();
        if server.replaced.is_cancelled() {
            return Err(NotForwarded::Replaced);
        }
        let mut replace_idle = false;
        if request.fresh && refresh.is_none() {
            let together = state.refreshing.upgrade().unwrap_or_else(|| {
                let together = Arc::new(());
                state.refreshing = Arc::downgrade(&together);
                replace_idle = true;
                together
            });
            *refresh = Some(together);
        }
        if let Some(child) = state.child.clone() {
            if !child.has_exited() {
                if replace_idle && child.idle_since().is_some() {
                    let (heir, place) = oneshot::channel();
                    child.retire_for(heir);
                    state.child = None;
                    let start =
                        self.begin_start(server, &mut state, Place::Refresh(place), deadline);
                    return Ok(Begun::Starting { start, mine: true });
                }
                // The busy process stays, but the pages kept from before belong to
                // another list than the one that begins with this answer.
                if replace_idle && server.tools().invalidate() {
                    self.changes.note();
                }
                if let Some(call) = child.begin(&request.payload) {
                    if !child.initialized_at().is_some_and(ended_early) {
                        state.consecutive_failures = 0;
                        state.last_failure_cause = None;
                    }
                    // This lock still excludes a list-change notice and a new
                    // child, so the revision belongs to the request just queued.
                    let revision = if request.op == Operation::ToolsList {
                        server.tools().revision
                    } else {
                        0
                    };
                    return Ok(Begun::Call(call, revision));
                }
            }
            self.child_gone(server, &mut state, &child);
        }
        if let Some(start) = state.starting.as_ref().and_then(WeakShared::upgrade) {
            return Ok(Begun::Starting { start, mine: false });
        }

        if let Some(initialized_at) = state.idle_exit.take() {
            self.record_exit(server, &mut state, initialized_at);
        }
        if let Some(until) = state.cooldown_until {
            if until > Instant::now() {
                return Err(LifecycleError::SpawnFailed {
                    cause: state.last_failure_cause.unwrap_or(SpawnFailureCause::Exec),
                    code: state.last_failure_code,
                    retry_after_ms: remaining_ms(until),
                    env_var: None,
                }
                .into());
            }
            state.cooldown_until = None;
        }
        let start = self.begin_start(server, &mut state, Place::Reserve, deadline);
        Ok(Begun::Starting { start, mine: true })
    }

    // ---- Changed settings ----

    /// Takes a server's entry out of use. Calls that run on its child may
    /// finish. A child that was running gets a successor from the `new` entry.
    pub(super) fn replace(
        self: &Arc<Self>,
        old: &Arc<ConfiguredServer>,
        new: Option<&Arc<ConfiguredServer>>,
    ) -> Replacement {
        let mut replacement = Replacement {
            server: old.name.clone(),
            ended: None,
            start: None,
        };
        let mut state = old.state();
        old.replaced.cancel();
        // How an earlier start went says nothing about the new entry.
        self.statuses.set(&old.name, ServerStatus::Idle);
        let Some(child) = state.child.take() else {
            return replacement;
        };
        let new = new.filter(|_| !child.has_exited());
        let begin = |new: &Arc<ConfiguredServer>, place| {
            let deadline = Instant::now() + Duration::from_millis(new.config.deadline_ms);
            self.begin_start(new, &mut new.state(), place, deadline)
        };
        if child.idle_since().is_some() {
            // The successor takes over the old child's place: updating a live
            // server must not end a different server's child to make room.
            if let Some(new) = new {
                let (heir, place) = oneshot::channel();
                child.retire_for(heir);
                replacement.start = Some(begin(new, Place::Inherit(place)));
            } else {
                child.retire();
            }
            replacement.ended = Some(child);
        } else {
            child.retire();
            // Without a free place the next call starts the successor.
            replacement.start = new
                .and_then(|new| Some((new, self.room.try_reserve()?)))
                .map(|(new, place)| begin(new, Place::Given(place)));
        }
        replacement
    }

    // ---- Starts ----

    fn begin_start(
        self: &Arc<Self>,
        server: &Arc<ConfiguredServer>,
        state: &mut ServerState,
        place: Place,
        deadline: Instant,
    ) -> Shared<StartFuture> {
        state.start_id += 1;
        state.awaiting_room = false;
        let start = Start {
            lifecycle: Arc::clone(self),
            server: Arc::clone(server),
            id: state.start_id,
            before: self.statuses.begin_start(&server.name),
            deadline,
            child: None,
            recorded: false,
        };
        let start = start.run(place).boxed().shared();
        state.starting = start.downgrade();
        start
    }

    /// Start a server with limited Access through the launcher. There is no
    /// other path: every failure here means that nothing runs.
    #[cfg(unix)]
    async fn start_confined(
        &self,
        config: &ServerConfig,
        folders: &access::ConfinedFolders,
        launcher: &std::path::Path,
        environment: &mut BTreeMap<OsString, OsString>,
        working_folder: Option<&std::path::Path>,
        deadline: Instant,
    ) -> Result<(Child, ProcessTree), Refusal> {
        confinement::prepare_environment(environment)?;
        environment.insert("TMPDIR".into(), folders.temporary.clone().into());
        let profile = self.confinement.profile(&confinement::ServerPlaces {
            folders: &folders.selected,
            temporary: &folders.temporary,
            adapter_data: &self.data_dir,
            network_off: config.access == crate::registry::Access::FoldersOffline,
        })?;
        let environment = std::mem::take(environment);
        self.confinement
            .start(
                launcher,
                &config.command,
                &config.args,
                profile,
                deadline.saturating_duration_since(Instant::now()),
                |command| set_child_surroundings(command, environment, working_folder),
            )
            .await
    }

    async fn construct_environment(
        &self,
        config: &ServerConfig,
    ) -> Result<BTreeMap<OsString, OsString>, String> {
        let mut environment = BTreeMap::new();
        for key in BASE_ENV_KEYS {
            if let Some(value) = env::var_os(key) {
                environment.insert(OsString::from(key), value);
            }
        }
        for (variable, value) in &config.env {
            let value = match value {
                EnvironmentValue::Literal(value) => OsString::from(value),
                EnvironmentValue::CredentialRef(handle) => self
                    .resolver
                    .resolve(handle)
                    .await
                    .map(OsString::from)
                    .map_err(|_| variable.clone())?,
            };
            // Windows environment keys are case-insensitive: a declared
            // override must REPLACE a base entry whose key differs only by
            // case (registry "PATH" vs base allowlist "Path"), or the child
            // receives two case-variant spellings of one logical variable and
            // the OS collapses them unpredictably -- measured on CI, the base
            // value won and the declared override silently lost. Unix keys
            // are case-sensitive; no folding there.
            #[cfg(windows)]
            {
                let case_collisions: Vec<OsString> = environment
                    .keys()
                    .filter(|key| key.eq_ignore_ascii_case(variable))
                    .cloned()
                    .collect();
                for key in case_collisions {
                    environment.remove(&key);
                }
            }
            environment.insert(OsString::from(variable), value);
        }
        Ok(environment)
    }

    fn record_failed_attempt(&self, state: &mut ServerState, cause: SpawnFailureCause) -> u64 {
        self.metrics
            .spawn_failures_total
            .fetch_add(1, Ordering::Relaxed);
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        state.last_failure_cause = Some(cause);
        state.last_failure_code = None;
        if state.consecutive_failures >= self.settings.spawn_attempt_budget {
            let until = Instant::now() + self.settings.spawn_retry_cooldown;
            state.cooldown_until = Some(until);
            remaining_ms(until)
        } else {
            0
        }
    }

    fn record_exit(
        &self,
        server: &ConfiguredServer,
        state: &mut ServerState,
        initialized_at: Instant,
    ) {
        if ended_early(initialized_at) {
            self.record_failed_attempt(state, SpawnFailureCause::EarlyExit);
            self.statuses.set(
                &server.name,
                ServerStatus::Failed(SpawnFailureCause::EarlyExit),
            );
        } else {
            // An exit observed after the healthy window establishes recovery,
            // even if no later call observed the replacement while it was alive.
            state.consecutive_failures = 0;
            state.last_failure_cause = None;
            state.cooldown_until = None;
        }
    }

    // ---- The end of a child ----

    /// The child ended by itself, or can't be written to any more.
    fn child_gone(
        &self,
        server: &ConfiguredServer,
        state: &mut ServerState,
        child: &Arc<Conversation>,
    ) {
        if state.has_child(child) {
            let initialized_at = child
                .initialized_at()
                .expect("a server's child is initialized");
            if child.idle_since().is_none() {
                self.record_exit(server, state, initialized_at);
            } else {
                // No call used it. The next start decides whether this counts
                // against the attempt budget.
                state.idle_exit = Some(initialized_at);
                if ended_early(initialized_at) {
                    self.statuses.set(
                        &server.name,
                        ServerStatus::Failed(SpawnFailureCause::EarlyExit),
                    );
                }
            }
        }
        self.retire(server, state, child);
    }

    /// New calls get another child. This one is ended after its running calls.
    fn retire(
        &self,
        server: &ConfiguredServer,
        state: &mut ServerState,
        child: &Arc<Conversation>,
    ) {
        if state.has_child(child) {
            state.child = None;
            self.statuses.child_ended(&server.name);
        }
        child.retire();
    }

    /// Ends the child that has been idle the longest, whichever server it
    /// belongs to. Returns false if there is none.
    fn end_longest_idle(&self) -> bool {
        let servers: Vec<_> = self
            .servers
            .read()
            .expect("server registry lock")
            .values()
            .cloned()
            .collect();
        let mut idle: Vec<_> = servers
            .iter()
            .filter_map(|server| {
                let since = server.state().idle_since()?;
                Some((since, server))
            })
            .collect();
        idle.sort_by_key(|(since, _)| *since);
        idle.into_iter().any(|(_, server)| {
            let mut state = server.state();
            // It may have got a call in the meantime.
            let ended = state.idle_since().and(state.child.clone());
            if let Some(child) = &ended {
                self.retire(server, &mut state, child);
                self.count_idle_eviction();
            }
            ended.is_some()
        })
    }

    fn count_idle_eviction(&self) {
        self.metrics
            .idle_evictions_total
            .fetch_add(1, Ordering::Relaxed);
    }

    fn idle_ttl(&self, server: &ConfiguredServer) -> Duration {
        self.settings
            .idle_ttl_override
            .unwrap_or_else(|| Duration::from_millis(server.config.idle_ttl_ms))
    }

    /// Watches over one child until it is gone: notices when it ends, gets stuck
    /// or has been idle for too long, and ends it when no call needs it.
    async fn look_after(
        self: Arc<Self>,
        server: Arc<ConfiguredServer>,
        child: Arc<Conversation>,
        tree: ProcessTree,
        place: OwnedSemaphorePermit,
        queues: Queues,
        (stdin, stdout): (ChildStdin, ChildStdout),
    ) {
        let changed_server = Arc::clone(&server);
        let changes = self.changes.clone();
        let mut pipes = queues.serve(&child, stdin, stdout, move |child| {
            // A child being started or retired cannot invalidate the list
            // belonging to the child that is taking new requests.
            let state = changed_server.state();
            if state.has_child(child) && changed_server.tools().invalidate() {
                changes.note();
            }
        });
        let (mut reading, mut writing, mut running) = (true, true, true);
        {
            let _timer = EvictionTimerGuard::new(Arc::clone(&self.metrics));
            while !child.is_ending() {
                let look_at = self.next_look(&server, &child);
                tokio::select! {
                    () = child.changed.notified() => {}
                    end = &mut pipes.reading, if reading => {
                        reading = false;
                        self.output_ended(&server, &child, end.unwrap_or(OutputEnd::Closed));
                    }
                    unsent = &mut pipes.writing, if writing => {
                        writing = false;
                        self.input_failed(&server, &child, unsent.ok().flatten());
                    }
                    status = child.exited(), if running => {
                        running = false;
                        let mut state = server.state();
                        child.note_exit(status);
                        // A start decides itself about the child it began.
                        if child.initialized_at().is_some() {
                            // Answers it sent before it ended are still read.
                            self.child_gone(&server, &mut state, &child);
                        }
                    }
                    () = sleep_until_some(look_at) => self.look(&server, &child),
                }
            }
        }

        // Closes the child's input, which asks it to exit.
        pipes.writing.abort();
        if writing {
            let _ = pipes.writing.await;
        }
        let ended = timeout(self.settings.eviction_grace, child.exited()).await;
        // A normally exiting parent can still leave helpers behind.
        tree.terminate();
        if !matches!(ended, Ok(Ok(_))) {
            child.kill();
            let _ = child.exited().await;
        }
        pipes.reading.abort();
        self.metrics.children_live.fetch_sub(1, Ordering::Relaxed);
        self.count_copy(&server.name, false);
        let place = match child.take_heir() {
            Some(heir) => heir.send(place).err(),
            None => Some(place),
        };
        self.room.finish_ending(place);
        child.ended.cancel();
    }

    fn output_ended(&self, server: &ConfiguredServer, child: &Arc<Conversation>, end: OutputEnd) {
        let mut state = server.state();
        let end = match end {
            OutputEnd::Closed => CallEnd::OutcomeUnknown,
            OutputEnd::Framing { observed_bytes } => CallEnd::Framing { observed_bytes },
        };
        if child.initialized_at().is_some() {
            // Settled before any caller hears of it, so that the next call finds
            // the server ready for a new start.
            if end == CallEnd::OutcomeUnknown {
                self.child_gone(server, &mut state, child);
            } else {
                self.retire(server, &mut state, child);
            }
        }
        child.end_calls(end);
    }

    fn input_failed(
        &self,
        server: &ConfiguredServer,
        child: &Arc<Conversation>,
        unsent: Option<u64>,
    ) {
        let mut state = server.state();
        if child.initialized_at().is_some() {
            self.child_gone(server, &mut state, child);
        }
        if let Some(id) = unsent {
            child.end_call(id, CallEnd::OutcomeUnknown);
        }
    }

    /// When the child has to be looked at again, if nothing else happens.
    fn next_look(&self, server: &ConfiguredServer, child: &Arc<Conversation>) -> Option<Instant> {
        let state = server.state();
        let idle_until = state
            .idle_since()
            .filter(|_| state.has_child(child))
            .map(|since| since + self.idle_ttl(server));
        idle_until.into_iter().chain(child.answer_due()).min()
    }

    fn look(&self, server: &ConfiguredServer, child: &Arc<Conversation>) {
        let mut state = server.state();
        if child.answer_due().is_some_and(|due| due <= Instant::now()) {
            tracing::warn!(
                server = server.name,
                "MCP child didn't react to a cancelled call and is replaced"
            );
            self.retire(server, &mut state, child);
        } else if state.has_child(child)
            && state
                .idle_since()
                .is_some_and(|since| since.elapsed() >= self.idle_ttl(server))
        {
            self.retire(server, &mut state, child);
            self.count_idle_eviction();
        }
    }

    fn count_copy(&self, server: &str, started: bool) {
        let mut copies = self
            .copies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count = copies.entry(server.to_string()).or_default();
        if started {
            *count += 1;
        } else {
            *count -= 1;
        }
        if *count == 0 {
            copies.remove(server);
        }
    }

    /// Whether a child of this server exists, even one that is being ended.
    fn has_copy(&self, server: &str) -> bool {
        self.copies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(server)
    }
}

/// Where a start gets its place among the allowed children from.
enum Place {
    Reserve,
    Given(OwnedSemaphorePermit),
    /// From the child it replaces, once that one is gone.
    Inherit(oneshot::Receiver<OwnedSemaphorePermit>),
    /// Also inherits the old child's semaphore permit, but keeps the request's deadline.
    Refresh(oneshot::Receiver<OwnedSemaphorePermit>),
}

enum StartFailure {
    /// No start was tried.
    NoRoom,
    Refused {
        cause: SpawnFailureCause,
        code: Option<&'static str>,
        env_var: Option<String>,
    },
    NotInitialized,
}

impl StartFailure {
    fn refused(cause: SpawnFailureCause, code: Option<&'static str>) -> Self {
        Self::Refused {
            cause,
            code,
            env_var: None,
        }
    }
}

/// One start of a server's child. All callers that need the child share it. If
/// the last of them leaves, it is dropped and what it began is undone.
struct Start {
    lifecycle: Arc<ChildLifecycle>,
    server: Arc<ConfiguredServer>,
    id: u64,
    /// The status to go back to if nothing comes of this start.
    before: ServerStatus,
    deadline: Instant,
    child: Option<Arc<Conversation>>,
    /// The outcome is in the server's state.
    recorded: bool,
}

impl Start {
    async fn run(mut self, place: Place) -> Result<u64, LifecycleError> {
        let started = self.start_child(place).await;
        let lifecycle = Arc::clone(&self.lifecycle);
        let server = Arc::clone(&self.server);
        let mut state = server.state();
        self.recorded = true;
        state.starting = None;
        let failure = match started {
            Ok(elapsed_ms) => {
                self.install(&mut state);
                return Ok(elapsed_ms);
            }
            Err(failure) => failure,
        };
        if let Some(child) = self.child.take() {
            child.retire();
        }
        let error = match failure {
            StartFailure::NoRoom => {
                self.show(self.before);
                return Err(LifecycleError::ChildCapacity);
            }
            StartFailure::NotInitialized => {
                lifecycle.record_failed_attempt(&mut state, SpawnFailureCause::InitializeTimeout);
                LifecycleError::InitializeFailed
            }
            StartFailure::Refused {
                cause,
                code,
                env_var,
            } => {
                let retry_after_ms = lifecycle.record_failed_attempt(&mut state, cause);
                state.last_failure_code = code;
                // The log names only fixed codes: a profile, command line or
                // environment can hold private paths or secrets.
                if cause.is_start_refusal() {
                    tracing::warn!(
                        server = server.name,
                        cause = cause.as_str(),
                        code,
                        "MCP server was not started"
                    );
                }
                LifecycleError::SpawnFailed {
                    cause,
                    code,
                    retry_after_ms,
                    env_var,
                }
            }
        };
        self.show(
            state
                .last_failure_cause
                .map_or(ServerStatus::Idle, ServerStatus::Failed),
        );
        Err(error)
    }

    /// The status by name belongs to the entry in use, not to a replaced one.
    fn show(&self, status: ServerStatus) {
        if !self.server.replaced.is_cancelled() {
            self.lifecycle.statuses.set(&self.server.name, status);
        }
    }

    fn install(&mut self, state: &mut ServerState) {
        let child = self.child.take().expect("a started child exists");
        // An initialize-then-exit loop must not reset its own failure streak.
        // Reset that streak only after the child survives the early-exit window.
        if !matches!(state.last_failure_cause, Some(SpawnFailureCause::EarlyExit)) {
            state.consecutive_failures = 0;
            state.last_failure_cause = None;
        }
        state.cooldown_until = None;
        if self.server.replaced.is_cancelled() {
            child.retire();
            return;
        }
        let alive = child.set_initialized();
        if self.server.tools().invalidate() {
            self.lifecycle.changes.note();
        }
        state.child = Some(Arc::clone(&child));
        self.show(ServerStatus::Running);
        if !alive {
            self.lifecycle.child_gone(&self.server, state, &child);
        }
    }

    /// Returns how long the start took, once the child is initialized.
    async fn start_child(&mut self, place: Place) -> Result<u64, StartFailure> {
        let lifecycle = Arc::clone(&self.lifecycle);
        let server = Arc::clone(&self.server);
        let config = &server.config;
        let place = match place {
            Place::Inherit(place) => {
                let place = place.await.ok();
                self.deadline = Instant::now() + Duration::from_millis(config.deadline_ms);
                place
            }
            Place::Refresh(place) => place.await.ok(),
            Place::Given(place) => Some(place),
            Place::Reserve => None,
        };

        let keep_temporary_files = lifecycle.has_copy(&server.name);
        let StartPreparation {
            working_folder,
            confined,
        } = access::prepare(
            &server.name,
            config,
            &lifecycle.data_dir,
            keep_temporary_files,
        )
        .map_err(|refusal| match refusal {
            StartRefusal::CwdOutsideFolders => {
                StartFailure::refused(SpawnFailureCause::CwdOutsideFolders, None)
            }
            StartRefusal::AccessUnavailable => StartFailure::refused(
                SpawnFailureCause::AccessUnavailable,
                Some("windows_runs_as_you"),
            ),
            StartRefusal::SandboxFailed => StartFailure::refused(
                SpawnFailureCause::SandboxFailed,
                Some("temporary_folder_unusable"),
            ),
        })?;
        let confined = match confined {
            None => None,
            // Limited Access has no other way to start: without the launcher
            // the program must not run at all.
            Some(folders) => match lifecycle.confinement.launcher() {
                Some(launcher) => Some((folders, launcher)),
                None => {
                    return Err(StartFailure::refused(
                        SpawnFailureCause::LauncherMissing,
                        None,
                    ))
                }
            },
        };

        let deadline = TokioInstant::from_std(self.deadline);
        let place = match place {
            Some(place) => place,
            None => {
                server.state().awaiting_room = true;
                let place = timeout_at(
                    deadline,
                    lifecycle.room.reserve(|| lifecycle.end_longest_idle()),
                )
                .await
                .ok()
                .flatten()
                .ok_or(StartFailure::NoRoom)?;
                server.state().awaiting_room = false;
                place
            }
        };
        #[cfg_attr(windows, allow(unused_mut))]
        let mut child_env = timeout_at(deadline, lifecycle.construct_environment(config))
            .await
            .map_err(|_| None)
            .and_then(|environment| environment.map_err(Some))
            .map_err(|env_var| StartFailure::Refused {
                cause: SpawnFailureCause::CredentialResolution,
                code: None,
                env_var,
            })?;
        let spawn_started = Instant::now();
        let started = match &confined {
            None => {
                let mut command = Command::new(&config.command);
                command.args(&config.args);
                set_child_surroundings(&mut command, child_env, working_folder.as_deref());
                spawn_contained(&mut command)
                    .await
                    .map_err(|_| Refusal::ProgramFailed)
            }
            #[cfg(unix)]
            Some((folders, launcher)) => {
                let started = lifecycle
                    .start_confined(
                        config,
                        folders,
                        launcher,
                        &mut child_env,
                        working_folder.as_deref(),
                        self.deadline,
                    )
                    .await;
                lifecycle.confinement.note_start(
                    config.access,
                    started.as_ref().map(drop).map_err(|why| *why),
                );
                started
            }
            // Preparation already refused limited Access here.
            #[cfg(windows)]
            Some(_) => Err(Refusal::AccessUnavailable("windows_runs_as_you")),
        };
        let (process, tree) = started.map_err(|refusal| {
            let (cause, code) = SpawnFailureCause::for_refusal(refusal);
            StartFailure::refused(cause, code)
        })?;
        let child = self.open_conversation(process, tree, place);

        let budget = lifecycle
            .settings
            .spawn_initialize_budget
            .min(self.deadline.saturating_duration_since(Instant::now()));
        if let Err(end) = initialize(&child, budget).await {
            // A launcher that dies without naming a reason looks like a server
            // that ended at once, except for the exit code it reserves.
            let launcher_gave_up = confined.is_some()
                && end == CallEnd::OutcomeUnknown
                && child
                    .ended_with(confinement::LAUNCHER_FAILED_EXIT_CODE)
                    .await;
            return Err(if launcher_gave_up {
                StartFailure::refused(
                    SpawnFailureCause::SandboxFailed,
                    Some("launcher_gave_no_reason"),
                )
            } else {
                StartFailure::NotInitialized
            });
        }
        // The handshake's cost only. Vendor execution latency must not be
        // attributed to the adapter's cold start.
        Ok(elapsed_since(spawn_started))
    }

    /// From here on the process is looked after until it is gone, whatever
    /// becomes of this start.
    fn open_conversation(
        &mut self,
        mut process: Child,
        tree: ProcessTree,
        place: OwnedSemaphorePermit,
    ) -> Arc<Conversation> {
        let lifecycle = &self.lifecycle;
        lifecycle
            .metrics
            .spawns_total
            .fetch_add(1, Ordering::Relaxed);
        lifecycle
            .metrics
            .children_live
            .fetch_add(1, Ordering::Relaxed);
        lifecycle.count_copy(&self.server.name, true);
        let stdin = process.stdin.take().expect("piped stdin is present");
        let stdout = process.stdout.take().expect("piped stdout is present");
        let (child, queues) = Conversation::new(
            process,
            Arc::clone(&lifecycle.room),
            lifecycle.settings.ping_answer_budget,
            self.server.config.frame_ceiling_bytes,
        );
        tokio::spawn(Arc::clone(lifecycle).look_after(
            Arc::clone(&self.server),
            Arc::clone(&child),
            tree,
            place,
            queues,
            (stdin, stdout),
        ));
        self.child = Some(Arc::clone(&child));
        child
    }
}

impl Drop for Start {
    fn drop(&mut self) {
        if self.recorded {
            return;
        }
        let mut state = self.server.state();
        if let Some(child) = self.child.take() {
            child.retire();
        }
        // Another start may have begun since the last caller left this one.
        if state.start_id != self.id {
            return;
        }
        state.starting = None;
        if Instant::now() >= self.deadline && !state.awaiting_room {
            self.lifecycle
                .record_failed_attempt(&mut state, SpawnFailureCause::InitializeTimeout);
            self.show(ServerStatus::Failed(SpawnFailureCause::InitializeTimeout));
        } else {
            self.show(self.before);
        }
    }
}

async fn initialize(child: &Arc<Conversation>, budget: Duration) -> Result<(), CallEnd> {
    let request = json!({
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "ck-mcp-stdio-adapter", "version": env!("CARGO_PKG_VERSION") },
        },
    });
    let mut call = child
        .begin(&Arc::new(request))
        .ok_or(CallEnd::OutcomeUnknown)?;
    let response = timeout(budget, call.ended())
        .await
        .map_err(|_| CallEnd::GivenUp { sent: true })??;
    if !response.get("result").is_some_and(Value::is_object) || response.get("error").is_some() {
        return Err(CallEnd::Framing { observed_bytes: 0 });
    }
    child.notify(json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}));
    Ok(())
}

async fn sleep_until_some(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(TokioInstant::from_std(at)).await,
        None => std::future::pending().await,
    }
}

fn ended_early(initialized_at: Instant) -> bool {
    initialized_at.elapsed() < Duration::from_millis(CHILD_EARLY_EXIT_MS)
}

/// Counts the tasks that wait for an idle child's time to end.
struct EvictionTimerGuard {
    metrics: Arc<HealthMetrics>,
}

impl EvictionTimerGuard {
    fn new(metrics: Arc<HealthMetrics>) -> Self {
        metrics.eviction_timers_live.fetch_add(1, Ordering::Relaxed);
        Self { metrics }
    }
}

impl Drop for EvictionTimerGuard {
    fn drop(&mut self) {
        self.metrics
            .eviction_timers_live
            .fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests;
