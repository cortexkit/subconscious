use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::Value;
use subc_control::{ObservedHealthState, SupervisorHealthStatus as Health};
use tokio::time::Instant;

use crate::supervise::{ExitKind, ModuleState, ModuleStatus, SupervisorHandle};

const FOLLOW_MS: u64 = 10 * 60 * 1000;
// Match the time ck gives a new process to get through startup.
const START_MS: u64 = 60 * 1000;

pub(super) struct RunStatus {
    pub(super) apply: Value,
    pub(super) well_before: Option<BTreeSet<String>>,
}

pub(super) struct Following {
    pub(super) apply: Value,
    finished_at_ms: u64,
    deadline: Option<Instant>,
}

impl Following {
    pub(super) fn active(&mut self, now: u64) -> bool {
        // A wall-clock correction must not reopen an expired health window.
        if !in_window(self.finished_at_ms, now)
            || self
                .deadline
                .is_some_and(|deadline| Instant::now() > deadline)
        {
            self.deadline = None;
        }
        self.deadline.is_some()
    }

    pub(super) fn record(
        previous: &mut Option<Self>,
        mut run: RunStatus,
        supervisor: Option<&SupervisorHandle>,
        now: u64,
    ) -> Value {
        let Some((well_before, finished_at_ms)) =
            run.well_before.zip(run.apply["finished_at_ms"].as_u64())
        else {
            *previous = None;
            return run.apply;
        };
        let last = previous.as_mut().filter(|last| {
            last.apply["run_id"] == run.apply["run_id"] && last.finished_at_ms == finished_at_ms
        });
        let deadline = match last {
            Some(last) => last.active(now).then_some(last.deadline).flatten(),
            None => FOLLOW_MS
                .checked_sub(now.saturating_sub(finished_at_ms))
                .map(|remaining| Instant::now() + Duration::from_millis(remaining)),
        };
        if deadline.is_some() {
            if let Some(supervisor) = supervisor {
                run.apply["worse"] = well_before
                    .into_iter()
                    .filter(|id| is_worse(supervisor, id, now))
                    .collect();
                *previous = Some(Self {
                    apply: run.apply.clone(),
                    finished_at_ms,
                    deadline,
                });
                return run.apply;
            }
        }
        // Keep only the health verdict, not other fields such as attribution,
        // which may legitimately change after the health window closes.
        if let Some(last) = previous
            .as_mut()
            .filter(|last| last.apply["run_id"] == run.apply["run_id"])
        {
            run.apply["worse"] = last.apply["worse"].clone();
            last.apply = run.apply.clone();
        } else {
            *previous = None;
        }
        run.apply
    }
}

fn in_window(ended: u64, now: u64) -> bool {
    now.saturating_sub(ended) <= FOLLOW_MS
}

fn is_worse(supervisor: &SupervisorHandle, id: &str, now: u64) -> bool {
    if supervisor.module_hold(id).is_some() {
        return false;
    }
    let Some(module) = supervisor.get(id) else {
        return true;
    };
    let Ok(status) = module.status_for_control("updates") else {
        return false;
    };
    let observed_failure = supervisor
        .observed_health(id, status.spawned_at_ms, status.spawn_generation)
        .is_some_and(|health| health.state == ObservedHealthState::Unhealthy);
    worse_health(
        &status,
        module.update_hold_until_ms().is_some(),
        observed_failure,
        now,
    )
}

fn worse_health(status: &ModuleStatus, updating: bool, observed_failure: bool, now: u64) -> bool {
    use ModuleState::{
        Disabled, Draining, Failed, Restarting, Running, Starting, Stopped, Unresponsive,
    };

    if !status.enabled || status.state == Disabled || status.stopped_on_request || updating {
        return false;
    }
    // A daemon-initiated replacement can still have the outgoing process's
    // health report. Don't judge the replacement by that report.
    let deliberate = status
        .last_exit
        .as_ref()
        .is_some_and(|exit| exit.kind == ExitKind::DeliberateSeverance);
    if status.state == Draining
        || (status.state == Restarting
            && (deliberate || (status.restart_count == 0 && !observed_failure)))
    {
        return false;
    }
    if observed_failure
        || matches!(status.state, Failed | Stopped | Unresponsive)
        || matches!(
            status.health.status,
            Health::Degraded | Health::Failing | Health::Unresponsive
        )
    {
        return true;
    }
    if status.state == Starting && (status.restart_count == 0 || deliberate) {
        return false;
    }
    let just_spawned = status
        .spawned_at_ms
        .is_some_and(|at| now.saturating_sub(at) < START_MS);
    if status.state == Running
        && (status.restart_count == 0 || deliberate)
        && just_spawned
        && (!status.live || status.health.status == Health::Unknown)
    {
        return false;
    }
    !status.live || status.health.status != Health::Ok
}
