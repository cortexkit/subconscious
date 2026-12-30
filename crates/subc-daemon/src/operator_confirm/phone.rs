//! Presence checks for paired phones and paired desktops share confirmation
//! admission and withdrawal, but never enter the computer prompt queue.

use super::*;
use crate::{
    control::control_flags, forwarding::ModuleControlRpcOutcome, router::FrameSink,
    ForwardingTable, Registry,
};
use std::{
    future::Future,
    sync::Weak,
    time::{SystemTime, UNIX_EPOCH},
};
use subc_protocol::session::{
    Causes, PresenceOutcome, PresenceReply, PresenceRequest, PresenceResult,
    PRESENCE_REQUEST_CAPABILITY, PRESENCE_REQUEST_OP, PRESENCE_REQUEST_WORDS_CAPABILITY,
    PRESENCE_RESULT_CAPABILITY,
};

const PHONE_MODULE: &str = "callosum";
const CANCEL_QUEUE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn unavailable() -> Outcome {
    Outcome::unavailable(Reason::PhonePathUnavailable)
}

pub(crate) struct PhoneContext {
    device: String,
    kind: subc_protocol::approver::ApproverKind,
    asked_by: String,
    epoch: u32,
    forwarding: Weak<ForwardingTable>,
    registry: Arc<Registry>,
}

impl PhoneContext {
    pub(crate) fn from_route(
        binding: &RouteBinding,
        asked_by: &str,
        forwarding: &Arc<ForwardingTable>,
        registry: &Arc<Registry>,
    ) -> Option<Self> {
        Some(Self {
            device: Self::fingerprint(binding)?.into(),
            kind: if binding.harness.starts_with("fed-phone:") {
                subc_protocol::approver::ApproverKind::Phone
            } else {
                subc_protocol::approver::ApproverKind::PairedDesktop
            },
            asked_by: asked_by.into(),
            epoch: binding.module_epoch,
            forwarding: Arc::downgrade(forwarding),
            registry: registry.clone(),
        })
    }

    pub(crate) fn device(&self) -> &str {
        &self.device
    }

    pub(crate) fn fingerprint(binding: &RouteBinding) -> Option<&str> {
        if !Self::is_device_route(binding) {
            return None;
        }
        let fingerprint = if let Some(fingerprint) = binding.harness.strip_prefix("fed-phone:") {
            if binding.build_class.as_deref() != Some("production") {
                return None;
            }
            fingerprint
        } else {
            // Desktops prove their hardware key once at enrollment, not their
            // build per session. Connected Devices verifies each approval signature.
            binding.harness.strip_prefix("fed-app:")?
        };
        valid_fingerprint(fingerprint).then_some(fingerprint)
    }

    pub(crate) fn is_device_route(binding: &RouteBinding) -> bool {
        matches!(&binding.principal, Principal::Reserved { module_id } if module_id == PHONE_MODULE)
            && (binding.harness.starts_with("fed-phone:")
                || binding.harness.starts_with("fed-app:"))
    }

    async fn exchange(
        &self,
        confirms: &Arc<OperatorConfirms>,
        forwarding: &Arc<ForwardingTable>,
        request: &Request,
        cancelled: &mut oneshot::Receiver<()>,
    ) -> Result<Option<DeviceReply>, Cancelled> {
        let Some(connection) =
            ready_presence_connection(&self.registry, PRESENCE_REQUEST_CAPABILITY)
        else {
            return Ok(None);
        };
        let (Some(id), Some(expires_at)) = (
            presence_request_id(),
            expires_at_ms(request.question_deadline),
        ) else {
            return Ok(None);
        };
        let proves = proof::connected_devices_proves(&self.registry, connection);
        let mut body = PresenceRequest::new(
            id,
            self.device.clone(),
            request.summary.clone(),
            self.asked_by.clone(),
            expires_at,
        );
        if supports_words(&self.registry, connection, PRESENCE_REQUEST_CAPABILITY) {
            body.words.clone_from(&request.presence_words);
        }
        let Some(received) = exchange(
            forwarding,
            &self.registry,
            connection,
            request.question_deadline,
            &body,
            cancelled,
        )
        .await?
        else {
            return Ok(None);
        };
        if ready_presence_connection(&self.registry, PRESENCE_REQUEST_CAPABILITY)
            != Some(connection)
        {
            return Ok(None);
        }
        let mut waiting = None;
        let mut verdict = None;
        let outcome = match received.reply {
            ModuleControlRpcOutcome::RawResponse(bytes) => {
                match serde_json::from_slice::<PresenceReply>(&bytes) {
                    Ok(reply) => match reply.outcome {
                        PresenceOutcome::Verified => {
                            let summary = subc_config::raw_digest(body.summary.as_bytes());
                            let question =
                                cortexkit_approval_statement::presence::Question::Device {
                                    summary_sha256: summary.as_str(),
                                };
                            let list = confirms.approver_list();
                            match super::proof::check_presence(
                                list.as_deref(),
                                reply.proof.as_ref(),
                                super::proof::PresenceQuestion {
                                    question,
                                    device: Some(&self.device),
                                    kind: Some(self.kind),
                                    request_id: &body.request_id,
                                    expires_at_ms: body.expires_at_ms,
                                },
                                proves,
                            ) {
                                Ok(()) => {
                                    verdict = Some(Verdict::Counted);
                                    Outcome::from_provider(ProviderResult::Approved)
                                }
                                Err(judgement) => {
                                    waiting = proof::waiting_key(
                                        judgement,
                                        list.as_deref(),
                                        reply.proof.as_ref(),
                                    );
                                    verdict = Some(Verdict::Refused(judgement));
                                    Outcome::unavailable(Reason::ApprovalProof(judgement))
                                }
                            }
                        }
                        PresenceOutcome::Declined => {
                            verdict = Some(Verdict::Counted);
                            Outcome::declined(Reason::Person)
                        }
                        PresenceOutcome::Unavailable => reply
                            .reason
                            .map(|reason| Outcome::unavailable(Reason::external(reason)))
                            .unwrap_or_else(unavailable),
                    },
                    Err(_) => unavailable(),
                }
            }
            ModuleControlRpcOutcome::Rejected(error) => error
                .detail
                .as_ref()
                .and_then(|detail| detail.get("reason"))
                .and_then(serde_json::Value::as_str)
                .map(|reason| Outcome::unavailable(Reason::external(reason.to_owned())))
                .unwrap_or_else(unavailable),
            ModuleControlRpcOutcome::DeadlineElapsed => Outcome::unavailable(Reason::Timeout),
            _ => unavailable(),
        };
        Ok(Some(DeviceReply {
            outcome,
            waiting,
            result: received
                .target
                .zip(verdict)
                .map(|(target, verdict)| (target, body.request_id, verdict)),
        }))
    }
}

struct DeviceReply {
    outcome: Outcome,
    waiting: Option<crate::config_store::approvers::WaitingKey>,
    result: Option<(ResultTarget, String, Verdict)>,
}

pub(super) fn valid_fingerprint(fingerprint: &str) -> bool {
    fingerprint.len() == 32
        && fingerprint
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn ready_presence_connection(
    registry: &Registry,
    capability: &str,
) -> Option<ConnectionId> {
    ready_presence_connection_with(registry, &[capability])
}

pub(super) fn supports_words(
    registry: &Registry,
    connection: ConnectionId,
    capability: &str,
) -> bool {
    ready_presence_connection_with(registry, &[capability, PRESENCE_REQUEST_WORDS_CAPABILITY])
        == Some(connection)
}

pub(super) fn ready_presence_connection_with(
    registry: &Registry,
    capabilities: &[&str],
) -> Option<ConnectionId> {
    ready_connected_devices(registry, |registration| {
        registration
            .manifest
            .capabilities
            .as_ref()
            .is_some_and(|caps| {
                capabilities
                    .iter()
                    .all(|required| caps.provides.iter().any(|cap| cap == required))
            })
    })
}

/// The connection of the ready Connected Devices that proved its launch, if `accepts` it.
pub(super) fn ready_connected_devices(
    registry: &Registry,
    accepts: impl Fn(&crate::registry::ModuleRegistration) -> bool,
) -> Option<ConnectionId> {
    let (_, registrations) = registry.list_modules_with_nonce_verification().ok()?;
    registrations
        .into_iter()
        .find_map(|(registration, verified)| {
            (verified
                && registration.manifest.module_id == PHONE_MODULE
                && registration.ready
                && accepts(&registration))
            .then_some(registration.connection_id)
        })
}

pub(super) fn presence_request_id() -> Option<String> {
    let mut random = [0; 16];
    getrandom::getrandom(&mut random).ok()?;
    Some(random.iter().map(|b| format!("{b:02x}")).collect())
}

pub(super) fn expires_at_ms(deadline: Instant) -> Option<u64> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    SystemTime::now()
        .checked_add(remaining)?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

#[derive(Clone, Copy)]
pub(super) enum Verdict {
    Counted,
    Refused(proof::Judgement),
    AnsweredElsewhere,
}

pub(super) struct ResultTarget {
    connection: ConnectionId,
    sink: FrameSink,
    version: u8,
}

impl ResultTarget {
    // Keep the offer's connection, not a replacement registration's sink.
    pub(super) fn send(
        self,
        registry: &Registry,
        request_id: String,
        device: String,
        verdict: Verdict,
    ) {
        if ready_presence_connection(registry, PRESENCE_RESULT_CAPABILITY) != Some(self.connection)
            || self.sink.egress_terminal()
        {
            return;
        }
        let cause = match verdict {
            Verdict::Counted => None,
            Verdict::Refused(judgement) => Some(judgement.definition()),
            Verdict::AnsweredElsewhere => Some(crate::causes::ANSWERED_ELSEWHERE),
        };
        let causes = cause.map(|cause| {
            Causes::new(vec![crate::causes::new(cause)]).expect("one service cause is a valid list")
        });
        let result = PresenceResult::new(request_id, device, causes);
        if let Ok(body) = serde_json::to_vec(&result) {
            if let Ok(frame) = Frame::build_with_version(
                self.version,
                FrameType::Push,
                control_flags(),
                0,
                0,
                0,
                body,
            ) {
                // Settling a question does not depend on delivering its verdict.
                let _ = self.sink.try_send(frame);
            }
        }
    }
}

pub(super) struct Cancelled;

pub(super) struct Received {
    pub(super) reply: ModuleControlRpcOutcome,
    pub(super) target: Option<ResultTarget>,
}

pub(super) async fn exchange(
    forwarding: &ForwardingTable,
    registry: &Registry,
    connection: ConnectionId,
    deadline: Instant,
    body: &impl serde::Serialize,
    cancelled: impl Future,
) -> Result<Option<Received>, Cancelled> {
    let Some((mut rpc, reply)) =
        PresenceRpc::begin(forwarding, connection, deadline, PRESENCE_REQUEST_OP)
    else {
        return Ok(None);
    };
    let Some(frame) = serde_json::to_vec(body)
        .ok()
        .and_then(|bytes| rpc.request(bytes))
    else {
        return Ok(None);
    };
    let target = rpc.result_target(registry);
    tokio::pin!(cancelled);
    let sent = tokio::select! {
        biased;
        _ = &mut cancelled => return Err(Cancelled),
        sent = rpc.sink.send(frame) => sent,
    };
    if sent.is_err() {
        return Ok(None);
    }
    rpc.sent = true;
    rpc.receive(reply, cancelled, target.is_some())
        .await
        .map(|reply| reply.map(|reply| Received { reply, target }))
}

// The task owns the RPC so withdrawal never takes the forwarding lock while
// holding the confirm-state lock. Dropping this guard also rejects late replies.
pub(super) struct PresenceRpc<'a> {
    forwarding: &'a ForwardingTable,
    endpoint: ModuleEndpointId,
    sink: FrameSink,
    version: u8,
    corr: u64,
    sent: bool,
    answered: bool,
}

impl<'a> PresenceRpc<'a> {
    pub(super) fn begin(
        forwarding: &'a ForwardingTable,
        connection: ConnectionId,
        deadline: Instant,
        expected_op: &str,
    ) -> Option<(Self, oneshot::Receiver<ModuleControlRpcOutcome>)> {
        let pending = forwarding
            .begin_module_control_rpc_for(PHONE_MODULE, expected_op, deadline)
            .ok()?;
        let rpc = Self {
            forwarding,
            endpoint: pending.endpoint,
            sink: pending.module_sink,
            version: pending.negotiated_ver,
            corr: pending.corr,
            sent: false,
            answered: false,
        };
        (connection == rpc.endpoint.connection_id && Instant::now() < deadline)
            .then_some((rpc, pending.receiver))
    }

    fn request(&self, body: Vec<u8>) -> Option<Frame> {
        Frame::build_with_version(
            self.version,
            FrameType::Request,
            control_flags(),
            0,
            0,
            self.corr,
            body,
        )
        .ok()
    }

    pub(super) fn try_send_request(&mut self, body: Vec<u8>) -> bool {
        self.sent = self.request(body).is_some_and(|frame| {
            !self.sink.egress_terminal()
                && self.sink.try_send(frame).is_ok()
                && !self.sink.egress_terminal()
        });
        self.sent
    }

    pub(super) fn result_target(&self, registry: &Registry) -> Option<ResultTarget> {
        let connection = self.endpoint.connection_id;
        (ready_presence_connection(registry, PRESENCE_RESULT_CAPABILITY) == Some(connection)).then(
            || ResultTarget {
                connection,
                sink: self.sink.clone(),
                version: self.version,
            },
        )
    }

    pub(super) async fn receive(
        &mut self,
        mut reply: oneshot::Receiver<ModuleControlRpcOutcome>,
        cancelled: impl Future,
        report_queued: bool,
    ) -> Result<Option<ModuleControlRpcOutcome>, Cancelled> {
        let reply = tokio::select! {
            biased;
            // A cancellation still closes the RPC immediately. A peer may
            // already have answered before the cancellation was observed.
            _ = cancelled => {
                if !report_queued {
                    return Err(Cancelled);
                }
                reply.try_recv().map_err(|_| Cancelled).map(Some)?
            }
            reply = &mut reply => reply.ok(),
        };
        self.answered = reply
            .as_ref()
            .is_some_and(|r| !matches!(r, ModuleControlRpcOutcome::DeadlineElapsed));
        Ok(reply)
    }
}

impl Drop for PresenceRpc<'_> {
    fn drop(&mut self) {
        let _ = self
            .forwarding
            .cancel_module_control_rpc(self.endpoint, self.corr);
        if !self.sent || self.answered {
            return;
        }
        let Ok(cancel) = Frame::build_with_version(
            self.version,
            FrameType::Cancel,
            control_flags(),
            0,
            0,
            self.corr,
            Vec::new(),
        ) else {
            return;
        };
        if self.sink.try_send(cancel.clone()).is_err() && !self.sink.is_closed() {
            let sink = self.sink.clone();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(CANCEL_QUEUE_TIMEOUT, sink.send(cancel)).await;
            });
        }
    }
}

pub(super) struct Pending {
    pub(super) request: Arc<Request>,
    started: Instant,
    cancel_on_drop: oneshot::Sender<()>,
}

impl OperatorConfirms {
    pub(super) fn start_phone(
        self: &Arc<Self>,
        state: &mut State,
        request: Arc<Request>,
        ready: Option<oneshot::Receiver<()>>,
    ) {
        let (cancel, mut cancelled) = oneshot::channel();
        state.phones.insert(
            request.id,
            Pending {
                request: request.clone(),
                started: Instant::now(),
                cancel_on_drop: cancel,
            },
        );
        let this = self.clone();
        tokio::spawn(async move {
            let phone = request.phone.as_ref().expect("phone confirmation");
            let Some(forwarding) = phone.forwarding.upgrade() else {
                this.end_phone(&mut this.lock(), request.id, unavailable());
                return;
            };
            let exchange = async {
                if let Some(ready) = ready {
                    tokio::select! {
                        biased;
                        _ = &mut cancelled => return Err(Cancelled),
                        ready = ready => if ready.is_err() { return Ok(None); },
                    }
                }
                phone
                    .exchange(&this, &forwarding, &request, &mut cancelled)
                    .await
            };
            let (outcome, waiting, result) =
                match timeout_at(request.question_deadline, exchange).await {
                    Ok(Ok(Some(reply))) => (reply.outcome, reply.waiting, reply.result),
                    Ok(Ok(None)) => (unavailable(), None, None),
                    Ok(Err(Cancelled)) => return,
                    Err(_) => (Outcome::unavailable(Reason::Timeout), None, None),
                };
            let RequestKind::Module(key) = request.kind else {
                unreachable!("only a module confirm can have a phone route");
            };
            // Route closure takes these locks in the same order. A reply can
            // only decide a confirm that is still pending on the route.
            let used = forwarding
                .with_operator_route(
                    request.ctx.connection_id,
                    key.channel,
                    phone.epoch,
                    |binding| {
                        let mut state = this.lock();
                        let eligible =
                            binding.is_some() && Instant::now() < request.question_deadline;
                        let outcome = if binding.is_none() {
                            Outcome::declined(Reason::Withdrawn("route_closed"))
                        } else if !eligible {
                            Outcome::unavailable(Reason::Timeout)
                        } else {
                            if let Some(waiting) =
                                waiting.filter(|_| state.phones.contains_key(&request.id))
                            {
                                this.ask_about_waiting_key(waiting, &forwarding, &phone.registry);
                            }
                            outcome
                        };
                        this.end_phone(&mut state, request.id, outcome) && eligible
                    },
                )
                .unwrap_or_else(|_| {
                    this.end_phone(&mut this.lock(), request.id, unavailable());
                    false
                });
            if let Some((target, id, verdict)) = result {
                let verdict = if used {
                    verdict
                } else {
                    Verdict::AnsweredElsewhere
                };
                target.send(&phone.registry, id, phone.device.clone(), verdict);
            }
        });
    }

    pub(super) fn end_phone(
        self: &Arc<Self>,
        state: &mut State,
        id: u64,
        outcome: Outcome,
    ) -> bool {
        if let Some(pending) = state.phones.remove(&id) {
            let Pending {
                request,
                started,
                cancel_on_drop,
            } = pending;
            drop(cancel_on_drop);
            self.commit(state, request, outcome, Some(started), false);
            true
        } else {
            false
        }
    }
}
