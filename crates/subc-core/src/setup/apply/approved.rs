//! Setup while settings protection is on.
//!
//! The service then uses only what was approved, so the ordinary order, one
//! part after the other with a rescan each, would ask once per module and stop
//! at the first rescan. Here everything is written first and approved with one
//! question, and only then do the modules start, one after the other:
//!
//! - Without an approval, every file goes back to what it was. Nothing has been
//!   stopped or started by then.
//! - Before approval, a part's failed step takes its changes back and leaves
//!   it out of the question. After approval, a part that doesn't start keeps
//!   its approved entry and program for the next run.

use super::{
    journal::{check_stop, module_image_build, uses_vault},
    *,
};
use crate::setup::{
    install_journal::{activation, system::SystemRecovery, JournalKind},
    local_mcp::{self, BeforeApproval},
    owner_control::protection::{Approval, Protection, SETTINGS_MOVED, WAITS},
    presentation,
};

mod changes;

/// The mutating operations of a plan, sorted by when they can run.
#[derive(Default)]
pub(super) struct Work {
    pub groups: BTreeMap<Component, Vec<SetupOperation>>,
    pub removals: BTreeSet<Component>,
    pub message_plane: Vec<SetupOperation>,
    pub monitor: Option<bus_monitoring::BusTarget>,
    pub local_mcp: bool,
    pub proxy: Option<proxy_setting::NewProxy>,
}

/// The adapter for local MCP servers, downloaded before the question.
struct StagedAdapter {
    programs: local_mcp::Fetched,
    /// Its entry is part of what gets approved.
    new_entry: bool,
}

#[cfg(all(test, unix))]
#[test]
fn setup_protected_staging_stops_when_a_locked_part_fails() {
    let root = cortexkit_test_support::ScratchDir::new("setup-protected-required-part");
    let mut backend = super::tests::backend_without_user_manager(&root);
    for component in [Component::Claustrum, Component::Account] {
        let mut work = Work {
            groups: BTreeMap::from([(
                component,
                vec![SetupOperation::WriteModuleSettings {
                    component,
                    path: root.join("unused.jsonc"),
                }],
            )]),
            ..Default::default()
        };
        let core = CoreWaits {
            settings: Vec::new(),
            restart: false,
            verify: false,
        };
        let Err(error) =
            backend.stage_for_approval(&core, &mut work, true, &mut None, &mut None, &|| false)
        else {
            panic!("a required part's failure was ignored: {component}");
        };
        assert!(error.contains("no module settings writer"), "{error}");
        assert!(!backend.inventory.transaction_is_open());
        assert!(!backend.part_install_failed(component));
    }
}

#[cfg(all(test, unix))]
#[test]
fn setup_protected_staging_removes_the_failed_part_from_the_approval() {
    let root = cortexkit_test_support::ScratchDir::new("setup-protected-part-refusal");
    let mut backend = super::tests::backend_without_user_manager(&root);
    let failed = Component::Occipital;
    let kept = Component::Engram;
    let mut work = Work {
        groups: BTreeMap::from([
            (
                failed,
                vec![
                    SetupOperation::ConfigureComponent { component: failed },
                    SetupOperation::WriteModuleSettings {
                        component: failed,
                        path: root.join("occipital.jsonc"),
                    },
                ],
            ),
            (
                kept,
                vec![SetupOperation::ConfigureComponent { component: kept }],
            ),
        ]),
        ..Default::default()
    };
    let core = CoreWaits {
        settings: Vec::new(),
        restart: false,
        verify: false,
    };
    let starts = backend
        .stage_for_approval(&core, &mut work, true, &mut None, &mut None, &|| false)
        .unwrap();
    assert_eq!(
        starts
            .iter()
            .filter_map(|start| start.component)
            .collect::<Vec<_>>(),
        [kept]
    );
    assert!(backend.part_install_failed(failed));
    let settings = std::fs::read_to_string(&backend.paths.config_path).unwrap();
    assert!(!settings.contains("ck-occipital"), "{settings}");
    assert!(settings.contains("ck-engram"), "{settings}");
    backend
        .inventory
        .undo_transaction(&mut crate::setup::install_journal::bootstrap::FileRecovery)
        .unwrap();
}

/// What a module needs after its approval.
#[derive(Default)]
struct Start {
    component: Option<Component>,
    /// Grants and keys of the vault that couldn't run before, because this run
    /// starts the vault, too.
    vault_steps: Vec<SetupOperation>,
    registers_host: bool,
    enable: bool,
    prior: Option<activation::Prior>,
    operations: Vec<SetupOperation>,
}

enum StageError {
    Shared(String),
    Part(Component, String),
    UnsupportedEngine(crate::setup::SynapseBackendCheck, String),
}

impl From<String> for StageError {
    fn from(error: String) -> Self {
        Self::Shared(error)
    }
}

macro_rules! recovery {
    ($backend:expr) => {
        SystemRecovery {
            module_control: $backend.module_control.clone(),
            lifecycle: Default::default(),
            executable: &$backend.executable,
            connection: None,
            platform: $backend.platform,
            paths: &$backend.paths.runtime_paths,
            runner: &mut $backend.runner,
        }
    };
}

fn names(components: &[Component]) -> String {
    let names = components
        .iter()
        .map(|&component| presentation::part_plain_name(component))
        .collect::<Vec<_>>();
    match names.as_slice() {
        [] => String::new(),
        [name] => (*name).to_owned(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// What "Verify it's you" is about, announced before the service asks.
pub(super) fn question(added: &[Component], removed: &[Component], proxy: Option<&str>) -> String {
    if let Some(proxy) = proxy {
        if added.is_empty() && removed.is_empty() {
            return proxy_setting::question(proxy);
        }
        let modules = question(added, removed, None);
        let modules = modules.trim_end_matches('.');
        return format!("{modules}, and to use the proxy {proxy}.");
    }
    match (added, removed) {
        ([], []) => "Verify it's you, so that setup can repair CortexKit's settings.".into(),
        (added, []) => format!("Verify it's you to add {} to CortexKit.", names(added)),
        ([], removed) => format!(
            "Verify it's you to remove {} from CortexKit.",
            names(removed)
        ),
        (added, removed) => format!(
            "Verify it's you to add {} to CortexKit and to remove {}.",
            names(added),
            names(removed)
        ),
    }
}

impl SetupBackend {
    /// Whether the settings files count only after an approval. A service that
    /// isn't running is asked through its store on disk.
    pub(super) fn protection_is_on(&self) -> bool {
        #[cfg(feature = "test-support")]
        // The approval fixture speaks settings control but still uses the
        // existing stubs for the runtime, vault, and message bus.
        if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some_and(|mode| mode != "except-settings") {
            return false;
        }
        let Some(control) = &self.module_control else {
            return false;
        };
        if let Some(protection) = self
            .runtime_status
            .live
            .then(|| control.protection())
            .flatten()
        {
            return protection == Protection::On;
        }
        crate::setup::owner_control::read_store_body(&self.paths.runtime_paths.config_store_root)
            .ok()
            .flatten()
            .is_some_and(|body| body["stamped"] == true)
    }

    /// No part of this run is unfinished.
    #[doc(hidden)]
    pub fn finished_everything(&self) -> bool {
        !self.unfinished
    }

    pub(super) fn execute_approved(
        &mut self,
        plan: &SetupPlan,
        mut work: Work,
        unchanged: Vec<Component>,
        removal_notes: &mut Vec<String>,
        vault_ready: &mut dyn FnMut() -> Result<(), String>,
        mut choice: Option<&mut ChoiceApply<'_>>,
    ) -> Result<(), String> {
        let stopping: &dyn Fn() -> bool =
            choice.as_ref().map_or(&|| false, |choice| choice.stopping);
        self.prepare_install_apply(plan)?;
        let core = work.groups.remove(&Component::Core).unwrap_or_default();
        // The app isn't a module, so nobody has to approve it here.
        let app = work.groups.remove(&Component::AlfonsoDesktop);
        let restart_planned = core
            .iter()
            .any(|operation| matches!(operation, SetupOperation::RestartRuntime { .. }));
        let mut core_waits = self.start_service(&core, stopping)?;

        // The vault answers now, unless this run has to set it up first.
        let vault_ran = !work.groups.contains_key(&Component::Claustrum);
        let mut offer_recovery = plan.validation.contains(&Component::Claustrum);
        let mut bus = None;
        if vault_ran {
            if std::mem::take(&mut offer_recovery) {
                self.vault_ready(vault_ready)?;
            }
            for operation in &work.message_plane {
                check_stop(stopping)?;
                match operation {
                    SetupOperation::ConfigureMessageHub => {}
                    SetupOperation::ConfigureMessageBus => {
                        bus = Some(
                            self.prepare_bus()
                                .inspect_err(|error| self.message_bus_failed(error))?,
                        );
                    }
                    _ => self.apply(operation)?,
                }
            }
        }

        // Check the downloads before staging anything for approval.
        self.prefetch_install_transactions(
            &mut work.groups,
            stopping,
            components::PrefetchInstall::Required,
        )?;
        let mut mcp = match self.fetch_local_mcp(work.local_mcp) {
            Ok(fetched) => fetched,
            Err(reason) => {
                self.local_mcp_failed(&reason);
                work.local_mcp = false;
                None
            }
        };
        let before = changes::Files::read(&self.paths.config_path);
        self.artifacts.keep_prefetched_for_restage(true);
        let staged = self.stage_for_approval(
            &core_waits,
            &mut work,
            vault_ran,
            &mut bus,
            &mut mcp,
            stopping,
        );
        self.artifacts.keep_prefetched_for_restage(false);
        let mut starts = staged?;

        // A module that runs already has only lost its entry.
        let added = starts
            .iter()
            .filter(|start| {
                start
                    .prior
                    .as_ref()
                    .is_none_or(activation::Prior::is_unconfigured)
            })
            .filter_map(|start| start.component)
            .filter(|component| {
                self.component_steps
                    .get(component)
                    .is_some_and(|steps| steps.added_module)
            })
            .collect::<Vec<_>>();
        let removed = work.removals.iter().copied().collect::<Vec<_>>();
        let control = self
            .module_control
            .clone()
            .ok_or("setup has no module-control session")?;
        let own = changes::Own::new(
            before,
            changes::Files::read(&self.paths.config_path),
            starts
                .iter()
                .filter_map(|start| start.component)
                .chain(work.removals.iter().copied())
                .chain((!core.is_empty()).then_some(Component::Core)),
            !work.message_plane.is_empty(),
            mcp.is_some(),
        );
        let mut waiting = 0;
        let config_path = &self.paths.config_path;
        let approval = control.approve_setup(
            &question(
                &added,
                &removed,
                work.proxy.as_ref().map(|proxy| proxy.address.as_str()),
            ),
            |row| own.owns_waiting_file(row, config_path),
            |view| {
                let review = own.review(view);
                if review.own {
                    Some(review.other)
                } else {
                    waiting = review.other.len();
                    None
                }
            },
        );
        let approved = match approval {
            Approval::Refused(reason) => {
                self.active_part = None;
                return self.not_approved(&reason, None);
            }
            Approval::SettingsMoved => {
                self.active_part = None;
                return self.not_approved(SETTINGS_MOVED, Some("Run ck setup again."));
            }
            Approval::Waits => {
                self.inventory.commit_transaction(&mut recovery!(self))?;
                return self.leave_for_the_card(&starts, &removed);
            }
            Approval::Nothing => false,
            Approval::Approved { restart_required } => {
                core_waits.restart |= restart_required;
                true
            }
        };
        self.inventory.commit_transaction(&mut recovery!(self))?;
        presentation::log(if approved {
            "The settings files were approved."
        } else if waiting > 0 {
            "The settings files hold other changes, which Setup left alone."
        } else {
            "The settings files hold nothing new."
        });
        if waiting > 0 {
            waiting_note(waiting);
        }

        if let Some(proxy) = &work.proxy {
            proxy.announce(!(core_waits.restart || restart_planned));
        }
        if core_waits.restart || restart_planned {
            self.in_transaction(|backend| backend.write_runtime_transaction(false))?;
            crate::cli_output::println!("  restarted the service");
        }
        if !removed.is_empty() {
            self.remove_programs(&work.removals)?;
            self.note_removals(&work.removals, removal_notes);
            if let Some(choice) = &mut choice {
                choice
                    .installed
                    .retain(|component| !work.removals.contains(component));
            }
        }

        // Only the start steps are still reversible; the entries are approved.
        if core_waits.verify {
            self.active_part = Some(Component::Core);
            self.in_transaction(|backend| {
                backend.verify_transaction(
                    Component::Core,
                    false,
                    plan.validation.contains(&Component::Core),
                    false,
                )
            })?;
            self.complete_part(Component::Core, &core);
        }
        if !vault_ran {
            let vault = starts
                .iter()
                .position(|start| start.component == Some(Component::Claustrum))
                .map(|index| starts.remove(index));
            if let Some(vault) = vault {
                self.start_approved(vault, plan, &mut choice, stopping)?;
            }
            if std::mem::take(&mut offer_recovery) {
                self.vault_ready(vault_ready)?;
            }
            for operation in &work.message_plane {
                check_stop(stopping)?;
                self.apply_message_plane_step(operation, stopping)?;
            }
        } else if let Some(bus) = bus {
            self.activate_bus(bus)
                .inspect_err(|error| self.message_bus_failed(error))?;
        }
        for start in starts {
            self.start_approved(start, plan, &mut choice, stopping)?;
        }
        self.start_local_mcp(work.local_mcp, mcp);
        if let Some(operations) = app {
            if !self.part_install_failed(Component::AlfonsoDesktop) {
                self.install_approved_app(&operations, stopping)?;
            }
        }
        if let Some(target) = &work.monitor {
            // This entry isn't one of CortexKit's own, so it waits for a card
            // of its own and doesn't hold up the modules.
            check_monitor_ownership(&self.inventory, target)?;
            self.monitor_nats_after_commit(target, &mut bus_monitoring::CkBusCommand)?;
        }
        self.finish_unchanged_parts(unchanged)
    }

    fn install_approved_app(
        &mut self,
        operations: &[SetupOperation],
        stopping: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        let component = Component::AlfonsoDesktop;
        self.active_part = Some(component);
        presentation::working(component, presentation::working_phrase(operations));
        let result = self.try_transaction(|backend| {
            operations.iter().try_for_each(|operation| {
                check_stop(stopping)?;
                backend.apply(operation)
            })?;
            check_stop(stopping)
        })?;
        match result {
            Ok(()) => {
                self.finish_part(component, operations);
            }
            Err(error) if !stopping() && !failure::stops_setup(component, &error) => {
                self.note_failed_install(component, &error);
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn vault_ready(
        &mut self,
        vault_ready: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        vault_ready().inspect_err(|_| self.active_part = Some(Component::Claustrum))
    }

    /// Run `step` in a transaction of its own, and undo it if it fails.
    fn in_transaction(
        &mut self,
        step: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        self.try_transaction(step)?
    }

    /// The inner error is safe to handle as a part failure; the outer error
    /// means the transaction itself could not be opened or closed safely.
    fn try_transaction(
        &mut self,
        step: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<Result<(), String>, String> {
        self.inventory.start_transaction()?;
        match step(self) {
            Ok(()) => {
                self.inventory.commit_transaction(&mut recovery!(self))?;
                Ok(Ok(()))
            }
            Err(error) => {
                self.inventory
                    .undo_transaction(&mut recovery!(self))
                    .map_err(|undo| format!("{error}; install recovery stopped: {undo}"))?;
                Ok(Err(error))
            }
        }
    }

    /// Everything of CortexKit's own part that isn't in a settings file: its
    /// programs, and a service that has to run before it can ask anybody.
    fn start_service(
        &mut self,
        core: &[SetupOperation],
        stopping: &dyn Fn() -> bool,
    ) -> Result<CoreWaits, String> {
        let (later, now): (Vec<_>, Vec<_>) = core.iter().cloned().partition(|operation| {
            matches!(
                operation,
                SetupOperation::ConfigureComponent { .. }
                    | SetupOperation::RescanComponent { .. }
                    | SetupOperation::EnableComponent { .. }
                    | SetupOperation::RestartRuntime { .. }
            )
        });
        let waits = CoreWaits {
            settings: later,
            restart: false,
            verify: !core.is_empty(),
        };
        if core.is_empty() {
            return Ok(waits);
        }
        self.active_part = Some(Component::Core);
        presentation::working(Component::Core, presentation::working_phrase(core));
        if now.is_empty() {
            return Ok(waits);
        }
        if self.platform == RuntimePlatform::Macos {
            let status = runtime::observe(self.platform, &mut self.runner)?;
            crate::setup::install_journal::registration::refuse_stopped_launch_agent(
                self.platform,
                status,
            )?;
        }
        self.in_transaction(|backend| {
            for operation in &now {
                check_stop(stopping)?;
                backend.apply(operation)?;
            }
            Ok(())
        })?;
        Ok(waits)
    }

    /// How each module runs before its files change. Afterwards its process
    /// can't be matched to its program any more.
    fn capture_starts(&mut self, groups: &BTreeMap<Component, Vec<SetupOperation>>) -> Vec<Start> {
        groups
            .iter()
            .map(|(&component, operations)| {
                let enable = operations
                    .iter()
                    .any(|operation| matches!(operation, SetupOperation::EnableComponent { .. }));
                let prior = component.module_id().filter(|_| enable).and_then(|module| {
                    let target = self.module_target(component, module).ok()?;
                    let mut recovery = recovery!(self);
                    let captured =
                        activation::capture(&mut recovery.control(&target, None), Some(module));
                    captured
                        .inspect_err(|error| presentation::log(format!("{module}: {error}")))
                        .ok()
                });
                Start {
                    component: Some(component),
                    enable,
                    prior,
                    operations: operations.clone(),
                    ..Start::default()
                }
            })
            .collect()
    }

    fn stage_for_approval(
        &mut self,
        core: &CoreWaits,
        work: &mut Work,
        vault_ran: bool,
        bus: &mut Option<bus::Staged>,
        mcp: &mut Option<StagedAdapter>,
        stopping: &dyn Fn() -> bool,
    ) -> Result<Vec<Start>, String> {
        loop {
            check_stop(stopping)?;
            let mut starts = self.capture_starts(&work.groups);
            self.inventory.start_transaction()?;
            let result = self
                .stage(core, work, &mut starts, vault_ran, bus, mcp)
                .and_then(|()| check_stop(stopping).map_err(StageError::Shared));
            let (component, error, unsupported) = match result {
                Ok(()) => return Ok(starts),
                Err(StageError::Shared(error)) => return Err(self.put_back(error)?),
                Err(StageError::Part(component, error)) => (component, error, None),
                Err(StageError::UnsupportedEngine(check, reason)) => {
                    (Component::Synapse, reason, Some(check))
                }
            };
            let error = self.put_back(error)?;
            check_stop(stopping)?;
            if failure::stops_setup(component, &error) {
                return Err(error);
            }
            // Nothing has been approved or started. Undo the whole journal
            // and stage the survivors once more without the failed part.
            for part in work.groups.keys().chain(work.removals.iter()) {
                self.component_steps.remove(part);
            }
            work.groups
                .remove(&component)
                .expect("failed part was staged");
            if let Some(check) = unsupported {
                self.remember_skipped_synapse(&check)?;
                self.component_steps
                    .entry(component)
                    .or_default()
                    .synapse_backend = Some(check);
                self.active_part = None;
                presentation::log(format!("Local AI Engine: {error}"));
                presentation::skipped(component, error);
            } else {
                self.note_failed_install(component, &error);
            }
        }
    }

    /// Write all files. Nothing the service runs is touched.
    fn stage(
        &mut self,
        core: &CoreWaits,
        work: &Work,
        starts: &mut [Start],
        vault_ran: bool,
        bus: &mut Option<bus::Staged>,
        mcp: &mut Option<StagedAdapter>,
    ) -> Result<(), StageError> {
        // The service recognises a genuine release by the list kept here.
        self.active_part = Some(Component::Core);
        self.publish_observed_index()?;
        for operation in &core.settings {
            if matches!(operation, SetupOperation::ConfigureComponent { .. }) {
                self.apply(operation)?;
            }
        }
        if let Some(proxy) = &work.proxy {
            proxy.write(&mut self.inventory)?;
        }
        for &component in &work.removals {
            self.active_part = Some(component);
            let change = config::plan_component_removal(
                &self.paths.config_path,
                component,
                &self.paths.binary_home,
                self.paths.claustrum_key_path.as_deref(),
            )?;
            config::apply_recorded(&change, &mut self.inventory)?;
        }
        for start in starts {
            let component = start.component.expect("every start has its part");
            self.active_part = Some(component);
            presentation::working(component, presentation::working_phrase(&start.operations));
            for operation in &start.operations {
                match operation {
                    SetupOperation::RescanComponent { .. }
                    | SetupOperation::EnableComponent { .. } => {}
                    SetupOperation::RegisterCerebellumNativeHost => start.registers_host = true,
                    operation if uses_vault(operation) && !vault_ran => {
                        start.vault_steps.push(operation.clone());
                    }
                    operation => {
                        self.apply(operation)
                            .map_err(|error| StageError::Part(component, error))?;
                        if matches!(
                            operation,
                            SetupOperation::InstallComponent {
                                component: Component::Synapse
                            }
                        ) {
                            // The probe needs the installed worker programs,
                            // but must happen before any settings are approved.
                            let check =
                                crate::setup::synapse::check_backend(&self.paths.binary_home);
                            if let Some(reason) = check.skip_reason() {
                                let reason = reason.to_owned();
                                return Err(StageError::UnsupportedEngine(check, reason));
                            }
                            crate::setup::synapse::forget_unsupported(&mut self.inventory);
                            self.component_steps
                                .entry(component)
                                .or_default()
                                .synapse_backend = Some(check);
                        }
                    }
                }
            }
        }
        self.active_part = Some(Component::Core);
        if vault_ran {
            if work
                .message_plane
                .contains(&SetupOperation::ConfigureMessageHub)
            {
                self.apply(&SetupOperation::ConfigureMessageHub)?;
            }
            if let Some(bus) = bus {
                self.with_bus(|backend, paths, server, connection| {
                    bus.write_entries(
                        paths,
                        server,
                        connection,
                        &mut backend.inventory,
                        &mut *backend.bus_control,
                    )
                })
                .inspect_err(|error| self.message_bus_failed(error))?;
            }
        }
        if let Some(fetched) = mcp {
            self.active_part = Some(Component::Plexus);
            self.with_local_mcp(|backend, install| {
                local_mcp::stage(install, &mut fetched.programs, &mut backend.inventory)
            })?;
        }
        self.active_part = None;
        Ok(())
    }

    fn put_back(&mut self, error: String) -> Result<String, String> {
        self.inventory
            .undo_transaction(&mut recovery!(self))
            .map_err(|undo| format!("{error}; install recovery stopped: {undo}"))?;
        let Some(component) = self.active_part else {
            return Ok(error);
        };
        let steps = self.component_steps.entry(component).or_default();
        if let Some(directory) = steps.failed_bootstrap_directory.take() {
            crate::cli_output::println!("{}", directory.rollback()?);
        }
        Ok(error)
    }

    fn not_approved(&mut self, reason: &str, action: Option<&str>) -> Result<(), String> {
        self.inventory
            .undo_transaction(&mut recovery!(self))
            .map_err(|undo| format!("{reason}; install recovery stopped: {undo}"))?;
        self.component_steps.clear();
        self.told = true;
        self.unfinished = true;
        let mut line = format!("{reason} Nothing was changed.");
        if let Some(action) = action {
            line.push(' ');
            line.push_str(action);
        }
        presentation::important(&line);
        presentation::emit(presentation::SetupEvent::HealthUnknown);
        Err(line)
    }

    fn leave_for_the_card(
        &mut self,
        starts: &[Start],
        removed: &[Component],
    ) -> Result<(), String> {
        for component in starts
            .iter()
            .filter_map(|start| start.component)
            .chain(removed.iter().copied())
        {
            presentation::limited(component, "waits for approval");
        }
        self.active_part = None;
        self.told = true;
        self.unfinished = true;
        presentation::important(WAITS);
        Err(WAITS.into())
    }

    /// The service has let go of the removed modules, so their files can go.
    fn remove_programs(&mut self, removals: &BTreeSet<Component>) -> Result<(), String> {
        self.inventory
            .start_transaction_with_kind(JournalKind::Removal)?;
        let mut removed = Ok(());
        for &component in removals {
            self.active_part = Some(component);
            presentation::working(component, "removing program files");
            removed = self.remove_component_binaries(component);
            if removed.is_err() {
                break;
            }
        }
        if let Err(error) = removed {
            self.inventory
                .undo_transaction(&mut recovery!(self))
                .map_err(|undo| format!("{error}; install recovery stopped: {undo}"))?;
            return Err(error);
        }
        self.inventory.commit_transaction(&mut recovery!(self))
    }

    /// Start one approved module and wait until it works.
    fn start_approved(
        &mut self,
        mut start: Start,
        plan: &SetupPlan,
        choice: &mut Option<&mut ChoiceApply<'_>>,
        stopping: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        check_stop(stopping)?;
        let component = start.component.expect("every start has its part");
        self.active_part = Some(component);
        if start.enable {
            presentation::working(component, "starting");
        }
        let prior = start.prior.take();
        let result = self.try_transaction(|backend| {
            for operation in &start.vault_steps {
                check_stop(stopping)?;
                backend.apply(operation)?;
            }
            if start.registers_host {
                backend.apply(&SetupOperation::RegisterCerebellumNativeHost)?;
            }
            if start.enable {
                backend.enable_approved(component, prior)?;
            }
            backend.verify_transaction(
                component,
                false,
                plan.validation.contains(&component),
                component == Component::Fusiform,
            )?;
            check_stop(stopping)
        })?;
        match result {
            Ok(()) => {
                if let Some(choice) = choice {
                    choice.installed.insert(component);
                }
                self.complete_part(component, &start.operations);
            }
            Err(error) if !stopping() && !failure::stops_setup(component, &error) => {
                if let Some(choice) = choice {
                    choice.installed.insert(component);
                }
                self.component_steps
                    .entry(component)
                    .or_default()
                    .start_failed = true;
                presentation::start_failed(component, &error);
                self.active_part = None;
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn enable_approved(
        &mut self,
        component: Component,
        prior: Option<activation::Prior>,
    ) -> Result<(), String> {
        let module = component
            .module_id()
            .expect("only modules are enabled by setup");
        let target = self.module_target(component, module)?;
        let build = module_image_build(&target)?;
        let mut recovery = recovery!(self);
        let mut control = recovery.control(&target, None);
        let prior = prior.unwrap_or_else(activation::Prior::unconfigured_module);
        if prior.live.as_ref().is_some_and(|live| live.build == build)
            && activation::Control::same_process(&mut control, Some(module), prior.live.as_ref())?
        {
            return Ok(());
        }
        let journal = self
            .inventory
            .transaction()
            .ok_or("module start has no install transaction")?
            .journal();
        let index =
            activation::prepare_with_before(journal, &target, Some(module), prior, Some(build))?;
        let step = journal.step(index);
        let needs_request = !activation::verify(step, &mut control).unwrap_or(false);
        let steps = self.component_steps.entry(component).or_default();
        super::journal::check_module_start(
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
        let reported = if steps.health_problem.is_none() {
            control.reported_module_build(module)
        } else {
            None
        };
        journal.done_with_build(index, reported)
    }

    fn with_bus<T>(
        &mut self,
        run: impl FnOnce(&mut Self, &bus::BusPaths<'_>, &Path, &Path) -> Result<T, String>,
    ) -> Result<T, String> {
        let nats_dir = self.paths.data_dir.join("nats");
        let config_path = self.paths.config_path.clone();
        let program = |name| {
            self.paths
                .binary_home
                .join(components::platform_binary(name))
        };
        let (ck_bus, ck_auth, server) = (
            program("ck-bus"),
            self.auth_path(),
            program("ck-nats-server"),
        );
        let paths = bus::BusPaths {
            nats_dir: &nats_dir,
            config_path: &config_path,
            ck_bus: &ck_bus,
            ck_auth: &ck_auth,
        };
        run(
            self,
            &paths,
            &server,
            &subc_daemon::bootstrap::connection_file_path(),
        )
    }

    fn prepare_bus(&mut self) -> Result<bus::Staged, String> {
        self.with_bus(|backend, paths, _, _| {
            bus::prepare_staged(
                paths,
                &mut backend.inventory,
                &mut *backend.runner,
                &mut *backend.bus_control,
                std::thread::sleep,
            )
        })
    }

    fn activate_bus(&mut self, staged: bus::Staged) -> Result<(), String> {
        let outcome = self.with_bus(|backend, paths, server, connection| {
            staged.activate(
                paths,
                server,
                connection,
                &mut backend.inventory,
                &mut *backend.bus_control,
            )
        })?;
        self.note_bus_outcome(outcome);
        Ok(())
    }

    fn with_local_mcp<T>(
        &mut self,
        run: impl FnOnce(&mut Self, &local_mcp::Install<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let target = self.artifacts.target();
        let index = self.artifacts.loaded_index()?.clone();
        let (binary_home, config_path) = (
            self.paths.binary_home.clone(),
            self.paths.config_path.clone(),
        );
        run(
            self,
            &local_mcp::Install {
                index: &index,
                target,
                binary_home: &binary_home,
                config_path: &config_path,
                health_deadline: local_mcp::HEALTH_DEADLINE,
            },
        )
    }

    /// An adapter that is there whole is replaced in the ordinary way later. What
    /// is missing has to be there before the question.
    fn fetch_local_mcp(&mut self, wanted: bool) -> Result<Option<StagedAdapter>, String> {
        if !wanted {
            return Ok(None);
        }
        let before = local_mcp::before_approval(
            &self.paths.config_path,
            &self.paths.binary_home,
            self.artifacts.target(),
        )?;
        if before == BeforeApproval::Nothing {
            return Ok(None);
        }
        self.with_local_mcp(|backend, install| {
            Ok(Some(StagedAdapter {
                programs: local_mcp::fetch(install, &backend.inventory)?,
                new_entry: before == BeforeApproval::ProgramsAndEntry,
            }))
        })
    }

    fn start_local_mcp(&mut self, wanted: bool, staged: Option<StagedAdapter>) {
        // The service knows an entry that was there before, and may be trying to
        // start it already. The ordinary way stops it first.
        let Some(fetched) = staged
            .filter(|staged| staged.new_entry)
            .map(|staged| staged.programs)
        else {
            if wanted {
                self.install_local_mcp();
            }
            return;
        };
        let started = self.with_local_mcp(|backend, install| {
            local_mcp::start_staged(
                install,
                fetched,
                &mut backend.inventory,
                &mut recovery!(backend),
            )
        });
        match started {
            Ok(()) => {
                crate::cli_output::println!("  installed the programs for local MCP servers");
            }
            Err(reason) => self.local_mcp_failed(&reason),
        }
    }
}

fn waiting_note(count: usize) {
    let line = if count == 1 {
        "1 change to CortexKit's settings waits for your approval.".into()
    } else {
        format!("{count} changes to CortexKit's settings wait for your approval.")
    };
    presentation::emit_with_stream(
        presentation::SetupEvent::SummaryNote {
            line: format!(
                "{line} Look at {} with ck config plan.",
                if count == 1 { "it" } else { "them" }
            ),
        },
        presentation::SetupEvent::StreamNote {
            kind: "settings_approval_waiting",
            line,
            lines: vec![],
        },
    );
}

/// What of CortexKit's own part has to wait for the approval.
pub(super) struct CoreWaits {
    settings: Vec<SetupOperation>,
    restart: bool,
    verify: bool,
}
