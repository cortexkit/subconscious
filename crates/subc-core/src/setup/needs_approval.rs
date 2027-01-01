//! With settings protection on, the service refuses some program files. This says
//! which parts an update leaves out for that, and why, before anything stops.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde::Serialize;
use subc_control::{stopped_codes as codes, StoppedReason};
use subc_daemon::{config_gate::refused_by_list, config_store::StoreBody};

use super::{
    components, local_mcp,
    model::{Component, UpgradeObserved, UpgradeOperation, UpgradeState, UpgradeTarget},
    owner_control, plan_upgrade,
    presentation::alfonso_is_installed,
    release_index::ReleaseIndex,
    runtime,
    update_check::upgrade_target_index_path,
    ManagedUpgradeTarget, UpgradePlan,
};

/// The word for these parts in every machine-readable answer, and the reason of
/// their lines in a run.
pub const NEEDS_APPROVAL: &str = "needs_approval";

/// A module whose new version an update leaves out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NeedsApproval {
    pub module_id: String,
    pub name: String,
    /// The code of the refusal; see `subc_control::stopped_codes`.
    pub code: String,
    /// What the person reads.
    pub sentence: String,
    /// The programs and files that stay as they are.
    #[serde(skip)]
    pub(super) targets: BTreeSet<UpgradeTarget>,
}

impl NeedsApproval {
    pub(super) fn cause(&self) -> cortexkit_causes::Cause {
        use crate::causes::setup as words;
        let definition = match self.code.as_str() {
            codes::WITHDRAWN_VERSION => words::MODULE_RELEASE_WITHDRAWN,
            "needs_service_update" => words::MODULE_NEEDS_SERVICE_UPDATE,
            codes::RELEASE_LIST_MISSING => return crate::causes::new(words::LIST_NOT_USABLE),
            _ => words::MODULE_WAITS_FOR_APPROVAL,
        };
        words::for_module(definition, &self.module_id, &self.name)
    }
}

/// Before the update or after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum When {
    Review,
    Done,
}

impl When {
    fn verb(self) -> &'static str {
        match self {
            Self::Review => "won't be",
            Self::Done => "wasn't",
        }
    }
}

/// Why the service won't start `file`, words such as "the new file". `None` for
/// a reason that isn't about the file.
pub(crate) fn why(code: &str, file: &str) -> Option<String> {
    Some(match code {
        codes::NEEDS_APPROVAL => format!(
            "Settings protection is on, and {file} isn't a CortexKit release this computer can check."
        ),
        codes::OLDER_VERSION => format!(
            "Settings protection is on, and {file} is older than a version this computer already had."
        ),
        codes::WITHDRAWN_VERSION => format!("CortexKit withdrew {file}."),
        codes::RELEASE_LIST_MISSING => format!(
            "Settings protection is on, and this computer has no current list of CortexKit releases to check {file} with."
        ),
        _ => return None,
    })
}

fn why_and_what_next(reason: &StoppedReason, alfonso: bool) -> String {
    let next = match (reason.code.as_str(), alfonso) {
        (codes::NEEDS_APPROVAL | codes::OLDER_VERSION, true) => {
            "Approve it in Alfonso on the module's Settings page, then update again."
        }
        (codes::NEEDS_APPROVAL, false) => "Run ck upgrade again later.",
        (codes::OLDER_VERSION, false) => "Run ck upgrade to install a newer version.",
        (codes::WITHDRAWN_VERSION, _) => "Update again when there is a newer one.",
        _ => "Update again later.",
    };
    let file = if reason.code == codes::NEEDS_APPROVAL {
        "the new file"
    } else {
        "the new version"
    };
    match why(&reason.code, file) {
        Some(why) => format!("{why} {next}"),
        None => reason.message.clone(),
    }
}

/// Programs that an update replaces together or not at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Group {
    /// The modules that run them.
    pub(super) modules: Vec<&'static str>,
    pub(super) targets: BTreeSet<UpgradeTarget>,
    /// CortexKit's own programs. The message bus server can be updated only
    /// together with the service, so all of them wait for it.
    service: bool,
    /// Modules that need the new version of the service, with their programs.
    dependents: BTreeMap<&'static str, BTreeSet<UpgradeTarget>>,
}

impl Group {
    /// The files that its modules may run. The rest of CortexKit's own programs
    /// and the catalog of Service Connections are no part of a module.
    pub(super) fn programs(&self) -> impl Iterator<Item = UpgradeTarget> + '_ {
        self.targets.iter().copied().filter(|target| {
            !target.is_plexus_catalog()
                && (!self.service || matches!(target.binary, "ck-nats-server" | "ck-nats-engine"))
        })
    }

    /// How this group's refusal reads for `target`, or `None` if the target has
    /// nothing to do with the group.
    pub(super) fn left_out(
        &self,
        target: UpgradeTarget,
        reason: &(&'static str, StoppedReason),
        when: When,
    ) -> Option<NeedsApproval> {
        if self.targets.contains(&target) {
            return Some(self.named(reason, when, alfonso_is_installed()));
        }
        self.dependents
            .iter()
            .find(|(_, targets)| targets.contains(&target))
            .map(|(module, targets)| dependent(module, targets, when))
    }

    fn named(
        &self,
        (module, reason): &(&'static str, StoppedReason),
        when: When,
        alfonso: bool,
    ) -> NeedsApproval {
        let name = Component::module_name(None, module);
        let (verb, why) = (when.verb(), why_and_what_next(reason, alfonso));
        NeedsApproval {
            module_id: (*module).into(),
            name: name.into(),
            code: reason.code.clone(),
            sentence: if self.service {
                format!("CortexKit itself {verb} updated, because its {name} would no longer start. {why}")
            } else {
                format!("{name} {verb} updated. {why}")
            },
            targets: self.targets.clone(),
        }
    }

    /// Everything that a refusal of this group leaves out.
    fn all(
        &self,
        reason: &(&'static str, StoppedReason),
        when: When,
        alfonso: bool,
    ) -> impl Iterator<Item = NeedsApproval> + '_ {
        let dependents = self
            .dependents
            .iter()
            .map(move |(module, targets)| dependent(module, targets, when));
        std::iter::once(self.named(reason, when, alfonso)).chain(dependents)
    }
}

fn dependent(module: &str, targets: &BTreeSet<UpgradeTarget>, when: When) -> NeedsApproval {
    let name = Component::module_name(None, module);
    NeedsApproval {
        module_id: module.into(),
        name: name.into(),
        code: "needs_service_update".into(),
        sentence: format!(
            "{name} {} updated, because it needs the new version of CortexKit itself.",
            when.verb()
        ),
        targets: targets.clone(),
    }
}

/// The program or file that `operation` replaces, restarts or checks. The other
/// operations don't depend on a new file.
pub(super) fn replaced_target(operation: &UpgradeOperation) -> Option<UpgradeTarget> {
    match operation {
        UpgradeOperation::DownloadAndVerify { target }
        | UpgradeOperation::CreateRollbackCopy { target }
        | UpgradeOperation::StopModule { target }
        | UpgradeOperation::ReplaceDestination { target }
        | UpgradeOperation::WarmExecute { target }
        | UpgradeOperation::RefreshPlexusCatalog { target }
        | UpgradeOperation::InitiateModuleRestart { target }
        | UpgradeOperation::StartModule { target }
        | UpgradeOperation::PollModuleRestartCompletion { target }
        | UpgradeOperation::RestartDaemonViaServiceManager { target }
        | UpgradeOperation::PollDaemonServiceReady { target }
        | UpgradeOperation::PostVerify { target }
        | UpgradeOperation::InstallLocalMcp { target } => Some(*target),
        _ => None,
    }
}

fn replaced(plan: &UpgradePlan, observed: &UpgradeObserved) -> BTreeSet<UpgradeTarget> {
    let mut targets = BTreeSet::new();
    for operation in &plan.operations {
        match operation {
            UpgradeOperation::ReplaceDestination { target }
            | UpgradeOperation::RefreshPlexusCatalog { target } => {
                targets.insert(*target);
            }
            UpgradeOperation::InstallLocalMcp { .. } => {
                let programs = observed.roster.iter().filter(|t| t.is_local_mcp());
                targets.extend(programs.copied());
            }
            _ => {}
        }
    }
    targets
}

fn module_of(target: UpgradeTarget) -> Option<&'static str> {
    if target.is_local_mcp() {
        Some(local_mcp::MODULE)
    } else {
        target.component.module_id()
    }
}

/// What `plan` replaces for each module. Programs that no module runs, such as
/// `ck` itself, are in no group of their own.
pub(super) fn groups(plan: &UpgradePlan, observed: &UpgradeObserved) -> Vec<Group> {
    let replaced = replaced(plan, observed);
    let mut groups = Vec::new();
    let mut parts: BTreeMap<&'static str, BTreeSet<UpgradeTarget>> = BTreeMap::new();
    for &target in &replaced {
        if target.component != Component::Core || target.is_local_mcp() {
            if let Some(module) = module_of(target) {
                parts.entry(module).or_default().insert(target);
            }
        } else if let Some(module) = target.module_id() {
            parts.entry(module).or_default().insert(target);
        }
    }
    if replaced
        .iter()
        .any(|target| target.component == Component::Core && target.binary == "ck-nats-server")
    {
        let own =
            |target: &&UpgradeTarget| target.component == Component::Core && !target.is_local_mcp();
        // Without the new service, some modules can't be updated either.
        let mut held = observed.clone();
        for target in observed.roster.iter().filter(own) {
            if !matches!(observed.target_state(*target), UpgradeState::NotInstalled) {
                held.targets
                    .insert(target.label().into(), UpgradeState::Current);
            }
        }
        let still = self::replaced(&plan_upgrade(&held), &held);
        let mut dependents: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
        for target in replaced.difference(&still).filter(|target| !own(target)) {
            if let Some(module) = module_of(*target) {
                dependents.entry(module).or_default().insert(*target);
            }
        }
        groups.push(Group {
            modules: vec!["nats-server", "nats-hub"],
            targets: replaced.iter().filter(own).copied().collect(),
            service: true,
            dependents,
        });
    }
    groups.extend(parts.into_iter().map(|(module, targets)| Group {
        modules: vec![module],
        targets,
        service: false,
        dependents: BTreeMap::new(),
    }));
    groups
}

/// Whether a refusal of `module` counts for an update. The file of a module
/// that the service doesn't run can be replaced without harm.
pub(super) fn counts(reason: &StoppedReason, module: &str, supervised: &BTreeSet<String>) -> bool {
    reason.code != codes::SETTINGS_NOT_APPROVED || supervised.contains(module)
}

/// The approved settings on this computer's disk, if settings protection is on.
pub(crate) fn approved_store(install: &Path) -> Result<Option<StoreBody>, String> {
    let platform = runtime::RuntimePlatform::current();
    let store = runtime::runtime_paths(platform, &install.join("bin"), install).config_store_root;
    approved_store_at(&store)
}

pub(crate) fn approved_store_at(store: &Path) -> Result<Option<StoreBody>, String> {
    let Some(body) = owner_control::read_store_body(store)? else {
        return Ok(None);
    };
    if body.get("stamped").and_then(serde_json::Value::as_bool) != Some(true) {
        return Ok(None);
    }
    serde_json::from_value(body)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// What the review says: the parts of `plan` that the update will leave out, as
/// far as the signed release list can tell before anything is downloaded.
pub fn waiting_parts(
    plan: &UpgradePlan,
    observed: &UpgradeObserved,
    discovered: &[ManagedUpgradeTarget],
    index: &ReleaseIndex,
) -> Vec<NeedsApproval> {
    let read = || {
        let install = super::upgrade::load_current_inventory_root()?;
        Ok::<_, String>(approved_store(&install)?.map(|body| (body, install)))
    };
    match read() {
        Ok(Some((body, install))) => {
            let lists = install.join("release-index");
            waiting_parts_at(&body, &lists, plan, observed, discovered, index)
        }
        Ok(None) => Vec::new(),
        Err(error) => {
            // The run itself asks the service before it stops anything.
            tracing::debug!(%error, "the review can't tell what waits for an approval");
            Vec::new()
        }
    }
}

fn waiting_parts_at(
    body: &StoreBody,
    lists: &Path,
    plan: &UpgradePlan,
    observed: &UpgradeObserved,
    discovered: &[ManagedUpgradeTarget],
    index: &ReleaseIndex,
) -> Vec<NeedsApproval> {
    let platform = components::host_alpha_target();
    let replaced = replaced(plan, observed);
    let listed: BTreeMap<PathBuf, Option<String>> = discovered
        .iter()
        .filter(|found| replaced.contains(&found.target))
        .map(|found| {
            let (component, binary) = upgrade_target_index_path(found.target);
            let sha256 = index
                .components
                .get(component)
                .and_then(|entry| entry.assets.get(platform.label())?.get(binary))
                .and_then(|asset| asset.executable_sha256.clone());
            (resolved(&found.destination), sha256)
        })
        .collect();
    let refused = refused_by_list(body, lists, index, |path| listed.get(path).cloned());
    review_refusals(plan, observed, refused, alfonso_is_installed())
}

fn review_refusals(
    plan: &UpgradePlan,
    observed: &UpgradeObserved,
    mut refused: Vec<(String, StoppedReason)>,
    alfonso: bool,
) -> Vec<NeedsApproval> {
    // Not seeing a current list here doesn't mean the service can't read one.
    refused.retain(|(_, reason)| reason.code != codes::RELEASE_LIST_MISSING);
    groups(plan, observed)
        .iter()
        .filter_map(|group| {
            Some((
                group,
                refusal(group, &refused, &observed.supervised_modules)?,
            ))
        })
        .flat_map(|(group, reason)| {
            group
                .all(&reason, When::Review, alfonso)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The first refusal of a module that runs programs of `group`.
pub(super) fn refusal(
    group: &Group,
    refused: &[(String, StoppedReason)],
    supervised: &BTreeSet<String>,
) -> Option<(&'static str, StoppedReason)> {
    group.modules.iter().find_map(|module| {
        refused
            .iter()
            .find(|(id, reason)| id == module && counts(reason, module, supervised))
            .map(|(_, reason)| (*module, reason.clone()))
    })
}

/// The path of an installed program as the approved store has it.
pub(super) fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// A refused program of `module`, for the recorded samples.
#[cfg(test)]
pub(super) fn sample(module: &'static str, target: UpgradeTarget, when: When) -> NeedsApproval {
    let group = Group {
        modules: vec![module],
        targets: BTreeSet::from([target]),
        service: false,
        dependents: BTreeMap::new(),
    };
    let reason = StoppedReason::new(codes::NEEDS_APPROVAL, "");
    group.named(&(module, reason), when, true)
}

#[cfg(test)]
mod tests;
