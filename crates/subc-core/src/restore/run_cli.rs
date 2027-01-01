//! What `ck restore` does with a run at a terminal. The service carries it out:
//! here a person only asks for something and sees how it goes.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    path::Path,
    time::{Duration, Instant},
};

use cortexkit_restore::plan::Plan;
use serde_json::Value;
use subc_control::restore::{
    Cause, RestoreAction, RestoreBeginRequest, RestoreModuleState, RestoreRunStatus, RestoreStatus,
    RestoreStatusState, RestoreStopRequest, RestoreUndoRequest,
};

use super::{
    control::{explain, undo_refusal},
    drive,
    host::Local,
    journal, one_line, recovery_key, Refusal, CAUSE_CATALOG, CAUSE_OWNER, SHARED_REFUSALS,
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
            resume(host, &run).await?;
            follow(host, &run, Some(questions)).await
        }
        Action::Stop(run) => {
            let current = known_run(host, &run).await?;
            stop(host, &run).await?;
            if current.alive {
                crate::cli_output::println!(
                    "CortexKit will stop this restore after the part it's working on."
                );
            }
            follow(host, &run, None).await.map(|_| 0)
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
                    ended(host, &run, |_| ()).await?;
                }
                crate::cli_output::println!("What you've done on this computer since {} is taken back, too. It's kept for 30 days.", super::cli::date(current.started_at_ms));
                crate::cli_output::println!(
                    "Confirm it on this computer or on one of your devices."
                );
                before_asking();
            }
            host.client
                .restore_undo(&RestoreUndoRequest::new(run.clone()))
                .await
                .map_err(undo_refusal)?;
            follow(host, &run, None).await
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
    let status: RestoreStatus = serde_json::from_value(reply.clone()).map_err(|_| unknown_run())?;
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
                running_status(run)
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

fn running_status(run: &RestoreRunStatus) -> String {
    let mut text = if run.undoing {
        "CortexKit is taking the restore back.\n".to_owned()
    } else {
        "CortexKit is bringing the backup back.\n".to_owned()
    };
    if let Some(module) = run.step.as_ref().and_then(|step| step.module.as_deref()) {
        let _ = writeln!(text, "Current part: {}.", name(module));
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

fn continue_key(status: &RestoreRunStatus) -> Result<Option<recovery_key::Key>, Refusal> {
    if !status.changed
        && !status.undoing
        && causes(status).any(|(_, cause)| {
            matches!(
                cause.code.as_str(),
                "undelivered" | "loss_changed" | "plan_changed"
            )
        })
    {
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
    mut show: impl FnMut(&RestoreRunStatus),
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
                let Ok(status) = serde_json::from_value::<RestoreStatus>(wire.clone()) else {
                    break;
                };
                reached = Instant::now();
                if let Some(current) = status.run.as_ref().filter(|current| current.run == run) {
                    show(current);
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
) -> Result<i32, Refusal> {
    let mut said = BTreeMap::<String, String>::new();
    let mut back = BTreeSet::new();
    let mut show = |current: &RestoreRunStatus| {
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
                            sentence.clone()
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

fn ending(
    root: &Path,
    run: &str,
    status: &RestoreStatus,
    wire: &Value,
    state: &RestoreStatusState,
) -> String {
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
        _ if unchanged => "The restore stopped. Nothing changed.",
        RestoreStatusState::Stopped if run.is_some_and(|run| run.lost_removed) => {
            run.and_then(|run| run.summary.as_deref()).unwrap_or("The restore stopped after making changes.")
        }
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
                    let _ = writeln!(text, "  {sentence}");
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
        let id = one_line(&run.run);
        for action in &run.can {
            match action {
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
    if status.todo.is_some() {
        text.push_str("Open Backup and Restore to see what you still need to do.\n");
    }
    text
}

fn name(module: &str) -> String {
    let known = crate::setup::Component::module_display_name(module);
    one_line(known.unwrap_or("Another part of CortexKit"))
}

/// A cause in words, as far as `ck` has some for it. `row` is the part that didn't
/// come back; a cause of `ck` itself doesn't always name it.
fn reason(row: Option<&str>, cause: &Cause, sentence: Option<&str>) -> String {
    if let Some(sentence) = recovery_key::earlier_needed(cause) {
        return sentence;
    }
    let owner = cause.module.as_deref().unwrap_or(CAUSE_OWNER);
    let text = |key| match cause.values.get(key) {
        Some(subc_control::restore::CauseValue::Thing { id, .. }) => Some(one_line(id)),
        Some(subc_control::restore::CauseValue::String(text)) => Some(one_line(text)),
        _ => None,
    };
    if owner == CAUSE_OWNER {
        let part = || {
            text("module")
                .or(row.map(one_line))
                .map_or_else(|| "this part".to_owned(), |module| name(&module))
        };
        if cause.code == "restore_data_moved" {
            return format!("The data folder of {} has moved since the restore. Nothing was moved. Put the setting back, then try again.", part());
        }
        let occupied = (cause.code == "restore_name_taken")
            .then(|| text("path"))
            .flatten()
            .map(|path| format!("Something else already uses {path}."));
        if let (Some(undo), Some(stage)) = (text("undo"), text("stage")) {
            let first = occupied.map_or_else(String::new, |line| format!("{line} "));
            return format!("{first}{}'s data from before lies in {undo}, what was restored in {stage}. Connect the disk, close the program that uses it, or free some room, then try again.", part());
        }
        if let Some(undo) = text("undo") {
            let first = occupied.map_or_else(String::new, |line| format!("{line} "));
            return format!("{first}Nothing was moved. Check {undo} for {}'s data from before. Connect the disk or close the program that uses it, then try again.", part());
        }
        if let Some(occupied) = occupied {
            return occupied;
        }
        if cause.code == "folder_unreadable" {
            if let Some(reason) = text("reason") {
                return format!("{}: {reason}", part());
            }
            return format!(
                "{}: CortexKit could not verify the prepared backup files or their destination.",
                part()
            );
        }
    }
    if let Some(sentence) = sentence.and_then(subc_control::restore::refusal_sentence) {
        return one_line(&sentence);
    }
    let known = CAUSE_CATALOG
        .causes
        .iter()
        .find(|row| owner == CAUSE_OWNER && row.code == cause.code)
        .or_else(|| {
            SHARED_REFUSALS
                .causes
                .iter()
                .find(|row| row.code == cause.code)
        });
    match known {
        Some(row) => row.about.clone(),
        None => format!("{} gave a reason: {}.", name(owner), one_line(&cause.code)),
    }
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
fn restore_reports_both_locations_if_undo_fails_during_the_exchange() {
    let cause: Cause = serde_json::from_value(serde_json::json!({
        "code":"restore_name_taken", "group":"disk", "module":"ck",
        "values":{"module":{"id":"example"}, "path":"~/data/new", "undo":"~/undo", "stage":"~/stage"}
    })).unwrap();
    let sentence = reason(None, &cause, None);
    assert!(sentence.contains("Something else already uses ~/data/new."));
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
    assert!(reason(None, &cause, None).starts_with("this part: "));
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
    let shared = SHARED_REFUSALS
        .causes
        .iter()
        .find(|row| row.code == "undelivered")
        .unwrap();
    assert_eq!(reason(Some("example"), &cause, None), shared.about);
    assert_eq!(
        reason(
            Some("example"),
            &cause,
            Some("Wait for your other computer.")
        ),
        "Wait for your other computer."
    );
    let unknown = Cause::new("from_the_part", "other").with_module("example");
    assert_eq!(
        reason(Some("example"), &unknown, None),
        "Another part of CortexKit gave a reason: from_the_part."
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
