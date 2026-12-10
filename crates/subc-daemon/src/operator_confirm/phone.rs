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
    PRESENCE_REQUEST_OP,
};

const PHONE_MODULE: &str = "callosum";
const CANCEL_QUEUE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn unavailable() -> Outcome {
    Outcome::unavailable("phone_path_unavailable")
}

pub(crate) struct PhoneContext {
    device: String,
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
        if !matches!(&binding.principal, Principal::Reserved { module_id } if module_id == PHONE_MODULE)
        {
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
        (fingerprint.len() == 32
            && fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then_some(fingerprint)
    }

    async fn exchange(&self, forwarding: &ForwardingTable, request: &Request) -> Option<Outcome> {
        let (_, registrations) = self.registry.list_modules_with_nonce_verification().ok()?;
        let (registration, _) = registrations.into_iter().find(|(registration, verified)| {
            *verified
                && registration.manifest.module_id == PHONE_MODULE
                && registration.ready
                && registration
                    .manifest
                    .capabilities
                    .as_ref()
                    .is_some_and(|caps| {
                        caps.provides
                            .iter()
                            .any(|cap| cap == PRESENCE_REQUEST_CAPABILITY)
                    })
        })?;
        let mut random = [0; 16];
        getrandom::getrandom(&mut random).ok()?;
        let request_id = random.iter().map(|b| format!("{b:02x}")).collect();
        let remaining = request
            .delivery_deadline
            .saturating_duration_since(Instant::now());
        let expires_at_ms = SystemTime::now()
            .checked_add(remaining)?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis()
            .try_into()
            .ok()?;
        let body = PresenceRequest::new(
            request_id,
            self.device.clone(),
            request.summary.clone(),
            self.asked_by.clone(),
            expires_at_ms,
        );
        let pending = forwarding
            .begin_module_control_rpc_for(
                PHONE_MODULE,
                PRESENCE_REQUEST_OP,
                request.delivery_deadline,
            )
            .ok()?;
        let mut rpc = PhoneRpc {
            forwarding,
            endpoint: pending.endpoint,
            sink: pending.module_sink,
            version: pending.negotiated_ver,
            corr: pending.corr,
            sent: false,
            answered: false,
        };
        if registration.connection_id != rpc.endpoint.connection_id
            || Instant::now() >= request.delivery_deadline
        {
            return None;
        }
        let frame = Frame::build_with_version(
            rpc.version,
            FrameType::Request,
            control_flags(),
            0,
            0,
            rpc.corr,
            serde_json::to_vec(&body).ok()?,
        )
        .ok()?;
        rpc.sink.send(frame).await.ok()?;
        rpc.sent = true;
        let reply = pending.receiver.await.ok()?;
        rpc.answered = !matches!(reply, ModuleControlRpcOutcome::DeadlineElapsed);
        Some(match reply {
            ModuleControlRpcOutcome::RawResponse(bytes) => {
                match serde_json::from_slice::<PresenceReply>(&bytes) {
                    Ok(reply) => match reply.outcome {
                        PresenceOutcome::Verified => {
                            Outcome::from_provider(ProviderResult::Approved)
                        }
                        PresenceOutcome::Declined => Outcome::declined("person"),
                        PresenceOutcome::Unavailable => reply
                            .reason
                            .map(Outcome::unavailable)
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
                .map(|reason| Outcome::unavailable(reason.to_owned()))
                .unwrap_or_else(unavailable),
            ModuleControlRpcOutcome::DeadlineElapsed => Outcome::unavailable("timeout"),
            _ => unavailable(),
        })
    }
}

// The task owns the RPC so withdrawal never takes the forwarding lock while
// holding the confirm-state lock. Dropping this guard also rejects late replies.
struct PhoneRpc<'a> {
    forwarding: &'a ForwardingTable,
    endpoint: ModuleEndpointId,
    sink: FrameSink,
    version: u8,
    corr: u64,
    sent: bool,
    answered: bool,
}

impl Drop for PhoneRpc<'_> {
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
            let exchange = async {
                if let Some(ready) = ready {
                    if ready.await.is_err() {
                        return unavailable();
                    }
                }
                phone
                    .exchange(&forwarding, &request)
                    .await
                    .unwrap_or_else(unavailable)
            };
            let outcome = tokio::select! {
                biased;
                _ = cancelled => return,
                result = timeout_at(request.delivery_deadline, exchange) => {
                    result.unwrap_or_else(|_| Outcome::unavailable("timeout"))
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
                            Outcome::declined("route_closed")
                        } else if Instant::now() >= request.delivery_deadline {
                            Outcome::unavailable("timeout")
                        } else {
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
