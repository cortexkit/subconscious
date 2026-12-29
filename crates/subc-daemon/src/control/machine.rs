use serde::{de::DeserializeOwned, Serialize};
use subc_control::machine::*;

use super::*;
use crate::machine_copy::{MachineCopy, Refusal};
use crate::supervise::ACCOUNT_BRIDGE;

#[cfg(all(test, unix))]
mod tests;

const REPLACES_QUESTION: &str =
    "Let this computer take the old one's place? Don't use CortexKit on the old one again.";
const REPLACED_QUESTION: &str = "Use this computer again, in place of the one that replaced it? Don't use CortexKit on that one again.";
const REPLACED_WITH_NEW_KEY_QUESTION: &str = "Use this computer again? Only if you've removed the one that replaced it from your account. Otherwise both run the same Fonsos.";
const KEEP_BOTH_QUESTION: &str =
    "Start empty here and keep both computers? What was copied is moved aside, not deleted.";

pub(super) fn is_op(op: &str) -> bool {
    advertised_ops::MACHINE_CLIENT_OPS.contains(&op)
        || advertised_ops::MACHINE_MODULE_OPS.contains(&op)
}

impl ControlHandler {
    pub(super) fn machine_facts(&self) -> MachineFacts {
        self.supervisor
            .machine_copy
            .as_ref()
            .map(|copy| copy.facts())
            .unwrap_or_default()
    }

    pub(super) async fn handle_machine(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        op: &str,
    ) -> Result<Vec<Frame>, RouterError> {
        let connection = ctx.connection_id;
        if op != STATUS {
            let allowed = if matches!(op, ACCOUNT_TOLD | REPLACED) {
                self.reserved_module_launched(ACCOUNT_BRIDGE, connection)
            } else {
                let local = matches!(
                    self.route_openers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&connection),
                    Some(RouteOpenerConnection::Local(_))
                );
                local
                    && self.supervisor.registration_spawn(connection).is_none()
                    && self.claims.binding(connection).is_none()
                    && !self.caller_is_a_modules(connection).await
            };
            if !allowed {
                return refused(
                    &frame,
                    ErrorBody::new(
                        "machine_sender_not_allowed",
                        "This connection can't make that machine request.",
                    ),
                );
            }
        }
        let Some(copy) = self.supervisor.machine_copy.clone() else {
            return refused(&frame, machine_error(Refusal::Unavailable));
        };
        match op {
            STATUS => reply(
                &frame,
                read::<MachineStatusRequest>(&frame).map(|_| copy.status()),
            ),
            BEGIN => self.machine_begin(ctx, &frame, &copy).await,
            _ => {
                let handler = self.clone();
                let ctx = ctx.clone();
                let op = op.to_owned();
                // Once the decision is written, losing the request must not
                // leave modules running on a replaced computer or stopped on
                // one that has just been confirmed.
                tokio::spawn(
                    async move { handler.machine_mutation(&ctx, &frame, &copy, &op).await },
                )
                .await
                .map_err(|error| RouterError::backend(0, 0, error.to_string()))?
            }
        }
    }

    async fn machine_begin(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        copy: &Arc<MachineCopy>,
    ) -> Result<Vec<Frame>, RouterError> {
        let request = match read::<MachineBeginRequest>(frame) {
            Ok(request) => request,
            Err(error) => return refused(frame, error),
        };
        let _operation = copy.operation.lock().await;
        match copy.before_begin(request.decision) {
            Ok(Some(pending)) => return reply(frame, Ok(MachineBeginReply::new(Some(pending)))),
            Ok(None) => {}
            Err(error) => return refused(frame, machine_error(error)),
        }
        let caller = self.resolve_caller(ctx.connection_id).await;
        let status = copy.status();
        let question = match (request.decision, status.state, status.replaced) {
            (MachineDecision::ReplacesOld, MachineState::Replaced, Some(replaced))
                if !replaced.same_key =>
            {
                REPLACED_WITH_NEW_KEY_QUESTION
            }
            (MachineDecision::ReplacesOld, MachineState::Replaced, _) => REPLACED_QUESTION,
            (MachineDecision::ReplacesOld, _, _) => REPLACES_QUESTION,
            (MachineDecision::KeepBoth, _, _) => KEEP_BOTH_QUESTION,
        };
        let outcome = self
            .forwarding
            .operator_confirms()
            .approve_machine_copy(ctx, frame, question, &caller)
            .await;
        if outcome.code != "confirmed" {
            return Ok(vec![outcome.frame(frame)]);
        }
        let pending = write(copy, move |copy| {
            copy.begin(request.decision, crate::clock::wall_now_ms())
        })
        .await;
        reply(frame, pending.map(MachineBeginReply::new))
    }

    async fn machine_mutation(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        copy: &Arc<MachineCopy>,
        op: &str,
    ) -> Result<Vec<Frame>, RouterError> {
        let _operation = copy.operation.lock().await;
        if matches!(op, ACCOUNT_TOLD | REPLACED)
            && !self.reserved_module_launched(ACCOUNT_BRIDGE, ctx.connection_id)
        {
            return refused(
                frame,
                ErrorBody::new(
                    "machine_sender_not_allowed",
                    "This connection can't make that machine request.",
                ),
            );
        }
        match op {
            FINISH => {
                if let Err(error) = read::<MachineFinishRequest>(frame) {
                    return refused(frame, error);
                }
                let _lifecycle = self.supervisor.operation_lock().lock_owned().await;
                if let Err(error) =
                    write(copy, |copy| copy.finish(crate::clock::wall_now_ms())).await
                {
                    return refused(frame, error);
                }
                self.start_after_machine_finish(copy).await;
                reply(frame, Ok(MachineFinishReply::new()))
            }
            DROP => {
                if let Err(error) = read::<MachineDropRequest>(frame) {
                    return refused(frame, error);
                }
                let _lifecycle = self.supervisor.operation_lock().lock_owned().await;
                let held = match write(copy, MachineCopy::drop_decision).await {
                    Ok(held) => held,
                    Err(error) => return refused(frame, error),
                };
                if held {
                    self.machine_availability_changed();
                    let mut stops = tokio::task::JoinSet::new();
                    for module in self.supervisor.list() {
                        if module
                            .status()
                            .is_ok_and(|status| !status.enabled && !status.process_alive)
                        {
                            continue;
                        }
                        stops.spawn(stop_module(module));
                    }
                    let mut all_stopped = true;
                    while let Some(stopped) = stops.join_next().await {
                        all_stopped &= matches!(stopped, Ok(true));
                    }
                    if !all_stopped {
                        return refused(frame, modules_not_stopped());
                    }
                }
                reply(frame, Ok(MachineDropReply::new()))
            }
            ACCOUNT_TOLD => {
                let request = match read::<MachineAccountToldRequest>(frame) {
                    Ok(request) => request,
                    Err(error) => return refused(frame, error),
                };
                let lifecycle = self.supervisor.operation_lock().lock_owned().await;
                match write(copy, move |copy| copy.account_told(request.counts_since_ms)).await {
                    Ok(false) => reply(frame, Ok(MachineAccountToldReply::new())),
                    Ok(true) => {
                        let answer = control_response_body_frame(
                            frame,
                            &MachineAccountToldReply::new(),
                            ACCOUNT_TOLD,
                        )?;
                        // Connected Devices must finish telling the account without
                        // waiting for another module to register or serve a route.
                        let sent = tokio::time::timeout(
                            Duration::from_secs(2),
                            ctx.egress.send_flushed(answer),
                        )
                        .await;
                        let handler = self.clone();
                        let copy = copy.clone();
                        tokio::spawn(async move {
                            let _lifecycle = lifecycle;
                            handler.start_after_machine_finish(&copy).await;
                        });
                        sent.map_or(Ok(Vec::new()), |result| result.map(|()| Vec::new()))
                    }
                    Err(error) => refused(frame, error),
                }
            }
            REPLACED => {
                let request = match read::<MachineReplacedRequest>(frame) {
                    Ok(request) => request,
                    Err(error) => return refused(frame, error),
                };
                let _lifecycle = self.supervisor.operation_lock().lock_owned().await;
                match write(copy, move |copy| {
                    copy.replaced(request.at_ms, request.same_key)
                })
                .await
                {
                    Ok(new_mark) => {
                        self.stop_after_machine_replaced(ctx, frame, copy, new_mark)
                            .await
                    }
                    Err(error) => refused(frame, error),
                }
            }
            _ => unreachable!("known machine mutation"),
        }
    }

    async fn start_after_machine_finish(&self, copy: &MachineCopy) {
        let resume = {
            let mut enabled = copy
                .enabled_before_replacement
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            // The first starts only bring up sign-in. Keep the rest of the
            // remembered enables until the account has been told.
            if copy.status().state.needs_sign_in() {
                enabled.clone()
            } else {
                enabled.take()
            }
        };
        let mut starts = tokio::task::JoinSet::new();
        for module in self.supervisor.list() {
            let id = module.module_id();
            let enabled = module.status().is_ok_and(|status| status.enabled)
                || match &resume {
                    Some(enabled) => enabled.get(id).is_some_and(|was_configured| {
                        // Keep a manual enable, but honor a configuration that
                        // explicitly switched this module off during the hold.
                        !*was_configured || module.configured_enabled().unwrap_or(false)
                    }),
                    // Held since the service started, so only something during the hold can
                    // have stopped the module: an update stops the parts that it changes and
                    // can't start them again here.
                    None => module.configured_enabled().unwrap_or(false),
                };
            if enabled && self.supervisor.module_hold(id).is_none() {
                starts.spawn(async move {
                    if let Err(error) = module.set_enabled(true).await {
                        tracing::warn!(module_id = module.module_id(), %error, "could not start a module after the computer decision");
                    }
                });
            }
        }
        while starts.join_next().await.is_some() {}
        self.machine_availability_changed();
    }

    async fn stop_after_machine_replaced(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        copy: &MachineCopy,
        new_mark: bool,
    ) -> Result<Vec<Frame>, RouterError> {
        let modules = self.supervisor.list();
        copy.enabled_before_replacement
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_or_insert_with(|| {
                modules
                    .iter()
                    .filter(|module| module.status().is_ok_and(|status| status.enabled))
                    .map(|module| {
                        (
                            module.module_id().to_owned(),
                            module.configured_enabled().unwrap_or(false),
                        )
                    })
                    .collect()
            });
        self.machine_availability_changed();
        let mut stops = tokio::task::JoinSet::new();
        let mut caller = None;
        for module in modules {
            // A failed stop can leave a child alive even after it was disabled.
            if !new_mark
                && module
                    .status()
                    .is_ok_and(|status| !status.enabled && !status.process_alive)
            {
                continue;
            }
            if module.module_id() == ACCOUNT_BRIDGE {
                caller = Some(module);
            } else {
                stops.spawn(async move { stop_module(module).await });
            }
        }
        let mut all_stopped = true;
        while let Some(stopped) = stops.join_next().await {
            all_stopped &= matches!(stopped, Ok(true));
        }
        let answer = if all_stopped {
            control_response_body_frame(frame, &MachineReplacedReply::new(), REPLACED)?
        } else {
            control_error_body_frame(frame, modules_not_stopped())?
        };
        // Flush the answer before draining the caller: a child with no
        // outstanding routes can be ended as soon as its drain starts.
        let sent =
            tokio::time::timeout(Duration::from_secs(2), ctx.egress.send_flushed(answer)).await;
        if let Some(module) = caller {
            stop_module(module).await;
        }
        match sent {
            Ok(result) => result.map(|()| Vec::new()),
            Err(_) => Ok(Vec::new()),
        }
    }

    fn machine_availability_changed(&self) {
        let _ = self.registry.catalog_authority_changed();
        self.capability_evaluator.wake_deadline_loop();
        self.refresh_capability_requirements();
    }
}

fn modules_not_stopped() -> ErrorBody {
    ErrorBody::new(
        "machine_unavailable",
        "The computer is held, but not every module stopped.",
    )
}

async fn stop_module(module: crate::supervise::SupervisedModule) -> bool {
    match module.set_enabled(false).await {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(module_id = module.module_id(), %error, "could not stop a module on this replaced computer");
            false
        }
    }
}

async fn write<T: Send + 'static>(
    copy: &Arc<MachineCopy>,
    task: impl FnOnce(&MachineCopy) -> Result<T, Refusal> + Send + 'static,
) -> Result<T, ErrorBody> {
    let copy = copy.clone();
    tokio::task::spawn_blocking(move || task(&copy))
        .await
        .map_err(|_| machine_error(Refusal::Unavailable))?
        .map_err(machine_error)
}

fn read<T: DeserializeOwned>(frame: &Frame) -> Result<T, ErrorBody> {
    serde_json::from_slice(&frame.body)
        .map_err(|_| ErrorBody::new("invalid_control_body", "This machine request is not valid."))
}

fn machine_error(refusal: Refusal) -> ErrorBody {
    match refusal {
        Refusal::NotCopied => ErrorBody::new(
            MACHINE_NOT_COPIED,
            "This CortexKit is not waiting for a computer decision.",
        ),
        Refusal::Changed => ErrorBody::new(
            MACHINE_STATE_CHANGED,
            "This CortexKit's computer decision has changed.",
        ),
        Refusal::InvalidReplacementTime => ErrorBody::new(
            "invalid_control_body",
            "This machine request has an invalid replacement time.",
        ),
        Refusal::UseAgainNotYet => ErrorBody::new(
            crate::MACHINE_USE_AGAIN_NOT_YET,
            "This version can't use a computer again after another one took its place, because the Fonsos and their chats here would be deleted.",
        ),
        Refusal::Unavailable => ErrorBody::new(
            "machine_unavailable",
            "The service can't read or keep the computer fingerprint record right now.",
        ),
    }
}

fn refused(frame: &Frame, error: ErrorBody) -> Result<Vec<Frame>, RouterError> {
    Ok(vec![control_error_body_frame(frame, error)?])
}

fn reply(
    frame: &Frame,
    value: Result<impl Serialize, ErrorBody>,
) -> Result<Vec<Frame>, RouterError> {
    match value {
        Ok(body) => Ok(vec![control_response_body_frame(
            frame,
            &body,
            "machine reply",
        )?]),
        Err(error) => refused(frame, error),
    }
}
