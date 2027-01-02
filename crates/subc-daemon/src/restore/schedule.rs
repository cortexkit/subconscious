//! What comes next in a restore. Nothing else knows the order of its steps: the
//! driver does what it's told and reports how it went.

use std::{collections::BTreeSet, path::Path};

use serde_json::{json, Value};
use subc_control::restore::{
    manifest::How,
    plan::{Plan, PlanModule},
    Cause, Phase, RestoreDoneRequest, RestoreDoneResult, RestoreDriveAnswer, RestoreDriveReply,
    RestoreOpenStep, RestoreOutcome, Step, MAX_RESTORE_REFUSAL_VALUES_BYTES, STEP_REMOVE_LOST,
    STEP_SETTINGS,
};

use super::{
    lifecycle::Release,
    paths::Folders,
    plan::sha256,
    record::{ClosedStep, Hold, Opening, Records, Run},
    Refusal, Result, CREDENTIAL_VAULT, UNKNOWN,
};

const BACKUP_NOT_READY: Refusal =
    Refusal::new("backup_not_ready", "The confirmed backup isn't ready.");
const INVALID_RESULT: Refusal = Refusal::new(
    "invalid_control_body",
    "The restore step result isn't valid.",
);
const MAX_PLACEMENTS: u8 = 2;
/// Backup and Restore no longer has the backup, so no other module can be prepared either.
const BACKUP_GONE: &[&str] = &["restore_pin_lost", "restore_backup_unavailable"];
/// What a driver says when it ended its work because the person wants to stop.
const STOPPED: &str = "stopped";

enum Want<'a> {
    Hold,
    Stop,
    Ready,
    Step(&'a str, Phase),
    End(RestoreOutcome),
}

pub(crate) enum Next {
    /// Settle which modules have to stop.
    Hold,
    /// These can't start any more. End what still runs of them.
    Stop(BTreeSet<String>),
    Ready(u64),
    RetryStart(String),
    Step {
        step: Box<RestoreOpenStep>,
        /// The step has just let go of this module.
        start: Option<String>,
    },
    End(RestoreOutcome, Release),
}

impl Records {
    /// The part that boot must not start before the worker gets to replay Start.
    pub(super) fn open_start(&self) -> Option<&str> {
        let run = self.runs.get(self.active_id()?)?;
        let step = run.step()?;
        (step.phase == Phase::Start && step.module != CREDENTIAL_VAULT)
            .then_some(step.module.as_str())
    }

    pub(crate) fn recover_start(&mut self, module: &str) -> Result<()> {
        if self.open_start() == Some(module) {
            let id = self.active_id().ok_or(UNKNOWN)?.to_owned();
            self.retry_start(&id, module)?;
        }
        Ok(())
    }

    pub(crate) fn recover_locked_start(&mut self, id: &str) -> Result<()> {
        if self.active_id() == Some(id) {
            if let Some(module) = self.open_start().map(str::to_owned) {
                self.retry_start(id, &module)?;
            }
        }
        Ok(())
    }

    /// Close no step and record no refusal: a vanished dependency is not the
    /// module's answer. The regular stop path quiesces it before the retry.
    fn retry_start(&mut self, id: &str, module: &str) -> Result<()> {
        let run = self.run_mut(id)?;
        let part = run.parts.get_mut(module).ok_or(UNKNOWN)?;
        part.retry_start = true;
        part.stopped_waiting_for_start = false;
        run.open = None;
        run.holds.insert(module.into());
        run.hold = Hold::Stopping;
        self.pending_starts.remove(module);
        Ok(())
    }

    pub(crate) fn retry_locked_start(&mut self, request: &RestoreDoneRequest) -> Result<bool> {
        let run = self.runs.get(&request.run).ok_or(UNKNOWN)?;
        let Some(step) = run
            .open
            .as_ref()
            .filter(|open| open.number == request.opening)
            .and_then(|open| open.step.as_ref())
        else {
            return Ok(false);
        };
        if step.phase != Phase::Start || step.module == CREDENTIAL_VAULT {
            return Ok(false);
        }
        let module = step.module.clone();
        self.retry_start(&request.run, &module)?;
        Ok(true)
    }

    pub(crate) fn retried_start(&mut self, id: &str, module: &str) -> Result<()> {
        self.run_mut(id)?
            .parts
            .get_mut(module)
            .ok_or(UNKNOWN)?
            .retry_start = false;
        Ok(())
    }

    /// A wait has a live driver, even though no step can finish until unlock.
    /// Don't spend the budget for workers that fail to make it this far.
    pub(crate) fn waiting_for_vault(&mut self, id: &str, locked: bool) -> Result<bool> {
        let run = self.run_mut(id)?;
        if !run.running() || run.stop_requested || run.open.is_some() {
            return Ok(false);
        }
        let plan = run.plan()?;
        let waits = matches!(run.want(&plan), Want::Step(module, Phase::Prepare | Phase::Check | Phase::Place | Phase::Start) if module != CREDENTIAL_VAULT);
        if waits && locked {
            run.launches_without_progress = 0;
        }
        Ok(waits)
    }

    pub(crate) fn next(
        &mut self,
        id: &str,
        root: &Path,
        storage: impl Fn(&str) -> Option<Value>,
        now_ms: u64,
    ) -> Result<Next> {
        let run = self.run_mut(id)?;
        if !run.running() {
            return Err(UNKNOWN);
        }
        let plan = run.plan()?;
        let folders = Folders::new(root, id)?;
        if let Some(open) = &run.open {
            return Ok(match &open.step {
                Some(step) => Next::Step {
                    step: Box::new(run.open_step(open.number, step, &plan)),
                    start: None,
                },
                None => Next::Ready(open.number),
            });
        }
        let (module, phase) = match run.want(&plan) {
            Want::Hold => return Ok(Next::Hold),
            Want::Stop => return Ok(Next::Stop(run.holds.clone())),
            Want::End(outcome) => {
                return Ok(Next::End(outcome, self.finish(id, outcome, now_ms)?));
            }
            Want::Ready => {
                run.openings += 1;
                run.open = Some(Opening {
                    number: run.openings,
                    step: None,
                    marker_pending: false,
                });
                return Ok(Next::Ready(run.openings));
            }
            Want::Step(module, phase) => (module.to_owned(), phase),
        };
        if phase == Phase::Start && run.parts[&module].retry_start {
            return Ok(Next::RetryStart(module));
        }
        let mut step = Step {
            module: module.clone(),
            phase,
            ..Step::default()
        };
        let mut start = None;
        let mut undo_folder = None;
        if let Some(part) = run.parts.get_mut(&module) {
            step.storage = storage(&module);
            if matches!(phase, Phase::Prepare | Phase::Check | Phase::Place) {
                folders.make()?;
                step.folder = Some(folders.prepared(&module));
            }
            if step.folder.is_some() || phase == Phase::Undo {
                step.undo = Some(folders.undo(&module));
            }
            if matches!(phase, Phase::Check | Phase::Place) {
                step.document_sha256 = part.document.clone();
            }
            if step.folder.is_some() {
                // Each of these steps gets an empty undo folder: a program compares the folder
                // named in `restore.json` with the step's, and measures the room on its disk.
                let (identity, removed) =
                    folders.new_undo(&module, run.openings + 1, part.undo_identity.as_deref())?;
                part.undo_identity = Some(identity.clone());
                undo_folder = Some((identity, removed));
            }
            match phase {
                Phase::Place => {
                    part.placements += 1;
                    part.undone = false;
                    // The program may change data and end before it says so.
                    if plan.module(&module).is_some_and(holds) {
                        run.placed.push(module.clone());
                    } else {
                        part.added = true;
                    }
                    run.withdraw(&module, &[Phase::Undo]);
                }
                Phase::Start => {
                    run.holds.remove(&module);
                    if !part.stopped_waiting_for_start {
                        start = Some(module.clone());
                    }
                }
                _ => (),
            }
        } else if module == STEP_SETTINGS && phase == Phase::Place {
            run.settings_applied = true;
        }
        run.withdraw(&module, &[phase]);
        run.openings += 1;
        let opened = run.open_step(run.openings, &step, &plan);
        run.open = Some(Opening {
            number: run.openings,
            step: Some(step),
            marker_pending: false,
        });
        if let Some((identity, removed)) = undo_folder {
            let folders = &mut self.undo_folders.entry(id.into()).or_default().folders;
            if let Some(removed) = removed {
                folders.remove(&removed);
            }
            folders.insert(identity);
        }
        self.pending_starts.extend(start.iter().cloned());
        Ok(Next::Step {
            step: Box::new(opened),
            start,
        })
    }

    /// Close an opening. Repeating the last result changes nothing.
    pub(crate) fn done(&mut self, request: RestoreDoneRequest, now_ms: u64) -> Result<()> {
        let run = self.run_mut(&request.run)?;
        let sentence = if matches!(request.result, RestoreDoneResult::Refused { .. }) {
            request
                .sentence
                .as_deref()
                .and_then(subc_control::restore::refusal_sentence)
        } else {
            None
        };
        let Some(open) = run
            .open
            .as_ref()
            .filter(|open| open.number == request.opening)
        else {
            return match &run.closed {
                Some((number, result))
                    if *number == request.opening
                        && *result == request.result
                        && run.closed_sentence == sentence =>
                {
                    Ok(())
                }
                _ => Err(step_finished(request.opening)),
            };
        };
        let step = open.step.clone();
        let placed = step
            .as_ref()
            .is_some_and(|step| step.phase == Phase::Place && step.module != STEP_REMOVE_LOST)
            && request.result == RestoreDoneResult::Done;
        let refused = match &request.result {
            RestoreDoneResult::Done => {
                if step.is_none() && !run.backup_ready {
                    return Err(BACKUP_NOT_READY);
                }
                None
            }
            refusal @ RestoreDoneResult::Refused { code, .. } => {
                Some((code.clone(), causes(refusal, step.as_ref())?))
            }
        };
        if let (Some(step), None) = (&step, &refused) {
            if step.phase == Phase::Prepare && step.document_sha256.is_none() {
                return Err(Refusal::new(
                    "folder_not_prepared",
                    "Backup and Restore hasn't confirmed the folder.",
                ));
            }
        }
        run.open = None;
        run.closed = Some((request.opening, request.result));
        run.closed_sentence = sentence.clone();
        run.journal_rows = run.journal_rows.max(request.journal_rows);
        let undone = match (step, refused) {
            (None, None) => None,
            (None, Some((code, causes))) => {
                run.refuse_run(&code, causes, sentence);
                None
            }
            (Some(step), None) => {
                run.close(request.opening, &step, None);
                run.last_finished_at_ms = now_ms;
                run.launches_without_progress = 0;
                run.finish_step(&step)
            }
            (Some(step), Some((code, causes))) => {
                run.close(request.opening, &step, Some(&code));
                run.refuse_step(&step, &code, causes, sentence);
                None
            }
        };
        if let Some(todo) = self.todo.as_mut().filter(|todo| todo.run == request.run) {
            // Tasks of a module whose data has left again would be untrue.
            todo.rows.retain(|row| {
                let keep = Some(&row.module) != undone.as_ref();
                if !keep {
                    self.todo_sentences.remove(&row.id);
                }
                keep
            });
        }
        if placed {
            // Only a completed placement makes the earlier undo incompatible.
            self.supersede(&request.run, now_ms)?;
        }
        Ok(())
    }

    /// A new driver takes the run over. What the last one left open is over.
    pub(crate) fn drive(&mut self, id: &str, journal_rows: u64) -> Result<()> {
        let run = self.run_mut(id)?;
        if !run.running() {
            return Err(UNKNOWN);
        }
        if !run.open.as_ref().is_some_and(|open| open.marker_pending) {
            run.interrupt();
        }
        run.record_lost |= journal_rows < run.journal_rows;
        run.backup_ready = false;
        Ok(())
    }

    /// The module of an open opening, and whether the person wants the run to stop.
    pub(crate) fn at_work(&self, id: &str, opening: u64) -> Result<(Option<String>, bool)> {
        let run = self.runs.get(id).ok_or(UNKNOWN)?;
        let open = run.open.as_ref().filter(|open| open.number == opening);
        let open = open.ok_or_else(|| step_finished(opening))?;
        let module = open.step.as_ref().map(|step| step.module.clone());
        let recovering = open.step.as_ref().is_some_and(|step| {
            step.phase == Phase::Undo
                && (run.stop_recovery.as_ref() == Some(&step.module)
                    || run.rollback.as_ref() == Some(&step.module))
        });
        Ok((module, run.stop_requested && !recovering))
    }

    pub(crate) fn stop_target(&self) -> Option<(String, Option<u64>)> {
        let id = self.active_id()?;
        let run = self.runs.get(id)?;
        run.stop_requested.then(|| {
            (
                id.to_owned(),
                run.open.as_ref().map(|opening| opening.number),
            )
        })
    }

    /// The unresponsive child has ended. A subsequent worker may repair only
    /// the exchange that was in progress when it died.
    pub(crate) fn stopped_worker_ended(&mut self) -> Result<()> {
        let Some((id, _)) = self.stop_target() else {
            return Ok(());
        };
        let run = self.run_mut(&id)?;
        run.stop_recovery = None;
        run.rollback = None;
        let Some(Opening {
            number,
            step: Some(step),
            ..
        }) = run.open.take()
        else {
            return Ok(());
        };
        run.close(number, &step, Some(STOPPED));
        match step.phase {
            Phase::Start => {
                if let Some(part) = run.parts.get_mut(&step.module) {
                    part.stopped_waiting_for_start = true;
                }
            }
            Phase::Place if run.holds.contains(&step.module) && !run.stop_recovery_used => {
                run.stop_recovery = Some(step.module);
                run.stop_recovery_used = true;
            }
            Phase::Undo if !run.stop_recovery_used => {
                run.stop_recovery = Some(step.module);
                run.stop_recovery_used = true;
            }
            _ => (),
        }
        Ok(())
    }

    pub(crate) fn drive_reply(&self, id: &str) -> Result<RestoreDriveAnswer> {
        let run = self.runs.get(id).ok_or(UNKNOWN)?;
        Ok(RestoreDriveAnswer {
            drive: RestoreDriveReply {
                run: id.into(),
                plan: run.plan()?,
                plan_sha256: run.plan_sha256.clone(),
                undoing: run.undoing,
                installed_check: !run.undoing,
            },
            record_lost: run.record_lost,
        })
    }

    pub(crate) fn backup_ready(&mut self, id: &str, manifest: &str, commit: &str) -> Result<()> {
        let run = self.run_mut(id)?;
        let backup = run.plan()?.backup;
        if !run.running()
            || run.undoing
            || backup.manifest_id != manifest
            || backup.commit_hash != commit
        {
            return Err(BACKUP_NOT_READY);
        }
        run.backup_ready = true;
        Ok(())
    }

    pub(crate) fn prepared(
        &mut self,
        id: &str,
        module: &str,
        folder: &Path,
        digest: String,
    ) -> Result<()> {
        let run = self.run_mut(id)?;
        if !run.running() || !run.parts.contains_key(module) {
            return Err(UNKNOWN);
        }
        let step = run
            .open
            .as_mut()
            .and_then(|open| open.step.as_mut())
            .filter(|step| {
                step.phase == Phase::Prepare
                    && step.module == module
                    && step.folder.as_deref() == Some(folder)
            });
        let Some(step) = step.filter(|_| sha256(&digest)) else {
            return Err(Refusal::new(
                "step_out_of_order",
                "Another restore step has to happen first.",
            )
            .with_detail(json!({"module": module, "phase": Phase::Prepare})));
        };
        if step
            .document_sha256
            .as_ref()
            .is_some_and(|before| *before != digest)
        {
            return Err(Refusal::new(
                "already_prepared",
                "A different document is already recorded for this step.",
            ));
        }
        step.document_sha256 = Some(digest.clone());
        run.parts.get_mut(module).ok_or(UNKNOWN)?.document = Some(digest);
        Ok(())
    }
}

pub(super) fn holds(row: &PlanModule) -> bool {
    matches!(row.how, How::Command | How::Copy)
}

impl Run {
    fn want<'a>(&'a self, plan: &'a Plan) -> Want<'a> {
        if self.broken {
            return Want::End(RestoreOutcome::Stopped);
        }
        // A module that failed is put back even when the person wants to stop.
        if self.stop_requested
            && self.stop_recovery.is_none()
            && (self.undoing || self.rollback.is_none())
        {
            return Want::End(RestoreOutcome::Stopped);
        }
        match self.hold {
            Hold::Wanted => return Want::Hold,
            Hold::Stopping => return Want::Stop,
            Hold::Stopped => (),
        }
        if let Some(module) = &self.stop_recovery {
            return Want::Step(module, Phase::Undo);
        }
        if let Some(module) = &self.rollback {
            return Want::Step(module, Phase::Undo);
        }
        if self.undoing {
            if self.settings_applied {
                return Want::Step(STEP_SETTINGS, Phase::Undo);
            }
            return match self.placed.last() {
                Some(module) => Want::Step(module, Phase::Undo),
                None => Want::End(RestoreOutcome::Undone),
            };
        }
        let part = |row: &PlanModule| &self.parts[&row.module];
        let rows = || {
            plan.modules
                .iter()
                .filter(|row| holds(row) || (row.how == How::Running && !row.entries.is_empty()))
        };
        for row in rows() {
            let part = part(row);
            if !part.here && !part.placed && !part.back {
                return Want::Step(&row.module, Phase::Here);
            }
        }
        // The backup has to be there for these two only. Without them a computer
        // that is offline can finish.
        let with_backup = |module, phase| {
            if self.backup_ready {
                Want::Step(module, phase)
            } else {
                Want::Ready
            }
        };
        if plan.removes_lost_computer() && !self.lost_removed {
            return with_backup(STEP_REMOVE_LOST, Phase::Place);
        }
        let left_out = self.left_out(plan);
        let others = || rows().filter(|row| !left_out.contains(row.module.as_str()));
        // A part whose answer can stop the run sees the backup before any other
        // part is downloaded. Its regular check still waits until placement.
        for row in others() {
            let part = part(row);
            if part.needs_first_check() && !row.entries.is_empty() {
                return if part.prepared {
                    Want::Step(&row.module, Phase::Check)
                } else {
                    with_backup(&row.module, Phase::Prepare)
                };
            }
        }
        for row in others() {
            let part = part(row);
            if !row.entries.is_empty() && !part.prepared && !part.placed && !part.back {
                return with_backup(&row.module, Phase::Prepare);
            }
        }
        if !self.settings_done
            && plan
                .settings
                .as_ref()
                .is_some_and(|settings| settings.changes != 0)
        {
            return Want::Step(STEP_SETTINGS, Phase::Place);
        }
        for row in others() {
            let part = part(row);
            if part.back {
                continue;
            }
            if !row.entries.is_empty() && !part.placed {
                let phase = if part.checked {
                    Phase::Place
                } else {
                    Phase::Check
                };
                return Want::Step(&row.module, phase);
            }
            // A module that the person had switched off stays off.
            if holds(row) && self.enabled.contains(&row.module) {
                return Want::Step(&row.module, Phase::Start);
            }
        }
        Want::End(if self.failed.is_empty() {
            RestoreOutcome::Done
        } else {
            RestoreOutcome::Partial
        })
    }

    /// The modules that failed, and what comes after them.
    pub(super) fn left_out<'a>(&'a self, plan: &'a Plan) -> BTreeSet<&'a str> {
        let mut left_out: BTreeSet<_> = self.failed.keys().map(String::as_str).collect();
        for row in &plan.modules {
            if row.after.iter().any(|id| left_out.contains(id.as_str())) {
                left_out.insert(&row.module);
            }
        }
        left_out
    }

    fn open_step(&self, opening: u64, step: &Step, plan: &Plan) -> RestoreOpenStep {
        let before = self
            .finished
            .iter()
            .filter(|closed| closed.module == step.module && closed.phase == step.phase)
            .count();
        RestoreOpenStep {
            opening,
            attempt: before as u64 + 1,
            how: plan.module(&step.module).map(|row| row.how),
            undo_exists: step
                .undo
                .as_deref()
                .is_some_and(|undo| undo.symlink_metadata().is_ok()),
            step: step.clone(),
        }
    }

    /// A later step replaces what these ones did.
    fn withdraw(&mut self, module: &str, phases: &[Phase]) {
        for closed in &mut self.finished {
            if closed.module == module && phases.contains(&closed.phase) {
                closed.counts = false;
            }
        }
    }

    fn close(&mut self, opening: u64, step: &Step, code: Option<&str>) {
        self.finished.push(ClosedStep {
            opening,
            module: step.module.clone(),
            phase: step.phase,
            counts: true,
            code: code.map(str::to_owned),
        });
    }

    /// Returns the module that has its old data again, if this step was an undo.
    fn finish_step(&mut self, step: &Step) -> Option<String> {
        let module = &step.module;
        if step.phase == Phase::Undo && self.stop_recovery.as_ref() == Some(module) {
            self.stop_recovery = None;
        }
        let Some(part) = self.parts.get_mut(module) else {
            match (module.as_str(), step.phase) {
                (STEP_REMOVE_LOST, _) => self.lost_removed = true,
                (_, Phase::Undo) => {
                    self.settings_applied = false;
                    self.settings_done = false;
                }
                _ => self.settings_done = true,
            }
            return None;
        };
        match step.phase {
            Phase::Here => part.here = true,
            Phase::Prepare => part.prepared = true,
            Phase::Check if part.needs_first_check() => part.first_checked = true,
            Phase::Check => part.checked = true,
            Phase::Place => {
                part.placed = self.placed.contains(module);
                // It has its turn behind it: a running module took its data over,
                // and one that is switched off does so when it's switched on.
                if !part.placed || !self.enabled.contains(module) {
                    part.back = true;
                    self.holds.remove(module);
                }
            }
            Phase::Start => {
                part.back = true;
                part.stopped_waiting_for_start = false;
            }
            Phase::Undo => {
                part.placed = false;
                part.back = false;
                part.undone = true;
                part.stopped_waiting_for_start = false;
                part.retry_start = false;
                self.placed.retain(|placed| placed != module);
                self.rollback = None;
                self.withdraw(module, &[Phase::Check, Phase::Place, Phase::Start]);
                return Some(module.clone());
            }
        }
        None
    }

    fn refuse_step(
        &mut self,
        step: &Step,
        code: &str,
        causes: Vec<Cause>,
        sentence: Option<String>,
    ) {
        let module = &step.module;
        if step.phase == Phase::Undo && self.stop_recovery.as_ref() == Some(module) {
            self.stop_recovery = None;
            self.rollback = None;
        }
        if !self.parts.contains_key(module) {
            return self.refuse_run(code, causes, sentence);
        }
        let taken_back =
            matches!(step.phase, Phase::Place | Phase::Start) && self.placed.contains(module);
        if taken_back {
            self.rollback = Some(module.clone());
        }
        if step.phase == Phase::Start && self.holds.insert(module.clone()) {
            self.hold = Hold::Stopping;
        }
        if self.stop_requested && code == STOPPED {
            return;
        }
        // Nothing has been brought back by a refused `here`, and an undo that is
        // refused leaves its module's data where it is.
        let part = &self.parts[module];
        let ends_run = matches!(step.phase, Phase::Here | Phase::Undo)
            || (step.phase == Phase::Prepare && BACKUP_GONE.contains(&code))
            || (matches!(step.phase, Phase::Prepare | Phase::Check) && part.needs_first_check());
        if ends_run {
            self.refuse_run(code, causes.clone(), sentence.clone());
        }
        if let Some(part) = self.parts.get_mut(module) {
            part.sentence = sentence;
        }
        self.failed.insert(module.clone(), causes);
    }

    fn refuse_run(&mut self, code: &str, causes: Vec<Cause>, sentence: Option<String>) {
        if self.stop_requested && code == STOPPED {
            return;
        }
        self.broken = true;
        self.causes = causes;
        self.sentence = sentence;
    }

    /// Close what a driver left open when it ended.
    pub(super) fn interrupt(&mut self) {
        let Some(Opening {
            number,
            step: Some(step),
            ..
        }) = self.open.take()
        else {
            return;
        };
        self.close(number, &step, Some("interrupted"));
        // Every other phase simply comes again.
        if step.phase == Phase::Place && self.parts.contains_key(&step.module) {
            let last = self.parts[&step.module].placements >= MAX_PLACEMENTS;
            if self.placed.contains(&step.module) {
                self.rollback = Some(step.module.clone());
            }
            if last {
                self.failed
                    .insert(step.module.clone(), vec![interrupted(&step.module)]);
            }
        }
    }
}

impl super::record::Part {
    fn needs_first_check(&self) -> bool {
        self.check_first && !self.first_checked && !self.placed && !self.back
    }
}

fn interrupted(module: &str) -> Cause {
    let mut cause = Cause::new("interrupted", "other").with_module("ck");
    cause.values.insert(
        "module".into(),
        subc_control::restore::CauseValue::thing(module),
    );
    cause
}

fn step_finished(opening: u64) -> Refusal {
    Refusal::new("step_finished", "This opening has already closed.")
        .with_detail(json!({"opening": opening}))
}

/// What the person reads about a refusal. Without causes the code is the module's own.
fn causes(refusal: &RestoreDoneResult, step: Option<&Step>) -> Result<Vec<Cause>> {
    let RestoreDoneResult::Refused {
        code,
        values,
        causes,
    } = refusal
    else {
        return Ok(Vec::new());
    };
    if serde_json::to_vec(values)
        .map_or(true, |bytes| bytes.len() > MAX_RESTORE_REFUSAL_VALUES_BYTES)
    {
        return Err(INVALID_RESULT);
    }
    let causes = match causes {
        Some(causes) => causes.as_slice().to_vec(),
        None => {
            let module = match step {
                Some(step) if !matches!(&*step.module, STEP_REMOVE_LOST | STEP_SETTINGS) => {
                    &step.module
                }
                _ => "subc",
            };
            let row = json!({"code": code, "group": "other", "module": module, "values": values});
            vec![serde_json::from_value(row).map_err(|_| INVALID_RESULT)?]
        }
    };
    if causes.is_empty() || causes.iter().any(|cause| cause.check().is_err()) {
        return Err(INVALID_RESULT);
    }
    Ok(causes)
}
