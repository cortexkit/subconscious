//! Ask paired devices alongside the confirmation prompt on this computer.

use super::phone::{Cancelled, Verdict};
use super::*;
use crate::{
    activity::ActivityLedger, forwarding::ModuleControlRpcOutcome, ForwardingTable, Registry,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Weak,
    },
    time::SystemTime,
};
use subc_control::{ActivityActor, ActivityRecordRequest};
use subc_protocol::session::{
    AnyDevicePresenceRequest, PresenceOutcome, PresenceReply, PresenceRequest,
    ANY_DEVICE_PRESENCE_CAPABILITY, PRESENCE_REQUEST_CAPABILITY,
};

pub(crate) struct AnyDeviceContext {
    origin: Origin,
    asked_by: String,
    forwarding: Weak<ForwardingTable>,
    registry: Arc<Registry>,
    ledger: Option<ActivityLedger>,
    relay_was_ready: AtomicBool,
    waiting: Option<crate::config_store::approvers::WaitingKey>,
}

#[derive(Clone, Copy)]
enum Origin {
    Module { epoch: u32 },
    ConfigApply { local_available: bool },
}

impl AnyDeviceContext {
    /// Phone and desktop routes never fan out, even when their stamp cannot prove presence.
    pub(crate) fn for_operator_confirm(
        binding: &RouteBinding,
        asked_by: &str,
        forwarding: &Arc<ForwardingTable>,
        registry: &Arc<Registry>,
        ledger: Option<&ActivityLedger>,
        relay_ready: bool,
    ) -> Option<Self> {
        (!PhoneContext::is_device_route(binding)).then(|| Self {
            origin: Origin::Module {
                epoch: binding.module_epoch,
            },
            asked_by: asked_by.into(),
            forwarding: Arc::downgrade(forwarding),
            registry: registry.clone(),
            ledger: ledger.cloned(),
            relay_was_ready: relay_ready.into(),
            waiting: None,
        })
    }

    pub(crate) fn for_config_apply(
        asked_by: &str,
        local_available: bool,
        forwarding: &Arc<ForwardingTable>,
        registry: &Arc<Registry>,
        ledger: Option<&ActivityLedger>,
    ) -> Self {
        // Sample the relay before approval admission takes the confirmation lock.
        Self {
            origin: Origin::ConfigApply { local_available },
            asked_by: asked_by.into(),
            forwarding: Arc::downgrade(forwarding),
            registry: registry.clone(),
            ledger: ledger.cloned(),
            relay_was_ready: Self::relay_ready(registry).into(),
            waiting: None,
        }
    }

    pub(super) fn for_approver(
        waiting: crate::config_store::approvers::WaitingKey,
        forwarding: &Arc<ForwardingTable>,
        registry: Arc<Registry>,
    ) -> Self {
        Self {
            origin: Origin::ConfigApply {
                local_available: true,
            },
            asked_by: crate::cortexkit_modules::SERVICE_DISPLAY_NAME.into(),
            forwarding: Arc::downgrade(forwarding),
            relay_was_ready: phone::ready_presence_connection(
                &registry,
                PRESENCE_REQUEST_CAPABILITY,
            )
            .is_some()
            .into(),
            registry,
            ledger: None,
            waiting: Some(waiting),
        }
    }

    pub(crate) fn relay_ready(registry: &Registry) -> bool {
        phone::ready_presence_connection(registry, ANY_DEVICE_PRESENCE_CAPABILITY).is_some()
    }

    pub(super) fn had_ready_relay(context: Option<&Self>) -> bool {
        context.is_some_and(|context| context.relay_was_ready.load(Ordering::Relaxed))
    }

    pub(super) fn refresh_relay_readiness(&self) {
        self.relay_was_ready
            .store(Self::relay_ready(&self.registry), Ordering::Relaxed);
    }

    pub(super) fn local_available(&self) -> bool {
        !matches!(
            self.origin,
            Origin::ConfigApply {
                local_available: false
            }
        )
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

#[derive(Clone, Copy, Default)]
pub(super) enum Audit {
    #[default]
    NotAsked,
    NoConnection,
    Asked(RemoteAudit),
}

impl Audit {
    pub(super) fn fields(self) -> (&'static str, Option<&'static str>, Option<&'static str>) {
        match self {
            Self::NotAsked => ("not_asked", None, None),
            Self::NoConnection => ("no_connection", None, None),
            Self::Asked(remote) => ("asked", Some(remote.outcome), remote.reason),
        }
    }

    /// What `local`, the refusal of this computer's own prompt, becomes when the
    /// devices were asked, too, and none of them answered in time. A device could
    /// have answered, so the person reads that nobody did, not that nobody could be
    /// asked. A refusal that names something to set up here stays as it is.
    pub(super) fn unanswered(self, local: &Outcome) -> Option<Outcome> {
        let Self::Asked(remote) = self else {
            return None;
        };
        if local.code == error_codes::OPERATOR_PRESENCE_UNAVAILABLE {
            let judgement = match remote.reason {
                Some("approval_key_waits") => Some(proof::Judgement::WaitingKey),
                Some("approval_key_unknown") => Some(proof::Judgement::UnknownKey),
                Some("approval_proof_invalid") => Some(proof::Judgement::NoProof),
                _ => None,
            };
            if let Some(judgement) = judgement {
                return Some(Outcome::unavailable(Reason::ApprovalProof(judgement)));
            }
        }
        let nobody = remote.outcome == "timeout" || remote.reason == Some("timed_out");
        let here = local
            .reason()
            .filter(|_| local.code == error_codes::OPERATOR_PRESENCE_UNAVAILABLE)
            .filter(|reason| ["no_presence", "provider_error"].contains(reason))?;
        nobody.then(|| {
            tracing::info!(target: "subc_daemon::operator_confirm", reason = here,
                "nobody answered on a device, and this computer could not show the question");
            Outcome::unavailable(Reason::Timeout)
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct RemoteAudit {
    outcome: &'static str,
    reason: Option<&'static str>,
}

impl RemoteAudit {
    pub(super) const fn new(outcome: &'static str) -> Self {
        Self {
            outcome,
            reason: None,
        }
    }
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

// Match the remote presence codes in subc-client-rs/src/lib.rs, confirm_inner.
// The wire reason is opaque; never copy arbitrary remote text into the audit.
const REMOTE_REASON_CODES: &[&str] = &[
    "app_only",
    "no_key",
    "not_connected",
    "review_unsupported",
    "timed_out",
    "withdrawn",
];

fn audit_reason(reason: &str) -> &'static str {
    REMOTE_REASON_CODES
        .iter()
        .copied()
        .find(|code| *code == reason)
        .unwrap_or("unknown")
}

fn remote_answer(
    reply: Option<ModuleControlRpcOutcome>,
    check_proof: impl FnOnce(&PresenceReply) -> Result<(), proof::Judgement>,
) -> (RemoteAudit, Option<DeviceAnswer>) {
    let bytes = match reply {
        Some(ModuleControlRpcOutcome::RawResponse(bytes)) => bytes,
        Some(ModuleControlRpcOutcome::DeadlineElapsed) => {
            return (RemoteAudit::new("timeout"), None)
        }
        Some(ModuleControlRpcOutcome::Rejected(error)) => {
            let reason = error
                .detail
                .as_ref()
                .and_then(|detail| detail.get("reason"))
                .and_then(serde_json::Value::as_str)
                .map(audit_reason);
            return (
                RemoteAudit {
                    outcome: "unavailable",
                    reason,
                },
                None,
            );
        }
        None | Some(ModuleControlRpcOutcome::ModuleGone(_)) => {
            return (RemoteAudit::new("unavailable"), None)
        }
        Some(
            ModuleControlRpcOutcome::MalformedResponse(_)
            | ModuleControlRpcOutcome::UnexpectedOp { .. }
            | ModuleControlRpcOutcome::Health(..)
            | ModuleControlRpcOutcome::Response(_),
        ) => {
            return (RemoteAudit::new("malformed"), None);
        }
    };
    let Ok(reply) = serde_json::from_slice::<PresenceReply>(&bytes) else {
        return (RemoteAudit::new("malformed"), None);
    };
    let reason = reply.reason.as_deref().map(audit_reason);
    if reply.outcome == PresenceOutcome::Verified {
        if let Err(judgement) = check_proof(&reply) {
            return (
                RemoteAudit {
                    outcome: "unavailable",
                    reason: Some(judgement.definition().code),
                },
                reply
                    .device
                    .filter(|device| phone::valid_fingerprint(device))
                    .map(|device| DeviceAnswer {
                        device,
                        outcome: Err(judgement),
                    }),
            );
        }
    }
    let (outcome, answer) = match reply.outcome {
        PresenceOutcome::Unavailable => ("unavailable", None),
        PresenceOutcome::Verified | PresenceOutcome::Declined => {
            let Some(device) = reply
                .device
                .filter(|device| phone::valid_fingerprint(device))
            else {
                return (
                    RemoteAudit {
                        outcome: "malformed",
                        reason,
                    },
                    None,
                );
            };
            let (outcome, answer) = if reply.outcome == PresenceOutcome::Verified {
                ("verified", Outcome::from_provider(ProviderResult::Approved))
            } else {
                ("declined", Outcome::declined(Reason::Person))
            };
            (
                outcome,
                Some(DeviceAnswer {
                    device,
                    outcome: Ok(answer),
                }),
            )
        }
    };
    (RemoteAudit { outcome, reason }, answer)
}

struct DeviceAnswer {
    device: String,
    outcome: Result<Outcome, proof::Judgement>,
}

impl DeviceAnswer {
    fn verdict(&self) -> Verdict {
        match self.outcome {
            Ok(_) => Verdict::Counted,
            Err(judgement) => Verdict::Refused(judgement),
        }
    }
}

impl OperatorConfirms {
    pub(super) fn start_any_device(self: &Arc<Self>, request: &Arc<Request>) {
        let Some(context) = &request.any_device else {
            return;
        };
        if context.waiting.is_some() {
            self.start_approver_devices(request, context);
            return;
        }
        let Some(connection) =
            phone::ready_presence_connection(&context.registry, ANY_DEVICE_PRESENCE_CAPABILITY)
        else {
            if let Some(active) = self
                .lock()
                .prompt
                .as_mut()
                .filter(|a| a.request.id == request.id && !a.committed)
            {
                active.any_device_audit = Audit::NoConnection;
            }
            return;
        };
        let (Some(forwarding), Some(request_id), Some(computer_name), Some(expires_at_ms)) = (
            context.forwarding.upgrade(),
            phone::presence_request_id(),
            computer_name(),
            phone::expires_at_ms(request.question_deadline),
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
            // A commit that beats the exchange takes this pending attempt as withdrawn.
            active.any_device_audit = Audit::Asked(RemoteAudit::new("withdrawn"));
        }
        // The audit line comes with the answer. This one carries the id that Connected Devices
        // and the phones log as well, so one question can be followed through all of them.
        tracing::info!(target: "subc_daemon::operator_confirm", module_id = %request.module_id,
            request_id = %request_id, expires_at_ms, "operator_confirm_sent_to_devices");
        let mut body = AnyDevicePresenceRequest::new(
            request_id,
            computer_name,
            match context.origin {
                Origin::Module { .. } => request.summary.clone(),
                Origin::ConfigApply { .. } => request.text.clone(),
            },
            context.asked_by.clone(),
            expires_at_ms,
        );
        if phone::supports_words(
            &context.registry,
            connection,
            ANY_DEVICE_PRESENCE_CAPABILITY,
        ) {
            body.words.clone_from(&request.presence_words);
        }
        let origin = context.origin;
        let proves = proof::connected_devices_proves(&context.registry, connection);
        let registry = Arc::clone(&context.registry);
        let request = Arc::clone(request);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut waiting = None;
            let reply = timeout_at(
                request.question_deadline,
                phone::exchange(
                    &forwarding,
                    &registry,
                    connection,
                    request.question_deadline,
                    &body,
                    cancelled,
                ),
            )
            .await;
            let mut target = None;
            let (audit, answer) = match reply {
                Ok(Err(Cancelled)) => return,
                Ok(Ok(reply))
                    if phone::ready_presence_connection(
                        &registry,
                        ANY_DEVICE_PRESENCE_CAPABILITY,
                    ) == Some(connection) =>
                {
                    let reply = reply.map(|received| {
                        target = received.target;
                        received.reply
                    });
                    remote_answer(reply, |reply| {
                        let summary = subc_config::raw_digest(body.summary.as_bytes());
                        let question =
                            cortexkit_approval_statement::presence::Question::AnyDevice {
                                summary_sha256: summary.as_str(),
                            };
                        let list = this.approver_list();
                        let result = super::proof::check_presence(
                            list.as_deref(),
                            reply.proof.as_ref(),
                            super::proof::PresenceQuestion {
                                question,
                                device: reply.device.as_deref(),
                                kind: None,
                                request_id: &body.request_id,
                                expires_at_ms: body.expires_at_ms,
                            },
                            proves,
                        );
                        if let Err(judgement) = result {
                            waiting = proof::waiting_key(
                                judgement,
                                list.as_deref(),
                                reply.proof.as_ref(),
                            );
                        }
                        result
                    })
                }
                Ok(_) => (RemoteAudit::new("unavailable"), None),
                Err(_) => (RemoteAudit::new("timeout"), None),
            };
            let result = target
                .zip(answer.as_ref())
                .map(|(target, answer)| (target, answer.device.clone(), answer.verdict()));
            let answer = answer
                .and_then(|answer| answer.outcome.ok().map(|outcome| (outcome, answer.device)));
            let ask = |state: &State| {
                if let Some(waiting) = waiting.filter(|_| {
                    state.prompt.as_ref().is_some_and(|active| {
                        active.request.id == request.id
                            && !active.committed
                            && Instant::now() < request.question_deadline
                    })
                }) {
                    this.ask_about_waiting_key(waiting, &forwarding, &registry);
                }
            };
            let eligible = match (&request.kind, origin) {
                (RequestKind::Module(key), Origin::Module { epoch }) => forwarding
                    .with_operator_route(request.ctx.connection_id, key.channel, epoch, |binding| {
                        if binding.is_some() {
                            ask(&this.lock());
                        }
                        this.end_any_device(request.id, audit, answer, binding.is_none())
                    })
                    .unwrap_or_else(|_| {
                        this.end_any_device(request.id, audit, None, false);
                        false
                    }),
                (RequestKind::Privileged { .. }, Origin::ConfigApply { .. }) => {
                    // Dropping the Apply request withdraws its queue entry; there is no module route to recheck.
                    ask(&this.lock());
                    this.end_any_device(request.id, audit, answer, false)
                }
                _ => unreachable!("presence context must match the request's origin"),
            };
            if let Some((target, device, verdict)) = result {
                let verdict = if eligible {
                    verdict
                } else {
                    Verdict::AnsweredElsewhere
                };
                target.send(&registry, body.request_id, device, verdict);
            }
        });
    }

    fn start_approver_devices(
        self: &Arc<Self>,
        request: &Arc<Request>,
        context: &AnyDeviceContext,
    ) {
        let Some(waiting) = context.waiting.clone() else {
            return;
        };
        let Some(list) = self.approver_list() else {
            return;
        };
        let devices = super::approver_questions::taken_devices(&list, &waiting);
        if devices.is_empty() {
            return;
        }
        let (Some(forwarding), Some(connection), Some(request_id), Some(expires_at_ms)) = (
            context.forwarding.upgrade(),
            phone::ready_presence_connection(&context.registry, PRESENCE_REQUEST_CAPABILITY),
            phone::presence_request_id(),
            phone::expires_at_ms(request.question_deadline),
        ) else {
            return;
        };
        if !proof::advertises_proofs(&context.registry, connection) {
            return;
        }
        let report_results = phone::ready_presence_connection(
            &context.registry,
            subc_protocol::session::PRESENCE_RESULT_CAPABILITY,
        ) == Some(connection);
        let (cancel, mut cancelled) = oneshot::channel();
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
                request_id,
                cancel_remote: Some(cancel),
                local_failure: None,
                local_finished: false,
            });
            active.any_device_audit = Audit::Asked(RemoteAudit::new("withdrawn"));
        }
        let this = Arc::clone(self);
        let request = Arc::clone(request);
        let registry = Arc::clone(&context.registry);
        let asked_by = context.asked_by.clone();
        tokio::spawn(async move {
            // A broadcast would also ask the device whose key is waiting.
            let mut legs = tokio::task::JoinSet::new();
            let (stop_legs, stop) = tokio::sync::watch::channel(());
            for device in devices {
                let Some(id) = phone::presence_request_id() else {
                    break;
                };
                let mut body = PresenceRequest::new(
                    id,
                    device.clone(),
                    request.text.clone(),
                    asked_by.clone(),
                    expires_at_ms,
                );
                if phone::supports_words(&registry, connection, PRESENCE_REQUEST_CAPABILITY) {
                    body.words.clone_from(&request.presence_words);
                }
                let forwarding = Arc::clone(&forwarding);
                let this = Arc::clone(&this);
                let registry = Arc::clone(&registry);
                let waiting = waiting.clone();
                let deadline = request.question_deadline;
                let mut stop = stop.clone();
                legs.spawn(async move {
                    let is_eligible = |list: &crate::config_store::Approvers| {
                        super::approver_questions::taken_devices(list, &waiting).contains(&device)
                    };
                    if !this.approver_list().as_deref().is_some_and(is_eligible) {
                        return None;
                    }
                    let Some(phone::Received {
                        reply: ModuleControlRpcOutcome::RawResponse(bytes),
                        target,
                    }) = timeout_at(
                        deadline,
                        phone::exchange(
                            &forwarding,
                            &registry,
                            connection,
                            deadline,
                            &body,
                            stop.changed(),
                        ),
                    )
                    .await
                    .ok()?
                    .ok()?
                    else {
                        return None;
                    };
                    if phone::ready_presence_connection(&registry, PRESENCE_REQUEST_CAPABILITY)
                        != Some(connection)
                    {
                        return None;
                    }
                    let reply: PresenceReply = serde_json::from_slice(&bytes).ok()?;
                    if reply.outcome == PresenceOutcome::Unavailable {
                        return None;
                    }
                    let list = this.approver_list().filter(|list| is_eligible(list));
                    let (audit, outcome) = match reply.outcome {
                        _ if list.is_none() => ("unavailable", Err(proof::Judgement::UnknownKey)),
                        PresenceOutcome::Verified => {
                            let digest = subc_config::raw_digest(body.summary.as_bytes());
                            let outcome = proof::check_presence(
                                list.as_deref(),
                                reply.proof.as_ref(),
                                proof::PresenceQuestion {
                                    question:
                                        cortexkit_approval_statement::presence::Question::Device {
                                            summary_sha256: digest.as_str(),
                                        },
                                    device: Some(&device),
                                    kind: None,
                                    request_id: &body.request_id,
                                    expires_at_ms,
                                },
                                true,
                            )
                            .map(|()| Outcome::from_provider(ProviderResult::Approved));
                            ("verified", outcome)
                        }
                        PresenceOutcome::Declined => {
                            ("declined", Ok(Outcome::declined(Reason::Person)))
                        }
                        _ => return None,
                    };
                    Some((
                        RemoteAudit::new(audit),
                        DeviceAnswer { outcome, device },
                        target,
                        body.request_id,
                    ))
                });
            }
            let mut settled = false;
            loop {
                let leg = if settled {
                    legs.join_next().await
                } else {
                    tokio::select! {
                        biased;
                        _ = &mut cancelled => {
                            if !report_results { return; }
                            settled = true;
                            let _ = stop_legs.send(());
                            continue;
                        }
                        leg = legs.join_next() => leg,
                    }
                };
                let Some(leg) = leg else {
                    break;
                };
                let Ok(Some((audit, answer, target, request_id))) = leg else {
                    continue;
                };
                let verdict = answer.verdict();
                let eligible = if settled {
                    false
                } else if let Ok(outcome) = answer.outcome {
                    let eligible = this.end_any_device(
                        request.id,
                        audit,
                        Some((outcome, answer.device.clone())),
                        false,
                    );
                    if !report_results {
                        return;
                    }
                    settled = true;
                    let _ = stop_legs.send(());
                    eligible
                } else {
                    this.lock().prompt.as_ref().is_some_and(|active| {
                        active.request.id == request.id
                            && !active.committed
                            && Instant::now() < request.question_deadline
                    })
                };
                if let Some(target) = target {
                    let verdict = if eligible {
                        verdict
                    } else {
                        Verdict::AnsweredElsewhere
                    };
                    target.send(&registry, request_id, answer.device, verdict);
                }
            }
            if !settled {
                this.end_any_device(request.id, RemoteAudit::new("unavailable"), None, false);
            }
        });
    }

    fn end_any_device(
        self: &Arc<Self>,
        id: u64,
        audit: RemoteAudit,
        reply: Option<(Outcome, String)>,
        route_closed: bool,
    ) -> bool {
        let mut state = self.lock();
        #[cfg(test)]
        self.answer_processed.notify_one();
        let Some(active) = state
            .prompt
            .as_mut()
            .filter(|a| a.request.id == id && !a.committed)
        else {
            return false;
        };
        let Some(race) = active.any_device.as_mut() else {
            return false;
        };
        drop(race.cancel_remote.take());
        active.any_device_audit = Audit::Asked(audit);
        let now = Instant::now();
        let eligible = !route_closed && now < active.request.question_deadline;
        let (outcome, device) = if route_closed {
            (Outcome::declined(Reason::Withdrawn("route_closed")), None)
        } else if let Some((outcome, device)) = reply.filter(|_| eligible) {
            race.record(&active.request, &outcome, Some(&device));
            (outcome, Some(device))
        } else if let Some(outcome) = race.local_failure.take() {
            (outcome, None)
        } else if now >= active.request.question_deadline {
            (Outcome::unavailable(Reason::Timeout), None)
        } else {
            // The local provider is still in flight and can answer on its own.
            return true;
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
        let presence = PresenceAudit {
            any_device: active.any_device_audit,
            winning_device: device.as_deref(),
        };
        self.commit_with_presence(&mut state, request, outcome, started, shown, presence);
        self.wake.notify_one();
        eligible
    }
}
