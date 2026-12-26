//! The daemon-route side of issuance (requests arriving over the subconscious daemon's
//! module wire): the credential, agent-durable and event probe operations advertised
//! on ck-bus's management surface, the principal each route was bound with, and the
//! wiring `main.rs` calls.
//!
//! The daemon stamps a route's principal once, in `route.bind`, never per request, so
//! the handler records it by route in `on_bind` and looks it up for every request on
//! that route. A request on a route with no recorded principal is not attested.
//! Every other request, and health, goes to the wrapped handler; only a damaged
//! `epoch_high_water.json` overrides health to down.

mod event_probe;
mod module_rewind;

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use subc_client_rs::{
    consumer::{ConsumerOptions, SpawnSnapshot, SubcConsumer},
    BindDecision, HandlerOutcome, ModuleHandle, ModuleHandler, RequestCtx, ResumeRefused,
    RouteBindRequest, RouteHandle, ScopeCallError, ScopeSyncReply, UpgradeNotice,
};
use subc_protocol::{
    call_mode::CallMode,
    manifest::{
        CapabilityDeclarations, Concurrency, ManagementOperation, ManagementOperationKind,
        ModuleManifest, ModuleManifestBuilder, ProviderRole,
    },
    scope::BIND_NO_PROJECT_CAPABILITY,
    session::{HealthReport, HealthStatus},
    ModuleHelloAckBody, Principal,
};
use tokio::sync::{watch, OnceCell};

use super::{
    code, hub_unavailable_reason, log_event, HubPlane, HubReference, HubSource, HubStatus,
    Issuance, LiveGenerations, Plane, PlaneSource, Refusal,
};
use crate::{
    bootstrap::{
        config::BrokerConfig,
        federation_account::{provision_fedout, Fedout, SHARING_NOT_SET_UP},
        upgrade_window::UpgradeWindow,
        Ready,
    },
    credentials::Credentials,
    grants,
    membership::{self, Membership},
};

/// Health `metrics.cause` while a high-water entry is damaged.
pub const HIGH_WATER_DAMAGED_CAUSE: &str = "epoch-high-water-damaged";

/// Capability ck-bus declares: this module runs the local message bus and issues
/// bus credentials.
pub const MESSAGE_BUS_CAPABILITY: &str = "message-bus/v1";

/// Adds the issuance, durable management and event probe ops to the module's manifest
/// as a management surface, which is how a client's `route.open` reaches ck-bus.
///
/// It also declares `bind-no-project/v1`: ck-bus never reads a project from a route's
/// bind, so the daemon sends it none instead of filling a placeholder folder. And it
/// declares `message-bus/v1`, so another module's setting can say it needs the local
/// message bus (`x-ck-requires`) and the daemon reports it unmet when ck-bus is absent.
pub fn advertise(builder: ModuleManifestBuilder) -> ModuleManifest {
    let issuance = [
        (super::CREDENTIAL_OP, ManagementOperationKind::Mutate),
        (super::NONCE_SIGN_OP, ManagementOperationKind::Query),
        (super::CREDENTIAL_RENEW_OP, ManagementOperationKind::Mutate),
        (super::HUB_CREDENTIAL_OP, ManagementOperationKind::Mutate),
        (
            super::HUB_CREDENTIAL_RENEW_OP,
            ManagementOperationKind::Mutate,
        ),
    ]
    .into_iter()
    .map(|(name, kind)| (name, kind, "ck-bus participant credential issuance"));
    let agent_durables = membership::OPERATIONS.into_iter().map(|(name, mutates)| {
        (
            name,
            if mutates {
                ManagementOperationKind::Mutate
            } else {
                ManagementOperationKind::Query
            },
            "agent durables, for reserved:prefrontal only",
        )
    });
    let operations = issuance
        .chain(agent_durables)
        .chain([
            (
                event_probe::OP,
                ManagementOperationKind::Query,
                "verify the newest stored event on an exact subject without reading its payload",
            ),
            (
                module_rewind::OP,
                ManagementOperationKind::Mutate,
                "rewind a local module reader owned by the calling module",
            ),
        ])
        .map(|(name, kind, description)| ManagementOperation {
            name: name.to_string(),
            kind,
            description: Some(description.to_string()),
        })
        .collect();
    builder
        .display_name(Some("Message Bus".to_string()))
        .expect("ck-bus display name is valid")
        .module_name(Some("ck-bus".into()))
        .expect("ck-bus module name is valid")
        .hosts_third_party_code(false)
        .icon("network")
        .expect("ck-bus icon name is valid")
        .capabilities(Some(CapabilityDeclarations {
            provides: vec![
                BIND_NO_PROJECT_CAPABILITY.to_string(),
                MESSAGE_BUS_CAPABILITY.to_string(),
                module_rewind::CAPABILITY.to_string(),
                "doctor/v1".into(),
            ],
            requires: vec![],
            must_never_reach: vec![],
        }))
        .provides(vec![ProviderRole::ManagementSurface {
            operations,
            config_schema: json!({}),
            observability: vec![],
            identity_scope: vec![],
            concurrency: Concurrency::ModuleManaged,
        }])
        .build()
}

/// Wraps the module's handler with issuance and durable management.
pub struct IssuanceHandler<H> {
    inner: H,
    issuance: Arc<Issuance>,
    membership: Membership,
    callers: Mutex<HashMap<RouteHandle, RouteCaller>>,
}

#[derive(Clone, Default)]
struct RouteCaller {
    principal: Option<Principal>,
    unscoped_classic: bool,
}

impl From<&RouteBindRequest> for RouteCaller {
    fn from(request: &RouteBindRequest) -> Self {
        Self {
            principal: request.principal.clone(),
            // A legacy relay from another computer without a scope stamp counts as the
            // carrier itself. Its reserved principal can only rewind the carrier's own readers.
            unscoped_classic: request.scope.is_none() && request.call_mode == CallMode::Classic,
        }
    }
}

impl<H> IssuanceHandler<H> {
    pub fn issuance(&self) -> &Arc<Issuance> {
        &self.issuance
    }

    pub fn new(inner: H, issuance: Arc<Issuance>) -> Self {
        Self {
            inner,
            membership: Membership::new(issuance.plane_source()),
            issuance,
            callers: Mutex::new(HashMap::new()),
        }
    }

    fn callers(&self) -> std::sync::MutexGuard<'_, HashMap<RouteHandle, RouteCaller>> {
        self.callers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    pub async fn answer(
        &self,
        principal: Option<&Principal>,
        body: &[u8],
    ) -> Option<HandlerOutcome> {
        self.answer_for_route(principal, true, body).await
    }

    /// `None` when the request names an op that the wrapped handler should answer.
    async fn answer_for_route(
        &self,
        principal: Option<&Principal>,
        unscoped_classic: bool,
        body: &[u8],
    ) -> Option<HandlerOutcome> {
        let request: Value = serde_json::from_slice(body).ok()?;
        let method = request.get("method").and_then(Value::as_str)?;
        let params = request.get("params").unwrap_or(&Value::Null);
        if method == module_rewind::OP {
            return Some(frame(
                module_rewind::answer(principal, unscoped_classic, params, &self.issuance).await,
            ));
        }
        if method == event_probe::OP {
            let source = self.issuance.plane_source();
            return Some(frame(
                event_probe::answer(principal, params, &*source).await,
            ));
        }
        if let Some(outcome) = self.membership.answer(principal, method, params).await {
            return Some(frame(outcome));
        }
        if ![
            super::CREDENTIAL_OP,
            super::NONCE_SIGN_OP,
            super::CREDENTIAL_RENEW_OP,
            super::HUB_CREDENTIAL_OP,
            super::HUB_CREDENTIAL_RENEW_OP,
        ]
        .contains(&method)
        {
            return None;
        }
        // Recorded so the log shows a claimed id was seen and not used.
        let claimed = params.get("module_id").and_then(Value::as_str);
        let attested = match principal {
            Some(Principal::Reserved { module_id }) => Ok(module_id.clone()),
            other => Err(Refusal::new(
                code::PRINCIPAL_DIRECT,
                format!(
                    "{method} answers only a caller the daemon attested by its launch nonce; \
                     this route arrived as {}",
                    principal_label(other)
                ),
            )),
        };
        let outcome = match attested {
            Err(refusal) => Err(refusal),
            Ok(module_id) if method == super::CREDENTIAL_OP => self
                .issuance
                .issue(&module_id)
                .await
                .map(|answer| answer.to_json()),
            Ok(module_id) if method == super::HUB_CREDENTIAL_OP => self
                .issuance
                .issue_hub(&module_id)
                .await
                .map(|answer| answer.to_json()),
            Ok(module_id)
                if matches!(
                    method,
                    super::CREDENTIAL_RENEW_OP | super::HUB_CREDENTIAL_RENEW_OP
                ) =>
            {
                match params.get("credential_public").and_then(Value::as_str) {
                    Some(credential_public) => if method == super::HUB_CREDENTIAL_RENEW_OP {
                        self.issuance.renew_hub(&module_id, credential_public).await
                    } else {
                        self.issuance.renew(&module_id, credential_public).await
                    }
                    .map(|answer| answer.to_json()),
                    None => Err(Refusal::new(
                        code::BAD_REQUEST,
                        format!(
                            "{method} requires params.credential_public, the key being renewed"
                        ),
                    )),
                }
            }
            Ok(module_id) => match params
                .get("nonce_b64")
                .and_then(Value::as_str)
                .map(|nonce| STANDARD.decode(nonce))
            {
                Some(Ok(nonce)) => self
                    .issuance
                    .sign_nonce(
                        &module_id,
                        params.get("credential_public").and_then(Value::as_str),
                        &nonce,
                    )
                    .await
                    .map(|signature| json!({ "signature_b64": STANDARD.encode(signature) })),
                _ => Err(Refusal::new(
                    code::BAD_REQUEST,
                    "ckbus.nonce_sign requires params.nonce_b64 in standard base64",
                )),
            },
        };
        log_event(
            "ckbus.issuance.answer",
            json!({
                "op": method,
                "principal": principal_label(principal),
                "claimed_module_id": claimed,
                "outcome": match &outcome {
                    Ok(_) => "answered",
                    Err(refusal) => refusal.code,
                },
            }),
        );
        Some(frame(outcome))
    }
}

/// An answer as its frame: `{"result": ...}` or an Error frame carrying the refusal.
fn frame(outcome: Result<Value, Refusal>) -> HandlerOutcome {
    match outcome {
        Ok(result) => HandlerOutcome::Response(
            serde_json::to_vec(&json!({ "result": result })).expect("an answer encodes"),
        ),
        Err(refusal) => match refusal.hub_reason {
            Some(reason) => HandlerOutcome::ErrorWithDetail {
                code: refusal.code.to_string(),
                message: refusal.message,
                detail: json!({ "reason": reason }),
            },
            None => HandlerOutcome::Error {
                code: refusal.code.to_string(),
                message: refusal.message,
            },
        },
    }
}

/// How a principal is named in logs: `reserved:<module id>`, `direct`, `unverified`, or
/// `none` for a route bound without one.
pub fn principal_label(principal: Option<&Principal>) -> String {
    match principal {
        Some(Principal::Reserved { module_id }) => format!("reserved:{module_id}"),
        Some(Principal::Direct) => "direct".to_string(),
        Some(Principal::Unverified) => "unverified".to_string(),
        None => "none".to_string(),
    }
}

#[async_trait]
impl<H: ModuleHandler> ModuleHandler for IssuanceHandler<H> {
    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        let caller = self
            .callers()
            .get(&ctx.route_handle())
            .cloned()
            .unwrap_or_default();
        match self
            .answer_for_route(caller.principal.as_ref(), caller.unscoped_classic, &body)
            .await
        {
            Some(outcome) => outcome,
            None => self.inner.handle(ctx, body).await,
        }
    }

    async fn on_hello_ack(&self, ack: &ModuleHelloAckBody) {
        self.inner.on_hello_ack(ack).await;
    }

    /// The old connection has ended and nothing has arrived on the new one yet. The SDK
    /// reports no `on_route_gone` for the routes that ended with it, so their callers
    /// are dropped here. A `RouteHandle` also names its connection, so a request left
    /// over from an old route can never be read as a new route's caller.
    async fn check_resume(&self, handle: &ModuleHandle) -> Result<(), ResumeRefused> {
        self.callers().clear();
        self.inner.check_resume(handle).await
    }

    async fn on_upgrading(&self, notice: UpgradeNotice) {
        self.inner.on_upgrading(notice).await;
    }

    async fn on_reconnected(
        &self,
        handle: &ModuleHandle,
        scope_sync: Option<Result<ScopeSyncReply, ScopeCallError>>,
    ) {
        self.inner.on_reconnected(handle, scope_sync).await;
    }

    async fn on_bind(&self, request: &RouteBindRequest) -> BindDecision {
        self.callers().insert(request.handle, request.into());
        self.inner.on_bind(request).await
    }

    async fn on_bound(&self, handle: &RouteHandle) {
        self.inner.on_bound(handle).await;
    }

    async fn health(&self) -> HealthReport {
        let mut report = if let Some(damage) = self.issuance.damage() {
            HealthReport {
                status: HealthStatus::Failing,
                detail: Some("Message bus is down.".to_string()),
                metrics: Some(json!({
                    "class": "Unavailable",
                    "cause": HIGH_WATER_DAMAGED_CAUSE,
                    "path": damage.path().display().to_string(),
                    "message": damage.to_string(),
                })),
                summary: None,
            }
        } else {
            self.inner.health().await
        };
        if let Some(waiting) = self.issuance.fedout_waiting() {
            let mut metrics = report.metrics.take().unwrap_or_else(|| json!({}));
            if let Some(fields) = metrics.as_object_mut() {
                fields.insert("fed.fedout".into(), json!(waiting));
            }
            report.metrics = Some(metrics);
        }
        report
    }

    async fn on_route_gone(&self, handle: &RouteHandle) {
        self.callers().remove(handle);
        self.inner.on_route_gone(handle).await;
    }
}

/// The live generation from `supervisor.spawn_snapshot`, over ck-bus's own client
/// connection to the daemon. While an in-place daemon upgrade settles, a module the
/// snapshot does not list yet is an unreadable answer, never "not live".
pub struct SpawnSnapshotGenerations {
    connection_file: std::path::PathBuf,
    consumer: OnceCell<SubcConsumer>,
    upgrades: Arc<UpgradeWindow>,
}

impl SpawnSnapshotGenerations {
    pub fn new(connection_file: std::path::PathBuf, upgrades: Arc<UpgradeWindow>) -> Self {
        Self {
            connection_file,
            consumer: OnceCell::new(),
            upgrades,
        }
    }
}

#[async_trait]
impl LiveGenerations for SpawnSnapshotGenerations {
    async fn live_generation(&self, module_id: &str) -> Result<Option<u64>, String> {
        let consumer = self
            .consumer
            .get_or_try_init(|| async {
                SubcConsumer::connect(&self.connection_file, ConsumerOptions::default()).await
            })
            .await
            .map_err(|error| format!("cannot reach the daemon: {error}"))?;
        once_listed(|| async {
            let snapshot = consumer
                .spawn_snapshot()
                .await
                .map_err(|error| error.to_string())?;
            listed_generation(&snapshot, module_id, self.upgrades.is_open())
        })
        .await
    }
}

/// How long a module that asks may be missing from the snapshot. The service
/// lists a process only when it has finished starting it, and on a computer
/// that starts everything at once the process can ask here before that. "Not
/// live" is final for the module: it asks no more until it is restarted.
const LISTING_WAIT: Duration = Duration::from_secs(3);
const LISTING_POLL: Duration = Duration::from_millis(100);

async fn once_listed<F>(mut read: impl FnMut() -> F) -> Result<Option<u64>, String>
where
    F: std::future::Future<Output = Result<Option<u64>, String>>,
{
    let deadline = tokio::time::Instant::now() + LISTING_WAIT;
    loop {
        let listed = read().await?;
        if listed.is_some() || tokio::time::Instant::now() >= deadline {
            return Ok(listed);
        }
        tokio::time::sleep(LISTING_POLL).await;
    }
}

/// `settling` is whether an in-place daemon upgrade may still be adding carried modules
/// to the snapshot, so that a missing module is not known to have gone.
fn listed_generation(
    snapshot: &SpawnSnapshot,
    module_id: &str,
    settling: bool,
) -> Result<Option<u64>, String> {
    // The supervisor runs one process per module id; the highest generation is the live
    // one should the snapshot ever list two.
    let generation = snapshot
        .live
        .iter()
        .filter(|spawn| spawn.module_id == module_id)
        .map(|spawn| spawn.spawn_generation)
        .max();
    if generation.is_none() && settling {
        return Err(format!(
            "{module_id} is not listed yet; the daemon was just upgraded and may still be \
             taking over running modules"
        ));
    }
    Ok(generation)
}

/// The plane from bootstrap's published `Ready` and the broker URL in the environment.
pub struct ReadyPlane {
    ready: watch::Receiver<Option<Arc<Ready>>>,
    server_url: Option<String>,
}

impl ReadyPlane {
    pub fn new(ready: watch::Receiver<Option<Arc<Ready>>>) -> Self {
        Self {
            ready,
            server_url: BrokerConfig::from_env().ok().map(|config| config.url),
        }
    }
}

impl PlaneSource for ReadyPlane {
    fn current(&self) -> Option<Plane> {
        let ready = self.ready.borrow().clone()?;
        let names = grants::derive_account(&ready.account.acct).ok()?;
        Some(Plane {
            names,
            account_public: ready.account.account_public.clone(),
            server_url: self.server_url.clone()?,
            box_plane: ready.box_plane.clone(),
        })
    }
}

pub struct ReadyHub {
    pub ready: watch::Receiver<Option<Arc<Ready>>>,
    pub server_url: String,
    pub credentials: Arc<Credentials>,
    pub store: crate::bootstrap::store::Store,
    pub status: Arc<dyn Fn() -> HubStatus + Send + Sync>,
}

impl ReadyHub {
    fn require_link(&self) -> Result<Option<HubReference>, Refusal> {
        let status = (self.status)();
        if status.linked {
            return Ok(status.hub);
        }
        Err(match status.state {
            hub_unavailable_reason::MOVING => Refusal::hub_unavailable(
                hub_unavailable_reason::MOVING,
                "the leaf has not linked to the new hub yet",
            ),
            hub_unavailable_reason::NOT_SET_UP => Refusal::hub_unavailable(
                hub_unavailable_reason::NOT_SET_UP,
                "this computer's hub is not set up yet",
            ),
            _ => Refusal::hub_unreachable("the hub link is not available"),
        })
    }
}

#[async_trait]
impl HubSource for ReadyHub {
    fn fedout_waiting(&self) -> Option<&'static str> {
        self.ready
            .borrow()
            .as_ref()
            .filter(|ready| ready.fedout_account.get().is_none())?;
        Some(
            if (self.status)().state == hub_unavailable_reason::NOT_SET_UP {
                SHARING_NOT_SET_UP
            } else {
                "Waiting for the key for sharing messages between computers."
            },
        )
    }

    async fn current(&self) -> Result<HubPlane, Refusal> {
        self.require_link()?;
        let ready = self
            .ready
            .borrow()
            .clone()
            .ok_or_else(|| Refusal::hub_unreachable("the local bus is not ready"))?;
        let box_id = cortexkit_bus_naming::federation::BoxId::parse(&ready.account.machine_id)
            .map_err(|error| Refusal::hub_unreachable(error.to_string()))?;
        let account_public = ready
            .fedout_account
            .get_or_try_init(|| async {
                let broker = crate::bootstrap::plane::NatsBroker::new(
                    self.server_url.clone(),
                    self.credentials.clone(),
                );
                let fedout = provision_fedout(
                    ready.system.as_ref(),
                    &broker,
                    &self.credentials,
                    &self.store,
                    box_id.as_str(),
                )
                .await
                .map_err(|error| error.message)?;
                match fedout {
                    Fedout::Ready(account) => {
                        self.credentials.federation_key_allowed.notify_waiters();
                        Ok(account)
                    }
                    Fedout::Waiting(_) => {
                        Err("FEDOUT is waiting for the federation signing key".to_owned())
                    }
                }
            })
            .await
            .map_err(Refusal::hub_unreachable)?
            .clone();
        Ok(HubPlane {
            // Provisioning can take long enough for the leaf to change hubs.
            reference: self.require_link()?,
            account_public,
            box_id,
            system: ready.system.clone(),
            store: self.store.clone(),
        })
    }
}

/// What `main.rs` serves: the manifest with the issuance surface, and the wrapped
/// handler.
pub struct Wired<H> {
    pub manifest: ModuleManifest,
    pub handler: IssuanceHandler<H>,
}

/// The one wiring call: issuance over the daemon connection file from `--subc`, the
/// store root, the credentials area and bootstrap's `Ready`.
pub fn wire<H: ModuleHandler>(
    builder: ModuleManifestBuilder,
    inner: H,
    credentials: Arc<Credentials>,
    store_root: &Path,
    ready: watch::Receiver<Option<Arc<Ready>>>,
    upgrades: Arc<UpgradeWindow>,
) -> Result<Wired<H>, String> {
    let connection_file = crate::credentials::vault::subc_arg(std::env::args_os())
        .ok_or("ck-bus needs --subc <connection file> to read the spawn snapshot")?;
    let issuance = Arc::new(Issuance::new(
        credentials,
        store_root,
        Arc::new(SpawnSnapshotGenerations::new(connection_file, upgrades)),
        Arc::new(ReadyPlane::new(ready)),
    ));
    Ok(Wired {
        manifest: advertise(builder),
        handler: IssuanceHandler::new(inner, issuance),
    })
}

#[cfg(test)]
mod listed_generation_tests {
    use super::*;
    use subc_client_rs::consumer::{LiveSpawn, SpawnCursor};

    #[test]
    fn a_missing_module_is_unknown_while_an_upgrade_settles_and_gone_after_it() {
        let snapshot = SpawnSnapshot {
            cursor: SpawnCursor {
                daemon_incarnation: "new".into(),
                seq: 1,
            },
            ring_bound: 16,
            live: vec![LiveSpawn {
                module_id: "listed".into(),
                spawn_generation: 7,
                pid: 1,
                spawned_at_ms: 0,
            }],
        };
        for settling in [true, false] {
            assert_eq!(
                listed_generation(&snapshot, "listed", settling),
                Ok(Some(7))
            );
        }
        assert!(listed_generation(&snapshot, "missing", true).is_err());
        assert_eq!(listed_generation(&snapshot, "missing", false), Ok(None));
    }
}

#[cfg(test)]
mod once_listed_tests {
    use super::*;
    use std::{cell::Cell, future::ready};

    #[tokio::test(start_paused = true)]
    async fn a_module_that_is_listed_a_moment_later_is_live() {
        let reads = Cell::new(0);
        let started = tokio::time::Instant::now();
        let listed = once_listed(|| {
            reads.set(reads.get() + 1);
            ready(Ok((reads.get() == 4).then_some(7)))
        })
        .await;
        assert_eq!(listed, Ok(Some(7)));
        assert_eq!(started.elapsed(), LISTING_POLL * 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_module_that_stays_missing_is_not_live_after_the_wait() {
        let started = tokio::time::Instant::now();
        assert_eq!(once_listed(|| ready(Ok(None))).await, Ok(None));
        assert_eq!(started.elapsed(), LISTING_WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_snapshot_is_answered_at_once() {
        let started = tokio::time::Instant::now();
        let answer = once_listed(|| ready(Err("the service is gone".to_owned()))).await;
        assert_eq!(answer, Err("the service is gone".to_owned()));
        assert!(started.elapsed().is_zero());
    }
}

#[cfg(test)]
mod advertise_tests {
    use super::*;

    #[test]
    fn manifest_declares_no_project_binds_message_bus_rewind_and_doctor() {
        let manifest = advertise(ModuleManifest::builder("ckbus", "0.0.0"));
        let provides = manifest
            .capabilities
            .as_ref()
            .map(|capabilities| capabilities.provides.clone())
            .unwrap_or_default();
        assert_eq!(
            provides,
            vec![
                BIND_NO_PROJECT_CAPABILITY.to_string(),
                "message-bus/v1".to_string(),
                "module-reader-rewind/v1".to_string(),
                "doctor/v1".to_string(),
            ]
        );
    }

    #[test]
    fn manifest_declares_message_bus_names_and_icon() {
        let manifest = advertise(ModuleManifest::builder("ckbus", "0.0.0"));
        assert_eq!(manifest.display_name.as_deref(), Some("Message Bus"));
        assert_eq!(manifest.module_name.as_deref(), Some("ck-bus"));
        assert_eq!(manifest.icon.as_deref(), Some("network"));
        assert_eq!(manifest.hosts_third_party_code, Some(false));
    }
}

#[cfg(test)]
mod rewind_route_tests {
    use super::*;
    use subc_protocol::{
        scope::{ScopeAttributes, ScopeKind, ScopeStamp},
        BindIdentity, RouteTarget,
    };

    #[test]
    fn rewind_distinguishes_the_attested_module_from_its_local_scopes() {
        let principal = Principal::Reserved {
            module_id: "prefrontal".into(),
        };
        let request = RouteBindRequest::new(
            RouteHandle::detached(2, 1),
            RouteTarget::ManagementSurface {
                module_id: "ckbus".into(),
            },
            BindIdentity::new("test", "route"),
        )
        .with_principal(principal.clone());
        assert!(RouteCaller::from(&request).unscoped_classic);

        let scope = ScopeStamp::new(principal, "test", 1, ScopeKind::Head);
        let agent = scope
            .clone()
            .with_attributes(ScopeAttributes::new().with_agent_id(Some("agent".into())));
        let flow = scope.with_attributes(ScopeAttributes::new().with_flow_id(Some("flow".into())));
        for scoped in [agent, flow] {
            let caller = RouteCaller::from(&request.clone().with_scope(scoped));
            assert!(!caller.unscoped_classic);
        }
        let unknown = request.with_call_mode(CallMode::Unknown("future".into()));
        assert!(!RouteCaller::from(&unknown).unscoped_classic);
    }
}
