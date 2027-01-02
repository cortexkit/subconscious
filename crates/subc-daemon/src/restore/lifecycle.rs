use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use subc_control::restore::{
    manifest::How, Cause, RestoreAction, RestoreOutcome, RestoreRecentComputer, RestoreRecentRun,
    RestoreStatusState, RestoreTodoList, RestoreTodoRow,
};

use crate::causes;

use super::{
    paths::verify_prepared,
    plan::{display_name, local_time, InstalledRelease},
    record::{Hold, Records, Run, RECENT_LIMIT, WEEK_MS},
    retention::{Age, CleanupAge, DAY_MS, RETENTION_MS},
    schedule::holds,
    Refusal, Result, UNKNOWN,
};

/// A worker that is started again and again without finishing a step won't
/// finish one by itself.
const MAX_LAUNCHES: u8 = 3;
/// Who the tasks belong to that no module of the plan gives the person.
const TASK_OWNER: &str = "ck";

/// Processes that a change of the record starts and stops.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Release {
    pub(crate) start: BTreeSet<String>,
    pub(crate) stop: BTreeSet<String>,
}

pub(crate) enum Launch {
    Nothing,
    Worker(String),
    /// The run was stopped instead.
    Stopped(Release),
}

impl Records {
    /// Keep every module down that must not run while data comes back: all that
    /// `ck` or their own program exchanges while they are stopped, also those
    /// that the backup has nothing for. One that is back already goes on running.
    pub(crate) fn hold(
        &mut self,
        id: &str,
        installed: &BTreeMap<String, InstalledRelease>,
        enabled: &BTreeSet<String>,
    ) -> Result<()> {
        let run = self.run_mut(id)?;
        let plan = run.plan()?;
        for (module, release) in installed {
            let stops = match (plan.module(module), release) {
                (Some(row), _) => holds(row),
                (
                    None,
                    InstalledRelease::Current {
                        rules: Some(rules), ..
                    },
                ) => {
                    let joined = rules.how_joined.filter(|_| plan.joined);
                    matches!(joined.unwrap_or(rules.how), How::Command | How::Copy)
                }
                _ => false,
            };
            if stops
                && !run
                    .parts
                    .get(module)
                    .is_some_and(|part| part.back || part.stopped_waiting_for_start)
            {
                run.hold_module(module, enabled);
            }
        }
        run.hold = Hold::Stopping;
        Ok(())
    }

    /// What `holds` names has ended, or can't be ended.
    pub(crate) fn modules_stopped(&mut self, id: &str, stopped: bool) -> Result<()> {
        let run = self.run_mut(id)?;
        if stopped {
            run.hold = Hold::Stopped;
        } else {
            run.broken = true;
            run.causes = vec![causes::new(causes::MODULE_NOT_STOPPED)];
            run.sentence = None;
        }
        Ok(())
    }

    /// The person wants the run to stop. Without a driver it stops at once.
    pub(crate) fn stop(&mut self, id: &str, worker_alive: bool, now_ms: u64) -> Result<Release> {
        let run = self.run_mut(id)?;
        if !run.running() {
            return match run.state {
                RestoreStatusState::Stopped => Ok(Release::default()),
                _ => Err(Refusal::new(
                    "stop_not_allowed",
                    "This restore isn't running.",
                )),
            };
        }
        run.stop_requested = true;
        if worker_alive {
            return Ok(Release::default());
        }
        self.stop_now(id, now_ms)
    }

    pub(crate) fn stop_now(&mut self, id: &str, now_ms: u64) -> Result<Release> {
        let run = self.run_mut(id)?;
        run.interrupt();
        self.finish(id, RestoreOutcome::Stopped, now_ms)
    }

    pub(crate) fn stopped_at_vault(&mut self, id: &str) -> Result<()> {
        self.run_mut(id)?.sentence = Some(super::STOPPED_AT_VAULT.into());
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        id: &str,
        outcome: RestoreOutcome,
        now_ms: u64,
    ) -> Result<Release> {
        let run = self.run_mut(id)?;
        let plan = run.plan()?;
        let mut release = Release::default();
        match outcome {
            // While a restore is taken back, some modules have their old data
            // again and some don't. None of them runs until that is settled.
            RestoreOutcome::Stopped if run.undoing => (),
            RestoreOutcome::Stopped => {
                // One whose data came back but that never got ready must not run
                // on half a restore. The first start may have let it go already.
                for module in run.placed.clone() {
                    if !run.parts[&module].back
                        && !run.parts[&module].stopped_waiting_for_start
                        && run.holds.insert(module.clone())
                    {
                        release.stop.insert(module);
                    }
                }
                let half: BTreeSet<_> = run
                    .placed
                    .iter()
                    .filter(|module| !run.parts[*module].back)
                    .cloned()
                    .collect();
                release.start = run.release(|module| !half.contains(module));
            }
            RestoreOutcome::Partial
                if !run.undoable() && !run.parts.values().any(|part| part.added) =>
            {
                release.start = run.release(|_| true);
            }
            RestoreOutcome::Done | RestoreOutcome::Partial => {
                let left_out: BTreeSet<_> =
                    run.left_out(&plan).into_iter().map(str::to_owned).collect();
                release.start = run.release(|module| !left_out.contains(module));
            }
            RestoreOutcome::Undone => release.start = run.release(|_| true),
        }
        run.state = match outcome {
            RestoreOutcome::Done => RestoreStatusState::Done,
            RestoreOutcome::Partial => RestoreStatusState::Partial,
            RestoreOutcome::Stopped => RestoreStatusState::Stopped,
            RestoreOutcome::Undone => RestoreStatusState::Undone,
        };
        run.ended_at_ms = Some(now_ms);
        run.age = Age::new(now_ms);
        if outcome != RestoreOutcome::Stopped {
            run.undoing = false;
        }
        run.stop_requested = false;
        run.stop_recovery = None;
        run.stop_recovery_used = false;
        self.pending_starts.extend(release.start.iter().cloned());
        if outcome == RestoreOutcome::Undone {
            self.clear_todo(id);
            self.archive(id, now_ms)?;
        }
        Ok(release)
    }

    /// Go on with the same confirmed plan. A running restore only needs its worker.
    pub(crate) fn resume(&mut self, id: &str, root: &Path) -> Result<()> {
        self.require_alone(Some(id))?;
        let run = self.run_mut(id)?;
        if run.running() {
            return Ok(());
        }
        if run.undoing && run.actions().contains(&RestoreAction::Undo) {
            run.continue_undo();
            return Ok(());
        }
        if !run.actions().contains(&RestoreAction::TryAgain) {
            return Err(Refusal::new(
                "resume_not_allowed",
                "This restore can't continue from its current state.",
            ));
        }
        for (module, part) in &mut run.parts {
            part.placements = 0;
            if !part.placed {
                part.checked = false;
                part.prepared &= part
                    .document
                    .as_deref()
                    .is_some_and(|digest| verify_prepared(root, id, module, digest).is_ok());
            }
        }
        for closed in &mut run.finished {
            closed.counts &= closed.code.is_none();
        }
        run.broken = false;
        run.clear_refusals();
        run.hold = Hold::Wanted;
        run.start_over();
        Ok(())
    }

    /// The question whether to take a restore back, or None if the person has
    /// said yes already and it only needs its worker.
    pub(crate) fn undo_question(&self, id: &str) -> Result<Option<String>> {
        self.require_alone(Some(id))?;
        let run = self.runs.get(id).ok_or(UNKNOWN)?;
        if run.undoing && (run.running() || run.actions().contains(&RestoreAction::Undo)) {
            return Ok(None);
        }
        if !run.actions().contains(&RestoreAction::Undo) {
            return Err(Refusal::new(
                "undo_not_allowed",
                "There is nothing that can be taken back from this restore now.",
            ));
        }
        let plan = run.plan()?;
        let name = Some(lost_name(&plan))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| {
                if plan.this_computer {
                    "this computer".into()
                } else {
                    "the backed-up computer".into()
                }
            });
        Ok(Some(format!(
            "Take back the restore of “{name}” from {}? What you've done with the restored data on this computer since then is taken back, too. CortexKit keeps it for 30 days.",
            local_time(run.confirmed_at_ms)
        )))
    }

    /// The person said yes. Everything stops before the first module is taken back.
    pub(crate) fn undo(&mut self, id: &str, enabled: &BTreeSet<String>) -> Result<()> {
        if self.undo_question(id)?.is_none() {
            let run = self.run_mut(id)?;
            if !run.running() {
                run.continue_undo();
            }
            return Ok(());
        }
        let run = self.run_mut(id)?;
        for row in run.plan()?.modules.iter().filter(|row| holds(row)) {
            run.hold_module(&row.module, enabled);
            if let Some(part) = run.parts.get_mut(&row.module) {
                part.back = false;
            }
        }
        run.hold = Hold::Stopping;
        run.rollback = None;
        run.broken = false;
        run.clear_refusals();
        run.undoing = true;
        run.start_over();
        Ok(())
    }

    pub(crate) fn dismiss(&mut self, id: &str, now_ms: u64) -> Result<Release> {
        const NOT_DISMISSIBLE: Refusal =
            Refusal::new("dismiss_not_allowed", "This restore can't be put away now.");
        if self.recent_dismissed.contains(id) {
            return Ok(Release::default());
        }
        if self.recent.iter().any(|row| row.run == id) {
            if !self
                .todo
                .as_ref()
                .is_some_and(|todo| todo.run == id && todo.rows.iter().any(|row| !row.done))
            {
                return Err(NOT_DISMISSIBLE);
            }
            self.clear_todo(id);
            self.recent_dismissed.insert(id.into());
            return Ok(Release::default());
        }
        let run = self.run_mut(id)?;
        if !run.actions().contains(&RestoreAction::Dismiss) {
            return Err(NOT_DISMISSIBLE);
        }
        let release = Release {
            start: run.release(|_| true),
            ..Release::default()
        };
        self.pending_starts.extend(release.start.iter().cloned());
        self.recent_dismissed.insert(id.into());
        self.archive(id, now_ms)?;
        self.clear_todo(id);
        Ok(release)
    }

    pub(crate) fn expire(&mut self, now_ms: u64) -> Result<()> {
        for cleanup in self
            .undo_folders
            .values_mut()
            .filter_map(|folders| folders.cleanup.as_mut())
        {
            if cleanup.age.elapsed_ms < cleanup.wait_ms {
                cleanup.age.look(now_ms);
            }
        }
        let mut over = Vec::new();
        for run in self.runs.values_mut() {
            if !run.running() && run.age.elapsed_ms < RETENTION_MS {
                run.age.look(now_ms);
            }
            match run.state {
                RestoreStatusState::Stopped | RestoreStatusState::Partial
                    if run.age.elapsed_ms >= WEEK_MS =>
                {
                    run.state = RestoreStatusState::Expired;
                }
                RestoreStatusState::Done if run.age.elapsed_ms >= RETENTION_MS => {
                    over.push(run.id.clone());
                }
                _ => (),
            }
        }
        over.iter().try_for_each(|id| self.archive(id, now_ms))
    }

    /// What the open run needs from the service while it has no driver.
    /// `wanted` says that a worker may be started now.
    pub(crate) fn launch(&mut self, wanted: bool, now_ms: u64) -> Result<Launch> {
        let Some(id) = self.active_id().map(str::to_owned) else {
            return Ok(Launch::Nothing);
        };
        let run = self.run_mut(&id)?;
        let give_up = wanted && run.launches_without_progress >= MAX_LAUNCHES;
        if (run.stop_requested && run.stop_recovery.is_none()) || give_up {
            if give_up {
                run.causes = vec![causes::new(causes::CONTINUE_NO_PROGRESS)];
                run.sentence = None;
            }
            return Ok(Launch::Stopped(self.stop_now(&id, now_ms)?));
        }
        if !wanted {
            return Ok(Launch::Nothing);
        }
        run.launches_without_progress += 1;
        Ok(Launch::Worker(id))
    }

    /// A restore places its first data. What the ones before it set aside doesn't
    /// belong to what's here any more, so they can't be taken back.
    pub(super) fn supersede(&mut self, id: &str, now_ms: u64) -> Result<()> {
        let older: Vec<_> = self
            .runs
            .values()
            .filter(|run| run.id != id && run.changed())
            .map(|run| run.id.clone())
            .collect();
        for run in older {
            self.archive(&run, now_ms)?;
            self.clear_todo(&run);
        }
        Ok(())
    }

    fn archive(&mut self, id: &str, now_ms: u64) -> Result<()> {
        let run = self.runs.remove(id).ok_or(UNKNOWN)?;
        let plan = run.plan()?;
        if let Some(folders) = self.undo_folders.get_mut(id) {
            let unreadable = plan
                .modules
                .iter()
                .flat_map(|row| &row.lost_here)
                .any(|row| row.what.as_str() == "unreadable");
            let kept = RETENTION_MS.saturating_sub(run.age.elapsed_ms);
            let put_away =
                self.recent_dismissed.contains(id) && run.state == RestoreStatusState::Done;
            // The question promised 30 days for a store that nobody could read.
            let wait_ms = if put_away && !unreadable {
                kept.min(DAY_MS)
            } else {
                kept.max(DAY_MS)
            };
            folders.cleanup = Some(CleanupAge {
                age: Age::new(now_ms),
                wait_ms,
            });
        }
        let changed = run.changed();
        self.recent_finished.insert(id.into(), run.finished);
        self.recent.push(RestoreRecentRun {
            run: run.id,
            state: run.state,
            lost: RestoreRecentComputer {
                name: lost_name(&plan),
            },
            started_at_ms: run.started_at_ms,
            ended_at_ms: run.ended_at_ms.unwrap_or(now_ms),
            changed,
            lost_removed: run.lost_removed,
        });
        self.recent.sort_by(|a, b| {
            b.ended_at_ms
                .cmp(&a.ended_at_ms)
                .then_with(|| b.run.cmp(&a.run))
        });
        self.recent.truncate(RECENT_LIMIT);
        self.recent_finished
            .retain(|id, _| self.recent.iter().any(|row| &row.run == id));
        self.recent_dismissed.retain(|id| {
            self.recent.iter().any(|row| &row.run == id)
                || self.todo.as_ref().is_some_and(|todo| &todo.run == id)
        });
        Ok(())
    }

    pub(crate) fn add_todo(
        &mut self,
        id: String,
        rows: Vec<RestoreTodoRow>,
        mut sentences: BTreeMap<String, String>,
    ) -> Result<()> {
        let run = self.runs.get(&id).ok_or(UNKNOWN)?;
        let plan = run.plan()?;
        if !run.running()
            || rows.len() > 128
            || rows.iter().any(|row| {
                let mut cause = Cause::new(&row.code, row.group.clone()).with_module(&row.module);
                cause.values = row.values.clone();
                row.id.is_empty()
                    || row.id.len() > 128
                    || row.id.chars().any(char::is_control)
                    || (row.module != TASK_OWNER && plan.module(&row.module).is_none())
                    || cause.check().is_err()
                    || serde_json::to_vec(&row.values).map_or(true, |v| v.len() > 4096)
            })
        {
            return Err(Refusal::new(
                "invalid_todo",
                "The restore to-do rows aren't valid.",
            ));
        }
        if self.todo.as_ref().is_some_and(|todo| todo.run != id) {
            self.todo = None;
            self.todo_sentences.clear();
        }
        let todo = self.todo.get_or_insert_with(|| RestoreTodoList {
            run: id,
            rows: Vec::new(),
        });
        for row in rows {
            let sentence = sentences
                .remove(&row.id)
                .as_deref()
                .and_then(subc_control::restore::refusal_sentence);
            let row_id = row.id.clone();
            if let Some(existing) = todo.rows.iter().find(|prior| prior.id == row.id) {
                if existing.module != row.module
                    || existing.code != row.code
                    || existing.group != row.group
                    || existing.values != row.values
                {
                    return Err(Refusal::new(
                        "invalid_todo",
                        "A restore to-do id already names a different row.",
                    ));
                }
            } else {
                todo.rows.push(row);
            }
            if let Some(sentence) = sentence {
                self.todo_sentences.insert(row_id, sentence);
            }
        }
        if todo.rows.len() > 128 {
            return Err(Refusal::new(
                "invalid_todo",
                "There are too many restore to-do rows.",
            ));
        }
        Ok(())
    }

    pub(crate) fn mark_todo(&mut self, id: &str, done: bool) -> Result<()> {
        self.mark_todos(done, |_, row| row.id == id)
    }

    /// A module knows its rows by their code: `ck` made the ids. A late try for an
    /// earlier run doesn't touch the list of a later one.
    pub(crate) fn mark_own_todo(
        &mut self,
        module: &str,
        run: &str,
        code: &str,
        done: bool,
    ) -> Result<()> {
        self.mark_todos(done, |of, row| {
            of == run && row.module == module && row.code == code
        })
    }

    fn mark_todos(
        &mut self,
        done: bool,
        which: impl Fn(&str, &RestoreTodoRow) -> bool,
    ) -> Result<()> {
        let Some(RestoreTodoList { run, rows, .. }) = self.todo.as_mut() else {
            return Err(UNKNOWN);
        };
        let mut found = false;
        for row in rows.iter_mut().filter(|row| which(run, row)) {
            row.done = done;
            found = true;
        }
        found.then_some(()).ok_or(UNKNOWN)
    }

    fn clear_todo(&mut self, id: &str) {
        if self.todo.as_ref().is_some_and(|list| list.run == id) {
            self.todo = None;
            self.todo_sentences.clear();
        }
    }
}

impl Run {
    fn hold_module(&mut self, module: &str, enabled: &BTreeSet<String>) {
        if !self.holds.insert(module.into()) {
            return;
        }
        // It may have run until now: what it said before may no longer be true.
        self.enabled.remove(module);
        if enabled.contains(module) {
            self.enabled.insert(module.into());
        }
        if let Some(part) = self.parts.get_mut(module) {
            part.here = false;
        }
    }

    fn release(&mut self, lets_go: impl Fn(&str) -> bool) -> BTreeSet<String> {
        let released: BTreeSet<_> = self
            .holds
            .iter()
            .filter(|module| lets_go(module))
            .cloned()
            .collect();
        self.holds.retain(|module| !released.contains(module));
        &released & &self.enabled
    }

    fn start_over(&mut self) {
        self.state = RestoreStatusState::Running;
        self.ended_at_ms = None;
        self.stop_requested = false;
        self.launches_without_progress = 0;
    }

    fn clear_refusals(&mut self) {
        self.failed.clear();
        self.causes.clear();
        self.sentence = None;
        for part in self.parts.values_mut() {
            part.sentence = None;
        }
    }

    fn continue_undo(&mut self) {
        self.broken = false;
        self.clear_refusals();
        self.hold = Hold::Stopping;
        self.start_over();
    }

    pub(super) fn actions(&self) -> Vec<RestoreAction> {
        use RestoreStatusState::*;
        if self.running() {
            return vec![RestoreAction::Stop];
        }
        if self.undoing {
            return vec![RestoreAction::Undo];
        }
        let again = matches!(self.state, Stopped | Partial);
        let undo = matches!(self.state, Stopped | Partial | Expired | Done) && self.undoable();
        // A module that is held needs a decision first, at least for a week. One that
        // stands between its old data and the backup's can't start, and only this run
        // can finish it either way. So the run stays until it is taken back.
        let dismiss = !self.has_half_module()
            && (matches!(self.state, Partial | Expired | Done) || self.holds.is_empty());
        [
            (again, RestoreAction::TryAgain),
            (undo, RestoreAction::Undo),
            (dismiss, RestoreAction::Dismiss),
        ]
        .into_iter()
        .filter_map(|(offered, action)| offered.then_some(action))
        .collect()
    }
}

pub(super) fn lost_name(plan: &subc_control::restore::plan::Plan) -> String {
    plan.lost
        .as_ref()
        .map(|lost| display_name(&lost.name))
        .unwrap_or_default()
}
