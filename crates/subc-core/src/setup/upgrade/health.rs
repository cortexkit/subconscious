//! Whether a module runs well enough after its update.
//!
//! A module can be degraded for a reason that no update changes, such as a
//! package that waits for the person. If it was so before the update and is so
//! again, the new version made nothing worse, and the parts behind it get
//! their turn. A module that was healthy has to become healthy again.

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use serde_json::Value;

use super::{super::UpgradeTarget, SystemUpgradeBackend};

/// Modules often report degraded for a moment while they start. Only a state
/// that lasts this long is the one that was there before.
const SETTLED: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModuleHealth {
    Healthy,
    Degraded,
    /// Not running, failing, or no answer yet.
    Unready,
}

/// The modules that were degraded when this update began.
#[derive(Default)]
pub(super) struct HealthBefore {
    degraded: Option<BTreeSet<String>>,
}

/// How long a module has reported the state it had before the update.
#[derive(Default)]
pub(super) struct Settling(Option<Instant>);

impl Settling {
    pub(super) fn outcome(&self) -> &'static str {
        if self.0.is_some() {
            "degraded, as before the update,"
        } else {
            "healthy"
        }
    }
}

impl SystemUpgradeBackend {
    /// Reads the modules' health once, before the first program is replaced.
    pub(super) fn note_health_before(&mut self) {
        if self.health_before.degraded.is_some() {
            return;
        }
        // Without an answer nothing counts as degraded before, so every module
        // has to become healthy.
        let degraded = self
            .run_ck_with_runner(&["--json", "module", "list"])
            .ok()
            .and_then(|output| serde_json::from_str::<Value>(&output).ok())
            .map(|list| degraded_modules(&list))
            .unwrap_or_default();
        self.health_before.degraded = Some(degraded);
    }

    fn degraded_before(&self, target: UpgradeTarget) -> bool {
        self.health_before
            .degraded
            .as_ref()
            .zip(target.module_id())
            .is_some_and(|(degraded, id)| degraded.contains(id))
    }

    fn module_health(&mut self, target: UpgradeTarget) -> Result<ModuleHealth, String> {
        let module_id = target
            .module_id()
            .ok_or_else(|| format!("{target} is not a supervised module"))?;
        // A module restart rides on the daemon; if the daemon itself is
        // between incarnations when this polls, the status call fails and
        // that is "not yet" under the completion budget, not a verdict.
        let Ok(output) = self.run_ck_with_runner(&["--json", "module", "status", module_id]) else {
            return Ok(ModuleHealth::Unready);
        };
        let value: Value = serde_json::from_str(&output)
            .map_err(|error| format!("invalid module status JSON for {target}: {error}"))?;
        if value["module"]["live"].as_bool() != Some(true) {
            return Ok(ModuleHealth::Unready);
        }
        Ok(match value["health"]["status"].as_str() {
            Some("ok" | "healthy") => ModuleHealth::Healthy,
            Some("degraded") => ModuleHealth::Degraded,
            _ => ModuleHealth::Unready,
        })
    }

    /// The module runs at least as well as before the update.
    pub(super) fn module_ready(&mut self, target: UpgradeTarget) -> Result<bool, String> {
        Ok(match self.module_health(target)? {
            ModuleHealth::Healthy => true,
            ModuleHealth::Degraded => self.degraded_before(target),
            ModuleHealth::Unready => false,
        })
    }

    /// `module_ready` for a module that was just restarted: the new program
    /// gets time to become healthy before its old trouble is accepted.
    pub(super) fn module_restarted(
        &mut self,
        target: UpgradeTarget,
        budget: Duration,
        settling: &mut Settling,
    ) -> Result<bool, String> {
        match self.module_health(target)? {
            ModuleHealth::Healthy => {
                settling.0 = None;
                return Ok(true);
            }
            // Until it has ended, the old program answers with the same state.
            ModuleHealth::Degraded
                if self.degraded_before(target)
                    && self
                        .module_provenance(target)
                        .is_ok_and(|(_, matches_destination)| matches_destination) =>
            {
                let since = settling.0.get_or_insert_with(Instant::now);
                return Ok(since.elapsed() >= SETTLED.min(budget / 2));
            }
            _ => settling.0 = None,
        }
        Ok(false)
    }
}

fn degraded_modules(list: &Value) -> BTreeSet<String> {
    list["modules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["health"] == "degraded")
        .filter_map(|row| row["module_id"].as_str().map(str::to_owned))
        .collect()
}
