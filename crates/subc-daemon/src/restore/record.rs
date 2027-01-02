use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use subc_control::restore::{
    plan::Plan, Cause, Phase, RestoreBeginReply, RestoreDoneResult, RestoreFinishedResult,
    RestoreFinishedStep, RestoreRecentRun, RestoreRunReply, RestoreStatusState, RestoreTodoList,
    RunState, Step, RESTORE_RUN, STEP_REMOVE_LOST, STEP_SETTINGS,
};

use super::{Refusal, Result, UNAVAILABLE, UNKNOWN};

pub(super) const WEEK_MS: u64 = 7 * super::retention::DAY_MS;
pub(super) const RECENT_LIMIT: usize = 10;

/// Each participant in removal needs to read the confirmed account entry
/// before it can remove its part without a second question.
const REMOVAL_MODULES: &[&str] = &["callosum", "entorhinal", "account", "engram"];

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Records {
    #[serde(default)]
    pub(super) runs: BTreeMap<String, Run>,
    #[serde(default)]
    pub(super) recent: Vec<RestoreRecentRun>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) recent_finished: BTreeMap<String, Vec<ClosedStep>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) recent_dismissed: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) undo_folders: BTreeMap<String, super::retention::UndoFolders>,
    #[serde(default)]
    pub(super) todo: Option<RestoreTodoList>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) todo_sentences: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) pending_starts: BTreeSet<String>,
}

impl fmt::Debug for Records {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The store's debug output may be logged; names and exact plans may not.
        out.debug_struct("RestoreRecords")
            .field("runs", &self.runs.len())
            .field("history", &self.recent.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Run {
    pub(super) id: String,
    pub(super) state: RestoreStatusState,
    plan_bytes: String,
    pub(super) plan_sha256: String,
    pub(super) started_at_ms: u64,
    pub(super) confirmed_at_ms: u64,
    pub(super) last_finished_at_ms: u64,
    pub(super) ended_at_ms: Option<u64>,
    pub(super) age: super::retention::Age,
    /// How many openings there have been. The next one gets the next number.
    pub(super) openings: u64,
    pub(super) open: Option<Opening>,
    /// The last closed opening, for a driver that repeats its result.
    pub(super) closed: Option<(u64, RestoreDoneResult)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) closed_sentence: Option<String>,
    /// Complete journal rows acknowledged with a closed step.
    pub(super) journal_rows: u64,
    pub(super) record_lost: bool,
    pub(super) finished: Vec<ClosedStep>,
    pub(super) parts: BTreeMap<String, Part>,
    /// Modules whose files are, or may be, the restored ones; the first placed first.
    pub(super) placed: Vec<String>,
    /// A module whose placement or start failed. It's taken back before anything else.
    pub(super) rollback: Option<String>,
    /// Whether Backup and Restore has the backup ready for the driver of now.
    pub(super) backup_ready: bool,
    pub(super) lost_removed: bool,
    pub(super) settings_done: bool,
    pub(super) settings_applied: bool,
    pub(super) hold: Hold,
    pub(super) holds: BTreeSet<String>,
    /// Which modules the person had switched on when the restore stopped them.
    pub(super) enabled: BTreeSet<String>,
    pub(super) undoing: bool,
    pub(super) stop_requested: bool,
    /// The module whose interrupted Place or Undo a replacement worker may finish on Stop.
    pub(super) stop_recovery: Option<String>,
    pub(super) stop_recovery_used: bool,
    /// Something went wrong that ends the run, not only one module's part.
    pub(super) broken: bool,
    pub(super) failed: BTreeMap<String, Vec<Cause>>,
    pub(super) causes: Vec<Cause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sentence: Option<String>,
    pub(super) launches_without_progress: u8,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Opening {
    pub(super) number: u64,
    /// None while Backup and Restore gets the backup ready.
    pub(super) step: Option<Step>,
    /// Until the unfinished file is synced, nobody gets this opening.
    pub(super) marker_pending: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Hold {
    /// Which modules have to stop isn't settled yet.
    Wanted,
    /// They can't start any more, but some may still be running.
    Stopping,
    Stopped,
}

/// How far one module of the plan is.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Part {
    pub(super) here: bool,
    /// The digest of the prepared document, from Backup and Restore itself.
    pub(super) document: Option<String>,
    pub(super) prepared: bool,
    #[serde(default)]
    pub(super) check_first: bool,
    /// The early check does not stand in for the check just before placement.
    #[serde(default)]
    pub(super) first_checked: bool,
    pub(super) checked: bool,
    /// A stopped module's placement is complete.
    pub(super) placed: bool,
    /// A running module may have taken data over, which nobody can take back.
    pub(super) added: bool,
    pub(super) back: bool,
    pub(super) undone: bool,
    /// Openings of `place` since the person last said that the run goes on.
    pub(super) placements: u8,
    pub(super) undo_identity: Option<String>,
    /// The process was let go before Stop interrupted the wait for its answer.
    pub(super) stopped_waiting_for_start: bool,
    /// The process must give a new answer after a start cut off by a locked vault.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) retry_start: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sentence: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct ClosedStep {
    pub(super) opening: u64,
    pub(super) module: String,
    pub(super) phase: Phase,
    pub(super) counts: bool,
    pub(super) code: Option<String>,
}

impl ClosedStep {
    fn public(&self) -> RestoreFinishedStep {
        RestoreFinishedStep {
            module: self.module.clone(),
            phase: self.phase,
            counts: self.counts,
            result: self
                .code
                .clone()
                .map_or(RestoreFinishedResult::Done, |code| {
                    RestoreFinishedResult::Refused { code }
                }),
        }
    }
}

impl Records {
    pub(super) fn data_opening(&self) -> Option<(String, super::Marker)> {
        let run = self.runs.get(self.active_id()?)?;
        let open = run.open.as_ref()?;
        let step = open.step.as_ref()?;
        (matches!(step.phase, Phase::Place | Phase::Undo) && run.parts.contains_key(&step.module))
            .then(|| {
                (
                    step.module.clone(),
                    super::Marker {
                        run: run.id.clone(),
                        opening: open.number,
                    },
                )
            })
    }

    pub(crate) fn marker_pending(&self) -> bool {
        self.active_id()
            .and_then(|id| self.runs[id].open.as_ref())
            .is_some_and(|open| open.marker_pending)
    }

    pub(crate) fn stage_new_marker(&mut self, previous: &Self) {
        if let Some((_, marker)) = self
            .data_opening()
            .filter(|open| Some(open) != previous.data_opening().as_ref())
        {
            if let Some(open) = self
                .runs
                .get_mut(&marker.run)
                .and_then(|run| run.open.as_mut())
            {
                open.marker_pending = true;
            }
        }
    }

    pub(crate) fn confirm_marker(&mut self) {
        let Some(id) = self.active_id().map(str::to_owned) else {
            return;
        };
        if let Some(open) = self.runs.get_mut(&id).and_then(|run| run.open.as_mut()) {
            open.marker_pending = false;
        }
    }

    fn closed_marker(&self, module: &str, marker: &super::Marker) -> Option<&ClosedStep> {
        let finished = self
            .runs
            .get(&marker.run)
            .map(|run| &run.finished)
            .or_else(|| self.recent_finished.get(&marker.run))?;
        finished
            .iter()
            .find(|step| step.opening == marker.opening && step.module == module)
    }

    pub(super) fn knows(&self, module: &str, marker: &super::Marker) -> bool {
        self.data_opening()
            .is_some_and(|(part, open)| part == module && open == *marker)
            || self.closed_marker(module, marker).is_some()
    }

    pub(super) fn closed_whole(&self, module: &str, marker: &super::Marker) -> bool {
        self.closed_marker(module, marker).is_some_and(|step| {
            step.code.is_none() && matches!(step.phase, Phase::Place | Phase::Undo)
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty()
            && self.recent.is_empty()
            && self.todo.is_none()
            && self.undo_folders.is_empty()
            && self.pending_starts.is_empty()
    }

    pub(crate) fn modules_to_start(&self) -> BTreeSet<String> {
        self.pending_starts
            .iter()
            .filter(|module| !self.holds(module))
            .cloned()
            .collect()
    }

    pub(crate) fn modules_started(&mut self, started: &BTreeSet<String>) {
        self.pending_starts
            .retain(|module| !started.contains(module));
    }

    pub(crate) fn active_id(&self) -> Option<&str> {
        self.runs
            .values()
            .find(|run| run.running())
            .map(|run| run.id.as_str())
    }

    pub(super) fn half_modules(&self) -> BTreeSet<String> {
        self.runs
            .values()
            .flat_map(Run::half_modules)
            .cloned()
            .collect()
    }

    /// The modules that an unfinished restore still has to bring back, with their data
    /// as it was. Beside the modules whose data is replaced already, they belong to
    /// another state of this computer, so a backup of both together would be a mixture.
    /// Before the first data is replaced there is none.
    pub(crate) fn waiting_modules(&self) -> Result<BTreeSet<String>> {
        let mut modules = BTreeSet::new();
        for run in self.runs.values() {
            modules.extend(run.waiting_modules()?);
        }
        Ok(modules)
    }

    pub(crate) fn holds(&self, module: &str) -> bool {
        self.runs.values().any(|run| run.holds.contains(module))
    }

    /// The one rule for "only one run": no other run is running, and no other run
    /// holds a module. `own` is the run that wants to go on, if it exists already.
    pub(crate) fn require_alone(&self, own: Option<&str>) -> Result<()> {
        let blocking = self
            .runs
            .values()
            .find(|run| Some(run.id.as_str()) != own && (run.running() || !run.holds.is_empty()));
        if let Some(run) = blocking {
            return Err(Refusal::new("restore_open", "A restore is already open.")
                .with_detail(json!({"run": run.id})));
        }
        Ok(())
    }

    pub(crate) fn protects_modules(&self) -> bool {
        self.runs
            .values()
            .any(|run| run.running() || !run.holds.is_empty())
    }

    #[cfg(test)]
    pub(crate) fn confirm(
        &mut self,
        plan: &Plan,
        id: String,
        started_at_ms: u64,
        confirmed_at_ms: u64,
    ) -> Result<RestoreBeginReply> {
        self.confirm_with_checks(plan, &BTreeSet::new(), id, started_at_ms, confirmed_at_ms)
    }

    pub(crate) fn confirm_with_checks(
        &mut self,
        plan: &Plan,
        check_first: &BTreeSet<String>,
        id: String,
        started_at_ms: u64,
        confirmed_at_ms: u64,
    ) -> Result<RestoreBeginReply> {
        self.require_alone(None)?;
        let plan_bytes = plan
            .canonical_bytes()
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or(UNAVAILABLE)?;
        let plan_sha256 = plan.canonical_digest().map_err(|_| UNAVAILABLE)?;
        let run = Run {
            id,
            state: RestoreStatusState::Running,
            plan_bytes,
            plan_sha256,
            started_at_ms,
            confirmed_at_ms,
            last_finished_at_ms: confirmed_at_ms,
            ended_at_ms: None,
            age: super::retention::Age::new(confirmed_at_ms),
            openings: 0,
            open: None,
            closed: None,
            closed_sentence: None,
            journal_rows: 0,
            record_lost: false,
            finished: Vec::new(),
            parts: plan
                .modules
                .iter()
                .map(|row| {
                    let part = Part {
                        check_first: check_first.contains(&row.module),
                        ..Part::default()
                    };
                    (row.module.clone(), part)
                })
                .collect(),
            placed: Vec::new(),
            rollback: None,
            backup_ready: false,
            lost_removed: false,
            settings_done: false,
            settings_applied: false,
            hold: Hold::Wanted,
            holds: BTreeSet::new(),
            enabled: BTreeSet::new(),
            undoing: false,
            stop_requested: false,
            stop_recovery: None,
            stop_recovery_used: false,
            broken: false,
            failed: BTreeMap::new(),
            causes: Vec::new(),
            sentence: None,
            launches_without_progress: 0,
        };
        let reply = RestoreBeginReply {
            run: run.id.clone(),
            plan_sha256: run.plan_sha256.clone(),
        };
        self.runs.insert(run.id.clone(), run);
        // The list has room for one run, and this one needs it from now on.
        if let Some(old) = self.todo.take() {
            self.todo_sentences.clear();
            if self.recent.iter().any(|row| row.run == old.run) {
                self.recent_dismissed.insert(old.run);
            }
        }
        Ok(reply)
    }

    pub(super) fn run_mut(&mut self, id: &str) -> Result<&mut Run> {
        self.runs.get_mut(id).ok_or(UNKNOWN)
    }

    pub(crate) fn lookup(&self, id: &str, module: Option<&str>) -> Result<RestoreRunReply> {
        self.lookup_scoped(id, module, false)
    }

    pub(crate) fn lookup_for_vault(&self, id: &str, module: &str) -> Result<RestoreRunReply> {
        self.lookup_scoped(id, Some(module), true)
    }

    fn lookup_scoped(
        &self,
        id: &str,
        module: Option<&str>,
        vault: bool,
    ) -> Result<RestoreRunReply> {
        let (state, confirmed_at_ms, plan_sha256, plan, step, finished) =
            if let Some(run) = self.runs.get(id) {
                let plan = run.plan()?;
                let removal = run.running()
                    && run
                        .step()
                        .is_some_and(|step| step.module == STEP_REMOVE_LOST)
                    && module.is_some_and(|id| REMOVAL_MODULES.contains(&id));
                // The vault needs the confirmed backup identity before the first step,
                // but does not carry out steps on behalf of any other module.
                if !removal
                    && !(vault && run.running())
                    && module.is_some_and(|id| plan.module(id).is_none())
                {
                    return Err(Refusal::new(
                        "not_in_plan",
                        "The restore plan doesn't name this module.",
                    ));
                }
                let state = module_state(&run.state);
                (
                    state,
                    Some(run.confirmed_at_ms),
                    Some(run.plan_sha256.clone()),
                    run.running().then_some(plan),
                    run.step()
                        .filter(|step| {
                            run.running()
                                && run.open.as_ref().is_some_and(|open| !open.marker_pending)
                                && (removal || module.is_none_or(|id| id == step.module))
                        })
                        .cloned(),
                    run.finished.as_slice(),
                )
            } else if let Some(run) = self.recent.iter().find(|run| run.run == id) {
                if module.is_some() {
                    return Err(UNKNOWN);
                }
                (
                    module_state(&run.state),
                    None,
                    None,
                    None,
                    None,
                    self.recent_finished
                        .get(id)
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                )
            } else {
                return Err(UNKNOWN);
            };
        Ok(RestoreRunReply {
            op: RESTORE_RUN.into(),
            run: id.into(),
            state,
            confirmed_at_ms,
            plan_sha256,
            plan,
            step,
            extra: BTreeMap::from([(
                "finished".into(),
                json!(finished
                    .iter()
                    .filter(|step| !vault || module == Some(step.module.as_str()))
                    .map(ClosedStep::public)
                    .collect::<Vec<_>>()),
            )]),
        })
    }
}

impl Run {
    pub(super) fn step(&self) -> Option<&Step> {
        self.open.as_ref().and_then(|open| open.step.as_ref())
    }

    /// Whether something on this computer or in the account is no longer as it was.
    pub(super) fn changed(&self) -> bool {
        self.lost_removed || self.changed_here()
    }

    pub(super) fn changed_here(&self) -> bool {
        self.undoable() || self.parts.values().any(|part| part.added)
    }

    pub(super) fn undoable(&self) -> bool {
        !self.placed.is_empty() || self.settings_applied
    }

    pub(super) fn has_half_module(&self) -> bool {
        self.half_modules().next().is_some()
    }

    fn half_modules(&self) -> impl Iterator<Item = &String> {
        self.placed.iter().filter(|module| {
            self.holds.contains(*module) && self.parts.get(*module).is_some_and(|part| !part.back)
        })
    }

    /// A stopped restore lets go of the modules that it hasn't touched, so what it holds
    /// doesn't say what is left of its plan.
    fn waiting_modules(&self) -> Result<Vec<String>> {
        let unfinished = matches!(
            self.state,
            RestoreStatusState::Running | RestoreStatusState::Stopped | RestoreStatusState::Partial
        );
        let begun = self.undoable() || self.parts.values().any(|part| part.added);
        if !unfinished || !begun {
            return Ok(Vec::new());
        }
        let waits = |module: &String| {
            !self.placed.contains(module)
                && self
                    .parts
                    .get(module)
                    .is_some_and(|part| !part.back && !part.added)
        };
        let plan = self.plan()?;
        let settings = plan.settings.filter(|settings| settings.changes != 0);
        let mut waiting: Vec<_> = plan
            .modules
            .into_iter()
            .filter(|row| !row.entries.is_empty() && waits(&row.module))
            .map(|row| row.module)
            .collect();
        if settings.is_some() && !self.settings_applied {
            waiting.push(STEP_SETTINGS.into());
        }
        Ok(waiting)
    }

    pub(super) fn running(&self) -> bool {
        self.state == RestoreStatusState::Running
    }

    pub(super) fn plan(&self) -> Result<Plan> {
        Plan::from_slice(self.plan_bytes.as_bytes()).map_err(|_| UNAVAILABLE)
    }

    pub(super) fn expires_at_ms(&self) -> u64 {
        if self.running() {
            self.last_finished_at_ms.saturating_add(WEEK_MS)
        } else {
            self.age
                .looked_at_ms
                .saturating_add(WEEK_MS.saturating_sub(self.age.elapsed_ms))
        }
    }
}

fn module_state(state: &RestoreStatusState) -> RunState {
    match state {
        RestoreStatusState::Running => RunState::Running,
        RestoreStatusState::Expired => RunState::Expired,
        RestoreStatusState::Done | RestoreStatusState::Undone => RunState::Finished,
        _ => RunState::Stopped,
    }
}
