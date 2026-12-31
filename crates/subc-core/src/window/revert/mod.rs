mod approved_programs;
mod files;
mod floors;
mod in_place;
mod personal_apps;
mod placement;
mod report;
mod store;
mod update;

#[cfg(test)]
mod tests;

pub use report::{Outcome, RevertResult};
pub(super) use store::exchange;
pub(crate) use store::Exchange;
pub(super) use update::nothing_was_put_back;

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

use super::{
    journal::{self, paths, Action, Liveness, Locked, Owner, Record, Snapshot, State},
    undo::{require_installer_idle, Confirmed, UndoCandidate, UndoStep},
    Windows,
};
use crate::{
    setup::{
        in_place::{Approved, Asked, Ended, InPlaceService},
        install_journal::{self, Journal},
        runtime::RuntimePlatform,
    },
    stack::{self, LockedStack, RosterError, Stack, StackResult, StopIntent, WindowCheck},
};
use store::Store;

impl Windows {
    /// Revert a named window, or the newest non-terminal window. This prompts
    /// for presence and waits synchronously; call off the async executor.
    pub fn revert(&self, id: Option<&str>) -> RevertResult {
        self.revert_with(
            id,
            &System {
                windows: self,
                stack: Stack::current(self.connection.as_deref()),
                in_place: RefCell::new(None),
                confirmed: None,
                progress: &|_| {},
            },
        )
    }

    fn revert_with(&self, id: Option<&str>, env: &impl Environment) -> RevertResult {
        let mut result = RevertResult::default();
        let plan = match self.revert_candidate(id) {
            Ok(plan) => plan,
            Err(error) => {
                result.report.message = Some(error.message);
                return result;
            }
        };
        result.read_snapshot(&plan);
        if let Err(error) = self.execute(&plan, None, env, &mut result) {
            result.report.message = Some(error);
        }
        if let Ok(snapshot) = journal::snapshot(&self.root, &plan.id) {
            result.read_snapshot(&snapshot);
        }
        result
    }

    /// `confirmed` is what the person said yes to in the process that asked.
    /// Without it, this one asks.
    pub(super) fn undo_revert(
        &self,
        plan: &UndoCandidate,
        in_place: Option<Box<dyn InPlaceService>>,
        confirmed: Option<&Confirmed>,
        progress: impl Fn(UndoStep),
        restored: &mut Vec<PathBuf>,
    ) -> RevertResult {
        self.undo_revert_with(
            plan,
            &System {
                windows: self,
                stack: Stack::current(self.connection.as_deref()),
                in_place: RefCell::new(in_place),
                confirmed,
                progress: &progress,
            },
            restored,
        )
    }

    /// Check everything that can be checked before anything stops, and ask the
    /// person. Returns the question.
    pub(super) fn ask_undo(
        &self,
        plan: &UndoCandidate,
        in_place: Option<Box<dyn InPlaceService>>,
        restored: &mut Vec<PathBuf>,
    ) -> Result<(String, bool, Option<crate::setup::own_apps::BackSummary>), String> {
        let back = personal_apps::going_back(&self.root, &plan.snapshot)?;
        self.ask_undo_with_back(
            plan,
            back.as_ref(),
            &System {
                windows: self,
                stack: Stack::current(self.connection.as_deref()),
                in_place: RefCell::new(in_place),
                confirmed: None,
                progress: &|_| {},
            },
        )
        .inspect_err(|_| {
            // An earlier try may have put files back before it was cut off.
            self.read_restored(plan, &mut RevertResult::default(), restored);
        })
        .map(|(question, verified)| (question, verified, back))
    }

    fn ask_undo_with_back(
        &self,
        update: &UndoCandidate,
        back: Option<&crate::setup::own_apps::BackSummary>,
        env: &impl Environment,
    ) -> Result<(String, bool), String> {
        self.check_before_stop(update, env)?;
        let _stack = env.lock_for(true)?;
        self.how_to_undo(update, env)?.confirm(update, env, back)
    }

    fn check_before_stop(
        &self,
        update: &UndoCandidate,
        env: &impl Environment,
    ) -> Result<(), String> {
        update.require_idle(|owner| env.liveness(owner))?;
        require_installer_idle(&self.root)?;
        self.check_undo(update, env)
    }

    fn how_to_undo(&self, update: &UndoCandidate, env: &impl Environment) -> Result<How, String> {
        let plan = &update.snapshot;
        let mut how = How {
            person_stopped: env.person_stopped_for_upgrade()?,
            carried_stores: if plan.restored.is_none() {
                env.carrying_modules(&update.modules_with_stores_to_put_back())?
            } else {
                Default::default()
            },
            ..How::default()
        };
        if !how.person_stopped {
            let dir = journal::dir(&self.root, &plan.id)?;
            how.earlier = env.earlier_service(&self.root, &dir, plan, update.metadata.as_ref());
            // An undo that was cut off finishes the simple way.
            how.takes_back = !plan.put_back_began
                && plan.restored.is_none()
                && how.carried_stores.is_empty()
                && how.earlier.as_ref().is_some_and(|it| env.takes_back(it));
        }
        Ok(how)
    }

    /// Why an undo of the newest update would be refused now, as one sentence for
    /// a person. Asks only if that update is `id`, or if `id` isn't known, and
    /// changes nothing. `None` also when that can't be told: the undo itself checks
    /// again.
    pub(crate) fn undo_refusal(&self, id: Option<&str>) -> Option<String> {
        self.undo_refusal_with(
            id,
            &System {
                windows: self,
                stack: Stack::current(self.connection.as_deref()),
                // Nothing is handed over here, and no check asks for it.
                in_place: RefCell::new(None),
                confirmed: None,
                progress: &|_| {},
            },
        )
    }

    /// A retry mustn't advertise a backup that the default undo would skip.
    pub(crate) fn retry_undo(&self, id: &str, newer: Option<&str>) -> Option<u64> {
        let mut candidates = self.undo_candidates().ok()?.into_iter();
        if let Some(newer) = newer {
            let newest = candidates.next()?;
            if newest.snapshot.id != newer {
                return None;
            }
        }
        let earlier = candidates.next()?;
        let finished = earlier.metadata.as_ref()?.finished_ms?;
        if earlier.snapshot.id != id
            || crate::setup::waiting_app::kept_after(&self.root, Some(finished)).is_some()
        {
            return None;
        }
        self.check_before_stop(
            &earlier,
            &System {
                windows: self,
                stack: Stack::current(self.connection.as_deref()),
                in_place: RefCell::new(None),
                confirmed: None,
                progress: &|_| {},
            },
        )
        .ok()?;
        Some(finished)
    }

    pub(crate) fn undo_parts(&self, id: &str) -> Option<Vec<String>> {
        self.undo_candidates()
            .ok()?
            .into_iter()
            .find(|candidate| candidate.snapshot.id == id)?
            .metadata
            .map(|metadata| metadata.parts)
    }

    fn undo_refusal_with(&self, id: Option<&str>, env: &impl Environment) -> Option<String> {
        let update = self.undo_candidates().ok()?.into_iter().next()?;
        if id.is_some_and(|id| update.snapshot.id != id) {
            return None;
        }
        let error = self.check_undo(&update, env).err()?;
        // The lines after the first one are for a problem report.
        Some(match error.lines().next() {
            Some(sentence) if sentence.contains("can't be undone") => {
                format!("{}.", sentence.trim_end_matches('.'))
            }
            _ => "This update can't be undone.".to_owned(),
        })
    }

    /// Everything that refuses an undo and can be read before anything stops.
    fn check_undo(&self, update: &UndoCandidate, env: &impl Environment) -> Result<(), String> {
        let (plan, metadata) = (&update.snapshot, update.metadata.as_ref());
        let platform = env.platform();
        let dir = journal::dir(&self.root, &plan.id)?;
        floors::check_daemon_version(&self.root, &dir, plan, metadata, platform)?;
        approved_programs::check(&self.root, &dir, plan, metadata, platform)?;
        // An unreadable roster is reported later, where the undo needs it.
        if let (None, Ok(data)) = (&plan.restored, env.roster()) {
            floors::check(&data, &dir, plan, metadata)?;
        }
        Ok(())
    }

    fn undo_revert_with(
        &self,
        plan: &UndoCandidate,
        env: &impl Environment,
        restored: &mut Vec<PathBuf>,
    ) -> RevertResult {
        let mut result = RevertResult::default();
        if let Err(error) = self.execute(&plan.snapshot, Some(plan), env, &mut result) {
            result.report.message = Some(error);
        }
        self.read_restored(plan, &mut result, restored);
        result
    }

    /// Read what is undone by now, also by an earlier try.
    fn read_restored(
        &self,
        plan: &UndoCandidate,
        result: &mut RevertResult,
        restored: &mut Vec<PathBuf>,
    ) {
        if let Ok(snapshot) = journal::snapshot(&self.root, &plan.snapshot.id) {
            result.read_snapshot(&snapshot);
            let metadata = journal::dir(&self.root, &snapshot.id)
                .ok()
                .and_then(|dir| super::update::UpdateMetadata::read(&dir).ok().flatten());
            *restored = match metadata {
                Some(metadata) if !metadata.changes.is_empty() => {
                    update::restored_paths(&snapshot, &metadata)
                }
                _ => result.report.restored.clone(),
            };
        }
    }

    fn execute(
        &self,
        plan: &Snapshot,
        update: Option<&UndoCandidate>,
        env: &impl Environment,
        result: &mut RevertResult,
    ) -> Result<(), String> {
        let platform = env.platform();
        if let Some(update) = update {
            self.check_before_stop(update, env)?;
            if let Some(back) = personal_apps::going_back(&self.root, plan)? {
                return Err(back.before_removal(true));
            }
        } else {
            env.confirm(&prompt(plan, platform))?;
        }
        let stack = env.lock_for(update.is_some())?;
        // The service program of the version before, if it can take over while
        // the service runs. The question for the person and the undo itself
        // both follow from this one answer.
        let How {
            person_stopped,
            earlier,
            takes_back,
            carried_stores,
        } = match update {
            Some(update) => {
                let how = self.how_to_undo(update, env)?;
                how.confirm(update, env, None)?;
                how
            }
            None => How::default(),
        };
        let _update_lock = if let Some(update) = update {
            let lock = self.update_lock()?;
            let candidates = self.undo_candidates()?;
            update.require_same(candidates.first())?;
            candidates[0].require_idle(|owner| env.liveness(owner))?;
            require_installer_idle(&self.root)?;
            Some(lock)
        } else {
            None
        };
        let locked = self
            .lock(&plan.id, plan.record_count)
            .map_err(|error| error.message)?;
        let current = locked.snapshot().clone();
        let dir = locked.directory().to_owned();

        let manifest = self.root.join("installer-manifest.json");
        if Journal::exists(&manifest)? {
            return Err(format!(
                "installer journal {} exists",
                Journal::path(&manifest).display()
            ));
        }
        // The older `ck` that comes back sweeps this folder, too. Leave it as
        // little as possible. What can't go is no reason to refuse the undo.
        if let Err(error) = install_journal::sweep_retired(&manifest) {
            result.report.warnings.push(error);
        }
        check_state(&current, env)?;
        let data = env.roster().map_err(|error| {
            let message = carried_stores.first().map_or_else(
                || error.message.clone(),
                |module| crate::setup::owner_control::undo_helpers_unproven(module),
            );
            result.report.roster_error = Some(error);
            message
        })?;
        // A service that can't read its approved settings would start nothing
        // afterwards. Stop before appending anything.
        if let Err(error) = env.recheck_protection() {
            // Only a timeout on the bound owner connection can use the recorded
            // state. Nothing is restored until stack stop succeeds.
            if update.is_none() || error != super::commands::PROTECTION_TIMEOUT {
                return Err(error);
            }
        }
        placement::prepare_module_homes(&current)?;
        let mut placements = Vec::new();
        let metadata = update.and_then(|plan| plan.metadata.as_ref());
        let mut native = update
            .and_then(|plan| plan.metadata.as_ref())
            .filter(|metadata| !metadata.changes.is_empty())
            .map(|metadata| {
                update::Restore::plan(&self.root, &dir, &current, metadata, env.definition_path())
                    .inspect_err(|_| placement::remove_empty_homes(&current))
            })
            .transpose()?;
        if current.restored.is_none() {
            if native.is_none() {
                placements = placement::plan(&dir, &current)?;
                for (i, entry) in current
                    .steps
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| !entry.undone)
                {
                    if let Some(store) = store_step(&dir, i, &entry.step) {
                        store.preflight()?;
                    }
                }
            }
            floors::check(&data, &dir, &current, metadata)?;
        }
        let approved = match earlier.as_ref().filter(|_| takes_back) {
            None => None,
            Some(earlier) => match env.ask_in_place(earlier) {
                Asked::Approved(approved) => Some(approved),
                Asked::NotPossible => None,
                Asked::NotConfirmed => return Err(in_place::NOT_CONFIRMED.into()),
            },
        };
        if !carried_stores.is_empty() {
            if person_stopped && !matches!(stack.daemon_live(), Ok(false)) {
                placement::remove_empty_homes(&current);
                return Err(crate::setup::owner_control::undo_helpers_unproven(
                    carried_stores.first().unwrap(),
                ));
            }
            stack
                .stop_helpers_for_undo(&carried_stores)
                .inspect_err(|_| placement::remove_empty_homes(&current))?;
        }
        env.checkpoint("before-revert-start")?;
        let owner = env.owner()?;
        // Append rereads the count under this lock, without truncating a torn
        // tail if the prompted plan no longer matches the journal.
        let mut locked = locked;
        let begun_here = !current.put_back_began
            && current
                .revert_owner
                .as_ref()
                .is_some_and(|earlier| earlier.same_process(&owner));
        // The same process can try again after a stop that failed. Its second
        // record would say that files are about to be put back.
        if !begun_here {
            let owner = owner.clone();
            append(&mut locked, Record::RevertStart { owner }, result)?;
        }
        env.checkpoint("after-revert-start")?;
        if current.put_back_began {
            result.set_outcome(Outcome::StoppedPartWay);
        }

        #[cfg(target_os = "linux")]
        let mut menu = None;
        let restored = match &current.restored {
            Some(targets) => targets.clone(),
            None => {
                let stops = !person_stopped && approved.is_none();
                let mut stop_failed = false;
                let ready = (|| {
                    if stops {
                        env.progress(UndoStep::Stopping);
                        let stopped = stack.stop(StopIntent::Restart);
                        stop_failed = stopped.exit != 0;
                        result.read_stack(stopped, true);
                        if stop_failed {
                            return Err(result.stack_message(if current.put_back_began {
                                "could not stop the stack"
                            } else {
                                "CortexKit didn't stop completely"
                            }));
                        }
                    }
                    floors::check(&data, &dir, &current, metadata)?;
                    if update.is_some() {
                        floors::check_daemon_version(
                            &self.root, &dir, &current, metadata, platform,
                        )?;
                    }
                    if let Some(native) = native.as_ref() {
                        native.forget_removed_menu()?;
                    }
                    #[cfg(target_os = "linux")]
                    if update.is_some() {
                        let replaced = if let Some(native) = &native {
                            native.replaced_menu()
                        } else {
                            placements.iter().find(|undo| undo.replaces_menu())
                        };
                        if let Some(replaced) = replaced {
                            use crate::setup::menu_lifecycle;

                            // Unlike a menu being removed, this one keeps its login
                            // preference. Quit only after checking the installed file.
                            replaced.check_current()?;
                            let before =
                                menu_lifecycle::quit(&replaced.target).map_err(|error| {
                                    format!("Could not quit the CortexKit menu: {error}")
                                })?;
                            if before.was_running {
                                menu = Some((replaced.target.clone(), before));
                            }
                        }
                    }
                    if !current.put_back_began {
                        // From here on, a start has to wait for the undo.
                        append(&mut locked, Record::RevertStart { owner }, result)?;
                        result.set_outcome(Outcome::StoppedPartWay);
                    }
                    Ok(())
                })();
                if let Err(reason) = ready {
                    if current.put_back_began {
                        return Err(reason);
                    }
                    placement::remove_empty_homes(&current);
                    return Err(self.nothing_undone(
                        &current.id,
                        &reason,
                        stop_failed,
                        stops.then_some(stack.as_ref()),
                        result,
                    ));
                }
                env.checkpoint("before-first-put-back")?;
                if let Some(native) = &mut native {
                    native.restore(&mut locked, env, result)?;
                } else {
                    let total = placements.len()
                        + current
                            .steps
                            .iter()
                            .enumerate()
                            .filter(|(i, entry)| {
                                !entry.undone && store_step(&dir, *i, &entry.step).is_some()
                            })
                            .count();
                    let mut current_step = 0;
                    let mut placements = placements.into_iter().peekable();
                    for (i, entry) in current
                        .steps
                        .iter()
                        .enumerate()
                        .rev()
                        .filter(|(_, entry)| !entry.undone)
                    {
                        let placement = placements.next_if(|undo| undo.index == i + 1);
                        let store = store_step(&dir, i, &entry.step);
                        if placement.is_some() || store.is_some() {
                            current_step += 1;
                            env.progress(UndoStep::Restoring {
                                current: current_step,
                                total,
                            });
                        }
                        if let Some(undo) = placement {
                            undo.apply(&dir)?;
                        } else if let Some(store) = store {
                            store
                                .undo(|path| env.integrity(path), |point| env.checkpoint(point))?;
                        } else {
                            continue;
                        }
                        env.checkpoint("before-undo-mark")?;
                        append(&mut locked, Record::Undone { index: i + 1 }, result)?;
                        env.checkpoint("after-undo-mark")?;
                    }
                }
                let targets = placement::final_targets(&current);
                check_restored(native.as_ref(), &current, &targets)?;
                append(
                    &mut locked,
                    Record::Restored {
                        targets: targets.clone(),
                    },
                    result,
                )?;
                targets
            }
        };

        check_restored(native.as_ref(), &current, &restored)?;
        if update.is_some() {
            result.app = crate::setup::waiting_app::undo_update(
                &self.root,
                current.began_ms,
                metadata.and_then(|metadata| metadata.kept_app.as_ref()),
            );
        }
        if person_stopped {
            result.report.message = Some(crate::setup::protected::NEXT_START.into());
        } else if self.hand_back(
            earlier.as_ref(),
            approved,
            current.restored.is_some(),
            env,
            stack.as_ref(),
            result,
        )? {
            // The earlier service has taken over.
            env.progress(UndoStep::WaitingForHealth);
            read_start(stack.running_health(), true, result)?;
        } else {
            // A retry can reuse a running daemon only after the restored
            // files have already been committed.
            let reuse_running = if update.is_some() {
                current.restored.is_some()
            } else {
                platform == RuntimePlatform::Linux
            };
            let started = self.start_restored_stack(
                &current.id,
                reuse_running,
                stack.as_ref(),
                || check_restored(native.as_ref(), &current, &restored),
                env,
                result,
            )?;
            read_start(started, update.is_some(), result)?;
        }
        env.checkpoint("after-start")?;
        for (i, entry) in current.steps.iter().enumerate().rev() {
            if !entry.undone && matches!(entry.step.action, Action::Activation { .. }) {
                append(&mut locked, Record::Undone { index: i + 1 }, result)?;
            }
        }
        placement::forget_module_apps(&dir, &current);
        append(&mut locked, Record::RevertEnd, result)?;
        result.set_outcome(Outcome::Reverted);
        let mut append_message = |line: &str| {
            let message = result.report.message.get_or_insert_default();
            if !message.is_empty() {
                message.push('\n');
            }
            message.push_str(line);
        };
        #[cfg(target_os = "macos")]
        for notice in placement::remove_empty_desktop_folders(&current) {
            append_message(&notice);
        }
        #[cfg(target_os = "linux")]
        if let Some((path, before)) = menu {
            if let Some(notice) = crate::setup::menu_lifecycle::restart_after_quit(&path, before) {
                append_message(&notice);
            }
        }
        if update.is_some() {
            let chrome_program = crate::setup::upgrade_chrome::program_path(&self.root);
            if restored.iter().any(|entry| entry.target == chrome_program)
                || metadata
                    .is_some_and(|metadata| metadata.parts.iter().any(|part| part == "cerebellum"))
            {
                if let Some(note) =
                    crate::setup::upgrade_chrome::restore_after_undo(&self.root, &dir)
                {
                    append_message(&note);
                }
            }
            if let Some(kept) = super::undo::kept::tidy(&dir, &current, metadata) {
                append_message(&kept);
            }
        }
        Ok(())
    }

    /// What the person reads about an undo that ended before it changed a file.
    /// `stack` is given if the service was asked to stop; it starts again then.
    fn nothing_undone(
        &self,
        id: &str,
        reason: &str,
        stop_failed: bool,
        stack: Option<&dyn StackOps>,
        result: &mut RevertResult,
    ) -> String {
        let mut text = format!("Nothing was undone. {}", sentence(reason));
        let Some(stack) = stack else {
            return text;
        };
        // What the stop said is in `reason`, or no longer true.
        result.forget_stop();
        let started = stack.start(&|| self.stack_check(Some(id)));
        // It may run with a part that isn't well, or never have stopped.
        let runs = started.exit == 0
            || !started.unhealthy.is_empty() && !started.daemon_unreachable
            || matches!(stack.daemon_live(), Ok(true));
        if runs {
            text.push_str("\nCortexKit runs again as it was.");
            if stop_failed {
                text.push_str(" To try once more, run ck upgrade --undo.");
            }
        } else {
            text.push_str(&format!(
                "\nCortexKit is stopped, because it didn't start again: {}\nTo start it, run ck stack start.",
                sentence(&started.human(false))
            ));
        }
        text
    }

    /// Whether the running service has become the earlier version. `false` means
    /// that the stack has to start now, and nothing of it runs then that an
    /// undo in place left running.
    fn hand_back(
        &self,
        earlier: Option<&in_place::Earlier>,
        approved: Option<Approved>,
        restored_before: bool,
        env: &impl Environment,
        stack: &dyn StackOps,
        result: &mut RevertResult,
    ) -> Result<bool, String> {
        let Some(earlier) = earlier else {
            return Ok(false);
        };
        let ended = match approved {
            Some(approved) => {
                env.checkpoint("before-undo-hand-over")?;
                env.progress(UndoStep::HandingBack);
                env.hand_back(earlier, approved)
            }
            // An undo that was cut off before its hand-over left the newer
            // version running beside the files of the earlier one.
            None if restored_before && env.runs_already(earlier) == Some(false) => Ended::Restart,
            None => return Ok(false),
        };
        match ended {
            Ended::Done => Ok(true),
            Ended::Restart => {
                env.progress(UndoStep::Stopping);
                let stopped = stack.stop(StopIntent::Restart);
                let failed = stopped.exit != 0;
                result.read_stack(stopped, true);
                if failed {
                    return Err(result.stack_message("could not stop the running service"));
                }
                Ok(false)
            }
            Ended::NotConfirmed => Err(in_place::NOT_CONFIRMED_LATER.into()),
            Ended::Unknown => Err(in_place::UNKNOWN.into()),
        }
    }

    fn start_restored_stack(
        &self,
        id: &str,
        reuse_running: bool,
        stack: &dyn StackOps,
        recheck_restored: impl FnOnce() -> Result<(), String>,
        env: &impl Environment,
        result: &mut RevertResult,
    ) -> Result<StackResult, String> {
        let intent = StopIntent::Restart;
        let live = stack.daemon_live().map_err(|report| {
            result.read_stack(*report, false);
            result.stack_message("could not check the running service image")
        })?;
        let started = if live && reuse_running {
            env.progress(UndoStep::WaitingForHealth);
            stack.running_health()
        } else {
            if live {
                env.progress(UndoStep::Stopping);
                let stopped = stack.stop(intent);
                let failed = stopped.exit != 0;
                result.read_stack(stopped, true);
                if failed {
                    return Err(result.stack_message("could not stop the running service"));
                }
                recheck_restored()?;
            }
            env.progress(UndoStep::Starting);
            stack.start_observing_health(&|| self.stack_check(Some(id)), &|| {
                env.progress(UndoStep::WaitingForHealth);
            })
        };
        Ok(started)
    }
}

/// How an undo treats the service.
#[derive(Default)]
struct How {
    /// The person had stopped CortexKit, and it stays so.
    person_stopped: bool,
    earlier: Option<in_place::Earlier>,
    takes_back: bool,
    carried_stores: std::collections::BTreeSet<String>,
}

impl How {
    /// Say what the undo does and what gets lost, and ask. Whether the person has
    /// to prove for this that it's them is a setting. Returns the question, and
    /// whether they had to.
    fn confirm(
        &self,
        update: &UndoCandidate,
        env: &impl Environment,
        back: Option<&crate::setup::own_apps::BackSummary>,
    ) -> Result<(String, bool), String> {
        let question = update.prompt(
            env.platform() == RuntimePlatform::Windows,
            self.person_stopped,
            self.takes_back,
        );
        let shown = back.map_or_else(
            || question.clone(),
            |back| format!("{question}\n{}", back.before_removal(true)),
        );
        let verify = env.undo_needs_confirmation();
        if verify {
            env.confirm_undo(&shown)?;
        } else {
            env.ask_plainly(&shown)?;
        }
        Ok((question, verify))
    }
}

/// `text` whose first line has a capital letter and a period. The lines after
/// it are for a problem report.
fn sentence(text: &str) -> String {
    let (first, rest) = text.trim().split_once('\n').unwrap_or((text.trim(), ""));
    let mut letters = first.trim_end_matches('.').chars();
    let capital = letters.next().into_iter().flat_map(char::to_uppercase);
    let mut line: String = capital.chain(letters).chain(['.']).collect();
    if !rest.is_empty() {
        line.push('\n');
        line.push_str(rest);
    }
    line
}

/// Take over what a start or a health check of the stack says.
fn read_start(
    started: StackResult,
    upgrade: bool,
    result: &mut RevertResult,
) -> Result<(), String> {
    let failed = started.exit != 0
        && (started.exit != 1
            || started.unhealthy.is_empty()
            || started.daemon_unreachable
            || started.manager_error.is_some());
    result.read_stack(started, false);
    if failed {
        if upgrade {
            let reason = result
                .report
                .manager_error
                .as_deref()
                .or(result.report.message.as_deref())
                .or(result
                    .report
                    .daemon_unreachable
                    .then_some("the service did not answer health checks"))
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default();
            return Err(format!(
                    "Undo put the previous files back, but the service didn't start{reason}\nRun: ck upgrade --undo (only retries starting the stack)"
                ));
        }
        return Err(result.stack_message("could not start the stack"));
    }
    Ok(())
}

fn check_restored(
    native: Option<&update::Restore<'_>>,
    snapshot: &Snapshot,
    targets: &[journal::RestoredTarget],
) -> Result<(), String> {
    if let Some(native) = native {
        native.check_restored()
    } else {
        placement::check_restored(snapshot, targets)
    }
}

/// Get one database of the update in `dir` ready to go back to what it was before
/// that update. Nothing may use it meanwhile. `change` is a copy, or the note that
/// the database didn't exist, and `number` its one-based place in the update.
pub(super) fn ready_store(
    root: &Path,
    dir: &Path,
    snapshot: &Snapshot,
    number: usize,
    change: &super::update::ChangeAction,
) -> Result<store::Exchange, String> {
    use super::update::ChangeAction;
    let kept = dir.join("aside").join(format!("{BACK}{number}"));
    let mut attempts = (1_u32..).map(|attempt| kept.join(attempt.to_string()));
    let aside = loop {
        let folder = attempts.next().expect("attempts have no end");
        if paths::info(&folder)?.is_none() {
            break folder;
        }
    };
    match change {
        ChangeAction::Snapshot { index, .. } => index
            .checked_sub(1)
            .and_then(|at| store_step(dir, at, &snapshot.steps.get(at)?.step))
            .ok_or_else(|| format!("the update has no database copy {index}"))?
            .ready(aside),
        ChangeAction::AbsentStore {
            data_folder,
            relative,
            anchor: Some(anchor),
            ..
        } => update::check_absent_store(root, data_folder, relative, anchor)
            .map(|target| store::Exchange::away(target, aside)),
        _ => Err("this change is no database".into()),
    }
}

/// The folders in `aside` with this prefix are from an update that went back by
/// itself, not from an undo.
const BACK: &str = "back-";

fn store_step<'a>(dir: &'a Path, i: usize, step: &'a journal::Step) -> Option<Store<'a>> {
    match &step.action {
        Action::Store {
            snapshot_sha256,
            floors,
            damaged,
            ..
        } => Some(Store {
            target: &step.target,
            directory: dir,
            index: i + 1,
            sha: snapshot_sha256,
            floors,
            damaged: damaged.as_ref(),
        }),
        _ => None,
    }
}

fn check_state(snapshot: &Snapshot, env: &impl Environment) -> Result<(), String> {
    let state = snapshot.state(|owner| env.liveness(owner));
    match state {
        State::Open | State::Interrupted | State::RevertInterrupted => {}
        State::Reverting => {
            let owner = snapshot.revert_owner.as_ref().expect("revert owner");
            return Err(format!(
                "window {} is reverting; revert owner {}",
                snapshot.id,
                describe(owner, env.liveness(owner))
            ));
        }
        _ => return Err(format!("window {} is {state}", snapshot.id)),
    }
    if let Some((i, owner)) = snapshot.unfinished() {
        let liveness = env.liveness(owner);
        if liveness != Liveness::Gone {
            return Err(format!(
                "window {} step {i} is busy: {}",
                snapshot.id,
                describe(owner, liveness)
            ));
        }
    }
    Ok(())
}

fn describe(owner: &Owner, liveness: Liveness) -> String {
    let mut description = owner.describe();
    if liveness == Liveness::Unreadable {
        description.push_str(" (identity unreadable)");
    }
    description
}

fn prompt(plan: &Snapshot, platform: RuntimePlatform) -> String {
    let note = plan.note.as_ref().map_or_else(
        || "no note".into(),
        |note| {
            // Escape invisible characters before embedding an automation-supplied note.
            format!("note \"{}\"", note.escape_default())
        },
    );
    let outstanding = plan.steps.iter().filter(|entry| !entry.undone).count();
    let intent = if platform == RuntimePlatform::Windows {
        "Modules will be told to stop and give up long-running work."
    } else {
        "Modules will be told the stack is restarting and may keep long-running work."
    };
    format!("Allow `ck window revert` to restore window {} ({note}; {outstanding} of {} steps remaining) and restart the stack? {intent}", plan.id, plan.steps.len())
}

fn append(locked: &mut Locked, record: Record, result: &mut RevertResult) -> Result<(), String> {
    if let Some(warning) = locked.append(record)? {
        result.report.warnings.push(warning);
    }
    Ok(())
}

trait Environment {
    fn carrying_modules(
        &self,
        _modules: &std::collections::BTreeSet<String>,
    ) -> Result<std::collections::BTreeSet<String>, String> {
        Ok(Default::default())
    }
    fn platform(&self) -> RuntimePlatform;
    fn confirm(&self, text: &str) -> Result<(), String>;
    fn lock(&self) -> Result<Box<dyn StackOps + '_>, String>;
    fn lock_for(&self, _upgrade: bool) -> Result<Box<dyn StackOps + '_>, String> {
        self.lock()
    }
    fn confirm_undo(&self, text: &str) -> Result<(), String> {
        self.confirm(text)
    }
    fn undo_needs_confirmation(&self) -> bool {
        true
    }
    /// Show `text`, and take a yes or a no at the terminal. A script gets only
    /// the text.
    fn ask_plainly(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }
    fn person_stopped_for_upgrade(&self) -> Result<bool, String> {
        Ok(false)
    }
    fn definition_path(&self) -> Option<&Path> {
        None
    }
    fn owner(&self) -> Result<Owner, String>;
    fn liveness(&self, owner: &Owner) -> Liveness;
    fn recheck_protection(&self) -> Result<(), String>;
    /// See [`in_place::earlier`].
    fn earlier_service(
        &self,
        _root: &Path,
        _dir: &Path,
        _snapshot: &Snapshot,
        _metadata: Option<&super::update::UpdateMetadata>,
    ) -> Option<in_place::Earlier> {
        None
    }
    fn takes_back(&self, _earlier: &in_place::Earlier) -> bool {
        false
    }
    fn runs_already(&self, _earlier: &in_place::Earlier) -> Option<bool> {
        None
    }
    fn ask_in_place(&self, _earlier: &in_place::Earlier) -> Asked {
        Asked::NotPossible
    }
    fn hand_back(&self, _earlier: &in_place::Earlier, _approved: Approved) -> Ended {
        Ended::Restart
    }
    /// Validate the strict roster and give the root that contains module data.
    fn roster(&self) -> Result<PathBuf, RosterError>;
    fn integrity(&self, path: &Path) -> Result<(), String> {
        store::integrity_check(path)
    }
    fn checkpoint(&self, _point: &str) -> Result<(), String> {
        Ok(())
    }
    fn progress(&self, _step: UndoStep) {}
}

trait StackOps {
    fn stop_helpers_for_undo(
        &self,
        _modules: &std::collections::BTreeSet<String>,
    ) -> Result<(), String> {
        Ok(())
    }
    fn stop(&self, intent: StopIntent) -> StackResult;
    fn daemon_live(&self) -> Result<bool, Box<StackResult>>;
    fn running_health(&self) -> StackResult;
    fn start(&self, window: &dyn Fn() -> WindowCheck) -> StackResult;
    fn start_observing_health(
        &self,
        window: &dyn Fn() -> WindowCheck,
        _waiting: &dyn Fn(),
    ) -> StackResult {
        self.start(window)
    }
}

struct System<'a> {
    windows: &'a Windows,
    stack: Result<Stack, String>,
    in_place: RefCell<Option<Box<dyn InPlaceService>>>,
    /// What the person said yes to in another process.
    confirmed: Option<&'a Confirmed>,
    progress: &'a dyn Fn(UndoStep),
}

impl Environment for System<'_> {
    fn carrying_modules(
        &self,
        modules: &std::collections::BTreeSet<String>,
    ) -> Result<std::collections::BTreeSet<String>, String> {
        if modules.is_empty() {
            return Ok(Default::default());
        }
        self.stack
            .as_ref()
            .map_err(Clone::clone)?
            .carrying_modules(modules)
    }
    fn progress(&self, step: UndoStep) {
        (self.progress)(step);
    }

    fn platform(&self) -> RuntimePlatform {
        RuntimePlatform::current()
    }
    fn confirm(&self, text: &str) -> Result<(), String> {
        stack::confirm(text)
    }
    fn lock(&self) -> Result<Box<dyn StackOps + '_>, String> {
        self.lock_for(false)
    }
    fn lock_for(&self, upgrade: bool) -> Result<Box<dyn StackOps + '_>, String> {
        let stack = self.stack.as_ref().map_err(Clone::clone)?;
        if !paths::same_path(&paths::canonical(stack.root())?, self.windows.root()) {
            return Err("the stack install home does not match the window install home".into());
        }
        let locked = if upgrade {
            stack.lock_for_upgrade_undo()
        } else {
            stack.lock("ck window revert")
        }?;
        if upgrade {
            crate::setup::first_app::discard(self.windows.root());
        }
        #[cfg(feature = "test-support")]
        if upgrade && std::env::var_os("CK_TEST_UPGRADE_UNDO_STACK_OK").is_some() {
            return Ok(Box::new(FixtureStack { _lock: locked }));
        }
        Ok(Box::new(locked))
    }
    fn confirm_undo(&self, text: &str) -> Result<(), String> {
        if let Some(confirmed) = self.confirmed {
            return confirmed.covers(text, true);
        }
        eprintln!("Waiting for you to verify it's you on this computer to undo the update.");
        #[cfg(feature = "test-support")]
        if std::env::var_os("CK_TEST_UPGRADE_UNDO_PRESENCE").is_some() {
            eprintln!("{text}");
            return Ok(());
        }
        self.confirm(text)
    }
    fn ask_plainly(&self, text: &str) -> Result<(), String> {
        use std::io::{stderr, stdin, IsTerminal, Write};
        if let Some(confirmed) = self.confirmed {
            return confirmed.covers(text, false);
        }
        eprintln!("{text}");
        if !(stdin().is_terminal() && stderr().is_terminal()) {
            return Ok(());
        }
        eprint!("Go on? [y/N] ");
        let mut answer = String::new();
        stderr()
            .flush()
            .and_then(|()| stdin().read_line(&mut answer))
            .map_err(|error| format!("couldn't read your answer: {error}"))?;
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => Ok(()),
            _ => Err("Nothing was done: you didn't say yes.".into()),
        }
    }
    fn undo_needs_confirmation(&self) -> bool {
        crate::setup::owner_control::update_undo_needs_confirmation(
            self.windows.connection.as_deref(),
        )
    }
    fn person_stopped_for_upgrade(&self) -> Result<bool, String> {
        #[cfg(feature = "test-support")]
        if std::env::var_os("CK_TEST_UPGRADE_UNDO_STACK_OK").is_some() {
            return Ok(false);
        }
        Ok(crate::setup::protected::current(self.windows.root())?.person_stopped())
    }
    fn earlier_service(
        &self,
        root: &Path,
        dir: &Path,
        snapshot: &Snapshot,
        metadata: Option<&super::update::UpdateMetadata>,
    ) -> Option<in_place::Earlier> {
        self.in_place.borrow().as_ref()?;
        let stack = self.stack.as_ref().ok()?;
        let service = stack.daemon_path();
        let launch_agent = (self.platform() == RuntimePlatform::Macos).then(|| {
            crate::setup::runtime::RuntimePaths {
                definition: stack.definition_path().to_owned(),
                daemon: service.to_owned(),
                config_store_root: root.join("config-store"),
            }
        });
        in_place::earlier(
            root,
            dir,
            snapshot,
            metadata,
            service,
            launch_agent.as_ref(),
        )
    }
    fn takes_back(&self, earlier: &in_place::Earlier) -> bool {
        System::takes_back(self, earlier)
    }
    fn runs_already(&self, earlier: &in_place::Earlier) -> Option<bool> {
        System::runs_already(self, earlier)
    }
    fn ask_in_place(&self, earlier: &in_place::Earlier) -> Asked {
        System::ask_in_place(self, earlier)
    }
    fn hand_back(&self, earlier: &in_place::Earlier, approved: Approved) -> Ended {
        System::hand_back(self, earlier, approved)
    }
    fn owner(&self) -> Result<Owner, String> {
        Owner::current()
    }
    fn definition_path(&self) -> Option<&Path> {
        self.stack.as_ref().ok().map(Stack::definition_path)
    }
    fn liveness(&self, owner: &Owner) -> Liveness {
        owner.liveness()
    }
    #[cfg(feature = "test-support")]
    fn checkpoint(&self, point: &str) -> Result<(), String> {
        if std::env::var("CK_TEST_UPGRADE_UNDO_EXIT_AT").as_deref() == Ok(point) {
            // Leave the journal and locks as a killed process would, without
            // running Rust destructors that could hide restart problems.
            std::process::exit(86);
        }
        Ok(())
    }
    fn recheck_protection(&self) -> Result<(), String> {
        self.windows
            .recheck_protection()
            .map_err(|error| error.message)
    }
    fn roster(&self) -> Result<PathBuf, RosterError> {
        let run = subc_daemon::daemon_config::daemon_run_dir().map_err(|error| {
            RosterError::from(subc_daemon::RecordReadError::Io(std::io::Error::other(
                error,
            )))
        })?;
        subc_daemon::read_live_children_roster(&run.join("live-children.json"))?;
        Ok(run.parent().expect("daemon data directory").to_owned())
    }
}

#[cfg(feature = "test-support")]
struct FixtureStack<'a> {
    _lock: LockedStack<'a>,
}

#[cfg(feature = "test-support")]
impl StackOps for FixtureStack<'_> {
    fn stop(&self, _: StopIntent) -> StackResult {
        StackResult::default()
    }

    fn daemon_live(&self) -> Result<bool, Box<StackResult>> {
        Ok(false)
    }

    fn running_health(&self) -> StackResult {
        StackResult::default()
    }

    fn start(&self, window: &dyn Fn() -> WindowCheck) -> StackResult {
        match window() {
            WindowCheck::NoWindow | WindowCheck::Open => StackResult::default(),
            value => StackResult::refused(format!("Stack start blocked: {value:?}")),
        }
    }
}

impl StackOps for LockedStack<'_> {
    fn stop_helpers_for_undo(
        &self,
        modules: &std::collections::BTreeSet<String>,
    ) -> Result<(), String> {
        self.stop_helpers_for_undo(modules)
    }
    fn stop(&self, intent: StopIntent) -> StackResult {
        self.stop(
            stack::STOP_TIMEOUT,
            intent,
            stack::LoginStartPolicy::Preserve,
        )
    }
    fn daemon_live(&self) -> Result<bool, Box<StackResult>> {
        self.revert_daemon_live()
    }
    fn running_health(&self) -> StackResult {
        self.revert_running_health(stack::START_TIMEOUT)
    }
    fn start(&self, window: &dyn Fn() -> WindowCheck) -> StackResult {
        self.start(
            stack::START_TIMEOUT,
            stack::LoginStartPolicy::Preserve,
            window,
        )
    }
    fn start_observing_health(
        &self,
        window: &dyn Fn() -> WindowCheck,
        waiting: &dyn Fn(),
    ) -> StackResult {
        self.start_observing_health(
            stack::START_TIMEOUT,
            stack::LoginStartPolicy::Preserve,
            window,
            waiting,
        )
    }
}
