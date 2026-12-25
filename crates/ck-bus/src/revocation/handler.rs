//! The running revocation area: the handler that notices a superseded credential, and
//! the task that watches connections and drives every recorded revocation.
//!
//! A module's `ckbus.credential` request is served by issuance, which overwrites the
//! module's census entry (its key in the account's census bucket, naming the credential
//! the module currently holds) with the new credential. The old credential is found
//! only through that entry, so it has to be recorded for revocation before the entry is
//! overwritten. That is the job of the replacement guard, which `wire` installs into
//! issuance: after signing the new credential and before writing the census, issuance
//! reads the entry again and the guard durably records a revocation of the credential it
//! names. The recording happens before the overwrite, not after the answer, so a crash
//! once the entry is overwritten still leaves a durable record of the old credential
//! for the revocation task to resume.
//!
//! This handler runs first. It serializes credential requests for one module, so the
//! entry issuance reads belongs to the issue that follows it, and it reads the census
//! entry before handing the request on. A read that fails refuses the request
//! (`ckbus_census_unavailable`) and nothing is issued, because issuing over an entry
//! nobody could read would leave the credential it names unrevoked.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use cortexkit_bus_naming::AccountNames;
use serde_json::{json, Value};
use subc_client_rs::{
    BindDecision, HandlerOutcome, ModuleHandle, ModuleHandler, RequestCtx, ResumeRefused,
    RouteBindRequest, RouteHandle, ScopeCallError, ScopeSyncReply, UpgradeNotice,
};
use subc_protocol::{
    manifest::ModuleManifest, session::HealthReport, ModuleHelloAckBody, Principal,
};
use tokio::sync::{watch, Notify};

use super::{connections::Connections, log_event, RevocationPlane, Revoker, Target};
use crate::{
    bootstrap::Ready,
    credentials::Credentials,
    issuance::{self, census::CensusValue, handler::IssuanceHandler},
};

/// The refusal a credential request gets when the module's census entry cannot be read.
pub const CENSUS_UNAVAILABLE: &str = "ckbus_census_unavailable";

/// The revocation area's shared state.
pub struct Area {
    revoker: Arc<Revoker>,
    ready: watch::Receiver<Option<Arc<Ready>>>,
    /// Wakes the driving task as soon as a revocation is recorded.
    wake: Notify,
    module_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Area {
    pub fn new(revoker: Arc<Revoker>, ready: watch::Receiver<Option<Arc<Ready>>>) -> Self {
        Self {
            revoker,
            ready,
            wake: Notify::new(),
            module_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn revoker(&self) -> &Arc<Revoker> {
        &self.revoker
    }

    pub(super) fn plane(&self) -> Option<RevocationPlane> {
        let ready = self.ready.borrow().clone()?;
        RevocationPlane::from_ready(&ready)
    }

    fn module_lock(&self, module_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.module_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(module_id.to_string())
            .or_default()
            .clone()
    }

    /// Waits for bootstrap, starts the connection watch, then drives every recorded
    /// revocation once per period and whenever one is recorded. A deferred revocation
    /// keeps its record and is retried on the next pass.
    pub async fn run(self: Arc<Self>, period: Duration) {
        let mut ready = self.ready.clone();
        let plane = loop {
            if let Some(plane) = self.plane() {
                break plane;
            }
            if ready.changed().await.is_err() {
                return;
            }
        };
        let mut watching = false;
        let mut watching_federation = false;
        loop {
            if !watching {
                match plane.system.watch_connections(&plane.account_public).await {
                    Ok(events) => {
                        watching = true;
                        let connections = self.revoker.connections().clone();
                        let system = plane.system.clone();
                        tokio::spawn(async move { connections.follow(system, events).await });
                        log_event(
                            "ckbus.revocation.watching",
                            json!({ "account_public": plane.account_public }),
                        );
                    }
                    Err(error) => log_event(
                        "ckbus.revocation.watch_unavailable",
                        json!({
                            "reason": error.message,
                            "residual": "no connection is known to kick; the revocation list \
                                         alone closes a revoked user's connections",
                        }),
                    ),
                }
            }
            let current = self.plane().unwrap_or_else(|| plane.clone());
            if !watching_federation {
                if let Some(account) = &current.federation_account {
                    if let Ok(events) = current.system.watch_connections(account).await {
                        watching_federation = true;
                        let connections = self.revoker.connections().clone();
                        let system = current.system.clone();
                        tokio::spawn(async move { connections.follow(system, events).await });
                    }
                }
            }
            self.revoker.resume_all(&current).await;
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(period) => {}
            }
        }
    }
}

#[async_trait]
impl issuance::CensusReplacement for Area {
    fn prepare(&self, module_id: &str, previous: &CensusValue) -> Result<(), issuance::Refusal> {
        self.revoker
            .begin(&Target::from_census(module_id, previous))
            .map_err(|error| {
                issuance::Refusal::new(issuance::code::REVOCATION_UNWRITABLE, error.to_string())
            })
    }

    async fn revoke_damaged(
        &self,
        census_key: &str,
        credential_public: &str,
    ) -> Result<(), String> {
        let plane = self.plane().ok_or("revocation plane not ready")?;
        self.revoker
            .revoke_key(&plane, census_key, credential_public)
            .await
            .map_err(|error| error.to_string())
    }
}

/// Wraps the issuance handler with the census read that finds superseded credentials.
pub struct RevocationHandler<H> {
    inner: H,
    area: Arc<Area>,
    principals: Mutex<HashMap<RouteHandle, Option<Principal>>>,
}

impl<H> RevocationHandler<H> {
    pub fn new(inner: H, area: Arc<Area>) -> Self {
        Self {
            inner,
            area,
            principals: Mutex::new(HashMap::new()),
        }
    }

    fn principals(&self) -> std::sync::MutexGuard<'_, HashMap<RouteHandle, Option<Principal>>> {
        self.principals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The shared revocation state, so the spawn-stream consumer revokes through the
    /// same `Revoker` as the superseded-credential path: account JWT updates stay
    /// serialized in one place and every revocation keeps one durable progress record.
    pub fn area(&self) -> &Arc<Area> {
        &self.area
    }
}

/// The addressed census key for an eligible issuance request.
fn credential_key(body: &[u8], module_id: &str) -> Option<String> {
    let request = serde_json::from_slice::<Value>(body).ok()?;
    match request["method"].as_str()? {
        issuance::CREDENTIAL_OP => AccountNames::census_key(module_id).ok(),
        issuance::HUB_CREDENTIAL_OP
            if cortexkit_bus_naming::federation::is_hub_module(module_id) =>
        {
            Some(format!(
                "{}{module_id}",
                crate::bootstrap::census::HUB_PREFIX
            ))
        }
        _ => None,
    }
}

#[async_trait]
impl<H: ModuleHandler> ModuleHandler for RevocationHandler<H> {
    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        let principal = self
            .principals()
            .get(&ctx.route_handle())
            .cloned()
            .flatten();
        // Only an attested credential request can issue, and issuance answers every
        // other case (a Direct caller, bootstrap not finished) with its own refusal.
        let module_id = match principal {
            Some(Principal::Reserved { module_id }) => module_id,
            _ => return self.inner.handle(ctx, body).await,
        };
        let (Some(plane), Some(key)) = (self.area.plane(), credential_key(&body, &module_id))
        else {
            return self.inner.handle(ctx, body).await;
        };
        let lock = self.area.module_lock(&key);
        let _serialized = lock.lock().await;
        // Hub issuance checks the leaf link and signing key before reading the old credential.
        // Its replacement guard still requires a successful census read before writing.
        if !key.starts_with(crate::bootstrap::census::HUB_PREFIX) {
            if let Err(error) = plane.box_plane.census_get(&plane.names, &key).await {
                log_event(
                    "ckbus.revocation.census_unavailable",
                    json!({ "module_id": module_id, "reason": error.message }),
                );
                return HandlerOutcome::Error {
                    code: CENSUS_UNAVAILABLE.to_string(),
                    message: format!(
                        "the census entry for {module_id} could not be read, so a credential \
                         it names could not be revoked once superseded; nothing was issued: {}",
                        error.message
                    ),
                };
            }
        }
        let outcome = self.inner.handle(ctx, body).await;
        // Even a failed census write can have a durable predecessor revocation.
        self.area.wake.notify_one();
        outcome
    }

    async fn on_hello_ack(&self, ack: &ModuleHelloAckBody) {
        self.inner.on_hello_ack(ack).await;
    }

    /// Drops the callers of routes that ended with the old connection, as issuance does.
    async fn check_resume(&self, handle: &ModuleHandle) -> Result<(), ResumeRefused> {
        self.principals().clear();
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
        self.principals()
            .insert(request.handle, request.principal.clone());
        self.inner.on_bind(request).await
    }

    async fn on_bound(&self, handle: &RouteHandle) {
        self.inner.on_bound(handle).await;
    }

    async fn health(&self) -> HealthReport {
        self.inner.health().await
    }

    async fn on_route_gone(&self, handle: &RouteHandle) {
        self.principals().remove(handle);
        self.inner.on_route_gone(handle).await;
    }
}

/// What `main.rs` serves once revocation is wired.
pub struct Wired<H> {
    pub manifest: ModuleManifest,
    pub handler: RevocationHandler<H>,
}

/// The one wiring call: wraps the issuance handler and starts the driving task over the
/// store root's progress records and bootstrap's `Ready`. `period` is the sentinel
/// period, the retry interval of every deferral.
pub fn wire<H: ModuleHandler>(
    wired: issuance::handler::Wired<H>,
    credentials: Arc<Credentials>,
    store_root: &Path,
    ready: watch::Receiver<Option<Arc<Ready>>>,
    period: Duration,
) -> Wired<IssuanceHandler<H>> {
    let revoker = Arc::new(Revoker::new(
        credentials,
        store_root,
        Arc::new(Connections::default()),
    ));
    let area = Arc::new(Area::new(revoker, ready));
    wired.handler.issuance().set_replacement_guard(area.clone());
    tokio::spawn(area.clone().run(period));
    Wired {
        manifest: wired.manifest,
        handler: RevocationHandler::new(wired.handler, area),
    }
}
