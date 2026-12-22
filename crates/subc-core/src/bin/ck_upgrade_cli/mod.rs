#[cfg(feature = "test-support")]
use std::env;
use std::{
    collections::BTreeSet,
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
};

use subc_control::CatalogEntry;
use subc_core::setup::{self, text::upgrade_current_summary};

use super::{
    ck_hub_setup,
    connection_choice::{fetch_supervised_roster_with_off_state, SupervisedRoster},
    discover_connection_file, fetch_supervised_roster, CkClient, CkError, Command,
    ResolvedConnection, UPGRADE_HELP,
};

mod backup;
pub(super) mod check_report;
pub(super) mod record;
mod undo_command;

/// The app and CLI read the same daemon catalog when planning upgrades.
pub(super) struct CkUpgradeDaemon {
    pub(super) subc: Option<PathBuf>,
}

impl setup::wizard::UpgradeDaemon for CkUpgradeDaemon {
    fn connection_path(&self) -> Option<PathBuf> {
        self.subc.clone().or_else(|| {
            discover_connection_file(self.subc.as_deref())
                .ok()
                .map(|found| found.path)
        })
    }

    fn supervised_modules(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<BTreeSet<String>, String>> + Send + '_>> {
        Box::pin(fetch_supervised_roster(self.subc.as_deref()))
    }

    fn catalog(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<CatalogEntry>, String>> + Send + '_>> {
        Box::pin(fetch_upgrade_catalog(self.subc.as_deref()))
    }
}

async fn fetch_upgrade_catalog(subc: Option<&Path>) -> Result<Vec<CatalogEntry>, String> {
    upgrade_catalog(discover_connection_file(subc)).await
}

async fn upgrade_catalog(
    resolved: Result<ResolvedConnection, CkError>,
) -> Result<Vec<CatalogEntry>, String> {
    let resolved = resolved.map_err(|error| error.to_string())?;
    let mut client = CkClient::connect(resolved)
        .await
        .map_err(|error| error.to_string())?;
    client
        .catalog_list()
        .await
        .map_err(|error| error.to_string())
}

pub(super) fn help() -> String {
    format!(
        "{UPGRADE_HELP}\n\n  ck --json upgrade --check --report prints a read-only update report."
    )
}

#[derive(Clone, Copy)]
pub(super) enum Undo {
    Restore,
    List,
    Forget,
}

#[derive(Clone, Copy)]
pub(super) struct Options {
    pub check: bool,
    pub verbose: bool,
    pub dry_run: bool,
    pub backup: Option<bool>,
    pub json: bool,
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    if let Some((flag, args)) = tail.split_first() {
        if flag.as_encoded_bytes().starts_with(b"--record-") {
            return record::parse(flag, args).map(Command::UpgradeRecord);
        }
    }
    let (mut check, mut dry_run, mut verbose, mut undo, mut list, mut forget) =
        (false, false, false, false, false, false);
    let mut report = false;
    let mut backup = None;
    let usage = |message| CkError::Usage(format!("{message}\n\n{UPGRADE_HELP}"));
    for argument in tail {
        match argument.to_string_lossy().as_ref() {
            "--check" if !check => check = true,
            "--report" if !report => report = true,
            "--dry-run" if !dry_run => dry_run = true,
            "--verbose" if !verbose => verbose = true,
            "--backup" if backup.is_none() => backup = Some(true),
            "--no-backup" if backup.is_none() => backup = Some(false),
            "--undo" if !undo => undo = true,
            "--list" if !list => list = true,
            "--forget" if !forget => forget = true,
            "--backup" if backup == Some(false) => {
                return Err(usage("cannot combine --backup and --no-backup".into()))
            }
            "--no-backup" if backup == Some(true) => {
                return Err(usage("cannot combine --backup and --no-backup".into()))
            }
            value => return Err(usage(format!("unknown or repeated upgrade flag '{value}'"))),
        }
    }
    if check && dry_run {
        return Err(usage("cannot combine --check and --dry-run".into()));
    }
    if list && forget {
        return Err(usage("cannot combine --list and --forget".into()));
    }
    if undo && (check || dry_run || backup.is_some() || verbose) {
        return Err(usage(
            "cannot combine --undo with upgrade planning or backup flags".into(),
        ));
    }
    if !undo && (list || forget) {
        return Err(usage("--list and --forget require --undo".into()));
    }
    if report {
        return if check {
            Ok(Command::UpgradeReport)
        } else {
            Err(usage("--report requires --check and --json".into()))
        };
    }
    let undo = undo.then_some(if list {
        Undo::List
    } else if forget {
        Undo::Forget
    } else {
        Undo::Restore
    });
    Ok(Command::Upgrade {
        check,
        dry_run,
        verbose,
        backup,
        undo,
    })
}

#[derive(Default)]
struct Report {
    backup: bool,
    backup_bytes: u64,
    finished_record: bool,
    hub_step: Option<ck_hub_setup::HubStep>,
    updates: Vec<CheckUpdate>,
    left_stopped: BTreeSet<String>,
}

#[derive(serde::Serialize)]
struct CheckUpdate {
    component: &'static str,
    target: &'static str,
    module_id: Option<&'static str>,
    from: String,
    to: String,
    reason: Option<String>,
}

impl CheckUpdate {
    fn new(target: setup::UpgradeTarget, from: String, to: String, reason: Option<String>) -> Self {
        Self {
            component: target.component.label(),
            target: target.label(),
            module_id: target.module_id(),
            from,
            to,
            reason,
        }
    }
}

pub(super) async fn upgrade_command(
    executable: &Path,
    subc: Option<&Path>,
    options: Options,
    undo: Option<Undo>,
) -> Result<(), CkError> {
    if let Some(undo) = undo {
        let result = undo_command::run(subc, undo, options.json).await;
        if matches!(undo, Undo::Restore) {
            super::app_cli::tell_service(subc).await;
        }
        return result;
    }
    let mut report = Report::default();
    let result = apply_command(executable, subc, options, &mut report).await;
    if !options.check && !options.dry_run && (result.is_ok() || report.finished_record) {
        let connection = subc.map(Path::to_owned);
        let swept = tokio::task::spawn_blocking(move || {
            subc_core::window::Windows::sweep_after_upgrade(connection.as_deref())
        })
        .await;
        if let Err(error) = swept
            .map_err(|error| error.to_string())
            .and_then(|result| result)
        {
            eprintln!("Could not check saved updates: {error}");
        }
    }
    if !options.check && !options.dry_run {
        super::app_cli::tell_service(subc).await;
    }
    if options.json {
        let mut output = serde_json::json!({
            "schema": "ck.upgrade/v1",
            "backup": report.backup,
            "backup_bytes": report.backup_bytes,
            "left_stopped": report.left_stopped,
        });
        if options.check {
            output["updates"] = serde_json::json!(report.updates);
        }
        if let Some(hub_step) = report.hub_step {
            output["hub_step"] = serde_json::json!(hub_step);
        }
        println!("{output}");
    }
    result
}

async fn apply_command(
    executable: &Path,
    subc: Option<&Path>,
    options: Options,
    summary: &mut Report,
) -> Result<(), CkError> {
    let Options {
        check,
        verbose,
        dry_run,
        backup: flag,
        json,
    } = options;
    macro_rules! line {
        ($($args:tt)*) => { if json { eprintln!($($args)*); } else { println!($($args)*); } };
    }
    let text = |message: String| {
        if json {
            eprint!("{message}");
        } else {
            print!("{message}");
        }
    };
    // Keep the discovered path for post-restart verification.
    let connection = discover_connection_file(subc).ok();
    let connection_path = subc
        .map(Path::to_path_buf)
        .or_else(|| connection.as_ref().map(|found| found.path.clone()));
    let mut diagnostics = Vec::new();
    let catalog = fetch_upgrade_catalog(connection_path.as_deref())
        .await
        .unwrap_or_else(|error| {
            diagnostics.push(format!("Module catalog: {error}"));
            Vec::new()
        });
    let discovery = setup::with_upgrade_output(json, || {
        let authorization = if check || dry_run {
            None
        } else {
            Some(setup::authorize_cli_upgrade(connection_path.as_deref())?)
        };
        let discovery = setup::discover_cli_upgrade(
            executable,
            connection_path.as_deref(),
            check || dry_run,
            json,
            &catalog,
            &mut diagnostics,
            authorization
                .as_ref()
                .map(|(_, decision, control)| (*decision, control.clone())),
        )?;
        Ok::<_, String>((
            discovery,
            authorization.map(|(_, decision, control)| (decision, control)),
        ))
    });
    for detail in diagnostics {
        tracing::debug!(%detail, "Installed version discovery");
    }
    let (discovery, authorization) = discovery.map_err(CkError::rejected)?;
    let person_stopped = authorization
        .as_ref()
        .is_some_and(|(decision, _)| decision.person_stopped());
    let (install_hold, discovered) = match discovery {
        setup::UpgradeDiscovery::Ready(hold, discovered) => (hold, discovered),
        setup::UpgradeDiscovery::Recovered(finished) => {
            if let Some(finished) = finished {
                summary.backup = true;
                line!("{}", backup::undo_line(finished));
            }
            line!("Run `ck upgrade` again to continue.");
            return Ok(());
        }
    };
    let ownership_outcomes =
        setup::upgrade_ownership_outcomes(executable, &discovered).map_err(CkError::rejected)?;
    for outcome in &ownership_outcomes {
        if let setup::PlanOutcome::SetupNote { message } = outcome {
            line!("{message}");
        }
    }
    if let Some(refusal) = setup::text::upgrade_ownership_refusal(&ownership_outcomes) {
        line!("{refusal}");
        return Err(CkError::RenderedExit { exit_code: 1 });
    }
    let has_vault = discovered
        .iter()
        .any(|item| item.target.binary == "ck-auth");
    if !has_vault {
        line!("the vault and message bus are not installed yet; run ck setup");
    }
    let cache = setup::UpdateCache::from_environment();
    let source = setup::IndexReleaseSource::from_environment(setup::TARGET_CHECK_BUDGET);
    #[cfg(all(feature = "key-list", feature = "test-support"))]
    let source = if check {
        setup::IndexReleaseSource::for_status(setup::TARGET_CHECK_BUDGET)
    } else {
        source
    };
    let upgrade_roster = discovered
        .iter()
        .map(|item| item.target)
        .collect::<Vec<setup::UpgradeTarget>>();
    let metadata = match setup::check_update_metadata(&cache, &source, &upgrade_roster).await {
        Ok(metadata) => metadata,
        Err(error @ setup::UpdateCheckError::IndexStale { .. }) => {
            line!("{error}");
            return Err(CkError::UpdateCheck(error));
        }
        Err(error @ setup::UpdateCheckError::IndexUnreachable { .. }) => {
            line!("{}", setup::not_checked_from_cache(&cache).render());
            return Err(CkError::UpdateCheck(error));
        }
        Err(error) => return Err(CkError::UpdateCheck(error)),
    };
    // Availability is a signed-index observation, not an activation attempt.
    // A stopped daemon must not prevent a read-only update check.
    let roster = if check || person_stopped {
        Ok(SupervisedRoster::default())
    } else {
        fetch_supervised_roster_with_off_state(subc).await
    };
    let cerebellum = cfg!(target_os = "macos")
        .then(|| {
            discovered
                .iter()
                .find(|item| item.target.module_id() == Some("cerebellum"))
        })
        .flatten();
    let index = source
        .cloned_index()
        .map_err(|error| CkError::Message(error.to_string()))?;
    #[cfg(all(feature = "key-list", feature = "test-support"))]
    if source.key_list_refresh_failed() {
        line!("{}", setup::KEY_LIST_REFRESH_WARNING);
    }
    let planning_index = if check { None } else { Some(&index.index) };
    let supervised_ids = roster
        .as_ref()
        .map(|roster| roster.modules.clone())
        .map_err(Clone::clone);
    let observed =
        setup::observed_upgrade_targets(&metadata, &discovered, supervised_ids, planning_index);
    let plan = setup::plan_upgrade(&observed);
    let (planned_left_stopped, starts_after_daemon_restart) = roster
        .as_ref()
        .ok()
        .filter(|_| plan.is_authorized())
        .map(|roster| planned_module_stops(&plan, roster))
        .unwrap_or_default();
    if plan.is_authorized() {
        if let Some(module) = cerebellum {
            if module
                .chrome_extension_refresh_needed(&index)
                .map_err(CkError::rejected)?
            {
                line!("run ck setup to refresh the Chrome extension");
            }
        }
    }
    let backup_plan = setup::plan_backup(
        &plan,
        &discovered,
        &index,
        connection_path.as_deref(),
        check,
    )
    .map_err(CkError::rejected)?;
    summary.backup_bytes = backup_plan.bytes;
    if dry_run {
        line!("{}", plan.render_with_off_modules(&planned_left_stopped));
        for module in starts_after_daemon_restart {
            line!("{module} will start again because CortexKit will restart.");
        }
        summary.left_stopped = planned_left_stopped;
        line!("Backup size: {} bytes.", backup_plan.bytes);
        return if plan.is_authorized() {
            Ok(())
        } else {
            Err(CkError::RenderedExit { exit_code: 1 })
        };
    }
    for outcome in &plan.outcomes {
        if let setup::PlanOutcome::SetupNote { message } = outcome {
            line!("{message}");
        }
    }
    if let Some(message) = setup::text::upgrade_plan_refusal(&plan) {
        line!("{message}");
        text(setup::text::print_verbose_outcomes(&plan.outcomes, verbose));
        return Err(CkError::RenderedExit { exit_code: 1 });
    }
    let planned_mutations = plan
        .operations
        .iter()
        .filter(|operation| operation.mutates())
        .count();
    if check {
        let mut updates = plan
            .outcomes
            .iter()
            .filter_map(|outcome| match outcome {
                setup::PlanOutcome::UpgradeAvailable {
                    target,
                    from,
                    to,
                    reason,
                } => Some(CheckUpdate::new(
                    *target,
                    from.clone(),
                    to.clone(),
                    reason.clone(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        if updates.is_empty() {
            line!("{}", upgrade_current_summary(&discovered));
        } else {
            for update in &updates {
                line!(
                    "{}. Run ck upgrade.",
                    setup::version_transition(update.target, &update.from, &update.to)
                );
            }
        }
        if json {
            // Plexus refreshes its catalog with the programs but only the programs
            // have outcomes. A refresh of a current catalog does not replace it.
            updates.extend(plan.operations.iter().filter_map(|operation| {
                let setup::UpgradeOperation::RefreshPlexusCatalog { target } = operation else {
                    return None;
                };
                match observed.target_state(*target) {
                    setup::UpgradeState::UpdateAvailable { from, to, reason } => {
                        Some(CheckUpdate::new(*target, from, to, reason))
                    }
                    _ => None,
                }
            }));
            summary.updates = updates;
        }
        text(setup::text::print_verbose_outcomes(&plan.outcomes, verbose));
        line!("Backup size: {} bytes.", backup_plan.bytes);
        return Ok(());
    }
    if planned_mutations == 0 {
        setup::SystemUpgradeBackend::publish_without_upgrade(&index).map_err(CkError::rejected)?;
        line!("{}", upgrade_current_summary(&discovered));
        if let Some(app) = setup::with_upgrade_output(json, setup::waiting_app::place_after_upgrade)
        {
            line!("{app}");
        }
        text(setup::text::print_verbose_outcomes(&plan.outcomes, verbose));
        line!("Backup size: {} bytes.", backup_plan.bytes);
        drop(install_hold);
        summary.hub_step = ck_hub_setup::run_automatic(subc, has_vault, json).await;
        return Ok(());
    }

    for module in &planned_left_stopped {
        line!("{module} will be left stopped.");
    }
    for module in starts_after_daemon_restart {
        line!("{module} will start again because CortexKit will restart.");
    }

    #[cfg(feature = "test-support")]
    if env::var_os("CK_TEST_UPGRADE_APPLY_OK").is_some() {
        for outcome in &plan.outcomes {
            if let setup::PlanOutcome::UpgradeAvailable {
                target, from, to, ..
            } = outcome
            {
                line!("{}", setup::upgraded_line(*target, from, to));
            }
        }
        line!("Done.");
        if person_stopped {
            line!("{}", setup::protected::NEXT_START);
        }
        text(setup::text::print_verbose_outcomes(&plan.outcomes, verbose));
        drop(install_hold);
        summary.hub_step = ck_hub_setup::run_automatic(subc, has_vault, json).await;
        return Ok(());
    }

    let backup_plan = std::sync::Arc::new(backup_plan);
    let use_backup = if backup_plan.changes_install() {
        let open = backup_plan
            .open_update_count(connection_path.as_deref())
            .map_err(CkError::rejected)?;
        let protection = {
            let plan = backup_plan.clone();
            let connection = connection_path.clone();
            tokio::task::spawn_blocking(move || plan.protection(connection.as_deref()))
                .await
                .map_err(|error| CkError::Message(error.to_string()))?
        };
        match protection {
            Ok(()) => backup::choose(&backup_plan, flag, open)?,
            Err(reason) => {
                backup::require_backup_consent(flag, open, &reason)?;
                line!("Upgrading without a backup: {reason}");
                false
            }
        }
    } else {
        false
    };
    let execution = setup::with_upgrade_output(json, || {
        backup_plan.apply(connection_path.as_deref(), use_backup, || {
            let mut backend = setup::SystemUpgradeBackend::new(
                executable,
                connection_path.clone(),
                discovered,
                index,
                if json {
                    setup::UpgradeOutput::Json
                } else {
                    setup::UpgradeOutput::Terminal
                },
            )
            .map_err(CkError::rejected)?;
            if let Some((decision, control)) = authorization {
                backend.set_lifecycle_decision(decision);
                backend.set_module_control(Some(control));
            }
            backend.set_supervised_modules(observed.supervised_modules.clone());
            for &target in &observed.roster {
                match observed.target_state(target) {
                    setup::UpgradeState::UpdateAvailable { from, to, .. } => {
                        backend.set_planned_from(target, from);
                        backend.set_expected_version(target, to);
                    }
                    setup::UpgradeState::FirstPlacement { to } => {
                        backend.set_planned_from(target, String::new());
                        backend.set_expected_version(target, to);
                    }
                    _ => {}
                }
            }
            let result = setup::execute_upgrade(&plan, &mut backend);
            if result.is_ok() {
                backend
                    .finish_index_publication()
                    .map_err(CkError::rejected)?;
            }
            backend.finish_menu_upgrade(&plan, &result);
            Ok::<_, CkError>(result)
        })
    })
    .map_err(CkError::rejected)?;
    let result = execution.result?;
    summary.backup = execution.recorded;
    let finished = execution.finished_ms;
    summary.finished_record = finished.is_some();
    match result {
        Ok(report) => {
            summary
                .left_stopped
                .extend(report.left_stopped().map(str::to_owned));
            line!(
                "{}",
                if report.nothing_changed() {
                    "Nothing changed."
                } else {
                    "Done."
                }
            );
            text(setup::text::print_verbose_outcomes(&plan.outcomes, verbose));
            if verbose {
                setup::render_execution_report(&report, json);
            }
            let app_failure = report.app_failure().map(setup::wizard::app_download_failed);
            if let Some(failure) = &app_failure {
                line!("{failure}");
            }
            if let Some(app) =
                setup::with_upgrade_output(json, setup::waiting_app::place_after_upgrade)
            {
                line!("{app}");
            }
            drop(install_hold);
            if person_stopped && !report.nothing_changed() {
                line!("{}", setup::protected::NEXT_START);
            }
            summary.hub_step = ck_hub_setup::run_automatic(subc, has_vault, json).await;
            if let Some(finished) = finished {
                line!("{}", backup::undo_line(finished));
            } else if !use_backup && backup_plan.changes_install() && !report.nothing_changed() {
                line!("{}", backup::NO_BACKUP);
            } else if report.nothing_changed() {
                line!("Backup size: {} bytes.", backup_plan.bytes);
            }
            // Nothing else was there to do, so this run did nothing at all.
            match app_failure {
                Some(failure) if report.nothing_changed() => Err(CkError::rejected(failure)),
                _ => Ok(()),
            }
        }
        Err(failure) => {
            summary
                .left_stopped
                .extend(failure.report.left_stopped().map(str::to_owned));
            setup::render_execution_report(&failure.report, json);
            if let Some(finished) = finished {
                eprintln!("{}", backup::undo_line(finished));
            } else if !use_backup && !failure.report.nothing_changed() {
                eprintln!("{}", backup::NO_BACKUP);
            }
            Err(CkError::rejected(failure.to_string()))
        }
    }
}

fn planned_module_stops(
    plan: &setup::UpgradePlan,
    roster: &SupervisedRoster,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let daemon_restarts = plan.operations.iter().any(|op| {
        matches!(
            op,
            setup::UpgradeOperation::RestartDaemonViaServiceManager { .. }
        )
    });
    let left_stopped = plan
        .operations
        .iter()
        .filter_map(|op| {
            let setup::UpgradeOperation::ReplaceDestination { target } = op else {
                return None;
            };
            let id = target.module_id()?;
            (roster.configured_off.contains(id)
                || (!daemon_restarts && roster.temporarily_off.contains(id)))
            .then(|| id.to_owned())
        })
        .collect();
    let starts_after_daemon_restart = if daemon_restarts {
        roster.temporarily_off.clone()
    } else {
        BTreeSet::new()
    };
    (left_stopped, starts_after_daemon_restart)
}
