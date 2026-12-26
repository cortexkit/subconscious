//! Opt-in module configuration delivery. See [`ModuleHandler`] for lifecycle hooks.
//!
//! Only an absent `config.gate` capability permits the existing file reader.
//! Refusals retain the last applied view; no approved view is represented without
//! inventing empty configuration bytes. Anchor-pending reports retry on the next
//! `config.changed` hint. Review and apply hooks never occupy the frame reader.
//! Decoded views retain unrecognized source names in [`ConfigView::source_layers`]
//! but the SDK does not pass them to review or apply hooks.
//!
//! # A small module adopting the gate
//!
//! The hooks below are the entire adoption; an existing `handle` is unchanged.
//! The declaration's user path is provided by the module's startup configuration.
//! The review function uses only supplied bytes and the supplied old view.
//! [`parse_layer`] reads settings bytes with the same rules as the daemon.
//!
//! ```no_run
//! use async_trait::async_trait;
//! use serde_json::json;
//! use std::sync::Mutex;
//! use subc_client_rs::{ModuleHandler, RequestCtx, HandlerOutcome, config::*};
//!
//! struct Counter { user_file: String, value: Mutex<serde_json::Value> }
//! fn schema() -> serde_json::Value {
//!     json!({"$schema":"https://json-schema.org/draft/2020-12/schema",
//!       "type":"object","unevaluatedProperties":false,"properties":{"count":{"type":"integer",
//!       "description":"Counter value","default":0,"x-ck-apply":"live",
//!       "x-ck-layers":["user"]}}})
//! }
//! fn review(request: ConfigReviewRequest) -> Result<ConfigReviewReply, String> {
//!     let schema = Schema::new(schema()).map_err(|e| format!("{e:?}"))?;
//!     let layers = request.layers.iter().filter_map(|l| l.bytes.as_ref().map(|b| (l,b)))
//!         .map(|(l,b)| Ok(LayerValue::new(l.layer.known_layer().ok_or("unknown layer")?,
//!             parse_layer(b).map_err(|_| "invalid settings layer")?)))
//!         .collect::<Result<Vec<_>, &str>>().map_err(str::to_owned)?;
//!     let tuple = schema.review_tuple(&layers, &ValidationContext::new("counter", None))
//!         .map_err(|_| "invalid counter configuration")?;
//!     let old = request.base.as_ref().map(|v| v.effective.clone()).unwrap_or(json!({"count":null}));
//!     let old_source = request.base.as_ref().and_then(|v| v.sources.get("/count")).copied().unwrap_or(Layer::Default);
//!     if old["count"] == tuple.effective["count"] && old_source == tuple.sources["/count"] {
//!         return Ok(ConfigReviewReply::new(vec![], vec![]));
//!     }
//!     let mut field = FieldChange::new("counter", "/count", RecordedValue::new(old["count"].clone()),
//!         RecordedValue::new(tuple.effective["count"].clone()), ApplyKind::Live);
//!     field.old_source = old_source;
//!     field.new_source = tuple.sources["/count"];
//!     Ok(ConfigReviewReply::new(vec![field], vec![]))
//! }
//! #[async_trait]
//! impl ModuleHandler for Counter {
//!     async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
//!         HandlerOutcome::Response(body)
//!     }
//!     fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
//!         Some(ConfigDeclareRequest::new(schema(), &self.user_file, vec![]))
//!     }
//!     async fn config_review(&self, request: ConfigReviewRequest) -> ConfigReviewReply {
//!         review(request).unwrap_or_else(|reason| ConfigReviewReply::new(vec![],
//!             vec![ConfigReviewRefusal::new("value_invalid", vec!["/count".into()], vec![reason])]))
//!     }
//!     async fn config_apply(&self, view: ConfigView) -> Result<(), Vec<String>> {
//!         *self.value.lock().unwrap() = view.effective; Ok(())
//!     }
//!     async fn config_files(&self) {
//!         // This path is used only with an older daemon, never on a refusal.
//!         if let Ok(bytes) = std::fs::read(&self.user_file) {
//!             if let Ok(value) = parse_layer(&bytes) { *self.value.lock().unwrap() = value; }
//!         }
//!     }
//!     async fn on_config_state(&self, state: ConfigState) { eprintln!("{}", state.as_str()); }
//! }
//! # let _ = Counter { user_file: "counter.json".into(), value: Mutex::new(json!({"count":0})) };
//! ```

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    sync::{Arc, OnceLock},
    time::Duration,
};

use serde::{de::DeserializeOwned, Serialize};
use subc_protocol::{
    fleet_settings::FLEET_DELIVER_OP, session::ModuleControlRequestFromModule, ErrorBody, Frame,
    FrameType,
};
use tokio::{
    sync::{oneshot, Notify},
    time::Instant,
};

use crate::{
    ModuleHandle, ModuleHandleShared, ModuleHandler, RequestDispatcher, CATALOG_UPDATE_TIMEOUT,
};
pub use subc_config::{
    parse_layer, ApplyKind, LayerParseError, LayerValue, RecordedValue, Schema, ValidationContext,
};
pub use subc_protocol::config::*;
pub use subc_protocol::fleet_settings::{FleetDeliverRequest, FleetDeliverResponse};

/// A module whose settings request got no answer in time asks again after this
/// long, then after twice as long each time, up to [`LONGEST_UNANSWERED_WAIT`].
const FIRST_UNANSWERED_WAIT: Duration = Duration::from_secs(5);
const LONGEST_UNANSWERED_WAIT: Duration = Duration::from_secs(60);

/// The bytes available after a refusal. Absence is not permission to read files.
// The view is held inline: boxing it would change this published variant's type.
#[allow(clippy::large_enum_variant)]
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigAvailability {
    NoApprovedConfig,
    LastView(ConfigView),
}

/// Wire status or refusal, with the module's retained view where applicable.
/// `ConfigGated` with `NoApprovedConfig` carries the original refusal but no bytes.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum ConfigState {
    Unstamped(ConfigView),
    Pending(ConfigView),
    Active(ConfigView),
    Failed {
        view: ConfigAvailability,
        reasons: Vec<String>,
    },
    ConfigGated {
        view: ConfigAvailability,
        refusal: ErrorBody,
    },
    NotDeliveryTarget {
        view: ConfigAvailability,
        refusal: ErrorBody,
    },
    AnchorPending {
        view: ConfigAvailability,
        refusal: ErrorBody,
    },
}

impl ConfigState {
    /// The daemon's status or refusal spelling, without configuration values.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Unstamped(_) => "unstamped",
            Self::Pending(_) => "pending",
            Self::Active(_) => "active",
            Self::Failed { .. } => "failed",
            Self::ConfigGated { .. } => "config_gated",
            Self::NotDeliveryTarget { .. } => "not_delivery_target",
            Self::AnchorPending { .. } => "anchor_pending",
        }
    }
}

/// Non-status errors never authorize a fallback. Refusals preserve extension data.
#[non_exhaustive]
#[derive(Debug)]
pub enum ConfigError {
    Refused(ErrorBody),
    Protocol(String),
    /// The daemon didn't answer in time. That isn't a refusal: the request for
    /// settings is repeated until the daemon answers it.
    Timeout,
    ConnectionClosed,
}
impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(body) => write!(f, "{}: {}", body.code, body.message),
            Self::Protocol(message) => f.write_str(message),
            Self::Timeout => f.write_str("config request timed out"),
            Self::ConnectionClosed => f.write_str("config connection closed"),
        }
    }
}
impl Error for ConfigError {}

/// A fleet settings delivery did not get a usable success reply.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConfigFleetDeliverError {
    /// The daemon did not advertise `config.fleet_deliver` in HELLO_ACK. Nothing was sent.
    NotAdvertised,
    /// A whole-call refusal, preserving the code, message and any detail. The
    /// daemon changes nothing on a refusal. A `config_busy` refusal can be retried.
    Refused(ErrorBody),
    /// The request could not be sent, the connection closed, or the deadline elapsed.
    /// The delivery may already have been applied.
    ConnectionLost,
    /// The request could not be encoded or the reply could not be decoded.
    /// A bad reply does not establish whether the delivery was applied.
    Protocol(String),
}

impl fmt::Display for ConfigFleetDeliverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAdvertised => f.write_str("daemon did not advertise config.fleet_deliver"),
            Self::Refused(body) => write!(f, "{}: {}", body.code, body.message),
            Self::ConnectionLost => {
                f.write_str("config.fleet_deliver lost its reply; outcome unknown")
            }
            Self::Protocol(message) => write!(f, "config.fleet_deliver protocol error: {message}"),
        }
    }
}
impl Error for ConfigFleetDeliverError {}

impl ConfigFleetDeliverError {
    fn from_config_error(error: ConfigError) -> Self {
        match error {
            ConfigError::Refused(body) => Self::Refused(body),
            ConfigError::Protocol(message) => Self::Protocol(message),
            ConfigError::ConnectionClosed | ConfigError::Timeout => Self::ConnectionLost,
        }
    }
}

#[derive(Default)]
pub(crate) struct Session {
    pub(crate) declaration: OnceLock<ConfigDeclareRequest>,
    declaration_problems: OnceLock<ConfigViewProblems>,
    changed: Notify,
    projects: std::sync::Mutex<BTreeSet<Option<String>>>,
    pub(crate) stop: tokio_util::sync::CancellationToken,
}

impl Session {
    fn enqueue_refresh(&self, project_id: Option<String>) {
        self.projects
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(project_id);
        self.changed.notify_one();
    }
}

impl ModuleHandle {
    /// Deliver signed fleet settings and the fleet's device keys over this connection.
    ///
    /// The daemon accepts deliveries only from the reserved module that keeps the
    /// fleet's device keys, on the connection of the process it currently supervises.
    /// Seeing the operation in HELLO_ACK does not grant permission. A successful
    /// reply can include records the daemon refused or is still waiting to apply.
    ///
    /// The SDK does not retry. Retry `config_busy` once the conflict clears. If
    /// the operation was not advertised, retry only on a connection that advertises
    /// it. If the reply is lost or unreadable, do not assume nothing changed: the
    /// daemon may have applied the delivery, and the protocol does not guarantee
    /// that replaying an identical request is a no-op.
    pub async fn config_fleet_deliver(
        &self,
        request: FleetDeliverRequest,
    ) -> Result<FleetDeliverResponse, ConfigFleetDeliverError> {
        let shared = self.shared();
        if !shared.supports_fleet_deliver {
            return Err(ConfigFleetDeliverError::NotAdvertised);
        }
        let request = ModuleControlRequestFromModule::FleetDeliver(request);
        call(&shared, &request, FLEET_DELIVER_OP)
            .await
            .and_then(decode)
            .map_err(ConfigFleetDeliverError::from_config_error)
    }

    /// Settings diagnostics from `config.declare` on this connection, once received.
    /// An older daemon's empty receipt has no problems or coverage information.
    pub fn config_declaration_problems(&self) -> Option<ConfigViewProblems> {
        self.shared().config.declaration_problems.get().cloned()
    }

    /// Queue a configuration refresh for a named project on this connection.
    ///
    /// Returns `false` if the module has no config declaration, the connection
    /// is closed, or the daemon did not advertise `config.gate`. `true` means
    /// queued, not fetched or applied. Queued refreshes for the same project
    /// coalesce, including those triggered by `config.changed`.
    ///
    /// Errors arrive through [`ModuleHandler::on_project_config_error`]. The
    /// `config_gated`, `not_delivery_target`, and `anchor_pending` refusals
    /// instead go to [`ModuleHandler::on_config_state`].
    ///
    /// This does not check project support before sending `config.get`; use
    /// [`Self::daemon_supports`] to check capabilities advertised in HELLO_ACK.
    pub fn refresh_project_config(&self, project_id: impl Into<String>) -> bool {
        self.enqueue_config_refresh(Some(project_id.into()))
    }

    /// Queue a refresh of the module's default config view. Returns `false`
    /// if config is unavailable or the connection is fenced for a daemon upgrade.
    pub fn refresh_config(&self) -> bool {
        self.enqueue_config_refresh(None)
    }

    fn enqueue_config_refresh(&self, project_id: Option<String>) -> bool {
        let shared = self.shared();
        let session = &shared.config;
        let state = shared.lock_inner();
        if session.declaration.get().is_none()
            || state.closed
            || state.upgrade.fenced()
            || !shared
                .daemon_capabilities
                .iter()
                .any(|capability| capability == CONFIG_GATE_CAPABILITY)
        {
            return false;
        }
        session.enqueue_refresh(project_id);
        true
    }
}

pub(crate) fn start<H: ModuleHandler>(
    handle: ModuleHandle,
    handler: Arc<H>,
    dispatcher: &RequestDispatcher,
) {
    let shared = handle.shared();
    let Some(declaration) = shared.config.declaration.get().cloned() else {
        return;
    };
    dispatcher.spawn(async move {
        tokio::select! {
            () = shared.config.stop.cancelled() => {},
            () = run(handle, handler, declaration) => {},
        }
    });
}

async fn run<H: ModuleHandler>(
    handle: ModuleHandle,
    handler: Arc<H>,
    declaration: ConfigDeclareRequest,
) {
    let shared = handle.shared();
    if !handle.daemon_supports(CONFIG_GATE_CAPABILITY) {
        handler.config_files().await;
        return;
    }
    let mut deliveries = BTreeMap::new();
    // The daemon sends a hint only when settings change. So a request that it
    // was too busy to answer is repeated here; without that, a module that starts
    // while the computer is busy would wait for its settings for good.
    let mut unanswered = BTreeMap::<Option<String>, Unanswered>::new();
    let delivery = deliveries.entry(None).or_insert_with(Delivery::default);
    // A declaration refusal still consumes the one declaration on this
    // connection. Future hints fetch again, never declare a second time.
    let fetched = match call(&handle.shared(), &declaration, CONFIG_DECLARE_OP).await {
        Ok(body) => {
            // Optional diagnostics must not stop delivery if a peer sends an
            // unrecognized shape. The call already checked the operation tag.
            if let Ok(reply) = decode::<ConfigDeclareReply>(body) {
                let _ = shared.config.declaration_problems.set(reply.problems);
            }
            delivery.refresh(&handle, &*handler, None).await
        }
        Err(error) => {
            // The daemon reads the requests of a connection in order, so it has
            // the declaration by the time it reads the next `config.get`.
            let fetched = Fetched::from(&error);
            delivery.error(&*handler, None, error).await;
            fetched
        }
    };
    Unanswered::note(&mut unanswered, None, fetched);
    loop {
        let next = unanswered.values().map(|request| request.again).min();
        tokio::select! {
            () = shared.config.changed.notified() => {}
            () = async {
                match next {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
        let mut projects = std::mem::take(
            &mut *shared
                .config
                .projects
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        let now = Instant::now();
        projects.extend(
            unanswered
                .iter()
                .filter(|(_, request)| request.again <= now)
                .map(|(project, _)| project.clone()),
        );
        for project in projects {
            let fetched = deliveries
                .entry(project.clone())
                .or_insert_with(Delivery::default)
                .refresh(&handle, &*handler, project.clone())
                .await;
            Unanswered::note(&mut unanswered, project, fetched);
        }
    }
}

/// Whether the daemon answered a request for settings, with a view or a refusal.
#[derive(Clone, Copy, PartialEq)]
enum Fetched {
    Answered,
    NoAnswer,
}

impl From<&ConfigError> for Fetched {
    fn from(error: &ConfigError) -> Self {
        match error {
            ConfigError::Timeout => Self::NoAnswer,
            _ => Self::Answered,
        }
    }
}

/// A request for settings that the daemon hasn't answered in time.
struct Unanswered {
    wait: Duration,
    again: Instant,
}

impl Unanswered {
    fn note(all: &mut BTreeMap<Option<String>, Self>, project: Option<String>, fetched: Fetched) {
        let before = all.remove(&project);
        if fetched == Fetched::NoAnswer {
            let wait = before.map_or(FIRST_UNANSWERED_WAIT, |request| {
                (request.wait * 2).min(LONGEST_UNANSWERED_WAIT)
            });
            let again = Instant::now() + wait;
            all.insert(project, Self { wait, again });
        }
    }
}

pub(crate) fn changed(frame: &Frame, handle: &ModuleHandle) -> bool {
    if !is_op(frame, CONFIG_CHANGED_OP) {
        return false;
    }
    let shared = handle.shared();
    if shared.config.declaration.get().is_some()
        && !shared.lock_inner().upgrade.fenced()
        && handle.daemon_supports(CONFIG_GATE_CAPABILITY)
    {
        match serde_json::from_slice::<ConfigChanged>(&frame.body) {
            Ok(hint) => shared.config.enqueue_refresh(hint.project_id),
            Err(error) => tracing::warn!(%error, "ignoring malformed config.changed"),
        }
    }
    true
}

fn is_op(frame: &Frame, op: &str) -> bool {
    serde_json::from_slice::<serde_json::Value>(&frame.body)
        .ok()
        .and_then(|value| {
            value
                .get("op")
                .and_then(|value| value.as_str())
                .map(|value| value == op)
        })
        == Some(true)
}

pub(crate) fn review<H: ModuleHandler>(
    frame: &Frame,
    egress: &tokio::sync::mpsc::Sender<Frame>,
    handler: Arc<H>,
    dispatcher: &RequestDispatcher,
    handle: &ModuleHandle,
) -> bool {
    if !is_op(frame, CONFIG_REVIEW_OP) {
        return false;
    }
    let frame = frame.clone();
    let egress = egress.clone();
    let opted_in = handle.shared().config.declaration.get().is_some()
        && handle.daemon_supports(CONFIG_GATE_CAPABILITY);
    let failure = dispatcher.clone();
    dispatcher.spawn(async move {
        let result = async {
            let (ty, body) = if !opted_in {
                (
                    FrameType::Error,
                    serde_json::to_vec(&ErrorBody::new(
                        "unsupported_op",
                        "module did not opt in to config.review",
                    )),
                )
            } else {
                match serde_json::from_slice::<ConfigReviewRequest>(&frame.body) {
                    Ok(request)
                        if !request.base.as_ref().is_some_and(has_unknown_config_source) =>
                    {
                        (
                            FrameType::Response,
                            serde_json::to_vec(&handler.config_review(request).await),
                        )
                    }
                    _ => (
                        FrameType::Error,
                        serde_json::to_vec(&ErrorBody::new(
                            "invalid_request",
                            "invalid config.review snapshots",
                        )),
                    ),
                }
            };
            let reply = Frame::build_with_version(
                frame.header.ver,
                ty,
                crate::control_flags(),
                0,
                0,
                frame.header.corr,
                body.map_err(crate::SubcModuleError::Json)?,
            )
            .map_err(crate::SubcModuleError::FrameBuild)?;
            crate::send_outbound(&egress, reply).await
        }
        .await;
        if let Err(error) = result {
            failure.fail(error);
        }
    });
    true
}

fn has_unknown_config_source(view: &ConfigView) -> bool {
    view.source_layers()
        .any(|(_, layer)| layer.known_layer().is_none())
}

#[derive(Default)]
struct Delivery {
    view: Option<ConfigView>,
    report: Option<ConfigAppliedRequest>,
}
impl Delivery {
    fn available(&self) -> ConfigAvailability {
        self.view
            .clone()
            .map(ConfigAvailability::LastView)
            .unwrap_or(ConfigAvailability::NoApprovedConfig)
    }

    async fn state<H: ModuleHandler>(handler: &H, project: Option<&str>, state: ConfigState) {
        match project {
            Some(project) => {
                handler
                    .on_project_config_state(project.to_owned(), state)
                    .await
            }
            None => handler.on_config_state(state).await,
        }
    }

    async fn error<H: ModuleHandler>(
        &self,
        handler: &H,
        project: Option<&str>,
        error: ConfigError,
    ) {
        let state = match error {
            ConfigError::Refused(refusal) if refusal.code == "config_gated" => {
                ConfigState::ConfigGated {
                    view: self.available(),
                    refusal,
                }
            }
            ConfigError::Refused(refusal) if refusal.code == "not_delivery_target" => {
                ConfigState::NotDeliveryTarget {
                    view: self.available(),
                    refusal,
                }
            }
            ConfigError::Refused(refusal) if refusal.code == "anchor_pending" => {
                ConfigState::AnchorPending {
                    view: self.available(),
                    refusal,
                }
            }
            error => {
                match project {
                    Some(project) => {
                        handler
                            .on_project_config_error(project.to_owned(), error)
                            .await
                    }
                    None => handler.on_config_error(error).await,
                }
                return;
            }
        };
        Self::state(handler, project, state).await;
    }

    async fn report<H: ModuleHandler>(
        &mut self,
        handle: &ModuleHandle,
        handler: &H,
        project: Option<&str>,
    ) -> Result<(), Fetched> {
        let Some(report) = self.report.as_ref() else {
            return Ok(());
        };
        match call(&handle.shared(), report, CONFIG_APPLIED_OP).await {
            Ok(_) => {
                if report.result.is_ack() {
                    if let Some(view) = self.view.as_mut() {
                        view.status = ConfigStatus::Active;
                        Self::state(handler, project, ConfigState::Active(view.clone())).await;
                    }
                }
                self.report = None;
                Ok(())
            }
            Err(error) => {
                let fetched = Fetched::from(&error);
                // Only anchor_pending explicitly permits replaying the report.
                // During a module swap, a not-yet-promoted or replaced connection
                // is not the delivery target. It must wait for config.changed to
                // announce promotion, then fetch the newly assigned attempt.
                if !matches!(&error, ConfigError::Refused(body) if body.code == "anchor_pending") {
                    self.report = None;
                }
                self.error(handler, project, error).await;
                Err(fetched)
            }
        }
    }

    async fn refresh<H: ModuleHandler>(
        &mut self,
        handle: &ModuleHandle,
        handler: &H,
        project: Option<String>,
    ) -> Fetched {
        let project_id = project.as_deref();
        if let Err(fetched) = self.report(handle, handler, project_id).await {
            return fetched;
        }
        let mut request = ConfigGetRequest::new();
        request.project_id = project.clone();
        let reply = match call(&handle.shared(), &request, CONFIG_GET_OP)
            .await
            .and_then(decode::<ConfigGetReply>)
        {
            Ok(reply) => reply,
            Err(error) => {
                let fetched = Fetched::from(&error);
                self.error(handler, project_id, error).await;
                return fetched;
            }
        };
        let Some(mut view) = reply.pending.clone().or(reply.active.clone()) else {
            self.error(
                handler,
                project_id,
                ConfigError::Protocol("config.get returned no view".into()),
            )
            .await;
            return Fetched::Answered;
        };
        view.declaration_pending = reply.declaration_pending.clone();
        if view.project_id != project
            || reply
                .active
                .as_ref()
                .is_some_and(|active| active.project_id != project)
        {
            self.error(
                handler,
                project_id,
                ConfigError::Protocol("config.get returned another project".into()),
            )
            .await;
            return Fetched::Answered;
        }
        // A module that boots on its first apply must boot once, on the view it
        // will keep. Try pending first, but keep active for recovery so a refused
        // delivery does not leave a fresh process without settings.
        let recovery = reply
            .active
            .filter(|_| self.view.is_none() && reply.pending.is_some());
        if recovery.as_ref().is_some_and(|active| {
            active.status != ConfigStatus::Active
                || has_unknown_config_source(active)
                || active
                    .layers
                    .iter()
                    .any(|layer| layer.layer.known_layer().is_none())
        }) {
            self.error(
                handler,
                project_id,
                ConfigError::Protocol("invalid recovery view".into()),
            )
            .await;
            return Fetched::Answered;
        }
        if !matches!(
            view.status,
            ConfigStatus::Active | ConfigStatus::Pending | ConfigStatus::Unstamped
        ) || has_unknown_config_source(&view)
            || view
                .layers
                .iter()
                .any(|layer| layer.layer.known_layer().is_none())
        {
            self.error(
                handler,
                project_id,
                ConfigError::Protocol("config.get returned an unknown status or layer".into()),
            )
            .await;
            return Fetched::Answered;
        }
        let attempt = if reply.pending.is_some()
            || (reply.declaration_pending.is_some() && view.attempt.is_some())
        {
            match view.attempt {
                Some(attempt) => Some(attempt),
                None => {
                    self.error(
                        handler,
                        project_id,
                        ConfigError::Protocol("pending view has no delivery attempt".into()),
                    )
                    .await;
                    return Fetched::Answered;
                }
            }
        } else {
            None
        };
        match handler.config_apply(view.clone()).await {
            Ok(()) => {
                self.view = Some(view.clone());
                Self::state(
                    handler,
                    project_id,
                    match view.status {
                        ConfigStatus::Unstamped => ConfigState::Unstamped(view.clone()),
                        ConfigStatus::Pending => ConfigState::Pending(view.clone()),
                        _ => ConfigState::Active(view.clone()),
                    },
                )
                .await;
                if let Some(attempt) = attempt {
                    let mut report = ConfigAppliedRequest::new(
                        view.generation,
                        attempt,
                        ConfigApplyResult::Ack,
                        vec![],
                    );
                    report.project_id = view.project_id.clone();
                    self.report = Some(report);
                }
            }
            Err(reasons) => {
                let mut failure_reasons = reasons.clone();
                if let Some(active) = recovery {
                    match handler.config_apply(active.clone()).await {
                        Ok(()) => {
                            self.view = Some(active.clone());
                            Self::state(handler, project_id, ConfigState::Active(active)).await;
                        }
                        Err(recovery_reasons) => failure_reasons = recovery_reasons,
                    }
                }
                Self::state(
                    handler,
                    project_id,
                    ConfigState::Failed {
                        view: self.available(),
                        reasons: failure_reasons,
                    },
                )
                .await;
                if let Some(attempt) = attempt {
                    let mut report = ConfigAppliedRequest::new(
                        view.generation,
                        attempt,
                        ConfigApplyResult::Nack,
                        reasons,
                    );
                    report.project_id = view.project_id.clone();
                    self.report = Some(report);
                }
            }
        }
        // The settings themselves are here, so a lost reply to the report asks for
        // nothing again. The daemon starts another attempt if it needs one.
        let _ = self.report(handle, handler, project_id).await;
        Fetched::Answered
    }
}

fn decode<T: DeserializeOwned>(body: serde_json::Value) -> Result<T, ConfigError> {
    serde_json::from_value(body).map_err(|error| ConfigError::Protocol(error.to_string()))
}

async fn call(
    shared: &Arc<ModuleHandleShared>,
    request: &impl Serialize,
    op: &str,
) -> Result<serde_json::Value, ConfigError> {
    let body =
        serde_json::to_vec(request).map_err(|error| ConfigError::Protocol(error.to_string()))?;
    let (corr, writer, rx) = {
        let mut inner = shared.lock_inner();
        if inner.upgrade.fenced() {
            return Err(ConfigError::Refused(crate::live_upgrade::upgrade_refusal()));
        }
        let writer = inner.writer.clone().ok_or(ConfigError::ConnectionClosed)?;
        let corr =
            crate::next_module_control_corr(&mut inner).ok_or(ConfigError::ConnectionClosed)?;
        let (tx, rx) = oneshot::channel();
        inner.pending_config_calls.insert(corr, tx);
        (corr, writer, rx)
    };
    let _guard = Waiter {
        shared: shared.clone(),
        corr,
    };
    let frame = Frame::build_with_version(
        shared.negotiated_ver,
        FrameType::Request,
        crate::control_flags(),
        0,
        0,
        corr,
        body,
    )
    .map_err(|error| ConfigError::Protocol(error.to_string()))?;
    let reply = tokio::time::timeout(CATALOG_UPDATE_TIMEOUT, async {
        shared
            .queue_request(&writer, frame)
            .await
            .map_err(|err| match err {
                crate::CatalogUpdateError::Rejected(body) => ConfigError::Refused(body),
                _ => ConfigError::ConnectionClosed,
            })?;
        rx.await.map_err(|_| ConfigError::ConnectionClosed)
    })
    .await
    .map_err(|_| ConfigError::Timeout)??;
    if reply.header.ty == FrameType::Error {
        return Err(ConfigError::Refused(
            serde_json::from_slice(&reply.body)
                .map_err(|error| ConfigError::Protocol(error.to_string()))?,
        ));
    }
    let body: serde_json::Value = serde_json::from_slice(&reply.body)
        .map_err(|error| ConfigError::Protocol(error.to_string()))?;
    if body.get("op").and_then(|op| op.as_str()) != Some(op) {
        return Err(ConfigError::Protocol(format!("unexpected reply to {op}")));
    }
    Ok(body)
}
struct Waiter {
    shared: Arc<crate::ModuleHandleShared>,
    corr: u64,
}
impl Drop for Waiter {
    fn drop(&mut self) {
        self.shared
            .lock_inner()
            .pending_config_calls
            .remove(&self.corr);
    }
}

#[cfg(test)]
mod fleet_deliver_tests;
#[cfg(test)]
mod tests;
