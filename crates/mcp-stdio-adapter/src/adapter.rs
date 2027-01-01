use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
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
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::{
    confinement::{AccessChoice, Confinement, Refusal, SandboxHost},
    constants::{
        DEFAULT_MAX_CHILDREN, EVICTION_GRACE_MS, PING_ANSWER_BUDGET_MS, SPAWN_ATTEMPT_BUDGET,
        SPAWN_INITIALIZE_BUDGET_MS, SPAWN_RETRY_COOLDOWN_MS,
    },
    registry::ServerRegistry,
    settings::{self, UserSettings},
};

mod connectors;
mod conversation;
mod pool;
mod process;
mod room;
mod server_entry;
mod server_status;
mod tools_cache;

pub use connectors::{ConnectorsWatch, CONNECTORS_LIST, CONNECTORS_WATCH};
use pool::{ChildLifecycle, ConfiguredServer, NotForwarded, Servers};
#[cfg(unix)]
pub(crate) use process::ProcessTree;
pub(crate) use server_status::Changes;
use server_status::ServerStatus;
use tools_cache::CacheBytes;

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

        secret_text(&reply)
    }
}

/// The vault keeps secrets as opaque bytes and sends them as an array of byte
/// numbers. An environment variable needs text, so anything else is refused.
fn secret_text(reply: &[u8]) -> Result<String, CredentialResolutionError> {
    #[derive(serde::Deserialize)]
    struct Secret {
        payload: Vec<u8>,
    }
    let secret: Secret = serde_json::from_slice(reply).map_err(|_| CredentialResolutionError)?;
    String::from_utf8(secret.payload).map_err(|_| CredentialResolutionError)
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
    /// How long a child may stay silent after the ping that follows a cancelled call.
    pub ping_answer_budget: Duration,
    pub idle_ttl_override: Option<Duration>,
}

impl Default for LifecycleSettings {
    fn default() -> Self {
        Self {
            spawn_initialize_budget: Duration::from_millis(SPAWN_INITIALIZE_BUDGET_MS),
            spawn_attempt_budget: SPAWN_ATTEMPT_BUDGET,
            spawn_retry_cooldown: Duration::from_millis(SPAWN_RETRY_COOLDOWN_MS),
            eviction_grace: Duration::from_millis(EVICTION_GRACE_MS),
            ping_answer_budget: Duration::from_millis(PING_ANSWER_BUDGET_MS),
            idle_ttl_override: None,
        }
    }
}

pub struct AdapterHandler {
    metrics: Arc<HealthMetrics>,
    registry: Servers,
    registry_ready: AtomicBool,
    server_entry_routes: Mutex<HashSet<RouteHandle>>,
    connector_routes: Mutex<HashSet<RouteHandle>>,
    watching: connectors::Watching,
    changes: Changes,
    updating: AsyncMutex<()>,
    lifecycle: Arc<ChildLifecycle>,
    /// What the cached tools lists of all servers take.
    cache_bytes: CacheBytes,
    tools_clock: Arc<dyn Fn() -> Duration + Send + Sync>,
    user_settings: Option<UserSettings>,
    config_state: Mutex<Option<&'static str>>,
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
        let servers = registry
            .servers()
            .iter()
            .map(|(name, config)| (name.clone(), ConfiguredServer::new(name, config.clone())))
            .collect();
        let registry: Servers = Arc::new(RwLock::new(servers));
        Self {
            metrics: Arc::clone(&metrics),
            registry: Arc::clone(&registry),
            registry_ready: AtomicBool::new(true),
            server_entry_routes: Mutex::new(HashSet::new()),
            connector_routes: Mutex::new(HashSet::new()),
            watching: connectors::Watching::new(),
            changes: changes.clone(),
            updating: AsyncMutex::new(()),
            lifecycle: Arc::new(ChildLifecycle::new(
                metrics, resolver, settings, data_dir, changes, registry,
            )),
            cache_bytes: CacheBytes::default(),
            tools_clock: Arc::new(subc_uptime::suspend_inclusive_now),
            user_settings: None,
            config_state: Mutex::new(None),
        }
    }

    /// Lets tests advance the cache clock without waiting a day or suspending the host.
    #[doc(hidden)]
    pub fn with_tools_cache_clock(
        mut self,
        now: impl Fn() -> Duration + Send + Sync + 'static,
    ) -> Self {
        self.tools_clock = Arc::new(now);
        self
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
        let mut replacements = tokio::task::JoinSet::new();
        {
            // No call may see the new entries before the old ones are out of use:
            // a call that was sent back looks here for the entry to use instead.
            let mut servers = self.registry.write().expect("server registry lock");
            let before = std::mem::take(&mut *servers);
            for (name, config) in next.servers() {
                let server = before
                    .get(name)
                    .filter(|server| &server.config == config)
                    .cloned()
                    .unwrap_or_else(|| ConfiguredServer::new(name, config.clone()));
                servers.insert(name.clone(), server);
            }
            for (name, old) in &before {
                let new = servers.get(name);
                if new.is_some_and(|new| Arc::ptr_eq(new, old)) {
                    continue;
                }
                let new = new.filter(|new| !new.config.disabled);
                replacements.spawn(self.lifecycle.replace(old, new).finish());
            }
        }
        self.registry_ready.store(true, Ordering::Release);
        // Servers without a change keep serving while the changed ones restart.
        while let Some(result) = replacements.join_next().await {
            if let Err(error) = result {
                tracing::error!(%error, "MCP child reconfiguration task failed");
            }
        }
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
        let request = match parse_envelope(value) {
            Ok(request) => request,
            Err(error) => return error.into_handler_outcome(),
        };
        let asked_at = Instant::now();
        let mut flight = None;
        loop {
            let server = self
                .registry
                .read()
                .expect("server registry lock")
                .get(&request.server)
                .cloned();
            let Some(server) = server else {
                return AdapterRefusal::with_detail(
                    "server_unknown",
                    "MCP server is not configured",
                    json!({}),
                )
                .into_handler_outcome();
            };
            // The entry checked here is the entry the call runs under: a child
            // belongs to one entry, and changed settings bring a new entry. A call
            // that such a change overtakes before it is sent is checked again.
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
            let cursor = request
                .payload
                .pointer("/params/cursor")
                .map(Value::to_string);
            if request.op == Operation::ToolsList && config.cache_tools_list && !request.fresh {
                let cached = server
                    .cached_tools((self.tools_clock)(), &self.changes)
                    .get(&cursor)
                    .cloned();
                if let Some(cached) = cached {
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

            flight.get_or_insert_with(|| FlightGuard::new(Arc::clone(&self.metrics)));
            let deadline = asked_at + Duration::from_millis(config.deadline_ms);
            let forwarded = self
                .lifecycle
                .forward(&server, &request, &cancel, deadline)
                .await;
            let forwarded = match forwarded {
                Ok(forwarded) => forwarded,
                Err(NotForwarded::Replaced) => continue,
                Err(NotForwarded::Refused(error)) => return error.into_handler_outcome(),
            };
            // Only a JSON-RPC result is cached. A server's error answer is served
            // once and never replayed, so the next request asks the server again.
            if request.op == Operation::ToolsList
                && forwarded.kind == PayloadKind::Result
                && server.keep_tools(cursor, &forwarded, &self.cache_bytes, (self.tools_clock)())
            {
                // A server's row counts the tools its cached list describes.
                self.changes.note();
            }
            return success_outcome(
                "live",
                forwarded.observed_at_ms,
                forwarded.kind,
                forwarded.payload,
                forwarded.spawn_elapsed_ms,
            );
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
    tools_revision: u64,
}

#[derive(Debug, Clone)]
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
    ChildUnresponsive {
        /// False if the server never got one byte of the request.
        sent: bool,
    },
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
            Self::ChildUnresponsive { sent } => AdapterRefusal::with_detail(
                "child_unresponsive",
                "MCP child did not complete before the call was abandoned",
                if sent {
                    json!({})
                } else {
                    json!({ "sent": false })
                },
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

/// A response carrying `result` is a result, even if it also carries `error`.
fn child_payload(mut response: Value) -> Option<(PayloadKind, Value)> {
    [PayloadKind::Result, PayloadKind::Error]
        .into_iter()
        .find_map(|kind| Some((kind, response.get_mut(kind.as_str())?.take())))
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
    payload: Arc<Value>,
    /// The `server_digest` the caller reviewed. When present, the request runs only
    /// against an installed entry with exactly this digest.
    expect_digest: Option<String>,
    fresh: bool,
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
    InvalidFresh,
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
            Self::InvalidFresh => AdapterRefusal::with_detail(
                "invalid_params",
                "fresh must be a boolean and is only allowed on tools/list",
                json!({ "field": "fresh" }),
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
    });
    // `json!` would copy it, and it can be large.
    body["payload"] = payload;
    if let Some(spawn_elapsed_ms) = spawn_started {
        body["spawn_elapsed_ms"] = Value::from(spawn_elapsed_ms);
    }
    HandlerOutcome::Response(serde_json::to_vec(&body).expect("route response serializes"))
}

fn parse_route_json(body: &[u8]) -> Result<Value, EnvelopeError> {
    serde_json::from_slice(body).map_err(|_| EnvelopeError::InvalidJson)
}

fn parse_envelope(mut value: Value) -> Result<RouteRequest, EnvelopeError> {
    let object = value
        .as_object()
        .ok_or(EnvelopeError::EnvelopeMustBeObject)?;
    let op = validate_operation(object)?;
    let server = validate_server(object)?;
    validate_payload(object, op)?;
    let expect_digest = validate_expect_digest(object)?;
    let fresh = match object.get("fresh") {
        None => false,
        Some(Value::Bool(fresh)) if op == Operation::ToolsList => *fresh,
        Some(_) => return Err(EnvelopeError::InvalidFresh),
    };
    if let Some(field) = find_spawn_shaped_field(&value) {
        return Err(EnvelopeError::SpawnShapedField { field });
    }
    let payload = value["payload"].take();
    Ok(RouteRequest {
        server,
        op,
        payload: Arc::new(payload),
        expect_digest,
        fresh,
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
) -> Result<(), EnvelopeError> {
    let payload = object
        .get("payload")
        .filter(|payload| payload.is_object())
        .ok_or(EnvelopeError::NonObjectPayload)?;
    let expected = match operation {
        Operation::ToolsList => "tools/list",
        Operation::ToolsCall => "tools/call",
    };
    if payload.get("method").and_then(Value::as_str) != Some(expected) {
        return Err(EnvelopeError::MethodMismatch);
    }
    Ok(())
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

    use super::{
        child_payload, parse_route_json, AdapterHandler, EnvelopeError, PayloadKind, RouteRequest,
    };
    use crate::registry::parse_document;

    fn parse_envelope(body: &[u8]) -> Result<RouteRequest, EnvelopeError> {
        let value = parse_route_json(body)?;
        super::parse_envelope(value)
    }

    /// Where the text of the first content block lies in memory.
    fn text_of(message: &Value) -> *const u8 {
        let text = message.pointer("/content/0/text").and_then(Value::as_str);
        text.expect("the message has a text").as_ptr()
    }

    #[test]
    fn a_call_and_its_answer_are_passed_on_without_a_copy() {
        let content = json!({ "content": [{ "text": "large" }] });
        let mut payload = content.clone();
        payload["method"] = "tools/call".into();
        let before = text_of(&payload);
        let mut envelope = json!({ "server": "github", "op": "tools/call" });
        envelope["payload"] = payload;
        let request = super::parse_envelope(envelope).unwrap();
        assert_eq!(text_of(&request.payload), before);

        for (member, kind) in [
            ("result", PayloadKind::Result),
            ("error", PayloadKind::Error),
        ] {
            let mut response = json!({ "id": 1 });
            response[member] = content.clone();
            let before = text_of(&response[member]);
            let (found, payload) = child_payload(response).unwrap();
            assert_eq!((found, text_of(&payload)), (kind, before));
        }
    }

    #[test]
    fn an_answer_with_a_result_is_one_whatever_else_it_carries() {
        let both = json!({ "result": null, "error": { "code": 1 } });
        assert_eq!(
            child_payload(both),
            Some((PayloadKind::Result, Value::Null))
        );
        assert_eq!(child_payload(json!({ "id": 1 })), None);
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
