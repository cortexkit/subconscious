//! Typed channel-0 calls for the supervisor's read and lifecycle operations:
//! cached health, a fresh health probe, provenance, routes, processes, logs,
//! retained stderr and exits, the server description, restart, stop and start,
//! the checked rescan that previews or applies a config, and approval for
//! module control on the current connection.
//!
//! Each unary attempt sends one `ClientControlRequest` and decodes the matching
//! `ClientControlResponse` variant. A daemon refusal comes back as
//! [`CallError::Module`], so its code is readable through [`CallError::code`].
//!
//! Reads are retried on transport failures until the consumer's call deadline,
//! like [`SubcConsumer::supervisor_list`]: sending a read twice changes
//! nothing. Restart and enable/disable are sent once and never retried, because
//! a request whose outcome is unknown may already have restarted or stopped the
//! module, and repeating it would do so a second time.

use std::sync::Arc;

use subc_control::{
    operator_prompt::ServerDescribeReply, ops, CapabilityRequirementStatus, ChildMemoryKind,
    ClientControlRequest, ClientControlResponse, RescanExpect,
    SupervisorAuthorizeModuleControlReply, SupervisorAuthorizeModuleControlRequest,
    SupervisorDaemonProvenance, SupervisorDrainNowReply, SupervisorDrainNowRequest,
    SupervisorHealthEntry, SupervisorHealthProbeReply, SupervisorHealthReports, SupervisorLogEvent,
    SupervisorLogOptions, SupervisorLogPage, SupervisorLogPush, SupervisorModuleProvenance,
    SupervisorProcess, SupervisorRescanResult, SupervisorRouteModule,
};
use tokio::{sync::Semaphore, time::Instant};

use super::{
    check_request_body, is_retryable_catalog_transport_error, AdmissionClass, CallError, Priority,
    RoutePermit, SubcConsumer, Subscription, SubscriptionEnd, SubscriptionSend, TerminalFrame,
    DEFAULT_SUBSCRIPTION_EVENT_BUFFER, OPERATOR_RESPONSE_BUDGET,
};

/// The stored health records `supervisor.health` answers with.
#[derive(Debug, Clone, PartialEq)]
pub struct SupervisorHealthResponse {
    pub generation: u64,
    pub modules: Vec<SupervisorHealthEntry>,
}

/// Daemon and module provenance from `supervisor.provenance`.
#[derive(Debug, Clone, PartialEq)]
pub struct SupervisorProvenanceResponse {
    pub daemon: SupervisorDaemonProvenance,
    pub modules: Vec<SupervisorModuleProvenance>,
}

/// The daemon's description of itself from `server.describe`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ServerDescription {
    pub protocol_ver: u8,
    pub subc_ops: Vec<String>,
    pub capabilities: Vec<String>,
    pub connected_clients: u64,
    pub counters: Option<serde_json::Value>,
    pub build_git_sha: Option<String>,
    pub build_lock_digest: Option<String>,
    pub capability_requirements: Vec<CapabilityRequirementStatus>,
    /// Absent from daemons that predate the field.
    pub machine_id: Option<String>,
    /// The installation's salted system fingerprint, when known.
    pub system: Option<String>,
    /// When this computer most recently took the old one's place.
    pub counts_since_ms: Option<u64>,
    /// When this computer most recently took back its place after being replaced.
    pub counts_again_ms: Option<u64>,
    /// The configuration file the daemon reads, as the daemon names it (never
    /// canonicalized). Absent when the daemon predates the field, was started
    /// without a reloadable config file, or reads a relative path.
    pub config_path: Option<std::path::PathBuf>,
    /// The daemon's last measurement of the volume holding its data folder.
    /// Absent when the daemon predates the field, has not sampled yet, or its
    /// last read failed, so absence is not a healthy reading.
    pub disk: Option<subc_control::disk::DiskStatus>,
    /// Whether "Verify it's you" can be asked on the daemon's computer, with a
    /// finished sentence for the person if not. Reading it asks nobody. Absent
    /// when the daemon predates the field or couldn't read it in time; go on
    /// then, and let the request itself answer.
    pub operator_prompt: Option<subc_control::operator_prompt::OperatorPrompt>,
}

/// A module's retained stderr from `supervisor.stderr_tail`.
#[derive(Debug, Clone, PartialEq)]
pub struct StderrTailResponse {
    pub module_id: String,
    pub tail: subc_control::StderrTail,
}

/// A module's process census from `supervisor.processes`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SupervisorProcessesResponse {
    pub module_id: String,
    pub measured_at_ms: u64,
    /// The module's state when it is not running and the census is empty.
    pub state: Option<String>,
    /// The kind of memory measured for each process, not for the container.
    pub memory_kind: Option<ChildMemoryKind>,
    pub processes: Vec<SupervisorProcess>,
    pub truncated: bool,
}

/// A page of a module's merged log files and captured stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SupervisorLogsResponse {
    pub module_id: String,
    pub page: SupervisorLogPage,
}

/// A held `supervisor.logs_subscribe` request. Dropping it sends a best-effort
/// cancellation.
pub struct SupervisorLogsSubscription {
    inner: Subscription,
    finished: bool,
}

impl SupervisorLogsSubscription {
    /// Yield the initial snapshot and then live lines, skipping unknown event kinds.
    /// Queued events are delivered before the terminal outcome. A clean daemon end,
    /// module removal, or local cancellation returns `Ok(None)`; other failures
    /// return an error. Every read after the terminal outcome returns `Ok(None)`.
    pub async fn next(&mut self) -> Result<Option<SupervisorLogPush>, CallError> {
        if self.finished {
            return Ok(None);
        }
        while let Some(body) = self.inner.events().recv().await {
            let push = serde_json::from_slice::<SupervisorLogPush>(&body).map_err(|err| {
                self.finished = true;
                let _ = self.inner.unsubscribe();
                CallError::invalid_response(format!(
                    "failed to decode supervisor.logs_subscribe event: {err}"
                ))
            })?;
            if matches!(
                push.event,
                SupervisorLogEvent::Snapshot | SupervisorLogEvent::Line
            ) {
                return Ok(Some(push));
            }
        }
        let terminal = self.inner.closed().await;
        self.finished = true;
        match terminal {
            Err(CallError::Module(body)) if body.code == "module_removed" => Ok(None),
            result => result.map(|()| None),
        }
    }

    /// Observe the terminal outcome without draining events. A daemon's
    /// `module_removed` code is still available here as a [`SubscriptionEnd::Error`].
    pub async fn ended(&mut self) -> SubscriptionEnd {
        self.inner.ended().await
    }

    /// Cancel the held request so the daemon can release its watch slot.
    pub fn unsubscribe(&self) -> Result<(), CallError> {
        self.inner.unsubscribe()
    }
}

/// One module's fresh health probe from `supervisor.health_probe`: the
/// module's whole metrics object, which the cached `supervisor.health` view
/// may have replaced with a size marker.
#[derive(Debug, Clone, PartialEq)]
pub struct HealthProbeResponse {
    pub module_id: String,
    pub status: subc_protocol::session::HealthStatus,
    pub detail: Option<String>,
    pub metrics: Option<serde_json::Value>,
    /// The module's plain sentence for a person, when it sent one that passed
    /// the daemon's summary rule.
    pub summary: Option<String>,
}

/// The daemon's acknowledgement of a lifecycle request: whether it changed
/// anything. `applied: false` means the module was already in the requested
/// state, not that the request failed (a failure is an error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorAck {
    pub module_id: String,
    pub applied: bool,
}

impl SubcConsumer {
    /// Ask for approval to control modules on this connection
    /// (`supervisor.authorize_module_control`). When approval is disabled, the
    /// daemon replies with `required: false` without prompting. Otherwise each
    /// call asks again, and an approval expires after the returned lifetime or
    /// when this connection closes, whichever comes first.
    ///
    /// The deadline includes the operator response budget. The request is never
    /// retried: the daemon may already have prompted even if its reply was lost.
    pub async fn supervisor_authorize_module_control(
        &self,
    ) -> Result<SupervisorAuthorizeModuleControlReply, CallError> {
        const OP: &str = ops::SUPERVISOR_AUTHORIZE_MODULE_CONTROL;
        let deadline = Instant::now()
            + self
                .shared
                .opts
                .call_timeout
                .saturating_add(OPERATOR_RESPONSE_BUDGET);
        let body = serde_json::to_vec(&SupervisorAuthorizeModuleControlRequest::Authorize {})
            .map_err(|err| CallError::not_sent(format!("failed to encode {OP}: {err}")))?;
        match self.shared.control_call(body, deadline).await? {
            TerminalFrame::Response { body, .. } => serde_json::from_slice(&body).map_err(|err| {
                CallError::invalid_response(format!("failed to decode {OP} response: {err}"))
            }),
            TerminalFrame::Error { body, .. } => Err(CallError::Module(body)),
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(format!(
                "{OP} returned StreamEnd"
            ))),
        }
    }

    /// Send one control request and return the daemon's decoded reply.
    /// `retry` repeats transport failures until the call deadline; only reads
    /// pass it.
    async fn control_request<T: serde::de::DeserializeOwned>(
        &self,
        request: &impl serde::Serialize,
        op: &str,
        retry: bool,
    ) -> Result<T, CallError> {
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        let body = serde_json::to_vec(request)
            .map_err(|err| CallError::not_sent(format!("failed to encode {op}: {err}")))?;
        let mut attempt = 0usize;
        loop {
            attempt = attempt.saturating_add(1);
            match self.shared.control_call(body.clone(), deadline).await {
                Ok(TerminalFrame::Response { body, .. }) => {
                    return serde_json::from_slice(&body).map_err(|err| {
                        CallError::invalid_response(format!(
                            "failed to decode {op} response: {err}"
                        ))
                    });
                }
                Ok(TerminalFrame::Error { body, .. }) => return Err(CallError::Module(body)),
                Ok(TerminalFrame::StreamEnd) => {
                    return Err(CallError::invalid_response(format!(
                        "{op} returned StreamEnd"
                    )));
                }
                Err(err)
                    if retry
                        && is_retryable_catalog_transport_error(&err)
                        && Instant::now() < deadline =>
                {
                    let delay = self.shared.jittered(
                        self.shared
                            .opts
                            .reconnect_backoff
                            .delay_after_attempt(attempt),
                    );
                    self.shared.sleep_until_retry(deadline, delay).await?;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// The supervisor's stored health record for every module
    /// (`supervisor.health`). Answered from the daemon's cache; nothing is
    /// probed.
    pub async fn supervisor_health(&self) -> Result<SupervisorHealthResponse, CallError> {
        const OP: &str = "supervisor.health";
        match self
            .control_request(&ClientControlRequest::SupervisorHealth {}, OP, true)
            .await?
        {
            ClientControlResponse::SupervisorHealth {
                generation,
                modules,
            } => Ok(SupervisorHealthResponse {
                generation,
                modules,
            }),
            _ => Err(unexpected(OP)),
        }
    }

    /// Return the daemon's observation beside each module's own cached report.
    /// Use [`Self::supervisor_health`] if you don't need the observation.
    pub async fn supervisor_health_reports(&self) -> Result<SupervisorHealthReports, CallError> {
        self.control_request(
            &ClientControlRequest::SupervisorHealth {},
            "supervisor.health",
            true,
        )
        .await
    }

    /// Daemon and module provenance (`supervisor.provenance`), for every
    /// module or only `module_id`.
    pub async fn supervisor_provenance(
        &self,
        module_id: Option<String>,
    ) -> Result<SupervisorProvenanceResponse, CallError> {
        const OP: &str = "supervisor.provenance";
        match self
            .control_request(
                &ClientControlRequest::SupervisorProvenance { module_id },
                OP,
                true,
            )
            .await?
        {
            ClientControlResponse::SupervisorProvenance { daemon, modules } => {
                Ok(SupervisorProvenanceResponse { daemon, modules })
            }
            _ => Err(unexpected(OP)),
        }
    }

    /// The live routes each module serves (`supervisor.routes`): every
    /// module's when `module_id` is `None`, otherwise only that module's.
    pub async fn supervisor_routes(
        &self,
        module_id: Option<String>,
    ) -> Result<Vec<SupervisorRouteModule>, CallError> {
        const OP: &str = "supervisor.routes";
        match self
            .control_request(
                &ClientControlRequest::SupervisorRoutes { module_id },
                OP,
                true,
            )
            .await?
        {
            ClientControlResponse::SupervisorRoutes { modules } => Ok(modules),
            _ => Err(unexpected(OP)),
        }
    }

    /// The module's retained stderr (`supervisor.stderr_tail`), oldest entry
    /// first, capped by `max_lines` and `max_bytes` when given.
    pub async fn supervisor_stderr_tail(
        &self,
        module_id: impl Into<String>,
        max_lines: Option<u32>,
        max_bytes: Option<u32>,
    ) -> Result<StderrTailResponse, CallError> {
        const OP: &str = "supervisor.stderr_tail";
        match self
            .control_request(
                &ClientControlRequest::SupervisorStderrTail {
                    module_id: module_id.into(),
                    max_lines,
                    max_bytes,
                },
                OP,
                true,
            )
            .await?
        {
            ClientControlResponse::SupervisorStderrTail { module_id, tail } => {
                Ok(StderrTailResponse { module_id, tail })
            }
            _ => Err(unexpected(OP)),
        }
    }

    /// Read the current process census for a supervised module (`supervisor.processes`).
    /// A stopped module returns an empty census. A running module without a census
    /// returns `resources_unavailable` rather than an empty census.
    pub async fn supervisor_processes(
        &self,
        module_id: impl Into<String>,
    ) -> Result<SupervisorProcessesResponse, CallError> {
        match self
            .control_request(
                &ClientControlRequest::SupervisorProcesses {
                    module_id: module_id.into(),
                },
                ops::SUPERVISOR_PROCESSES,
                true,
            )
            .await?
        {
            ClientControlResponse::SupervisorProcesses {
                module_id,
                measured_at_ms,
                state,
                memory_kind,
                processes,
                truncated,
            } => Ok(SupervisorProcessesResponse {
                module_id,
                measured_at_ms,
                state,
                memory_kind,
                processes,
                truncated,
            }),
            _ => Err(unexpected(ops::SUPERVISOR_PROCESSES)),
        }
    }

    /// Read a page of merged log files and captured stderr (`supervisor.logs`),
    /// oldest first within the page. Pass the returned `page.before` with the
    /// same filters to read older lines.
    pub async fn supervisor_logs(
        &self,
        module_id: impl Into<String>,
        options: SupervisorLogOptions,
        before: Option<String>,
    ) -> Result<SupervisorLogsResponse, CallError> {
        match self
            .control_request(
                &ClientControlRequest::SupervisorLogs {
                    module_id: module_id.into(),
                    options,
                    before,
                },
                ops::SUPERVISOR_LOGS,
                true,
            )
            .await?
        {
            ClientControlResponse::SupervisorLogs { module_id, page } => {
                Ok(SupervisorLogsResponse { module_id, page })
            }
            _ => Err(unexpected(ops::SUPERVISOR_LOGS)),
        }
    }

    /// Follow a module's merged logs on channel 0, starting with a snapshot.
    /// Restarts and log rollover keep the watch open; module removal or a lost
    /// connection ends it. The daemon limits each connection to 24 log watches
    /// and reports `log_watch_limit` when it refuses another one.
    pub async fn supervisor_logs_subscribe(
        &self,
        module_id: impl Into<String>,
        options: SupervisorLogOptions,
    ) -> Result<SupervisorLogsSubscription, CallError> {
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        let body = serde_json::to_vec(&ClientControlRequest::SupervisorLogsSubscribe {
            module_id: module_id.into(),
            options,
        })
        .map_err(|err| {
            CallError::not_sent(format!(
                "failed to encode {}: {err}",
                ops::SUPERVISOR_LOGS_SUBSCRIBE
            ))
        })?;
        check_request_body(&body)?;
        loop {
            self.shared.ensure_connected_for_call(deadline).await?;
            // Channel 0 has no route window. The daemon enforces its log watch
            // limit, and the subscription holds its own permit until it ends.
            let permit = Arc::new(Semaphore::new(1))
                .acquire_owned()
                .await
                .map_err(|_| CallError::not_sent("log subscription permit closed"))?;
            match self
                .shared
                .send_subscription(SubscriptionSend {
                    expected_handle: None,
                    channel: 0,
                    epoch: 0,
                    body: body.clone(),
                    priority: Priority::Interactive,
                    admission_class: AdmissionClass::Normal,
                    event_buffer: DEFAULT_SUBSCRIPTION_EVENT_BUFFER,
                    deadline,
                    permit: RoutePermit::legacy(permit),
                })
                .await
            {
                Ok(inner) => {
                    return Ok(SupervisorLogsSubscription {
                        inner,
                        finished: false,
                    })
                }
                Err(err) if err.is_not_sent() && Instant::now() < deadline => continue,
                Err(err) => return Err(err),
            }
        }
    }

    /// The same question as [`Self::supervisor_health_probe`], with the causes in
    /// the module's answer.
    pub async fn supervisor_health_probe_reply(
        &self,
        module_id: impl Into<String>,
    ) -> Result<SupervisorHealthProbeReply, CallError> {
        self.control_request(
            &ClientControlRequest::SupervisorHealthProbe {
                module_id: module_id.into(),
            },
            "supervisor.health_probe",
            true,
        )
        .await
    }

    /// Asks one module for its health now (`supervisor.health_probe`), the
    /// probe `ck health <id>` sends. Unlike the cached view, the metrics are
    /// complete.
    pub async fn supervisor_health_probe(
        &self,
        module_id: impl Into<String>,
    ) -> Result<HealthProbeResponse, CallError> {
        const OP: &str = "supervisor.health_probe";
        match self
            .control_request(
                &ClientControlRequest::SupervisorHealthProbe {
                    module_id: module_id.into(),
                },
                OP,
                true,
            )
            .await?
        {
            ClientControlResponse::SupervisorHealthProbe {
                module_id,
                status,
                detail,
                metrics,
                summary,
            } => Ok(HealthProbeResponse {
                module_id,
                status,
                detail,
                metrics,
                summary,
            }),
            _ => Err(unexpected(OP)),
        }
    }

    /// The module's retained process exits (`supervisor.terminals`), with
    /// what the supervisor did after each.
    pub async fn supervisor_terminals(
        &self,
        module_id: impl Into<String>,
    ) -> Result<subc_control::TerminalHistory, CallError> {
        const OP: &str = "supervisor.terminals";
        match self
            .control_request(
                &ClientControlRequest::SupervisorTerminals {
                    module_id: module_id.into(),
                },
                OP,
                true,
            )
            .await?
        {
            ClientControlResponse::SupervisorTerminals { terminals, .. } => Ok(terminals),
            _ => Err(unexpected(OP)),
        }
    }

    /// The daemon's description of itself (`server.describe`).
    pub async fn server_describe(&self) -> Result<ServerDescription, CallError> {
        const OP: &str = "server.describe";
        let reply: ServerDescribeReply = self
            .control_request(&ClientControlRequest::ServerDescribe {}, OP, true)
            .await?;
        match reply.describe {
            ClientControlResponse::ServerDescribe {
                protocol_ver,
                subc_ops,
                capabilities,
                connected_clients,
                counters,
                build_git_sha,
                build_lock_digest,
                capability_requirements,
                machine_id,
                config_path,
                disk,
                ..
            } => Ok(ServerDescription {
                protocol_ver,
                subc_ops,
                capabilities,
                connected_clients,
                counters,
                build_git_sha,
                build_lock_digest,
                capability_requirements,
                machine_id,
                system: reply.machine.system,
                counts_since_ms: reply.machine.counts_since_ms,
                counts_again_ms: reply.machine.counts_again_ms,
                config_path,
                disk: disk.map(|disk| *disk),
                operator_prompt: reply.operator_prompt,
            }),
            _ => Err(unexpected(OP)),
        }
    }

    /// Restart one module (`supervisor.restart`), the request `ck module
    /// restart` sends. `drain_timeout_ms` overrides the module's drain budget
    /// for this restart; `None` keeps the configured one. Sent once, never
    /// retried.
    pub async fn supervisor_restart(
        &self,
        module_id: impl Into<String>,
        drain_timeout_ms: Option<u64>,
    ) -> Result<SupervisorAck, CallError> {
        let request = ClientControlRequest::SupervisorRestart {
            module_id: module_id.into(),
            drain_timeout_ms,
        };
        self.lifecycle(&request, "supervisor.restart").await
    }

    /// End the time that a restarting module has to finish its accepted work
    /// (`supervisor.drain_now`), so that it restarts at once. The reply says
    /// whether there was such a time left to end; no other restart is started.
    ///
    /// Offer it only when `server.describe` lists the op: an older daemon
    /// refuses it with `unknown_control_op`. Sent once, never retried.
    pub async fn supervisor_drain_now(
        &self,
        module_id: impl Into<String>,
    ) -> Result<SupervisorDrainNowReply, CallError> {
        let request = SupervisorDrainNowRequest::new(module_id);
        self.control_request(&request, SupervisorDrainNowRequest::OP, false)
            .await
    }

    /// Sends `supervisor.set_enabled` for one module: `enabled: true` starts
    /// it and `false` stops it, the same request `ck module start` and
    /// `ck module stop` send. This method sends the request once and never
    /// retries it.
    pub async fn supervisor_set_enabled(
        &self,
        module_id: impl Into<String>,
        enabled: bool,
    ) -> Result<SupervisorAck, CallError> {
        let request = ClientControlRequest::SupervisorSetEnabled {
            module_id: module_id.into(),
            enabled,
        };
        self.lifecycle(&request, "supervisor.set_enabled").await
    }

    /// Sends `supervisor.rescan_checked` and returns the daemon's rescan
    /// result. With `preview: true` and the full candidate config text, the
    /// daemon previews that text and writes nothing; the result carries what
    /// each module would do and the `expect` value an apply must send. With
    /// `preview: false` and that `expect`, the daemon applies its config file
    /// only if the file and its staged state still match the preview. Any
    /// other combination is refused by the daemon. A refusal, such as
    /// `invalid_daemon_config` for a candidate the daemon can't load, comes
    /// back as [`CallError::Module`].
    ///
    /// Send this only to a daemon whose `server.describe` lists
    /// `rescan-candidate-preview/v1`. A preview is retried on transport
    /// failures like the other reads; an apply is sent once and never retried,
    /// because one whose outcome is unknown may already have applied.
    pub async fn supervisor_rescan_checked(
        &self,
        preview: bool,
        candidate: Option<String>,
        expect: Option<RescanExpect>,
    ) -> Result<SupervisorRescanResult, CallError> {
        const OP: &str = "supervisor.rescan_checked";
        let request = ClientControlRequest::SupervisorRescanChecked {
            preview,
            candidate,
            expect,
        };
        match self.control_request(&request, OP, preview).await? {
            ClientControlResponse::SupervisorRescan { result } => Ok(result),
            _ => Err(unexpected(OP)),
        }
    }

    async fn lifecycle(
        &self,
        request: &ClientControlRequest,
        op: &str,
    ) -> Result<SupervisorAck, CallError> {
        match self.control_request(request, op, false).await? {
            ClientControlResponse::SupervisorAck { module_id, applied } => {
                Ok(SupervisorAck { module_id, applied })
            }
            _ => Err(unexpected(op)),
        }
    }
}

fn unexpected(op: &str) -> CallError {
    CallError::invalid_response(format!("{op} returned an unexpected control response"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use serde_json::{json, Value};
    use subc_control::{
        SupervisorHealthStatus, SupervisorLogLevel, SupervisorLogSource, SupervisorProcessRole,
        SupervisorRouteModule,
    };
    use subc_protocol::{ErrorBody, Flags, Frame, FrameType, Priority};
    use tokio::sync::mpsc;

    use super::super::{dispatch_frame, ConsumerOptions, Shared};
    use super::*;

    fn consumer() -> (
        SubcConsumer,
        Arc<Shared>,
        mpsc::Receiver<super::super::WriteCommand>,
    ) {
        let shared = Arc::new(Shared::new(
            PathBuf::from("/tmp/does-not-exist"),
            ConsumerOptions::default(),
        ));
        let (writer, rx) = mpsc::channel(1);
        shared.lock_inner().writer = Some(writer);
        shared.lock_inner().daemon_ver = "0.39.0".into();
        (
            SubcConsumer {
                shared: Arc::clone(&shared),
            },
            shared,
            rx,
        )
    }

    fn frame(kind: FrameType, corr: u64, body: Vec<u8>) -> Frame {
        Frame::build(
            kind,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            corr,
            body,
        )
        .unwrap()
    }

    fn read_sample(tag: &str) -> Value {
        include_str!("../../../../vectors/supervisor-reads-v1/samples.jsonl")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|sample| sample["tag"] == tag)
            .unwrap_or_else(|| panic!("missing supervisor read sample {tag}"))
    }

    async fn dispatch_sample(shared: &Arc<Shared>, request: &Frame, tag: &str) {
        let sample = read_sample(tag);
        assert_eq!(request.header.ty, FrameType::Request);
        assert_eq!(request.header.channel, 0);
        assert_eq!(request.header.epoch, 0);
        assert_eq!(
            serde_json::from_slice::<Value>(&request.body).unwrap(),
            sample["request"],
        );
        let kind = match sample["frame"].as_str().unwrap() {
            "response" => FrameType::Response,
            "stream_data" => FrameType::StreamData,
            "error" => FrameType::Error,
            kind => panic!("unexpected sample frame type {kind}"),
        };
        let body = serde_json::to_vec(&sample["body"]).unwrap();
        assert!(dispatch_frame(shared, 1, frame(kind, request.header.corr, body)).await);
    }

    fn log_options(limit: u32) -> SupervisorLogOptions {
        SupervisorLogOptions {
            levels: Some(vec![SupervisorLogLevel::Warn]),
            text: Some("TIMEOUT".into()),
            limit: Some(limit),
        }
    }

    #[tokio::test]
    async fn health_sends_its_op_and_returns_the_entries() {
        let (consumer, shared, mut rx) = consumer();
        let call = tokio::spawn(async move { consumer.supervisor_health().await });
        let command = rx.recv().await.expect("a channel-0 request");
        assert_eq!(command.frame.header.channel, 0);
        let body: serde_json::Value = serde_json::from_slice(&command.frame.body).unwrap();
        assert_eq!(body["op"], "supervisor.health");
        let reply = serde_json::json!({
            "op": "supervisor.health",
            "generation": 7,
            "modules": [{
                "module_id": "broca",
                "status": "degraded",
                "detail": "provider throttled",
                "metrics": {"headline": ["runs"], "runs": 3},
                "consecutive_failures": 0
            }]
        });
        let corr = command.frame.header.corr;
        let reply = serde_json::to_vec(&reply).unwrap();
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
        let health = call.await.unwrap().unwrap();
        assert_eq!(health.generation, 7);
        assert_eq!(health.modules[0].status, SupervisorHealthStatus::Degraded);
        assert_eq!(
            health.modules[0].detail.as_deref(),
            Some("provider throttled")
        );
    }

    #[tokio::test]
    async fn health_reports_reads_observed_health_without_changing_the_legacy_call() {
        let (consumer, shared, mut rx) = consumer();
        let reply = serde_json::json!({
            "op":"supervisor.health", "generation":7,
            "modules":[{
                "module_id":"example", "status":"failing", "consecutive_failures":0,
                "observed": {
                    "state":"unhealthy", "reason":"not_ready", "since_ms":123,
                    "counts":subc_control::ObservedReplyCounts::default(), "module_status":"ok"
                }
            }]
        });
        let answer = async {
            for _ in 0..2 {
                let command = rx.recv().await.unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&command.frame.body).unwrap(),
                    serde_json::json!({"op":"supervisor.health"})
                );
                let body = serde_json::to_vec(&reply).unwrap();
                assert!(
                    dispatch_frame(
                        &shared,
                        1,
                        frame(FrameType::Response, command.frame.header.corr, body)
                    )
                    .await
                );
            }
        };
        let call = async {
            let legacy = consumer.supervisor_health().await.unwrap();
            let extended = consumer.supervisor_health_reports().await.unwrap();
            (legacy, extended)
        };
        let ((legacy, extended), ()) = tokio::join!(call, answer);
        assert_eq!(extended.generation(), legacy.generation);
        assert_eq!(extended.modules()[0].entry(), &legacy.modules[0]);
        assert_eq!(
            extended.modules()[0].observed().unwrap().module_status,
            Some(SupervisorHealthStatus::Ok)
        );
    }

    #[tokio::test]
    async fn routes_and_describe_decode_their_replies() {
        let (consumer, shared, mut rx) = consumer();
        let consumer = Arc::new(consumer);
        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move { c.supervisor_routes(Some("broca".into())).await });
        let command = rx.recv().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&command.frame.body).unwrap();
        assert_eq!(body["op"], "supervisor.routes");
        assert_eq!(body["module_id"], "broca");
        let reply = serde_json::to_vec(&ClientControlResponse::SupervisorRoutes {
            modules: vec![SupervisorRouteModule {
                module_id: "broca".into(),
                routes: vec![],
            }],
        })
        .unwrap();
        let corr = command.frame.header.corr;
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
        assert_eq!(call.await.unwrap().unwrap()[0].module_id, "broca");

        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move { c.server_describe().await });
        let command = rx.recv().await.unwrap();
        let reply = serde_json::json!({
            "op": "server.describe",
            "protocol_ver": 1,
            "subc_ops": [],
            "capabilities": [],
            "connected_clients": 12,
            "machine_id": "4f1a9c2e7b3d40c8"
        });
        let corr = command.frame.header.corr;
        let reply = serde_json::to_vec(&reply).unwrap();
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
        let described = call.await.unwrap().unwrap();
        assert_eq!(described.connected_clients, 12);
        assert_eq!(described.machine_id.as_deref(), Some("4f1a9c2e7b3d40c8"));
        assert_eq!(described.config_path, None, "an older daemon sends no path");
        assert_eq!(described.disk, None, "an older daemon sends no disk status");

        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move { c.server_describe().await });
        let command = rx.recv().await.unwrap();
        let reply = serde_json::json!({
            "op": "server.describe",
            "protocol_ver": 1,
            "subc_ops": [],
            "capabilities": ["rescan-candidate-preview/v1"],
            "connected_clients": 1,
            "config_path": "/Users/alex/.config/cortexkit/subc.jsonc",
            "disk": {
                "path": "/Users/alex/.local/share/cortexkit",
                "available_bytes": 1073741824,
                "total_bytes": 494384795648_u64,
                "low": true,
                "checked_at_ms": 1796073316000_u64
            }
        });
        let corr = command.frame.header.corr;
        let reply = serde_json::to_vec(&reply).unwrap();
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
        let described = call.await.unwrap().unwrap();
        assert_eq!(
            described.config_path.as_deref(),
            Some(std::path::Path::new(
                "/Users/alex/.config/cortexkit/subc.jsonc"
            ))
        );
        let disk = described.disk.expect("disk status");
        assert!(disk.low);
        assert_eq!(disk.available_bytes, 1073741824);
        assert_eq!(disk.checked_at_ms, 1796073316000);
    }

    #[tokio::test]
    async fn restart_returns_the_ack_and_a_refusal_keeps_its_code() {
        let (consumer, shared, mut rx) = consumer();
        let consumer = Arc::new(consumer);
        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move { c.supervisor_restart("broca", None).await });
        let command = rx.recv().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&command.frame.body).unwrap();
        assert_eq!(body["op"], "supervisor.restart");
        assert_eq!(body["module_id"], "broca");
        assert!(body.get("drain_timeout_ms").is_none());
        let reply = serde_json::to_vec(&ClientControlResponse::SupervisorAck {
            module_id: "broca".into(),
            applied: true,
        })
        .unwrap();
        let corr = command.frame.header.corr;
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
        assert_eq!(
            call.await.unwrap().unwrap(),
            SupervisorAck {
                module_id: "broca".into(),
                applied: true
            }
        );

        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move { c.supervisor_set_enabled("broca", false).await });
        let command = rx.recv().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&command.frame.body).unwrap();
        assert_eq!(body["op"], "supervisor.set_enabled");
        assert_eq!(body["enabled"], false);
        let refusal = serde_json::to_vec(&ErrorBody {
            code: "module_reserved".into(),
            message: "refused by the test".into(),
            detail: None,
        })
        .unwrap();
        let corr = command.frame.header.corr;
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Error, corr, refusal)).await);
        assert_eq!(
            call.await.unwrap().unwrap_err().code(),
            Some("module_reserved")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn drain_now_returns_whether_it_ended_anything_and_a_refusal_keeps_its_code() {
        let (consumer, shared, mut rx) = consumer();
        let consumer = Arc::new(consumer);
        for ended in [true, false] {
            let c = Arc::clone(&consumer);
            let call = tokio::spawn(async move { c.supervisor_drain_now("broca").await });
            let command = rx.recv().await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&command.frame.body).unwrap();
            assert_eq!(
                body,
                serde_json::json!({"op": "supervisor.drain_now", "module_id": "broca"})
            );
            let expected = SupervisorDrainNowReply::new("broca", ended);
            let reply = serde_json::to_vec(&expected).unwrap();
            let corr = command.frame.header.corr;
            assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
            assert_eq!(call.await.unwrap().unwrap(), expected);
        }

        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move { c.supervisor_drain_now("broca").await });
        let command = rx.recv().await.unwrap();
        let refusal = serde_json::to_vec(&ErrorBody {
            code: "unknown_control_op".into(),
            message: "refused by the test".into(),
            detail: None,
        })
        .unwrap();
        let corr = command.frame.header.corr;
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Error, corr, refusal)).await);
        assert_eq!(
            call.await.unwrap().unwrap_err().code(),
            Some("unknown_control_op")
        );
        assert!(rx.try_recv().is_err(), "it's sent once");
    }

    #[tokio::test(start_paused = true)]
    async fn authorize_module_control_decodes_both_replies_and_waits_for_the_prompt() {
        let (consumer, shared, mut rx) = consumer();
        let call = tokio::spawn(async move {
            let first = consumer
                .supervisor_authorize_module_control()
                .await
                .unwrap();
            let second = consumer
                .supervisor_authorize_module_control()
                .await
                .unwrap();
            (first, second)
        });
        for required in [false, true] {
            let command = rx.recv().await.unwrap();
            assert_eq!(command.frame.header.channel, 0);
            assert_eq!(command.frame.header.ty, FrameType::Request);
            assert_eq!(
                serde_json::from_slice::<Value>(&command.frame.body).unwrap(),
                json!({"op":"supervisor.authorize_module_control"})
            );
            let mut reply = json!({
                "op":"supervisor.authorize_module_control", "required":required,
                "future_extension":true
            });
            if required {
                tokio::time::advance(std::time::Duration::from_secs(319)).await;
                reply["expires_in_ms"] = json!(1_799_000);
            }
            assert!(
                dispatch_frame(
                    &shared,
                    1,
                    frame(
                        FrameType::Response,
                        command.frame.header.corr,
                        serde_json::to_vec(&reply).unwrap(),
                    ),
                )
                .await
            );
        }
        let (not_required, approved) = call.await.unwrap();
        assert_eq!(
            not_required,
            SupervisorAuthorizeModuleControlReply::not_required()
        );
        assert_eq!(
            approved,
            SupervisorAuthorizeModuleControlReply::approved(1_799_000)
        );
    }

    #[tokio::test]
    async fn authorize_module_control_preserves_refusals_and_does_not_retry_lost_reply() {
        let (consumer, shared, mut rx) = consumer();
        let consumer = Arc::new(consumer);
        for code in [
            "operator_declined",
            "operator_presence_unavailable",
            "unknown_control_op",
        ] {
            let c = Arc::clone(&consumer);
            let call = tokio::spawn(async move { c.supervisor_authorize_module_control().await });
            let command = rx.recv().await.unwrap();
            let body = serde_json::to_vec(&ErrorBody::new(code, "refused")).unwrap();
            assert!(
                dispatch_frame(
                    &shared,
                    1,
                    frame(FrameType::Error, command.frame.header.corr, body)
                )
                .await
            );
            assert_eq!(call.await.unwrap().unwrap_err().code(), Some(code));
        }

        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move { c.supervisor_authorize_module_control().await });
        let sent = rx.recv().await.unwrap();
        lose_reply(&shared, &sent);
        let error = tokio::select! {
            result = call => result.unwrap().unwrap_err(),
            Some(command) = rx.recv() => panic!("unexpected frame after lost approval reply: {:?}", command.frame.header),
        };
        assert!(error.outcome_cause().is_some(), "{error:?}");
    }

    #[tokio::test]
    async fn health_probe_and_terminals_decode_their_replies() {
        let (consumer, shared, mut rx) = consumer();
        let consumer = Arc::new(consumer);
        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move { c.supervisor_health_probe("aft").await });
        let command = rx.recv().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&command.frame.body).unwrap();
        assert_eq!(body["op"], "supervisor.health_probe");
        assert_eq!(body["module_id"], "aft");
        let reply = serde_json::json!({
            "op": "supervisor.health_probe", "module_id": "aft", "status": "ok",
            "metrics": {"headline": ["files"], "files": 12}
        });
        let corr = command.frame.header.corr;
        let reply = serde_json::to_vec(&reply).unwrap();
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
        let probe = call.await.unwrap().unwrap();
        assert_eq!(probe.metrics.unwrap()["files"], 12);

        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move { c.supervisor_terminals("aft").await });
        let command = rx.recv().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&command.frame.body).unwrap();
        assert_eq!(body["op"], "supervisor.terminals");
        let reply = serde_json::json!({
            "op": "supervisor.terminals", "module_id": "aft",
            "daemon_started_at_ms": 1000,
            "entries": [{"exit_code": 0, "at_ms": 2000, "disposition": "restarting"}]
        });
        let corr = command.frame.header.corr;
        let reply = serde_json::to_vec(&reply).unwrap();
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
        let history = call.await.unwrap().unwrap();
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.entries[0].at_ms, 2000);
    }

    #[tokio::test]
    async fn stderr_tail_carries_its_caps_and_decodes_lines() {
        let (consumer, shared, mut rx) = consumer();
        let call = tokio::spawn(async move {
            consumer
                .supervisor_stderr_tail("broca", Some(200), None)
                .await
        });
        let command = rx.recv().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&command.frame.body).unwrap();
        assert_eq!(body["op"], "supervisor.stderr_tail");
        assert_eq!(body["max_lines"], 200);
        let reply = serde_json::json!({
            "op": "supervisor.stderr_tail",
            "module_id": "broca",
            "capture": {"state": "captured"},
            "entries": [
                {"kind": "line", "text": "hello", "truncated": false, "at_ms": 1000}
            ]
        });
        let corr = command.frame.header.corr;
        let reply = serde_json::to_vec(&reply).unwrap();
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
        let tail = call.await.unwrap().unwrap();
        assert_eq!(tail.module_id, "broca");
        assert_eq!(tail.tail.entries.len(), 1);
    }

    #[tokio::test]
    async fn processes_decodes_running_and_disabled_samples() {
        let (consumer, shared, mut rx) = consumer();
        let call = tokio::spawn(async move {
            let running = consumer.supervisor_processes("reed-reader").await.unwrap();
            let disabled = consumer.supervisor_processes("reed-off").await.unwrap();
            (running, disabled)
        });
        for tag in ["processes_running", "processes_off"] {
            let request = rx.recv().await.unwrap().frame;
            dispatch_sample(&shared, &request, tag).await;
        }
        let (running, disabled) = call.await.unwrap();
        assert_eq!(running.module_id, "reed-reader");
        assert_eq!(running.measured_at_ms, 1_793_600_000_000);
        assert_eq!(running.state, None);
        assert_eq!(running.memory_kind, Some(ChildMemoryKind::ResidentSet));
        assert_eq!(running.processes.len(), 3);
        assert_eq!(running.processes[0].role, SupervisorProcessRole::Root);
        assert_eq!(running.processes[0].pid, 4201);
        assert_eq!(
            running.processes[2].role,
            SupervisorProcessRole::AgentCommand
        );
        assert_eq!(running.processes[2].parent_pid, 4201);
        assert_eq!(running.processes[2].cpu_ms, 40);
        assert_eq!(running.processes[2].memory_bytes, 524_288);
        assert!(!running.truncated);
        assert_eq!(disabled.module_id, "reed-off");
        assert_eq!(disabled.state.as_deref(), Some("disabled"));
        assert_eq!(disabled.memory_kind, None);
        assert!(disabled.processes.is_empty());
    }

    #[tokio::test]
    async fn logs_decodes_filtered_page_and_sends_its_cursor() {
        let (consumer, shared, mut rx) = consumer();
        let call = tokio::spawn(async move {
            let first = consumer
                .supervisor_logs("reed-reader", log_options(1), None)
                .await
                .unwrap();
            let older = consumer
                .supervisor_logs("reed-reader", log_options(1), first.page.before.clone())
                .await
                .unwrap();
            (first, older)
        });
        for tag in ["logs_filtered_cut", "logs_before"] {
            let request = rx.recv().await.unwrap().frame;
            dispatch_sample(&shared, &request, tag).await;
        }
        let (first, older) = call.await.unwrap();
        assert_eq!(first.module_id, "reed-reader");
        assert_eq!(first.page.lines.len(), 1);
        assert_eq!(first.page.lines[0].level, Some(SupervisorLogLevel::Warn));
        assert_eq!(first.page.lines[0].source, SupervisorLogSource::Log);
        assert!(first.page.lines[0].cut);
        assert!(first.page.lines[0].text.starts_with("Timeout "));
        assert_eq!(older.page.lines.len(), 1);
        assert_eq!(older.page.lines[0].text, "timeout older");
        assert!(!older.page.lines[0].cut);
        assert_eq!(older.page.before, None);
    }

    #[tokio::test]
    async fn logs_subscribe_yields_samples_then_ends_on_module_removal() {
        let (consumer, shared, mut rx) = consumer();
        let mut watch = consumer
            .supervisor_logs_subscribe("reed-reader", log_options(2))
            .await
            .unwrap();
        let request = rx.recv().await.unwrap().frame;
        let corr = request.header.corr;
        dispatch_sample(&shared, &request, "logs_subscribe_snapshot").await;
        let unknown = json!({
            "op": "supervisor.logs_subscribe", "module_id": "reed-reader", "event": "future_event"
        });
        let future_event = frame(
            FrameType::StreamData,
            corr,
            serde_json::to_vec(&unknown).unwrap(),
        );
        assert!(dispatch_frame(&shared, 1, future_event).await);
        dispatch_sample(&shared, &request, "logs_subscribe_line").await;
        dispatch_sample(&shared, &request, "logs_subscribe_end").await;

        let snapshot = watch.next().await.unwrap().unwrap();
        assert_eq!(snapshot.module_id, "reed-reader");
        assert_eq!(snapshot.event, SupervisorLogEvent::Snapshot);
        let lines = snapshot.lines.unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "timeout older");
        assert!(lines[1].cut);
        let live = watch.next().await.unwrap().unwrap();
        assert_eq!(live.event, SupervisorLogEvent::Line);
        assert_eq!(live.line.unwrap().text, "timeout live");
        assert!(watch.next().await.unwrap().is_none());
        assert!(watch.next().await.unwrap().is_none());
        assert!(
            matches!(watch.ended().await, SubscriptionEnd::Error(body) if body.code == "module_removed")
        );
    }

    #[tokio::test]
    async fn logs_subscribe_handles_stream_end_and_cancels_on_drop() {
        let (consumer, shared, mut rx) = consumer();
        let mut watch = consumer
            .supervisor_logs_subscribe("reed-reader", log_options(2))
            .await
            .unwrap();
        let corr = rx.recv().await.unwrap().frame.header.corr;
        assert!(dispatch_frame(&shared, 1, frame(FrameType::StreamEnd, corr, Vec::new())).await);
        assert!(watch.next().await.unwrap().is_none());
        assert_eq!(watch.ended().await, SubscriptionEnd::StreamEnd);
        drop(watch);
        assert!(rx.try_recv().is_err());

        let watch = consumer
            .supervisor_logs_subscribe("reed-reader", log_options(2))
            .await
            .unwrap();
        let corr = rx.recv().await.unwrap().frame.header.corr;
        drop(watch);
        let cancel = rx.try_recv().unwrap().frame;
        assert_eq!(cancel.header.ty, FrameType::Cancel);
        assert_eq!(cancel.header.channel, 0);
        assert_eq!(cancel.header.corr, corr);
    }

    fn expect() -> RescanExpect {
        RescanExpect {
            config_sha256: "ab".repeat(32),
            staged_generation: subc_control::StagedGeneration {
                incarnation: "incarnation-1".into(),
                counter: 4,
            },
        }
    }

    /// The request on the wire is exactly subc-control's
    /// `SupervisorRescanChecked` variant with the arguments given, for both
    /// the preview and the apply form.
    #[tokio::test]
    async fn rescan_checked_sends_the_checked_variant_with_its_arguments() {
        let (consumer, shared, mut rx) = consumer();
        let consumer = Arc::new(consumer);
        for (preview, candidate, expect) in [
            (true, Some("{\"modules\": {}}".to_string()), None),
            (false, None, Some(expect())),
        ] {
            let c = Arc::clone(&consumer);
            let (sent_candidate, sent_expect) = (candidate.clone(), expect.clone());
            let call = tokio::spawn(async move {
                c.supervisor_rescan_checked(preview, sent_candidate, sent_expect)
                    .await
            });
            let command = rx.recv().await.unwrap();
            assert_eq!(command.frame.header.channel, 0);
            let sent: ClientControlRequest = serde_json::from_slice(&command.frame.body).unwrap();
            assert_eq!(
                sent,
                ClientControlRequest::SupervisorRescanChecked {
                    preview,
                    candidate,
                    expect,
                }
            );
            let body: serde_json::Value = serde_json::from_slice(&command.frame.body).unwrap();
            assert_eq!(body["op"], "supervisor.rescan_checked");
            let reply = serde_json::to_vec(&serde_json::json!({
                "op": "supervisor.rescan",
                "added": [], "removed": [], "changed_pending_reload": [], "unchanged": 0
            }))
            .unwrap();
            let corr = command.frame.header.corr;
            assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
            call.await.unwrap().unwrap();
        }
    }

    /// Drops the waiting caller's reply channel for `command`, as a transport
    /// failure before any reply does. The request may already have been
    /// written, so the caller sees `OutcomeUnknown`.
    fn lose_reply(shared: &Shared, command: &super::super::WriteCommand) {
        let key = command.pending.expect("a request waits for its reply");
        assert!(shared.lock_inner().pending.remove(&key).is_some());
    }

    /// A preview changes nothing, so a transport failure is retried with a
    /// second request. An apply whose outcome is unknown may already have
    /// applied, so it is sent once and the failure is returned.
    #[tokio::test]
    async fn rescan_checked_retries_a_preview_but_sends_an_apply_once() {
        let (consumer, shared, mut rx) = consumer();
        let consumer = Arc::new(consumer);
        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move {
            c.supervisor_rescan_checked(true, Some("{}".into()), None)
                .await
        });
        let first = rx.recv().await.unwrap();
        lose_reply(&shared, &first);
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("a preview is sent again after a transport failure")
            .unwrap();
        assert_ne!(second.frame.header.corr, first.frame.header.corr);
        assert_eq!(second.frame.body, first.frame.body);
        let reply = serde_json::to_vec(&serde_json::json!({
            "op": "supervisor.rescan",
            "added": [], "removed": [], "changed_pending_reload": [], "unchanged": 0,
            "preview": true
        }))
        .unwrap();
        let corr = second.frame.header.corr;
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
        assert!(call.await.unwrap().unwrap().preview);

        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move {
            c.supervisor_rescan_checked(false, None, Some(expect()))
                .await
        });
        let only = rx.recv().await.unwrap();
        lose_reply(&shared, &only);
        let err = call.await.unwrap().unwrap_err();
        assert!(
            !err.is_not_sent() && err.outcome_cause().is_some(),
            "{err:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "an apply is never sent a second time"
        );
    }

    /// A preview reply decodes with its module actions, earlier-pending list,
    /// diagnostics and `expect`; a refusal keeps its code and message.
    #[tokio::test]
    async fn rescan_checked_decodes_the_preview_and_keeps_a_refusal_typed() {
        let (consumer, shared, mut rx) = consumer();
        let consumer = Arc::new(consumer);
        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move {
            c.supervisor_rescan_checked(true, Some("{}".into()), None)
                .await
        });
        let command = rx.recv().await.unwrap();
        let reply = serde_json::json!({
            "op": "supervisor.rescan",
            "added": [], "removed": [], "changed_pending_reload": ["broca"],
            "unchanged": 3, "preview": true,
            "restart_required": ["storage"],
            "capability_warnings": ["memory.read has no provider"],
            "module_actions": [{
                "module_id": "broca", "action": "restart", "changed": ["environment"],
                "drain_timeout_ms": 30000,
                "busy_gauges": [{"gauge": "runs_in_flight", "value": 3}]
            }],
            "earlier_pending": ["wernicke"],
            "expect": serde_json::to_value(expect()).unwrap()
        });
        let corr = command.frame.header.corr;
        let reply = serde_json::to_vec(&reply).unwrap();
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Response, corr, reply)).await);
        let result = call.await.unwrap().unwrap();
        assert!(result.preview);
        assert_eq!(result.restart_required, vec!["storage"]);
        assert_eq!(
            result.capability_warnings,
            vec!["memory.read has no provider"]
        );
        assert_eq!(result.earlier_pending, vec!["wernicke"]);
        assert_eq!(result.expect, Some(expect()));
        let action = &result.module_actions[0];
        assert_eq!(action.module_id, "broca");
        assert_eq!(action.action, subc_control::RescanModuleActionKind::Restart);
        assert_eq!(action.changed, vec!["environment"]);
        assert_eq!(action.drain_timeout_ms, Some(30000));
        assert_eq!(action.busy_gauges[0].gauge, "runs_in_flight");
        assert_eq!(action.busy_gauges[0].value, Some(serde_json::json!(3)));

        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move {
            c.supervisor_rescan_checked(true, Some("{".into()), None)
                .await
        });
        let command = rx.recv().await.unwrap();
        let refusal = serde_json::to_vec(&ErrorBody {
            code: "invalid_daemon_config".into(),
            message: "supervisor rescan rejected daemon config: unexpected end".into(),
            detail: None,
        })
        .unwrap();
        let corr = command.frame.header.corr;
        assert!(dispatch_frame(&shared, 1, frame(FrameType::Error, corr, refusal)).await);
        match call.await.unwrap().unwrap_err() {
            CallError::Module(body) => {
                assert_eq!(body.code, "invalid_daemon_config");
                assert_eq!(
                    body.message,
                    "supervisor rescan rejected daemon config: unexpected end"
                );
            }
            other => panic!("expected a typed refusal, got {other:?}"),
        }
    }
}
