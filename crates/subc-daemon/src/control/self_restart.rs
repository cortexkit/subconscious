//! `module.restart_self`: a module asks the daemon for one planned restart.
//!
//! The answer comes at once. A task then waits until nothing stands in the way
//! and sends the same command as `supervisor.restart` or, for a module that
//! allows two instances, `supervisor.swap`. The module's actor still runs all
//! restarts of a module one after the other.
//!
//! The task waits while
//! - any waiting reason has reached its limit for the last ten minutes,
//! - `ck upgrade` or `ck setup` is changing this install, or a restart of the
//!   service is announced,
//! - an in-place upgrade, a rescan, an approval or a person's stop, restart or
//!   start of this module is under way: they all hold the supervisor's
//!   operation lock,
//! - the module itself starts, restarts, swaps or drains, or
//! - callers already wait for a module that can't be swapped, because it isn't
//!   ready yet. A restart would make them wait for its whole start again.

use super::*;
use crate::{
    scopes::LaunchStanding,
    supervise::{
        self_restart::{Slot, Standing, Waiting},
        SuperviseError, SupervisedModule, SwapRefusal,
    },
};
use subc_protocol::session::{
    ModuleRestartSelf, ModuleRestartSelfReply, ModuleRestartSelfState, MODULE_RESTART_SELF_OP,
    RESTART_SELF_REASON_MAX_BYTES, RESTART_SELF_REFUSED,
};
use tokio::time::Instant;

/// How often the task looks again while something stands in the way. Most of
/// it has no event to wait for, such as an update that another process runs.
const RECHECK: Duration = Duration::from_secs(2);
/// The same after the service refused the restart itself, for example because
/// the module's program file isn't approved. That check reads the file.
const RECHECK_REFUSED: Duration = Duration::from_secs(60);

enum Step {
    /// The request is over. `caused` says whether it led to a restart.
    Over { caused: bool, how: &'static str },
    /// Look again at `at`, or earlier if the request changes.
    Wait { at: Instant, why: &'static str },
    /// The module allows a swap, but this process can't be swapped.
    WithoutSwap,
}

fn wait(why: &'static str) -> Step {
    Step::Wait {
        at: Instant::now() + RECHECK,
        why,
    }
}

const fn over(how: &'static str) -> Step {
    Step::Over { caused: false, how }
}

impl ControlHandler {
    pub(super) async fn handle_module_restart_self(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let request = match serde_json::from_slice::<ModuleRestartSelf>(&frame.body) {
            Ok(request) if request.reason.len() <= RESTART_SELF_REASON_MAX_BYTES => request,
            parsed => {
                let why = match parsed {
                    Ok(_) => {
                        format!("reason is longer than {RESTART_SELF_REASON_MAX_BYTES} bytes")
                    }
                    Err(error) => error.to_string(),
                };
                return Ok(vec![control_error_frame(
                    &frame,
                    "invalid_control_body",
                    format!("malformed {MODULE_RESTART_SELF_OP} body: {why}"),
                )?]);
            }
        };
        let module = match self.restart_self_caller(ctx.connection_id, frame.header.corr)? {
            Ok(module) => module,
            Err(refusal) => return Ok(vec![control_error_body_frame(&frame, refusal)?]),
        };
        info!(
            module_id = module.module_id(),
            reason = request.reason.as_str(),
            "module asked for its own restart"
        );
        let slot = Arc::clone(module.self_restart());
        let unwatched = slot.ask(request.reason);
        let reply = control_response_body_frame(
            &frame,
            &ModuleRestartSelfReply::new(ModuleRestartSelfState::Scheduled),
            MODULE_RESTART_SELF_OP,
        )?;
        // Queue the answer before the drain can queue its notices.
        let sent = ctx.egress.send(reply).await;
        if unwatched {
            let handler = self.clone();
            let module_id = module.module_id().to_owned();
            // Without a strong handle: a module that leaves the configuration
            // must not live on because of its own request.
            drop(module);
            tokio::spawn(async move { handler.watch_self_restart(&module_id, &slot).await });
        }
        sent.map(|()| Vec::new())
    }

    /// The supervised module whose current process holds `connection`, or why
    /// it may not ask. The request itself names no module.
    fn restart_self_caller(
        &self,
        connection: ConnectionId,
        corr: u64,
    ) -> Result<Result<SupervisedModule, ErrorBody>, RouterError> {
        let backend = |error: String| RouterError::backend(0, corr, error);
        let refused = |reason: &str, message: &str| ErrorBody {
            code: RESTART_SELF_REFUSED.into(),
            message: message.into(),
            detail: Some(serde_json::json!({ "reason": reason })),
        };
        let Some(registration) = self
            .registry
            .get_module_by_connection(connection)
            .map_err(|error| backend(error.to_string()))?
        else {
            return Ok(Err(ErrorBody::new(
                "not_registered",
                "a module asks for its restart on its own registered connection",
            )));
        };
        let id = registration.manifest.module_id;
        let holds = |other: Option<crate::registry::ModuleRegistration>| {
            other.is_some_and(|other| other.connection_id == connection)
        };
        if holds(
            self.registry
                .get_candidate(&id)
                .map_err(|error| backend(error.to_string()))?,
        ) {
            return Ok(Err(refused(
                "candidate",
                "this process is a swap candidate and doesn't serve the module yet",
            )));
        }
        let nonce = self.supervisor.spawn_launch_nonce_for(&id);
        let standing = self.connection_is_current_launch(&id, connection, nonce.as_deref());
        let ours = standing != LaunchStanding::NotCurrent
            || self.supervisor.registration_spawn(connection).is_some();
        let Some(module) = self.supervisor.get(&id).filter(|_| ours) else {
            return Ok(Err(ErrorBody::new(
                "not_supervised",
                "the service didn't start this process, so it can't restart it",
            )));
        };
        let serving = holds(
            self.registry
                .get_module(&id)
                .map_err(|error| backend(error.to_string()))?,
        );
        let reason = if serving {
            module
                .self_restart_refusal()
                .map_err(|error| backend(error.to_string()))?
                .or((standing == LaunchStanding::NotCurrent).then_some("stopping"))
        } else {
            Some("draining")
        };
        if let Some(reason) = reason {
            return Ok(Err(refused(
                reason,
                "this process is already on its way out",
            )));
        }
        if standing == LaunchStanding::Unsettled {
            return Ok(Err(ErrorBody::new(
                "busy",
                "the module's current launch cannot be confirmed yet; retry",
            )));
        }
        Ok(Ok(module))
    }

    async fn watch_self_restart(&self, module_id: &str, slot: &Arc<Slot>) {
        let mut waits_for = "";
        let mut may_swap = true;
        while let Some(mut request) = slot.next() {
            match self
                .self_restart_step(module_id, slot, &mut request, may_swap)
                .await
            {
                Step::Over { caused, how } => {
                    info!(
                        module_id,
                        reason = request.reason(),
                        how,
                        "the module's request for its restart is over"
                    );
                    slot.finish(&request, caused);
                    (waits_for, may_swap) = ("", true);
                }
                Step::Wait { at, why } => {
                    if waits_for != why {
                        info!(
                            module_id,
                            reason = request.reason(),
                            why,
                            "the module's own restart waits"
                        );
                        waits_for = why;
                    }
                    slot.wait(at).await;
                }
                Step::WithoutSwap => may_swap = false,
            }
        }
    }

    async fn self_restart_step(
        &self,
        module_id: &str,
        slot: &Arc<Slot>,
        request: &mut Waiting,
        may_swap: bool,
    ) -> Step {
        if self.updates.run_in_progress().await {
            return wait("an update is running");
        }
        let Ok(operation) = self.supervisor.lifecycle_operation(Some(module_id)).await else {
            return wait("the service is being upgraded");
        };
        if slot.current().as_ref() != Some(&*request) {
            // Withdrawn or replaced while this waited for the lock.
            return wait("the request changed");
        }
        let Some(module) = self
            .supervisor
            .get(module_id)
            .filter(|module| Arc::ptr_eq(module.self_restart(), slot))
        else {
            return over("the module left the configuration");
        };
        match module.self_restart_standing(request) {
            Ok(Standing::Running { spawned_at }) => {
                if let Some(spawned_at) = spawned_at {
                    // A request from this process must not wait on a request
                    // that its start already fulfilled.
                    request.drop_fulfilled_by(spawned_at);
                }
            }
            Ok(Standing::Replaced) => return over("the module has started anew since"),
            Ok(Standing::Busy) => return wait("the module is starting, stopping or not answering"),
            Ok(Standing::Down) | Err(_) => return over("the module is stopped"),
        }
        if let Some(due) = slot.due(request).filter(|due| *due > Instant::now()) {
            return Step::Wait {
                at: due,
                why: "a waiting reason has reached its restart limit",
            };
        }
        if self.supervisor.restart_announced() {
            return wait("a restart of the service is announced");
        }
        if self.supervisor.swap_open(module_id) {
            return wait("a swap of the module is still running");
        }
        let swap = may_swap && module.allows_overlap().unwrap_or(false);
        if !swap
            && self
                .registry
                .get_module(module_id)
                .ok()
                .flatten()
                .is_some_and(|registration| !registration.ready)
        {
            return wait("callers wait for the module to become ready");
        }

        self.route_outages.mark_operator_action(module_id);
        let step = if swap {
            // A stop must be able to interrupt the swap, so don't hold the lock.
            drop(operation);
            let result = module.swap_for_module(request.reason()).await;
            after_swap(module_id, result.map(|_| ()))
        } else {
            let result = module.restart_for_module(request.reason()).await;
            let step = after_restart(module_id, result);
            drop(operation);
            step
        };
        // A restart leaves the mark for the outage it opens now.
        if swap || !matches!(step, Step::Over { caused: true, .. }) {
            self.route_outages
                .operator_action_ended_unrefused(module_id);
        }
        step
    }
}

fn after_restart(module_id: &str, result: Result<(), SuperviseError>) -> Step {
    match result {
        Ok(()) => Step::Over {
            caused: true,
            how: "restarted",
        },
        Err(error) => refused_step(module_id, error),
    }
}

fn after_swap(module_id: &str, result: Result<(), SuperviseError>) -> Step {
    match result {
        Ok(()) => Step::Over {
            caused: true,
            how: "swapped",
        },
        Err(SuperviseError::SwapRefused {
            reason: SwapRefusal::AlreadySwapping,
            ..
        }) => wait("a swap of the module is still running"),
        Err(SuperviseError::SwapRefused { .. } | SuperviseError::InvalidSpec { .. }) => {
            Step::WithoutSwap
        }
        // The old process goes on. A plain restart would put the program that
        // just failed in its place.
        Err(error @ SuperviseError::SwapFailed { .. }) => {
            warn!(module_id, %error, "the swap a module asked for failed; the old process goes on");
            Step::Over {
                caused: true,
                how: "the swap failed",
            }
        }
        Err(error) => refused_step(module_id, error),
    }
}

fn refused_step(module_id: &str, error: SuperviseError) -> Step {
    match error {
        SuperviseError::Disabled { .. } | SuperviseError::CommandClosed { .. } => {
            over("the module is stopped")
        }
        SuperviseError::UpgradeInProgress
        | SuperviseError::SwapInProgress { .. }
        | SuperviseError::ConfigDeliveryDeferred { .. } => {
            wait("the module is starting, stopping or not answering")
        }
        error => {
            info!(module_id, %error, "the service doesn't restart the module now");
            Step::Wait {
                at: Instant::now() + RECHECK_REFUSED,
                why: "the service refuses to start the module again",
            }
        }
    }
}

#[cfg(all(test, unix))]
#[path = "self_restart_tests.rs"]
mod tests;
