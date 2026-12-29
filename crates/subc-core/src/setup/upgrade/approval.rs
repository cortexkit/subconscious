//! Asks the service whether every new program may start before the update stops
//! the first module, and leaves out what may not. A module that still works
//! then keeps running its old version.

use super::super::{
    index_publication,
    needs_approval::{approved_store, groups, refusal, resolved, Group, NeedsApproval, When},
    owner_control::{self, ProgramCheckError},
    upgrade_assets::prepare_upgrade_asset,
    upgrade_prefetch::{self, Prefetched},
    UpgradePlan,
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
    /// Whether settings protection is on, as the service said when it was asked
    /// about the programs.
    protected: bool,
    /// Whether changes waited for the person before this update replaced
    /// anything. `None` if nobody looked.
    pub(super) others_waited: Option<bool>,
    /// The copy of the release list that was kept for the question.
    pub(super) kept_list: Option<PathBuf>,
    /// Programs that were unpacked for the question and have their turn later.
    waiting: Vec<Prefetched>,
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
            protected: false,
            others_waited: None,
            kept_list: None,
            waiting: Vec::new(),
            ask: Box::new(owner_control::program_check),
        }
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
        })?;
        if self.approval.protected {
            self.look_what_waits();
        }
        Ok(())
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
            Ok((true, _)) => {
                self.approval.protected = true;
                None
            }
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
        self.approval.kept_list = index_publication::keep_for_check(
            self.inventory.manifest(),
            self.assets.signed_index(),
        )
        .map_err(|error| (first, error))?;
        let mut checks = Vec::new();
        let mut files = Vec::new();
        self.unpack_ahead(&open);
        for &at in &open {
            let group = self.approval.groups[at].group.clone();
            let mut programs = Vec::new();
            for target in group.programs() {
                let file = self.new_file(target).map_err(|error| (target, error))?;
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

    /// Unpack the programs that the service is asked about and that weren't
    /// downloaded before. `new_file` then finds them, or why one is missing.
    fn unpack_ahead(&mut self, open: &[usize]) {
        let mut assets = Vec::new();
        for target in open
            .iter()
            .flat_map(|at| self.approval.groups[*at].group.programs())
            .filter(|target| !target.is_local_mcp())
            .filter(|target| !self.prepared.contains_key(target.label()))
        {
            // The step itself says that the release lacks a file.
            let Some(asset) = self.assets.asset(target, self.platform) else {
                break;
            };
            assets.push(upgrade_prefetch::Asset {
                target,
                part: 0,
                name: format!("{}-{}.zip", target.label(), self.platform.label()),
                url: asset.url.clone(),
                source_url: asset.source_url.clone(),
                sha256: asset.sha256.clone(),
                bytes: asset.bytes,
                required: true,
            });
        }
        self.approval
            .waiting
            .push(upgrade_prefetch::prepare(&assets));
    }

    /// The downloaded and verified file of `target`.
    fn new_file(&mut self, target: UpgradeTarget) -> Result<PathBuf, String> {
        if !target.is_local_mcp() {
            self.download_and_verify(target)?;
            return Ok(self.prepared[target.label()].candidate.clone());
        }
        // The step for local MCP servers takes its programs itself.
        let asset = self.assets.asset(target, self.platform).cloned();
        if let Some(file) = asset.as_ref().and_then(upgrade_prefetch::unpacked) {
            return file.map_err(|error| error.to_string());
        }
        let program = prepare_upgrade_asset(&mut self.assets, target, self.platform)
            .map_err(|error| error.to_string())?;
        let file = program.candidate.clone();
        if let Some(asset) = asset {
            self.approval
                .waiting
                .push(upgrade_prefetch::keep(&asset, program));
        }
        Ok(file)
    }
}
