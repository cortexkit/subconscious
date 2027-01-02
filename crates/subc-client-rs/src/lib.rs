#![cfg_attr(not(windows), forbid(unsafe_code))]
#![cfg_attr(windows, deny(unsafe_code))]

pub mod activity;
mod agent_commands;
#[cfg(windows)]
pub mod app_launch;
pub mod config;
mod confirm_at_this_computer;
mod control_ops;
mod live_upgrade;
pub use agent_commands::AgentCommandsError;
pub use confirm_at_this_computer::{OperatorConfirmAnswerAt, OperatorConfirmation};
#[cfg(any(test, feature = "test-support"))]
use live_upgrade::connection_serve_future_with_options;
use live_upgrade::register_connection;
#[cfg(test)]
use live_upgrade::registration_channel_exit_code;
pub use live_upgrade::{ResumeRefused, ResumeScopeSync, UpgradeNotice};
pub use subc_protocol::session::{AgentCommandFinished, AgentCommandRoot, Causes, HealthAnswer};
pub mod consumer;
mod edit_note;
pub use edit_note::{
    ConfigAuthorBy, ConfigAuthorRow, ConfigEditBy, ConfigEditNote, ConfigPlanAuthor,
};
mod operator_app;
mod operator_question;
pub use operator_question::OperatorQuestion;
mod operator_review;
mod permission_setup;
pub use permission_setup::*;
mod trust_keys;
pub use trust_keys::{
    TrustKeysError, TrustKeysRefresh, TrustKeysReply, TrustKeysResult, TrustKeysSource,
};
#[cfg(test)]
mod operator_review_test_support;
mod presence_review;
pub use consumer::PermissionSetupSubscription;
pub use consumer::{
    AppShowSubscription, AppShowWatchEvent, OperatorReviewAnswerOutcome, OperatorReviewDecision,
    OperatorReviewEndReason, OperatorReviewSubscription, ReviewWatchEvent, VerifiedOperatorReview,
};
pub use operator_review::*;
pub use presence_review::PresenceReviewRequest;
pub mod policy_cache;
#[cfg(any(test, feature = "test-support"))]
mod stand_in;
pub mod terminal_confirm;
#[cfg(feature = "test-support")]
pub mod test_support;
pub use activity::*;
pub use config::ConfigFleetDeliverError;
pub use consumer::ComputerWatch;
pub use consumer::{
    is_retryable_route_open_code, AppConfirmOutcome, AppConfirmScreenReaderOutcome, AppOpenError,
    AppTrustConnection, AppTrustError, CallError, CallOptions, CallProgress, CallReply,
    CancelHandle, CancelOutcome, CapabilityProvider, CatalogList, CatalogSubscription,
    CloseRouteOptions, ConfigApplyResponse, ConfigApproval, ConfigDifference, ConfigEdit,
    ConfigEditAction, ConfigFileError, ConfigFileErrorLayer, ConfigModule, ConfigModuleSet,
    ConfigModulesResponse, ConfigNewProgram, ConfigPlanRefusal, ConfigPlanView, ConfigProgram,
    ConfigProgramChange, ConfigProgramCheck, ConfigProgramCheckResponse, ConfigProgramOrigin,
    ConfigProgramSigner, ConfigProgramVerdict, ConfigSafetyLevelDifference, ConfigSafetyLevelEntry,
    ConfigSafetyLevelText, ConfigSafetyLevelValue, ConfigSafetyLevelValues,
    ConfigSafetyLevelsResponse, ConfigSafetyQuestionResponse, ConfigSchemaResponse,
    ConfigSettingsLayer, ConfigShowResponse, ConfigSignerState, ConfigStatus, ConfigSubscription,
    ConfigThrough, ConfigWaitingModule, ConfigWatchEvent, ConnectionFacts, ConnectionState,
    ConsumerCapabilityError, ConsumerError, ConsumerOptions, ControlPush, CorrelationId, Digest,
    HealthProbeResponse, NotSentCause, OutcomeUnknownCause, PendingCallReply, PendingReply,
    PushEvent, ReconnectError, RequestBody, RequestReservation, RestoreWatch, RetryBackoff,
    ReverseRequestContext, ReverseRequestError, ReverseRequestRegistrationError,
    ReverseRequestRegistry, RouteCloseDisposition, RouteCloseReason, RouteEndReason,
    RouteOpenTarget, RouteOpenTargetKind, RoutePollResult, RouteTargetPin, SafetyLevel,
    ScopeBindProofRefusal, ScopeSelector, ServerDescription, SpawnStreamError, SpawnSubscription,
    StderrTailResponse, SubcConsumer, SubscribeOptions, Subscription, SubscriptionClosed,
    SubscriptionEnd, SupervisorAck, SupervisorEntry, SupervisorHealthResponse,
    SupervisorListResponse, SupervisorLogsResponse, SupervisorLogsSubscription,
    SupervisorProcessesResponse, SupervisorProvenanceResponse, UpdatesSubscription,
    ACCEPTED_CLOSE_REASONS, DEFAULT_CALL_TIMEOUT, DEFAULT_LIVENESS_PROBE_WINDOW,
    DEFAULT_ROUTE_RETRY_DEADLINE, SPAWN_CURSOR_INCARNATION_MISMATCH, SPAWN_CURSOR_TOO_OLD,
    SPAWN_SUBSCRIBER_LAGGED,
};
pub use module_computer::ComputerSubscription;
pub use operator_app::{operator_app_candidates, operator_app_path, OperatorAppPathError};
pub use policy_cache::{
    PolicyResolveError, PolicyResolver, PolicyResolverConfig, PolicyResolverFootprint,
    PolicyVerdict, ProjectRef, Subject, DEFAULT_POLICY_RESOLVER_MODULE_ID,
};
pub use subc_control::approver::{
    ApproverDevice, ApproverList, ApproverOp, ApproverRow,
    StartAnewResult as ApproverStartAnewResult,
};
pub use subc_control::machine::{
    MachineBeginReply, MachineDecision, MachineFacts, MachinePending, MachineReplacement,
    MachineState, MachineStatusReply, MachineStep,
};
pub use subc_control::{
    AppBuildEntry, AppConfirmAction, AppConfirmTargets, AppLaunchCheck, AppOpenReply,
    AppOpenStatus, CatalogOrigin, CatalogWatchResponse, ChecksumAppBuild, ConnectionDevBuild,
    SupervisorHealthReport, SupervisorHealthReports, TrustedAppBuild,
};
pub use subc_control::{
    ChildMemoryKind, SupervisorAuthorizeModuleControlReply, SupervisorLogEvent, SupervisorLogLevel,
    SupervisorLogLine, SupervisorLogOptions, SupervisorLogPage, SupervisorLogPush,
    SupervisorLogSource, SupervisorProcess, SupervisorProcessRole,
};
pub use subc_control::{
    ScopeRef, ScopeWatchEvent, ScopeWatchPush, ScopeWatchResponse, ScopeWatchSelector,
    ScopeWatchState, ScopeWatchStatus,
};
pub use subc_control::{UpdatesRefresh, UpdatesStatus, UpdatesStatusReply, UPDATES_WATCH_LAGGED};

mod module_approver;
mod module_computer;
mod module_machine;
mod module_restore;
mod module_subscription;
mod module_update_consent;
pub use module_restore::RestoreSubscription;
pub use module_subscription::ScopeSubscription;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    env,
    error::Error,
    ffi::OsString,
    fmt,
    future::Future,
    io,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub use async_trait::async_trait;
pub use subc_control::{CatalogEntry, CatalogState, ConsumerIdentity};
mod restart_self;
pub use restart_self::{
    RestartSelfError, RESTART_SELF_DECLARATION_CHANGED, RESTART_SELF_OS_PERMISSION_GRANTED,
};
mod scope_served_by;
pub use scope_served_by::{ScopeServedByAnswer, ScopeServedByReply};
pub mod registration;
mod route_authorize;
pub use route_authorize::{
    RouteAuthorizeExpected, RouteAuthorizeOutcome, RouteAuthorizeResponse, RouteAuthorizeScope,
};
mod request_pools;
pub use registration::ClaimError;
use request_pools::{
    wait_for_permit, DispatchPools, PermitAdmission, PermitWaitOutcome, WaitingRequest,
};
pub use request_pools::{RequestClass, RequestPool, RequestPoolSnapshot, RequestPools};
/// The one launch-nonce reader for a module process: `launch_nonce()` reads
/// the inherited Unix descriptor, the Windows named pipe, or, when neither is
/// named, the `SUBC_LAUNCH_NONCE` environment copy once and caches it. The SDK's
/// HELLO and route opens go through it too; a module's own readers must as well.
/// Read before spawning children so they cannot inherit an unread Unix pipe
/// containing the module's credential.
pub use subc_os::launch_nonce;
pub use subc_protocol::scope::SCOPE_BILLED_TO_PARENT_CAPABILITY;
use subc_protocol::{
    call_mode::derive_call_mode,
    error_codes,
    manifest::ModuleManifest,
    scope::{
        ScopeEnd, ScopeEndResult, ScopeEnded, ScopeRecord, ScopeRecordResult, ScopeStamp,
        ScopeStatus, SCOPE_APPLY_OP, SCOPE_DESCRIBE_OP, SCOPE_SYNC_OP,
    },
    session::{
        ModuleControlCommand, ModuleControlRequest, ModuleControlRequestFromModule,
        ModuleControlResponse, ModuleControlResponseToModule, OperatorConfirmKind,
        OperatorConfirmReply, OperatorConfirmRequest, MODULE_CONTROL_OP_HEALTH_CHECK,
        MODULE_TO_SUBC_OP_CATALOG_UPDATE, MODULE_TO_SUBC_OP_CATALOG_UPDATE_ROLE_DECLARATIONS,
    },
    BindIdentity, ErrorBody, Flags, Frame, FrameBuildError, FrameType, ModuleHelloAckBody,
    ModuleHelloBody, Principal, Priority, RouteTarget, PROTOCOL_VERSION, SUBC_MODULE_ID_ENV,
};
pub use subc_protocol::{
    call_mode::{CallMode, CALL_MODES_CAPABILITY},
    hooks::{HookEntry, ModuleHooks, ModuleHooksError},
    manifest::{
        build_provenance, CapabilityDeclarations, CapabilityNeed, CapabilityRequirement,
        ExecutionMode, LaunchNonceSource, ManifestProvenance, ProvenanceFormError, ProviderRole,
        Tool, PROVENANCE_SENTINELS,
    },
    session::{
        AnyDevicePresenceRequest, HealthReport, HealthStatus, PresenceOutcome, PresenceReply,
        PresenceRequest, PresenceResult, ANY_DEVICE_PRESENCE_CAPABILITY,
        PRESENCE_REQUEST_CAPABILITY, PRESENCE_REQUEST_OP, PRESENCE_REQUEST_WORDS_CAPABILITY,
        PRESENCE_RESULT_CAPABILITY,
    },
    AdmissionClass, MachineId, SUBC_PROTOCOL_CRATE_VERSION,
};
pub use subc_transport::connection_file::{
    discover, discovery_candidates, Discovered, DiscoveryError,
};

use subc_transport::{
    authenticate_client, connection_file, read_frame, write_frame, AuthError, ConnectionFileError,
    FrameIoError,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    net::TcpStream,
    sync::{mpsc, oneshot},
    time::{timeout, timeout_at, Instant},
};
use tokio_util::{
    sync::{CancellationToken, WaitForCancellationFuture},
    task::TaskTracker,
};

const AUTH_DEADLINE: Duration = Duration::from_secs(2);
/// For a module's own connection at its start. The service has just started the
/// module and is there, but a slow computer that starts many modules at once can
/// need more than two seconds to answer. A module that gives up counts as crashed,
/// and after a few times the service stops starting it.
const START_AUTH_DEADLINE: Duration = Duration::from_secs(20);
const CATALOG_UPDATE_TIMEOUT: Duration = Duration::from_secs(10);
/// The service ends a question after at most 290 seconds. Waiting a little longer
/// leaves time for the answer that nobody answered.
const OPERATOR_CONFIRM_TIMEOUT: Duration = Duration::from_secs(295);
const OPERATOR_CONFIRM_OP: &str = "operator.confirm";
const EGRESS_BUFFER: usize = 64;
const HANDLER_TASK_CAPACITY: usize = 64;
/// A full dispatcher is normal during a burst. Report dispatch impairment only
/// once a data request has waited more than two seconds for a handler slot.
const DISPATCH_SATURATION_WAIT: Duration = Duration::from_secs(2);
const HELLO_CORR: u64 = 1;
const DEFAULT_WRITER_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// When a module's daemon connection ends (GOODBYE, EOF, reset, or module stop),
/// how long the serve loop waits for each `on_draining` hook it already
/// spawned to start running before it cancels requests and calls
/// `on_connection_end`. The wait is only for the hook's first step, which is
/// normally immediate; the bound matters because the daemon kills a module
/// that has not exited within its stop timeout after GOODBYE, and a hook that
/// blocks its thread must not hold the shutdown up that long.
const DRAINING_HOOK_START_LIMIT: Duration = Duration::from_secs(2);
static NEXT_MODULE_CONNECTION_TOKEN: AtomicU64 = AtomicU64::new(1);
/// The connection token of a [`RouteHandle::detached`] handle. Module
/// connection tokens start at 1 (above) and a consumer's generation starts at
/// 1 and only grows, so no live connection ever has this token.
const DETACHED_CONNECTION_TOKEN: u64 = 0;

type RequestKey = (u16, u32, u64);
type InFlight = Arc<Mutex<HashMap<RequestKey, CancellationToken>>>;

/// Immutable identity of one route binding on one live connection.
///
/// Only `channel` and `epoch` are serialized. The private connection token prevents
/// work retained from an earlier connection from acting on a later connection that
/// happens to reuse the same wire pair.
#[derive(Clone, Copy)]
pub struct RouteHandle {
    pub channel: u16,
    pub epoch: u32,
    connection_token: u64,
    reverse_request_registry_id: u64,
}

impl RouteHandle {
    /// A handle for `channel` and `epoch` that belongs to no connection, for
    /// building values in tests, such as a [`RouteBindRequest`] passed to a
    /// module's own `on_bind`. It is never bound to a connection and cannot
    /// become one.
    ///
    /// Every operation that would reach a connection fails with the error
    /// it returns for a closed or stale route, and sends nothing:
    /// [`ModuleHandle::push`] returns [`SubcModuleError::StaleRouteHandle`];
    /// [`SubcConsumer::request`], [`SubcConsumer::subscribe_route`],
    /// [`SubcConsumer::poll_route`], [`SubcConsumer::push_events`] and
    /// [`SubcConsumer::close_handle`] return [`CallError::StaleRouteHandle`];
    /// [`Self::on_request`], [`Self::on_request_fallible`] and
    /// [`Self::on_request_cancellable`] return
    /// [`ReverseRequestRegistrationError::NotConsumerRoute`].
    pub fn detached(channel: u16, epoch: u32) -> Self {
        Self::new(channel, epoch, DETACHED_CONNECTION_TOKEN)
    }

    pub(crate) fn new(channel: u16, epoch: u32, connection_token: u64) -> Self {
        Self {
            channel,
            epoch,
            connection_token,
            reverse_request_registry_id: 0,
        }
    }

    pub(crate) fn new_consumer(
        channel: u16,
        epoch: u32,
        connection_token: u64,
        reverse_requests: ReverseRequestRegistry,
    ) -> Self {
        reverse_requests.seal();
        Self {
            channel,
            epoch,
            connection_token,
            reverse_request_registry_id: consumer::install_reverse_request_registry(
                reverse_requests,
            ),
        }
    }

    pub(crate) fn connection_token(self) -> u64 {
        self.connection_token
    }

    pub fn on_request<F, Fut>(
        &self,
        method_family: impl Into<String>,
        handler: F,
    ) -> Result<(), ReverseRequestRegistrationError>
    where
        F: Fn(Vec<u8>, ReverseRequestContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Vec<u8>> + Send + 'static,
    {
        consumer::route_reverse_request_registry(self.reverse_request_registry_id)?
            .on_request(method_family, handler)
    }

    pub fn on_request_fallible<F, Fut>(
        &self,
        method_family: impl Into<String>,
        handler: F,
    ) -> Result<(), ReverseRequestRegistrationError>
    where
        F: Fn(Vec<u8>, ReverseRequestContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<u8>, ReverseRequestError>> + Send + 'static,
    {
        consumer::route_reverse_request_registry(self.reverse_request_registry_id)?
            .on_request_fallible(method_family, handler)
    }

    /// See [`ReverseRequestRegistry::on_request_cancellable`].
    pub fn on_request_cancellable<F, Fut>(
        &self,
        method_family: impl Into<String>,
        handler: F,
    ) -> Result<(), ReverseRequestRegistrationError>
    where
        F: Fn(Vec<u8>, ReverseRequestContext, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<u8>, ReverseRequestError>> + Send + 'static,
    {
        consumer::route_reverse_request_registry(self.reverse_request_registry_id)?
            .on_request_cancellable(method_family, handler)
    }

    pub(crate) fn reverse_request_registry_id(self) -> u64 {
        self.reverse_request_registry_id
    }
}

impl PartialEq for RouteHandle {
    fn eq(&self, other: &Self) -> bool {
        self.channel == other.channel
            && self.epoch == other.epoch
            && self.connection_token == other.connection_token
    }
}

impl Eq for RouteHandle {}

impl std::hash::Hash for RouteHandle {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.channel, state);
        std::hash::Hash::hash(&self.epoch, state);
        std::hash::Hash::hash(&self.connection_token, state);
    }
}

impl fmt::Debug for RouteHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouteHandle")
            .field("channel", &self.channel)
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}
/// A single read-lock snapshot of bound and pending project routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRootsSnapshot {
    pub roots: Vec<subc_protocol::session::LiveRoot>,
    pub unknown_root_bindings: u64,
    pub total_bindings: u64,
}

/// The daemon's answer to an accepted [`ModuleHandle::scope_sync`].
///
/// A refusal of the whole sync is never a reply: it is
/// [`ScopeCallError::Refused`], and the daemon changed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScopeSyncReply {
    /// The generation the daemon accepted, echoed from the request.
    pub generation: u64,
    /// One result per record sent, in request order. A record refused on its
    /// own merits is here with outcome `refused` and its code; the rest of the
    /// sync still applied.
    pub results: Vec<ScopeRecordResult>,
    /// Scopes of this owner that the sync ended, by leaving them out, sending
    /// a higher epoch for the same ref, or sweeping their expired deadlines.
    pub ended: Vec<ScopeEnded>,
}

/// The daemon's answer to an accepted [`ModuleHandle::scope_apply`].
///
/// A refusal of the whole delta is [`ScopeCallError::Refused`]; nothing changed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScopeApplyReply {
    /// The generation the daemon accepted, echoed from the request.
    pub generation: u64,
    /// One result per upsert, in request order, including per-record refusals.
    pub results: Vec<ScopeRecordResult>,
    /// One result per requested end, in request order. A ref not live at the
    /// named epoch has outcome `not_live`, which does not refuse the delta.
    pub end_results: Vec<ScopeEndResult>,
    /// Scopes this call ended, once each, through explicit ends, higher-epoch
    /// upserts, or the calling owner's expiry sweep.
    pub ended: Vec<ScopeEnded>,
}

/// The daemon's answer to [`ModuleHandle::scope_describe`] about one
/// `(owner, ref)`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScopeDescribeReply {
    pub status: ScopeStatus,
    /// The live epoch, or for `ended` the most recent epoch that ended.
    pub scope_epoch: Option<u64>,
    /// Identifies the daemon process that answered. A different value means
    /// the daemon restarted, and owners re-sync after a restart.
    pub daemon_incarnation: String,
    /// Whether the owner has synced since this daemon incarnation started.
    pub owner_synced: bool,
    /// Whether the owner is a module in the daemon's supervised roster.
    pub owner_configured: bool,
    /// The stamped fields, present only when `status` is `live`. The daemon
    /// includes `attributes.on_behalf_of_agent` only when this module's manifest
    /// provides `scope-on-behalf-of/v1`; the field is attribution, never authority.
    pub scope: Option<ScopeStamp>,
}

// The protocol's module-control enum predates the separately typed authorization
// reply. Keep both wire types in the same correlation table and deadline path.
#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum ModuleControlReply {
    Control(Box<ModuleControlResponseToModule>),
    RouteAuthorize(RouteAuthorizeResponse),
    OperatorReviewReady(OperatorReviewReady),
    EditNote(subc_protocol::session::ConfigEditNoteReply),
}

impl ModuleControlReply {
    fn control(self) -> Result<ModuleControlResponseToModule, CatalogUpdateError> {
        match self {
            Self::Control(reply) => Ok(*reply),
            other => Err(CatalogUpdateError::Protocol(format!(
                "unexpected module control response: {other:?}"
            ))),
        }
    }
}

type CatalogUpdateReply = oneshot::Sender<Result<ModuleControlReply, CatalogUpdateError>>;
type CatalogUpdateWaiter = oneshot::Receiver<Result<ModuleControlReply, CatalogUpdateError>>;
type CatalogUpdateRequest = (u64, mpsc::Sender<Frame>, CatalogUpdateWaiter);
type OperatorConfirmRequestWaiter = (u64, mpsc::Sender<Frame>, oneshot::Receiver<Frame>);

/// Future returned by [`serve_with_handle`] that runs the module until GOODBYE or EOF.
pub type ModuleServeFuture = Pin<Box<dyn Future<Output = Result<(), SubcModuleError>> + Send>>;

#[derive(Clone)]
struct RequestDispatcher {
    in_flight: InFlight,
    control_slots: Arc<tokio::sync::Semaphore>,
    /// Slots of cards that wait until a person answers, for days if need be. With
    /// those in `control_slots`, a few open cards would keep every other
    /// question from the person.
    waiting_card_slots: Arc<tokio::sync::Semaphore>,
    /// The connection's handler-slot pools, shared with its [`ModuleHandle`]
    /// so the module can read their figures.
    pools: Arc<DispatchPools>,
    /// One receiver per `on_draining` hook spawned on this connection, resolved
    /// once that hook has started running. The connection waits on them before
    /// acting on its end, so a hook is always called before the GOODBYE that
    /// follows its drain is handled.
    draining_hooks: Arc<Mutex<Vec<oneshot::Receiver<()>>>>,
    /// Unlike drain hooks, this hook can outlive the old connection on resume.
    upgrading_hook: Arc<Mutex<Option<live_upgrade::UpgradeHook>>>,
    /// Set after the first channel-0 push this SDK could not decode has been
    /// logged, so a daemon that repeats a newer push cannot flood the log.
    undecodable_push_logged: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<SubcModuleError>>>,
    failed: CancellationToken,
    tasks: TaskTracker,
    aborts: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
    data_tasks: TaskTracker,
    data_aborts: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
    undelivered_replies: Arc<AtomicU64>,
}

impl RequestDispatcher {
    /// A dispatcher with the default pool only, as a module that declares no
    /// classifier gets.
    #[cfg(test)]
    fn new() -> Self {
        Self::with_pools(Arc::new(DispatchPools::new(RequestPools::new())))
    }

    fn with_pools(pools: Arc<DispatchPools>) -> Self {
        Self {
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            control_slots: Arc::new(tokio::sync::Semaphore::new(16)),
            waiting_card_slots: Arc::new(tokio::sync::Semaphore::new(24)),
            pools,
            draining_hooks: Arc::new(Mutex::new(Vec::new())),
            upgrading_hook: Arc::new(Mutex::new(None)),
            undecodable_push_logged: Arc::new(AtomicBool::new(false)),
            failure: Arc::new(Mutex::new(None)),
            failed: CancellationToken::new(),
            tasks: TaskTracker::new(),
            aborts: Arc::new(Mutex::new(Vec::new())),
            data_tasks: TaskTracker::new(),
            data_aborts: Arc::new(Mutex::new(Vec::new())),
            undelivered_replies: Arc::new(AtomicU64::new(0)),
        }
    }

    fn fail(&self, error: SubcModuleError) {
        let mut failure = self.failure.lock().unwrap_or_else(|e| e.into_inner());
        if failure.is_none() {
            *failure = Some(error);
        }
        self.failed.cancel();
    }

    fn take_failure(&self) -> Option<SubcModuleError> {
        self.failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        let task = self.tasks.spawn(future);
        let mut aborts = self.aborts.lock().unwrap_or_else(|e| e.into_inner());
        aborts.retain(|task| !task.is_finished());
        aborts.push(task.abort_handle());
    }

    fn abort_all(&self) {
        live_upgrade::abort_tasks(&self.aborts);
        live_upgrade::abort_tasks(&self.data_aborts);
    }

    fn fold_health(&self, mut answer: HealthAnswer) -> HealthAnswer {
        let report = answer.report_mut();
        if let Some(saturation) = self.pools.saturation() {
            if report.status == HealthStatus::Ok {
                report.status = HealthStatus::Degraded;
                if report.summary.is_none() {
                    report.summary = Some("Busy: requests are waiting.".to_string());
                }
            }
            report.detail = Some(match report.detail.take() {
                Some(detail) => format!("{saturation}; {detail}"),
                None => saturation,
            });
        }
        answer
    }

    /// Wait, within [`DRAINING_HOOK_START_LIMIT`], until every `on_draining`
    /// hook spawned on this connection has started. Only the start is awaited:
    /// a hook may still be finishing its work after the connection has ended.
    async fn wait_for_draining_hooks_to_start(&self) {
        let started = std::mem::take(
            &mut *self
                .draining_hooks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let deadline = tokio::time::Instant::now() + DRAINING_HOOK_START_LIMIT;
        for hook in started {
            // A dropped sender means the hook task ended (or panicked) before
            // reporting; either way there is nothing left to wait for.
            if tokio::time::timeout_at(deadline, hook).await.is_err() {
                return;
            }
        }
    }

    /// Cancel every request still in flight and refuse ones still waiting for a
    /// handler slot, as a route's GOODBYE does for that route's requests. Run
    /// when the connection ends: each request task holds a sender to the egress
    /// channel, so until they finish the writer never sees the channel close.
    fn cancel_all(&self) {
        self.pools.close();
        let cancelled = match self.in_flight.lock() {
            Ok(guard) => guard.values().cloned().collect::<Vec<_>>(),
            Err(poisoned) => poisoned.into_inner().values().cloned().collect(),
        };
        for cancellation in cancelled {
            cancellation.cancel();
        }
    }
}

/// Cloneable handle for module-originated control RPCs on channel 0.
#[derive(Clone)]
pub struct ModuleHandle {
    generations: Arc<live_upgrade::Generations>,
}

/// A daemon `module.draining` notice, including whether requests still arrive.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DrainNotice {
    /// [`RouteCloseReason::DaemonShutdown`] means processes kept across the module's own restarts end now.
    pub reason: RouteCloseReason,
    pub deadline: SystemTime,
    /// Admission is still open. Persist accepted work before answering it.
    pub accepting: bool,
}

/// Why the daemon could not acknowledge `module.drain_ready`.
#[derive(Debug)]
#[non_exhaustive]
pub enum DrainReadyError {
    Unsupported,
    Refused(Box<ErrorBody>),
    ConnectionClosed,
    Timeout,
    Protocol(String),
}

impl fmt::Display for DrainReadyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("daemon does not support accepting drains"),
            Self::Refused(body) => {
                write!(f, "drain ready refused: {} ({})", body.message, body.code)
            }
            Self::ConnectionClosed => {
                f.write_str("connection closed before drain ready acknowledgement")
            }
            Self::Timeout => f.write_str("drain ready acknowledgement timed out"),
            Self::Protocol(message) => write!(f, "invalid drain ready reply: {message}"),
        }
    }
}

impl std::error::Error for DrainReadyError {}

impl ModuleHandle {
    /// After an accepting drain notice, tell the daemon there is no long work
    /// left. The daemon will close admission and begin restarting this module.
    /// Nothing is sent if the daemon did not negotiate accepting drains.
    pub async fn drain_ready(&self) -> Result<(), DrainReadyError> {
        use subc_protocol::session::{ModuleDrainReady, ACCEPTING_DRAIN_CAPABILITY};

        let shared = self.shared();
        if !shared
            .daemon_capabilities
            .iter()
            .any(|cap| cap == ACCEPTING_DRAIN_CAPABILITY)
        {
            return Err(DrainReadyError::Unsupported);
        }
        let body = serde_json::to_vec(&ModuleDrainReady::Ready {})
            .map_err(|err| DrainReadyError::Protocol(err.to_string()))?;
        let reply = Self::send_drain_request(&shared, body).await?;
        serde_json::from_slice::<ModuleDrainReady>(&reply)
            .map_err(|err| DrainReadyError::Protocol(err.to_string()))?;
        self.fence_consumer_dials();
        Ok(())
    }

    /// Replace the report of work still running during this accepting drain.
    /// Returns `Ok(false)` without sending anything on an older daemon. A
    /// report, including an empty report, does not replace `drain_ready`.
    pub async fn drain_waiting(
        &self,
        waiting: Vec<subc_protocol::session::DrainWaitingWork>,
        more: Option<u64>,
    ) -> Result<bool, DrainReadyError> {
        use subc_protocol::session::{
            ModuleDrainWaiting, ModuleDrainWaitingReply, DRAIN_WAITING_CAPABILITY,
        };

        let shared = self.shared();
        if !shared
            .daemon_capabilities
            .iter()
            .any(|cap| cap == DRAIN_WAITING_CAPABILITY)
        {
            return Ok(false);
        }
        let body = serde_json::to_vec(&ModuleDrainWaiting::new(waiting, more))
            .map_err(|err| DrainReadyError::Protocol(err.to_string()))?;
        let reply = Self::send_drain_request(&shared, body).await?;
        serde_json::from_slice::<ModuleDrainWaitingReply>(&reply)
            .map_err(|err| DrainReadyError::Protocol(err.to_string()))?;
        Ok(true)
    }

    async fn send_drain_request(
        shared: &ModuleHandleShared,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, DrainReadyError> {
        let (corr, writer, rx) = {
            let mut inner = shared.lock_inner();
            if inner.closed {
                return Err(DrainReadyError::ConnectionClosed);
            }
            let writer = inner
                .writer
                .clone()
                .ok_or(DrainReadyError::ConnectionClosed)?;
            let corr =
                next_module_control_corr(&mut inner).ok_or(DrainReadyError::ConnectionClosed)?;
            let (tx, rx) = oneshot::channel();
            inner.pending_drain_request.insert(corr, tx);
            (corr, writer, rx)
        };
        struct Waiter<'a>(&'a ModuleHandleShared, u64);
        impl Drop for Waiter<'_> {
            fn drop(&mut self) {
                self.0.lock_inner().pending_drain_request.remove(&self.1);
            }
        }
        let _waiter = Waiter(shared, corr);
        let frame = Frame::build_with_version(
            shared.negotiated_ver,
            FrameType::Request,
            control_flags(),
            0,
            0,
            corr,
            body,
        )
        .map_err(|err| DrainReadyError::Protocol(err.to_string()))?;
        let reply = timeout(CATALOG_UPDATE_TIMEOUT, async {
            shared
                .queue_request(&writer, frame)
                .await
                .map_err(|err| match err {
                    CatalogUpdateError::Rejected(body) => DrainReadyError::Refused(Box::new(body)),
                    _ => DrainReadyError::ConnectionClosed,
                })?;
            rx.await.map_err(|_| DrainReadyError::ConnectionClosed)
        })
        .await
        .map_err(|_| DrainReadyError::Timeout)??;
        match reply.header.ty {
            FrameType::Response => Ok(reply.body),
            FrameType::Error => {
                let body = serde_json::from_slice(&reply.body)
                    .map_err(|err| DrainReadyError::Protocol(err.to_string()))?;
                Err(DrainReadyError::Refused(Box::new(body)))
            }
            ty => Err(DrainReadyError::Protocol(format!(
                "unexpected terminal frame: {ty:?}"
            ))),
        }
    }
}

struct ModuleHandleShared {
    registration: registration::Session,
    negotiated_ver: u8,
    daemon_capabilities: Vec<String>,
    supports_catalog_update: bool,
    supports_role_declarations_update: bool,
    supports_live_roots: bool,
    supports_agent_commands: bool,
    supports_scope_sync: bool,
    supports_scope_apply: bool,
    supports_scope_describe: bool,
    supports_scope_watch: bool,
    supports_route_authorize: bool,
    supports_operator_confirm: bool,
    supports_operator_review: bool,
    supports_operator_review_ready: bool,
    supports_approver_keys: bool,
    supports_update_consent: bool,
    supports_approver_read: bool,
    supports_approver_place: bool,
    supports_fleet_deliver: bool,
    supports_edit_note: bool,
    supports_activity: bool,
    connection_runtime: tokio::runtime::Handle,
    connection_token: u64,
    live_routes: Mutex<HashMap<u16, RouteHandle>>,
    dropped_route_frames: AtomicU64,
    close_token: CancellationToken,
    upgrade_notice: CancellationToken,
    /// The handler-slot pools this connection's dispatcher uses. Replaced once,
    /// with the pools the module's handler declares, before serving starts.
    dispatch_pools: Mutex<Arc<DispatchPools>>,
    catalog_send: tokio::sync::Mutex<()>,
    config: config::Session,
    served_control_ops: std::sync::OnceLock<Vec<String>>,
    inner: Mutex<ModuleHandleState>,
}

struct ModuleHandleState {
    pending_control_streams: HashMap<u64, module_subscription::ControlStreamSender>,
    pending_claim_calls: HashMap<u64, oneshot::Sender<Frame>>,
    writer: Option<mpsc::Sender<Frame>>,
    next_corr: Option<u64>,
    pending_catalog_updates: HashMap<u64, CatalogUpdateReply>,
    pending_operator_confirms: HashMap<u64, oneshot::Sender<Frame>>,
    pending_activity_records: HashMap<u64, oneshot::Sender<Frame>>,
    pending_scope_served_by: HashMap<u64, oneshot::Sender<Frame>>,
    pending_config_calls: HashMap<u64, oneshot::Sender<Frame>>,
    pending_agent_commands: HashMap<u64, oneshot::Sender<Frame>>,
    pending_drain_request: HashMap<u64, oneshot::Sender<Frame>>,
    pending_restart_self: HashMap<u64, oneshot::Sender<Frame>>,
    pending_permission_setup: HashMap<u64, oneshot::Sender<Frame>>,
    pending_trust_keys: HashMap<u64, oneshot::Sender<Frame>>,
    current_provides: Option<Vec<ProviderRole>>,
    catalog_changes: VecDeque<CatalogChange>,
    upgrade: live_upgrade::UpgradeState,
    closed: bool,
}

struct CatalogChange {
    corr: u64,
    update: CatalogManifestChange,
    outcome: Option<CatalogChangeOutcome>,
}

enum CatalogManifestChange {
    Catalog {
        provides: Vec<ProviderRole>,
        capabilities: Option<CapabilityDeclarations>,
        ready: Option<bool>,
    },
    RoleDeclarations(BTreeMap<String, serde_json::Map<String, serde_json::Value>>),
}

enum CatalogChangeOutcome {
    AcceptedCatalog,
    AcceptedRoleDeclarations,
    Rejected,
    Unknown,
}

struct CatalogUpdateGuard {
    shared: Arc<ModuleHandleShared>,
    corr: u64,
}

impl Drop for CatalogUpdateGuard {
    fn drop(&mut self) {
        self.shared.remove_pending_catalog_update(self.corr);
    }
}

impl ModuleHandle {
    #[cfg(any(test, feature = "test-support"))]
    fn new(
        ack: &ModuleHelloAckBody,
        writer: mpsc::Sender<Frame>,
        connection_token: u64,
        close_token: CancellationToken,
        connection_runtime: tokio::runtime::Handle,
    ) -> Self {
        Self::new_with_machine(
            ack,
            Default::default(),
            writer,
            connection_token,
            close_token,
            connection_runtime,
        )
    }

    fn new_with_machine(
        ack: &ModuleHelloAckBody,
        machine: subc_control::machine::MachineFacts,
        writer: mpsc::Sender<Frame>,
        connection_token: u64,
        close_token: CancellationToken,
        connection_runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            generations: Arc::new(live_upgrade::Generations::new(
                ack,
                machine,
                Arc::new(ModuleHandleShared::new(
                    ack,
                    writer,
                    connection_token,
                    close_token,
                    connection_runtime,
                )),
            )),
        }
    }
}

impl ModuleHandleShared {
    fn new(
        ack: &ModuleHelloAckBody,
        writer: mpsc::Sender<Frame>,
        connection_token: u64,
        close_token: CancellationToken,
        connection_runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            registration: registration::Session::default(),
            negotiated_ver: ack.negotiated_ver,
            daemon_capabilities: ack.subc_capabilities.clone(),
            supports_catalog_update: ack
                .subc_ops
                .iter()
                .any(|op| op == MODULE_TO_SUBC_OP_CATALOG_UPDATE),
            supports_role_declarations_update: ack
                .subc_ops
                .iter()
                .any(|op| op == MODULE_TO_SUBC_OP_CATALOG_UPDATE_ROLE_DECLARATIONS),
            supports_live_roots: ack.subc_ops.iter().any(|op| op == "supervisor.live_roots"),
            supports_agent_commands: ack
                .subc_ops
                .iter()
                .any(|op| op == "supervisor.agent_commands"),
            supports_scope_sync: ack.subc_ops.iter().any(|op| op == SCOPE_SYNC_OP),
            supports_scope_apply: ack.subc_ops.iter().any(|op| op == SCOPE_APPLY_OP),
            supports_scope_describe: ack.subc_ops.iter().any(|op| op == SCOPE_DESCRIBE_OP),
            supports_scope_watch: ack
                .subc_ops
                .iter()
                .any(|op| op == subc_control::ops::SCOPE_WATCH),
            supports_route_authorize: ack
                .subc_ops
                .iter()
                .any(|op| op == subc_protocol::scope::ROUTE_AUTHORIZE_OP),
            supports_operator_confirm: ack.subc_ops.iter().any(|op| op == OPERATOR_CONFIRM_OP),
            supports_operator_review: ack
                .subc_ops
                .iter()
                .any(|op| op == OPERATOR_CONFIRM_REVIEW_CAPABILITY),
            supports_operator_review_ready: ack
                .subc_ops
                .iter()
                .any(|op| op == operator_review::OPERATOR_REVIEW_READY_OP),
            supports_approver_keys: ack
                .subc_ops
                .iter()
                .any(|op| op == subc_protocol::approver::TAKE_OVER_OP),
            supports_update_consent: ack
                .subc_capabilities
                .iter()
                .any(|op| op == subc_protocol::update_consent::CONSENT_V1),
            supports_approver_read: ack
                .subc_ops
                .iter()
                .any(|op| op == subc_protocol::approver::READ_OP),
            supports_approver_place: ack
                .subc_ops
                .iter()
                .any(|op| op == subc_protocol::approver::PLACE_OP),
            supports_fleet_deliver: ack
                .subc_ops
                .iter()
                .any(|op| op == subc_protocol::fleet_settings::FLEET_DELIVER_OP),
            supports_edit_note: ack
                .subc_ops
                .iter()
                .any(|op| op == subc_protocol::session::CONFIG_EDIT_NOTE_OP),
            supports_activity: ack
                .subc_capabilities
                .iter()
                .any(|capability| capability == ACTIVITY_LEDGER_CAPABILITY),
            connection_runtime,
            connection_token,
            live_routes: Mutex::new(HashMap::new()),
            dropped_route_frames: AtomicU64::new(0),
            close_token,
            upgrade_notice: CancellationToken::new(),
            dispatch_pools: Mutex::new(Arc::new(DispatchPools::new(RequestPools::new()))),
            catalog_send: tokio::sync::Mutex::new(()),
            config: config::Session::default(),
            served_control_ops: std::sync::OnceLock::new(),
            inner: Mutex::new(ModuleHandleState {
                pending_control_streams: HashMap::new(),
                pending_claim_calls: HashMap::new(),
                writer: Some(writer),
                next_corr: Some(HELLO_CORR + 1),
                pending_catalog_updates: HashMap::new(),
                pending_operator_confirms: HashMap::new(),
                pending_activity_records: HashMap::new(),
                pending_scope_served_by: HashMap::new(),
                pending_config_calls: HashMap::new(),
                pending_agent_commands: HashMap::new(),
                pending_drain_request: HashMap::new(),
                pending_restart_self: HashMap::new(),
                pending_permission_setup: HashMap::new(),
                pending_trust_keys: HashMap::new(),
                current_provides: None,
                catalog_changes: VecDeque::new(),
                upgrade: live_upgrade::UpgradeState::default(),
                closed: false,
            }),
        }
    }
}

impl ModuleHandle {
    /// The current connection's machine id, as delivered on HELLO_ACK. A
    /// reference held across a resume remains valid for the earlier connection.
    ///
    /// `None` means the daemon did not send one (it predates the machine id, or
    /// was embedded without one) or sent a malformed value. Read that as "the
    /// daemon has not named this machine", never as "no machine", and never mint
    /// a substitute. The id is a name, never an authority: see [`MachineId`].
    pub fn machine_id(&self) -> Option<&MachineId> {
        self.generations.metadata().machine_id.as_ref()
    }

    /// The daemon capability identifiers delivered in this connection's HELLO_ACK.
    ///
    /// The list preserves the daemon's order and unknown capability identifiers.
    /// A reference held across a resume remains valid for the earlier connection.
    pub fn daemon_capabilities(&self) -> &[String] {
        &self.generations.metadata().capabilities
    }

    /// The module-to-daemon control ops delivered in this connection's HELLO_ACK
    /// (`subc_ops`), in the daemon's order. A prefix registration sees only the
    /// ops it may use. During a resume this already names the replacement
    /// daemon's ops in [`ModuleHandler::check_resume`] and
    /// [`ModuleHandler::resume_scope_sync`], before anything is sent on the new
    /// connection. A reference held across a resume remains valid for the
    /// earlier connection.
    pub fn daemon_ops(&self) -> &[String] {
        &self.generations.metadata().ops
    }

    /// The current connection's storage descriptor, if supplied by HELLO_ACK.
    /// A reference held across resume still describes the earlier connection.
    pub fn storage(&self) -> Option<&serde_json::Value> {
        self.generations.metadata().storage.as_ref()
    }

    /// Whether this daemon advertised `capability` in this connection's HELLO_ACK.
    ///
    /// Scope owners should check
    /// `daemon_supports(subc_protocol::manifest::CAP_SCOPE_BIND_PROOF_V1)`
    /// before setting `ScopeRecord.bind_proof_sha256` on records sent over
    /// this connection.
    /// Likewise, check [`SCOPE_BILLED_TO_PARENT_CAPABILITY`] before sending
    /// records built with [`ScopeRecord::with_billed_to_parent`].
    ///
    /// Daemons before 0.50.33 list `config.settings/v1` and
    /// `config.settings.projects/v1` only in `server.describe`. Modules that
    /// support those versions must check `server.describe` as well.
    pub fn daemon_supports(&self, capability: &str) -> bool {
        let shared = self.shared();
        shared
            .daemon_capabilities
            .iter()
            .any(|advertised| advertised == capability)
    }

    /// Fetch the daemon's stored signed list of CortexKit signing keys, or with
    /// `refresh` ask the daemon to look for a newer list first.
    ///
    /// The caller must verify the envelope itself before using any key in it.
    /// `envelope` is `None` when the daemon has no usable list. A refresh the
    /// daemon could not complete is not an error here: the reply says
    /// [`TrustKeysRefresh::Failed`], possibly with the older list, and the
    /// caller must then put off new installs.
    ///
    /// The call waits up to 10 seconds, or 45 seconds with `refresh`, because
    /// the daemon may spend 30 seconds on the network. Dropping the future
    /// forgets the reply. Nothing is sent again after a lost connection, and
    /// nothing is sent if this connection's HELLO_ACK does not list
    /// `trust.keys_get`, as on every released daemon and on a module registered
    /// under another module's ID prefix.
    pub async fn trust_keys_get(&self, refresh: bool) -> Result<TrustKeysReply, TrustKeysError> {
        trust_keys::get(self, refresh).await
    }

    /// Ask the daemon for one planned restart of this module. Use
    /// [`RESTART_SELF_DECLARATION_CHANGED`] for new settings, or
    /// [`RESTART_SELF_OS_PERMISSION_GRANTED`] when only a new process can use
    /// a permission a person granted. Reasons are open strings of at most 64
    /// bytes. The restart's record keeps the latest reason.
    ///
    /// `true` means that the restart is scheduled. The module goes on working
    /// and must not exit by itself: the daemon drains and restarts it when
    /// nothing stands in the way. Permission requests allow three restarts in
    /// ten minutes, apart from the one allowed for other reasons. Several
    /// waiting requests become one restart that counts toward each limit they
    /// use. Older daemons that support the operation accept the permission reason
    /// but apply the old limit of one restart in ten minutes for all reasons.
    /// `false` means that the daemon doesn't support the operation. Nothing was sent.
    ///
    /// Don't use this to get rid of a fault. Exit instead, so that the daemon
    /// counts it.
    pub async fn restart_self(&self, reason: &str) -> Result<bool, RestartSelfError> {
        restart_self::ask(self, reason).await
    }

    /// Resolves once this module's connection to the daemon has closed: after a
    /// channel-0 GOODBYE, EOF, or a connection error. A module ends its own
    /// background work on it, so nothing outlives the connection. This future
    /// observes the connection current when it was created, even across resume.
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static {
        let shared = self.shared();
        shared.close_token.clone().cancelled_owned()
    }

    /// Whether this module's connection to the daemon has closed.
    pub fn is_closed(&self) -> bool {
        let shared = self.shared();
        shared.close_token.is_cancelled()
    }

    /// Ask the daemon to replace this module's advertised provider roles in place.
    ///
    /// The returned result resolves when the daemon ACKs the update, rejects it with
    /// a typed channel-0 Error frame, the request times out, or the connection dies.
    pub async fn catalog_update(
        &self,
        provides: Vec<ProviderRole>,
    ) -> Result<(), CatalogUpdateError> {
        self.catalog_update_inner(Some(provides), None, None).await
    }

    /// Replace this module's complete registered role-declaration map in place.
    ///
    /// An empty map (`{}` on the wire) clears all declarations. Requires
    /// subc-daemon 0.44.9 or later; returns [`CatalogUpdateError::NotSupported`]
    /// without sending when HELLO_ACK does not advertise the operation. Invalid
    /// declarations are refused by the daemon as [`CatalogUpdateError::Rejected`],
    /// preserving the previous map and the refusal's code and reason.
    pub async fn update_role_declarations(
        &self,
        role_declarations: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    ) -> Result<(), CatalogUpdateError> {
        let shared = self.shared();
        shared.check_upgrade_fence()?;
        if !shared.supports_role_declarations_update {
            return Err(CatalogUpdateError::NotSupported);
        }
        let body = serde_json::to_vec(
            &ModuleControlRequestFromModule::CatalogUpdateRoleDeclarations {
                role_declarations: serde_json::to_value(&role_declarations)
                    .map_err(|err| CatalogUpdateError::Protocol(err.to_string()))?,
            },
        )
        .map_err(|err| CatalogUpdateError::Protocol(err.to_string()))?;
        let send_guard = shared.catalog_send.lock().await;
        let (corr, writer, rx) = shared.begin_catalog_update()?;
        let _pending = CatalogUpdateGuard {
            shared: shared.clone(),
            corr,
        };
        let frame = Frame::build_with_version(
            shared.negotiated_ver,
            FrameType::Request,
            control_flags(),
            0,
            0,
            corr,
            body,
        )
        .map_err(|err| CatalogUpdateError::Protocol(err.to_string()))?;
        shared
            .queue_catalog_change(
                &writer,
                frame,
                CatalogManifestChange::RoleDeclarations(role_declarations),
            )
            .await?;
        drop(send_guard);
        match timeout(CATALOG_UPDATE_TIMEOUT, rx).await {
            Ok(Ok(Ok(reply))) => match reply.control()? {
                ModuleControlResponseToModule::CatalogUpdateRoleDeclarations {} => Ok(()),
                _ => Err(CatalogUpdateError::Protocol(
                    "unexpected catalog.update_role_declarations response".into(),
                )),
            },
            Ok(Ok(Err(err))) => Err(err),
            Ok(Err(_)) => Err(CatalogUpdateError::ConnectionClosed),
            Err(_) => Err(CatalogUpdateError::Timeout),
        }
    }

    /// Replace provider roles and attest a new static capability declaration.
    ///
    /// The declaration must be the same static metadata emitted by the module's
    /// current manifest; this update exists so the daemon can reconcile live routes
    /// when that attested metadata changes.
    pub async fn catalog_update_with_capabilities(
        &self,
        provides: Vec<ProviderRole>,
        capabilities: CapabilityDeclarations,
    ) -> Result<(), CatalogUpdateError> {
        self.catalog_update_inner(Some(provides), Some(capabilities), None)
            .await
    }

    /// Change readiness without changing provider roles or capability declarations.
    ///
    /// Register with `ready(false)`, start polling the serving future immediately,
    /// and do slow startup work on another task before calling `set_ready(true)`.
    /// Setting readiness to false refuses new binds but leaves existing routes up.
    /// Requires subc-daemon 0.20.3 or later (including subc-daemon 0.38.x).
    ///
    /// Returns [`CatalogUpdateError::Protocol`] without sending if the current roles
    /// are unknown: a catalog replacement is still in flight, or an earlier update
    /// timed out, was cancelled or had an undecodable reply. After an uncertain result, a successful
    /// explicit catalog replacement establishes the roles again.
    pub async fn set_ready(&self, ready: bool) -> Result<(), CatalogUpdateError> {
        self.catalog_update_inner(None, None, Some(ready)).await
    }

    async fn catalog_update_inner(
        &self,
        provides: Option<Vec<ProviderRole>>,
        capabilities: Option<CapabilityDeclarations>,
        ready: Option<bool>,
    ) -> Result<(), CatalogUpdateError> {
        let shared = self.shared();
        shared.check_upgrade_fence()?;
        if !shared.supports_catalog_update {
            return Err(CatalogUpdateError::NotSupported);
        }

        // Order role snapshots and outbound updates together, but release the lock
        // before waiting for ACKs so existing concurrent catalog RPCs still work.
        let send_guard = shared.catalog_send.lock().await;
        let provides = match provides {
            Some(provides) => provides,
            None => {
                let inner = shared.lock_inner();
                if inner.closed {
                    return Err(CatalogUpdateError::ConnectionClosed);
                }
                inner
                    .current_provides
                    .as_ref()
                    .filter(|_| {
                        !inner.catalog_changes.iter().any(|change| {
                            matches!(change.update, CatalogManifestChange::Catalog { .. })
                        })
                    })
                    .cloned()
                    .ok_or_else(|| {
                        CatalogUpdateError::Protocol(
                            "current provider roles are unknown or a catalog update is in flight"
                                .into(),
                        )
                    })?
            }
        };
        let body = serde_json::to_vec(&ModuleControlRequestFromModule::CatalogUpdate {
            provides: provides.clone(),
            capabilities: capabilities.clone(),
            ready,
        })
        .map_err(|err| {
            CatalogUpdateError::Protocol(format!(
                "failed to encode catalog.update request body: {err}"
            ))
        })?;
        let (corr, writer, rx) = shared.begin_catalog_update()?;
        let _pending = CatalogUpdateGuard {
            shared: shared.clone(),
            corr,
        };
        let frame = Frame::build_with_version(
            shared.negotiated_ver,
            FrameType::Request,
            control_flags(),
            0,
            0,
            corr,
            body,
        )
        .map_err(|err| {
            shared.remove_pending_catalog_update(corr);
            CatalogUpdateError::Protocol(format!(
                "failed to build catalog.update request frame: {err}"
            ))
        })?;

        shared
            .queue_catalog_change(
                &writer,
                frame,
                CatalogManifestChange::Catalog {
                    provides,
                    capabilities,
                    ready,
                },
            )
            .await?;
        drop(send_guard);

        match timeout(CATALOG_UPDATE_TIMEOUT, async {
            rx.await
                .map(|reply| reply.and_then(ModuleControlReply::control))
        })
        .await
        {
            Ok(Ok(Ok(ModuleControlResponseToModule::CatalogUpdate {}))) => Ok(()),
            Ok(Ok(Ok(_))) => Err(CatalogUpdateError::Protocol(
                "unexpected catalog.update response".into(),
            )),
            Ok(Ok(Err(err))) => Err(err),
            Ok(Err(_)) => Err(CatalogUpdateError::ConnectionClosed),
            Err(_) => {
                shared.remove_pending_catalog_update(corr);
                Err(CatalogUpdateError::Timeout)
            }
        }
    }

    /// Snapshot the roots served by this module's routable endpoint.
    pub async fn live_roots(&self) -> Result<LiveRootsSnapshot, CatalogUpdateError> {
        let shared = self.shared();
        shared.check_upgrade_fence()?;
        if !shared.supports_live_roots {
            return Err(CatalogUpdateError::NotSupported);
        }
        let body = serde_json::to_vec(&ModuleControlRequestFromModule::LiveRoots {})
            .map_err(|err| CatalogUpdateError::Protocol(err.to_string()))?;
        let (corr, writer, rx) = shared.begin_catalog_update()?;
        let frame = Frame::build_with_version(
            shared.negotiated_ver,
            FrameType::Request,
            control_flags(),
            0,
            0,
            corr,
            body,
        )
        .map_err(|err| {
            shared.remove_pending_catalog_update(corr);
            CatalogUpdateError::Protocol(err.to_string())
        })?;
        if let Err(error) = shared.queue_request(&writer, frame).await {
            shared.remove_pending_catalog_update(corr);
            return Err(error);
        }
        match timeout(CATALOG_UPDATE_TIMEOUT, async {
            rx.await
                .map(|reply| reply.and_then(ModuleControlReply::control))
        })
        .await
        {
            Ok(Ok(Ok(ModuleControlResponseToModule::LiveRoots {
                roots,
                unknown_root_bindings,
                total_bindings,
            }))) => Ok(LiveRootsSnapshot {
                roots,
                unknown_root_bindings,
                total_bindings,
            }),
            Ok(Ok(Ok(_))) => Err(CatalogUpdateError::Protocol(
                "unexpected live_roots response".into(),
            )),
            Ok(Ok(Err(err))) => Err(err),
            Ok(Err(_)) => Err(CatalogUpdateError::ConnectionClosed),
            Err(_) => {
                shared.remove_pending_catalog_update(corr);
                Err(CatalogUpdateError::Timeout)
            }
        }
    }

    /// Register this module's full scope set with the daemon (`scope.sync`).
    ///
    /// Owners can set [`ScopeRecord::workdir`] and [`ScopeRecord::project_id`] with
    /// the record builders after discovering `scope-workdir/v1`. These fields
    /// attribute the session and grant no authority.
    ///
    /// The owner is this module; nothing in the request names it. `scopes` is
    /// the whole set: a live scope left out ends. `generation` must be larger
    /// than the last one the daemon accepted from this owner's sync authority,
    /// or the sync is refused with `scope_sync_stale`.
    ///
    /// A refusal of the whole sync comes back as [`ScopeCallError::Refused`]
    /// carrying the daemon's code (see `subc_protocol::error_codes`, e.g.
    /// `SCOPE_SYNC_STALE`, `SCOPE_SYNC_NOT_AUTHORITY`), and nothing changed.
    /// Only a module the daemon itself launched can hold sync authority.
    pub async fn scope_sync(
        &self,
        generation: u64,
        scopes: Vec<ScopeRecord>,
    ) -> Result<ScopeSyncReply, ScopeCallError> {
        let shared = self.shared();
        live_upgrade::ScopeRequest::check_fence(&shared)?;
        if !shared.supports_scope_sync {
            return Err(ScopeCallError::NotSupported { op: SCOPE_SYNC_OP });
        }
        let request = ModuleControlRequestFromModule::ScopeSync { generation, scopes };
        let reply = live_upgrade::ScopeRequest::call(&shared, SCOPE_SYNC_OP, &request).await?;
        live_upgrade::ScopeRequest::decode_sync(reply)
    }

    /// Apply a delta to this module's scope set (`scope.apply`).
    ///
    /// This connection must first have established sync authority through an
    /// accepted [`Self::scope_sync`]. `generation` shares the full-sync sequence
    /// and must exceed the last accepted generation. Unnamed scopes stay live;
    /// `end` ends only the named ref at the named epoch.
    ///
    /// Whole-call refusals return [`ScopeCallError::Refused`] without changing
    /// the set or generation. Per-record refusals and `not_live` ends remain in
    /// the reply. Without `scope.apply` in HELLO_ACK, nothing is sent.
    pub async fn scope_apply(
        &self,
        generation: u64,
        upsert: Vec<ScopeRecord>,
        end: Vec<ScopeEnd>,
    ) -> Result<ScopeApplyReply, ScopeCallError> {
        let shared = self.shared();
        live_upgrade::ScopeRequest::check_fence(&shared)?;
        if !shared.supports_scope_apply {
            return Err(ScopeCallError::NotSupported { op: SCOPE_APPLY_OP });
        }
        let request = ModuleControlRequestFromModule::ScopeApply {
            generation,
            upsert,
            end,
        };
        match live_upgrade::ScopeRequest::call(&shared, SCOPE_APPLY_OP, &request)
            .await?
            .control()
            .map_err(ScopeCallError::from_control_error)?
        {
            ModuleControlResponseToModule::ScopeApply {
                generation,
                results,
                end_results,
                ended,
            } => Ok(ScopeApplyReply {
                generation,
                results,
                end_results,
                ended,
            }),
            other => Err(ScopeCallError::Protocol(format!(
                "unexpected {SCOPE_APPLY_OP} response: {other:?}"
            ))),
        }
    }

    /// Read one scope's current state (`scope.describe`). Any registered
    /// module may read any owner's scope.
    ///
    /// An unknown ref is not an error: the daemon answers it with status
    /// `not_live`. `owner_synced` says whether the owner has synced since this
    /// daemon started (if so, the scope is gone), and `owner_configured` whether
    /// the owner is a module the daemon supervises (if not, it never will sync).
    pub async fn scope_describe(
        &self,
        owner: Principal,
        scope_ref: String,
    ) -> Result<ScopeDescribeReply, ScopeCallError> {
        let shared = self.shared();
        live_upgrade::ScopeRequest::check_fence(&shared)?;
        if !shared.supports_scope_describe {
            return Err(ScopeCallError::NotSupported {
                op: SCOPE_DESCRIBE_OP,
            });
        }
        let request = ModuleControlRequestFromModule::ScopeDescribe { owner, scope_ref };
        match live_upgrade::ScopeRequest::call(&shared, SCOPE_DESCRIBE_OP, &request)
            .await?
            .control()
            .map_err(ScopeCallError::from_control_error)?
        {
            ModuleControlResponseToModule::ScopeDescribe {
                status,
                scope_epoch,
                daemon_incarnation,
                owner_synced,
                owner_configured,
                scope,
            } => Ok(ScopeDescribeReply {
                status,
                scope_epoch,
                daemon_incarnation,
                owner_synced,
                owner_configured,
                scope,
            }),
            other => Err(ScopeCallError::Protocol(format!(
                "unexpected {SCOPE_DESCRIBE_OP} response: {other:?}"
            ))),
        }
    }

    /// Ask the operator to authorise one in-flight, unchanged write.
    ///
    /// Every error means the module must refuse the write. `Ok(())` authorises
    /// only the write this call was made for; it must never be cached or reused.
    /// The daemon checks the summary and whether this module may ask for the
    /// caller's route. No failure is retried.
    ///
    /// A consumer call that may trigger confirmation must set
    /// [`CallOptions::timeout`] to at least 300 seconds. This helper waits up to
    /// 295 seconds, including egress backpressure, and dropping it withdraws an
    /// accepted request.
    pub async fn confirm_operator(
        &self,
        summary: &str,
        caller_route: &RouteHandle,
    ) -> Result<(), OperatorConfirmError> {
        self.confirm_operator_with_deadline(summary, caller_route, OPERATOR_CONFIRM_TIMEOUT)
            .await
    }

    /// Ask the operator to authorise one in-flight, unchanged write for a named
    /// management operation.
    ///
    /// This sends the same `operator.confirm` request as [`Self::confirm_operator`],
    /// with `kind` set to `"operation"` and `operation` set to the given name.
    /// It shares the same deadline, withdrawal-on-drop and error mapping: every
    /// error means the module must refuse the write, and `Ok(())` authorises
    /// only the write this call was made for; it must never be cached or reused.
    ///
    /// A later daemon may answer without a prompt only when the name is listed
    /// in this module's manifest `confirm_operations`; the daemon decides.
    /// Naming an operation the module did not declare still prompts; it is not
    /// refused.
    /// An empty name is refused locally as
    /// [`OperatorConfirmError::OperationInvalid`] without sending anything.
    ///
    /// A consumer call that may trigger confirmation must set
    /// [`CallOptions::timeout`] to at least 300 seconds. This helper waits up to
    /// 295 seconds, including egress backpressure, and dropping it withdraws an
    /// accepted request.
    pub async fn confirm_operation(
        &self,
        summary: &str,
        caller_route: &RouteHandle,
        operation: &str,
    ) -> Result<(), OperatorConfirmError> {
        self.ask_operator(
            OperatorQuestion::new(summary).operation(operation),
            caller_route,
        )
        .await
        .map(|_| ())
    }

    /// Ask the operator to authorise pairing or enrolling a device or credential.
    ///
    /// This sends the same `operator.confirm` request as [`Self::confirm_operator`],
    /// with `kind` set to `"enrollment"`. It shares the same deadline,
    /// withdrawal-on-drop and error mapping: every error means the module must
    /// refuse the enrollment, and `Ok(())` authorises only the enrollment this
    /// call was made for; it must never be cached or reused.
    ///
    /// The daemon never approves an enrollment without an operator prompt; it
    /// may still refuse one before prompting, as for any confirmation. A
    /// daemon built against subc-protocol before 0.33.5 ignores the kind and
    /// treats the request as [`Self::confirm_operator`] does.
    ///
    /// A consumer call that may trigger confirmation must set
    /// [`CallOptions::timeout`] to at least 300 seconds. This helper waits up to
    /// 295 seconds, including egress backpressure, and dropping it withdraws an
    /// accepted request.
    pub async fn confirm_enrollment(
        &self,
        summary: &str,
        caller_route: &RouteHandle,
    ) -> Result<(), OperatorConfirmError> {
        self.ask_operator(OperatorQuestion::new(summary).enrollment(), caller_route)
            .await
            .map(|_| ())
    }

    pub(crate) async fn confirm_operator_with_deadline(
        &self,
        summary: &str,
        caller_route: &RouteHandle,
        duration: Duration,
    ) -> Result<(), OperatorConfirmError> {
        self.ask_operator_within(OperatorQuestion::new(summary), caller_route, duration)
            .await
            .map(|_| ())
    }

    /// Send one confirmation on the connection `shared` stands for, so that a
    /// capability checked on it still holds for the request.
    async fn send_confirm(
        &self,
        shared: &Arc<ModuleHandleShared>,
        request: OperatorConfirmRequest,
        caller_route: &RouteHandle,
        duration: Duration,
    ) -> Result<OperatorConfirmReply, OperatorConfirmError> {
        if caller_route.connection_token() != shared.connection_token {
            return Err(OperatorConfirmError::NotPermitted);
        }
        if !shared.supports_operator_confirm {
            return Err(OperatorConfirmError::Unsupported);
        }
        let reply = shared.send_operator_confirm(request, duration).await?;
        match reply.header.ty {
            FrameType::Response => {
                match serde_json::from_slice::<OperatorConfirmReply>(&reply.body) {
                    Ok(body) if body.outcome == "confirmed" => Ok(body),
                    _ => Err(OperatorConfirmError::ConnectionLost),
                }
            }
            FrameType::Error => match serde_json::from_slice::<ErrorBody>(&reply.body) {
                Ok(body) => Err(classify_operator_confirm_error(&body)
                    .unwrap_or(OperatorConfirmError::PresenceUnavailable)),
                Err(_) => Err(OperatorConfirmError::ConnectionLost),
            },
            _ => Err(OperatorConfirmError::ConnectionLost),
        }
    }

    /// Emit an uncorrelated Push on a live route.
    pub async fn push(
        &self,
        handle: &RouteHandle,
        body: Vec<u8>,
        admission_class: Option<AdmissionClass>,
    ) -> Result<(), SubcModuleError> {
        let shared = self.shared();
        self.validate_route(*handle)?;
        let writer = shared
            .lock_inner()
            .writer
            .clone()
            .ok_or(SubcModuleError::WriterClosed)?;
        let frame = Frame::build_with_version(
            shared.negotiated_ver,
            FrameType::Push,
            data_flags().with_admission_class(admission_class.unwrap_or(AdmissionClass::Normal)),
            handle.channel,
            handle.epoch,
            0,
            body,
        )
        .map_err(SubcModuleError::FrameBuild)?;
        shared
            .queue_request(&writer, frame)
            .await
            .map_err(|_| SubcModuleError::WriterClosed)
    }

    /// Number of unknown or stale route frames silently dropped by endpoint validation.
    pub fn dropped_route_frames(&self) -> u64 {
        let shared = self.shared();
        shared.dropped_route_frames.load(Ordering::Relaxed)
    }

    fn validate_route(&self, handle: RouteHandle) -> Result<(), SubcModuleError> {
        let shared = self.shared();
        if handle.connection_token() != shared.connection_token {
            return Err(SubcModuleError::StaleRouteHandle(handle));
        }
        let routes = shared
            .live_routes
            .lock()
            .map_err(|_| SubcModuleError::InFlightPoisoned)?;
        if routes.get(&handle.channel) == Some(&handle) {
            Ok(())
        } else {
            Err(SubcModuleError::StaleRouteHandle(handle))
        }
    }

    fn install_route(&self, handle: RouteHandle) -> Result<(), SubcModuleError> {
        let shared = self.shared();
        shared
            .live_routes
            .lock()
            .map_err(|_| SubcModuleError::InFlightPoisoned)?
            .insert(handle.channel, handle);
        Ok(())
    }

    fn installed_route(&self, channel: u16) -> Result<Option<RouteHandle>, SubcModuleError> {
        let shared = self.shared();
        let route = shared
            .live_routes
            .lock()
            .map_err(|_| SubcModuleError::InFlightPoisoned)?
            .get(&channel)
            .copied();
        Ok(route)
    }

    fn remove_route(&self, handle: RouteHandle) -> Result<bool, SubcModuleError> {
        let shared = self.shared();
        let mut routes = shared
            .live_routes
            .lock()
            .map_err(|_| SubcModuleError::InFlightPoisoned)?;
        if routes.get(&handle.channel) == Some(&handle) {
            routes.remove(&handle.channel);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn validate_ingress(&self, channel: u16, epoch: u32) -> Result<bool, SubcModuleError> {
        let shared = self.shared();
        let handle = RouteHandle::new(channel, epoch, shared.connection_token);
        let valid = shared
            .live_routes
            .lock()
            .map_err(|_| SubcModuleError::InFlightPoisoned)?
            .get(&channel)
            == Some(&handle);
        if !valid {
            shared.dropped_route_frames.fetch_add(1, Ordering::Relaxed);
        }
        Ok(valid)
    }

    fn route_handle(&self, channel: u16, epoch: u32) -> RouteHandle {
        let shared = self.shared();
        RouteHandle::new(channel, epoch, shared.connection_token)
    }

    fn handle_control_reply(&self, frame: Frame) -> bool {
        let shared = self.shared();
        let Some(frame) = self.handle_control_stream_frame(frame) else {
            return true;
        };
        if let Some(reply) = shared
            .lock_inner()
            .pending_permission_setup
            .remove(&frame.header.corr)
        {
            let _ = reply.send(frame);
            return true;
        }
        if let Some(reply) = shared
            .lock_inner()
            .pending_trust_keys
            .remove(&frame.header.corr)
        {
            let _ = reply.send(frame);
            return true;
        }
        if let Some(reply) = shared
            .lock_inner()
            .pending_restart_self
            .remove(&frame.header.corr)
        {
            let _ = reply.send(frame);
            return true;
        }
        if let Some(reply) = shared
            .lock_inner()
            .pending_drain_request
            .remove(&frame.header.corr)
        {
            let _ = reply.send(frame);
            return true;
        }
        let claim_reply = shared
            .lock_inner()
            .pending_claim_calls
            .remove(&frame.header.corr);
        if let Some(reply) = claim_reply {
            let _ = reply.send(frame);
            return true;
        }
        let config_reply = shared
            .lock_inner()
            .pending_config_calls
            .remove(&frame.header.corr);
        if let Some(reply) = config_reply {
            let _ = reply.send(frame);
            return true;
        }
        if let Some(reply) = shared
            .lock_inner()
            .pending_agent_commands
            .remove(&frame.header.corr)
        {
            let _ = reply.send(frame);
            return true;
        }
        let served_by_reply = shared
            .lock_inner()
            .pending_scope_served_by
            .remove(&frame.header.corr);
        if let Some(reply) = served_by_reply {
            let _ = reply.send(frame);
            return true;
        }
        let activity_reply = shared
            .lock_inner()
            .pending_activity_records
            .remove(&frame.header.corr);
        if let Some(reply) = activity_reply {
            let _ = reply.send(frame);
            return true;
        }
        let operator_reply = shared
            .lock_inner()
            .pending_operator_confirms
            .remove(&frame.header.corr);
        if let Some(reply) = operator_reply {
            let _ = reply.send(frame);
            return true;
        }
        let Some(reply) = shared.take_pending_catalog_update(frame.header.corr) else {
            return false;
        };
        let result = match frame.header.ty {
            FrameType::Response => serde_json::from_slice::<ModuleControlReply>(&frame.body)
                .map_err(|err| {
                    CatalogUpdateError::Protocol(format!(
                        "invalid module control response body: {err}"
                    ))
                }),
            FrameType::Error => match serde_json::from_slice::<ErrorBody>(&frame.body) {
                Ok(body) => Err(match body.code.as_str() {
                    "catalog_update_frozen_field" => CatalogUpdateError::FrozenField(body),
                    "not_registered" => CatalogUpdateError::NotRegistered(body),
                    _ => CatalogUpdateError::Rejected(body),
                }),
                Err(err) => Err(CatalogUpdateError::Protocol(format!(
                    "invalid catalog.update error body: {err}"
                ))),
            },
            ty => Err(CatalogUpdateError::Protocol(format!(
                "unexpected catalog.update terminal frame: {ty:?}"
            ))),
        };
        let outcome = match &result {
            Ok(ModuleControlReply::Control(reply)) => match reply.as_ref() {
                ModuleControlResponseToModule::CatalogUpdate {} => {
                    CatalogChangeOutcome::AcceptedCatalog
                }
                ModuleControlResponseToModule::CatalogUpdateRoleDeclarations {} => {
                    CatalogChangeOutcome::AcceptedRoleDeclarations
                }
                _ => CatalogChangeOutcome::Unknown,
            },
            Err(CatalogUpdateError::FrozenField(_))
            | Err(CatalogUpdateError::NotRegistered(_))
            | Err(CatalogUpdateError::Rejected(_)) => CatalogChangeOutcome::Rejected,
            _ => CatalogChangeOutcome::Unknown,
        };
        shared.finish_catalog_change(frame.header.corr, outcome);
        let _ = reply.send(result);
        true
    }

    fn close_connection(&self) {
        let shared = self.shared();
        shared.close_connection();
    }
}

impl ModuleHandleShared {
    fn begin_catalog_update(&self) -> Result<CatalogUpdateRequest, CatalogUpdateError> {
        self.begin_control_call(false)
    }

    fn begin_control_call(
        &self,
        resume_sync: bool,
    ) -> Result<CatalogUpdateRequest, CatalogUpdateError> {
        let mut inner = self.lock_inner();
        if !resume_sync && inner.upgrade.fenced() {
            return Err(CatalogUpdateError::Rejected(live_upgrade::upgrade_refusal()));
        }
        if inner.closed {
            return Err(CatalogUpdateError::ConnectionClosed);
        }
        let Some(writer) = inner.writer.clone() else {
            drop(inner);
            self.close_connection();
            return Err(CatalogUpdateError::ConnectionClosed);
        };
        let Some(corr) = next_module_control_corr(&mut inner) else {
            drop(inner);
            self.close_connection();
            return Err(CatalogUpdateError::ConnectionClosed);
        };
        let (tx, rx) = oneshot::channel();
        inner.pending_catalog_updates.insert(corr, tx);
        Ok((corr, writer, rx))
    }

    fn begin_operator_confirm(&self) -> Result<OperatorConfirmRequestWaiter, OperatorConfirmError> {
        let mut inner = self.lock_inner();
        if inner.closed || inner.upgrade.fenced() {
            return Err(OperatorConfirmError::ConnectionLost);
        }
        let Some(writer) = inner.writer.clone() else {
            drop(inner);
            self.close_connection();
            return Err(OperatorConfirmError::ConnectionLost);
        };
        let Some(corr) = next_module_control_corr(&mut inner) else {
            drop(inner);
            self.close_connection();
            return Err(OperatorConfirmError::ConnectionLost);
        };
        let (tx, rx) = oneshot::channel();
        inner.pending_operator_confirms.insert(corr, tx);
        Ok((corr, writer, rx))
    }

    fn take_pending_catalog_update(&self, corr: u64) -> Option<CatalogUpdateReply> {
        self.lock_inner().pending_catalog_updates.remove(&corr)
    }

    fn remove_pending_catalog_update(&self, corr: u64) {
        let removed = self
            .lock_inner()
            .pending_catalog_updates
            .remove(&corr)
            .is_some();
        if removed {
            self.finish_catalog_change(corr, CatalogChangeOutcome::Unknown);
        }
    }

    fn finish_catalog_change(&self, corr: u64, outcome: CatalogChangeOutcome) {
        let mut inner = self.lock_inner();
        if let Some(change) = inner
            .catalog_changes
            .iter_mut()
            .find(|change| change.corr == corr)
        {
            change.outcome = Some(outcome);
        }
        // Replies may arrive out of order. Apply their effects in send order,
        // including replies whose caller dropped its waiting future.
        while inner
            .catalog_changes
            .front()
            .is_some_and(|change| change.outcome.is_some())
        {
            let change = inner.catalog_changes.pop_front().expect("completed change");
            match (change.outcome.expect("completed outcome"), change.update) {
                (
                    CatalogChangeOutcome::AcceptedCatalog,
                    CatalogManifestChange::Catalog {
                        provides,
                        capabilities,
                        ready,
                    },
                ) => {
                    inner.current_provides = Some(provides.clone());
                    inner.upgrade.update_manifest(|manifest| {
                        manifest.provides = provides;
                        if capabilities.is_some() {
                            manifest.capabilities = capabilities;
                        }
                        if ready.is_some() {
                            manifest.ready = ready;
                        }
                    });
                }
                (
                    CatalogChangeOutcome::AcceptedRoleDeclarations,
                    CatalogManifestChange::RoleDeclarations(declarations),
                ) => {
                    inner
                        .upgrade
                        .update_manifest(|manifest| manifest.role_declarations = declarations);
                }
                (
                    CatalogChangeOutcome::Unknown | CatalogChangeOutcome::AcceptedRoleDeclarations,
                    CatalogManifestChange::Catalog { .. },
                ) => inner.current_provides = None,
                _ => {}
            }
        }
    }

    fn close_connection(&self) {
        let pending = {
            let mut inner = self.lock_inner();
            if inner.closed {
                return;
            }
            inner.closed = true;
            inner.writer = None;
            inner.catalog_changes.clear();
            self.close_token.cancel();
            // Dropping these senders wakes raw-frame waiters immediately.
            inner.pending_operator_confirms.clear();
            inner.pending_activity_records.clear();
            inner.pending_scope_served_by.clear();
            inner.pending_drain_request.clear();
            inner.pending_restart_self.clear();
            inner.pending_permission_setup.clear();
            inner.pending_trust_keys.clear();
            inner.pending_config_calls.clear();
            inner.pending_agent_commands.clear();
            inner.pending_claim_calls.clear();
            inner.pending_control_streams.clear();
            inner
                .pending_catalog_updates
                .drain()
                .map(|(_, reply)| reply)
                .collect::<Vec<_>>()
        };
        self.clear_live_routes();
        for reply in pending {
            let _ = reply.send(Err(CatalogUpdateError::ConnectionClosed));
        }
    }

    fn clear_live_routes(&self) {
        if let Ok(mut routes) = self.live_routes.lock() {
            routes.clear();
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, ModuleHandleState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn classify_operator_confirm_error(body: &ErrorBody) -> Option<OperatorConfirmError> {
    let error = match body.code.as_str() {
        error_codes::OPERATOR_DECLINED => {
            let detail = body.detail.as_ref();
            if detail
                .and_then(|detail| detail.get("reason"))
                .and_then(serde_json::Value::as_str)
                == Some("backoff")
            {
                OperatorConfirmError::Backoff {
                    retry_after_ms: detail
                        .and_then(|detail| detail.get("retry_after_ms"))
                        .and_then(serde_json::Value::as_u64),
                }
            } else {
                OperatorConfirmError::Declined
            }
        }
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE => match body
            .detail
            .as_ref()
            .and_then(|detail| detail.get("reason"))
            .and_then(serde_json::Value::as_str)
        {
            Some("unsupported_platform") => OperatorConfirmError::PresenceUnsupportedPlatform,
            Some("timeout") => OperatorConfirmError::PresenceTimedOut,
            Some("operator_prompt_setup_required") => OperatorConfirmError::PresenceSetupRequired,
            Some(subc_control::operator_prompt::ACCOUNT_WITHOUT_PASSWORD) => {
                OperatorConfirmError::PresenceAccountWithoutPassword
            }
            Some("module_limit" | "queue_full" | "provider_stuck") => {
                OperatorConfirmError::PresenceBusy
            }
            Some("app_only") => OperatorConfirmError::PresenceAppOnly,
            Some("no_key") => OperatorConfirmError::PresenceNoKey,
            Some("not_connected") => OperatorConfirmError::PresenceNotConnected,
            Some("timed_out") => OperatorConfirmError::PresenceTimedOut,
            Some("withdrawn") => OperatorConfirmError::PresenceWithdrawn,
            _ => OperatorConfirmError::PresenceUnavailable,
        },
        error_codes::OPERATOR_SUMMARY_INVALID => OperatorConfirmError::SummaryInvalid,
        error_codes::OPERATOR_REQUEST_NOT_PERMITTED | "not_registered" => {
            OperatorConfirmError::NotPermitted
        }
        "unsupported_control_frame" => OperatorConfirmError::Unsupported,
        _ => return None,
    };
    Some(error)
}

fn next_module_control_corr(inner: &mut ModuleHandleState) -> Option<u64> {
    let corr = inner.next_corr?;
    inner.next_corr = corr.checked_add(1);
    Some(corr)
}

struct OperatorConfirmGuard {
    shared: Arc<ModuleHandleShared>,
    runtime: tokio::runtime::Handle,
    writer: mpsc::Sender<Frame>,
    corr: u64,
    accepted: bool,
    armed: bool,
}

impl Drop for OperatorConfirmGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.shared
            .lock_inner()
            .pending_operator_confirms
            .remove(&self.corr);
        if !self.accepted {
            return;
        }
        let Ok(cancel) = Frame::build_with_version(
            self.shared.negotiated_ver,
            FrameType::Cancel,
            control_flags(),
            0,
            0,
            self.corr,
            Vec::new(),
        ) else {
            return;
        };
        match self.writer.try_send(cancel) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(cancel)) => {
                // The connection owns this task even if the future was polled
                // on another runtime or dropped from a plain thread. A full
                // egress buffer delays withdrawal; it must not discard it.
                let writer = self.writer.clone();
                self.runtime.spawn(async move {
                    let _ = writer.send(cancel).await;
                });
            }
        }
    }
}

/// Failure to authorise a write through [`ModuleHandle::confirm_operator`],
/// [`ModuleHandle::confirm_operation`] or [`ModuleHandle::confirm_enrollment`].
/// Every variant requires the module to refuse the write, with one exception
/// described on [`OperatorConfirmError::PresenceUnsupportedPlatform`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperatorConfirmError {
    Declined,
    /// The daemon did not ask because a recent decline is still in effect.
    /// Older daemons omit the remaining cooldown, so `retry_after_ms` may be absent.
    Backoff {
        retry_after_ms: Option<u64>,
    },
    /// The daemon answered `operator_presence_unavailable` with no reason or
    /// a reason without its own variant, such as `provider_error`, `no_presence`,
    /// `root_user`, or `queue_wait`. This also covers unrecognized daemon
    /// error codes.
    PresenceUnavailable,
    /// The daemon showed no prompt because the operating system is not
    /// supported. It answered `operator_presence_unavailable` with
    /// `detail.reason` `unsupported_platform`. Linux uses polkit, macOS
    /// uses Touch ID, and Windows uses Windows Hello.
    ///
    /// Like every variant, this refuses the write by default. A module may
    /// treat it differently only where its owner has ruled that, on a platform
    /// without a prompt, a confirmation typed by a person in a local app
    /// counts, and the product says so. No other error permits that fallback.
    PresenceUnsupportedPlatform,
    SummaryInvalid,
    /// The operation name for [`ModuleHandle::confirm_operation`] was empty.
    /// Operation names have no lexical grammar in Rust; membership in the
    /// module's manifest `confirm_operations` is decided by the daemon, which
    /// prompts for any name it does not recognise. Only the empty string can
    /// never name an operation, so it is refused before sending.
    OperationInvalid,
    NotPermitted,
    Unsupported,
    /// The prompt was shown but nobody answered it before the daemon's
    /// deadline: `operator_presence_unavailable` with `detail.reason`
    /// `timeout`, or `timed_out` when a paired device was asked and didn't
    /// answer in time. The write is refused like every other variant; the separate
    /// variant only lets a module tell the person that the prompt went
    /// unanswered rather than that it couldn't be shown.
    PresenceTimedOut,
    /// The daemon answered `operator_presence_unavailable` with `detail.reason`
    /// `operator_prompt_setup_required`: the per-user polkit action is missing.
    PresenceSetupRequired,
    /// The daemon answered `operator_presence_unavailable` with `detail.reason`
    /// `module_limit`, `queue_full`, or `provider_stuck`.
    PresenceBusy,
    /// The client did not get a usable daemon reply: its deadline elapsed,
    /// the request could not be sent, the transport closed, or the reply
    /// could not be read or decoded.
    ConnectionLost,
    /// The daemon answered `operator_presence_unavailable` with `detail.reason`
    /// `app_only`: the computer's safety level lets this action be approved only
    /// from the Alfonso app, so it showed no prompt for a request from anywhere
    /// else. The write is refused like every other variant; the separate variant
    /// lets a module tell the person to use the app. It comes last so the
    /// variants before it keep their discriminants.
    PresenceAppOnly,
    /// The check had to run on a paired device (for a route Connected Devices
    /// opened for a paired phone or desktop), and that device has no approval
    /// key registered with this computer: `operator_presence_unavailable` with
    /// `detail.reason` `no_key`. The person sets up approvals on that device
    /// with this computer first.
    PresenceNoKey,
    /// The paired device that must answer isn't connected right now:
    /// `operator_presence_unavailable` with `detail.reason` `not_connected`.
    PresenceNotConnected,
    /// Connected Devices withdrew the check before the paired device answered:
    /// `operator_presence_unavailable` with `detail.reason` `withdrawn`. A
    /// person's refusal arrives as [`OperatorConfirmError::Declined`] instead.
    PresenceWithdrawn,
    /// The account of this computer has no password, and Verify it's you needs one:
    /// `operator_presence_unavailable` with `detail.reason`
    /// `account_without_password`. Tell the person to set a password first;
    /// asking again before that can't succeed.
    PresenceAccountWithoutPassword,
}

impl fmt::Display for OperatorConfirmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Declined => "operator declined the write",
            Self::Backoff { retry_after_ms: None } => {
                "refused without asking you to verify it's you: a recent decline holds new requests for a short time"
            }
            Self::PresenceUnavailable => "Not done. Verifying it's you didn't complete.",
            Self::PresenceTimedOut => {
                "Not done. Verifying it's you didn't complete in time."
            }
            Self::PresenceUnsupportedPlatform => {
                "Not done. This computer can't show the Verify it's you prompt."
            }
            Self::PresenceSetupRequired => {
                subc_control::operator_prompt::SETUP_REQUIRED_REFUSAL
            }
            Self::PresenceAccountWithoutPassword => {
                subc_control::operator_prompt::ACCOUNT_WITHOUT_PASSWORD_REFUSAL
            }
            Self::PresenceBusy => {
                "another Verify it's you request is waiting; try again after it is answered"
            }
            Self::PresenceAppOnly => {
                "this computer's safety level allows this action only from the Alfonso app"
            }
            Self::PresenceNoKey => {
                "the paired device has no approval key for this computer; set up approvals there first"
            }
            Self::PresenceNotConnected => "the paired device that must confirm isn't connected",
            Self::PresenceWithdrawn => {
                "Not done. Verifying it's you on the paired device was withdrawn before an answer."
            }
            Self::ConnectionLost => "lost the connection to the daemon before it answered",
            Self::SummaryInvalid => "operator confirmation summary is invalid",
            Self::OperationInvalid => "operator confirmation operation is invalid",
            Self::NotPermitted => "operator confirmation is not permitted for this route",
            Self::Unsupported => "daemon does not support operator confirmation",
            Self::Backoff {
                retry_after_ms: Some(_),
            } => return write!(
                f,
                "refused without asking you to verify it's you: a recent decline holds new requests for {} s",
                self.backoff_seconds().expect("backoff retry duration is present")
            ),
        })
    }
}

impl OperatorConfirmError {
    fn backoff_seconds(&self) -> Option<u64> {
        match self {
            Self::Backoff {
                retry_after_ms: Some(milliseconds),
            } => Some(milliseconds / 1_000 + u64::from(!milliseconds.is_multiple_of(1_000))),
            _ => None,
        }
    }
}

impl Error for OperatorConfirmError {}

/// Errors returned by [`ModuleHandle::catalog_update`], [`ModuleHandle::set_ready`]
/// and [`ModuleHandle::update_role_declarations`].
/// An announced upgrade rejects new calls locally with `module_reloading` and
/// `detail.reason` set to `daemon_upgrade`; no request was sent.
#[derive(Debug)]
pub enum CatalogUpdateError {
    NotSupported,
    FrozenField(ErrorBody),
    NotRegistered(ErrorBody),
    Rejected(ErrorBody),
    Timeout,
    ConnectionClosed,
    Protocol(String),
}

impl fmt::Display for CatalogUpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSupported => write!(
                f,
                "daemon HELLO_ACK did not advertise catalog.update support"
            ),
            Self::FrozenField(body) => {
                write!(f, "catalog.update rejected frozen field: {}", body.message)
            }
            Self::NotRegistered(body) => write!(
                f,
                "catalog.update requires a registered module: {}",
                body.message
            ),
            Self::Rejected(body) => write!(
                f,
                "catalog.update rejected by subc: {} ({})",
                body.code, body.message
            ),
            Self::Timeout => write!(f, "catalog.update timed out waiting for an ACK"),
            Self::ConnectionClosed => {
                write!(f, "subc connection closed before catalog.update completed")
            }
            Self::Protocol(message) => write!(f, "catalog.update protocol error: {message}"),
        }
    }
}

impl Error for CatalogUpdateError {}

/// Errors returned by [`ModuleHandle::scope_sync`], [`ModuleHandle::scope_apply`] and
/// [`ModuleHandle::scope_describe`].
///
/// Non-exhaustive so a later failure kind can be added without breaking
/// callers' matches. Match the variants you handle, and treat any other variant
/// as a call whose effect you cannot know: after `scope_sync` or `scope_apply`,
/// send a full `scope_sync` at a higher generation rather than assume the change
/// did or did not apply.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScopeCallError {
    /// HELLO_ACK did not advertise the operation (or its required capability),
    /// so nothing was sent.
    NotSupported { op: &'static str },
    /// The daemon sent a channel-0 Error frame, or the SDK refused to send the
    /// request during an announced upgrade (`module_reloading`). Compare `code` against
    /// the constants in `subc_protocol::error_codes` (`SCOPE_SYNC_STALE`,
    /// `SCOPE_SYNC_NOT_AUTHORITY`, `SCOPE_LIVE_LIMIT_EXCEEDED`, ...). `detail`
    /// holds the optional structured data from the refusal.
    Refused {
        code: String,
        message: String,
        detail: Option<serde_json::Value>,
    },
    /// No reply arrived in time. The daemon may still have applied the change.
    Timeout,
    /// The connection closed before a reply arrived.
    ConnectionClosed,
    /// The reply could not be read, or was a reply to a different op.
    Protocol(String),
}

impl ScopeCallError {
    /// The error code, when the daemon or SDK refused the request.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => Some(code),
            _ => None,
        }
    }

    /// The optional structured data from the daemon or SDK refusal.
    pub fn detail(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Refused { detail, .. } => detail.as_ref(),
            _ => None,
        }
    }

    /// Whether the call was refused because the daemon is upgrading. If `true`,
    /// the call was not applied and may be resent after reconnecting to the daemon.
    /// Other `module_reloading` refusals give no such promise.
    pub fn is_daemon_upgrade(&self) -> bool {
        self.code() == Some(subc_protocol::error_codes::MODULE_RELOADING)
            && self
                .detail()
                .and_then(|detail| detail.get("reason"))
                .and_then(serde_json::Value::as_str)
                == Some("daemon_upgrade")
    }

    /// Convert an error from the pending-reply handling that scope calls share
    /// with `catalog_update`, which reports failures as `CatalogUpdateError`.
    /// For a refusal, keep its code, message and detail whatever the code is.
    fn from_control_error(err: CatalogUpdateError) -> Self {
        match err {
            CatalogUpdateError::FrozenField(body)
            | CatalogUpdateError::NotRegistered(body)
            | CatalogUpdateError::Rejected(body) => Self::Refused {
                code: body.code,
                message: body.message,
                detail: body.detail,
            },
            CatalogUpdateError::Timeout => Self::Timeout,
            CatalogUpdateError::ConnectionClosed => Self::ConnectionClosed,
            CatalogUpdateError::Protocol(message) => Self::Protocol(message),
            // The shared reply handling never returns this: whether the
            // daemon supports an op is checked before the request is sent.
            CatalogUpdateError::NotSupported => {
                Self::Protocol("unexpected NotSupported from the control reply table".into())
            }
        }
    }
}

impl fmt::Display for ScopeCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSupported { op } => {
                write!(f, "daemon HELLO_ACK did not advertise {op} support")
            }
            Self::Refused { code, message, .. } => {
                write!(f, "subc refused the request: {code} ({message})")
            }
            Self::Timeout => write!(f, "timed out waiting for the daemon's reply"),
            Self::ConnectionClosed => {
                write!(f, "subc connection closed before the daemon replied")
            }
            Self::Protocol(message) => write!(f, "scope call protocol error: {message}"),
        }
    }
}

impl Error for ScopeCallError {}

/// Trait implemented by a module for its business logic. The serve functions in
/// this crate own all wire-protocol plumbing.
///
/// # Stopping cleanly: drains
///
/// Before stopping a module, the daemon sends a drain notice, closes route
/// admission, and waits for in-flight requests before sending GOODBYE. In an
/// ordinary drain admission closes before the notice. An opted-in restart or
/// reload may instead send a [`DrainNotice`] with `accepting: true`. Admission
/// then stays open until [`ModuleHandle::drain_ready`] or the deadline. Persist
/// work accepted in that phase before answering it.
///
/// Requests the daemon forwarded are counted by the daemon itself. Work it
/// cannot see (a job a request started in the background, a batch being
/// flushed) holds an ordinary drain open only if the module says so. The module does
/// that with a counter it reports in its health answer (a "health gauge"),
/// and a manifest entry telling the daemon that the counter means "busy": a
/// `Busy` self-signal anchored to those health gauges. Declare it, and report those
/// gauges in [`ModuleHandler::health`]'s `metrics` above zero until the work
/// has finished. During a drain the daemon probes `health` and waits until
/// every declared gauge reads 0 (or the deadline passes); a declared gauge
/// missing from the report counts as busy. The manifest entry, as built by the
/// `echo-module` example in this crate:
///
/// ```
/// use subc_protocol::manifest::{
///     ModuleManifest, SelfSignalDeclaration, SelfSignalEffect, SelfSignalKind, SignalAnchor,
/// };
///
/// let manifest = ModuleManifest::builder("my-module", "1.0.0")
///     .self_signals(Some(vec![SelfSignalDeclaration {
///         name: "background_work".to_string(),
///         kind: SelfSignalKind::Busy,
///         effect: SelfSignalEffect::Observe,
///         anchored_to: SignalAnchor::HealthGauges {
///             gauges: vec!["background_jobs".to_string()],
///         },
///         cadence: None,
///         domain: None,
///         note: None,
///     }]))
///     .build();
/// # let _ = manifest;
/// ```
///
/// and `health` then reports `{"background_jobs": <count>}` in `metrics`. Count
/// only work whose result would still be delivered if it finished during the
/// drain; see [`SelfSignalDeclaration::kind`](subc_protocol::manifest::SelfSignalDeclaration::kind).
#[async_trait]
pub trait ModuleHandler: Send + Sync + 'static {
    /// Handle a data-plane request on a route channel. Return a unary response, a
    /// typed error, or stream interim events via [`RequestCtx::emit`] and return
    /// [`HandlerOutcome::Streamed`]. Each request runs in its own task so one slow
    /// handler cannot head-of-line-block another route.
    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome;

    /// Called after each HELLO_ACK so the module can inspect the ack body for
    /// negotiated capabilities and any storage descriptor supplied by the daemon.
    async fn on_hello_ack(&self, _ack: &ModuleHelloAckBody) {}

    /// Called once when the daemon announces an in-place upgrade, before it
    /// closes this connection. Stop starting work that cannot finish by
    /// [`UpgradeNotice::deadline`] and hold incoming calls as needed. The hook
    /// runs off the reader, so the connection can close while it is running.
    ///
    /// The SDK has already fenced the handle: module-to-daemon control calls
    /// (scope, catalog, claims, and config) are refused locally without sending
    /// anything. Typed refusals use `module_reloading` with `detail.reason`
    /// set to `daemon_upgrade` (see [`ScopeCallError::is_daemon_upgrade`]).
    /// Stop local work here rather than making control calls.
    ///
    /// On resume the SDK waits for this hook before [`Self::resume_scope_sync`]
    /// and [`Self::on_reconnected`]. If the upgrade does not resume,
    /// [`Self::on_connection_end`] follows instead.
    async fn on_upgrading(&self, _notice: UpgradeNotice) {}

    /// Decide whether to continue on the replacement daemon's connection,
    /// before anything is sent on it. The handle already reads the new
    /// HELLO_ACK ([`ModuleHandle::daemon_ops`], [`ModuleHandle::daemon_supports`]),
    /// but cannot send RPCs here.
    ///
    /// Returning [`ResumeRefused`] closes the new connection without sending
    /// anything and ends the session as a failed resume does:
    /// [`Self::on_connection_end`] receives [`ConnectionEnd::Eof`], and a module
    /// using the registration channel exits so its supervisor starts it fresh.
    /// [`Self::resume_scope_sync`] and [`Self::on_reconnected`] do not run.
    async fn check_resume(&self, _handle: &ModuleHandle) -> Result<(), ResumeRefused> {
        Ok(())
    }

    /// Supply a full scope sync to send before dispatching any resumed frames.
    /// The handle exposes the new ACK metadata, but cannot send RPCs in this
    /// hook. Make calls and reopen routes in [`Self::on_reconnected`] instead.
    async fn resume_scope_sync(&self, _handle: &ModuleHandle) -> Option<ResumeScopeSync> {
        None
    }

    /// Rebuild connection-local state after an announced daemon upgrade. The
    /// reader and config session are already running. A refused scope sync is
    /// reported here and does not end the connection.
    async fn on_reconnected(
        &self,
        _handle: &ModuleHandle,
        _scope_sync: Option<Result<ScopeSyncReply, ScopeCallError>>,
    ) {
    }

    /// Extra daemon-to-module operations served on channel 0, such as `consent/v1`.
    /// Read and validated once before HELLO: names must be nonempty ASCII names
    /// using letters, digits, `.`, `_`, `-` or `/`, with no empty segments.
    /// Duplicate names and SDK-owned ops (`health.check`, `config.review`,
    /// `presence.request`, `route.bind`) are refused with
    /// [`SubcModuleError::InvalidControlOp`] before advertising.
    fn control_ops(&self) -> Vec<String> {
        Vec::new()
    }

    /// Handle a declared control op with its entire decoded JSON request body.
    /// The control name is the body's `op` string; for a protocol-tagged request
    /// with no `op`, such as `consent/v1`, it is the body's `protocol` string.
    /// Return a JSON RESPONSE body or an [`ErrorBody`] carrying a wire error code
    /// and message. Runs off the reader, independently of routes, health and
    /// config review. The 16 concurrent slots per connection are shared with
    /// [`Self::presence_request`]. A `consent/v1` request with `waits: true` has
    /// one of 24 slots of its own. There is no queue or SDK time limit; overload
    /// returns `resource_exhausted`.
    ///
    /// CANCEL for this request's correlation, or disconnect, signals `cancel`.
    /// A reply produced after cancellation is discarded. Cooperate with the
    /// signal to release resources promptly; a cancelled call still holds its
    /// slot until it returns, and connection teardown eventually aborts it.
    async fn on_control_request(
        &self,
        _op: &str,
        _body: serde_json::Value,
        _cancel: CancellationToken,
    ) -> Result<serde_json::Value, ErrorBody> {
        Err(ErrorBody::new(
            "unsupported_op",
            "no control handler implemented",
        ))
    }

    /// Opt in once per connection. The SDK advertises `config.review`, declares
    /// these locations, and fetches immutable views before calling `config_apply`.
    /// Returning `None` leaves the existing module wire and file reader unchanged.
    fn config_declaration(&self) -> Option<config::ConfigDeclareRequest> {
        None
    }

    /// Pure review of supplied snapshots and base. Do not read mutable files,
    /// environment, network or secrets here. Runs off the connection reader.
    ///
    /// The daemon has checked the settings against the schema of
    /// [`Self::config_declaration`] before it asks. Implement this only to refuse
    /// what a schema can't express. The default refuses nothing.
    async fn config_review(
        &self,
        _request: config::ConfigReviewRequest,
    ) -> config::ConfigReviewReply {
        config::ConfigReviewReply::new(vec![], vec![])
    }

    /// Ask the person on the phone that opened the route to verify a request.
    /// Advertise [`PRESENCE_REQUEST_CAPABILITY`] in the module manifest to opt in.
    /// A pending request holds one control slot until it is answered or cancelled.
    /// Runs off the connection reader. Stop the prompt when `cancel` fires on
    /// daemon CANCEL or disconnect; the SDK discards any reply after cancellation.
    async fn presence_request(
        &self,
        _request: PresenceRequest,
        _cancel: CancellationToken,
    ) -> PresenceReply {
        PresenceReply::new(PresenceOutcome::Unavailable, Some("not_supported".into()))
    }

    /// Ask for confirmation on any of the computer's paired devices.
    /// Advertise [`ANY_DEVICE_PRESENCE_CAPABILITY`] in the manifest to opt in.
    /// Include the answering `device` in verified and declined replies. Stop
    /// the device prompts when `cancel` fires on daemon CANCEL or disconnect;
    /// the SDK discards any reply after cancellation.
    async fn any_device_presence_request(
        &self,
        _request: AnyDevicePresenceRequest,
        _cancel: CancellationToken,
    ) -> PresenceReply {
        PresenceReply::new(PresenceOutcome::Unavailable, Some("not_supported".into()))
    }

    /// Handle a review on the device that opened the route or on any paired device.
    /// Advertise [`PRESENCE_REQUEST_REVIEW_CAPABILITY`] in addition to the applicable
    /// presence capability. Verify the canonical review and its binding to the
    /// request before relaying it. Stop any prompts when `cancel` fires on CANCEL
    /// or disconnect; the SDK discards late answers and supplies the reply's binding.
    async fn presence_review_request(
        &self,
        _request: PresenceReviewRequest,
        _cancel: CancellationToken,
    ) -> PresenceReviewOutcome {
        PresenceReviewOutcome::Unavailable {
            reason: "not_supported".into(),
        }
    }

    /// Like [`Self::presence_review_request`], which it calls unless you implement it, with
    /// what the device signed for a yes. Send a proof only to a service for which
    /// [`ModuleHandle::supports_approver_keys`] is true.
    async fn presence_review_request_with_proof(
        &self,
        request: PresenceReviewRequest,
        cancel: CancellationToken,
    ) -> (
        PresenceReviewOutcome,
        Option<subc_protocol::approver::ApprovalProof>,
    ) {
        (self.presence_review_request(request, cancel).await, None)
    }

    /// Observe the service's verdict on a presence answer. Advertise
    /// [`PRESENCE_RESULT_CAPABILITY`] to opt in. Delivery is best effort, and
    /// the callback runs off the connection reader.
    async fn presence_result(&self, _result: PresenceResult) {}

    /// Observe a change to the approval list. List
    /// [`subc_protocol::approver::CHANGED_V1`] in [`Self::control_ops`] to opt in.
    /// Delivery is best effort, and the callback runs off the connection reader.
    async fn approver_changed(&self, _changed: subc_protocol::approver::ChangedPush) {}

    /// Atomically apply a complete view, or leave the previous view intact and
    /// return secret-free NACK reasons. Readiness is included in a successful
    /// return. Runs off the reader; health and drain hooks remain independent.
    async fn config_apply(&self, _view: config::ConfigView) -> Result<(), Vec<String>> {
        Err(vec!["module has no config apply implementation".into()])
    }

    /// Use the module's existing file reader. Called only for an opted-in module
    /// whose HELLO_ACK lacks `config.gate`, never after a gate refusal.
    async fn config_files(&self) {}

    /// Observe user-settings wire status and refusals without ending the serving
    /// connection. Project states also arrive here through the default
    /// [`Self::on_project_config_state`] implementation.
    async fn on_config_state(&self, _state: config::ConfigState) {}

    /// Observe wire status and gate refusals for a named project refresh.
    /// By default, forwards to [`Self::on_config_state`].
    async fn on_project_config_state(&self, _project_id: String, state: config::ConfigState) {
        self.on_config_state(state).await;
    }

    /// Observe transport, malformed-reply and other config errors. These never
    /// authorize a file fallback or end the module connection.
    ///
    /// After [`config::ConfigError::Timeout`] the library asks for the settings
    /// again by itself, after 5 seconds at first and after a minute at most, until
    /// the daemon answers. A module that waits for its first settings can go on
    /// waiting.
    async fn on_config_error(&self, error: config::ConfigError) {
        tracing::warn!(%error, "module configuration request failed");
    }

    /// Observe refusals and protocol errors for a named project refresh.
    /// Keep the project's last good view, or use the user view if none exists.
    /// By default, forwards to [`Self::on_config_error`].
    async fn on_project_config_error(&self, _project_id: String, error: config::ConfigError) {
        self.on_config_error(error).await;
    }

    /// Decide a route.bind. This hook is decision-only and must not emit route traffic.
    async fn on_bind(&self, _req: &RouteBindRequest) -> BindDecision {
        BindDecision::accept()
    }

    /// Called after an accepted bind ACK is queued and the handle is installed.
    async fn on_bound(&self, _handle: &RouteHandle) {}

    /// Return cheap in-memory health for the module.
    ///
    /// The default reports `Ok` with the detail "no health implementation;
    /// inherited default". The detail lets an operator reading
    /// `ck health <module>` tell "measured, nothing wrong" from "nobody
    /// measured", but the daemon decides on the status alone and never parses
    /// the detail, so to the daemon the default looks like a module that checked
    /// itself and found nothing wrong. It stays a default because health is
    /// optional: a module that advertises no health capability is never probed,
    /// so the value is never read. A module that does advertise health and
    /// keeps this default can report no fault beyond the serve helper's own
    /// saturation check.
    ///
    /// The default [`ModuleHandler::health_answer`] calls this on a
    /// task of its own rather than in a handler-slot pool, so a health check
    /// never waits behind the requests it reports on. It then folds in
    /// dispatch saturation: if every slot of a pool is in use and a request
    /// has waited more than two seconds for one, an `Ok` reply becomes
    /// `Degraded`, and the pool's slot count and oldest wait are prepended to
    /// `detail` (naming the pool when the module declared a long-held pool in
    /// [`ModuleHandler::request_pools`]). A `Degraded` or `Failing` status,
    /// the module's own detail and its metrics are kept.
    ///
    /// An implementation must not block: no blocking lock, no disk access and
    /// no subprocess on this path. Derive the status from signals the dispatch
    /// path already records in memory, such as a monotonic heartbeat or the age
    /// of the oldest queued item. A health reply that waits on a slow shared
    /// resource stalls under exactly the conditions it is meant to report,
    /// because that resource is what degrades first.
    async fn health(&self) -> HealthReport {
        // Say that nobody measured, rather than that everything is fine.
        //
        // The status stays Ok because a module advertising no health capability
        // is never probed, and one that advertises health but has nothing to
        // report is not unhealthy. What changes is that the report identifies
        // itself as the inherited default, so an operator reading
        // `ck health <module>` can tell "measured, nothing wrong" from "nobody
        // wrote a health path" -- which were previously the same bytes.
        //
        // `detail` is carried verbatim by the daemon and rendered for humans;
        // nothing parses it, so this is display-only and cannot change any
        // supervision decision.
        HealthReport {
            detail: Some("no health implementation; inherited default".to_string()),
            ..HealthReport::ok()
        }
    }

    /// Return the module's `health.check` answer. Override this instead of
    /// [`ModuleHandler::health`] to attach causes. The same nonblocking and
    /// dispatch-saturation rules apply.
    async fn health_answer(&self) -> HealthAnswer {
        self.health().await.into()
    }

    /// A route was torn down, rejected, or abandoned before its bind ACK was queued.
    async fn on_route_gone(&self, _handle: &RouteHandle) {}

    /// How this module's data requests share handler slots. Called once per
    /// connection, before the serve loop reads its first frame after HELLO_ACK.
    ///
    /// Each data request waits for a slot before [`ModuleHandler::handle`]
    /// runs and holds it until `handle` returns. The default is one pool of
    /// 64 slots for every request, waited for in arrival order. A module whose
    /// requests can be held for minutes should declare a long-held pool for
    /// them, so they cannot take every slot and leave short requests queued
    /// behind them where the daemon cannot see:
    ///
    /// ```
    /// use subc_client_rs::{RequestClass, RequestPools};
    ///
    /// fn request_pools() -> RequestPools {
    ///     RequestPools::new().with_long_held(16, |body| {
    ///         if body.starts_with(br#"{"op":"research.run""#) {
    ///             RequestClass::long_held().with_op("research.run")
    ///         } else {
    ///             RequestClass::default_pool()
    ///         }
    ///     })
    /// }
    /// # let _ = request_pools();
    /// ```
    ///
    /// A request that waits two seconds for a slot is logged once at WARN
    /// while it is still waiting. While the connection is open, a request
    /// cancelled while waiting is answered `cancelled` at once; when the
    /// connection ends, waiting requests end without a reply, as before.
    /// [`ModuleHandle::request_pool_snapshots`]
    /// reports each pool's figures. Health checks never use a pool.
    fn request_pools(&self) -> RequestPools {
        RequestPools::new()
    }

    /// The daemon has started draining this module: it will stop it for
    /// `reason` (a restart, reload, disable, or the daemon's own shutdown), and
    /// usually has already stopped admitting new routes to it. Modules that
    /// opt in to accepting drains should implement [`Self::on_draining_notice`]
    /// instead, to distinguish the two kinds of notice.
    ///
    /// `deadline` is the wall-clock time by which the module must be done. It
    /// is "no later than", never a grant of that much time: the daemon enforces
    /// its own ceiling on a monotonic clock and tears the connection down when
    /// that runs out, and after the host sleeps the ceiling can fall before
    /// this wall-clock time does. Aim to finish early.
    ///
    /// Called once for each drain notice the daemon sends, on its own task, so
    /// a slow hook never holds up pings, requests, or the GOODBYE that ends the
    /// drain. It is started before that GOODBYE is handled (and before
    /// [`ModuleHandler::on_connection_end`]). Connection teardown aborts hooks
    /// that have not finished within the drain budget.
    async fn on_draining(&self, _reason: RouteCloseReason, _deadline: SystemTime) {}

    /// Like [`Self::on_draining`], with the per-notice route admission state.
    /// The default forwards to `on_draining` for existing handlers.
    async fn on_draining_notice(&self, notice: DrainNotice) {
        self.on_draining(notice.reason, notice.deadline).await;
    }

    /// The connection ended orderly: a daemon GOODBYE is a planned stop, EOF
    /// or Reset means the daemon went away without one, and `Closed` is a
    /// module stop. Called once, after request tasks have finished or been
    /// cancelled. A module that wants a different exit code for an unannounced
    /// end can decide here. Not called for handler or protocol failures. A
    /// later, unexpected writer failure can still make serving return an error.
    async fn on_connection_end(&self, _end: ConnectionEnd) {}
}

/// How a registered module's daemon connection ended. After the handshake, EOF
/// and socket disconnects are orderly ends on every platform: serving calls
/// `on_connection_end` and returns `Ok(())`. Handshake, handler, protocol and
/// other transport failures return errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionEnd {
    /// The daemon sent GOODBYE on channel 0: a planned stop.
    Goodbye,
    /// The daemon closed the connection without GOODBYE.
    Eof,
    /// The socket was reset or aborted, or its writer disconnected. This is how
    /// Windows reports a daemon that died, which Unix reports as [`Self::Eof`].
    Reset,
    /// The module closed the connection itself, including a [`ModuleStopHandle`] stop.
    Closed,
}

impl ConnectionEnd {
    /// Stable lower-case name for logs: `goodbye`, `eof`, `reset`, `closed`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Goodbye => "goodbye",
            Self::Eof => "eof",
            Self::Reset => "reset",
            Self::Closed => "closed",
        }
    }
}

impl std::fmt::Display for ConnectionEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The terminal result of a module request handler.
#[derive(Debug, Clone, PartialEq)]
pub enum HandlerOutcome {
    /// Send a Response frame carrying these bytes.
    Response(Vec<u8>),
    /// Send an Error frame carrying an [`ErrorBody`] with this code and message.
    Error { code: String, message: String },
    /// Send an Error frame with stable machine-readable detail.
    ErrorWithDetail {
        code: String,
        message: String,
        detail: serde_json::Value,
    },
    /// The handler emitted stream data with [`RequestCtx::emit`]; the serve code
    /// sends the StreamEnd terminal frame.
    Streamed,
}

/// Per-request context. Retains the full route handle and correlation id, provides
/// interim stream emission, and exposes a cancellation signal.
#[derive(Clone)]
pub struct RequestCtx {
    handle: RouteHandle,
    corr: u64,
    ver: u8,
    egress: mpsc::Sender<Frame>,
    module_handle: ModuleHandle,
    cancelled: CancellationToken,
    binary_reply: Arc<AtomicBool>,
    request_flags: Flags,
    /// Kept for [`RequestCtx::request_payload`], so empty unless the request is binary.
    request_body: Arc<[u8]>,
    /// True until the terminal frame is queued. [`RequestCtx::push`] checks and
    /// sends under this lock, and the terminal path clears it under the same
    /// lock, so no push can reach the wire after the call's last frame even
    /// when another task holds a clone of this context.
    open: Arc<tokio::sync::Mutex<bool>>,
}

impl RequestCtx {
    /// Clone the connection's control handle, for readiness and other module RPCs.
    pub fn module_handle(&self) -> ModuleHandle {
        self.module_handle.clone()
    }

    /// Decodes a framed request only when ingress carried `FLAG_BINARY`.
    /// Call this only for management operations that declared `operation_payload`.
    /// Return a malformed body's named error as a refusal before doing any work;
    /// the serve helper deliberately leaves that policy to the handler.
    pub fn request_payload(
        &self,
    ) -> Result<Option<(serde_json::Value, &[u8])>, subc_protocol::framed_body::FramedBodyError>
    {
        if !self.request_flags.is_binary() {
            return Ok(None);
        }
        subc_protocol::framed_body::decode(&self.request_body).map(Some)
    }

    /// Full route handle retained from ingress.
    pub fn route_handle(&self) -> RouteHandle {
        self.handle
    }

    /// Correlation id for this request.
    pub fn corr(&self) -> u64 {
        self.corr
    }

    /// Declare this request's terminal [`HandlerOutcome::Response`] as raw bytes,
    /// not JSON, by setting `FLAG_BINARY` on its frame.
    ///
    /// Mark a reply only when the operation's contract defines a raw-byte reply,
    /// never for JSON contracts such as tool results or JSON management replies.
    /// The body is sent unchanged either way; the flag only declares that it is
    /// not JSON, and the daemon forwards it as is. The delivered frame is still
    /// bounded by [`subc_protocol::MAX_DELIVERED_FRAME_LEN`], including its header.
    ///
    /// All clones of this request's context share the mark; other requests do not.
    /// It has no effect on errors, interim stream frames, or `Streamed` outcomes.
    pub fn mark_binary_reply(&self) {
        self.binary_reply.store(true, Ordering::Relaxed);
    }

    /// Emit an interim StreamData frame on this request's `(channel, corr)`. Once
    /// the request is cancelled or its route is gone, late emits are dropped.
    pub async fn emit(&self, body: Vec<u8>) -> Result<(), SubcModuleError> {
        self.emit_with_admission(body, None).await
    }

    /// Send a Push on this request's `(channel, corr)` without ending the call.
    ///
    /// This is how a provider sends tool-provider call keepalives
    /// (`{"kind":"keepalive"}`) or progress while the call runs: a consumer
    /// resets its silence timer on any Push carrying the call's correlation.
    /// Unlike [`RequestCtx::emit`], which drops late frames silently, this
    /// refuses with [`SubcModuleError::RequestEnded`] once the request was
    /// cancelled or its terminal frame was queued, so a keepalive loop knows
    /// to stop.
    pub async fn push(&self, body: Vec<u8>) -> Result<(), SubcModuleError> {
        let open = self.open.lock().await;
        if !*open || self.cancelled.is_cancelled() {
            return Err(SubcModuleError::RequestEnded);
        }
        self.send_frame(FrameType::Push, data_flags(), body).await
    }

    /// Emit StreamData with an explicit admission class. `None` means NORMAL.
    pub async fn emit_with_admission(
        &self,
        body: Vec<u8>,
        admission_class: Option<AdmissionClass>,
    ) -> Result<(), SubcModuleError> {
        self.module_handle.validate_route(self.handle)?;
        if self.cancelled.is_cancelled() {
            return Ok(());
        }
        self.send_frame(
            FrameType::StreamData,
            data_flags().with_admission_class(admission_class.unwrap_or(AdmissionClass::Normal)),
            body,
        )
        .await
    }

    /// Completes when the other side sends Cancel for this request or the route
    /// is torn down. An announced daemon upgrade lets already running data
    /// handlers finish without cancelling them at disconnect.
    pub fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.cancelled.cancelled()
    }

    /// Return a cloneable cancellation token for code that prefers token polling.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancelled.clone()
    }

    async fn send_frame(
        &self,
        frame_type: FrameType,
        flags: Flags,
        body: Vec<u8>,
    ) -> Result<(), SubcModuleError> {
        self.module_handle.validate_route(self.handle)?;
        let (frame_type, flags, body) = bounded_terminal(frame_type, flags, body)?;
        let frame = Frame::build_with_version(
            self.ver,
            frame_type,
            flags,
            self.handle.channel,
            self.handle.epoch,
            self.corr,
            body,
        )
        .map_err(SubcModuleError::FrameBuild)?;
        send_outbound(&self.egress, frame).await
    }

    async fn send_error(&self, error: ErrorBody) -> Result<(), SubcModuleError> {
        let body = serde_json::to_vec(&error).map_err(SubcModuleError::Json)?;
        self.send_frame(FrameType::Error, data_flags(), body).await
    }
}

/// Adds one to `counter` and returns the value it held before, or `None` once
/// the counter is at `u64::MAX`. Written as a compare-exchange loop rather than
/// with `fetch_update` (deprecated in Rust 1.99) or its replacement
/// `try_update` (absent before 1.99), so it builds on both toolchains.
fn checked_increment(counter: &AtomicU64) -> Option<u64> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.checked_add(1)?;
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(previous) => return Some(previous),
            Err(actual) => current = actual,
        }
    }
}

/// Route-bind request delivered on channel 0.
///
/// `#[non_exhaustive]` so it can gain fields in a later release without
/// breaking the handlers that read it. The SDK builds it from the daemon's
/// bind; code outside this crate (a module's own tests of its `on_bind`)
/// builds one with [`RouteBindRequest::new`] and the `with_*` setters.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RouteBindRequest {
    pub handle: RouteHandle,
    pub target: RouteTarget,
    pub identity: BindIdentity,
    pub principal: Option<Principal>,
    /// Consumer-declared reverse-request families and provider-contract
    /// capabilities for this bind. For example, `tool-result/v1` declares that a
    /// consumer understands the tool-provider content result format. This is an
    /// unverified declaration, not a privilege grant; providers treat an absent
    /// field as no declared capability. Known MCP method-family values today
    /// are "elicitation", "sampling", and "roots".
    pub consumer_capabilities: Option<Vec<String>>,
    /// The versions of provider roles the consumer declared it speaks on this
    /// route, role name to version (`{"tool-provider": "v1"}`), as the daemon
    /// forwarded them. A declaration, not a verified privilege: use it to pick
    /// which version of a role's wire shape to speak. `None` means the consumer
    /// declared none (a legacy consumer, or a daemon that predates the field);
    /// it is never an empty map.
    pub role_versions: Option<std::collections::BTreeMap<String, String>>,
    /// Opaque admission facts relayed by subc from its configured carrier.
    pub admission_facts: Option<serde_json::Value>,
    /// The daemon's stamp of the scope the route was admitted under (owner,
    /// ref, epoch, kind, attributes), copied from the bind unchanged. It is
    /// the daemon's, never the opener's. `attributes.on_behalf_of_agent` is
    /// attribution only, never authority, consent or access to per-Fonso handles.
    /// A target must declare `scope-on-behalf-of/v1` to receive that field. The stamp
    /// is fixed for the route's life: a change that revokes authority closes
    /// the route. `None` means the route was opened without a scope, or by a
    /// daemon that predates scopes.
    pub scope: Option<ScopeStamp>,
    /// The daemon's call mode, or the mode derived from `scope` when an older
    /// daemon omits it. Providers must refuse [`CallMode::Unknown`].
    pub call_mode: CallMode,
    /// The daemon's facts about the connection that opened this route, read
    /// from the same bind. Like the scope stamp, they are the daemon's, never
    /// the opener's.
    ///
    /// - `observed_peer` is sent only when this module's manifest lists
    ///   `observed-peer/v1` in `capabilities.provides`. It is then always
    ///   present, possibly with status `unobserved`; only an `observed` status
    ///   carries the peer's identity.
    /// - `operator_app` is sent only when the manifest lists `operator-app/v1`,
    ///   the daemon's operator-app policy for this platform is switched on,
    ///   and the daemon recognised the connection as an operator app when it
    ///   was made. It records that recognition at connection time. It is not
    ///   authority: a write on the person's behalf still asks the daemon with
    ///   `operator.confirm`. Released daemons switch this policy off, so they
    ///   never send it yet.
    ///
    /// - `caller` is sent only for `caller-attestation/v1`. Automatic provider
    ///   permission grants require a well-formed caller with claim `own` and `first_party: true`.
    ///   An absent or incomplete caller establishes no first-party mark.
    ///
    /// - `peer_build` is sent only for `peer-build/v1`, when the opener is
    ///   `reserved:callosum` and its phone build claim was exactly `production`.
    ///   Otherwise it is absent; the opener's raw `build_class` is never relayed.
    /// - `confined` is sent on direct binds to targets declaring `peer-confined/v1`.
    ///   `No` does not prove who started the opener. An unavailable check is `Unknown`.
    ///
    /// The peer keys decode together. If they don't decode, the bind still
    /// reaches [`ModuleHandler::on_bind`] with all absent and a warning is
    /// logged, so a handler that admits only on `operator_app` refuses it.
    pub peer: subc_protocol::peer::RouteBindPeer,
}

impl RouteBindRequest {
    /// A bind with the members every bind has and every optional one absent:
    /// no principal, no consumer capabilities, no role versions, no admission
    /// facts and no scope. The call mode is classic. Set fields with the
    /// `with_*` methods.
    pub fn new(handle: RouteHandle, target: RouteTarget, identity: BindIdentity) -> Self {
        Self {
            handle,
            target,
            identity,
            principal: None,
            consumer_capabilities: None,
            role_versions: None,
            admission_facts: None,
            scope: None,
            call_mode: derive_call_mode(None),
            peer: subc_protocol::peer::RouteBindPeer::new(),
        }
    }

    /// Set [`Self::peer`] to synthetic daemon facts, for testing a handler.
    /// It checks nothing: a real bind's facts come only from the daemon.
    pub fn with_peer(mut self, peer: subc_protocol::peer::RouteBindPeer) -> Self {
        self.peer = peer;
        self
    }

    /// The daemon's attested phone build fact, present only for `peer-build/v1`.
    /// A supporting daemon sends only `production`, otherwise the key is absent.
    pub fn peer_build(&self) -> Option<&str> {
        self.peer.peer_build.as_deref()
    }

    /// Set [`Self::principal`].
    pub fn with_principal(mut self, principal: Principal) -> Self {
        self.principal = Some(principal);
        self
    }

    /// Set [`Self::consumer_capabilities`].
    pub fn with_consumer_capabilities(mut self, consumer_capabilities: Vec<String>) -> Self {
        self.consumer_capabilities = Some(consumer_capabilities);
        self
    }

    /// Set [`Self::role_versions`].
    pub fn with_role_versions(
        mut self,
        role_versions: std::collections::BTreeMap<String, String>,
    ) -> Self {
        self.role_versions = Some(role_versions);
        self
    }

    /// Set [`Self::admission_facts`].
    pub fn with_admission_facts(mut self, admission_facts: serde_json::Value) -> Self {
        self.admission_facts = Some(admission_facts);
        self
    }

    /// Set [`Self::scope`] and derive its call mode. To override the derived
    /// mode, call [`Self::with_call_mode`] afterwards.
    pub fn with_scope(mut self, scope: ScopeStamp) -> Self {
        self.call_mode = derive_call_mode(Some(&scope));
        self.scope = Some(scope);
        self
    }

    /// Set [`Self::call_mode`], overriding the mode derived from the scope.
    pub fn with_call_mode(mut self, call_mode: CallMode) -> Self {
        self.call_mode = call_mode;
        self
    }
}

/// Decision returned by [`ModuleHandler::on_bind`].
#[derive(Debug, Clone)]
pub struct BindDecision {
    kind: BindDecisionKind,
}

impl BindDecision {
    /// Accept the route.bind request.
    pub fn accept() -> Self {
        Self {
            kind: BindDecisionKind::Accept,
        }
    }

    /// Reject the route.bind request with a typed Error frame.
    pub fn reject(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: BindDecisionKind::Reject {
                code: code.into(),
                message: message.into(),
                detail: None,
            },
        }
    }

    /// Reject the route.bind request with a typed Error frame whose `detail`
    /// carries the code's machine-readable fields, such as `bind_busy`'s
    /// `reason` and `retry_after_ms`. Pass a JSON object: a JSON `null` is
    /// dropped on the way, since an absent detail and a null one encode the
    /// same. The daemon relays the code, message and detail to the opener,
    /// so the detail must never hold secrets.
    pub fn reject_with_detail(
        code: impl Into<String>,
        message: impl Into<String>,
        detail: serde_json::Value,
    ) -> Self {
        Self {
            kind: BindDecisionKind::Reject {
                code: code.into(),
                message: message.into(),
                detail: Some(detail),
            },
        }
    }
}

#[derive(Debug, Clone)]
enum BindDecisionKind {
    Accept,
    Reject {
        code: String,
        message: String,
        detail: Option<serde_json::Value>,
    },
}

/// Run a module to completion. Reads `--subc <connection-file>` from args, uses
/// `SUBC_MODULE_ID` when set by the process that launched the module, connects,
/// authenticates, sends HELLO, waits for HELLO_ACK, then serves frames until
/// GOODBYE, clean EOF or a socket disconnect. How it ended is passed to
/// [`ModuleHandler::on_connection_end`].
/// A validated inherited registration channel replaces TCP when available.
/// It is never reconnected; its end exits the process after the lifecycle hook
/// and teardown, so the supervisor can restart the module with a new channel.
pub async fn serve<H>(manifest: ModuleManifest, handler: H) -> Result<(), SubcModuleError>
where
    H: ModuleHandler,
{
    ServeOptions::default().serve(manifest, handler).await
}

/// A cooperative stop signal that can be created before connecting to the daemon.
/// Clones share the same, irreversible stop request. Await the serving future
/// after calling [`stop`](Self::stop); dropping it does not perform teardown.
#[derive(Clone, Debug, Default)]
pub struct ModuleStopHandle {
    token: CancellationToken,
}

impl ModuleStopHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stop the handshake or stop admitting requests, drain accepted work, send
    /// GOODBYE and flush. The serving future completes the teardown.
    pub fn stop(&self) {
        self.token.cancel();
    }
}

/// Configuration for a module's connection lifecycle. Existing `serve*`
/// functions use the defaults; use these builder methods to customize serving.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ServeOptions {
    registration_channel: bool,
    prefix_child: bool,
    writer_drain_timeout: Duration,
    stop_handle: ModuleStopHandle,
    live_upgrade: bool,
    drain_daemon_shutdown: bool,
    connection_file: Option<PathBuf>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            writer_drain_timeout: DEFAULT_WRITER_DRAIN_TIMEOUT,
            registration_channel: false,
            prefix_child: false,
            stop_handle: ModuleStopHandle::new(),
            live_upgrade: false,
            drain_daemon_shutdown: false,
            connection_file: None,
        }
    }
}

impl ServeOptions {
    /// Set the writer drain budget (default: two seconds). A module stop also
    /// gives in-flight handlers up to this long to finish before sending
    /// GOODBYE, then gives the writer its own budget to flush. Other connection
    /// ends cancel handlers immediately unless an upgrade was announced. Work still running at a drain
    /// deadline is aborted.
    ///
    /// Keep the combined handler and writer waits below the daemon's per-module
    /// stop budget: the daemon caps it at 25 seconds, and a module may be
    /// configured with less. Leave room for lifecycle hooks as well.
    pub fn with_writer_drain_timeout(mut self, timeout: Duration) -> Self {
        self.writer_drain_timeout = timeout;
        self
    }

    /// Install a stop handle created before calling `serve` or `serve_with`,
    /// so a stop also interrupts connection establishment and HELLO.
    pub fn with_stop_handle(mut self, handle: ModuleStopHandle) -> Self {
        self.stop_handle = handle;
        self
    }

    /// Serve using the same launch arguments and environment as [`serve`].
    pub async fn serve<H: ModuleHandler>(
        self,
        mut manifest: ModuleManifest,
        handler: H,
    ) -> Result<(), SubcModuleError> {
        let connection_file = parse_subc_arg(env::args_os().skip(1))?;
        if let Some(module_id) = module_id_from_env()? {
            manifest.module_id = module_id;
        }
        self.serve_with(&connection_file, manifest, handler).await
    }

    /// Serve with an explicit connection file and an unchanged manifest.
    pub async fn serve_with<H: ModuleHandler>(
        self,
        connection_file: &Path,
        manifest: ModuleManifest,
        handler: H,
    ) -> Result<(), SubcModuleError> {
        if let Some((_handle, future)) = self
            .serve_with_handle(connection_file, manifest, handler)
            .await?
        {
            future.await?;
        }
        Ok(())
    }

    /// Connect and register using the same launch inputs as [`Self::serve`],
    /// returning a cloneable handle and the future that keeps the module serving.
    ///
    /// Reads `--subc <connection-file>` (or `--subc=<connection-file>`) from argv
    /// and overrides the manifest's module id with `SUBC_MODULE_ID` when present.
    /// Uses this options value's stop handle and writer drain timeout. A requested
    /// stop before registration completes returns `Ok(None)`; this is an expected
    /// outcome, not a connection error.
    ///
    /// The returned serve future **must be awaited or spawned**. A module can give
    /// the returned handle to its handler's shared state before starting that future.
    /// Spawn the serve future before slow startup work or awaiting control RPCs:
    /// it reads their replies and answers health and stop.
    pub async fn serve_from_env_with_handle<H: ModuleHandler>(
        self,
        mut manifest: ModuleManifest,
        handler: H,
    ) -> Result<Option<(ModuleHandle, ModuleServeFuture)>, SubcModuleError> {
        let connection_file = parse_subc_arg(env::args_os().skip(1))?;
        if let Some(module_id) = module_id_from_env()? {
            manifest.module_id = module_id;
        }
        self.serve_with_handle(&connection_file, manifest, handler)
            .await
    }

    /// Connect with an explicit connection file and an unchanged manifest,
    /// returning a cloneable handle and the future that keeps the module serving.
    ///
    /// Uses this options value's stop handle and writer drain timeout. A requested
    /// stop before registration completes returns `Ok(None)`; this is an expected
    /// outcome, not a connection error.
    ///
    /// The returned serve future **must be awaited or spawned**. A module can give
    /// the returned handle to its handler's shared state before starting that future.
    /// Spawn the serve future before slow startup work or awaiting control RPCs:
    /// it reads their replies and answers health and stop.
    pub async fn serve_with_handle<H: ModuleHandler>(
        self,
        connection_file: &Path,
        manifest: ModuleManifest,
        handler: H,
    ) -> Result<Option<(ModuleHandle, ModuleServeFuture)>, SubcModuleError> {
        prepare_connection(connection_file, manifest, handler, self).await
    }
}

/// Connect and register using the same launch inputs as [`serve`], returning a
/// cloneable handle and the future that keeps the module serving.
///
/// Reads `--subc <connection-file>` (or `--subc=<connection-file>`) from argv
/// and overrides the manifest's module id with `SUBC_MODULE_ID` when present.
/// Authentication, the launch-secret pipe, HELLO and their errors are identical
/// to [`serve`]. Unlike [`serve_with_handle`], the caller need not duplicate
/// argument parsing or launch-environment handling.
///
/// The returned serve future **must be awaited or spawned**. A module can give
/// the returned handle to its handler's shared state before starting that future,
/// so the handler can call [`ModuleHandle::confirm_operator`] or
/// [`ModuleHandle::set_ready`]. Spawn the serve future before slow startup work
/// or awaiting control RPCs: it reads their replies and answers health and stop.
pub async fn serve_from_env_with_handle<H>(
    manifest: ModuleManifest,
    handler: H,
) -> Result<(ModuleHandle, ModuleServeFuture), SubcModuleError>
where
    H: ModuleHandler,
{
    ServeOptions::default()
        .serve_from_env_with_handle(manifest, handler)
        .await?
        .ok_or(SubcModuleError::ConnectionClosedBeforeHelloAck)
}

/// Run a module with an explicit connection-file path. The manifest is sent as
/// provided; callers that need a nonstandard module id should set it before calling.
pub async fn serve_with<H>(
    connection_file: &Path,
    manifest: ModuleManifest,
    handler: H,
) -> Result<(), SubcModuleError>
where
    H: ModuleHandler,
{
    ServeOptions::default()
        .serve_with(connection_file, manifest, handler)
        .await
}

/// Connect, register the module, and return a cloneable handle plus the future that
/// must be awaited or spawned to keep serving the connection.
pub async fn serve_with_handle<H>(
    connection_file: &Path,
    manifest: ModuleManifest,
    handler: H,
) -> Result<(ModuleHandle, ModuleServeFuture), SubcModuleError>
where
    H: ModuleHandler,
{
    ServeOptions::default()
        .serve_with_handle(connection_file, manifest, handler)
        .await?
        .ok_or(SubcModuleError::ConnectionClosedBeforeHelloAck)
}

async fn prepare_connection<H: ModuleHandler>(
    connection_file: &Path,
    manifest: ModuleManifest,
    handler: H,
    mut options: ServeOptions,
) -> Result<Option<(ModuleHandle, ModuleServeFuture)>, SubcModuleError> {
    subc_os::process_name::restore();
    if options.live_upgrade {
        options.connection_file = Some(connection_file.to_owned());
    }
    options.registration_channel = registration::adopt(&manifest.module_id)?;
    let stream = tokio::select! {
        biased;
        () = options.stop_handle.token.cancelled() => return Ok(None),
        stream = async {
            let claim = if registration::supervised() && !options.registration_channel {
                registration::prefix_claim(&manifest.module_id).await
                    .map_err(|error| registration::serve_claim_error(&manifest.module_id, error))?
            } else {
                None
            };
            let mut stream = connect_to_subc(connection_file, options.registration_channel).await?;
            if let Some(claim) = claim {
                registration::present_claim(&mut stream, claim, AUTH_DEADLINE).await
                    .map_err(|error| registration::serve_claim_error(&manifest.module_id, error))?;
                options.prefix_child = true;
            }
            Ok::<_, SubcModuleError>(stream)
        } => stream?,
    };
    register_connection(stream, manifest, handler, options).await
}

// Both real connections and the in-memory test stand-in run this lifecycle,
// including request cancellation, connection-end hooks and the writer drain.
#[cfg(any(test, feature = "test-support"))]
fn connection_serve_future<R, H>(
    read_half: R,
    tx: mpsc::Sender<Frame>,
    handler: Arc<H>,
    handle: ModuleHandle,
    writer: tokio::task::JoinHandle<Result<(), WriterFailure>>,
) -> ModuleServeFuture
where
    R: AsyncRead + Unpin + Send + 'static,
    H: ModuleHandler,
{
    connection_serve_future_with_options(
        read_half,
        tx,
        handler,
        handle,
        writer,
        ServeOptions::default(),
        None,
    )
}

async fn module_loop<R, H>(
    mut reader: R,
    egress: &mpsc::Sender<Frame>,
    handler: Arc<H>,
    module_handle: ModuleHandle,
    dispatcher: &RequestDispatcher,
    stop: &ModuleStopHandle,
) -> Result<ConnectionEnd, SubcModuleError>
where
    R: AsyncRead + Unpin,
    H: ModuleHandler,
{
    serve_frames(
        &mut reader,
        egress,
        &handler,
        &module_handle,
        dispatcher,
        stop,
    )
    .await
}

async fn serve_frames<R, H>(
    reader: &mut R,
    egress: &mpsc::Sender<Frame>,
    handler: &Arc<H>,
    module_handle: &ModuleHandle,
    dispatcher: &RequestDispatcher,
    stop: &ModuleStopHandle,
) -> Result<ConnectionEnd, SubcModuleError>
where
    R: AsyncRead + Unpin,
    H: ModuleHandler,
{
    let shared = module_handle.shared();
    loop {
        let read = tokio::select! {
            biased;
            () = dispatcher.failed.cancelled() => return Err(dispatcher.take_failure().expect("failure signalled")),
            () = stop.token.cancelled() => return Ok(ConnectionEnd::Closed),
            () = shared.close_token.cancelled() => return Ok(ConnectionEnd::Closed),
            read = read_frame(reader) => read,
        };
        let frame = match read {
            Ok(Some(frame)) => frame,
            // Clean EOF: the daemon closed the connection.
            Ok(None) => return Ok(ConnectionEnd::Eof),
            // A killed daemon can close with FIN on Unix and RST on Windows.
            // Both end serving and run the same connection-end teardown hook.
            Err(FrameIoError::Io(error)) if is_disconnect(&error) => {
                return Ok(ConnectionEnd::Reset);
            }
            Err(err) => return Err(SubcModuleError::FrameIo(err)),
        };
        if !handle_frame(
            frame,
            egress,
            Arc::clone(handler),
            dispatcher.clone(),
            module_handle.clone(),
        )
        .await?
        {
            // handle_frame returns false only for a channel-0 GOODBYE.
            return Ok(ConnectionEnd::Goodbye);
        }
    }
}

async fn handle_frame<H>(
    frame: Frame,
    egress: &mpsc::Sender<Frame>,
    handler: Arc<H>,
    dispatcher: RequestDispatcher,
    module_handle: ModuleHandle,
) -> Result<bool, SubcModuleError>
where
    H: ModuleHandler,
{
    if frame.header.channel != 0
        && !module_handle.validate_ingress(frame.header.channel, frame.header.epoch)?
    {
        return Ok(true);
    }
    match frame.header.ty {
        FrameType::Ping if frame.header.channel == 0 => {
            let pong = Frame::build_with_version(
                frame.header.ver,
                FrameType::Pong,
                frame.header.flags,
                0,
                0,
                frame.header.corr,
                Vec::new(),
            )
            .map_err(SubcModuleError::FrameBuild)?;
            send_outbound(egress, pong).await?;
            Ok(true)
        }
        FrameType::Goodbye if frame.header.channel == 0 => Ok(false),
        FrameType::Goodbye => {
            let handle = module_handle.route_handle(frame.header.channel, frame.header.epoch);
            if module_handle.remove_route(handle)? {
                cancel_handle(&dispatcher.in_flight, handle)?;
                handler.on_route_gone(&handle).await;
            }
            Ok(true)
        }
        FrameType::Response if frame.header.channel == 0 => {
            let _ = module_handle.handle_control_reply(frame);
            Ok(true)
        }
        FrameType::Error | FrameType::StreamData | FrameType::StreamEnd
            if frame.header.channel == 0 =>
        {
            let _ = module_handle.handle_control_reply(frame);
            Ok(true)
        }
        FrameType::Cancel => {
            handle_cancel(frame, &dispatcher.in_flight)?;
            Ok(true)
        }
        FrameType::Request if frame.header.channel == 0 => {
            handle_control_request(frame, egress, handler, dispatcher, module_handle.clone())
                .await?;
            Ok(true)
        }
        FrameType::Request => {
            spawn_data_request(frame, egress.clone(), handler, dispatcher, module_handle).await?;
            Ok(true)
        }
        FrameType::Push if frame.header.channel == 0 => {
            if config::changed(&frame, &module_handle) {
                return Ok(true);
            }
            handle_control_push(&frame, handler, &dispatcher, &module_handle);
            Ok(true)
        }
        _ => Ok(true),
    }
}

/// Dispatch known channel-0 commands without closing on newer commands.
fn handle_control_push<H>(
    frame: &Frame,
    handler: Arc<H>,
    dispatcher: &RequestDispatcher,
    module_handle: &ModuleHandle,
) where
    H: ModuleHandler,
{
    if let Ok(result) = serde_json::from_slice::<PresenceResult>(&frame.body) {
        dispatcher.spawn(async move { handler.presence_result(result).await });
        return;
    }
    if let Ok(changed) = serde_json::from_slice::<subc_protocol::approver::ChangedPush>(&frame.body)
    {
        dispatcher.spawn(async move { handler.approver_changed(changed).await });
        return;
    }
    match serde_json::from_slice::<ModuleControlCommand>(&frame.body) {
        Ok(ModuleControlCommand::Draining {
            reason,
            deadline_ms,
        }) => {
            let accepting = matches!(
                serde_json::from_slice(&frame.body),
                Ok(subc_protocol::session::AcceptingDrainCommand::Draining {
                    accepting: true,
                    ..
                })
            );
            if !accepting {
                module_handle.fence_consumer_dials();
            }
            let started = spawn_draining_hook(
                handler,
                DrainNotice {
                    reason: sdk_route_close_reason(reason),
                    deadline: drain_deadline(deadline_ms),
                    accepting,
                },
                dispatcher,
            );
            dispatcher
                .draining_hooks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(started);
        }
        Ok(ModuleControlCommand::Upgrading { reconnect_by_ms }) => {
            if let Some(notice) = module_handle.announce_upgrade(reconnect_by_ms) {
                dispatcher.spawn_upgrading_hook(handler, notice);
            }
        }
        Err(error) => {
            if !dispatcher
                .undecodable_push_logged
                .swap(true, Ordering::Relaxed)
            {
                let op = serde_json::from_slice::<serde_json::Value>(&frame.body)
                    .ok()
                    .and_then(|body| body.get("op")?.as_str().map(str::to_string));
                tracing::warn!(
                    op = op.as_deref().unwrap_or("<none>"),
                    error = %error,
                    "ignoring a channel-0 push from subc that this SDK cannot decode; \
                     further undecodable pushes on this connection are ignored without logging"
                );
            }
        }
    }
}

/// Run the drain hook on its own task, so a slow hook cannot stall the frame
/// reader. The returned receiver resolves once the hook has been polled for
/// the first time, i.e. has run up to its first await.
fn spawn_draining_hook<H>(
    handler: Arc<H>,
    notice: DrainNotice,
    dispatcher: &RequestDispatcher,
) -> oneshot::Receiver<()>
where
    H: ModuleHandler,
{
    let (hook, started) = track_hook_start(async move { handler.on_draining_notice(notice).await });
    dispatcher.spawn(hook);
    started
}

fn track_hook_start(
    hook: impl Future<Output = ()> + Send,
) -> (impl Future<Output = ()> + Send, oneshot::Receiver<()>) {
    let (started_tx, started_rx) = oneshot::channel();
    let hook = async move {
        tokio::pin!(hook);
        let mut started_tx = Some(started_tx);
        std::future::poll_fn(|cx| {
            let poll = hook.as_mut().poll(cx);
            if let Some(started) = started_tx.take() {
                let _ = started.send(());
            }
            poll
        })
        .await;
    };
    (hook, started_rx)
}

/// Convert the wire reason into this crate's public [`RouteCloseReason`], via
/// its wire name so a reason this crate has no variant for arrives as
/// [`RouteCloseReason::Unknown`] rather than being dropped.
fn sdk_route_close_reason(reason: subc_protocol::RouteCloseReason) -> RouteCloseReason {
    match serde_json::to_value(reason) {
        Ok(serde_json::Value::String(wire)) => RouteCloseReason::from_wire(&wire),
        _ => RouteCloseReason::Unknown(format!("{reason:?}")),
    }
}

/// The drain deadline as a wall-clock time. A value too large for this
/// platform's clock becomes "now": the deadline is a "no later than", so
/// reading it early is the safe direction.
fn drain_deadline(deadline_ms: u64) -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_millis(deadline_ms))
        .unwrap_or_else(SystemTime::now)
}

async fn spawn_data_request<H>(
    frame: Frame,
    egress: mpsc::Sender<Frame>,
    handler: Arc<H>,
    dispatcher: RequestDispatcher,
    module_handle: ModuleHandle,
) -> Result<(), SubcModuleError>
where
    H: ModuleHandler,
{
    let handle = module_handle.route_handle(frame.header.channel, frame.header.epoch);
    let corr = frame.header.corr;
    let key = (handle.channel, handle.epoch, corr);
    // The module's classifier picks the pool from the raw body before the
    // request takes a slot; the SDK passes the body on without interpreting it.
    let (pool, op) = dispatcher.pools.classify(&frame.body);
    let request = WaitingRequest {
        op,
        channel: handle.channel,
        corr,
    };
    let admission = pool.admit(key, &request, &frame.body);
    let cancellation = CancellationToken::new();
    let ctx = RequestCtx {
        handle,
        corr,
        ver: frame.header.ver,
        egress,
        module_handle,
        cancelled: cancellation,
        binary_reply: Arc::new(AtomicBool::new(false)),
        request_flags: frame.header.flags,
        request_body: if admission.is_ok() && frame.header.flags.is_binary() {
            Arc::from(frame.body.as_slice())
        } else {
            Arc::default()
        },
        open: Arc::new(tokio::sync::Mutex::new(true)),
    };
    let body = frame.body;
    let admission = match admission {
        Ok(admission) => admission,
        Err(error) => {
            // Don't retain the request body or spawn a task waiting on the
            // writer. The bounded egress queue applies backpressure here.
            drop(body);
            return match ctx.send_error(error).await {
                Err(SubcModuleError::StaleRouteHandle(_)) => Ok(()),
                Err(SubcModuleError::WriterClosed) => {
                    dispatcher
                        .undelivered_replies
                        .fetch_add(1, Ordering::Relaxed);
                    Err(SubcModuleError::WriterClosed)
                }
                result => result,
            };
        }
    };
    lock_in_flight(&dispatcher.in_flight)?.insert(key, ctx.cancelled.clone());
    let in_flight = Arc::clone(&dispatcher.in_flight);
    let pool = pool.clone();
    dispatcher.clone().spawn_data(async move {
        let slot = match admission {
            PermitAdmission::Acquired(permit) => PermitWaitOutcome::Acquired(permit),
            PermitAdmission::Waiting(wait) => {
                wait_for_permit(&pool, wait, request, &ctx.cancelled).await
            }
            PermitAdmission::Closed => PermitWaitOutcome::Closed,
        };
        let permit = match slot {
            PermitWaitOutcome::Acquired(permit) => Some(permit),
            // Cancelled while waiting: answered below at once, without a
            // slot, rather than after one frees.
            PermitWaitOutcome::Cancelled => None,
            PermitWaitOutcome::Closed => {
                // A closed dispatcher means connection teardown will release every route credit.
                dispatcher
                    .undelivered_replies
                    .fetch_add(1, Ordering::Relaxed);
                if let Ok(mut guard) = in_flight.lock() {
                    guard.remove(&key);
                }
                return;
            }
        };
        // A slot and the cancellation can become ready together and the slot
        // is taken first, so check again before running the handler.
        let outcome = if permit.is_none() || ctx.cancelled.is_cancelled() {
            Ok(HandlerOutcome::Error {
                code: "cancelled".to_string(),
                message: "request cancelled".to_string(),
            })
        } else {
            catch_handler_panic(async { handler.handle(ctx.clone(), body).await }).await
        };
        let panicked = outcome.is_err();
        let outcome = outcome.unwrap_or_else(|()| {
            let ErrorBody { code, message, .. } = handler_panic_error();
            HandlerOutcome::Error { code, message }
        });
        match send_handler_outcome(&ctx, outcome).await {
            // A route GOODBYE/rebind withdraws the reply destination. Dropping
            // that late terminal is intentional; an egress failure on a live
            // route is not. A panic remains fatal even if its route is gone.
            Err(SubcModuleError::StaleRouteHandle(_)) if !panicked => {}
            Err(error) => {
                if matches!(error, SubcModuleError::WriterClosed) {
                    dispatcher
                        .undelivered_replies
                        .fetch_add(1, Ordering::Relaxed);
                }
                dispatcher.fail(error);
            }
            Ok(()) if panicked => dispatcher.fail(SubcModuleError::HandlerPanic),
            Ok(()) => {}
        }
        if let Ok(mut guard) = in_flight.lock() {
            guard.remove(&key);
        }
    });
    Ok(())
}

fn spawn_health_request<H>(
    frame: Frame,
    egress: mpsc::Sender<Frame>,
    handler: Arc<H>,
    dispatcher: RequestDispatcher,
) -> Result<(), SubcModuleError>
where
    H: ModuleHandler,
{
    let channel = frame.header.channel;
    let epoch = frame.header.epoch;
    let corr = frame.header.corr;
    let ver = frame.header.ver;
    let cancellation = CancellationToken::new();
    {
        let mut guard = lock_in_flight(&dispatcher.in_flight)?;
        guard.insert((channel, epoch, corr), cancellation.clone());
    }

    let in_flight = Arc::clone(&dispatcher.in_flight);
    dispatcher.clone().spawn(async move {
        // Health must not queue behind the data work whose liveness it reports.
        // Registration and cancellation still use the same in-flight registry.
        if !cancellation.is_cancelled() {
            let result = async {
                let answer = catch_handler_panic(async { handler.health_answer().await }).await;
                let panicked = answer.is_err();
                let (ty, body) = match answer {
                    Ok(answer) => (
                        FrameType::Response,
                        serde_json::to_vec(&dispatcher.fold_health(answer))?,
                    ),
                    Err(()) => (
                        FrameType::Error,
                        serde_json::to_vec(&ErrorBody::new("internal", "module handler panicked"))?,
                    ),
                };
                let (ty, flags, body) = bounded_terminal(ty, control_flags(), body)?;
                let frame = Frame::build_with_version(ver, ty, flags, channel, epoch, corr, body)
                    .map_err(SubcModuleError::FrameBuild)?;
                send_outbound(&egress, frame).await?;
                if panicked {
                    return Err(SubcModuleError::HandlerPanic);
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                if matches!(error, SubcModuleError::WriterClosed) {
                    dispatcher
                        .undelivered_replies
                        .fetch_add(1, Ordering::Relaxed);
                }
                dispatcher.fail(error);
            }
        }
        if let Ok(mut guard) = in_flight.lock() {
            guard.remove(&(channel, epoch, corr));
        }
    });
    Ok(())
}

async fn send_handler_outcome(
    ctx: &RequestCtx,
    outcome: HandlerOutcome,
) -> Result<(), SubcModuleError> {
    // Held until the terminal frame is queued; see `RequestCtx::open`.
    let mut open = ctx.open.lock().await;
    *open = false;
    match outcome {
        HandlerOutcome::Response(body) => {
            let flags = Flags::new(
                ctx.binary_reply.load(Ordering::Relaxed),
                Priority::Interactive,
                false,
            );
            ctx.send_frame(FrameType::Response, flags, body).await
        }
        HandlerOutcome::Error { code, message } => {
            ctx.send_error(ErrorBody::new(code, message)).await
        }
        HandlerOutcome::ErrorWithDetail {
            code,
            message,
            detail,
        } => {
            ctx.send_error(ErrorBody::new(code, message).with_detail(detail))
                .await
        }
        HandlerOutcome::Streamed => {
            ctx.send_frame(FrameType::StreamEnd, data_flags(), Vec::new())
                .await
        }
    }
}

fn handler_panic_error() -> ErrorBody {
    ErrorBody::new("internal", "module handler panicked")
}

/// Catch unwinds across every poll, including construction of the handler future.
/// Never expose the panic payload on the wire: it may contain request data.
async fn catch_handler_panic<F: Future>(future: F) -> Result<F::Output, ()> {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Ok),
            Err(_) => std::task::Poll::Ready(Err(())),
        },
    )
    .await
}

fn bounded_terminal(
    ty: FrameType,
    flags: Flags,
    body: Vec<u8>,
) -> Result<(FrameType, Flags, Vec<u8>), SubcModuleError> {
    let size = subc_protocol::HEADER_LEN + body.len();
    let limit = subc_protocol::MAX_DELIVERED_FRAME_LEN;
    if matches!(ty, FrameType::Response | FrameType::Error) && size > limit {
        let body = serde_json::to_vec(
            &ErrorBody::new("frame_too_large", "module reply exceeds frame limit")
                .with_detail(serde_json::json!({ "size": size, "limit": limit })),
        )?;
        // Keep the original priority: a control-plane reply stays passive.
        return Ok((FrameType::Error, flags, body));
    }
    Ok((ty, flags, body))
}

fn handle_cancel(frame: Frame, in_flight: &InFlight) -> Result<(), SubcModuleError> {
    let guard = lock_in_flight(in_flight)?;
    if let Some(cancellation) =
        guard.get(&(frame.header.channel, frame.header.epoch, frame.header.corr))
    {
        cancellation.cancel();
    }
    Ok(())
}

fn cancel_handle(in_flight: &InFlight, handle: RouteHandle) -> Result<(), SubcModuleError> {
    let cancelled = {
        let mut guard = lock_in_flight(in_flight)?;
        let keys = guard
            .keys()
            .copied()
            .filter(|(channel, epoch, _)| *channel == handle.channel && *epoch == handle.epoch)
            .collect::<Vec<_>>();
        keys.into_iter()
            .filter_map(|key| guard.remove(&key))
            .collect::<Vec<_>>()
    };
    for cancellation in cancelled {
        cancellation.cancel();
    }
    Ok(())
}

async fn handle_control_request<H>(
    frame: Frame,
    egress: &mpsc::Sender<Frame>,
    handler: Arc<H>,
    dispatcher: RequestDispatcher,
    module_handle: ModuleHandle,
) -> Result<(), SubcModuleError>
where
    H: ModuleHandler,
{
    if control_ops::request(
        &frame,
        egress,
        Arc::clone(&handler),
        &dispatcher,
        &module_handle,
    )
    .await?
    {
        return Ok(());
    }
    if config::review(
        &frame,
        egress,
        Arc::clone(&handler),
        &dispatcher,
        &module_handle,
    ) {
        return Ok(());
    }
    // A control request this SDK cannot decode (most likely a newer daemon's
    // field or operation) is refused on its own correlation id, and the
    // connection stays up. Returning the decode error would end the serve loop,
    // so one unknown field on one route.bind would stop the whole module, and
    // the next such bind after its respawn would stop it again.
    let request = match serde_json::from_slice::<ModuleControlRequest>(&frame.body) {
        Ok(request) => request,
        Err(error) => {
            let body = serde_json::to_vec(&ErrorBody::new(
                "invalid_request",
                format!("control request could not be decoded by this module: {error}"),
            ))
            .map_err(SubcModuleError::Json)?;
            let refusal = Frame::build_with_version(
                frame.header.ver,
                FrameType::Error,
                control_flags(),
                0,
                0,
                frame.header.corr,
                body,
            )
            .map_err(SubcModuleError::FrameBuild)?;
            send_outbound(egress, refusal).await?;
            return Ok(());
        }
    };
    match request {
        ModuleControlRequest::RouteBind {
            route_channel,
            epoch,
            target,
            identity,
            principal,
            consumer_capabilities,
            role_versions,
            admission_facts,
            scope,
            call_mode,
        } => {
            // Implicit-replace rule (wire spec 3.3.0): the daemon never rebinds a live
            // channel, but its route-gone GOODBYE to modules is best-effort, so a bind
            // can arrive for a channel this endpoint still believes installed. A
            // strictly higher epoch proves the daemon freed the old binding: tear the
            // stale install down locally and proceed. Equal or lower epoch is a
            // protocol violation the daemon cannot produce: reject the bind.
            if let Some(stale) = module_handle.installed_route(route_channel)? {
                if epoch <= stale.epoch {
                    let body = serde_json::to_vec(&ErrorBody::new(
                        "route_rejected",
                        format!(
                            "route.bind epoch {epoch} does not supersede installed epoch {} on channel {route_channel}",
                            stale.epoch
                        ),
                    ))
                    .map_err(SubcModuleError::Json)?;
                    let reject = Frame::build_with_version(
                        frame.header.ver,
                        FrameType::Error,
                        control_flags(),
                        0,
                        0,
                        frame.header.corr,
                        body,
                    )
                    .map_err(SubcModuleError::FrameBuild)?;
                    send_outbound(egress, reject).await?;
                    return Ok(());
                }
                if module_handle.remove_route(stale)? {
                    cancel_handle(&dispatcher.in_flight, stale)?;
                    handler.on_route_gone(&stale).await;
                }
            }
            let handle = module_handle.route_handle(route_channel, epoch);
            // The peer keys sit beside the bind's members in the same body.
            // They decode as one value: if any is malformed all read as
            // absent, and the bind still goes to `on_bind`, which decides.
            let peer =
                match serde_json::from_slice::<subc_protocol::peer::RouteBindPeer>(&frame.body) {
                    Ok(peer) => peer,
                    Err(error) => {
                        tracing::warn!(
                            channel = route_channel,
                            epoch,
                            %error,
                            "route.bind peer keys did not decode; treating them as absent"
                        );
                        subc_protocol::peer::RouteBindPeer::new()
                    }
                };
            let req = RouteBindRequest {
                handle,
                target,
                identity,
                principal,
                consumer_capabilities,
                role_versions,
                admission_facts,
                call_mode: call_mode.unwrap_or_else(|| derive_call_mode(scope.as_ref())),
                scope,
                peer,
            };
            let decision = handler.on_bind(&req).await;
            match decision.kind {
                BindDecisionKind::Accept => {
                    let response = match serde_json::to_vec(&ModuleControlResponse::RouteBindAck {})
                        .map_err(SubcModuleError::Json)
                        .and_then(|body| {
                            Frame::build_with_version(
                                frame.header.ver,
                                FrameType::Response,
                                control_flags(),
                                0,
                                0,
                                frame.header.corr,
                                body,
                            )
                            .map_err(SubcModuleError::FrameBuild)
                        }) {
                        Ok(response) => response,
                        Err(err) => {
                            handler.on_route_gone(&handle).await;
                            return Err(err);
                        }
                    };
                    if let Err(err) = send_outbound(egress, response).await {
                        handler.on_route_gone(&handle).await;
                        return Err(err);
                    }
                    if let Err(err) = module_handle.install_route(handle) {
                        handler.on_route_gone(&handle).await;
                        return Err(err);
                    }
                    handler.on_bound(&handle).await;
                }
                BindDecisionKind::Reject {
                    code,
                    message,
                    detail,
                } => {
                    let body = match detail {
                        Some(detail) => ErrorBody::new(code, message).with_detail(detail),
                        None => ErrorBody::new(code, message),
                    };
                    let result = serde_json::to_vec(&body)
                        .map_err(SubcModuleError::Json)
                        .and_then(|body| {
                            Frame::build_with_version(
                                frame.header.ver,
                                FrameType::Error,
                                control_flags(),
                                0,
                                0,
                                frame.header.corr,
                                body,
                            )
                            .map_err(SubcModuleError::FrameBuild)
                        });
                    let result = match result {
                        Ok(response) => send_outbound(egress, response).await,
                        Err(err) => Err(err),
                    };
                    handler.on_route_gone(&handle).await;
                    result?;
                }
            }
        }
        ModuleControlRequest::HealthCheck {} => {
            spawn_health_request(frame, egress.clone(), handler, dispatcher)?;
        }
    }
    Ok(())
}

async fn expect_hello_ack<R>(
    reader: &mut R,
) -> Result<subc_control::machine::MachineHelloAck, SubcModuleError>
where
    R: AsyncRead + Unpin,
{
    let Some(frame) = read_frame(reader).await.map_err(SubcModuleError::FrameIo)? else {
        return Err(SubcModuleError::ConnectionClosedBeforeHelloAck);
    };
    match frame.header.ty {
        FrameType::HelloAck => serde_json::from_slice(&frame.body).map_err(SubcModuleError::Json),
        FrameType::Error => {
            let body =
                serde_json::from_slice::<ErrorBody>(&frame.body).map_err(SubcModuleError::Json)?;
            Err(SubcModuleError::HelloRejected { body })
        }
        ty => Err(SubcModuleError::UnexpectedHelloAck { ty }),
    }
}

/// Owned byte transport for a module connection, before or after authentication.
pub trait ModuleStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ModuleStream for T {}

async fn connect_to_subc(
    connection_file_path: &Path,
    registration_channel: bool,
) -> Result<Box<dyn ModuleStream>, SubcModuleError> {
    let conn = connection_file::read_for_client(connection_file_path).map_err(|source| {
        SubcModuleError::ConnectionFile {
            path: connection_file_path.to_path_buf(),
            source,
        }
    })?;
    if let Some(mut stream) = if registration_channel {
        registration::take_stream()?
    } else {
        None
    } {
        authenticate_client(&mut stream, &conn, START_AUTH_DEADLINE)
            .await
            .map_err(|source| SubcModuleError::Auth {
                path: connection_file_path.to_path_buf(),
                endpoint: "registration channel".into(),
                source,
            })?;
        return Ok(stream);
    }
    let endpoint = conn
        .endpoints
        .first()
        .ok_or_else(|| SubcModuleError::NoEndpoint {
            path: connection_file_path.to_path_buf(),
        })?;
    let endpoint_label = format!("{}:{}", endpoint.host, endpoint.port);
    let mut stream = connect_endpoint(&endpoint.host, endpoint.port)
        .await
        .map_err(|source| SubcModuleError::Connect {
            path: connection_file_path.to_path_buf(),
            endpoint: endpoint_label.clone(),
            source,
        })?;
    // This socket carries the module's replies back to the daemon, so Nagle here
    // delays every response rather than every request -- the same cost on the
    // return leg. Both ends of the hop have to disable it for either to help.
    //
    // The result is deliberately dropped rather than logged: this crate takes no
    // logging dependency, and the only ways setting a socket option on a
    // just-connected stream fail leave the socket unusable, which the handshake on
    // the very next line reports as a typed Auth error. Swallowing it here would
    // hide nothing that stays hidden.
    let _ = stream.set_nodelay(true);
    authenticate_client(&mut stream, &conn, START_AUTH_DEADLINE)
        .await
        .map_err(|source| SubcModuleError::Auth {
            path: connection_file_path.to_path_buf(),
            endpoint: endpoint_label,
            source,
        })?;
    Ok(Box::new(stream))
}

async fn connect_endpoint(host: &str, port: u16) -> io::Result<TcpStream> {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    TcpStream::connect((host, port)).await
}

async fn send_goodbye(tx: &mpsc::Sender<Frame>) -> Result<(), SubcModuleError> {
    let frame = Frame::build(FrameType::Goodbye, control_flags(), 0, 0, 0, Vec::new())
        .map_err(SubcModuleError::FrameBuild)?;
    send_outbound(tx, frame).await
}

fn is_disconnect(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
    )
}

fn writer_ended(
    result: Result<Result<(), WriterFailure>, tokio::task::JoinError>,
) -> SubcModuleError {
    match result {
        Ok(Ok(())) => SubcModuleError::WriterClosed,
        Ok(Err(error)) => SubcModuleError::FrameIo(error.error),
        Err(error) => SubcModuleError::WriterTask(error),
    }
}

fn writer_connection_end(
    result: Result<Result<(), WriterFailure>, tokio::task::JoinError>,
) -> Result<ConnectionEnd, SubcModuleError> {
    match writer_ended(result) {
        SubcModuleError::FrameIo(FrameIoError::Io(error)) if is_disconnect(&error) => {
            Ok(ConnectionEnd::Reset)
        }
        error => Err(error),
    }
}

async fn finish_writer(
    mut writer: tokio::task::JoinHandle<Result<(), WriterFailure>>,
    deadline: Instant,
) -> (Result<(), SubcModuleError>, usize) {
    match timeout_at(deadline, &mut writer).await {
        Ok(Ok(Ok(()))) => (Ok(()), 0),
        Ok(Ok(Err(failure))) => (
            Err(SubcModuleError::FrameIo(failure.error)),
            failure.undelivered_replies,
        ),
        Ok(Err(error)) => (Err(SubcModuleError::WriterTask(error)), 0),
        Err(_) => {
            writer.abort();
            let _ = writer.await;
            (Ok(()), 0)
        }
    }
}

struct WriterFailure {
    error: FrameIoError,
    undelivered_replies: usize,
}

/// [`finish_writer`] for a connection the module ends itself: once the writer
/// has flushed and shut down the sending side, drain the reader as
/// [`drain_until_peer_closes`] describes. A writer that failed means the socket
/// is already broken, so there is nothing to drain.
async fn finish_writer_and_drain<R>(
    writer: tokio::task::JoinHandle<Result<(), WriterFailure>>,
    reader: &mut R,
    deadline: Instant,
) -> (Result<(), SubcModuleError>, usize)
where
    R: AsyncRead + Unpin,
{
    let flushed = finish_writer(writer, deadline).await;
    if flushed.0.is_ok() {
        drain_until_peer_closes(reader, deadline).await;
    }
    flushed
}

/// Orderly close for a connection the module ends itself (a stop, an internal
/// close or a module-side error), called once the writer has flushed its last
/// frame and shut down the sending side.
///
/// Closing a TCP socket while received bytes are still unread makes the OS
/// send a reset (RST) instead of an orderly FIN. Linux and Windows do this;
/// where an OS does not, the drain below only waits for a close that comes
/// anyway. A daemon that receives the reset can fail its next read with
/// `ConnectionReset` and lose data it had not read yet, including the module's
/// GOODBYE, so a planned stop would look like a crash. Frames the daemon sent
/// after the module stopped reading (a PING, a request, its own GOODBYE) are
/// exactly such unread bytes. So keep reading and discarding until the daemon
/// closes its side, which it does once it reads the module's FIN.
///
/// `deadline` is the writer drain deadline, so a daemon that never closes
/// cannot hold the stop past the drain budget. Read errors end the drain: the
/// socket is already broken and nothing is left to protect.
async fn drain_until_peer_closes<R>(reader: &mut R, deadline: Instant)
where
    R: AsyncRead + Unpin,
{
    if Instant::now() >= deadline {
        return;
    }
    let mut discard = [0u8; 4096];
    let _ = timeout_at(deadline, async {
        while let Ok(read) = reader.read(&mut discard).await {
            if read == 0 {
                break;
            }
        }
    })
    .await;
}

fn is_reply(frame: &Frame) -> bool {
    matches!(
        frame.header.ty,
        FrameType::Response | FrameType::Error | FrameType::StreamEnd
    )
}

async fn drain_writer<W>(write_half: W, mut rx: mpsc::Receiver<Frame>) -> Result<(), WriterFailure>
where
    W: AsyncWrite + Unpin,
{
    let mut writer = BufWriter::new(write_half);
    let mut pending_replies = 0;
    let result = async {
        while let Some(frame) = rx.recv().await {
            pending_replies += usize::from(is_reply(&frame));
            write_frame(&mut writer, &frame).await?;
            while let Ok(frame) = rx.try_recv() {
                pending_replies += usize::from(is_reply(&frame));
                write_frame(&mut writer, &frame).await?;
            }
            writer.flush().await.map_err(FrameIoError::Io)?;
            pending_replies = 0;
        }
        writer.flush().await.map_err(FrameIoError::Io)?;
        // Every sender is gone, so nothing more will be written: shut down the
        // sending side so the daemon reads a FIN (EOF) right after the last
        // frame, typically the module's GOODBYE. The socket stays open for
        // reading, which `drain_until_peer_closes` relies on. When the daemon
        // ended the connection first, this sends the same FIN that dropping
        // the socket would. A failure here only means the socket is already
        // broken; whatever was flushed has been handed to the OS, so it is
        // not an undelivered-frame error.
        let _ = writer.shutdown().await;
        Ok(())
    }
    .await;
    result.map_err(|error| {
        rx.close();
        while let Ok(frame) = rx.try_recv() {
            pending_replies += usize::from(is_reply(&frame));
        }
        WriterFailure {
            error,
            undelivered_replies: pending_replies,
        }
    })
}

async fn send_outbound(egress: &mpsc::Sender<Frame>, frame: Frame) -> Result<(), SubcModuleError> {
    egress
        .send(frame)
        .await
        .map_err(|_| SubcModuleError::WriterClosed)
}

fn parse_subc_arg(args: impl IntoIterator<Item = OsString>) -> Result<PathBuf, SubcModuleError> {
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--subc" {
            let value = args.next().ok_or(SubcModuleError::MissingSubcValue)?;
            return Ok(PathBuf::from(value));
        }
        if let Some(raw) = arg.to_str().and_then(|arg| arg.strip_prefix("--subc=")) {
            if raw.is_empty() {
                return Err(SubcModuleError::MissingSubcValue);
            }
            return Ok(PathBuf::from(raw));
        }
    }
    Err(SubcModuleError::MissingSubcArg)
}

fn module_id_from_env() -> Result<Option<String>, SubcModuleError> {
    match env::var(SUBC_MODULE_ID_ENV) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) => Err(SubcModuleError::EmptyModuleIdEnv),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(value)) => {
            Err(SubcModuleError::NonUnicodeModuleIdEnv { value })
        }
    }
}

fn lock_in_flight(
    in_flight: &InFlight,
) -> Result<std::sync::MutexGuard<'_, HashMap<RequestKey, CancellationToken>>, SubcModuleError> {
    in_flight
        .lock()
        .map_err(|_| SubcModuleError::InFlightPoisoned)
}

fn control_flags() -> Flags {
    Flags::new(false, Priority::Passive, false)
}

fn data_flags() -> Flags {
    Flags::new(false, Priority::Interactive, false)
}

#[derive(Debug)]
#[non_exhaustive]
pub enum SubcModuleError {
    /// A module declared a malformed, duplicate or SDK-owned control operation.
    InvalidControlOp(String),
    /// A daemon reused an outstanding channel-0 request's correlation.
    DuplicateControlCorrelation(u64),
    RegistrationChannel(io::Error),
    MissingSubcArg,
    MissingSubcValue,
    EmptyModuleIdEnv,
    NonUnicodeModuleIdEnv {
        value: OsString,
    },
    ConnectionFile {
        path: PathBuf,
        source: ConnectionFileError,
    },
    NoEndpoint {
        path: PathBuf,
    },
    Connect {
        path: PathBuf,
        endpoint: String,
        source: io::Error,
    },
    Auth {
        path: PathBuf,
        endpoint: String,
        source: AuthError,
    },
    FrameIo(FrameIoError),
    FrameBuild(FrameBuildError),
    Json(serde_json::Error),
    WriterClosed,
    /// A request handler panicked. Its payload is never sent to the daemon.
    HandlerPanic,
    StaleRouteHandle(RouteHandle),
    ConnectionTokenExhausted,
    WriterTask(tokio::task::JoinError),
    InFlightPoisoned,
    ConnectionClosedBeforeHelloAck,
    UnexpectedHelloAck {
        ty: FrameType,
    },
    HelloRejected {
        body: ErrorBody,
    },
    /// The descriptor named for the launch nonce could not be read. HELLO is
    /// not sent without it, and the environment copy is not tried instead.
    LaunchNonce(launch_nonce::LaunchNonceError),
    /// [`RequestCtx::push`] after the request was cancelled or answered.
    /// Nothing was sent.
    RequestEnded,
}

impl fmt::Display for SubcModuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidControlOp(op) => {
                write!(f, "invalid or reserved control operation: {op:?}")
            }
            Self::DuplicateControlCorrelation(corr) => {
                write!(f, "duplicate in-flight control correlation: {corr}")
            }
            Self::RegistrationChannel(error) => write!(f, "registration channel: {error}"),
            Self::MissingSubcArg => write!(f, "missing required --subc <connection-file> argument"),
            Self::MissingSubcValue => write!(f, "--subc requires a connection-file path value"),
            Self::EmptyModuleIdEnv => write!(f, "{SUBC_MODULE_ID_ENV} must not be empty when set"),
            Self::NonUnicodeModuleIdEnv { value } => write!(
                f,
                "{SUBC_MODULE_ID_ENV} must be valid UTF-8, got '{}'",
                value.to_string_lossy()
            ),
            Self::ConnectionFile { path, source } => write!(
                f,
                "failed to read subc connection file '{}': {source}",
                path.display()
            ),
            Self::NoEndpoint { path } => write!(
                f,
                "subc connection file '{}' has no endpoints",
                path.display()
            ),
            Self::Connect {
                path,
                endpoint,
                source,
            } => write!(
                f,
                "failed to connect to subc endpoint {endpoint} from '{}': {source}",
                path.display()
            ),
            Self::Auth {
                path,
                endpoint,
                source,
            } => write!(
                f,
                "failed to authenticate to subc endpoint {endpoint} from '{}': {source}",
                path.display()
            ),
            Self::FrameIo(err) => fmt::Display::fmt(err, f),
            Self::FrameBuild(err) => write!(f, "frame build error: {err}"),
            Self::Json(err) => write!(f, "JSON error: {err}"),
            Self::WriterClosed => write!(f, "module writer task closed"),
            Self::HandlerPanic => write!(f, "module handler panicked"),
            Self::StaleRouteHandle(handle) => write!(f, "stale route handle: {handle:?}"),
            Self::ConnectionTokenExhausted => write!(f, "module connection token exhausted"),
            Self::WriterTask(err) => write!(f, "module writer task failed: {err}"),
            Self::InFlightPoisoned => write!(f, "in-flight registry lock poisoned"),
            Self::ConnectionClosedBeforeHelloAck => write!(f, "connection closed before HELLO_ACK"),
            Self::UnexpectedHelloAck { ty } => write!(f, "expected HELLO_ACK, got {ty:?}"),
            Self::HelloRejected { body } => write!(
                f,
                "HELLO rejected by subc: {} ({})",
                body.code, body.message
            ),
            Self::LaunchNonce(err) => write!(f, "launch nonce unavailable: {err}"),
            Self::RequestEnded => write!(f, "request already cancelled or answered"),
        }
    }
}

impl Error for SubcModuleError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::RegistrationChannel(error) => Some(error),
            Self::ConnectionFile { source, .. } => Some(source),
            Self::Connect { source, .. } => Some(source),
            Self::Auth { source, .. } => Some(source),
            Self::FrameIo(err) => Some(err),
            Self::FrameBuild(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::LaunchNonce(err) => Some(err),
            Self::WriterTask(err) => Some(err),
            Self::MissingSubcArg
            | Self::InvalidControlOp(_)
            | Self::DuplicateControlCorrelation(_)
            | Self::MissingSubcValue
            | Self::EmptyModuleIdEnv
            | Self::NonUnicodeModuleIdEnv { .. }
            | Self::NoEndpoint { .. }
            | Self::WriterClosed
            | Self::HandlerPanic
            | Self::StaleRouteHandle(_)
            | Self::ConnectionTokenExhausted
            | Self::InFlightPoisoned
            | Self::ConnectionClosedBeforeHelloAck
            | Self::UnexpectedHelloAck { .. }
            | Self::HelloRejected { .. }
            | Self::RequestEnded => None,
        }
    }
}

impl From<serde_json::Error> for SubcModuleError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

#[cfg(test)]
mod call_mode_tests;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use subc_protocol::manifest::{Concurrency, ExecutionMode, IdentityScope, Tool};
    use tokio::sync::Semaphore;
    use tokio::time::{advance, timeout};

    use super::*;

    struct EchoHandler;

    #[async_trait]
    impl ModuleHandler for EchoHandler {
        async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
            HandlerOutcome::Response(body)
        }
    }

    struct BlockingHandler {
        entered: Arc<AtomicUsize>,
        release: Semaphore,
        report: HealthReport,
    }

    #[async_trait]
    impl ModuleHandler for BlockingHandler {
        async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
            self.entered.fetch_add(1, Ordering::SeqCst);
            self.release.acquire().await.unwrap().forget();
            HandlerOutcome::Streamed
        }

        async fn health(&self) -> HealthReport {
            self.report.clone()
        }
    }

    fn health_request(corr: u64) -> Frame {
        Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            corr,
            serde_json::to_vec(&ModuleControlRequest::HealthCheck {}).unwrap(),
        )
        .unwrap()
    }

    fn data_request(channel: u16, corr: u64) -> Frame {
        Frame::build(
            FrameType::Request,
            data_flags(),
            channel,
            1,
            corr,
            b"opaque".to_vec(),
        )
        .unwrap()
    }

    fn catalog_update_response(corr: u64) -> Frame {
        Frame::build(
            FrameType::Response,
            control_flags(),
            0,
            0,
            corr,
            serde_json::to_vec(&ModuleControlResponseToModule::CatalogUpdate {}).unwrap(),
        )
        .unwrap()
    }

    fn test_module_handle(subc_ops: &[&str]) -> (ModuleHandle, mpsc::Receiver<Frame>) {
        let (tx, rx) = mpsc::channel(4);
        let ack = ModuleHelloAckBody {
            resume_token: None,
            negotiated_ver: PROTOCOL_VERSION,
            subc_ops: subc_ops.iter().map(|op| (*op).to_string()).collect(),
            subc_capabilities: Vec::new(),
            storage: None,
            machine_id: None,
        };
        (
            ModuleHandle::new(
                &ack,
                tx,
                1,
                CancellationToken::new(),
                tokio::runtime::Handle::current(),
            ),
            rx,
        )
    }

    #[tokio::test]
    async fn accepting_drain_ready_requires_negotiation_and_uses_channel_zero() {
        let (legacy, mut silent) = test_module_handle(&[]);
        assert!(matches!(
            legacy.drain_ready().await,
            Err(DrainReadyError::Unsupported)
        ));
        assert!(silent.try_recv().is_err());

        let (tx, mut rx) = mpsc::channel(1);
        let handle = ModuleHandle::new(
            &ModuleHelloAckBody {
                resume_token: None,
                negotiated_ver: PROTOCOL_VERSION,
                subc_ops: vec!["module.drain_ready".into()],
                subc_capabilities: vec!["accepting-drain/v1".into()],
                storage: None,
                machine_id: None,
            },
            tx,
            1,
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        );
        let (result, ()) = tokio::join!(handle.drain_ready(), async {
            let request = rx.recv().await.unwrap();
            assert_eq!(
                (
                    request.header.ty,
                    request.header.channel,
                    request.header.epoch
                ),
                (FrameType::Request, 0, 0)
            );
            assert_eq!(request.body, br#"{"op":"module.drain_ready"}"#);
            assert!(handle.handle_control_reply(control_reply(
                FrameType::Response,
                request.header.corr,
                request.body
            )));
        });
        result.unwrap();
    }

    #[tokio::test]
    async fn drain_waiting_requires_the_capability_and_does_not_send_readiness() {
        use subc_protocol::session::{
            DrainWaitingWork, DRAIN_WAITING_CAPABILITY, MODULE_DRAIN_WAITING_OP,
        };
        let (legacy, mut silent) = test_module_handle(&[MODULE_DRAIN_WAITING_OP]);
        assert!(!legacy.drain_waiting(vec![], None).await.unwrap());
        assert!(silent.try_recv().is_err());
        let (tx, mut rx) = mpsc::channel(1);
        let handle = ModuleHandle::new(
            &ModuleHelloAckBody {
                resume_token: None,
                negotiated_ver: PROTOCOL_VERSION,
                subc_ops: vec![],
                subc_capabilities: vec![DRAIN_WAITING_CAPABILITY.into()],
                storage: None,
                machine_id: None,
            },
            tx,
            1,
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        );
        let waiting = vec![DrainWaitingWork::new("consultation", 540_000).with_phase("answer")];
        let (answer, ()) = tokio::join!(handle.drain_waiting(waiting, None), async {
            let request = rx.recv().await.unwrap();
            assert_eq!(
                (
                    request.header.ty,
                    request.header.channel,
                    request.header.epoch
                ),
                (FrameType::Request, 0, 0)
            );
            assert_eq!(
                request.body,
                include_str!("../../../vectors/drain-wait-v1/module-report.json")
                    .trim_end()
                    .as_bytes()
            );
            assert!(handle.handle_control_reply(control_reply(
                FrameType::Response,
                request.header.corr,
                br#"{"op":"module.drain_waiting"}"#.to_vec()
            )));
        });
        assert!(answer.unwrap());
    }

    #[test]
    fn module_handle_exposes_the_acked_machine_id_and_none_otherwise() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let handle_for = |machine_id: Option<&str>| {
            let (tx, _rx) = mpsc::channel(1);
            let ack = ModuleHelloAckBody {
                resume_token: None,
                negotiated_ver: PROTOCOL_VERSION,
                subc_ops: Vec::new(),
                subc_capabilities: Vec::new(),
                storage: None,
                machine_id: machine_id.map(str::to_owned),
            };
            ModuleHandle::new(
                &ack,
                tx,
                1,
                CancellationToken::new(),
                runtime.handle().clone(),
            )
        };
        assert_eq!(
            handle_for(Some("0123456789abcdef0123456789abcdef"))
                .machine_id()
                .map(MachineId::as_str),
            Some("0123456789abcdef0123456789abcdef")
        );
        // An older daemon sends nothing, and nothing is invented in its place.
        assert_eq!(handle_for(None).machine_id(), None);
        assert_eq!(handle_for(Some("not-a-machine-id")).machine_id(), None);
    }

    fn test_provider_role(tool_names: &[&str]) -> ProviderRole {
        ProviderRole::ToolProvider {
            tools: tool_names
                .iter()
                .map(|name| Tool {
                    name: (*name).to_string(),
                    description: None,
                    execution_mode: ExecutionMode::Pure,
                    schema: json!({"type": "object"}),
                })
                .collect(),
            identity_scope: vec![IdentityScope::Project],
            concurrency: Concurrency::ModuleManaged,
            emits_push: false,
            sub_supervises: false,
        }
    }

    #[tokio::test]
    async fn catalog_update_fails_fast_when_hello_ack_does_not_advertise_support() {
        let (handle, mut rx) = test_module_handle(&[]);

        let error = handle
            .catalog_update(vec![test_provider_role(&["a"])])
            .await
            .unwrap_err();
        assert!(matches!(error, CatalogUpdateError::NotSupported));
        assert!(matches!(
            handle.set_ready(true).await,
            Err(CatalogUpdateError::NotSupported)
        ));
        assert!(timeout(Duration::from_millis(75), rx.recv()).await.is_err());
    }

    #[tokio::test]
    async fn catalog_update_demuxes_multiple_in_flight_requests() {
        let (handle, mut rx) = test_module_handle(&[MODULE_TO_SUBC_OP_CATALOG_UPDATE]);
        let first_handle = handle.clone();
        let second_handle = handle.clone();
        let first = tokio::spawn(async move {
            first_handle
                .catalog_update(vec![test_provider_role(&["a"])])
                .await
        });
        let second = tokio::spawn(async move {
            second_handle
                .catalog_update(vec![test_provider_role(&["b"])])
                .await
        });

        let first_frame = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let second_frame = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_frame.header.ty, FrameType::Request);
        assert_eq!(first_frame.header.channel, 0);
        assert_eq!(second_frame.header.ty, FrameType::Request);
        assert_eq!(second_frame.header.channel, 0);
        assert_ne!(first_frame.header.corr, second_frame.header.corr);

        let (earlier, later) =
            if json_body(&first_frame.body)["provides"] == json!([test_provider_role(&["a"])]) {
                (first, second)
            } else {
                (second, first)
            };
        assert!(handle.handle_control_reply(catalog_update_response(second_frame.header.corr)));
        assert!(later.await.unwrap().is_ok());
        assert!(handle.handle_control_reply(catalog_update_response(first_frame.header.corr)));
        assert!(earlier.await.unwrap().is_ok());

        let expected = json_body(&second_frame.body)["provides"].clone();
        let (result, ()) = tokio::join!(handle.set_ready(true), async {
            let frame = rx.recv().await.unwrap();
            assert_eq!(json_body(&frame.body)["provides"], expected);
            assert_eq!(json_body(&frame.body)["ready"], true);
            handle.handle_control_reply(catalog_update_response(frame.header.corr));
        });
        result.unwrap();
    }

    fn json_body(body: &[u8]) -> serde_json::Value {
        serde_json::from_slice(body).unwrap()
    }

    #[tokio::test]
    async fn role_declarations_update_requires_its_own_advertised_op() {
        for ops in [vec![], vec![MODULE_TO_SUBC_OP_CATALOG_UPDATE]] {
            let (handle, mut rx) = test_module_handle(&ops);
            assert!(matches!(
                handle.update_role_declarations(BTreeMap::new()).await,
                Err(CatalogUpdateError::NotSupported)
            ));
            assert!(matches!(
                rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
    }

    #[tokio::test]
    async fn role_declarations_update_sends_map_and_preserves_refusal() {
        let (handle, mut rx) =
            test_module_handle(&[MODULE_TO_SUBC_OP_CATALOG_UPDATE_ROLE_DECLARATIONS]);
        let initial_roles = vec![test_provider_role(&["original"])];
        handle.shared().lock_inner().current_provides = Some(initial_roles.clone());
        for declarations in [
            json!({"media-provider/v1": {"engines": ["image"]}}),
            json!({}),
        ] {
            let map = serde_json::from_value(declarations.clone()).unwrap();
            let (result, ()) = tokio::join!(handle.update_role_declarations(map), async {
                let frame = rx.recv().await.unwrap();
                assert_eq!(frame.header.ty, FrameType::Request);
                assert_eq!(frame.header.channel, 0);
                assert_eq!(
                    json_body(&frame.body),
                    json!({"op": "catalog.update_role_declarations", "role_declarations": declarations})
                );
                handle.handle_control_reply(control_reply(
                    FrameType::Response,
                    frame.header.corr,
                    serde_json::to_vec(&json!({"op": "catalog.update_role_declarations"})).unwrap(),
                ));
            });
            result.unwrap();
        }
        let (result, ()) = tokio::join!(handle.update_role_declarations(BTreeMap::new()), async {
            let frame = rx.recv().await.unwrap();
            handle.handle_control_reply(control_reply(FrameType::Error, frame.header.corr,
                serde_json::to_vec(&json!({"code": "invalid_role_declarations", "message": "role_declarations key must use capability-name grammar"})).unwrap()));
        });
        let Err(CatalogUpdateError::Rejected(body)) = result else {
            panic!("expected typed refusal")
        };
        assert_eq!(body.code, "invalid_role_declarations");
        assert_eq!(
            body.message,
            "role_declarations key must use capability-name grammar"
        );
        assert_eq!(
            handle.shared().lock_inner().current_provides,
            Some(initial_roles)
        );
    }

    async fn ack_catalog_update(
        handle: &ModuleHandle,
        rx: &mut mpsc::Receiver<Frame>,
        provides: &[ProviderRole],
        ready: Option<bool>,
        capabilities: Option<&CapabilityDeclarations>,
    ) {
        let frame = rx.recv().await.unwrap();
        let mut expected = json!({"op": "catalog.update", "provides": provides});
        if let Some(ready) = ready {
            expected["ready"] = json!(ready);
        }
        if let Some(capabilities) = capabilities {
            expected["capabilities"] = json!(capabilities);
        }
        assert_eq!(json_body(&frame.body), expected);
        let mut wire = format!(
            r#"{{"op":"catalog.update","provides":{}"#,
            serde_json::to_string(provides).unwrap()
        );
        if let Some(capabilities) = capabilities {
            wire.push_str(&format!(
                r#","capabilities":{}"#,
                serde_json::to_string(capabilities).unwrap()
            ));
        }
        if let Some(ready) = ready {
            wire.push_str(&format!(r#","ready":{ready}"#));
        }
        wire.push('}');
        assert_eq!(frame.body, wire.as_bytes());
        assert!(handle.handle_control_reply(catalog_update_response(frame.header.corr)));
    }

    #[tokio::test]
    async fn catalog_update_set_ready_preserves_registered_and_replaced_roles() {
        let (handle, mut rx) = test_module_handle(&[MODULE_TO_SUBC_OP_CATALOG_UPDATE]);
        let initial = vec![test_provider_role(&["initial", "second"])];
        handle.shared().lock_inner().current_provides = Some(initial.clone());
        let (result, ()) = tokio::join!(
            handle.set_ready(true),
            ack_catalog_update(&handle, &mut rx, &initial, Some(true), None)
        );
        result.unwrap();

        let replaced = vec![test_provider_role(&["replacement"])];
        let (result, ()) = tokio::join!(
            handle.catalog_update(replaced.clone()),
            ack_catalog_update(&handle, &mut rx, &replaced, None, None)
        );
        result.unwrap();
        let (result, ()) = tokio::join!(
            handle.set_ready(false),
            ack_catalog_update(&handle, &mut rx, &replaced, Some(false), None)
        );
        result.unwrap();

        let attested = vec![test_provider_role(&["attested"])];
        let capabilities = CapabilityDeclarations {
            provides: vec!["test.capability".into()],
            requires: Vec::new(),
            must_never_reach: Vec::new(),
        };
        let (result, ()) = tokio::join!(
            handle.catalog_update_with_capabilities(attested.clone(), capabilities.clone()),
            ack_catalog_update(&handle, &mut rx, &attested, None, Some(&capabilities))
        );
        result.unwrap();
        let (result, ()) = tokio::join!(
            handle.set_ready(true),
            ack_catalog_update(&handle, &mut rx, &attested, Some(true), None)
        );
        result.unwrap();
    }

    #[tokio::test]
    async fn catalog_update_set_ready_refuses_unknown_or_in_flight_roles() {
        let (handle, mut rx) = test_module_handle(&[MODULE_TO_SUBC_OP_CATALOG_UPDATE]);
        assert!(matches!(
            handle.set_ready(true).await,
            Err(CatalogUpdateError::Protocol(_))
        ));
        assert!(rx.try_recv().is_err());

        let updating = handle.clone();
        let update = tokio::spawn(async move {
            updating
                .catalog_update(vec![test_provider_role(&["new"])])
                .await
        });
        let frame = rx.recv().await.unwrap();
        assert!(matches!(
            handle.set_ready(true).await,
            Err(CatalogUpdateError::Protocol(_))
        ));
        assert!(rx.try_recv().is_err());
        update.abort();
        assert!(update.await.unwrap_err().is_cancelled());
        assert!(!handle.handle_control_reply(catalog_update_response(frame.header.corr)));
        assert!(matches!(
            handle.set_ready(true).await,
            Err(CatalogUpdateError::Protocol(_))
        ));

        let roles = vec![test_provider_role(&["recovered"])];
        let (result, ()) = tokio::join!(
            handle.catalog_update(roles.clone()),
            ack_catalog_update(&handle, &mut rx, &roles, None, None)
        );
        result.unwrap();
        let (result, ()) = tokio::join!(
            handle.set_ready(true),
            ack_catalog_update(&handle, &mut rx, &roles, Some(true), None)
        );
        result.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn catalog_update_set_ready_timeout_does_not_replay_stale_roles() {
        let (handle, mut rx) = test_module_handle(&[MODULE_TO_SUBC_OP_CATALOG_UPDATE]);
        handle.shared().lock_inner().current_provides = Some(vec![test_provider_role(&["old"])]);
        assert!(matches!(
            handle
                .catalog_update(vec![test_provider_role(&["new"])])
                .await,
            Err(CatalogUpdateError::Timeout)
        ));
        let frame = rx.recv().await.unwrap();
        assert!(!handle.handle_control_reply(catalog_update_response(frame.header.corr)));
        assert!(matches!(
            handle.set_ready(true).await,
            Err(CatalogUpdateError::Protocol(_))
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn catalog_update_set_ready_rejection_retains_last_accepted_roles() {
        let (handle, mut rx) = test_module_handle(&[MODULE_TO_SUBC_OP_CATALOG_UPDATE]);
        let initial = vec![test_provider_role(&["kept"])];
        handle.shared().lock_inner().current_provides = Some(initial.clone());
        let (result, ()) = tokio::join!(
            handle.catalog_update(vec![test_provider_role(&["rejected"])]),
            async {
                let frame = rx.recv().await.unwrap();
                handle.handle_control_reply(control_reply(
                    FrameType::Error,
                    frame.header.corr,
                    br#"{"code":"catalog_update_frozen_field","message":"frozen"}"#.to_vec(),
                ));
            }
        );
        assert!(matches!(result, Err(CatalogUpdateError::FrozenField(_))));
        let (result, ()) = tokio::join!(
            handle.set_ready(true),
            ack_catalog_update(&handle, &mut rx, &initial, Some(true), None)
        );
        result.unwrap();
    }

    fn control_reply(ty: FrameType, corr: u64, body: Vec<u8>) -> Frame {
        Frame::build(ty, control_flags(), 0, 0, corr, body).unwrap()
    }

    async fn authorize_for_test(
        handle: &ModuleHandle,
    ) -> Result<RouteAuthorizeResponse, ScopeCallError> {
        handle
            .route_authorize(
                Principal::Direct,
                RouteAuthorizeScope::new(
                    Principal::Reserved {
                        module_id: "owner".into(),
                    },
                    "stored-scope",
                    7,
                ),
                "target".into(),
                RouteAuthorizeExpected::new(
                    subc_protocol::scope::ScopeKind::Head,
                    &subc_protocol::scope::ScopeAttributes::default(),
                ),
            )
            .await
    }

    #[tokio::test]
    async fn route_authorize_requires_advertised_operation() {
        let (tx, mut rx) = mpsc::channel(4);
        let ack = ModuleHelloAckBody {
            resume_token: None,
            negotiated_ver: PROTOCOL_VERSION,
            subc_ops: vec![],
            // A module-provided capability is not the daemon's op advertisement.
            subc_capabilities: vec![subc_protocol::scope::ROUTE_AUTHORIZE_CAPABILITY.into()],
            storage: None,
            machine_id: None,
        };
        let handle = ModuleHandle::new(
            &ack,
            tx,
            1,
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        );
        let result = timeout(Duration::from_millis(100), authorize_for_test(&handle))
            .await
            .expect("an unsupported operation must return without sending or awaiting a reply");
        assert_eq!(
            result,
            Err(ScopeCallError::NotSupported {
                op: subc_protocol::scope::ROUTE_AUTHORIZE_OP,
            })
        );
        assert!(
            rx.try_recv().is_err(),
            "unsupported calls must send nothing"
        );
    }

    #[tokio::test]
    async fn route_authorize_decodes_every_answer_and_permission_refusal() {
        use RouteAuthorizeOutcome::*;
        let (handle, mut rx) = test_module_handle(&[subc_protocol::scope::ROUTE_AUTHORIZE_OP]);
        for (wire, outcome, code) in [
            ("authorized", Authorized, None),
            ("scope_ended", ScopeEnded, Some("scope_not_live")),
            ("indeterminate", Indeterminate, Some("scope_not_synced")),
            ("epoch_changed", EpochChanged, Some("scope_ended")),
            ("claim_changed", ClaimChanged, None),
            (
                "proof_required",
                ProofRequired,
                Some("scope_bind_proof_required"),
            ),
            ("not_authorized", NotAuthorized, Some("scope_not_carrier")),
            ("target_absent", TargetAbsent, None),
        ] {
            let caller = handle.clone();
            let pending = tokio::spawn(async move { authorize_for_test(&caller).await });
            let request = rx.recv().await.unwrap();
            assert_eq!(request.header.ty, FrameType::Request);
            assert_eq!(request.header.channel, 0);
            assert_eq!(request.header.ver, PROTOCOL_VERSION);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
                serde_json::json!({
                    "op": "route.authorize", "principal": {"kind": "direct"},
                    "scope": {"owner": {"kind": "reserved", "module_id": "owner"},
                              "ref": "stored-scope", "epoch": 7},
                    "target": "target", "expected": {"kind": "head"}
                })
            );
            let content_version = (outcome == Authorized).then_some("sha256:content");
            let mut body = serde_json::json!({
                "op": "route.authorize", "outcome": wire, "message": "judgment"
            });
            if let Some(code) = code {
                body["route_open_code"] = code.into();
            }
            if let Some(version) = content_version {
                body["content_version"] = version.into();
            }
            assert!(handle.handle_control_reply(control_reply(
                FrameType::Response,
                request.header.corr,
                serde_json::to_vec(&body).unwrap(),
            )));
            let reply = pending.await.unwrap().unwrap();
            assert_eq!(reply.outcome, outcome);
            assert_eq!(reply.message, "judgment");
            assert_eq!(reply.route_open_code.as_deref(), code);
            assert_eq!(reply.content_version.as_deref(), content_version);
        }

        for (code, message) in [
            ("route_authorize_not_permitted", "not the configured owner"),
            ("not_registered", "connection is not registered"),
            ("unexpected", "a future daemon call refusal"),
        ] {
            let caller = handle.clone();
            let pending = tokio::spawn(async move { authorize_for_test(&caller).await });
            let request = rx.recv().await.unwrap();
            assert!(handle.handle_control_reply(control_reply(
                FrameType::Error,
                request.header.corr,
                serde_json::to_vec(&serde_json::json!({"code": code, "message": message})).unwrap(),
            )));
            assert_eq!(
                pending.await.unwrap(),
                Err(ScopeCallError::Refused {
                    code: code.into(),
                    message: message.into(),
                    detail: None,
                })
            );
        }
    }

    #[tokio::test]
    async fn route_authorize_rejects_malformed_and_unexpected_replies() {
        let (handle, mut rx) = test_module_handle(&[subc_protocol::scope::ROUTE_AUTHORIZE_OP]);
        for (ty, body) in [
            (FrameType::Response, r#"{"op":"catalog.update"}"#),
            (
                FrameType::Response,
                r#"{"op":"route.authorize","outcome":"authorized"}"#,
            ),
            (
                FrameType::Response,
                r#"{"op":"route.authorize","outcome":"future","message":"new"}"#,
            ),
            (FrameType::Error, "not json"),
            (FrameType::Request, "{}"),
        ] {
            let caller = handle.clone();
            let pending = tokio::spawn(async move { authorize_for_test(&caller).await });
            let request = rx.recv().await.unwrap();
            assert!(handle.handle_control_reply(control_reply(
                ty,
                request.header.corr,
                body.as_bytes().to_vec(),
            )));
            assert!(
                matches!(pending.await.unwrap(), Err(ScopeCallError::Protocol(_))),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn scope_served_by_requires_capability_and_decodes_open_replies() {
        let (unsupported, mut rx) = test_module_handle(&[subc_control::SCOPE_SERVED_BY_OP]);
        assert_eq!(
            unsupported
                .scope_served_by("s".into(), 1, "tool".into())
                .await,
            Err(ScopeCallError::NotSupported {
                op: subc_control::SCOPE_SERVED_BY_OP
            })
        );
        assert!(rx.try_recv().is_err());
        let (tx, mut rx) = mpsc::channel(4);
        let ack = ModuleHelloAckBody {
            resume_token: None,
            negotiated_ver: PROTOCOL_VERSION,
            subc_ops: vec![],
            subc_capabilities: vec![subc_protocol::scope::SCOPE_SERVED_BY_CAPABILITY.into()],
            storage: None,
            machine_id: None,
        };
        let handle = ModuleHandle::new(
            &ack,
            tx,
            1,
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        );
        for answer in ["served", "not_served", "unknown", "future"] {
            let caller = handle.clone();
            let pending =
                tokio::spawn(
                    async move { caller.scope_served_by("s".into(), 7, "tool".into()).await },
                );
            let request = rx.recv().await.unwrap();
            let decoded: subc_control::ScopeServedByRequest =
                serde_json::from_slice(&request.body).unwrap();
            assert_eq!(
                (
                    decoded.scope_ref.as_str(),
                    decoded.scope_epoch,
                    decoded.module_id.as_str()
                ),
                ("s", 7, "tool")
            );
            assert!(handle.handle_control_reply(control_reply(FrameType::Response, request.header.corr,
                serde_json::to_vec(&serde_json::json!({"op":"scope.served_by", "answer":answer, "daemon_incarnation":"d"})).unwrap())));
            let reply = pending.await.unwrap().unwrap();
            assert_eq!(reply.daemon_incarnation, "d");
            assert_eq!(serde_json::to_value(reply.answer).unwrap(), answer);
        }
        let caller = handle.clone();
        let pending =
            tokio::spawn(async move { caller.scope_served_by("s".into(), 7, "tool".into()).await });
        let request = rx.recv().await.unwrap();
        assert!(handle.handle_control_reply(control_reply(
            FrameType::Error,
            request.header.corr,
            serde_json::to_vec(&serde_json::json!({"code":"not_registered", "message":"gone"}))
                .unwrap()
        )));
        assert_eq!(
            pending.await.unwrap().unwrap_err().code(),
            Some("not_registered")
        );
    }

    fn owner() -> Principal {
        Principal::Reserved {
            module_id: "owner".to_string(),
        }
    }

    mod scope_watch {
        use super::*;
        include!("module_subscription_tests.rs");
    }

    mod module_restore {
        use super::*;
        include!("module_restore_tests.rs");
    }

    /// Each scope op is gated on its own `subc_ops` entry: a daemon that
    /// lists one but not the other gets only the one it listed, and a gated
    /// call sends nothing.
    #[tokio::test]
    async fn scope_ops_fail_fast_when_hello_ack_does_not_advertise_them() {
        let (handle, mut rx) = test_module_handle(&[]);
        assert_eq!(
            handle.scope_sync(1, Vec::new()).await.unwrap_err(),
            ScopeCallError::NotSupported { op: SCOPE_SYNC_OP }
        );
        assert_eq!(
            handle
                .scope_describe(owner(), "s".to_string())
                .await
                .unwrap_err(),
            ScopeCallError::NotSupported {
                op: SCOPE_DESCRIBE_OP
            }
        );
        assert!(timeout(Duration::from_millis(75), rx.recv()).await.is_err());

        let (describe_only, mut rx) = test_module_handle(&[SCOPE_DESCRIBE_OP]);
        assert_eq!(
            describe_only.scope_sync(1, Vec::new()).await.unwrap_err(),
            ScopeCallError::NotSupported { op: SCOPE_SYNC_OP }
        );
        assert!(timeout(Duration::from_millis(75), rx.recv()).await.is_err());

        let (sync_only, mut rx) = test_module_handle(&[SCOPE_SYNC_OP]);
        assert_eq!(
            sync_only
                .scope_describe(owner(), "s".to_string())
                .await
                .unwrap_err(),
            ScopeCallError::NotSupported {
                op: SCOPE_DESCRIBE_OP
            }
        );
        assert!(timeout(Duration::from_millis(75), rx.recv()).await.is_err());
    }

    #[tokio::test]
    async fn scope_apply_sends_nothing_without_its_own_advertised_op() {
        for ops in [&[][..], &[SCOPE_SYNC_OP, SCOPE_DESCRIBE_OP][..]] {
            let (handle, mut rx) = test_module_handle(ops);
            assert_eq!(
                handle.scope_apply(2, Vec::new(), Vec::new()).await,
                Err(ScopeCallError::NotSupported { op: SCOPE_APPLY_OP })
            );
            assert!(timeout(Duration::from_millis(75), rx.recv()).await.is_err());
        }
    }

    #[tokio::test]
    async fn scope_apply_sends_the_delta_and_preserves_per_entry_outcomes() {
        let (handle, mut rx) = test_module_handle(&[SCOPE_APPLY_OP]);
        let apply = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .scope_apply(
                        2,
                        vec![ScopeRecord::new(
                            "run",
                            1,
                            subc_protocol::scope::ScopeKind::Ephemeral,
                        )
                        .with_expires_at_ms(Some(12345))
                        .with_workdir(Some("/session/folder".into()))
                        .with_project_id(Some("project:1".into()))],
                        vec![ScopeEnd::new("old", 3), ScopeEnd::new("missing", 1)],
                    )
                    .await
            }
        });
        let request = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request.header.ty, FrameType::Request);
        assert_eq!(request.header.channel, 0);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
            serde_json::json!({
                "op": "scope.apply", "generation": 2,
                "upsert": [{"ref": "run", "scope_epoch": 1, "kind": "ephemeral", "expires_at_ms": 12345,
                    "workdir": "/session/folder", "project_id": "project:1"}],
                "end": [{"ref": "old", "scope_epoch": 3}, {"ref": "missing", "scope_epoch": 1}]
            })
        );
        let body = serde_json::to_vec(&serde_json::json!({
            "op": "scope.apply", "generation": 2,
            "results": [{"ref": "run", "scope_epoch": 1, "outcome": "refused", "code": "scope_expired"}],
            "end_results": [
                {"ref": "old", "scope_epoch": 3, "outcome": "ended"},
                {"ref": "missing", "scope_epoch": 1, "outcome": "not_live"}
            ],
            "ended": [{"ref": "old", "scope_epoch": 3}]
        }))
        .unwrap();
        assert!(handle.handle_control_reply(control_reply(
            FrameType::Response,
            request.header.corr,
            body
        )));
        let reply = apply.await.unwrap().unwrap();
        assert_eq!(reply.generation, 2);
        assert_eq!(reply.results.len(), 1);
        assert_eq!(reply.results[0].scope_ref, "run");
        assert_eq!(
            reply.results[0].outcome,
            subc_protocol::scope::ScopeRecordOutcome::Refused
        );
        assert_eq!(reply.results[0].code.as_deref(), Some("scope_expired"));
        assert_eq!(reply.end_results.len(), 2);
        assert_eq!(reply.end_results[0].scope_ref, "old");
        assert_eq!(reply.end_results[0].scope_epoch, 3);
        assert_eq!(
            reply.end_results[0].outcome,
            subc_protocol::scope::ScopeEndOutcome::Ended
        );
        assert_eq!(reply.end_results[1].scope_ref, "missing");
        assert_eq!(
            reply.end_results[1].outcome,
            subc_protocol::scope::ScopeEndOutcome::NotLive
        );
        assert_eq!(reply.ended.len(), 1);
        assert_eq!(reply.ended[0].scope_ref, "old");
        assert_eq!(reply.ended[0].scope_epoch, 3);
    }

    #[tokio::test]
    async fn scope_apply_rejects_a_reply_for_another_op() {
        let (handle, mut rx) = test_module_handle(&[SCOPE_APPLY_OP]);
        let apply = tokio::spawn({
            let handle = handle.clone();
            async move { handle.scope_apply(2, Vec::new(), Vec::new()).await }
        });
        let request = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let body = serde_json::to_vec(&ModuleControlResponseToModule::ScopeSync {
            generation: 2,
            results: Vec::new(),
            ended: Vec::new(),
        })
        .unwrap();
        assert!(handle.handle_control_reply(control_reply(
            FrameType::Response,
            request.header.corr,
            body
        )));
        assert!(matches!(
            apply.await.unwrap(),
            Err(ScopeCallError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn scope_apply_preserves_whole_call_refusal_codes() {
        let (handle, mut rx) = test_module_handle(&[SCOPE_APPLY_OP]);
        for code in [
            subc_protocol::error_codes::SCOPE_SYNC_REQUIRED,
            subc_protocol::error_codes::SCOPE_SYNC_STALE,
            subc_protocol::error_codes::SCOPE_SYNC_NOT_AUTHORITY,
            "not_registered",
        ] {
            let apply = tokio::spawn({
                let handle = handle.clone();
                async move { handle.scope_apply(2, Vec::new(), Vec::new()).await }
            });
            let request = timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let body = serde_json::to_vec(&ErrorBody::new(code, "why")).unwrap();
            assert!(handle.handle_control_reply(control_reply(
                FrameType::Error,
                request.header.corr,
                body
            )));
            let error = apply.await.unwrap().unwrap_err();
            assert_eq!(
                error,
                ScopeCallError::Refused {
                    code: code.to_string(),
                    message: "why".to_string(),
                    detail: None,
                }
            );
            assert_eq!(error.code(), Some(code));
        }
    }

    /// A reply carrying another op's body is not taken as an answer.
    #[tokio::test]
    async fn a_scope_reply_of_another_op_is_a_protocol_error() {
        let (handle, mut rx) = test_module_handle(&[SCOPE_SYNC_OP, SCOPE_DESCRIBE_OP]);
        let sync = tokio::spawn({
            let handle = handle.clone();
            async move { handle.scope_sync(1, Vec::new()).await }
        });
        let request = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let describe_body = serde_json::to_vec(&ModuleControlResponseToModule::ScopeDescribe {
            status: ScopeStatus::NotLive,
            scope_epoch: None,
            daemon_incarnation: "i".to_string(),
            owner_synced: false,
            owner_configured: false,
            scope: None,
        })
        .unwrap();
        assert!(handle.handle_control_reply(control_reply(
            FrameType::Response,
            request.header.corr,
            describe_body
        )));
        assert!(matches!(
            sync.await.unwrap(),
            Err(ScopeCallError::Protocol(_))
        ));

        let describe = tokio::spawn({
            let handle = handle.clone();
            async move { handle.scope_describe(owner(), "s".to_string()).await }
        });
        let request = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let sync_body = serde_json::to_vec(&ModuleControlResponseToModule::ScopeSync {
            generation: 1,
            results: Vec::new(),
            ended: Vec::new(),
        })
        .unwrap();
        assert!(handle.handle_control_reply(control_reply(
            FrameType::Response,
            request.header.corr,
            sync_body
        )));
        assert!(matches!(
            describe.await.unwrap(),
            Err(ScopeCallError::Protocol(_))
        ));
    }

    /// Every Error-frame code reaches the caller as sent, including codes the
    /// reply handling shared with `catalog_update` sorts into its own
    /// `CatalogUpdateError` variants (`not_registered`).
    #[tokio::test]
    async fn a_scope_error_frame_keeps_the_daemons_code_and_message() {
        let (handle, mut rx) = test_module_handle(&[SCOPE_SYNC_OP]);
        for code in [
            subc_protocol::error_codes::SCOPE_SYNC_STALE,
            subc_protocol::error_codes::SCOPE_SYNC_NOT_AUTHORITY,
            "not_registered",
        ] {
            let sync = tokio::spawn({
                let handle = handle.clone();
                async move { handle.scope_sync(1, Vec::new()).await }
            });
            let request = timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let body = serde_json::to_vec(&ErrorBody::new(code, "why")).unwrap();
            assert!(handle.handle_control_reply(control_reply(
                FrameType::Error,
                request.header.corr,
                body
            )));
            let error = sync.await.unwrap().unwrap_err();
            assert_eq!(
                error,
                ScopeCallError::Refused {
                    code: code.to_string(),
                    message: "why".to_string(),
                    detail: None,
                }
            );
            assert_eq!(error.code(), Some(code));
        }
    }

    #[tokio::test]
    async fn scope_sync_preserves_daemon_upgrade_refusal_detail() {
        use subc_protocol::error_codes::MODULE_RELOADING;

        let (handle, mut rx) = test_module_handle(&[SCOPE_SYNC_OP]);
        let upgrade_detail = json!({"reason": "daemon_upgrade"});
        for (code, detail, is_upgrade) in [
            (MODULE_RELOADING, Some(upgrade_detail.clone()), true),
            (MODULE_RELOADING, None, false),
            (
                MODULE_RELOADING,
                Some(json!({"reason": "module_upgrade"})),
                false,
            ),
            ("unexpected", Some(upgrade_detail), false),
        ] {
            let sync = tokio::spawn({
                let handle = handle.clone();
                async move { handle.scope_sync(1, Vec::new()).await }
            });
            let request = timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let mut body = ErrorBody::new(code, "why");
            body.detail = detail.clone();
            assert!(handle.handle_control_reply(control_reply(
                FrameType::Error,
                request.header.corr,
                serde_json::to_vec(&body).unwrap(),
            )));
            let error = sync.await.unwrap().unwrap_err();
            assert_eq!(
                error,
                ScopeCallError::Refused {
                    code: code.into(),
                    message: "why".into(),
                    detail: detail.clone(),
                }
            );
            assert_eq!(error.detail(), detail.as_ref());
            assert_eq!(error.is_daemon_upgrade(), is_upgrade);
        }
    }

    /// A route.bind whose scope stamp carries a field this SDK does not know
    /// (a newer daemon's attribute) must be refused on its own correlation id,
    /// and the module must keep serving: the next control request is answered.
    #[tokio::test]
    async fn an_undecodable_control_request_is_refused_and_the_module_keeps_serving() {
        let (tx, mut rx) = mpsc::channel(4);
        let handler = Arc::new(EchoHandler);
        let dispatcher = RequestDispatcher::new();
        let (module_handle, _unused_rx) = test_module_handle(&[]);
        // A well-formed bind from this SDK's own types, then one scope
        // attribute this SDK does not know, so that is the only defect.
        let mut body: serde_json::Value =
            serde_json::from_slice(&route_bind_frame(9, 1, 41).body).unwrap();
        body["scope"] = serde_json::json!({
            "owner": { "kind": "reserved", "module_id": "prefrontal-core" },
            "ref": "s",
            "scope_epoch": 1,
            "kind": "head",
            "attributes": { "a_field_from_a_newer_daemon": "x" },
            "owner_authorized": true
        });
        let body = serde_json::to_vec(&body).unwrap();
        let bind = Frame::build(FrameType::Request, control_flags(), 0, 0, 41, body).unwrap();

        let kept_serving = handle_frame(
            bind,
            &tx,
            Arc::clone(&handler),
            dispatcher.clone(),
            module_handle.clone(),
        )
        .await
        .expect("an undecodable control request must not end the module");
        assert!(kept_serving);
        let refusal = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refusal.header.ty, FrameType::Error);
        assert_eq!(refusal.header.corr, 41);
        let error: ErrorBody = serde_json::from_slice(&refusal.body).unwrap();
        assert_eq!(error.code, "invalid_request");
        // Prove the refusal is about the unknown attribute, not some other
        // defect in this fixture.
        assert!(
            error.message.contains("a_field_from_a_newer_daemon"),
            "{}",
            error.message
        );

        assert!(
            handle_frame(health_request(42), &tx, handler, dispatcher, module_handle)
                .await
                .unwrap()
        );
        let health = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(health.header.ty, FrameType::Response);
        assert_eq!(health.header.corr, 42);
    }

    #[tokio::test]
    async fn default_health_check_answers_ok() {
        let (tx, mut rx) = mpsc::channel(4);
        let handler = Arc::new(EchoHandler);
        let dispatcher = RequestDispatcher::new();
        let (module_handle, _unused_rx) = test_module_handle(&[]);

        assert!(
            handle_frame(health_request(77), &tx, handler, dispatcher, module_handle)
                .await
                .unwrap()
        );

        let response = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.header.ty, FrameType::Response);
        assert_eq!(response.header.channel, 0);
        assert_eq!(response.header.corr, 77);

        // Assert the PROPERTIES that matter rather than byte-equality with
        // HealthReport::ok(). Comparing against the constructor made this test a
        // restatement of the implementation: it reddened on any change to the
        // default without saying which property had broken.
        let parsed = serde_json::from_slice::<ModuleControlResponse>(&response.body).unwrap();
        let ModuleControlResponse::HealthCheck { status, detail, .. } = parsed else {
            panic!("expected a health.check response");
        };
        // A module that never implemented health is not UNHEALTHY -- the daemon
        // must not escalate on it.
        assert_eq!(status, HealthStatus::Ok);
        // ...but the report must SAY that nobody measured, so an operator can
        // tell it from a real all-clear. Substring rather than exact text: the
        // wording is for humans and nothing parses it.
        assert!(
            detail
                .as_deref()
                .is_some_and(|d| d.contains("no health implementation")),
            "the inherited default must identify itself, got {detail:?}"
        );
    }

    struct DispatchHarness {
        tx: mpsc::Sender<Frame>,
        rx: mpsc::Receiver<Frame>,
        handler: Arc<BlockingHandler>,
        dispatcher: RequestDispatcher,
        module_handle: ModuleHandle,
    }

    impl DispatchHarness {
        fn new(report: HealthReport) -> Self {
            let (tx, rx) = mpsc::channel(HANDLER_TASK_CAPACITY + 4);
            let (module_handle, _unused_rx) = test_module_handle(&[]);
            module_handle
                .install_route(RouteHandle::new(7, 1, 1))
                .unwrap();
            Self {
                tx,
                rx,
                handler: Arc::new(BlockingHandler {
                    entered: Arc::new(AtomicUsize::new(0)),
                    release: Semaphore::new(0),
                    report,
                }),
                dispatcher: RequestDispatcher::new(),
                module_handle,
            }
        }

        async fn request(&self, corr: u64) {
            handle_frame(
                data_request(7, corr),
                &self.tx,
                Arc::clone(&self.handler),
                self.dispatcher.clone(),
                self.module_handle.clone(),
            )
            .await
            .unwrap();
        }

        async fn wait_for_entered(&self, count: usize) {
            timeout(Duration::from_secs(1), async {
                while self.handler.entered.load(Ordering::SeqCst) != count {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("data handlers should acquire the available slots");
        }

        async fn saturate(&self) {
            for corr in 1..=HANDLER_TASK_CAPACITY as u64 {
                self.request(corr).await;
            }
            self.wait_for_entered(HANDLER_TASK_CAPACITY).await;
            self.request(HANDLER_TASK_CAPACITY as u64 + 1).await;
            tokio::task::yield_now().await;
            assert_eq!(self.dispatcher.pools.default.permits.available_permits(), 0);
            assert_eq!(
                self.dispatcher.pools.default.waiting.lock().unwrap().len(),
                1
            );
            assert_eq!(
                self.handler.entered.load(Ordering::SeqCst),
                HANDLER_TASK_CAPACITY
            );
        }

        async fn health_frame(&mut self, corr: u64) -> Frame {
            handle_frame(
                health_request(corr),
                &self.tx,
                Arc::clone(&self.handler),
                self.dispatcher.clone(),
                self.module_handle.clone(),
            )
            .await
            .unwrap();
            let frame = timeout(Duration::from_millis(100), self.rx.recv())
                .await
                .expect("health.check must answer within 100 ms while data slots are busy")
                .unwrap();
            assert_eq!(frame.header.ty, FrameType::Response);
            assert_eq!(frame.header.channel, 0);
            assert_eq!(frame.header.corr, corr);
            frame
        }

        async fn health(&mut self, corr: u64) -> HealthReport {
            serde_json::from_slice::<ModuleControlResponse>(&self.health_frame(corr).await.body)
                .unwrap()
                .health_report()
                .unwrap()
        }

        async fn release(&mut self, count: usize) {
            self.handler.release.add_permits(count);
            for _ in 0..count {
                let frame = timeout(Duration::from_secs(1), self.rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(frame.header.ty, FrameType::StreamEnd);
                assert_eq!(frame.header.channel, 7);
            }
            assert!(self
                .dispatcher
                .pools
                .default
                .waiting
                .lock()
                .unwrap()
                .is_empty());
            assert!(self.dispatcher.in_flight.lock().unwrap().is_empty());
            assert_eq!(
                self.dispatcher.pools.default.permits.available_permits(),
                HANDLER_TASK_CAPACITY
            );
        }
    }

    #[tokio::test]
    async fn health_check_from_legacy_handler_keeps_wire_bytes() {
        let report = HealthReport {
            status: HealthStatus::Degraded,
            detail: Some("queue 3".into()),
            metrics: Some(json!({"queued":3})),
            summary: Some("Replies are slow.".into()),
        };
        let mut harness = DispatchHarness::new(report);
        assert_eq!(
            harness.health_frame(90).await.body,
            br#"{"op":"health.check","status":"degraded","detail":"queue 3","metrics":{"queued":3},"summary":"Replies are slow."}"#
        );
    }

    #[tokio::test(start_paused = true)]
    async fn health_check_sends_health_answer_causes_even_when_saturated() {
        struct AnswerHandler(HealthAnswer);

        #[async_trait]
        impl ModuleHandler for AnswerHandler {
            async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
                HandlerOutcome::Response(body)
            }

            async fn health_answer(&self) -> HealthAnswer {
                self.0.clone()
            }
        }

        let facts =
            json!({"causes":[{"code":"queue_growing","group":"wait","values":{"queued":3}}]});
        let answer =
            HealthAnswer::new(HealthReport::ok().with_summary(Some("Work is queued.".into())))
                .with_causes(Causes::from_object(&facts));
        let mut harness = DispatchHarness::new(HealthReport::ok());
        harness.saturate().await;
        advance(Duration::from_secs(3)).await;
        handle_frame(
            health_request(91),
            &harness.tx,
            Arc::new(AnswerHandler(answer)),
            harness.dispatcher.clone(),
            harness.module_handle.clone(),
        )
        .await
        .unwrap();
        let response = timeout(Duration::from_millis(100), harness.rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.header.ty, FrameType::Response);
        let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(body["status"], "degraded");
        assert_eq!(body["summary"], "Work is queued.");
        assert_eq!(body["causes"], facts["causes"]);
        harness.release(HANDLER_TASK_CAPACITY + 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn health_check_answers_degraded_under_saturation_and_recovers() {
        let own_report = HealthReport {
            status: HealthStatus::Ok,
            detail: Some("module gauges healthy".to_string()),
            metrics: Some(json!({"transforms": 64})),
            summary: None,
        }
        .with_summary(Some("Transforms run normally.".to_string()));
        let mut harness = DispatchHarness::new(own_report.clone());
        harness.saturate().await;
        // A brief burst is not dispatch impairment, even with no slot free.
        assert_eq!(harness.health(899).await, own_report);
        // Advance the real dispatch stamp's monotonic clock, not a test-only
        // health gauge. Keeping handlers blocked proves the transport isolation.
        advance(Duration::from_millis(7300)).await;
        let report = harness.health(900).await;
        assert_eq!(report.status, HealthStatus::Degraded);
        assert_eq!(report.metrics, own_report.metrics);
        // The module's own sentence reaches the reply unchanged.
        assert_eq!(report.summary, own_report.summary);
        assert_eq!(
            report.detail.as_deref(),
            Some("request dispatch saturated: 64/64 in use, oldest waiting 7.3 s; module gauges healthy")
        );

        harness.release(HANDLER_TASK_CAPACITY + 1).await;
        assert_eq!(harness.health(901).await, own_report);
    }

    #[tokio::test(start_paused = true)]
    async fn health_check_adds_busy_summary_when_promoting_under_saturation() {
        let mut harness = DispatchHarness::new(HealthReport {
            status: HealthStatus::Ok,
            detail: None,
            metrics: None,
            summary: None,
        });
        harness.saturate().await;
        advance(Duration::from_millis(7300)).await;

        let report = harness.health(900).await;
        assert_eq!(report.status, HealthStatus::Degraded);
        assert_eq!(
            report.detail.as_deref(),
            Some("request dispatch saturated: 64/64 in use, oldest waiting 7.3 s")
        );
        assert_eq!(
            report.summary.as_deref(),
            Some("Busy: requests are waiting.")
        );
        harness.release(HANDLER_TASK_CAPACITY + 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn health_check_preserves_degraded_summary_under_saturation() {
        for summary in [None, Some("Storage is read-only.")] {
            let mut harness = DispatchHarness::new(HealthReport {
                status: HealthStatus::Degraded,
                detail: Some("module storage is read-only".to_string()),
                metrics: None,
                summary: summary.map(str::to_string),
            });
            harness.saturate().await;
            advance(Duration::from_millis(7300)).await;

            let report = harness.health(900).await;
            assert_eq!(report.status, HealthStatus::Degraded);
            assert_eq!(report.summary.as_deref(), summary);
            assert_eq!(
                report.detail.as_deref(),
                Some("request dispatch saturated: 64/64 in use, oldest waiting 7.3 s; module storage is read-only")
            );
            harness.release(HANDLER_TASK_CAPACITY + 1).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn health_check_preserves_failing_under_saturation() {
        let mut harness = DispatchHarness::new(HealthReport {
            status: HealthStatus::Failing,
            detail: Some("module dispatch heartbeat stale".to_string()),
            metrics: Some(json!({"heartbeat_age_s": 12})),
            summary: None,
        });
        harness.saturate().await;
        advance(Duration::from_millis(7300)).await;
        let report = harness.health(900).await;
        assert_eq!(report.status, HealthStatus::Failing);
        assert_eq!(report.metrics, Some(json!({"heartbeat_age_s": 12})));
        assert!(report.summary.is_none());
        assert_eq!(
            report.detail.as_deref(),
            Some("request dispatch saturated: 64/64 in use, oldest waiting 7.3 s; module dispatch heartbeat stale")
        );
        harness.release(HANDLER_TASK_CAPACITY + 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn health_check_passes_module_report_through_with_free_permits() {
        for status in [
            HealthStatus::Ok,
            HealthStatus::Degraded,
            HealthStatus::Failing,
        ] {
            let own_report = HealthReport {
                status,
                detail: Some("module's own assessment".to_string()),
                metrics: Some(json!({"gauge": 42})),
                summary: None,
            };
            let mut harness = DispatchHarness::new(own_report.clone());
            harness.request(1).await;
            harness.wait_for_entered(1).await;
            advance(Duration::from_millis(7300)).await;
            assert_eq!(harness.health(900).await, own_report);
            harness.release(1).await;
        }
    }

    struct CorrBlockingHandler {
        entered: Arc<Mutex<Vec<u64>>>,
        release_first: Arc<Semaphore>,
    }

    #[async_trait]
    impl ModuleHandler for CorrBlockingHandler {
        async fn handle(&self, ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
            let corr = ctx.corr();
            self.entered.lock().unwrap().push(corr);
            if corr == 1 {
                self.release_first.acquire().await.unwrap().forget();
            }
            HandlerOutcome::Response(Vec::new())
        }
    }

    /// A request cancelled while it waits for a handler slot is answered
    /// `cancelled` at once: it does not wait for a slot to free just to say
    /// so, it never takes one, and its handler never runs.
    #[tokio::test]
    async fn cancelled_capacity_queued_data_request_is_answered_without_waiting_for_a_slot() {
        let (tx, mut rx) = mpsc::channel(4);
        let entered = Arc::new(Mutex::new(Vec::new()));
        let release_first = Arc::new(Semaphore::new(0));
        let handler = Arc::new(CorrBlockingHandler {
            entered: Arc::clone(&entered),
            release_first: Arc::clone(&release_first),
        });
        let dispatcher = RequestDispatcher::with_pools(Arc::new(
            DispatchPools::with_default_limit(1, RequestPools::new()),
        ));
        let (module_handle, _unused_rx) = test_module_handle(&[]);
        module_handle
            .install_route(RouteHandle::new(7, 1, 1))
            .unwrap();

        handle_frame(
            data_request(7, 1),
            &tx,
            Arc::clone(&handler),
            dispatcher.clone(),
            module_handle.clone(),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(1), async {
            while entered.lock().unwrap().as_slice() != [1] {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        handle_frame(
            data_request(7, 2),
            &tx,
            Arc::clone(&handler),
            dispatcher.clone(),
            module_handle.clone(),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(1), async {
            while !dispatcher
                .in_flight
                .lock()
                .unwrap()
                .contains_key(&(7, 1, 2))
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        handle_frame(
            Frame::build(FrameType::Cancel, data_flags(), 7, 1, 2, Vec::new()).unwrap(),
            &tx,
            Arc::clone(&handler),
            dispatcher.clone(),
            module_handle,
        )
        .await
        .unwrap();
        assert!(
            dispatcher
                .in_flight
                .lock()
                .unwrap()
                .get(&(7, 1, 2))
                .unwrap()
                .is_cancelled(),
            "cancel must land while the second request waits for handler capacity"
        );

        // The first request still holds the only slot, so the answer below
        // cannot have come from a slot freeing.
        let cancelled = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("a request cancelled while waiting must be answered without waiting for a slot")
            .unwrap();
        assert_eq!(cancelled.header.ty, FrameType::Error);
        assert_eq!(cancelled.header.channel, 7);
        assert_eq!(cancelled.header.epoch, 1);
        assert_eq!(cancelled.header.corr, 2);
        assert_eq!(
            serde_json::from_slice::<ErrorBody>(&cancelled.body).unwrap(),
            ErrorBody {
                code: "cancelled".to_string(),
                message: "request cancelled".to_string(),
                detail: None,
            }
        );
        timeout(Duration::from_secs(1), async {
            while dispatcher
                .in_flight
                .lock()
                .unwrap()
                .contains_key(&(7, 1, 2))
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(dispatcher.pools.default.permits.available_permits(), 0);
        assert!(dispatcher.pools.default.waiting.lock().unwrap().is_empty());
        assert_eq!(*entered.lock().unwrap(), vec![1]);

        release_first.add_permits(1);
        let response = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.header.ty, FrameType::Response);
        assert_eq!(response.header.corr, 1);
        timeout(Duration::from_secs(1), async {
            while !dispatcher.in_flight.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*entered.lock().unwrap(), vec![1]);
        assert_eq!(dispatcher.pools.default.permits.available_permits(), 1);
        assert!(timeout(Duration::from_millis(50), rx.recv()).await.is_err());
    }

    #[tokio::test]
    async fn cancelled_terminal_is_not_sent_after_route_teardown() {
        let (tx, mut rx) = mpsc::channel(1);
        let (module_handle, _unused_rx) = test_module_handle(&[]);
        let handle = RouteHandle::new(7, 1, 1);
        module_handle.install_route(handle).unwrap();
        let ctx = RequestCtx {
            handle,
            corr: 2,
            ver: PROTOCOL_VERSION,
            egress: tx,
            module_handle: module_handle.clone(),
            cancelled: CancellationToken::new(),
            binary_reply: Arc::new(AtomicBool::new(false)),
            request_flags: Flags::new(false, Priority::Interactive, false),
            request_body: Arc::from([]),
            open: Arc::new(tokio::sync::Mutex::new(true)),
        };
        assert!(module_handle.remove_route(handle).unwrap());

        let result = send_handler_outcome(
            &ctx,
            HandlerOutcome::Error {
                code: "cancelled".to_string(),
                message: "request cancelled".to_string(),
            },
        )
        .await;

        assert!(matches!(
            result,
            Err(SubcModuleError::StaleRouteHandle(stale)) if stale == handle
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn push_rides_the_call_correlation_until_the_terminal_frame() {
        let (tx, mut rx) = mpsc::channel(4);
        let (module_handle, _unused_rx) = test_module_handle(&[]);
        let handle = RouteHandle::new(7, 1, 1);
        module_handle.install_route(handle).unwrap();
        let ctx = RequestCtx {
            handle,
            corr: 9,
            ver: PROTOCOL_VERSION,
            egress: tx,
            module_handle: module_handle.clone(),
            cancelled: CancellationToken::new(),
            binary_reply: Arc::new(AtomicBool::new(false)),
            request_flags: Flags::new(false, Priority::Interactive, false),
            request_body: Arc::from([]),
            open: Arc::new(tokio::sync::Mutex::new(true)),
        };
        // A keepalive loop usually runs on its own task with a clone.
        let keepalive = ctx.clone();

        keepalive
            .push(br#"{"kind":"keepalive"}"#.to_vec())
            .await
            .unwrap();
        let push = rx.try_recv().unwrap();
        assert_eq!(push.header.ty, FrameType::Push);
        assert_eq!(
            (push.header.channel, push.header.epoch, push.header.corr),
            (7, 1, 9)
        );
        assert_eq!(push.body, br#"{"kind":"keepalive"}"#);

        send_handler_outcome(&ctx, HandlerOutcome::Response(b"{}".to_vec()))
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap().header.ty, FrameType::Response);

        assert!(matches!(
            keepalive.push(b"{}".to_vec()).await,
            Err(SubcModuleError::RequestEnded)
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn push_is_refused_once_the_request_is_cancelled() {
        let (tx, mut rx) = mpsc::channel(4);
        let (module_handle, _unused_rx) = test_module_handle(&[]);
        let handle = RouteHandle::new(7, 1, 1);
        module_handle.install_route(handle).unwrap();
        let cancelled = CancellationToken::new();
        let ctx = RequestCtx {
            handle,
            corr: 9,
            ver: PROTOCOL_VERSION,
            egress: tx,
            module_handle,
            cancelled: cancelled.clone(),
            binary_reply: Arc::new(AtomicBool::new(false)),
            request_flags: Flags::new(false, Priority::Interactive, false),
            request_body: Arc::from([]),
            open: Arc::new(tokio::sync::Mutex::new(true)),
        };
        cancelled.cancel();

        assert!(matches!(
            ctx.push(b"{}".to_vec()).await,
            Err(SubcModuleError::RequestEnded)
        ));
        assert!(rx.try_recv().is_err());
    }

    struct CountingHandler {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModuleHandler for CountingHandler {
        async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            HandlerOutcome::Response(Vec::new())
        }
    }

    #[tokio::test]
    async fn endpoint_validation_drops_stale_request_before_handler_dispatch() {
        let (tx, mut rx) = mpsc::channel(4);
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(CountingHandler {
            calls: Arc::clone(&calls),
        });
        let dispatcher = RequestDispatcher::new();
        let (module_handle, _unused_rx) = test_module_handle(&[]);
        module_handle
            .install_route(RouteHandle::new(7, 2, 1))
            .unwrap();
        let stale = Frame::build(FrameType::Request, data_flags(), 7, 1, 55, Vec::new()).unwrap();

        assert!(
            handle_frame(stale, &tx, handler, dispatcher, module_handle.clone())
                .await
                .unwrap()
        );
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(module_handle.dropped_route_frames(), 1);
        assert!(rx.try_recv().is_err());
    }

    struct BindOrderingHandler {
        module_handle: ModuleHandle,
        bind_emit_rejected: Arc<AtomicUsize>,
        bound: Arc<AtomicUsize>,
        cleanup: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModuleHandler for BindOrderingHandler {
        async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
            HandlerOutcome::Response(Vec::new())
        }

        async fn on_bind(&self, req: &RouteBindRequest) -> BindDecision {
            if matches!(
                self.module_handle
                    .push(&req.handle, b"too-early".to_vec(), None)
                    .await,
                Err(SubcModuleError::StaleRouteHandle(_))
            ) {
                self.bind_emit_rejected.fetch_add(1, Ordering::SeqCst);
            }
            BindDecision::accept()
        }

        async fn on_bound(&self, handle: &RouteHandle) {
            self.bound.fetch_add(1, Ordering::SeqCst);
            self.module_handle
                .push(handle, b"bound".to_vec(), Some(AdmissionClass::Expedite))
                .await
                .unwrap();
        }

        async fn on_route_gone(&self, _handle: &RouteHandle) {
            self.cleanup.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn route_bind_frame(channel: u16, epoch: u32, corr: u64) -> Frame {
        let body = serde_json::to_vec(&ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch,
            target: RouteTarget::ToolProvider {
                module_id: "provider".to_string(),
            },
            identity: BindIdentity::new("test".to_string(), "bind".to_string()),
            principal: None,
            consumer_capabilities: None,
            role_versions: None,
            admission_facts: None,
            scope: None,
            call_mode: None,
        })
        .unwrap();
        Frame::build(FrameType::Request, control_flags(), 0, 0, corr, body).unwrap()
    }

    #[tokio::test]
    async fn on_bound_runs_only_after_ack_queue_and_handle_install() {
        let (module_handle, mut rx) = test_module_handle(&[]);
        let tx = module_handle.shared().lock_inner().writer.clone().unwrap();
        let bind_emit_rejected = Arc::new(AtomicUsize::new(0));
        let bound = Arc::new(AtomicUsize::new(0));
        let cleanup = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(BindOrderingHandler {
            module_handle: module_handle.clone(),
            bind_emit_rejected: Arc::clone(&bind_emit_rejected),
            bound: Arc::clone(&bound),
            cleanup: Arc::clone(&cleanup),
        });

        assert!(handle_frame(
            route_bind_frame(8, 4, 90),
            &tx,
            handler,
            RequestDispatcher::new(),
            module_handle.clone(),
        )
        .await
        .unwrap());
        assert_eq!(bind_emit_rejected.load(Ordering::SeqCst), 1);
        assert_eq!(bound.load(Ordering::SeqCst), 1);
        assert_eq!(cleanup.load(Ordering::SeqCst), 0);

        let ack = rx.recv().await.unwrap();
        let push = rx.recv().await.unwrap();
        assert_eq!(ack.header.ty, FrameType::Response);
        assert_eq!(ack.header.channel, 0);
        assert_eq!(push.header.ty, FrameType::Push);
        assert_eq!((push.header.channel, push.header.epoch), (8, 4));
        assert_eq!(
            push.header.flags.admission_class(),
            Some(AdmissionClass::Expedite)
        );

        let captured = RouteHandle::new(8, 4, 1);
        assert!(module_handle.remove_route(captured).unwrap());
        let stale = module_handle
            .push(&captured, Vec::new(), None)
            .await
            .unwrap_err();
        assert!(matches!(stale, SubcModuleError::StaleRouteHandle(_)));
        assert!(rx.try_recv().is_err());
    }

    struct RejectingHandler {
        bound: Arc<AtomicUsize>,
        cleanup: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModuleHandler for RejectingHandler {
        async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
            HandlerOutcome::Response(Vec::new())
        }

        async fn on_bind(&self, _req: &RouteBindRequest) -> BindDecision {
            BindDecision::reject("no", "rejected")
        }

        async fn on_bound(&self, _handle: &RouteHandle) {
            self.bound.fetch_add(1, Ordering::SeqCst);
        }

        async fn on_route_gone(&self, _handle: &RouteHandle) {
            self.cleanup.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn rejected_bind_cleans_up_without_installing_or_calling_on_bound() {
        let (module_handle, mut rx) = test_module_handle(&[]);
        let tx = module_handle.shared().lock_inner().writer.clone().unwrap();
        let bound = Arc::new(AtomicUsize::new(0));
        let cleanup = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(RejectingHandler {
            bound: Arc::clone(&bound),
            cleanup: Arc::clone(&cleanup),
        });
        handle_frame(
            route_bind_frame(6, 3, 91),
            &tx,
            handler,
            RequestDispatcher::new(),
            module_handle.clone(),
        )
        .await
        .unwrap();
        let refusal = rx.recv().await.unwrap();
        assert_eq!(refusal.header.ty, FrameType::Error);
        // A plain rejection keeps its detail-free bytes.
        assert_eq!(refusal.body, br#"{"code":"no","message":"rejected"}"#);
        assert_eq!(bound.load(Ordering::SeqCst), 0);
        assert_eq!(cleanup.load(Ordering::SeqCst), 1);
        assert!(matches!(
            module_handle.validate_route(RouteHandle::new(6, 3, 1)),
            Err(SubcModuleError::StaleRouteHandle(_))
        ));
    }

    struct BusyHandler;

    #[async_trait]
    impl ModuleHandler for BusyHandler {
        async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
            HandlerOutcome::Response(Vec::new())
        }

        async fn on_bind(&self, _req: &RouteBindRequest) -> BindDecision {
            BindDecision::reject_with_detail(
                "bind_busy",
                "a read is still running on this root",
                serde_json::json!({"reason": "reader", "retry_after_ms": 2000}),
            )
        }
    }

    #[tokio::test]
    async fn rejected_bind_carries_its_detail_to_the_daemon() {
        let (module_handle, mut rx) = test_module_handle(&[]);
        let tx = module_handle.shared().lock_inner().writer.clone().unwrap();
        handle_frame(
            route_bind_frame(6, 3, 92),
            &tx,
            Arc::new(BusyHandler),
            RequestDispatcher::new(),
            module_handle.clone(),
        )
        .await
        .unwrap();
        let refusal = rx.recv().await.unwrap();
        assert_eq!(refusal.header.ty, FrameType::Error);
        let body: ErrorBody = serde_json::from_slice(&refusal.body).unwrap();
        assert_eq!(body.code, "bind_busy");
        assert_eq!(
            body.detail,
            Some(serde_json::json!({"reason": "reader", "retry_after_ms": 2000}))
        );
    }

    struct RebindCountingHandler {
        bound: Arc<AtomicUsize>,
        cleanup: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModuleHandler for RebindCountingHandler {
        async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
            HandlerOutcome::Response(Vec::new())
        }

        async fn on_bound(&self, _handle: &RouteHandle) {
            self.bound.fetch_add(1, Ordering::SeqCst);
        }

        async fn on_route_gone(&self, _handle: &RouteHandle) {
            self.cleanup.fetch_add(1, Ordering::SeqCst);
        }
    }

    // Wire spec 3.3.0: a bind on an installed channel with a strictly higher epoch
    // replaces the stale install (the daemon freed that binding; its route-gone
    // GOODBYE is best-effort and can be dropped), firing the replaced install's
    // route-gone teardown. Equal-or-lower epoch is a protocol violation: rejected,
    // installed route untouched.
    #[tokio::test]
    async fn rebind_on_installed_channel_replaces_on_higher_epoch_only() {
        let (module_handle, mut rx) = test_module_handle(&[]);
        let tx = module_handle.shared().lock_inner().writer.clone().unwrap();
        let bound = Arc::new(AtomicUsize::new(0));
        let cleanup = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(RebindCountingHandler {
            bound: Arc::clone(&bound),
            cleanup: Arc::clone(&cleanup),
        });

        // Install epoch 4 on channel 8.
        handle_frame(
            route_bind_frame(8, 4, 90),
            &tx,
            Arc::clone(&handler),
            RequestDispatcher::new(),
            module_handle.clone(),
        )
        .await
        .unwrap();
        assert_eq!(rx.recv().await.unwrap().header.ty, FrameType::Response);
        assert_eq!(
            (bound.load(Ordering::SeqCst), cleanup.load(Ordering::SeqCst)),
            (1, 0)
        );

        // Same epoch: rejected, install untouched, no teardown fired.
        handle_frame(
            route_bind_frame(8, 4, 91),
            &tx,
            Arc::clone(&handler),
            RequestDispatcher::new(),
            module_handle.clone(),
        )
        .await
        .unwrap();
        let reject = rx.recv().await.unwrap();
        assert_eq!(reject.header.ty, FrameType::Error);
        assert_eq!(
            (bound.load(Ordering::SeqCst), cleanup.load(Ordering::SeqCst)),
            (1, 0)
        );
        module_handle
            .validate_route(RouteHandle::new(8, 4, 1))
            .expect("epoch-4 install must survive the rejected rebind");

        // Lower epoch: same rejection shape.
        handle_frame(
            route_bind_frame(8, 3, 92),
            &tx,
            Arc::clone(&handler),
            RequestDispatcher::new(),
            module_handle.clone(),
        )
        .await
        .unwrap();
        assert_eq!(rx.recv().await.unwrap().header.ty, FrameType::Error);
        assert_eq!(
            (bound.load(Ordering::SeqCst), cleanup.load(Ordering::SeqCst)),
            (1, 0)
        );

        // Strictly higher epoch: implicit replace — stale install torn down
        // (route-gone fired exactly once), new epoch installed and bound.
        handle_frame(
            route_bind_frame(8, 5, 93),
            &tx,
            Arc::clone(&handler),
            RequestDispatcher::new(),
            module_handle.clone(),
        )
        .await
        .unwrap();
        assert_eq!(rx.recv().await.unwrap().header.ty, FrameType::Response);
        assert_eq!(
            (bound.load(Ordering::SeqCst), cleanup.load(Ordering::SeqCst)),
            (2, 1)
        );
        assert!(matches!(
            module_handle.validate_route(RouteHandle::new(8, 4, 1)),
            Err(SubcModuleError::StaleRouteHandle(_))
        ));
        module_handle
            .validate_route(RouteHandle::new(8, 5, 1))
            .expect("epoch-5 install must be live after implicit replace");
    }

    #[tokio::test]
    async fn module_control_corr_is_monotonic_and_exhausts_without_wrap() {
        let (module_handle, _rx) = test_module_handle(&[MODULE_TO_SUBC_OP_CATALOG_UPDATE]);
        let shared = module_handle.shared();
        let mut inner = shared.lock_inner();
        inner.next_corr = Some(u64::MAX);
        assert_eq!(next_module_control_corr(&mut inner), Some(u64::MAX));
        assert_eq!(next_module_control_corr(&mut inner), None);
    }
}

/// How a served module ends when its connection closes, driven against a stand-in
/// daemon on a framed in-memory connection with the real writer task and drain.
#[cfg(test)]
mod module_close_tests {
    use std::time::Instant;

    use tokio::{io::DuplexStream, sync::Notify};

    use super::stand_in::{serve_against_stand_in_with_ops, Served};
    use super::*;

    /// How the test handler treats the one request it is given.
    #[derive(Clone, Copy)]
    enum Hold {
        /// Hold the request open until it is cancelled, then answer.
        UntilCancelled,
        /// Hold the request open forever, whatever happens.
        IgnoringCancellation,
    }

    struct HoldingHandler {
        hold: Hold,
        entered: Arc<Notify>,
        token: Arc<Mutex<Option<CancellationToken>>>,
    }

    #[async_trait]
    impl ModuleHandler for HoldingHandler {
        async fn handle(&self, ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
            *self.token.lock().unwrap() = Some(ctx.cancellation_token());
            self.entered.notify_one();
            match self.hold {
                Hold::UntilCancelled => {
                    ctx.cancelled().await;
                    HandlerOutcome::Error {
                        code: "cancelled".to_string(),
                        message: "request cancelled".to_string(),
                    }
                }
                Hold::IgnoringCancellation => std::future::pending().await,
            }
        }
    }

    /// Serve `handler` on the shared stand-in and hand its framed connection to the test.
    async fn serve_against_stand_in<H: ModuleHandler>(handler: H) -> Served {
        serve_against_stand_in_with_ops(|_| handler, &[]).await
    }

    async fn send(daemon: &mut DuplexStream, frame: Frame) {
        write_frame(daemon, &frame).await.unwrap();
        daemon.flush().await.unwrap();
    }

    /// Bind route 7/1 and send one data request on it, returning once the
    /// handler holds it.
    async fn hold_one_request(served: &mut Served, entered: &Notify) {
        let bind = serde_json::to_vec(&ModuleControlRequest::RouteBind {
            route_channel: 7,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: "close-test".to_string(),
            },
            identity: BindIdentity::new("test".to_string(), "close".to_string()),
            principal: None,
            consumer_capabilities: None,
            role_versions: None,
            admission_facts: None,
            scope: None,
            call_mode: None,
        })
        .unwrap();
        send(
            &mut served.daemon,
            Frame::build(FrameType::Request, control_flags(), 0, 0, 2, bind).unwrap(),
        )
        .await;
        loop {
            let frame = read_frame(&mut served.daemon).await.unwrap().unwrap();
            if frame.header.channel == 0 && frame.header.corr == 2 {
                assert_eq!(
                    frame.header.ty,
                    FrameType::Response,
                    "route.bind must be acked"
                );
                break;
            }
        }
        send(
            &mut served.daemon,
            Frame::build(FrameType::Request, data_flags(), 7, 1, 10, b"hold".to_vec()).unwrap(),
        )
        .await;
        timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("the handler must receive the request");
    }

    fn goodbye() -> Frame {
        Frame::build(FrameType::Goodbye, control_flags(), 0, 0, 0, Vec::new()).unwrap()
    }

    fn holding(
        hold: Hold,
    ) -> (
        HoldingHandler,
        Arc<Notify>,
        Arc<Mutex<Option<CancellationToken>>>,
    ) {
        let entered = Arc::new(Notify::new());
        let token = Arc::new(Mutex::new(None));
        let handler = HoldingHandler {
            hold,
            entered: Arc::clone(&entered),
            token: Arc::clone(&token),
        };
        (handler, entered, token)
    }

    #[tokio::test]
    async fn goodbye_cancels_an_open_request_and_the_serve_future_completes() {
        let (handler, entered, token) = holding(Hold::UntilCancelled);
        let mut served = serve_against_stand_in(handler).await;
        hold_one_request(&mut served, &entered).await;

        let started = Instant::now();
        send(&mut served.daemon, goodbye()).await;
        let result = timeout(Duration::from_secs(5), &mut served.serve)
            .await
            .expect("a held request must not keep the serve future alive after GOODBYE");
        result.unwrap().unwrap();
        assert!(
            token.lock().unwrap().as_ref().unwrap().is_cancelled(),
            "GOODBYE must cancel the request's token"
        );
        // Well inside the writer's drain limit: the handler answered its
        // cancellation, so nothing had to be aborted.
        assert!(
            started.elapsed() < DEFAULT_WRITER_DRAIN_TIMEOUT,
            "closing took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_handler_ignoring_cancellation_cannot_keep_the_serve_future_alive() {
        let (handler, entered, _token) = holding(Hold::IgnoringCancellation);
        let mut served = serve_against_stand_in(handler).await;
        hold_one_request(&mut served, &entered).await;

        let started = Instant::now();
        send(&mut served.daemon, goodbye()).await;
        let result = timeout(
            DEFAULT_WRITER_DRAIN_TIMEOUT + Duration::from_secs(3),
            &mut served.serve,
        )
        .await
        .expect("the writer drain must be bounded");
        result.unwrap().unwrap();
        assert!(started.elapsed() >= DEFAULT_WRITER_DRAIN_TIMEOUT);
    }

    #[tokio::test]
    async fn closed_resolves_after_goodbye() {
        let served = serve_against_stand_in(EchoHandler).await;
        let mut served = served;
        assert!(!served.handle.is_closed());
        let closed = served.handle.closed();
        send(&mut served.daemon, goodbye()).await;
        timeout(Duration::from_secs(2), closed)
            .await
            .expect("closed() must resolve after GOODBYE");
        assert!(served.handle.is_closed());
    }

    #[tokio::test]
    async fn closed_resolves_after_eof() {
        let Served {
            daemon,
            handle,
            serve: _serve,
        } = serve_against_stand_in(EchoHandler).await;
        assert!(!handle.is_closed());
        drop(daemon);
        timeout(Duration::from_secs(2), handle.closed())
            .await
            .expect("closed() must resolve after EOF");
        assert!(handle.is_closed());
    }

    struct EchoHandler;

    #[async_trait]
    impl ModuleHandler for EchoHandler {
        async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
            HandlerOutcome::Response(body)
        }
    }

    /// Records every `on_connection_end` call, so a test can assert both the
    /// cause and that it was reported exactly once.
    #[derive(Clone, Default)]
    struct EndRecorder(Arc<Mutex<Vec<ConnectionEnd>>>);

    #[async_trait]
    impl ModuleHandler for EndRecorder {
        async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
            HandlerOutcome::Response(body)
        }
        async fn on_connection_end(&self, end: ConnectionEnd) {
            self.0.lock().unwrap().push(end);
        }
    }

    async fn reported_end(recorder: &EndRecorder, served: &mut Served) -> Vec<ConnectionEnd> {
        timeout(Duration::from_secs(5), &mut served.serve)
            .await
            .expect("serving must end")
            .unwrap()
            .unwrap();
        recorder.0.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn a_daemon_goodbye_is_reported_as_goodbye() {
        let recorder = EndRecorder::default();
        let mut served = serve_against_stand_in(recorder.clone()).await;
        send(&mut served.daemon, goodbye()).await;
        assert_eq!(
            reported_end(&recorder, &mut served).await,
            vec![ConnectionEnd::Goodbye]
        );
    }

    #[tokio::test]
    async fn a_daemon_closing_without_goodbye_is_reported_as_eof() {
        let recorder = EndRecorder::default();
        let mut served = serve_against_stand_in(recorder.clone()).await;
        served.daemon.shutdown().await.unwrap();
        assert_eq!(
            reported_end(&recorder, &mut served).await,
            vec![ConnectionEnd::Eof]
        );
    }

    /// What a drain-recording handler saw, in the order it saw it.
    #[derive(Debug, Clone, PartialEq)]
    enum Seen {
        Draining(RouteCloseReason, SystemTime),
        End(ConnectionEnd),
    }

    /// Records drain notices and the connection end. With `park` set, the
    /// drain hook never returns after recording, to stand for a slow hook.
    #[derive(Clone, Default)]
    struct DrainRecorder {
        seen: Arc<Mutex<Vec<Seen>>>,
        park: bool,
    }

    #[async_trait]
    impl ModuleHandler for DrainRecorder {
        async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
            HandlerOutcome::Response(body)
        }
        async fn on_draining(&self, reason: RouteCloseReason, deadline: SystemTime) {
            self.seen
                .lock()
                .unwrap()
                .push(Seen::Draining(reason, deadline));
            if self.park {
                std::future::pending::<()>().await;
            }
        }
        async fn on_connection_end(&self, end: ConnectionEnd) {
            self.seen.lock().unwrap().push(Seen::End(end));
        }
    }

    fn control_push(body: &[u8]) -> Frame {
        Frame::build(FrameType::Push, control_flags(), 0, 0, 0, body.to_vec()).unwrap()
    }

    fn draining_push(reason: subc_protocol::RouteCloseReason, deadline_ms: u64) -> Frame {
        control_push(
            &serde_json::to_vec(&ModuleControlCommand::Draining {
                reason,
                deadline_ms,
            })
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn accepting_drain_notice_exposes_the_marker_only_on_that_notice() {
        struct Recorder(Arc<Mutex<Vec<bool>>>);

        #[async_trait]
        impl ModuleHandler for Recorder {
            async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
                HandlerOutcome::Response(body)
            }

            async fn on_draining_notice(&self, notice: DrainNotice) {
                self.0.lock().unwrap().push(notice.accepting);
            }
        }

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let mut served = serve_against_stand_in(Recorder(recorded.clone())).await;
        send(&mut served.daemon, control_push(br#"{"op":"module.draining","reason":"restart","deadline_ms":1000,"accepting":true}"#)).await;
        ping_is_answered(&mut served, 90).await;
        send(
            &mut served.daemon,
            draining_push(subc_protocol::RouteCloseReason::Restart, 1000),
        )
        .await;
        send(&mut served.daemon, goodbye()).await;
        timeout(Duration::from_secs(5), &mut served.serve)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(*recorded.lock().unwrap(), [true, false]);
    }

    /// Send a channel-0 PING and require the PONG, proving the frame reader
    /// is still serving.
    async fn ping_is_answered(served: &mut Served, corr: u64) {
        send(
            &mut served.daemon,
            Frame::build(FrameType::Ping, control_flags(), 0, 0, corr, Vec::new()).unwrap(),
        )
        .await;
        let pong = timeout(Duration::from_secs(2), read_frame(&mut served.daemon))
            .await
            .expect("the module must answer PING")
            .unwrap()
            .expect("the module must not close the connection");
        assert_eq!(pong.header.ty, FrameType::Pong);
        assert_eq!(pong.header.corr, corr);
    }

    /// The daemon sends `module.draining` and, once the drain settles, GOODBYE;
    /// with nothing to wait for, both can land in one read. The hook runs on its
    /// own task, and must still be called before the GOODBYE is acted on.
    #[tokio::test]
    async fn a_drain_notice_calls_on_draining_before_the_goodbye_that_follows_it() {
        let recorder = DrainRecorder::default();
        let mut served = serve_against_stand_in(recorder.clone()).await;
        // Any fixed value works; this one (2100-01-01T00:00:00Z) is far enough
        // ahead to be plainly a future deadline.
        let deadline_ms = 4_102_444_800_000;
        write_frame(
            &mut served.daemon,
            &draining_push(subc_protocol::RouteCloseReason::Restart, deadline_ms),
        )
        .await
        .unwrap();
        write_frame(&mut served.daemon, &goodbye()).await.unwrap();
        served.daemon.flush().await.unwrap();

        timeout(Duration::from_secs(5), &mut served.serve)
            .await
            .expect("serving must end after GOODBYE")
            .unwrap()
            .unwrap();
        assert_eq!(
            *recorder.seen.lock().unwrap(),
            vec![
                Seen::Draining(
                    RouteCloseReason::Restart,
                    UNIX_EPOCH + Duration::from_millis(deadline_ms)
                ),
                Seen::End(ConnectionEnd::Goodbye),
            ]
        );
    }

    /// A drain lasts until the daemon's deadline, and the daemon keeps pinging
    /// through it; a hook still busy must not stop the module answering.
    #[tokio::test]
    async fn a_drain_hook_that_never_returns_does_not_stop_the_frame_reader() {
        let recorder = DrainRecorder {
            park: true,
            ..DrainRecorder::default()
        };
        let mut served = serve_against_stand_in(recorder.clone()).await;
        send(
            &mut served.daemon,
            draining_push(subc_protocol::RouteCloseReason::Reload, 1),
        )
        .await;
        ping_is_answered(&mut served, 41).await;
        assert!(matches!(
            recorder.seen.lock().unwrap().as_slice(),
            [Seen::Draining(RouteCloseReason::Reload, _)]
        ));

        send(&mut served.daemon, goodbye()).await;
        timeout(Duration::from_secs(5), &mut served.serve)
            .await
            .expect("a parked drain hook must not keep the serve future alive")
            .unwrap()
            .unwrap();
    }

    /// A channel-0 push this SDK cannot decode (a newer daemon's command, or a
    /// malformed body) is ignored: no hook is called and the connection keeps
    /// serving.
    #[tokio::test]
    async fn an_undecodable_channel_zero_push_is_ignored_and_the_connection_stays_up() {
        let recorder = DrainRecorder::default();
        let mut served = serve_against_stand_in(recorder.clone()).await;
        send(
            &mut served.daemon,
            control_push(br#"{"op":"module.some_future_command","x":1}"#),
        )
        .await;
        send(&mut served.daemon, control_push(b"not json")).await;
        send(
            &mut served.daemon,
            control_push(br#"{"op":"module.draining","reason":"restart"}"#),
        )
        .await;
        ping_is_answered(&mut served, 42).await;
        assert!(!served.handle.is_closed());
        assert!(!served.serve.is_finished());
        assert!(recorder.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn presence_result_reaches_the_handler_without_stalling_or_ending_the_connection() {
        struct Handler(mpsc::UnboundedSender<PresenceResult>);

        #[async_trait]
        impl ModuleHandler for Handler {
            async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
                HandlerOutcome::Response(body)
            }

            async fn presence_result(&self, result: PresenceResult) {
                let slow = result.request_id == "slow";
                self.0.send(result).unwrap();
                if slow {
                    std::future::pending::<()>().await;
                } else {
                    panic!("presence result handler panicked");
                }
            }
        }

        let (seen, mut results) = mpsc::unbounded_channel();
        let mut served = serve_against_stand_in(Handler(seen)).await;
        for id in ["slow", "panics"] {
            let body = format!(
                r#"{{"op":"presence.result","request_id":"{id}","device":"0123456789abcdef0123456789abcdef","counted":true,"future_member":0}}"#
            );
            send(&mut served.daemon, control_push(body.as_bytes())).await;
            let result = timeout(Duration::from_secs(2), results.recv())
                .await
                .expect("the module must receive the verdict")
                .unwrap();
            assert_eq!(result.request_id, id);
            assert!(result.counted);
            ping_is_answered(&mut served, 43).await;
        }
        send(&mut served.daemon, goodbye()).await;
        timeout(Duration::from_secs(5), &mut served.serve)
            .await
            .expect("the verdict handler must not hold the connection open")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn approver_changed_reaches_the_handler_without_stalling_the_connection() {
        use subc_protocol::approver::ChangedPush;

        struct Handler(mpsc::UnboundedSender<ChangedPush>);

        #[async_trait]
        impl ModuleHandler for Handler {
            async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
                HandlerOutcome::Response(body)
            }

            async fn approver_changed(&self, changed: ChangedPush) {
                self.0.send(changed).unwrap();
                std::future::pending::<()>().await;
            }
        }

        let (seen, mut changes) = mpsc::unbounded_channel();
        let mut served = serve_against_stand_in(Handler(seen)).await;
        send(
            &mut served.daemon,
            control_push(br#"{"op":"approver.changed","revision":"r1","future_member":0}"#),
        )
        .await;
        let changed = timeout(Duration::from_secs(2), changes.recv())
            .await
            .expect("the module must receive the change notice")
            .unwrap();
        assert_eq!(changed.revision, "r1");
        ping_is_answered(&mut served, 43).await;
    }

    #[tokio::test]
    async fn a_module_closing_its_own_connection_is_reported_as_closed() {
        let recorder = EndRecorder::default();
        let mut served = serve_against_stand_in(recorder.clone()).await;
        served.handle.close_connection();
        assert_eq!(
            reported_end(&recorder, &mut served).await,
            vec![ConnectionEnd::Closed]
        );
    }
}

#[cfg(test)]
mod operator_confirm_tests;

#[cfg(test)]
mod binary_reply_tests;

#[cfg(test)]
mod serve_lifecycle_tests;

#[cfg(test)]
mod request_pool_tests;

#[cfg(test)]
mod detailed_error_body_tests {
    use serde_json::json;

    use subc_protocol::ErrorBody;

    /// The wire bytes a detail-carrying module error serializes to are pinned
    /// here because subc-mcp and route consumers parse them; the shape predates
    /// ErrorBody.detail and must not drift now that ErrorBody subsumes it.
    #[test]
    fn detailed_error_body_keeps_code_message_and_detail() {
        let body = ErrorBody::new("bad_request", "invalid envelope")
            .with_detail(json!({"reason": "missing_server"}));

        assert_eq!(
            serde_json::to_value(body).unwrap(),
            json!({
                "code": "bad_request",
                "message": "invalid envelope",
                "detail": {"reason": "missing_server"},
            })
        );
    }

    /// A detail-less body serializes byte-identically to the pre-detail wire:
    /// deserializing the old two-field shape and re-serializing adds nothing.
    #[test]
    fn detail_less_error_body_is_byte_identical_to_the_pre_detail_wire() {
        let old_wire = r#"{"code":"cancelled","message":"caller cancelled"}"#;
        let parsed: ErrorBody = serde_json::from_str(old_wire).unwrap();
        assert_eq!(parsed.detail, None);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), old_wire);
    }
}

// A reserved module may scrub its launch nonce before it opens a daemon
// connection. The retained copy exists only for encoding that module's HELLO.
static RETAINED_LAUNCH_NONCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Retain a reserved module's launch nonce for its HELLO after the module has
/// scrubbed the nonce from the process environment.
pub fn retain_launch_nonce_for_hello(launch_nonce: String) -> Result<(), String> {
    RETAINED_LAUNCH_NONCE
        .set(launch_nonce)
        .map_err(|_| "launch nonce was already retained for this process".to_string())
}

fn retained_launch_nonce() -> Option<String> {
    RETAINED_LAUNCH_NONCE.get().cloned()
}

/// The cached launch-nonce source (`fd`, `pipe` or `env`), or `None` when no
/// nonce is available. The SDK records this in the registration message's
/// `manifest.provenance.launch_nonce_source`; the daemon stores that declaration
/// for `ck provenance` to display. A module constructing that record can use:
/// `.with_launch_nonce_source(subc_client_rs::launch_nonce_source())`.
pub fn launch_nonce_source() -> Option<LaunchNonceSource> {
    launch_nonce()
        .ok()
        .flatten()
        .map(|nonce| LaunchNonceSource::from_wire_name(nonce.source().as_str()))
}

/// Fill in `launch_nonce_source` on a module's declared provenance, so
/// `ck provenance` can tell a module reading the pipe from one still reading
/// the environment variable. Only when the module declared provenance and left the field
/// unset. A registration channel supplies authority without sending a nonce,
/// but an unstamped launch may still supply a legacy nonce whose source is
/// diagnostic. Otherwise the nonce HELLO carries must be the one the accessor
/// read: a module-retained nonce may have come from somewhere else.
fn stamp_launch_nonce_source(manifest: &mut ModuleManifest, sent: Option<&str>) {
    let Some(provenance) = manifest.provenance.as_mut() else {
        return;
    };
    if provenance.launch_nonce_source.is_some() {
        return;
    }
    if let Ok(Some(nonce)) = launch_nonce() {
        // A re-export may send the owner's legacy nonce, but cannot claim the
        // launched module's nonce provenance.
        let launched = registration::is_launched_module(&manifest.module_id).unwrap_or(false);
        if launched && (registration::supervised() || sent == Some(nonce.value())) {
            provenance.launch_nonce_source =
                Some(LaunchNonceSource::from_wire_name(nonce.source().as_str()));
        }
    }
}

#[cfg(test)]
mod checked_increment_tests {
    use super::checked_increment;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn returns_the_previous_value_and_stops_at_the_maximum() {
        let counter = AtomicU64::new(7);
        assert_eq!(checked_increment(&counter), Some(7));
        assert_eq!(counter.load(Ordering::Relaxed), 8);

        let full = AtomicU64::new(u64::MAX);
        assert_eq!(checked_increment(&full), None);
        assert_eq!(
            full.load(Ordering::Relaxed),
            u64::MAX,
            "an exhausted counter is left unchanged"
        );
    }
}
