//! Plans for changed settings files while a module doesn't run. Only the module
//! itself can check its settings, so its changed files wait, and the plan goes
//! on without them.

use std::collections::{BTreeMap, BTreeSet};

use subc_control::config::ConfigPlanView;

use super::*;
use crate::{config_gate::runtime::RuntimeOwner, supervise::ModuleState};

impl ControlHandler {
    /// Plan what the files hold now.
    pub(super) async fn plan_changed_files(
        &self,
        runtime: Arc<RuntimeOwner>,
    ) -> Result<ConfigPlanView, GateError> {
        // What an update wrote needs no approval, so it must not be in this plan.
        let taken = runtime.on_blocking(|owner| owner.adopt_standard_entries());
        if let Err(error) = taken.await {
            tracing::info!(code = %error.code, detail = %error.detail, "entries of a release can't be taken over");
        }
        let mut running = self.running_modules()?;
        loop {
            let mut prepared = runtime
                .prepare_capture_beside(PlanKind::Change, running.clone())
                .await?;
            // Preparing a plan can record observations that delivery reads.
            runtime.notify_delivery_changed();
            for row in prepared.waiting_modules_mut() {
                row.name = self.module_name_for_a_person(&row.module_id);
                let (state, message) = self.why_it_waits(&row.module_id, &row.name);
                row.state = state.into();
                row.message = message;
            }
            let prepared = runtime
                .judge_installation(prepared, self.ready_modules()?)
                .await?;
            let error = match self.review_config_plan(runtime.clone(), prepared).await {
                Err(error) if error.code == "module_review_unavailable" => error,
                result => return result,
            };
            // A module can stop while it's being asked. The next round leaves
            // its files out. One that still runs didn't do its part.
            let now = self.running_modules()?;
            match (&running, &now) {
                (Some(before), Some(after)) if !before.is_subset(after) => running = now,
                _ => return Err(error),
            }
        }
    }

    /// The connection of each module that is ready.
    pub(super) fn ready_modules(&self) -> Result<BTreeMap<String, ConnectionId>, GateError> {
        self.registry
            .ready_connections()
            .map_err(|_| GateError::new("config_unavailable", "registry is unavailable"))
    }

    /// The modules that can be asked. `None` if every one can.
    pub(super) fn running_modules(&self) -> Result<Option<BTreeSet<String>>, GateError> {
        #[cfg(test)]
        if self.config_review_test_reply.is_some() {
            return Ok(None);
        }
        let running = self
            .registry
            .registered_module_ids()
            .map_err(|_| GateError::new("config_unavailable", "registry is unavailable"))?;
        #[cfg(test)]
        let running = running
            .into_iter()
            .chain(self.config_review_test_replies.keys().cloned())
            .collect();
        Ok(Some(running))
    }

    /// Why the module can't check its settings, as a word for programs and a
    /// sentence for a person.
    fn why_it_waits(&self, module: &str, name: &str) -> (&'static str, String) {
        let state = self
            .supervisor
            .get(module)
            .and_then(|module| module.status().ok())
            .map(|status| status.state);
        let (word, why, until) = match state {
            Some(ModuleState::Disabled) => ("off", "is off", "it runs again"),
            Some(ModuleState::Stopped | ModuleState::Draining) => {
                ("stopped", "is stopped", "it runs again")
            }
            Some(ModuleState::Failed) => ("failed", "has failed", "it runs again"),
            Some(
                ModuleState::Starting
                | ModuleState::Restarting
                | ModuleState::Running
                | ModuleState::Unresponsive,
            ) => ("starting", "is still starting", "it runs"),
            None => ("not_running", "isn't running", "it runs again"),
        };
        (
            word,
            format!("{name} {why}, so its changed settings wait until {until}."),
        )
    }
}
