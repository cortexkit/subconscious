use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
};

use serde_json::Value;
use subc_control::CatalogEntry;
use subc_core::setup::{
    self,
    restart_wait::elapsed,
    text::upgrade_current_summary,
    update_run::{self, Begin, Phase, Recorder, UpdateRun},
    upgrade_preview::{
        answer, confirms_module_control, plan_error, restarts_modules_after_the_service,
        OffModules, ServiceStep, FINISHES_LAST,
    },
};

use super::{
    ck_hub_setup, connection_choice::SupervisedRoster, discover_connection_file,
    fetch_supervised_roster, vault_lock, CkClient, CkError, Command, ResolvedConnection,
    UPGRADE_HELP,
};

mod backup;
mod changes;
pub(super) mod check_report;
mod planning;
mod progress;
pub(super) mod record;
pub(super) mod stream;
mod undo_command;
use planning::{Out, Planned, Planning, Request};

/// The connection that can replace the running service without stopping it.
fn in_place(subc: Option<&Path>) -> Option<Box<dyn setup::in_place::InPlaceService>> {
    let path = subc
        .map(Path::to_path_buf)
        .or_else(|| discover_connection_file(None).ok().map(|found| found.path));
    super::ck_upgrade_in_place::staged::release::service(path)
}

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

    fn in_place(&self) -> Option<Box<dyn setup::in_place::InPlaceService>> {
        in_place(self.subc.as_deref())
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
        "{UPGRADE_HELP}\n\n  ck --json upgrade --check --report prints the update report that the service reads.\n  The service also runs ck upgrade --clean-up. It deletes the old programs of an\n  update once the new version has run well for a day."
    )
}

/// What a command shows that only reads.
#[derive(Clone, Copy)]
pub(super) enum Show {
    /// The report of the updates that there are.
    Report,
    /// The newest update that ran.
    Last,
}

pub(super) async fn show(
    show: Show,
    subc: Option<&Path>,
    json: bool,
    verbose: bool,
    output: super::ckni::JsonOutput,
) -> Result<(), CkError> {
    match show {
        Show::Report => check_report::run(subc, json).await,
        Show::Last => stream::last(output, verbose),
    }
}

#[derive(Clone)]
pub(super) enum Undo {
    Restore,
    /// Do the work of another `ck` that has asked the person. It left the
    /// request with this token.
    Finish(String),
    List,
    Forget,
}

#[derive(Clone, Copy)]
pub(super) struct Options {
    pub check: bool,
    pub changes: bool,
    pub verbose: bool,
    pub dry_run: bool,
    pub backup: Option<bool>,
    pub json: bool,
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    match tail {
        [flag] if flag == "--last" => {
            return Ok(Command::UpgradeShow(Show::Last));
        }
        [a, b] if (a == "--last" && b == "--verbose") || (a == "--verbose" && b == "--last") => {
            return Ok(Command::UpgradeShow(Show::Last));
        }
        _ => {}
    }
    if let Some((flag, args)) = tail.split_first() {
        if flag == "--clean-up"
            || flag == "--finish"
            || flag.as_encoded_bytes().starts_with(b"--record-")
        {
            return record::parse(flag, args).map(Command::UpgradeRecord);
        }
    }
    if let Some(token) = undo_command::request_of(tail) {
        return Ok(Command::Upgrade {
            check: false,
            changes: false,
            dry_run: false,
            verbose: false,
            backup: None,
            undo: Some(Undo::Finish(token)),
        });
    }
    let (mut check, mut dry_run, mut verbose, mut undo, mut list, mut forget) =
        (false, false, false, false, false, false);
    let mut report = false;
    let mut changes = false;
    let mut backup = None;
    let usage = |message| CkError::Usage(format!("{message}\n\n{UPGRADE_HELP}"));
    for argument in tail {
        match argument.to_string_lossy().as_ref() {
            "--check" if !check => check = true,
            "--changes" if !changes => changes = true,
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
    if changes && (!check || report) {
        return Err(usage("--changes requires --check without --report".into()));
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
            Ok(Command::UpgradeShow(Show::Report))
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
        changes,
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
    needs_approval: Vec<setup::needs_approval::NeedsApproval>,
    not_running: Vec<setup::StillDown>,
    still_to_do: Vec<setup::upgrade_chrome::StillToDo>,
    /// The review of a dry run (`plan` or `error`), or an error from checking.
    review: Option<Result<Value, Value>>,
    /// The `ck` on the disk isn't the running one any more, and has to go on.
    hand_over: bool,
    /// Why this Mac can't have any update.
    unsupported: Option<setup::MacosTooOld>,
}

#[derive(serde::Serialize)]
struct CheckUpdate {
    component: &'static str,
    #[serde(skip)]
    notes_component: Option<&'static str>,
    #[serde(skip)]
    notes_name: &'static str,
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
            notes_component: setup::upgrade_changelog::component_for(target),
            notes_name: target
                .component
                .display_name()
                .unwrap_or(target.component.label()),
            target: target.label(),
            module_id: target.module_id(),
            from,
            to,
            reason,
        }
    }
}

/// How an upgrade runs: a person at a terminal, or a process of its own that
/// only writes down what it does.
#[derive(Clone, Copy)]
struct Applying<'a> {
    run: Option<&'a UpdateRun>,
    /// The plan that the person approved in the app. The run asks nothing.
    approved: Option<&'a str>,
    look_before_vault: bool,
    unattended: bool,
}

pub(super) async fn upgrade_command(
    executable: &Path,
    subc: Option<&Path>,
    options: Options,
    undo: Option<Undo>,
) -> Result<(), CkError> {
    // A script that reads what an update would bring gets only that.
    let only_looks = options.check || options.dry_run;
    let terminal = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let _progress = elapsed::wanted(options.json, only_looks, terminal)
        .then(|| elapsed::TerminalWait::start(super::ck_terminal_confirm::is_asking))
        .flatten();
    let _waiting = elapsed::step("the update to get ready");
    if let Some(undo) = undo {
        let _waiting = elapsed::step("the earlier versions and files to be put back");
        let restores = matches!(undo, Undo::Restore);
        let result = undo_command::run(subc, undo, options.json).await;
        if restores {
            super::app_cli::tell_service(subc).await;
        }
        return result;
    }
    if !options.check && !options.dry_run {
        subc_core::restore::refuse_program_change(subc, false)
            .await
            .map_err(CkError::rejected)?;
    }
    if let Some(held) = subc_core::machine::look(subc).await {
        // An update can be what repairs this, so it stays possible.
        out(options).line(held.line());
    }
    let mut report = Report::default();
    let mut running = None;
    let look_before_vault = !options.check
        && !options.dry_run
        && tokio::task::block_in_place(planning::may_refuse_edit_before_approval);
    let result = if let Some(old) = setup::macos_too_old() {
        out(options).line(old.for_update());
        if options.dry_run {
            report.review = Some(Err(old.update_error()));
        }
        report.unsupported = Some(old);
        Err(CkError::RenderedExit { exit_code: 1 })
    } else if options.check || options.dry_run {
        look(executable, subc, options, &mut report).await
    } else if let Err(refusal) = open_vault_unless_checking_edit(subc, look_before_vault).await {
        Err(refusal)
    } else {
        match stream::begin() {
            Some(Begin::Running(seen)) => {
                running = Some((seen.run.run_id.clone(), seen.run.can_stop));
                eprintln!(
                    "{} `ck upgrade --follow {}` shows it.",
                    update_run::running_sentence(),
                    seen.run.run_id
                );
                Err(CkError::RenderedExit { exit_code: 1 })
            }
            begun => {
                let run = match begun {
                    Some(Begin::Started(run)) => Some(run),
                    _ => None,
                };
                let applying = Applying {
                    run: run.as_ref(),
                    approved: None,
                    look_before_vault,
                    unattended: false,
                };
                apply(executable, subc, options, &mut report, applying).await
            }
        }
    };
    if report.hand_over {
        // The run of this process has ended, and its lock is free by now.
        return hand_over(executable);
    }
    if options.json {
        let mut output = answer(
            report.backup,
            report.backup_bytes,
            &report.left_stopped,
            &report.needs_approval,
            report.review,
            running
                .as_ref()
                .map(|(id, can_stop)| (id.as_str(), *can_stop)),
        );
        if options.check && output.get("error").is_none() {
            output["updates"] = serde_json::json!(report.updates);
        }
        if !report.not_running.is_empty() {
            output["not_running"] = serde_json::json!(report.not_running);
        }
        if !report.still_to_do.is_empty() {
            output["still_to_do"] = serde_json::json!(report.still_to_do);
        }
        if let Some(old) = &report.unsupported {
            output["error"] = old.update_error();
        }
        if let Some(hub_step) = report.hub_step {
            output["hub_step"] = serde_json::json!(hub_step);
        }
        println!("{output}");
    }
    result
}

/// Set for the `ck` that goes on with an update after a recovery has replaced the
/// one that began it. That happens once, so the two can't go on for ever.
const HANDED_OVER: &str = "CK_UPGRADE_HANDED_OVER";

/// Whether the recovery exchanged the file of this program, which was `before`.
/// The program that lies there now fits the other parts, so it does the rest.
fn replaced_by_recovery(executable: &Path, before: Option<&str>) -> bool {
    // Started under the name `ckni`, this program never asks anything. The `ck`
    // that would take over could ask.
    let ckni = env::args_os()
        .next()
        .is_some_and(|name| super::invoked_as_ckni(Path::new(&name)));
    let now = setup::destination_inode(executable).ok();
    !ckni
        && env::var_os(HANDED_OVER).is_none()
        && before.is_some()
        && now.is_some()
        && now.as_deref() != before
}

/// Run the same command again, with the `ck` that lies on the disk now.
fn hand_over(executable: &Path) -> Result<(), CkError> {
    let mut command = std::process::Command::new(executable);
    command.args(env::args_os().skip(1)).env(HANDED_OVER, "1");
    super::ck_external::become_program(command)
}

/// Get a locked vault open before the run begins, if a person can enter its
/// password.
async fn open_vault(subc: Option<&Path>) -> Result<(), CkError> {
    let _pause = elapsed::pause();
    let prompt = vault_lock::upgrade_prompt();
    match vault_lock::open(subc, prompt.as_ref(), None).await {
        Ok(_) => Ok(()),
        Err(vault_lock::Refusal::Say(sentence) | vault_lock::Refusal::Reported(sentence, _)) => {
            Err(CkError::rejected(sentence))
        }
        Err(vault_lock::Refusal::Unanswered) => Err(CkError::rejected(vault_lock::locked())),
    }
}

async fn open_vault_unless_checking_edit(
    subc: Option<&Path>,
    look_before_vault: bool,
) -> Result<(), CkError> {
    if look_before_vault {
        Ok(())
    } else {
        open_vault(subc).await
    }
}

/// Upgrade, then clean up and tell the service, whatever came out.
async fn apply(
    executable: &Path,
    subc: Option<&Path>,
    options: Options,
    report: &mut Report,
    applying: Applying<'_>,
) -> Result<(), CkError> {
    let _waiting = elapsed::step("the update to finish");
    let keeper = setup::keeper::start(subc, applying.run, |token| {
        ["upgrade", super::stack_cli::apart::DETACHED, token]
            .map(OsString::from)
            .to_vec()
    });
    // Every window shows that an update runs, also one from a terminal.
    if let Some(run) = applying.run {
        let _ = while_planning(Some(run), super::app_cli::tell_service(subc)).await;
        if let Some(line) = setup::unreadable_macos() {
            run.log(&line);
        }
    }
    let result = apply_command(executable, subc, options, report, applying).await;
    keeper.let_go();
    if let Some(run) = applying.run.filter(|run| !run.has_ended()) {
        let detail = result.as_ref().err().map(ToString::to_string);
        run.stop_unfinished(detail.as_deref());
    }
    if applying.run.is_some_and(UpdateRun::stop_requested) {
        if !options.json {
            println!("{}", update_run::STOPPED_SENTENCE);
        }
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            super::app_cli::tell_service(subc),
        )
        .await;
        return Err(CkError::RenderedExit { exit_code: 1 });
    }
    if result.is_ok() || report.finished_record {
        let _waiting = elapsed::step("the check of saved updates");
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
    super::app_cli::tell_service(subc).await;
    result
}

pub(super) async fn keeper_invocation(argv: &[OsString]) -> Option<i32> {
    let [_, upgrade, detached, token] = argv else {
        return None;
    };
    if upgrade != "upgrade" || detached != super::stack_cli::apart::DETACHED {
        return None;
    }
    let token = token
        .to_str()
        .filter(|token| setup::keeper::is_token(token))?
        .to_owned();
    let runtime = tokio::runtime::Handle::current();
    let outcome = tokio::task::spawn_blocking(move || {
        setup::keeper::run(&token, |connection| {
            runtime.block_on(vault_lock::look(connection)).is_closed()
        })
    })
    .await;
    if let Err(error) = outcome
        .map_err(|error| error.to_string())
        .and_then(|result| result)
    {
        tracing::debug!(%error, "install recovery was left to the next command");
    }
    Some(0)
}

/// A read-only planning request may wait on the network or on the service.
/// In-flight installer work instead returns through its own cleanup path.
async fn while_planning<T>(
    run: Option<&UpdateRun>,
    work: impl std::future::Future<Output = T>,
) -> Result<T, CkError> {
    tokio::select! {
        biased;
        () = UpdateRun::until_stopped(run) => Err(CkError::RenderedExit { exit_code: 1 }),
        result = work => Ok(result),
    }
}

fn out(options: Options) -> Out {
    if options.json {
        Out::Stderr
    } else {
        Out::Terminal
    }
}

/// The review of the update that `ck upgrade` would do now, for setup: the
/// `plan` of `ck --json upgrade --dry-run`, or its `error`. It prints nothing.
pub(super) async fn review(executable: &Path, subc: Option<&Path>) -> Result<Value, Value> {
    let install = setup::current_install().ok_or_else(|| plan_error("discovery_failed", ""))?;
    if let Some(unfinished) = setup::unfinished(&install).ok().flatten() {
        return Err(unfinished.error());
    }
    // Not the list of an earlier check: setup has just read the newest one.
    let source = setup::IndexReleaseSource::from_environment(setup::TARGET_CHECK_BUDGET);
    let planned = planning::plan(&Request {
        executable,
        subc,
        check: false,
        read_only: true,
        out: Out::Nobody,
        source: &source,
        run: None,
        authorization: None,
    })
    .await;
    match planned {
        Ok(Planning::Planned(planned)) => review_of(&planned, 0).await.unwrap_or_else(|error| {
            tracing::debug!(%error, "no plan");
            Err(plan_error("discovery_failed", ""))
        }),
        Ok(Planning::Recovered { .. }) => unreachable!("a read-only plan recovers nothing"),
        Err(stopped) => {
            let mut error = plan_error(stopped.code, &stopped.detail);
            // The technical cause goes into setup's log.
            error["detail"] = serde_json::json!(stopped.detail);
            Err(error)
        }
    }
}

/// `--check` and `--dry-run`.
async fn look(
    executable: &Path,
    subc: Option<&Path>,
    options: Options,
    summary: &mut Report,
) -> Result<(), CkError> {
    let Options {
        check,
        changes,
        verbose,
        dry_run,
        json,
        ..
    } = options;
    let out = out(options);
    let cache = setup::UpdateCache::from_environment();
    let review = dry_run && json;
    if let Some(install) = setup::current_install().filter(|_| check || review) {
        let error = match setup::unfinished(&install) {
            Ok(None) => None,
            Ok(Some(unfinished)) => Some((unfinished.sentence().to_owned(), unfinished.error())),
            Err(error) => Some((error.clone(), plan_error("discovery_failed", &error))),
        };
        if let Some((sentence, error)) = error {
            out.line(&sentence);
            summary.review = Some(Err(error));
            return Err(CkError::RenderedExit { exit_code: 1 });
        }
    }
    // The person looks at this right after a check, so it needn't download the list again.
    let source = setup::current_install()
        .filter(|_| review)
        .map(|install| setup::IndexReleaseSource::for_review(&cache, &install))
        .unwrap_or_else(|| setup::IndexReleaseSource::from_environment(setup::TARGET_CHECK_BUDGET));
    let planned = planning::plan(&Request {
        executable,
        subc,
        check,
        read_only: true,
        out,
        source: &source,
        run: None,
        authorization: None,
    })
    .await;
    let planned = match planned {
        Ok(Planning::Planned(planned)) => planned,
        Ok(Planning::Recovered { .. }) => unreachable!("a read-only plan recovers nothing"),
        Err(stopped) => {
            if review {
                tracing::debug!(detail = %stopped.detail, "no plan");
                summary.review = Some(Err(plan_error(stopped.code, &stopped.detail)));
            }
            return Err(*stopped.error);
        }
    };
    summary.backup_bytes = planned.backup.bytes;
    if review {
        summary.review = Some(review_of(&planned, source.checked_at_ms(&cache)).await?);
    }
    let in_place = dry_run && goes_in_place(&planned);
    let off = off_after(&planned, in_place);
    let Planned {
        plan,
        index,
        observed,
        discovered,
        waiting,
        chrome,
        backup,
        connection,
        ..
    } = *planned;
    if dry_run {
        let connection = connection.as_deref();
        if tokio::task::block_in_place(|| backup.review(connection)).finishes_last {
            out.line(FINISHES_LAST);
        }
        out.line(plan.render_with_off_modules(&off.stay_off));
        for module in off.start_again {
            out.line(format_args!(
                "{module} will start again because CortexKit will restart."
            ));
        }
        if in_place {
            out.line("Your chats go on while CortexKit changes to the new version.");
        }
        for part in &waiting {
            out.line(&part.sentence);
        }
        summary.left_stopped = off.stay_off;
        summary.needs_approval = waiting;
        out.line(format_args!("Backup size: {} bytes.", backup.bytes));
        return if plan.is_authorized() {
            Ok(())
        } else {
            Err(CkError::RenderedExit { exit_code: 1 })
        };
    }
    show_notes_or_refusal(&plan, &observed, verbose, out)?;
    if let Some(note) = chrome.and_then(|chrome| chrome.check_note()) {
        out.line(note.in_terminal());
        summary.still_to_do.push(note);
    }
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
    let mut notes = Default::default();
    let app = setup::waiting_app::ready_notice();
    if updates.is_empty() && app.is_none() {
        out.line(upgrade_current_summary(&discovered));
    } else {
        if !json {
            notes = changes::read(&index, &updates).await;
        }
        for update in &updates {
            out.line(format_args!(
                "{}. Run ck upgrade.",
                setup::version_transition(update.target, &update.from, &update.to)
            ));
        }
    }
    if let Some(app) = app {
        out.line(app);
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
        updates.sort_by_key(|update| {
            observed
                .roster
                .iter()
                .find(|target| target.label() == update.target)
                .and_then(|target| plan.work_order(*target))
                .unwrap_or(usize::MAX)
        });
    }
    out.text(setup::text::print_verbose_outcomes(&plan.outcomes, verbose));
    out.line(format_args!("Backup size: {} bytes.", backup.bytes));
    if json {
        summary.updates = updates;
    } else {
        out.text(changes::render(&updates, notes, changes));
    }
    Ok(())
}

/// Whether the running service hands over to its new version and doesn't stop.
fn goes_in_place(planned: &Planned) -> bool {
    let connection = planned.connection.as_deref();
    tokio::task::block_in_place(|| {
        setup::replaces_service_in_place(
            &planned.plan,
            &planned.discovered,
            &planned.index,
            connection,
            in_place(connection),
        )
    })
}

/// Which modules that are off now stay off. Only a real start of the service
/// starts those again that somebody stopped for the time being.
fn off_after(planned: &Planned, in_place: bool) -> OffModules {
    let mut off = planned.off.clone();
    if in_place {
        off.stay_off.append(&mut off.start_again);
    }
    off
}

/// The `plan` of a dry run, or its `error`.
async fn review_of(planned: &Planned, checked_at_ms: u64) -> Result<Result<Value, Value>, CkError> {
    let preview = match &planned.preview {
        Ok(preview) => preview,
        Err((code, detail)) => {
            tracing::debug!(%detail, "no plan");
            return Ok(Err(plan_error(code, detail)));
        }
    };
    let changes = mutates(&planned.plan);
    // Both questions go to the service and wait for it.
    let (backup, asks) = tokio::task::block_in_place(|| {
        let connection = planned.connection.as_deref();
        (
            planned.backup.review(connection),
            changes && confirms_module_control(connection),
        )
    });
    let in_place = goes_in_place(planned);
    if let Some((_, detail)) = &backup.refusal {
        tracing::debug!(%detail, "no backup is possible");
    }
    Ok(Ok(preview.plan(
        checked_at_ms,
        &backup,
        &off_after(planned, in_place),
        ServiceStep {
            asks,
            asks_again: asks && (in_place || restarts_modules_after_the_service(&planned.plan)),
            in_place,
        },
    )))
}

fn show_notes_or_refusal(
    plan: &setup::UpgradePlan,
    observed: &setup::UpgradeObserved,
    verbose: bool,
    out: Out,
) -> Result<(), CkError> {
    if verbose {
        if let Some(leftovers) = setup::upgrade_retired_notice() {
            out.line(leftovers);
        }
    }
    for outcome in &plan.outcomes {
        if let setup::PlanOutcome::SetupNote { message } = outcome {
            out.line(message);
        }
    }
    if let Some(sentence) = &observed.app_needs_newer_system {
        out.line(sentence);
    }
    if let Some(message) = setup::text::upgrade_plan_refusal(plan) {
        out.line(message);
        out.text(setup::text::print_verbose_outcomes(&plan.outcomes, verbose));
        return Err(CkError::RenderedExit { exit_code: 1 });
    }
    Ok(())
}

fn mutates(plan: &setup::UpgradePlan) -> bool {
    plan.operations.iter().any(setup::UpgradeOperation::mutates)
}

/// Look at the plan before the first question, so that a run says what it is
/// about, and so that nobody approves a plan that can't be done. The answer says
/// whether the run has a plan by now. `Err` means that the run has ended.
async fn introduce(
    run: &UpdateRun,
    approved: Option<&str>,
    request: &Request<'_>,
    backup: Option<bool>,
) -> Result<bool, CkError> {
    // What an earlier command left has to be finished or undone first. Until
    // then nothing can be planned, and that needs the person's approval.
    let left = setup::current_install()
        .and_then(|install| setup::unfinished(&install).ok())
        .flatten();
    if let Some(left) = left {
        run.set_recovering(matches!(left, setup::Unfinished::CutOff(_)));
        run.start(approved.or(left.plan_digest()), None);
        return Ok(false);
    }
    if approved.is_none() {
        // A person at a terminal waits for the install lock first, as ever, and
        // the plan is made after that.
        return Ok(false);
    }
    let planned = planning::plan(&Request {
        read_only: true,
        out: Out::Nobody,
        run: Some(run),
        authorization: None,
        ..*request
    })
    .await;
    let planned = match planned {
        Ok(Planning::Planned(planned)) => planned,
        Ok(Planning::Recovered { .. }) => unreachable!("a read-only plan recovers nothing"),
        Err(stopped) => {
            run.start(approved, None);
            return refuse_unplanned(run, approved, stopped.code, &stopped.detail).map(|()| true);
        }
    };
    settle(run, approved, &planned, backup, None).map(|()| true)
}

/// End a run that has no plan. A command at a terminal says it in its own words.
fn refuse_unplanned(
    run: &UpdateRun,
    approved: Option<&str>,
    code: &str,
    detail: &str,
) -> Result<(), CkError> {
    if approved.is_none() {
        return Ok(());
    }
    run.stop_unplanned(code, detail);
    Err(CkError::RenderedExit { exit_code: 2 })
}

/// Tell the reader of a run that the app stays out of its plan, because the new
/// version can't run on this computer.
fn note_app(run: &UpdateRun, planned: &Planned) {
    if let Some(sentence) = &planned.observed.app_needs_newer_system {
        run.notice_app_system(sentence);
    }
}

/// Write down the plan of a run, if it is the approved one and can be done.
fn settle(
    run: &UpdateRun,
    approved: Option<&str>,
    planned: &Planned,
    backup: Option<bool>,
    recovered: Option<setup::Recovered>,
) -> Result<(), CkError> {
    let preview = match &planned.preview {
        Ok(preview) => preview,
        Err((code, detail)) => {
            run.start(approved, None);
            return refuse_unplanned(run, approved, code, detail);
        }
    };
    run.start(
        Some(approved.unwrap_or(&preview.digest)),
        preview.version.as_deref(),
    );
    let Some(approved) = approved else {
        run.plan(preview);
        if mutates(&planned.plan) {
            note_app(run, planned);
        }
        return Ok(());
    };
    if preview.digest != approved {
        run.stop_stale(recovered);
        return Err(CkError::RenderedExit { exit_code: 2 });
    }
    run.plan(preview);
    if !mutates(&planned.plan) && planned.chrome.is_none() {
        if let Some(hold) = &planned.hold {
            hold.discard_first_app_for_run(run)
                .map_err(CkError::rejected)?;
        }
        run.up_to_date_after_retry(
            planned.observed.app_needs_newer_system.as_deref(),
            planned.connection.as_deref(),
        );
        return Err(CkError::RenderedExit { exit_code: 0 });
    }
    note_app(run, planned);
    if backup == Some(true) && mutates(&planned.plan) {
        let connection = planned.connection.as_deref();
        let review = tokio::task::block_in_place(|| planned.backup.review(connection));
        if let Some((sentence, detail)) = &review.refusal {
            run.stop(
                "backup_not_possible",
                sentence,
                false,
                Some(detail),
                review.refusal_cause().with_started("no"),
            );
            return Err(CkError::RenderedExit { exit_code: 2 });
        }
    }
    Ok(())
}

async fn apply_command(
    executable: &Path,
    subc: Option<&Path>,
    options: Options,
    summary: &mut Report,
    applying: Applying<'_>,
) -> Result<(), CkError> {
    let Options {
        verbose,
        backup: flag,
        json,
        ..
    } = options;
    let Applying {
        run,
        approved,
        look_before_vault,
        unattended,
    } = applying;
    let may_ask_for_app = approved.is_none() && std::io::IsTerminal::is_terminal(&std::io::stdin());
    let out = out(options);
    if let Some(run) = run.filter(|_| unattended) {
        refuse_unattended_policy(run, subc)?;
        if setup::current_install()
            .is_some_and(|root| !matches!(setup::unfinished(&root), Ok(None)))
        {
            return Err(end_unattended(
                run,
                "unfinished",
                "An interrupted update or Setup has to be finished on the computer itself first.",
            ));
        }
        if let Err(sentence) = subc_core::restore::refuse_program_change(subc, false).await {
            return Err(end_unattended(run, "restore_running", &sentence));
        }
    }
    if let (Some(run), Some(approved)) = (run, approved) {
        // Nobody is there to enter the password.
        let (vault, origin) = while_planning(Some(run), vault_lock::look_with_causes(subc)).await?;
        if vault == vault_lock::Vault::PasswordNeeded {
            run.start(Some(approved), None);
            // The app shows this sentence, and shows no backticks.
            let sentence = vault_lock::locked().replace('`', "");
            let causes = origin.unwrap_or_else(|| {
                subc_core::causes::one(
                    subc_core::causes::new(subc_core::causes::setup::VAULT_WAITS_FOR_PASSWORD)
                        .with_started("no"),
                )
            });
            run.error("vault_locked", &sentence, true, None, &causes);
            run.end(&update_run::Outcome::new(
                2,
                subc_control::UpdateRunResult::Failed,
            ));
            return Err(CkError::RenderedExit { exit_code: 2 });
        }
    }
    let source = setup::IndexReleaseSource::from_environment(setup::TARGET_CHECK_BUDGET)
        .with_update_run(run);
    let request = Request {
        executable,
        subc,
        check: false,
        read_only: false,
        out,
        source: &source,
        run,
        authorization: None,
    };
    if look_before_vault {
        planning::refuse_edit_before_approval(&request).await?;
        open_vault(subc).await?;
    }
    let introduced = match run {
        Some(run) => introduce(run, approved, &request, flag).await?,
        None => true,
    };
    let running = setup::destination_inode(executable).ok();
    let mut planning = {
        let _waiting = elapsed::step("the check of what to update");
        planning::plan(&request).await
    };
    if let Some(run) = run {
        run.check_stop().map_err(CkError::rejected)?;
    }
    let mut recovered = None;
    // What the person has read about that already.
    let mut said = None;
    if let Ok(Planning::Recovered {
        backup,
        recovered: end,
        authorization,
    }) = &mut planning
    {
        recovered = *end;
        said = end.map(|end| end.sentence(true));
        summary.backup = *backup;
        if approved.is_none() && replaced_by_recovery(executable, running.as_deref()) {
            if let Some(run) = run {
                run.stop(
                    "recovered",
                    "The last update was cut off and is in order again. The update goes on as a new run.",
                    false,
                    None,
                    subc_core::causes::new(subc_core::causes::setup::UPDATE_RECOVERED).with_started("yes"),
                );
            }
            summary.hand_over = true;
            return Ok(());
        }
        // With an approved plan, the comparison below notices it if the recovery
        // changed what there is to update.
        let again = Request {
            authorization: authorization.take(),
            ..request
        };
        if let Some(run) = run {
            run.set_recovering(false);
        }
        let _waiting = elapsed::step("the check of what to update");
        planning = planning::plan(&again).await;
    }
    if let (Some(run), Ok(Planning::Planned(planned)), false) = (run, &planning, introduced) {
        run.set_recovering(false);
        recovered = recovered.or(planned.recovered);
        said = said.or(planned.recovered.map(|end| end.sentence(false)));
        settle(run, approved, planned, flag, recovered)?;
        if let Some(said) = &said {
            run.notice(said);
        }
    }
    if let (Some(run), Ok(Planning::Planned(planned))) = (run, &planning) {
        if planned.completed {
            run.notice(update_run::FINISHING_LAST);
        }
    }
    let planned = match planning {
        Ok(Planning::Planned(planned)) => planned,
        Ok(Planning::Recovered { backup, .. }) => {
            summary.backup |= backup;
            if let Some(run) = run {
                run.stop(
                    "recovered",
                    "An earlier update that was cut off was finished or undone first. Start the update again.",
                    true,
                    None,
                    subc_core::causes::new(subc_core::causes::setup::UPDATE_RECOVERED).with_started("yes"),
                );
            }
            out.line("Run `ck upgrade` again to continue.");
            return Ok(());
        }
        Err(stopped) => {
            // Without an introduction, the file doesn't say yet why there is no
            // plan. The reason isn't about the list if the run got no further
            // than the lock, the approval or the recovery.
            if let Some(run) = run.filter(|_| {
                (!introduced && stopped.code != "discovery_failed")
                    || stopped.code == setup::upgrade_service::UNMANAGED_SERVICE
                    || stopped.code == setup::upgrade_service::EDITED_DEFINITION
            }) {
                run.stop_unplanned(stopped.code, &stopped.detail);
            }
            return Err(*stopped.error);
        }
    };
    let off = off_after(&planned, goes_in_place(&planned));
    let Planned {
        hold: install_hold,
        authorization,
        connection: connection_path,
        discovered,
        index,
        observed,
        plan,
        off: _,
        waiting,
        chrome,
        has_vault,
        backup: backup_plan,
        preview,
        recovered: _,
        completed: _,
    } = *planned;
    let has_devices = discovered
        .iter()
        .any(|found| found.target.component == setup::Component::Callosum);
    let person_stopped = authorization
        .as_ref()
        .is_some_and(|(decision, _)| decision.person_stopped());
    summary.backup_bytes = backup_plan.bytes;
    show_notes_or_refusal(&plan, &observed, verbose, out)?;
    let preview = preview.ok();
    if let (Some(run), Some(approved)) = (run, approved) {
        if preview.as_ref().map(|preview| preview.digest.as_str()) != Some(approved) {
            run.stop_stale(recovered);
            return Err(CkError::RenderedExit { exit_code: 2 });
        }
    }
    if !mutates(&plan) && chrome.is_none() {
        setup::SystemUpgradeBackend::publish_without_upgrade_for_run(&index, run)
            .map_err(CkError::rejected)?;
        let app = setup::with_upgrade_output(json, || {
            setup::waiting_app::place_after_upgrade_with_prompt(run, may_ask_for_app)
        });
        let ready = setup::waiting_app::ready_notice();
        if ready.is_none() {
            out.line(upgrade_current_summary(&discovered));
        }
        if let Some(app) = app.or(ready) {
            out.line(app);
        }
        if let Some(run) = run {
            run.check_stop().map_err(CkError::rejected)?;
        }
        out.text(setup::text::print_verbose_outcomes(&plan.outcomes, verbose));
        out.line(format_args!("Backup size: {} bytes.", backup_plan.bytes));
        if let Some(hold) = &install_hold {
            if let Some(run) = run {
                hold.discard_first_app_for_run(run)
                    .map_err(CkError::rejected)?;
            }
            hold.clear_downloads();
        }
        drop(install_hold);
        let mut allowed = Ok(());
        let hub = ck_hub_setup::run_automatic_guarded(
            subc,
            has_vault,
            has_devices,
            json,
            || {},
            || {
                allowed = run.map_or(Ok(()), UpdateRun::before_change);
                allowed.is_ok()
            },
        );
        summary.hub_step = while_planning(run, hub).await?;
        allowed.map_err(CkError::rejected)?;
        if !person_stopped {
            protect(subc, summary, run, out);
        }
        if let Some(run) = run {
            run.up_to_date_after_retry(
                observed.app_needs_newer_system.as_deref(),
                connection_path.as_deref(),
            );
        }
        return Ok(());
    }

    for module in &off.stay_off {
        out.line(format_args!("{module} will be left stopped."));
    }
    for module in &off.start_again {
        out.line(format_args!(
            "{module} will start again because CortexKit will restart."
        ));
    }
    for part in &waiting {
        out.line(&part.sentence);
    }

    #[cfg(feature = "test-support")]
    if env::var_os("CK_TEST_UPGRADE_APPLY_OK").is_some() {
        for outcome in &plan.outcomes {
            if let setup::PlanOutcome::UpgradeAvailable {
                target, from, to, ..
            } = outcome
            {
                out.line(setup::upgraded_line(*target, from, to));
            }
        }
        out.line("Done.");
        if person_stopped {
            out.line(setup::protected::NEXT_START);
        }
        out.text(setup::text::print_verbose_outcomes(&plan.outcomes, verbose));
        drop(install_hold);
        summary.hub_step = ck_hub_setup::run_automatic(subc, has_vault, has_devices, json).await;
        return Ok(());
    }

    let backup_plan = std::sync::Arc::new(backup_plan);
    let use_backup = if backup_plan.changes_install() {
        let _waiting = elapsed::step("the check of what to save");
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
            Ok(()) => {
                let _pause = elapsed::pause();
                backup::choose(&backup_plan, flag, open, run)?
            }
            Err(reason) => {
                backup::require_backup_consent(flag, open, &reason)?;
                out.line(format_args!("Upgrading without a backup: {reason}"));
                false
            }
        }
    } else {
        false
    };
    let mut recorder = run.zip(preview.as_ref()).map(|(run, preview)| {
        Recorder::new(run.clone(), &plan, preview)
            .holds_app(observed.app_needs_newer_system.is_some())
    });
    let mut backend = setup::SystemUpgradeBackend::new(
        executable,
        connection_path.clone(),
        discovered.clone(),
        index.clone(),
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
        backend.set_in_place(in_place(connection_path.as_deref()));
    }
    backend.set_supervised_modules(observed.supervised_modules.clone());
    backend.set_data_changes(&backup_plan, use_backup);
    if approved.is_some() {
        backend.set_unattended();
    }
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
    // Everything is downloaded before anything changes.
    let downloads = preview.as_ref().map_or(Ok(None), |preview| {
        let _waiting = elapsed::step("the downloads to finish");
        if let Some(run) = run.filter(|_| !preview.parts.is_empty()) {
            run.phase(Phase::Download(preview.parts.len()));
        }
        let sizes = preview.parts.iter().map(|part| part.download_bytes());
        let mut progress = (!json).then(|| progress::Downloads::at_stdout(sizes));
        let downloads = setup::prefetch_for_run(preview, run, &mut |seen| match seen {
            setup::Downloading::Part { part, done, total } => {
                if let Some(recorder) = &mut recorder {
                    recorder.downloading(part, done, total);
                }
                if let Some(progress) = &mut progress {
                    progress.part(part, done, total);
                }
            }
            setup::Downloading::StandsStill(sentence) => {
                if let Some(run) = run {
                    run.notice(sentence);
                }
                if let Some(progress) = &mut progress {
                    progress.say(sentence);
                }
            }
        });
        if let Some(progress) = progress {
            progress.end(downloads.is_ok());
        }
        downloads.map(Some)
    });
    if let Some(run) = run {
        run.check_stop().map_err(CkError::rejected)?;
        if unattended {
            refuse_unattended_policy(run, connection_path.as_deref())?;
        }
    }
    // Then the service says which new programs it will start, before the first
    // module stops.
    let downloads = downloads.and_then(|downloads| {
        let _waiting = elapsed::step("the check of which new programs can start");
        let checked = setup::with_upgrade_output(json, || backend.check_programs(&plan, &observed));
        checked.map(|()| downloads)
    });
    let backup_plan = if backend.leaves_out_for_good(&plan) {
        // A backup of what stays as it is would only be in the way of an undo.
        let plan = backend.without_refused(&plan);
        let connection = connection_path.as_deref();
        let smaller = setup::plan_backup(&plan, &discovered, &index, connection, false);
        std::sync::Arc::new(smaller.map_err(CkError::rejected)?)
    } else {
        backup_plan
    };
    let mut refreshed = setup::upgrade_chrome::Refreshed::default();
    let (execution, backend) = match downloads {
        Err(failure) => (
            setup::BackupExecution {
                result: Err(*failure),
                recorded: false,
                finished_ms: None,
                update_id: None,
            },
            backend,
        ),
        Ok(downloads) => {
            let _waiting = elapsed::step("the update and its backup");
            {
                let _waiting = elapsed::step("the check of the Credential Vault");
                backend
                    .check_vault_before_replacement(&plan, run)
                    .map_err(CkError::rejected)?;
            }
            if let Some(recorder) = &mut recorder {
                recorder.downloaded_before();
            }
            let mut display = (!json && use_backup).then(progress::Backup::at_stdout);
            let execution = UpdateRun::with_installer_output(run, json, || {
                let progress = move |event| {
                    if let Some(display) = &mut display {
                        display.progress(event);
                    }
                };
                backup_plan.apply_with_progress(
                    connection_path.as_deref(),
                    use_backup,
                    run,
                    progress,
                    || {
                        let mut record = |event| {
                            if let Some(recorder) = &mut recorder {
                                recorder.event(&event);
                            }
                        };
                        let digest = preview.as_ref().map(|preview| preview.digest.as_str());
                        let (result, mut backend) = setup::with_plan_digest(digest, || {
                            setup::wizard::execute_reported(&plan, backend, &mut record)
                        });
                        let published = match &result {
                            Ok(_) => backend.finish_index_publication(),
                            Err(_) => Ok(()),
                        };
                        if published.is_ok() {
                            backend.finish_menu_upgrade(&plan, &result);
                        }
                        (published.map(|()| result), backend)
                    },
                )
            })
            .map_err(CkError::rejected)?;
            let setup::BackupExecution {
                result: (result, backend),
                recorded,
                finished_ms,
                update_id,
            } = execution;
            let result = result.map_err(CkError::rejected)?;
            if let Some(chrome) = &chrome {
                if result
                    .as_ref()
                    .is_ok_and(|report| !report.nothing_changed() || report.app_failure().is_none())
                {
                    refreshed = tokio::task::block_in_place(|| chrome.after_commit());
                }
            }
            drop(downloads);
            (
                setup::BackupExecution {
                    result,
                    recorded,
                    finished_ms,
                    update_id,
                },
                backend,
            )
        }
    };
    let result = execution.result;
    if let (Some(run), Some(line)) = (run, backend.removed_nvidia_part()) {
        run.notice(line);
    }
    summary.backup |= execution.recorded;
    let finished = execution.finished_ms;
    summary.finished_record = finished.is_some();
    if let Some(recorder) = &mut recorder {
        let report = result.as_ref().unwrap_or_else(|failure| &failure.report);
        recorder.stays_off(report.left_stopped());
    }
    // Whether an undo would be refused is asked only now, at the end: a new program
    // records which stored data the old one can't read only when it starts.
    let undo_refusal = || finished.and(setup::undo_refusal(execution.update_id.as_deref()));
    let finish_run =
        |result: &Result<setup::UpgradeExecutionReport, setup::UpgradeExecutionFailure>,
         recorder: Option<Recorder>,
         backend: &mut setup::SystemUpgradeBackend,
         undo_refused: bool| {
            if let Some(mut recorder) = recorder {
                recorder.chrome_refreshed(&refreshed);
                let own = execution
                    .update_id
                    .clone()
                    .zip(finished)
                    .filter(|_| !undo_refused);
                let undo = if result.is_ok() && !undo_refused {
                    run.and_then(|run| run.finished_undo(connection_path.as_deref(), own))
                } else {
                    own
                };
                let (id, when) = undo.unzip();
                let code = recorder.finish(result, backend, id, when);
                // Whoever started the run gets its exit code from its last line.
                tracing::debug!(code, "the update has ended");
            }
        };
    let mut backend = backend;
    match &result {
        Ok(report) => {
            let nothing_changed = report.nothing_changed() && !refreshed.changed;
            summary
                .left_stopped
                .extend(report.left_stopped().map(str::to_owned));
            summary.needs_approval = report.needs_approval().to_vec();
            for left in report.needs_approval() {
                out.line(&left.sentence);
            }
            out.line(if nothing_changed {
                "Nothing changed."
            } else {
                "Done."
            });
            out.text(setup::text::print_verbose_outcomes(&plan.outcomes, verbose));
            if verbose {
                setup::render_execution_report(report, json);
            }
            let app_failure = report.app_failure().map(setup::wizard::app_download_failed);
            if let Some(failure) = &app_failure {
                out.line(failure);
            }
            if let Some(sentence) = report.app_needs_newer_system() {
                out.line(sentence);
            }
            if let Some(app) = setup::with_upgrade_output(json, || {
                setup::waiting_app::place_after_upgrade_with_prompt(None, may_ask_for_app)
            }) {
                out.line(app);
            }
            if let Some(waits) = backend.approve_settings_lines() {
                out.line(waits);
            }
            if refreshed.note.is_none() {
                backend.finish_downloads(report);
            }
            drop(install_hold);
            if person_stopped && !report.nothing_changed() {
                out.line(setup::protected::NEXT_START);
            }
            summary.hub_step = {
                let _waiting = elapsed::step("sharing between computers to be set up");
                ck_hub_setup::run_automatic_with(subc, has_vault, has_devices, json, || {
                    if let Some(run) = run {
                        run.phase(Phase::Sharing);
                    }
                })
                .await
            };
            if !person_stopped && app_failure.is_none() {
                protect(subc, summary, run, out);
            }
            name_not_running(report, summary, out);
            if refreshed.changed {
                out.line(setup::upgrade_chrome::RELOAD);
                if let Some(run) = run {
                    run.notice(setup::upgrade_chrome::RELOAD);
                }
            }
            if let Some(note) = &refreshed.note {
                out.line(note.in_terminal());
                summary.still_to_do.push(note.clone());
            }
            let undo_refused = undo_refusal().is_some();
            if nothing_changed {
                out.line(format_args!("Backup size: {} bytes.", backup_plan.bytes));
            }
            for sentence in setup::updates_left_for_next_ck(report, &index) {
                out.line(&sentence);
                if let Some(run) = run {
                    run.notice(&sentence);
                }
            }
            if !nothing_changed {
                if let Some(install) = setup::current_install() {
                    for sentence in setup::own_apps::pending_move_notices(&install) {
                        out.line(sentence);
                        if let Some(run) = run {
                            run.notice(sentence);
                        }
                    }
                }
            }
            name_open_apps(report, subc, run, out).await;
            finish_run(&result, recorder, &mut backend, undo_refused);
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
            summary.needs_approval = failure.report.needs_approval().to_vec();
            for left in failure.report.needs_approval() {
                out.line(&left.sentence);
            }
            // At a terminal, the steps are for the log.
            let to_log = run.filter(|_| !json && !verbose);
            match to_log {
                Some(run) => {
                    let steps = &failure.report.evidence;
                    steps.iter().for_each(|step| run.log(&step.to_string()));
                }
                None => setup::render_execution_report(&failure.report, json),
            }
            name_not_running(&failure.report, summary, out);
            let undo_refused = undo_refusal().is_some();
            let error = failure.to_string();
            drop(install_hold);
            name_open_apps(&failure.report, subc, run, out).await;
            finish_run(&result, recorder, &mut backend, undo_refused);
            let said = run
                .filter(|_| !json)
                .and_then(|run| run.failure_for_terminal(&error, verbose));
            let said = said.or_else(|| {
                if failure.stage != "download-and-verify" {
                    return None;
                }
                let sentence = setup::upgrade_preview::clock_error_sentence(&error)?;
                tracing::debug!(detail = %error, "update download failed");
                Some(if verbose {
                    format!("{sentence}\nReason: {error}")
                } else {
                    sentence
                })
            });
            Err(CkError::rejected(said.unwrap_or(error)))
        }
    }
}

fn refuse_unattended_policy(run: &UpdateRun, connection: Option<&Path>) -> Result<(), CkError> {
    use subc_core::setup::upgrade_preview::may_update_unattended;
    match tokio::task::block_in_place(|| may_update_unattended(connection)) {
        Some(true) => Ok(()),
        Some(false) => Err(end_unattended(run, "asks_there", "The computer itself asks \"Verify it's you\" before an update. Start the update there.")),
        None => Err(end_unattended(run, "not_checked_yet", "CortexKit couldn't read the safety settings on the computer. Try again there.")),
    }
}

fn end_unattended(run: &UpdateRun, code: &str, sentence: &str) -> CkError {
    let causes = subc_core::causes::one(
        subc_core::causes::new(subc_core::causes::setup::NOT_APPROVED).with_started("no"),
    );
    run.error(code, sentence, false, None, &causes);
    run.end(&update_run::Outcome::new(
        2,
        subc_control::UpdateRunResult::NothingChanged,
    ));
    CkError::RenderedExit { exit_code: 2 }
}

/// The last step of an update that went well: turn settings protection on, if
/// this is a standard installation and nobody has ever turned it off.
fn protect(subc: Option<&Path>, summary: &Report, run: Option<&UpdateRun>, out: Out) {
    if matches!(summary.hub_step, Some(ck_hub_setup::HubStep::Failed { .. })) {
        setup::presentation::log(
            "settings protection: not looked at, because a part of this update isn't finished",
        );
        return;
    }
    if let Some(line) = setup::settings_protection::turn_on_after_update_for_run(subc, run) {
        out.line(line);
        if let Some(run) = run {
            run.turned_protection_on();
        }
    }
}

/// Name the parts that don't run after the update, as before it, or that wait
/// for another part, once more at the end.
fn name_not_running(report: &setup::UpgradeExecutionReport, summary: &mut Report, out: Out) {
    summary.not_running = report.still_down().to_vec();
    for line in report.advice() {
        out.line(line);
    }
}

/// Name the person's own apps that go on with the old plugin until they start
/// again. The plugin comes with the part that is asked, so an update without that
/// part has nothing to say.
async fn name_open_apps(
    report: &setup::UpgradeExecutionReport,
    subc: Option<&Path>,
    run: Option<&UpdateRun>,
    out: Out,
) {
    if !report.replaced(setup::Component::Thalamus) {
        return;
    }
    // The update has said that it's done. This question has five seconds at most.
    let _pause = elapsed::pause();
    let log = |reason: &str| match run {
        Some(run) => run.log(reason),
        None => tracing::debug!(%reason, "own apps"),
    };
    let plugin = setup::own_apps::NextPlugin::New;
    for sentence in super::connect_cli::still_open(subc, plugin, log).await {
        out.line(&sentence);
        if let Some(run) = run {
            run.notice(&sentence);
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
