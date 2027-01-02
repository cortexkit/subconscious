//! What `ck restore` does with a run at a terminal. The service carries it out:
//! here a person only asks for something and sees how it goes.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    future::Future,
    path::Path,
    time::{Duration, Instant},
};

use cortexkit_restore::plan::Plan;
use serde_json::Value;
use subc_control::restore::{
    Cause, CauseValue, RestoreAction, RestoreBeginRequest, RestoreModuleState, RestoreRunStatus,
    RestoreStatus, RestoreStatusState, RestoreStopRequest, RestoreTodoList, RestoreTodoRow,
    RestoreUndoRequest, WAITING_FOR_VAULT,
};
use subc_control::{SupervisorEntry, SupervisorHealthStatus};

use crate::setup::presentation::alfonso_is_installed;

use super::{
    control::{explain, undo_refusal},
    drive,
    host::Local,
    journal, one_line, part_name, part_names, recovery_key, shared_refusal, Refusal, CAUSE_CATALOG,
    CAUSE_OWNER,
};

pub(super) enum Action {
    Status { id: Option<String>, json: bool },
    Continue(String),
    Stop(String),
    Undo(String),
    Dismiss(String),
    Worker(String),
}

pub(super) async fn begin(
    host: &Local,
    before_asking: fn(),
    plan: Plan,
    recovery: &recovery_key::Prompt,
) -> Result<i32, Refusal> {
    let digest = plan.canonical_digest().map_err(|_| unknown_run())?;
    before_asking();
    let reply = host
        .client
        .restore_begin(&RestoreBeginRequest::new(plan))
        .await
        .map_err(explain)?;
    if reply.plan_sha256 != digest {
        return Err(unknown_run());
    }
    crate::cli_output::println!("CortexKit is bringing the backup back. You can close this terminal: it goes on. To stop it, run ck restore --stop {}.", one_line(&reply.run));
    follow(
        host,
        &reply.run,
        Some(recovery_key::Questions::new(recovery)),
        None,
    )
    .await
}

pub(super) async fn action(
    host: &Local,
    before_asking: fn(),
    action: Action,
    recovery: &recovery_key::Prompt,
) -> Result<i32, Refusal> {
    match action {
        Action::Status { id, json } => status_command(host, id.as_deref(), json).await,
        Action::Continue(run) => {
            let status = known_run(host, &run).await?;
            let mut questions = recovery_key::Questions::new(recovery);
            if let Some(key) = continue_key(&status)? {
                questions.ask(host, &run, key, None).await?;
            }
            let undo = if status.undoing {
                Some(UndoHealth::before(host, &status).await)
            } else {
                None
            };
            resume(host, &run).await?;
            follow(host, &run, Some(questions), undo).await
        }
        Action::Stop(run) => {
            let current = known_run(host, &run).await?;
            stop(host, &run).await?;
            if current.alive {
                crate::cli_output::println!(
                    "CortexKit will stop this restore after the part it's working on."
                );
            }
            follow(host, &run, None, None).await.map(|_| 0)
        }
        Action::Undo(run) => {
            let current = known_run(host, &run).await?;
            if !current.undoing {
                // Don't announce a loss and a question when the service has nothing to take back.
                if current.state != RestoreStatusState::Running
                    && !current.can.contains(&RestoreAction::Undo)
                {
                    return Err(Refusal::new(
                        "undo_not_allowed",
                        "There is nothing that can be taken back from this restore now.",
                    ));
                }
                if current.state == RestoreStatusState::Running {
                    crate::cli_output::println!("The restore stops first.");
                    stop(host, &run).await?;
                    ended(host, &run, |_, _| ()).await?;
                }
                crate::cli_output::println!("What you've done on this computer since {} is taken back, too. It's kept for 30 days.", super::cli::date(current.started_at_ms));
                crate::cli_output::println!(
                    "Confirm it on this computer or on one of your devices."
                );
                before_asking();
            }
            let undo = UndoHealth::before(host, &current).await;
            host.client
                .restore_undo(&RestoreUndoRequest::new(run.clone()))
                .await
                .map_err(undo_refusal)?;
            follow(host, &run, None, Some(undo)).await
        }
        Action::Dismiss(run) => host
            .client
            .restore_dismiss(&run)
            .await
            .map(|_| 0)
            .map_err(explain),
        Action::Worker(run) => drive::work(host, &run).await.map(|()| 0),
    }
}

async fn status_command(host: &Local, id: Option<&str>, json: bool) -> Result<i32, Refusal> {
    let mut reply = host.client.restore_status().await.map_err(explain)?;
    let status = read_status(&reply).ok_or_else(unknown_run)?;
    let current = status
        .run
        .as_ref()
        .filter(|run| id.is_none_or(|id| id == run.run));
    let past = status
        .recent
        .iter()
        .enumerate()
        .find(|(_, run)| id.is_none_or(|id| id == run.run));
    if current.is_none() && past.is_none() && id.is_some() {
        return Err(unknown_run());
    }
    if json {
        if current.is_none() {
            // Keep fields the service added even if this version of ck doesn't know them.
            reply["run"] = past.map_or(serde_json::Value::Null, |(index, _)| {
                reply["recent"][index].clone()
            });
        }
        super::cli::emit(&reply)?;
    } else {
        let text = if let Some(run) = current {
            if run.state == RestoreStatusState::Running {
                let mut text = running_status(run, &reply["run"]);
                write_todo(&mut text, &reply["todo"], &run.run, alfonso_is_installed());
                text
            } else {
                ending(&host.root, &run.run, &status, &reply, &run.state)
            }
        } else if let Some((_, run)) = past {
            ending(&host.root, &run.run, &status, &reply, &run.state)
        } else {
            "No restore on this computer.\n".to_owned()
        };
        super::cli::write_stdout(text.as_bytes())?;
    }
    Ok(0)
}

fn running_status(run: &RestoreRunStatus, wire: &Value) -> String {
    let mut text = if run.undoing {
        "CortexKit is taking the restore back.\n".to_owned()
    } else {
        "CortexKit is bringing the backup back.\n".to_owned()
    };
    if let Some(module) = run.step.as_ref().and_then(|step| step.module.as_deref()) {
        let _ = writeln!(text, "Current part: {}.", name(module));
    }
    if let Some(summary) =
        vault_summary(run, wire).or_else(|| start_summary(run).map(|(_, summary)| summary))
    {
        let _ = writeln!(text, "{summary}");
    }
    if run.can.contains(&RestoreAction::Stop) {
        let _ = writeln!(
            text,
            "To stop it, run ck restore --stop {}.",
            one_line(&run.run)
        );
    }
    text
}

fn start_summary(run: &RestoreRunStatus) -> Option<(&str, String)> {
    let step = run.step.as_ref().filter(|step| step.phase == "start")?;
    Some((step.module.as_deref()?, one_line(run.summary.as_deref()?)))
}

fn vault_summary(run: &RestoreRunStatus, wire: &Value) -> Option<String> {
    (wire["notice"] == WAITING_FOR_VAULT)
        .then_some(run.summary.as_deref())
        .flatten()
        .map(one_line)
}

fn read_status(wire: &Value) -> Option<RestoreStatus> {
    let mut snapshot = wire.clone();
    // A bad to-do row must not hide whether the restore itself finished.
    snapshot.as_object_mut()?.remove("todo");
    serde_json::from_value(snapshot).ok()
}

fn continue_key(status: &RestoreRunStatus) -> Result<Option<recovery_key::Key>, Refusal> {
    if loss_differs(status) {
        return Err(Refusal::new("new_plan_needed", "Nothing changed on this computer. Make a new restore plan to check what would be lost now."));
    }
    let all = || causes(status).map(|(_, cause)| cause.clone()).collect();
    if let Some((_, key)) = causes(status).find(|(_, cause)| recovery_key::needed(&cause.code)) {
        let mut reason = recovery_key::needed_refusal(&key.code);
        reason.causes = all();
        return Ok(Some(recovery_key::Key::Account(reason)));
    }
    // The other parts still go on after the vault's refusal. Until they are done, an
    // answer wouldn't start the vault's part again.
    if status.state == RestoreStatusState::Running {
        return Ok(None);
    }
    Ok(causes(status).find_map(|(_, cause)| recovery_key::Key::earlier(cause, all())))
}

/// Whether the plan no longer shows all that would be lost, and nothing has changed yet.
/// Then `--continue` refuses before it asks the service.
fn loss_differs(run: &RestoreRunStatus) -> bool {
    !run.changed
        && !run.undoing
        && causes(run).any(|(_, cause)| drive::LOSS_DIFFERS.contains(&cause.code.as_str()))
}

/// Whether going on would only bring the same refusals again. As long as one part failed
/// for another reason, going on may still bring that one back.
fn needs_new_plan(run: &RestoreRunStatus) -> bool {
    let hopeless = |causes: &[Cause]| {
        causes.iter().any(|cause| {
            cause.module.as_deref() == Some(CAUSE_OWNER)
                && drive::NEEDS_NEW_PLAN.contains(&cause.code.as_str())
        })
    };
    let parts = run.modules.iter().filter_map(|row| row.causes.as_ref());
    let mut refusals = parts
        .map(|causes| causes.as_slice())
        .chain([run.causes.as_slice()])
        .filter(|causes| !causes.is_empty())
        .peekable();
    loss_differs(run) || (!run.undoing && refusals.peek().is_some() && refusals.all(hopeless))
}

async fn resume(host: &Local, run: &str) -> Result<(), Refusal> {
    host.client.restore_resume(run).await.map_err(explain)?;
    crate::cli_output::println!("The restore goes on.");
    Ok(())
}

async fn stop(host: &Local, run: &str) -> Result<(), Refusal> {
    host.client
        .restore_stop(&RestoreStopRequest::new(run.into()))
        .await
        .map(drop)
        .map_err(explain)
}

pub(super) fn hold(host: &Local) -> Result<crate::setup::InstallHold, Refusal> {
    crate::setup::InstallHold::take_if_free(&host.root.join("installer-manifest.json"), "restore")
        .ok().flatten().ok_or_else(|| Refusal::new("installer_busy", "An install, update, uninstall, or restore is already running. Wait for it before continuing."))
}

fn unknown_run() -> Refusal {
    Refusal::new(
        "run_unknown",
        "CortexKit could not find that restore. Check its restore ID.",
    )
}

async fn known_run(host: &Local, run: &str) -> Result<RestoreRunStatus, Refusal> {
    let status = host.client.restore_status().await.map_err(explain)?;
    let status: RestoreStatus = serde_json::from_value(status).map_err(|_| unknown_run())?;
    status
        .run
        .filter(|current| current.run == run)
        .ok_or_else(unknown_run)
}

/// Every reason that the run gives, with the part that it belongs to.
fn causes(run: &RestoreRunStatus) -> impl Iterator<Item = (Option<&str>, &Cause)> {
    let modules = run.modules.iter().flat_map(|row| {
        let causes = row.causes.iter().flat_map(|causes| causes.as_slice());
        causes.map(move |cause| (Some(row.module.as_str()), cause))
    });
    let whole = run
        .causes
        .iter()
        .filter(|cause| {
            !run.modules.iter().any(|row| {
                row.causes
                    .as_ref()
                    .is_some_and(|causes| causes.as_slice().contains(cause))
            })
        })
        .map(|cause| (None, cause));
    whole.chain(modules)
}

/// Show what the service says until the run isn't running any more. A service that
/// restarts goes on with the restore, so this waits for it a while.
async fn ended(
    host: &Local,
    run: &str,
    mut show: impl FnMut(&RestoreRunStatus, &Value),
) -> Result<(RestoreStatus, Value, RestoreStatusState), Refusal> {
    let lost = || {
        Refusal::new(
            "restore_interrupted",
            "CortexKit's service can't be reached now. The restore goes on when it runs again.",
        )
    };
    let mut reached = Instant::now();
    loop {
        if let Ok(mut watch) = host.client.restore_watch().await {
            while let Ok(Some(wire)) = watch.next().await {
                let Some(status) = read_status(&wire) else {
                    break;
                };
                reached = Instant::now();
                if let Some(current) = status.run.as_ref().filter(|current| current.run == run) {
                    show(current, &wire["run"]);
                    if current.state != RestoreStatusState::Running {
                        let state = current.state.clone();
                        return Ok((status, wire, state));
                    }
                } else if let Some(past) = status.recent.iter().find(|past| past.run == run) {
                    let state = past.state.clone();
                    return Ok((status, wire, state));
                } else {
                    return Err(unknown_run());
                }
            }
        }
        if reached.elapsed() > Duration::from_secs(60) {
            return Err(lost());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn follow(
    host: &Local,
    run: &str,
    mut recovery: Option<recovery_key::Questions<'_>>,
    undo: Option<UndoHealth>,
) -> Result<i32, Refusal> {
    let mut said = BTreeMap::<String, String>::new();
    let mut back = BTreeSet::new();
    let mut asked = BTreeSet::new();
    let mut waiting = None;
    let mut show = |current: &RestoreRunStatus, wire: &Value| {
        let summary = vault_summary(current, wire);
        if summary != waiting {
            if let Some(summary) = &summary {
                crate::cli_output::println!("{summary}");
            }
            waiting = summary;
        }
        if let Some((part, summary)) = start_summary(current) {
            if asked.insert(part.to_owned()) {
                crate::cli_output::println!("{summary}");
            }
        }
        let mut notes = None;
        for row in &current.modules {
            let name = name(&row.module);
            let line = match row.state {
                RestoreModuleState::Back if !current.undoing => {
                    if !back.insert(row.module.clone()) {
                        continue;
                    }
                    let notes = notes.get_or_insert_with(|| journal::place_notes(&host.root, run));
                    match notes.get(&row.module) {
                        Some(sentence) if current.state == RestoreStatusState::Running => {
                            sentence.as_ref().map(|line| of_part(&row.module, line))
                        }
                        Some(_) => None, // A note on the last watch event is printed in the ending.
                        None => Some(format!("{name} is back.")),
                    }
                }
                RestoreModuleState::AsBefore if current.undoing => {
                    Some(format!("{name} is as it was."))
                }
                _ => download_progress(row.done_bytes, row.total_bytes)
                    .map(|progress| format!("{name}: {progress}.")),
            };
            if let Some(line) = line {
                if said.insert(row.module.clone(), line.clone()).as_ref() != Some(&line) {
                    crate::cli_output::println!("{line}");
                }
            }
        }
    };
    loop {
        let (status, wire, state) = ended(host, run, &mut show).await?;
        if let (RestoreStatusState::Undone, Some(undo)) = (&state, &undo) {
            let result = undo.wait(host).await;
            if let Some(ending) = result.notice() {
                crate::cli_output::print(format_args!("{ending}"));
                return Ok(1);
            }
        }
        let ending = ending(&host.root, run, &status, &wire, &state);
        if let Some(questions) = &mut recovery {
            let current = status.run.as_ref().filter(|current| {
                current.run == run
                    && matches!(
                        state,
                        RestoreStatusState::Stopped | RestoreStatusState::Partial
                    )
            });
            let key = current.and_then(|current| continue_key(current).ok().flatten());
            if let Some(key) = key.filter(|key| questions.may_ask(key)) {
                match questions.ask(host, run, key, Some(ending.clone())).await {
                    Ok(()) => {
                        resume(host, run).await?;
                        continue;
                    }
                    Err(error) => eprintln!("{error}"),
                }
            }
        }
        crate::cli_output::print(format_args!("{ending}"));
        return Ok(i32::from(!matches!(
            state,
            RestoreStatusState::Done | RestoreStatusState::Undone
        )));
    }
}

struct UndoHealth {
    modules: BTreeSet<String>,
    was_enabled: BTreeSet<String>,
}

impl UndoHealth {
    async fn before(host: &Local, run: &RestoreRunStatus) -> Self {
        let modules = run.modules.iter().map(|row| row.module.clone()).collect();
        let was_enabled = host
            .client
            .supervisor_list()
            .await
            .ok()
            .into_iter()
            .flat_map(|list| list.modules)
            .filter(|row| row.enabled)
            .map(|row| row.module_id)
            .collect();
        Self {
            modules,
            was_enabled,
        }
    }

    async fn wait(&self, host: &Local) -> UndoReadiness {
        wait_for_undo_health(
            Duration::from_secs(60),
            super::control::LOOK_AGAIN,
            || async {
                let list = host.client.supervisor_list().await.ok()?;
                let mut ready = self.readiness(&list.modules);
                if !ready.not_ready.is_empty() {
                    if let Ok(health) = host.client.supervisor_health_reports().await {
                        for part in health.into_modules() {
                            let entry = part.entry();
                            if let Some(sentence) = ready.not_ready.get_mut(&entry.module_id) {
                                *sentence = entry
                                    .summary
                                    .as_deref()
                                    .map(one_line)
                                    .filter(|line| !line.is_empty());
                            }
                        }
                    }
                }
                Some(ready)
            },
        )
        .await
    }

    fn readiness(&self, list: &[SupervisorEntry]) -> UndoReadiness {
        let mut result = UndoReadiness {
            not_ready: self
                .was_enabled
                .intersection(&self.modules)
                .filter(|id| !list.iter().any(|row| row.module_id.as_str() == id.as_str()))
                .map(|id| (id.clone(), None))
                .collect(),
            releasing: false,
        };
        // The run remembers which parts it switched off, but not how well they ran
        // before the restore. Use the supervisor's current health for enabled parts.
        for row in list
            .iter()
            .filter(|row| self.modules.contains(&row.module_id))
        {
            if row.enabled {
                if !row.live || row.health != SupervisorHealthStatus::Ok {
                    result.not_ready.insert(row.module_id.clone(), None);
                }
            } else if self.was_enabled.contains(&row.module_id) {
                // The service may have sent the result while it was still letting parts go.
                result.releasing = true;
            }
        }
        result
    }
}

#[derive(Default)]
struct UndoReadiness {
    not_ready: BTreeMap<String, Option<String>>,
    releasing: bool,
}

impl UndoReadiness {
    fn notice(&self) -> Option<String> {
        if self.releasing {
            return Some("CortexKit put back what was on this computer. Some parts may still be starting. Look again with `ck health`.\n".into());
        }
        if self.not_ready.is_empty() {
            return None;
        }
        let mut text =
            "CortexKit put back what was on this computer, but these parts aren't ready yet:\n"
                .to_owned();
        for (part, sentence) in &self.not_ready {
            let part = name(part);
            if let Some(sentence) = sentence {
                let _ = writeln!(text, "  {part}: {sentence}");
            } else {
                let _ = writeln!(text, "  {part}");
            }
        }
        text.push_str("Look again with `ck health`.\n");
        Some(text)
    }
}

async fn wait_for_undo_health<F: Future<Output = Option<UndoReadiness>>>(
    limit: Duration,
    poll: Duration,
    mut read: impl FnMut() -> F,
) -> UndoReadiness {
    use tokio::time::{sleep_until, timeout_at, Instant};

    let until = Instant::now() + limit;
    let mut last = UndoReadiness {
        releasing: true,
        ..Default::default()
    };
    loop {
        if let Ok(Some(report)) = timeout_at(until, read()).await {
            if !report.releasing && report.not_ready.is_empty() {
                return report;
            }
            last = report;
        }
        let now = Instant::now();
        if now >= until {
            return last;
        }
        sleep_until(until.min(now + poll)).await;
    }
}

fn ending(
    root: &Path,
    run: &str,
    status: &RestoreStatus,
    wire: &Value,
    state: &RestoreStatusState,
) -> String {
    let run_id = run;
    let past = status.recent.iter().find(|past| past.run == run);
    let run = status.run.as_ref().filter(|current| current.run == run);
    let unchanged = run
        .map(|run| run.changed)
        .or_else(|| past.map(|past| past.changed))
        == Some(false);
    let mut text = String::new();
    let _ = writeln!(text, "{}", match state {
        RestoreStatusState::Done => "Your backup is back.",
        RestoreStatusState::Partial => "Some parts didn't come back. The others are ready.",
        RestoreStatusState::Undone => "CortexKit put back what was on this computer. The saved keys that were added to the vault stay there.",
        RestoreStatusState::Stopped if run.and_then(|run| run.summary.as_deref()).is_some() => {
            run.and_then(|run| run.summary.as_deref()).unwrap_or_default()
        }
        _ if unchanged => "The restore stopped. Nothing changed.",
        _ => "The restore stopped after making changes.",
    });
    if let Some(run) = run {
        if !run.undoing {
            let notes = journal::place_notes(root, &run.run);
            for row in run
                .modules
                .iter()
                .filter(|row| row.state == RestoreModuleState::Back)
            {
                if let Some(Some(sentence)) = notes.get(&row.module) {
                    let _ = writeln!(text, "  {}", of_part(&row.module, sentence));
                }
            }
        }
        let wire = &wire["run"];
        let mut said = BTreeSet::new();
        for (part, cause) in causes(run) {
            let row = match part {
                None => Some(wire),
                Some(part) => wire["modules"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|row| row["module"].as_str() == Some(part))),
            };
            let sentence = row.and_then(|row| row["sentence"].as_str());
            let line = reason(part, cause, sentence);
            if said.insert(line.clone()) {
                let _ = writeln!(text, "  {line}");
            }
        }
        if let Some(line) = not_tried(run) {
            let _ = writeln!(text, "  {line}");
        }
        let id = one_line(&run.run);
        let new_plan = needs_new_plan(run);
        if new_plan && !run.can.contains(&RestoreAction::Undo) {
            // The service begins no other restore while this one holds a part.
            let held = run
                .modules
                .iter()
                .any(|row| row.state == RestoreModuleState::Held);
            let _ = if held {
                writeln!(
                    text,
                    "To start again with a new plan: ck restore --dismiss {id}, then ck restore"
                )
            } else {
                writeln!(text, "To start again with a new plan: ck restore")
            };
        }
        for action in &run.can {
            match action {
                RestoreAction::TryAgain if new_plan => (),
                RestoreAction::TryAgain => {
                    let _ = writeln!(text, "To go on with it: ck restore --continue {id}");
                }
                RestoreAction::Undo => {
                    let _ = writeln!(text, "To take it back: ck restore --undo {id}");
                }
                _ => (),
            }
        }
    }
    write_todo(&mut text, &wire["todo"], run_id, alfonso_is_installed());
    text
}

fn published_about(owner: &str, code: &str) -> Option<String> {
    let mut own = CAUSE_CATALOG.causes.iter();
    own.find(|row| owner == CAUSE_OWNER && row.code == code)
        .map(|row| row.about.to_string())
        .or_else(|| shared_refusal(code))
}

const CONNECT_ALFONSO: &str =
    "To do that, connect this computer to Alfonso on another computer or on your phone.";

/// Agent Coordination gives only how many Fonsos sleep after the restore.
fn sleeping_fonsos(row: &RestoreTodoRow, wire: &Value) -> Option<String> {
    if row.module != "prefrontal" || row.code != "wake_fonsos" {
        return None;
    }
    let (fonsos, whom) = match wire["values"]["count"].as_u64()? {
        0 => return None,
        1 => ("1 Fonso".to_owned(), "it"),
        count => (format!("{count} Fonsos"), "each one"),
    };
    Some(format!("{fonsos} came back asleep, so that nothing starts by itself. Write to {whom} in Alfonso, or wake it there, when it should go on working."))
}

fn todo_sentence(
    row: &RestoreTodoRow,
    wire: &Value,
    alfonso_is_here: bool,
) -> (Option<String>, bool) {
    let sentence = wire["sentence"]
        .as_str()
        .and_then(subc_control::restore::refusal_sentence);
    let projects = row.module == "entorhinal" && row.code == "projects_need_folder";
    let sentence = sentence.or_else(|| {
        if projects {
            let names = match row.values.get("projects")? {
                CauseValue::String(names) => one_line(names),
                CauseValue::Names { names, total } => {
                    let shown = names.iter().map(|name| one_line(name)).collect::<Vec<_>>();
                    match total.saturating_sub(names.len() as u64) {
                        0 => shown.join(", "),
                        more => format!("{} and {more} more", shown.join(", ")),
                    }
                }
                _ => return None,
            };
            if names.is_empty() {
                return None;
            }
            return Some(if wire["values"]["count"].as_u64() == Some(1) {
                format!("{names} needs a folder on this computer.")
            } else {
                format!("These projects need a folder on this computer: {names}.")
            });
        }
        let own = sleeping_fonsos(row, wire).or_else(|| published_about(&row.module, &row.code))?;
        // No command does such a task, so somebody at a server has to get to an Alfonso first.
        let only_there = own.contains("in Alfonso") && !own.contains("run ck ");
        Some(if only_there && !alfonso_is_here {
            format!("{own} {CONNECT_ALFONSO}")
        } else {
            own
        })
    });
    (sentence, projects)
}

fn write_todo(text: &mut String, todo: &Value, run: &str, alfonso_is_here: bool) {
    const LIMIT: usize = 20;
    if todo.is_null() || todo["run"].as_str().is_some_and(|id| id != run) {
        return;
    }
    let Ok(list) = serde_json::from_value::<RestoreTodoList>(todo.clone()) else {
        text.push_str(if alfonso_is_here {
            "Open Backup and Restore in Alfonso to see what you still need to do.\n"
        } else {
            "You can see what you still need to do in Alfonso on another computer or phone that's connected to this one.\n"
        });
        return;
    };
    let mut remaining = list
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| !row.done)
        .peekable();
    if remaining.peek().is_none() {
        return;
    }
    text.push_str("What you still need to do:\n");
    let mut without_words = BTreeSet::new();
    for (index, row) in remaining.by_ref().take(LIMIT) {
        let part = name(&row.module);
        let (sentence, projects) = todo_sentence(row, &todo["rows"][index], alfonso_is_here);
        if let Some(sentence) = sentence {
            let sentence = one_line(&sentence);
            if row.module == CAUSE_OWNER || sentence.contains(&part) {
                let _ = writeln!(text, "  {sentence}");
            } else {
                let _ = writeln!(text, "  {part}: {sentence}");
            }
        } else if without_words.insert(&row.module) {
            let part = if row.module == CAUSE_OWNER {
                "CortexKit"
            } else {
                &part
            };
            let see_it = if alfonso_is_here {
                "Open Backup and Restore in Alfonso to see it."
            } else {
                "You can see it in Alfonso on another computer or phone that's connected to this one."
            };
            let _ = writeln!(text, "  {part} has something left for you to do. {see_it}");
        }
        if projects {
            text.push_str("    ck projects add-root <project> <folder>\n");
        }
    }
    match remaining.count() {
        0 => (),
        1 => text.push_str("  And 1 more task.\n"),
        count => {
            let _ = writeln!(text, "  And {count} more tasks.");
        }
    }
}

fn name(module: &str) -> String {
    let known = crate::setup::Component::module_display_name(module);
    one_line(known.unwrap_or("Another part of CortexKit"))
}

/// A sentence that stands behind the name of the part that it's about. One that begins
/// with the name already says whose it is.
fn of_part(module: &str, sentence: &str) -> String {
    let name = part_name(module);
    let named = sentence
        .strip_prefix(&name)
        .is_some_and(|rest| rest.starts_with([' ', ':', '\'', '’']));
    if named {
        sentence.to_owned()
    } else {
        format!("{name}: {sentence}")
    }
}

/// The parts that the restore left alone because one before them didn't come back. In a
/// partial restore every other part is back or has a reason of its own.
fn not_tried(run: &RestoreRunStatus) -> Option<String> {
    let parts: Vec<_> = run
        .modules
        .iter()
        .filter(|_| run.state == RestoreStatusState::Partial)
        .filter(|row| row.state != RestoreModuleState::Back && row.causes.is_none())
        .map(|row| row.module.as_str())
        .collect();
    (!parts.is_empty()).then(|| format!("Not tried because of that: {}.", part_names(parts)))
}

/// A cause in words, as far as `ck` has some for it, behind the name of its part. `row`
/// is the part that didn't come back; a cause of `ck` itself doesn't always name it.
fn reason(row: Option<&str>, cause: &Cause, sentence: Option<&str>) -> String {
    let owner = cause.module.as_deref().unwrap_or(CAUSE_OWNER);
    let words = words(owner, cause, sentence);
    let named = match cause.values.get("module") {
        Some(CauseValue::Thing { id, .. }) => Some(id.as_str()),
        Some(CauseValue::String(id)) => Some(id.as_str()),
        _ => None,
    };
    // Causes of `ck` and of the service can concern the whole restore.
    let owner = Some(owner).filter(|owner| !matches!(*owner, CAUSE_OWNER | "subc"));
    match row.or(owner).or(named) {
        Some(part) => of_part(part, &words),
        None => words,
    }
}

fn words(owner: &str, cause: &Cause, sentence: Option<&str>) -> String {
    if let Some(sentence) = recovery_key::earlier_needed(cause) {
        return sentence;
    }
    let text = |key| match cause.values.get(key) {
        Some(CauseValue::Thing { id, .. }) => Some(one_line(id)),
        Some(CauseValue::String(text)) => Some(one_line(text)),
        _ => None,
    };
    if owner == CAUSE_OWNER {
        let occupied = (cause.code == "restore_name_taken")
            .then(|| text("path"))
            .flatten()
            .map(|path| format!("Something else already uses {path}."));
        if let Some(undo) = text("undo") {
            let first = occupied.map_or_else(String::new, |line| format!("{line} "));
            return match text("stage") {
                Some(stage) => format!("{first}The data from before lies in {undo}, what was restored in {stage}. Connect the disk, close the program that uses it, or free some room, then try again."),
                None => format!("{first}Nothing was moved. Check {undo} for the data from before. Connect the disk or close the program that uses it, then try again."),
            };
        }
        if let Some(occupied) = occupied {
            return occupied;
        }
        if cause.code == "folder_unreadable" {
            return text("reason").unwrap_or_else(|| {
                "CortexKit could not verify the prepared backup files or their destination.".into()
            });
        }
    }
    if let Some(sentence) = sentence.and_then(subc_control::restore::refusal_sentence) {
        return one_line(&sentence);
    }
    published_about(owner, &cause.code).unwrap_or_else(|| {
        format!(
            "{} gave a reason: {}.",
            part_name(owner),
            one_line(&cause.code)
        )
    })
}

fn download_progress(done: Option<u64>, total: Option<u64>) -> Option<String> {
    use crate::setup::presentation::rough_size;

    let done = rough_size(done?);
    Some(match total {
        Some(total) => format!("{done} of {}", rough_size(total)),
        None => format!("{done} downloaded"),
    })
}

#[cfg(test)]
#[test]
fn restore_repairs_name_the_part_that_did_not_finish_starting() {
    let cause = Cause::new("start_timed_out", "wait").with_module("ck");
    assert_eq!(
        reason(Some("entorhinal"), &cause, None),
        "Fonsos and Projects: This part did not finish starting with the restored data."
    );
    assert_eq!(
        reason(None, &cause, None),
        "This part did not finish starting with the restored data."
    );
    let cause = Cause::new("module_restore_failed", "defect").with_module("ck");
    assert_eq!(
        reason(Some("cingulate"), &cause, None),
        "Approvals: This part's restore program did not return a valid answer."
    );
}

#[test]
fn restore_repairs_print_only_open_todo_rows_and_the_projects_command() {
    let row = |id: &str, module: &str, code: &str| {
        serde_json::json!({
            "id": id, "module": module, "code": code, "group": "settings", "values": {}, "done": false
        })
    };
    let mut projects = row("projects", "entorhinal", "projects_need_folder");
    projects["values"] = serde_json::json!({
        "projects": {"names": ["orchardfold", "lanternfold"], "total": 12}, "count": 12
    });
    let mut own = row("own", "cingulate", "a_new_task");
    own["sentence"] = "Review\nthe saved choice.".into();
    let mut done = row("completed", "ck", "new_recovery_key");
    done["done"] = true.into();
    let mut rows = vec![
        done,
        projects,
        own,
        row("review", "ck", "look_at_permissions"),
        row("unknown-a", "cingulate", "another_task"),
        row("unknown-b", "cingulate", "last_task"),
    ];
    rows.extend((0..17).map(|id| row(&id.to_string(), "ck", "look_at_permissions")));
    let mut text = String::new();
    write_todo(
        &mut text,
        &serde_json::json!({"run": "a", "rows": rows}),
        "a",
        true,
    );
    assert!(text.contains("These projects need a folder on this computer: orchardfold, lanternfold and 10 more.\n    ck projects add-root <project> <folder>\n"), "{text}");
    assert!(text.contains("Approvals: Review the saved choice."));
    assert_eq!(
        text.matches("Approvals has something left for you to do.")
            .count(),
        1
    );
    assert_eq!(text.matches("  Look at the permissions on this computer, and give the ones again that you still want: open Permissions in Alfonso.\n").count(), 16);
    assert!(!text.contains("Make a new recovery key"));
    assert!(text.ends_with("  And 2 more tasks.\n"));
}

#[tokio::test(start_paused = true)]
async fn restore_repairs_wait_after_undo_and_report_parts_not_ready_at_the_deadline() {
    use tokio::time::Instant;
    let start = Instant::now();
    let limit = Duration::from_secs(3);
    let poll = Duration::from_secs(1);
    let waiting = || UndoReadiness {
        not_ready: BTreeMap::from([(
            "entorhinal".into(),
            Some("Open the projects folder again.".into()),
        )]),
        releasing: false,
    };
    let healthy = wait_for_undo_health(limit, poll, || async {
        Some(if start.elapsed().is_zero() {
            waiting()
        } else {
            UndoReadiness::default()
        })
    })
    .await;
    assert_eq!(start.elapsed(), poll);
    assert!(healthy.notice().is_none());

    let start = Instant::now();
    let failed = wait_for_undo_health(limit, poll, || std::future::ready(Some(waiting()))).await;
    assert_eq!(start.elapsed(), limit);
    assert_eq!(
        failed.notice().as_deref(),
        Some(concat!(
        "CortexKit put back what was on this computer, but these parts aren't ready yet:\n",
        "  Fonsos and Projects: Open the projects folder again.\nLook again with `ck health`.\n"
    ))
    );
}

#[cfg(test)]
#[test]
fn restore_reports_both_locations_if_undo_fails_during_the_exchange() {
    let cause: Cause = serde_json::from_value(serde_json::json!({
        "code":"restore_name_taken", "group":"disk", "module":"ck",
        "values":{"module":{"id":"example"}, "path":"~/data/new", "undo":"~/undo", "stage":"~/stage"}
    })).unwrap();
    let sentence = reason(None, &cause, None);
    assert!(sentence.starts_with("example: Something else already uses ~/data/new."));
    assert!(sentence.contains("data from before lies in ~/undo, what was restored in ~/stage."));
    assert!(sentence.contains("close the program"));
}

#[cfg(test)]
#[test]
fn restore_names_the_part_that_a_cause_of_ck_stands_at() {
    let cause: Cause = serde_json::from_value(serde_json::json!({
        "code":"folder_unreadable", "group":"disk", "module":"ck"
    }))
    .unwrap();
    assert!(reason(Some("cingulate"), &cause, None).starts_with("Approvals: "));
    assert!(reason(None, &cause, None).starts_with("CortexKit could not verify "));
}

#[cfg(test)]
#[test]
fn restore_ending_names_the_part_that_failed_and_the_ones_behind_it() {
    let mut wire: Value = serde_json::from_str(include_str!(
        "../../../../vectors/restore-run-v1/status-partial.json"
    ))
    .unwrap();
    let sentence = "The local store or restore folder could not be used.";
    let mut modules = vec![
        serde_json::json!({"module":"aft", "state":"back"}),
        serde_json::json!({"module":"entorhinal", "state":"held", "sentence":sentence,
            "causes":[{"code":"store_unavailable", "group":"disk", "module":"entorhinal"}]}),
    ];
    // Left alone is what the service holds and what it only skipped.
    for (module, state) in [
        ("prefrontal", "held"),
        ("basal", "held"),
        ("occipital", "left_out"),
        ("cingulate", "left_out"),
        ("wernicke", "as_before"),
    ] {
        modules.push(serde_json::json!({"module":module, "state":state}));
    }
    wire["run"]["modules"] = modules.into();
    let text = |wire: &Value| {
        let status: RestoreStatus = serde_json::from_value(wire.clone()).unwrap();
        let run = status.run.as_ref().unwrap();
        ending(Path::new("."), &run.run, &status, wire, &run.state)
    };
    let shown = text(&wire);
    assert!(
        shown.starts_with(&format!(
            "Some parts didn't come back. The others are ready.\n  Fonsos and Projects: {sentence}\n  Not tried because of that: Agent Coordination, Approvals and 3 more.\n"
        )),
        "{shown}"
    );
    // Nobody failed if the person stopped it.
    let mut stopped = wire.clone();
    stopped["run"]["state"] = "stopped".into();
    assert!(!text(&stopped).contains("Not tried"));
    wire["run"]["modules"].as_array_mut().unwrap().truncate(2);
    assert!(!text(&wire).contains("Not tried"));
}

#[cfg(test)]
#[test]
fn restore_ending_offers_to_go_on_only_if_that_can_help() {
    let shown = |parts: &[(&str, &str)], state: &str, can: &[&str]| {
        let mut wire: Value = serde_json::from_str(include_str!(
            "../../../../vectors/restore-run-v1/status-partial.json"
        ))
        .unwrap();
        let rows = parts.iter().map(|(module, code)| {
            serde_json::json!({"module":module, "state":state,
                "causes":[{"code":code, "group":"other", "module":"ck"}]})
        });
        wire["run"]["modules"] = rows.collect();
        wire["run"]["can"] = serde_json::json!(can);
        let status: RestoreStatus = serde_json::from_value(wire.clone()).unwrap();
        let run = status.run.as_ref().unwrap();
        ending(Path::new("."), &run.run, &status, &wire, &run.state)
    };
    let undoable = ["try_again", "undo", "dismiss"];
    for code in drive::NEEDS_NEW_PLAN {
        let text = shown(&[("aft", code)], "held", &undoable);
        assert!(
            text.contains("To take it back: ck restore --undo rr_"),
            "{text}"
        );
        assert!(!text.contains("--continue"), "{text}");
        assert!(!text.contains("new plan: "), "{text}");
    }
    let text = shown(&[("aft", "no_room")], "held", &undoable);
    assert!(
        text.contains("To go on with it: ck restore --continue rr_"),
        "{text}"
    );
    // Going on can still bring the other part back.
    let text = shown(
        &[("aft", "programs_changed"), ("basal", "no_room")],
        "held",
        &undoable,
    );
    assert!(
        text.contains("To go on with it: ck restore --continue rr_"),
        "{text}"
    );

    let text = shown(
        &[("aft", "programs_changed")],
        "left_out",
        &["try_again", "dismiss"],
    );
    assert!(
        text.contains("To start again with a new plan: ck restore\n"),
        "{text}"
    );
    assert!(!text.contains("--continue"), "{text}");
    let text = shown(
        &[("aft", "programs_changed")],
        "held",
        &["try_again", "dismiss"],
    );
    assert!(
        text.contains("To start again with a new plan: ck restore --dismiss rr_"),
        "{text}"
    );
}

#[cfg(test)]
#[test]
fn restore_tasks_send_nobody_to_an_alfonso_that_is_not_here() {
    let shown = |row: Value, alfonso: bool| {
        let mut text = String::new();
        let todo = serde_json::json!({"run":"a", "rows":[row]});
        write_todo(&mut text, &todo, "a", alfonso);
        text
    };
    let row = |module: &str, code: &str, values: Value| {
        serde_json::json!({"id":"a", "module":module, "code":code, "group":"other",
            "values":values, "done":false})
    };
    let unknown = row("cingulate", "a_new_task", serde_json::json!({}));
    assert!(shown(unknown.clone(), true)
        .ends_with("for you to do. Open Backup and Restore in Alfonso to see it.\n"));
    assert!(shown(unknown, false).ends_with(
        "for you to do. You can see it in Alfonso on another computer or phone that's connected to this one.\n"
    ));

    let asleep = |count: u64| {
        row(
            "prefrontal",
            "wake_fonsos",
            serde_json::json!({"count":count}),
        )
    };
    let one = "1 Fonso came back asleep, so that nothing starts by itself. Write to it in Alfonso, or wake it there, when it should go on working.";
    let more = "3 Fonsos came back asleep, so that nothing starts by itself. Write to each one in Alfonso, or wake it there, when it should go on working.";
    for (count, sentence) in [(1, one), (3, more)] {
        assert!(
            shown(asleep(count), true).ends_with(&format!("  Agent Coordination: {sentence}\n"))
        );
        assert!(shown(asleep(count), false).ends_with(&format!(
            "{sentence} To do that, connect this computer to Alfonso on another computer or on your phone.\n"
        )));
    }
    // What a command does, too, needs no Alfonso.
    let phone = row("ck", "pair_phone", serde_json::json!({}));
    assert_eq!(shown(phone.clone(), false), shown(phone, true));
}

#[cfg(test)]
#[test]
fn restore_sentence_that_begins_with_its_part_is_not_named_twice() {
    for (sentence, shown) in [
        ("Approvals is locked.", "Approvals is locked."),
        ("It is locked.", "Approvals: It is locked."),
    ] {
        assert_eq!(of_part("cingulate", sentence), shown);
    }
}

#[cfg(test)]
#[test]
fn restore_reports_which_start_marker_could_not_be_read() {
    let cause: Cause = serde_json::from_value(serde_json::json!({
        "code":"folder_unreadable", "group":"disk", "module":"ck",
        "values":{"reason":"CortexKit waited to read restored.json: Access is denied."}
    }))
    .unwrap();
    assert_eq!(
        reason(Some("cingulate"), &cause, Some("A less helpful line.")),
        "Approvals: CortexKit waited to read restored.json: Access is denied."
    );
}

#[cfg(test)]
#[test]
fn restore_reason_uses_a_published_description_before_an_unknown_code() {
    let cause = Cause::new("undelivered", "other").with_module("example");
    let shared = shared_refusal("undelivered").unwrap();
    assert!(!shared.contains("module"));
    assert_eq!(
        reason(Some("example"), &cause, None),
        format!("example: {shared}")
    );
    assert_eq!(
        reason(
            Some("example"),
            &cause,
            Some("Wait for your other computer.")
        ),
        "example: Wait for your other computer."
    );
    let unknown = Cause::new("from_the_part", "other").with_module("example");
    assert_eq!(
        reason(Some("example"), &unknown, None),
        "example gave a reason: from_the_part."
    );
}

#[cfg(test)]
#[test]
fn restore_ending_distinguishes_account_removal_from_local_changes() {
    let wire = serde_json::from_str(include_str!(
        "../../../../vectors/restore-run-v1/status-stopped.json"
    ))
    .unwrap();
    let status: RestoreStatus = serde_json::from_value(wire).unwrap();
    let run = status.run.as_ref().unwrap();
    let ending = ending(Path::new("."), &run.run, &status, &Value::Null, &run.state);
    assert!(ending.starts_with("The restore stopped. Nothing on this computer changed. ‹Fern Study› has left your account.\n"));
}

#[cfg(test)]
#[test]
fn restore_progress_uses_readable_sizes_with_or_without_a_total() {
    let shown = |done, total| download_progress(done, total);
    assert_eq!(
        shown(Some(120_000_000), Some(1_400_000_000)).as_deref(),
        Some("120 MB of 1.4 GB")
    );
    assert_eq!(
        shown(Some(120_000_000), None).as_deref(),
        Some("120 MB downloaded")
    );
    assert_eq!(shown(None, Some(1_400_000_000)), None);
}
