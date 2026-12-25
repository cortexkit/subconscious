//! Asks the service whether every new program may start before the update stops
//! the first module, and leaves out what may not. A module that still works
//! then keeps running its old version.

use super::super::{
    index_publication,
    needs_approval::{approved_store, groups, refusal, resolved, Group, NeedsApproval, When},
    owner_control::{self, ProgramCheckError},
    upgrade_assets::{prepare_upgrade_asset, UpgradeAssetError, UpgradeAssetFetcher},
    upgrade_prefetch, UpgradePlan,
};
use super::*;
use subc_control::{
    config::{ConfigNewProgram, ConfigProgramCheck, ConfigProgramVerdict},
    StoppedReason,
};
use subc_daemon::config_gate::refused_after_restore;

type Ask = dyn Fn(
    Option<&Path>,
    Vec<ConfigProgramCheck>,
) -> Result<(bool, Vec<ConfigProgramVerdict>), ProgramCheckError>;

/// What the service said about the new programs of this update.
pub(super) struct Approval {
    groups: Vec<Asked>,
    pub(super) own_lines: settings_lines::OwnLines,
    /// Replaced in tests that have no service.
    pub(super) ask: Box<Ask>,
}

struct Asked {
    group: Group,
    refused: Option<(&'static str, StoppedReason)>,
    /// The update has already passed over it, so it stays out.
    left_out: bool,
}

impl Default for Approval {
    fn default() -> Self {
        Self {
            groups: Vec::new(),
            own_lines: Default::default(),
            ask: Box::new(owner_control::program_check),
        }
    }
}

/// Downloads a program for the check alone. The step that installs it finds
/// the file that was downloaded before still there.
struct Copies<'a>(&'a mut ReleaseUpgradeAssetFetcher);

impl UpgradeAssetFetcher for Copies<'_> {
    fn fetch_archive(
        &mut self,
        target: UpgradeTarget,
        platform: AlphaTarget,
        destination: &Path,
    ) -> Result<String, UpgradeAssetError> {
        let (component, binary) = super::super::update_check::upgrade_target_index_path(target);
        let asset = self
            .0
            .signed_index()
            .components
            .get(component)
            .and_then(|entry| entry.assets.get(platform.label())?.get(binary));
        if let Some(asset) = asset.filter(|asset| upgrade_prefetch::copy(&asset.url, destination)) {
            return Ok(asset.sha256.to_ascii_lowercase());
        }
        self.0.fetch_archive(target, platform, destination)
    }
}

impl SystemUpgradeBackend {
    /// Ask about every new program of `plan`. Nothing has been stopped or
    /// replaced yet when this fails.
    #[doc(hidden)]
    pub fn check_programs(
        &mut self,
        plan: &UpgradePlan,
        observed: &UpgradeObserved,
    ) -> Result<(), Box<super::super::UpgradeExecutionFailure>> {
        self.approval.groups = groups(plan, observed)
            .into_iter()
            .map(|group| Asked {
                group,
                refused: None,
                left_out: false,
            })
            .collect();
        self.ask_about_programs().map_err(|(target, reason)| {
            Box::new(super::super::UpgradeExecutionFailure {
                target,
                stage: "download-and-verify",
                reason,
                report: UpgradeExecutionReport::default(),
            })
        })
    }

    /// Whether this update leaves something out that it won't ask about again.
    #[doc(hidden)]
    pub fn leaves_out_for_good(&self, plan: &UpgradePlan) -> bool {
        let refused = |asked: &Asked| asked.refused.is_some();
        self.approval.groups.iter().any(refused)
            && !plan
                .operations
                .iter()
                .filter(|operation| self.left_out_of(operation).is_none())
                .any(|operation| {
                    matches!(
                        operation,
                        super::super::UpgradeOperation::RestartDaemonViaServiceManager { .. }
                    )
                })
    }

    /// `plan` without the parts that the service refuses.
    #[doc(hidden)]
    pub fn without_refused(&self, plan: &UpgradePlan) -> UpgradePlan {
        let mut plan = plan.clone();
        plan.operations
            .retain(|operation| self.left_out_of(operation).is_none());
        plan
    }

    fn left_out_of(&self, operation: &super::super::UpgradeOperation) -> Option<NeedsApproval> {
        let target = super::super::needs_approval::replaced_target(operation)?;
        self.approval.groups.iter().find_map(|asked| {
            asked
                .group
                .left_out(target, asked.refused.as_ref()?, When::Done)
        })
    }

    /// The new service may admit what the old one refused, and an old service
    /// may not know the question. So the parts that are still to come are asked
    /// about once more.
    pub(super) fn ask_the_new_service(&mut self) {
        if let Err((target, reason)) = self.ask_about_programs() {
            super::super::presentation::log(format!(
                "could not ask the new service about {target}: {reason}"
            ));
        }
    }

    /// Whether the update passes over `target`. From then on its whole group
    /// stays out, whatever a later answer says.
    pub(super) fn pass_over(&mut self, target: UpgradeTarget) -> Option<NeedsApproval> {
        let (at, left) = self
            .approval
            .groups
            .iter()
            .enumerate()
            .find_map(|(at, asked)| {
                let refused = asked.refused.as_ref()?;
                Some((at, asked.group.left_out(target, refused, When::Done)?))
            })?;
        self.approval.groups[at].left_out = true;
        if let Some(prepared) = self.prepared.remove(target.label()) {
            prepared.cleanup();
        }
        Some(left)
    }

    fn ask_about_programs(&mut self) -> Result<(), (UpgradeTarget, String)> {
        let open: Vec<usize> = self
            .approval
            .groups
            .iter()
            .enumerate()
            .filter(|(_, asked)| {
                !asked.left_out
                    && !asked
                        .group
                        .targets
                        .iter()
                        .any(|target| self.activated_inodes.contains_key(target.label()))
            })
            .map(|(at, _)| at)
            .collect();
        let Some(first) = open
            .iter()
            .find_map(|at| self.approval.groups[*at].group.targets.first().copied())
        else {
            return Ok(());
        };
        let connection = self.subc.clone();
        // Without settings protection, nothing has to be unpacked before its turn.
        let from_disk = match (self.approval.ask)(connection.as_deref(), Vec::new()) {
            Ok((true, _)) => None,
            Ok((false, _)) | Err(ProgramCheckError::Unknown) => {
                for at in open {
                    self.approval.groups[at].refused = None;
                }
                return Ok(());
            }
            Err(ProgramCheckError::Failed(error)) => {
                tracing::debug!(%error, "the service doesn't answer, so its approved settings are read");
                match self.approved_store().map_err(|error| (first, error))? {
                    Some(store) => Some(store),
                    None => return Ok(()),
                }
            }
        };
        index_publication::keep_for_check(self.inventory.manifest(), self.assets.signed_index())
            .map_err(|error| (first, error))?;
        let mut checks = Vec::new();
        let mut files = Vec::new();
        let mut copies = Vec::new();
        for &at in &open {
            let group = self.approval.groups[at].group.clone();
            let mut programs = Vec::new();
            for target in group.programs() {
                let file = self
                    .new_file(target, &mut copies)
                    .map_err(|error| (target, error))?;
                let path = self
                    .target(target)
                    .map_err(|error| (target, error))?
                    .destination
                    .clone();
                programs.push(ConfigNewProgram::new(
                    path.to_string_lossy(),
                    file.to_string_lossy(),
                ));
                files.push((resolved(&path), file));
            }
            checks.extend(group.modules.iter().map(|module| ConfigProgramCheck {
                module_id: (*module).into(),
                programs: programs.clone(),
            }));
        }
        let refused = match from_disk {
            None => (self.approval.ask)(connection.as_deref(), checks)
                .map(|(_, verdicts)| {
                    verdicts
                        .into_iter()
                        .filter_map(|verdict| Some((verdict.module_id, verdict.stopped?)))
                        .collect::<Vec<_>>()
                })
                .map_err(|error| (first, error.to_string())),
            Some((body, lists)) => Ok(refused_after_restore(&body, &lists, |program| {
                files
                    .iter()
                    .find(|(path, _)| path == program)
                    .map(|(_, file)| file.clone())
            })),
        };
        for copy in copies {
            copy.cleanup();
        }
        let refused = refused?;
        for at in open {
            let asked = &mut self.approval.groups[at];
            asked.refused = refusal(&asked.group, &refused, &self.supervised_modules);
        }
        Ok(())
    }

    fn approved_store(
        &self,
    ) -> Result<Option<(subc_daemon::config_store::StoreBody, PathBuf)>, String> {
        let install = self
            .inventory
            .manifest()
            .parent()
            .ok_or("installer manifest has no parent")?;
        Ok(approved_store(install)?.map(|body| (body, install.join("release-index"))))
    }

    /// The downloaded and verified file of `target`.
    fn new_file(
        &mut self,
        target: UpgradeTarget,
        copies: &mut Vec<PreparedUpgradeAsset>,
    ) -> Result<PathBuf, String> {
        if target.is_local_mcp() {
            // The step for local MCP servers downloads its programs itself.
            let copy = prepare_upgrade_asset(&mut Copies(&mut self.assets), target, self.platform)
                .map_err(|error| error.to_string())?;
            let file = copy.candidate.clone();
            copies.push(copy);
            return Ok(file);
        }
        self.download_and_verify(target)?;
        Ok(self.prepared[target.label()].candidate.clone())
    }
}
