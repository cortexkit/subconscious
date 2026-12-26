//! Whether a module runs well enough after its update.
//!
//! A module can be degraded for a reason that no update changes, such as a
//! package that waits for the person, or not run at all, for example on a
//! computer whose graphics card it can't use. If it was so before the update and
//! is so again, the new version made nothing worse, and the parts behind it get
//! their turn. A module that was healthy has to become healthy again.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use serde_json::Value;

use super::{
    super::{
        bus::{BusControl, BusRescan, BusStatus},
        bus_monitoring::{CKBUS_MODULE, NATS_SERVER_MODULE},
        comeback::{Before, Comeback, StillDown, Verdict, SETTLED},
        local_mcp,
        upgrade_executor::RESTART_COMPLETION_TIMEOUT,
        Component, UpgradeTarget,
    },
    SystemUpgradeBackend,
};

const VAULT: &str = match Component::Claustrum.module_id() {
    Some(id) => id,
    None => unreachable!(),
};
const LOOK_AGAIN: Duration = Duration::from_millis(250);
/// How long a module that was well before the update has to get over what it
/// reports. Many wait for others during their first seconds.
const NEW_REPORT_STAYS: Duration = Duration::from_secs(60);
/// The restarts themselves have used some of the time by the first look.
const LAST_BUS_LOOK: Duration = RESTART_COMPLETION_TIMEOUT.saturating_sub(Duration::from_secs(20));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModuleHealth {
    Healthy,
    Degraded,
    /// Not running, failing, or no answer yet.
    Unready,
}

/// The modules that had trouble when this update began, and those that still
/// don't run after it.
pub(super) struct HealthBefore {
    /// `None` until the modules' health has been read.
    degraded: Option<BTreeSet<String>>,
    down: BTreeSet<String>,
    still_down: BTreeMap<String, StillDown>,
    /// The modules that were well before and whose new program runs and reports
    /// something, see [`new_report`].
    reports: BTreeSet<String>,
    pub(super) settle: Duration,
}

impl Default for HealthBefore {
    fn default() -> Self {
        Self {
            degraded: None,
            down: BTreeSet::new(),
            still_down: BTreeMap::new(),
            reports: BTreeSet::new(),
            settle: SETTLED,
        }
    }
}

impl HealthBefore {
    pub(super) fn was_down(&self, module: &str) -> bool {
        self.down.contains(module)
    }

    /// Follows `module` through its new start, if it didn't run before.
    pub(super) fn comeback(&self, module: &str) -> Option<Comeback> {
        self.was_down(module).then(|| Comeback::new(self.settle))
    }

    fn stays_down(&mut self, down: StillDown) {
        self.still_down.insert(down.module_id.clone(), down);
    }

    /// Notes how the wait for a module ended that didn't run before.
    pub(super) fn ended(&mut self, module: &str, verdict: Option<Verdict>) {
        match verdict {
            Some(Verdict::Down { process_runs }) => {
                self.stays_down(StillDown::new(module, process_runs));
            }
            _ => self.runs_again(module),
        }
    }

    fn runs_again(&mut self, module: &str) {
        self.still_down.remove(module);
    }

    pub(super) fn all_still_down(&self) -> Vec<StillDown> {
        self.still_down.values().cloned().collect()
    }
}

/// How a module does after its restart.
#[derive(Default)]
pub(super) struct Settling {
    /// Since when the new program has been degraded.
    degraded: Option<Instant>,
    comeback: Option<Comeback>,
    words: Option<&'static str>,
    /// What a module that was well before the update reports after it.
    pub(super) report: Option<String>,
}

impl Settling {
    pub(super) fn outcome(&self) -> &'static str {
        if let Some(words) = self.words {
            words
        } else if self.degraded.is_some() {
            "is live and degraded, as before the update,"
        } else {
            "is live and healthy"
        }
    }
}

impl SystemUpgradeBackend {
    /// Reads the modules' health once, before the first program is replaced.
    pub(super) fn note_health_before(&mut self) {
        if self.health_before.degraded.is_some() {
            return;
        }
        // Without an answer nothing counts as degraded or down before, so every
        // module has to become healthy.
        let mut list = self.module_list();
        let started = Instant::now();
        while list.as_ref().is_some_and(|list| self.one_is_starting(list))
            && started.elapsed() < self.health_before.settle
        {
            std::thread::sleep(LOOK_AGAIN);
            list = self.module_list();
        }
        let list = list.unwrap_or_default();
        self.health_before.degraded = Some(modules(&list, |row| row["health"] == "degraded"));
        self.health_before.down = modules(&list, |row| Before::read(row) != Before::Other);
        let down = self.health_before.down.clone();
        if !down.is_empty() {
            let noted = crate::window::upgrade_recording::record(|update| update.down_before(down));
            if let Err(error) = noted {
                // Only `ck doctor` reads it, so the update goes on.
                crate::setup::presentation::log(format!(
                    "could not note which modules didn't run before the update: {error}"
                ));
            }
        }
    }

    /// The same for the steps that follow the programs, if none was replaced.
    pub(super) fn note_health_for_the_bus(&mut self) {
        // Fixtures without a service have no health either.
        #[cfg(feature = "test-support")]
        if std::env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            return;
        }
        self.note_health_before();
    }

    fn module_list(&mut self) -> Option<Value> {
        let output = self
            .run_ck_with_runner(&["--json", "module", "list"])
            .ok()?;
        serde_json::from_str(&output).ok()
    }

    /// Whether a module that this update may start again is in the middle of a
    /// start.
    fn one_is_starting(&self, list: &Value) -> bool {
        let mine = |row: &Value| {
            let id = row["module_id"].as_str();
            [CKBUS_MODULE, NATS_SERVER_MODULE, VAULT, local_mcp::MODULE]
                .into_iter()
                .chain(
                    self.targets
                        .values()
                        .filter_map(|item| item.target.module_id()),
                )
                .any(|module| id == Some(module))
        };
        !modules(list, |row| {
            Before::read(row) == Before::Starting && mine(row)
        })
        .is_empty()
    }

    fn degraded_before(&self, target: UpgradeTarget) -> bool {
        self.health_before
            .degraded
            .as_ref()
            .zip(target.module_id())
            .is_some_and(|(degraded, id)| degraded.contains(id))
    }

    pub(super) fn down_before(&self, target: UpgradeTarget) -> bool {
        target
            .module_id()
            .is_some_and(|id| self.health_before.was_down(id))
    }

    /// The module of `target`, if it doesn't run after its update either.
    pub(super) fn module_still_down(&self, target: UpgradeTarget) -> Option<&StillDown> {
        self.health_before.still_down.get(target.module_id()?)
    }

    fn module_status(&mut self, target: UpgradeTarget) -> Result<Option<Value>, String> {
        let module_id = target
            .module_id()
            .ok_or_else(|| format!("{target} is not a supervised module"))?;
        // A module restart rides on the daemon; if the daemon itself is
        // between incarnations when this polls, the status call fails and
        // that is "not yet" under the completion budget, not a verdict.
        let Ok(output) = self.run_ck_with_runner(&["--json", "module", "status", module_id]) else {
            return Ok(None);
        };
        serde_json::from_str(&output)
            .map(Some)
            .map_err(|error| format!("invalid module status JSON for {target}: {error}"))
    }

    /// The module runs at least as well as before the update.
    pub(super) fn module_ready(&mut self, target: UpgradeTarget) -> Result<bool, String> {
        let status = self.module_status(target)?;
        Ok(match module_health(status.as_ref()) {
            ModuleHealth::Healthy => true,
            ModuleHealth::Degraded => {
                self.degraded_before(target)
                    || self.down_before(target)
                    || target
                        .module_id()
                        .is_some_and(|id| self.health_before.reports.contains(id))
            }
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
        let status = self.module_status(target)?;
        let settle = self.health_before.settle.min(budget / 2);
        if self.down_before(target) {
            let comeback = settling
                .comeback
                .get_or_insert_with(|| Comeback::new(settle));
            let verdict = comeback.look(status.as_ref(), Instant::now());
            return Ok(verdict.is_some_and(|verdict| self.came_back(target, verdict, settling)));
        }
        match module_health(status.as_ref()) {
            ModuleHealth::Healthy => {
                settling.degraded = None;
                return Ok(true);
            }
            // Until it has ended, the old program answers with the same state.
            ModuleHealth::Degraded
                if self
                    .module_provenance(target)
                    .is_ok_and(|(_, matches_destination)| matches_destination) =>
            {
                let since = settling.degraded.get_or_insert_with(Instant::now).elapsed();
                if self.degraded_before(target) {
                    return Ok(since >= settle);
                }
                let report = new_report(status.as_ref());
                if since >= NEW_REPORT_STAYS.min(budget * 2 / 3) && report.is_some() {
                    self.health_before
                        .reports
                        .extend(target.module_id().map(str::to_owned));
                    settling.words = Some("is live and reports something");
                    settling.report = report;
                    return Ok(true);
                }
            }
            _ => settling.degraded = None,
        }
        Ok(false)
    }

    /// Whether the wait can end without a failure although there is no more time:
    /// only for a module that didn't run before.
    pub(super) fn excused(&mut self, target: UpgradeTarget, settling: &mut Settling) -> bool {
        settling
            .comeback
            .as_ref()
            .and_then(Comeback::at_deadline)
            .is_some_and(|verdict| self.came_back(target, verdict, settling))
    }

    fn came_back(
        &mut self,
        target: UpgradeTarget,
        verdict: Verdict,
        settling: &mut Settling,
    ) -> bool {
        let module = target.module_id().unwrap_or_default();
        settling.words = Some(match verdict {
            Verdict::Healthy => "is live and healthy",
            Verdict::Degraded => "is live and degraded; it didn't run before the update,",
            Verdict::Down { process_runs } => {
                let down = StillDown::new(module, process_runs);
                let words = down.as_before();
                self.health_before.stays_down(down);
                words
            }
        });
        true
    }

    /// Looks once more at a module that didn't run before the update and ran a
    /// moment ago. If it is down again, that is its old trouble.
    pub(super) fn fell_back(&mut self, target: UpgradeTarget) -> Result<bool, String> {
        if !self.down_before(target)
            || (self.module_ready(target)?
                && self
                    .module_provenance(target)
                    .is_ok_and(|(pid, _)| pid.is_some()))
        {
            return Ok(false);
        }
        let mut comeback = Comeback::new(Duration::ZERO);
        comeback.look(self.module_status(target)?.as_ref(), Instant::now());
        let Some(Verdict::Down { process_runs }) = comeback.at_deadline() else {
            return Ok(false);
        };
        let module = target.module_id().unwrap_or_default();
        self.health_before
            .stays_down(StillDown::new(module, process_runs));
        Ok(true)
    }

    /// The service answers to a start with an error when the program can't even
    /// be started, or when it won't start it. For a module that didn't run before
    /// that is its old trouble. `error` stays one if the service says nothing
    /// about the module.
    pub(super) fn start_failed_as_before(
        &mut self,
        target: UpgradeTarget,
        error: String,
    ) -> Result<String, String> {
        let refused = self
            .module_control
            .as_ref()
            .is_some_and(super::super::ModuleControl::stopped);
        if refused || !self.down_before(target) {
            return Err(error);
        }
        let mut comeback = Comeback::new(Duration::ZERO);
        let status = self.module_status(target)?;
        match comeback.look(status.as_ref(), Instant::now()) {
            Some(Verdict::Down { .. }) => Ok(format!("it didn't start, as before: {error}")),
            _ => Err(error),
        }
    }

    /// Whether the vault didn't run before the update and still doesn't. Nobody
    /// can give the message bus its keys then.
    pub(super) fn vault_stays_down(&mut self) -> bool {
        let Some(mut comeback) = self.health_before.comeback(VAULT) else {
            return false;
        };
        let was_seen = self.health_before.still_down.contains_key(VAULT);
        let deadline = Instant::now() + RESTART_COMPLETION_TIMEOUT;
        loop {
            let status = self
                .run_ck_with_runner(&["--json", "module", "status", VAULT])
                .ok()
                .and_then(|output| serde_json::from_str::<Value>(&output).ok());
            if module_health(status.as_ref()) != ModuleHealth::Unready {
                self.health_before.runs_again(VAULT);
                return false;
            }
            let mut verdict = comeback.look(status.as_ref(), Instant::now());
            if was_seen || Instant::now() >= deadline {
                verdict = verdict.or(comeback.at_deadline());
            }
            if let Some(Verdict::Down { process_runs }) = verdict {
                self.health_before
                    .stays_down(StillDown::new(VAULT, process_runs));
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(LOOK_AGAIN);
        }
    }
}

/// The message bus during an update: a part of it that didn't run before doesn't
/// have to run after it.
pub(super) struct BusAsBefore<'a> {
    control: &'a mut dyn BusControl,
    comebacks: BTreeMap<&'static str, Comeback>,
    still_down: BTreeMap<&'static str, StillDown>,
    /// Shortly before the wait for both parts runs out of time.
    deadline: Option<Instant>,
}

impl<'a> BusAsBefore<'a> {
    pub(super) fn new(control: &'a mut dyn BusControl, before: &HealthBefore) -> Self {
        Self {
            control,
            comebacks: [NATS_SERVER_MODULE, CKBUS_MODULE]
                .into_iter()
                .filter_map(|module| Some((module, before.comeback(module)?)))
                .collect(),
            still_down: BTreeMap::new(),
            deadline: None,
        }
    }

    /// Notes what became of both parts once they were started.
    pub(super) fn finish(self, before: &mut HealthBefore) -> Vec<StillDown> {
        for module in [NATS_SERVER_MODULE, CKBUS_MODULE] {
            match self.still_down.get(module) {
                Some(down) => before.stays_down(down.clone()),
                None => before.runs_again(module),
            }
        }
        self.still_down.into_values().collect()
    }
}

impl BusControl for BusAsBefore<'_> {
    fn stays_down(&mut self, module: &str) -> bool {
        let Some((&id, comeback)) = self
            .comebacks
            .iter_mut()
            .find(|(candidate, _)| **candidate == module)
        else {
            return false;
        };
        let status = self.control.full_status(module);
        let now = self.control.now();
        let deadline = *self.deadline.get_or_insert(now + LAST_BUS_LOOK);
        let mut verdict = comeback.look(status.as_ref(), now);
        if now >= deadline {
            verdict = verdict.or(comeback.at_deadline());
        }
        match verdict {
            Some(Verdict::Down { process_runs }) => {
                self.still_down.insert(id, StillDown::new(id, process_runs));
                true
            }
            Some(Verdict::Degraded) => {
                self.still_down.remove(id);
                true
            }
            Some(Verdict::Healthy) | None => {
                self.still_down.remove(id);
                false
            }
        }
    }
    fn full_status(&mut self, module: &str) -> Option<Value> {
        self.control.full_status(module)
    }
    fn account(&self) -> u32 {
        self.control.account()
    }
    fn port_is_free(&mut self, port: u16) -> bool {
        self.control.port_is_free(port)
    }
    fn status(&mut self, module: &str) -> Result<Option<BusStatus>, String> {
        self.control.status(module)
    }
    fn provenance(&mut self, module: &str) -> Result<Option<u32>, String> {
        self.control.provenance(module)
    }
    fn rescan(&mut self) -> Result<BusRescan, String> {
        self.control.rescan()
    }
    fn restart(&mut self, module: &str, drain: Duration) -> Result<(), String> {
        self.control.restart(module, drain)
    }
    fn now(&mut self) -> Instant {
        self.control.now()
    }
    fn sleep(&mut self, duration: Duration) {
        self.control.sleep(duration);
    }
}

/// What a degraded module tells the person, in its own sentence.
///
/// A new version can know a reason for "degraded" that the old one didn't, such
/// as a login that can't be renewed and was the same before the update. The
/// module works and says what the person can do. If that failed the update, this
/// computer could never get a newer version, because it's the installed `ck` that
/// decides. A module that is degraded and has no such sentence fails the update.
fn new_report(status: Option<&Value>) -> Option<String> {
    let summary = status?["health"]["summary"].as_str()?.trim();
    (!summary.is_empty()).then(|| summary.to_owned())
}

fn module_health(status: Option<&Value>) -> ModuleHealth {
    let Some(status) = status.filter(|status| status["module"]["live"] == true) else {
        return ModuleHealth::Unready;
    };
    match status["health"]["status"].as_str() {
        Some("ok" | "healthy") => ModuleHealth::Healthy,
        Some("degraded") => ModuleHealth::Degraded,
        _ => ModuleHealth::Unready,
    }
}

fn modules(list: &Value, wanted: impl Fn(&Value) -> bool) -> BTreeSet<String> {
    list["modules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| wanted(row))
        .filter_map(|row| row["module_id"].as_str().map(str::to_owned))
        .collect()
}
