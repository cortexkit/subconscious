//! Presence checks for paired phones and paired desktops share confirmation
//! admission and withdrawal, but never enter the computer prompt queue.

use super::*;
use crate::{
    control::control_flags, forwarding::ModuleControlRpcOutcome, router::FrameSink,
    ForwardingTable, Registry,
};
use std::{
    sync::Weak,
    time::{SystemTime, UNIX_EPOCH},
};
use subc_protocol::session::{
    PresenceOutcome, PresenceReply, PresenceRequest, PRESENCE_REQUEST_CAPABILITY,
    PRESENCE_REQUEST_OP, PRESENCE_REQUEST_WORDS_CAPABILITY,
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
        waiting: &mut Option<crate::config_store::approvers::WaitingKey>,
    ) -> Option<Outcome> {
        let connection = ready_presence_connection(&self.registry, PRESENCE_REQUEST_CAPABILITY)?;
        let proves = proof::connected_devices_proves(&self.registry, connection);
        let mut body = PresenceRequest::new(
            presence_request_id()?,
            self.device.clone(),
            request.summary.clone(),
            self.asked_by.clone(),
            expires_at_ms(request.question_deadline)?,
        );
        if supports_words(&self.registry, connection, PRESENCE_REQUEST_CAPABILITY) {
            body.words.clone_from(&request.presence_words);
        }
        let reply = exchange(forwarding, connection, request.question_deadline, &body).await?;
        if ready_presence_connection(&self.registry, PRESENCE_REQUEST_CAPABILITY)
            != Some(connection)
        {
            return None;
        }
        Some(match reply {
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
                                Ok(()) => Outcome::from_provider(ProviderResult::Approved),
                                Err(judgement) => {
                                    *waiting = proof::waiting_key(
                                        judgement,
                                        list.as_deref(),
                                        reply.proof.as_ref(),
                                    );
                                    Outcome::unavailable(Reason::ApprovalProof(judgement))
                                }
                            }
                        }
                        PresenceOutcome::Declined => Outcome::declined(Reason::Person),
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
        })
    }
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
    let (_, registrations) = registry.list_modules_with_nonce_verification().ok()?;
    registrations
        .into_iter()
        .find_map(|(registration, verified)| {
            (verified
                && registration.manifest.module_id == PHONE_MODULE
                && registration.ready
                && registration
                    .manifest
                    .capabilities
                    .as_ref()
                    .is_some_and(|caps| {
                        capabilities
                            .iter()
                            .all(|required| caps.provides.iter().any(|cap| cap == required))
                    }))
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

pub(super) async fn exchange(
    forwarding: &ForwardingTable,
    connection: ConnectionId,
    deadline: Instant,
    body: &impl serde::Serialize,
) -> Option<ModuleControlRpcOutcome> {
    let (mut rpc, reply) =
        PresenceRpc::begin(forwarding, connection, deadline, PRESENCE_REQUEST_OP)?;
    let frame = rpc.request(serde_json::to_vec(body).ok()?)?;
    rpc.sink.send(frame).await.ok()?;
    rpc.sent = true;
    let reply = reply.await.ok()?;
    rpc.received(&reply);
    Some(reply)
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

    pub(super) fn received(&mut self, reply: &ModuleControlRpcOutcome) {
        self.answered = !matches!(reply, ModuleControlRpcOutcome::DeadlineElapsed);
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
        let (cancel, cancelled) = oneshot::channel();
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
            let mut waiting = None;
            let exchange = async {
                if let Some(ready) = ready {
                    if ready.await.is_err() {
                        return unavailable();
                    }
                }
                phone
                    .exchange(&this, &forwarding, &request, &mut waiting)
                    .await
                    .unwrap_or_else(unavailable)
            };
            let outcome = tokio::select! {
                biased;
                _ = cancelled => return,
                result = timeout_at(request.question_deadline, exchange) => {
                    result.unwrap_or_else(|_| Outcome::unavailable(Reason::Timeout))
                }
            };
            let RequestKind::Module(key) = request.kind else {
                unreachable!("only a module confirm can have a phone route");
            };
            // Route closure takes these locks in the same order. A reply can
            // only decide a confirm that is still pending on the route.
            if forwarding
                .with_operator_route(
                    request.ctx.connection_id,
                    key.channel,
                    phone.epoch,
                    |binding| {
                        let mut state = this.lock();
                        let outcome = if binding.is_none() {
                            Outcome::declined(Reason::Withdrawn("route_closed"))
                        } else if Instant::now() >= request.question_deadline {
                            Outcome::unavailable(Reason::Timeout)
                        } else {
                            if let Some(waiting) =
                                waiting.filter(|_| state.phones.contains_key(&request.id))
                            {
                                this.ask_about_waiting_key(waiting, &forwarding, &phone.registry);
                            }
                            outcome
                        };
                        this.end_phone(&mut state, request.id, outcome);
                    },
                )
                .is_err()
            {
                this.end_phone(&mut this.lock(), request.id, unavailable());
            }
        });
    }

    pub(super) fn end_phone(self: &Arc<Self>, state: &mut State, id: u64, outcome: Outcome) {
        if let Some(pending) = state.phones.remove(&id) {
            let Pending {
                request,
                started,
                cancel_on_drop,
            } = pending;
            drop(cancel_on_drop);
            self.commit(state, request, outcome, Some(started), false);
        }
    }
}
