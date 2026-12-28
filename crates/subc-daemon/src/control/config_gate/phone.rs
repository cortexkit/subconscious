//! A phone card is one daemon-owned, endpoint-bound channel-zero request.

use super::*;

#[cfg(all(test, unix))]
#[path = "phone_tests.rs"]
mod tests;

/// Forwarding records a deadline for every request. This one never comes.
const NO_END: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

pub(super) struct ApprovalAttemptGuard {
    owner: std::sync::Weak<crate::config_gate::runtime::RuntimeOwner>,
    attempt: u64,
    pub(super) commit_window: Option<Arc<crate::config_gate::runtime::ApprovalCommitWindow>>,
}

impl ApprovalAttemptGuard {
    pub(super) fn new(
        owner: &Arc<crate::config_gate::runtime::RuntimeOwner>,
        attempt: u64,
    ) -> Self {
        Self {
            owner: Arc::downgrade(owner),
            attempt,
            commit_window: None,
        }
    }
}

impl Drop for ApprovalAttemptGuard {
    fn drop(&mut self) {
        if let Some(window) = &self.commit_window {
            window.expire();
        }
        if let Some(owner) = self.owner.upgrade() {
            owner.cancel_approval(self.attempt);
        }
    }
}

/// A card that was sent to the surface, for taking it down after its request.
pub(super) struct SentCard {
    connection: ConnectionId,
    sink: crate::router::FrameSink,
    cancel: Frame,
    sent_at: Instant,
    yield_request: Option<tokio::sync::oneshot::Sender<bool>>,
}

impl SentCard {
    pub(super) fn connection(&self) -> ConnectionId {
        self.connection
    }

    pub(super) fn sent_at(&self) -> Instant {
        self.sent_at
    }

    pub(super) fn give_place(&mut self, keep_for_exchange: bool) -> bool {
        self.yield_request
            .take()
            .is_some_and(|request| request.send(keep_for_exchange).is_ok())
    }

    pub(super) fn withdraw(self, owner: &crate::config_gate::runtime::RuntimeOwner) {
        if self.sink.try_send(self.cancel.clone()).is_err() {
            owner.queue_phone_withdrawal(self.connection, self.sink, self.cancel);
        }
    }
}

/// Wait for `work` until `deadline`, or without an end.
pub(super) async fn until<T>(
    deadline: Option<Instant>,
    work: impl std::future::Future<Output = T>,
) -> std::result::Result<T, tokio::time::error::Elapsed> {
    match deadline {
        Some(deadline) => timeout_at(deadline, work).await,
        None => Ok(work.await),
    }
}

struct PhoneCardGuard {
    owner: std::sync::Weak<crate::config_gate::runtime::RuntimeOwner>,
    forwarding: Arc<crate::forwarding::ForwardingTable>,
    endpoint: crate::forwarding::ModuleEndpointId,
    sink: crate::router::FrameSink,
    version: u8,
    correlation: u64,
    answered: bool,
    enqueued: bool,
    /// The surface keeps the card when the request merely ends, for example
    /// because its module is drained. Then only a plan that is over takes the
    /// card away from the person who may be reading it.
    keep: bool,
}

impl PhoneCardGuard {
    fn cancel(&self) -> Option<Frame> {
        Frame::build_with_version(
            self.version,
            FrameType::Cancel,
            control_flags(),
            0,
            0,
            self.correlation,
            Vec::new(),
        )
        .ok()
    }
}

impl Drop for PhoneCardGuard {
    fn drop(&mut self) {
        let _ = self
            .forwarding
            .cancel_module_control_rpc(self.endpoint, self.correlation);
        if self.answered || !self.enqueued || self.keep {
            return;
        }
        let Some(cancel) = self.cancel() else {
            return;
        };
        if self.sink.try_send(cancel.clone()).is_err() {
            if let Some(owner) = self.owner.upgrade() {
                owner.queue_phone_withdrawal(
                    self.endpoint.connection_id,
                    self.sink.clone(),
                    cancel,
                );
            }
        }
    }
}

impl ControlHandler {
    pub(super) async fn config_phone_rpc(
        &self,
        runtime: &Arc<crate::config_gate::runtime::RuntimeOwner>,
        attempt: u64,
        connection: ConnectionId,
        deadline: Option<Instant>,
        request: &subc_protocol::consent::ConsentRequest,
        automatic: Option<&tokio::sync::mpsc::UnboundedSender<one_card::CardFeedback>>,
    ) -> std::result::Result<ApprovalReply, GateError> {
        let mut request = request.clone();
        if request.replaces.as_ref() == Some(&request.plan_digest) {
            request.replaces = None;
        }
        for refile in 0..=3 {
            let result = self
                .config_phone_rpc_once(runtime, attempt, connection, deadline, &request, automatic)
                .await;
            let refused_yes = result
                .as_ref()
                .is_err_and(|error| crate::operator_confirm::proof::is_refusal(&error.code));
            if refile == 3 || !refused_yes {
                if refused_yes {
                    if let Some(feedback) = automatic {
                        let _ = feedback.send(one_card::CardFeedback::Answered);
                    }
                }
                return result;
            }
            // The previous terminal reply consumed its correlation. The next
            // request must not recover that reply or replace the card with itself.
            request.fresh_answer = true;
            request.replaces = None;
        }
        unreachable!("the final exchange always returns")
    }

    async fn config_phone_rpc_once(
        &self,
        runtime: &Arc<crate::config_gate::runtime::RuntimeOwner>,
        attempt: u64,
        connection: ConnectionId,
        deadline: Option<Instant>,
        request: &subc_protocol::consent::ConsentRequest,
        automatic: Option<&tokio::sync::mpsc::UnboundedSender<one_card::CardFeedback>>,
    ) -> std::result::Result<ApprovalReply, GateError> {
        use crate::operator_confirm::{approver_questions, proof};
        let unavailable = || {
            GateError::new(
                "approval_surface_unavailable",
                "phone approval surface is unavailable",
            )
        };
        let exchange = async {
            // Consent does not require config.review or a pending generation.
            // Observe the real process feed and active registration directly,
            // including deliberate exits and consent-only swap cutovers.
            let mut process_changes = self.supervisor.subscribe_process_changes("callosum");
            let mut registration_changes = self
                .registry
                .subscribe_module_changes("callosum")
                .map_err(|_| unavailable())?;
            let gate = runtime.module_gate("callosum")?;
            let checked_phone = self.config_phone_surface().await;
            let (pending, invalidated, spawn, mut card) = {
                let _gate = gate.lock().await;
                if checked_phone.as_ref().map(|phone| phone.connection) != Some(connection.get())
                    || self.config_phone_surface_snapshot().await != checked_phone
                {
                    return Err(unavailable());
                }
                let spawn = self
                    .supervisor
                    .current_spawn("callosum")
                    .ok_or_else(unavailable)?;
                let pending = self
                    .forwarding
                    .begin_module_control_rpc_for(
                        "callosum",
                        subc_protocol::consent::CONSENT_V1,
                        deadline.unwrap_or_else(|| Instant::now() + NO_END),
                    )
                    .map_err(|_| unavailable())?;
                // Allocation already owns forwarding state. Arm cleanup before
                // the first bind await, even though no card has been sent yet.
                let card = PhoneCardGuard {
                    owner: Arc::downgrade(runtime),
                    forwarding: self.forwarding.clone(),
                    endpoint: pending.endpoint,
                    sink: pending.module_sink.clone(),
                    version: pending.negotiated_ver,
                    correlation: pending.corr,
                    answered: false,
                    enqueued: false,
                    keep: request.waits,
                };
                let binding = if pending.endpoint.connection_id == connection {
                    let corr = pending.corr;
                    config_work(runtime.clone(), ConfigWake::Delivery, move |owner| {
                        owner.bind_phone_rpc(attempt, connection, corr)
                    })
                    .await
                } else {
                    Err(unavailable())
                };
                let invalidated = binding?;
                (pending, invalidated, spawn, card)
            };
            let PendingModuleControlRpc {
                endpoint,
                module_sink,
                negotiated_ver,
                corr,
                receiver,
            } = pending;
            let proves = proof::connected_devices_proves(&self.registry, connection);
            if request.fresh_answer && !proof::advertises_proofs(&self.registry, connection) {
                return Err(unavailable());
            }
            let frame = Frame::build_with_version(
                negotiated_ver,
                FrameType::Request,
                control_flags(),
                0,
                0,
                corr,
                serde_json::to_vec(request).map_err(|_| unavailable())?,
            )
            .map_err(|_| unavailable())?;
            let (yield_request, yielded) = tokio::sync::oneshot::channel();
            let mut first_sent_ms = 0;
            let response = async {
                module_sink
                    .send_flushed_notifying_enqueue(frame, || {
                        card.enqueued = true;
                        first_sent_ms = crate::config_store::wall_time_ms();
                    })
                    .await
                    .map_err(|_| unavailable())?;
                if let Some((feedback, cancel)) = automatic.zip(card.cancel()) {
                    let _ = feedback.send(one_card::CardFeedback::Sent(SentCard {
                        connection,
                        sink: card.sink.clone(),
                        cancel,
                        sent_at: Instant::now(),
                        yield_request: Some(yield_request),
                    }));
                }
                let outcome = receiver.await.map_err(|_| unavailable())?;
                let response = match outcome {
                    ModuleControlRpcOutcome::RawResponse(bytes) => {
                        serde_json::from_slice::<subc_protocol::consent::ConsentResponse>(&bytes)
                            .ok()
                    }
                    ModuleControlRpcOutcome::Rejected(error) => {
                        if let Some(feedback) = automatic {
                            let _ = feedback.send(one_card::CardFeedback::Refused);
                        }
                        match error.code.as_str() {
                            error_codes::APPROVAL_SURFACE_UNAVAILABLE => return Err(unavailable()),
                            error_codes::APPROVAL_PLAN_TOO_LARGE => {
                                return Err(GateError::new(
                                    error_codes::APPROVAL_PLAN_TOO_LARGE,
                                    "this change is too large for an approval card; change fewer settings at a time",
                                ));
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if response.is_some() {
                    card.answered = true;
                }
                if let Some(response) = response
                    .as_ref()
                    .filter(|response| response.decision.is_approved())
                {
                    let list = runtime.read_approvers();
                    if let Err(judgement) = runtime.check_phone_proof(
                        list.as_deref(),
                        request,
                        response,
                        first_sent_ms,
                        proves,
                    ) {
                        if let Some(waiting) =
                            proof::waiting_key(judgement, list.as_deref(), response.proof.as_ref())
                        {
                            if !runtime.phone_rpc_open(attempt, connection, corr)
                                || deadline.is_some_and(|end| Instant::now() >= end)
                            {
                                return Err(unavailable());
                            }
                            let answer = self.forwarding.operator_confirms().ask_about_waiting_key(
                                waiting.clone(),
                                &self.forwarding,
                                &self.registry,
                            );
                            if approver_questions::allowed(answer).await {
                                let current = runtime.read_approvers();
                                if !runtime.phone_rpc_open(attempt, connection, corr)
                                    || deadline.is_some_and(|end| Instant::now() >= end)
                                    || !current
                                        .as_deref()
                                        .and_then(|list| waiting.current(list))
                                        .is_some_and(|key| waiting.key.matches_taken(key))
                                    || runtime
                                        .check_phone_proof(
                                            current.as_deref(),
                                            request,
                                            response,
                                            first_sent_ms,
                                            true,
                                        )
                                        .is_err()
                                {
                                    return Err(unavailable());
                                }
                                return Ok(ApprovalReply::Phone {
                                    connection: connection.get(),
                                    correlation: corr,
                                    response: Some(response.clone()),
                                });
                            }
                        }
                        runtime.release_phone_rpc(attempt, connection, corr)?;
                        let definition = judgement.definition();
                        let mut error = GateError::new(
                            definition.code,
                            "This device's yes could not be verified.",
                        );
                        error.wire_detail =
                            crate::causes::with_cause(None, crate::causes::new(definition))
                                .map(Box::new);
                        return Err(error);
                    }
                }
                Ok(ApprovalReply::Phone {
                    connection: connection.get(),
                    correlation: corr,
                    response,
                })
            };
            let yield_place = async {
                match yielded.await {
                    Ok(keep) => keep,
                    Err(_) => std::future::pending().await,
                }
            };
            let lifecycle_invalidated = async {
                loop {
                    if self.supervisor.current_spawn("callosum").as_ref() != Some(&spawn)
                        || self
                            .registry
                            .get_module("callosum")
                            .ok()
                            .flatten()
                            .is_none_or(|registration| registration.connection_id != connection)
                        || self
                            .forwarding
                            .active_module_endpoint("callosum")
                            .ok()
                            .flatten()
                            .is_none_or(|current| current != endpoint)
                    {
                        return;
                    }
                    tokio::select! {
                        result = process_changes.changed() => { if result.is_err() { return; } },
                        result = registration_changes.changed() => { if result.is_err() { return; } },
                    }
                }
            };
            let ended = tokio::select! {
                biased;
                _ = invalidated => None,
                _ = lifecycle_invalidated => Some(Err(unavailable())),
                result = until(deadline, response) => Some(match result {
                    Ok(reply) => reply,
                    Err(_) => Ok(ApprovalReply::Phone { connection: connection.get(), correlation: corr, response: None }),
                }),
                keep = yield_place => {
                    // A reply already received wins over a project giving up its place.
                    card.keep &= keep;
                    return Err(GateError::new(one_card::YIELDED, "the settings card gave its place to another project"));
                }
            };
            if let Some(ended) = ended {
                return ended;
            }
            let digest = request.plan_digest.clone();
            let (unwanted, taken_over) = if automatic.is_some() {
                config_work(runtime.clone(), ConfigWake::None, move |owner| {
                    Ok((
                        owner.settings_card_unwanted(&digest, attempt)?,
                        owner.settings_card_taken_over(&digest, attempt)?,
                    ))
                })
                .await
                .unwrap_or_default()
            } else {
                (false, false)
            };
            if unwanted {
                card.keep = false;
                return Err(GateError::new(
                    "settings_card_withdrawn",
                    "the settings card was withdrawn",
                ));
            }
            if taken_over {
                return Err(GateError::new(
                    one_card::ASKED_HERE,
                    "the person is asked about this change at this computer",
                ));
            }
            Err(unavailable())
        };
        // Allocation, module-gate contention and transport backpressure all spend
        // the same card budget. The final facts and commit locks are taken later.
        match until(deadline, exchange).await {
            Ok(result) => result,
            Err(_) => Err(GateError::new(
                "approval_declined",
                "phone approval was unanswered",
            )),
        }
    }
}
