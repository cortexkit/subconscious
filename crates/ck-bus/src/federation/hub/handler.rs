//! The hub operations exposed to the daemon, the `peer-sharing/v1` share declaration,
//! and the hub's `fed.` entries in health. The watch, the report of a taken port and the
//! TLS signature answer only the hub instance's wrapper (`reserved:nats-hub`). The identity read answers Callosum;
//! leaf issue answers paired computers through Callosum, and hub status also answers
//! direct callers.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use subc_client_rs::{
    BindDecision, HandlerOutcome, ModuleHandle, ModuleHandler, RequestCtx, ResumeRefused,
    RouteBindRequest, RouteHandle, ScopeCallError, ScopeSyncReply, UpgradeNotice,
};
use subc_protocol::{
    manifest::{
        CapabilityDeclarations, ManagementOperation, ManagementOperationKind, ModuleManifest,
        OperationDelivery, ProviderRole,
    },
    session::{HealthReport, HealthStatus},
    ModuleHelloAckBody, Principal,
};

use super::{
    area::{
        HubArea, MemoryStep, Refusal, RenewRefusal, RenewReply, RenewRequest, MEMORY_NOT_READY,
    },
    hub_share, issue_code, tls_code, CALLOSUM_MODULE, FED_COMPUTER_HARNESS_PREFIX,
    HUB_IDENTITY_READ_OP, HUB_LEAF_ISSUE_OP, HUB_MEMORY_OP, HUB_PORT_TAKEN_OP,
    HUB_RENEW_CAPABILITY, HUB_RENEW_OP, HUB_SERVER_MODULE, HUB_SERVER_WATCH_OP, HUB_STATUS_OP,
    HUB_TLS_SIGN_OP, OWN_HUB_READ_OP, PEER_SHARING_ROLE,
};
use crate::federation::leaf::{
    area::{log_event, LeafArea},
    hub::is_hex,
};

/// `ckbus.hub_identity_read` and `ckbus.own_hub_read` refuse with this retryable code while
/// ck-bus can't yet tell which hub certificate it serves (see `HubArea::identity_json`).
const HUB_IDENTITY_NOT_READY: &str = "not_ready";
/// What `ckbus.own_hub_read` answers when the record of the hub can't be read.
const OWN_HUB_UNREADABLE: &str = "hub_record_unreadable";
/// The view and record normally load within a second of a start.
const HUB_IDENTITY_RETRY_AFTER_MS: u64 = 1_000;
const FONSOS_MODULE: &str = "entorhinal";

/// Who opened a route: the daemon's principal and the opener's harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub principal: Option<Principal>,
    pub harness: String,
}

/// Adds the hub ops to ck-bus's management surface (`ckbus.hub_server_watch` as a
/// watch) and declares the `peer-sharing/v1` share for paired computers.
pub fn advertise(mut manifest: ModuleManifest) -> ModuleManifest {
    for role in &mut manifest.provides {
        if let ProviderRole::ManagementSurface { operations, .. } = role {
            for (name, description) in [
                (
                    HUB_SERVER_WATCH_OP,
                    "the hub listener for the hub instance, for reserved:nats-hub only",
                ),
                (
                    HUB_PORT_TAKEN_OP,
                    "moves the hub off a port another program holds, for reserved:nats-hub only",
                ),
                (
                    HUB_TLS_SIGN_OP,
                    "one hub listener TLS signature, for reserved:nats-hub only",
                ),
                (
                    HUB_IDENTITY_READ_OP,
                    "this computer's hub certificate pin and leaf port, for reserved:callosum",
                ),
                (
                    OWN_HUB_READ_OP,
                    "the hub that this computer had last, for reserved:callosum",
                ),
                (
                    HUB_LEAF_ISSUE_OP,
                    "a paired computer's hub leaf credential, through callosum's re-export",
                ),
                (HUB_STATUS_OP, "the selected hub and its leaf link state"),
                (
                    HUB_RENEW_OP,
                    "make a hub with no other computer logins new, for reserved:entorhinal",
                ),
                (
                    HUB_MEMORY_OP,
                    "manage the shared-memory streams, for reserved:magic-context",
                ),
            ] {
                operations.push(ManagementOperation {
                    name: name.to_string(),
                    kind: ManagementOperationKind::Query,
                    description: Some(description.to_string()),
                });
            }
        }
    }
    manifest
        .capabilities
        .get_or_insert_with(|| CapabilityDeclarations {
            provides: Vec::new(),
            requires: Vec::new(),
            must_never_reach: Vec::new(),
        })
        .provides
        .extend(["hub-memory-box/v1".into(), HUB_RENEW_CAPABILITY.into()]);
    manifest
        .operation_delivery
        .insert(HUB_SERVER_WATCH_OP.to_string(), OperationDelivery::WATCH);
    let mut declaration = Map::new();
    declaration.insert("shares".to_string(), json!([hub_share()]));
    manifest
        .role_declarations
        .insert(PEER_SHARING_ROLE.to_string(), declaration);
    manifest
}

/// The paired computer a forwarded call comes from: callosum's principal with harness
/// `fed-computer:<fingerprint>`. Anything else is `None`.
pub fn forwarded_computer(caller: Option<&Caller>) -> Option<String> {
    let caller = caller?;
    if !reserved(caller.principal.as_ref(), CALLOSUM_MODULE) {
        return None;
    }
    let fingerprint = caller.harness.strip_prefix(FED_COMPUTER_HARNESS_PREFIX)?;
    is_hex(fingerprint, 32).then(|| fingerprint.to_string())
}

fn reserved(principal: Option<&Principal>, module: &str) -> bool {
    matches!(principal, Some(Principal::Reserved { module_id }) if module_id == module)
}

fn error(code: &str, message: impl Into<String>) -> HandlerOutcome {
    HandlerOutcome::Error {
        code: code.to_string(),
        message: message.into(),
    }
}

fn answer_json(result: Value) -> HandlerOutcome {
    HandlerOutcome::Response(
        serde_json::to_vec(&json!({ "result": result })).expect("an answer encodes"),
    )
}

fn refused(refusal: Refusal) -> HandlerOutcome {
    error(refusal.code, refusal.message)
}

/// Answers a hub op, or `None` for any other request.
pub async fn answer(
    area: &Arc<HubArea>,
    leaf: &LeafArea,
    caller: Option<&Caller>,
    ctx: &RequestCtx,
    body: &[u8],
) -> Option<HandlerOutcome> {
    let request: Value = serde_json::from_slice(body).ok()?;
    match request.get("method").and_then(Value::as_str)? {
        HUB_SERVER_WATCH_OP => {
            let principal = caller.and_then(|caller| caller.principal.as_ref());
            if !reserved(principal, HUB_SERVER_MODULE) {
                return refuse(caller, HUB_SERVER_WATCH_OP, "reserved:nats-hub");
            }
            Some(serve_watch(area, ctx).await)
        }
        // Parse the original bytes for renewal. Parsing into a Value first would silently
        // collapse duplicate members, including duplicate expected hub ids.
        HUB_RENEW_OP => Some(renew_answer(area, caller, body).await),
        _ => query(area, leaf, caller, &request).await,
    }
}

fn refuse(caller: Option<&Caller>, method: &str, who: &str) -> Option<HandlerOutcome> {
    log_event(
        "ckbus.federation.refused",
        json!({
            "op": method,
            "principal": format!("{:?}", caller.and_then(|caller| caller.principal.as_ref())),
            "harness": caller.map(|caller| caller.harness.clone()),
        }),
    );
    Some(error(
        issue_code::NOT_ADMITTED,
        format!("{method} answers only {who}"),
    ))
}

/// The local hub link, plus `hub_setup_error` for a direct caller and for callosum itself
/// while the hub that should run here can't start: what to tell the person. It can name a
/// folder of this computer, so other computers don't get it. Plus `leaf_grant_digest` for a
/// paired computer this hub issued a leaf credential to: what its permissions would be in a
/// credential issued now. Only that computer is told, and only about itself.
fn status(area: &HubArea, leaf: &LeafArea, caller: Option<&Caller>) -> Option<HandlerOutcome> {
    let callosum =
        caller.is_some_and(|caller| reserved(caller.principal.as_ref(), CALLOSUM_MODULE));
    // Fonsos and Projects asks which hub this computer has chosen, also while that hub
    // can't be reached.
    let fonsos = caller.is_some_and(|caller| reserved(caller.principal.as_ref(), FONSOS_MODULE));
    let direct = caller.is_some_and(|caller| matches!(caller.principal, Some(Principal::Direct)));
    if !direct && !callosum && !fonsos {
        return refuse(
            caller,
            HUB_STATUS_OP,
            "a direct caller, reserved:callosum or reserved:entorhinal",
        );
    }
    let mut status = leaf.hub_status().to_json();
    let for_another_computer = caller
        .is_some_and(|caller| callosum && caller.harness.starts_with(FED_COMPUTER_HARNESS_PREFIX));
    if !for_another_computer && !fonsos {
        if let Some(error) = area.setup_failure() {
            status["hub_setup_error"] = json!(error);
        }
    }
    if let Some(digest) =
        forwarded_computer(caller).and_then(|computer| area.leaf_grant_digest(&computer))
    {
        status["leaf_grant_digest"] = json!(digest);
    }
    Some(answer_json(status))
}

fn not_ready() -> HandlerOutcome {
    HandlerOutcome::ErrorWithDetail {
        code: HUB_IDENTITY_NOT_READY.to_string(),
        message: "ck-bus has not loaded its hub view and record since it started, or its hub gets \
                  a new key first; try again shortly"
            .to_string(),
        detail: json!({ "retry_after_ms": HUB_IDENTITY_RETRY_AFTER_MS }),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewEnvelope {
    method: String,
    params: RenewRequest,
}

pub(crate) async fn renew_answer(
    area: &HubArea,
    caller: Option<&Caller>,
    body: &[u8],
) -> HandlerOutcome {
    hub_renew(area, caller, || serde_json::from_slice(body).ok()).await
}

async fn hub_renew(
    area: &HubArea,
    caller: Option<&Caller>,
    parse: impl FnOnce() -> Option<RenewEnvelope>,
) -> HandlerOutcome {
    let refused = |code: &str, outcome| {
        log_event(
            "ckbus.federation.hub_renew_refused",
            json!({ "code": code }),
        );
        outcome
    };
    if !reserved(
        caller.and_then(|caller| caller.principal.as_ref()),
        FONSOS_MODULE,
    ) {
        return refused(
            issue_code::NOT_ADMITTED,
            error(
                issue_code::NOT_ADMITTED,
                format!("{HUB_RENEW_OP} answers only reserved:{FONSOS_MODULE}"),
            ),
        );
    }
    let Some(request) =
        parse().filter(|request| request.method == HUB_RENEW_OP && request.params.valid())
    else {
        return refused(issue_code::BAD_REQUEST, error(issue_code::BAD_REQUEST,
            "ckbus.hub_renew requires a printable request_key, a lowercase hub pin and a restore reason"));
    };
    match area.request_renewal(request.params).await {
        Ok(RenewReply::Renewing) => answer_json(json!({ "state": "renewing" })),
        Ok(RenewReply::Renewed(id)) => answer_json(json!({ "state": "renewed", "hub_id": id })),
        Err(refusal) => {
            let code = refusal.code();
            let outcome = match refusal {
                RenewRefusal::NotReady => not_ready(),
                RenewRefusal::Renewing => HandlerOutcome::ErrorWithDetail {
                    code: code.into(),
                    message: "another hub renewal is in progress; try again shortly".into(),
                    detail: json!({ "retry_after_ms": HUB_IDENTITY_RETRY_AFTER_MS }),
                },
                RenewRefusal::Elsewhere => error(code, "the hub row does not name this computer"),
                RenewRefusal::InUse => error(code, "another computer has a login for this hub"),
                RenewRefusal::Changed(hub_id) => HandlerOutcome::ErrorWithDetail {
                    code: code.into(),
                    message: "the hub id has changed".into(),
                    detail: json!({ "hub_id": hub_id }),
                },
                RenewRefusal::VaultTooOld => {
                    error(code, "the vault does not support hub TLS rotation")
                }
            };
            refused(code, outcome)
        }
    }
}

async fn hub_memory(
    area: &HubArea,
    caller: Option<&Caller>,
    params: &Value,
) -> Option<HandlerOutcome> {
    if !reserved(
        caller.and_then(|caller| caller.principal.as_ref()),
        "magic-context",
    ) {
        return refuse(caller, HUB_MEMORY_OP, "reserved:magic-context");
    }
    let step = match params.as_object() {
        Some(object) if object.is_empty() => MemoryStep::Read,
        Some(object) if object.len() == 1 => match object.get("step").and_then(Value::as_str) {
            Some("change_over") => MemoryStep::ChangeOver,
            Some("delete_old") => MemoryStep::DeleteOld,
            _ => {
                return Some(error(
                    issue_code::BAD_REQUEST,
                    "unknown ckbus.hub_memory step",
                ))
            }
        },
        _ => {
            return Some(error(
                issue_code::BAD_REQUEST,
                "ckbus.hub_memory expects only an optional step",
            ))
        }
    };
    Some(match area.hub_memory(step).await {
        Ok(reply) => answer_json(reply),
        Err(refusal) if refusal.code == MEMORY_NOT_READY => HandlerOutcome::ErrorWithDetail {
            code: refusal.code.to_owned(),
            message: refusal.message,
            detail: json!({"retry_after_ms": HUB_IDENTITY_RETRY_AFTER_MS}),
        },
        Err(refusal) => refused(refusal),
    })
}

/// Answers the hub ops that reply once, or `None` for any other request.
pub async fn query(
    area: &HubArea,
    leaf: &LeafArea,
    caller: Option<&Caller>,
    request: &Value,
) -> Option<HandlerOutcome> {
    let method = request.get("method").and_then(Value::as_str)?;
    let principal = caller.and_then(|caller| caller.principal.as_ref());
    let not_admitted = |who: &str| refuse(caller, method, who);
    let params = &request["params"];
    match method {
        HUB_STATUS_OP => status(area, leaf, caller),
        HUB_MEMORY_OP => hub_memory(area, caller, params).await,
        HUB_RENEW_OP => Some(
            hub_renew(area, caller, || {
                serde_json::from_value(request.clone()).ok()
            })
            .await,
        ),
        HUB_TLS_SIGN_OP => {
            if !reserved(principal, HUB_SERVER_MODULE) {
                return not_admitted("reserved:nats-hub");
            }
            let (Some(message), Some(scheme)) = (
                params.get("message_b64").and_then(Value::as_str),
                params.get("scheme").and_then(Value::as_str),
            ) else {
                return Some(error(
                    tls_code::BAD_REQUEST,
                    "ckbus.hub_tls_sign requires params.message_b64 and params.scheme",
                ));
            };
            let outcome = area.tls_sign(message, scheme).await;
            if let Err(refusal) = &outcome {
                // Logged by code only: a handshake flood must not flood the log with
                // its messages.
                log_event(
                    "ckbus.federation.hub_tls_sign_refused",
                    json!({ "code": refusal.code }),
                );
            }
            Some(outcome.map_or_else(refused, answer_json))
        }
        HUB_PORT_TAKEN_OP => {
            if !reserved(principal, HUB_SERVER_MODULE) {
                return not_admitted("reserved:nats-hub");
            }
            let (Some(generation), Some(port)) = (
                params.get("generation").and_then(Value::as_u64),
                params
                    .get("port")
                    .and_then(Value::as_u64)
                    .and_then(|port| u16::try_from(port).ok()),
            ) else {
                return Some(error(
                    issue_code::BAD_REQUEST,
                    "ckbus.hub_port_taken requires params.generation and params.port",
                ));
            };
            let changed = area.port_taken(generation, port).await;
            Some(answer_json(json!({ "changed": changed })))
        }
        HUB_IDENTITY_READ_OP => {
            if !reserved(principal, CALLOSUM_MODULE) {
                return not_admitted("reserved:callosum");
            }
            // Retryable, so callosum keeps its pin instead of reading a withdrawal.
            Some(area.identity_json().map_or_else(not_ready, answer_json))
        }
        OWN_HUB_READ_OP => {
            if !reserved(principal, CALLOSUM_MODULE) {
                return not_admitted("reserved:callosum");
            }
            Some(match area.own_hub_json() {
                Ok(answer) => answer.map_or_else(not_ready, answer_json),
                Err(reason) => error(OWN_HUB_UNREADABLE, &reason),
            })
        }
        HUB_LEAF_ISSUE_OP => {
            let Some(fingerprint) = forwarded_computer(caller) else {
                return not_admitted("a paired computer through reserved:callosum");
            };
            let Some(leaf_nkey) = params.get("leaf_nkey").and_then(Value::as_str) else {
                return Some(error(
                    issue_code::BAD_REQUEST,
                    "ckbus.hub_leaf_issue requires params.leaf_nkey",
                ));
            };
            let outcome = area.leaf_issue(&fingerprint, leaf_nkey).await;
            if let Err(refusal) = &outcome {
                log_event(
                    "ckbus.federation.hub_leaf_issue_refused",
                    json!({
                        "fingerprint": fingerprint,
                        "code": refusal.code,
                        "detail": refusal.message,
                    }),
                );
            }
            Some(outcome.map_or_else(refused, |jwt| answer_json(json!({ "jwt": jwt }))))
        }
        _ => None,
    }
}

async fn serve_watch(area: &Arc<HubArea>, ctx: &RequestCtx) -> HandlerOutcome {
    tokio::select! {
        _ = ctx.cancelled() => {}
        _ = send_states(area, |body| async { ctx.emit(body).await.is_ok() }) => {}
    }
    HandlerOutcome::Streamed
}

/// Waits for the first listener decision, then sends it and each later state until `send`
/// says that nobody takes them any more. The area learns what was sent.
pub(crate) async fn send_states<F: Future<Output = bool>>(
    area: &Arc<HubArea>,
    send: impl Fn(Vec<u8>) -> F,
) {
    let mut states = area.subscribe();
    let watch = area.watch_opened();
    loop {
        let state = states.borrow_and_update().clone();
        if let Some(json) = state.watch_json() {
            let body = serde_json::to_vec(&json!({ "result": json })).expect("a hub state encodes");
            watch.sending(&state);
            if !send(body).await {
                return;
            }
            watch.sent(&state);
        }
        if states.changed().await.is_err() {
            return;
        }
    }
}

/// Wraps the module's handler with the hub ops.
pub struct HubHandler<H> {
    inner: H,
    area: Arc<HubArea>,
    leaf: Arc<LeafArea>,
    callers: Mutex<HashMap<RouteHandle, Caller>>,
}

impl<H> HubHandler<H> {
    pub fn new(inner: H, area: Arc<HubArea>, leaf: Arc<LeafArea>) -> Self {
        Self {
            inner,
            area,
            leaf,
            callers: Mutex::new(HashMap::new()),
        }
    }

    fn callers(&self) -> std::sync::MutexGuard<'_, HashMap<RouteHandle, Caller>> {
        self.callers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl<H: ModuleHandler> ModuleHandler for HubHandler<H> {
    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        let caller = self.callers().get(&ctx.route_handle()).cloned();
        match answer(&self.area, &self.leaf, caller.as_ref(), &ctx, &body).await {
            Some(outcome) => outcome,
            None => self.inner.handle(ctx, body).await,
        }
    }

    async fn on_hello_ack(&self, ack: &ModuleHelloAckBody) {
        self.inner.on_hello_ack(ack).await;
    }

    /// Drops the callers of routes that ended with the old connection, as issuance does.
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
        self.callers().insert(
            request.handle,
            Caller {
                principal: request.principal.clone(),
                harness: request.identity.harness.clone(),
            },
        );
        self.inner.on_bind(request).await
    }

    async fn on_bound(&self, handle: &RouteHandle) {
        self.inner.on_bound(handle).await;
    }

    /// The wrapped answer, with the hub's `fed.` entries added to its metrics. Status,
    /// detail and every existing metric are passed through unchanged. A hub that should run
    /// here and can't start gives a report without a trouble of its own its sentence.
    async fn health(&self) -> HealthReport {
        let mut report = self.inner.health().await;
        let fed = self.area.health_metrics();
        match report.metrics.as_mut() {
            Some(Value::Object(metrics)) => metrics.extend(fed),
            Some(_) => {}
            None => report.metrics = Some(Value::Object(fed)),
        }
        if report.status == HealthStatus::Ok {
            if let Some(error) = self.area.setup_failure() {
                report.summary = Some(error);
            }
        }
        report
    }

    async fn on_route_gone(&self, handle: &RouteHandle) {
        self.callers().remove(handle);
        self.inner.on_route_gone(handle).await;
    }
}
