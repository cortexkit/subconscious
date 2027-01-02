use subc_control::config::{ConfigControlRequest, ConfigControlResponse};
use subc_protocol::config::{
    ConfigDeclareReply, ConfigDeclareRequest, ConfigGetReply, ConfigGetRequest,
    ConfigReviewRequest, ConfigView, ConfigViewProblem, ConfigViewProblems,
};

use subc_protocol::consent::ConsentDecision;

use super::*;
mod admission;
mod callers;
mod daemon_readers;
pub(super) use daemon_readers::preview_approved_daemon;
mod delivery_worker;
mod edit_note;
mod fleet;
mod one_card;
mod pending_settings;
mod phone;
mod plan_names;
mod project_carry;
mod project_settings;
pub(crate) mod project_work;
use project_work::ModuleProjectWork;
mod recovery;
mod route_policy;
mod settings;
mod waiting_modules;
mod widening;

/// Settings reads and user-layer edit plans are served together.
pub(super) const CONFIG_SETTINGS_SURFACE_ENABLED: bool = true;

/// Bound each immutable module review so an unanswered request cannot approve a plan.
const CONFIG_REVIEW_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound the entire config.plan request, leaving time to return the refusal
/// before ck's 30-second response deadline.
const CONFIG_PLAN_TIMEOUT: Duration = Duration::from_secs(25);

/// After a phone answer, lock waits and freshness work have thirty seconds to
/// reach durable publication. Publication already started returns its real result.
const CONFIG_APPROVAL_COMMIT_TIMEOUT: Duration = Duration::from_secs(30);
use crate::config_gate::runtime::DeclinedCard;
use crate::config_gate::{
    ApplyChallenge, ApplyPresence, ApplyReply, ApprovalChallenge, ApprovalFacts, ApprovalReply,
    GateError, PlanKind, PresenceDecision,
};
use crate::operator_confirm::AnyDeviceContext;

type LevelReviewCache = std::collections::BTreeMap<(String, Option<String>), CachedConfigReview>;

struct CachedConfigReview {
    reviewer: crate::registry::ConnectionId,
    request: Vec<u8>,
    reply: Vec<u8>,
}

pub(super) fn is_config_op(op: &str) -> bool {
    matches!(
        op,
        "config.status"
            | "config.modules"
            | "config.schema"
            | "config.show"
            | "config.fleet_status"
            | "config.fleet_renew"
            | "config.watch"
            | "config.safety_levels"
            | "config.safety_question"
            | "config.safety_asked"
            | "config.plan"
            | "config.plan_level"
            | "config.plan_level_all"
            | "config.plan_get"
            | "config.plan_discard"
            | "config.revert"
            | "config.apply"
            | "config.stamp"
            | "config.unstamp"
            | "config.history"
            | "config.rollback"
            | "config.place_program"
            | "config.program_check"
            | "config.plan_program"
    )
}

/// Whether `op` answers with a plan to review. Such a request asks modules for
/// their review first, and that can take long.
pub(crate) fn is_config_plan_op(op: &str) -> bool {
    matches!(
        op,
        "config.plan"
            | "config.plan_program"
            | "config.plan_level"
            | "config.plan_level_all"
            | "config.stamp"
            | "config.unstamp"
            | "config.rollback"
    )
}

pub(super) fn module_config_op(op: &str) -> Option<&'static str> {
    match op {
        "config.declare" => Some("config.declare"),
        "config.get" => Some("config.get"),
        "config.applied" => Some("config.applied"),
        _ => None,
    }
}

/// The requests that change nothing and ask nobody. A module may send them on the
/// channel it registers on; it could read the same on a connection that it opens.
fn reads_settings(request: &ConfigControlRequest) -> bool {
    matches!(
        request,
        ConfigControlRequest::Status {}
            | ConfigControlRequest::Modules {}
            | ConfigControlRequest::Schema { .. }
            | ConfigControlRequest::Show { .. }
            | ConfigControlRequest::Watch { .. }
            | ConfigControlRequest::SafetyLevels { .. }
    )
}

#[derive(Clone)]
struct ModuleConfigLog {
    op: &'static str,
    module_id: String,
    connection_id: ConnectionId,
    correlation_id: u64,
    scope: Option<String>,
    started: Instant,
    recorded: bool,
}

impl ModuleConfigLog {
    fn refused(&mut self, code: &str, message: &str) {
        self.refused_view(code, message, None);
    }

    fn refused_view(&mut self, code: &str, message: &str, problem: Option<&ConfigViewProblem>) {
        if code != "anchor_pending" {
            warn!(
                target: "control",
                op = self.op,
                module_id = self.module_id.as_str(),
                code,
                scope = (self.op == "config.get").then(|| self.scope_name()),
                project_id = self.scope.as_deref(),
                pointer = problem.and_then(|problem| problem.pointer.as_deref()),
                rule = problem.and_then(|problem| problem.rule.as_deref()),
                message = (self.op == "config.applied").then_some(tracing::field::debug(message)),
                connection_id = self.connection_id.get(),
                "module config op refused"
            );
        }
        self.outcome(code, None);
    }

    fn scope_name(&self) -> &'static str {
        if self.scope.is_some() {
            "project"
        } else {
            "user"
        }
    }

    fn declare_problem(&self, problem: &ConfigViewProblem) {
        warn!(
            target: "control",
            op = self.op,
            module_id = self.module_id.as_str(),
            scope = problem.scope.as_str(),
            project_id = problem.project_id.as_deref(),
            pointer = problem.pointer.as_deref(),
            rule = problem.rule.as_deref(),
            code = problem.code.as_str(),
            "module settings declaration found a view problem"
        );
    }

    fn outcome(&mut self, result: &str, view: Option<&ConfigView>) {
        if !matches!(self.op, "config.declare" | "config.get") {
            return;
        }
        self.recorded = true;
        info!(
            target: "control",
            op = self.op,
            module_id = self.module_id.as_str(),
            connection_id = self.connection_id.get(),
            correlation_id = self.correlation_id,
            scope = self.scope.as_deref().unwrap_or("user"),
            elapsed_ms = self.started.elapsed().as_millis() as u64,
            result,
            generation = view.map(|view| view.generation),
            status = view.map(|view| view.status.as_str()),
            "module config op completed"
        );
    }

    fn declaration_admitted(&mut self, active: bool) {
        self.recorded = true;
        info!(
            target: "control",
            op = self.op,
            module_id = self.module_id.as_str(),
            active,
            connection_id = self.connection_id.get(),
            correlation_id = self.correlation_id,
            scope = "user",
            elapsed_ms = self.started.elapsed().as_millis() as u64,
            result = "delivered",
            "module settings declaration admitted"
        );
    }

    async fn wait_for_owner<T>(&self, work: impl std::future::Future<Output = T>) -> T {
        let mut work = std::pin::pin!(work);
        match tokio::time::timeout(Duration::from_secs(2), &mut work).await {
            Ok(output) => output,
            Err(_) => {
                info!(
                    target: "control",
                    op = self.op,
                    module_id = self.module_id.as_str(),
                    connection_id = self.connection_id.get(),
                    correlation_id = self.correlation_id,
                    scope = self.scope.as_deref().unwrap_or("user"),
                    elapsed_ms = self.started.elapsed().as_millis() as u64,
                    "module config get still waiting on blocking owner work"
                );
                work.await
            }
        }
    }
}

struct ModuleConfigReplyTarget {
    module: String,
    active: bool,
    runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
    gate: Arc<tokio::sync::Mutex<()>>,
}

type ModuleConfigReply = (serde_json::Value, Option<ConfigGetReply>);

fn encode_module_get(reply: ConfigGetReply) -> Result<ModuleConfigReply, GateError> {
    let response = serde_json::to_value(&reply)
        .map_err(|_| GateError::new("config_unavailable", "could not encode config view"))?;
    Ok((response, Some(reply)))
}

fn encode_module_declare(problems: ConfigViewProblems, log: &ModuleConfigLog) -> ModuleConfigReply {
    for problem in &problems.view_problems {
        log.declare_problem(problem);
    }
    let mut reply = ConfigDeclareReply::new();
    reply.problems = problems;
    (
        serde_json::to_value(reply).expect("declare reply is JSON"),
        None,
    )
}

impl PrivilegedRequest for ConfigControlRequest {
    fn privileged_operation(&self) -> Option<PrivilegedOperation<'_>> {
        // The config gate binds trusted review and presence to its digest. The
        // generic operator prompt would run twice, and its log/shortcut modes
        // cannot substitute for config approval.
        match self {
            Self::Status {} => None,
            Self::Plan { .. } => None,
            Self::Apply { .. } => None,
            Self::Stamp {} => None,
            Self::Unstamp {} => None,
            Self::History {} => None,
            Self::Rollback { .. } => None,
            Self::PlaceProgram { .. } => None,
            _ => None,
        }
    }
}

/// Report a change that running modules don't have yet like one that the running
/// service doesn't have yet: `ck stack restart` helps in both cases.
fn with_module_restarts(
    applied: Result<ConfigControlResponse, GateError>,
    waits_for_starts: bool,
) -> Result<ConfigControlResponse, GateError> {
    applied.map(|applied| match applied {
        ConfigControlResponse::Applied {
            generation,
            restart_required,
        } => ConfigControlResponse::Applied {
            generation,
            restart_required: restart_required || waits_for_starts,
        },
        other => other,
    })
}

impl ControlHandler {
    fn settings_platform(&self) -> &'static str {
        #[cfg(test)]
        if let Some(platform) = self.settings_test_platform {
            return platform;
        }
        std::env::consts::OS
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn with_config_os_prompt_policy_for_tests(self) -> Self {
        if let Some(owner) = self.config_runtime.as_ref() {
            owner.set_os_prompt_policy_for_tests();
            // A test stands in for the person who answers the prompt, but its
            // own process hangs under a build server and not a terminal.
            owner.set_caller_is_a_modules_for_tests(false);
        }
        self
    }
    fn config_delivery_target_current(
        &self,
        module: &str,
        connection: ConnectionId,
        active: bool,
        correlation: u64,
    ) -> Result<bool, RouterError> {
        if active {
            Ok(self
                .registry
                .get_module(module)
                .map_err(|error| RouterError::backend(0, correlation, error.to_string()))?
                .is_some_and(|target| target.connection_id == connection)
                && self
                    .forwarding
                    .active_module_endpoint(module)
                    .map_err(RouterError::Forwarding)?
                    .is_some_and(|target| target.connection_id == connection))
        } else {
            Ok(self
                .registry
                .get_candidate(module)
                .map_err(|error| RouterError::backend(0, correlation, error.to_string()))?
                .is_some_and(|target| target.connection_id == connection))
        }
    }

    pub(crate) fn defers_config_approval(&self, frame: &Frame) -> bool {
        frame.header.channel == 0
            && frame.header.ty == FrameType::Request
            && matches!(
                serde_json::from_slice::<ConfigControlRequest>(&frame.body),
                Ok(ConfigControlRequest::Apply { .. })
            )
    }

    pub(crate) fn reserve_config_approval(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
    ) -> std::result::Result<Option<crate::config_gate::runtime::ApprovalRequestGuard>, GateError>
    {
        if self.defers_config_approval(frame) {
            if let Some(owner) = &self.config_runtime {
                return owner
                    .reserve_approval_request(ctx.connection_id, frame.header.corr)
                    .map(Some);
            }
        }
        Ok(None)
    }

    pub(super) fn cancel_config_approval(&self, caller: ConnectionId, correlation: u64) -> bool {
        use crate::config_gate::runtime::CancelApprovalRequest;
        let Some(owner) = &self.config_runtime else {
            return false;
        };
        match owner.cancel_approval_request_outcome(caller, correlation) {
            CancelApprovalRequest::Unknown => false,
            CancelApprovalRequest::Withdrawn | CancelApprovalRequest::AlreadyReported => true,
            CancelApprovalRequest::TooLate => {
                if let Some(activity) = &self.activity {
                    activity.config_cancel_too_late(caller, correlation);
                }
                true
            }
        }
    }

    pub(super) async fn handle_module_config_request(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        op: &'static str,
        project_work: Option<&mut ModuleProjectWork>,
    ) -> Result<Vec<Frame>, RouterError> {
        let started = Instant::now();
        let get =
            (op == "config.get").then(|| serde_json::from_slice::<ConfigGetRequest>(&frame.body));
        let mut log = ModuleConfigLog {
            op,
            module_id: "unknown".into(),
            connection_id: ctx.connection_id,
            correlation_id: frame.header.corr,
            scope: get
                .as_ref()
                .and_then(|request| request.as_ref().ok())
                .and_then(|request| request.project_id.clone()),
            started,
            recorded: false,
        };
        let result = self
            .handle_module_config_request_inner(ctx, frame, get, &mut log, project_work)
            .await;
        if result.is_err() && !log.recorded {
            log.outcome("backend_error", None);
        }
        result
    }

    async fn handle_module_config_request_inner(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        get: Option<serde_json::Result<ConfigGetRequest>>,
        log: &mut ModuleConfigLog,
        project_work: Option<&mut ModuleProjectWork>,
    ) -> Result<Vec<Frame>, RouterError> {
        let op = log.op;
        let Some(runtime) = self.config_runtime.clone() else {
            log.refused("config_gate_inactive", "no config store configured");
            return Ok(vec![control_error_frame(
                &frame,
                "config_gate_inactive",
                "no config store configured",
            )?]);
        };
        let registration = self
            .registry
            .get_module_by_connection(ctx.connection_id)
            .map_err(|error| RouterError::backend(0, frame.header.corr, error.to_string()))?;
        let Some(registration) = registration else {
            log.refused(
                "not_registered",
                "module config operations require a registered connection",
            );
            return Ok(vec![control_error_frame(
                &frame,
                "not_registered",
                "module config operations require a registered connection",
            )?]);
        };
        let module = registration.manifest.module_id.clone();
        log.module_id.clone_from(&module);
        let gate = runtime
            .module_gate(&module)
            .map_err(|e| RouterError::backend(0, frame.header.corr, e.to_string()))?;
        let mut module_guard = Some(gate.clone().lock_owned().await);
        let active = self
            .registry
            .get_module(&module)
            .map_err(|error| RouterError::backend(0, frame.header.corr, error.to_string()))?
            .is_some_and(|r| r.connection_id == ctx.connection_id)
            && self
                .forwarding
                .active_module_endpoint(&module)
                .map_err(RouterError::Forwarding)?
                .is_some_and(|target| target.connection_id == ctx.connection_id);
        let candidate = self
            .registry
            .get_candidate(&module)
            .map_err(|error| RouterError::backend(0, frame.header.corr, error.to_string()))?
            .is_some_and(|r| r.connection_id == ctx.connection_id);
        if !active && !candidate {
            log.refused(
                "not_delivery_target",
                "connection is no longer the active or candidate delivery target",
            );
            return Ok(vec![control_error_frame(
                &frame,
                "not_delivery_target",
                "connection is no longer the active or candidate delivery target",
            )?]);
        }
        let body = frame.body.clone();
        let connection = ctx.connection_id;
        let target = ModuleConfigReplyTarget {
            runtime: runtime.clone(),
            gate,
            module: module.clone(),
            active,
        };
        let mut prepared = None;
        if let Some(Ok(request)) = get.as_ref().filter(|request| {
            runtime.project_settings_enabled()
                && request
                    .as_ref()
                    .is_ok_and(|request| request.project_id.is_some())
        }) {
            let request = request.clone();
            let module_id = module.clone();
            match log
                .wait_for_owner(runtime.on_blocking(move |owner| {
                    owner.prepare_unstamped_project_get(connection, module_id, request)
                }))
                .await
            {
                Ok(Some(read)) => {
                    if let Some(work) = project_work {
                        let Some(slot) = work.try_reserve(self, ctx, &module) else {
                            let error =
                                GateError::new("config_busy", "live project config queue is full");
                            log.refused(&error.code, &error.detail);
                            // If the connection's outbound queue is full, close the
                            // connection instead of blocking its reader on this refusal.
                            let refusal =
                                self.config_request_error_frame(&frame, op, true, error)?;
                            if let Err(error) = ctx.egress.try_send(refusal) {
                                ctx.egress.terminate_ingress();
                                self.forwarding.request_connection_close(
                                    connection,
                                    CloseReason::new("config_reply_unavailable", error.to_string()),
                                );
                            }
                            return Ok(vec![]);
                        };
                        drop(module_guard.take());
                        let control = self.clone();
                        let task_ctx = ctx.clone();
                        let mut log = log.clone();
                        let registration = slot.registration.clone();
                        slot.send(ctx, frame.header.corr, async move {
                            let ctx = task_ctx;
                            if !control.config_delivery_target_current(
                                &module,
                                connection,
                                active,
                                frame.header.corr,
                            )? {
                                return Ok(vec![]);
                            }
                            let result = runtime
                                .read_unstamped_project(read, Some(registration))
                                .await
                                .and_then(encode_module_get);
                            let guard = if result.is_ok() {
                                Some(target.gate.clone().lock_owned().await)
                            } else {
                                None
                            };
                            control
                                .finish_module_config_reply(
                                    &ctx, frame, target, result, &mut log, guard,
                                )
                                .await
                        });
                        return Ok(vec![]);
                    }
                    prepared = Some(read);
                }
                Ok(None) => {}
                Err(error) => {
                    return self
                        .finish_module_config_reply(
                            ctx,
                            frame,
                            target,
                            Err(error),
                            log,
                            module_guard,
                        )
                        .await
                }
            }
        }
        let result = match op {
            "config.declare" => {
                let declaration =
                    serde_json::from_slice::<ConfigDeclareRequest>(&body).map_err(|_| {
                        GateError::new("invalid_control_body", "malformed config.declare request")
                    });
                match declaration {
                    Ok(declaration) => {
                        let proposal = declaration.clone();
                        let declared_module = module.clone();
                        let admitted =
                            config_work(runtime.clone(), ConfigWake::None, move |owner| {
                                owner.declare(connection, &declared_module, proposal, active)
                            })
                            .await;
                        match admitted {
                            Ok(()) => {
                                // The local commit is complete before later frames can be read.
                                drop(module_guard.take());
                                let (problems, scan) = runtime
                                    .declared_view_problems_local(module.clone(), declaration)
                                    .await;
                                match (scan, project_work) {
                                    (Some(scan), Some(work)) => {
                                        if let Some(slot) = work.try_reserve(self, ctx, &module) {
                                            let control = self.clone();
                                            let task_ctx = ctx.clone();
                                            let mut log = log.clone();
                                            let registration = slot.registration.clone();
                                            slot.send(ctx, frame.header.corr, async move {
                                                let ctx = task_ctx;
                                                let problems = runtime
                                                    .scan_declared_view_problems(
                                                        &module,
                                                        problems,
                                                        scan,
                                                        Some(registration),
                                                    )
                                                    .await;
                                                let result = encode_module_declare(problems, &log);
                                                control
                                                    .finish_module_config_reply(
                                                        &ctx,
                                                        frame,
                                                        target,
                                                        Ok(result),
                                                        &mut log,
                                                        None,
                                                    )
                                                    .await
                                            });
                                            return Ok(vec![]);
                                        }
                                        // The declaration already succeeded; the local diagnostics
                                        // carry project_scan_incomplete until a scan can run.
                                        Ok(encode_module_declare(problems, log))
                                    }
                                    (Some(scan), None) => {
                                        let problems = runtime
                                            .scan_declared_view_problems(
                                                &module, problems, scan, None,
                                            )
                                            .await;
                                        Ok(encode_module_declare(problems, log))
                                    }
                                    (None, _) => Ok(encode_module_declare(problems, log)),
                                }
                            }
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                }
            }
            "config.get" => {
                match get {
                    Some(Ok(request)) => {
                        let module_id = module.clone();
                        let get = async {
                            if let Some(read) = prepared {
                                // Embedded callers have no connection worker. Even there,
                                // never hold the module gate while reading a project root.
                                drop(module_guard.take());
                                let reply = runtime.read_unstamped_project(read, None).await?;
                                module_guard = Some(target.gate.clone().lock_owned().await);
                                return Ok(reply);
                            }
                            log.wait_for_owner(config_work(
                                runtime.clone(),
                                ConfigWake::None,
                                move |owner| {
                                    owner.module_get_for_rpc(connection, &module_id, request)
                                },
                            ))
                            .await
                        };
                        get.await.and_then(encode_module_get)
                    }
                    _ => Err(GateError::new(
                        "invalid_control_body",
                        "malformed config.get request",
                    )),
                }
            }
            "config.applied" => {
                match serde_json::from_slice::<subc_protocol::config::ConfigAppliedRequest>(&body) {
                    Ok(request) => {
                        config_work(runtime.clone(), ConfigWake::Delivery, move |owner| {
                            owner.module_applied(connection, &module, request)?;
                            Ok((serde_json::json!({"op":"config.applied"}), None))
                        })
                        .await
                    }
                    Err(_) => Err(GateError::new(
                        "invalid_control_body",
                        "malformed config.applied request",
                    )),
                }
            }
            _ => Err(GateError::new(
                "invalid_control_body",
                "unsupported module configuration operation",
            )),
        };
        self.finish_module_config_reply(ctx, frame, target, result, log, module_guard)
            .await
    }

    async fn finish_module_config_reply(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        target: ModuleConfigReplyTarget,
        result: Result<ModuleConfigReply, GateError>,
        log: &mut ModuleConfigLog,
        mut module_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<Vec<Frame>, RouterError> {
        let ModuleConfigReplyTarget {
            runtime,
            gate,
            module,
            active,
        } = target;
        let connection = ctx.connection_id;
        let op = log.op;
        match result {
            Ok((response, delivered_view)) => {
                let response =
                    control_response_body_frame(&frame, &response, "module config response")?;
                if let Some(view) = delivered_view {
                    use crate::config_gate::runtime::delivery::CONFIG_LIVE_ACK_TIMEOUT;
                    let project = view
                        .pending
                        .as_ref()
                        .or(view.active.as_ref())
                        .and_then(|view| view.project_id.clone());
                    let selected = view
                        .pending
                        .as_ref()
                        .or(view
                            .active
                            .as_ref()
                            .filter(|_| view.declaration_pending.is_some()))
                        .and_then(|view| view.attempt.map(|attempt| (view.generation, attempt)));
                    let writing_project = project.clone();
                    let window = log
                        .wait_for_owner(runtime.on_blocking(move |owner| {
                            if active {
                                if let Some((generation, attempt)) = selected {
                                    owner.delivery_write_started_for(
                                        connection,
                                        writing_project.as_deref(),
                                        generation,
                                        attempt,
                                        tokio::time::Instant::now(),
                                    )?;
                                }
                            }
                            owner.delivery_window_for(connection, writing_project.as_deref())
                        }))
                        .await
                        .map_err(|error| {
                            RouterError::backend(0, frame.header.corr, error.to_string())
                        })?;
                    let write_deadline = window
                        .filter(|window| selected == Some((window.generation, window.attempt)))
                        .and_then(|window| window.deadline)
                        .map_or(
                            tokio::time::Instant::now() + CONFIG_LIVE_ACK_TIMEOUT,
                            |deadline| {
                                deadline.min(tokio::time::Instant::now() + CONFIG_LIVE_ACK_TIMEOUT)
                            },
                        );
                    if view.active.as_ref().is_some_and(|view| {
                        view.project_id.is_some()
                            && view.status == subc_protocol::config::ConfigStatus::Unstamped
                    }) && !self.config_delivery_target_current(
                        &module,
                        connection,
                        active,
                        frame.header.corr,
                    )? {
                        log.outcome("not_delivery_target", None);
                        return Ok(vec![]);
                    }
                    drop(module_guard.take());
                    let flushed =
                        tokio::time::timeout_at(write_deadline, ctx.egress.send_flushed(response))
                            .await;
                    let flushed_at = tokio::time::Instant::now();
                    match &flushed {
                        Ok(Ok(())) => {
                            log.outcome("delivered", view.pending.as_ref().or(view.active.as_ref()))
                        }
                        Ok(Err(_)) => log.outcome("flush_failed", None),
                        Err(_) => log.outcome("flush_timed_out", None),
                    }
                    let _gate = gate.lock().await;
                    let current_project = project.clone();
                    let current_window = runtime
                        .on_blocking(move |owner| {
                            owner.delivery_window_for(connection, current_project.as_deref())
                        })
                        .await
                        .ok()
                        .flatten();
                    // A slow writer may finish after cutover or supersession.
                    // Its receipt must not advance the replacement's attempt.
                    if !self.config_delivery_target_current(
                        &module,
                        connection,
                        active,
                        frame.header.corr,
                    )? || selected.is_some_and(|selected| {
                        current_window
                            .is_none_or(|window| selected != (window.generation, window.attempt))
                    }) {
                        return Ok(vec![]);
                    }
                    match flushed {
                        Ok(Ok(())) => {}
                        failed => {
                            if active {
                                if let Some((generation, attempt)) = selected {
                                    let module = module.clone();
                                    let _ = config_work(
                                        runtime.clone(),
                                        ConfigWake::Delivery,
                                        move |owner| {
                                            owner.delivery_timeout_for(
                                                connection, &module, project, generation, attempt,
                                            )
                                        },
                                    )
                                    .await;
                                }
                            }
                            return match failed {
                                Ok(Err(error)) => Err(error),
                                _ => Ok(vec![]),
                            };
                        }
                    }
                    let delivered_module = module.clone();
                    let delivered = config_work(runtime.clone(), ConfigWake::None, move |owner| {
                        owner.module_view_delivered(
                            connection,
                            &delivered_module,
                            &view,
                            flushed_at,
                            active,
                        )
                    })
                    .await;
                    if let Err(error) = delivered {
                        if matches!(
                            error.code.as_str(),
                            "delivery_superseded" | "not_delivery_target"
                        ) {
                            return Ok(vec![]);
                        }
                        if error.code == "delivery_expired" {
                            if active {
                                if let Some((generation, attempt)) = selected {
                                    let _ = config_work(
                                        runtime.clone(),
                                        ConfigWake::Delivery,
                                        move |owner| {
                                            owner.delivery_timeout_for(
                                                connection, &module, project, generation, attempt,
                                            )
                                        },
                                    )
                                    .await;
                                }
                            }
                        } else {
                            return Err(RouterError::backend(
                                0,
                                frame.header.corr,
                                error.to_string(),
                            ));
                        }
                    }
                    Ok(vec![])
                } else {
                    if op == "config.declare" {
                        log.declaration_admitted(active);
                    }
                    Ok(vec![response])
                }
            }
            Err(error) => {
                if error.code == "anchor_pending" {
                    let _ = config_work(runtime.clone(), ConfigWake::Delivery, move |owner| {
                        owner.anchor_pending_served(connection)
                    })
                    .await;
                }
                let problem = (op == "config.get").then(|| error.view_problem(log.scope.clone()));
                log.refused_view(&error.code, &error.detail, problem.as_ref());
                Ok(vec![
                    self.config_request_error_frame(&frame, op, true, error)?
                ])
            }
        }
    }
    pub(super) fn capabilities_with_settings(&self) -> Vec<String> {
        let mut capabilities = self.subc_capabilities.to_vec();
        if CONFIG_SETTINGS_SURFACE_ENABLED {
            if let Some(owner) = &self.config_runtime {
                capabilities.push(subc_control::config::CONFIG_SETTINGS_CAPABILITY.to_owned());
                capabilities
                    .push(subc_protocol::fleet_settings::FLEET_SETTING_LIST_CAPABILITY.to_owned());
                if owner.project_settings_enabled() {
                    capabilities
                        .push(subc_control::config::CONFIG_SETTINGS_PROJECTS_CAPABILITY.to_owned());
                }
            }
        }
        capabilities
    }

    pub fn with_config_runtime(
        mut self,
        runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
    ) -> Self {
        self.supervisor.install_binding_retirement(&runtime);
        self.forwarding
            .operator_confirms()
            .attach_approver_store(&runtime);
        let _ = runtime.set_activity(self.activity.clone());
        runtime.install_module_route_authority(Arc::new(route_policy::ModuleRouteAuthority(
            self.clone(),
            Arc::downgrade(&runtime),
        )));
        runtime.install_mark_publisher(Arc::new(caller_attestation::ControlMarkPublisher(
            self.clone(),
        )));
        self.config_runtime = Some(runtime);
        if let Ok(path) = self.consent_path() {
            self.updates.use_consent_record(path);
        }
        self
    }

    /// Only bootstrap's explicit store-root path advertises configuration authority.
    pub(crate) fn with_explicit_config_store(
        self,
        runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
    ) -> Self {
        let mut handler = self.with_config_runtime(runtime);
        let capability = subc_protocol::config::CONFIG_GATE_CAPABILITY;
        if !handler
            .subc_capabilities
            .iter()
            .any(|present| present == capability)
        {
            let mut capabilities = handler.subc_capabilities.to_vec();
            capabilities.push(capability.to_owned());
            handler.subc_capabilities = capabilities.into();
        }
        handler
    }

    async fn config_desktop_identity(
        &self,
        connection: ConnectionId,
    ) -> std::result::Result<bool, GateError> {
        if !self.config_owner_connection(connection) {
            return Ok(false);
        }
        #[cfg(test)]
        if self
            .config_runtime
            .as_ref()
            .is_some_and(|owner| owner.has_trusted_review_connection_for_test(connection))
        {
            return Ok(true);
        }
        #[cfg(feature = "dev-desktop-approval")]
        {
            // Requesting and receiving the complete immutable review is the
            // development caller's desktop presentation, not app attestation.
            Ok(self
                .local_connections
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&connection))
        }
        #[cfg(not(feature = "dev-desktop-approval"))]
        {
            Ok(self.has_current_config_desktop_stamp(connection).await)
        }
    }

    pub(crate) fn config_desktop_review_request(&self, request: &Frame) -> bool {
        self.config_runtime.is_some()
            && request.header.ty == FrameType::Request
            && serde_json::from_slice::<ControlOpProbe>(&request.body)
                .is_ok_and(|probe| is_config_plan_op(&probe.op))
    }

    pub(crate) async fn config_desktop_review_response(
        &self,
        connection: ConnectionId,
        response: &Frame,
    ) -> Option<subc_control::config::ConfigPlanView> {
        if self.config_runtime.is_none() || response.header.ty != FrameType::Response {
            return None;
        }
        let probe: ControlOpProbe = serde_json::from_slice(&response.body).ok()?;
        if !(is_config_plan_op(&probe.op) || probe.op == "config.plan_get")
            || !matches!(self.config_desktop_identity(connection).await, Ok(true))
        {
            return None;
        }
        match serde_json::from_slice::<ConfigControlResponse>(&response.body).ok()? {
            ConfigControlResponse::Plan { view }
            | ConfigControlResponse::PlanProgram { view }
            | ConfigControlResponse::PlanGet { view }
            | ConfigControlResponse::Stamp { view }
            | ConfigControlResponse::Unstamp { view }
            | ConfigControlResponse::Rollback { view } => Some(view),
            // Unstamped views need no approval receipt. A stamped batch may
            // also contain refusals, which can't be applied.
            ConfigControlResponse::PlanLevel { mut plans }
            | ConfigControlResponse::PlanLevelAll { mut plans } => {
                if plans.len() == 1 {
                    return plans.pop().filter(|view| !view.unstamped);
                }
                let mut applicable = plans
                    .into_iter()
                    .filter(|view| !view.unstamped && view.refusals.is_empty());
                let view = applicable.next()?;
                applicable.next().is_none().then_some(view)
            }
            _ => None,
        }
    }

    pub(crate) async fn config_desktop_review_delivered(
        &self,
        connection: ConnectionId,
        view: subc_control::config::ConfigPlanView,
    ) {
        if !matches!(self.config_desktop_identity(connection).await, Ok(true)) {
            return;
        }
        let Some(runtime) = self.config_runtime.clone() else {
            return;
        };
        let peers = self.captured_peers.clone();
        let _ = config_work(runtime, ConfigWake::Delivery, move |owner| {
            owner.desktop_view_delivered_when(connection, &view, || {
                peers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains_key(&connection)
            })
        })
        .await;
    }

    pub(crate) async fn deliver_config_desktop_review(
        &self,
        ctx: &RouteCtx,
        response: Frame,
        view: subc_control::config::ConfigPlanView,
    ) -> Result<(), RouterError> {
        ctx.egress.send_flushed(response).await?;
        self.config_desktop_review_delivered(ctx.connection_id, view)
            .await;
        Ok(())
    }

    pub fn with_config_review_admission(
        mut self,
        admission: Arc<dyn crate::config_gate::ReviewAdmission>,
    ) -> Self {
        self.config_review_admission = admission;
        self.config_review_admission_is_default = false;
        self
    }

    pub(super) fn review_admission(&self) -> Arc<dyn crate::config_gate::ReviewAdmission> {
        if self.config_runtime.is_some() && self.config_review_admission_is_default {
            Arc::new(admission::SupervisedReviewAdmission(self.clone()))
        } else {
            self.config_review_admission.clone()
        }
    }

    /// Config operations are channel-0 only, so callers are unscoped. Scoped
    /// access rules must be enforced if a scoped path to these operations is added.
    pub(super) async fn handle_config_gate_request(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        op: &str,
    ) -> Result<Vec<Frame>, RouterError> {
        let request = match serde_json::from_slice::<ConfigControlRequest>(&frame.body) {
            Ok(request) => request,
            Err(error) => {
                return Ok(vec![control_error_frame(
                    &frame,
                    "invalid_control_body",
                    format!("malformed config control body: {error}"),
                )?])
            }
        };
        debug_assert!(privileged_operation(&request).is_none());
        let Some(runtime) = self.config_runtime.clone() else {
            return Ok(vec![control_error_frame(
                &frame,
                "config_gate_inactive",
                "no config store configured",
            )?]);
        };
        if !self.config_owner_connection(ctx.connection_id)
            && !(reads_settings(&request) && self.is_live_module_channel(ctx.connection_id))
        {
            return Ok(vec![control_error_frame(
                &frame,
                "owner_required",
                "configuration control requires a kernel-observed owner-user connection",
            )?]);
        }
        if let ConfigControlRequest::Watch { modules, projects } = request {
            let projects = projects == Some(true) && runtime.project_settings_enabled();
            return self.handle_config_settings_watch(ctx, frame, runtime, modules, projects);
        }
        let remote_update_policy = matches!(&request,
            ConfigControlRequest::Show { module_id, project_id: None, through: None | Some(subc_control::config::ConfigThrough::User) }
            if module_id == DAEMON_SETTINGS_MODULE
        );
        let result = self
            .execute_config_request(ctx, &frame, runtime, request)
            .await;
        match result {
            Ok(response @ ConfigControlResponse::Show { .. }) if remote_update_policy => {
                let ConfigControlResponse::Show {
                    effective,
                    file_error,
                    ..
                } = &response
                else {
                    unreachable!("matched the settings answer");
                };
                let verdict =
                    self.may_update_from_elsewhere(file_error.is_none().then_some(effective));
                let mut wire = serde_json::to_value(&response).map_err(|error| {
                    RouterError::backend(0, frame.header.corr, error.to_string())
                })?;
                wire[subc_protocol::update_consent::MAY_UPDATE_FROM_ELSEWHERE] = verdict.into();
                Ok(vec![control_response_body_frame(
                    &frame,
                    &wire,
                    "ConfigControlResponse",
                )?])
            }
            Ok(response) => Ok(vec![control_response_body_frame(
                &frame,
                &response,
                "ConfigControlResponse",
            )?]),
            Err(error) if error.code == subc_control::upgrade_in_place::UPGRADE_BUSY => {
                Ok(vec![control_error_body_frame(
                    &frame,
                    ErrorBody::new(error.code, error.detail)
                        .with_detail(serde_json::json!({"reason":"upgrade"})),
                )?])
            }
            Err(error) => Ok(vec![
                self.config_request_error_frame(&frame, op, false, error)?
            ]),
        }
    }

    /// Whether this is the channel that a running module inherited at its start.
    /// The service made it and started the program at its other end, so it belongs
    /// to the owner, although no peer was ever accepted and observed on it.
    fn is_live_module_channel(&self, connection: ConnectionId) -> bool {
        self.supervisor
            .registration_spawn(connection)
            .is_some_and(|spawn| spawn.launch_ready())
    }

    pub(super) fn config_owner_connection(&self, connection: ConnectionId) -> bool {
        // Before Linux 6.5, the kernel gives no handle for the peer, so its
        // program stays unobserved. Its account doesn't depend on a PID.
        #[cfg(target_os = "linux")]
        if self.peer_uid_without_handle(connection) == Some(subc_os::effective_uid()) {
            return true;
        }
        let peers = self
            .observed_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(peer) = peers.get(&connection) else {
            return false;
        };
        #[cfg(unix)]
        {
            peer.uid == Some(subc_os::effective_uid())
        }
        #[cfg(windows)]
        {
            subc_os::named_pipe::current_user_sid_string()
                .ok()
                .as_ref()
                .is_some_and(|sid| peer.sid.as_ref() == Some(sid))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = peer;
            false
        }
    }

    async fn execute_config_request(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
        request: ConfigControlRequest,
    ) -> std::result::Result<ConfigControlResponse, GateError> {
        Box::pin(self.execute_config_request_from(ctx, frame, runtime, request, None)).await
    }

    async fn execute_config_request_from(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
        request: ConfigControlRequest,
        automatic: Option<one_card::AutomaticSettingsAttempt>,
    ) -> std::result::Result<ConfigControlResponse, GateError> {
        if automatic.is_none() {
            self.check_person_only(ctx.connection_id, &runtime, &request)
                .await?;
        }
        let _memory = matches!(
            request,
            ConfigControlRequest::Plan { .. }
                | ConfigControlRequest::PlanLevel { .. }
                | ConfigControlRequest::PlanLevelAll { .. }
                | ConfigControlRequest::Stamp {}
                | ConfigControlRequest::Unstamp {}
                | ConfigControlRequest::Rollback { .. }
                | ConfigControlRequest::Apply { .. }
        )
        .then_some(crate::memory_peak::Peak);
        // The service's own card takes the permit once a person has answered. It
        // can wait for days, and an upgrade of the service must not wait with it.
        let settings = if matches!(
            request,
            ConfigControlRequest::Apply { .. } | ConfigControlRequest::PlaceProgram { .. }
        ) && automatic.is_none()
        {
            self.upgrade_settings_guard()
                .map_err(|body| GateError::new(&body.code, body.message))?
                .map(Arc::new)
        } else {
            None
        };
        match request {
            ConfigControlRequest::Modules {} => {
                let known = self.config_settings_known_modules()?;
                if runtime.project_settings_enabled() {
                    let _ = runtime.refresh_settings_projects(true).await;
                }
                config_work(runtime, ConfigWake::None, move |owner| {
                    owner.settings_modules(known)
                })
                .await
            }
            ConfigControlRequest::Schema { module_id } => {
                let known = self.config_settings_known_modules()?;
                let present = self.capability_evaluator.configured_provides();
                let system = self.settings_platform();
                config_work(runtime, ConfigWake::None, move |owner| {
                    owner.settings_schema(known, module_id, &present, system)
                })
                .await
            }
            ConfigControlRequest::Show {
                module_id,
                project_id,
                through,
            } => {
                let known = self.config_settings_known_modules()?;
                let present = self.capability_evaluator.configured_provides();
                let system = self.settings_platform();
                if let Some(project) = project_id {
                    return runtime
                        .settings_show_project(known, module_id, project, through, &present, system)
                        .await;
                }
                config_work(runtime, ConfigWake::None, move |owner| {
                    owner.settings_show(known, module_id, through, &present, system)
                })
                .await
            }
            ConfigControlRequest::PlanGet { digest } => {
                let view = config_work(runtime, ConfigWake::None, move |owner| {
                    owner.plan_get(&digest)
                })
                .await?;
                Ok(ConfigControlResponse::PlanGet { view })
            }
            ConfigControlRequest::SafetyLevels {} => {
                let system = self.settings_platform();
                config_work(runtime, ConfigWake::None, move |owner| {
                    owner.safety_levels(system)
                })
                .await
            }
            ConfigControlRequest::ProgramCheck { modules } => {
                config_work(runtime, ConfigWake::None, move |owner| {
                    let (stamped, modules) = owner.program_check(modules)?;
                    Ok(ConfigControlResponse::ProgramCheck { stamped, modules })
                })
                .await
            }
            ConfigControlRequest::SafetyQuestion {} => {
                let system = self.settings_platform();
                let path = crate::config_gate::safety_asked_path(&self.safety_data_directory);
                config_work(runtime, ConfigWake::None, move |owner| {
                    owner.safety_question(system, path.exists())
                })
                .await
            }
            ConfigControlRequest::SafetyAsked {} => {
                let directory = self.safety_data_directory.clone();
                config_work(runtime, ConfigWake::None, move |_| {
                    crate::config_gate::record_safety_asked(&directory)
                        .map_err(|error| GateError::new("config_unavailable", error))?;
                    let asked = crate::config_gate::safety_asked_path(&directory).exists();
                    Ok(ConfigControlResponse::safety_asked(asked))
                })
                .await
            }
            ConfigControlRequest::PlanLevel { level }
            | ConfigControlRequest::PlanLevelAll { level } => {
                let write_all = matches!(request, ConfigControlRequest::PlanLevelAll { .. });
                let prepared = runtime
                    .prepare_level(level, self.settings_platform().into(), write_all)
                    .await?;
                let mut batch = Vec::with_capacity(prepared.len());
                let mut refused_plan = None;
                let mut reviews = LevelReviewCache::new();
                for plan in prepared {
                    let mut remaining = Some(plan);
                    while let Some(mut plan) = remaining {
                        let mut changes = subc_config::Changeset::new();
                        let mut refusals = plan.separable_level_refusals();
                        // Don't ask a module to review edits that already failed to plan.
                        if refusals.is_none() {
                            changes.fields = self
                                .collect_config_review(&runtime, &mut plan, Some(&mut reviews))
                                .await?;
                            refusals = plan.separable_level_refusals();
                        }
                        let Some(refusals) = refusals else {
                            batch.push((plan, changes));
                            break;
                        };
                        // Each round leaves out at least one module. The rebuilt
                        // candidate, not the original fields, supplies the plan.
                        remaining = runtime
                            .reprepare_level(plan, refusals, &mut refused_plan)
                            .await?;
                    }
                }
                if let Some(plan) = refused_plan {
                    batch.push((plan, subc_config::Changeset::new()));
                }
                let plans = if batch.is_empty() {
                    Vec::new()
                } else {
                    config_work(runtime, ConfigWake::Delivery, move |owner| {
                        owner.finish_level_plans(batch)
                    })
                    .await?
                };
                if write_all {
                    Ok(ConfigControlResponse::PlanLevelAll { plans })
                } else {
                    Ok(ConfigControlResponse::PlanLevel { plans })
                }
            }
            ConfigControlRequest::PlanDiscard { digest } => {
                config_work(runtime, ConfigWake::Delivery, move |owner| {
                    owner.plan_discard(&digest)
                })
                .await?;
                Ok(ConfigControlResponse::PlanDiscard {})
            }
            ConfigControlRequest::Revert { digest } => {
                let files = self.revert_config_plan(&runtime, digest).await?;
                Ok(ConfigControlResponse::Revert { files })
            }
            ConfigControlRequest::PlaceProgram {
                module_id,
                path,
                sha256,
                manifest,
            } => {
                let gate = runtime.module_gate(&module_id)?;
                let _guard = gate.lock().await;
                let generation = config_work(runtime, ConfigWake::Delivery, move |owner| {
                    let _settings = settings;
                    owner.place_program_with_manifest(&module_id, &path, &sha256, manifest.as_ref())
                })
                .await?;
                Ok(ConfigControlResponse::ProgramPlaced { generation })
            }
            ConfigControlRequest::Status {} => {
                let snapshot = runtime.observed_snapshot()?;
                let mut status = runtime.polled_status_from(snapshot.clone()).await?;
                let phone = self
                    .config_phone_surface_checked(false, Some(&snapshot))
                    .await;
                let facts = self.config_status_approval_facts(ctx, phone).await;
                status
                    .missing_approval_surfaces
                    .extend(crate::config_gate::missing_surfaces(
                        &facts,
                        matches!(status.state.as_str(), "store_missing" | "store_unverified"),
                    ));
                self.report_daemon_configuration(&snapshot.approved_daemon, &mut status)
                    .await?;
                Ok(ConfigControlResponse::Status { status })
            }
            ConfigControlRequest::FleetStatus { module_id } => {
                self.execute_fleet_status(runtime, module_id).await
            }
            ConfigControlRequest::FleetRenew { signer, after } => {
                self.execute_fleet_renew(runtime, signer, after).await
            }
            ConfigControlRequest::Plan {
                edits: Some(edits), ..
            } if fleet::is_fleet_plan(Some(&edits)) => {
                self.execute_fleet_plan(runtime, edits).await
            }
            ConfigControlRequest::History {} => {
                let (generations, pruned) =
                    config_work(runtime, ConfigWake::None, |owner| owner.history()).await?;
                Ok(ConfigControlResponse::History {
                    generations,
                    pruned,
                })
            }
            ConfigControlRequest::Apply { digest } => {
                let daemon_settings = automatic.is_some();
                let order = automatic.as_ref().map_or_else(
                    || runtime.next_settings_request_order(),
                    |attempt| attempt.token,
                );
                let apply_digest = digest.clone();
                // Applying removes the plan, so ask first.
                let waits_for_starts = runtime
                    .on_blocking({
                        let digest = digest.clone();
                        move |owner| Ok(owner.plan_waits_for_module_starts(&digest))
                    })
                    .await?;
                if let Some(generation) = runtime
                    .apply_control_edits(apply_digest, settings.clone())
                    .await?
                {
                    return Ok(ConfigControlResponse::Applied {
                        generation,
                        restart_required: waits_for_starts,
                    });
                }
                let connection = ctx.connection_id;
                let a_modules = !daemon_settings && self.caller_is_a_modules(connection).await;
                if a_modules {
                    if let Some(waiting) = self
                        .propose_for_a_module(connection, &runtime, &digest, settings.clone())
                        .await?
                    {
                        return Ok(waiting);
                    }
                }
                let corr = frame.header.corr;
                #[cfg(all(test, unix))]
                runtime.pause_approval_claim_for_test().await;
                let request_guard = runtime.claim_approval_request(connection, corr)?;
                if self.rescan.is_none() {
                    return Err(GateError::new(
                        "supervisor_reconcile_unavailable",
                        "configuration commit requires the supervisor owner",
                    ));
                }
                let phone = self.config_phone_surface().await;
                let mut facts = self.config_apply_facts(ctx, phone, daemon_settings).await;
                if !daemon_settings {
                    facts.caller = facts.caller.placed(a_modules);
                }
                let presence = if !daemon_settings
                    && !self.forwarding.config_apply_from_paired_device(connection)
                    && (facts.os_prompt_available || AnyDeviceContext::relay_ready(&self.registry))
                {
                    ApplyPresence::AnyDevice
                } else {
                    ApplyPresence::Local
                };
                let cancellation = request_guard.request.clone();
                let ways = (
                    facts.attested_operator_app,
                    facts.os_prompt_available,
                    facts.phone.is_some(),
                );
                let caller = facts.caller.description();
                let (challenge, attempt_guard) =
                    config_work(runtime.clone(), ConfigWake::Delivery, move |owner| {
                        let challenge = owner.begin_settings_apply_for_request(
                            &digest,
                            &facts,
                            &cancellation,
                            order,
                            presence,
                        )?;
                        // The job owns slot cleanup even if its async caller drops
                        // before this blocking result can be delivered.
                        let guard = phone::ApprovalAttemptGuard::new(&owner, challenge.attempt());
                        owner.track_reserved_approval_request(
                            challenge.attempt(),
                            connection,
                            corr,
                            &cancellation,
                        )?;
                        Ok((challenge, guard))
                    })
                    .await
                    .inspect_err(|error| {
                        // Nobody was asked, so the audit has no entry that would say why.
                        let (alfonso, os_prompt, phone) = ways;
                        tracing::info!(
                            code = %error.code,
                            reason = %error.detail,
                            alfonso,
                            os_prompt,
                            phone,
                            caller,
                            "settings change refused before anybody was asked"
                        );
                    })?;
                request_guard.request.ensure_live()?;
                let (feedback, replaces, of_a_project) = automatic
                    .map(|attempt| (attempt.feedback, attempt.replaces, attempt.of_a_project))
                    .unwrap_or_default();
                if let Some(feedback) = &feedback {
                    let _ = feedback.send(one_card::CardFeedback::Filed);
                }
                let mut asked = None;
                let reply = match &challenge {
                    ApplyChallenge::WithoutPresence { .. }
                    | ApplyChallenge::SettingsPresence { .. }
                    | ApplyChallenge::Interactive(
                        ApprovalChallenge::Desktop { .. }
                        | ApprovalChallenge::OsPrompt { .. }
                        | ApprovalChallenge::ProgramPrompt { .. },
                    ) => {
                        let attempt = challenge.attempt();
                        tokio::select! {
                            biased;
                            _ = runtime.wait_settings_attempt_replaced(attempt) => {
                                return Err(GateError::new("approval_surface_unavailable", "a newer settings approval took precedence"));
                            }
                            reply = async {
                                let _delivery = runtime.settings_phone_delivery.lock().await;
                                runtime.await_all_phone_withdrawals().await;
                                if !runtime.on_blocking(move |owner| owner.settings_attempt_active(attempt)).await? {
                                    return Err(GateError::new("approval_surface_unavailable", "a newer settings approval took precedence"));
                                }
                                // Neither presence prompt can overtake a settings card's withdrawal.
                                if matches!(challenge, ApplyChallenge::WithoutPresence { .. }) {
                                    return Ok(ApplyReply::WithoutPresence);
                                }
                                asked = self.ask_apply_presence(ctx, frame, &challenge).await;
                                let decision = asked.as_ref().map_or(PresenceDecision::Unavailable, PresenceDecision::from_operator_outcome);
                                Ok(ApprovalReply::Presence(decision).into())
                            } => reply?,
                        }
                    }
                    ApplyChallenge::Interactive(ApprovalChallenge::Phone {
                        attempt,
                        connection,
                        deadline,
                        request,
                    }) => {
                        // A withdrawn card sends its cancel before yielding this
                        // slot, so a new phone request cannot overtake the cancel.
                        // A project's card is out beside the others, and its worker
                        // sends its cancel before the next one itself.
                        let _delivery = phone::until(*deadline, async {
                            let guard = if of_a_project {
                                None
                            } else {
                                Some(runtime.settings_phone_delivery.lock().await)
                            };
                            runtime
                                .await_phone_withdrawal(ConnectionId::new(*connection))
                                .await;
                            guard
                        })
                        .await
                        .map_err(|_| {
                            GateError::new(
                                "approval_surface_unavailable",
                                "the phone could not receive the settings card",
                            )
                        })?;
                        let mut request = (**request).clone();
                        request.replaces = replaces.filter(|_| request.waits);
                        let exchange = self
                            .config_phone_rpc(
                                &runtime,
                                *attempt,
                                ConnectionId::new(*connection),
                                *deadline,
                                &request,
                                feedback.as_ref(),
                            )
                            .await;
                        let decision = match &exchange {
                            Ok(ApprovalReply::Phone { response, .. }) => {
                                response.as_ref().map(|response| &response.decision)
                            }
                            _ => None,
                        };
                        if matches!(
                            decision,
                            Some(ConsentDecision::Approved | ConsentDecision::Declined)
                        ) {
                            if let Some(feedback) = &feedback {
                                let _ = feedback.send(one_card::CardFeedback::Answered);
                            }
                        } else if daemon_settings
                            && (decision == Some(&ConsentDecision::Expired)
                                || deadline.is_some_and(|end| Instant::now() >= end))
                        {
                            return Err(GateError::new(
                                "settings_card_expired",
                                "the settings card expired",
                            ));
                        }
                        exchange?.into()
                    }
                };
                let attempt = challenge.attempt();
                if daemon_settings {
                    let settings = self
                        .upgrade_settings_guard()
                        .map_err(|body| GateError::new(&body.code, body.message))?
                        .map(Arc::new);
                    let phone = self.config_phone_surface().await;
                    let facts = self.config_apply_facts(ctx, phone, true).await;
                    let operation = self.supervisor.operation_lock();
                    let restore_settings = settings.clone();
                    let declined = config_work(runtime.clone(), ConfigWake::None, move |owner| {
                        let declined = owner.accept_settings_decline(attempt, &facts, &reply)?;
                        // This blocking job owns the accepted decision even if
                        // the settings worker stops waiting for its result.
                        let restore = declined.map(|declined| {
                            let owner = owner.clone();
                            tokio::spawn(async move {
                                // A project's file belongs to its repository, so a
                                // "no" leaves it as it is.
                                let DeclinedCard::PutBack(digest) = declined else {
                                    return Ok(Vec::new());
                                };
                                let _settings = restore_settings;
                                let _operation = operation.lock_owned().await;
                                let result = owner.revert_capture_plan(digest).await;
                                if let Err(error) = &result {
                                    tracing::warn!(code = %error.code, detail = %error.detail, "declined settings could not be restored");
                                }
                                result
                            })
                        });
                        #[cfg(test)]
                        if restore.is_some() {
                            owner.after_settings_decline_for_test();
                        }
                        Ok((restore, reply))
                    })
                    .await?;
                    if let Some(restore) = declined.0 {
                        if let Err(mut error) = restore
                            .await
                            .map_err(|error| GateError::new("config_unavailable", error))?
                        {
                            if error.code != "settings_keep_limit" {
                                error.code = "settings_card_decline_unrestored".into();
                            }
                            return Err(error);
                        }
                        return Err(GateError::new(
                            "settings_card_declined",
                            "approval was declined",
                        ));
                    }
                    // Approval publication keeps several guards across awaits.
                    let applied = Box::pin(self.finish_config_apply(
                        ctx,
                        runtime,
                        challenge,
                        attempt_guard,
                        request_guard,
                        declined.1,
                        true,
                        settings,
                    ))
                    .await;
                    with_module_restarts(applied, waits_for_starts)
                } else {
                    if asked
                        .as_ref()
                        .is_some_and(|outcome| outcome.declined_here())
                    {
                        let request = request_guard.request.clone();
                        config_work(runtime.clone(), ConfigWake::None, move |owner| {
                            owner.remember_settings_declined_here(attempt, &request)
                        })
                        .await?;
                    }
                    let applied = Box::pin(self.finish_config_apply(
                        ctx,
                        runtime,
                        challenge,
                        attempt_guard,
                        request_guard,
                        reply,
                        false,
                        settings,
                    ))
                    .await
                    .map_err(|error| match &asked {
                        Some(outcome) => explain_decline(error, outcome),
                        None => error,
                    });
                    with_module_restarts(applied, waits_for_starts)
                }
            }
            ConfigControlRequest::PlanProgram { module_id } => {
                if self.speaks_for_a_module(ctx.connection_id)? {
                    return Err(GateError::new(
                        "unsupported_control_frame",
                        "A module can't ask for the approval of a program file.",
                    ));
                }
                let plan = async {
                    let prepared = runtime
                        .on_blocking(move |owner| owner.prepare_program_plan(&module_id))
                        .await?;
                    let prepared = self.describe_plan_programs(&runtime, prepared).await?;
                    let view = self.review_config_plan(runtime, prepared).await?;
                    Ok(ConfigControlResponse::PlanProgram { view })
                };
                tokio::time::timeout(CONFIG_PLAN_TIMEOUT, plan)
                    .await
                    .map_err(|_| {
                        GateError::new(
                            "config_review_timeout",
                            "Reading the module's program files took too long. Nothing was approved. Try again.",
                        )
                    })?
            }
            request @ ConfigControlRequest::Plan { .. } => tokio::time::timeout(
                CONFIG_PLAN_TIMEOUT,
                self.execute_config_plan(runtime, request),
            )
            .await
            .map_err(|_| {
                GateError::new(
                    "config_review_timeout",
                    "config.plan exceeded its 25-second deadline; no approval was requested",
                )
            })?,
            request => self.execute_config_plan(runtime, request).await,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_config_apply(
        &self,
        ctx: &RouteCtx,
        runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
        challenge: ApplyChallenge,
        mut attempt_guard: phone::ApprovalAttemptGuard,
        request_guard: crate::config_gate::runtime::ApprovalRequestGuard,
        reply: ApplyReply,
        daemon_settings: bool,
        settings: Option<super::upgrade_in_place::SettingsPermit>,
    ) -> std::result::Result<ConfigControlResponse, GateError> {
        let attempt = challenge.attempt();
        let window = matches!(
            challenge,
            ApplyChallenge::Interactive(ApprovalChallenge::Phone { .. })
        )
        .then(|| {
            Arc::new(crate::config_gate::runtime::ApprovalCommitWindow::new(
                Instant::now() + CONFIG_APPROVAL_COMMIT_TIMEOUT,
            ))
        });
        attempt_guard.commit_window = window.clone();
        // Files of projects that count until protection goes on count after it, too.
        let (carry, _apply_ended) = self.note_projects_before_switch(&runtime, attempt).await;
        let checked_phone = self.config_phone_surface().await;
        let locks = async {
            // A registry root can keep its worker busy until the I/O
            // returns. Do not hold supervisor or module gates while
            // waiting for that registry check.
            let project_apply = runtime.recheck_capture_apply(attempt).await?;
            runtime
                .recheck_standard(attempt, self.ready_modules()?)
                .await?;
            let operation = self.supervisor.operation_lock().lock_owned().await;
            let module_gates = runtime.approval_commit_gates(attempt).await?;
            let current_phone = self.config_phone_surface_snapshot().await;
            let phone = checked_phone.filter(|phone| Some(phone) == current_phone.as_ref());
            let facts = self.config_apply_facts(ctx, phone, daemon_settings).await;
            Ok::<_, GateError>((operation, module_gates, facts, project_apply))
        };
        let (operation, module_gates, facts, project_apply) = if let Some(window) = &window {
            timeout_at(window.deadline, locks)
                .await
                .map_err(|_| GateError::commit_timeout())??
        } else {
            locks.await?
        };
        let now = now_ms();
        let publish_window = window.clone();
        let publication_request = request_guard.request.clone();
        let exit_runtime = runtime.clone();
        let work = config_work(runtime, ConfigWake::Delivery, move |owner| {
            let _owned_gates = (operation, module_gates);
            let write_authority = project_apply.clone();
            let generation = owner.finish_approval_with_commit_window(
                attempt,
                &facts,
                reply,
                now,
                publish_window,
                publication_request,
                project_apply,
            )?;
            if let Some(carry) = carry {
                carry.start(generation);
            }
            if let Some(authority) = write_authority {
                // The publication job can finish after the control
                // request disconnects. It still owns this write-back.
                tokio::spawn(async move {
                    owner
                        .write_approved_project_files(generation, authority, settings)
                        .await
                });
            }
            Ok(generation)
        });
        tokio::pin!(work);
        let generation = if let Some(window) = window {
            tokio::select! {
                result = &mut work => result?,
                _ = tokio::time::sleep_until(window.deadline) => {
                    if window.expire() { return Err(GateError::commit_timeout()); }
                    work.await?
                }
            }
        } else {
            work.await?
        };
        let approval_runtime = exit_runtime.clone();
        if let Some(approval) = config_work(approval_runtime, ConfigWake::None, move |owner| {
            owner.development_approval(generation)
        })
        .await?
        {
            self.publish_development_approval(&approval);
            return Ok(ConfigControlResponse::Applied {
                generation,
                restart_required: false,
            });
        }
        #[cfg(test)]
        self.pause_before_apply_reconcile_for_test().await;
        self.reconcile_authority_exit(exit_runtime.clone(), generation)
            .await?;
        let restart_required = self
            .daemon_restart_required(&exit_runtime, generation)
            .await?;
        Ok(ConfigControlResponse::Applied {
            generation,
            restart_required,
        })
    }

    async fn execute_config_plan(
        &self,
        runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
        request: ConfigControlRequest,
    ) -> std::result::Result<ConfigControlResponse, GateError> {
        let (kind, edits) = match request {
            ConfigControlRequest::Plan {
                base_generations,
                edits,
            } => {
                if edits.is_none() && base_generations.is_some() {
                    return Err(GateError::new(
                        "invalid_params",
                        "base_generations requires edits",
                    ));
                }
                let edits = edits
                    .map(|edits| {
                        base_generations.map(|base| (base, edits)).ok_or_else(|| {
                            GateError::new("invalid_params", "edits requires base_generations")
                        })
                    })
                    .transpose()?;
                (PlanKind::Change, edits)
            }
            ConfigControlRequest::Stamp {} => (PlanKind::Stamp, None),
            ConfigControlRequest::Unstamp {} => (PlanKind::Unstamp, None),
            ConfigControlRequest::Rollback { generation } => (PlanKind::Rollback(generation), None),
            _ => {
                return Err(GateError::new(
                    "unsupported_control_frame",
                    "unknown configuration operation",
                ))
            }
        };
        let prepared = match edits {
            Some((base, edits)) => runtime.prepare_control_edits(base, edits).await?,
            None if kind == PlanKind::Change => {
                let view = self.plan_changed_files(runtime).await?;
                return Ok(ConfigControlResponse::Plan { view });
            }
            None => {
                let prepared = runtime.prepare_capture_beside(kind, None).await?;
                // Preparing a plan can record observations that delivery reads.
                runtime.notify_delivery_changed();
                if kind == PlanKind::Stamp {
                    let prepared = self.describe_plan_programs(&runtime, prepared).await?;
                    runtime
                        .judge_installation(prepared, self.ready_modules()?)
                        .await?
                } else {
                    prepared
                }
            }
        };
        let view = self.review_config_plan(runtime, prepared).await?;
        Ok(match kind {
            PlanKind::Change => ConfigControlResponse::Plan { view },
            PlanKind::Stamp => ConfigControlResponse::Stamp { view },
            PlanKind::Unstamp => ConfigControlResponse::Unstamp { view },
            PlanKind::Rollback(_) => ConfigControlResponse::Rollback { view },
        })
    }

    /// Whether a module is at the other end: its own registration, or any
    /// connection opened with a claim that a module handed out.
    fn speaks_for_a_module(&self, connection: ConnectionId) -> Result<bool, GateError> {
        let registered = self
            .registry
            .get_module_by_connection(connection)
            .map_err(|error| GateError::new("config_unavailable", error))?
            .is_some();
        Ok(registered
            || self.claims.binding(connection).is_some()
            || self.supervisor.registration_spawn(connection).is_some())
    }

    /// Fill in the program rows of a plan's view.
    async fn describe_plan_programs(
        &self,
        runtime: &Arc<crate::config_gate::runtime::RuntimeOwner>,
        mut prepared: crate::config_gate::runtime::PreparedPlan,
    ) -> Result<crate::config_gate::runtime::PreparedPlan, GateError> {
        let names = prepared
            .program_modules()
            .into_iter()
            .map(|module| {
                let name = self.module_name_for_a_person(&module);
                (module, name)
            })
            .collect();
        runtime
            .on_blocking(move |_| {
                prepared.describe_programs(&names);
                Ok(prepared)
            })
            .await
    }

    /// Our own name for a CortexKit module, then the one the running module
    /// gives itself, then its id.
    fn module_name_for_a_person(&self, module: &str) -> String {
        use crate::cortexkit_modules::{display_name, presented_name};
        if let Some(name) = display_name(module) {
            return name.to_owned();
        }
        let registration = self.registry.get_module(module).ok().flatten();
        let own = registration
            .as_ref()
            .and_then(|running| running.manifest.display_name.as_deref());
        presented_name(module, own).unwrap_or(module).to_owned()
    }

    async fn review_config_plan(
        &self,
        runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
        mut prepared: crate::config_gate::runtime::PreparedPlan,
    ) -> std::result::Result<subc_control::config::ConfigPlanView, GateError> {
        let fields = self
            .collect_config_review(&runtime, &mut prepared, None)
            .await?;
        if prepared.capture_refused() {
            return config_work(runtime, ConfigWake::None, move |owner| {
                owner.capture_refusal(&prepared)?.ok_or_else(|| {
                    GateError::new("module_review_invalid", "project refusal is absent")
                })
            })
            .await;
        }
        config_work(runtime, ConfigWake::Delivery, move |owner| {
            owner.finish_plan(prepared, move |old, new| {
                let mut changeset = crate::config_gate::runtime::daemon_review(old, new)?;
                changeset.fields = fields;
                Ok(changeset)
            })
        })
        .await
    }

    // Review without publishing a plan so a level batch can be registered atomically.
    async fn collect_config_review(
        &self,
        runtime: &Arc<crate::config_gate::runtime::RuntimeOwner>,
        prepared: &mut crate::config_gate::runtime::PreparedPlan,
        mut review_cache: Option<&mut LevelReviewCache>,
    ) -> Result<Vec<subc_config::FieldChange>, GateError> {
        if prepared.capture_refused() {
            return Ok(Vec::new());
        }
        prepared.module_names = self.plan_module_names(prepared);
        let mut fields = Vec::new();
        let mut edit_refusals = Vec::new();
        let mut unavailable_rereviews = Vec::new();
        let mut accepted_paths = std::collections::BTreeSet::new();
        let mut review_refusal = None;
        let mut refused_paths = std::collections::BTreeSet::new();
        let review_base = prepared.settings_review_base();
        for (module, captured) in &prepared.candidate.modules {
            if !prepared.review_modules.contains(module) {
                continue;
            }
            let base = prepared.bases.get(module);
            // Without protection the files count as they are, so nobody's check of them can hold
            // that up. Otherwise a module that is off would keep protection on.
            let reply = if prepared.kind == PlanKind::Unstamp {
                let nothing_refused = subc_protocol::config::ConfigReviewReply::new(vec![], vec![]);
                serde_json::to_vec(&nothing_refused).map_err(|_| {
                    GateError::new("config_unavailable", "could not encode an empty review")
                })
            } else {
                use crate::config_gate::project_layers::ProjectLayerSchema;
                let schema = ProjectLayerSchema::new(captured.schema.clone());
                let candidate = schema.for_module(module, captured.view.clone());
                let base = base.map(|view| {
                    prepared.base_schemas.get(module).map_or_else(
                        || schema.for_module(module, view.clone()),
                        |base| {
                            ProjectLayerSchema::new(base.clone()).for_module(module, view.clone())
                        },
                    )
                });
                self.review_config_tuple(
                    runtime,
                    module,
                    base.as_ref(),
                    &candidate,
                    review_cache.as_deref_mut(),
                )
                .await
            };
            let reply = match reply {
                Ok(reply) => reply,
                // A re-review the new program cannot answer now stays
                // pending in status; it does not hold up this plan.
                Err(_) if prepared.rereview_modules.contains(module) => {
                    unavailable_rereviews.push(module.clone());
                    continue;
                }
                Err(error) => {
                    return Err(error.with_settings_review_paths(vec![captured.file.path.clone()]))
                }
            };
            let reply: subc_protocol::config::ConfigReviewReply =
                crate::config_gate::review::read_reply(&reply).map_err(|_| {
                    GateError::new(
                        "module_review_invalid",
                        format!("{module}: malformed config.review reply"),
                    )
                })?;
            if prepared.is_edit_plan() && !reply.refusals.is_empty() {
                refused_paths.insert(captured.file.path.clone());
                let before = edit_refusals.len();
                for refusal in &reply.refusals {
                    for path in refusal
                        .paths
                        .iter()
                        .filter(|path| path.starts_with('/') && path.len() <= 1024)
                    {
                        edit_refusals.push(subc_control::config::ConfigPlanRefusal {
                            module_id: module.clone(),
                            path: path.clone(),
                            code: "module_review_refused".into(),
                            message: "the module refused this field".into(),
                            project_id: None,
                            workspace_id: None,
                        });
                    }
                }
                if edit_refusals.len() == before {
                    edit_refusals.push(subc_control::config::ConfigPlanRefusal {
                        module_id: module.clone(),
                        path: String::new(),
                        code: "module_review_refused".into(),
                        message: "the module refused the edits".into(),
                        project_id: None,
                        workspace_id: None,
                    });
                }
                fields.extend(prepared.refused_fields(module)?);
                continue;
            }
            match crate::config_gate::review::checked_fields(
                module,
                &captured.schema,
                base,
                prepared.base_schemas.get(module),
                &captured.view,
                reply,
            ) {
                Ok(changes) => {
                    accepted_paths.insert(captured.file.path.clone());
                    fields.extend(changes);
                }
                Err(error) if error.code == "module_review_refused" => {
                    refused_paths.insert(captured.file.path.clone());
                    review_refusal.get_or_insert(error);
                }
                Err(error) => {
                    return Err(error.with_settings_review_paths(vec![captured.file.path.clone()]))
                }
            }
        }
        for module in unavailable_rereviews {
            prepared.review_modules.remove(&module);
            prepared.rereview_modules.remove(&module);
        }
        let mut project_replies = Vec::new();
        for (tuple, review) in prepared.project_reviews() {
            let paths = || {
                review
                    .approval
                    .view
                    .layers
                    .iter()
                    .filter_map(|layer| layer.path.as_ref().map(std::path::PathBuf::from))
                    .collect()
            };
            // The module may read the files instead of the merged settings, so
            // it gets the project's file without what isn't used of it.
            let (base, candidate) = review.for_module(&tuple.module);
            let bytes = self
                .review_config_tuple(
                    runtime,
                    &tuple.module,
                    base.as_ref(),
                    &candidate,
                    review_cache.as_deref_mut(),
                )
                .await
                .map_err(|error| error.with_settings_review_paths(paths()))?;
            let reply: subc_protocol::config::ConfigReviewReply =
                crate::config_gate::review::read_reply(&bytes).map_err(|_| {
                    GateError::new(
                        "module_review_invalid",
                        format!("{}: malformed project config.review reply", tuple.module),
                    )
                })?;
            let changed = crate::config_gate::review::changed_project_review_paths(
                review.base.as_ref(),
                &review.approval.view,
            );
            if prepared.is_edit_plan() {
                refused_paths.extend(crate::config_gate::review::attributed_review_refusals(
                    review.base.as_ref(),
                    &review.approval.view,
                    &reply.refusals,
                ));
            }
            project_replies.push((tuple.clone(), reply, paths(), changed));
        }
        for (tuple, reply, paths, changed) in project_replies {
            if prepared.is_edit_plan() && !reply.refusals.is_empty() {
                prepared.refuse_project_review(&tuple, &reply);
            } else {
                match prepared.accept_project_review(&tuple, reply) {
                    Ok(changes) => {
                        accepted_paths.extend(changed);
                        fields.extend(changes);
                    }
                    Err(error) if error.code == "module_review_refused" => {
                        refused_paths.extend(error.settings_review_paths.iter().cloned());
                        review_refusal.get_or_insert(error);
                    }
                    Err(error) => return Err(error.with_settings_review_paths(paths)),
                }
            }
        }
        accepted_paths.retain(|path| !refused_paths.contains(path));
        if !accepted_paths.is_empty() {
            config_work(runtime.clone(), ConfigWake::Delivery, move |owner| {
                owner.clear_settings_review_success(review_base, &accepted_paths)
            })
            .await?;
        }
        if let Some(error) = review_refusal {
            return Err(error.with_settings_review_paths(refused_paths.into_iter().collect()));
        }
        if prepared.capture_refused() {
            if review_cache.is_some() {
                prepared.add_edit_refusals(edit_refusals);
            }
            return Ok(Vec::new());
        }
        prepared.add_edit_refusals(edit_refusals);
        fields.extend(prepared.unreviewed_fields()?);
        Ok(fields)
    }

    async fn review_config_tuple(
        &self,
        runtime: &Arc<crate::config_gate::runtime::RuntimeOwner>,
        module: &str,
        base: Option<&subc_protocol::config::ConfigView>,
        candidate: &subc_protocol::config::ConfigView,
        review_cache: Option<&mut LevelReviewCache>,
    ) -> Result<Vec<u8>, GateError> {
        #[cfg(test)]
        if let Some(reply) = self
            .config_review_test_replies
            .get(module)
            .or(self.config_review_test_reply.as_ref())
        {
            if let Some(seen) = &self.config_review_test_seen {
                let _ = seen.send(module.into());
            }
            if self
                .config_review_test_refuse
                .lock()
                .unwrap()
                .contains(module)
            {
                let refusal = subc_protocol::config::ConfigReviewReply::new(
                    vec![],
                    vec![subc_protocol::config::ConfigReviewRefusal::new(
                        "refused",
                        vec!["/limit".into()],
                        vec![],
                    )],
                );
                return Ok(serde_json::to_vec(&refusal).unwrap());
            }
            use std::sync::atomic::Ordering;
            if self
                .config_review_test_fail_once
                .swap(false, Ordering::Relaxed)
            {
                return Err(GateError::new(
                    "approval_surface_unavailable",
                    "module reviewer temporarily unavailable",
                ));
            }
            return serde_json::to_vec(reply).map_err(|_| {
                GateError::new(
                    "module_review_invalid",
                    "could not encode the fixture review",
                )
            });
        }
        let registration = self
            .registry
            .get_module(module)
            .map_err(|_| GateError::new("config_unavailable", "registry is unavailable"))?
            .ok_or_else(|| {
                GateError::new(
                    "module_review_unavailable",
                    format!("{module}: no active reviewer"),
                )
            })?;
        let admission = self.review_admission();
        let reviewer = registration.clone();
        config_work(runtime.clone(), ConfigWake::None, move |_| {
            admission.check(&reviewer)
        })
        .await?;
        if !registration
            .control_ops
            .iter()
            .any(|op| op == "config.review")
        {
            return Err(GateError::new(
                "module_review_unavailable",
                format!("{module}: config.review is not opted in"),
            ));
        }
        let request = ConfigReviewRequest::new(
            base.map_or(0, |view| view.generation),
            candidate.layers.clone(),
            base.cloned(),
        );
        let bytes = serde_json::to_vec(&request).map_err(|_| {
            GateError::new("config_unavailable", "could not encode immutable review")
        })?;
        let reviewer = registration.connection_id;
        let Some(reviews) = review_cache else {
            return self
                .config_rpc(runtime, module, reviewer, "config.review", bytes)
                .await;
        };
        let key = (module.to_owned(), candidate.project_id.clone());
        // A rebuilt plan can reuse a reply only for the same reviewer and
        // exact request. It still checks that reply against the rebuilt view.
        if let Some(cached) = reviews
            .get(&key)
            .filter(|cached| cached.reviewer == reviewer && cached.request == bytes)
        {
            return Ok(cached.reply.clone());
        }
        let reply = self
            .config_rpc(runtime, module, reviewer, "config.review", bytes.clone())
            .await?;
        reviews.insert(
            key,
            CachedConfigReview {
                reviewer,
                request: bytes,
                reply: reply.clone(),
            },
        );
        Ok(reply)
    }

    #[cfg(test)]
    async fn config_approval_facts(&self, ctx: &RouteCtx) -> ApprovalFacts {
        let phone = self.config_phone_surface().await;
        self.config_approval_facts_with_phone(ctx, phone).await
    }

    async fn config_apply_facts(
        &self,
        ctx: &RouteCtx,
        phone: Option<crate::config_gate::PhoneSurface>,
        daemon_settings: bool,
    ) -> ApprovalFacts {
        if daemon_settings {
            // Only the internal settings worker can select this origin. It still
            // needs a response from the trusted phone.
            return ApprovalFacts {
                connection: ctx.connection_id.get(),
                owner_uid: true,
                desktop_app: false,
                attested_operator_app: false,
                os_prompt_available: false,
                phone,
                caller: crate::caller_identity::CallerIdentity::daemon_settings(),
            };
        }
        self.config_approval_facts_with_phone(ctx, phone).await
    }

    async fn config_approval_facts_with_phone(
        &self,
        ctx: &RouteCtx,
        phone: Option<crate::config_gate::PhoneSurface>,
    ) -> ApprovalFacts {
        let os_policy = self.config_surface_os_policy();
        let desktop = self
            .config_desktop_identity(ctx.connection_id)
            .await
            .unwrap_or(false);
        self.config_surface_facts(ctx, phone, desktop, os_policy)
            .await
    }

    async fn config_status_approval_facts(
        &self,
        ctx: &RouteCtx,
        phone: Option<crate::config_gate::PhoneSurface>,
    ) -> ApprovalFacts {
        let os_policy = self.config_surface_os_policy();
        #[cfg(feature = "dev-desktop-approval")]
        let desktop = self
            .config_desktop_identity(ctx.connection_id)
            .await
            .unwrap_or(false);
        #[cfg(not(feature = "dev-desktop-approval"))]
        let desktop = self.config_owner_connection(ctx.connection_id) && {
            #[cfg(test)]
            let trusted = self.config_runtime.as_ref().is_some_and(|owner| {
                owner.has_trusted_review_connection_for_test(ctx.connection_id)
            });
            #[cfg(not(test))]
            let trusted = false;
            trusted
                || self
                    .has_config_desktop_stamp_for_status(ctx.connection_id)
                    .await
        };
        self.config_surface_facts(ctx, phone, desktop, os_policy)
            .await
    }

    fn config_surface_os_policy(&self) -> bool {
        let os_policy = crate::config_gate::os_prompt_policy_present();
        #[cfg(any(test, feature = "test-support"))]
        let os_policy = os_policy
            || self
                .config_runtime
                .as_ref()
                .is_some_and(|owner| owner.os_prompt_policy_for_tests());
        os_policy
    }

    async fn config_surface_facts(
        &self,
        ctx: &RouteCtx,
        phone: Option<crate::config_gate::PhoneSurface>,
        desktop: bool,
        os_policy: bool,
    ) -> ApprovalFacts {
        ApprovalFacts {
            connection: ctx.connection_id.get(),
            owner_uid: self.config_owner_connection(ctx.connection_id),
            desktop_app: desktop,
            attested_operator_app: desktop && !cfg!(feature = "dev-desktop-approval"),
            os_prompt_available: config_os_prompt_available(
                self.forwarding.operator_confirms().config_gate_ready(),
                os_policy,
            ),
            phone,
            caller: self.resolve_caller(ctx.connection_id).await,
        }
    }

    // The caller holds Callosum's module gate while allocating its RPC or
    // committing approval. This snapshot grants nothing until revalidated there.
    async fn config_phone_surface(&self) -> Option<crate::config_gate::PhoneSurface> {
        self.config_phone_surface_checked(true, None).await
    }

    async fn config_phone_surface_snapshot(&self) -> Option<crate::config_gate::PhoneSurface> {
        self.config_phone_surface_checked(false, None).await
    }

    async fn config_phone_surface_checked(
        &self,
        content: bool,
        publication: Option<&crate::config_gate::runtime::Published>,
    ) -> Option<crate::config_gate::PhoneSurface> {
        if self.config_runtime.as_ref().is_some_and(|owner| {
            publication.map_or_else(|| owner.is_recovering(), |view| view.is_recovering())
        }) {
            return None;
        }
        if !self.operator_app_policy.settings_cards {
            return None;
        }
        let runtime = self.config_runtime.as_ref()?;
        let (_, registrations) = self.registry.list_modules_with_nonce_verification().ok()?;
        let (registration, verified) = registrations
            .into_iter()
            .find(|(registration, _)| registration.manifest.module_id == "callosum")?;
        let serves = |wanted| registration.control_ops.iter().any(|op| op == wanted);
        if !verified
            || !registration.ready
            || !serves(subc_protocol::consent::CONSENT_V1)
            || !serves(subc_protocol::consent::CONSENT_STRICT_V1)
        {
            return None;
        }
        let _spawn = self
            .supervisor
            .registration_spawn(registration.connection_id)?;
        if !self
            .forwarding
            .active_module_endpoint("callosum")
            .ok()
            .flatten()
            .is_some_and(|endpoint| endpoint.connection_id == registration.connection_id)
        {
            return None;
        }
        // Configuration approval requires a channel-bound phone launch.
        // Enabling configuration gating invalidates legacy launch nonces,
        // including an old registration whose process is still draining.
        let module = self.supervisor.get("callosum")?;
        let status = module.status().ok()?;
        let (spec, _) = module.configuration().ok()?;
        if !self.supervisor.registration_snapshot_is_current_live(
            &self.registry,
            "callosum",
            registration.connection_id,
            None,
        ) || !spec.reserved
            || !status.enabled
            || !status.process_alive
            || !status.registration_active
        {
            return None;
        }
        let connection = registration.connection_id;
        let approved = if content {
            runtime
                .on_blocking(move |owner| owner.approved_phone_entry(connection))
                .await
                .ok()??
        } else {
            if let Some(snapshot) = publication {
                runtime.polled_phone_entry_from(snapshot, connection)?
            } else {
                runtime.polled_phone_entry(connection)?
            }
        };
        if !approved.enabled || approved.module_spec() != spec {
            return None;
        }
        if content {
            let supervisor = self.supervisor.clone();
            let registry = self.registry.clone();
            if !runtime
                .on_blocking(move |_| {
                    Ok(supervisor
                        .registration_is_current_live(&registry, "callosum", connection, None))
                })
                .await
                .ok()?
            {
                return None;
            }
        }
        if !self.supervisor.registration_snapshot_is_current_live(
            &self.registry,
            "callosum",
            registration.connection_id,
            None,
        ) {
            return None;
        }
        Some(crate::config_gate::PhoneSurface {
            keeps_cards: serves(subc_protocol::consent::CONSENT_WAITS_V1),
            module_id: "callosum".into(),
            connection: connection.get(),
            spawn_generation: status.spawn_generation,
            enabled_by_policy: true,
            opted_in: true,
            approved_declaration: true,
            reserved: true,
            channel_registered: true,
            program_admitted: true,
            active_registration: true,
        })
    }

    async fn config_rpc(
        &self,
        runtime: &Arc<crate::config_gate::runtime::RuntimeOwner>,
        module: &str,
        expected_connection: ConnectionId,
        op: &str,
        bytes: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, GateError> {
        let gate = runtime.module_gate(module)?;
        let pending = {
            let _gate = gate.lock().await;
            let registration = self
                .registry
                .get_module(module)
                .map_err(|_| GateError::new("config_unavailable", "registry unavailable"))?
                .ok_or_else(|| {
                    GateError::new(
                        "module_review_unavailable",
                        format!("{module}: no active target"),
                    )
                })?;
            let pending = self
                .forwarding
                .begin_module_control_rpc_for(module, op, Instant::now() + CONFIG_REVIEW_TIMEOUT)
                .map_err(|_| {
                    GateError::new(
                        "module_review_unavailable",
                        format!("{module}: target unavailable"),
                    )
                })?;
            if pending.endpoint.connection_id != registration.connection_id
                || registration.connection_id != expected_connection
            {
                let _ = self
                    .forwarding
                    .cancel_module_control_rpc(pending.endpoint, pending.corr);
                return Err(GateError::new(
                    "not_delivery_target",
                    "registry and forwarding targets differ",
                ));
            }
            pending
        };
        let PendingModuleControlRpc {
            endpoint,
            module_sink,
            negotiated_ver,
            corr,
            receiver,
        } = pending;
        let mut guard = ModuleControlRpcGuard::new(self.forwarding.clone(), endpoint, corr);
        let deadline = Instant::now() + CONFIG_REVIEW_TIMEOUT;
        let frame = Frame::build_with_version(
            negotiated_ver,
            FrameType::Request,
            control_flags(),
            0,
            0,
            corr,
            bytes,
        )
        .map_err(|_| GateError::new("config_unavailable", "could not encode config request"))?;
        timeout_at(deadline, module_sink.send(frame))
            .await
            .map_err(|_| {
                GateError::new(
                    "config_review_timeout",
                    format!("{module}: config.review exceeded its 30-second deadline; plan remains unapproved"),
                )
            })?
            .map_err(|_| {
                GateError::new(
                    "module_review_unavailable",
                    format!("{module}: target disconnected"),
                )
            })?;
        let outcome = timeout_at(deadline, receiver)
            .await
            .map_err(|_| {
                GateError::new(
                    "config_review_timeout",
                    format!("{module}: config.review exceeded its 30-second deadline; plan remains unapproved"),
                )
            })?
            .map_err(|_| {
                GateError::new(
                    "module_review_unavailable",
                    format!("{module}: target disconnected"),
                )
            })?;
        guard.disarm();
        match outcome {
            ModuleControlRpcOutcome::RawResponse(bytes) => Ok(bytes),
            ModuleControlRpcOutcome::DeadlineElapsed => Err(GateError::new("config_review_timeout",format!("{module}: config.review exceeded its 30-second deadline; plan remains unapproved"))),
            _ => Err(GateError::new(
                "module_review_unavailable",
                format!("{module}: config request was not answered"),
            )),
        }
    }

    /// Execute only the presence part of an engine-selected challenge. The
    /// runtime owner still rechecks the inputs and surface before committing.
    pub async fn confirm_config_gate_presence(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        challenge: &ApprovalChallenge,
    ) -> PresenceDecision {
        self.ask_config_gate(ctx, frame, challenge)
            .await
            .as_ref()
            .map_or(
                PresenceDecision::Unavailable,
                PresenceDecision::from_operator_outcome,
            )
    }

    /// `None` for a challenge that isn't answered at this computer.
    async fn ask_config_gate(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        challenge: &ApprovalChallenge,
    ) -> Option<crate::operator_confirm::Outcome> {
        let mut question = challenge.question()?;
        if let Some(words) = self.config_runtime.as_ref().and_then(|owner| {
            owner.approval_words(challenge.attempt(), ctx.connection_id.get(), &question)
        }) {
            question.native = words;
        }
        let operation = if matches!(challenge, ApprovalChallenge::ProgramPrompt { .. }) {
            "config.approve_program"
        } else {
            "config.apply"
        };
        Some(
            self.ask_config_question(ctx, frame, (operation, question), None)
                .await,
        )
    }

    async fn ask_apply_presence(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        challenge: &ApplyChallenge,
    ) -> Option<crate::operator_confirm::Outcome> {
        match challenge {
            ApplyChallenge::Interactive(challenge) => {
                self.ask_config_gate(ctx, frame, challenge).await
            }
            ApplyChallenge::SettingsPresence {
                question,
                local_available,
                ..
            } => {
                let asked_by = question
                    .asked_by
                    .as_deref()
                    .unwrap_or(crate::privileged_prompt::UNIDENTIFIED_PROGRAM);
                let any_device = AnyDeviceContext::for_config_apply(
                    asked_by,
                    *local_available,
                    &self.forwarding,
                    &self.registry,
                    self.activity.as_ref(),
                );
                Some(
                    self.ask_config_question(
                        ctx,
                        frame,
                        ("config.apply", question.clone()),
                        Some(any_device),
                    )
                    .await,
                )
            }
            ApplyChallenge::WithoutPresence { .. } => None,
        }
    }

    async fn ask_config_question(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        question: (&'static str, crate::privileged_prompt::Question),
        any_device: Option<AnyDeviceContext>,
    ) -> crate::operator_confirm::Outcome {
        let caller = self.resolve_caller(ctx.connection_id).await;
        let key = crate::operator_confirm::DeclineKey::for_caller(&caller, ctx.connection_id);
        // The engine selects any tightening-only exemption before this step.
        // A presence challenge never consults legacy prompt policy or
        // operator-app shortcuts.
        self.forwarding
            .operator_confirms()
            .approve_config_gate(ctx, frame, question, caller.description(), key, any_device)
            .await
    }
}

/// An approval that didn't come isn't always a "no". Say what else it was, and
/// when it is worth trying again.
pub(super) fn explain_decline(
    error: GateError,
    outcome: &crate::operator_confirm::Outcome,
) -> GateError {
    let mut error = match outcome.not_a_no() {
        Some((message, detail)) if error.code == "approval_declined" => {
            GateError::new(&error.code, message).with_wire_detail(detail)
        }
        // Why this computer couldn't ask, where the person can change it: for
        // example an account without a password, or an earlier question that is still open.
        _ if error.code == "approval_surface_unavailable" => match outcome.what_to_change() {
            Some((reason, message)) => GateError::new(&error.code, message)
                .with_wire_detail(serde_json::json!({"reason": reason})),
            None => error,
        },
        _ => error,
    };
    if matches!(
        error.code.as_str(),
        "approval_declined" | "approval_surface_unavailable"
    ) {
        if let Some(cause) = outcome.cause(std::time::SystemTime::now()) {
            error.wire_detail =
                crate::causes::with_cause(error.wire_detail.map(|detail| *detail), cause)
                    .map(Box::new);
        }
    }
    error
}

fn config_os_prompt_available(provider_ready: bool, policy_present: bool) -> bool {
    provider_ready && policy_present
}

enum ConfigWake {
    None,
    Delivery,
}

async fn config_work<T: Send + 'static>(
    runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
    wake: ConfigWake,
    work: impl FnOnce(Arc<crate::config_gate::runtime::RuntimeOwner>) -> std::result::Result<T, GateError>
        + Send
        + 'static,
) -> std::result::Result<T, GateError> {
    runtime
        .on_blocking(move |owner| {
            let result = work(owner.clone());
            if matches!(wake, ConfigWake::Delivery) {
                owner.notify_delivery_changed();
            }
            result
        })
        .await
}

pub(super) fn config_error_frame(frame: &Frame, error: GateError) -> Result<Frame, RouterError> {
    control_error_body_frame(
        frame,
        ErrorBody {
            code: error.code,
            message: error.detail,
            detail: error.wire_detail.map(|detail| *detail),
        },
    )
}

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod desktop_tests;
