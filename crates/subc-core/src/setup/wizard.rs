//! The terminal app's update wizard, run by the setup engine.
//!
//! [`SetupUpgradeService`] implements ck-ui's upgrade service with the same
//! steps `ck upgrade` takes: it discovers what `ck setup` installed, refuses
//! with the same words when ownership is incomplete or the plan is refused,
//! plans with the signed release index, and runs the plan through the
//! engine. A wrapping backend reports each stage's start and result to the
//! wizard as it happens.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use ck_ui::upgrade::{
    PlanRow, RollbackChoice, RollbackQuestion, StageEvent, StageRef, StageStatus, UpgradeCheck,
    UpgradeEvent, UpgradeOutcome, UpgradeService,
};

use super::model::{UpgradeObserved, UpgradeOperation, UpgradeState, UpgradeTarget};
use super::planner::UpgradePlan;
use super::upgrade::{ManagedUpgradeTarget, SystemUpgradeBackend, UpgradeOutput};
use super::upgrade_executor::{RollbackDecision, UpgradeExecutionBackend};
use super::PlanOutcome;

/// What the wizard needs from the daemon `ck` talks to, answered the way
/// `ck upgrade` answers it.
pub trait UpgradeDaemon: Send + Sync + 'static {
    /// The connection file post-activation checks read.
    fn connection_path(&self) -> Option<PathBuf>;
    /// The ids of the modules the daemon supervises, or why it couldn't be
    /// asked. A module the daemon supervises is restarted onto its new
    /// binary; the plan refuses a module upgrade while the daemon is
    /// unreachable.
    fn supervised_modules(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<BTreeSet<String>, String>> + Send + '_>>;
    /// Running modules' registered manifests, independently of supervision.
    fn catalog(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<subc_control::CatalogEntry>, String>> + Send + '_>>
    {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// The connection that can replace the running service while it runs.
    fn in_place(&self) -> Option<Box<dyn super::in_place::InPlaceService>> {
        None
    }
}

/// The setup engine behind Settings → Updates.
pub struct SetupUpgradeService {
    executable: PathBuf,
    daemon: Box<dyn UpgradeDaemon>,
    /// The runtime the release index check and the roster request run on.
    /// The wizard calls this service from a blocking thread.
    runtime: tokio::runtime::Handle,
}

/// A plan ready to run: everything the engine's backend is set up from.
struct Ready {
    plan: UpgradePlan,
    observed: UpgradeObserved,
    discovered: Vec<ManagedUpgradeTarget>,
    index: super::release_index::SignedIndex,
    preview: Option<super::upgrade_preview::UpgradePreview>,
}

#[derive(Default)]
struct CheckDetails {
    raw: Vec<String>,
    refusal_body: Option<String>,
    /// See [`UpgradeObserved::app_needs_newer_system`].
    app_needs_newer_system: Option<String>,
}

#[derive(Debug)]
struct CheckError {
    detail: String,
    body: Cow<'static, str>,
}

impl CheckError {
    fn installation(detail: String) -> Self {
        Self {
            detail,
            body: "Couldn't read the installation records. Run ck setup to check the installation."
                .into(),
        }
    }

    fn index(error: super::UpdateCheckError) -> Self {
        use super::UpdateCheckError;
        let detail = error.to_string();
        let proxy = super::proxy::explained(&detail)
            .filter(|_| matches!(error, UpdateCheckError::IndexUnreachable { .. }));
        let body = match &error {
            UpdateCheckError::IndexUnreachable { .. } => {
                "Couldn't reach the update source. Check your connection and try again."
            }
            UpdateCheckError::IndexStale { .. } => {
                "The list of available updates is out of date. Try again later."
            }
            UpdateCheckError::ExpiredTarget { .. } => {
                "The update check took too long. Try again later."
            }
            UpdateCheckError::Source { .. } => {
                "Couldn't read the list of available updates. Try again later."
            }
            UpdateCheckError::CacheWrite(_) => {
                "Couldn't save the update check. Nothing was changed."
            }
        };
        Self {
            detail,
            body: match proxy {
                Some(proxy) => format!("Couldn't reach the update source. {proxy}").into(),
                None => body.into(),
            },
        }
    }
}

impl SetupUpgradeService {
    /// `executable` is the running `ck`, which the plan replaces last.
    pub fn new(
        executable: impl Into<PathBuf>,
        daemon: Box<dyn UpgradeDaemon>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            executable: executable.into(),
            daemon,
            runtime,
        }
    }

    /// Plans as `ck upgrade` does before it changes anything. Returns what
    /// the wizard shows, and the plan to run when there is one. Nothing is
    /// written: the engine's backend, which tightens permissions and sweeps
    /// old images when it starts, is set up only by [`Self::run`].
    async fn plan(
        &self,
        details: &mut CheckDetails,
        decision: Option<super::protected::Decision>,
    ) -> Result<(UpgradeCheck, Option<Ready>), CheckError> {
        if let Some(old) = super::macos_too_old() {
            details.refusal_body = Some(old.for_update());
            return Ok((refused(old.for_update()), None));
        }
        let catalog = self.daemon.catalog().await.unwrap_or_else(|error| {
            details.raw.push(format!("Module catalog: {error}"));
            Vec::new()
        });
        let discovered = super::upgrade::discover_current_upgrade_targets_with_catalog(
            &self.executable,
            &catalog,
            &mut details.raw,
        )
        .map_err(CheckError::installation)?;
        let ownership = super::upgrade_ownership_outcomes(&self.executable, &discovered)
            .map_err(CheckError::installation)?;
        if let Some(refusal) = super::text::upgrade_ownership_refusal(&ownership) {
            details.refusal_body = Some(refusal.clone());
            return Ok((refused(refusal), None));
        }
        let roster: Vec<UpgradeTarget> = discovered.iter().map(|item| item.target).collect();
        let manifest = super::upgrade::current_manifest().map_err(CheckError::installation)?;
        let decision = match decision {
            Some(decision) => decision,
            None => {
                let root = manifest.parent().ok_or_else(|| {
                    CheckError::installation("installer manifest has no parent".into())
                })?;
                super::protected::current(root).map_err(CheckError::installation)?
            }
        };
        self.plan_at(
            &manifest,
            discovered,
            async move {
                let cache = super::UpdateCache::from_environment();
                let source =
                    super::IndexReleaseSource::from_environment(super::TARGET_CHECK_BUDGET);
                let metadata = match super::check_update_metadata(&cache, &source, &roster).await {
                    Ok(metadata) => metadata,
                    Err(error @ super::UpdateCheckError::IndexUnreachable { .. }) => {
                        let mut failure = CheckError::index(error);
                        failure.detail = format!(
                            "{}\n{}",
                            super::not_checked_from_cache(&cache).render(),
                            failure.detail
                        );
                        return Err(failure);
                    }
                    Err(error) => return Err(CheckError::index(error)),
                };
                let index = source.cloned_index().map_err(|error| CheckError {
                    detail: error.to_string(),
                    body: "Couldn't verify the list of available updates. Try again later.".into(),
                })?;
                Ok((metadata, index))
            },
            details,
            decision.person_stopped(),
        )
        .await
    }

    async fn plan_at(
        &self,
        manifest: &std::path::Path,
        discovered: Vec<ManagedUpgradeTarget>,
        updates: impl Future<
            Output = Result<
                (
                    super::update_cache::UpdateMetadata,
                    super::release_index::SignedIndex,
                ),
                CheckError,
            >,
        >,
        details: &mut CheckDetails,
        person_stopped: bool,
    ) -> Result<(UpgradeCheck, Option<Ready>), CheckError> {
        if let Some(refusal) = super::upgrade::unresumed_activation_refusal(manifest)
            .map_err(CheckError::installation)?
        {
            details.refusal_body = Some(refusal.clone());
            return Ok((refused(refusal), None));
        }
        let (metadata, index) = updates.await?;
        let modules = if person_stopped {
            Ok(BTreeSet::new())
        } else {
            self.daemon.supervised_modules().await
        };
        let observed =
            super::observed_upgrade_targets(&metadata, &discovered, modules, Some(&index));
        let plan = super::plan_upgrade(&observed);
        let refusal = super::text::upgrade_plan_refusal(&plan);
        if refusal.is_some() {
            details.refusal_body = Some(plan_refusal_body(&plan).into());
        }
        details.app_needs_newer_system = observed.app_needs_newer_system.clone();
        let waiting = if refusal.is_none() {
            super::needs_approval::waiting_parts(&plan, &observed, &discovered, &index)
        } else {
            Vec::new()
        };
        let mut rows = plan_rows(&discovered, &observed, &plan);
        let waits = |row: &PlanRow| {
            let mut targets = waiting.iter().flat_map(|part| &part.targets);
            targets.any(|target| row.component == row_name(*target))
        };
        for row in rows.iter_mut().filter(|row| waits(row)) {
            row.what = "not updated · needs an approval first".into();
            row.replaces = false;
        }
        let check = UpgradeCheck {
            rows,
            refusal,
            stages: plan_stages(&plan),
        };
        let ready = (check.refusal.is_none()
            && plan.operations.iter().any(UpgradeOperation::mutates))
        .then(|| Ready {
            preview: super::upgrade_preview::UpgradePreview::new(
                &plan,
                &observed,
                &discovered,
                &metadata,
                &index,
            )
            .map(|preview| preview.with_needs_approval(waiting))
            .ok(),
            plan,
            observed,
            discovered,
            index,
        });
        Ok((check, ready))
    }
}

fn plan_refusal_body(plan: &UpgradePlan) -> &'static str {
    match plan
        .outcomes
        .iter()
        .find(|outcome| outcome.blocks_execution())
    {
        Some(PlanOutcome::UnsupportedPlatform { .. }) => {
            "Updates aren't available for this system. Nothing was changed."
        }
        Some(PlanOutcome::ReleaseIncomplete { .. }) => {
            "An update hasn't been published for this system yet. Try again later."
        }
        Some(PlanOutcome::ReleaseUnresolvable { .. }) => {
            "Couldn't find a release to install. Try again later."
        }
        _ => "The check couldn't make a safe update plan. Nothing was changed.",
    }
}

fn refused(refusal: String) -> UpgradeCheck {
    UpgradeCheck {
        rows: Vec::new(),
        refusal: Some(refusal),
        stages: Vec::new(),
    }
}

impl UpgradeService for SetupUpgradeService {
    fn check(&self) -> Result<UpgradeCheck, String> {
        self.runtime
            .block_on(self.plan(&mut CheckDetails::default(), None))
            .map(|(check, _)| check)
            .map_err(|error| error.detail)
    }

    fn check_with_diagnostics(&self) -> (Result<UpgradeCheck, String>, Vec<String>) {
        let mut details = CheckDetails::default();
        let result = match self.runtime.block_on(self.plan(&mut details, None)) {
            Ok((mut check, _)) => {
                if let Some(detail) = check.refusal.take() {
                    let body = details.refusal_body.unwrap_or_else(|| {
                        "The check couldn't make a safe update plan. Nothing was changed.".into()
                    });
                    if body != detail {
                        details.raw.push(detail);
                    }
                    check.refusal = Some(body);
                }
                Ok(check)
            }
            Err(error) => {
                details.raw.push(error.detail);
                Err(error.body.into())
            }
        };
        (result, details.raw)
    }

    fn run(
        &self,
        report: &mut dyn FnMut(UpgradeEvent),
        ask: &mut dyn FnMut(RollbackQuestion) -> Option<RollbackChoice>,
    ) -> UpgradeOutcome {
        keep_installer_messages(|| self.run_installer(report, ask))
    }

    fn drain_now(&self, module: &str) -> bool {
        super::owner_control::end_drain_now(self.daemon.connection_path().as_deref(), module)
    }
}

/// What a person reads when only the new version of the app could not be
/// downloaded.
pub fn app_download_failed(reason: &str) -> String {
    if let Some(clock) = super::download_clock::ClockWrong::from_downloader(reason) {
        tracing::debug!(detail = %reason, "Alfonso download failed");
        return clock.sentence();
    }
    format!("Alfonso could not be downloaded, so it stays as it is. The next update tries again. ({reason})")
}

fn keep_installer_messages(run: impl FnOnce() -> UpgradeOutcome) -> UpgradeOutcome {
    let (mut outcome, messages) = super::messages::keep(run);
    outcome.warnings.splice(..0, messages);
    outcome
}

impl SetupUpgradeService {
    /// Run the update and write it down for everybody else who shows updates.
    fn run_installer(
        &self,
        report: &mut dyn FnMut(UpgradeEvent),
        ask: &mut dyn FnMut(RollbackQuestion) -> Option<RollbackChoice>,
    ) -> UpgradeOutcome {
        use super::update_run::{running_sentence, Begin, UpdateRun};
        if let Some(old) = super::macos_too_old() {
            report(UpgradeEvent::Planned(refused(old.for_update())));
            return UpgradeOutcome {
                error: Some(old.for_update()),
                ..UpgradeOutcome::default()
            };
        }
        let begun = super::upgrade::current_install()
            .map(|root| UpdateRun::begin(&root))
            .transpose();
        let run = match begun {
            Ok(Some(Begin::Running(_))) => {
                return UpgradeOutcome {
                    error: Some(running_sentence().into()),
                    ..UpgradeOutcome::default()
                }
            }
            Ok(Some(Begin::Started(run))) => Some(run),
            // The update works without its file.
            Ok(None) | Err(_) => None,
        };
        let outcome = UpdateRun::with_log(run.as_ref(), || {
            self.run_recorded(report, ask, run.as_ref())
        });
        if let Some(run) = run.filter(|run| !run.has_ended()) {
            run.stop_unfinished(outcome.error.as_deref());
        }
        outcome
    }

    fn run_recorded(
        &self,
        report: &mut dyn FnMut(UpgradeEvent),
        ask: &mut dyn FnMut(RollbackQuestion) -> Option<RollbackChoice>,
        run: Option<&super::update_run::UpdateRun>,
    ) -> UpgradeOutcome {
        let stopped = |error: String| UpgradeOutcome {
            error: Some(error),
            ..UpgradeOutcome::default()
        };
        // Apply plans under the install lock; the rollback prompt releases it.
        let hold = match super::upgrade::take_install_hold("ck upgrade (app)") {
            Ok(hold) => hold,
            Err(error) => return stopped(error),
        };
        match self.local_ownership_refusal() {
            Ok(Some(refusal)) => {
                report(UpgradeEvent::Planned(refused(refusal.clone())));
                return stopped(refusal);
            }
            Ok(None) => {}
            Err(error) => return stopped(error),
        }
        let connection = self.daemon.connection_path();
        let (hold, decision, control) = match super::upgrade::authorize_upgrade_under_hold(
            connection.as_deref(),
            hold,
            run.map(super::update_run::UpdateRun::prompt_watcher),
        ) {
            Ok(hold) => hold,
            Err(error) => return stopped(error),
        };
        if let Err(error) = super::upgrade::recover_upgrade(
            &self.executable,
            || self.daemon.connection_path(),
            (decision, control.clone()),
        ) {
            return stopped(error);
        }
        if let Ok(root) = super::upgrade::load_current_inventory_root() {
            match super::upgrade_backup::finish_stopped_halfway(&root) {
                Ok(true) => super::messages::notice(super::update_run::FINISHING_LAST.into()),
                Ok(false) => {}
                Err(error) => return stopped(error),
            }
            super::waiting_app::place_first(&root);
        }
        let mut details = CheckDetails::default();
        let (check, ready) = match self
            .runtime
            .block_on(self.plan(&mut details, Some(decision)))
        {
            Ok(planned) => planned,
            Err(error) => return stopped(error.detail),
        };
        report(UpgradeEvent::Planned(check.clone()));
        if let Some(refusal) = check.refusal {
            return stopped(refusal);
        }
        let Some(ready) = ready else {
            hold.clear_downloads();
            if let Some(run) = run {
                run.up_to_date(details.app_needs_newer_system.as_deref());
            }
            return UpgradeOutcome::default();
        };
        let mut recorder = run.zip(ready.preview.as_ref()).map(|(run, preview)| {
            run.start(Some(&preview.digest), preview.version.as_deref());
            run.plan(preview);
            if let Some(sentence) = &details.app_needs_newer_system {
                run.notice(sentence);
            }
            super::update_run::Recorder::new(run.clone(), &ready.plan, preview)
                .holds_app(details.app_needs_newer_system.is_some())
        });
        let connection = self.daemon.connection_path();
        // This update makes no backup, but it has to know whose data changes.
        let data = super::plan_backup(
            &ready.plan,
            &ready.discovered,
            &ready.index,
            connection.as_deref(),
            false,
        );
        let mut backend = match SystemUpgradeBackend::new(
            &self.executable,
            connection,
            ready.discovered,
            ready.index,
            // The app owns the terminal, so the engine keeps its lines for it
            // from the moment it is built.
            UpgradeOutput::Kept,
        ) {
            Ok(backend) => backend,
            Err(error) => return stopped(error),
        };
        backend.retain_app_hold(hold);
        match data {
            Ok(data) => backend.set_data_changes(&data, false),
            Err(error) => tracing::debug!(%error, "unknown whether the update changes data"),
        }
        backend.set_lifecycle_decision(decision);
        backend.set_module_control(Some(control));
        backend.set_in_place(self.daemon.in_place());
        backend.set_supervised_modules(ready.observed.supervised_modules.clone());
        let mut versions = BTreeMap::new();
        let mut previous = BTreeMap::new();
        for &target in &ready.observed.roster {
            if let Some((from, to, _)) = ready.observed.target_state(target).pending_change() {
                previous.insert(target.label(), from.clone());
                backend.set_planned_from(target, from);
                backend.set_expected_version(target, to.clone());
                versions.insert(target.label(), to);
            }
        }
        if let Err(failure) = backend.check_programs(&ready.plan, &ready.observed) {
            return stopped(failure.to_string());
        }
        if recorder.is_some() {
            backend.note_health_for_the_bus();
        }
        let mut record = |event: UpgradeEvent| {
            if let Some(recorder) = &mut recorder {
                recorder.event(&event);
            }
            report(event);
        };
        let mut reporting = Reporting {
            inner: backend,
            report: &mut record,
            ask: Some(ask),
            daemon: daemon_target(&ready.plan),
            versions,
            previous,
            failure: None,
            installed: Vec::new(),
        };
        let result = super::execute_upgrade(&ready.plan, &mut reporting);
        let Reporting {
            inner: mut backend,
            installed,
            ..
        } = reporting;
        let error = match &result {
            Ok(report) => {
                if decision.person_stopped() && !report.nothing_changed() {
                    super::messages::notice(super::protected::NEXT_START.into());
                }
                backend.finish_index_publication().err()
            }
            Err(error) => Some(error.to_string()),
        };
        backend.finish_menu_upgrade(&ready.plan, &result);
        if let Some(line) = backend.removed_nvidia_part() {
            super::messages::notice(line.into());
        }
        if let Ok(report) = &result {
            if error.is_none() {
                backend.finish_downloads(report);
            }
            let app = report.app_failure().map(app_download_failed);
            let refused = report.app_needs_newer_system().map(str::to_owned);
            let settings = backend.approve_settings_lines();
            let left_out = report.needs_approval().iter();
            let protection =
                (error.is_none() && !decision.person_stopped() && report.app_failure().is_none())
                    .then(|| {
                        super::settings_protection::turn_on_after_update(
                            self.daemon.connection_path().as_deref(),
                        )
                    })
                    .flatten();
            if let Some(run) = run.filter(|_| protection.is_some()) {
                run.turned_protection_on();
            }
            for line in left_out
                .map(|left| left.sentence.clone())
                .chain(app)
                .chain(refused)
                .chain(super::waiting_app::place_after_upgrade())
                .chain(settings)
                .chain(protection)
                .chain(report.advice())
            {
                super::messages::notice(line);
            }
        }
        if let Err(failure) = &result {
            if let Some(off) = failure.report.parts_off() {
                super::messages::notice(off.sentence());
            }
        }
        let outcome = UpgradeOutcome {
            error,
            warnings: backend.take_warnings(),
            installed,
        };
        if let Some(mut recorder) = recorder {
            recorder.finish(&result, &mut backend, None, None);
        }
        outcome
    }

    fn local_ownership_refusal(&self) -> Result<Option<String>, String> {
        let manifest = super::upgrade::current_manifest()?;
        // Recovery can restore missing managed programs, so check ownership
        // early only when there is no unfinished journal to recover.
        if super::upgrade::unresumed_activation_refusal(&manifest)?.is_some() {
            return Ok(None);
        }
        let discovered = super::upgrade::discover_current_upgrade_targets(&self.executable, None)?;
        let ownership = super::upgrade::upgrade_ownership_outcomes(&self.executable, &discovered)?;
        Ok(super::text::upgrade_ownership_refusal(&ownership))
    }
}

/// The daemon target, which the service-manager stages restart without
/// naming it.
fn daemon_target(plan: &UpgradePlan) -> Option<UpgradeTarget> {
    plan.operations
        .iter()
        .find_map(|operation| match operation {
            UpgradeOperation::RestartDaemonViaServiceManager { target } => Some(*target),
            _ => None,
        })
}

/// The stage id the engine records for an operation, as its evidence and
/// failures name it; `None` for the platform check, which is no stage.
pub fn operation_stage(operation: &UpgradeOperation) -> Option<(UpgradeTarget, &'static str)> {
    Some(match operation {
        UpgradeOperation::ConfigureMessageHub { target } => (*target, "message-hub-entry"),
        UpgradeOperation::AddRegistrationChannel { target } => {
            (*target, "registration-channel-entry")
        }
        UpgradeOperation::GrantMessageKeys { target } => (*target, "message-plane-grants"),
        UpgradeOperation::ConfigureMessageBus { target } => {
            (*target, super::upgrade_executor::MESSAGE_BUS_STAGE)
        }
        UpgradeOperation::ObservePlatform => return None,
        UpgradeOperation::RepairDesktop { target } => (*target, "desktop-repair"),
        UpgradeOperation::DownloadAndVerify { target } => (*target, "download-and-verify"),
        UpgradeOperation::CreateRollbackCopy { target } => (*target, "rollback-copy"),
        UpgradeOperation::StopModule { target } => (*target, "module-stop"),
        UpgradeOperation::ReplaceDestination { target } => (*target, "destination-replacement"),
        UpgradeOperation::WarmExecute { target } => (*target, "warm-execution"),
        UpgradeOperation::RefreshPlexusCatalog { target } => (*target, "plexus-catalog"),
        UpgradeOperation::InitiateModuleRestart { target } => (*target, "restart-initiation"),
        UpgradeOperation::StartModule { target } => (*target, "module-start"),
        UpgradeOperation::PollModuleRestartCompletion { target } => (*target, "restart-completion"),
        UpgradeOperation::RestartDaemonViaServiceManager { target } => {
            (*target, "service-manager-restart")
        }
        UpgradeOperation::PollDaemonServiceReady { target } => {
            (*target, "service-manager-completion")
        }
        UpgradeOperation::PostVerify { target } => (*target, "post-verification"),
        UpgradeOperation::InstallLocalMcp { target } => {
            (*target, super::upgrade_executor::LOCAL_MCP_STAGE)
        }
        UpgradeOperation::KeepApp { target } => (*target, super::upgrade_executor::KEEP_APP_STAGE),
    })
}

/// Every stage the plan's operations take, in order.
pub fn plan_stages(plan: &UpgradePlan) -> Vec<StageRef> {
    plan.operations
        .iter()
        .filter_map(operation_stage)
        .map(|(target, stage)| StageRef {
            target: target.label().to_string(),
            stage: stage.to_string(),
        })
        .collect()
}

/// A row per discovered program, with the ones the plan changes in run order.
pub fn plan_rows(
    discovered: &[ManagedUpgradeTarget],
    observed: &UpgradeObserved,
    plan: &UpgradePlan,
) -> Vec<PlanRow> {
    let installs_local_mcp = plan
        .operations
        .iter()
        .any(|operation| matches!(operation, UpgradeOperation::InstallLocalMcp { .. }));
    let mut ordered: Vec<_> = discovered.iter().collect();
    ordered.sort_by_key(|item| plan.work_order(item.target).unwrap_or(usize::MAX));
    ordered
        .into_iter()
        // Programs that aren't installed and that this release can't add have
        // nothing to show.
        .filter(|item| {
            installs_local_mcp || !item.target.is_local_mcp() || !item.installed_version.is_empty()
        })
        .map(|item| {
            let target = item.target;
            let local_mcp = installs_local_mcp && target.is_local_mcp();
            let replaced = local_mcp
                || plan
                    .operations
                    .contains(&UpgradeOperation::ReplaceDestination { target })
                || plan
                    .operations
                    .contains(&UpgradeOperation::RefreshPlexusCatalog { target });
            let kept = plan
                .operations
                .contains(&UpgradeOperation::KeepApp { target });
            let restarted = local_mcp
                || plan
                    .operations
                    .contains(&UpgradeOperation::InitiateModuleRestart { target })
                || plan
                    .operations
                    .contains(&UpgradeOperation::StartModule { target });
            let (installed, new, what) =
                if observed.skipped_for_unknown_version.contains_key(&target) {
                    if item.version_is_unknown() {
                        (
                            "unknown".into(),
                            String::new(),
                            "version unknown, not updated".into(),
                        )
                    } else {
                        (
                            item.installed_version.clone(),
                            String::new(),
                            "not updated with its group".into(),
                        )
                    }
                } else {
                    match observed.target_state(target) {
                        UpgradeState::FirstPlacement { to } => {
                            let what = if replaced {
                                "place".to_string()
                            } else {
                                refusal_for(plan, target).unwrap_or_else(|| "not installed".into())
                            };
                            (String::new(), to, what)
                        }
                        UpgradeState::UpdateAvailable { from, to, .. } => {
                            let what = if kept {
                                "download · installed when it is closed".to_string()
                            } else if !replaced {
                                refusal_for(plan, target)
                                    .unwrap_or_else(|| "not upgraded".to_string())
                            } else if target.is_daemon() {
                                "replace · restarts everything".to_string()
                            } else if let (true, Some(module)) = (restarted, target.module_id()) {
                                format!("replace · restarts {module}")
                            } else {
                                "replace".to_string()
                            };
                            (from, to, what)
                        }
                        _ if item.is_first_placement() => {
                            (String::new(), String::new(), "not installed".to_string())
                        }
                        _ => (
                            item.installed_version.clone(),
                            item.installed_version.clone(),
                            "up to date".to_string(),
                        ),
                    }
                };
            PlanRow {
                component: if item.version_is_unknown() {
                    target
                        .component
                        .display_name()
                        .unwrap_or(target.label())
                        .to_string()
                } else {
                    row_name(target)
                },
                installed,
                new,
                what,
                replaces: replaced || kept,
                daemon: target.is_daemon(),
            }
        })
        .collect()
}

/// The name of a program with a known version in the plan's table.
fn row_name(target: UpgradeTarget) -> String {
    if target.is_daemon() {
        format!("CortexKit ({target})")
    } else {
        target.to_string()
    }
}

/// Why the plan leaves `target` out, when it says so for that target alone.
fn refusal_for(plan: &UpgradePlan, target: UpgradeTarget) -> Option<String> {
    plan.outcomes.iter().find_map(|outcome| match outcome {
        PlanOutcome::TargetRefused { component, reason } if *component == target.component => {
            Some(format!("not upgraded: {reason}"))
        }
        _ => None,
    })
}

/// The engine's backend, reporting each stage's start and result as the
/// engine calls it. The engine calls a stage's method when the stage starts
/// and records the method's `Ok` or `Err` as its result, so a report from
/// here is exactly what the engine's evidence records.
///
/// When the engine offers a rollback, the person decides through `ask`, if
/// there is one. The inner backend then isn't asked: it decides for `ck
/// upgrade`, which asks nobody and goes back by itself.
struct Reporting<'a, B> {
    inner: B,
    report: &'a mut dyn FnMut(UpgradeEvent),
    /// `None` leaves the decision to the inner backend.
    ask: Option<Ask<'a>>,
    daemon: Option<UpgradeTarget>,
    /// Each replaced target's new version, for the installed list and the
    /// rollback question.
    versions: BTreeMap<&'static str, String>,
    /// Each replaced target's version before the run, which a rollback
    /// restores.
    previous: BTreeMap<&'static str, String>,
    /// The reason the last failed stage gave, which the rollback question
    /// that follows quotes.
    failure: Option<String>,
    /// "<label> <version>" for each target the engine verified.
    installed: Vec<String>,
}

impl<B> Reporting<'_, B> {
    fn stage(
        &mut self,
        target: Option<UpgradeTarget>,
        stage: &'static str,
        call: impl FnOnce(&mut B) -> Result<String, String>,
    ) -> Result<String, String> {
        self.stage_saying(target, stage, |b, _| call(b))
    }

    /// A stage that can say why it takes long while it runs.
    fn stage_saying(
        &mut self,
        target: Option<UpgradeTarget>,
        stage: &'static str,
        call: impl FnOnce(&mut B, &mut dyn FnMut(StageStatus)) -> Result<String, String>,
    ) -> Result<String, String> {
        use super::{restart_wait::elapsed, upgrade_executor as stages};
        let name = target.map_or("CortexKit", |part| part.component.person_name());
        let subject = match stage {
            "message-plane-grants" => "access to the message bus keys".into(),
            "message-hub-entry" => "the settings for the connection between your computers".into(),
            "registration-channel-entry" => "the settings for connecting devices".into(),
            stages::MESSAGE_BUS_STAGE => "the message bus to start".into(),
            stages::LOCAL_MCP_STAGE => "local tools to start".into(),
            stages::KEEP_APP_STAGE => "the new app to be put in place".into(),
            "desktop-repair" => "the app to be repaired".into(),
            "download-and-verify" => format!("the download and check of {name}"),
            "plexus-catalog" => format!("the list of connections for {name}"),
            "rollback-copy" => format!("a copy of the earlier {name}"),
            "module-stop" => format!("{name} to stop"),
            "module-start" => format!("{name} to start"),
            "destination-replacement" => format!("the new {name} to be put in place"),
            "warm-execution" => format!("the new {name} to run"),
            "restart-initiation" | "restart-completion" => format!("{name} to restart"),
            "service-manager-restart" | "service-manager-completion" => {
                "CortexKit to restart".into()
            }
            "post-verification" => format!("the check of the new {name}"),
            "rollback" => format!("the earlier {name} to be put back"),
            _ => format!("the update of {name}"),
        };
        let _waiting = elapsed::step(subject);
        // Only the service-manager stages pass no target. The plan names
        // the daemon target with them, so the fallback never shows in
        // practice; it reads as the daemon's binary if it ever did.
        let label = target.map_or("ck-subc", UpgradeTarget::label);
        let event = |status| {
            UpgradeEvent::Stage(StageEvent {
                target: label.to_string(),
                stage: stage.to_string(),
                status,
            })
        };
        (self.report)(event(StageStatus::Started));
        let report = &mut *self.report;
        let result = call(&mut self.inner, &mut |status| {
            report(event(status));
        });
        if let Err(reason) = &result {
            self.failure = Some(reason.clone());
        }
        (self.report)(event(match &result {
            Ok(detail) => StageStatus::Ok(detail.clone()),
            Err(reason) => StageStatus::Failed(reason.clone()),
        }));
        result
    }
}

pub(super) type Ask<'a> = &'a mut dyn FnMut(RollbackQuestion) -> Option<RollbackChoice>;

/// Run `plan` as `ck upgrade` does and tell `report` about each stage. The
/// backend comes back for what is left to do.
#[doc(hidden)]
pub fn execute_reported(
    plan: &UpgradePlan,
    mut backend: SystemUpgradeBackend,
    report: &mut dyn FnMut(UpgradeEvent),
) -> (
    Result<super::UpgradeExecutionReport, super::UpgradeExecutionFailure>,
    SystemUpgradeBackend,
) {
    if super::messages::update_run().is_some() {
        // Settings, the bus, or the app may change before the first binary is
        // replaced. Take the baseline here, before any of those steps.
        backend.note_health_for_the_bus();
    }
    execute_with(plan, backend, report, None)
}

/// Run the plan and report each step. `ask` answers whether a part that doesn't
/// work goes back to its old version; without it, the backend decides.
pub(super) fn execute_with<'a>(
    plan: &UpgradePlan,
    backend: SystemUpgradeBackend,
    report: &'a mut dyn FnMut(UpgradeEvent),
    ask: Option<Ask<'a>>,
) -> (
    Result<super::UpgradeExecutionReport, super::UpgradeExecutionFailure>,
    SystemUpgradeBackend,
) {
    let mut reporting = Reporting {
        inner: backend,
        report,
        ask,
        daemon: daemon_target(plan),
        versions: BTreeMap::new(),
        previous: BTreeMap::new(),
        failure: None,
        installed: Vec::new(),
    };
    let result = super::execute_upgrade(plan, &mut reporting);
    (result, reporting.inner)
}

impl<B: UpgradeExecutionBackend> UpgradeExecutionBackend for Reporting<'_, B> {
    fn defer_unchanged_part(&self, target: UpgradeTarget) -> bool {
        self.inner.defer_unchanged_part(target)
    }

    fn module_control_stopped(&self) -> bool {
        self.inner.module_control_stopped()
    }

    fn needs_approval(
        &mut self,
        target: UpgradeTarget,
    ) -> Option<super::needs_approval::NeedsApproval> {
        self.inner.needs_approval(target)
    }

    fn refresh_plexus_catalog(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.stage(Some(target), "plexus-catalog", |b| {
            b.refresh_plexus_catalog(target)
        })
    }

    fn module_left_stopped(&self, target: UpgradeTarget) -> bool {
        self.inner.module_left_stopped(target)
    }

    fn still_down(&self) -> Vec<super::StillDown> {
        self.inner.still_down()
    }

    fn cannot_be_used_yet(&mut self) -> Vec<String> {
        self.inner.cannot_be_used_yet()
    }

    fn parts_off(&mut self) -> Option<super::PartsOff> {
        self.inner.parts_off()
    }

    fn abort_before_activation(&mut self) -> Result<bool, String> {
        self.inner.abort_before_activation()
    }
    fn undo_unstarted(&mut self) -> Option<Result<String, String>> {
        self.inner.undo_unstarted()
    }
    fn leave_unconfirmed(&mut self, target: UpgradeTarget) -> Result<(), String> {
        self.inner.leave_unconfirmed(target)
    }

    fn repair_desktop(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.stage(Some(target), "desktop-repair", |backend| {
            backend.repair_desktop(target)
        })
    }
    fn keep_app(&mut self, target: UpgradeTarget) -> Result<(bool, String), String> {
        let mut kept = false;
        let detail = self.stage(Some(target), super::upgrade_executor::KEEP_APP_STAGE, |b| {
            let result = b.keep_app(target)?;
            kept = result.0;
            Ok(result.1)
        })?;
        Ok((kept, detail))
    }
    fn configure_message_hub(&mut self, target: UpgradeTarget) -> Result<(bool, String), String> {
        let mut changed = false;
        let detail = self.stage(Some(target), "message-hub-entry", |b| {
            let result = b.configure_message_hub(target)?;
            changed = result.0;
            Ok(result.1)
        })?;
        Ok((changed, detail))
    }

    fn add_registration_channel(
        &mut self,
        target: UpgradeTarget,
    ) -> Result<(bool, String), String> {
        let mut changed = false;
        let detail = self.stage(Some(target), "registration-channel-entry", |b| {
            let result = b.add_registration_channel(target)?;
            changed = result.0;
            Ok(result.1)
        })?;
        Ok((changed, detail))
    }

    fn grant_message_keys(&mut self, target: UpgradeTarget) -> Result<(bool, String), String> {
        let mut changed = false;
        let detail = self.stage(Some(target), "message-plane-grants", |b| {
            let result = b.grant_message_keys(target)?;
            changed = result.0;
            Ok(result.1)
        })?;
        Ok((changed, detail))
    }
    fn configure_message_bus(&mut self, target: UpgradeTarget) -> Result<(bool, String), String> {
        let mut changed = false;
        let detail = self.stage(
            Some(target),
            super::upgrade_executor::MESSAGE_BUS_STAGE,
            |b| {
                let result = b.configure_message_bus(target)?;
                changed = result.0;
                Ok(result.1)
            },
        )?;
        Ok((changed, detail))
    }
    fn install_local_mcp(&mut self, target: UpgradeTarget) -> Result<(bool, String), String> {
        let mut changed = false;
        let detail = self.stage(
            Some(target),
            super::upgrade_executor::LOCAL_MCP_STAGE,
            |b| {
                let result = b.install_local_mcp(target)?;
                changed = result.0;
                Ok(result.1)
            },
        )?;
        Ok((changed, detail))
    }
    fn download_and_verify(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.stage(Some(target), "download-and-verify", |b| {
            b.download_and_verify(target)
        })
    }

    fn create_rollback_copy(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.stage(Some(target), "rollback-copy", |b| {
            b.create_rollback_copy(target)
        })
    }

    fn skip_menu_replacement(&mut self, target: UpgradeTarget) -> Option<String> {
        self.inner.skip_menu_replacement(target)
    }

    fn stop_module(&mut self, target: UpgradeTarget, timeout: Duration) -> Result<String, String> {
        self.stage(Some(target), "module-stop", |b| {
            b.stop_module(target, timeout)
        })
    }

    fn start_module(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.stage(Some(target), "module-start", |b| b.start_module(target))
    }

    fn replace_destination(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.stage(Some(target), "destination-replacement", |b| {
            b.replace_destination(target)
        })
    }

    fn warm_execute(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.stage(Some(target), "warm-execution", |b| b.warm_execute(target))
    }

    fn initiate_module_restart(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.stage(Some(target), "restart-initiation", |b| {
            b.initiate_module_restart(target)
        })
    }

    fn poll_module_restart_completion(
        &mut self,
        target: UpgradeTarget,
        completion_timeout: Duration,
        _say: &mut dyn FnMut(StageStatus),
    ) -> Result<String, String> {
        const STAGE: &str = "restart-completion";
        self.stage_saying(Some(target), STAGE, |b, say| {
            b.poll_module_restart_completion(target, completion_timeout, say)
        })
    }

    fn restart_daemon_via_service_manager(
        &mut self,
        drain_timeout: Duration,
    ) -> Result<String, String> {
        let daemon = self.daemon;
        self.stage(daemon, "service-manager-restart", |b| {
            b.restart_daemon_via_service_manager(drain_timeout)
        })
    }

    fn poll_daemon_service_ready(
        &mut self,
        completion_timeout: Duration,
    ) -> Result<String, String> {
        let daemon = self.daemon;
        self.stage(daemon, "service-manager-completion", |b| {
            b.poll_daemon_service_ready(completion_timeout)
        })
    }

    fn post_verify(&mut self, target: UpgradeTarget) -> Result<String, String> {
        // A part is not done while its verified replacement can still fail
        // to commit. Report verification and commit as one stage.
        self.stage(Some(target), "post-verification", |backend| {
            let detail = backend.post_verify(target)?;
            backend.finish_verified(target)?;
            Ok(detail)
        })
    }

    fn completed(&mut self, target: UpgradeTarget) {
        self.inner.completed(target);
        let version = self
            .versions
            .get(target.label())
            .cloned()
            .unwrap_or_default();
        self.installed.push(
            format!("{} {version}", target.label())
                .trim_end()
                .to_string(),
        );
    }

    fn failure_rollback_target(&self) -> Option<UpgradeTarget> {
        self.inner.failure_rollback_target()
    }

    fn rollback_refusal(&mut self) -> Option<String> {
        self.inner.rollback_refusal()
    }

    fn rollback_decision(&mut self, target: UpgradeTarget) -> RollbackDecision {
        let Some(ask) = self.ask.as_mut() else {
            return self.inner.rollback_decision(target);
        };
        let label = target.label();
        let question = RollbackQuestion {
            component: label.to_string(),
            old: self.previous.get(label).cloned().unwrap_or_default(),
            new: self.versions.get(label).cloned().unwrap_or_default(),
            reason: self.failure.take().unwrap_or_default(),
        };
        match ask(question) {
            Some(RollbackChoice::RollBack) => RollbackDecision::Accepted,
            // The terminal closed before the person answered. A question that
            // nobody answered decides nothing, so the new version stays.
            Some(RollbackChoice::Keep) | None => RollbackDecision::Declined,
        }
    }

    fn pause_rollback_prompt(&mut self) -> Result<(), String> {
        self.inner.pause_rollback_prompt()
    }

    fn resume_rollback_prompt(&mut self, decision: RollbackDecision) -> Result<(), String> {
        self.inner.resume_rollback_prompt(decision)
    }

    fn rollback(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.stage(Some(target), "rollback", |b| b.rollback(target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_upgrade_logs_retired_files_without_warning_the_person() {
        use super::super::update_run::{Begin, UpdateRun};
        let root = cortexkit_test_support::ScratchDir::new("retired-files-log");
        let Begin::Started(run) = UpdateRun::begin(root.path()).unwrap() else {
            panic!("the first update starts");
        };
        let outcome = keep_installer_messages(|| {
            UpdateRun::with_log(Some(&run), || {
                super::super::install_journal::retired::report_busy(std::path::Path::new(
                    "staged/previous",
                ));
                UpgradeOutcome {
                    warnings: vec!["backend warning".into()],
                    ..UpgradeOutcome::default()
                }
            })
        });
        assert_eq!(outcome.warnings, ["backend warning"]);
        let log =
            std::fs::read_to_string(root.join("logs").join(format!("{}.log", run.id()))).unwrap();
        assert!(log.contains("staged/previous is still in use"), "{log}");
    }

    /// The updates page says it before it looks for updates, and pressing its button
    /// starts none.
    #[test]
    fn the_updates_page_refuses_on_an_old_macos_before_anything_else() {
        struct NobodyAsks;
        impl UpgradeDaemon for NobodyAsks {
            fn connection_path(&self) -> Option<PathBuf> {
                panic!("nothing is looked up on an old macOS")
            }
            fn supervised_modules(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<BTreeSet<String>, String>> + Send + '_>>
            {
                panic!("nothing is looked up on an old macOS")
            }
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixture = cortexkit_test_support::ScratchDir::new("wizard-old-macos");
        let service = SetupUpgradeService::new(
            fixture.join("ck"),
            Box::new(NobodyAsks),
            runtime.handle().clone(),
        );
        super::super::macos_version::with("14.7.1", || {
            let refusal = super::super::macos_too_old().unwrap().for_update();
            let check = service.check().unwrap();
            assert_eq!(check.refusal.as_ref(), Some(&refusal));
            let mut planned = 0;
            let outcome = service.run_installer(
                &mut |event| {
                    planned += 1;
                    assert!(
                        matches!(event, UpgradeEvent::Planned(plan) if plan.refusal.as_ref() == Some(&refusal))
                    );
                },
                &mut |_| panic!("nothing is asked on an old macOS"),
            );
            assert_eq!(planned, 1);
            assert_eq!(outcome.error, Some(refusal.clone()));
        });
        assert_eq!(std::fs::read_dir(&*fixture).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn wizard_plan_does_not_refuse_an_install_with_only_a_retired_journal() {
        struct NoModules {
            person_stopped: bool,
        }
        impl UpgradeDaemon for NoModules {
            fn connection_path(&self) -> Option<PathBuf> {
                None
            }
            fn supervised_modules(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<BTreeSet<String>, String>> + Send + '_>>
            {
                assert!(
                    !self.person_stopped,
                    "a person-stopped stack cannot supply the live roster"
                );
                Box::pin(async { Ok(BTreeSet::new()) })
            }
        }

        let fixture = cortexkit_test_support::ScratchDir::new("wizard-retired-journal");
        let manifest = fixture.join("installer-manifest.json");
        let retired = fixture.join("installer.retired");
        subc_os::create_private_directory_exclusive(&retired).unwrap();
        let journal = retired.join("1-1.journal");
        std::fs::write(&journal, "retained journal").unwrap();
        for person_stopped in [false, true] {
            let wizard = SetupUpgradeService::new(
                fixture.join("ck"),
                Box::new(NoModules { person_stopped }),
                tokio::runtime::Handle::current(),
            );
            let (check, _) = wizard
                .plan_at(
                    &manifest,
                    Vec::new(),
                    async {
                        Ok((
                            super::super::update_cache::UpdateMetadata {
                                format_version:
                                    super::super::update_cache::UPDATE_CACHE_FORMAT_VERSION,
                                checked_at_unix_secs: 0,
                                targets: BTreeMap::new(),
                            },
                            super::super::release_index::SignedIndex::unsigned_fixture(
                                super::super::release_index::ReleaseIndex {
                                    schema: 1,
                                    channel: "alpha".into(),
                                    generated_at_ms: 0,
                                    components: BTreeMap::new(),
                                },
                            ),
                        ))
                    },
                    &mut CheckDetails::default(),
                    person_stopped,
                )
                .await
                .unwrap();
            assert!(check.refusal.is_none(), "{:?}", check.refusal);
            assert!(journal.exists(), "planning must not sweep retired journals");
        }
    }
    use crate::setup::components::upgrade_roster;
    use crate::setup::model::Component;
    use crate::setup::planner::plan_upgrade;

    /// Answers every stage `Ok("<stage> done")`, except `fail`, which fails
    /// with "<stage> broke". Its own rollback decision must never be asked:
    /// in `ck upgrade` that decision reads the environment, and the wizard
    /// asks the person instead.
    struct Scripted {
        fail: Option<&'static str>,
        /// What a module restart says while it takes long.
        wait_line: Option<&'static str>,
        completed: Vec<&'static str>,
    }

    impl Scripted {
        fn answer(&self, stage: &'static str) -> Result<String, String> {
            if self.fail == Some(stage) {
                Err(format!("{stage} broke"))
            } else {
                Ok(format!("{stage} done"))
            }
        }
    }

    impl UpgradeExecutionBackend for Scripted {
        fn configure_message_hub(&mut self, _: UpgradeTarget) -> Result<(bool, String), String> {
            self.answer("message-hub-entry")
                .map(|detail| (false, detail))
        }
        fn grant_message_keys(&mut self, _: UpgradeTarget) -> Result<(bool, String), String> {
            self.answer("message-plane-grants")
                .map(|detail| (false, detail))
        }
        fn download_and_verify(&mut self, _: UpgradeTarget) -> Result<String, String> {
            self.answer("download-and-verify")
        }
        fn create_rollback_copy(&mut self, _: UpgradeTarget) -> Result<String, String> {
            self.answer("rollback-copy")
        }
        fn replace_destination(&mut self, _: UpgradeTarget) -> Result<String, String> {
            self.answer("destination-replacement")
        }
        fn warm_execute(&mut self, _: UpgradeTarget) -> Result<String, String> {
            self.answer("warm-execution")
        }
        fn initiate_module_restart(&mut self, _: UpgradeTarget) -> Result<String, String> {
            self.answer("restart-initiation")
        }
        fn poll_module_restart_completion(
            &mut self,
            _: UpgradeTarget,
            _: Duration,
            say: &mut dyn FnMut(StageStatus),
        ) -> Result<String, String> {
            if let Some(line) = self.wait_line {
                say(StageStatus::Waiting(line.into()));
            }
            self.answer("restart-completion")
        }
        fn restart_daemon_via_service_manager(&mut self, _: Duration) -> Result<String, String> {
            self.answer("service-manager-restart")
        }
        fn poll_daemon_service_ready(&mut self, _: Duration) -> Result<String, String> {
            self.answer("service-manager-completion")
        }
        fn post_verify(&mut self, _: UpgradeTarget) -> Result<String, String> {
            self.answer("post-verification")
        }
        fn finish_verified(&mut self, _: UpgradeTarget) -> Result<(), String> {
            self.answer("finish-verified").map(|_| ())
        }
        fn completed(&mut self, target: UpgradeTarget) {
            self.completed.push(target.label());
        }
        fn rollback_decision(&mut self, _: UpgradeTarget) -> RollbackDecision {
            panic!("the wizard asked the backend, not the person, whether to roll back")
        }
        fn rollback(&mut self, _: UpgradeTarget) -> Result<String, String> {
            Ok("restored the previous binary".to_string())
        }
    }

    /// The daemon, the MCP gateway and aft, each one release behind, with
    /// both modules supervised.
    fn observed() -> UpgradeObserved {
        let mut observed =
            UpgradeObserved::for_roster(upgrade_roster([Component::Core, Component::Aft]));
        observed
            .roster
            .retain(|t| !matches!(t.binary, "ck-nats-engine" | "ck-nats-server"));
        observed.supervised_modules.insert("subc-mcp".to_string());
        observed.supervised_modules.insert("aft".to_string());
        for target in observed.roster.clone() {
            observed.targets.insert(
                target.label().to_string(),
                UpgradeState::UpdateAvailable {
                    from: "1.0.0".to_string(),
                    to: "2.0.0".to_string(),
                    reason: None,
                },
            );
        }
        observed
    }

    /// What a scripted run reported: its stage events, what it installed,
    /// and every rollback question it asked.
    struct Ran {
        events: Vec<StageEvent>,
        installed: Vec<String>,
        asked: Vec<RollbackQuestion>,
    }

    /// Runs `plan` against the scripted backend, failing the `fail` stage,
    /// and answers any rollback question with `answer`.
    fn run_answering(
        plan: &UpgradePlan,
        fail: Option<&'static str>,
        answer: Option<RollbackChoice>,
    ) -> Ran {
        run_waiting(plan, fail, answer, None)
    }

    #[test]
    fn wizard_does_not_report_success_when_the_verified_replacement_fails_to_commit() {
        let run = run_answering(&plan_upgrade(&observed()), Some("finish-verified"), None);
        let verification: Vec<_> = run
            .events
            .iter()
            .filter(|event| event.target == "ck-subc" && event.stage == "post-verification")
            .map(|event| &event.status)
            .collect();
        assert_eq!(
            verification,
            [
                &StageStatus::Started,
                &StageStatus::Failed("finish-verified broke".into())
            ]
        );
        assert!(run.installed.is_empty());
    }

    fn run_waiting(
        plan: &UpgradePlan,
        fail: Option<&'static str>,
        answer: Option<RollbackChoice>,
        wait_line: Option<&'static str>,
    ) -> Ran {
        let mut events = Vec::new();
        let mut report = |event| {
            if let UpgradeEvent::Stage(event) = event {
                events.push(event);
            }
        };
        let mut asked = Vec::new();
        let mut ask = |question| {
            asked.push(question);
            answer
        };
        let mut reporting = Reporting {
            inner: Scripted {
                fail,
                wait_line,
                completed: Vec::new(),
            },
            report: &mut report,
            ask: Some(&mut ask),
            daemon: daemon_target(plan),
            versions: BTreeMap::from([("ck-subc", "2.0.0".to_string())]),
            previous: BTreeMap::from([("ck-subc", "1.0.0".to_string())]),
            failure: None,
            installed: Vec::new(),
        };
        let _ = super::super::execute_upgrade(plan, &mut reporting);
        let installed = reporting.installed;
        Ran {
            events,
            installed,
            asked,
        }
    }

    fn run(plan: &UpgradePlan, fail: Option<&'static str>) -> (Vec<StageEvent>, Vec<String>) {
        let ran = run_answering(plan, fail, Some(RollbackChoice::RollBack));
        (ran.events, ran.installed)
    }

    #[test]
    fn every_stage_the_plan_lists_reports_its_start_and_result_in_order() {
        let plan = plan_upgrade(&observed());
        let planned = plan_stages(&plan);
        assert!(planned.iter().any(|s| s.stage == "service-manager-restart"));
        assert!(planned.iter().any(|s| s.stage == "restart-initiation"));
        let (events, installed) = run(&plan, None);
        let mut expected = Vec::new();
        for s in &planned {
            for status in [
                StageStatus::Started,
                StageStatus::Ok(format!("{} done", s.stage)),
            ] {
                expected.push(StageEvent {
                    target: s.target.clone(),
                    stage: s.stage.clone(),
                    status,
                });
            }
        }
        assert_eq!(events, expected);
        assert_eq!(installed[0], "ck-subc 2.0.0");
        assert_eq!(installed.len(), observed().roster.len());
    }

    #[test]
    fn a_module_that_finishes_its_work_first_says_so_inside_its_restart_stage() {
        const LINE: &str = "It finishes its work first.";
        let plan = plan_upgrade(&observed());
        let events = run_waiting(&plan, None, None, Some(LINE)).events;
        let waits: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| event.status == StageStatus::Waiting(LINE.into()))
            .collect();
        assert!(!waits.is_empty());
        for (index, event) in waits {
            assert_eq!(event.stage, "restart-completion");
            assert_eq!(events[index - 1].status, StageStatus::Started);
            assert_eq!(events[index - 1].target, event.target);
            assert!(matches!(events[index + 1].status, StageStatus::Ok(_)));
            assert_eq!(events[index + 1].target, event.target);
        }
    }

    #[test]
    fn a_failed_stage_reports_its_reason_as_given_and_the_rollback_that_follows() {
        let plan = plan_upgrade(&observed());
        let (events, installed) = run(&plan, Some("warm-execution"));
        let failed = events
            .iter()
            .position(|e| e.status == StageStatus::Failed("warm-execution broke".into()))
            .expect("the failure is reported");
        assert_eq!(events[failed].target, "ck-subc");
        assert_eq!(events[failed].stage, "warm-execution");
        assert_eq!(
            events[failed + 1..],
            [
                StageEvent {
                    target: "ck-subc".into(),
                    stage: "rollback".into(),
                    status: StageStatus::Started,
                },
                StageEvent {
                    target: "ck-subc".into(),
                    stage: "rollback".into(),
                    status: StageStatus::Ok("restored the previous binary".into()),
                },
            ]
        );
        assert!(installed.is_empty());
    }

    /// The daemon's check after its restart fails. The person is asked,
    /// with the reason exactly as the stage gave it, and the engine does
    /// what they answer: ⏎ rolls back, esc keeps the new version, and no
    /// answer at all keeps it too.
    #[test]
    fn a_failed_check_asks_the_person_and_the_engine_does_what_they_answer() {
        let plan = plan_upgrade(&observed());
        let question = RollbackQuestion {
            component: "ck-subc".into(),
            old: "1.0.0".into(),
            new: "2.0.0".into(),
            reason: "post-verification broke".into(),
        };
        let rollback = |events: &[StageEvent]| {
            events
                .iter()
                .filter(|e| e.stage == "rollback")
                .map(|e| e.status.clone())
                .collect::<Vec<_>>()
        };

        let ran = run_answering(
            &plan,
            Some("post-verification"),
            Some(RollbackChoice::RollBack),
        );
        assert_eq!(ran.asked, std::slice::from_ref(&question));
        assert_eq!(
            question.sentence(),
            "ck-subc 2.0.0 failed its check: post-verification broke."
        );
        assert_eq!(
            rollback(&ran.events),
            [
                StageStatus::Started,
                StageStatus::Ok("restored the previous binary".into())
            ]
        );
        assert!(ran.installed.is_empty());

        for answer in [Some(RollbackChoice::Keep), None] {
            let ran = run_answering(&plan, Some("post-verification"), answer);
            assert_eq!(ran.asked, std::slice::from_ref(&question), "{answer:?}");
            assert!(
                rollback(&ran.events).is_empty(),
                "{answer:?} rolled back: {:?}",
                ran.events
            );
        }
    }

    /// Going back would start the old version on data that the new one changed,
    /// and this update has no copy of it. So the person isn't asked at all.
    #[cfg(unix)]
    #[test]
    fn the_app_does_not_ask_about_a_way_back_that_does_not_exist() {
        use crate::setup::upgrade::way_back_tests::{Keeps, World};

        let (after, said) = super::super::messages::keep(|| {
            World::new().update(Keeps::Nothing, |plan, backend| {
                let mut report = |_| ();
                let mut ask = |question: RollbackQuestion| -> Option<RollbackChoice> {
                    panic!("asked: {question:?}")
                };
                let mut reporting = Reporting {
                    inner: backend,
                    report: &mut report,
                    ask: Some(&mut ask),
                    daemon: None,
                    versions: BTreeMap::new(),
                    previous: BTreeMap::new(),
                    failure: None,
                    installed: Vec::new(),
                };
                super::super::execute_upgrade(plan, &mut reporting).unwrap_err();
            })
        });
        assert!(!after.has_old_program());
        assert_eq!(after.starts(), []);
        assert!(
            said.iter()
                .any(|line| line.contains("keeps its new version")),
            "{said:?}"
        );
    }

    /// The engine's ck replacement step, reached through the wizard's
    /// backend, brings the `ckni` setup installed in line with the new `ck`:
    /// on Unix by putting the symlink in place, on Windows by rewriting the
    /// `ckni.exe` copy and its recorded digest.
    #[test]
    fn replacing_ck_through_the_wizard_brings_ckni_in_line() {
        use crate::setup::ckni::{link_path, CKNI_KIND};
        use crate::setup::inventory::Inventory;
        use crate::setup::upgrade::tests::{managed_backend, stage_candidate};
        use std::fs;

        let root = cortexkit_test_support::ScratchDir::new("wizard-ckni");
        let cmd = root.join("cmd");
        fs::create_dir(&cmd).unwrap();
        let ck = cmd.join(if cfg!(windows) { "ck.exe" } else { "ck" });
        let ckni = link_path(&ck);
        fs::write(&ck, b"old ck").unwrap();
        // The copy setup made of the old ck, on record as setup's own.
        fs::write(&ckni, b"old ck").unwrap();
        let manifest = root.join("installer-manifest.json");
        let mut inventory = Inventory::load(&manifest, "linux-x64").unwrap();
        inventory.record(CKNI_KIND, &ckni, serde_json::Map::new());
        inventory.save().unwrap();

        let target = upgrade_roster([Component::Core])
            .into_iter()
            .find(|target| target.is_self_replacing())
            .expect("ck is in Core's roster");
        let mut backend = managed_backend(&root, target, &ck);
        stage_candidate(&mut backend, &root, target, b"new ck");

        let mut events = Vec::new();
        let mut report = |event| {
            if let UpgradeEvent::Stage(event) = event {
                events.push(event);
            }
        };
        let mut ask = |_: RollbackQuestion| -> Option<RollbackChoice> { None };
        let mut reporting = Reporting {
            inner: backend,
            report: &mut report,
            ask: Some(&mut ask),
            daemon: None,
            versions: BTreeMap::new(),
            previous: BTreeMap::new(),
            failure: None,
            installed: Vec::new(),
        };
        reporting.create_rollback_copy(target).unwrap();
        let detail = reporting
            .replace_destination(target)
            .expect("ck is replaced");
        // The wizard commits inside its verification stage, which needs a real program.
        reporting.inner.finish_verified(target).unwrap();

        assert_eq!(fs::read(&ck).unwrap(), b"new ck");
        assert_eq!(fs::read(&ckni).unwrap(), b"new ck", "{detail}");
        let saved = Inventory::load(&manifest, "linux-x64").unwrap();
        let row = saved
            .entry_for_path(CKNI_KIND, &ckni)
            .expect("ckni stays on record");
        if cfg!(windows) {
            assert_eq!(row["mechanism"], "copy");
            assert_eq!(
                row["sha256"],
                crate::setup::components::digest_file(&ck).unwrap().as_str()
            );
        } else {
            assert!(fs::symlink_metadata(&ckni)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(row["mechanism"], "symlink");
            assert!(row.get("sha256").is_none(), "{row}");
        }
        drop(reporting);
        assert!(matches!(
            events.last().map(|event| &event.status),
            Some(StageStatus::Ok(ok)) if *ok == detail
        ));
    }

    #[test]
    fn rows_say_what_each_replacement_restarts_and_which_is_the_daemon() {
        let observed = observed();
        let plan = plan_upgrade(&observed);
        let discovered: Vec<ManagedUpgradeTarget> = observed
            .roster
            .iter()
            .map(|&target| ManagedUpgradeTarget {
                target,
                destination: PathBuf::from(target.label()),
                installed_version: "1.0.0".to_string(),
                installed_archive_sha256: None,
                registration_channel_missing: false,
                waiting_archive_sha256: None,
            })
            .collect();
        let rows = plan_rows(&discovered, &observed, &plan);
        let daemon = rows.iter().find(|r| r.daemon).expect("a daemon row");
        assert_eq!(daemon.component, "CortexKit (ck-subc)");
        assert_eq!(daemon.what, "replace · restarts everything");
        assert!(daemon.replaces_daemon());
        let aft = rows.iter().find(|r| r.component == "ck-aft").unwrap();
        assert_eq!(aft.what, "replace · restarts aft");
        assert_eq!(
            (aft.installed.as_str(), aft.new.as_str()),
            ("1.0.0", "2.0.0")
        );
        assert_eq!(rows.iter().filter(|r| r.daemon).count(), 1);
    }

    #[test]
    fn a_refused_plan_shows_the_words_ck_upgrade_prints() {
        let mut observed = observed();
        observed.daemon_unreachable_reason = Some("connection refused".to_string());
        observed.supervised_modules.clear();
        let plan = plan_upgrade(&observed);
        let refusal = super::super::text::upgrade_plan_refusal(&plan).expect("refused");
        assert_eq!(
            refusal,
            plan.outcomes
                .iter()
                .find(|o| o.blocks_execution())
                .map(super::super::text::human_blocking_outcome)
                .unwrap()
        );
        assert!(refusal.contains("the service is unreachable: connection refused"));
    }
}
