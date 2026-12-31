use super::{activation, bootstrap, registration, Action, Build, Journal, Recovery, Step, Undo};
use crate::setup::protected::Lifecycle;
use crate::setup::runtime::{CommandRunner, RuntimePaths, RuntimePlatform};
use activation::Control;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub(in crate::setup) struct SystemRecovery<'a, R> {
    pub module_control: Option<crate::setup::ModuleControl>,
    pub lifecycle: Lifecycle,
    pub executable: &'a Path,
    pub connection: Option<&'a Path>,
    pub platform: RuntimePlatform,
    pub paths: &'a RuntimePaths,
    pub runner: &'a mut R,
}

impl<R: CommandRunner> SystemRecovery<'_, R> {
    pub fn install_and_restart_daemon(
        &mut self,
        inventory: &mut crate::setup::inventory::Inventory,
    ) -> Result<(), String> {
        self.service().install(inventory)?;
        if !self.lifecycle.person_stopped() {
            self.control(&self.paths.daemon, None).restart(None)?;
        }
        Ok(())
    }

    pub fn service(&mut self) -> registration::Service<'_, R> {
        registration::Service {
            platform: self.platform,
            lifecycle: self.lifecycle,
            paths: self.paths,
            runner: self.runner,
        }
    }

    pub fn control<'a>(
        &'a mut self,
        image: &'a Path,
        declaration: Option<&'a Build>,
    ) -> activation::system::SystemControl<'a, R> {
        activation::system::SystemControl {
            module_control: self.module_control.clone(),
            lifecycle: self.lifecycle,
            executable: self.executable,
            connection: self.connection,
            platform: self.platform,
            paths: self.paths,
            module_image: image,
            expected_declaration: declaration,
            runner: self.runner,
            started_after: std::time::SystemTime::now(),
        }
    }

    fn step_control<'a>(&'a mut self, step: &'a Step) -> activation::system::SystemControl<'a, R> {
        // SystemControl compares server.describe's build with the recorded
        // daemon build. For installed modules the release index specifies the
        // downloaded image, not a separate declaration to compare.
        self.control(&step.target, None)
    }

    fn removal_rescan(&mut self, preview: bool) -> Result<serde_json::Value, String> {
        if let Some(control) = &self.module_control {
            return if preview {
                control.preview_rescan()
            } else {
                control
                    .rescan()
                    .map_err(|error| error.failed("module rescan"))
            };
        }
        #[cfg(not(test))]
        return Err(
            "refusal: module control is required to undo setup removals; rerun ck setup".into(),
        );
        #[cfg(test)]
        {
            let mut args = vec!["--json", "module", "rescan"];
            if preview {
                args.push("--dry-run");
            }
            let result = self.runner.run(
                &self.executable.to_string_lossy(),
                &args.into_iter().map(str::to_owned).collect::<Vec<_>>(),
            )?;
            if !result.success {
                return Err(result.explanation());
            }
            serde_json::from_str(&result.stdout).map_err(|error| error.to_string())
        }
    }
}

impl<R: CommandRunner> Recovery for SystemRecovery<'_, R> {
    fn module_is_switched_off(&mut self, step: &Step, known: bool) -> bool {
        use crate::setup::model::PlatformObservation;

        let Action::Activation {
            module: Some(module),
            after: Some(Build::Image { .. }),
            ..
        } = &step.action
        else {
            return false;
        };
        let PlatformObservation::Supported(platform) = PlatformObservation::current() else {
            return false;
        };
        // An older `ck` stopped these modules for their update without a note.
        crate::setup::components::upgrade_roster(crate::setup::model::Component::ALL)
            .into_iter()
            .find(|target| target.module_id() == Some(module))
            .is_some_and(|target| known || !target.component.stops_before_upgrade_on(platform))
            && self.step_control(step).module_is_off(module)
    }

    fn start_if_draining(&mut self, step: &Step) {
        if !self.lifecycle.person_stopped() {
            activation::start_if_draining(step, &mut self.step_control(step));
        }
    }

    fn is_applied(&mut self, step: &Step) -> Result<bool, String> {
        self.is_applied_with_mark(step, false)
    }

    fn is_applied_with_mark(&mut self, step: &Step, done: bool) -> Result<bool, String> {
        match step.action {
            #[cfg(target_os = "macos")]
            Action::DesktopBundle { .. } => super::desktop_bundle::is_applied(step, self.runner),
            Action::Directory(_) => super::directory::is_applied(step),
            Action::Activation { .. } if self.lifecycle.person_stopped() => Ok(false),
            Action::Activation { .. } => activation::verify(step, &mut self.step_control(step)),
            Action::Registration { .. } => self.service().verify(step, done),
            #[cfg(unix)]
            Action::Bundle(_) => super::bundle::is_applied(step, self.runner),
            #[cfg(unix)]
            Action::Symlink(_) => super::symlink::verify(step),
            #[cfg(unix)]
            Action::Program(_) => super::program::is_applied(step),
            _ => bootstrap::FileRecovery.is_applied(step),
        }
    }

    fn can_replay(&mut self, id: &str, step: &Step) -> Result<bool, String> {
        match step.action {
            #[cfg(target_os = "macos")]
            Action::DesktopBundle { .. } => super::desktop_bundle::can_replay(id, step),
            Action::Directory(_) => super::directory::can_replay(id, step),
            Action::Activation { .. } if self.lifecycle.person_stopped() => Ok(false),
            Action::Activation { .. } => activation::can_replay(step, &mut self.step_control(step)),
            Action::Registration { .. } => self.service().can_replay(step),
            #[cfg(unix)]
            Action::Bundle(_) => super::bundle::can_replay(id, step),
            #[cfg(unix)]
            Action::Symlink(_) => super::symlink::can_replay(id, step),
            #[cfg(unix)]
            Action::Program(_) => super::program::can_replay(id, step),
            _ => bootstrap::FileRecovery.can_replay(id, step),
        }
    }

    fn replay(&mut self, id: &str, step: &Step) -> Result<(), String> {
        match step.action {
            #[cfg(target_os = "macos")]
            Action::DesktopBundle { .. } => super::desktop_bundle::replay(id, step, self.runner),
            Action::Directory(_) => super::directory::replay(id, step),
            Action::Activation { .. } => activation::replay(step, &mut self.step_control(step)),
            Action::Registration { .. } => self.service().replay(step),
            #[cfg(unix)]
            Action::Bundle(_) => super::bundle::replay(id, step, self.runner),
            #[cfg(unix)]
            Action::Symlink(_) => super::symlink::replay(id, step),
            #[cfg(unix)]
            Action::Program(_) => super::program::replay(id, step),
            _ => bootstrap::FileRecovery.replay(id, step),
        }
    }

    fn start_new_again(&mut self, step: &Step) -> Result<(), String> {
        if self.lifecycle.person_stopped() {
            return Ok(());
        }
        activation::start_new_again(step, &mut self.step_control(step))
    }

    fn undo(&mut self, id: &str, phase: Undo, step: &Step) -> Result<(), String> {
        match (&step.action, phase) {
            #[cfg(target_os = "macos")]
            (Action::DesktopBundle { .. }, Undo::Restore) => super::desktop_bundle::undo(id, step),
            #[cfg(target_os = "macos")]
            (Action::DesktopBundle { .. }, _) => Ok(()),
            (Action::Directory(_), Undo::Restore) => super::directory::undo(id, step),
            (Action::Directory(_), _) => Ok(()),
            (Action::Activation { before_intent, .. }, _) if self.lifecycle.person_stopped() => {
                if let (Undo::Reactivate, Some(activation::Intent::Daemon { registered })) =
                    (phase, before_intent)
                {
                    self.step_control(step)
                        .restore_daemon_registration(*registered)?;
                }
                Ok(())
            }
            (Action::Activation { .. }, _) => {
                activation::undo_with_store_fallback(step, phase, &mut self.step_control(step))
            }
            (Action::Registration { .. }, _) => self.service().undo(step, phase),
            #[cfg(unix)]
            (Action::Bundle(_), Undo::Restore) => super::bundle::undo(id, step, self.runner),
            #[cfg(unix)]
            (Action::Symlink(_), Undo::Restore) => super::symlink::restore(id, step),
            #[cfg(unix)]
            (Action::Program(_), Undo::Restore) => super::program::restore(id, step),
            (Action::Bundle(_) | Action::Symlink(_) | Action::Program(_), _) => Ok(()),
            _ => bootstrap::FileRecovery.undo(id, phase, step),
        }
    }

    fn restore_removed_modules(&mut self, steps: &[Step]) -> Result<(), String> {
        if self.lifecycle.person_stopped() {
            return Ok(());
        }
        let mut removed = BTreeSet::new();
        let mut missing = Vec::new();
        for step in steps {
            if let Some(module) = activation::previously_supervised_removal(step) {
                if removed.insert(module) && !self.step_control(step).module_supervised(module)? {
                    missing.push((step, module));
                }
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        let preview = self.removal_rescan(true)?;
        check_removal_undo_preview(preview, &removed)?;
        self.removal_rescan(false)?;
        for (step, module) in missing {
            if !self.step_control(step).module_supervised(module)? {
                return Err(format!(
                    "refusal: the service did not restore supervision of {module}; rerun ck setup"
                ));
            }
        }
        Ok(())
    }
}

fn check_removal_undo_preview(
    value: serde_json::Value,
    removals: &BTreeSet<&str>,
) -> Result<(), String> {
    let preview: subc_control::SupervisorRescanResult = serde_json::from_value(value)
        .map_err(|error| format!("Invalid service rescan preview: {error}"))?;
    if !preview.preview {
        return Err(
            "The CortexKit service did not confirm the module rescan was a preview.".into(),
        );
    }
    // A partially applied rescan can leave some removal targets supervised
    // but disabled by setup's stop. Reactivation restores their recorded intent.
    if !preview.removed.is_empty()
        || !preview.changed_pending_reload.is_empty()
        || !preview.changed_pending.is_empty()
        || !preview.changed_live.is_empty()
        || preview
            .added
            .iter()
            .chain(&preview.enabled_changes)
            .any(|id| !removals.contains(id.as_str()))
    {
        return Err("Other module changes are waiting for the CortexKit service. Resolve them, then rerun ck setup to undo the removals.".into());
    }
    Ok(())
}

pub(super) fn recovery_manages_runtime(journal: &Journal) -> bool {
    journal.state.outcome.is_none()
        && journal.state.steps.iter().any(|step| {
            matches!(
                step.action,
                Action::Activation { .. } | Action::Registration { .. }
            )
        })
}

pub(in crate::setup) enum KeeperRecovery {
    NoJournal,
    Bootstrap,
    Journal { controls_modules: bool },
}

pub(in crate::setup) fn keeper_recovery(manifest: &Path) -> Result<KeeperRecovery, String> {
    // Opening a journal to recover it can truncate a torn last record. Look
    // without writing until we know the keeper can do the work.
    let Some(state) = Journal::read_only_state(manifest)? else {
        return Ok(KeeperRecovery::NoJournal);
    };
    if state.end == super::End::Handover && state.undo.is_none() {
        return Ok(KeeperRecovery::Bootstrap);
    }
    let controls_modules = state.outcome.is_none()
        && state.steps.iter().any(|step| {
            matches!(
                step.action,
                Action::Activation {
                    module: Some(_),
                    ..
                }
            )
        });
    Ok(KeeperRecovery::Journal { controls_modules })
}

/// Finish or undo an interrupted transaction that only moved files. Returns
/// false and changes nothing if recovery would have to stop or start a service:
/// that is left to `ck setup` and `ck upgrade`.
pub(in crate::setup) fn recover_files(
    manifest: &Path,
    executable: &Path,
    paths: &RuntimePaths,
    runner: &mut impl CommandRunner,
) -> Result<bool, String> {
    if let Some(journal) = Journal::open(manifest)? {
        if recovery_manages_runtime(&journal) || journal.handover().is_some() {
            return Ok(false);
        }
    }
    recover_with_module_control(manifest, executable, || None, paths, runner, None, None)?;
    Ok(true)
}

pub(in crate::setup) fn recover_with_module_control(
    manifest: &Path,
    executable: &Path,
    connection: impl FnOnce() -> Option<PathBuf>,
    paths: &RuntimePaths,
    runner: &mut impl CommandRunner,
    module_control: Option<crate::setup::ModuleControl>,
    decision: Option<crate::setup::protected::Decision>,
) -> Result<Option<super::Outcome>, String> {
    super::retired::sweep(manifest)?;
    let mut outcome = None;
    if let Some(journal) = Journal::open(manifest)? {
        // An interrupted replacement of the app has to end complete, also when
        // somebody has opened the app since.
        use crate::setup::desktop::Place;
        let _app = [Place::installed_at(manifest), Place::placement_default()]
            .into_iter()
            .flatten()
            .any(|place| journal.touches(place.folder()))
            .then(crate::setup::app_lock::AppLock::take_if_free);
        let platform = RuntimePlatform::current();
        let lifecycle = if recovery_manages_runtime(&journal) {
            let root = manifest
                .parent()
                .ok_or("installer manifest has no parent")?;
            match decision {
                Some(decision) => decision,
                None => crate::setup::protected::Decision::read(root, platform, paths, runner)?,
            }
            .lifecycle()
        } else {
            Lifecycle::Normal
        };
        // File recovery and cleanup of a closed transaction do not need to
        // discover or contact a daemon, even on an install that is refused.
        let connection = if journal.state.outcome.is_none()
            && journal
                .state
                .steps
                .iter()
                .any(|step| matches!(step.action, Action::Activation { .. }))
        {
            connection()
        } else {
            None
        };
        let mut recovery = SystemRecovery {
            module_control,
            lifecycle,
            executable,
            connection: connection.as_deref(),
            platform,
            runner,
            paths,
        };
        // Only an update passes its decision, and it goes on after this.
        outcome = Some(if decision.is_some() {
            bootstrap::recover_unsaid(manifest, journal, &mut recovery, false)?.0
        } else {
            bootstrap::recover_open(manifest, journal, &mut recovery, false)?
        });
        if lifecycle.person_stopped() {
            crate::setup::messages::notice(crate::setup::protected::NEXT_START.into());
        }
    }
    super::legacy::reconcile(manifest)?;
    Ok(outcome)
}
