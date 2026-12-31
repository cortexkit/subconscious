use std::{collections::BTreeSet, time::Duration};

use super::{
    comeback::{StillDown, SEE_WHY},
    model::{Component, UpgradeOperation, UpgradeTarget},
    needs_approval::{replaced_target, NeedsApproval},
    parts_off::PartsOff,
    planner::UpgradePlan,
};

/// The drain limit setup asks for when it restarts the message bus, and the
/// one the daemon's own stop is described with. Restarts of other modules name
/// no limit: each module's own limit decides, so one that finishes long work
/// before it restarts is not cut short by an upgrade.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a restart is given to come back live and healthy. A restart is
/// the drain followed by the module's own startup; aft answers `ok` only
/// after warming its roots, which took 75 s on a loaded host and longer on
/// a cold VM. Waiting for only the drain refused a restart that succeeded
/// thirty seconds later and stopped the ladder before the daemon. For a
/// module, the time restarts for as long as the daemon reports its old process
/// as draining (see `restart_wait`), so it also covers a drain of minutes.
pub const RESTART_COMPLETION_TIMEOUT: Duration = Duration::from_secs(180);
pub(super) const MESSAGE_BUS_STAGE: &str = "message bus";
pub(super) const LOCAL_MCP_STAGE: &str = "local MCP servers";
pub(super) const KEEP_APP_STAGE: &str = "app-download";
const APP_REFUSED_STAGE: &str = "app-needs-newer-system";
const FAILED: &str = "failed: ";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpgradeEvidence {
    pub target: UpgradeTarget,
    pub stage: &'static str,
    pub detail: String,
}

impl std::fmt::Display for UpgradeEvidence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "evidence: {} {}: {}",
            self.target, self.stage, self.detail
        )
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UpgradeExecutionReport {
    changed: bool,
    pub evidence: Vec<UpgradeEvidence>,
    left_alone: Option<Box<LeftAlone>>,
}

// Store this only when needed so returning a failure with its report stays small.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct LeftAlone {
    stopped: BTreeSet<&'static str>,
    needs_approval: Vec<NeedsApproval>,
    still_down: Vec<StillDown>,
    cannot_be_used: Vec<String>,
    parts_off: Option<PartsOff>,
}

impl UpgradeExecutionReport {
    pub fn nothing_changed(&self) -> bool {
        !self.changed
    }

    /// Why a new version of the desktop app could not be downloaded. It
    /// doesn't make the upgrade of the other parts a failure.
    pub fn app_failure(&self) -> Option<&str> {
        self.evidence
            .iter()
            .filter(|step| step.stage == KEEP_APP_STAGE)
            .find_map(|step| step.detail.strip_prefix(FAILED))
    }

    /// What the person reads when the app's new version can't run on this
    /// computer. That is no failure: the installed version stays.
    pub fn app_needs_newer_system(&self) -> Option<&str> {
        self.evidence
            .iter()
            .find(|step| step.stage == APP_REFUSED_STAGE)
            .map(|step| step.detail.as_str())
    }

    /// Whether a new version of `component` is in place and passed its check. One
    /// that was put back again isn't.
    pub fn replaced(&self, component: Component) -> bool {
        let passed = |target, stage| {
            self.evidence.iter().any(|step| {
                step.target == target && step.stage == stage && !step.detail.starts_with(FAILED)
            })
        };
        self.evidence
            .iter()
            .map(|step| step.target)
            .filter(|target| target.component == component)
            .any(|target| {
                passed(target, "destination-replacement") && passed(target, "post-verification")
            })
    }

    pub fn left_stopped(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.left_alone
            .iter()
            .flat_map(|modules| modules.stopped.iter().copied())
    }

    /// The modules that kept their old version, because the service wouldn't
    /// have started the new one.
    pub fn needs_approval(&self) -> &[NeedsApproval] {
        self.left_alone
            .as_ref()
            .map_or(&[], |modules| &modules.needs_approval)
    }

    /// The modules that don't run after the update, as before it. Their new
    /// versions are installed, and that is no failure.
    pub fn still_down(&self) -> &[StillDown] {
        self.left_alone
            .as_ref()
            .map_or(&[], |modules| &modules.still_down)
    }

    /// The updated modules that can't be used yet, because another part that they
    /// need doesn't run. Each is a sentence for the person, and no failure.
    pub fn cannot_be_used_yet(&self) -> &[String] {
        self.left_alone
            .as_ref()
            .map_or(&[], |modules| &modules.cannot_be_used)
    }

    /// The parts that ran before an update that didn't work and are off now.
    pub fn parts_off(&self) -> Option<&PartsOff> {
        self.left_alone.as_ref()?.parts_off.as_ref()
    }

    /// The last lines of an update in a terminal: every module that isn't well
    /// now, and what the person can do.
    pub fn advice(&self) -> Vec<String> {
        let still_down = self.still_down().iter().map(StillDown::advice);
        let waiting = self.cannot_be_used_yet().iter();
        still_down
            .chain(waiting.map(|line| format!("{line} {SEE_WHY}")))
            .chain(self.parts_off().map(PartsOff::sentence))
            .collect()
    }

    fn note_still_down(&mut self, still_down: Vec<StillDown>) {
        if self.still_down() != still_down {
            self.left_alone.get_or_insert_with(Box::default).still_down = still_down;
        }
    }

    fn leave_out(&mut self, target: UpgradeTarget, left: NeedsApproval) {
        let known = &mut self
            .left_alone
            .get_or_insert_with(Box::default)
            .needs_approval;
        if known.iter().any(|known| known.module_id == left.module_id) {
            return;
        }
        self.evidence.push(UpgradeEvidence {
            target,
            stage: "needs-approval",
            detail: left.sentence.clone(),
        });
        known.push(left);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RollbackDecision {
    Accepted,
    Declined,
}

pub trait UpgradeExecutionBackend {
    /// A part with a pre-placement refusal has no remaining steps to run.
    fn defer_unchanged_part(&self, _target: UpgradeTarget) -> bool {
        false
    }

    fn module_left_stopped(&self, _target: UpgradeTarget) -> bool {
        false
    }

    /// The modules that didn't run before the update and don't after it.
    fn still_down(&self) -> Vec<StillDown> {
        Vec::new()
    }

    /// Asked at the end, because a later part of the update may have brought what
    /// an earlier one was waiting for.
    fn cannot_be_used_yet(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// The parts that ran before the update and are off after it. Asked when the
    /// update didn't work, and after a wait for parts that are still starting.
    fn parts_off(&mut self) -> Option<PartsOff> {
        None
    }

    fn module_control_stopped(&self) -> bool {
        false
    }

    /// Whether the update passes over `target`, because the service wouldn't
    /// start the new version of its module. Asked before anything that touches
    /// the target.
    fn needs_approval(&mut self, _target: UpgradeTarget) -> Option<NeedsApproval> {
        None
    }

    fn abort_before_activation(&mut self) -> Result<bool, String> {
        Ok(false)
    }
    /// The person didn't approve the rest. Put a new version that was placed but
    /// never started back, when nobody is there to start the command again.
    /// `None` means that nothing was there to do.
    fn undo_unstarted(&mut self) -> Option<Result<String, String>> {
        None
    }
    fn leave_unconfirmed(&mut self, _target: UpgradeTarget) -> Result<(), String> {
        Ok(())
    }
    fn finish_verified(&mut self, _target: UpgradeTarget) -> Result<(), String> {
        Ok(())
    }
    fn repair_desktop(&mut self, _target: UpgradeTarget) -> Result<String, String> {
        Err("Alfonso Desktop repair is not implemented by this backend".into())
    }
    /// Download and verify a new version of the desktop app and keep it.
    /// Returns whether it was kept. A version that needs a newer system isn't,
    /// and the text is for the person then.
    fn keep_app(&mut self, _target: UpgradeTarget) -> Result<(bool, String), String> {
        Err("keeping a new app version is not implemented by this backend".into())
    }
    fn configure_message_hub(&mut self, _target: UpgradeTarget) -> Result<(bool, String), String> {
        Err("message hub configuration is not implemented by this backend".into())
    }
    fn add_registration_channel(
        &mut self,
        _target: UpgradeTarget,
    ) -> Result<(bool, String), String> {
        Err("registration channel configuration is not implemented by this backend".into())
    }
    fn grant_message_keys(&mut self, _target: UpgradeTarget) -> Result<(bool, String), String> {
        Err("message-plane grants are not implemented by this backend".into())
    }
    fn configure_message_bus(&mut self, _target: UpgradeTarget) -> Result<(bool, String), String> {
        Err("message bus configuration is not implemented by this backend".into())
    }
    fn install_local_mcp(&mut self, _target: UpgradeTarget) -> Result<(bool, String), String> {
        Err("local MCP servers are not implemented by this backend".into())
    }
    fn download_and_verify(&mut self, target: UpgradeTarget) -> Result<String, String>;
    /// A menu that did not quit is left in place without stopping other targets.
    fn skip_menu_replacement(&mut self, _target: UpgradeTarget) -> Option<String> {
        None
    }
    fn create_rollback_copy(&mut self, target: UpgradeTarget) -> Result<String, String>;
    fn stop_module(
        &mut self,
        _target: UpgradeTarget,
        _timeout: Duration,
    ) -> Result<String, String> {
        Err("stopping before placement is not implemented by this backend".into())
    }
    fn start_module(&mut self, _target: UpgradeTarget) -> Result<String, String> {
        Err("starting after placement is not implemented by this backend".into())
    }
    fn replace_destination(&mut self, target: UpgradeTarget) -> Result<String, String>;
    fn warm_execute(&mut self, target: UpgradeTarget) -> Result<String, String>;
    fn refresh_plexus_catalog(&mut self, _target: UpgradeTarget) -> Result<String, String> {
        Err("Plexus catalog placement is not implemented by this backend".into())
    }
    fn initiate_module_restart(&mut self, target: UpgradeTarget) -> Result<String, String>;
    /// `say` takes observations for the person while the wait goes on.
    fn poll_module_restart_completion(
        &mut self,
        target: UpgradeTarget,
        completion_timeout: Duration,
        say: &mut dyn FnMut(ck_ui::upgrade::StageStatus),
    ) -> Result<String, String>;
    fn restart_daemon_via_service_manager(
        &mut self,
        drain_timeout: Duration,
    ) -> Result<String, String>;
    fn poll_daemon_service_ready(&mut self, completion_timeout: Duration)
        -> Result<String, String>;
    fn post_verify(&mut self, target: UpgradeTarget) -> Result<String, String>;

    fn completed(&mut self, _target: UpgradeTarget) {}

    fn failure_rollback_target(&self) -> Option<UpgradeTarget> {
        None
    }

    /// Why the old version can't come back, in words for the person. Nobody is
    /// asked then, and the new version stays.
    fn rollback_refusal(&mut self) -> Option<String> {
        None
    }
    fn rollback_decision(&mut self, target: UpgradeTarget) -> RollbackDecision;
    fn pause_rollback_prompt(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn resume_rollback_prompt(&mut self, _decision: RollbackDecision) -> Result<(), String> {
        Ok(())
    }
    fn rollback(&mut self, target: UpgradeTarget) -> Result<String, String>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpgradeExecutionFailure {
    pub target: UpgradeTarget,
    pub stage: &'static str,
    pub reason: String,
    pub report: UpgradeExecutionReport,
}

impl std::fmt::Display for UpgradeExecutionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "refusal: {} {} failed: {}",
            self.target, self.stage, self.reason
        )
    }
}

impl std::error::Error for UpgradeExecutionFailure {}

/// Executes only the operations already authorized by the planner. Success
/// evidence is appended after a stage returns successfully, so a later-stage
/// failure can never make an unperformed stage look successful in the report.
pub fn execute_upgrade<B: UpgradeExecutionBackend>(
    plan: &UpgradePlan,
    backend: &mut B,
) -> Result<UpgradeExecutionReport, UpgradeExecutionFailure> {
    let mut result = run_operations(plan, backend);
    let sentences = backend.cannot_be_used_yet();
    if !sentences.is_empty() {
        let report = match &mut result {
            Ok(report) => report,
            Err(failure) => &mut failure.report,
        };
        report
            .left_alone
            .get_or_insert_with(Box::default)
            .cannot_be_used = sentences;
    }
    let unfinished = match &result {
        Ok(report) => report.app_failure().is_some(),
        Err(_) => true,
    };
    if let Some(off) = unfinished.then(|| backend.parts_off()).flatten() {
        let report = match &mut result {
            Ok(report) => report,
            Err(failure) => &mut failure.report,
        };
        report.left_alone.get_or_insert_with(Box::default).parts_off = Some(off);
    }
    result
}

fn run_operations<B: UpgradeExecutionBackend>(
    plan: &UpgradePlan,
    backend: &mut B,
) -> Result<UpgradeExecutionReport, UpgradeExecutionFailure> {
    let mut report = UpgradeExecutionReport::default();
    if let Some(target) = unpaired_nats_upgrade(plan) {
        return Err(UpgradeExecutionFailure {
            target,
            stage: "planning",
            reason:
                "the message server is upgraded together with the daemon; upgrade CortexKit together"
                    .into(),
            report,
        });
    }
    let mut replaced = BTreeSet::new();
    let mut deferred = Vec::new();
    let mut skipped_menu = None;
    for operation in &plan.operations {
        if operation
            .target()
            .is_some_and(|target| backend.defer_unchanged_part(target))
        {
            continue;
        }
        if let Some((target, left)) = replaced_target(operation)
            .and_then(|target| Some((target, backend.needs_approval(target)?)))
        {
            report.leave_out(target, left);
            continue;
        }
        match operation {
            UpgradeOperation::CreateRollbackCopy { target }
                if target.binary == super::components::MENU_BINARY =>
            {
                if let Some(reason) = backend.skip_menu_replacement(*target) {
                    skipped_menu = Some(*target);
                    report.evidence.push(UpgradeEvidence {
                        target: *target,
                        stage: "menu-quit",
                        detail: reason,
                    });
                    continue;
                }
            }
            UpgradeOperation::ReplaceDestination { target }
            | UpgradeOperation::WarmExecute { target }
            | UpgradeOperation::PostVerify { target }
                if skipped_menu == Some(*target) =>
            {
                continue
            }
            UpgradeOperation::StartModule { target }
            | UpgradeOperation::PollModuleRestartCompletion { target }
                if backend.module_left_stopped(*target) =>
            {
                continue
            }
            _ => {}
        }
        let (target, stage, result) = match operation {
            UpgradeOperation::ObservePlatform => continue,
            UpgradeOperation::ConfigureMessageHub { target } => (
                *target,
                "message-hub-entry",
                crate::window::upgrade_recording::named_settings_change("settings", None, || {
                    backend.configure_message_hub(*target)
                })
                .map(|(changed, detail)| {
                    report.changed |= changed;
                    detail
                }),
            ),
            UpgradeOperation::AddRegistrationChannel { target } => (
                *target,
                "registration-channel-entry",
                crate::window::upgrade_recording::named_settings_change(
                    target.component.person_name(),
                    Some(target.component.label()),
                    || backend.add_registration_channel(*target),
                )
                .map(|(changed, detail)| {
                    report.changed |= changed;
                    detail
                }),
            ),
            UpgradeOperation::GrantMessageKeys { target } => (
                *target,
                "message-plane-grants",
                backend
                    .grant_message_keys(*target)
                    .map(|(changed, detail)| {
                        report.changed |= changed;
                        detail
                    }),
            ),
            UpgradeOperation::ConfigureMessageBus { target } => (
                *target,
                MESSAGE_BUS_STAGE,
                crate::window::upgrade_recording::named_settings_change(
                    "message bus",
                    None,
                    || backend.configure_message_bus(*target),
                )
                .map(|(changed, detail)| {
                    report.changed |= changed;
                    detail
                }),
            ),
            UpgradeOperation::InstallLocalMcp { target } => (
                *target,
                LOCAL_MCP_STAGE,
                backend.install_local_mcp(*target).map(|(changed, detail)| {
                    report.changed |= changed;
                    detail
                }),
            ),
            UpgradeOperation::DownloadAndVerify { target } => (
                *target,
                "download-and-verify",
                backend.download_and_verify(*target),
            ),
            UpgradeOperation::RepairDesktop { target } => {
                (*target, "desktop-repair", backend.repair_desktop(*target))
            }
            UpgradeOperation::KeepApp { target } => match backend.keep_app(*target) {
                Ok((false, sentence)) => (*target, APP_REFUSED_STAGE, Ok(sentence)),
                kept => (*target, KEEP_APP_STAGE, kept.map(|(_, detail)| detail)),
            },
            UpgradeOperation::CreateRollbackCopy { target } => (
                *target,
                "rollback-copy",
                backend.create_rollback_copy(*target),
            ),
            UpgradeOperation::StopModule { target } => (
                *target,
                "module-stop",
                backend.stop_module(*target, RESTART_COMPLETION_TIMEOUT),
            ),
            UpgradeOperation::ReplaceDestination { target } => (
                *target,
                "destination-replacement",
                backend.replace_destination(*target),
            ),
            UpgradeOperation::WarmExecute { target } => {
                (*target, "warm-execution", backend.warm_execute(*target))
            }
            UpgradeOperation::RefreshPlexusCatalog { target } => (
                *target,
                "plexus-catalog",
                backend.refresh_plexus_catalog(*target),
            ),
            UpgradeOperation::InitiateModuleRestart { target } => (
                *target,
                "restart-initiation",
                backend.initiate_module_restart(*target),
            ),
            UpgradeOperation::StartModule { target } => {
                (*target, "module-start", backend.start_module(*target))
            }
            UpgradeOperation::PollModuleRestartCompletion { target } => (
                *target,
                "restart-completion",
                backend.poll_module_restart_completion(
                    *target,
                    RESTART_COMPLETION_TIMEOUT,
                    &mut |_| {},
                ),
            ),
            UpgradeOperation::RestartDaemonViaServiceManager { target } => (
                *target,
                "service-manager-restart",
                backend.restart_daemon_via_service_manager(DRAIN_TIMEOUT),
            ),
            UpgradeOperation::PollDaemonServiceReady { target } => (
                *target,
                "service-manager-completion",
                backend.poll_daemon_service_ready(RESTART_COMPLETION_TIMEOUT),
            ),
            UpgradeOperation::PostVerify { target } => {
                let result = backend
                    .post_verify(*target)
                    .and_then(|detail| backend.finish_verified(*target).map(|()| detail));
                if let Err(reason) = result {
                    report.evidence.push(UpgradeEvidence {
                        target: *target,
                        stage: "post-verification",
                        detail: format!("failed: {reason}"),
                    });
                    let (reason, aborted) = if target.is_plexus_admin() {
                        // Plexus has not restarted. Undo the whole unverified
                        // release.
                        abort_before_activation(backend, reason)
                    } else {
                        (reason, false)
                    };
                    if !aborted {
                        let rollback = backend.failure_rollback_target().unwrap_or(*target);
                        offer_rollback(backend, &mut report, rollback);
                    }
                    return Err(UpgradeExecutionFailure {
                        target: *target,
                        stage: "post-verification",
                        reason: include_deferred_failures(reason, &deferred),
                        report,
                    });
                }
                replaced.remove(target);
                if let Some(module) = target
                    .module_id()
                    .filter(|_| backend.module_left_stopped(*target))
                {
                    report
                        .left_alone
                        .get_or_insert_with(Box::default)
                        .stopped
                        .insert(module);
                }
                backend.completed(*target);
                (*target, "post-verification", result)
            }
        };
        report.note_still_down(backend.still_down());
        match result {
            Ok(detail) => {
                if stage == "destination-replacement" {
                    report.changed = true;
                    replaced.insert(target);
                } else if stage == KEEP_APP_STAGE {
                    report.changed = true;
                }
                report.evidence.push(UpgradeEvidence {
                    target,
                    stage,
                    detail,
                });
            }
            Err(reason) if backend.defer_unchanged_part(target) => {
                report.evidence.push(UpgradeEvidence {
                    target,
                    stage,
                    detail: format!("{FAILED}{reason}"),
                });
                deferred.push((target, stage, reason));
            }
            Err(reason) if backend.module_control_stopped() => {
                if let Some(undone) = backend.undo_unstarted() {
                    report.evidence.push(UpgradeEvidence {
                        target,
                        stage: "rollback",
                        detail: undone.unwrap_or_else(|error| format!("{FAILED}{error}")),
                    });
                }
                return Err(UpgradeExecutionFailure {
                    target,
                    stage,
                    reason: include_deferred_failures(reason, &deferred),
                    report,
                });
            }
            Err(reason) if stage == KEEP_APP_STAGE => {
                // Everything else is finished by now and stays. The next
                // upgrade tries the download again.
                report.evidence.push(UpgradeEvidence {
                    target,
                    stage,
                    detail: format!("{FAILED}{reason}"),
                });
            }
            Err(reason) if matches!(stage, MESSAGE_BUS_STAGE | LOCAL_MCP_STAGE) => {
                // These steps undo their own changes. Keep completed
                // placements and run the remaining stages.
                report.evidence.push(UpgradeEvidence {
                    target,
                    stage,
                    detail: format!("failed: {reason}"),
                });
                let retry = if stage == LOCAL_MCP_STAGE {
                    "ck setup plexus"
                } else {
                    "ck setup"
                };
                deferred.push((target, stage, format!("{reason}; run {retry} to retry")));
            }
            Err(reason) => {
                let (reason, aborted) = if matches!(
                    stage,
                    "download-and-verify"
                        | "rollback-copy"
                        | "module-stop"
                        | "destination-replacement"
                        | "warm-execution"
                        | "plexus-catalog"
                        | "registration-channel-entry"
                        | "desktop-repair"
                ) {
                    abort_before_activation(backend, reason)
                } else {
                    (reason, false)
                };
                if !aborted
                    && (replaced.contains(&target) || backend.failure_rollback_target().is_some())
                {
                    let rollback = backend.failure_rollback_target().unwrap_or(target);
                    offer_rollback(backend, &mut report, rollback);
                }
                return Err(UpgradeExecutionFailure {
                    target,
                    stage,
                    reason: include_deferred_failures(reason, &deferred),
                    report,
                });
            }
        }
    }
    if deferred.is_empty() {
        return Ok(report);
    }
    let (target, stage, reason) = deferred.remove(0);
    Err(UpgradeExecutionFailure {
        target,
        stage,
        reason: include_deferred_failures(reason, &deferred),
        report,
    })
}

fn include_deferred_failures(
    reason: String,
    deferred: &[(UpgradeTarget, &'static str, String)],
) -> String {
    deferred
        .iter()
        .fold(reason, |reason, (target, stage, failure)| {
            format!("{reason}; {target} {stage} failed: {failure}")
        })
}

fn abort_before_activation(
    backend: &mut impl UpgradeExecutionBackend,
    reason: String,
) -> (String, bool) {
    match backend.abort_before_activation() {
        Ok(aborted) => (reason, aborted),
        Err(error) => (format!("{reason}; install recovery stopped: {error}"), true),
    }
}

pub(super) fn unpaired_nats_upgrade(plan: &UpgradePlan) -> Option<UpgradeTarget> {
    let pair = plan.operations.iter().find_map(|op| match op {
        UpgradeOperation::ReplaceDestination { target }
            if matches!(target.binary, "ck-nats-server" | "ck-nats-engine") =>
        {
            Some(*target)
        }
        _ => None,
    })?;
    let daemon = plan
        .operations
        .iter()
        .any(|op| matches!(op, UpgradeOperation::PostVerify { target } if target.is_daemon()));
    (!daemon).then_some(pair)
}

fn offer_rollback<B: UpgradeExecutionBackend>(
    backend: &mut B,
    report: &mut UpgradeExecutionReport,
    target: UpgradeTarget,
) {
    if let Some(reason) = backend.rollback_refusal() {
        let detail = match backend.leave_unconfirmed(target) {
            Ok(()) => format!("not offered: {reason}"),
            Err(error) => format!("could not seal unconfirmed replacement: {error}"),
        };
        report.evidence.push(UpgradeEvidence {
            target,
            stage: "rollback-offer",
            detail,
        });
        return;
    }
    let decision = backend.pause_rollback_prompt().and_then(|()| {
        let decision = backend.rollback_decision(target);
        backend.resume_rollback_prompt(decision)?;
        Ok(decision)
    });
    let decision = match decision {
        Ok(decision) => decision,
        Err(detail) => {
            report.evidence.push(UpgradeEvidence {
                target,
                stage: "rollback-offer",
                detail,
            });
            return;
        }
    };
    match decision {
        RollbackDecision::Accepted => match backend.rollback(target) {
            Ok(detail) => report.evidence.push(UpgradeEvidence {
                target,
                stage: "rollback",
                detail,
            }),
            Err(reason) => report.evidence.push(UpgradeEvidence {
                target,
                stage: "rollback",
                detail: format!("failed: {reason}"),
            }),
        },
        RollbackDecision::Declined => {
            let detail = match backend.leave_unconfirmed(target) {
                Ok(()) => "offered; declined; replacement remains in place".into(),
                Err(error) => format!("could not seal unconfirmed replacement: {error}"),
            };
            report.evidence.push(UpgradeEvidence {
                target,
                stage: "rollback-offer",
                detail,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::{
        components::upgrade_roster,
        model::{Component, UpgradeObserved},
        planner::plan_upgrade,
    };

    fn upgrade_target(binary: &str) -> UpgradeTarget {
        upgrade_roster(Component::ALL)
            .into_iter()
            .find(|target| target.label() == binary)
            .unwrap_or_else(|| panic!("missing upgrade target {binary}"))
    }

    #[derive(Default)]
    struct RecordingBackend {
        calls: Vec<&'static str>,
        fail_warm: bool,
        fail_activation: bool,
        fail_service_restart: bool,
        fail_verify: bool,
        fail_bus: bool,
        app_refusal: Option<&'static str>,
        rollback: bool,
        maintenance_changes: bool,
        bus_changes: bool,
        open_transaction_target: Option<UpgradeTarget>,
        aborts: usize,
        rollback_offers: Vec<UpgradeTarget>,
    }

    #[test]
    fn message_plane_execution_summary_uses_actual_changes_not_planned_steps() {
        let observed =
            UpgradeObserved::for_roster(upgrade_roster([Component::Core, Component::Claustrum]));
        let plan = plan_upgrade(&observed);
        let mut backend = RecordingBackend::default();
        let report = execute_upgrade(&plan, &mut backend).unwrap();
        assert!(report.nothing_changed());
        assert_eq!(report.evidence.len(), 3);
        backend.bus_changes = true;
        let report = execute_upgrade(&plan, &mut backend).unwrap();
        assert!(!report.nothing_changed());
        backend.bus_changes = false;
        backend.maintenance_changes = true;
        let report = execute_upgrade(&plan, &mut backend).unwrap();
        assert!(!report.nothing_changed());
    }

    #[test]
    fn upgrade_plans_bus_after_grants_and_restarts_ckbus_after_daemon_when_supervised() {
        use super::super::model::UpgradeState;

        let daemon = upgrade_target("ck-subc");
        let auth = upgrade_target("ck-auth");
        let bus = upgrade_target("ck-bus");
        let ck = upgrade_target("ck");
        let mut observed =
            UpgradeObserved::for_roster(upgrade_roster([Component::Core, Component::Claustrum]));
        let maintenance = [
            UpgradeOperation::GrantMessageKeys { target: auth },
            UpgradeOperation::ConfigureMessageBus { target: bus },
        ];
        let plan = plan_upgrade(&observed);
        assert!(plan.operations.windows(2).any(|ops| ops == maintenance));

        for target in [daemon, bus, ck] {
            observed.targets.insert(
                target.label().into(),
                UpgradeState::UpdateAvailable {
                    from: String::new(),
                    to: "2.0.0".into(),
                    reason: None,
                },
            );
        }
        for supervised in [false, true] {
            if supervised {
                observed.supervised_modules.insert("ckbus".into());
            }
            let plan = plan_upgrade(&observed);
            assert!(plan.is_authorized(), "{plan:?}");
            let position = |operation| plan.operations.iter().position(|op| *op == operation);
            let daemon = position(UpgradeOperation::PostVerify { target: daemon }).unwrap();
            let placement = position(UpgradeOperation::ReplaceDestination { target: bus }).unwrap();
            let restart = position(UpgradeOperation::InitiateModuleRestart { target: bus });
            let verified = position(UpgradeOperation::PostVerify { target: bus }).unwrap();
            let grants = position(maintenance[0].clone()).unwrap();
            let configure = position(maintenance[1].clone()).unwrap();
            let self_update = position(UpgradeOperation::DownloadAndVerify { target: ck }).unwrap();
            assert!(daemon < placement && placement < verified && verified < grants);
            assert_eq!(configure, grants + 1);
            assert!(configure < self_update);
            assert_eq!(bus.module_id(), Some("ckbus"));
            assert_eq!(restart.is_some(), supervised);
            if let Some(restart) = restart {
                assert!(placement < restart && restart < verified);
            }
        }
    }

    #[test]
    fn upgrade_reports_a_failed_local_mcp_step_after_finishing_the_rest() {
        let adapter = upgrade_target("ck-mcp-stdio-adapter");
        let bus = upgrade_target("ck-bus");
        let ck = upgrade_target("ck");
        let plan = UpgradePlan {
            operations: vec![
                UpgradeOperation::InstallLocalMcp { target: adapter },
                UpgradeOperation::ConfigureMessageBus { target: bus },
                UpgradeOperation::ReplaceDestination { target: ck },
                UpgradeOperation::PostVerify { target: ck },
            ],
            outcomes: vec![],
        };
        // The recording backend has no local MCP step, so that step fails.
        let mut backend = RecordingBackend {
            fail_bus: true,
            ..Default::default()
        };
        let failure = execute_upgrade(&plan, &mut backend).unwrap_err();
        assert_eq!((failure.target, failure.stage), (adapter, LOCAL_MCP_STAGE));
        assert!(
            failure
                .reason
                .contains("run ck setup plexus to retry; ck-bus message bus failed"),
            "{failure}"
        );
        assert!(failure
            .report
            .evidence
            .iter()
            .any(|evidence| { evidence.target == ck && evidence.stage == "post-verification" }));
        assert!(backend.rollback_offers.is_empty());
    }

    #[test]
    fn a_part_counts_as_replaced_only_after_its_new_version_passed() {
        let apps = upgrade_target("ck-thalamus-harness");
        let ck = upgrade_target("ck");
        let replace = |target| {
            vec![
                UpgradeOperation::ReplaceDestination { target },
                UpgradeOperation::PostVerify { target },
            ]
        };
        let replaced = |operations: Vec<UpgradeOperation>, fail_verify| {
            let mut backend = RecordingBackend {
                fail_verify,
                ..Default::default()
            };
            let plan = UpgradePlan {
                operations,
                outcomes: vec![],
            };
            execute_upgrade(&plan, &mut backend)
                .unwrap_or_else(|failure| failure.report)
                .replaced(Component::Thalamus)
        };
        assert!(replaced(replace(apps), false));
        assert!(!replaced(replace(ck), false));
        assert!(!replaced(replace(apps), true));
        // A check alone, as after a change of its settings.
        assert!(!replaced(replace(apps).split_off(1), false));
    }

    /// The recording backend can't keep an app, so that step fails. The upgrade
    /// of the other part still counts as done.
    #[test]
    fn upgrade_of_the_other_parts_succeeds_when_the_app_download_fails() {
        let app = upgrade_target("alfonso-desktop");
        let ck = upgrade_target("ck");
        let mut operations = vec![
            UpgradeOperation::ReplaceDestination { target: ck },
            UpgradeOperation::PostVerify { target: ck },
            UpgradeOperation::KeepApp { target: app },
        ];
        let run = |operations: Vec<UpgradeOperation>| {
            let mut backend = RecordingBackend::default();
            let plan = UpgradePlan {
                operations,
                outcomes: vec![],
            };
            let report = execute_upgrade(&plan, &mut backend).unwrap();
            assert!(backend.rollback_offers.is_empty() && backend.aborts == 0);
            assert!(report.app_failure().unwrap().contains("not implemented"));
            report
        };
        assert!(!run(operations.clone()).nothing_changed());
        assert!(run(operations.split_off(2)).nothing_changed());
    }

    /// An app that needs a newer system is no failure and no change.
    #[test]
    fn upgrade_reports_an_app_that_needs_a_newer_system() {
        let mut backend = RecordingBackend {
            app_refusal: Some("Alfonso needs a newer Linux than this one."),
            ..Default::default()
        };
        let plan = UpgradePlan {
            operations: vec![UpgradeOperation::KeepApp {
                target: upgrade_target("alfonso-desktop"),
            }],
            outcomes: vec![],
        };
        let report = execute_upgrade(&plan, &mut backend).unwrap();
        assert_eq!(
            report.app_needs_newer_system(),
            Some("Alfonso needs a newer Linux than this one.")
        );
        assert_eq!(report.app_failure(), None);
        assert!(report.nothing_changed());
    }

    #[test]
    fn upgrade_defers_message_bus_failure_without_rollback_and_reports_later_failure_too() {
        let bus = upgrade_target("ck-bus");
        let ck = upgrade_target("ck");
        let plan = UpgradePlan {
            operations: vec![
                UpgradeOperation::ConfigureMessageBus { target: bus },
                UpgradeOperation::DownloadAndVerify { target: ck },
                UpgradeOperation::CreateRollbackCopy { target: ck },
                UpgradeOperation::ReplaceDestination { target: ck },
                UpgradeOperation::PostVerify { target: ck },
            ],
            outcomes: vec![],
        };
        for fail_verify in [false, true] {
            let mut backend = RecordingBackend {
                fail_bus: true,
                fail_verify,
                // Even if the backend reports an open upgrade transaction,
                // the bus failure must not offer to undo it.
                open_transaction_target: Some(bus),
                ..Default::default()
            };
            let failure = execute_upgrade(&plan, &mut backend).unwrap_err();
            assert_eq!(
                backend.calls,
                if fail_verify {
                    vec!["bus", "download", "copy", "replace", "verify"]
                } else {
                    vec!["bus", "download", "copy", "replace", "verify", "completed"]
                }
            );
            assert_eq!(backend.aborts, 0);
            assert_eq!(
                backend.rollback_offers,
                if fail_verify { vec![ck] } else { vec![] }
            );
            assert_eq!(failure.target, if fail_verify { ck } else { bus });
            assert_eq!(
                failure.stage,
                if fail_verify {
                    "post-verification"
                } else {
                    "message bus"
                }
            );
            let rendered = failure.to_string();
            assert!(rendered.contains("ck-bus message bus failed: ck-bus install-plan failed: invalid JSON; run ck setup to retry"), "{rendered}");
            assert_eq!(
                rendered.contains("new process has stale version"),
                fail_verify
            );
            assert_eq!(
                failure.report.evidence[0],
                UpgradeEvidence {
                    target: bus,
                    stage: "message bus",
                    detail: "failed: ck-bus install-plan failed: invalid JSON".into(),
                }
            );
        }
    }

    #[test]
    fn nats_partial_upgrade_refuses_before_any_backend_write() {
        let target = upgrade_target("ck-nats-engine");
        let plan = UpgradePlan {
            operations: vec![
                UpgradeOperation::DownloadAndVerify { target },
                UpgradeOperation::ReplaceDestination { target },
            ],
            outcomes: vec![],
        };
        let mut backend = RecordingBackend::default();
        let error = execute_upgrade(&plan, &mut backend).unwrap_err();
        assert!(
            error.reason.contains("upgrade CortexKit together"),
            "{error}"
        );
        assert!(backend.calls.is_empty(), "{:?}", backend.calls);
    }

    impl UpgradeExecutionBackend for RecordingBackend {
        fn abort_before_activation(&mut self) -> Result<bool, String> {
            self.aborts += 1;
            Ok(false)
        }
        fn failure_rollback_target(&self) -> Option<UpgradeTarget> {
            self.open_transaction_target
        }
        fn keep_app(&mut self, _target: UpgradeTarget) -> Result<(bool, String), String> {
            self.app_refusal
                .map(|sentence| (false, sentence.into()))
                .ok_or_else(|| "keeping an app is not implemented by this backend".into())
        }
        fn configure_message_hub(
            &mut self,
            _target: UpgradeTarget,
        ) -> Result<(bool, String), String> {
            Ok((self.maintenance_changes, "message hub entry checked".into()))
        }
        fn grant_message_keys(&mut self, _target: UpgradeTarget) -> Result<(bool, String), String> {
            Ok((self.maintenance_changes, "all grants checked".into()))
        }
        fn configure_message_bus(
            &mut self,
            _target: UpgradeTarget,
        ) -> Result<(bool, String), String> {
            self.calls.push("bus");
            if self.fail_bus {
                Err("ck-bus install-plan failed: invalid JSON".into())
            } else {
                Ok((self.bus_changes, "message bus checked".into()))
            }
        }
        fn download_and_verify(&mut self, _target: UpgradeTarget) -> Result<String, String> {
            self.calls.push("download");
            self.open_transaction_target = None;
            Ok("sha256 verified".to_string())
        }
        fn create_rollback_copy(&mut self, _target: UpgradeTarget) -> Result<String, String> {
            self.calls.push("copy");
            Ok("prior inode=1".to_string())
        }
        fn replace_destination(&mut self, _target: UpgradeTarget) -> Result<String, String> {
            self.calls.push("replace");
            Ok("destination replaced".to_string())
        }
        fn warm_execute(&mut self, _target: UpgradeTarget) -> Result<String, String> {
            self.calls.push("warm");
            if self.fail_warm {
                Err("candidate exited 1".to_string())
            } else {
                Ok("destination inode executed".to_string())
            }
        }
        fn initiate_module_restart(&mut self, _target: UpgradeTarget) -> Result<String, String> {
            self.calls.push("initiate");
            if self.fail_activation {
                Err("restart acknowledgement was not received".to_string())
            } else {
                Ok("acknowledged".to_string())
            }
        }
        fn poll_module_restart_completion(
            &mut self,
            _target: UpgradeTarget,
            completion_timeout: Duration,
            _say: &mut dyn FnMut(ck_ui::upgrade::StageStatus),
        ) -> Result<String, String> {
            // The completion budget must exceed the drain: a restart is the
            // drain plus the module's own startup.
            assert_eq!(completion_timeout, RESTART_COMPLETION_TIMEOUT);
            assert!(completion_timeout > DRAIN_TIMEOUT);
            self.calls.push("poll");
            Ok("healthy".to_string())
        }
        fn restart_daemon_via_service_manager(
            &mut self,
            drain_timeout: Duration,
        ) -> Result<String, String> {
            assert_eq!(drain_timeout, DRAIN_TIMEOUT);
            self.calls.push("service-restart");
            if self.fail_service_restart {
                Err("fixture manager refused to start the daemon".into())
            } else {
                Ok("requested".into())
            }
        }
        fn poll_daemon_service_ready(
            &mut self,
            completion_timeout: Duration,
        ) -> Result<String, String> {
            assert_eq!(completion_timeout, RESTART_COMPLETION_TIMEOUT);
            self.calls.push("service-poll");
            Ok("healthy".to_string())
        }
        fn post_verify(&mut self, _target: UpgradeTarget) -> Result<String, String> {
            self.calls.push("verify");
            if self.fail_verify {
                Err("new process has stale version".to_string())
            } else {
                Ok("pid=2 inode=2 health=healthy version=2.0.0".to_string())
            }
        }
        fn completed(&mut self, _target: UpgradeTarget) {
            self.calls.push("completed");
        }
        fn rollback_decision(&mut self, target: UpgradeTarget) -> RollbackDecision {
            self.rollback_offers.push(target);
            if self.rollback {
                RollbackDecision::Accepted
            } else {
                RollbackDecision::Declined
            }
        }
        fn rollback(&mut self, _target: UpgradeTarget) -> Result<String, String> {
            self.calls.push("rollback");
            Ok("restored prior inode=1".to_string())
        }
    }

    fn update_plan() -> UpgradePlan {
        let mut observed =
            UpgradeObserved::for_roster(upgrade_roster([Component::Core, Component::Aft]));
        observed.supervised_modules.insert("subc-mcp".to_string());
        observed.supervised_modules.insert("aft".to_string());
        for target in observed.roster.clone() {
            observed.targets.insert(
                target.label().to_string(),
                super::super::model::UpgradeState::UpdateAvailable {
                    from: "1.0.0".to_string(),
                    to: "2.0.0".to_string(),
                    reason: None,
                },
            );
        }
        plan_upgrade(&observed)
    }

    #[test]
    fn failure_after_replacement_offers_rollback() {
        let mut backend = RecordingBackend {
            fail_warm: true,
            rollback: true,
            ..Default::default()
        };
        let failure = execute_upgrade(&update_plan(), &mut backend).expect_err("warm failure");
        assert_eq!(failure.stage, "warm-execution");
        assert!(
            backend.calls.contains(&"rollback"),
            "warm failure after replacement must offer rollback"
        );
        assert!(failure
            .report
            .evidence
            .iter()
            .any(|item| item.stage == "rollback"));
    }

    #[test]
    fn a_failed_warm_execution_does_not_claim_restart_or_verification_success() {
        let mut backend = RecordingBackend {
            fail_warm: true,
            ..Default::default()
        };
        let failure = execute_upgrade(&update_plan(), &mut backend).expect_err("warm failure");
        // Companions are placed before restarting the daemon; a failed companion
        // probe stops the ladder before any process is restarted.
        assert_eq!(failure.target, upgrade_target("ck-nats-engine"));
        assert_eq!(backend.calls, ["download", "copy", "replace", "warm"]);
        assert!(failure
            .report
            .evidence
            .iter()
            .all(|item| item.stage != "restart-initiation"));
    }

    #[test]
    fn upgrade_restart_failure_keeps_the_service_manager_reason() {
        let mut backend = RecordingBackend {
            fail_service_restart: true,
            ..Default::default()
        };
        let failure = execute_upgrade(&update_plan(), &mut backend).unwrap_err();
        assert!(failure.to_string().contains("ck-subc service-manager-restart failed: fixture manager refused to start the daemon"), "{failure}");
        assert!(!backend.calls.contains(&"service-poll"));
    }

    #[test]
    fn failed_restart_activation_does_not_claim_completion_or_verification() {
        let mut backend = RecordingBackend {
            fail_activation: true,
            ..Default::default()
        };
        let failure =
            execute_upgrade(&update_plan(), &mut backend).expect_err("activation failure");
        // The daemon rung (service restart, poll, verify) completes ahead of
        // the first module rung, whose activation is what fails here; the
        // calls that must be absent are that module's own poll and verify.
        assert_eq!(failure.stage, "restart-initiation");
        assert_eq!(failure.target, upgrade_target("ck-subc-mcp"));
        let daemon_verified = backend
            .calls
            .iter()
            .position(|call| *call == "verify")
            .expect("daemon rung verified before the module rung");
        let module_activation = backend
            .calls
            .iter()
            .rposition(|call| *call == "initiate")
            .expect("module activation attempted");
        assert!(daemon_verified < module_activation);
        assert!(!backend.calls[module_activation..].contains(&"poll"));
        assert!(!backend.calls[module_activation..].contains(&"verify"));
        assert!(!backend.calls[module_activation..].contains(&"completed"));
    }

    #[test]
    fn a_successful_target_is_announced_after_post_verification() {
        let ck = upgrade_target("ck");
        let mut observed = UpgradeObserved::for_roster(vec![ck]);
        observed.targets.insert(
            ck.label().to_string(),
            super::super::model::UpgradeState::UpdateAvailable {
                from: "1.0.0".to_string(),
                to: "2.0.0".to_string(),
                reason: None,
            },
        );
        let mut backend = RecordingBackend::default();

        execute_upgrade(&plan_upgrade(&observed), &mut backend).unwrap();

        assert_eq!(
            backend.calls,
            ["download", "copy", "replace", "warm", "verify", "completed"]
        );
    }

    #[test]
    fn accepted_rollback_reports_the_restored_prior_inode() {
        let ck = upgrade_target("ck");
        let mut observed = UpgradeObserved::for_roster(vec![ck]);
        observed.targets.insert(
            ck.label().to_string(),
            super::super::model::UpgradeState::UpdateAvailable {
                from: "1.0.0".to_string(),
                to: "2.0.0".to_string(),
                reason: None,
            },
        );
        let mut backend = RecordingBackend {
            fail_verify: true,
            rollback: true,
            ..Default::default()
        };
        let failure =
            execute_upgrade(&plan_upgrade(&observed), &mut backend).expect_err("verify failure");
        assert!(failure
            .report
            .evidence
            .iter()
            .any(|item| item.stage == "rollback" && item.detail.contains("prior inode=1")));
    }

    #[test]
    fn roster_lacking_subc_mcp_and_having_aft_plans_no_subc_mcp_restart_and_executes_to_completion()
    {
        let subc_mcp = upgrade_target("ck-subc-mcp");
        let aft = upgrade_target("ck-aft");
        let mut observed = UpgradeObserved::for_roster(vec![subc_mcp, aft]);
        observed.supervised_modules.insert("aft".to_string());
        for target in [subc_mcp, aft] {
            observed.targets.insert(
                target.label().to_string(),
                super::super::model::UpgradeState::UpdateAvailable {
                    from: "1.0.0".to_string(),
                    to: "2.0.0".to_string(),
                    reason: None,
                },
            );
        }
        let plan = plan_upgrade(&observed);

        assert!(!plan.operations.iter().any(|operation| matches!(
            operation,
            UpgradeOperation::InitiateModuleRestart { target }
                | UpgradeOperation::PollModuleRestartCompletion { target }
                if *target == subc_mcp
        )));
        assert!(plan.operations.iter().any(|operation| matches!(
            operation,
            UpgradeOperation::InitiateModuleRestart { target } if *target == aft
        )));
        assert!(plan.operations.iter().any(|operation| matches!(
            operation,
            UpgradeOperation::PollModuleRestartCompletion { target } if *target == aft
        )));

        let mut backend = RecordingBackend::default();
        let report = execute_upgrade(&plan, &mut backend).expect("executes to completion");
        assert_eq!(
            backend.calls,
            [
                "download",
                "copy",
                "replace",
                "warm",
                "verify",
                "completed",
                "download",
                "copy",
                "replace",
                "warm",
                "initiate",
                "poll",
                "verify",
                "completed"
            ]
        );
        assert!(report
            .evidence
            .iter()
            .any(|e| e.target == subc_mcp && e.stage == "post-verification"));
        assert!(report
            .evidence
            .iter()
            .any(|e| e.target == aft && e.stage == "restart-completion"));
    }

    #[test]
    fn roster_having_both_subc_mcp_and_aft_plans_both_restart_pairs() {
        let subc_mcp = upgrade_target("ck-subc-mcp");
        let aft = upgrade_target("ck-aft");
        let mut observed = UpgradeObserved::for_roster(vec![subc_mcp, aft]);
        observed.supervised_modules.insert("subc-mcp".to_string());
        observed.supervised_modules.insert("aft".to_string());
        for target in [subc_mcp, aft] {
            observed.targets.insert(
                target.label().to_string(),
                super::super::model::UpgradeState::UpdateAvailable {
                    from: "1.0.0".to_string(),
                    to: "2.0.0".to_string(),
                    reason: None,
                },
            );
        }
        let plan = plan_upgrade(&observed);

        for target in [subc_mcp, aft] {
            assert!(plan.operations.iter().any(|operation| matches!(
                operation,
                UpgradeOperation::InitiateModuleRestart { target: candidate }
                    if *candidate == target
            )));
            assert!(plan.operations.iter().any(|operation| matches!(
                operation,
                UpgradeOperation::PollModuleRestartCompletion { target: candidate }
                    if *candidate == target
            )));
        }
    }
}
