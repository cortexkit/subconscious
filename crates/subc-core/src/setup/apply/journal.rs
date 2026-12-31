use super::*;
use crate::setup::app_bundle;
use crate::setup::install_journal::{
    activation, bootstrap::FileRecovery, files, system::SystemRecovery, Build, JournalKind, Step,
};
use crate::setup::planner::{execute_setup_with_prepare, ExecutionMode, SetupChecklist};

/// A stop seen before entering the durable commit sends the transaction through
/// undo. A transaction already committing finishes, then the run stops.
pub(super) fn check_stop(stopping: &dyn Fn() -> bool) -> Result<(), String> {
    if stopping() {
        Err(failure::STOPPED.into())
    } else {
        Ok(())
    }
}

struct StoppableExecutor<'a> {
    backend: &'a mut SetupBackend,
    stopping: &'a dyn Fn() -> bool,
}

impl SetupExecutor for StoppableExecutor<'_> {
    type Error = String;

    fn apply(&mut self, operation: &SetupOperation) -> Result<(), String> {
        check_stop(self.stopping)?;
        self.backend.apply(operation)
    }

    fn runtime_was_live(&self) -> bool {
        self.backend.runtime_was_live()
    }

    fn rollback_component(&mut self, component: Component) -> Result<(), String> {
        self.backend.rollback_component(component)
    }

    fn preview_restart_required(&mut self) -> Result<Vec<String>, String> {
        check_stop(self.stopping)?;
        self.backend.preview_restart_required()
    }
}

/// Shared messaging needs the live vault and is not part of an optional install.
fn runs_after_vault(operation: &SetupOperation) -> bool {
    matches!(
        operation,
        SetupOperation::GrantMessageKeys
            | SetupOperation::ConfigureMessageHub
            | SetupOperation::ConfigureMessageBus
    )
}

pub(super) fn uses_vault(operation: &SetupOperation) -> bool {
    matches!(
        operation,
        SetupOperation::EnsureBrocaKey { .. } | SetupOperation::GrantComponentVault { .. }
    )
}

impl SetupBackend {
    #[doc(hidden)]
    pub fn pause_confirmation(
        &mut self,
        plan: &SetupPlan,
        request: &SetupRequest,
    ) -> Result<crate::setup::prompt::PromptSnapshot, String> {
        let snapshot = self.prompt_snapshot()?;
        self.print_dry_run(plan)?;
        self.print_proposed_diffs(plan, request)?;
        self.inventory.release_lock();
        Ok(snapshot)
    }

    /// The files that must stay the same while a question is open.
    pub(super) fn prompt_snapshot(&self) -> Result<crate::setup::prompt::PromptSnapshot, String> {
        let use_file = (crate::setup::installation_use::OWN_APPS_OFFERED
            && self.read_use().is_ok())
        .then(|| crate::setup::installation_use::use_path(&self.paths.data_dir));
        crate::setup::prompt::PromptSnapshot::capture(
            self.inventory.manifest(),
            [
                self.paths.config_path.clone(),
                self.paths.runtime_paths.definition.clone(),
            ]
            .into_iter()
            .chain(use_file),
        )
    }

    /// Take the install lock again after [`begin_question`](Self::begin_question).
    #[doc(hidden)]
    pub fn end_question(
        &mut self,
        snapshot: crate::setup::prompt::PromptSnapshot,
    ) -> Result<(), String> {
        self.retake_confirmation_lock(Some(snapshot))
    }

    #[doc(hidden)]
    pub fn resume_confirmation(
        &mut self,
        snapshot: crate::setup::prompt::PromptSnapshot,
        request: &SetupRequest,
        observed: &SetupObserved,
        plan: &SetupPlan,
    ) -> Result<(), String> {
        self.resume_confirmation_with(snapshot, request, observed, plan, |current| {
            Some(crate::setup::plan_setup(current, request))
        })
    }

    #[doc(hidden)]
    pub fn pause_checklist(&mut self) {
        self.inventory.release_lock();
    }

    #[doc(hidden)]
    pub fn resume_checklist(&mut self, request: &SetupRequest) -> Result<SetupObserved, String> {
        self.retake_confirmation_lock(None)?;
        self.observe_choice_request(request)
    }

    #[doc(hidden)]
    pub fn resume_choice_confirmation(
        &mut self,
        snapshot: crate::setup::prompt::PromptSnapshot,
        request: &SetupRequest,
        observed: &SetupObserved,
        plan: &SetupPlan,
        checklist: &SetupChecklist,
        chosen: &BTreeSet<Component>,
    ) -> Result<(), String> {
        self.resume_confirmation_with(snapshot, request, observed, plan, |current| {
            checklist.plan(current, chosen).ok()
        })
    }

    fn resume_confirmation_with(
        &mut self,
        snapshot: crate::setup::prompt::PromptSnapshot,
        request: &SetupRequest,
        observed: &SetupObserved,
        plan: &SetupPlan,
        replan: impl FnOnce(&SetupObserved) -> Option<SetupPlan>,
    ) -> Result<(), String> {
        self.retake_confirmation_lock(Some(snapshot))?;
        let current = if request.choose {
            self.observe_choice_request(request)?
        } else {
            self.observe(request)?
        };
        if !replan(&current)
            .is_some_and(|proposed| matches_confirmed_setup(observed, &current, &proposed, plan))
        {
            return Err("refusal: the setup plan changed while waiting for confirmation; rerun ck setup to review the new plan".into());
        }
        Ok(())
    }

    fn observe_choice_request(&mut self, request: &SetupRequest) -> Result<SetupObserved, String> {
        if request.optional_components.is_empty() {
            self.observe_checklist()
        } else {
            self.observe(request)
        }
    }

    fn retake_confirmation_lock(
        &mut self,
        snapshot: Option<crate::setup::prompt::PromptSnapshot>,
    ) -> Result<(), String> {
        let manifest = self.inventory.manifest().to_owned();
        let expected = self.artifacts.expected_bootstrap_archive().is_some();
        let _hold = if expected {
            bootstrap_expectation::take_lock(&manifest)?
        } else {
            crate::setup::install_lock::InstallHold::take(
                &manifest,
                "ck setup",
                crate::setup::install_lock::WAIT,
            )?
        };
        bootstrap_expectation::check(&self.artifacts, &manifest, &self.executable)?;
        if let Some(snapshot) = snapshot {
            snapshot.check()?;
        }
        self.inventory = Inventory::load_locked(
            manifest,
            &PlatformObservation::current().to_string(),
            "ck setup",
            crate::setup::install_lock::WAIT,
        )?;
        if !expected {
            self.artifacts = ReleaseArtifactSource::current();
            self.artifacts.use_archive_cache(self.inventory.manifest());
        }
        Ok(())
    }

    /// Check a confirmed plan under the installer lock, before any downloads,
    /// module stops, or journal writes.
    #[doc(hidden)]
    pub fn removal_preflight(&mut self, plan: &SetupPlan) -> Option<PlanOutcome> {
        let removals = plan
            .operations
            .iter()
            .filter_map(|operation| match operation {
                SetupOperation::RemoveComponent { component } => Some(*component),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        if removals.is_empty() {
            return None;
        }
        // With settings protection on there is no rescan to look at. The person
        // approves exactly this removal, and the service judges its plan.
        let approved = self.protection_is_on();
        self.check_removal_binaries(&removals)
            .and_then(|()| match approved {
                true => Ok(false),
                false => self.preview_removal_rescan(&removals),
            })
            .err()
            .map(|reason| PlanOutcome::Refusal { reason })
    }

    fn check_removal_binaries(&self, removals: &BTreeSet<Component>) -> Result<(), String> {
        for &component in removals {
            for path in components::removal_binary_paths(
                component,
                &self.paths.binary_home,
                &self.inventory,
            )? {
                let mut entries = components::OWNED_BINARY_KINDS
                    .iter()
                    .filter_map(|kind| self.inventory.entry_for_path(kind, &path))
                    .peekable();
                if entries.peek().is_none() {
                    continue;
                }
                let program = app_bundle::program_file(&path);
                if !fs::symlink_metadata(&program).is_ok_and(|metadata| metadata.is_file()) {
                    return Err(text::removal_binary_refusal(
                        &path,
                        "it is missing or is not a regular file",
                    ));
                }
                let digest = components::digest_file(&program)
                    .map_err(|_| text::removal_binary_refusal(&path, "it could not be read"))?;
                if !entries.all(|entry| {
                    entry["sha256"].as_str() == Some(digest.as_str())
                        && matches!(app_bundle::damage(&path, entry), Ok(None))
                }) {
                    return Err(text::removal_binary_refusal(
                        &path,
                        "it does not match the recorded program file",
                    ));
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn execute_transactions(
        &mut self,
        plan: &SetupPlan,
        uninstall: bool,
    ) -> Result<(), String> {
        self.execute_transactions_with_vault_ready(
            plan,
            uninstall,
            &mut Vec::new(),
            || Ok(()),
            None,
        )
    }

    /// Mixed plans stage verified downloads first so nothing is removed until
    /// every addition is downloaded and verified. Removal then commits as a
    /// group before the ordinary per-part install transactions begin.
    pub(super) fn execute_transactions_with_vault_ready(
        &mut self,
        plan: &SetupPlan,
        uninstall: bool,
        removal_notes: &mut Vec<String>,
        mut vault_ready: impl FnMut() -> Result<(), String>,
        mut choice: Option<&mut ChoiceApply<'_>>,
    ) -> Result<(), String> {
        let stopping: &dyn Fn() -> bool =
            choice.as_ref().map_or(&|| false, |choice| choice.stopping);
        check_stop(stopping)?;
        let mut groups = BTreeMap::<Component, Vec<SetupOperation>>::new();
        let mut removals = BTreeSet::new();
        let mut message_plane = Vec::new();
        let mut monitor = None;
        let mut local_mcp = false;
        for operation in plan
            .operations
            .iter()
            .filter(|operation| operation.mutates())
        {
            if let SetupOperation::RemoveComponent { component } = operation {
                if uninstall || matches!(component, Component::Core | Component::Claustrum) {
                    return Err(format!("refusal: cannot remove {component} separately"));
                }
                removals.insert(*component);
                continue;
            }
            if runs_after_vault(operation) {
                message_plane.push(operation);
                continue;
            }
            if let SetupOperation::MonitorNatsServer { target } = operation {
                monitor = Some(target);
                continue;
            }
            if matches!(operation, SetupOperation::InstallLocalMcp) {
                local_mcp = true;
                continue;
            }
            let component = if uninstall {
                Component::Core
            } else {
                operation.component().unwrap_or(Component::Core)
            };
            groups.entry(component).or_default().push(operation.clone());
        }
        for operations in groups.values_mut() {
            // The vault owns grants and keys, not the install journal. Do
            // them after the other writes, but before starting the module.
            operations.sort_by_key(|operation| match operation {
                SetupOperation::RescanComponent { .. } | SetupOperation::EnableComponent { .. } => {
                    3
                }
                operation if uses_vault(operation) => 2,
                SetupOperation::EnsureCerebellumExtension { .. } => 1,
                _ => 0,
            });
        }
        let mut proxy = (!uninstall).then(|| self.plan_proxy_setting()).flatten();
        if !uninstall && self.protection_is_on() {
            return self.execute_with_approval(
                plan,
                approved::Work {
                    proxy,
                    groups,
                    removals,
                    message_plane: message_plane.into_iter().cloned().collect(),
                    monitor: monitor.cloned(),
                    local_mcp,
                },
                removal_notes,
                &mut vault_ready,
                choice,
            );
        }
        let mut downloaded_ahead = false;
        if removals.is_empty() {
            self.prepare_apply(plan)?;
            if !uninstall {
                downloaded_ahead = self.prefetch_install_transactions(
                    &mut groups,
                    stopping,
                    components::PrefetchInstall::IfParallel,
                )?;
            }
        } else {
            self.prefetch_install_transactions(
                &mut groups,
                stopping,
                components::PrefetchInstall::Required,
            )?;
            self.execute_component_removals(
                &removals,
                super::super::upgrade_executor::RESTART_COMPLETION_TIMEOUT,
                removal_notes,
                stopping,
            )?;
            if let Some(choice) = &mut choice {
                choice
                    .installed
                    .retain(|component| !removals.contains(component));
            }
            check_stop(stopping)?;
            if !groups.is_empty() || !message_plane.is_empty() || monitor.is_some() || local_mcp {
                self.prepare_install_apply(plan)?;
            }
        }
        let publication = !uninstall
            && (removals.is_empty()
                || !groups.is_empty()
                || !message_plane.is_empty()
                || monitor.is_some()
                || local_mcp)
            && self.artifacts.observed_index().is_some();
        let mut pending_index = publication;
        // The parts that this run starts have the proxy from their first start.
        if groups.is_empty() {
            if let Some(proxy) = proxy.take() {
                self.save_proxy_alone(proxy)?;
            }
        }
        let ran_before = self.runtime_status.live;
        let mut unchanged = Vec::new();
        let mut offer_recovery = !uninstall && plan.validation.contains(&Component::Claustrum);
        // A part with a vault step waits for the vault without splitting up
        // its install. A failed grant then undoes the part's files as well.
        let vault_changes = groups.contains_key(&Component::Claustrum);
        let order = |component: Component| {
            if vault_changes
                && component < Component::Claustrum
                && groups
                    .get(&component)
                    .is_some_and(|ops| ops.iter().any(uses_vault))
            {
                (true, component)
            } else {
                (component > Component::Claustrum, component)
            }
        };
        let mut parts = Component::ALL.map(order);
        parts.sort_unstable();
        for (after_vault, component) in parts {
            check_stop(stopping)?;
            if after_vault {
                if std::mem::take(&mut offer_recovery) {
                    // The vault owns recovery key changes; its install journal must already be closed.
                    if let Err(error) = vault_ready() {
                        self.active_part = Some(Component::Claustrum);
                        return Err(error);
                    }
                }
                // The vault owns the keys and grants. Commit the vault before
                // touching them or starting the bus, even when it had no writes.
                if !message_plane.is_empty() && std::mem::take(&mut pending_index) {
                    self.publish_observed_index()?;
                }
                for operation in std::mem::take(&mut message_plane) {
                    check_stop(stopping)?;
                    self.apply_message_plane_step(operation, stopping)?;
                }
            }
            let Some(operations) = groups.remove(&component) else {
                if plan.validation.contains(&component) && !self.part_install_failed(component) {
                    unchanged.push(component);
                }
                continue;
            };
            let installs_program = operations
                .iter()
                .any(|operation| matches!(operation, SetupOperation::InstallComponent { .. }));
            // These grants used to run with the shared message-plane steps.
            // A successful grant alone is still a check of an installed part.
            let checks_early_grants = component < Component::Claustrum
                && operations.iter().all(|operation| {
                    matches!(operation, SetupOperation::GrantComponentVault { .. })
                });
            self.active_part = Some(component);
            if !checks_early_grants {
                let phrase = if downloaded_ahead && installs_program {
                    "starting".into()
                } else {
                    super::super::presentation::working_phrase(&operations)
                };
                super::super::presentation::working(component, phrase);
            }
            if let Some(choice) = &choice {
                if installs_program && !choice.installed.contains(&component) {
                    if let Some(need) = components::component_needs(component).iter().find(|need| {
                        !choice.installed.contains(need) && !self.part_install_failed(**need)
                    }) {
                        use super::super::presentation::part_name;
                        return Err(format!(
                            "{} cannot be installed without {}.",
                            part_name(component),
                            part_name(*need)
                        ));
                    }
                }
            }
            let fusiform_is_starting = component == Component::Fusiform
                && operations.iter().any(|operation| {
                    matches!(
                        operation,
                        SetupOperation::InstallComponent { .. }
                            | SetupOperation::EnableComponent { .. }
                    )
                });
            if self.platform == RuntimePlatform::Macos
                && operations.iter().any(|operation| {
                    matches!(
                        operation,
                        SetupOperation::RegisterRuntime
                            | SetupOperation::UpdateRuntimeDefinition { .. }
                            | SetupOperation::DeregisterRuntime
                            | SetupOperation::RestartRuntime { .. }
                    )
                })
            {
                let status = runtime::observe(self.platform, &mut self.runner)?;
                super::super::install_journal::registration::refuse_stopped_launch_agent(
                    self.platform,
                    status,
                )?;
            }
            let subplan = SetupPlan {
                operations,
                outcomes: Vec::new(),
                validation: Vec::new(),
                permission_repair: false,
            };
            check_stop(stopping)?;
            // A skipped engine deliberately rolls back its own journal and
            // setup continues with other parts. Keep the shared index separate.
            if component == Component::Synapse
                && installs_program
                && std::mem::take(&mut pending_index)
            {
                self.publish_observed_index()?;
            }
            self.inventory.start_transaction()?;
            let index_was_pending = pending_index;
            // Vault credential initialization is idempotent vault-owned data.
            // A fresh vault must initialize before it can start; the journal
            // never stores a key or rolls back successfully created vault data.
            let applied = (|| {
                if std::mem::take(&mut pending_index) {
                    self.publish_observed_index()?;
                }
                if let Some(proxy) = &proxy {
                    proxy.write(&mut self.inventory)?;
                }
                if uninstall {
                    self.stop_before_uninstall()?;
                    if super::super::install_lock::InstallHold::is_held(self.inventory.manifest()) {
                        super::super::index_publication::unpublish(&mut self.inventory)?;
                    }
                    super::super::synapse::forget_unsupported(&mut self.inventory);
                }
                // The probe runs with the signed worker binaries beside the engine,
                // but before setup writes any Synapse settings or starts it.
                let remaining;
                let plan_to_apply = if matches!(
                    subplan.operations.first(),
                    Some(SetupOperation::InstallComponent {
                        component: Component::Synapse
                    })
                ) {
                    self.apply(&subplan.operations[0])?;
                    check_stop(stopping)?;
                    let check = super::super::synapse::check_backend(&self.paths.binary_home);
                    self.component_steps
                        .entry(component)
                        .or_default()
                        .synapse_backend = Some(check.clone());
                    if let Some(reason) = check.skip_reason().map(str::to_owned) {
                        return Ok(Some((check, reason)));
                    }
                    super::super::synapse::forget_unsupported(&mut self.inventory);
                    remaining = SetupPlan {
                        operations: subplan.operations[1..].to_vec(),
                        ..subplan.clone()
                    };
                    &remaining
                } else {
                    &subplan
                };
                let mut executor = StoppableExecutor {
                    backend: self,
                    stopping,
                };
                execute_setup_with_prepare(
                    plan_to_apply,
                    ExecutionMode::Apply,
                    &mut executor,
                    false,
                )?;
                check_stop(stopping)?;
                if !checks_early_grants {
                    self.verify_transaction(
                        component,
                        uninstall,
                        plan.validation.contains(&component),
                        fusiform_is_starting,
                    )?;
                }
                check_stop(stopping)?;
                Ok::<_, String>(None)
            })();
            let mut recovery = SystemRecovery {
                module_control: self.module_control.clone(),
                lifecycle: Default::default(),
                executable: &self.executable,
                connection: None,
                platform: self.platform,
                paths: &self.paths.runtime_paths,
                runner: &mut self.runner,
            };
            if let Ok(Some((check, reason))) = &applied {
                super::super::presentation::log(format!("Local AI Engine: {reason}"));
                self.inventory
                    .undo_transaction(&mut recovery)
                    .inspect_err(|error| {
                        super::super::presentation::log(format!(
                            "Local AI Engine rollback failed: {error}"
                        ));
                    })?;
                super::super::presentation::log("Local AI Engine: rolled back staged files");
                self.remember_skipped_synapse(check)?;
                self.active_part = None;
                check_stop(stopping)?;
                super::super::presentation::skipped(component, reason.as_str());
                continue;
            }
            if let Err(error) = applied {
                if let Err(undo) = self.inventory.undo_transaction(&mut recovery) {
                    return Err(format!("{error}; install recovery stopped: {undo}"));
                }
                let can_continue =
                    !uninstall && !stopping() && !failure::stops_setup(component, &error);
                if can_continue || choice.is_some() {
                    self.retire_rolled_back_module(component)
                        .map_err(|undo| format!("{error}; install recovery stopped: {undo}"))?;
                }
                let steps = self.component_steps.entry(component).or_default();
                if let Some(directory) = steps.failed_bootstrap_directory.take() {
                    crate::cli_output::println!("{}", directory.rollback()?);
                }
                if can_continue {
                    pending_index = index_was_pending;
                    self.note_failed_install(component, &error);
                    continue;
                }
                if std::mem::take(&mut steps.module_step_failed) {
                    return Err(super::module_steps::refusal_remedy(plan, component, &error));
                }
                return Err(error);
            }
            self.inventory.commit_transaction(&mut recovery)?;
            if let Some(proxy) = proxy.take() {
                proxy.announce(ran_before);
            }
            if checks_early_grants {
                self.active_part = None;
                if plan.validation.contains(&component) {
                    unchanged.push(component);
                }
                continue;
            }
            let kept = self.finish_part(component, &subplan.operations);
            if let Some(choice) = choice.as_mut().filter(|_| kept && installs_program) {
                choice.installed.insert(component);
            }
        }
        check_stop(stopping)?;
        // A release list for an install that was entirely taken back should
        // not become the service's current list. Shared work may still need it.
        if pending_index
            && (monitor.is_some()
                || local_mcp
                || !self
                    .component_steps
                    .values()
                    .any(|steps| steps.install_failed))
        {
            self.publish_observed_index()?;
        }
        // No part was changed after all, so no transaction has saved the proxy yet.
        if let Some(proxy) = proxy {
            self.save_proxy_alone(proxy)?;
        }
        if let Some(target) = monitor {
            check_monitor_ownership(&self.inventory, target)?;
            #[cfg(feature = "test-support")]
            super::super::install_journal::crash_hook("before-bus-monitoring");
            self.monitor_nats_after_commit(target, &mut bus_monitoring::CkBusCommand)?;
        }
        unchanged.sort_unstable();
        self.finish_unchanged_parts(unchanged)?;
        if local_mcp {
            check_stop(stopping)?;
            self.install_local_mcp();
        }
        if publication
            && super::super::install_lock::InstallHold::is_held(self.inventory.manifest())
        {
            super::super::index_publication::prune(self.inventory.manifest());
        }
        if uninstall && super::super::install_lock::InstallHold::is_held(self.inventory.manifest())
        {
            super::super::index_publication::remove_after_uninstall(self.inventory.manifest())?;
            self.forget_waiting_app();
        }
        Ok(())
    }

    /// The same work while settings protection is on, with what belongs around
    /// it in either case.
    fn execute_with_approval(
        &mut self,
        plan: &SetupPlan,
        work: approved::Work,
        removal_notes: &mut Vec<String>,
        vault_ready: &mut dyn FnMut() -> Result<(), String>,
        choice: Option<&mut ChoiceApply<'_>>,
    ) -> Result<(), String> {
        let unchanged = plan
            .validation
            .iter()
            .copied()
            .filter(|component| !work.groups.contains_key(component))
            .collect();
        self.execute_approved(plan, work, unchanged, removal_notes, vault_ready, choice)?;
        if super::super::install_lock::InstallHold::is_held(self.inventory.manifest()) {
            super::super::index_publication::prune(self.inventory.manifest());
        }
        Ok(())
    }

    /// Say how a part ended whose transaction has committed. Returns whether it
    /// is installed.
    pub(super) fn finish_part(
        &mut self,
        component: Component,
        operations: &[SetupOperation],
    ) -> bool {
        if let Some((sentence, cause)) = self.app_needs_newer_system.take() {
            // Continue checks the app that the list names, and that one
            // isn't here.
            super::super::first_app::discard(&self.paths.data_dir);
            self.active_part = None;
            super::super::presentation::app_needs_newer_system(sentence, cause);
            return false;
        }
        self.keep_first_app();
        if component == Component::AlfonsoDesktop && self.finish_continued_app() {
            if self.continues_first_install {
                super::super::presentation::done(component, "not changed");
            } else {
                super::super::presentation::failed(
                    component,
                    "Close Alfonso, then run ck setup alfonso-desktop again.",
                );
                self.unfinished = true;
            }
            self.active_part = None;
            return self.continues_first_install;
        } else if self
            .component_steps
            .get(&component)
            .is_some_and(|steps| steps.app_kept)
        {
            self.complete_unchanged_part(component);
        } else {
            // Uninstalling is one step for all parts, and each has a row of its own.
            for operation in operations {
                if let SetupOperation::RemoveManagedComponent { component: removed } = operation {
                    if *removed != component {
                        self.complete_part(*removed, operations);
                    }
                }
            }
            self.complete_part(component, operations);
        }
        true
    }

    fn check_unchanged(&mut self, unchanged: &[Component]) -> Result<(), String> {
        if !unchanged.is_empty() {
            self.active_part = Some(Component::Core);
            let mut validator = CkValidator {
                executable: &self.executable,
                connection: None,
            };
            validation::check_service(&mut validator)?;
            for &component in unchanged {
                self.active_part = Some(component);
                let problem = validation::part_health(&mut validator, component, false, None)?;
                self.component_steps
                    .entry(component)
                    .or_default()
                    .health_problem = problem;
            }
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn check_existing_parts(&mut self, plan: &SetupPlan) -> Result<(), String> {
        self.check_unchanged(&plan.validation).inspect_err(|error| {
            if let Some(component) = self.active_part.take() {
                super::super::presentation::failed(component, error);
            }
        })
    }

    pub(super) fn finish_unchanged_parts(
        &mut self,
        unchanged: Vec<Component>,
    ) -> Result<(), String> {
        for &component in &unchanged {
            super::super::presentation::working(component, "checking");
        }
        self.check_unchanged(&unchanged)?;
        for component in unchanged {
            self.complete_unchanged_part(component);
        }
        Ok(())
    }

    /// Keep the download of an app that a first install just placed, for the
    /// check before the person opens it. The app is installed either way, so a
    /// failure only goes to the log.
    fn keep_first_app(&mut self) {
        let Some(placed) = self.placed_app.take() else {
            return;
        };
        let mut run = || -> Result<(), String> {
            let app = super::super::first_app::installed_app(self.artifacts.loaded_index()?)?;
            self.installed_app = Some(app.clone());
            // A continued first install can still have an older download.
            super::super::first_app::discard(&self.paths.data_dir);
            let target = self.artifacts.target();
            self.keep_download(|inventory| {
                super::super::first_app::keep(inventory, &placed, &app, target)
            })
        };
        if let Err(error) = run() {
            super::super::presentation::log(format!("could not keep the app download: {error}"));
        }
    }

    /// Keep a download in an install transaction of its own.
    fn keep_download(
        &mut self,
        keep: impl FnOnce(&mut Inventory) -> Result<(), String>,
    ) -> Result<(), String> {
        self.inventory.start_transaction()?;
        let kept = keep(&mut self.inventory);
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: Default::default(),
            executable: &self.executable,
            connection: None,
            platform: self.platform,
            paths: &self.paths.runtime_paths,
            runner: &mut self.runner,
        };
        match kept {
            Ok(()) => self.inventory.commit_transaction(&mut recovery),
            Err(error) => {
                self.inventory.undo_transaction(&mut recovery)?;
                Err(error)
            }
        }
    }

    /// In a continued first install, bring the version that waits for the app
    /// to be closed in line with what happened to the app. Returns whether the
    /// app was left as it is.
    fn finish_continued_app(&mut self) -> bool {
        use super::super::{first_app, presentation, waiting_app};

        let Some((download, why)) = self.left_app.take() else {
            if self.continues_first_install {
                waiting_app::forget_overtaken(&self.paths.data_dir);
            }
            return false;
        };
        // Continue checks the app that the list names, and that isn't this one.
        first_app::discard(&self.paths.data_dir);
        let mut run = || -> Result<String, String> {
            let index = self.artifacts.loaded_index()?.clone();
            let version = super::super::desktop::version(&index)?.to_owned();
            if let Some(download) = &download {
                let target = self.artifacts.target();
                self.keep_download(|inventory| {
                    waiting_app::keep(
                        inventory,
                        &download.archive,
                        waiting_app::Download {
                            version: &version,
                            archive_sha256: &download.archive_sha256,
                            index: &index,
                            target,
                        },
                    )
                })?;
                waiting_app::kept(&self.paths.data_dir);
            }
            Ok(version)
        };
        let version = run().inspect_err(|error| {
            presentation::log(format!(
                "could not keep the new version of the app: {error}"
            ));
        });
        presentation::summary_note(waiting_app::left_alone(
            version.as_deref().unwrap_or_default(),
            why,
            version.is_ok(),
        ));
        true
    }

    /// A removed app needs no new version.
    fn forget_waiting_app(&self) {
        if let Some(root) = self.inventory.manifest().parent() {
            super::super::waiting_app::forget(root);
        }
    }

    pub(super) fn publish_observed_index(&mut self) -> Result<(), String> {
        if let Some(index) = self.artifacts.observed_index() {
            super::super::index_publication::publish(&mut self.inventory, index)?;
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn finish_unchanged_install(&mut self, uninstall: bool) -> Result<(), String> {
        if uninstall {
            super::super::index_publication::uninstall_remaining_index(&mut self.inventory)?;
            super::super::synapse::forget_unsupported_on_disk(&mut self.inventory)?;
            self.forget_waiting_app();
            self.finish_download_cache(true);
            return Ok(());
        }
        self.confirm_live_setup_start()?;
        self.publish_observed_index()?;
        if let Some(proxy) = self.plan_proxy_setting() {
            self.save_proxy_alone(proxy)?;
        }
        super::super::index_publication::prune(self.inventory.manifest());
        super::super::menu_lifecycle::setup(&self.paths.binary_home, &self.inventory);
        self.finish_download_cache(false);
        Ok(())
    }

    pub(super) fn confirm_live_setup_start(&mut self) -> Result<(), String> {
        if !self.runtime_status.live {
            return Ok(());
        }
        #[cfg(feature = "test-support")]
        if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            return Ok(());
        }
        let paths = &self.paths.runtime_paths;
        let status = runtime::observe(self.platform, &mut self.runner)?;
        if !status.live {
            return Err(
                "The CortexKit service stopped during setup; run ck setup again to start it."
                    .into(),
            );
        }
        runtime::enable_for_setup(self.platform, paths, &mut self.runner)?;
        clear_stopped_marker(&self.paths.data_dir)
    }

    pub(super) fn prefetch_install_transactions(
        &mut self,
        groups: &mut BTreeMap<Component, Vec<SetupOperation>>,
        stopping: &dyn Fn() -> bool,
        mode: components::PrefetchInstall,
    ) -> Result<bool, String> {
        let components = Component::ALL.into_iter().filter(|component| {
            groups.get(component).is_some_and(|operations| {
                operations
                    .iter()
                    .any(|op| matches!(op, SetupOperation::InstallComponent { .. }))
            })
        });
        let downloaded_ahead = self.artifacts.prefetch_install(
            components,
            &self.paths.binary_home,
            &self.inventory,
            stopping,
            |component| {
                self.active_part = Some(component);
                super::super::presentation::working(component, "downloading");
            },
            mode,
        )?;
        self.active_part = None;
        check_stop(stopping)?;
        let Some(failures) = downloaded_ahead else {
            return Ok(false);
        };
        for (component, error) in failures {
            groups.remove(&component);
            self.note_failed_install(component, &error);
        }
        Ok(true)
    }

    fn execute_component_removals(
        &mut self,
        removals: &BTreeSet<Component>,
        stop_timeout: std::time::Duration,
        notes: &mut Vec<String>,
        stopping: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        check_stop(stopping)?;
        self.active_part = removals.first().copied();
        self.inventory
            .start_transaction_with_kind(JournalKind::Removal)?;
        let applied = (|| {
            for &component in removals {
                check_stop(stopping)?;
                self.active_part = Some(component);
                super::super::presentation::working(component, "stopping");
                self.stop_removed_module(component, stop_timeout)?;
                if component == Component::Plexus {
                    self.stop_removed_local_mcp(stop_timeout)?;
                }
                check_stop(stopping)?;
                super::super::presentation::working(component, "removing program files");
                let change = config::plan_component_removal(
                    &self.paths.config_path,
                    component,
                    &self.paths.binary_home,
                    self.paths.claustrum_key_path.as_deref(),
                )?;
                config::apply_recorded(&change, &mut self.inventory)?;
                self.remove_component_binaries(component)?;
            }
            check_stop(stopping)?;
            self.apply_rescan()?;
            #[cfg(feature = "test-support")]
            crate::setup::install_journal::crash_hook("removal-rescanned");
            check_stop(stopping)
        })();
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: Default::default(),
            executable: &self.executable,
            connection: None,
            platform: self.platform,
            paths: &self.paths.runtime_paths,
            runner: &mut self.runner,
        };
        if let Err(error) = applied {
            if let Err(undo) = self.inventory.undo_transaction(&mut recovery) {
                return Err(format!("{error}; install recovery stopped: {undo}"));
            }
            return Err(error);
        }
        self.inventory
            .commit_transaction(&mut recovery)
            .map_err(|error| format!("{error}; rerun `ck setup` to finish or undo the removal"))?;
        self.note_removals(removals, notes);
        Ok(())
    }

    pub(super) fn note_removals(
        &mut self,
        removals: &BTreeSet<Component>,
        notes: &mut Vec<String>,
    ) {
        for &component in removals {
            self.complete_part(component, &[SetupOperation::RemoveComponent { component }]);
            let name = super::super::presentation::part_name(component);
            notes.push(format!(
                "Data and settings for {name} stay on this computer; adding it back picks them up."
            ));
            notes.extend(uninstall::component_retention_notes(
                component,
                self.platform,
                &self.paths.binary_home,
                &self.paths.data_dir,
                &self.inventory,
            ));
        }
    }

    pub(super) fn observe_local_mcp(
        &self,
        index: &super::super::release_index::ReleaseIndex,
        observed: &mut SetupObserved,
    ) {
        use super::super::local_mcp;

        let PlatformObservation::Supported(target) = observed.platform else {
            return;
        };
        let home = &self.paths.binary_home;
        for path in local_mcp::unowned(home, target, &self.inventory) {
            // Without versions the plan always refuses. A file setup didn't
            // install is never run or taken over here.
            observed
                .unowned_binaries
                .entry(Component::Plexus)
                .or_default()
                .push(crate::setup::model::UnownedBinary {
                    path,
                    version: None,
                    release_version: None,
                });
        }
        // Settings or files that can't be read are refused by the checks of
        // Service Connections itself, so there is nothing to add here.
        observed.local_mcp = local_mcp::status(
            index,
            target,
            home,
            &self.paths.config_path,
            &self.inventory,
        )
        .unwrap_or_default();
    }

    /// Service Connections is installed and healthy by now. If this step fails,
    /// only its own changes are undone and setup still succeeds.
    pub(super) fn install_local_mcp(&mut self) {
        use super::super::{local_mcp, presentation};

        let mut install = || {
            self.publish_observed_index()?;
            let target = self.artifacts.target();
            let index = self.artifacts.loaded_index()?.clone();
            let mut recovery = SystemRecovery {
                module_control: self.module_control.clone(),
                lifecycle: Default::default(),
                executable: &self.executable,
                connection: None,
                platform: self.platform,
                paths: &self.paths.runtime_paths,
                runner: &mut self.runner,
            };
            local_mcp::apply(
                &local_mcp::Install {
                    index: &index,
                    target,
                    binary_home: &self.paths.binary_home,
                    config_path: &self.paths.config_path,
                    health_deadline: local_mcp::HEALTH_DEADLINE,
                },
                &mut self.inventory,
                &mut recovery,
            )
        };
        match install() {
            Ok(true) => {
                crate::cli_output::println!("  installed the programs for local MCP servers")
            }
            Ok(false) => presentation::emit_with_stream(
                presentation::SetupEvent::Notice {
                    line: local_mcp::OWN_ENTRY_NOTE.into(),
                },
                presentation::SetupEvent::Notice {
                    line: "Local MCP servers: your existing adapter was left unchanged.".into(),
                },
            ),
            Err(reason) => self.local_mcp_failed(&reason),
        }
    }

    pub(super) fn local_mcp_failed(&mut self, reason: &str) {
        use super::super::{local_mcp, presentation};

        self.unfinished = true;
        presentation::emit_with_stream(
            presentation::SetupEvent::Notice {
                line: local_mcp::failure_note(reason),
            },
            presentation::SetupEvent::Notice {
                line: "Local MCP servers couldn't be added. See the log, then try again.".into(),
            },
        );
    }

    fn stop_removed_module(
        &mut self,
        component: Component,
        timeout: std::time::Duration,
    ) -> Result<(), String> {
        let module = component
            .module_id()
            .ok_or("removal target is not a module")?;
        let binary =
            components::module_program(component).ok_or("removal target has no module program")?;
        let image = components::desired_binary_path(&self.paths.binary_home, binary);
        self.stop_for_removal(module, &image, timeout)
    }

    /// Stop the adapter for local MCP servers before its files go away. An
    /// adapter of the person's own keeps running.
    fn stop_removed_local_mcp(&mut self, timeout: std::time::Duration) -> Result<(), String> {
        use super::super::local_mcp;

        let image = components::desired_binary_path(&self.paths.binary_home, local_mcp::ADAPTER);
        if !owns_binary(&self.inventory, &image)
            || !local_mcp::runs_our_adapter(&self.paths.config_path, &self.paths.binary_home)?
        {
            return Ok(());
        }
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: Default::default(),
            executable: &self.executable,
            connection: None,
            platform: self.platform,
            paths: &self.paths.runtime_paths,
            runner: &mut self.runner,
        };
        if !activation::Control::module_supervised(
            &mut recovery.control(&image, None),
            local_mcp::MODULE,
        )? {
            return Ok(());
        }
        self.stop_for_removal(local_mcp::MODULE, &image, timeout)
    }

    fn stop_for_removal(
        &mut self,
        module: &str,
        image: &Path,
        timeout: std::time::Duration,
    ) -> Result<(), String> {
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: Default::default(),
            executable: &self.executable,
            connection: None,
            platform: self.platform,
            paths: &self.paths.runtime_paths,
            runner: &mut self.runner,
        };
        let mut control = recovery.control(image, None);
        let journal = self
            .inventory
            .transaction()
            .expect("open removal transaction")
            .journal();
        let step = activation::prepare(journal, image, Some(module), None, &mut control)?;
        super::super::upgrade::stop_module_and_wait(&mut control, module, timeout)?;
        journal.done(step)
    }

    pub(super) fn remove_component_binaries(&mut self, component: Component) -> Result<(), String> {
        if component == Component::AlfonsoDesktop {
            return super::super::uninstall::remove_desktop(
                &mut self.inventory,
                &mut self.runner,
                &mut Default::default(),
            );
        }
        for path in
            components::removal_binary_paths(component, &self.paths.binary_home, &self.inventory)?
        {
            debug_assert!(super::super::daemon_bundle::containing_bundle(&path).is_none());
            let owned =
                components::OWNED_BINARY_KINDS.map(|kind| self.inventory.owns_path(kind, &path));
            if owned.iter().any(|&owned| owned) {
                let transaction = self
                    .inventory
                    .transaction()
                    .expect("open removal transaction");
                #[cfg(unix)]
                let app = crate::setup::install_journal::program::remove(
                    transaction.journal(),
                    &path,
                    &mut self.runner,
                )?;
                #[cfg(not(unix))]
                let app = false;
                if !app {
                    transaction.remove(&path)?;
                }
                #[cfg(feature = "test-support")]
                crate::setup::install_journal::crash_hook("removal-file-removed");
                super::super::release_notices::remove_for_program(
                    &mut self.inventory,
                    component,
                    &path,
                )?;
                for (kind, owned) in components::OWNED_BINARY_KINDS.into_iter().zip(owned) {
                    if owned {
                        self.inventory.remove_owned_path(kind, &path);
                    }
                }
            }
        }
        Ok(())
    }

    fn retire_rolled_back_module(&mut self, component: Component) -> Result<(), String> {
        let attempted_new_module_rescan = self
            .component_steps
            .get(&component)
            .is_some_and(|steps| steps.added_module && steps.rescan_activation.is_some());
        // The journal stops a staged module and restores its configuration. The
        // daemon still needs to retire any entry the install's rescan registered.
        if attempted_new_module_rescan && self.preview_removal_rescan(&[component].into())? {
            self.apply_rescan()?;
        }
        Ok(())
    }

    pub(super) fn apply_message_plane_step(
        &mut self,
        operation: &SetupOperation,
        stopping: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if !matches!(operation, SetupOperation::ConfigureMessageHub) {
            return self.apply(operation);
        }
        // The idle hub entry is a setup-owned edit. The bus manages its own
        // journal and activation, so commit this edit before starting the bus.
        self.inventory.start_transaction()?;
        if let Err(error) = self.apply(operation).and_then(|()| check_stop(stopping)) {
            self.inventory
                .undo_transaction(&mut FileRecovery)
                .map_err(|undo| format!("{error}; install recovery stopped: {undo}"))?;
            return Err(error);
        }
        self.inventory.commit_transaction(&mut FileRecovery)
    }

    pub(super) fn monitor_nats_after_commit(
        &mut self,
        target: &bus_monitoring::BusTarget,
        tool: &mut impl bus_monitoring::ConfTool,
    ) -> Result<(), String> {
        // ck-bus owns the listener file. Its idempotent edit runs after setup
        // commits; setup journals only its own health entry.
        let report = bus_monitoring::apply_listener(target, tool)?;
        self.inventory.start_transaction()?;
        let result =
            bus_monitoring::apply_health(&self.paths.config_path, target, report, |change| {
                config::apply_recorded(change, &mut self.inventory)
            });
        let mut recovery = super::super::install_journal::bootstrap::FileRecovery;
        match result {
            Ok(lines) => {
                self.inventory.commit_transaction(&mut recovery)?;
                for line in lines {
                    crate::cli_output::println!("  {line}");
                }
                Ok(())
            }
            Err(error) => {
                self.inventory
                    .undo_transaction(&mut recovery)
                    .map_err(|undo| format!("{error}; install recovery stopped: {undo}"))?;
                Err(error)
            }
        }
    }

    fn stop_before_uninstall(&mut self) -> Result<(), String> {
        let paths = &self.paths.runtime_paths;
        if !self
            .inventory
            .owns_path("runtime-registration", &paths.definition)
        {
            return Ok(());
        }
        let target = &paths.daemon;
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: Default::default(),
            executable: &self.executable,
            connection: None,
            platform: self.platform,
            paths,
            runner: &mut self.runner,
        };
        let mut control = recovery.control(target, None);
        let previous = activation::capture(&mut control, None)?;
        if previous.live.is_none() {
            return Ok(());
        }
        let transaction = self
            .inventory
            .transaction()
            .ok_or("uninstall has no install transaction")?;
        let index =
            activation::prepare_with_before(transaction.journal(), target, None, previous, None)?;
        let step = transaction.journal().step(index);
        activation::replay(step, &mut control)?;
        activation::wait_verified(step, &mut control)?;
        transaction.journal().done(index)
    }

    pub(super) fn verify_transaction(
        &mut self,
        component: Component,
        uninstall: bool,
        validate_health: bool,
        fusiform_is_starting: bool,
    ) -> Result<(), String> {
        if uninstall {
            return Ok(());
        }
        let mut validator = CkValidator {
            executable: &self.executable,
            connection: None,
        };
        if validate_health {
            validation::check_service(&mut validator)
                .map_err(|error| format!("ck daemon triage: {error}"))?;
            let steps = self.component_steps.entry(component).or_default();
            if steps.health_problem.is_none() {
                steps.health_problem = validation::part_health(
                    &mut validator,
                    component,
                    fusiform_is_starting,
                    steps.start_observed_at,
                )?;
            }
        }
        #[cfg(target_os = "macos")]
        if component == Component::Core && self.paths.runtime_paths.daemon.is_file() {
            let flat = self.paths.binary_home.join("ck-subc");
            for kind in components::OWNED_BINARY_KINDS {
                if let Some(row) = self.inventory.entry_for_path(kind, &flat) {
                    if let Some(digest) = files::digest(&flat)? {
                        if row.get("sha256").and_then(Value::as_str) != Some(&digest) {
                            return Err(format!(
                                "refusal: legacy daemon {} differs from the inventory",
                                flat.display()
                            ));
                        }
                        self.inventory
                            .transaction()
                            .expect("setup transaction")
                            .remove(&flat)?;
                    }
                    self.inventory.remove_owned_path(kind, &flat);
                }
            }
        }
        if let Some(migration) = self
            .component_steps
            .entry(component)
            .or_default()
            .nats_migration
            .as_mut()
        {
            migration.verify(
                &self.executable,
                &mut self.runner,
                super::super::upgrade_executor::RESTART_COMPLETION_TIMEOUT,
            )?;
            migration.complete(&mut self.inventory)?;
        }
        Ok(())
    }

    pub(super) fn write_runtime_transaction(
        &mut self,
        replace_definition: bool,
    ) -> Result<(), String> {
        #[cfg(feature = "test-support")]
        if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            if replace_definition {
                let paths = &self.paths.runtime_paths;
                let desired = runtime::desired_definition_checked(self.platform, paths)?;
                self.inventory
                    .transaction()
                    .expect("runtime transaction")
                    .write(&paths.definition, desired.as_bytes(), 0o644)?;
                self.inventory.record(
                    "runtime-definition",
                    &paths.definition,
                    Map::from_iter([(
                        "definition_semantics".into(),
                        Value::String(super::super::definition::canonical(
                            self.platform,
                            &desired,
                        )?),
                    )]),
                );
                self.inventory.record(
                    "runtime-registration",
                    &paths.definition,
                    Map::from_iter([(
                        "identifier".into(),
                        Value::String(self.platform.identifier().into()),
                    )]),
                );
            }
            return Ok(());
        }
        let paths = &self.paths.runtime_paths;
        let target = &paths.daemon;
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: Default::default(),
            executable: &self.executable,
            connection: None,
            platform: self.platform,
            paths,
            runner: &mut self.runner,
        };
        let transaction = self
            .inventory
            .transaction()
            .ok_or("runtime change has no install transaction")?;
        let build = activation::installed_daemon_build(target)?;
        let index = activation::prepare(
            transaction.journal(),
            target,
            None,
            Some(build),
            &mut recovery.control(target, None),
        )?;
        super::super::presentation::working(
            self.active_part.unwrap_or(Component::Core),
            if self.runtime_status.live {
                "restarting the service"
            } else {
                "starting"
            },
        );
        let started_after = std::time::SystemTime::now();
        if let Err(error) = launch_runtime_for_setup(
            &mut recovery,
            &mut self.inventory,
            index,
            replace_definition,
            &self.paths.data_dir,
        ) {
            // systemd refuses a second start right after the service failed.
            let mut control = recovery.control(target, None);
            control.started_after = started_after;
            return Err(activation::Control::explain_failed_start(
                &mut control,
                error,
            ));
        }
        let transaction = self
            .inventory
            .transaction()
            .expect("transaction still open after registration");
        let step = transaction.journal().step(index);
        let mut control = recovery.control(target, None);
        control.started_after = started_after;
        activation::wait_verified(step, &mut control)?;
        transaction.journal().done(index)?;
        if let Some(module_control) = &self.module_control {
            module_control.authorize_after_first_start()?;
        }
        Ok(())
    }

    pub(super) fn rescan_transactional_component(
        &mut self,
        component: Component,
    ) -> Result<(), String> {
        #[cfg(feature = "test-support")]
        if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            return Ok(());
        }
        if let Some(module) = component.module_id() {
            if self
                .component_steps
                .get(&component)
                .is_some_and(|steps| steps.added_module && steps.rescan_activation.is_none())
            {
                let target = self.module_target(component, module)?;
                let build = module_image_build(&target)?;
                let transaction = self
                    .inventory
                    .transaction()
                    .ok_or("new module rescan has no install transaction")?;
                // A rescan can start the module before it returns, even if it
                // reports an error. Record the state before setup added it so
                // rollback stops it and does not try to bring it back.
                let index = activation::prepare_with_before(
                    transaction.journal(),
                    &target,
                    Some(module),
                    activation::Prior::unconfigured_module(),
                    Some(build),
                )?;
                self.component_steps
                    .entry(component)
                    .or_default()
                    .rescan_activation = Some(index);
            }
        }
        self.apply_rescan()
    }

    pub(super) fn enable_transactional_module(
        &mut self,
        component: Component,
    ) -> Result<(), String> {
        #[cfg(feature = "test-support")]
        if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            return Ok(());
        }
        let module = component
            .module_id()
            .expect("only modules are enabled by setup");
        super::super::presentation::working(component, "starting");
        let target = self.module_target(component, module)?;
        let paths = &self.paths.runtime_paths;
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: Default::default(),
            executable: &self.executable,
            connection: None,
            platform: self.platform,
            paths,
            runner: &mut self.runner,
        };
        let mut control = recovery.control(&target, None);
        let transaction = self
            .inventory
            .transaction()
            .ok_or("module start has no install transaction")?;
        let journal = transaction.journal();
        let steps = self.component_steps.entry(component).or_default();
        let rescan_activation = steps.rescan_activation;
        let index = if let Some(index) = rescan_activation {
            index
        } else {
            let build = module_image_build(&target)?;
            let prior = activation::capture(&mut control, Some(module))?;
            if prior.live.as_ref().is_some_and(|live| live.build == build) {
                return Ok(());
            }
            activation::prepare_with_before(journal, &target, Some(module), prior, Some(build))?
        };
        let step = journal.step(index);
        let needs_request = rescan_activation.is_none() || !activation::verify(step, &mut control)?;
        check_module_start(
            component,
            step,
            steps,
            needs_request,
            &mut control,
            &mut CkValidator {
                executable: &self.executable,
                connection: None,
            },
        )?;
        let reported_build = if steps.health_problem.is_none() {
            control.reported_module_build(module)
        } else {
            None
        };
        journal.done_with_build(index, reported_build)
    }

    pub(super) fn module_target(
        &self,
        component: Component,
        module: &str,
    ) -> Result<PathBuf, String> {
        components::component_binary_paths(component, &self.paths.binary_home, &self.inventory)
            .into_iter()
            .next()
            .ok_or_else(|| format!("no installed program for {module}"))
    }
}

/// A start request can succeed even when the new program ends before it can
/// identify itself. Only a signed installation from this run can stay without
/// the usual live proof, and a conflicting process can never supply that proof.
pub(super) fn check_module_start(
    component: Component,
    step: &Step,
    steps: &mut ComponentSteps,
    needs_request: bool,
    control: &mut activation::system::SystemControl<'_, impl CommandRunner>,
    validator: &mut impl Validator,
) -> Result<(), String> {
    if programs_that_may_stay_down(component, steps).is_none() {
        if needs_request {
            activation::replay(step, control)?;
        }
        return activation::wait_verified(step, control);
    }
    let started = validator.now();
    steps.start_observed_at = Some(started);
    let requested = if needs_request {
        activation::request_activation(step, control)
    } else {
        Ok(true)
    };
    if requested == Ok(false) {
        return Ok(());
    }
    let refused = requested.err();
    wait_for_optional_start(component, steps, started, refused, validator, || {
        control.observe_setup_start(step)
    })
}

/// The programs this run installed, if CortexKit works without this part.
fn programs_that_may_stay_down(
    component: Component,
    steps: &ComponentSteps,
) -> Option<&components::InstalledPrograms> {
    steps
        .installed_programs
        .as_ref()
        .filter(|_| !super::super::conversion::REQUIRED_COMPONENTS.contains(&component))
}

/// `refused` is why the start request failed. The service starts a program that ends again
/// and again by itself, so its process can change just before the request, which is refused
/// then. What the program does next still tells whether the part works.
fn wait_for_optional_start(
    component: Component,
    steps: &mut ComponentSteps,
    started: std::time::Instant,
    refused: Option<String>,
    validator: &mut impl Validator,
    mut observe: impl FnMut() -> Result<activation::SetupStart, String>,
) -> Result<(), String> {
    use super::super::comeback::Verdict;

    let module = component.module_id().expect("only modules are started");
    let deadline = started + validation::MODULE_SETTLE_DEADLINE;
    let mut comeback = validation::comeback();
    // Once another process answered for this part, only the expected program counts.
    let mut conflict = None;
    loop {
        let status = validation::module_status(validator, module);
        let observation = match observe() {
            Ok(activation::SetupStart::Verified) => return Ok(()),
            Ok(activation::SetupStart::Conflict(error)) => {
                conflict = Some(error);
                Ok(false)
            }
            Ok(activation::SetupStart::Absent) => Ok(true),
            Err(error) => Err(error),
        };
        let now = validator.now();
        let verdict = comeback.look(status.as_ref(), now);
        let down = Some(Verdict::Down {
            process_runs: false,
        });
        if conflict.is_none()
            && matches!(observation, Ok(true))
            && (verdict == down || now >= deadline && comeback.at_deadline() == down)
        {
            programs_that_may_stay_down(component, steps)
                .ok_or("a part that CortexKit needs must start")?
                .check_on_disk()?;
            steps.health_problem = Some(validation::HealthProblem::down(status.as_ref()));
            return Ok(());
        }
        if now >= deadline {
            return Err(refused
                .or(conflict)
                .or_else(|| observation.err())
                .unwrap_or_else(|| {
                    format!(
                        "{} did not start with the expected program and process identity.",
                        super::super::presentation::part_plain_name(component)
                    )
                }));
        }
        validator.settle_pause(
            std::time::Duration::from_millis(500).min(deadline.saturating_duration_since(now)),
        );
    }
}

fn launch_runtime_for_setup<R: CommandRunner>(
    recovery: &mut SystemRecovery<'_, R>,
    inventory: &mut Inventory,
    index: usize,
    replace_definition: bool,
    root: &Path,
) -> Result<(), String> {
    let platform = recovery.platform;
    let paths = recovery.paths;
    let observed = runtime::observe(platform, recovery.runner)?;
    if replace_definition {
        recovery.service().install_for_setup(inventory)?;
    } else {
        runtime::enable_for_setup(platform, paths, recovery.runner)?;
    }
    // On macOS, bootstrap loads the definition and accepts the launch. A
    // second start request could race the daemon's startup.
    if !(replace_definition && platform == RuntimePlatform::Macos) {
        let transaction = inventory.transaction().expect("runtime change transaction");
        let step = transaction.journal().step(index);
        let mut control = recovery.control(&paths.daemon, None);
        if !activation::verify(step, &mut control).unwrap_or(false) {
            if observed.live || observed.registered && !replace_definition {
                activation::Control::restart(&mut control, None)?;
            } else {
                activation::Control::start(&mut control, None)?;
            }
        }
    }
    clear_stopped_marker(root)
}

fn clear_stopped_marker(root: &Path) -> Result<(), String> {
    let marker = root.join(crate::stack::STOPPED_MARKER);
    match std::fs::remove_file(&marker) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not remove {}: {error}", marker.display())),
    }
}

pub(super) fn module_image_build(target: &Path) -> Result<Build, String> {
    Ok(Build::Image {
        sha256: files::program_digest(target)?
            .ok_or_else(|| format!("module executable {} is missing", target.display()))?,
    })
}

fn matches_confirmed_setup(
    prior: &SetupObserved,
    current: &SetupObserved,
    proposed: &SetupPlan,
    plan: &SetupPlan,
) -> bool {
    stable_observation(prior.clone()) == stable_observation(current.clone())
        && proposed.is_authorized() == plan.is_authorized()
        && proposed.operations == plan.operations
        && proposed.permission_repair == plan.permission_repair
}

fn stable_observation(mut observed: SetupObserved) -> SetupObserved {
    // Row metadata supplements the display; it is not an input to the plan.
    observed.release_versions.clear();
    observed.installed_versions.clear();
    // The choice to treat a release as unavailable matters; the wording of a
    // network failure does not change which targets the user approved.
    for release in observed.releases.values_mut() {
        if let ReleaseAvailability::Unresolvable { reason } = release {
            reason.clear();
        }
    }
    if let bus_monitoring::BusMonitoring::Skipped { reason } = &mut observed.bus_monitoring {
        reason.clear();
    }
    observed.restart_required.sort_unstable();
    observed.restart_required.dedup();
    observed
}

#[cfg(all(test, unix))]
#[path = "journal_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "download_ahead_tests.rs"]
mod download_ahead_tests;

#[cfg(all(test, unix))]
mod explicit_start_tests {
    use super::*;
    use crate::setup::apply::tests::backend_without_user_manager;
    use crate::setup::runtime::CommandResult;
    use cortexkit_test_support::ScratchDir;
    use std::{cell::RefCell, rc::Rc};

    struct Launchd {
        paths: runtime::RuntimePaths,
        marker: PathBuf,
        enable_exit_ok: bool,
        enable_takes_effect: bool,
        accept_launch: bool,
        enabled: bool,
        registered: bool,
        trace: Rc<RefCell<Vec<String>>>,
    }

    impl CommandRunner for Launchd {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            assert_eq!(program, "launchctl");
            let verb = args[0].as_str();
            self.trace.borrow_mut().push(verb.into());
            let (success, stdout) = match verb {
                "print" if self.registered => (true, format!(
                    "state = running\nprogram = {}\narguments = {{\n\t{}\n\t--config-store-root\n\t{}\n}}\n",
                    self.paths.daemon.display(),
                    self.paths.daemon.display(),
                    self.paths.config_store_root.display(),
                )),
                "print" => (false, String::new()),
                "enable" => {
                    self.enabled = self.enable_takes_effect;
                    (self.enable_exit_ok, String::new())
                }
                "print-disabled" => (true, format!(
                    "\"cortexkit.subc\" => {}",
                    if self.enabled { "enabled" } else { "disabled" }
                )),
                "bootstrap" => {
                    assert!(self.enabled, "the service must be enabled before bootstrap");
                    assert!(self.marker.is_file(), "the marker must outlive the launch request");
                    self.registered = self.accept_launch;
                    (self.accept_launch, String::new())
                }
                _ => panic!("unexpected launchd call: {args:?}"),
            };
            Ok(CommandResult {
                success,
                exit_code: Some(i32::from(!success)),
                stdout,
                stderr: String::new(),
            })
        }
    }

    impl Launchd {
        fn new(root: &Path) -> Self {
            let paths = runtime::RuntimePaths {
                definition: root.join("launchagent.plist"),
                daemon: root.join("bin/ck-subc"),
                config_store_root: root.join("config-store"),
            };
            let marker = root.join(crate::stack::STOPPED_MARKER);
            fs::create_dir_all(root).unwrap();
            fs::write(&marker, "person stopped the stack").unwrap();
            fs::write(
                &paths.definition,
                runtime::desired_definition_checked(RuntimePlatform::Macos, &paths).unwrap(),
            )
            .unwrap();
            Self {
                paths,
                marker,
                enable_exit_ok: true,
                enable_takes_effect: true,
                accept_launch: true,
                enabled: false,
                registered: false,
                trace: Rc::default(),
            }
        }

        fn mutations_and_readback(&self) -> Vec<String> {
            self.trace
                .borrow()
                .iter()
                .filter(|verb| *verb != "print")
                .cloned()
                .collect()
        }
    }

    #[test]
    fn setup_explicit_start_clears_the_marker_only_after_launchd_accepts_bootstrap() {
        for (setter_ok, switch_on, bootstrap_ok) in [
            (false, true, true),
            (true, false, false),
            (true, true, false),
        ] {
            let root = ScratchDir::new("setup-explicit-launchd");
            let mut runner = Launchd::new(root.path());
            runner.enable_exit_ok = setter_ok;
            runner.enable_takes_effect = switch_on;
            runner.accept_launch = bootstrap_ok;
            let paths = runner.paths.clone();
            let mut inventory =
                Inventory::load(root.join("installer-manifest.json"), "macos-arm64").unwrap();
            inventory.record("runtime-definition", &paths.definition, Map::new());
            inventory.start_transaction().unwrap();
            let mut recovery = SystemRecovery {
                module_control: None,
                lifecycle: Default::default(),
                connection: None,
                executable: &paths.daemon,
                platform: RuntimePlatform::Macos,
                paths: &paths,
                runner: &mut runner,
            };
            let step = activation::prepare(
                inventory.transaction().unwrap().journal(),
                &paths.daemon,
                None,
                Some(Build::Declared {
                    git_sha: "a".repeat(40),
                    lock_digest: "b".repeat(64),
                }),
                &mut recovery.control(&paths.daemon, None),
            )
            .unwrap();
            let result =
                launch_runtime_for_setup(&mut recovery, &mut inventory, step, true, root.path());
            if switch_on {
                assert_eq!(
                    runner.mutations_and_readback(),
                    ["enable", "print-disabled", "bootstrap"]
                );
                if bootstrap_ok {
                    result.unwrap();
                    assert!(!runner.marker.exists());
                } else {
                    assert!(result.unwrap_err().contains("could not register"));
                    assert!(runner.marker.is_file());
                }
            } else {
                assert!(result.unwrap_err().contains("read back off"));
                assert_eq!(
                    runner.mutations_and_readback(),
                    ["enable", "print-disabled"]
                );
                assert!(runner.marker.is_file());
            }
        }
    }

    #[test]
    fn setup_explicit_start_on_an_unchanged_live_install_enables_without_restarting() {
        let root = ScratchDir::new("setup-explicit-live");
        let mut backend = backend_without_user_manager(&root);
        let mut runner = Launchd::new(&backend.paths.data_dir);
        runner.registered = true;
        let trace = Rc::clone(&runner.trace);
        let marker = runner.marker.clone();
        backend.platform = RuntimePlatform::Macos;
        backend.runtime_status = RuntimeStatus {
            registered: true,
            live: true,
        };
        backend.paths.runtime_paths = runner.paths.clone();
        backend.runner = Box::new(runner);

        backend.finish_unchanged_install(false).unwrap();

        assert_eq!(
            *trace.borrow(),
            ["print", "print", "enable", "print-disabled"]
        );
        assert!(!marker.exists());
    }
}

#[cfg(all(test, unix))]
mod removal_tests {
    use super::*;
    use crate::setup::apply::tests::backend_without_user_manager;
    use crate::setup::runtime::CommandResult;
    use crate::setup::test_exec::write_executable;
    use cortexkit_test_support::ScratchDir;
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc, time::Duration};

    struct RemovalSupervisor {
        root: PathBuf,
        commands: Rc<RefCell<Vec<String>>>,
    }

    #[derive(serde::Deserialize, serde::Serialize)]
    struct SimulatedModule {
        enabled: bool,
        running_image: Option<Vec<u8>>,
        polls_before_exit: usize,
    }

    type Roster = BTreeMap<String, SimulatedModule>;

    fn read_roster(root: &Path) -> Roster {
        let mut roster: Roster =
            serde_json::from_slice(&fs::read(root.join("roster.json")).unwrap()).unwrap();
        // The separate forward rescan process leaves its retirements here.
        if let Ok(retired) = fs::read_to_string(root.join("retired")) {
            for id in retired.lines() {
                roster.remove(id);
            }
        }
        if let Ok(staged) = fs::read_to_string(root.join("staged-module")) {
            let id = staged.trim();
            roster.entry(id.into()).or_insert_with(|| SimulatedModule {
                enabled: true,
                running_image: Some(fs::read(root.join(format!("bin/ck-{id}"))).unwrap()),
                polls_before_exit: 0,
            });
        }
        roster
    }

    fn write_roster(root: &Path, roster: &Roster) {
        fs::write(
            root.join("roster.json"),
            serde_json::to_vec(roster).unwrap(),
        )
        .unwrap();
        let _ = fs::remove_file(root.join("retired"));
    }

    impl CommandRunner for RemovalSupervisor {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            let mut roster = read_roster(&self.root);
            let stdout = match (program, args.as_slice()) {
                ("systemctl", ["--user", "is-enabled", _]) => "enabled".into(),
                ("systemctl", ["--user", "is-active", _]) => "active".into(),
                ("launchctl", ["print", _]) => "state = running".into(),
                ("launchctl", ["print-disabled", _]) => "\"cortexkit.subc\" => false".into(),
                (_, ["grant", "--principal", "reserved:engram", ..]) => {
                    fs::write(self.root.join("engram-grant"), b"granted").unwrap();
                    return Ok(CommandResult {
                        success: true,
                        exit_code: Some(0),
                        stdout: "granted".into(),
                        ..Default::default()
                    });
                }
                (_, ["--json", "module", "rescan", flags @ ..]) => {
                    let preview = flags == ["--dry-run"];
                    self.commands.borrow_mut().push(if preview {
                        "preview module rescan".into()
                    } else {
                        "apply undo module rescan".into()
                    });
                    let (_, config) =
                        subc_jsonc::read_document(&self.root.join("subc.jsonc")).unwrap();
                    let configured = config["modules"].as_object().unwrap();
                    let added = configured
                        .keys()
                        .filter(|id| !roster.contains_key(id.as_str()))
                        .collect::<Vec<_>>();
                    let removed = roster
                        .keys()
                        .filter(|id| !configured.contains_key(id.as_str()))
                        .cloned()
                        .collect::<Vec<_>>();
                    let enabled = |id: &str| configured[id]["enabled"].as_bool().unwrap_or(true);
                    let enabled_changes = configured
                        .keys()
                        .filter(|id| {
                            roster
                                .get(*id)
                                .is_some_and(|module| module.enabled != enabled(id))
                        })
                        .collect::<Vec<_>>();
                    if !preview {
                        assert!(flags.is_empty());
                        assert!(removed.is_empty());
                        for &id in &added {
                            roster.insert(
                                id.clone(),
                                SimulatedModule {
                                    enabled: enabled(id),
                                    running_image: enabled(id).then(|| self.image(id)),
                                    polls_before_exit: 1,
                                },
                            );
                        }
                        for &id in &enabled_changes {
                            self.set_enabled(&mut roster, id, enabled(id));
                        }
                    }
                    json!({
                        "preview": preview,
                        "added": added,
                        "removed": removed,
                        "changed_pending_reload": [],
                        "enabled_changes": enabled_changes,
                        "unchanged": configured.len() - added.len(),
                    })
                    .to_string()
                }
                (_, ["--json", "module", "list"]) => {
                    let modules = roster
                        .iter()
                        .map(|(id, module)| json!({"module_id": id, "enabled": module.enabled}))
                        .collect::<Vec<_>>();
                    json!({"modules": modules}).to_string()
                }
                (_, ["--json", "provenance", id]) => {
                    let Some(module) = roster.get_mut(*id) else {
                        return Ok(CommandResult {
                            success: true,
                            stdout: "{\"modules\":[]}".into(),
                            ..Default::default()
                        });
                    };
                    if module.running_image.is_some() && !module.enabled {
                        assert!(self.root.join("bin").join(format!("ck-{id}")).is_file());
                        let (_, config) =
                            subc_jsonc::read_document(&self.root.join("subc.jsonc")).unwrap();
                        assert!(config["modules"].get(id).is_some());
                        if module.polls_before_exit == 0 {
                            module.running_image = None;
                            fs::write(self.root.join(format!("stopped-{id}")), b"").unwrap();
                            self.commands.borrow_mut().push(format!("stopped {id}"));
                        } else {
                            module.polls_before_exit -= 1;
                        }
                    }
                    let observed = if let Some(image) = &module.running_image {
                        let status = if self.image(id) == *image {
                            "match"
                        } else {
                            "mismatch"
                        };
                        json!({"pid": 1164, "spawned_at_ms": 1, "running_image": {"status": status}})
                    } else {
                        json!({"running_image": {"reason": "not_running"}})
                    };
                    json!({"modules": [{"module_id": id, "daemon_observed": observed}]}).to_string()
                }
                (_, ["module", action @ ("stop" | "start"), id]) => {
                    if *action == "stop" && self.root.join(format!("fail-stop-{id}")).exists() {
                        fs::remove_file(self.root.join(format!("fail-stop-{id}"))).unwrap();
                        assert!(!self.root.join("bin/ck-cerebellum").exists());
                        return Err(format!("injected stop failure for {id}"));
                    }
                    self.commands.borrow_mut().push(format!("{action} {id}"));
                    self.set_enabled(&mut roster, id, *action == "start");
                    String::new()
                }
                _ => panic!("unexpected command: {program} {args:?}"),
            };
            write_roster(&self.root, &roster);
            Ok(CommandResult {
                success: true,
                stdout,
                ..Default::default()
            })
        }
    }

    impl RemovalSupervisor {
        fn image(&self, id: &str) -> Vec<u8> {
            fs::read(self.root.join("bin").join(format!("ck-{id}"))).unwrap()
        }

        fn set_enabled(&self, roster: &mut Roster, id: &str, enabled: bool) {
            let module = roster.get_mut(id).expect("known module");
            module.enabled = enabled;
            if enabled && module.running_image.is_none() {
                module.running_image = Some(self.image(id));
            }
        }
    }

    fn seed_binary(backend: &mut SetupBackend, path: &Path, kind: &str, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        let fields = json!({"sha256": components::digest_file(path).unwrap()});
        backend
            .inventory
            .record(kind, path, fields.as_object().unwrap().clone());
    }

    fn removal_fixture(
        root: &ScratchDir,
        components: &[Component],
        polls_before_exit: usize,
    ) -> (SetupBackend, Rc<RefCell<Vec<String>>>) {
        let mut backend = backend_without_user_manager(root);
        fs::create_dir_all(&backend.paths.data_dir).unwrap();
        let mut modules = BTreeMap::new();
        let mut cases = String::new();
        for &component in components {
            let id = component.module_id().unwrap();
            let paths =
                components::installation_binary_paths(component, &backend.paths.binary_home);
            for path in &paths {
                let kind = if component == Component::Occipital {
                    "binary-placement"
                } else {
                    "managed-binary"
                };
                seed_binary(&mut backend, path, kind, id.as_bytes());
                cases.push_str(&format!(
                    "test ! -e 'bin/{}' || exit 3\n",
                    path.file_name().unwrap().to_string_lossy()
                ));
            }
            cases.push_str(&format!("test -f stopped-{id} || exit 4\n"));
            modules.insert(
                id.to_owned(),
                SimulatedModule {
                    enabled: true,
                    running_image: Some(id.as_bytes().to_vec()),
                    polls_before_exit,
                },
            );
        }
        write_executable(&backend.executable, format!(
            "#!/bin/sh\n[ \"$*\" = 'module rescan' ] || exit 2\ncd -- \"$(dirname -- \"$0\")/..\" || exit 2\n{cases}echo rescan >> rescans\n"
        ).as_bytes());
        write_roster(root.path(), &modules);
        let commands = Rc::new(RefCell::new(Vec::new()));
        backend.runner = Box::new(RemovalSupervisor {
            root: root.path().into(),
            commands: commands.clone(),
        });
        (backend, commands)
    }

    fn removal_plan(components: &[Component]) -> SetupPlan {
        SetupPlan {
            operations: components
                .iter()
                .map(|&component| SetupOperation::RemoveComponent { component })
                .collect(),
            outcomes: Vec::new(),
            validation: Vec::new(),
            permission_repair: false,
        }
    }

    fn setup_with_stale_approval(refusals: usize, wider: bool, finishes: bool) -> String {
        use crate::setup::{
            owner_control::tests::{
                exchange_before_reply, exchange_unless_closed, script, ModuleControl,
            },
            presentation::{
                self, ScreenRenderer, SetupEvent, SetupLog, SetupPart, TerminalRenderer,
            },
        };
        use std::{
            sync::{Arc, Mutex},
            time::Instant,
        };
        use subc_protocol::FrameType;

        let root = ScratchDir::new("setup-replan");
        let part = Component::Occipital;
        let mut backend = choice_fixture(&root, &[part]);
        let before = fs::read(&backend.paths.config_path).unwrap();
        let connection = root.join("c.json");
        let service = script(&connection, &root.join("s"), move |mut stream| {
            Box::pin(async move {
                let mut stale_since: Option<Instant> = None;
                for attempt in 0..refusals.saturating_add(usize::from(finishes || wider)) {
                    let digest = format!("sha256:{:064x}", attempt + 1);
                    let mut changes = json!({
                        "fields": [], "affected_projects": [], "policy_changes": [],
                        "launch_manifests": {"occipital": {"new": null}}, "apply_plan": {}
                    });
                    if wider && attempt == refusals {
                        changes["launch_manifests"]["insula"] = json!({"new": null});
                    }
                    let asked = exchange_unless_closed(
                        &mut stream,
                        json!({"op": "config.plan"}),
                        FrameType::Response,
                        json!({"op": "config.plan", "view": {"digest": digest,
                            "base_revision": attempt, "plan": {"changeset": changes}}}),
                        || {
                            if let Some(sent_stale) = stale_since.filter(|_| finishes) {
                                assert!(
                                    sent_stale.elapsed() >= Duration::from_millis(250),
                                    "Setup did not wait for the settings to settle"
                                );
                            }
                        },
                    )
                    .await;
                    if !asked {
                        assert!(!finishes && !wider, "Setup gave up after {attempt} plans");
                        return;
                    }
                    let (op, frame, reply) = if wider && attempt == refusals {
                        (
                            "config.plan_discard",
                            FrameType::Response,
                            json!({"op": "config.plan_discard"}),
                        )
                    } else if attempt < refusals {
                        (
                            "config.apply",
                            FrameType::Error,
                            json!({"code": "plan_stale", "message": "reviewed inputs or generation changed; plan again"}),
                        )
                    } else {
                        (
                            "config.apply",
                            FrameType::Response,
                            json!({"op": "config.apply", "generation": 2}),
                        )
                    };
                    exchange_before_reply(
                        &mut stream,
                        json!({"op": op, "digest": digest}),
                        frame,
                        reply,
                        || stale_since = Some(Instant::now()),
                    )
                    .await;
                }
                assert!(subc_transport::read_frame(&mut stream)
                    .await
                    .unwrap()
                    .is_none());
            })
        });
        backend.module_control = Some(ModuleControl::new(Some(&connection), "ck setup").unwrap());
        let plan = removal_plan(&[part]);
        let work = approved::Work {
            removals: [part].into(),
            ..Default::default()
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let collected = events.clone();
        let result = presentation::with_test_listener(
            Arc::new(move |event| {
                collected.lock().unwrap().push(event);
            }),
            || {
                presentation::emit(SetupEvent::Started {
                    parts: vec![SetupPart {
                        component: part,
                        name: part.to_string(),
                        planned: "remove".into(),
                        download_bytes: 0,
                        limit: None,
                        action: "remove",
                        version: None,
                        from_version: None,
                    }],
                    total_download_bytes: 0,
                    dry_run: false,
                    removing: false,
                });
                let result = backend.execute_approved(
                    &plan,
                    work,
                    vec![],
                    &mut vec![],
                    &mut || Ok(()),
                    None,
                );
                presentation::emit(SetupEvent::Summary {
                    settings_path: backend.paths.config_path.clone(),
                });
                result
            },
        );
        drop(backend.module_control.take());
        let mut terminal = TerminalRenderer::new(
            Vec::new(),
            SetupLog::at(root.join("setup.log")).unwrap(),
            false,
            false,
            false,
        );
        let mut screen = ScreenRenderer::new(SetupLog::at(root.join("screen.log")).unwrap(), false);
        let events = std::mem::take(&mut *events.lock().unwrap());
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, SetupEvent::Prompt { .. }))
                .count(),
            1,
            "{events:?}"
        );
        for event in events {
            screen.handle(event.clone());
            terminal.handle(event);
        }
        let output = String::from_utf8(terminal.output().clone()).unwrap();
        assert_eq!(result.is_ok(), finishes, "{result:?}\n{output}");
        service.join().unwrap();
        let (_, config) = subc_jsonc::read_document(&backend.paths.config_path).unwrap();
        assert_eq!(config["modules"].get("occipital").is_none(), finishes);
        if !finishes {
            assert_eq!(fs::read(&backend.paths.config_path).unwrap(), before);
            let closing = screen.closing_lines(false).join("\n");
            assert!(
                !closing.contains("parts are installed and healthy"),
                "{closing}"
            );
        }
        for path in components::installation_binary_paths(part, &backend.paths.binary_home) {
            assert_eq!(path.exists(), !finishes, "{}", path.display());
        }
        assert!(
            !crate::setup::install_journal::Journal::exists(backend.inventory.manifest()).unwrap()
        );
        output
    }

    #[test]
    fn setup_finishes_when_an_identical_plan_was_stale_for_a_while() {
        for refusals in [1, 4] {
            let output = setup_with_stale_approval(refusals, false, true);
            assert!(output.contains("Done."), "{output}");
        }
    }

    #[test]
    fn setup_stops_when_plans_stay_stale_and_does_not_count_unchecked_parts() {
        let output = setup_with_stale_approval(usize::MAX, false, false);
        assert!(output.contains("CortexKit's settings changed while Setup was running. Nothing was changed. Run ck setup again."), "{output}");
        assert!(
            !output.contains("plan_stale") && !output.contains("Not finished:"),
            "{output}"
        );
    }

    #[test]
    fn setup_discards_a_wider_replan_and_requests_a_new_run_for_approval() {
        let output = setup_with_stale_approval(1, true, false);
        assert!(
            output.contains("Nothing was changed. Run ck setup again."),
            "{output}"
        );
    }

    #[test]
    fn setup_rolls_back_its_own_removal_but_not_the_foreign_file_after_no_approval() {
        use crate::setup::{
            owner_control::tests::{exchange, exchange_before_reply, script, ModuleControl},
            presentation::{self, SetupEvent, SetupLog, TerminalRenderer},
        };
        use std::sync::{Arc, Mutex};
        use subc_protocol::FrameType;

        for timeout in [false, true] {
            let root = ScratchDir::new("setup-approval-refused");
            let part = Component::Occipital;
            let mut backend = choice_fixture(&root, &[part]);
            let config = backend.paths.config_path.clone();
            let before = fs::read(&config).unwrap();
            let foreign = config.with_file_name("aft.jsonc");
            let unchanged =
                b"{\n // Keep this too.\n \"file_access\": {\"outside_project\": \"allow\"}\n}\n";
            fs::write(&foreign, unchanged).unwrap();
            let connection = root.join("c.json");
            let staged = config.clone();
            let service =
                script(&connection, &root.join("s"), move |mut stream| {
                    Box::pin(async move {
                        let digest = format!("sha256:{:064x}", 1);
                        exchange(&mut stream, json!({"op":"config.plan"}), FrameType::Response,
                        json!({"op":"config.plan", "view":{"digest":digest, "plan":{"changeset":{
                            "launch_manifests":{"occipital":{"entry":{"new":null}}},
                            "fields":[{"module_id":"aft", "path":"/file_access/outside_project",
                                "old":{"kind":"value", "value":"ask"}, "old_source":"user",
                                "new":{"kind":"value", "value":"allow"}, "new_source":"user",
                                "apply":"live", "reasons":[]}]
                        }}}})).await;
                        let mut reply =
                            json!({"code":"approval_declined", "message":"Nobody answered."});
                        if timeout {
                            reply["detail"] = json!({"reason":"timeout"});
                        }
                        exchange_before_reply(
                            &mut stream,
                            json!({"op":"config.apply", "digest":digest}),
                            FrameType::Error,
                            reply,
                            || {
                                let (_, document) = subc_jsonc::read_document(&staged).unwrap();
                                assert!(document["modules"].get("occipital").is_none());
                            },
                        )
                        .await;
                    })
                });
            backend.module_control =
                Some(ModuleControl::new(Some(&connection), "ck setup").unwrap());
            let events = Arc::new(Mutex::new(Vec::new()));
            let captured = events.clone();
            let result = presentation::with_test_listener(
                Arc::new(move |event| captured.lock().unwrap().push(event)),
                || {
                    backend.execute_approved(
                        &removal_plan(&[part]),
                        approved::Work {
                            removals: [part].into(),
                            ..Default::default()
                        },
                        vec![],
                        &mut vec![],
                        &mut || Ok(()),
                        None,
                    )
                },
            );
            assert!(result.unwrap_err().ends_with("Nothing was changed."));
            drop(backend.module_control.take());
            service.join().unwrap();
            assert_eq!(fs::read(&config).unwrap(), before);
            assert_eq!(fs::read(&foreign).unwrap(), unchanged);
            let mut terminal = TerminalRenderer::new(
                Vec::new(),
                SetupLog::at(root.join("setup.log")).unwrap(),
                false,
                false,
                false,
            );
            for event in events.lock().unwrap().iter().cloned() {
                if matches!(event, SetupEvent::SettingsPrompt { .. }) {
                    terminal.handle(event);
                }
            }
            let output = String::from_utf8(terminal.output().clone()).unwrap();
            assert!(output.contains("Your approval counts for them, too; the question names them.\n  Agent Foundational Toolkit (aft): /file_access/outside_project: \"ask\" becomes \"allow\"\n"), "{output}");
        }
    }

    const UNRELATED_ENTRY: &str =
        "    \"insula\": {\"program\": \"retained\", /* keep this too */ \"extra\": true}";
    fn config_fixture() -> String {
        format!(
            r#"{{
  "version": 1,
  "modules": {{
    "cerebellum": {{"program": "ck-cerebellum", "registration_channel": true}},
    "occipital": {{"program": "ck-occipital", "reserved": true}},
{UNRELATED_ENTRY}
  }},
  "reserved_capabilities": {{"app-server/v1": "occipital", "tool-display/v1": "occipital"}},
  "other": {{"keep": true}}
}}
"#
        )
    }

    fn assert_removal_refusal(
        backend: &mut SetupBackend,
        root: &ScratchDir,
        removals: &[Component],
    ) -> String {
        let config = fs::read(&backend.paths.config_path).unwrap();
        let manifest = fs::read(backend.inventory.manifest()).unwrap();
        let binaries = removals
            .iter()
            .flat_map(|&component| {
                components::installation_binary_paths(component, &backend.paths.binary_home)
            })
            .map(|path| {
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect::<Vec<_>>();
        let mut plan = removal_plan(removals);
        let result =
            backend.apply_plan_with_vault_ready(&plan, &SetupRequest::install(vec![]), || {
                panic!("a blocked removal must not reach the vault callback")
            });
        let Err(SetupApplyError::Blocked(outcome @ PlanOutcome::Refusal { .. })) = result else {
            panic!("expected a blocking removal refusal, got {result:?}");
        };
        plan.outcomes.push(outcome);
        assert!(!plan.is_authorized());
        assert_eq!(fs::read(&backend.paths.config_path).unwrap(), config);
        assert_eq!(fs::read(backend.inventory.manifest()).unwrap(), manifest);
        for (path, bytes) in binaries {
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
        assert!(!backend.inventory.transaction_is_open());
        assert!(!root.join("rescans").exists());
        text::human_blocking_outcome(plan.blocking_outcome().unwrap())
    }

    #[test]
    fn setup_removal_refuses_symlink_even_with_the_recorded_digest() {
        let root = ScratchDir::new("setup-remove-symlink");
        let removals = [Component::Cerebellum, Component::Occipital];
        let (mut backend, commands) = removal_fixture(&root, &removals, 0);
        fs::write(&backend.paths.config_path, config_fixture()).unwrap();
        backend.inventory.save().unwrap();
        let path = root.join("bin/ck-occipital");
        let target = root.join("unchanged-image");
        fs::rename(&path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();

        let message = assert_removal_refusal(&mut backend, &root, &removals);

        assert!(
            message.contains(&components::display_home_path(&path)),
            "{message}"
        );
        assert!(message.ends_with("Move the file aside, then try again."));
        assert_eq!(fs::read_link(&path).unwrap(), target);
        assert!(commands.borrow().is_empty());
    }

    #[test]
    fn setup_removal_refuses_a_changed_binary_digest() {
        let root = ScratchDir::new("setup-remove-changed-digest");
        let removals = [Component::Cerebellum, Component::Occipital];
        let (mut backend, commands) = removal_fixture(&root, &removals, 0);
        fs::write(&backend.paths.config_path, config_fixture()).unwrap();
        backend.inventory.save().unwrap();
        let path = root.join("bin/ck-occipital");
        fs::write(&path, b"different bytes").unwrap();

        let message = assert_removal_refusal(&mut backend, &root, &removals);

        assert!(
            message.contains(&components::display_home_path(&path)),
            "{message}"
        );
        assert!(message.ends_with("Move the file aside, then try again."));
        assert!(commands.borrow().is_empty());
    }

    #[test]
    fn setup_removal_refuses_an_unrelated_module_configured_but_not_loaded() {
        let root = ScratchDir::new("setup-remove-pending-module");
        let removals = [Component::Cerebellum, Component::Occipital];
        let (mut backend, commands) = removal_fixture(&root, &removals, 0);
        // Insula is in the config, but the supervisor only has the two selected modules.
        fs::write(&backend.paths.config_path, config_fixture()).unwrap();
        backend.inventory.save().unwrap();

        let message = assert_removal_refusal(&mut backend, &root, &removals);

        assert_eq!(
            message,
            "Other module changes are waiting for the CortexKit service. Run ck setup first, then try again."
        );
        assert_eq!(*commands.borrow(), ["preview module rescan"]);
    }

    #[test]
    fn setup_removal_commits_two_parts_without_touching_other_paths_or_keys() {
        let root = ScratchDir::new("setup-remove-two-modules");
        let removals = [Component::Occipital, Component::Cerebellum];
        let (mut backend, commands) = removal_fixture(&root, &removals, 0);
        let bundle = super::super::super::daemon_bundle::executable(&backend.paths.binary_home);
        let keep = [
            (root.join("bin/ck-insula"), "managed-binary"),
            (root.join("bin/ck-other"), "binary-placement"),
            (bundle, "managed-binary"),
            (root.join("cmd/ck-occipital"), "managed-link"),
            (
                backend.paths.data_dir.join("stores/occipital.sqlite"),
                "data",
            ),
            (
                backend.paths.data_dir.join("occipital.jsonc"),
                "settings-receipt",
            ),
            (
                extension::Paths::new(&backend.paths.data_dir)
                    .live
                    .join("manifest.json"),
                extension::KIND,
            ),
        ];
        for (path, kind) in &keep {
            seed_binary(&mut backend, path, kind, b"retained bytes");
        }
        fs::write(&backend.paths.config_path, config_fixture()).unwrap();
        backend.inventory.save().unwrap();
        let manifest = backend.inventory.manifest().to_owned();
        let mut expected_inventory: Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        let removed = removals
            .into_iter()
            .flat_map(|component| {
                components::installation_binary_paths(component, &backend.paths.binary_home)
            })
            .collect::<BTreeSet<_>>();
        expected_inventory["mutations"]
            .as_array_mut()
            .unwrap()
            .retain(|row| !removed.contains(Path::new(row["path"].as_str().unwrap())));

        let mut notes = Vec::new();
        backend
            .execute_transactions_with_vault_ready(
                &removal_plan(&removals),
                false,
                &mut notes,
                || Ok(()),
                None,
            )
            .unwrap();

        assert_eq!(
            *commands.borrow(),
            [
                "stop cerebellum",
                "stopped cerebellum",
                "stop occipital",
                "stopped occipital"
            ]
        );
        assert_eq!(
            fs::read_to_string(root.join("rescans")).unwrap(),
            "rescan\n"
        );
        assert!(removed.iter().all(|path| !path.exists()));
        for (path, _) in &keep {
            assert_eq!(
                fs::read(path).unwrap(),
                b"retained bytes",
                "{}",
                path.display()
            );
        }
        let actual_inventory: Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        assert_eq!(actual_inventory, expected_inventory);
        let (text, document) = subc_jsonc::read_document(&backend.paths.config_path).unwrap();
        assert!(text.contains(UNRELATED_ENTRY));
        assert_eq!(
            document,
            json!({"version": 1, "modules": {"insula": {"program": "retained", "extra": true}}, "reserved_capabilities": {}, "other": {"keep": true}})
        );
        assert_eq!(notes.len(), 3);
        for component in removals {
            let name = super::super::super::presentation::part_name(component);
            assert!(notes.contains(&format!(
                "Data and settings for {name} stay on this computer; adding it back picks them up."
            )));
        }
        assert!(notes.iter().any(|note| note.contains(
            &extension::Paths::new(&backend.paths.data_dir)
                .live
                .display()
                .to_string()
        )));
    }

    /// Service Connections with the programs for local MCP servers, supervised
    /// by the same simulated daemon.
    fn local_mcp_removal_fixture(
        root: &ScratchDir,
        program: Option<&str>,
    ) -> (SetupBackend, Rc<RefCell<Vec<String>>>) {
        use super::super::super::local_mcp;

        let (mut backend, commands) = removal_fixture(root, &[Component::Plexus], 0);
        let adapter = backend.paths.binary_home.join(local_mcp::ADAPTER);
        let launcher = backend.paths.binary_home.join(local_mcp::LAUNCHER);
        for path in [&adapter, &launcher] {
            seed_binary(&mut backend, path, "managed-binary", b"local mcp");
        }
        let notices = crate::setup::release_notices::path(
            backend.inventory.manifest().parent().unwrap(),
            Component::Plexus,
            local_mcp::ADAPTER,
        )
        .unwrap();
        fs::create_dir_all(notices.parent().unwrap()).unwrap();
        fs::write(notices, "licenses").unwrap();
        let mut roster = read_roster(root.path());
        roster.insert(
            local_mcp::MODULE.into(),
            SimulatedModule {
                enabled: true,
                running_image: Some(b"local mcp".to_vec()),
                polls_before_exit: 0,
            },
        );
        write_roster(root.path(), &roster);
        let program = program.map_or_else(|| adapter.to_string_lossy().into_owned(), str::to_owned);
        fs::write(
            &backend.paths.config_path,
            json!({"version": 1, "modules": {
                "plexus": {"program": "ck-plexus"},
                (local_mcp::MODULE): {"program": program},
            }})
            .to_string(),
        )
        .unwrap();
        backend.inventory.save().unwrap();
        (backend, commands)
    }

    #[test]
    fn setup_removal_of_service_connections_removes_the_programs_for_local_mcp_servers() {
        let root = ScratchDir::new("remove-local-mcp");
        let (mut backend, commands) = local_mcp_removal_fixture(&root, None);
        let plan = removal_plan(&[Component::Plexus]);
        assert_eq!(backend.removal_preflight(&plan), None);
        commands.borrow_mut().clear();
        backend.execute_transactions(&plan, false).unwrap();
        assert_eq!(
            *commands.borrow(),
            [
                "stop plexus",
                "stopped plexus",
                "stop mcp-stdio-adapter",
                "stopped mcp-stdio-adapter"
            ]
        );
        let left = |folder: PathBuf| fs::read_dir(folder).map_or(0, |entries| entries.count());
        assert_eq!(left(backend.paths.binary_home.clone()), 1, "only ck itself");
        assert!(!root
            .join("licenses/plexus/ck-mcp-stdio-adapter.md")
            .exists());
        let (_, config) = subc_jsonc::read_document(&backend.paths.config_path).unwrap();
        assert_eq!(config["modules"], json!({}));
    }

    #[test]
    fn setup_removal_of_service_connections_keeps_the_persons_own_adapter_running() {
        let root = ScratchDir::new("remove-own-local-mcp");
        let (mut backend, commands) = local_mcp_removal_fixture(&root, Some("/mine/adapter"));
        backend
            .execute_transactions(&removal_plan(&[Component::Plexus]), false)
            .unwrap();
        assert_eq!(*commands.borrow(), ["stop plexus", "stopped plexus"]);
        let (_, config) = subc_jsonc::read_document(&backend.paths.config_path).unwrap();
        assert_eq!(
            config["modules"],
            json!({"mcp-stdio-adapter": {"program": "/mine/adapter"}})
        );
        assert!(read_roster(root.path())["mcp-stdio-adapter"].enabled);
    }

    #[test]
    fn setup_removal_times_out_and_rolls_back_without_deleting() {
        let root = ScratchDir::new("setup-remove-stop-timeout");
        let removals = [Component::Occipital];
        let (mut backend, commands) = removal_fixture(&root, &removals, usize::MAX);
        let config = config_fixture();
        fs::write(&backend.paths.config_path, &config).unwrap();
        backend.inventory.save().unwrap();
        let manifest = fs::read(backend.inventory.manifest()).unwrap();
        let mut notes = Vec::new();

        let error = backend
            .execute_component_removals(&removals.into(), Duration::ZERO, &mut notes, &|| false)
            .unwrap_err();

        assert_eq!(error, "occipital did not stop within 0 seconds");
        assert_eq!(*commands.borrow(), ["stop occipital", "start occipital"]);
        assert!(!root.join("rescans").exists());
        assert_eq!(
            fs::read(root.join("bin/ck-occipital")).unwrap(),
            b"occipital"
        );
        assert_eq!(
            fs::read_to_string(&backend.paths.config_path).unwrap(),
            config
        );
        assert_eq!(fs::read(backend.inventory.manifest()).unwrap(), manifest);
        assert!(!backend.inventory.transaction_is_open());
        assert!(notes.is_empty());
    }

    const UNDO_PARTS: [Component; 2] = [Component::Cerebellum, Component::Occipital];

    fn removal_undo_fixture(root: &ScratchDir) -> (SetupBackend, Rc<RefCell<Vec<String>>>) {
        let (mut backend, commands) = removal_fixture(root, &UNDO_PARTS, 0);
        fs::write(&backend.paths.config_path, config_fixture()).unwrap();
        backend.inventory.save().unwrap();
        fs::copy(backend.inventory.manifest(), root.join("original-manifest")).unwrap();
        let mut roster = read_roster(root.path());
        let stopped = roster.get_mut("occipital").unwrap();
        stopped.enabled = false;
        stopped.running_image = None;
        roster.insert(
            "insula".into(),
            SimulatedModule {
                enabled: true,
                running_image: None,
                polls_before_exit: 0,
            },
        );
        write_roster(root.path(), &roster);
        fs::write(root.join("stopped-occipital"), b"").unwrap();
        (backend, commands)
    }

    fn forward_rescan_retires(backend: &SetupBackend, modules: &[&str], success: bool) {
        use std::io::Write;

        let mut script = fs::OpenOptions::new()
            .append(true)
            .open(&backend.executable)
            .unwrap();
        writeln!(script, "printf '%s\\n' {} > retired", modules.join(" ")).unwrap();
        if !success {
            writeln!(script, "echo 'injected forward rescan failure' >&2\nexit 1").unwrap();
        }
    }

    fn assert_restored_removal_files(root: &Path) {
        for component in UNDO_PARTS {
            let module = component.module_id().unwrap();
            for path in components::installation_binary_paths(component, &root.join("bin")) {
                assert_eq!(fs::read(path).unwrap(), module.as_bytes());
            }
        }
        assert_eq!(
            fs::read_to_string(root.join("subc.jsonc")).unwrap(),
            config_fixture()
        );
        assert_eq!(
            fs::read(root.join("installer-manifest.json")).unwrap(),
            fs::read(root.join("original-manifest")).unwrap()
        );
    }

    fn assert_restored_removal_state(root: &Path) {
        assert_restored_removal_files(root);
        let roster = read_roster(root);
        assert_eq!(
            roster.keys().map(String::as_str).collect::<Vec<_>>(),
            ["cerebellum", "insula", "occipital"]
        );
        assert!(roster["cerebellum"].enabled);
        assert_eq!(
            roster["cerebellum"].running_image.as_deref(),
            Some(b"cerebellum".as_slice())
        );
        assert!(roster["insula"].enabled);
        assert!(!roster["occipital"].enabled);
        assert!(roster["occipital"].running_image.is_none());
        assert!(!crate::setup::install_journal::Journal::exists(
            &root.join("installer-manifest.json")
        )
        .unwrap());
    }

    #[test]
    fn setup_removal_undo_restores_both_parts_after_second_stop_fails() {
        let root = ScratchDir::new("setup-undo-second-stop");
        let (mut backend, commands) = removal_undo_fixture(&root);
        let original_inventory = backend.inventory.serialized();
        fs::write(root.join("fail-stop-occipital"), b"").unwrap();

        let mut notes = Vec::new();
        let failure = backend
            .execute_component_removals(
                &UNDO_PARTS.into(),
                Duration::from_secs(2),
                &mut notes,
                &|| false,
            )
            .unwrap_err();

        assert_eq!(failure, "injected stop failure for occipital");
        assert_restored_removal_state(root.path());
        assert_eq!(backend.inventory.serialized(), original_inventory);
        assert!(!backend.inventory.transaction_is_open());
        assert!(!root.join("rescans").exists());
        assert!(commands
            .borrow()
            .iter()
            .all(|command| !command.contains("rescan") && command != "start occipital"));
        assert!(notes.is_empty());
    }

    #[test]
    fn setup_removal_undo_restores_supervision_after_partial_retirement() {
        let root = ScratchDir::new("setup-undo-partial");
        let (mut backend, commands) = removal_undo_fixture(&root);
        forward_rescan_retires(&backend, &["cerebellum"], false);

        let mut notes = Vec::new();
        let failure = backend
            .execute_component_removals(
                &UNDO_PARTS.into(),
                Duration::from_secs(2),
                &mut notes,
                &|| false,
            )
            .unwrap_err();

        assert!(
            failure.contains("injected forward rescan failure"),
            "{failure}"
        );
        assert!(!failure.contains("install recovery stopped"), "{failure}");
        assert_restored_removal_state(root.path());
        let commands = commands.borrow();
        assert!(commands
            .windows(2)
            .any(|pair| pair == ["preview module rescan", "apply undo module rescan"]));
        assert_eq!(commands.last().unwrap(), "stopped occipital");
        assert!(notes.is_empty());
    }

    #[test]
    fn setup_removal_undo_refuses_to_rescan_an_unrelated_change() {
        let root = ScratchDir::new("setup-undo-unrelated");
        let (mut backend, commands) = removal_undo_fixture(&root);
        forward_rescan_retires(&backend, &["cerebellum"], false);
        let mut roster = read_roster(root.path());
        roster.get_mut("insula").unwrap().enabled = false;
        write_roster(root.path(), &roster);

        let failure = backend
            .execute_component_removals(
                &UNDO_PARTS.into(),
                Duration::from_secs(2),
                &mut Vec::new(),
                &|| false,
            )
            .unwrap_err();

        assert!(
            failure.contains("Other module changes are waiting for the CortexKit service"),
            "{failure}"
        );
        assert_restored_removal_files(root.path());
        let roster = read_roster(root.path());
        assert!(!roster.contains_key("cerebellum"));
        assert!(!roster["insula"].enabled);
        assert!(
            crate::setup::install_journal::Journal::exists(backend.inventory.manifest()).unwrap()
        );
        assert_eq!(commands.borrow().last().unwrap(), "preview module rescan");
    }

    #[test]
    fn setup_removal_undo_recovers_after_commit_write_error() {
        use crate::setup::install_journal::{Journal, FAIL_REMOVAL_CLOSE};

        let root = ScratchDir::new("setup-undo-commit-error");
        let (mut backend, _) = removal_undo_fixture(&root);
        forward_rescan_retires(&backend, &["cerebellum", "occipital"], true);
        FAIL_REMOVAL_CLOSE.set(true);

        let failure = backend
            .execute_component_removals(
                &UNDO_PARTS.into(),
                Duration::from_secs(2),
                &mut Vec::new(),
                &|| false,
            )
            .unwrap_err();

        assert!(
            failure.contains("injected removal commit write failure"),
            "{failure}"
        );
        assert!(failure.ends_with("rerun `ck setup` to finish or undo the removal"));
        assert!(Journal::exists(backend.inventory.manifest()).unwrap());
        assert_ne!(
            fs::read(backend.inventory.manifest()).unwrap(),
            fs::read(root.join("original-manifest")).unwrap()
        );
        drop(backend);
        recover_removal_fixture(root.path());
        assert_restored_removal_state(root.path());
    }

    #[cfg(feature = "test-support")]
    #[test]
    #[ignore = "child process for the removal journal crash tests"]
    fn setup_removal_crash_child() {
        let parent = PathBuf::from(env::var_os("CK_TEST_REMOVAL_PARENT").unwrap());
        let root = ScratchDir::new("removal-child");
        assert!(root.path().starts_with(&parent));
        let (mut backend, _) = removal_undo_fixture(&root);
        forward_rescan_retires(&backend, &["cerebellum", "occipital"], true);
        fs::write(
            parent.join("fixture"),
            root.path().as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        backend
            .execute_component_removals(
                &UNDO_PARTS.into(),
                Duration::from_secs(2),
                &mut Vec::new(),
                &|| false,
            )
            .unwrap();
        panic!("removal did not pause at the requested crash point");
    }

    #[cfg(feature = "test-support")]
    fn setup_removal_kill_and_recover(point: &str, retired: bool, published: bool) {
        use std::{process::Stdio, time::Instant};

        let parent = ScratchDir::new("removal-kill");
        let marker = parent.join("at-crash-point");
        let mut child = Command::new(env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "setup::apply::journal::removal_tests::setup_removal_crash_child",
            ])
            .env("TMPDIR", parent.path())
            .env("CK_TEST_REMOVAL_PARENT", parent.path())
            .env("CK_TEST_INSTALL_CRASH_POINT", point)
            .env("CK_TEST_INSTALL_CRASH_MARKER", &marker)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !marker.exists() && Instant::now() < deadline {
            assert!(
                child.try_wait().unwrap().is_none(),
                "child failed before {point}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        assert_eq!(fs::read_to_string(marker).unwrap(), point);
        let root = PathBuf::from(fs::read_to_string(parent.join("fixture")).unwrap());
        let manifest = root.join("installer-manifest.json");
        assert!(!root.join("bin/ck-cerebellum").exists());
        assert_eq!(root.join("bin/ck-occipital").exists(), !retired);
        let roster = read_roster(&root);
        assert_eq!(roster.contains_key("cerebellum"), !retired);
        assert_eq!(roster.contains_key("occipital"), !retired);
        assert_eq!(
            fs::read(&manifest).unwrap() != fs::read(root.join("original-manifest")).unwrap(),
            published
        );

        let commands = recover_removal_fixture(&root);
        assert_restored_removal_state(&root);
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.as_str() == "apply undo module rescan")
                .count(),
            usize::from(retired)
        );
        assert!(!commands.iter().any(|command| command == "start occipital"));
    }

    fn recover_removal_fixture(root: &Path) -> Vec<String> {
        use crate::setup::install_journal::system::recover_with_module_control;

        let manifest = root.join("installer-manifest.json");
        let commands = Rc::new(RefCell::new(Vec::new()));
        let mut runner = RemovalSupervisor {
            root: root.to_owned(),
            commands: commands.clone(),
        };
        let _hold = crate::setup::install_lock::InstallHold::take(
            &manifest,
            "ck setup recovery test",
            Duration::ZERO,
        )
        .unwrap();
        let paths = runtime::runtime_paths(RuntimePlatform::current(), &root.join("bin"), root);
        recover_with_module_control(
            &manifest,
            &root.join("bin/ck"),
            || None,
            &paths,
            &mut runner,
            None,
            None,
        )
        .unwrap();

        commands.take()
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn setup_removal_undo_recovers_after_first_binary_removal() {
        setup_removal_kill_and_recover("removal-file-removed", false, false);
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn setup_removal_undo_recovers_after_forward_rescan() {
        setup_removal_kill_and_recover("removal-rescanned", true, false);
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn setup_removal_undo_recovers_after_inventory_publish() {
        setup_removal_kill_and_recover("removal-inventory-published", true, true);
    }

    #[test]
    fn setup_removal_prefetches_additions_without_placing_them_before_rescan() {
        use std::io::Write;

        let root = ScratchDir::new("setup-remove-then-add");
        let removals = [Component::Occipital];
        let (mut backend, _) = removal_fixture(&root, &removals, 0);
        fs::write(&backend.paths.config_path, config_fixture()).unwrap();
        backend.inventory.save().unwrap();

        let archive = root.join("insula.zip");
        let candidate = b"#!/bin/sh\necho 'ck-insula fixture-version'\n";
        let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        zip.start_file("ck-insula", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(candidate).unwrap();
        zip.finish().unwrap();
        let target = components::host_alpha_target();
        backend.artifacts = ReleaseArtifactSource::from_index(
            serde_json::from_value(json!({
                "schema": 1,
                "channel": "alpha",
                "generated_at_ms": 0,
                "components": {"insula": {"release": "fixture", "assets": {
                    target.label(): {"ck-insula": {
                        "url": format!("file://{}", archive.display()),
                        "sha256": components::digest_file(&archive).unwrap(),
                        "bytes": fs::metadata(&archive).unwrap().len(),
                        "reports": "fixture-version"
                    }}
                }}}
            }))
            .unwrap(),
            target,
        );

        let mut rescan = fs::OpenOptions::new()
            .append(true)
            .open(&backend.executable)
            .unwrap();
        // After the removal the only remaining copy of this archive's binary
        // must be the fetched candidate, not an already installed file.
        writeln!(rescan, "test ! -e bin/ck-insula || exit 5\nrm insula.zip").unwrap();
        drop(rescan);
        let mut plan = removal_plan(&removals);
        plan.operations.insert(
            0,
            SetupOperation::InstallComponent {
                component: Component::Insula,
            },
        );

        backend.execute_transactions(&plan, false).unwrap();

        assert!(!archive.exists());
        assert!(!root.join("bin/ck-occipital").exists());
        assert_eq!(fs::read(root.join("bin/ck-insula")).unwrap(), candidate);
    }

    fn choice_observation(installed: &[Component]) -> SetupObserved {
        let mut observed = SetupObserved::unconfigured_current_host();
        for component in [Component::Core, Component::Claustrum]
            .into_iter()
            .chain(installed.iter().copied())
        {
            observed
                .components
                .insert(component, ComponentState::Correct);
        }
        observed
    }

    fn add_choice_installs(
        root: &ScratchDir,
        backend: &mut SetupBackend,
        plan: &mut SetupPlan,
        additions: &[Component],
    ) {
        use std::io::Write;

        let target = components::host_alpha_target();
        let mut releases = Map::new();
        for &component in additions {
            let id = component.module_id().unwrap();
            let binary = components::module_program(component).unwrap();
            let archive = root.join(format!("{id}.zip"));
            let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
            zip.start_file(binary, zip::write::SimpleFileOptions::default())
                .unwrap();
            writeln!(zip, "#!/bin/sh\necho '{binary} fixture-version'").unwrap();
            zip.finish().unwrap();
            releases.insert(
                component.label().into(),
                json!({
                    "release": "fixture", "assets": {target.label(): {binary: {
                        "url": format!("file://{}", archive.display()),
                        "sha256": components::digest_file(&archive).unwrap(),
                        "bytes": fs::metadata(&archive).unwrap().len(),
                        "reports": "fixture-version"
                    }}}
                }),
            );
            plan.operations.extend([
                SetupOperation::InstallComponent { component },
                SetupOperation::ConfigureComponent { component },
            ]);
            if component == Component::Engram {
                plan.operations
                    .push(SetupOperation::GrantComponentVault { component });
            }
            plan.operations
                .push(SetupOperation::RescanComponent { component });
        }
        backend.artifacts = ReleaseArtifactSource::from_index(
            serde_json::from_value(json!({
                "schema": 1, "channel": "alpha", "generated_at_ms": 0, "components": releases
            }))
            .unwrap(),
            target,
        );
    }

    fn stage_choice_install_on_rescan(backend: &SetupBackend, installing: Component, fails: bool) {
        use std::io::Write;

        let id = installing.module_id().unwrap();
        let mut script = fs::OpenOptions::new()
            .append(true)
            .open(&backend.executable)
            .unwrap();
        // Model the daemon loading the new entry even when the rescan reports an error.
        writeln!(
            script,
            "\
if [ -f bin/ck-{id} ]; then
  printf '%s\\n' {id} > staged-module
  cp staged-module staged-once
  {}
elif [ -f staged-module ]; then
  mv staged-module retired
else
  printf '%s\\n' occipital > retired
fi",
            if fails {
                "echo 'injected install rescan failure' >&2; exit 1"
            } else {
                ":"
            }
        )
        .unwrap();
    }

    fn choice_stream(root: &ScratchDir) -> crate::setup::presentation::SetupStream {
        let out = fs::File::create(root.join("stream.jsonl")).unwrap();
        let stream = crate::setup::presentation::SetupStream::new(out, None, false, false);
        stream.defer_stop_for_choice();
        stream.start(None);
        stream
    }

    fn wire_events(root: &ScratchDir) -> Vec<Value> {
        fs::read_to_string(root.join("stream.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn assert_choice_module_absent(backend: &SetupBackend, component: Component) {
        for path in components::installation_binary_paths(component, &backend.paths.binary_home) {
            assert!(!path.exists(), "{} still exists", path.display());
            for kind in components::OWNED_BINARY_KINDS {
                assert!(!backend.inventory.owns_path(kind, &path));
            }
        }
        let (_, config) = subc_jsonc::read_document(&backend.paths.config_path).unwrap();
        let id = component.module_id().unwrap();
        assert!(config["modules"].get(id).is_none());
        assert!(!read_roster(backend.paths.config_path.parent().unwrap()).contains_key(id));
        assert!(
            !crate::setup::install_journal::Journal::exists(backend.inventory.manifest()).unwrap()
        );
    }

    fn choice_fixture(root: &ScratchDir, installed: &[Component]) -> SetupBackend {
        let (mut backend, _) = removal_fixture(root, &[Component::Occipital], 0);
        let mut roster = read_roster(root.path());
        let modules = installed
            .iter()
            .map(|&component| {
                let id = component.module_id().unwrap();
                roster.entry(id.into()).or_insert_with(|| {
                    for path in
                        components::installation_binary_paths(component, &backend.paths.binary_home)
                    {
                        seed_binary(&mut backend, &path, "managed-binary", id.as_bytes());
                    }
                    SimulatedModule {
                        enabled: true,
                        running_image: Some(id.as_bytes().to_vec()),
                        polls_before_exit: 0,
                    }
                });
                (
                    id.into(),
                    json!({"program": format!("ck-{id}"), "registration_channel": true}),
                )
            })
            .collect::<Map<_, _>>();
        write_roster(root.path(), &roster);
        fs::write(
            &backend.paths.config_path,
            json!({"version": 1, "modules": modules}).to_string(),
        )
        .unwrap();
        backend.inventory.save().unwrap();
        backend
    }

    fn fail_choice_install(
        root: &ScratchDir,
        installed: &[Component],
        installing: Component,
    ) -> SetupBackend {
        use crate::setup::presentation::{emit, SetupEvent};

        let mut backend = choice_fixture(root, installed);
        let mut plan = removal_plan(&[Component::Occipital]);
        add_choice_installs(root, &mut backend, &mut plan, &[installing]);
        stage_choice_install_on_rescan(&backend, installing, true);
        let request = SetupRequest::install(vec![installing]);
        let stream = choice_stream(root);
        stream.with_test_events(|| {
            let result = backend.apply_choice_plan(&plan, &request, &choice_observation(installed), &|| stream.stopping());
            assert!(matches!(result, Err(SetupApplyError::Step(ref error)) if error.ends_with("injected install rescan failure")), "{result:?}");
            emit(SetupEvent::Summary { settings_path: backend.paths.config_path.clone() });
        });
        assert_eq!(stream.finish(1), 1);
        assert_choice_module_absent(&backend, Component::Occipital);
        assert_choice_module_absent(&backend, installing);
        assert_eq!(
            fs::read_to_string(root.join("staged-once")).unwrap().trim(),
            installing.module_id().unwrap()
        );
        backend
    }

    #[test]
    fn setup_removal_keeps_removal_and_grant_when_install_fails() {
        let root = ScratchDir::new("choose-mixed-failure");
        fail_choice_install(&root, &[Component::Occipital], Component::Engram);

        assert_eq!(fs::read(root.join("engram-grant")).unwrap(), b"granted");
        let events = wire_events(&root);
        let tail = &events[events.len() - 4..];
        assert_eq!(tail[0]["type"], "part");
        assert_eq!(tail[0]["component"], "engram");
        assert_eq!(tail[0]["state"], "failed");
        assert_eq!(tail[1]["type"], "summary_note");
        assert_eq!(tail[1]["kind"], "text");
        assert!(tail[1]["text"]
            .as_str()
            .unwrap()
            .starts_with("Data and settings for Chat Views (occipital) stay"));
        assert_eq!(tail[2]["type"], "summary");
        assert_eq!(tail[3]["type"], "end");
        assert_eq!(tail[3]["exit_code"], 1);
        assert!(events[..events.len() - 4]
            .iter()
            .any(|event| event["type"] == "part"
                && event["component"] == "occipital"
                && event["state"] == "done"));
    }

    #[test]
    fn setup_removal_reports_the_original_gap_when_repair_fails() {
        let root = ScratchDir::new("choose-gap-repair-failure");
        let backend = fail_choice_install(
            &root,
            &[Component::Occipital, Component::Plexus],
            Component::Entorhinal,
        );
        let roster = read_roster(root.path());
        assert_eq!(
            roster.keys().map(String::as_str).collect::<Vec<_>>(),
            ["plexus"]
        );
        assert!(roster["plexus"].enabled);
        assert_eq!(
            roster["plexus"].running_image.as_deref(),
            Some(b"plexus".as_slice())
        );
        let (_, config) = subc_jsonc::read_document(&backend.paths.config_path).unwrap();
        assert_eq!(
            config["modules"],
            json!({"plexus": {"program": "ck-plexus", "registration_channel": true}})
        );
        for path in
            components::installation_binary_paths(Component::Plexus, &backend.paths.binary_home)
        {
            assert_eq!(fs::read(&path).unwrap(), b"plexus");
            assert!(backend.inventory.owns_path("managed-binary", &path));
        }
        let events = wire_events(&root);
        let notes: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "summary_note")
            .collect();
        assert_eq!(notes.len(), 2);
        let gap_note = notes[1]["text"].as_str().unwrap();
        assert!(gap_note.contains("(plexus) still needs "));
        assert!(gap_note.contains("(entorhinal), which isn't installed."));
        assert_eq!(events[events.len() - 2]["type"], "summary");
    }

    #[test]
    fn setup_removal_stop_undoes_the_staged_install_but_keeps_the_removal() {
        let root = ScratchDir::new("choose-stop-staged-install");
        let installed = [Component::Occipital];
        let additions = [Component::Entorhinal, Component::Engram];
        let mut backend = choice_fixture(&root, &installed);
        let mut plan = removal_plan(&installed);
        add_choice_installs(&root, &mut backend, &mut plan, &additions);
        stage_choice_install_on_rescan(&backend, additions[0], false);
        let stream = choice_stream(&root);
        let stopping = || {
            if !stream.stopping() && root.join("staged-module").is_file() {
                assert!(root.join("bin/ck-entorhinal").is_file());
                assert!(!root.join("bin/ck-occipital").exists());
                stream.read_commands(b"{\"type\":\"stop\"}\n".as_slice(), true, |defer| {
                    assert!(defer)
                });
            }
            stream.stopping()
        };

        let result = stream.with_test_events(|| {
            backend.apply_choice_plan(
                &plan,
                &SetupRequest::install(additions.to_vec()),
                &choice_observation(&installed),
                &stopping,
            )
        });

        assert!(
            matches!(result, Err(SetupApplyError::Interrupted)),
            "{result:?}"
        );
        for component in installed.into_iter().chain(additions) {
            assert_choice_module_absent(&backend, component);
        }
        assert!(!root.join("engram-grant").exists());
        let events = wire_events(&root);
        assert_eq!(events.last().unwrap()["type"], "stopping");
        assert!(events
            .iter()
            .any(|event| event["component"] == "occipital" && event["state"] == "done"));
        assert_eq!(stream.finish(130), 130);
        let events = wire_events(&root);
        assert_eq!(events[events.len() - 2]["type"], "stopping");
        assert_eq!(events.last().unwrap()["type"], "end");
        assert_eq!(events.last().unwrap()["exit_code"], 130);
    }

    #[test]
    fn setup_removal_stop_after_rescan_still_undoes_the_removal() {
        let root = ScratchDir::new("choose-stop-after-removal-rescan");
        let (mut backend, _) = removal_undo_fixture(&root);
        forward_rescan_retires(&backend, &["cerebellum", "occipital"], true);
        let stream = choice_stream(&root);
        let stopping = || {
            if root.join("retired").is_file() {
                stream.stop_choice();
            }
            stream.stopping()
        };

        let result = stream.with_test_events(|| {
            backend.apply_choice_plan(
                &removal_plan(&UNDO_PARTS),
                &SetupRequest::install(Vec::new()),
                &choice_observation(&[
                    Component::Core,
                    Component::Claustrum,
                    Component::Cingulate,
                    Component::Entorhinal,
                    Component::Cerebellum,
                    Component::Occipital,
                    Component::Insula,
                ]),
                &stopping,
            )
        });

        assert!(
            matches!(result, Err(SetupApplyError::Interrupted)),
            "{result:?}"
        );
        assert_restored_removal_state(root.path());
        assert_eq!(wire_events(&root).last().unwrap()["type"], "stopping");
        assert_eq!(stream.finish(130), 130);
    }

    #[test]
    fn setup_removal_on_windows_waits_for_exit_after_stop_acknowledgement() {
        let root = ScratchDir::new("setup-remove-windows-stop");
        let removals = [Component::Occipital];
        let (mut backend, commands) = removal_fixture(&root, &removals, 1);
        backend.platform = RuntimePlatform::Windows;
        fs::write(&backend.paths.config_path, config_fixture()).unwrap();
        backend.inventory.save().unwrap();

        backend
            .execute_transactions(&removal_plan(&removals), false)
            .unwrap();

        assert_eq!(*commands.borrow(), ["stop occipital", "stopped occipital"]);
        assert!(!root.join("bin/ck-occipital").exists());
        assert_eq!(
            fs::read_to_string(root.join("rescans")).unwrap(),
            "rescan\n"
        );
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::*;

    #[test]
    fn setup_confirmation_ignores_transient_release_text_but_not_target_changes() {
        let mut prior = SetupObserved::unconfigured_current_host();
        prior.releases.insert(
            Component::Aft,
            ReleaseAvailability::Unresolvable {
                reason: "rate limited".into(),
            },
        );
        let request = SetupRequest::install(vec![]);
        let plan = crate::setup::plan_setup(&prior, &request);
        let mut current = prior.clone();
        current.releases.insert(
            Component::Aft,
            ReleaseAvailability::Unresolvable {
                reason: "request timed out".into(),
            },
        );
        let proposed = crate::setup::plan_setup(&current, &request);
        assert!(matches_confirmed_setup(&prior, &current, &proposed, &plan));
        current
            .components
            .insert(Component::Core, ComponentState::Correct);
        let proposed = crate::setup::plan_setup(&current, &request);
        assert!(!matches_confirmed_setup(&prior, &current, &proposed, &plan));
    }
}
