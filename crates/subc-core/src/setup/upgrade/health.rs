//! Whether a module runs well enough after its update.
//!
//! A module can be degraded for a reason that no update changes, such as a
//! package that waits for the person, or not run at all, for example on a
//! computer whose graphics card it can't use. If it was so before the update and
//! is so again, the new version made nothing worse, and the parts behind it get
//! their turn. A module that was healthy has to become healthy again.
//! A damaged database is an exception: the new program may be the first to
//! report damage that the update itself can verify.
//!
//! Healthy alone isn't enough: a module answers its health check with `ok` while
//! it still opens its store. So the service's catalog must also list it as ready.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use serde_json::Value;

use super::{
    super::{
        bus::{BusControl, BusRescan, BusStatus},
        bus_monitoring::{CKBUS_MODULE, NATS_SERVER_MODULE},
        comeback::{Before, Comeback, NotReady, StillDown, Verdict, SETTLED},
        local_mcp,
        parts_off::{PartsOff, Patience, Watch},
        upgrade_executor::RESTART_COMPLETION_TIMEOUT,
        Component, UpgradeTarget,
    },
    SystemUpgradeBackend,
};

mod worse;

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

/// Whether a module does at least as well as before the update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fitness {
    Fit,
    /// Its health is `ok`, but it hasn't said that it is ready.
    NotReady,
    Unhealthy,
}

/// The modules that had trouble when this update began, and those that still
/// don't run after it.
pub(super) struct HealthBefore {
    /// `None` until the modules' health has been read.
    degraded: Option<BTreeSet<String>>,
    /// The service starts nothing, because this computer was copied or another one has
    /// replaced it.
    pub(super) held: Option<crate::machine::Held>,
    down: BTreeSet<String>,
    /// The modules that served calls.
    ran: BTreeSet<String>,
    well: Option<BTreeSet<String>>,
    /// The modules that ran and weren't ready, and why.
    not_ready: BTreeMap<String, NotReady>,
    still_down: BTreeMap<String, StillDown>,
    /// The modules whose new program works, while another one that they need
    /// didn't run at that time.
    alone: BTreeSet<String>,
    /// The modules that were well before and whose new program runs and reports
    /// something, see [`new_report`].
    reports: BTreeSet<String>,
    damaged_before: BTreeSet<String>,
    probed_damage: BTreeMap<String, bool>,
    damage_reported: BTreeSet<String>,
    pub(super) settle: Duration,
    pub(super) report_stays: Duration,
    pub(super) patience: Patience,
}

impl Default for HealthBefore {
    fn default() -> Self {
        Self {
            degraded: None,
            held: None,
            down: BTreeSet::new(),
            ran: BTreeSet::new(),
            well: None,
            not_ready: BTreeMap::new(),
            alone: BTreeSet::new(),
            still_down: BTreeMap::new(),
            reports: BTreeSet::new(),
            damaged_before: BTreeSet::new(),
            probed_damage: BTreeMap::new(),
            damage_reported: BTreeSet::new(),
            settle: SETTLED,
            report_stays: NEW_REPORT_STAYS,
            patience: Patience::default(),
        }
    }
}

impl HealthBefore {
    fn fitness(
        &self,
        module: Option<&str>,
        health: ModuleHealth,
        why: Option<&NotReady>,
    ) -> Fitness {
        let reported = module.is_some_and(|id| self.reports.contains(id));
        let degraded = self
            .degraded
            .as_ref()
            .zip(module)
            .is_some_and(|(parts, id)| parts.contains(id));
        let same_readiness = module.and_then(|id| self.not_ready.get(id)) == why;
        match health {
            ModuleHealth::Healthy
                if why.is_some_and(NotReady::still_starting)
                    && !reported
                    && (degraded || !same_readiness) =>
            {
                Fitness::NotReady
            }
            ModuleHealth::Healthy => Fitness::Fit,
            ModuleHealth::Degraded
                if reported
                    || module.is_some_and(|id| self.was_down(id))
                    || (degraded
                        && (why.is_none_or(|why| !why.still_starting()) || same_readiness)) =>
            {
                Fitness::Fit
            }
            _ => Fitness::Unhealthy,
        }
    }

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
    damaged: Option<Instant>,
    /// Why the new program isn't ready although it says `ok`, and since when.
    not_ready: Option<(NotReady, Instant)>,
    comeback: Option<Comeback>,
    words: Option<&'static str>,
    /// A sentence for the person about a module that is updated and has
    /// something to say, or can't be used yet.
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

    /// What was missing at the last look.
    pub(super) fn missing(&self) -> &'static str {
        if self.not_ready.is_some() {
            "did not become ready"
        } else {
            "did not become healthy"
        }
    }

    pub(super) fn report_line(&self, module: &str) -> Option<String> {
        Some(module_report_line(
            module,
            self.report.as_deref()?,
            self.damaged.is_some(),
        ))
    }

    /// Since when the module isn't ready for this reason.
    fn not_ready_since(&mut self, why: &NotReady) -> Duration {
        if self.not_ready.as_ref().is_none_or(|(last, _)| last != why) {
            self.not_ready = Some((why.clone(), Instant::now()));
        }
        self.not_ready
            .as_ref()
            .map_or(Duration::ZERO, |(_, since)| since.elapsed())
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
        let _quiet = crate::setup::presentation::waiting("the initial health check");
        let started = Instant::now();
        let (list, answered, catalog_answered, not_ready) = loop {
            let list = self.module_list();
            let answered = list.is_some();
            let list = list.unwrap_or_default();
            let catalog = self.read_catalog();
            let not_ready = modules_not_ready(catalog.as_deref().unwrap_or_default());
            if started.elapsed() >= self.health_before.settle
                || !self.one_is_starting(&list, &not_ready)
            {
                break (list, answered, catalog.is_some(), not_ready);
            }
            std::thread::sleep(LOOK_AGAIN);
        };
        let running = modules(&list, |row| {
            row["live"] == true
                && matches!(row["health"].as_str(), Some("ok" | "healthy" | "degraded"))
        });
        // A part we couldn't read before is never evidence that the update made
        // it worse. An unavailable snapshot is not the same as a known empty one.
        self.health_before.well = (list["modules"].is_array() && catalog_answered)
            .then(|| worse::well_before(&list, &not_ready));
        self.health_before.not_ready = not_ready
            .into_iter()
            .filter(|(module, _)| running.contains(module))
            .collect();
        self.health_before.held = list["modules"]
            .as_array()
            .and_then(|modules| crate::machine::Held::in_list(modules));
        self.health_before.degraded = Some(modules(&list, |row| row["health"] == "degraded"));
        self.health_before.ran = modules(&list, |row| row["live"] == true);
        self.health_before.down = modules(&list, |row| Before::read(row) != Before::Other);
        // Also when every module was well: without the note, that isn't known.
        if answered {
            let down = self.health_before.down.clone();
            let not_ready = self.health_before.not_ready.keys().cloned().collect();
            let noted = crate::window::upgrade_recording::record(|update| {
                update.health_before(down, not_ready)
            });
            if let Err(error) = noted {
                // Without this record, cleanup errs on the side of keeping the copies.
                crate::setup::presentation::log(format!(
                    "could not note which modules didn't run or weren't ready before the update: {error}"
                ));
            }
        }
    }

    /// The same for the steps that follow the programs, if none was replaced.
    pub(in crate::setup) fn note_health_for_the_bus(&mut self) {
        // Fixtures without a service have no health either.
        #[cfg(feature = "test-support")]
        if std::env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            return;
        }
        self.note_health_before();
    }

    /// The parts that ran before the update and are off at its end. Each one
    /// that is still stopping or starting gets its time first.
    pub(super) fn wait_for_parts(&mut self) -> Option<PartsOff> {
        let mut ran = self.health_before.ran.clone();
        // A sentence of their own says that these are as they were.
        ran.retain(|module| !self.health_before.still_down.contains_key(module));
        if ran.is_empty() {
            return None;
        }
        let _quiet = crate::setup::presentation::waiting("CortexKit's parts to be healthy");
        let mut watch = Watch::new(ran, self.health_before.patience, Instant::now());
        let mut told = false;
        loop {
            let list = self.module_list();
            if let Some(off) = watch.look(list.as_ref(), Instant::now()) {
                return PartsOff::new(off);
            }
            if !std::mem::replace(&mut told, true) {
                self.lines
                    .completed("Waiting for CortexKit's parts to be healthy.".into());
            }
            std::thread::sleep(LOOK_AGAIN);
        }
    }

    fn module_list(&mut self) -> Option<Value> {
        let output = self
            .run_ck_with_runner(&["--json", "module", "list"])
            .ok()?;
        serde_json::from_str(&output).ok()
    }

    /// The entries of the service's catalog. Unlike the module list, it says
    /// which modules are ready.
    fn catalog(&mut self) -> Vec<Value> {
        self.read_catalog().unwrap_or_default()
    }

    fn read_catalog(&mut self) -> Option<Vec<Value>> {
        self.run_ck_with_runner(&["--json", "catalog"])
            .ok()
            .and_then(|output| serde_json::from_str(&output).ok())
    }

    /// Whether a module that this update may start again is in the middle of a
    /// start.
    fn one_is_starting(&self, list: &Value, not_ready: &BTreeMap<String, NotReady>) -> bool {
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
        // One that is degraded already says what it waits for.
        let opens_its_store = |row: &Value| {
            row["live"] == true
                && matches!(row["health"].as_str(), Some("ok" | "healthy"))
                && row["module_id"]
                    .as_str()
                    .and_then(|module| not_ready.get(module))
                    .is_some_and(NotReady::still_starting)
        };
        !modules(list, |row| {
            (Before::read(row) == Before::Starting || opens_its_store(row)) && mine(row)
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

    /// Whether the module wasn't ready for the same reason before the update.
    fn not_ready_before(&self, target: UpgradeTarget, why: &NotReady) -> bool {
        target
            .module_id()
            .and_then(|id| self.health_before.not_ready.get(id))
            == Some(why)
    }

    /// The same for a module that is degraded now. `None` means that it is ready.
    fn as_ready_as_before(&self, target: UpgradeTarget, why: Option<&NotReady>) -> bool {
        why.is_none_or(|why| !why.still_starting() || self.not_ready_before(target, why))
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
        self.status_of(module_id)
    }

    fn status_of(&mut self, module_id: &str) -> Result<Option<Value>, String> {
        // A module restart rides on the daemon; if the daemon itself is
        // between incarnations when this polls, the status call fails and
        // that is "not yet" under the completion budget, not a verdict.
        let Ok(output) = self.run_ck_with_runner(&["--json", "module", "status", module_id]) else {
            return Ok(None);
        };
        serde_json::from_str(&output)
            .map(Some)
            .map_err(|error| format!("invalid module status JSON for {module_id}: {error}"))
    }

    /// The module runs at least as well as before the update.
    pub(super) fn module_ready(&mut self, target: UpgradeTarget) -> Result<bool, String> {
        Ok(self.fitness(target)? == Fitness::Fit)
    }

    fn fitness(&mut self, target: UpgradeTarget) -> Result<Fitness, String> {
        let status = self.module_status(target)?;
        self.fitness_with_status(target, status.as_ref())
    }

    fn fitness_with_status(
        &mut self,
        target: UpgradeTarget,
        status: Option<&Value>,
    ) -> Result<Fitness, String> {
        if self.failing_with_old_damage(target, status)? {
            if let Some((module, report)) =
                target.module_id().zip(self.damage_report(target, status))
            {
                let line = module_report_line(module, &report, true);
                if self.lines.output == super::UpgradeOutput::Kept {
                    self.lines.kept.push(line);
                } else {
                    self.lines.completed(line);
                }
            }
            return Ok(Fitness::Fit);
        }
        let why = not_ready(status);
        let health = module_health(status);
        let result = self
            .health_before
            .fitness(target.module_id(), health, why.as_ref());
        if result == Fitness::Fit && health == ModuleHealth::Healthy {
            self.note_alone(target, why.as_ref());
        }
        Ok(result)
    }

    /// The last look at a module after its update. A module can stop being ready
    /// for a moment, and that alone must not take a good update back.
    pub(super) fn final_fitness(&mut self, target: UpgradeTarget) -> Result<Fitness, String> {
        let _quiet = crate::setup::presentation::waiting(target.component.person_name());
        let started = Instant::now();
        loop {
            let fitness = self.fitness(target)?;
            if fitness != Fitness::NotReady || started.elapsed() >= self.health_before.settle {
                return Ok(fitness);
            }
            std::thread::sleep(LOOK_AGAIN);
        }
    }

    /// Remembers a module that works but can't be used, because another one that
    /// it needs doesn't run. It is looked at again when the update ends, since
    /// the other one may be a later part of the same update.
    fn note_alone(&mut self, target: UpgradeTarget, why: Option<&NotReady>) {
        let new =
            why.is_some_and(|why| !why.still_starting() && !self.not_ready_before(target, why));
        if let Some(module) = target.module_id().filter(|_| new) {
            self.health_before.alone.insert(module.into());
        }
    }

    /// Why a module that works can't be used, in words that follow its name.
    fn needs_another(&mut self, module: &str, why: Option<&NotReady>) -> Option<String> {
        let why = why.filter(|why| !why.still_starting())?;
        let Some(capability) = why.missing_capability() else {
            return Some("can't be used yet.".into());
        };
        // The catalog keeps what a module provided when it last ran.
        let provider = self.catalog().iter().find_map(|entry| {
            let provides = entry["capabilities"]["provides"].as_array()?;
            entry["module_id"]
                .as_str()
                .filter(|id| *id != module && provides.iter().any(|name| name == capability))
                .map(|id| Component::module_name(None, id).to_owned())
        });
        Some(match provider {
            Some(name) => format!("can't be used yet, because {name} isn't running."),
            None => "can't be used yet, because a part that it needs is missing.".into(),
        })
    }

    /// The updated modules that still wait for another one, each in a sentence.
    pub(super) fn all_alone(&mut self) -> Vec<String> {
        let modules = self.health_before.alone.clone();
        modules
            .iter()
            .filter_map(|module| {
                let status = self.status_of(module).ok()?;
                let why = not_ready(status.as_ref());
                let trouble = self.needs_another(module, why.as_ref())?;
                Some(format!(
                    "{} {trouble}",
                    Component::module_name(None, module)
                ))
            })
            .collect()
    }

    /// Whether the running program is the new one. Until the old one has ended,
    /// it can answer with the same state.
    fn new_program_runs(&mut self, target: UpgradeTarget) -> bool {
        self.module_provenance(target)
            .is_ok_and(|(_, matches_destination)| matches_destination)
    }

    fn failing_with_old_damage(
        &mut self,
        target: UpgradeTarget,
        status: Option<&Value>,
    ) -> Result<bool, String> {
        use crate::window::upgrade_recording::record;

        let Some((module, status)) = target.module_id().zip(status).filter(|(_, status)| {
            status["module"]["live"] == true && status["health"]["status"] == "failing"
        }) else {
            return Ok(false);
        };
        if !self.new_program_runs(target) {
            return Ok(false);
        }
        // The last health check runs after the update's backup was closed.
        // Keep the accepted evidence so both checks give the same verdict.
        if self.health_before.damaged_before.contains(module) {
            return Ok(true);
        }
        let mut damaged_before = false;
        let mut damaged_after = false;
        record(|recording| {
            damaged_before = recording.damaged_stores(module).is_some();
            damaged_after = recording.found_damage_after_start(module);
            Ok(())
        })?;
        if damaged_before {
            self.health_before.damaged_before.insert(module.into());
            return Ok(true);
        }
        let says_damaged = status["health"]["causes"].as_array().is_some_and(|causes| {
            causes
                .iter()
                .any(|cause| cause["code"] == "database_damaged")
        });
        if damaged_after {
            self.health_before.probed_damage.insert(module.into(), true);
            return Ok(says_damaged);
        }
        if let Some(damaged) = self.health_before.probed_damage.get(module) {
            return Ok(says_damaged && *damaged);
        }
        // The new program could already have written to a store without a
        // copy. Probe only on its first failure and require its diagnosis too.
        let found = says_damaged
            .then(|| {
                let probe = self
                    .rollback
                    .store_probes
                    .get(module)
                    .filter(|probe| !probe.uncopied.is_empty())?;
                let folder = super::super::upgrade_backup::final_data_folder(
                    &self.config_path,
                    module,
                    &mut self.runner,
                )
                .ok()
                .flatten()?;
                probe
                    .uncopied
                    .iter()
                    .find(|path| super::super::store_snapshot::damaged_live(&folder, path))
                    .cloned()
            })
            .flatten();
        self.health_before
            .probed_damage
            .insert(module.into(), found.is_some());
        if let Some(path) = found {
            if let Err(error) = record(|recording| recording.note_damage_after_start(module, path))
            {
                crate::setup::presentation::log(format!(
                    "could not record damage to a database of {module}: {error}"
                ));
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn damage_report(&mut self, target: UpgradeTarget, status: Option<&Value>) -> Option<String> {
        let module = target.module_id()?;
        let report = new_report(status)?;
        self.health_before
            .damage_reported
            .insert(module.into())
            .then(|| format!("It says: {report}"))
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
        let why = not_ready(status.as_ref());
        if self.failing_with_old_damage(target, status.as_ref())? {
            if settling.damaged.get_or_insert_with(Instant::now).elapsed() < settle {
                return Ok(false);
            }
            settling.words = Some("is live and reports database damage");
            settling.report = self.damage_report(target, status.as_ref());
            return Ok(true);
        }
        settling.damaged = None;
        if self.down_before(target) {
            let comeback = settling
                .comeback
                .get_or_insert_with(|| Comeback::new(settle));
            let Some(verdict) = comeback.look(status.as_ref(), Instant::now()) else {
                return Ok(false);
            };
            if verdict == Verdict::Degraded {
                self.tell_alone(target, why.as_ref(), settling);
            }
            return Ok(self.came_back(target, verdict, settling));
        }
        let health = module_health(status.as_ref());
        if health == ModuleHealth::Healthy && why.is_none() {
            settling.degraded = None;
            return Ok(true);
        }
        if health == ModuleHealth::Unready || !self.new_program_runs(target) {
            settling.degraded = None;
            settling.not_ready = None;
            return Ok(false);
        }
        let said_enough = self.health_before.report_stays.min(budget * 2 / 3);
        if let (ModuleHealth::Healthy, Some(why)) = (health, &why) {
            settling.degraded = None;
            let since = settling.not_ready_since(why);
            if !self.degraded_before(target) && self.not_ready_before(target, why) {
                if since < settle {
                    return Ok(false);
                }
                settling.words = Some("is live and not ready, as before the update,");
                return Ok(true);
            }
            // The module is done with its start. Going back to its old version
            // wouldn't bring the other module.
            if !why.still_starting() && since >= said_enough {
                settling.words = Some("is live and waits for another module");
                self.tell_alone(target, Some(why), settling);
                return Ok(true);
            }
            return Ok(false);
        }
        settling.not_ready = None;
        let since = settling.degraded.get_or_insert_with(Instant::now).elapsed();
        if self.degraded_before(target) && self.as_ready_as_before(target, why.as_ref()) {
            if since < settle {
                return Ok(false);
            }
            self.tell_alone(target, why.as_ref(), settling);
            return Ok(true);
        }
        let report = new_report(status.as_ref());
        if since >= said_enough && report.is_some() {
            self.health_before
                .reports
                .extend(target.module_id().map(str::to_owned));
            self.note_alone(target, why.as_ref());
            settling.words = Some("is live and reports something");
            settling.report = report.map(|report| format!("It says: {report}"));
            return Ok(true);
        }
        Ok(false)
    }

    /// Lets the person know that the updated module can't be used yet, unless
    /// that was so before.
    fn tell_alone(
        &mut self,
        target: UpgradeTarget,
        why: Option<&NotReady>,
        settling: &mut Settling,
    ) {
        self.note_alone(target, why);
        let module = target.module_id().unwrap_or_default();
        if self.health_before.alone.contains(module) {
            settling.report = self
                .needs_another(module, why)
                .map(|trouble| format!("It {trouble}"));
        }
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
                let origin = settling
                    .comeback
                    .as_ref()
                    .and_then(|seen| seen.health_causes.as_ref());
                let down = StillDown::with_health(module, process_runs, origin);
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
        self.health_before.stays_down(StillDown::with_health(
            module,
            process_runs,
            comeback.health_causes.as_ref(),
        ));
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
        let _quiet = crate::setup::presentation::waiting(Component::Claustrum.person_name());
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
                self.health_before.stays_down(StillDown::with_health(
                    VAULT,
                    process_runs,
                    comeback.health_causes.as_ref(),
                ));
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(LOOK_AGAIN);
        }
    }
}

fn module_report_line(module: &str, report: &str, damaged: bool) -> String {
    let name = Component::module_name(None, module);
    let outcome = if damaged {
        "is updated"
    } else {
        "is updated and runs"
    };
    format!("{name} {outcome}. {report}")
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
                self.still_down.insert(
                    id,
                    StillDown::with_health(id, process_runs, comeback.health_causes.as_ref()),
                );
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
    sentence_for_person(status?["health"]["summary"].as_str()).map(str::to_owned)
}

/// The sentence in the `summary` of a degraded module, if there is one. The
/// clean-up after an update asks this, too, so that both agree on which module
/// is well.
pub(crate) fn sentence_for_person(summary: Option<&str>) -> Option<&str> {
    summary.map(str::trim).filter(|summary| !summary.is_empty())
}

/// Why the module isn't ready, whatever its health says. `None` also where the
/// service's catalog has nothing about it.
fn not_ready(status: Option<&Value>) -> Option<NotReady> {
    NotReady::read(&status?["catalog"])
}

fn module_health(status: Option<&Value>) -> ModuleHealth {
    let Some(status) = status else {
        return ModuleHealth::Unready;
    };
    health_status(&status["module"], status["health"]["status"].as_str())
}

fn health_status(row: &Value, health: Option<&str>) -> ModuleHealth {
    if row["live"] != true {
        return ModuleHealth::Unready;
    }
    match health {
        Some("ok" | "healthy") => ModuleHealth::Healthy,
        Some("degraded") => ModuleHealth::Degraded,
        _ => ModuleHealth::Unready,
    }
}

fn modules_not_ready(catalog: &[Value]) -> BTreeMap<String, NotReady> {
    catalog
        .iter()
        .filter_map(|entry| Some((entry["module_id"].as_str()?.into(), NotReady::read(entry)?)))
        .collect()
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
