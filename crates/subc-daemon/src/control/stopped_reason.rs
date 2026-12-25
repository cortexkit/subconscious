//! Why a module isn't running, as `supervisor.list` and `supervisor.health`
//! tell it.

use crate::config_gate::runtime::Published;
use crate::supervise::{ModuleHealthStatus, ModuleState, ModuleStatus};
use subc_control::{stopped_codes as codes, StoppedReason, SupervisorHealthStatus};

/// `None` while the module runs, starts, or waits for a program of an earlier
/// service to end. `start_waits` says why a start has been put off for long.
pub(super) fn stopped_reason(
    status: &ModuleStatus,
    publication: Option<&Published>,
    updating: bool,
    start_waits: impl FnOnce(&str) -> Option<String>,
) -> Option<StoppedReason> {
    if status.process_alive || status.waiting_for_previous_pid.is_some() {
        return None;
    }
    let module = &status.module_id;
    if updating {
        return Some(StoppedReason::new(
            codes::UPDATING,
            "It's stopped for an update.",
        ));
    }
    if !status.enabled {
        return Some(StoppedReason::new(
            codes::SWITCHED_OFF,
            format!("It's switched off. To start it, run ck module start {module}."),
        ));
    }
    if !matches!(status.state, ModuleState::Stopped | ModuleState::Failed) {
        return start_waits(module).map(|why| {
            StoppedReason::new(
                codes::START_WAITS,
                format!("It still waits for its start: {why}. The service keeps trying."),
            )
        });
    }
    if let Some(refused) = publication.and_then(|view| view.stopped_reason(module)) {
        return Some(refused);
    }
    Some(if status.state == ModuleState::Failed {
        StoppedReason::new(
            codes::KEEPS_FAILING,
            format!("It ended too often, or couldn't be started. To try again, run ck module restart {module}."),
        )
    } else {
        StoppedReason::new(
            codes::ENDED,
            format!("It ended by itself. To start it again, run ck module restart {module}."),
        )
    })
}

/// What a module reported while it ran says nothing about it once it has
/// stopped, so a stopped module is never `ok`.
pub(super) fn reported_health(status: &ModuleStatus) -> ModuleHealthStatus {
    let mut health = status.health.clone();
    if !status.process_alive
        && matches!(
            health.status,
            SupervisorHealthStatus::Ok | SupervisorHealthStatus::Degraded
        )
    {
        health.status = SupervisorHealthStatus::Unknown;
        health.detail = None;
        health.summary = None;
        health.metrics = None;
    }
    health
}

/// The state that `supervisor.list` names. A module that the service refuses to
/// start reads `failed`, which every client knows; `stopped` says why.
pub(super) fn reported_state(status: &ModuleStatus, stopped: Option<&StoppedReason>) -> String {
    if stopped.is_some_and(StoppedReason::is_refusal) {
        ModuleState::Failed.to_string()
    } else {
        status.state.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervise::{ModuleSpec, RestartPolicy, Supervisor};
    use std::{sync::Arc, time::Duration};

    #[tokio::test]
    async fn a_stopped_module_never_repeats_the_health_it_had_while_it_ran() {
        let module = Supervisor::new_for_test(
            Arc::new(crate::Registry::default()),
            RestartPolicy::default(),
        )
        .supervise_configured_requested_async(
            ModuleSpec {
                script: None,
                module_id: "example".into(),
                program: "/never-started".into(),
                args: vec![],
                env: vec![],
                reserved: false,
                reserved_prefixes: vec![],
                protocol: subc_control::ModuleProtocol::Subc,
                overlap: Default::default(),
                carry_containment: false,
            },
            false,
            Default::default(),
            None,
            RestartPolicy::default(),
            Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
        let mut status = module.status().unwrap();
        status.health.status = SupervisorHealthStatus::Ok;
        status.health.summary = Some("All good".into());
        let stopped = reported_health(&status);
        assert_eq!(stopped.status, SupervisorHealthStatus::Unknown);
        assert_eq!(stopped.summary, None);
        let reason = stopped_reason(&status, None, false, |_| None).unwrap();
        assert_eq!(reason.code, codes::SWITCHED_OFF);
        assert_eq!(
            stopped_reason(&status, None, true, |_| None).unwrap().code,
            codes::UPDATING
        );

        status.process_alive = true;
        assert_eq!(reported_health(&status), status.health);
        assert_eq!(stopped_reason(&status, None, false, |_| None), None);

        // Ended or failed modules keep their own words and state.
        status.process_alive = false;
        status.enabled = true;
        for (state, code) in [
            (ModuleState::Stopped, codes::ENDED),
            (ModuleState::Failed, codes::KEEPS_FAILING),
        ] {
            status.state = state;
            let reason = stopped_reason(&status, None, false, |_| None);
            assert_eq!(reason.as_ref().unwrap().code, code);
            assert_eq!(reported_state(&status, reason.as_ref()), state.to_string());
        }
        let refused = StoppedReason::new(codes::NEEDS_APPROVAL, "Refused.");
        status.state = ModuleState::Stopped;
        assert_eq!(reported_state(&status, Some(&refused)), "failed");
    }
}
