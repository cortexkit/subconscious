use super::*;
use crate::{
    config_gate::runtime::Published,
    module_versions::Versions,
    supervise::{ModuleHealthStatus, ModuleSpec, ModuleStatus, SupervisedModule},
};
use subc_control::{ObservedHealth, SupervisorHealthStatus};

impl ControlHandler {
    pub(super) fn supervisor_health_facts(
        &self,
        status: &ModuleStatus,
    ) -> (
        ModuleHealthStatus,
        SupervisorHealthStatus,
        Option<ObservedHealth>,
    ) {
        let reported = stopped_reason::reported_health(status);
        let mut observed = self.supervisor.observed_health(
            &status.module_id,
            status.spawned_at_ms,
            status.spawn_generation,
        );
        let effective = observed.as_mut().map_or(reported.status, |entry| {
            entry.effective_status(reported.status)
        });
        (reported, effective, observed)
    }

    /// State and release facts shared by the local list and the portable read.
    /// Launch diagnostics belong only to the local answer.
    pub(super) fn supervisor_base_entry(
        &self,
        module: &SupervisedModule,
        status: &ModuleStatus,
        configured: &ModuleSpec,
        publication: Option<&Published>,
        versions: Option<&Versions>,
        next_retry_at_ms: Option<u64>,
    ) -> Result<SupervisorEntry, RouterError> {
        let drain = if status.state == crate::supervise::ModuleState::Draining {
            self.forwarding
                .accepting_drain_status(&status.module_id)
                .map_err(RouterError::Forwarding)?
        } else {
            None
        };
        let (_, health, observed) = self.supervisor_health_facts(status);
        let update_hold_until_ms = module.update_hold_until_ms();
        let hold = self.supervisor.module_hold(&status.module_id);
        let stopped = self.why_stopped(status, hold, publication, update_hold_until_ms.is_some());
        let mut entry = SupervisorEntry::new(
            status.module_id.clone(),
            if let Some(hold) = hold {
                hold.supervisor_state().into()
            } else {
                stopped_reason::reported_state(status, stopped.as_ref())
            },
            status.enabled,
            status.live,
            health,
        )
        .with_stopped(stopped)
        .with_next_retry_at_ms(next_retry_at_ms)
        .with_waiting_for_previous_pid(status.waiting_for_previous_pid)
        .with_update_hold_until_ms(update_hold_until_ms);
        if let Some(versions) = versions {
            versions.apply(&mut entry, status, configured);
        }
        entry.observed = observed;
        entry.accepting_drain = drain.is_some().then_some(true);
        entry.drain = drain;
        Ok(entry)
    }
}
