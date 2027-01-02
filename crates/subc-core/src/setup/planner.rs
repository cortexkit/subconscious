use std::collections::{BTreeMap, BTreeSet};

use super::{
    bus_monitoring::BusMonitoring,
    ckni::CkniState,
    components::{component_needs, has_checklist_build, needs_closure},
    conversion::{
        explicit_conversion_requires_confirmation, is_bare_setup, selected_components,
        REQUIRED_COMPONENTS,
    },
    model::{
        AlphaTarget, Component, ComponentState, CoreVersion, PlanOutcome, PlatformObservation,
        ReleaseAvailability, RuntimeState, SetupObserved, SetupOperation, SetupRequest,
        UpgradeObserved, UpgradeOperation, UpgradeState, UpgradeTarget,
    },
    presentation::part_name,
    text::checklist_part_names,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupPlan {
    pub operations: Vec<SetupOperation>,
    pub outcomes: Vec<PlanOutcome>,
    /// The final health roster, in dependency order.
    pub(crate) validation: Vec<Component>,
    /// Unix setup needs this extra permissions-only step when observation finds
    /// loose modes on app-specific directories or inventory-owned files.
    pub(crate) permission_repair: bool,
}

impl SetupPlan {
    pub fn is_authorized(&self) -> bool {
        self.blocking_outcome().is_none()
    }

    /// An explicitly requested setup target that cannot be installed is a
    /// failed request, not a successful partial setup followed by health waits.
    pub fn blocking_outcome(&self) -> Option<&PlanOutcome> {
        self.outcomes.iter().find(|outcome| {
            outcome.blocks_execution() || matches!(outcome, PlanOutcome::TargetRefused { .. })
        })
    }

    /// Counts planned operations and any implicit permissions repair.
    pub fn mutation_count(&self) -> usize {
        self.operations
            .iter()
            .filter(|operation| operation.mutates())
            .count()
            + usize::from(self.permission_repair)
    }

    pub fn configures_message_bus(&self) -> bool {
        self.operations
            .contains(&SetupOperation::ConfigureMessageBus)
    }

    #[doc(hidden)]
    pub fn checks_program_files(&self) -> bool {
        self.operations.iter().any(|op| {
            matches!(
                op,
                SetupOperation::CheckProgramFiles { .. }
                    | SetupOperation::RepairProgramFiles { .. }
            )
        })
    }

    /// The dry-run text an operator reads before consenting. `ck setup`
    /// prints this verbatim.
    pub fn render(&self) -> String {
        let mut rendered = String::from("setup plan:\n");
        for (index, operation) in self.operations.iter().enumerate() {
            rendered.push_str(&format!("  {}. {operation}\n", index + 1));
        }
        for outcome in &self.outcomes {
            rendered.push_str(&format!("  outcome: {outcome}\n"));
        }
        rendered
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupChecklistRow {
    pub component: Component,
    pub installed: bool,
    pub ticked: bool,
    pub locked: bool,
    /// Indexes of this part's direct needs among the offered rows.
    pub requires: Vec<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupChecklist {
    rows: Vec<SetupChecklistRow>,
    body: Vec<String>,
    installed: BTreeSet<Component>,
    offered: BTreeSet<Component>,
    locked: BTreeSet<Component>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SetupChoiceError {
    Refused(String),
    PlanChanged,
}

impl SetupChecklist {
    /// Build the question from an observation taken before any parts are selected.
    /// The caller checks that Core and Claustrum are installed before asking it.
    pub fn from_observed(observed: &SetupObserved) -> Self {
        let installed = checklist_installed(observed);
        // Even when Account has no release, it must appear as required. The
        // plan then explains why setup cannot proceed instead of omitting it.
        let locked = needs_closure(REQUIRED_COMPONENTS);
        let candidates: BTreeSet<_> = checklist_components()
            .filter(|&component| {
                installed.contains(&component)
                    || locked.contains(&component)
                    || (matches!(observed.platform, PlatformObservation::Supported(target)
                        if component == Component::Core || has_checklist_build(component, target))
                        && observed.release(component) == ReleaseAvailability::Available)
            })
            .collect();
        // Check the whole closure, even when an intermediate need is installed:
        // keeping a part from that chain may still require repairing a gap.
        let offered: BTreeSet<_> = candidates
            .iter()
            .copied()
            .filter(|&component| {
                installed.contains(&component) || needs_closure([component]).is_subset(&candidates)
            })
            .collect();
        let mut ticked = BTreeSet::new();
        let mut pending: Vec<_> = installed.union(&locked).copied().collect();
        while let Some(component) = pending.pop() {
            if offered.contains(&component) && ticked.insert(component) {
                pending.extend_from_slice(component_needs(component));
            }
        }

        let components: Vec<_> = checklist_components()
            .filter(|component| offered.contains(component))
            .collect();
        let mut body = Vec::new();
        let rows = components
            .iter()
            .map(|&component| {
                let mut requires = Vec::new();
                for need in component_needs(component) {
                    if let Some(index) = components.iter().position(|row| row == need) {
                        requires.push(index);
                    } else if installed.contains(&component) {
                        body.push(format!(
                            "{} needs {}, which isn't installed and can't be installed now.",
                            part_name(component),
                            part_name(*need)
                        ));
                    }
                }
                requires.sort_unstable();
                SetupChecklistRow {
                    component,
                    installed: installed.contains(&component),
                    ticked: ticked.contains(&component),
                    locked: locked.contains(&component),
                    requires,
                }
            })
            .collect();
        Self {
            rows,
            body,
            installed,
            offered,
            locked,
        }
    }

    pub fn rows(&self) -> &[SetupChecklistRow] {
        &self.rows
    }

    pub fn body(&self) -> &[String] {
        &self.body
    }

    pub fn validate(&self, chosen: &BTreeSet<Component>) -> Result<(), SetupChoiceError> {
        self.choice_refusal(chosen).map_or(Ok(()), |(sentence, _)| {
            Err(SetupChoiceError::Refused(sentence))
        })
    }

    pub(super) fn choice_refusal(
        &self,
        chosen: &BTreeSet<Component>,
    ) -> Option<(String, cortexkit_causes::Cause)> {
        use crate::causes::{self, setup as words};
        let refusal = |prefix: &str, parts: BTreeSet<Component>, definition| {
            let names = cortexkit_causes::Value::names(
                parts
                    .iter()
                    .take(cortexkit_causes::MAX_NAMES)
                    .map(|&part| super::presentation::part_name(part)),
                parts.len() as u64,
            );
            Some((
                format!("{prefix}: {}", checklist_part_names(&parts)),
                causes::new(definition).with_value("parts", names),
            ))
        };
        if !self.locked.is_subset(chosen) {
            let unlocked = self.locked.difference(chosen).copied().collect();
            return refusal(
                "These parts are always installed",
                unlocked,
                words::PARTS_ARE_NEEDED,
            );
        }
        if !chosen.is_subset(&self.offered) {
            let unavailable = chosen.difference(&self.offered).copied().collect();
            return refusal(
                "These parts can't be chosen now",
                unavailable,
                words::PARTS_CANNOT_BE_CHOSEN,
            );
        }
        let missing: BTreeSet<_> = chosen
            .iter()
            .flat_map(|&component| component_needs(component))
            .copied()
            .filter(|need| !chosen.contains(need))
            .collect();
        if !missing.is_empty() {
            return refusal(
                "Your selection is missing required parts",
                missing,
                words::PARTS_ARE_NEEDED,
            );
        }
        None
    }

    /// After validation, observe again for just the added parts. An empty request
    /// means there are no additions; use `SetupBackend::observe_checklist` for
    /// that observation since an ordinary empty install request selects all parts.
    pub fn request(&self, chosen: &BTreeSet<Component>) -> SetupRequest {
        SetupRequest::install(chosen.difference(&self.installed).copied().collect())
    }

    /// Plan against the fresh observation, without widening the answer to any
    /// optional part the person did not choose.
    pub fn plan(
        &self,
        observed: &SetupObserved,
        chosen: &BTreeSet<Component>,
    ) -> Result<SetupPlan, SetupChoiceError> {
        self.validate(chosen)?;
        if self.installed != checklist_installed(observed) {
            return Err(SetupChoiceError::PlanChanged);
        }
        let request = self.request(chosen);
        let mut plan = if request.optional_components.is_empty() {
            SetupPlan {
                operations: Vec::new(),
                outcomes: Vec::new(),
                validation: Vec::new(),
                permission_repair: false,
            }
        } else {
            plan_setup(observed, &request)
        };
        if plan.is_authorized() {
            plan.operations.extend(
                self.installed
                    .difference(chosen)
                    .map(|&component| SetupOperation::RemoveComponent { component }),
            );
        }
        Ok(plan)
    }
}

/// The parts the module checklist may offer, keep or remove. Alfonso Desktop
/// is installed and removed by setup's own desktop steps, never by the checklist.
fn checklist_components() -> impl Iterator<Item = Component> {
    Component::ALL
        .into_iter()
        .filter(|&component| component != Component::AlfonsoDesktop)
}

fn checklist_installed(observed: &SetupObserved) -> BTreeSet<Component> {
    checklist_components()
        .filter(|&component| observed.component_state(component) != ComponentState::Missing)
        .collect()
}

/// Plans setup only from observations. The dry-run bit belongs to execution,
/// not planning, which keeps a preview and an authorized execution equivalent
/// when they begin with the same observed state.
pub fn plan_setup(observed: &SetupObserved, request: &SetupRequest) -> SetupPlan {
    plan_setup_with_text(observed, request, false)
}

/// Build the same plan with notices phrased for an app instead of a terminal.
pub fn plan_setup_for_stream(observed: &SetupObserved, request: &SetupRequest) -> SetupPlan {
    plan_setup_with_text(observed, request, true)
}

pub(super) fn kept_account(plan: &SetupPlan) -> bool {
    plan.outcomes.iter().any(|outcome| {
        matches!(outcome, PlanOutcome::Noop { scope } if scope == ACCOUNT_ALREADY_CORRECT)
    })
}

const ACCOUNT_ALREADY_CORRECT: &str = "CortexKit account is already correct";

fn planned_components(observed: &SetupObserved, request: &SetupRequest) -> BTreeSet<Component> {
    let mut selected = selected_components(request);
    // The hardware result only excuses an automatic install. A person can
    // still add the engine explicitly, and existing installs still need setup.
    if is_bare_setup(request)
        && !request.choose
        && !request
            .installation_parts
            .as_ref()
            .is_some_and(|parts| parts.own_apps_only())
        && (observed.listed_synapse_is_known_unsupported || super::intel::engine_omitted(observed))
        && !observed.is_installed_for_selection(Component::Synapse)
    {
        selected.remove(&Component::Synapse);
    }
    selected
}

fn plan_setup_with_text(
    observed: &SetupObserved,
    request: &SetupRequest,
    stream: bool,
) -> SetupPlan {
    let mut plan = SetupPlan {
        operations: vec![SetupOperation::ObservePlatform],
        outcomes: Vec::new(),
        validation: Vec::new(),
        permission_repair: cfg!(unix) && observed.permissions_need_tightening && !request.uninstall,
    };

    let PlatformObservation::Supported(target) = &observed.platform else {
        if let PlatformObservation::Unsupported(target) = &observed.platform {
            plan.outcomes.push(PlanOutcome::UnsupportedPlatform {
                target: target.clone(),
            });
        }
        return plan;
    };

    if request.uninstall {
        return plan_uninstall(observed, plan);
    }

    if let Some(refusal) =
        super::intel::plan_refusal(observed, request, |part| needs_placement(observed, part))
    {
        plan.permission_repair = false;
        plan.outcomes.push(refusal);
        return plan;
    }

    if request
        .convert
        .is_some_and(|component| component != Component::Aft)
    {
        plan.outcomes.push(PlanOutcome::Refusal {
            reason: "explicit conversion is only available for AFT".into(),
        });
        return plan;
    }

    if let (Some(installed), Some(release)) = (
        &observed.installed_core_version,
        &observed.available_core_version,
    ) {
        if version_is_newer(installed, release) {
            plan.outcomes.push(PlanOutcome::Refusal {
                reason: observed.program_files.as_ref().map_or_else(
                    || downgrade_refusal("CortexKit service", installed, release, stream),
                    |(component, _)| format!("{} repair isn't available on a developer install: the CortexKit service ({installed}) is newer than the latest release ({release}).", component.repair_name()),
                ),
            });
            return plan;
        }
    }

    // Setup never replaces an Alfonso that it didn't install. Say so before
    // anything changes, even in a first install that could do its other parts:
    // the person asked for this app. An explicit request on Linux instead
    // compares the bytes and adopts an identical app.
    let app = Component::AlfonsoDesktop;
    if (request.first_install || !matches!(target, AlphaTarget::LinuxX64 | AlphaTarget::LinuxArm64))
        && selected_components(request).contains(&app)
        && observed.release(app) == ReleaseAvailability::Available
    {
        if let Some(reason) = unowned_binary_refusal(observed, app, stream) {
            plan.outcomes.push(PlanOutcome::Refusal { reason });
            return plan;
        }
    }

    if let Some((component, files)) = &observed.program_files {
        use super::model::ProgramFiles;

        let component = *component;
        let name = component.repair_name();
        plan.permission_repair = false;
        if !observed.daemon_running && !matches!(files, ProgramFiles::Refused(_)) {
            plan.outcomes.push(PlanOutcome::Refusal {
                reason: if stream {
                    format!("Start CortexKit before checking or repairing {name}.")
                } else {
                    format!("Start the CortexKit service with `ck stack start` before checking or repairing {name}.")
                },
            });
            return plan;
        }
        match files {
            ProgramFiles::Match { version } => {
                plan.operations
                    .push(SetupOperation::CheckProgramFiles { component });
                plan.outcomes.push(PlanOutcome::SetupNote {
                    message: format!("{name} program files match release {version}."),
                });
            }
            ProgramFiles::NeedRepair {
                version,
                problems,
                download_bytes,
            } => {
                plan.operations.push(SetupOperation::RepairProgramFiles {
                    component,
                    version: version.clone(),
                    download_bytes: *download_bytes,
                });
                plan.outcomes
                    .extend(problems.iter().map(|message| PlanOutcome::SetupNote {
                        message: message.clone(),
                    }));
            }
            ProgramFiles::Refused(reason) => plan.outcomes.push(PlanOutcome::Refusal {
                reason: if stream {
                    format!("{name} couldn't be checked. See the log, then try again.")
                } else {
                    reason.clone()
                },
            }),
        }
        if let Some(reason) = observed.configuration_refusals.get(&component) {
            plan.outcomes.push(PlanOutcome::Refusal {
                reason: if stream {
                    format!("{name} settings need review. See the log, then try again.")
                } else {
                    format!("{name}: {reason}")
                },
            });
        }
        if component == Component::Plexus {
            if let Some(reason) = unowned_binary_refusal(observed, component, stream) {
                plan.outcomes.push(PlanOutcome::Refusal { reason });
            }
        }
        if plan.is_authorized() {
            plan.validation.push(component);
            if let Some(steps) = observed.module_steps.get(&component) {
                plan.operations.extend(steps.iter().cloned());
            }
            if let Some(notes) = observed.module_notes.get(&component) {
                plan.outcomes.extend(
                    notes
                        .iter()
                        .cloned()
                        .map(|message| PlanOutcome::SetupNote { message }),
                );
            }
            append_local_mcp(observed, false, &mut plan);
        }
        return plan;
    }

    if let Some(reason) = unowned_binary_refusal(observed, Component::Core, stream) {
        plan.outcomes.push(PlanOutcome::Refusal { reason });
    }
    // A `ckni` setup didn't install is refused like any other binary it
    // didn't install: the operator moves it aside, and setup links its own.
    if let Some(ckni) = observed
        .ckni
        .as_ref()
        .filter(|ckni| ckni.state == CkniState::Unowned)
    {
        plan.outcomes.push(PlanOutcome::Refusal {
            reason: super::text::unowned_binary_refusal_with_text(&ckni.link, stream),
        });
    }
    if !plan.is_authorized() {
        return plan;
    }

    if let Some(path) = &observed.running_ck_adoption {
        plan.operations
            .push(SetupOperation::AdoptRunningCk { path: path.clone() });
    }
    if let Some(ckni) = observed
        .ckni
        .as_ref()
        .filter(|ckni| matches!(ckni.state, CkniState::Missing | CkniState::Stale))
    {
        plan.operations.push(SetupOperation::LinkCkni {
            ck: ckni.ck.clone(),
            link: ckni.link.clone(),
        });
    }

    let selected = planned_components(observed, request);

    if let Some(component) = request.convert {
        plan.operations
            .push(SetupOperation::ConfirmConversion { component });
        if explicit_conversion_requires_confirmation(request) {
            plan.outcomes.push(PlanOutcome::Refusal {
                reason: format!(
                    "explicit {component} conversion requires confirmation; re-run with --confirm"
                ),
            });
        }
    }

    let mut core_is_being_installed = false;
    let mut omitted = BTreeMap::new();
    let (mut runtime_operations, runtime_outcomes) = runtime_steps(observed, stream);
    for component in selected {
        let partial = observed.partial_installs.get(&component);
        let state = partial.map_or_else(
            || observed.component_state(component),
            |partial| partial.module_state,
        );
        let needs_placement = needs_placement(observed, component);
        let unavailable_need = component_needs(component).iter().find_map(|need| {
            omitted.get(need).map(|reason| PlanOutcome::Refusal {
                reason: format!("{component} needs {need}: {reason}"),
            })
        });
        let refusal = if unavailable_need.is_none() {
            component_refusal(
                observed,
                component,
                needs_placement,
                core_is_being_installed,
                stream,
            )
        } else {
            unavailable_need
        };
        if let Some(refusal) = refusal {
            let reason = omission_reason(&refusal);
            omitted.insert(component, reason.clone());
            plan.outcomes
                .push(if REQUIRED_COMPONENTS.contains(&component) {
                    refusal
                } else if is_bare_setup(request) {
                    PlanOutcome::LeftOut { component, reason }
                } else if request.convert != Some(component)
                    && !request.optional_components.contains(&component)
                {
                    PlanOutcome::Refusal {
                        reason: format!("{component} is required: {reason}"),
                    }
                } else {
                    refusal
                });
            continue;
        }

        if let Some(partial) = partial.filter(|partial| !partial.module_matches_release) {
            for binary in &partial.missing_commands {
                plan.outcomes.push(PlanOutcome::SetupNote {
                    message: format!("run ck upgrade, then ck setup, to add {binary}"),
                });
            }
        }
        if component == Component::Fusiform && state != ComponentState::Correct {
            plan.outcomes.push(PlanOutcome::SetupNote {
                message: "fusiform (Model Catalog): fetching the model catalog".into(),
            });
        }

        let module_steps = observed.module_steps.get(&component).into_iter().flatten();
        if let Some(notes) = observed.module_notes.get(&component) {
            plan.outcomes.extend(
                notes
                    .iter()
                    .cloned()
                    .map(|message| PlanOutcome::SetupNote { message }),
            );
        }
        if component == Component::AlfonsoDesktop {
            plan.operations
                .push(SetupOperation::InstallComponent { component });
            continue;
        }
        if needs_placement {
            plan.operations
                .push(SetupOperation::InstallComponent { component });
            if component == Component::Core {
                core_is_being_installed = !observed.core_binary_present;
            }
        }
        if component == Component::Account {
            if !needs_placement {
                plan.outcomes.push(PlanOutcome::Noop {
                    scope: ACCOUNT_ALREADY_CORRECT.into(),
                });
            }
            continue;
        }
        let rescan = match state {
            ComponentState::Correct => {
                plan.outcomes.push(PlanOutcome::Noop {
                    scope: format!("{component} is already correct"),
                });
                false
            }
            ComponentState::Missing => {
                plan.operations
                    .push(SetupOperation::ConfigureComponent { component });
                if component == Component::Claustrum {
                    plan.operations.push(SetupOperation::BootstrapClaustrum {
                        key_path: request.claustrum_key_path.clone(),
                    });
                }
                true
            }
            ComponentState::Configured => {
                plan.outcomes
                    .push(PlanOutcome::ConfiguredNotRegistered { component });
                if component == Component::Claustrum {
                    plan.operations.push(SetupOperation::BootstrapClaustrum {
                        key_path: request.claustrum_key_path.clone(),
                    });
                }
                component.module_id().is_some()
            }
        };
        plan.operations.extend(module_steps.cloned());
        plan.validation.push(component);
        if component == Component::Core {
            plan.operations.append(&mut runtime_operations);
        }
        if rescan {
            // Core also configures the MCP gateway. A live daemon must rescan to
            // discover that entry, just as it does for optional modules.
            plan.operations
                .push(SetupOperation::RescanComponent { component });
            if component.module_id().is_some() {
                plan.operations
                    .push(SetupOperation::EnableComponent { component });
            }
        }
    }
    append_needs_notes(observed, request, &mut plan);
    plan.operations.extend(runtime_operations);
    // Keep component refusals ahead of runtime diagnostics when both apply.
    plan.outcomes.extend(runtime_outcomes);

    let vault_available = !omitted.contains_key(&Component::Claustrum)
        && (observed.component_state(Component::Claustrum) != ComponentState::Missing
            || plan.validation.contains(&Component::Claustrum));
    // Grants run `ck auth`, which exists only once the vault is in place. Parts
    // installed before the vault (AFT, Magic Context) take theirs right after
    // it, with the message keys; without a vault there is nothing to grant to.
    let mut early_grants = Vec::new();
    plan.operations.retain(|op| match op {
        SetupOperation::GrantComponentVault { .. } if !vault_available => false,
        SetupOperation::GrantComponentVault { component } if *component < Component::Claustrum => {
            early_grants.push(op.clone());
            false
        }
        _ => true,
    });
    let mut message_plane = early_grants;
    if vault_available {
        message_plane.push(SetupOperation::GrantMessageKeys);
    }
    if observed.component_state(Component::Core) != ComponentState::Missing
        || observed.core_binary_present
        || plan.operations.iter().any(|op| {
            matches!(
                op,
                SetupOperation::InstallComponent {
                    component: Component::Core
                }
            )
        })
    {
        message_plane.push(SetupOperation::ConfigureMessageHub);
    }
    if vault_available {
        message_plane.push(SetupOperation::ConfigureMessageBus);
    }
    let next_part = plan
        .operations
        .iter()
        .position(|op| {
            op.component()
                .is_some_and(|component| component > Component::Claustrum)
        })
        .unwrap_or(plan.operations.len());
    plan.operations.splice(next_part..next_part, message_plane);

    // After every rescan this run makes: a rescan applies a new health check
    // live, and nats-server opens its new listener only when it restarts, so
    // a rescan after this write would probe a listener that is not there yet.
    if !observed.has_bus_trust {
        match &observed.bus_monitoring {
            BusMonitoring::Observed(bus) if bus.needs_change() => {
                plan.operations.push(SetupOperation::MonitorNatsServer {
                    target: bus.target.clone(),
                });
            }
            BusMonitoring::Observed(bus) => plan.outcomes.push(PlanOutcome::Noop {
                scope: bus.noop_scope(),
            }),
            skipped @ BusMonitoring::Skipped { .. } => plan.outcomes.push(PlanOutcome::Noop {
                scope: skipped.to_string(),
            }),
            BusMonitoring::NotDeclared => {}
        }
    }

    append_local_mcp(observed, core_is_being_installed, &mut plan);
    plan.operations.extend([
        SetupOperation::Validate {
            instrument: "ck daemon triage",
        },
        SetupOperation::Validate {
            instrument: "ck health",
        },
    ]);
    plan
}

/// Adds the programs for local MCP servers once Service Connections is set up.
fn append_local_mcp(observed: &SetupObserved, core_is_being_installed: bool, plan: &mut SetupPlan) {
    use super::local_mcp::{Status, OTHER_VERSION_NOTE, OWN_ENTRY_NOTE};

    if !plan.validation.contains(&Component::Plexus) {
        return;
    }
    let note = match observed.local_mcp {
        Status::NotPublished | Status::Current => return,
        Status::OwnEntry => OWN_ENTRY_NOTE,
        // The programs come with the CortexKit release. An adapter newer than
        // the installed daemon might not be able to register with it.
        Status::Due
            if core_is_being_installed
                || (observed.installed_core_version.is_some()
                    && observed.installed_core_version == observed.available_core_version) =>
        {
            plan.operations.push(SetupOperation::InstallLocalMcp);
            return;
        }
        Status::Due => OTHER_VERSION_NOTE,
    };
    plan.outcomes.push(PlanOutcome::SetupNote {
        message: note.into(),
    });
}

fn runtime_steps(
    observed: &SetupObserved,
    stream: bool,
) -> (Vec<SetupOperation>, Vec<PlanOutcome>) {
    let mut operations = Vec::new();
    let mut outcomes = Vec::new();
    match &observed.runtime {
        RuntimeState::Missing => {
            operations.push(SetupOperation::RegisterRuntime);
            operations.push(SetupOperation::StartRuntime);
        }
        RuntimeState::Outdated { restart } => {
            operations.push(SetupOperation::UpdateRuntimeDefinition { restart: *restart });
        }
        RuntimeState::Unowned { reason } => outcomes.push(PlanOutcome::Refusal {
            reason: if stream {
                "Setup can't use the existing service definition. See the log, then try again."
                    .into()
            } else {
                reason.clone()
            },
        }),
        RuntimeState::Correct => outcomes.push(PlanOutcome::Noop {
            scope: "per-user runtime is already registered and live".to_string(),
        }),
    }

    if !observed.restart_required.is_empty() {
        if !matches!(observed.runtime, RuntimeState::Outdated { restart: true }) {
            operations.push(SetupOperation::RestartRuntime {
                sections: observed.restart_required.clone(),
            });
        }
        outcomes.push(PlanOutcome::CoreRestartRequired {
            sections: observed.restart_required.clone(),
        });
    }
    (operations, outcomes)
}

fn needs_placement(observed: &SetupObserved, component: Component) -> bool {
    observed.partial_installs.get(&component).map_or_else(
        || observed.component_state(component) == ComponentState::Missing,
        |partial| partial.module_matches_release,
    ) && !(component == Component::Claustrum && observed.claustrum_binaries_owned)
}

fn component_refusal(
    observed: &SetupObserved,
    component: Component,
    needs_placement: bool,
    core_is_being_installed: bool,
    stream: bool,
) -> Option<PlanOutcome> {
    if component == Component::Claustrum {
        if let Some(reason) = vault_floor_refusal(observed, needs_placement, stream) {
            return Some(PlanOutcome::Refusal { reason });
        }
    }
    let release = needs_placement.then(|| observed.release(component));
    // Point to the Magic Context plugin when the module isn't published.
    if component == Component::Mc {
        if let Some(ReleaseAvailability::DeclaredUnavailable { message }) = &release {
            return Some(PlanOutcome::DeclaredUnavailable {
                component,
                message: if stream {
                    super::text::MC_UNPUBLISHED_APP_NOTE.into()
                } else {
                    message.clone()
                },
            });
        }
    }
    if needs_placement {
        if let Some(Err(reason)) = observed.stores.get(&component) {
            return Some(PlanOutcome::TargetRefused {
                component,
                reason: if stream {
                    format!(
                        "{} settings couldn't be read. See the log, then try again.",
                        component.display_name().unwrap_or(component.label())
                    )
                } else {
                    reason.clone()
                },
            });
        }
    }

    let release_block = match release {
        Some(ReleaseAvailability::DeclaredUnavailable { message }) => {
            Some(PlanOutcome::DeclaredUnavailable {
                component,
                message: if stream {
                    format!(
                        "{} isn't available for installation. See the log for details.",
                        component.display_name().unwrap_or(component.label())
                    )
                } else {
                    message
                },
            })
        }
        Some(ReleaseAvailability::NotYetPublished {
            release_tag,
            missing_asset,
        }) => Some(PlanOutcome::ReleaseIncomplete {
            component,
            release_tag,
            missing_asset,
        }),
        Some(ReleaseAvailability::Incomplete { missing_asset }) => {
            Some(PlanOutcome::ReleaseIncomplete {
                component,
                release_tag: "the resolved release".into(),
                missing_asset,
            })
        }
        Some(ReleaseAvailability::Unresolvable { reason }) => {
            Some(PlanOutcome::ReleaseUnresolvable {
                component,
                reason: if stream {
                    "the release details couldn't be read. See the log, then try again.".into()
                } else {
                    reason
                },
            })
        }
        Some(ReleaseAvailability::NotRequired) if component != Component::Mc => {
            Some(PlanOutcome::Refusal {
                reason: format!("no release is available for {component}"),
            })
        }
        _ => None,
    };
    if release_block.is_some() {
        return release_block;
    }
    // The desktop installer compares the unowned bytes to the verified zip
    // without probing them. A missing version cannot decide adoption here.
    if let Some(reason) = unowned_binary_refusal(observed, component, stream)
        .filter(|_| component != Component::AlfonsoDesktop)
    {
        return Some(PlanOutcome::Refusal { reason });
    }
    if needs_placement
        && (component.module_id().is_some() || component == Component::Account)
        && !observed.partial_installs.contains_key(&component)
    {
        if let Some(reason) =
            setup_core_floor_refusal(observed, component, core_is_being_installed, stream)
        {
            return Some(PlanOutcome::TargetRefused { component, reason });
        }
    }
    observed
        .configuration_refusals
        .get(&component)
        .map(|reason| PlanOutcome::Refusal {
            reason: if stream {
                format!(
                    "{} settings need review. See the log, then try again.",
                    component.display_name().unwrap_or(component.label())
                )
            } else {
                reason.clone()
            },
        })
}

// ck-account needs `ck-auth put --payload-file -`, introduced in vault 0.5.0.
pub(super) const SETUP_VAULT_FLOOR: &str = "0.5.0";

/// Whether the vault that setup installed is too old for it. A vault that setup
/// didn't install has no version here.
fn owned_vault_is_too_old(observed: &SetupObserved) -> bool {
    let floor = SETUP_VAULT_FLOOR
        .parse::<CoreVersion>()
        .expect("valid vault floor");
    observed
        .owned_auth_version
        .is_some_and(|version| !matches!(version, Ok(version) if version >= floor))
}

fn vault_floor_refusal(
    observed: &SetupObserved,
    needs_placement: bool,
    stream: bool,
) -> Option<String> {
    let floor = SETUP_VAULT_FLOOR
        .parse::<CoreVersion>()
        .expect("valid vault floor");
    if needs_placement {
        match (
            &observed.claustrum_release,
            observed.release(Component::Claustrum),
        ) {
            (Some((tag, Some(version))), ReleaseAvailability::Available) => {
                if *version < floor {
                    return Some(format!(
                        "CortexKit needs the vault at {SETUP_VAULT_FLOOR} or later; {tag} is older"
                    ));
                }
            }
            _ => {
                return Some(
                    "the vault has no complete release for this computer, and CortexKit needs it"
                        .into(),
                )
            }
        }
    }
    if owned_vault_is_too_old(observed) {
        return Some(if stream {
            "The Credential Vault is older than this setup needs. Update CortexKit, then try setup again."
        } else {
            "the vault is older than this setup needs; run ck upgrade, then ck setup"
        }.into());
    }
    None
}

fn unowned_binary_refusal(
    observed: &SetupObserved,
    component: Component,
    stream: bool,
) -> Option<String> {
    observed
        .unowned_binaries
        .get(&component)?
        .iter()
        .find_map(|binary| match (&binary.version, &binary.release_version) {
            (Some(installed), Some(release)) if version_is_newer(installed, release) => {
                Some(downgrade_refusal(
                    &super::components::display_home_path(&binary.path),
                    installed,
                    release,
                    stream,
                ))
            }
            (Some(installed), Some(release)) if installed == release => None,
            _ => Some(super::text::unowned_binary_refusal_with_text(
                &binary.path,
                stream,
            )),
        })
}

fn omission_reason(outcome: &PlanOutcome) -> String {
    match outcome {
        PlanOutcome::Refusal { reason } | PlanOutcome::TargetRefused { reason, .. } => reason
            .strip_suffix(" Nothing was changed.")
            .unwrap_or(reason)
            .to_string(),
        PlanOutcome::ReleaseUnresolvable { reason, .. } => {
            format!("could not resolve the release: {reason}")
        }
        PlanOutcome::ReleaseIncomplete { release_tag, .. }
            if release_tag == "no published release" =>
        {
            release_tag.clone()
        }
        PlanOutcome::ReleaseIncomplete {
            release_tag,
            missing_asset,
            ..
        } => {
            format!("no {missing_asset} asset in {release_tag} yet")
        }
        PlanOutcome::DeclaredUnavailable { message, .. } => message
            .strip_suffix("; nothing was installed.")
            .unwrap_or(message)
            .to_string(),
        _ => unreachable!("only a refusal can omit a component"),
    }
}

fn append_needs_notes(observed: &SetupObserved, request: &SetupRequest, plan: &mut SetupPlan) {
    for &pick in &request.optional_components {
        if !plan.validation.contains(&pick) {
            continue;
        }
        let needs = needs_closure([pick])
            .into_iter()
            .filter(|need| {
                *need != Component::Core
                    && !request.optional_components.contains(need)
                    && request.convert != Some(*need)
                    && !observed.is_installed_for_selection(*need)
            })
            .map(Component::label)
            .collect::<Vec<_>>();
        let message = match needs.as_slice() {
            [] => continue,
            [only] => format!("{pick} needs {only}; it will be installed too"),
            [rest @ .., last] => format!(
                "{pick} needs {} and {last}; they will be installed too",
                rest.join(", ")
            ),
        };
        plan.outcomes.push(PlanOutcome::SetupNote { message });
    }
}

pub(super) fn version_is_newer(installed: &str, release: &str) -> bool {
    match (
        CoreVersion::from_release(installed),
        CoreVersion::from_release(release),
    ) {
        (Ok(installed), Ok(release)) => installed > release,
        _ => false,
    }
}

#[cfg(test)]
mod program_file_tests {
    use super::*;
    use crate::setup::model::ProgramFiles;

    fn observed(files: ProgramFiles) -> (SetupObserved, SetupRequest) {
        let mut observed = SetupObserved::unconfigured_current_host();
        observed.platform =
            PlatformObservation::Supported(super::super::model::AlphaTarget::LinuxX64);
        observed.daemon_running = true;
        observed.permissions_need_tightening = true;
        observed.program_files = Some((Component::Basal, files));
        (observed, SetupRequest::install(vec![Component::Basal]))
    }

    fn worker_missing() -> ProgramFiles {
        ProgramFiles::NeedRepair {
            version: "0.1.0".into(),
            problems: vec!["Automations: ck-basal-worker is missing.".into()],
            download_bytes: 0,
        }
    }

    #[test]
    fn named_setup_checks_matching_programs_without_other_mutations() {
        let (observed, request) = observed(ProgramFiles::Match {
            version: "0.1.0".into(),
        });
        let plan = plan_setup(&observed, &request);
        assert_eq!(plan.mutation_count(), 0);
        assert!(plan.checks_program_files());
        assert!(plan
            .render()
            .contains("Automations program files match release 0.1.0"));
    }

    #[test]
    fn named_setup_repairs_a_pair_as_one_operation() {
        let (observed, request) = observed(worker_missing());
        let plan = plan_setup(&observed, &request);
        assert_eq!(plan.mutation_count(), 1);
        assert_eq!(
            plan.operations,
            [
                SetupOperation::ObservePlatform,
                SetupOperation::RepairProgramFiles {
                    component: Component::Basal,
                    version: "0.1.0".into(),
                    download_bytes: 0,
                }
            ]
        );
        assert!(plan.render().contains("ck-basal-worker is missing"));
    }

    #[test]
    fn named_setup_refuses_if_the_installed_release_is_gone_or_the_service_is_stopped() {
        let (mut observed, request) = observed(worker_missing());
        observed.daemon_running = false;
        let plan = plan_setup(&observed, &request);
        assert!(!plan.is_authorized());
        assert!(plan.render().contains("`ck stack start`"));
        let app_plan = plan_setup_for_stream(&observed, &request);
        assert_eq!(
            app_plan.blocking_outcome(),
            Some(&PlanOutcome::Refusal {
                reason: "Start CortexKit before checking or repairing Automations.".into()
            })
        );
        observed.program_files = Some((
            Component::Basal,
            ProgramFiles::Refused(
                "Automations 0.1.0 isn't in the release list any more; run `ck upgrade`.".into(),
            ),
        ));
        let plan = plan_setup(&observed, &request);
        assert!(!plan.is_authorized());
        assert!(plan.render().contains("`ck upgrade`"));
        observed.daemon_running = true;
        let app_plan = plan_setup_for_stream(&observed, &request);
        assert_eq!(
            app_plan.blocking_outcome(),
            Some(&PlanOutcome::Refusal {
                reason: "Automations couldn't be checked. See the log, then try again.".into()
            })
        );
    }

    #[test]
    fn named_setup_refuses_to_repair_on_a_developer_install() {
        let (mut observed, request) = observed(worker_missing());
        observed.installed_core_version = Some("0.26.0".into());
        observed.available_core_version = Some("0.25.0".into());
        let plan = plan_setup(&observed, &request);
        assert!(!plan.is_authorized());
        assert!(plan
            .render()
            .contains("Automations repair isn't available on a developer install"));
    }
}

fn downgrade_refusal(name: &str, installed: &str, release: &str, stream: bool) -> String {
    let owner = if stream { "Setup" } else { "ck setup" };
    format!(
        "This computer runs {name} {installed}, newer than the latest release ({release}). \
         {owner} will not downgrade it. Nothing was changed."
    )
}

/// How the app's sentence about a part that needs a newer service ends.
const UPDATE_FIRST: &str = "Update CortexKit first.";

/// What keeps setup from doing what `request` asks only because it is too old:
/// the vault, the service or both. Other obstacles don't count, and neither
/// does a newer version that nothing here needs.
pub(super) fn parts_too_old(
    observed: &SetupObserved,
    request: &SetupRequest,
) -> BTreeSet<Component> {
    let mut parts = BTreeSet::new();
    // A checklist that adds nothing installs nothing that could need them. Its
    // request has no parts, which would otherwise mean all of them.
    let adds_nothing = request.choose && request.optional_components.is_empty();
    if request.uninstall || adds_nothing || observed.program_files.is_some() {
        return parts;
    }
    if owned_vault_is_too_old(observed) {
        parts.insert(Component::Claustrum);
    }
    if observed.core_binary_present
        && planned_components(observed, request)
            .into_iter()
            .any(|component| waits_for_core(observed, component))
    {
        parts.insert(Component::Core);
    }
    parts
}

/// Whether the version of the installed service is the reason why setup can't
/// install `component`.
fn waits_for_core(observed: &SetupObserved, component: Component) -> bool {
    let installed = observed
        .installed_core_version
        .as_deref()
        .and_then(|version| CoreVersion::from_release(version).ok());
    let required = observed
        .requires_core
        .get(&component)
        .and_then(|version| version.parse::<CoreVersion>().ok());
    let older =
        matches!((installed, required), (Some(installed), Some(required)) if installed < required);
    older
        && matches!(
            component_refusal(observed, component, needs_placement(observed, component), false, false),
            Some(PlanOutcome::TargetRefused { reason, .. })
                if Some(&reason)
                    == setup_core_floor_refusal(observed, component, false, false).as_ref()
        )
}

/// The parts that a bare setup leaves out because the installed service is too
/// old for them, said for a person in the app. Setup updates the service first
/// where that helps, so this is what an update couldn't change.
pub fn parts_waiting_for_update(
    observed: &SetupObserved,
    request: &SetupRequest,
) -> Option<String> {
    let parts = plan_setup_for_stream(observed, request)
        .outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            PlanOutcome::LeftOut { component, reason } if reason.ends_with(UPDATE_FIRST) => {
                Some(super::presentation::part_plain_name(*component))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| {
        format!(
            "Left out because they need a newer CortexKit: {}. Update CortexKit, then try setup again.",
            parts.join(", ")
        )
    })
}

fn setup_core_floor_refusal(
    observed: &SetupObserved,
    component: Component,
    core_is_being_installed: bool,
    stream: bool,
) -> Option<String> {
    let name = component.display_name().unwrap_or(component.label());
    let floor = observed.requires_core.get(&component)?;
    let required = match floor.parse::<CoreVersion>() {
        Ok(required) => required,
        Err(()) => {
            return Some(if stream {
                format!("{name} has a version requirement setup couldn't read. See the log, then try again.")
            } else {
                format!("{component} declares malformed requires_core `{floor}`")
            });
        }
    };
    if core_is_being_installed {
        let Some(release) = observed.available_core_version.as_deref() else {
            return Some(format!(
                "{name} needs CortexKit {floor} or later, but the CortexKit version in the release index could not be read"
            ));
        };
        let Ok(available) = CoreVersion::from_release(release) else {
            return Some(format!(
                "{name} needs CortexKit {floor} or later, but the CortexKit version in the release index could not be read (`{release}`)"
            ));
        };
        return (available < required).then(|| {
            format!("{name} needs CortexKit {floor} or later, but this setup installs CortexKit {release}")
        });
    }
    let Some(installed_text) = observed.installed_core_version.as_deref() else {
        return Some(format!(
            "{name} needs CortexKit {floor} or later, but the installed CortexKit version could not be read"
        ));
    };
    let Ok(installed) = CoreVersion::from_release(installed_text) else {
        return Some(format!(
            "{name} needs CortexKit {floor} or later, but the installed CortexKit version could not be read (`{installed_text}`)"
        ));
    };
    (installed < required).then(|| {
        let next = if stream { UPDATE_FIRST } else { "Run `ck upgrade` first." };
        format!("{name} needs CortexKit {floor} or later; CortexKit {installed_text} is installed. {next}")
    })
}

fn plan_uninstall(observed: &SetupObserved, mut plan: SetupPlan) -> SetupPlan {
    let mut removals = 0;
    if observed.runtime == RuntimeState::Correct {
        plan.operations.push(SetupOperation::DeregisterRuntime);
        removals += 1;
    }
    for component in Component::ALL {
        if observed.component_state(component) != ComponentState::Missing {
            plan.operations
                .push(SetupOperation::RemoveManagedComponent { component });
            removals += 1;
        }
    }
    // Component detection asks "is this installed"; uninstall asks "does the
    // manifest still own anything". After a partial uninstall the answers
    // differ: nothing detects, files remain. The removal walks every owned
    // path whichever component it is issued for, so one is enough.
    if removals == 0 && observed.inventory_owned_paths > 0 {
        plan.operations
            .push(SetupOperation::RemoveManagedComponent {
                component: Component::Core,
            });
        removals += 1;
    }
    plan.operations.push(SetupOperation::RetainUserData);
    if removals == 0 {
        plan.outcomes.push(PlanOutcome::Noop {
            scope: "no manifest-owned setup wiring is present".to_string(),
        });
    }
    plan
}

pub trait SetupExecutor {
    type Error;

    fn apply(&mut self, operation: &SetupOperation) -> Result<(), Self::Error>;

    /// Tightens permissions on files this installation owns before an
    /// authorized apply, including a plan with no component changes.
    fn prepare_apply(&mut self, _plan: &SetupPlan) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Removes only the completed steps for `component` from this execution.
    /// The default preserves simple executors that never create component-owned
    /// state, while the filesystem executor records each applied step by component.
    fn rollback_component(&mut self, _component: Component) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Whether the per-user daemon was live when this run observed the host.
    /// After core configuration is written, only a live daemon still holds the
    /// config it loaded at start and must be asked what a rescan would need.
    fn runtime_was_live(&self) -> bool {
        false
    }

    /// `supervisor.rescan { preview: true }` as `ck module rescan --dry-run`
    /// uses it. Returns the sections rescan cannot apply.
    fn preview_restart_required(&mut self) -> Result<Vec<String>, Self::Error> {
        Ok(Vec::new())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionMode {
    DryRun,
    Apply,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupExecutionReport {
    pub planned: Vec<SetupOperation>,
    pub applied: Vec<SetupOperation>,
}

/// Executes only the mutation-bearing operations in an already planned,
/// authorized setup. A rejected plan and a dry run both leave the executor
/// untouched; validation and confirmation remain observations, not mutations.
#[cfg(test)]
pub fn execute_setup<E: SetupExecutor>(
    plan: &SetupPlan,
    mode: ExecutionMode,
    executor: &mut E,
) -> Result<SetupExecutionReport, E::Error> {
    execute_setup_with_prepare(plan, mode, executor, true)
}

pub(super) fn execute_setup_with_prepare<E: SetupExecutor>(
    plan: &SetupPlan,
    mode: ExecutionMode,
    executor: &mut E,
    prepare: bool,
) -> Result<SetupExecutionReport, E::Error> {
    let mut report = SetupExecutionReport {
        planned: plan.operations.clone(),
        applied: Vec::new(),
    };
    if mode == ExecutionMode::DryRun || !plan.is_authorized() {
        return Ok(report);
    }

    if prepare {
        executor.prepare_apply(plan)?;
    }

    let mut pending_restart: Option<Vec<String>> = None;
    let mut restart_applied = false;
    for operation in plan
        .operations
        .iter()
        .filter(|operation| operation.mutates())
    {
        if matches!(
            operation,
            SetupOperation::RescanComponent { .. }
                | SetupOperation::EnableComponent { .. }
                | SetupOperation::GrantMessageKeys
                | SetupOperation::ConfigureMessageBus
        ) && !restart_applied
        {
            if let Some(sections) = pending_restart.take() {
                apply_setup_operation(
                    executor,
                    &SetupOperation::RestartRuntime { sections },
                    &mut report,
                )?;
                restart_applied = true;
            }
        }
        apply_setup_operation(executor, operation, &mut report)?;
        if matches!(
            operation,
            SetupOperation::ConfigureComponent {
                component: Component::Core,
            }
        ) && executor.runtime_was_live()
        {
            // The write just happened. The live daemon still holds the config
            // it loaded at start; ask it whether rescan can apply the new file.
            let sections = executor.preview_restart_required()?;
            if !sections.is_empty() {
                pending_restart = Some(sections);
            }
        }
        if matches!(
            operation,
            SetupOperation::RestartRuntime { .. }
                | SetupOperation::UpdateRuntimeDefinition { restart: true }
        ) {
            restart_applied = true;
            pending_restart = None;
        }
    }
    if let Some(sections) = pending_restart {
        apply_setup_operation(
            executor,
            &SetupOperation::RestartRuntime { sections },
            &mut report,
        )?;
    }
    Ok(report)
}

fn apply_setup_operation<E: SetupExecutor>(
    executor: &mut E,
    operation: &SetupOperation,
    report: &mut SetupExecutionReport,
) -> Result<(), E::Error> {
    if let Err(error) = executor.apply(operation) {
        if let Some(component) = operation.component() {
            // Rollback is deliberately driven from the executor's record of
            // completed steps, rather than a compensating plan that could
            // accidentally remove state owned before this run.
            let _ = executor.rollback_component(component);
        }
        return Err(error);
    }
    report.applied.push(operation.clone());
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpgradePlan {
    pub operations: Vec<UpgradeOperation>,
    pub outcomes: Vec<PlanOutcome>,
}

impl UpgradePlan {
    pub fn is_authorized(&self) -> bool {
        !self.outcomes.iter().any(PlanOutcome::blocks_execution)
    }

    /// Where the run starts work for this program, including a grouped update.
    #[doc(hidden)]
    pub fn work_order(&self, program: UpgradeTarget) -> Option<usize> {
        self.operations
            .iter()
            .position(|operation| match operation {
                UpgradeOperation::DownloadAndVerify { target }
                | UpgradeOperation::RefreshPlexusCatalog { target }
                | UpgradeOperation::AddRegistrationChannel { target }
                | UpgradeOperation::RepairDesktop { target }
                | UpgradeOperation::KeepApp { target } => *target == program,
                UpgradeOperation::InstallLocalMcp { .. } => program.is_local_mcp(),
                _ => false,
            })
    }

    /// The dry-run text an operator reads before consenting.
    pub fn render(&self) -> String {
        self.render_with_off_modules(&BTreeSet::new())
    }

    #[doc(hidden)]
    pub fn render_with_off_modules(&self, left_stopped: &BTreeSet<String>) -> String {
        let mut rendered = String::from("upgrade plan:\n");
        let operations = self.operations.iter().filter(|operation| {
            !matches!(operation, UpgradeOperation::InitiateModuleRestart { target }
                | UpgradeOperation::PollModuleRestartCompletion { target }
                | UpgradeOperation::StopModule { target }
                | UpgradeOperation::StartModule { target }
                if target.module_id().is_some_and(|id| left_stopped.contains(id)))
        });
        for (index, operation) in operations.enumerate() {
            rendered.push_str(&format!("  {}. {operation}\n", index + 1));
        }
        for outcome in &self.outcomes {
            rendered.push_str(&format!("  outcome: {outcome}\n"));
        }
        for module in left_stopped {
            rendered.push_str(&format!("  {module} will be left stopped.\n"));
        }
        rendered
    }
}

/// Plans the installed-component roster in ladder order, with self-replacement final.
pub fn plan_upgrade(observed: &UpgradeObserved) -> UpgradePlan {
    let mut plan = UpgradePlan {
        operations: vec![UpgradeOperation::ObservePlatform],
        outcomes: Vec::new(),
    };

    let PlatformObservation::Supported(platform) = &observed.platform else {
        if let PlatformObservation::Unsupported(target) = &observed.platform {
            plan.outcomes.push(PlanOutcome::UnsupportedPlatform {
                target: target.clone(),
            });
        }
        return plan;
    };

    // Skip the entire malformed release, including its companions. A missing
    // asset on a release we already refuse must not block unrelated upgrades.
    let mut malformed_stores = BTreeSet::new();
    for &target in &observed.roster {
        if let Some(&unknown) = observed.skipped_for_unknown_version.get(&target) {
            if target == unknown {
                let name = target.component.display_name().unwrap_or(target.label());
                plan.outcomes.push(PlanOutcome::SetupNote {
                    message: format!("{name}: version unknown, not updated."),
                });
            }
            continue;
        }
        let component = target.component;
        if let Some(Err(reason)) = observed.stores.get(&component) {
            if (matches!(
                observed.target_state(target),
                UpgradeState::UpdateAvailable { .. } | UpgradeState::FirstPlacement { .. }
            ) || matches!(
                observed.release(target),
                ReleaseAvailability::NotYetPublished { .. }
            )) && malformed_stores.insert(component)
            {
                plan.outcomes.push(PlanOutcome::TargetRefused {
                    component,
                    reason: reason.clone(),
                });
            }
        }
    }

    // A missing program has no release digest, so it may look current.
    // Refuse incomplete indexed releases before planning any writes.
    for &target in &observed.roster {
        if malformed_stores.contains(&target.component)
            || observed.skipped_for_unknown_version.contains_key(&target)
            || target.component == Component::AlfonsoDesktop
        {
            continue;
        }
        if let ReleaseAvailability::NotYetPublished {
            release_tag,
            missing_asset,
        } = observed.release(target)
        {
            plan.outcomes.push(PlanOutcome::ReleaseIncomplete {
                component: target.component,
                release_tag,
                missing_asset,
            });
        }
    }
    if !plan.is_authorized() {
        return plan;
    }

    if let Some(&target) = observed.roster.iter().find(|t| {
        t.is_daemon()
            && observed.target_state(**t) != UpgradeState::NotInstalled
            && !observed.skipped_for_unknown_version.contains_key(t)
    }) {
        plan.operations
            .push(UpgradeOperation::ConfigureMessageHub { target });
    }
    let mut repair_app = None;
    let mut keep_app = None;
    for &target in &observed.roster {
        if malformed_stores.contains(&target.component)
            || observed.skipped_for_unknown_version.contains_key(&target)
        {
            continue;
        }
        if target.component.stops_before_upgrade_on(*platform) {
            if target.module_id().is_some() {
                plan_stopped_module_upgrade(&mut plan, observed, target);
            }
            continue;
        }
        if target.is_local_mcp() {
            if target.module_id().is_some() {
                plan_local_mcp_upgrade(&mut plan, observed, target);
            }
            continue;
        }
        if target.component == Component::AlfonsoDesktop {
            if observed.desktop_repair
                && !matches!(
                    observed.target_state(target),
                    UpgradeState::NotInstalled | UpgradeState::FirstPlacement { .. }
                )
            {
                repair_app = Some(UpgradeOperation::RepairDesktop { target });
            }
            keep_app = plan_app_upgrade(&mut plan, observed, target);
            continue;
        }
        if target.component == Component::Plexus {
            if target.module_id() == Some("plexus") {
                plan_plexus_upgrade(&mut plan, observed, target);
            }
            continue;
        }
        if target.is_self_replacing() && !malformed_stores.contains(&Component::Claustrum) {
            append_message_grants(observed, &mut plan);
        }
        match observed.target_state(target) {
            UpgradeState::NotInstalled => plan.outcomes.push(PlanOutcome::Noop {
                scope: format!("{target} is not installed"),
            }),
            UpgradeState::Current => {
                append_registration_channel(&mut plan, target, observed);
                plan.outcomes.push(PlanOutcome::Noop {
                    scope: format!("{target} is already current"),
                });
            }
            state
            @ (UpgradeState::UpdateAvailable { .. } | UpgradeState::FirstPlacement { .. }) => {
                let (from, to, reason) = state.pending_change().expect("pending upgrade state");
                let release = observed.release(target);
                if release == ReleaseAvailability::Available {
                    if let Some(reason) = upgrade_core_floor_refusal(observed, target) {
                        plan.outcomes.push(PlanOutcome::TargetRefused {
                            component: target.component,
                            reason,
                        });
                        append_registration_channel(&mut plan, target, observed);
                        continue;
                    }
                }
                plan.outcomes.push(PlanOutcome::UpgradeAvailable {
                    target,
                    from,
                    to,
                    reason,
                });
                match release {
                    ReleaseAvailability::DeclaredUnavailable { message } => {
                        plan.outcomes.push(PlanOutcome::DeclaredUnavailable {
                            component: target.component,
                            message,
                        });
                    }
                    ReleaseAvailability::Incomplete { missing_asset } => {
                        plan.outcomes.push(PlanOutcome::ReleaseIncomplete {
                            component: target.component,
                            release_tag: "the resolved release".to_string(),
                            missing_asset,
                        });
                    }
                    ReleaseAvailability::NotYetPublished {
                        release_tag,
                        missing_asset,
                    } => {
                        plan.outcomes.push(PlanOutcome::ReleaseIncomplete {
                            component: target.component,
                            release_tag,
                            missing_asset,
                        });
                    }
                    ReleaseAvailability::Unresolvable { reason } => {
                        plan.outcomes.push(PlanOutcome::ReleaseUnresolvable {
                            component: target.component,
                            reason,
                        });
                    }
                    ReleaseAvailability::Available => {
                        if target.module_id().is_some()
                            && observed.daemon_unreachable_reason.is_some()
                        {
                            let reason = observed
                                .daemon_unreachable_reason
                                .as_deref()
                                .unwrap_or("service is unreachable");
                            plan.outcomes.push(PlanOutcome::Refusal {
                                reason: format!(
                                    "{target} requires a supervised restart, but the service is unreachable: {reason}"
                                ),
                            });
                        } else {
                            plan_upgrade_target(&mut plan, target, observed, None);
                            continue;
                        }
                    }
                    ReleaseAvailability::NotRequired => plan.outcomes.push(PlanOutcome::Refusal {
                        reason: format!("{target} has no alpha release archive"),
                    }),
                }
                append_registration_channel(&mut plan, target, observed);
            }
        }
    }
    if !observed.roster.iter().any(|t| t.is_self_replacing()) {
        append_message_grants(observed, &mut plan);
    }
    // Refresh the installed copy even if the download is refused or must wait.
    plan.operations.extend(repair_app);
    // Last, so that nothing else waits for this download or fails with it.
    plan.operations.extend(keep_app);
    if super::upgrade_executor::unpaired_nats_upgrade(&plan).is_some() {
        plan.outcomes.push(PlanOutcome::Refusal {
            reason:
                "the message server is upgraded together with the service; upgrade CortexKit together"
                    .into(),
        });
    }
    plan
}

/// The desktop app never holds up another part: a release that can't be used
/// here only leaves the app as it is.
fn plan_app_upgrade(
    plan: &mut UpgradePlan,
    observed: &UpgradeObserved,
    target: UpgradeTarget,
) -> Option<UpgradeOperation> {
    let state = observed.target_state(target);
    if state == UpgradeState::NotInstalled {
        plan.outcomes.push(PlanOutcome::Noop {
            scope: format!("{target} is not installed"),
        });
        return None;
    }
    let Some((from, to, reason)) = state.pending_change() else {
        if !observed.desktop_repair {
            plan.outcomes.push(PlanOutcome::Noop {
                scope: format!("{target} is already current"),
            });
        }
        return None;
    };
    let refusal = match observed.release(target) {
        // The last update has already downloaded this version and looked.
        ReleaseAvailability::Available if observed.app_needs_newer_system.is_some() => {
            observed.app_needs_newer_system.clone()
        }
        ReleaseAvailability::Available => upgrade_core_floor_refusal(observed, target),
        ReleaseAvailability::DeclaredUnavailable { message } => Some(message),
        ReleaseAvailability::Unresolvable { reason } => Some(reason),
        ReleaseAvailability::NotYetPublished { missing_asset, .. }
        | ReleaseAvailability::Incomplete { missing_asset } => Some(format!(
            "this release has no download for this computer (missing {missing_asset})"
        )),
        ReleaseAvailability::NotRequired => Some("it has no release archive".into()),
    };
    if let Some(reason) = refusal {
        plan.outcomes.push(PlanOutcome::TargetRefused {
            component: target.component,
            reason,
        });
        return None;
    }
    plan.outcomes.push(PlanOutcome::UpgradeAvailable {
        target,
        from,
        to,
        reason,
    });
    Some(UpgradeOperation::KeepApp { target })
}

fn append_message_grants(observed: &UpgradeObserved, plan: &mut UpgradePlan) {
    if let Some(&target) = observed.roster.iter().find(|t| {
        t.component == Component::Claustrum
            && t.binary == "ck-auth"
            && observed.target_state(**t) != UpgradeState::NotInstalled
    }) {
        plan.operations
            .push(UpgradeOperation::GrantMessageKeys { target });
        if let Some(&target) = observed.roster.iter().find(|t| t.binary == "ck-bus") {
            plan.operations
                .push(UpgradeOperation::ConfigureMessageBus { target });
        }
    }
}

fn upgrade_core_floor_refusal(observed: &UpgradeObserved, target: UpgradeTarget) -> Option<String> {
    let name = target
        .component
        .display_name()
        .unwrap_or(target.component.label());
    let floor = observed.requires_core.get(&target.component)?;
    let required = match floor.parse::<CoreVersion>() {
        Ok(required) => required,
        Err(()) => {
            return Some(format!(
                "{} declares malformed requires_core `{floor}`",
                target.component
            ));
        }
    };
    let daemon_is_updating = observed.roster.iter().copied().any(|candidate| {
        candidate.is_daemon()
            && observed.release(candidate) == ReleaseAvailability::Available
            && matches!(
                observed.target_state(candidate),
                UpgradeState::UpdateAvailable { .. }
            )
    });
    let core_text = if daemon_is_updating {
        observed.available_core_version.as_deref()
    } else {
        observed.installed_core_version.as_deref()
    };
    let Some(core_text) = core_text else {
        return Some(format!(
            "{name} needs CortexKit {floor} or later, but the CortexKit version the plan will leave running could not be read",
        ));
    };
    let Ok(core_version) = CoreVersion::from_release(core_text) else {
        return Some(format!(
            "{name} needs CortexKit {floor} or later, but CortexKit version `{core_text}` could not be read",
        ));
    };
    (core_version < required).then(|| {
        format!(
            "{name} needs CortexKit {floor} or later, but the plan leaves CortexKit {core_text}"
        )
    })
}

fn plan_stopped_module_upgrade(
    plan: &mut UpgradePlan,
    observed: &UpgradeObserved,
    module: UpgradeTarget,
) {
    let component = module.component;
    let members = observed
        .roster
        .iter()
        .copied()
        .filter(|target| target.component == component)
        .collect::<Vec<_>>();
    let workers = members
        .iter()
        .copied()
        .filter(|target| target.module_id().is_none())
        .collect::<Vec<_>>();
    if workers.is_empty() {
        plan.outcomes.push(PlanOutcome::TargetRefused {
            component,
            reason: format!(
                "{component} must upgrade with its worker; repair the installation first"
            ),
        });
        return;
    }
    let targets = workers.into_iter().chain([module]).collect::<Vec<_>>();
    let mut placed = Vec::new();
    for target in &targets {
        match observed.release(*target) {
            ReleaseAvailability::Available => placed.push(*target),
            ReleaseAvailability::NotRequired
                if super::components::is_optional_companion(component, target.binary) =>
            {
                // The module's finish step removes this formerly published
                // companion inside the same journal as the replacements.
            }
            ReleaseAvailability::Incomplete { missing_asset } => {
                plan.outcomes.push(PlanOutcome::ReleaseIncomplete {
                    component,
                    release_tag: "the resolved release".into(),
                    missing_asset,
                });
                return;
            }
            release => {
                plan.outcomes.push(PlanOutcome::Refusal {
                    reason: format!("{component} release is not available: {release:?}"),
                });
                return;
            }
        }
    }
    if !targets.iter().any(|&target| {
        matches!(
            observed.target_state(target),
            UpgradeState::UpdateAvailable { .. }
        )
    }) {
        append_registration_channel(plan, module, observed);
        plan.outcomes.push(PlanOutcome::Noop {
            scope: format!("{component} and its workers are already current"),
        });
        return;
    }
    if let Some(reason) = upgrade_core_floor_refusal(observed, module) {
        plan.outcomes
            .push(PlanOutcome::TargetRefused { component, reason });
        append_registration_channel(plan, module, observed);
        return;
    }
    if let Some(reason) = &observed.daemon_unreachable_reason {
        plan.outcomes.push(PlanOutcome::Refusal {
            reason: format!(
                "{module} requires a supervised stop, but the service is unreachable: {reason}"
            ),
        });
        return;
    }
    for target in &targets {
        if let Some((from, to, reason)) = observed.target_state(*target).pending_change() {
            plan.outcomes.push(PlanOutcome::UpgradeAvailable {
                target: *target,
                from,
                to,
                reason,
            });
        }
    }
    // The module finds its workers by name. It cannot run while any destination
    // may hold a program from a different release.
    plan.operations.extend(
        placed
            .iter()
            .map(|target| UpgradeOperation::DownloadAndVerify { target: *target }),
    );
    plan.operations.extend(
        placed
            .iter()
            .map(|target| UpgradeOperation::CreateRollbackCopy { target: *target }),
    );
    plan.operations
        .push(UpgradeOperation::StopModule { target: module });
    plan.operations.extend(
        placed
            .iter()
            .map(|target| UpgradeOperation::ReplaceDestination { target: *target }),
    );
    plan.operations.extend(
        placed
            .iter()
            .map(|target| UpgradeOperation::WarmExecute { target: *target }),
    );
    append_registration_channel(plan, module, observed);
    plan.operations.extend([
        UpgradeOperation::StartModule { target: module },
        UpgradeOperation::PollModuleRestartCompletion { target: module },
    ]);
    plan.operations.extend(
        placed
            .iter()
            .map(|target| UpgradeOperation::PostVerify { target: *target }),
    );
}

fn plan_plexus_upgrade(plan: &mut UpgradePlan, observed: &UpgradeObserved, module: UpgradeTarget) {
    let members = observed
        .roster
        .iter()
        .copied()
        .filter(|target| target.component == Component::Plexus)
        .collect::<Vec<_>>();
    let admin = members
        .iter()
        .copied()
        .find(|target| target.is_plexus_admin());
    let catalog = members
        .iter()
        .copied()
        .find(|target| target.is_plexus_catalog());
    let (Some(admin), Some(catalog)) = (admin, catalog) else {
        plan.outcomes.push(PlanOutcome::TargetRefused {
            component: Component::Plexus,
            reason: "Plexus must upgrade with its admin command and catalog; run ck setup plexus to repair its installation".into(),
        });
        return;
    };
    for target in [module, admin, catalog] {
        match observed.release(target) {
            ReleaseAvailability::Available => {}
            ReleaseAvailability::Incomplete { missing_asset } => {
                plan.outcomes.push(PlanOutcome::ReleaseIncomplete {
                    component: Component::Plexus,
                    release_tag: "the resolved release".into(),
                    missing_asset,
                });
                return;
            }
            release => {
                plan.outcomes.push(PlanOutcome::Refusal {
                    reason: format!("Plexus release is not available: {release:?}"),
                });
                return;
            }
        }
    }
    if !matches!(
        observed.target_state(module),
        UpgradeState::UpdateAvailable { .. }
    ) {
        append_registration_channel(plan, module, observed);
        plan.outcomes.push(PlanOutcome::Noop {
            scope: "Plexus programs and catalog are already current".into(),
        });
        return;
    }
    if let Some(reason) = upgrade_core_floor_refusal(observed, module) {
        plan.outcomes.push(PlanOutcome::TargetRefused {
            component: Component::Plexus,
            reason,
        });
        append_registration_channel(plan, module, observed);
        return;
    }
    if let Some(reason) = &observed.daemon_unreachable_reason {
        plan.outcomes.push(PlanOutcome::Refusal {
            reason: format!(
                "{module} requires a supervised restart, but the service is unreachable: {reason}"
            ),
        });
        return;
    }
    for target in [admin, module] {
        if let UpgradeState::UpdateAvailable { from, to, reason } = observed.target_state(target) {
            plan.outcomes.push(PlanOutcome::UpgradeAvailable {
                target,
                from,
                to,
                reason,
            });
        }
    }
    // Verify the admin command first, but commit it only after the supervised
    // module has restarted with the new catalog.
    plan_upgrade_target(plan, admin, observed, None);
    plan_upgrade_target(plan, module, observed, Some(catalog));
}

/// The adapter and launcher for local MCP servers are replaced together,
/// whether or not Service Connections itself has a new release.
fn plan_local_mcp_upgrade(
    plan: &mut UpgradePlan,
    observed: &UpgradeObserved,
    adapter: UpgradeTarget,
) {
    let updates = observed
        .roster
        .iter()
        .copied()
        .filter(|target| target.is_local_mcp())
        .filter_map(|target| match observed.target_state(target) {
            UpgradeState::UpdateAvailable { from, to, reason } => Some((target, from, to, reason)),
            _ => None,
        })
        .collect::<Vec<_>>();
    // They belong to one CortexKit release and must run on that daemon.
    let runs_on_its_daemon = |release: &str| {
        observed
            .roster
            .iter()
            .filter(|target| target.is_daemon())
            .any(|&daemon| match observed.target_state(daemon) {
                UpgradeState::UpdateAvailable { to, .. } => to == release,
                _ => observed.installed_core_version.as_deref() == Some(release),
            })
    };
    if updates.is_empty() || !updates.iter().all(|(_, _, to, _)| runs_on_its_daemon(to)) {
        plan.outcomes.push(PlanOutcome::Noop {
            scope: "the programs for local MCP servers need no change".into(),
        });
        return;
    }
    for (target, from, to, reason) in updates {
        plan.outcomes.push(PlanOutcome::UpgradeAvailable {
            target,
            from,
            to,
            reason,
        });
    }
    plan.operations
        .push(UpgradeOperation::InstallLocalMcp { target: adapter });
}

fn plan_upgrade_target(
    plan: &mut UpgradePlan,
    target: UpgradeTarget,
    observed: &UpgradeObserved,
    catalog: Option<UpgradeTarget>,
) {
    plan.operations.extend([
        UpgradeOperation::DownloadAndVerify { target },
        UpgradeOperation::CreateRollbackCopy { target },
        UpgradeOperation::ReplaceDestination { target },
        UpgradeOperation::WarmExecute { target },
    ]);
    if let Some(target) = catalog {
        plan.operations
            .push(UpgradeOperation::RefreshPlexusCatalog { target });
    }
    append_registration_channel(plan, target, observed);
    if target.module_id().is_some() {
        if observed.is_module_supervised(target) {
            plan.operations
                .push(UpgradeOperation::InitiateModuleRestart { target });
            plan.operations
                .push(UpgradeOperation::PollModuleRestartCompletion { target });
        } else {
            plan.outcomes
                .push(PlanOutcome::UnsupervisedModule { target });
        }
    } else if target.is_daemon() {
        plan.operations
            .push(UpgradeOperation::RestartDaemonViaServiceManager { target });
        plan.operations
            .push(UpgradeOperation::PollDaemonServiceReady { target });
    }
    plan.operations
        .push(UpgradeOperation::PostVerify { target });
}

fn append_registration_channel(
    plan: &mut UpgradePlan,
    target: UpgradeTarget,
    observed: &UpgradeObserved,
) {
    if observed.registration_channels_to_add.contains(&target) {
        plan.operations
            .push(UpgradeOperation::AddRegistrationChannel { target });
    }
}

#[cfg(test)]
mod message_plane_tests {
    use super::super::components::upgrade_roster;
    use super::*;

    #[test]
    fn message_plane_steps_are_planned_for_current_setup_and_upgrade() {
        let mut observed = SetupObserved::unconfigured_current_host();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Correct);
        observed.runtime = RuntimeState::Correct;
        let plan = plan_setup(&observed, &SetupRequest::install(Vec::new()));
        assert!(plan
            .operations
            .contains(&SetupOperation::ConfigureMessageHub));
        assert!(plan.operations.contains(&SetupOperation::GrantMessageKeys));
        assert!(plan
            .render()
            .contains(super::super::message_plane::GRANT_STEP));
        assert!(plan
            .render()
            .contains(super::super::message_plane::HUB_STEP));

        let observed =
            UpgradeObserved::for_roster(upgrade_roster([Component::Core, Component::Claustrum]));
        let plan = plan_upgrade(&observed);
        assert_eq!(plan.operations.iter().filter(|op| op.mutates()).count(), 3);
        assert!(plan
            .render()
            .contains("message bus: checked after the vault is live"));
        assert!(plan
            .render()
            .contains(super::super::message_plane::GRANT_STEP));
        assert!(plan
            .render()
            .contains(super::super::message_plane::HUB_STEP));
    }

    #[test]
    fn grants_of_parts_installed_before_the_vault_wait_for_the_vault() {
        let mut observed = SetupObserved::unconfigured_current_host();
        observed.claustrum_release = Some((
            format!("claustrum-v{SETUP_VAULT_FLOOR}"),
            SETUP_VAULT_FLOOR.parse().ok(),
        ));
        for component in [Component::Aft, Component::Mc] {
            observed.module_steps.insert(
                component,
                vec![SetupOperation::GrantComponentVault { component }],
            );
        }
        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Aft, Component::Mc]),
        );
        let position = |wanted: &SetupOperation| {
            plan.operations
                .iter()
                .position(|op| op == wanted)
                .unwrap_or_else(|| panic!("{wanted:?} missing from {:?}", plan.operations))
        };
        let vault_enabled = position(&SetupOperation::EnableComponent {
            component: Component::Claustrum,
        });
        // `ck auth` exists only once the vault is placed, so a fresh install
        // that grants as it places AFT fails before the vault arrives. Magic
        // Context is not installed on every system (Windows leaves it out).
        let planned = [Component::Aft, Component::Mc]
            .into_iter()
            .filter(|&component| {
                plan.operations
                    .contains(&SetupOperation::InstallComponent { component })
            })
            .collect::<Vec<_>>();
        assert!(planned.contains(&Component::Aft), "{:?}", plan.operations);
        for &component in &planned {
            let grant = position(&SetupOperation::GrantComponentVault { component });
            assert!(grant > vault_enabled, "{component} grant at {grant}");
            assert!(position(&SetupOperation::InstallComponent { component }) < vault_enabled);
        }
        let last = *planned.last().unwrap();
        assert!(
            position(&SetupOperation::GrantComponentVault { component: last })
                < position(&SetupOperation::GrantMessageKeys)
        );

        // A vault this run cannot install (no release here) leaves nothing to
        // grant to, so no part tries.
        observed.claustrum_release = None;
        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Aft, Component::Mc]),
        );
        assert!(
            !plan.validation.contains(&Component::Claustrum),
            "{:?}",
            plan.outcomes
        );
        assert!(!plan
            .operations
            .iter()
            .any(|op| matches!(op, SetupOperation::GrantComponentVault { .. })));
    }

    #[test]
    fn message_plane_grants_follow_vault_enable_and_precede_cli_replacement() {
        let mut observed = SetupObserved::unconfigured_current_host();
        observed.claustrum_release = Some((
            format!("claustrum-v{SETUP_VAULT_FLOOR}"),
            SETUP_VAULT_FLOOR.parse().ok(),
        ));
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Component::Synapse]));
        let grant = plan
            .operations
            .iter()
            .position(|op| matches!(op, SetupOperation::GrantMessageKeys))
            .unwrap();
        let enable = plan
            .operations
            .iter()
            .position(|op| {
                matches!(
                    op,
                    SetupOperation::EnableComponent {
                        component: Component::Claustrum
                    }
                )
            })
            .unwrap();
        assert_eq!(grant, enable + 1);
        assert_eq!(
            plan.operations[grant + 1..grant + 5],
            [
                SetupOperation::ConfigureMessageHub,
                SetupOperation::ConfigureMessageBus,
                SetupOperation::InstallComponent {
                    component: Component::Account
                },
                SetupOperation::InstallComponent {
                    component: Component::Synapse
                },
            ]
        );
        assert_eq!(
            plan.operations[grant + 2].to_string(),
            "message bus: checked after the vault is live"
        );

        let mut observed =
            UpgradeObserved::for_roster(upgrade_roster([Component::Core, Component::Claustrum]));
        for target in &observed.roster {
            observed.targets.insert(
                target.label().into(),
                UpgradeState::UpdateAvailable {
                    from: "0.1.0".into(),
                    to: "0.2.0".into(),
                    reason: None,
                },
            );
        }
        let plan = plan_upgrade(&observed);
        let grant = plan
            .operations
            .iter()
            .position(|op| matches!(op, UpgradeOperation::GrantMessageKeys { .. }))
            .unwrap();
        let cli = plan.operations.iter().position(|op| matches!(op, UpgradeOperation::ReplaceDestination { target } if target.is_self_replacing())).unwrap();
        let vault = plan.operations.iter().rposition(|op| matches!(op, UpgradeOperation::PostVerify { target } if target.component == Component::Claustrum)).unwrap();
        assert!(vault < grant && grant < cli, "{}", plan.render());
    }

    #[test]
    fn message_plane_grants_are_not_planned_without_an_installed_vault_or_for_uninstall() {
        let mut observed = SetupObserved::unconfigured_current_host();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed.releases.insert(
            Component::Claustrum,
            ReleaseAvailability::Unresolvable {
                reason: "no vault release".into(),
            },
        );
        let plan = plan_setup(&observed, &SetupRequest::install(Vec::new()));
        assert!(!plan.operations.contains(&SetupOperation::GrantMessageKeys));
        let plan = plan_upgrade(&UpgradeObserved::for_roster(upgrade_roster([
            Component::Core,
        ])));
        assert!(!plan
            .operations
            .iter()
            .any(|op| matches!(op, UpgradeOperation::GrantMessageKeys { .. })));
        let mut request = SetupRequest::install(Vec::new());
        request.uninstall = true;
        let plan = plan_setup(&observed, &request);
        assert!(!plan.operations.contains(&SetupOperation::GrantMessageKeys));
        assert!(!plan
            .operations
            .contains(&SetupOperation::ConfigureMessageHub));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::super::{
        components::upgrade_roster,
        model::{AlphaTarget, HostTarget, PlatformObservation, UnownedBinary},
    };
    use super::*;

    fn upgrade_target(binary: &str) -> UpgradeTarget {
        upgrade_roster(Component::ALL)
            .into_iter()
            .find(|target| target.label() == binary)
            .unwrap_or_else(|| panic!("missing upgrade target {binary}"))
    }

    fn observed_with_updates(components: impl IntoIterator<Item = Component>) -> UpgradeObserved {
        let mut observed = UpgradeObserved::for_roster(upgrade_roster(components));
        for &target in &observed.roster {
            observed.targets.insert(
                target.label().into(),
                UpgradeState::UpdateAvailable {
                    from: "1.0.0".into(),
                    to: "1.1.0".into(),
                    reason: None,
                },
            );
            if let Some(module) = target.module_id() {
                observed.supervised_modules.insert(module.into());
            }
        }
        observed
    }

    #[test]
    fn upgrade_places_the_long_restarts_after_other_parts_before_closing() {
        let mut observed = observed_with_updates(Component::ALL);
        let broca = upgrade_target("ck-broca");
        let thalamus = upgrade_target("ck-thalamus-harness");
        observed.registration_channels_to_add.insert(broca);
        let plan = plan_upgrade(&observed);
        assert!(plan.is_authorized(), "{}", plan.render());

        let other_parts = observed_with_updates(
            Component::ALL
                .into_iter()
                .filter(|part| !matches!(part, Component::Broca | Component::Thalamus)),
        );
        let without_long_restarts: Vec<_> = plan
            .operations
            .iter()
            .filter(|op| {
                !op.target().is_some_and(|target| {
                    matches!(target.component, Component::Broca | Component::Thalamus)
                })
            })
            .cloned()
            .collect();
        assert_eq!(without_long_restarts, plan_upgrade(&other_parts).operations);

        let changed: Vec<_> = plan
            .operations
            .iter()
            .filter_map(|op| match op {
                UpgradeOperation::ReplaceDestination { target }
                | UpgradeOperation::InstallLocalMcp { target }
                | UpgradeOperation::KeepApp { target } => Some(target.label()),
                _ => None,
            })
            .collect();
        assert_eq!(
            &changed[..3],
            ["ck-nats-engine", "ck-nats-server", "ck-subc"]
        );
        let mut tail = vec!["ck-broca", "broca-session", "ck-thalamus-harness"];
        if changed.contains(&super::super::components::MENU_BINARY) {
            tail.push(super::super::components::MENU_BINARY);
        }
        tail.extend(["ck", "alfonso-desktop"]);
        assert!(changed.ends_with(&tail), "{changed:?}");
        for target in [broca, thalamus] {
            let request = plan
                .operations
                .iter()
                .position(|op| *op == UpgradeOperation::InitiateModuleRestart { target })
                .unwrap();
            assert_eq!(
                plan.operations[request + 1],
                UpgradeOperation::PollModuleRestartCompletion { target }
            );
            assert_eq!(
                plan.operations[request + 2],
                UpgradeOperation::PostVerify { target }
            );
            if target == broca {
                assert_eq!(
                    plan.operations[request - 1],
                    UpgradeOperation::AddRegistrationChannel { target }
                );
            }
        }
    }

    #[test]
    fn upgrade_only_long_restarts_keeps_their_existing_order() {
        let plan = plan_upgrade(&observed_with_updates([
            Component::Thalamus,
            Component::Broca,
        ]));
        let finished: Vec<_> = plan
            .operations
            .iter()
            .filter_map(|op| match op {
                UpgradeOperation::PostVerify { target } => Some(target.label()),
                _ => None,
            })
            .collect();
        assert_eq!(
            finished,
            ["ck-broca", "broca-session", "ck-thalamus-harness"]
        );
    }

    #[derive(Default)]
    struct RecordingExecutor {
        applied: Vec<SetupOperation>,
    }

    impl SetupExecutor for RecordingExecutor {
        type Error = ();

        fn apply(&mut self, operation: &SetupOperation) -> Result<(), Self::Error> {
            self.applied.push(operation.clone());
            Ok(())
        }
    }

    fn observed_setup() -> SetupObserved {
        let mut components = BTreeMap::new();
        components.insert(Component::Core, ComponentState::Missing);
        components.insert(Component::Aft, ComponentState::Correct);
        components.insert(Component::Mc, ComponentState::Missing);
        let mut releases = BTreeMap::new();
        for component in Component::ALL {
            releases.insert(component, ReleaseAvailability::Available);
        }
        SetupObserved {
            platform: PlatformObservation::Supported(AlphaTarget::LinuxX64),
            components,
            releases,
            unowned_binaries: BTreeMap::new(),
            available_core_version: None,
            release_versions: BTreeMap::new(),
            installed_versions: BTreeMap::new(),
            listed_synapse_is_known_unsupported: false,
            claustrum_release: Some((
                format!("claustrum-v{SETUP_VAULT_FLOOR}"),
                SETUP_VAULT_FLOOR.parse().ok(),
            )),
            claustrum_binaries_owned: false,
            owned_auth_version: None,
            permissions_need_tightening: false,
            requires_core: BTreeMap::new(),
            stores: BTreeMap::new(),
            installed_core_version: None,
            core_binary_present: false,
            runtime: RuntimeState::Missing,
            configuration_refusals: BTreeMap::new(),
            module_steps: BTreeMap::new(),
            module_notes: BTreeMap::new(),
            partial_installs: BTreeMap::new(),
            local_mcp: Default::default(),
            program_files: None,
            daemon_running: false,
            running_ck_adoption: None,
            ckni: None,
            restart_required: Vec::new(),
            inventory_owned_paths: 0,
            has_bus_trust: false,
            bus_monitoring: BusMonitoring::NotDeclared,
        }
    }

    const CHECKLIST_LOCKED: [Component; 3] = REQUIRED_COMPONENTS;

    fn observed_checklist(installed: &[Component]) -> SetupObserved {
        let mut observed = observed_setup();
        observed.platform = PlatformObservation::Supported(AlphaTarget::DarwinArm64);
        observed.components = CHECKLIST_LOCKED
            .into_iter()
            .chain(installed.iter().copied())
            .map(|component| (component, ComponentState::Correct))
            .collect();
        observed.runtime = RuntimeState::Correct;
        observed
    }

    fn checklist_selection(parts: impl IntoIterator<Item = Component>) -> BTreeSet<Component> {
        CHECKLIST_LOCKED.into_iter().chain(parts).collect()
    }

    fn checklist_ticks(checklist: &SetupChecklist) -> BTreeSet<Component> {
        checklist
            .rows()
            .iter()
            .filter(|row| row.ticked)
            .map(|row| row.component)
            .collect()
    }

    #[test]
    fn setup_motor_is_opt_in_and_plans_its_dependencies() {
        let mut observed = observed_setup();
        let component = Component::Motor;
        observed
            .releases
            .insert(component, ReleaseAvailability::Available);
        let installs = |component| SetupOperation::InstallComponent { component };

        for (first_install, yes) in [(false, false), (false, true), (true, false)] {
            let mut request = SetupRequest::install(Vec::new());
            request.first_install = first_install;
            request.yes = yes;
            let plan = plan_setup_for_stream(&observed, &request);
            assert!(!plan
                .operations
                .iter()
                .any(|op| op.component() == Some(component)));
            assert!(!plan.validation.contains(&component));
            let parts =
                super::super::presentation::parts(&observed, &plan, &request, &BTreeMap::new());
            assert!(!parts.iter().any(|part| part.component == component));
        }

        let plan = plan_setup(&observed, &SetupRequest::install(vec![component]));
        assert!(plan.is_authorized(), "{:?}", plan.outcomes);
        let position = |step| plan.operations.iter().position(|op| op == &step).unwrap();
        assert!(position(installs(Component::Account)) < position(installs(component)));
        assert!(position(SetupOperation::ConfigureMessageBus) < position(installs(component)));
        assert!(plan.validation.contains(&component));

        let installed = observed_checklist(&[component]);
        let checklist = SetupChecklist::from_observed(&installed);
        let without_motor = checklist_selection([]);
        assert!(checklist
            .plan(&installed, &without_motor)
            .unwrap()
            .operations
            .contains(&SetupOperation::RemoveComponent { component }));
    }

    #[test]
    fn setup_synapse_can_be_chosen_even_if_a_full_run_would_skip_it() {
        let mut observed = observed_checklist(&[]);
        observed.listed_synapse_is_known_unsupported = true;
        let component = Component::Synapse;
        let install = SetupOperation::InstallComponent { component };
        let full = plan_setup(&observed, &SetupRequest::install(Vec::new()));
        assert!(!full.operations.contains(&install));

        let checklist = SetupChecklist::from_observed(&observed);
        let row = checklist
            .rows()
            .iter()
            .find(|row| row.component == component)
            .unwrap();
        assert!(!row.ticked);
        let chosen = checklist_selection([component]);
        assert!(checklist
            .plan(&observed, &chosen)
            .unwrap()
            .operations
            .contains(&install));
    }

    #[test]
    fn setup_synapse_upgrade_stops_the_windows_group_before_placing_any_member() {
        let module = UpgradeTarget {
            component: Component::Synapse,
            binary: "ck-synapse",
            module_id: Some("synapse"),
        };
        let worker = UpgradeTarget {
            binary: "ck-synapse-worker-vulkan",
            module_id: None,
            ..module
        };
        for target in AlphaTarget::ALL {
            let mut observed = UpgradeObserved::for_roster(vec![module, worker]);
            observed.platform = PlatformObservation::Supported(target);
            observed.targets.insert(
                worker.label().into(),
                UpgradeState::UpdateAvailable {
                    from: "1.0.0".into(),
                    to: "1.0.1".into(),
                    reason: Some("different digest".into()),
                },
            );
            let plan = plan_upgrade(&observed);
            assert!(plan.is_authorized(), "{target}: {plan:?}");
            let cutover: Vec<_> = plan
                .operations
                .into_iter()
                .filter(|operation| {
                    matches!(
                        operation,
                        UpgradeOperation::StopModule { .. }
                            | UpgradeOperation::ReplaceDestination { .. }
                            | UpgradeOperation::StartModule { .. }
                    )
                })
                .collect();
            if matches!(target, AlphaTarget::WindowsX64 | AlphaTarget::WindowsArm64) {
                assert_eq!(
                    cutover,
                    [
                        UpgradeOperation::StopModule { target: module },
                        UpgradeOperation::ReplaceDestination { target: worker },
                        UpgradeOperation::ReplaceDestination { target: module },
                        UpgradeOperation::StartModule { target: module },
                    ],
                    "{target}"
                );
            } else {
                assert_eq!(
                    cutover,
                    [UpgradeOperation::ReplaceDestination { target: worker }],
                    "{target}"
                );
            }
        }
    }

    #[test]
    fn setup_checklist_offers_parseable_builds_in_component_order() {
        // Every target offers every part, Browser and Computer Use on Windows
        // included.
        for target in AlphaTarget::ALL {
            let mut observed = observed_checklist(&[]);
            observed.platform = PlatformObservation::Supported(target);
            let checklist = SetupChecklist::from_observed(&observed);
            let offered: Vec<_> = checklist.rows().iter().map(|row| row.component).collect();
            assert_eq!(
                offered,
                checklist_components().collect::<Vec<_>>(),
                "{target}"
            );
            assert!(offered.contains(&Component::Cerebellum), "{target}");
            assert_eq!(checklist_ticks(&checklist), checklist_selection([]));
            assert_eq!(
                checklist
                    .rows()
                    .iter()
                    .filter(|row| row.locked)
                    .map(|row| row.component)
                    .collect::<Vec<_>>(),
                CHECKLIST_LOCKED
            );
        }
    }

    #[test]
    fn setup_checklist_never_offers_or_removes_alfonso_desktop() {
        // The app is installed and removed by setup's own desktop steps. An
        // installed copy is not a checklist row, and leaving it unticked (it
        // cannot be ticked) must not plan its removal.
        let mut observed = observed_checklist(&[]);
        observed.platform = PlatformObservation::Supported(AlphaTarget::LinuxX64);
        observed
            .components
            .insert(Component::AlfonsoDesktop, ComponentState::Configured);
        observed
            .releases
            .insert(Component::AlfonsoDesktop, ReleaseAvailability::Available);
        let checklist = SetupChecklist::from_observed(&observed);
        assert!(checklist
            .rows()
            .iter()
            .all(|row| row.component != Component::AlfonsoDesktop));
        let plan = checklist.plan(&observed, &checklist_selection([])).unwrap();
        assert!(!plan.operations.contains(&SetupOperation::RemoveComponent {
            component: Component::AlfonsoDesktop
        }));
    }

    #[test]
    fn setup_checklist_keeps_installed_parts_without_a_release() {
        let mut observed = observed_checklist(&[Component::Aft]);
        observed.releases.extend([
            (
                Component::Aft,
                ReleaseAvailability::NotYetPublished {
                    release_tag: "latest".into(),
                    missing_asset: "ck-aft".into(),
                },
            ),
            (
                Component::Entorhinal,
                ReleaseAvailability::Incomplete {
                    missing_asset: "ck-entorhinal".into(),
                },
            ),
            (
                Component::Insula,
                ReleaseAvailability::Unresolvable {
                    reason: "offline".into(),
                },
            ),
        ]);
        let checklist = SetupChecklist::from_observed(&observed);
        let offered: BTreeSet<_> = checklist.rows().iter().map(|row| row.component).collect();
        assert!(offered.contains(&Component::Aft));
        for component in [
            Component::Entorhinal,
            Component::Plexus,
            Component::Cerebellum,
            Component::Basal,
            Component::Insula,
        ] {
            assert!(!offered.contains(&component), "offered {component}");
        }
        let plan = checklist.plan(&observed, &checklist_selection([])).unwrap();
        assert_eq!(
            plan.operations,
            [SetupOperation::RemoveComponent {
                component: Component::Aft
            }]
        );
    }

    #[test]
    fn setup_checklist_names_locked_parts_and_missing_needs() {
        let observed = observed_checklist(&[Component::Entorhinal, Component::Plexus]);
        let checklist = SetupChecklist::from_observed(&observed);
        for component in CHECKLIST_LOCKED {
            let mut answer = checklist_ticks(&checklist);
            answer.remove(&component);
            assert_eq!(
                checklist.validate(&answer),
                Err(SetupChoiceError::Refused(format!(
                    "These parts are always installed: {}",
                    part_name(component)
                )))
            );
        }
        assert_eq!(
            checklist.validate(&checklist_selection([Component::Plexus])),
            Err(SetupChoiceError::Refused(format!(
                "Your selection is missing required parts: {}",
                part_name(Component::Entorhinal)
            )))
        );
        assert!(checklist.validate(&checklist_ticks(&checklist)).is_ok());
    }

    #[test]
    fn setup_checklist_starting_ticks_repair_a_missing_need() {
        let observed = observed_checklist(&[Component::Plexus]);
        let checklist = SetupChecklist::from_observed(&observed);
        let plexus = checklist
            .rows()
            .iter()
            .find(|row| row.component == Component::Plexus)
            .unwrap();
        assert_eq!(
            plexus
                .requires
                .iter()
                .map(|&index| checklist.rows()[index].component)
                .collect::<Vec<_>>(),
            [Component::Claustrum, Component::Entorhinal]
        );
        let entorhinal = checklist
            .rows()
            .iter()
            .find(|row| row.component == Component::Entorhinal)
            .unwrap();
        assert!(entorhinal.ticked && !entorhinal.installed && !entorhinal.locked);
        let starting = checklist_ticks(&checklist);
        assert_eq!(
            starting,
            checklist_selection([Component::Plexus, Component::Entorhinal])
        );
        assert_eq!(
            checklist.request(&starting).optional_components,
            [Component::Entorhinal]
        );
        let plan = checklist.plan(&observed, &starting).unwrap();
        assert!(plan.is_authorized(), "{}", plan.render());
        assert_eq!(
            plan.operations
                .iter()
                .filter_map(|op| match op {
                    SetupOperation::InstallComponent { component } => Some(*component),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [Component::Entorhinal]
        );
        assert!(!plan.validation.contains(&Component::Plexus));
    }

    #[test]
    fn setup_checklist_can_remove_an_installed_part_with_an_unavailable_need() {
        let mut observed = observed_checklist(&[Component::Plexus]);
        observed
            .releases
            .insert(Component::Entorhinal, ReleaseAvailability::NotRequired);
        let checklist = SetupChecklist::from_observed(&observed);
        let starting = checklist_ticks(&checklist);
        assert_eq!(starting, checklist_selection([Component::Plexus]));
        assert!(!checklist
            .rows()
            .iter()
            .any(|row| row.component == Component::Entorhinal));
        assert_eq!(
            checklist.body(),
            [format!(
                "{} needs {}, which isn't installed and can't be installed now.",
                part_name(Component::Plexus),
                part_name(Component::Entorhinal)
            )]
        );
        assert_eq!(
            checklist.plan(&observed, &starting),
            Err(SetupChoiceError::Refused(format!(
                "Your selection is missing required parts: {}",
                part_name(Component::Entorhinal)
            )))
        );
        let plan = checklist.plan(&observed, &checklist_selection([])).unwrap();
        assert_eq!(
            plan.operations,
            [SetupOperation::RemoveComponent {
                component: Component::Plexus
            }]
        );
    }

    #[test]
    fn setup_checklist_mixed_plan_uses_the_named_install_plan_and_one_remove_operation() {
        use super::super::presentation::{done_phrase, parts, working_phrase};

        let observed = observed_checklist(&[Component::Aft]);
        let checklist = SetupChecklist::from_observed(&observed);
        let chosen = checklist_selection([Component::Cingulate]);
        let request = checklist.request(&chosen);
        let mut ordinary = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Cingulate]),
        );
        let plan = checklist.plan(&observed, &chosen).unwrap();
        let remove = SetupOperation::RemoveComponent {
            component: Component::Aft,
        };
        ordinary.operations.push(remove.clone());
        assert_eq!(plan, ordinary);
        assert!(plan.is_authorized());
        let rows = parts(
            &observed,
            &plan,
            &request,
            &BTreeMap::from([(Component::Aft, 123), (Component::Cingulate, 456)]),
        );
        let removed = rows
            .iter()
            .find(|row| row.component == Component::Aft)
            .unwrap();
        assert_eq!(removed.action, "remove");
        assert_eq!(removed.planned, "would remove");
        assert_eq!(removed.download_bytes, 0);
        let added = rows
            .iter()
            .find(|row| row.component == Component::Cingulate)
            .unwrap();
        assert_eq!(added.action, "install");
        assert_eq!(added.download_bytes, 456);
        assert_eq!(working_phrase(std::slice::from_ref(&remove)), "removing");
        assert_eq!(done_phrase(Component::Aft, &[remove]), "removed");
    }

    #[test]
    fn setup_checklist_pure_removal_and_unchanged_plans_do_not_repair_or_install() {
        let mut observed = observed_checklist(&[Component::Aft, Component::Insula]);
        observed.permissions_need_tightening = true;
        observed.runtime = RuntimeState::Missing;
        let checklist = SetupChecklist::from_observed(&observed);
        let chosen = checklist_selection([]);
        let request = checklist.request(&chosen);
        assert!(request.optional_components.is_empty());
        let plan = checklist.plan(&observed, &chosen).unwrap();
        assert_eq!(
            plan.operations,
            [Component::Aft, Component::Insula]
                .map(|component| SetupOperation::RemoveComponent { component })
        );
        assert_eq!(plan.mutation_count(), 2);
        let rows = super::super::presentation::parts(&observed, &plan, &request, &BTreeMap::new());
        assert_eq!(
            rows.iter()
                .map(|row| (row.component, row.action))
                .collect::<Vec<_>>(),
            [(Component::Aft, "remove"), (Component::Insula, "remove")]
        );

        let unchanged = checklist
            .plan(&observed, &checklist_ticks(&checklist))
            .unwrap();
        assert!(unchanged.operations.is_empty());
        assert_eq!(unchanged.mutation_count(), 0);
        assert!(super::super::presentation::parts(
            &observed,
            &unchanged,
            &request,
            &BTreeMap::new()
        )
        .is_empty());
    }

    #[test]
    fn setup_checklist_rejects_an_answer_if_the_installed_set_changed() {
        let first = observed_checklist(&[Component::Aft]);
        let checklist = SetupChecklist::from_observed(&first);
        let mut next = first.clone();
        next.components
            .insert(Component::Insula, ComponentState::Configured);
        assert_eq!(
            checklist.plan(&next, &checklist_selection([])),
            Err(SetupChoiceError::PlanChanged)
        );
        next.components.remove(&Component::Insula);
        next.components
            .insert(Component::Aft, ComponentState::Configured);
        assert!(checklist.plan(&next, &checklist_selection([])).is_ok());
    }

    #[test]
    fn setup_checklist_preserves_the_named_installs_selected_only_refusal() {
        let first = observed_checklist(&[Component::Aft]);
        let checklist = SetupChecklist::from_observed(&first);
        let chosen = checklist_selection([Component::Cingulate]);
        let mut next = first.clone();
        next.unowned_binaries.insert(
            Component::Cingulate,
            vec![UnownedBinary {
                path: "test/bin/ck-cingulate".into(),
                version: None,
                release_version: None,
            }],
        );
        let ordinary = plan_setup(&next, &SetupRequest::install(vec![Component::Cingulate]));
        let plan = checklist.plan(&next, &chosen).unwrap();
        assert_eq!(plan, ordinary);
        let refusal = plan.blocking_outcome().unwrap().to_string();
        assert!(refusal.contains("test/bin/ck-cingulate"), "{refusal}");
        let mut executor = RecordingExecutor::default();
        execute_setup(&plan, ExecutionMode::Apply, &mut executor).unwrap();
        assert!(executor.applied.is_empty());
    }

    #[test]
    fn account_component_is_planned_after_the_vault_without_module_steps() {
        for picks in [vec![], vec![Component::Aft]] {
            let request = SetupRequest::install(picks);
            let mut observed = observed_setup();
            let plan = plan_setup(&observed, &request);
            let vault = plan
                .operations
                .iter()
                .position(|op| {
                    *op == SetupOperation::InstallComponent {
                        component: Component::Claustrum,
                    }
                })
                .unwrap();
            let account = Component::ALL
                .into_iter()
                .find(|c| c.label() == "account")
                .expect("Account is a setup component");
            let account_ops = plan
                .operations
                .iter()
                .enumerate()
                .filter(|(_, op)| op.component() == Some(account))
                .collect::<Vec<_>>();
            assert_eq!(account_ops.len(), 1, "{}", plan.render());
            assert!(account_ops[0].0 > vault);
            assert_eq!(
                *account_ops[0].1,
                SetupOperation::InstallComponent { component: account }
            );
            assert!(!plan.validation.contains(&account));

            observed.releases.insert(
                account,
                ReleaseAvailability::Incomplete {
                    missing_asset: "ck-account".into(),
                },
            );
            let plan = plan_setup(&observed, &request);
            assert!(
                matches!(plan.blocking_outcome(), Some(PlanOutcome::ReleaseIncomplete {
                component, missing_asset, ..
            }) if *component == account && missing_asset == "ck-account")
            );
            let mut executor = RecordingExecutor::default();
            execute_setup(&plan, ExecutionMode::Apply, &mut executor).unwrap();
            assert!(executor.applied.is_empty());
        }
    }

    #[test]
    fn account_component_is_locked_and_added_by_choose_on_a_vault_only_install() {
        let mut observed = observed_checklist(&[]);
        observed
            .components
            .retain(|component, _| component.label() != "account");
        let checklist = SetupChecklist::from_observed(&observed);
        let (index, row) = checklist
            .rows()
            .iter()
            .enumerate()
            .find(|(_, row)| row.component.label() == "account")
            .expect("Account appears in the checklist");
        assert!(row.locked && row.ticked && !row.installed);
        let vault_index = checklist
            .rows()
            .iter()
            .position(|row| row.component == Component::Claustrum)
            .unwrap();
        assert!(vault_index < index && row.requires.contains(&vault_index));
        let chosen = checklist_ticks(&checklist);
        let plan = checklist.plan(&observed, &chosen).unwrap();
        assert!(plan.is_authorized(), "{}", plan.render());
        assert!(plan.operations.contains(&SetupOperation::InstallComponent {
            component: row.component
        }));
        let mut bad = chosen;
        bad.remove(&row.component);
        assert!(checklist.validate(&bad).is_err());
    }

    #[test]
    fn account_component_needs_vault_0_5_for_both_fresh_and_existing_setups() {
        let request = SetupRequest::install(vec![Component::Aft]);
        let mut observed = observed_setup();
        let old = "0.4.0".parse::<CoreVersion>().unwrap();
        let current = "0.5.0".parse::<CoreVersion>().unwrap();
        observed.claustrum_release = Some(("claustrum-v0.4.0".into(), Some(old)));
        let plan = plan_setup(&observed, &request);
        assert!(plan
            .blocking_outcome()
            .unwrap()
            .to_string()
            .contains("needs the vault at 0.5.0"));

        observed.claustrum_release = Some(("claustrum-v0.5.0".into(), Some(current)));
        assert!(plan_setup(&observed, &request).is_authorized());
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Correct);
        observed.owned_auth_version = Some(Ok(old));
        let plan = plan_setup(&observed, &request);
        assert!(plan
            .blocking_outcome()
            .unwrap()
            .to_string()
            .contains("run ck upgrade"));
        observed.owned_auth_version = Some(Ok(current));
        assert!(plan_setup(&observed, &request).is_authorized());
    }

    #[test]
    fn setup_requires_usable_claustrum_for_every_install_selection() {
        const UNAVAILABLE: &str =
            "the vault has no complete release for this computer, and CortexKit needs it";
        const OLD_OWNED: &str =
            "the vault is older than this setup needs; run ck upgrade, then ck setup";
        let floor = SETUP_VAULT_FLOOR.parse::<CoreVersion>().unwrap();
        let old = "0.0.0".parse::<CoreVersion>().unwrap();
        assert!(old < floor);
        let old_index = || Some(("claustrum-v0.0.0".into(), Some(old)));
        let too_old = format!(
            "CortexKit needs the vault at {SETUP_VAULT_FLOOR} or later; claustrum-v0.0.0 is older"
        );

        for picks in [vec![], vec![Component::Claustrum], vec![Component::Aft]] {
            let request = SetupRequest::install(picks);
            let base = observed_setup();
            let mut incomplete = base.clone();
            incomplete.releases.insert(
                Component::Claustrum,
                ReleaseAvailability::Incomplete {
                    missing_asset: "ck-auth".into(),
                },
            );
            let mut old_release = base.clone();
            old_release.claustrum_release = old_index();
            let mut old_owned = base.clone();
            old_owned.owned_auth_version = Some(Ok(old));
            let mut unreadable = base.clone();
            unreadable.owned_auth_version = Some(Err(()));
            for (observed, reason) in [
                (&incomplete, UNAVAILABLE),
                (&old_release, too_old.as_str()),
                (&old_owned, OLD_OWNED),
                (&unreadable, OLD_OWNED),
            ] {
                let plan = plan_setup(observed, &request);
                assert_eq!(
                    plan.blocking_outcome(),
                    Some(&PlanOutcome::Refusal {
                        reason: reason.into()
                    })
                );
                let mut executor = RecordingExecutor::default();
                assert!(execute_setup(&plan, ExecutionMode::Apply, &mut executor)
                    .unwrap()
                    .applied
                    .is_empty());
            }

            let fresh = plan_setup(&base, &request);
            assert!(fresh.is_authorized(), "{}", fresh.render());
            assert!(fresh
                .operations
                .contains(&SetupOperation::InstallComponent {
                    component: Component::Claustrum
                }));
            assert!(fresh
                .operations
                .contains(&SetupOperation::ConfigureMessageBus));

            // Both binaries are already in place, even if their configuration needs repair.
            let mut installed = base;
            installed.claustrum_release = old_index();
            installed.claustrum_binaries_owned = true;
            installed.owned_auth_version = Some(Ok(floor));
            let plan = plan_setup(&installed, &request);
            assert!(plan.is_authorized(), "{}", plan.render());
            assert!(
                !plan.operations.contains(&SetupOperation::InstallComponent {
                    component: Component::Claustrum
                })
            );
            assert!(plan
                .operations
                .contains(&SetupOperation::ConfigureMessageBus));
        }
    }

    #[test]
    fn bare_setup_places_only_missing_installable_modules() {
        let mut observed = observed_setup();
        observed.platform = PlatformObservation::Supported(AlphaTarget::WindowsX64);
        observed.releases.insert(
            Component::Synapse,
            ReleaseAvailability::Incomplete {
                missing_asset: "ck-synapse-windows-x64.zip".into(),
            },
        );
        observed.releases.insert(
            Component::Plexus,
            ReleaseAvailability::Incomplete {
                missing_asset: "ck-plexus-windows-x64.zip".into(),
            },
        );
        observed.releases.insert(
            Component::Basal,
            ReleaseAvailability::Incomplete {
                missing_asset: "ck-basal-windows-x64.zip".into(),
            },
        );
        let plan = plan_setup(&observed, &SetupRequest::install(Vec::new()));
        assert!(plan.is_authorized());
        assert_eq!(
            plan.validation,
            [
                Component::Core,
                Component::Aft,
                Component::Mc,
                Component::Insula,
                Component::Claustrum,
                Component::Fusiform,
                Component::Cingulate,
                Component::Entorhinal,
                Component::Astrocyte,
                Component::Striatum,
                Component::Broca,
                Component::Cerebellum,
                Component::Callosum,
                Component::Thalamus,
                Component::Prefrontal,
                Component::Occipital,
                Component::Colliculus,
                Component::Engram,
            ]
        );
        for component in [Component::Synapse, Component::Plexus, Component::Basal] {
            assert!(plan.outcomes.iter().any(|outcome| matches!(outcome,
                PlanOutcome::LeftOut { component: omitted, .. } if *omitted == component)));
        }
    }

    #[test]
    fn bare_setup_places_nothing_when_everything_is_installed() {
        let mut observed = observed_setup();
        for component in Component::ALL {
            observed
                .components
                .insert(component, ComponentState::Correct);
        }
        let plan = plan_setup(&observed, &SetupRequest::install(Vec::new()));
        assert!(!plan.operations.iter().any(|operation| matches!(
            operation,
            SetupOperation::InstallComponent { .. } | SetupOperation::ConfigureComponent { .. }
        )));
    }

    #[test]
    fn bare_setup_plans_the_new_stack_when_all_target_assets_are_available() {
        for target in AlphaTarget::ALL {
            let mut observed = observed_setup();
            observed.platform = PlatformObservation::Supported(target);
            let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
            assert!(plan.is_authorized(), "{target}: {}", plan.render());
            for component in [
                Component::Callosum,
                Component::Thalamus,
                Component::Prefrontal,
                Component::Occipital,
                Component::Colliculus,
                Component::Engram,
            ] {
                assert!(
                    plan.validation.contains(&component),
                    "{target}: {component}"
                );
                for step in [
                    SetupOperation::InstallComponent { component },
                    SetupOperation::ConfigureComponent { component },
                    SetupOperation::EnableComponent { component },
                ] {
                    assert!(plan.operations.contains(&step), "{target}: {step}");
                }
            }
        }
    }

    #[test]
    fn bare_setup_platform_goldens() {
        const COMMON: &str = "install CortexKit\ninstall aft\ninstall insula — file/API providers; cookies only from vault deposits on every OS, never browser stores\ninstall claustrum\ninstall CortexKit account\ninstall synapse — healthy immediately with an empty catalog; inference remains typed-refused until model.load arrives\ninstall fusiform (Model Catalog)\ninstall cingulate (Approvals)\ninstall entorhinal (Fonsos and Projects)\ninstall astrocyte (Spending Tracker)\ninstall striatum (AI Model Routing)\ninstall broca (Model Runner)";
        const CEREBELLUM: &str = "install cerebellum (Browser and Computer Use)";
        const PLEXUS: &str = "install plexus (Service Connections)";
        const BASAL: &str = "install basal (Automations)";
        const DEVICES: &str =
            "install callosum (Connected Devices)\ninstall thalamus (Third-Party Harnesses)";
        const PREFRONTAL: &str = "install prefrontal (Agent Coordination)";
        const APPS: &str = "install occipital (Chat Views)\ninstall colliculus (Voice and Media)\ninstall engram (Backup and Restore)";
        const CATALOG: &str = "fusiform (Model Catalog): fetching the model catalog";
        let unpublished = format!("mc: left out — {}", super::super::text::MC_UNPUBLISHED_NOTE);
        for (target, expected) in [
            (AlphaTarget::DarwinArm64, format!("{COMMON}\n{CEREBELLUM}\n{PLEXUS}\n{BASAL}\n{DEVICES}\n{PREFRONTAL}\n{APPS}\n{unpublished}\n{CATALOG}")),
            (AlphaTarget::LinuxX64, format!("{COMMON}\n{CEREBELLUM}\n{PLEXUS}\n{BASAL}\n{DEVICES}\n{PREFRONTAL}\n{APPS}\n{unpublished}\n{CATALOG}")),
            (AlphaTarget::WindowsX64, format!("{COMMON}\n{CEREBELLUM}\n{DEVICES}\n{PREFRONTAL}\n{APPS}\n{unpublished}\n{CATALOG}\nplexus (Service Connections): left out — no ck-plexus-windows-x64.zip asset in v0.1.0 yet\nbasal (Automations): left out — no ck-basal-windows-x64.zip asset in v0.2.0 yet")),
        ] {
            let mut observed = observed_setup();
            observed.components.clear();
            observed.platform = PlatformObservation::Supported(target);
            observed.releases.insert(Component::Mc, ReleaseAvailability::DeclaredUnavailable {
                message: super::super::text::MC_UNPUBLISHED_NOTE.to_string(),
            });
            if target == AlphaTarget::WindowsX64 {
                observed.releases.insert(Component::Plexus, ReleaseAvailability::NotYetPublished {
                    release_tag: "v0.1.0".into(), missing_asset: "ck-plexus-windows-x64.zip".into(),
                });
                observed.releases.insert(Component::Basal, ReleaseAvailability::NotYetPublished {
                    release_tag: "v0.2.0".into(), missing_asset: "ck-basal-windows-x64.zip".into(),
                });
            }
            let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
            assert!(plan.is_authorized(), "{target}: {}", plan.render());
            let visible = plan.operations.iter()
                .filter(|op| matches!(op, SetupOperation::InstallComponent { .. }))
                .map(ToString::to_string)
                .chain(plan.outcomes.iter().filter(|outcome| outcome.is_default_setup_note()).map(ToString::to_string))
                .collect::<Vec<_>>().join("\n");
            assert_eq!(visible, expected, "{target}");
            assert!(!plan.render().contains("Optional modules:"));
        }
    }

    #[test]
    fn explicit_setup_names_implicit_missing_needs_including_only_dependencies() {
        use Component::*;
        let mut observed = observed_setup();
        for (picks, roster, expected) in [
            (
                vec![Cerebellum],
                vec![Core, Claustrum, Cingulate, Entorhinal, Cerebellum],
                "cerebellum needs claustrum, cingulate and entorhinal; they will be installed too",
            ),
            (
                vec![Cerebellum, Cingulate],
                vec![Core, Claustrum, Cingulate, Entorhinal, Cerebellum],
                "cerebellum needs claustrum and entorhinal; they will be installed too",
            ),
            (
                vec![Striatum],
                vec![Core, Claustrum, Fusiform, Striatum],
                "striatum needs claustrum and fusiform; they will be installed too",
            ),
            (
                vec![Plexus],
                vec![Core, Claustrum, Entorhinal, Plexus],
                "plexus needs claustrum and entorhinal; they will be installed too",
            ),
        ] {
            let plan = plan_setup(&observed, &SetupRequest::install(picks));
            assert_eq!(plan.validation, roster);
            assert!(plan.outcomes.contains(&PlanOutcome::SetupNote {
                message: expected.into()
            }));
        }
        observed
            .components
            .insert(Claustrum, ComponentState::Correct);
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Broca]));
        assert!(plan.outcomes.contains(&PlanOutcome::SetupNote {
            message: "broca needs fusiform and striatum; they will be installed too".into()
        }));
        // Windows plans Browser and Computer Use like any other platform, so a
        // missing need is what refuses it there.
        observed.platform = PlatformObservation::Supported(AlphaTarget::WindowsX64);
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Cerebellum]));
        assert!(plan.is_authorized(), "{}", plan.render());
        assert!(plan.validation.contains(&Cerebellum));
        observed.releases.insert(
            Cingulate,
            ReleaseAvailability::Unresolvable {
                reason: "missing release".into(),
            },
        );
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Cerebellum]));
        assert!(
            matches!(plan.blocking_outcome(), Some(PlanOutcome::Refusal { reason })
                if reason.contains("cingulate") && reason.contains("missing release")),
            "{:?}",
            plan.blocking_outcome()
        );
    }

    #[test]
    fn setup_checks_needs_and_installed_state_before_new_release_eligibility() {
        use Component::*;
        let mut observed = observed_setup();
        observed.components.insert(Core, ComponentState::Correct);
        observed.installed_core_version = Some("1.0.0".into());
        observed.requires_core.insert(Fusiform, "2.0.0".into());
        let explicit = SetupRequest::install(vec![Striatum]);
        let plan = plan_setup(&observed, &explicit);
        assert!(
            matches!(plan.blocking_outcome(), Some(PlanOutcome::Refusal { reason })
            if reason.contains("Model Catalog needs CortexKit 2.0.0 or later"))
        );
        let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
        assert!(plan.is_authorized());
        assert!(!plan.validation.contains(&Fusiform));
        assert!(!plan.validation.contains(&Striatum));
        assert!(plan
            .outcomes
            .iter()
            .any(|outcome| matches!(outcome, PlanOutcome::LeftOut {
            component: Striatum, reason,
        } if reason.contains("striatum needs fusiform"))));

        for component in [Fusiform, Broca] {
            observed
                .components
                .insert(component, ComponentState::Correct);
            observed.releases.insert(
                component,
                ReleaseAvailability::Unresolvable {
                    reason: "no index entry".into(),
                },
            );
        }
        let plan = plan_setup(&observed, &explicit);
        assert!(plan.is_authorized());
        assert!(plan.operations.contains(&SetupOperation::InstallComponent {
            component: Striatum
        }));
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Broca]));
        assert!(plan.is_authorized());
        assert!(plan.outcomes.contains(&PlanOutcome::Noop {
            scope: "broca is already correct".into()
        }));
        assert!(!plan
            .operations
            .iter()
            .any(|op| op.component() == Some(Broca)));
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Cingulate]));
        assert_eq!(plan.validation, [Core, Claustrum, Cingulate]);
    }

    #[test]
    fn bare_setup_leaves_out_an_incomplete_need_or_conflicting_config_and_dependents() {
        use Component::*;
        for reason in ["ck-models-linux-x64.zip", "modules.fusiform"] {
            let mut observed = observed_setup();
            if reason.ends_with(".zip") {
                observed.releases.insert(
                    Fusiform,
                    ReleaseAvailability::Incomplete {
                        missing_asset: reason.into(),
                    },
                );
            } else {
                observed.configuration_refusals.insert(
                    Fusiform,
                    format!("user-owned configuration conflicts at key '{reason}'"),
                );
            }
            let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
            assert!(plan.is_authorized());
            for component in [Fusiform, Astrocyte, Striatum, Broca] {
                assert!(!plan.validation.contains(&component));
                assert!(!plan
                    .operations
                    .iter()
                    .any(|op| op.component() == Some(component)));
                assert!(plan.outcomes.iter().any(|outcome| matches!(outcome,
                    PlanOutcome::LeftOut { component: omitted, reason: message } if *omitted == component && message.contains(reason))));
            }
            assert!(plan.validation.contains(&Cerebellum));
            let plan = plan_setup(&observed, &SetupRequest::install(vec![Striatum]));
            assert!(
                matches!(plan.blocking_outcome(), Some(PlanOutcome::Refusal { reason: message })
                if message.contains("fusiform") && message.contains(reason))
            );
        }
    }

    #[test]
    fn setup_unowned_broca_must_report_the_release_version_to_reach_adoption() {
        let mut observed = observed_setup();
        let path = Path::new("/managed/bin/ck-broca");
        for same_version in [false, true] {
            observed.unowned_binaries.insert(
                Component::Broca,
                vec![UnownedBinary {
                    path: path.to_owned(),
                    version: Some(if same_version { "1.0.0" } else { "0.9.0" }.into()),
                    release_version: Some("1.0.0".into()),
                }],
            );
            let bare = plan_setup(&observed, &SetupRequest::install(vec![]));
            let explicit = plan_setup(&observed, &SetupRequest::install(vec![Component::Broca]));
            assert!(bare.is_authorized());
            assert_eq!(explicit.is_authorized(), same_version);
            for plan in [&bare, &explicit] {
                assert_eq!(
                    plan.operations.contains(&SetupOperation::InstallComponent {
                        component: Component::Broca
                    }),
                    same_version
                );
            }
            if !same_version {
                assert!(bare.outcomes.iter().any(|outcome| matches!(outcome,
                    PlanOutcome::LeftOut { component: Component::Broca, reason } if reason.contains("/managed/bin/ck-broca"))));
                assert!(explicit
                    .blocking_outcome()
                    .unwrap()
                    .to_string()
                    .contains("/managed/bin/ck-broca"));
            }
        }
    }

    #[test]
    fn setup_partial_install_places_only_matching_commands_or_advises_upgrade() {
        let component = Component::Cerebellum;
        let mut observed = observed_setup();
        observed.platform = PlatformObservation::Supported(AlphaTarget::DarwinArm64);
        let request = SetupRequest::install(vec![component]);
        for matches in [false, true] {
            observed.partial_installs.insert(
                component,
                super::super::model::PartialInstall {
                    missing_commands: vec!["ck-cerebellum-native-host"],
                    module_matches_release: matches,
                    module_state: ComponentState::Correct,
                },
            );
            let plan = plan_setup(&observed, &request);
            assert!(plan.is_authorized());
            assert!(plan.validation.contains(&component));
            assert_eq!(
                plan.operations
                    .iter()
                    .filter(|op| op.component() == Some(component))
                    .collect::<Vec<_>>(),
                if matches {
                    vec![&SetupOperation::InstallComponent {
                        component: Component::Cerebellum,
                    }]
                } else {
                    vec![]
                }
            );
            assert_eq!(
                plan.outcomes.contains(&PlanOutcome::SetupNote {
                    message: "run ck upgrade, then ck setup, to add ck-cerebellum-native-host"
                        .into()
                }),
                !matches
            );
        }
    }

    #[test]
    fn core_gateway_configuration_is_rescanned_on_an_existing_runtime() {
        let mut observed = observed_setup();
        observed.core_binary_present = true;
        observed.runtime = RuntimeState::Correct;
        let plan = plan_setup(&observed, &SetupRequest::install(Vec::new()));
        let configure = plan
            .operations
            .iter()
            .position(|operation| {
                matches!(
                    operation,
                    SetupOperation::ConfigureComponent {
                        component: Component::Core
                    }
                )
            })
            .unwrap();
        let rescan = plan
            .operations
            .iter()
            .position(|operation| {
                matches!(
                    operation,
                    SetupOperation::RescanComponent {
                        component: Component::Core
                    }
                )
            })
            .expect("core gateway needs a rescan");
        assert!(configure < rescan);
    }

    fn installed_core_setup(installed_version: Option<&str>) -> SetupObserved {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed
            .components
            .insert(Component::Aft, ComponentState::Missing);
        observed
            .requires_core
            .insert(Component::Aft, "0.17.20".to_string());
        observed.installed_core_version = installed_version.map(ToOwned::to_owned);
        observed.core_binary_present = true;
        observed.runtime = RuntimeState::Correct;
        observed
    }

    fn setup_with_unowned_binary(version: Option<&str>) -> SetupObserved {
        let mut observed = observed_setup();
        observed.available_core_version = Some("0.20.83".to_string());
        observed.unowned_binaries.insert(
            Component::Core,
            vec![UnownedBinary {
                path: "/managed/bin/ck-subc-mcp".into(),
                version: version.map(ToOwned::to_owned),
                release_version: Some("0.20.83".to_string()),
            }],
        );
        observed
    }

    fn with_ckni(state: super::super::ckni::CkniState) -> SetupObserved {
        let mut observed = installed_core_setup(Some("0.20.83"));
        observed.ckni = Some(super::super::ckni::CkniObservation {
            ck: "/managed/cmd/ck".into(),
            link: "/managed/cmd/ckni".into(),
            state,
        });
        observed
    }

    fn ckni_operations(plan: &SetupPlan) -> Vec<&SetupOperation> {
        plan.operations
            .iter()
            .filter(|operation| matches!(operation, SetupOperation::LinkCkni { .. }))
            .collect()
    }

    #[test]
    fn setup_links_a_missing_or_stale_ckni_and_leaves_a_current_one() {
        use super::super::ckni::CkniState;
        let request = SetupRequest::install(vec![]);
        for state in [CkniState::Missing, CkniState::Stale] {
            let plan = plan_setup(&with_ckni(state), &request);
            assert!(plan.is_authorized(), "{}", plan.render());
            assert_eq!(
                ckni_operations(&plan),
                [&SetupOperation::LinkCkni {
                    ck: "/managed/cmd/ck".into(),
                    link: "/managed/cmd/ckni".into(),
                }],
                "{state:?}"
            );
            assert!(plan.mutation_count() >= 1);
        }
        let plan = plan_setup(&with_ckni(CkniState::Current), &request);
        assert!(ckni_operations(&plan).is_empty(), "{}", plan.render());
        let plan = plan_setup(&installed_core_setup(Some("0.20.83")), &request);
        assert!(ckni_operations(&plan).is_empty(), "{}", plan.render());
    }

    #[test]
    fn setup_refuses_a_ckni_it_did_not_install_before_any_mutation() {
        let observed = with_ckni(super::super::ckni::CkniState::Unowned);
        let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
        assert!(!plan.is_authorized());
        assert_eq!(plan.mutation_count(), 0);
        assert_eq!(
            plan.blocking_outcome(),
            Some(&PlanOutcome::Refusal {
                reason: super::super::text::unowned_binary_refusal(Path::new("/managed/cmd/ckni")),
            })
        );
        let mut executor = RecordingExecutor::default();
        execute_setup(&plan, ExecutionMode::Apply, &mut executor).unwrap();
        assert!(executor.applied.is_empty());
    }

    #[test]
    fn setup_refuses_unowned_newer_binary_before_any_mutation() {
        let observed = setup_with_unowned_binary(Some("0.20.98"));
        let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
        assert!(!plan.is_authorized());
        assert_eq!(plan.mutation_count(), 0);
        assert_eq!(plan.blocking_outcome(), Some(&PlanOutcome::Refusal {
            reason: "This computer runs /managed/bin/ck-subc-mcp 0.20.98, newer than the latest release (0.20.83). ck setup will not downgrade it. Nothing was changed.".to_string(),
        }));
        let app_plan = plan_setup_for_stream(&observed, &SetupRequest::install(vec![]));
        assert!(matches!(
            app_plan.blocking_outcome(),
            Some(PlanOutcome::Refusal { reason })
                if reason.contains("Setup will not downgrade it") && !reason.contains("ck setup")
        ));
        let mut executor = RecordingExecutor::default();
        execute_setup(&plan, ExecutionMode::Apply, &mut executor).unwrap();
        assert!(executor.applied.is_empty());
    }

    #[test]
    fn setup_keeps_byte_verified_adoption_for_unowned_same_version() {
        let observed = setup_with_unowned_binary(Some("0.20.83"));
        let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
        assert!(plan.is_authorized());
        assert!(plan.operations.contains(&SetupOperation::InstallComponent {
            component: Component::Core
        }));
    }

    #[test]
    fn setup_refuses_unowned_older_binary_before_any_mutation() {
        let observed = setup_with_unowned_binary(Some("0.20.82"));
        let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
        assert!(!plan.is_authorized());
        assert_eq!(plan.mutation_count(), 0);
        assert!(plan.blocking_outcome().unwrap().to_string().contains(
            "ck setup did not install /managed/bin/ck-subc-mcp, so it won't replace it. Move it aside and run ck setup again. Nothing was changed."
        ));
    }

    #[test]
    fn setup_refuses_unowned_unknown_binary_before_any_mutation() {
        let observed = setup_with_unowned_binary(None);
        let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
        assert!(!plan.is_authorized());
        assert_eq!(plan.mutation_count(), 0);
        assert!(plan
            .blocking_outcome()
            .unwrap()
            .to_string()
            .contains("ck setup did not install /managed/bin/ck-subc-mcp, so it won't replace it"));
    }

    #[test]
    fn setup_refuses_owned_newer_core_even_when_correct() {
        let mut observed = installed_core_setup(Some("0.20.98+local.build"));
        observed.available_core_version = Some("0.20.83".to_string());
        let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
        assert!(!plan.is_authorized());
        assert_eq!(plan.mutation_count(), 0);
        assert!(plan.blocking_outcome().unwrap().to_string().contains(
            "CortexKit service 0.20.98+local.build, newer than the latest release (0.20.83)"
        ));
    }

    #[test]
    fn setup_unowned_binary_dry_run_and_real_run_plans_agree() {
        for version in [Some("0.20.98"), Some("0.20.83"), Some("0.20.82"), None] {
            let observed = setup_with_unowned_binary(version);
            let mut request = SetupRequest::install(vec![]);
            let real = plan_setup(&observed, &request);
            request.dry_run = true;
            assert_eq!(real, plan_setup(&observed, &request));
        }
    }

    fn updates_target(plan: &UpgradePlan, target: UpgradeTarget) -> bool {
        plan.operations.iter().any(|operation| {
            matches!(
                operation,
                UpgradeOperation::DownloadAndVerify { target: planned } if *planned == target
            )
        })
    }

    fn floor_upgrade_observed(
        floor: &str,
        planned_core: Option<&str>,
        installed_core: Option<&str>,
    ) -> UpgradeObserved {
        let mut observed = UpgradeObserved::for_roster(upgrade_roster([
            Component::Core,
            Component::Aft,
            Component::Insula,
        ]));
        observed.platform = PlatformObservation::Supported(AlphaTarget::LinuxX64);
        observed
            .requires_core
            .insert(Component::Aft, floor.to_string());
        observed.available_core_version = planned_core.map(ToOwned::to_owned);
        observed.installed_core_version = installed_core.map(ToOwned::to_owned);
        observed.supervised_modules.extend([
            "aft".to_string(),
            "insula".to_string(),
            "subc-mcp".to_string(),
        ]);
        for binary in ["ck-aft", "ck-insula"] {
            observed.targets.insert(
                binary.to_string(),
                UpgradeState::UpdateAvailable {
                    from: "0.17.0".to_string(),
                    to: "0.18.0".to_string(),
                    reason: None,
                },
            );
        }
        if let Some(version) = planned_core {
            observed.targets.insert(
                "ck-subc".to_string(),
                UpgradeState::UpdateAvailable {
                    from: installed_core.unwrap_or("0.17.0").to_string(),
                    to: version.to_string(),
                    reason: None,
                },
            );
        }
        observed
    }

    fn stores_with_malformed_aft(
    ) -> BTreeMap<Component, Result<super::super::release_stores::StoreFormats, String>> {
        let index: super::super::release_index::ReleaseIndex = serde_json::from_str(
            r#"{"schema":1,"channel":"alpha","generated_at_ms":1,"components":{
                "aft":{"release":"v1.0.0","stores":{"db":0}},
                "insula":{"release":"v1.0.0","stores":{"db":1}}
            }}"#,
        )
        .unwrap();
        crate::setup::release_index::ReleaseIndexStores::store_formats(&index)
    }

    #[test]
    fn setup_refuses_malformed_stores_with_normal_explicit_and_bare_authorization() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Aft, ComponentState::Missing);
        observed.stores = stores_with_malformed_aft();

        for (picks, authorized) in [
            (vec![], true),
            (vec![Component::Aft, Component::Insula], false),
        ] {
            let plan = plan_setup(&observed, &SetupRequest::install(picks));
            assert_eq!(plan.is_authorized(), authorized, "{}", plan.render());
            assert!(
                !plan.operations.contains(&SetupOperation::InstallComponent {
                    component: Component::Aft
                })
            );
            assert!(plan.operations.contains(&SetupOperation::InstallComponent {
                component: Component::Insula
            }));
            assert!(plan
                .render()
                .contains(r#"aft declares malformed stores `{"db":0}`"#));
        }
    }

    #[test]
    fn dry_run_and_apply_use_the_same_plan_but_only_apply_mutations() {
        let mut observed = observed_setup();
        observed.available_core_version = Some("0.17.20".to_string());
        observed
            .requires_core
            .insert(Component::Mc, "0.17.20".to_string());
        let request = SetupRequest::install(vec![Component::Mc]);
        let preview_plan = plan_setup(&observed, &request);
        let execution_plan = plan_setup(&observed, &request);
        assert_eq!(preview_plan, execution_plan);
        assert_ne!(preview_plan.mutation_count(), 0);

        let mut preview_executor = RecordingExecutor::default();
        let preview =
            execute_setup(&preview_plan, ExecutionMode::DryRun, &mut preview_executor).unwrap();
        assert_eq!(preview.planned, execution_plan.operations);
        assert!(preview.applied.is_empty());
        assert!(preview_executor.applied.is_empty());

        let mut apply_executor = RecordingExecutor::default();
        let applied =
            execute_setup(&execution_plan, ExecutionMode::Apply, &mut apply_executor).unwrap();
        let expected_mutations = execution_plan
            .operations
            .iter()
            .filter(|operation| operation.mutates())
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(applied.planned, preview.planned);
        assert_eq!(applied.applied, expected_mutations);
        assert_eq!(apply_executor.applied, expected_mutations);
    }

    #[test]
    fn prerelease_core_can_meet_a_numeric_module_floor() {
        let observed = floor_upgrade_observed("0.17.20", Some("0.18.0-rc.1"), Some("0.17.0"));
        assert!(updates_target(
            &plan_upgrade(&observed),
            upgrade_target("ck-aft")
        ));
    }

    #[test]
    fn setup_config_drift_does_not_bypass_the_installed_core_floor() {
        let mut observed = installed_core_setup(Some("0.17.19"));
        observed
            .components
            .insert(Component::Core, ComponentState::Missing);
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Component::Aft]));
        assert!(plan.outcomes.iter().any(|outcome| matches!(
            outcome,
            PlanOutcome::TargetRefused {
                component: Component::Aft,
                ..
            }
        )));
        assert!(
            !plan.operations.contains(&SetupOperation::InstallComponent {
                component: Component::Aft
            })
        );
    }

    #[test]
    fn setup_floor_refusal_names_cortexkit_and_the_components_display_name() {
        let mut observed = installed_core_setup(Some("0.24.60"));
        observed
            .requires_core
            .insert(Component::Basal, "0.24.70".into());

        assert_eq!(
            setup_core_floor_refusal(&observed, Component::Basal, false, false).as_deref(),
            Some(
                "Automations needs CortexKit 0.24.70 or later; CortexKit 0.24.60 is installed. Run `ck upgrade` first."
            )
        );
    }

    #[test]
    fn setup_floor_refusal_blocks_runtime_mutations_and_exposes_the_reason() {
        let mut observed = installed_core_setup(Some("0.17.19"));
        observed.runtime = RuntimeState::Missing;
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Component::Aft]));
        assert!(!plan.is_authorized());
        assert!(plan
            .blocking_outcome()
            .unwrap()
            .to_string()
            .contains("needs CortexKit 0.17.20 or later; CortexKit 0.17.19 is installed. Run `ck upgrade` first."));
        let mut executor = RecordingExecutor::default();
        execute_setup(&plan, ExecutionMode::Apply, &mut executor).unwrap();
        assert!(executor.applied.is_empty());
    }

    #[test]
    fn setup_refuses_a_module_below_its_floor_and_dry_run_matches_apply() {
        let observed = installed_core_setup(Some("0.17.19"));
        let request = SetupRequest::install(vec![Component::Aft]);
        let preview_plan = plan_setup(&observed, &request);
        let execution_plan = plan_setup(&observed, &request);

        assert_eq!(preview_plan, execution_plan);
        assert!(!preview_plan.is_authorized());
        assert!(!preview_plan.operations.iter().any(|operation| matches!(
            operation,
            SetupOperation::InstallComponent {
                component: Component::Aft
            }
        )));
        assert!(preview_plan.outcomes.iter().any(|outcome| {
            outcome.to_string()
                == "refusal: Agent Foundational Toolkit needs CortexKit 0.17.20 or later; CortexKit 0.17.19 is installed. Run `ck upgrade` first."
        }));

        let mut preview_executor = RecordingExecutor::default();
        let preview =
            execute_setup(&preview_plan, ExecutionMode::DryRun, &mut preview_executor).unwrap();
        let mut apply_executor = RecordingExecutor::default();
        let applied =
            execute_setup(&execution_plan, ExecutionMode::Apply, &mut apply_executor).unwrap();
        assert_eq!(preview.planned, applied.planned);
        assert!(preview.applied.is_empty());
        assert!(applied.applied.is_empty());
        assert!(apply_executor.applied.is_empty());
    }

    #[test]
    fn setup_installs_a_module_when_installed_core_meets_its_floor() {
        for installed in ["0.17.20", "0.18.0"] {
            let observed = installed_core_setup(Some(installed));
            let plan = plan_setup(&observed, &SetupRequest::install(vec![Component::Aft]));
            assert!(plan.is_authorized(), "{installed}: {:?}", plan.outcomes);
            assert!(plan.operations.iter().any(|operation| matches!(
                operation,
                SetupOperation::InstallComponent {
                    component: Component::Aft
                }
            )));
        }
    }

    #[test]
    fn fresh_setup_enforces_the_index_core_floor_before_installing_the_vault() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Missing);
        observed
            .requires_core
            .insert(Component::Claustrum, "0.24.123".to_string());
        let request = SetupRequest::install(vec![Component::Claustrum]);
        for (release, refusal_detail) in [
            (
                Some("0.24.99"),
                Some("this setup installs CortexKit 0.24.99"),
            ),
            (None, Some("version in the release index could not be read")),
            (Some("unknown"), Some("could not be read (`unknown`)")),
            (Some("0.24.123"), None),
            (Some("0.24.124"), None),
        ] {
            observed.available_core_version = release.map(ToOwned::to_owned);
            let plan = plan_setup(&observed, &request);
            let install_position = |component| {
                plan.operations
                    .iter()
                    .position(|op| *op == SetupOperation::InstallComponent { component })
            };
            let core = install_position(Component::Core).expect("core install");
            let vault = install_position(Component::Claustrum);
            if let Some(detail) = refusal_detail {
                assert!(vault.is_none(), "{release:?}: vault install was planned");
                assert!(plan.outcomes.iter().any(|outcome| matches!(outcome,
                    PlanOutcome::TargetRefused { component: Component::Claustrum, reason }
                    if reason.contains("Credential Vault needs CortexKit 0.24.123 or later") && reason.contains(detail)
                )), "{release:?}: {:?}", plan.outcomes);
            } else {
                assert!(plan.is_authorized(), "{release:?}: {:?}", plan.outcomes);
                assert!(core < vault.expect("vault install"));
            }
        }
    }

    #[test]
    fn setup_refuses_a_floored_module_when_daemon_version_is_unreadable() {
        let observed = installed_core_setup(None);
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Component::Aft]));
        assert!(!plan.operations.iter().any(|operation| matches!(
            operation,
            SetupOperation::InstallComponent {
                component: Component::Aft
            }
        )));
        assert!(plan.outcomes.iter().any(|outcome| {
            outcome.to_string().contains(
                "Agent Foundational Toolkit needs CortexKit 0.17.20 or later, but the installed CortexKit version could not be read",
            )
        }));
    }

    #[test]
    fn correct_aft_is_not_disturbed_when_mc_is_added() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed.runtime = RuntimeState::Correct;
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Component::Mc]));
        assert!(plan.operations.iter().any(|operation| {
            matches!(
                operation,
                SetupOperation::InstallComponent {
                    component: Component::Mc
                }
            )
        }));
        assert!(!plan.operations.iter().any(|operation| {
            matches!(
                operation,
                SetupOperation::ConfigureComponent {
                    component: Component::Aft
                }
            )
        }));
        assert!(!plan.operations.iter().any(|operation| {
            matches!(
                operation,
                SetupOperation::InstallComponent {
                    component: Component::Core
                } | SetupOperation::ConfigureComponent {
                    component: Component::Core
                } | SetupOperation::RegisterRuntime
                    | SetupOperation::StartRuntime
            )
        }));
    }

    #[test]
    fn configuration_refusal_applies_nothing() {
        let mut observed = observed_setup();
        observed.configuration_refusals.insert(
            Component::Core,
            "user-owned configuration conflicts at key 'transport'".into(),
        );
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Component::Aft]));
        assert!(plan.outcomes.iter().any(|outcome| matches!(
            outcome,
            PlanOutcome::Refusal { reason } if reason.contains("transport")
        )));
        let mut executor = RecordingExecutor::default();
        let report = execute_setup(&plan, ExecutionMode::Apply, &mut executor).unwrap();
        assert!(report.applied.is_empty());
        assert!(executor.applied.is_empty());
    }

    #[test]
    fn configuration_refusal_stream_text_hides_the_raw_reason_but_terminal_keeps_it() {
        const RAW: &str = "raw transport conflict: run ck setup only after reviewing it";
        let mut observed = observed_setup();
        observed
            .configuration_refusals
            .insert(Component::Core, RAW.into());
        let request = SetupRequest::install(vec![Component::Aft]);

        let terminal = plan_setup(&observed, &request);
        assert!(terminal.outcomes.iter().any(|outcome| matches!(
            outcome,
            PlanOutcome::Refusal { reason } if reason.contains(RAW)
        )));

        let app = plan_setup_for_stream(&observed, &request);
        let reason = app
            .outcomes
            .iter()
            .find_map(|outcome| match outcome {
                PlanOutcome::Refusal { reason } => Some(reason),
                _ => None,
            })
            .expect("configuration refusal");
        assert_eq!(
            reason,
            "CortexKit settings need review. See the log, then try again."
        );
        assert!(!reason.contains(RAW));
    }

    /// After an uninstall that failed partway, no component detects (the
    /// daemon binary and config rows are gone) but the manifest still owns
    /// files on disk. The retry must plan a removal for them, and an empty
    /// manifest must still plan nothing.
    #[test]
    fn uninstall_plans_a_removal_for_manifest_residue_no_component_detects() {
        let request = SetupRequest {
            uninstall: true,
            ..SetupRequest::install(Vec::new())
        };
        let mut residue = observed_setup();
        for component in Component::ALL {
            residue
                .components
                .insert(component, ComponentState::Missing);
        }
        residue.runtime = RuntimeState::Missing;
        residue.inventory_owned_paths = 2;
        let plan = plan_setup(&residue, &request);
        assert!(
            plan.operations
                .iter()
                .any(|op| matches!(op, SetupOperation::RemoveManagedComponent { .. })),
            "{:?}",
            plan.operations
        );
        assert!(!plan
            .outcomes
            .iter()
            .any(|outcome| matches!(outcome, PlanOutcome::Noop { .. })));

        residue.inventory_owned_paths = 0;
        let plan = plan_setup(&residue, &request);
        assert!(!plan
            .operations
            .iter()
            .any(|op| matches!(op, SetupOperation::RemoveManagedComponent { .. })));
        assert!(plan
            .outcomes
            .iter()
            .any(|outcome| matches!(outcome, PlanOutcome::Noop { .. })));
    }

    #[test]
    fn unsupported_and_release_incomplete_are_not_collapsed_into_refusals() {
        let unsupported = SetupObserved {
            platform: PlatformObservation::Unsupported(HostTarget {
                os: "freebsd".to_string(),
                arch: "x64".to_string(),
            }),
            ..observed_setup()
        };
        let unsupported_plan = plan_setup(&unsupported, &SetupRequest::install(Vec::new()));
        assert!(matches!(
            unsupported_plan.outcomes.as_slice(),
            [PlanOutcome::UnsupportedPlatform { .. }]
        ));

        let mut incomplete = observed_setup();
        incomplete
            .components
            .insert(Component::Aft, ComponentState::Missing);
        incomplete.releases.insert(
            Component::Aft,
            ReleaseAvailability::NotYetPublished {
                release_tag: "v0.1.0".to_string(),
                missing_asset: "ck-aft-linux-x64.zip".to_string(),
            },
        );
        let incomplete_plan = plan_setup(&incomplete, &SetupRequest::install(vec![Component::Aft]));
        let outcome = incomplete_plan
            .outcomes
            .iter()
            .find(|outcome| matches!(outcome, PlanOutcome::ReleaseIncomplete { .. }))
            .expect("typed temporal release outcome");
        assert_eq!(
            outcome.to_string(),
            "aft: no ck-aft-linux-x64.zip asset in v0.1.0 yet — the module's owner has not published this platform"
        );
    }

    /// Fifth finding of the macOS operator drive: a 403 from the release API
    /// (the unauthenticated rate limit, exhausted by earlier drives) was
    /// rendered as "the module's owner has not published this platform" — a
    /// false statement about the owner made from a fact about the request.
    /// An unresolvable release names what happened, blocks that component
    /// only, and never claims anything about publication.
    #[test]
    fn unresolvable_release_is_reported_as_the_request_failure_not_as_unpublished() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Aft, ComponentState::Missing);
        observed.releases.insert(
            Component::Aft,
            ReleaseAvailability::Unresolvable {
                reason: "index_unreachable: https://cortexkit.io/releases/v1/index.json: HTTP 503"
                    .to_string(),
            },
        );
        let plan = plan_setup(&observed, &SetupRequest::install(vec![Component::Aft]));
        let outcome = plan
            .outcomes
            .iter()
            .find(|outcome| matches!(outcome, PlanOutcome::ReleaseUnresolvable { .. }))
            .expect("typed unresolvable outcome");
        let rendered = outcome.to_string();
        assert!(
            rendered.contains("could not resolve the release"),
            "{rendered}"
        );
        assert!(rendered.contains("index_unreachable"), "{rendered}");
        assert!(!rendered.contains("has not published"), "{rendered}");
        assert!(outcome.blocks_execution());
        // Core was resolvable and stays plannable: one component's host
        // failure must not silence the others.
        assert!(!plan.outcomes.iter().any(|outcome| matches!(
            outcome,
            PlanOutcome::ReleaseUnresolvable {
                component: Component::Core,
                ..
            }
        )));
    }

    #[test]
    fn confirmed_aft_conversion_reuses_component_addition_and_declining_applies_nothing() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed
            .components
            .insert(Component::Aft, ComponentState::Missing);
        observed.runtime = RuntimeState::Correct;

        let mut accepted = SetupRequest::install(Vec::new());
        accepted.convert = Some(Component::Aft);
        accepted.conversion_confirmed = true;
        let accepted_plan = plan_setup(&observed, &accepted);
        assert!(accepted_plan.operations.iter().any(|operation| matches!(
            operation,
            SetupOperation::ConfirmConversion {
                component: Component::Aft
            }
        )));
        assert!(accepted_plan.operations.iter().any(|operation| matches!(
            operation,
            SetupOperation::InstallComponent {
                component: Component::Aft
            }
        )));
        assert!(accepted_plan.operations.iter().any(|operation| matches!(
            operation,
            SetupOperation::ConfigureComponent {
                component: Component::Aft
            }
        )));

        let mut declined = accepted.clone();
        declined.conversion_confirmed = false;
        let declined_plan = plan_setup(&observed, &declined);
        assert!(!declined_plan.is_authorized());
        let mut executor = RecordingExecutor::default();
        let report = execute_setup(&declined_plan, ExecutionMode::Apply, &mut executor).unwrap();
        assert!(report.applied.is_empty());
        assert!(executor.applied.is_empty());
    }

    #[test]
    fn claustrum_default_plan_leaves_key_store_selection_to_the_vault() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed.runtime = RuntimeState::Correct;
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Missing);
        let mut request = SetupRequest::install(vec![Component::Claustrum]);
        request.claustrum_key_path = super::super::default_claustrum_key_path().unwrap();

        let plan = plan_setup(&observed, &request);
        assert!(
            plan.operations.iter().any(|operation| matches!(
                operation,
                SetupOperation::BootstrapClaustrum { key_path: None, .. }
            )),
            "default bootstrap must not supply a key file: {:?}",
            plan.operations
        );
    }

    #[test]
    fn claustrum_bootstraps_before_it_is_enabled_with_one_key_path() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed.runtime = RuntimeState::Correct;
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Missing);
        let key_path = std::path::PathBuf::from("/keys/claustrum.key");
        let mut request = SetupRequest::install(vec![Component::Claustrum]);
        request.claustrum_key_path = Some(key_path.clone());
        let operations = plan_setup(&observed, &request).operations;
        let bootstrap = operations
            .iter()
            .position(|operation| {
                matches!(
                    operation,
                    SetupOperation::BootstrapClaustrum { key_path: Some(path), .. } if path == &key_path
                )
            })
            .expect("bootstrap operation");
        let enable = operations
            .iter()
            .position(|operation| {
                matches!(
                    operation,
                    SetupOperation::EnableComponent {
                        component: Component::Claustrum
                    }
                )
            })
            .expect("enable operation");
        assert!(bootstrap < enable);
    }

    #[derive(Default)]
    struct FailingBootstrapExecutor {
        managed_binary_rows: BTreeMap<Component, usize>,
        config_entries: BTreeMap<Component, usize>,
        rolled_back: Vec<Component>,
        bootstrap_calls: usize,
        bootstrap_succeeds: bool,
        applied: Vec<SetupOperation>,
    }

    impl SetupExecutor for FailingBootstrapExecutor {
        type Error = String;

        fn apply(&mut self, operation: &SetupOperation) -> Result<(), Self::Error> {
            match operation {
                SetupOperation::InstallComponent { component } => {
                    self.managed_binary_rows.insert(*component, 1);
                    self.applied.push(operation.clone());
                    Ok(())
                }
                SetupOperation::ConfigureComponent { component } => {
                    self.config_entries.insert(*component, 1);
                    self.applied.push(operation.clone());
                    Ok(())
                }
                SetupOperation::BootstrapClaustrum { .. } => {
                    self.bootstrap_calls += 1;
                    if self.bootstrap_succeeds {
                        self.applied.push(operation.clone());
                        Ok(())
                    } else {
                        Err(
                            "key store is not writable; ck auth bootstrap failed with exit status: 4"
                                .to_string(),
                        )
                    }
                }
                _ => {
                    self.applied.push(operation.clone());
                    Ok(())
                }
            }
        }

        fn rollback_component(&mut self, component: Component) -> Result<(), Self::Error> {
            self.managed_binary_rows.remove(&component);
            self.config_entries.remove(&component);
            self.rolled_back.push(component);
            Ok(())
        }
    }

    #[test]
    fn failed_claustrum_bootstrap_rolls_back_only_its_own_apply_steps() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed
            .components
            .insert(Component::Aft, ComponentState::Missing);
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Missing);
        observed.runtime = RuntimeState::Correct;
        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Aft, Component::Claustrum]),
        );
        let mut executor = FailingBootstrapExecutor::default();

        let error = execute_setup(&plan, ExecutionMode::Apply, &mut executor)
            .expect_err("bootstrap refusal must fail setup");

        assert_eq!(
            error,
            "key store is not writable; ck auth bootstrap failed with exit status: 4"
        );
        assert!(
            !executor
                .managed_binary_rows
                .contains_key(&Component::Claustrum),
            "claustrum binary inventory rows must be gone"
        );
        assert!(
            !executor.config_entries.contains_key(&Component::Claustrum),
            "claustrum configuration entry must be gone"
        );
        assert_eq!(
            executor.managed_binary_rows.get(&Component::Aft),
            Some(&1),
            "sibling binary inventory row must survive"
        );
        assert_eq!(
            executor.config_entries.get(&Component::Aft),
            Some(&1),
            "sibling configuration entry must survive"
        );
        assert_eq!(executor.rolled_back, [Component::Claustrum]);
        assert_eq!(executor.bootstrap_calls, 1);
    }

    #[test]
    fn configured_module_plans_only_registration_operations() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed
            .components
            .insert(Component::Aft, ComponentState::Configured);
        observed.runtime = RuntimeState::Correct;

        let plan = plan_setup(&observed, &SetupRequest::install(vec![Component::Aft]));
        let component_operations = plan
            .operations
            .iter()
            .filter(|operation| operation.component() == Some(Component::Aft))
            .cloned()
            .collect::<Vec<_>>();

        assert_eq!(
            component_operations,
            vec![
                SetupOperation::RescanComponent {
                    component: Component::Aft,
                },
                SetupOperation::EnableComponent {
                    component: Component::Aft,
                },
            ]
        );
        assert!(plan.outcomes.iter().any(|outcome| {
            outcome.to_string() == "aft: configured but not registered; registering"
        }));
    }

    #[test]
    fn configured_claustrum_bootstraps_before_rescan_and_enable() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Configured);
        observed.runtime = RuntimeState::Correct;

        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Claustrum]),
        );
        let mut executor = FailingBootstrapExecutor {
            bootstrap_succeeds: true,
            ..Default::default()
        };
        execute_setup(&plan, ExecutionMode::Apply, &mut executor)
            .expect("idempotent configured bootstrap must succeed");

        assert_eq!(executor.bootstrap_calls, 1);
        assert_eq!(
            executor.applied,
            vec![
                SetupOperation::BootstrapClaustrum { key_path: None },
                SetupOperation::RescanComponent {
                    component: Component::Claustrum,
                },
                SetupOperation::EnableComponent {
                    component: Component::Claustrum,
                },
                SetupOperation::GrantMessageKeys,
                SetupOperation::ConfigureMessageHub,
                SetupOperation::ConfigureMessageBus,
                SetupOperation::InstallComponent {
                    component: Component::Account
                },
            ]
        );
        assert!(plan.outcomes.iter().any(|outcome| {
            outcome.to_string() == "claustrum: configured but not registered; registering"
        }));
    }

    #[test]
    fn configured_claustrum_bootstrap_failure_does_not_enable_the_module() {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Configured);
        observed.runtime = RuntimeState::Correct;
        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Claustrum]),
        );
        let mut executor = FailingBootstrapExecutor::default();

        let error = execute_setup(&plan, ExecutionMode::Apply, &mut executor)
            .expect_err("non-zero bootstrap must fail configured repair");

        assert_eq!(executor.bootstrap_calls, 1);
        assert_eq!(
            error,
            "key store is not writable; ck auth bootstrap failed with exit status: 4"
        );
        assert!(!executor.applied.iter().any(|operation| {
            matches!(
                operation,
                SetupOperation::EnableComponent {
                    component: Component::Claustrum
                }
            )
        }));
    }

    #[test]
    fn mc_windows_plans_install_when_the_release_is_available() {
        for target in [AlphaTarget::WindowsX64, AlphaTarget::WindowsArm64] {
            let mut observed = observed_setup();
            observed.platform = PlatformObservation::Supported(target);
            let plan = plan_setup(&observed, &SetupRequest::install(vec![Component::Mc]));
            assert!(plan.is_authorized(), "{target}: {}", plan.render());
            assert!(plan.operations.contains(&SetupOperation::InstallComponent {
                component: Component::Mc,
            }));
            assert!(plan.validation.contains(&Component::Mc));
        }
    }

    #[test]
    fn upgrade_allows_a_floored_module_when_planned_core_meets_the_floor() {
        let observed = floor_upgrade_observed("0.17.20", Some("0.17.20"), Some("0.17.19"));
        let plan = plan_upgrade(&observed);
        assert!(updates_target(&plan, upgrade_target("ck-subc")));
        assert!(updates_target(&plan, upgrade_target("ck-aft")));
        assert!(!plan.outcomes.iter().any(|outcome| matches!(
            outcome,
            PlanOutcome::TargetRefused { reason, .. } if reason.contains("aft")
        )));
    }

    #[test]
    fn upgrade_refuses_only_the_module_above_the_planned_core_floor() {
        let observed = floor_upgrade_observed("0.18.0", Some("0.17.34"), Some("0.17.20"));
        let plan = plan_upgrade(&observed);
        assert!(updates_target(&plan, upgrade_target("ck-subc")));
        assert!(updates_target(&plan, upgrade_target("ck-insula")));
        assert!(!updates_target(&plan, upgrade_target("ck-aft")));
        assert!(plan.is_authorized(), "other targets must remain executable");
        assert!(plan.outcomes.iter().any(|outcome| {
            outcome.to_string()
                == "refusal: Agent Foundational Toolkit needs CortexKit 0.18.0 or later, but the plan leaves CortexKit 0.17.34"
        }));
    }

    /// A new app version is only kept, after everything else, and nothing about
    /// it holds up the other parts.
    #[test]
    fn upgrade_keeps_the_app_last_and_never_lets_it_stop_another_part() {
        let app = upgrade_target("alfonso-desktop");
        let mut observed = floor_upgrade_observed("0.17.20", Some("0.17.20"), Some("0.17.19"));
        let others = plan_upgrade(&observed);
        assert!(others.is_authorized());
        observed.roster.push(app);
        observed.targets.insert(
            app.label().into(),
            UpgradeState::UpdateAvailable {
                from: "1.0.0".into(),
                to: "1.1.0".into(),
                reason: None,
            },
        );
        observed
            .releases
            .insert(app.label().into(), ReleaseAvailability::Available);
        for platform in AlphaTarget::ALL {
            observed.platform = PlatformObservation::Supported(platform);
            let plan = plan_upgrade(&observed);
            assert_eq!(
                plan.operations.last(),
                Some(&UpgradeOperation::KeepApp { target: app })
            );
            assert!(!updates_target(&plan, app), "{platform}: {plan:?}");
        }
        observed.platform = PlatformObservation::Supported(AlphaTarget::LinuxX64);
        for release in [
            ReleaseAvailability::Unresolvable {
                reason: "no answer".into(),
            },
            ReleaseAvailability::Incomplete {
                missing_asset: "alfonso-desktop-linux-x64.zip".into(),
            },
            ReleaseAvailability::NotYetPublished {
                release_tag: "v1.1.0".into(),
                missing_asset: "alfonso-desktop-linux-x64.zip".into(),
            },
        ] {
            observed.releases.insert(app.label().into(), release);
            let plan = plan_upgrade(&observed);
            assert!(plan.is_authorized(), "{plan:?}");
            assert_eq!(plan.operations, others.operations);
        }
        // Nothing to do for a version that is installed or already waits.
        observed
            .targets
            .insert(app.label().into(), UpgradeState::Current);
        assert_eq!(plan_upgrade(&observed).operations, others.operations);
    }

    #[test]
    fn release_incomplete_still_blocks_beside_a_floor_refused_module() {
        let mut observed = floor_upgrade_observed("0.18.0", Some("0.17.34"), Some("0.17.20"));
        observed.releases.insert(
            "ck-insula".to_string(),
            ReleaseAvailability::Incomplete {
                missing_asset: "ck-insula-linux-x64.zip".to_string(),
            },
        );
        let plan = plan_upgrade(&observed);

        assert!(plan.outcomes.iter().any(|outcome| matches!(
            outcome,
            PlanOutcome::TargetRefused {
                component: Component::Aft,
                ..
            }
        )));
        assert!(plan.outcomes.iter().any(|outcome| matches!(
            outcome,
            PlanOutcome::ReleaseIncomplete {
                component: Component::Insula,
                ..
            }
        )));
        assert!(!plan.is_authorized());
    }

    #[test]
    fn upgrade_without_a_core_update_uses_the_installed_daemon_version() {
        let below = floor_upgrade_observed("0.17.20", None, Some("0.17.19"));
        let below_plan = plan_upgrade(&below);
        assert!(!updates_target(&below_plan, upgrade_target("ck-aft")));
        assert!(below_plan.outcomes.iter().any(|outcome| {
            outcome.to_string().contains(
                "Agent Foundational Toolkit needs CortexKit 0.17.20 or later, but the plan leaves CortexKit 0.17.19",
            )
        }));

        let meeting = floor_upgrade_observed("0.17.20", None, Some("0.17.20"));
        let meeting_plan = plan_upgrade(&meeting);
        assert!(updates_target(&meeting_plan, upgrade_target("ck-aft")));
        assert!(!meeting_plan.outcomes.iter().any(|outcome| matches!(
            outcome,
            PlanOutcome::TargetRefused { reason, .. } if reason.contains("aft")
        )));
    }

    #[test]
    fn upgrade_refuses_a_malformed_module_floor_and_names_its_value() {
        let observed = floor_upgrade_observed("v0.17.20", Some("0.18.0"), Some("0.17.20"));
        let plan = plan_upgrade(&observed);
        assert!(!updates_target(&plan, upgrade_target("ck-aft")));
        assert!(plan.outcomes.iter().any(|outcome| {
            outcome.to_string() == "refusal: aft declares malformed requires_core `v0.17.20`"
        }));
    }

    #[test]
    fn upgrade_refuses_only_the_module_with_malformed_stores() {
        let mut observed = floor_upgrade_observed("0.17.20", Some("0.18.0"), Some("0.17.20"));
        observed.stores = stores_with_malformed_aft();
        let aft = upgrade_target("ck-aft");
        observed.registration_channels_to_add.insert(aft);
        observed.releases.insert(
            aft.label().into(),
            ReleaseAvailability::NotYetPublished {
                release_tag: "v1.0.0".into(),
                missing_asset: "ck-aft-linux-x64.zip".into(),
            },
        );
        let plan = plan_upgrade(&observed);
        assert!(plan.is_authorized(), "{}", plan.render());
        assert!(updates_target(&plan, upgrade_target("ck-subc")));
        assert!(updates_target(&plan, upgrade_target("ck-insula")));
        assert!(!updates_target(&plan, aft));
        assert!(!plan
            .operations
            .contains(&UpgradeOperation::AddRegistrationChannel { target: aft }));
        assert!(plan.outcomes.iter().any(|outcome| matches!(outcome,
            PlanOutcome::TargetRefused { component: Component::Aft, reason }
                if reason == r#"aft declares malformed stores `{"db":0}`"#
        )));
    }

    #[test]
    fn upgrade_orders_daemon_service_then_module_ack_poll_then_ck_without_mc() {
        let roster = upgrade_roster([Component::Core, Component::Aft]);
        let mut targets = BTreeMap::new();
        let mut releases = BTreeMap::new();
        for target in &roster {
            targets.insert(
                target.label().to_string(),
                UpgradeState::UpdateAvailable {
                    from: "1.0.0".to_string(),
                    to: "1.1.0".to_string(),
                    reason: None,
                },
            );
            releases.insert(target.label().to_string(), ReleaseAvailability::Available);
        }
        let mut supervised_modules = std::collections::BTreeSet::new();
        supervised_modules.insert("aft".to_string());
        supervised_modules.insert("subc-mcp".to_string());
        let aft = upgrade_target("ck-aft");
        let plan = plan_upgrade(&UpgradeObserved {
            platform: PlatformObservation::Supported(AlphaTarget::LinuxX64),
            roster,
            targets,
            releases,
            requires_core: BTreeMap::new(),
            stores: BTreeMap::new(),
            available_core_version: None,
            installed_core_version: Some("1.0.0".to_string()),
            skipped_for_unknown_version: BTreeMap::new(),
            registration_channels_to_add: [aft].into_iter().collect(),
            desktop_repair: false,
            app_needs_newer_system: None,
            supervised_modules,
            daemon_unreachable_reason: None,
        });
        assert!(!plan
            .operations
            .iter()
            .any(|operation| operation.to_string().contains("ck-mc")));

        let ck = upgrade_target("ck");
        let operations = &plan.operations;
        let declaration_stage = operations
            .iter()
            .position(|op| *op == UpgradeOperation::AddRegistrationChannel { target: aft })
            .unwrap();
        assert_eq!(
            operations[declaration_stage - 1],
            UpgradeOperation::WarmExecute { target: aft }
        );
        assert_eq!(
            operations[declaration_stage + 1],
            UpgradeOperation::InitiateModuleRestart { target: aft }
        );
        let aft_poll = operations
            .iter()
            .position(|operation| {
                matches!(
                    operation,
                    UpgradeOperation::PollModuleRestartCompletion { target } if *target == aft
                )
            })
            .unwrap();
        let daemon_restart = operations
            .iter()
            .position(|operation| {
                matches!(
                    operation,
                    UpgradeOperation::RestartDaemonViaServiceManager { .. }
                )
            })
            .unwrap();
        let ck_replace = operations
            .iter()
            .position(|operation| {
                matches!(
                    operation,
                    UpgradeOperation::ReplaceDestination { target } if *target == ck
                )
            })
            .unwrap();
        // Daemon before modules: a module rebuilt against a newer wire crate
        // must restart into a daemon that already accepts its HELLO.
        assert!(daemon_restart < aft_poll);
        assert!(aft_poll < ck_replace);
        assert!(!operations.iter().any(|operation| matches!(
            operation,
            UpgradeOperation::InitiateModuleRestart { target }
                | UpgradeOperation::PollModuleRestartCompletion { target }
                if *target == ck
        )));
    }

    fn live_runtime_adding_claustrum() -> SetupObserved {
        let mut observed = observed_setup();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Missing);
        observed.runtime = RuntimeState::Correct;
        observed
    }

    /// Dropping this ordering (restart after rescan) must fail this test by
    /// name: a rescan against a daemon that still holds its start-time config
    /// is the crash-loop this step exists to prevent.
    #[test]
    fn restart_runtime_is_planned_before_the_first_rescan() {
        let sections =
            super::super::config::restart_required_from_pending_keys(true, ["storage.backend"]);
        assert_eq!(sections, ["storage"]);
        let mut observed = live_runtime_adding_claustrum();
        observed.restart_required = sections;
        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Claustrum]),
        );
        let restarts = plan
            .operations
            .iter()
            .filter(|operation| matches!(operation, SetupOperation::RestartRuntime { .. }))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            restarts,
            vec![SetupOperation::RestartRuntime {
                sections: vec!["storage".to_string()],
            }]
        );
        let restart_pos = plan
            .operations
            .iter()
            .position(|operation| matches!(operation, SetupOperation::RestartRuntime { .. }))
            .expect("RestartRuntime");
        let rescan_pos = plan
            .operations
            .iter()
            .position(|operation| matches!(operation, SetupOperation::RescanComponent { .. }))
            .expect("RescanComponent");
        assert!(
            restart_pos < rescan_pos,
            "RestartRuntime must precede the first RescanComponent; restart_pos={restart_pos} rescan_pos={rescan_pos}"
        );
    }

    #[test]
    fn live_host_missing_storage_plans_restart_with_zero_preview_calls() {
        let sections =
            super::super::config::restart_required_from_pending_keys(true, ["storage.backend"]);
        assert_eq!(sections, ["storage"]);
        let mut observed = live_runtime_adding_claustrum();
        observed.restart_required = sections;
        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Claustrum]),
        );
        assert_eq!(
            plan.operations
                .iter()
                .filter(|operation| matches!(operation, SetupOperation::RestartRuntime { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn live_host_already_carrying_storage_plans_no_restart_runtime() {
        let sections =
            super::super::config::restart_required_from_pending_keys(true, [] as [&str; 0]);
        assert!(sections.is_empty());
        let mut observed = live_runtime_adding_claustrum();
        observed.restart_required = sections;
        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Claustrum]),
        );
        assert!(!plan
            .operations
            .iter()
            .any(|operation| matches!(operation, SetupOperation::RestartRuntime { .. })));
        assert!(!plan
            .outcomes
            .iter()
            .any(|outcome| matches!(outcome, PlanOutcome::CoreRestartRequired { .. })));
    }

    #[test]
    fn runtime_not_live_plans_no_restart_even_when_storage_would_be_written() {
        let sections =
            super::super::config::restart_required_from_pending_keys(false, ["storage.backend"]);
        assert!(sections.is_empty());
    }

    #[test]
    fn dry_run_plan_rendering_carries_the_restart_section_name() {
        assert_eq!(
            SetupOperation::RestartRuntime {
                sections: vec!["storage".to_string()],
            }
            .to_string(),
            "restart the service: config sections changed that rescan cannot apply: storage"
        );
        assert_eq!(
            PlanOutcome::CoreRestartRequired {
                sections: vec!["storage".to_string()],
            }
            .to_string(),
            "CortexKit: configuration change requires a service restart (storage)"
        );
        let mut observed = live_runtime_adding_claustrum();
        observed.restart_required = vec!["storage".to_string()];
        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Claustrum]),
        );
        let rendered = plan.render();
        assert!(
            rendered.contains(
                "restart the service: config sections changed that rescan cannot apply: storage"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "outcome: CortexKit: configuration change requires a service restart (storage)"
            ),
            "{rendered}"
        );
    }

    #[derive(Default)]
    struct LivePreviewExecutor {
        applied: Vec<SetupOperation>,
        preview_calls: usize,
        preview_result: Vec<String>,
        live: bool,
    }

    impl SetupExecutor for LivePreviewExecutor {
        type Error = String;

        fn apply(&mut self, operation: &SetupOperation) -> Result<(), Self::Error> {
            self.applied.push(operation.clone());
            Ok(())
        }

        fn runtime_was_live(&self) -> bool {
            self.live
        }

        fn preview_restart_required(&mut self) -> Result<Vec<String>, Self::Error> {
            self.preview_calls += 1;
            Ok(self.preview_result.clone())
        }
    }

    #[test]
    fn after_core_configure_a_live_preview_injects_restart_before_rescan() {
        let mut observed = observed_setup();
        observed.runtime = RuntimeState::Correct;
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Missing);
        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Claustrum]),
        );
        assert!(!plan
            .operations
            .iter()
            .any(|operation| matches!(operation, SetupOperation::RestartRuntime { .. })));
        let mut executor = LivePreviewExecutor {
            live: true,
            preview_result: vec!["storage".to_string()],
            ..Default::default()
        };
        let report = execute_setup(&plan, ExecutionMode::Apply, &mut executor).unwrap();
        assert_eq!(executor.preview_calls, 1);
        let restart_pos = report
            .applied
            .iter()
            .position(|operation| {
                matches!(
                    operation,
                    SetupOperation::RestartRuntime { sections }
                        if sections == &["storage".to_string()]
                )
            })
            .expect("injected RestartRuntime");
        let rescan_pos = report
            .applied
            .iter()
            .position(|operation| matches!(operation, SetupOperation::RescanComponent { .. }))
            .expect("RescanComponent");
        assert!(restart_pos < rescan_pos);
        assert_eq!(
            report
                .applied
                .iter()
                .filter(|operation| matches!(operation, SetupOperation::RestartRuntime { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn unreachable_daemon_with_aft_update_emits_typed_refusal_and_plans_non_module_targets() {
        let mut observed =
            UpgradeObserved::for_roster(upgrade_roster([Component::Core, Component::Aft]));
        observed.daemon_unreachable_reason = Some("daemon connection refused".to_string());
        let aft = upgrade_target("ck-aft");
        let ck = upgrade_target("ck");
        let daemon = upgrade_target("ck-subc");
        for target in [aft, ck, daemon] {
            observed.targets.insert(
                target.label().to_string(),
                UpgradeState::UpdateAvailable {
                    from: "1.0.0".to_string(),
                    to: "2.0.0".to_string(),
                    reason: None,
                },
            );
        }

        let plan = plan_upgrade(&observed);

        let aft_refusal = plan.outcomes.iter().find(|outcome| {
            matches!(
                outcome,
                PlanOutcome::Refusal { reason } if reason.contains("ck-aft")
            )
        });
        assert!(
            aft_refusal.is_some(),
            "expected typed refusal on aft: {:?}",
            plan.outcomes
        );

        assert!(!plan.operations.iter().any(|operation| matches!(
            operation,
            UpgradeOperation::InitiateModuleRestart { target }
                | UpgradeOperation::PollModuleRestartCompletion { target }
                if *target == aft
        )));

        assert!(plan.operations.iter().any(|operation| matches!(
            operation,
            UpgradeOperation::ReplaceDestination { target } if *target == ck
        )));
        assert!(plan.operations.iter().any(|operation| matches!(
            operation,
            UpgradeOperation::RestartDaemonViaServiceManager { target } if *target == daemon
        )));
    }

    #[test]
    fn dry_run_renders_unsupervised_module_reason_in_one_line_and_omits_restart() {
        let mut observed =
            UpgradeObserved::for_roster(upgrade_roster([Component::Core, Component::Aft]));
        observed.supervised_modules.insert("aft".to_string());
        let subc_mcp = upgrade_target("ck-subc-mcp");
        observed.targets.insert(
            subc_mcp.label().to_string(),
            UpgradeState::UpdateAvailable {
                from: "1.0.0".to_string(),
                to: "2.0.0".to_string(),
                reason: None,
            },
        );
        let plan = plan_upgrade(&observed);
        let rendered = plan.render();

        assert!(!rendered.contains("initiate supervised restart for ck-subc-mcp"));
        assert!(!rendered.contains("poll supervised restart completion for ck-subc-mcp"));
        assert!(rendered.contains(
            "outcome: ck-subc-mcp: module is not supervised on this host; restart omitted, verified by binary version only"
        ));
    }

    fn nats_install(
        listener: super::super::bus_monitoring::ListenerState,
        health: super::super::bus_monitoring::HealthState,
    ) -> BusMonitoring {
        BusMonitoring::Observed(super::super::bus_monitoring::BusObserved {
            target: super::super::bus_monitoring::BusTarget {
                ckbus: std::path::PathBuf::from("/bin/ck-bus"),
                nats_dir: std::path::PathBuf::from("/nats"),
            },
            listener,
            health_url: "http://127.0.0.1:18222/healthz".to_string(),
            health,
        })
    }

    /// On an otherwise complete install, a nats-server without monitoring is the
    /// only bus-listener change, it comes after every rescan this run makes,
    /// and a run that finds both pieces present plans no monitoring mutation.
    #[test]
    fn nats_server_monitoring_is_planned_after_rescans_and_only_when_missing() {
        use super::super::bus_monitoring::{HealthState, ListenerState};
        let mut observed = live_runtime_adding_claustrum();
        observed.bus_monitoring = nats_install(ListenerState::WouldAdd, HealthState::Missing);
        let plan = plan_setup(
            &observed,
            &SetupRequest::install(vec![Component::Claustrum]),
        );
        let position = |wanted: fn(&SetupOperation) -> bool| {
            plan.operations
                .iter()
                .position(wanted)
                .unwrap_or_else(|| panic!("{}", plan.render()))
        };
        let monitor = position(|op| matches!(op, SetupOperation::MonitorNatsServer { .. }));
        assert!(monitor > position(|op| matches!(op, SetupOperation::ConfigureMessageBus)));
        let last_rescan = plan
            .operations
            .iter()
            .rposition(|op| {
                matches!(
                    op,
                    SetupOperation::RescanComponent { .. } | SetupOperation::EnableComponent { .. }
                )
            })
            .expect("claustrum is rescanned");
        assert!(monitor > last_rescan, "{}", plan.render());
        assert!(
            monitor < position(|op| matches!(op, SetupOperation::Validate { .. })),
            "{}",
            plan.render()
        );

        let mut settled = observed_setup();
        settled
            .components
            .insert(Component::Core, ComponentState::Correct);
        settled.runtime = RuntimeState::Correct;
        settled.bus_monitoring = nats_install(ListenerState::WouldAdd, HealthState::Kept);
        let request = SetupRequest::install(Vec::new());
        let plan = plan_setup(&settled, &request);
        assert_eq!(
            plan.operations
                .iter()
                .filter(|operation| matches!(operation, SetupOperation::MonitorNatsServer { .. }))
                .count(),
            1
        );
        settled.has_bus_trust = true;
        let plan = plan_setup(&settled, &request);
        assert!(!plan
            .operations
            .iter()
            .any(|op| matches!(op, SetupOperation::MonitorNatsServer { .. })));
        settled.has_bus_trust = false;
        for (listener, health) in [
            (ListenerState::Present, HealthState::Matching),
            (ListenerState::Kept, HealthState::Kept),
        ] {
            settled.bus_monitoring = nats_install(listener, health);
            let plan = plan_setup(&settled, &request);
            assert_eq!(
                plan.operations
                    .iter()
                    .filter(|operation| matches!(
                        operation,
                        SetupOperation::MonitorNatsServer { .. }
                    ))
                    .count(),
                0,
                "{}",
                plan.render()
            );
        }
        settled.bus_monitoring = BusMonitoring::Skipped {
            reason: "no -c".to_string(),
        };
        let plan = plan_setup(&settled, &request);
        assert_eq!(
            plan.operations
                .iter()
                .filter(|operation| matches!(operation, SetupOperation::MonitorNatsServer { .. }))
                .count(),
            0
        );
        assert!(
            plan.render().contains("skipped: no -c"),
            "{}",
            plan.render()
        );
    }
}
