//! A second presence leg for module confirmations that use the local queue.

use super::*;
use crate::{
    activity::ActivityLedger, forwarding::ModuleControlRpcOutcome, ForwardingTable, Registry,
};
use std::{sync::Weak, time::SystemTime};
use subc_control::{ActivityActor, ActivityRecordRequest};
use subc_protocol::session::{
    AnyDevicePresenceRequest, PresenceOutcome, PresenceReply, ANY_DEVICE_PRESENCE_CAPABILITY,
};

pub(crate) struct AnyDeviceContext {
    epoch: u32,
    asked_by: String,
    forwarding: Weak<ForwardingTable>,
    registry: Arc<Registry>,
    ledger: Option<ActivityLedger>,
}

impl AnyDeviceContext {
    /// Only the module-facing confirmation can ask paired devices. Phone and
    /// desktop routes never fan out, even when their stamp cannot prove presence.
    pub(crate) fn for_operator_confirm(
        binding: &RouteBinding,
        asked_by: &str,
        forwarding: &Arc<ForwardingTable>,
        registry: &Arc<Registry>,
        ledger: Option<&ActivityLedger>,
    ) -> Option<Self> {
        (!PhoneContext::is_device_route(binding)).then(|| Self {
            epoch: binding.module_epoch,
            asked_by: asked_by.into(),
            forwarding: Arc::downgrade(forwarding),
            registry: registry.clone(),
            ledger: ledger.cloned(),
        })
    }
}

pub(super) fn computer_name() -> Option<String> {
    // Use the OS hostname, as the doctor stream does, not the opaque machine ID.
    #[cfg(unix)]
    let name = Some(
        rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned(),
    );
    #[cfg(windows)]
    let name = std::env::var("COMPUTERNAME").ok();
    #[cfg(not(any(unix, windows)))]
    let name: Option<String> = None;
    name.filter(|name| !name.trim().is_empty())
}

pub(super) struct Race {
    request_id: String,
    pub(super) cancel_remote: Option<oneshot::Sender<()>>,
    pub(super) local_failure: Option<Outcome>,
    pub(super) local_finished: bool,
}

impl Race {
    pub(super) fn record(&self, request: &Request, outcome: &Outcome, device: Option<&str>) {
        let Some(outcome) = outcome.presence_answer() else {
            return;
        };
        let Some(ledger) = request
            .any_device
            .as_ref()
            .and_then(|ctx| ctx.ledger.clone())
        else {
            return;
        };
        let mut details = serde_json::json!({
            "outcome": outcome,
            "asking_module": request.module_id,
            "request_id": self.request_id,
        });
        if let Some(device) = device {
            details["device"] = device.into();
        } else {
            details["answered_by"] = "local".into();
        }
        tokio::spawn(async move {
            let result = ledger
                .record(
                    "subc".into(),
                    ActivityRecordRequest {
                        kind: "operator_confirm_outcome".into(),
                        summary: "Operator confirmation answered".into(),
                        subject: None,
                        details: details.as_object().cloned(),
                        on: None,
                    },
                    ActivityActor {
                        principal: Principal::Direct,
                        scope_owner: None,
                        agent_id: None,
                        run_id: None,
                        flow_id: None,
                        project_root: None,
                        workdir: None,
                        project_id: None,
                    },
                    SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64,
                )
                .await;
            if let Err(reason) = result {
                tracing::warn!(target: "subc_daemon::operator_confirm", reason, "activity ledger did not record operator confirmation");
            }
        });
    }
}

fn remote_answer(reply: Option<ModuleControlRpcOutcome>) -> Option<(Outcome, String)> {
    let ModuleControlRpcOutcome::RawResponse(bytes) = reply? else {
        return None;
    };
    let reply: PresenceReply = serde_json::from_slice(&bytes).ok()?;
    let device = reply
        .device
        .filter(|device| phone::valid_fingerprint(device))?;
    let outcome = match reply.outcome {
        PresenceOutcome::Verified => Outcome::from_provider(ProviderResult::Approved),
        PresenceOutcome::Declined => Outcome::declined("person"),
        PresenceOutcome::Unavailable => return None,
    };
    Some((outcome, device))
}

impl OperatorConfirms {
    pub(super) fn any_device_prompt_already_ended(&self, id: u64) -> bool {
        self.lock().prompt.as_ref().is_some_and(|active| {
            active.request.id == id && active.committed && active.any_device.is_some()
        })
    }

    pub(super) fn start_any_device(self: &Arc<Self>, request: &Arc<Request>) {
        let Some(context) = &request.any_device else {
            return;
        };
        let Some(connection) =
            phone::ready_presence_connection(&context.registry, ANY_DEVICE_PRESENCE_CAPABILITY)
        else {
            return;
        };
        let (Some(forwarding), Some(request_id), Some(computer_name), Some(expires_at_ms)) = (
            context.forwarding.upgrade(),
            phone::presence_request_id(),
            computer_name(),
            phone::expires_at_ms(request.delivery_deadline),
        ) else {
            return;
        };
        let (cancel, cancelled) = oneshot::channel();
        {
            let mut state = self.lock();
            let Some(active) = state
                .prompt
                .as_mut()
                .filter(|a| a.request.id == request.id && !a.committed)
            else {
                return;
            };
            active.any_device = Some(Race {
                request_id: request_id.clone(),
                cancel_remote: Some(cancel),
                local_failure: None,
                local_finished: false,
            });
        }
        let body = AnyDevicePresenceRequest::new(
            request_id,
            computer_name,
            request.summary.clone(),
            context.asked_by.clone(),
            expires_at_ms,
        );
        let epoch = context.epoch;
        let request = Arc::clone(request);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let reply = tokio::select! {
                biased;
                _ = cancelled => return,
                reply = timeout_at(request.delivery_deadline, phone::exchange(&forwarding, connection, request.delivery_deadline, &body)) => reply.ok().flatten(),
            };
            let RequestKind::Module(key) = request.kind else {
                unreachable!("only a module confirm can ask paired devices");
            };
            let answer = remote_answer(reply);
            if forwarding
                .with_operator_route(request.ctx.connection_id, key.channel, epoch, |binding| {
                    this.end_any_device(request.id, answer, binding.is_none());
                })
                .is_err()
            {
                this.end_any_device(request.id, None, false);
            }
        });
    }

    fn end_any_device(
        self: &Arc<Self>,
        id: u64,
        reply: Option<(Outcome, String)>,
        route_closed: bool,
    ) {
        let mut state = self.lock();
        #[cfg(test)]
        self.answer_processed.notify_one();
        let Some(active) = state
            .prompt
            .as_mut()
            .filter(|a| a.request.id == id && !a.committed)
        else {
            return;
        };
        let Some(race) = active.any_device.as_mut() else {
            return;
        };
        drop(race.cancel_remote.take());
        let now = Instant::now();
        let (outcome, device) = if route_closed {
            (Outcome::declined("route_closed"), None)
        } else if let Some((outcome, device)) =
            reply.filter(|_| now < active.request.delivery_deadline)
        {
            race.record(&active.request, &outcome, Some(&device));
            (outcome, Some(device))
        } else if let Some(outcome) = race.local_failure.take() {
            (outcome, None)
        } else if now >= active.request.delivery_deadline {
            (Outcome::unavailable("timeout"), None)
        } else {
            // The local provider is still in flight and can answer on its own.
            return;
        };
        active.committed = true;
        if !race.local_finished {
            let reason = if device.is_some() {
                "answered_on_device"
            } else if route_closed {
                "route_closed"
            } else {
                "timeout"
            };
            active.withdrawn.get_or_insert((now, reason));
        }
        let (request, started, shown) = (
            active.request.clone(),
            active.started,
            active.handle.is_some(),
        );
        self.commit_with_device(
            &mut state,
            request,
            outcome,
            started,
            shown,
            device.as_deref(),
        );
        self.wake.notify_one();
    }
}
