use std::{
    collections::{BTreeMap, HashSet},
    env,
    ffi::OsString,
    future::{poll_fn, Future},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
    task::Poll,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Map, Value};
use subc_client_rs::{
    async_trait,
    config::{
        ConfigDeclareRequest, ConfigReviewReply, ConfigReviewRequest, ConfigState, ConfigView,
    },
    BindDecision, CallOptions, ConsumerOptions, HandlerOutcome, ModuleHandler, RequestCtx,
    RequestPools, RouteBindRequest, RouteCloseReason, RouteHandle, SubcConsumer,
};
use subc_protocol::{
    error_codes::MODULE_WARMING,
    session::{HealthReport, HealthStatus},
    BindIdentity, ModuleHelloAckBody, Principal, RouteTarget,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex as AsyncMutex, Notify, OwnedSemaphorePermit, RwLock as AsyncRwLock, Semaphore},
    time::{sleep_until, timeout, Instant as TokioInstant},
};
use tokio_util::sync::CancellationToken;

use crate::{
    access::{self, StartPreparation, StartRefusal},
    confinement::{self, AccessChoice, Confinement, Refusal, SandboxHost},
    constants::{
        BASE_ENV_KEYS, CHILD_EARLY_EXIT_MS, DEFAULT_MAX_CHILDREN, EVICTION_GRACE_MS,
        SPAWN_ATTEMPT_BUDGET, SPAWN_INITIALIZE_BUDGET_MS, SPAWN_RETRY_COOLDOWN_MS,
    },
    registry::{EnvironmentValue, ServerConfig, ServerRegistry},
    settings::{self, UserSettings},
};

mod connectors;
mod server_entry;
mod server_status;

pub use connectors::{ConnectorsWatch, CONNECTORS_LIST, CONNECTORS_WATCH};
pub(crate) use server_status::Changes;
use server_status::{ServerStatus, ServerStatuses};

const BAD_REQUEST: &str = "bad_request";
const SETTINGS_WARMING: &str = "MCP adapter is waiting for its initial settings";
const CLAUSTRUM_MODULE_ID: &str = "claustrum";
const SPAWN_SHAPED_FIELDS: &[&str] = &[
    "command",
    "argv",
    "args",
    "cwd",
    "env",
    "spawn",
    "spawn_spec",
];

/// Health accounting never takes a child-state lock or waits on subprocess work.
#[derive(Debug)]
pub struct HealthMetrics {
    children_live: AtomicU64,
    children_max: AtomicU64,
    spawns_total: AtomicU64,
    spawn_failures_total: AtomicU64,
    idle_evictions_total: AtomicU64,
    eviction_timers_live: AtomicU64,
    flights: Mutex<BTreeMap<u64, Instant>>,
    next_flight_id: AtomicU64,
    cache_served_total: AtomicU64,
}

impl Default for HealthMetrics {
    fn default() -> Self {
        Self {
            children_live: AtomicU64::new(0),
            children_max: AtomicU64::new(DEFAULT_MAX_CHILDREN),
            spawns_total: AtomicU64::new(0),
            spawn_failures_total: AtomicU64::new(0),
            idle_evictions_total: AtomicU64::new(0),
            eviction_timers_live: AtomicU64::new(0),
            flights: Mutex::new(BTreeMap::new()),
            next_flight_id: AtomicU64::new(0),
            cache_served_total: AtomicU64::new(0),
        }
    }
}

impl HealthMetrics {
    pub fn snapshot(&self) -> Value {
        let flights = self
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let oldest_age = flights
            .values()
            .min()
            .copied()
            .map(elapsed_since)
            .unwrap_or(0);
        json!({
            "children_live": self.children_live.load(Ordering::Relaxed),
            "children_max": self.children_max.load(Ordering::Relaxed),
            "spawns_total": self.spawns_total.load(Ordering::Relaxed),
            "spawn_failures_total": self.spawn_failures_total.load(Ordering::Relaxed),
            "idle_evictions_total": self.idle_evictions_total.load(Ordering::Relaxed),
            "eviction_timers_live": self.eviction_timers_live.load(Ordering::Relaxed),
            "calls_in_flight": flights.len(),
            "oldest_in_flight_ms": oldest_age,
            "cache_served_total": self.cache_served_total.load(Ordering::Relaxed),
        })
    }
}

/// Resolves a configured credential handle immediately before a child is spawned.
#[async_trait]
pub trait CredentialResolver: Send + Sync {
    async fn resolve(&self, handle: &str) -> Result<String, CredentialResolutionError>;
}

/// Resolver used when no handle-backed variables were configured.
struct RejectingCredentialResolver;

#[async_trait]
impl CredentialResolver for RejectingCredentialResolver {
    async fn resolve(&self, _handle: &str) -> Result<String, CredentialResolutionError> {
        Err(CredentialResolutionError)
    }
}

/// A route-plane consumer for claustrum's possession-only `credential.get` surface.
///
/// A new read is made for every spawn so a shed child never causes an old credential
/// value to be reused by its replacement.
pub struct ClaustrumCredentialResolver {
    connection_file: PathBuf,
}

impl ClaustrumCredentialResolver {
    /// The legacy identity argument is retained for source compatibility. The
    /// SDK attests the current process using its connection claim or launch nonce.
    pub fn new(connection_file: PathBuf) -> Self {
        Self { connection_file }
    }
}

#[async_trait]
impl CredentialResolver for ClaustrumCredentialResolver {
    async fn resolve(&self, handle: &str) -> Result<String, CredentialResolutionError> {
        let consumer = SubcConsumer::connect(&self.connection_file, ConsumerOptions::default())
            .await
            .map_err(|_| CredentialResolutionError)?;
        let body = serde_json::to_vec(&json!({
            "method": "credential.get",
            "params": { "handle": handle },
        }))
        .map_err(|_| CredentialResolutionError)?;
        let identity = BindIdentity::new(
            "mcp-stdio-adapter".to_string(),
            "credential-resolution".to_string(),
        );
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: CLAUSTRUM_MODULE_ID.to_string(),
                },
                identity,
                body,
                CallOptions::default(),
            )
            .await
            .map_err(|_| CredentialResolutionError)?;
        consumer.close().await;

        let parsed: Value =
            serde_json::from_slice(&reply).map_err(|_| CredentialResolutionError)?;
        parsed
            .get("payload")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or(CredentialResolutionError)
    }
}

/// The resolver deliberately reveals neither the handle nor the secret value.
#[derive(Debug, Clone, Copy)]
pub struct CredentialResolutionError;

/// Internal timing controls. Production construction uses the settled constants;
/// tests inject short durations without introducing an operator-facing config knob.
#[derive(Debug, Clone)]
pub struct LifecycleSettings {
    pub spawn_initialize_budget: Duration,
    pub spawn_attempt_budget: u64,
    pub spawn_retry_cooldown: Duration,
    pub eviction_grace: Duration,
    pub idle_ttl_override: Option<Duration>,
}

impl Default for LifecycleSettings {
    fn default() -> Self {
        Self {
            spawn_initialize_budget: Duration::from_millis(SPAWN_INITIALIZE_BUDGET_MS),
            spawn_attempt_budget: SPAWN_ATTEMPT_BUDGET,
            spawn_retry_cooldown: Duration::from_millis(SPAWN_RETRY_COOLDOWN_MS),
            eviction_grace: Duration::from_millis(EVICTION_GRACE_MS),
            idle_ttl_override: None,
        }
    }
}

pub struct AdapterHandler {
    metrics: Arc<HealthMetrics>,
    registry: RwLock<BTreeMap<String, Arc<ConfiguredServer>>>,
    registry_ready: AtomicBool,
    server_entry_routes: Mutex<HashSet<RouteHandle>>,
    connector_routes: Mutex<HashSet<RouteHandle>>,
    watching: connectors::Watching,
    changes: Changes,
    updating: AsyncMutex<()>,
    lifecycle: Arc<ChildLifecycle>,
    user_settings: Option<UserSettings>,
    config_state: Mutex<Option<&'static str>>,
}

struct ConfiguredServer {
    config: ServerConfig,
    accepting: Arc<AsyncRwLock<bool>>,
}

impl ConfiguredServer {
    fn new(config: ServerConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            accepting: Arc::new(AsyncRwLock::new(true)),
        })
    }
}

impl AdapterHandler {
    pub fn new(registry: ServerRegistry) -> Self {
        Self::with_resolver(
            registry,
            Arc::new(RejectingCredentialResolver),
            LifecycleSettings::default(),
        )
    }

    pub fn with_resolver(
        registry: ServerRegistry,
        resolver: Arc<dyn CredentialResolver>,
        settings: LifecycleSettings,
    ) -> Self {
        let data_dir = PathBuf::from(cortexkit_store_types::resolve_data_home())
            .join("cortexkit")
            .join(settings::MODULE_ID);
        Self::with_resolver_in_data_dir(registry, resolver, settings, data_dir)
    }

    #[doc(hidden)]
    pub fn with_resolver_in_data_dir(
        registry: ServerRegistry,
        resolver: Arc<dyn CredentialResolver>,
        settings: LifecycleSettings,
        data_dir: PathBuf,
    ) -> Self {
        let metrics = Arc::new(HealthMetrics::default());
        let changes = Changes::new();
        Self {
            metrics: Arc::clone(&metrics),
            registry: RwLock::new(
                registry
                    .servers()
                    .iter()
                    .map(|(name, config)| (name.clone(), ConfiguredServer::new(config.clone())))
                    .collect(),
            ),
            registry_ready: AtomicBool::new(true),
            server_entry_routes: Mutex::new(HashSet::new()),
            connector_routes: Mutex::new(HashSet::new()),
            watching: connectors::Watching::new(),
            changes: changes.clone(),
            updating: AsyncMutex::new(()),
            lifecycle: Arc::new(ChildLifecycle::new(
                metrics, resolver, settings, data_dir, changes,
            )),
            user_settings: None,
            config_state: Mutex::new(None),
        }
    }

    /// Use another description of this computer for limited Access. Call it
    /// before the handler serves anything.
    #[doc(hidden)]
    pub fn with_sandbox_host(mut self, host: SandboxHost) -> Self {
        let confinement = Arc::new(Confinement::new(host, self.changes.clone()));
        self.lifecycle_mut().confinement = confinement;
        self
    }

    /// Keep servers with limited Access from reading the daemon's connection
    /// file, wherever the daemon put it. Call it before the handler serves
    /// anything.
    pub fn protecting_connection_file(mut self, path: PathBuf) -> Self {
        Arc::get_mut(&mut self.lifecycle_mut().confinement)
            .expect("the handler has not started serving")
            .protect_connection_file(path);
        self
    }

    fn lifecycle_mut(&mut self) -> &mut ChildLifecycle {
        Arc::get_mut(&mut self.lifecycle).expect("the handler has not started serving")
    }

    /// The Access choices in the order they are offered, and why each one that
    /// can't be used on this computer can't be. The first call may run short
    /// checks; later calls return the remembered result until a real start
    /// disagrees with it.
    pub async fn access_choices(&self) -> Vec<AccessChoice> {
        self.lifecycle.confinement.access_choices().await
    }

    pub fn managed(user_settings: UserSettings, resolver: Arc<dyn CredentialResolver>) -> Self {
        let data_dir = user_settings.data_dir().to_path_buf();
        let mut handler = Self::with_resolver_in_data_dir(
            ServerRegistry::default(),
            resolver,
            LifecycleSettings::default(),
            data_dir,
        );
        handler.user_settings = Some(user_settings);
        handler.registry_ready = AtomicBool::new(false);
        handler
    }

    async fn apply_registry(&self, next: ServerRegistry) {
        let _update = self.updating.lock().await;
        let before = self.registry.read().expect("server registry lock").clone();
        let changed: Vec<_> = before
            .iter()
            .filter(|(name, old)| next.servers().get(*name) != Some(&old.config))
            .collect();
        let mut old_admissions = Vec::with_capacity(changed.len());
        for (_, server) in &changed {
            old_admissions.push(server.accepting.write().await);
        }

        // Keep routes to unchanged servers independent of restarting children.
        // Routes waiting on a retired entry retry admission against the new map.
        let mut restarts = tokio::task::JoinSet::new();
        for (name, _) in changed {
            let lifecycle = Arc::clone(&self.lifecycle);
            let name = name.clone();
            let config = next
                .servers()
                .get(&name)
                .filter(|config| !config.disabled)
                .cloned();
            restarts.spawn(async move { lifecycle.reconfigure(&name, config).await });
        }
        while let Some(result) = restarts.join_next().await {
            if let Err(error) = result {
                tracing::error!(%error, "MCP child reconfiguration task failed");
            }
        }
        let map = next
            .servers()
            .iter()
            .map(|(name, config)| {
                let server = before
                    .get(name)
                    .filter(|server| &server.config == config)
                    .cloned()
                    .unwrap_or_else(|| ConfiguredServer::new(config.clone()));
                (name.clone(), server)
            })
            .collect();
        *self.registry.write().expect("server registry lock") = map;
        for mut admission in old_admissions {
            *admission = false;
        }
        self.registry_ready.store(true, Ordering::Release);
        self.changes.note();
    }

    pub fn metrics(&self) -> &Arc<HealthMetrics> {
        &self.metrics
    }

    /// Processes one route envelope without requiring a daemon RequestCtx. This keeps
    /// real-child lifecycle tests focused on the adapter boundary rather than the daemon.
    pub async fn route_outcome(&self, body: &[u8]) -> HandlerOutcome {
        self.route_outcome_with_cancellation(body, CancellationToken::new())
            .await
    }

    /// Processes one route envelope like [`Self::route_outcome`], ending any in-progress
    /// child wait early when the cancellation token fires (daemon CANCEL or route teardown).
    pub async fn route_outcome_with_cancellation(
        &self,
        body: &[u8],
        cancel: CancellationToken,
    ) -> HandlerOutcome {
        self.dispatch_route(None, body, cancel).await
    }

    async fn dispatch_route(
        &self,
        route: Option<RouteHandle>,
        body: &[u8],
        cancel: CancellationToken,
    ) -> HandlerOutcome {
        // A route can reach the handler before the SDK has delivered settings.
        // Never mistake the startup placeholder for an applied, empty registry.
        if !self.registry_ready.load(Ordering::Acquire) {
            return AdapterRefusal::with_detail(MODULE_WARMING, SETTINGS_WARMING, json!({}))
                .into_handler_outcome();
        }
        let value = match parse_route_json(body) {
            Ok(value) => value,
            Err(error) => return error.into_handler_outcome(),
        };
        match value.get("op").and_then(Value::as_str) {
            Some("mcp.server_entry") => return self.server_entry(route, &value),
            Some("mcp.server_list") => return self.server_list(route, &value),
            _ => {}
        }
        if connectors::operation(&value) == Some(CONNECTORS_LIST) {
            return self.connectors_list(route, &value).await;
        }
        let request = match parse_envelope(&value) {
            Ok(request) => request,
            Err(error) => return error.into_handler_outcome(),
        };
        let server;
        let _admission;
        loop {
            let next = self
                .registry
                .read()
                .expect("server registry lock")
                .get(&request.server)
                .cloned();
            let Some(next) = next else {
                return AdapterRefusal::with_detail(
                    "server_unknown",
                    "MCP server is not configured",
                    json!({}),
                )
                .into_handler_outcome();
            };
            let admission = tokio::select! {
                guard = Arc::clone(&next.accepting).read_owned() => guard,
                () = cancel.cancelled() => return LifecycleError::ChildUnresponsive.into_handler_outcome(),
            };
            if *admission {
                // Use this entry through the cache read/write and every child attempt.
                server = next;
                _admission = admission;
                break;
            }
        }
        // Compare against the admitted entry while still holding its admission guard.
        // A settings change must take that guard's write side before it can stop,
        // restart or replace this server's child, and the guard is held until the
        // reply. So the entry checked here is the entry this request runs under, and
        // any live child it reaches was started from that same entry.
        if let Some(expected) = &request.expect_digest {
            if server_entry::server_digest(&server.config) != *expected {
                return AdapterRefusal::with_detail(
                    "server_changed",
                    "MCP server entry changed since it was reviewed",
                    json!({ "server": request.server }),
                )
                .into_handler_outcome();
            }
        }
        let config = &server.config;
        if config.disabled {
            return AdapterRefusal::with_detail(
                "server_disabled",
                "MCP server is disabled",
                json!({}),
            )
            .into_handler_outcome();
        }

        // Pagination cursors select different results. Keep their captures separate
        // so following nextCursor cannot return an earlier page indefinitely.
        let cache_key = (
            request.server.clone(),
            request
                .payload
                .pointer("/params/cursor")
                .map(Value::to_string),
        );
        if request.op == Operation::ToolsList && config.cache_tools_list {
            if let Some(cached) = self.lifecycle.cached_tools(&cache_key) {
                self.metrics
                    .cache_served_total
                    .fetch_add(1, Ordering::Relaxed);
                return success_outcome(
                    "cache",
                    cached.observed_at_ms,
                    cached.kind,
                    cached.payload,
                    None,
                );
            }
        }

        let _flight = FlightGuard::new(Arc::clone(&self.metrics));
        match self
            .lifecycle
            .forward(
                &request.server,
                config.clone(),
                request.op,
                request.payload,
                &cancel,
            )
            .await
        {
            Ok(forwarded) => {
                // Only a JSON-RPC result is cached. A server's error answer is served
                // once and never replayed, so the next request asks the server again.
                if request.op == Operation::ToolsList && forwarded.kind == PayloadKind::Result {
                    self.lifecycle.cache_tools(
                        cache_key,
                        CachedTools {
                            kind: forwarded.kind,
                            payload: forwarded.payload.clone(),
                            observed_at_ms: forwarded.observed_at_ms,
                        },
                    );
                }
                success_outcome(
                    "live",
                    forwarded.observed_at_ms,
                    forwarded.kind,
                    forwarded.payload,
                    forwarded.spawn_elapsed_ms,
                )
            }
            Err(error) => error.into_handler_outcome(),
        }
    }
}

#[async_trait]
impl ModuleHandler for AdapterHandler {
    async fn on_bind(&self, request: &RouteBindRequest) -> BindDecision {
        // The SDK automatically retries a warming refusal at route.open.
        if self.registry_ready.load(Ordering::Acquire) {
            if matches!(&request.principal, Some(Principal::Reserved { module_id }) if module_id == "plexus")
            {
                self.server_entry_routes
                    .lock()
                    .expect("server entry routes lock")
                    .insert(request.handle);
            }
            if connectors::admits(request) {
                self.connector_routes
                    .lock()
                    .expect("connector routes lock")
                    .insert(request.handle);
            }
            BindDecision::accept()
        } else {
            BindDecision::reject(MODULE_WARMING, SETTINGS_WARMING)
        }
    }

    fn request_pools(&self) -> RequestPools {
        connectors::request_pools()
    }

    async fn on_draining(&self, _: RouteCloseReason, _: SystemTime) {
        // The daemon waits for open requests, and a watch never ends by itself.
        self.watching.end_all();
    }

    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        if let Some(request) = connectors::watch_request(&body) {
            return self.serve_connectors_watch(&ctx, &request).await;
        }
        self.dispatch_route(Some(ctx.route_handle()), &body, ctx.cancellation_token())
            .await
    }

    async fn on_route_gone(&self, handle: &RouteHandle) {
        self.server_entry_routes
            .lock()
            .expect("server entry routes lock")
            .remove(handle);
        self.connector_routes
            .lock()
            .expect("connector routes lock")
            .remove(handle);
    }

    async fn health(&self) -> HealthReport {
        // The flight bookkeeping lock covers only timestamp insert/remove/snapshot.
        // No child-state lock or subprocess work can delay this health lane.
        let mut metrics = self.metrics.snapshot();
        if let Some(settings) = &self.user_settings {
            metrics["settings"] = json!({
                "state": *self.config_state.lock().expect("config state lock"),
                "user_file": settings.path,
                "migration_notice": settings.migration_notice(),
            });
        }
        // Checking can take seconds, so the first report only starts it.
        let confinement = &self.lifecycle.confinement;
        let choices = confinement.known_access_choices();
        if choices.is_none() {
            drop(confinement.probe_in_background());
        }
        metrics["access_choices"] = json!(choices);
        HealthReport {
            status: HealthStatus::Ok,
            detail: Some("stdio MCP child lifecycle metrics".to_string()),
            metrics: Some(metrics),
            summary: None,
        }
    }

    fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        self.user_settings
            .as_ref()
            .map(|settings| settings::declaration(&settings.path))
    }

    async fn on_hello_ack(&self, _: &ModuleHelloAckBody) {
        self.watching.allow();
        // The SDK sends config.declare only after this authenticated callback.
        if let Some(settings) = &self.user_settings {
            settings.convert_legacy_file();
        }
    }

    async fn config_review(&self, request: ConfigReviewRequest) -> ConfigReviewReply {
        settings::review(request)
    }

    async fn config_apply(&self, view: ConfigView) -> Result<(), Vec<String>> {
        let approved = settings::registry_from_view(&view)?;
        if let Some(settings) = &self.user_settings {
            let legacy = settings.registry_after_migration_failure(&view)?;
            let in_effect = legacy.is_some();
            self.apply_registry(legacy.unwrap_or(approved)).await;
            settings.set_legacy_in_effect(in_effect);
        } else {
            self.apply_registry(approved).await;
        }
        Ok(())
    }

    async fn config_files(&self) {
        if let Some(settings) = &self.user_settings {
            match settings.unprotected_registry() {
                Ok((registry, legacy_in_effect)) => {
                    self.apply_registry(registry).await;
                    settings.set_legacy_in_effect(legacy_in_effect);
                    *self.config_state.lock().expect("config state lock") = Some("unprotected");
                }
                Err(error) => {
                    tracing::warn!(%error, "could not load unprotected MCP adapter settings")
                }
            }
        }
    }

    async fn on_config_state(&self, state: ConfigState) {
        *self.config_state.lock().expect("config state lock") = Some(state.as_str());
    }
}

struct ChildLifecycle {
    metrics: Arc<HealthMetrics>,
    resolver: Arc<dyn CredentialResolver>,
    settings: LifecycleSettings,
    data_dir: PathBuf,
    confinement: Arc<Confinement>,
    changes: Changes,
    statuses: ServerStatuses,
    slots: Mutex<BTreeMap<String, Arc<ServerSlot>>>,
    cached_tools: Mutex<BTreeMap<(String, Option<String>), CachedTools>>,
    capacity: Arc<Semaphore>,
    capacity_gate: AsyncMutex<()>,
}

impl ChildLifecycle {
    fn new(
        metrics: Arc<HealthMetrics>,
        resolver: Arc<dyn CredentialResolver>,
        settings: LifecycleSettings,
        data_dir: PathBuf,
        changes: Changes,
    ) -> Self {
        Self {
            metrics,
            resolver,
            settings,
            data_dir,
            confinement: Arc::new(Confinement::new(SandboxHost::current(), changes.clone())),
            changes: changes.clone(),
            statuses: ServerStatuses::new(changes),
            slots: Mutex::new(BTreeMap::new()),
            cached_tools: Mutex::new(BTreeMap::new()),
            capacity: Arc::new(Semaphore::new(DEFAULT_MAX_CHILDREN as usize)),
            capacity_gate: AsyncMutex::new(()),
        }
    }

    fn slot(&self, server: &str) -> Arc<ServerSlot> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            slots
                .entry(server.to_string())
                .or_insert_with(|| Arc::new(ServerSlot::new(server))),
        )
    }

    fn cached_tools(&self, key: &(String, Option<String>)) -> Option<CachedTools> {
        self.cached_tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .cloned()
    }

    fn cache_tools(&self, key: (String, Option<String>), cached: CachedTools) {
        self.cached_tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, cached);
        // A server's row counts the tools its cached list describes.
        self.changes.note();
    }

    async fn reconfigure(self: &Arc<Self>, server: &str, replacement: Option<ServerConfig>) {
        self.cached_tools
            .lock()
            .expect("tools cache lock")
            .retain(|(name, _), _| name != server);
        let slot = self.slots.lock().expect("server slots lock").remove(server);
        // How an earlier start went says nothing about the new entry.
        self.statuses.set(server, ServerStatus::Idle);
        let Some(slot) = slot else { return };
        let mut state = slot.state.lock().await;
        if let Some(timer) = state.eviction_timer.take() {
            timer.abort();
        }
        let ended = state.session.take();
        self.statuses.set(server, ServerStatus::Idle);
        let Some(mut session) = ended else {
            return;
        };
        let was_live =
            session.initialized_at.is_some() && matches!(session.child.try_wait(), Ok(None));
        let reserved = self.terminate_session(session).await;
        drop(state);
        let Some((config, permit)) = replacement.zip(reserved).filter(|_| was_live) else {
            return;
        };

        // Keep the old child's permit for its replacement; updating a live
        // server must not evict a different server to make room.
        let slot = self.slot(server);
        let mut state = slot.state.lock().await;
        let deadline = Instant::now() + Duration::from_millis(config.deadline_ms);
        if self
            .ensure_child(server, &config, &mut state, deadline, Some(permit))
            .await
            .is_ok()
        {
            let ttl = self
                .settings
                .idle_ttl_override
                .unwrap_or_else(|| Duration::from_millis(config.idle_ttl_ms));
            state
                .session
                .as_mut()
                .expect("initialized session")
                .last_idle = Instant::now();
            self.schedule_idle_eviction(Arc::clone(&slot), &mut state, ttl);
        } else {
            tracing::warn!(
                server,
                "MCP child could not restart with the applied settings"
            );
        }
    }

    async fn forward(
        self: &Arc<Self>,
        server: &str,
        config: ServerConfig,
        operation: Operation,
        payload: Value,
        cancel: &CancellationToken,
    ) -> Result<ForwardedResponse, LifecycleError> {
        let deadline = Instant::now() + Duration::from_millis(config.deadline_ms);
        let attempts = if operation == Operation::ToolsList {
            2
        } else {
            1
        };
        for attempt in 0..attempts {
            match self
                .forward_once(server, &config, payload.clone(), cancel, deadline)
                .await
            {
                // A cancelled caller is gone for good: respawning a child for a
                // retry nobody waits on would only churn processes.
                Err(LifecycleError::CallOutcomeUnknown)
                    if attempt + 1 < attempts && !cancel.is_cancelled() =>
                {
                    continue
                }
                Err(LifecycleError::CallOutcomeUnknown) if operation == Operation::ToolsList => {
                    return Err(LifecycleError::ChildUnresponsive);
                }
                result => return result,
            }
        }
        unreachable!("the retry loop always returns its final attempt")
    }

    async fn forward_once(
        self: &Arc<Self>,
        server: &str,
        config: &ServerConfig,
        payload: Value,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Result<ForwardedResponse, LifecycleError> {
        let slot = self.slot(server);
        let mut state = tokio::select! {
            state = tokio::time::timeout_at(TokioInstant::from_std(deadline), slot.state.lock()) =>
                state.map_err(|_| LifecycleError::ChildUnresponsive)?,
            () = cancel.cancelled() => return Err(LifecycleError::ChildUnresponsive),
        };
        let spawned_at = self
            .ensure_child(server, config, &mut state, deadline, None)
            .await?;
        // Capture the handshake cost before writing the tool request. Vendor
        // execution latency must not be attributed to the adapter's cold start.
        let spawn_elapsed_ms = spawned_at.map(elapsed_since);
        if Instant::now() >= deadline || cancel.is_cancelled() {
            self.remove_session(&mut state).await;
            return Err(LifecycleError::ChildUnresponsive);
        }
        let session = state
            .session
            .as_mut()
            .expect("successful ensure_child installs a session");
        let child_id = session.next_id;
        session.next_id = session.next_id.saturating_add(1);
        let request = child_request(payload, child_id);
        if write_json_line(session.stdin.as_mut(), &request)
            .await
            .is_err()
        {
            self.record_child_exit(&mut state);
            self.remove_session(&mut state).await;
            return Err(LifecycleError::CallOutcomeUnknown);
        }

        // The per-server lane is held for the whole wait, so the read must be
        // bounded: a child that accepts the request and never replies would
        // otherwise block every later call to this server. Discovery's one
        // crash retry shares this deadline; a timeout never buys a new budget.
        // Cancellation and deadline expiry both abandon and tear down the child,
        // so a late reply cannot be consumed by a subsequent call.
        let read = tokio::time::timeout_at(
            TokioInstant::from_std(deadline),
            read_response(session, child_id, config.frame_ceiling_bytes),
        );
        let response = match tokio::select! {
            result = read => result.unwrap_or(Err(FrameReadError::TimedOut)),
            () = cancel.cancelled() => Err(FrameReadError::TimedOut),
        } {
            Ok(response) => response,
            Err(FrameReadError::Framing { observed_bytes }) => {
                self.remove_session(&mut state).await;
                return Err(LifecycleError::ChildFraming {
                    observed_bytes,
                    ceiling_bytes: config.frame_ceiling_bytes,
                });
            }
            Err(FrameReadError::TimedOut) => {
                self.remove_session(&mut state).await;
                return Err(LifecycleError::ChildUnresponsive);
            }
            Err(FrameReadError::Closed | FrameReadError::Io) => {
                self.record_child_exit(&mut state);
                self.remove_session(&mut state).await;
                return Err(LifecycleError::CallOutcomeUnknown);
            }
        };
        let Some((kind, payload)) = child_payload(response) else {
            self.remove_session(&mut state).await;
            return Err(LifecycleError::ChildFraming {
                observed_bytes: 0,
                ceiling_bytes: config.frame_ceiling_bytes,
            });
        };
        session.last_idle = Instant::now();
        let ttl = self
            .settings
            .idle_ttl_override
            .unwrap_or_else(|| Duration::from_millis(config.idle_ttl_ms));
        self.schedule_idle_eviction(Arc::clone(&slot), &mut state, ttl);

        Ok(ForwardedResponse {
            kind,
            payload,
            observed_at_ms: epoch_millis(),
            spawn_elapsed_ms,
        })
    }

    async fn ensure_child(
        self: &Arc<Self>,
        server: &str,
        config: &ServerConfig,
        state: &mut SlotState,
        deadline: Instant,
        reserved: Option<OwnedSemaphorePermit>,
    ) -> Result<Option<Instant>, LifecycleError> {
        if let Some(initialized_at) = state.idle_exit.take() {
            self.record_exit(state, initialized_at);
        }
        if let Some(session) = state.session.as_mut() {
            match session.child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    self.record_child_exit(state);
                    self.remove_session(state).await;
                }
                Ok(None) if session.initialized_at.is_some() => {
                    if session.initialized_at.unwrap().elapsed()
                        >= Duration::from_millis(CHILD_EARLY_EXIT_MS)
                    {
                        state.consecutive_failures = 0;
                        state.last_failure_cause = None;
                    }
                    return Ok(None);
                }
                // An aborted initialization retains its child and capacity slot
                // until a subsequent call can tear it down and reap it.
                Ok(None) => self.remove_session(state).await,
            }
        }

        let now = Instant::now();
        if let Some(until) = state.cooldown_until {
            if until > now {
                return Err(LifecycleError::SpawnFailed {
                    cause: state.last_failure_cause.unwrap_or(SpawnFailureCause::Exec),
                    code: state.last_failure_code,
                    retry_after_ms: remaining_ms(until),
                    env_var: None,
                });
            }
            state.cooldown_until = None;
        }

        let start = self.statuses.begin_start(server);
        let started = self
            .start_child(server, config, state, deadline, reserved)
            .await;
        match &started {
            Ok(_) => start.end(ServerStatus::Running),
            // No start was tried, so what was known still holds.
            Err(LifecycleError::ChildCapacity) => drop(start),
            Err(_) => start.end(
                state
                    .last_failure_cause
                    .map_or(ServerStatus::Idle, ServerStatus::Failed),
            ),
        }
        started.map(Some)
    }

    async fn start_child(
        self: &Arc<Self>,
        server: &str,
        config: &ServerConfig,
        state: &mut SlotState,
        deadline: Instant,
        reserved: Option<OwnedSemaphorePermit>,
    ) -> Result<Instant, LifecycleError> {
        let preparation = match access::prepare(server, config, &self.data_dir) {
            Ok(preparation) => preparation,
            Err(refusal) => {
                let (cause, code) = match refusal {
                    StartRefusal::CwdOutsideFolders => (SpawnFailureCause::CwdOutsideFolders, None),
                    StartRefusal::AccessUnavailable => (
                        SpawnFailureCause::AccessUnavailable,
                        Some("windows_runs_as_you"),
                    ),
                    StartRefusal::SandboxFailed => (
                        SpawnFailureCause::SandboxFailed,
                        Some("temporary_folder_unusable"),
                    ),
                };
                return Err(self.refuse_start(server, state, cause, code));
            }
        };
        let StartPreparation {
            working_folder,
            confined,
        } = preparation;
        let confined = match confined {
            None => None,
            // Limited Access has no other way to start: without the launcher
            // the program must not run at all.
            Some(folders) => match self.confinement.launcher() {
                Some(launcher) => Some((folders, launcher)),
                None => {
                    return Err(self.refuse_start(
                        server,
                        state,
                        SpawnFailureCause::LauncherMissing,
                        None,
                    ))
                }
            },
        };

        let capacity = match reserved {
            Some(permit) => permit,
            None => self.reserve_capacity().await?,
        };
        #[cfg_attr(windows, allow(unused_mut))]
        let mut child_env = match tokio::time::timeout_at(
            TokioInstant::from_std(deadline),
            self.construct_environment(config),
        )
        .await
        {
            Ok(Ok(environment)) => environment,
            result => {
                let variable = result.ok().and_then(Result::err);
                let retry_after_ms =
                    self.record_failed_attempt(state, SpawnFailureCause::CredentialResolution);
                return Err(LifecycleError::SpawnFailed {
                    cause: SpawnFailureCause::CredentialResolution,
                    code: None,
                    retry_after_ms,
                    env_var: variable,
                });
            }
        };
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
                let started = self
                    .start_confined(
                        config,
                        folders,
                        launcher,
                        &mut child_env,
                        working_folder.as_deref(),
                        deadline,
                    )
                    .await;
                self.confinement.note_start(
                    config.access,
                    started.as_ref().map(drop).map_err(|why| *why),
                );
                started
            }
            // Preparation already refused limited Access here.
            #[cfg(windows)]
            Some(_) => Err(Refusal::AccessUnavailable("windows_runs_as_you")),
        };
        let (mut child, tree) = match started {
            Ok(child) => child,
            Err(refusal) => {
                let (cause, code) = SpawnFailureCause::for_refusal(refusal);
                return Err(self.refuse_start(server, state, cause, code));
            }
        };
        self.metrics.spawns_total.fetch_add(1, Ordering::Relaxed);
        self.metrics.children_live.fetch_add(1, Ordering::Relaxed);
        let stdin = child.stdin.take().expect("piped stdin is present");
        let stdout = child.stdout.take().expect("piped stdout is present");
        state.session = Some(ChildSession {
            child,
            tree,
            _capacity: capacity,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            next_id: 1,
            last_idle: Instant::now(),
            initialized_at: None,
        });

        if let Err(error) = initialize_child(
            state.session.as_mut().expect("spawn installed the child"),
            config.frame_ceiling_bytes,
            self.settings
                .spawn_initialize_budget
                .min(deadline.saturating_duration_since(Instant::now())),
        )
        .await
        {
            // A launcher that dies without naming a reason looks like a server
            // that ended at once, except for the exit code it reserves.
            let launcher_gave_up = confined.is_some()
                && matches!(error, FrameReadError::Closed | FrameReadError::Io)
                && ended_with(
                    &mut state.session.as_mut().expect("child is installed").child,
                    confinement::LAUNCHER_FAILED_EXIT_CODE,
                )
                .await;
            self.remove_session(state).await;
            if launcher_gave_up {
                return Err(self.refuse_start(
                    server,
                    state,
                    SpawnFailureCause::SandboxFailed,
                    Some("launcher_gave_no_reason"),
                ));
            }
            let _ = self.record_failed_attempt(state, SpawnFailureCause::InitializeTimeout);
            return Err(LifecycleError::InitializeFailed);
        }

        // An initialize-then-exit loop must not reset its own failure streak.
        // Reset that streak only after the child survives the early-exit window.
        if !matches!(state.last_failure_cause, Some(SpawnFailureCause::EarlyExit)) {
            state.consecutive_failures = 0;
            state.last_failure_cause = None;
        }
        state.cooldown_until = None;
        state.session.as_mut().unwrap().initialized_at = Some(Instant::now());
        Ok(spawn_started)
    }

    /// Start a server with limited Access through the launcher. There is no
    /// other path: every failure here means that nothing runs.
    #[cfg(unix)]
    async fn start_confined(
        &self,
        config: &ServerConfig,
        folders: &access::ConfinedFolders,
        launcher: &Path,
        environment: &mut BTreeMap<OsString, OsString>,
        working_folder: Option<&Path>,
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

    /// Record a start that didn't happen. The log names only fixed codes: a
    /// profile, command line or environment can hold private paths or secrets.
    fn refuse_start(
        &self,
        server: &str,
        state: &mut SlotState,
        cause: SpawnFailureCause,
        code: Option<&'static str>,
    ) -> LifecycleError {
        let retry_after_ms = self.record_failed_attempt(state, cause);
        state.last_failure_code = code;
        if cause.is_start_refusal() {
            tracing::warn!(
                server,
                cause = cause.as_str(),
                code,
                "MCP server was not started"
            );
        }
        LifecycleError::SpawnFailed {
            cause,
            code,
            retry_after_ms,
            env_var: None,
        }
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

    fn record_failed_attempt(&self, state: &mut SlotState, cause: SpawnFailureCause) -> u64 {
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

    fn record_child_exit(&self, state: &mut SlotState) {
        let Some(initialized_at) = state
            .session
            .as_ref()
            .and_then(|session| session.initialized_at)
        else {
            return;
        };
        self.record_exit(state, initialized_at);
    }

    fn record_exit(&self, state: &mut SlotState, initialized_at: Instant) {
        if ended_early(initialized_at) {
            self.record_failed_attempt(state, SpawnFailureCause::EarlyExit);
            self.statuses.set(
                &state.server,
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

    /// The child ended by itself while no call used it. The next start decides
    /// whether this counts against the attempt budget, as it does for an exit
    /// that nothing noticed until then.
    async fn note_idle_exit(&self, state: &mut SlotState) {
        let Some(session) = state.session.take() else {
            return;
        };
        state.idle_exit = session.initialized_at;
        self.statuses.set(
            &state.server,
            if session.initialized_at.is_some_and(ended_early) {
                ServerStatus::Failed(SpawnFailureCause::EarlyExit)
            } else {
                ServerStatus::Idle
            },
        );
        let _ = self.terminate_session(session).await;
    }

    async fn reserve_capacity(&self) -> Result<OwnedSemaphorePermit, LifecycleError> {
        // Serialize eviction with claiming its replacement slot. Never wait for
        // another server's state lock here: a locked lane is busy or initializing.
        let _reservation = self.capacity_gate.lock().await;
        if let Ok(permit) = Arc::clone(&self.capacity).try_acquire_owned() {
            return Ok(permit);
        }
        let slots: Vec<_> = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        let mut idle = Vec::new();
        for slot in slots {
            let last_idle = slot
                .state
                .try_lock()
                .ok()
                .and_then(|state| state.session.as_ref().map(|session| session.last_idle));
            if let Some(last_idle) = last_idle {
                idle.push((last_idle, slot));
            }
        }
        idle.sort_by_key(|(last_idle, _)| *last_idle);
        for (_, slot) in idle {
            if let Ok(mut state) = slot.state.try_lock() {
                if state.session.is_some() {
                    self.remove_session(&mut state).await;
                    self.metrics
                        .idle_evictions_total
                        .fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
        Arc::clone(&self.capacity)
            .try_acquire_owned()
            .map_err(|_| LifecycleError::ChildCapacity)
    }

    async fn remove_session(&self, state: &mut SlotState) {
        if let Some(session) = state.session.take() {
            self.statuses.child_ended(&state.server);
            let _ = self.terminate_session(session).await;
        }
    }

    async fn terminate_session(&self, mut session: ChildSession) -> Option<OwnedSemaphorePermit> {
        let metrics = Arc::clone(&self.metrics);
        let grace = self.settings.eviction_grace;
        // Teardown owns the capacity permit through reaping even if its caller
        // disappears during grace. Cancelling the join does not cancel cleanup.
        let cleanup = tokio::spawn(async move {
            session.stdin.take();
            let waited = timeout(grace, session.child.wait()).await;
            // A normally exiting parent can still leave helpers behind.
            session.tree.terminate();
            if !matches!(waited, Ok(Ok(_))) {
                let _ = session.child.start_kill();
                let _ = session.child.wait().await;
            }
            metrics.children_live.fetch_sub(1, Ordering::Relaxed);
            session._capacity
        });
        cleanup.await.ok()
    }

    /// Re-arms the slot's single eviction timer after a successful call. The
    /// timer task is spawned on first use and then kept: one sleeping task per
    /// server no matter how many calls complete, instead of one extra sleeper
    /// per call for the full TTL.
    fn schedule_idle_eviction(
        self: &Arc<Self>,
        slot: Arc<ServerSlot>,
        state: &mut SlotState,
        ttl: Duration,
    ) {
        state.eviction_ttl = ttl;
        if state.eviction_timer.is_none() {
            self.metrics
                .eviction_timers_live
                .fetch_add(1, Ordering::Relaxed);
            let guard = EvictionTimerGuard::new(Arc::clone(&self.metrics));
            let lifecycle = Arc::clone(self);
            let slot = Arc::clone(&slot);
            let task = tokio::spawn(async move {
                let _live = guard;
                run_idle_eviction_timer(lifecycle, slot).await;
            });
            state.eviction_timer = Some(task.abort_handle());
        }
        slot.eviction_wakeup.notify_one();
    }
}

/// The slot's long-lived eviction timer. Each iteration parks until either the
/// current session's idle deadline passes or a completed call re-arms the
/// deadline, so the task count stays at one per slot instead of growing with
/// call rate.
async fn run_idle_eviction_timer(lifecycle: Arc<ChildLifecycle>, slot: Arc<ServerSlot>) {
    loop {
        let wake_at = {
            let mut state = slot.state.lock().await;
            let exited = match state.session.as_mut() {
                Some(session) => exited_or_wake_on_exit(&mut session.child).await,
                None => false,
            };
            if exited {
                lifecycle.note_idle_exit(&mut state).await;
            }
            state
                .session
                .as_ref()
                .map(|session| session.last_idle + state.eviction_ttl)
        };
        let Some(wake_at) = wake_at else {
            // No live session: park until the next completed call re-arms.
            slot.eviction_wakeup.notified().await;
            continue;
        };
        tokio::select! {
            () = sleep_until(TokioInstant::from_std(wake_at)) => {
                let mut state = slot.state.lock().await;
                // Re-checking last_idle under the lock covers a call that
                // finished between the deadline passing and this wakeup.
                let eligible = state.session.as_ref().is_some_and(|session| {
                    session.last_idle.elapsed() >= state.eviction_ttl
                });
                if eligible {
                    lifecycle.remove_session(&mut state).await;
                    lifecycle
                        .metrics
                        .idle_evictions_total
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            // A call completed: recompute the deadline from the fresh last_idle.
            () = slot.eviction_wakeup.notified() => {}
            // The child may have ended.
            () = next_wake() => {}
        }
    }
}

/// Whether `child` ended. If it didn't, its end wakes the calling task.
///
/// The wait is polled once and dropped, so the child can stay behind its lock
/// while the task sleeps. The child itself remembers which task to wake. If that
/// ever stopped being true, an exit would go unnoticed until the idle deadline.
async fn exited_or_wake_on_exit(child: &mut Child) -> bool {
    let mut wait = std::pin::pin!(child.wait());
    poll_fn(|context| Poll::Ready(wait.as_mut().poll(context).is_ready())).await
}

/// Completes when the calling task is polled again, whatever woke it.
async fn next_wake() {
    let mut waited = false;
    poll_fn(|_| {
        if std::mem::replace(&mut waited, true) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await
}

fn ended_early(initialized_at: Instant) -> bool {
    initialized_at.elapsed() < Duration::from_millis(CHILD_EARLY_EXIT_MS)
}

/// Keeps the live-timer metric honest if the timer task is ever aborted (for
/// example by runtime shutdown).
struct EvictionTimerGuard {
    metrics: Arc<HealthMetrics>,
}

impl EvictionTimerGuard {
    fn new(metrics: Arc<HealthMetrics>) -> Self {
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

struct ServerSlot {
    state: AsyncMutex<SlotState>,
    eviction_wakeup: Notify,
}

impl ServerSlot {
    fn new(server: &str) -> Self {
        Self {
            state: AsyncMutex::new(SlotState {
                server: server.to_string(),
                ..SlotState::default()
            }),
            eviction_wakeup: Notify::new(),
        }
    }
}

#[derive(Default)]
struct SlotState {
    server: String,
    /// When the last child was initialized, if it ended by itself between calls.
    idle_exit: Option<Instant>,
    session: Option<ChildSession>,
    consecutive_failures: u64,
    cooldown_until: Option<Instant>,
    last_failure_cause: Option<SpawnFailureCause>,
    last_failure_code: Option<&'static str>,
    eviction_ttl: Duration,
    eviction_timer: Option<tokio::task::AbortHandle>,
}

struct ChildSession {
    child: Child,
    tree: ProcessTree,
    _capacity: OwnedSemaphorePermit,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    last_idle: Instant,
    initialized_at: Option<Instant>,
}

pub(crate) struct ProcessTree {
    #[cfg(unix)]
    group: rustix::process::Pid,
    #[cfg(windows)]
    job: subc_jobobject::JobObject,
}

impl ProcessTree {
    /// The process group a child was started to lead.
    #[cfg(unix)]
    pub(crate) fn led_by(child: &Child) -> Self {
        Self {
            group: rustix::process::Pid::from_raw(child.id().expect("new child has a pid") as i32)
                .expect("child pid is positive"),
        }
    }

    pub(crate) fn terminate(&self) {
        #[cfg(unix)]
        let _ = rustix::process::kill_process_group(self.group, rustix::process::Signal::KILL);
        #[cfg(windows)]
        let _ = self.job.terminate();
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// What every server gets, however it is started.
fn set_child_surroundings(
    command: &mut Command,
    environment: BTreeMap<OsString, OsString>,
    working_folder: Option<&Path>,
) {
    command
        .env_clear()
        .envs(environment)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(folder) = working_folder {
        command.current_dir(folder);
    }
}

#[cfg(unix)]
async fn spawn_contained(command: &mut Command) -> std::io::Result<(Child, ProcessTree)> {
    command.process_group(0);
    // Takes the lock that confined starts hold while their descriptors can be
    // inherited, so this child never receives them.
    let child = subc_os::child_spawn::tokio_spawn(command)?;
    let tree = ProcessTree::led_by(&child);
    Ok((child, tree))
}

#[cfg(windows)]
async fn spawn_contained(command: &mut Command) -> std::io::Result<(Child, ProcessTree)> {
    let job = subc_jobobject::JobObject::new()?;
    subc_jobobject::suspend_on_create_async(command);
    let mut child = command.spawn()?;
    let contained = job.assign(&child).and_then(|()| {
        subc_jobobject::resume_main_thread(child.id().expect("new child has a pid"))
    });
    if let Err(error) = contained {
        let _ = job.terminate();
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err(error);
    }
    Ok((child, ProcessTree { job }))
}

/// Whether a child that closed its output also exited with `code`. The two
/// happen together, so the wait only covers the gap between them.
async fn ended_with(child: &mut Child, code: i32) -> bool {
    matches!(
        timeout(Duration::from_millis(500), child.wait()).await,
        Ok(Ok(status)) if status.code() == Some(code)
    )
}

/// Which member of the server's JSON-RPC response the forwarded `payload` came from.
/// The success envelope names it as `payload_kind`, so a client never has to guess
/// from the payload's shape whether the server answered with a result or an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PayloadKind {
    Result,
    Error,
}

impl PayloadKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Result => "result",
            Self::Error => "error",
        }
    }
}

#[derive(Clone)]
struct CachedTools {
    /// Always `Result`: error answers are never cached.
    kind: PayloadKind,
    payload: Value,
    observed_at_ms: u64,
}

struct ForwardedResponse {
    kind: PayloadKind,
    payload: Value,
    observed_at_ms: u64,
    spawn_elapsed_ms: Option<u64>,
}

#[derive(Debug)]
enum LifecycleError {
    SpawnFailed {
        cause: SpawnFailureCause,
        /// What exactly refused the start, when that is known.
        code: Option<&'static str>,
        retry_after_ms: u64,
        env_var: Option<String>,
    },
    InitializeFailed,
    ChildFraming {
        observed_bytes: u64,
        ceiling_bytes: u64,
    },
    CallOutcomeUnknown,
    ChildUnresponsive,
    ChildCapacity,
}

impl LifecycleError {
    fn into_handler_outcome(self) -> HandlerOutcome {
        match self {
            Self::SpawnFailed {
                cause,
                code,
                retry_after_ms,
                env_var,
            } => {
                let mut detail = json!({
                    "cause": cause.as_str(),
                    "retry_after_ms": retry_after_ms,
                });
                if cause.is_start_refusal() {
                    detail["reason"] = Value::String(cause.as_str().to_string());
                }
                if let Some(code) = code {
                    detail["detail"] = Value::String(code.to_string());
                }
                if let Some(variable) = env_var {
                    detail["env_var"] = Value::String(variable);
                }
                AdapterRefusal::with_detail("spawn_failed", "MCP child spawn failed", detail)
                    .into_handler_outcome()
            }
            Self::InitializeFailed => AdapterRefusal::with_detail(
                "initialize_failed",
                "MCP child initialize failed",
                json!({}),
            )
            .into_handler_outcome(),
            Self::ChildFraming {
                observed_bytes,
                ceiling_bytes,
            } => AdapterRefusal::with_detail(
                "child_framing_error",
                "MCP child emitted an invalid or oversized frame",
                json!({
                    "observed_bytes": observed_bytes,
                    "ceiling_bytes": ceiling_bytes,
                }),
            )
            .into_handler_outcome(),
            Self::CallOutcomeUnknown => AdapterRefusal::with_detail(
                "call_outcome_unknown",
                "MCP child ended after the tool request was written",
                json!({}),
            )
            .into_handler_outcome(),
            Self::ChildUnresponsive => AdapterRefusal::with_detail(
                "child_unresponsive",
                "MCP child did not complete before the call was abandoned",
                json!({}),
            )
            .into_handler_outcome(),
            Self::ChildCapacity => AdapterRefusal::with_detail(
                "child_capacity",
                "all MCP child slots are busy",
                json!({}),
            )
            .into_handler_outcome(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpawnFailureCause {
    Exec,
    InitializeTimeout,
    CredentialResolution,
    EarlyExit,
    CwdOutsideFolders,
    AccessUnavailable,
    SandboxFailed,
    LauncherMissing,
}

impl SpawnFailureCause {
    fn as_str(self) -> &'static str {
        match self {
            Self::Exec => "exec",
            Self::InitializeTimeout => "initialize_timeout",
            Self::CredentialResolution => "credential_resolution",
            Self::EarlyExit => "early_exit",
            Self::CwdOutsideFolders => "cwd_outside_folders",
            Self::AccessUnavailable => "access_unavailable",
            Self::SandboxFailed => "sandbox_failed",
            Self::LauncherMissing => "launcher_missing",
        }
    }

    fn for_refusal(refusal: Refusal) -> (Self, Option<&'static str>) {
        match refusal {
            Refusal::AccessUnavailable(code) => (Self::AccessUnavailable, Some(code)),
            Refusal::SandboxFailed(code) => (Self::SandboxFailed, Some(code)),
            Refusal::ProgramFailed => (Self::Exec, None),
        }
    }

    fn is_start_refusal(self) -> bool {
        matches!(
            self,
            Self::CwdOutsideFolders
                | Self::AccessUnavailable
                | Self::SandboxFailed
                | Self::LauncherMissing
        )
    }
}

#[derive(Debug)]
enum FrameReadError {
    Framing { observed_bytes: u64 },
    Closed,
    TimedOut,
    Io,
}

async fn initialize_child(
    session: &mut ChildSession,
    ceiling_bytes: u64,
    budget: Duration,
) -> Result<(), FrameReadError> {
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "ck-mcp-stdio-adapter", "version": env!("CARGO_PKG_VERSION") },
        },
    });
    write_json_line(session.stdin.as_mut(), &initialize)
        .await
        .map_err(|_| FrameReadError::Io)?;
    let response = timeout(budget, read_response(session, 0, ceiling_bytes))
        .await
        .map_err(|_| FrameReadError::TimedOut)??;
    if !response.get("result").is_some_and(Value::is_object) || response.get("error").is_some() {
        return Err(FrameReadError::Framing { observed_bytes: 0 });
    }
    write_json_line(
        session.stdin.as_mut(),
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
    )
    .await
    .map_err(|_| FrameReadError::Io)
}

async fn write_json_line(stdin: Option<&mut ChildStdin>, value: &Value) -> std::io::Result<()> {
    let stdin = stdin
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "child stdin closed"))?;
    let mut bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    stdin.write_all(&bytes).await?;
    stdin.flush().await
}

async fn read_response(
    session: &mut ChildSession,
    expected_id: u64,
    ceiling_bytes: u64,
) -> Result<Value, FrameReadError> {
    loop {
        let frame = read_frame(&mut session.stdout, ceiling_bytes).await?;
        let parsed: Value =
            serde_json::from_slice(&frame).map_err(|_| FrameReadError::Framing {
                observed_bytes: frame.len() as u64,
            })?;
        // JSON-RPC requests and responses have independent id spaces. A server's
        // ping can reuse our call id without becoming the call's terminal reply.
        if let Some(method) = parsed.get("method") {
            if let Some(id) = parsed.get("id") {
                let reply = if method.as_str() == Some("ping") {
                    json!({"jsonrpc":"2.0", "id":id, "result":{}})
                } else {
                    json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601, "message":"client method not supported"}})
                };
                write_json_line(session.stdin.as_mut(), &reply)
                    .await
                    .map_err(|_| FrameReadError::Io)?;
            }
            continue;
        }
        if parsed.get("id").and_then(Value::as_u64) == Some(expected_id) {
            return Ok(parsed);
        }
    }
}

async fn read_frame(
    stdout: &mut BufReader<ChildStdout>,
    ceiling_bytes: u64,
) -> Result<Vec<u8>, FrameReadError> {
    let mut frame = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        match stdout.read(&mut byte).await {
            Ok(0) => return Err(FrameReadError::Closed),
            Ok(_) if byte[0] == b'\n' => return Ok(frame),
            Ok(_) => {
                frame.push(byte[0]);
                if frame.len() as u64 > ceiling_bytes {
                    return Err(FrameReadError::Framing {
                        observed_bytes: frame.len() as u64,
                    });
                }
            }
            Err(_) => return Err(FrameReadError::Io),
        }
    }
}

fn child_request(mut payload: Value, id: u64) -> Value {
    let object = payload
        .as_object_mut()
        .expect("validated route payload is an object");
    object.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    object.insert("id".to_string(), Value::from(id));
    payload
}

/// A response carrying `result` is a result, even if it also carries `error`.
fn child_payload(response: Value) -> Option<(PayloadKind, Value)> {
    response
        .get("result")
        .cloned()
        .map(|result| (PayloadKind::Result, result))
        .or_else(|| {
            response
                .get("error")
                .cloned()
                .map(|error| (PayloadKind::Error, error))
        })
}

struct FlightGuard {
    metrics: Arc<HealthMetrics>,
    id: u64,
}

impl FlightGuard {
    fn new(metrics: Arc<HealthMetrics>) -> Self {
        let id = metrics.next_flight_id.fetch_add(1, Ordering::Relaxed);
        metrics
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, Instant::now());
        Self { metrics, id }
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        self.metrics
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    ToolsList,
    ToolsCall,
}

#[derive(Debug)]
struct RouteRequest {
    server: String,
    op: Operation,
    payload: Value,
    /// The `server_digest` the caller reviewed. When present, the request runs only
    /// against an installed entry with exactly this digest.
    expect_digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EnvelopeError {
    InvalidJson,
    EnvelopeMustBeObject,
    UnsupportedOperation,
    MissingOrNonStringServer,
    NonObjectPayload,
    MethodMismatch,
    SpawnShapedField { field: String },
    InvalidExpectDigest,
}

impl EnvelopeError {
    fn into_handler_outcome(self) -> HandlerOutcome {
        let refusal = match self {
            Self::InvalidJson | Self::EnvelopeMustBeObject => {
                AdapterRefusal::new("invalid_envelope", "route envelope must be a JSON object")
            }
            Self::UnsupportedOperation => AdapterRefusal::new(
                "unsupported_op",
                "route envelope op must be tools/list or tools/call",
            ),
            Self::MissingOrNonStringServer => AdapterRefusal::new(
                "missing_server",
                "route envelope must include a string server",
            ),
            Self::NonObjectPayload => AdapterRefusal::new(
                "non_object_payload",
                "route envelope payload must be an object",
            ),
            Self::MethodMismatch => AdapterRefusal::new(
                "method_mismatch",
                "route envelope payload method must agree with op",
            ),
            Self::SpawnShapedField { field } => AdapterRefusal::new(
                "spawn_shaped_field",
                "route envelopes may not contain child spawn fields",
            )
            .with_field(field),
            Self::InvalidExpectDigest => AdapterRefusal::with_detail(
                "invalid_params",
                "expect_digest must be 64 lowercase hexadecimal characters",
                json!({ "field": "expect_digest" }),
            ),
        };
        refusal.into_handler_outcome()
    }
}

struct AdapterRefusal {
    code: &'static str,
    message: &'static str,
    detail: Value,
}

impl AdapterRefusal {
    fn new(reason: &str, message: &'static str) -> Self {
        Self {
            code: BAD_REQUEST,
            message,
            detail: json!({ "reason": reason }),
        }
    }

    fn with_detail(code: &'static str, message: &'static str, detail: Value) -> Self {
        Self {
            code,
            message,
            detail,
        }
    }

    fn with_field(mut self, field: String) -> Self {
        if let Value::Object(detail) = &mut self.detail {
            detail.insert("field".to_string(), Value::String(field));
        }
        self
    }

    fn into_handler_outcome(self) -> HandlerOutcome {
        HandlerOutcome::ErrorWithDetail {
            code: self.code.to_string(),
            message: self.message.to_string(),
            detail: self.detail,
        }
    }
}

fn success_outcome(
    served_from: &str,
    observed_at_ms: u64,
    kind: PayloadKind,
    payload: Value,
    spawn_started: Option<u64>,
) -> HandlerOutcome {
    let mut body = json!({
        "served_from": served_from,
        "observed_at_ms": observed_at_ms,
        "payload_kind": kind.as_str(),
        "payload": payload,
    });
    if let Some(spawn_elapsed_ms) = spawn_started {
        body["spawn_elapsed_ms"] = Value::from(spawn_elapsed_ms);
    }
    HandlerOutcome::Response(serde_json::to_vec(&body).expect("route response serializes"))
}

fn parse_route_json(body: &[u8]) -> Result<Value, EnvelopeError> {
    serde_json::from_slice(body).map_err(|_| EnvelopeError::InvalidJson)
}

fn parse_envelope(value: &Value) -> Result<RouteRequest, EnvelopeError> {
    let object = value
        .as_object()
        .ok_or(EnvelopeError::EnvelopeMustBeObject)?;
    let op = validate_operation(object)?;
    let server = validate_server(object)?;
    let payload = validate_payload(object, op)?;
    let expect_digest = validate_expect_digest(object)?;
    if let Some(field) = find_spawn_shaped_field(value) {
        return Err(EnvelopeError::SpawnShapedField { field });
    }
    Ok(RouteRequest {
        server,
        op,
        payload,
        expect_digest,
    })
}

/// An absent field means no digest guard. A present one must have the exact form of
/// `server_digest`, so a typo can never be mistaken for "no guard requested".
fn validate_expect_digest(object: &Map<String, Value>) -> Result<Option<String>, EnvelopeError> {
    let Some(value) = object.get("expect_digest") else {
        return Ok(None);
    };
    value
        .as_str()
        .filter(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .map(|digest| Some(digest.to_string()))
        .ok_or(EnvelopeError::InvalidExpectDigest)
}

fn validate_operation(object: &Map<String, Value>) -> Result<Operation, EnvelopeError> {
    match object.get("op").and_then(Value::as_str) {
        Some("tools/list") => Ok(Operation::ToolsList),
        Some("tools/call") => Ok(Operation::ToolsCall),
        _ => Err(EnvelopeError::UnsupportedOperation),
    }
}

fn validate_server(object: &Map<String, Value>) -> Result<String, EnvelopeError> {
    object
        .get("server")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or(EnvelopeError::MissingOrNonStringServer)
}

fn validate_payload(
    object: &Map<String, Value>,
    operation: Operation,
) -> Result<Value, EnvelopeError> {
    let payload = object
        .get("payload")
        .filter(|payload| payload.is_object())
        .cloned()
        .ok_or(EnvelopeError::NonObjectPayload)?;
    let expected = match operation {
        Operation::ToolsList => "tools/list",
        Operation::ToolsCall => "tools/call",
    };
    if payload.get("method").and_then(Value::as_str) != Some(expected) {
        return Err(EnvelopeError::MethodMismatch);
    }
    Ok(payload)
}

fn find_spawn_shaped_field(value: &Value) -> Option<String> {
    match value {
        Value::Object(object) => object.iter().find_map(|(field, value)| {
            if SPAWN_SHAPED_FIELDS.contains(&field.as_str()) {
                Some(field.clone())
            } else {
                find_spawn_shaped_field(value)
            }
        }),
        Value::Array(items) => items.iter().find_map(find_spawn_shaped_field),
        _ => None,
    }
}

fn epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn elapsed_since(start: Instant) -> u64 {
    start.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

fn remaining_ms(end: Instant) -> u64 {
    end.saturating_duration_since(Instant::now())
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{json, Value};
    use subc_client_rs::{HandlerOutcome, ModuleHandler};

    use super::{parse_route_json, AdapterHandler, EnvelopeError, RouteRequest};
    use crate::registry::parse_document;

    fn parse_envelope(body: &[u8]) -> Result<RouteRequest, EnvelopeError> {
        let value = parse_route_json(body)?;
        super::parse_envelope(&value)
    }

    fn handler() -> AdapterHandler {
        let (registry, warnings) = parse_document(
            Path::new("registry.jsonc"),
            r#"{ "servers": { "github": { "command": "mcp" } } }"#,
        )
        .unwrap();
        assert!(warnings.is_empty());
        AdapterHandler::new(registry)
    }

    async fn refusal_for(body: Value) -> (String, String, Value, Value, Value) {
        let handler = handler();
        let before = handler.metrics().snapshot();
        let outcome = handler
            .route_outcome(&serde_json::to_vec(&body).expect("test request serializes"))
            .await;
        let after = handler.metrics().snapshot();
        let HandlerOutcome::ErrorWithDetail {
            code,
            message,
            detail,
        } = outcome
        else {
            panic!("invalid envelope must produce a detailed ERROR outcome");
        };
        (code, message, detail, before, after)
    }

    #[tokio::test]
    async fn unknown_op_is_a_typed_bad_request_without_child_side_effect() {
        let (code, _message, detail, before, after) = refusal_for(json!({
            "server": "github",
            "op": "resources/list",
            "payload": {},
        }))
        .await;

        assert_eq!(code, "bad_request");
        assert_eq!(detail["reason"], "unsupported_op");
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn missing_server_is_a_typed_bad_request_without_child_side_effect() {
        let (code, _message, detail, before, after) =
            refusal_for(json!({ "op": "tools/list", "payload": { "method": "tools/list" } })).await;

        assert_eq!(code, "bad_request");
        assert_eq!(detail["reason"], "missing_server");
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn non_object_payload_is_a_typed_bad_request_without_child_side_effect() {
        let (code, _message, detail, before, after) = refusal_for(json!({
            "server": "github",
            "op": "tools/list",
            "payload": [],
        }))
        .await;

        assert_eq!(code, "bad_request");
        assert_eq!(detail["reason"], "non_object_payload");
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn nested_spawn_shaped_field_is_a_typed_bad_request_without_child_side_effect() {
        let (code, _message, detail, before, after) = refusal_for(json!({
            "server": "github",
            "op": "tools/call",
            "payload": { "method": "tools/call", "params": { "command": "/bin/sh" } },
        }))
        .await;

        assert_eq!(code, "bad_request");
        assert_eq!(detail["reason"], "spawn_shaped_field");
        assert_eq!(detail["field"], "command");
        assert_eq!(before, after);
    }

    #[test]
    fn valid_envelope_is_accepted_before_child_forwarding() {
        assert!(parse_envelope(
            br#"{"server":"github","op":"tools/list","payload":{"method":"tools/list"}}"#
        )
        .is_ok());
    }

    #[test]
    fn parser_rejects_method_op_mismatch() {
        assert!(matches!(
            parse_envelope(
                br#"{"server":"github","op":"tools/list","payload":{"method":"tools/call"}}"#
            ),
            Err(EnvelopeError::MethodMismatch)
        ));
    }

    #[test]
    fn parser_has_specific_errors_for_invalid_json_and_non_object_envelope() {
        assert!(matches!(
            parse_envelope(b"{"),
            Err(EnvelopeError::InvalidJson)
        ));
        assert!(matches!(
            parse_envelope(b"[]"),
            Err(EnvelopeError::EnvelopeMustBeObject)
        ));
    }

    #[tokio::test]
    async fn health_reports_every_stable_lifecycle_metric() {
        let report = handler().health().await;
        let metrics = report.metrics.expect("health must carry lifecycle metrics");

        for key in [
            "children_live",
            "children_max",
            "spawns_total",
            "spawn_failures_total",
            "idle_evictions_total",
            "eviction_timers_live",
            "calls_in_flight",
            "oldest_in_flight_ms",
            "cache_served_total",
        ] {
            assert!(metrics.get(key).is_some(), "missing metric {key}");
        }
        assert_eq!(metrics["children_live"], 0);
        assert_eq!(metrics["children_max"], 8);
        assert_eq!(metrics["spawns_total"], 0);
    }

    #[test]
    fn oldest_flight_moves_to_surviving_call() {
        let metrics = std::sync::Arc::new(super::HealthMetrics::default());
        let first = super::FlightGuard::new(metrics.clone());
        std::thread::sleep(std::time::Duration::from_millis(100));
        let second = super::FlightGuard::new(metrics.clone());
        drop(first);
        assert!(metrics.snapshot()["oldest_in_flight_ms"].as_u64().unwrap() < 100);
        drop(second);
        assert_eq!(metrics.snapshot()["calls_in_flight"], 0);
        assert_eq!(metrics.snapshot()["oldest_in_flight_ms"], 0);
    }

    #[test]
    fn command_tool_arguments_follow_the_documented_spawn_field_fence() {
        assert!(
            matches!(parse_envelope(br#"{"server":"github","op":"tools/call","payload":{"method":"tools/call","params":{"name":"run","arguments":{"command":"ls"}}}}"#),
            Err(EnvelopeError::SpawnShapedField { field }) if field == "command")
        );
    }
}
