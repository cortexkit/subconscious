//! What `ck restore` does with a run at a terminal. The service carries it out:
//! here a person only asks for something and sees how it goes.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use cortexkit_restore::plan::Plan;
use subc_control::restore::{
    Cause, RestoreAction, RestoreBeginRequest, RestoreModuleState, RestoreRunStatus, RestoreStatus,
    RestoreStatusState, RestoreStopRequest, RestoreUndoRequest,
};

use super::{
    control::{explain, undo_refusal},
    drive,
    host::Local,
    one_line, recovery_key, Refusal, CAUSE_CATALOG, CAUSE_OWNER,
};

pub(super) enum Action {
    Continue(String),
    Stop(String),
    Undo(String),
    Dismiss(String),
    Worker(String),
}

pub(super) async fn begin(host: &Local, before_asking: fn(), plan: Plan) -> Result<i32, Refusal> {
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
    follow(host, &reply.run).await
}

pub(super) async fn action(
    host: &Local,
    before_asking: fn(),
    action: Action,
    recovery: &recovery_key::Prompt,
) -> Result<i32, Refusal> {
    match action {
        Action::Continue(run) => {
            let status = known_run(host, &run).await?;
            let outdated = |cause: &Cause| {
                matches!(
                    cause.code.as_str(),
                    "undelivered" | "loss_changed" | "plan_changed"
                )
            };
            if !status.changed
                && !status.undoing
                && causes(&status).any(|(_, cause)| outdated(cause))
            {
                return Err(Refusal::new("new_plan_needed", "Nothing changed on this computer. Make a new restore plan to check what would be lost now."));
            }
            if let Some((_, key)) =
                causes(&status).find(|(_, cause)| recovery_key::needed(&cause.code))
            {
                let mut reason = recovery_key::needed_refusal(&key.code);
                reason.causes = causes(&status).map(|(_, cause)| cause.clone()).collect();
                recovery.supply(host, reason).await?;
            }
            host.client.restore_resume(&run).await.map_err(explain)?;
            crate::cli_output::println!("The restore goes on.");
            follow(host, &run).await
        }
        Action::Stop(run) => {
            let current = known_run(host, &run).await?;
            stop(host, &run).await?;
            if current.alive {
                crate::cli_output::println!(
                    "CortexKit will stop this restore after the part it's working on."
                );
            }
            follow(host, &run).await.map(|_| 0)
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
            follow(host, &run).await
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
    let whole = run.causes.iter().map(|cause| (None, cause));
    whole.chain(modules)
}

/// Show what the service says until the run isn't running any more. A service that
/// restarts goes on with the restore, so this waits for it a while.
async fn ended(
    host: &Local,
    run: &str,
    mut show: impl FnMut(&RestoreRunStatus),
) -> Result<(RestoreStatus, RestoreStatusState), Refusal> {
    let lost = || {
        Refusal::new(
            "restore_interrupted",
            "CortexKit's service can't be reached now. The restore goes on when it runs again.",
        )
    };
    let mut reached = Instant::now();
    loop {
        if let Ok(mut watch) = host.client.restore_watch().await {
            while let Ok(Some(status)) = watch.next().await {
                let Ok(status) = serde_json::from_value::<RestoreStatus>(status) else {
                    break;
                };
                reached = Instant::now();
                if let Some(current) = status.run.as_ref().filter(|current| current.run == run) {
                    show(current);
                    if current.state != RestoreStatusState::Running {
                        let state = current.state.clone();
                        return Ok((status, state));
                    }
                } else if let Some(past) = status.recent.iter().find(|past| past.run == run) {
                    let state = past.state.clone();
                    return Ok((status, state));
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

async fn follow(host: &Local, run: &str) -> Result<i32, Refusal> {
    let mut said = BTreeMap::<String, String>::new();
    let (status, state) = ended(host, run, |current| {
        for row in &current.modules {
            let text = match row.state {
                RestoreModuleState::Back if !current.undoing => Some("back".to_owned()),
                RestoreModuleState::AsBefore if current.undoing => Some("as it was".to_owned()),
                _ => None,
            };
            let name = name(&row.module);
            let progress = download_progress(row.done_bytes, row.total_bytes);
            let line = text
                .map(|text| format!("{name} is {text}."))
                .or(progress.map(|progress| format!("{name}: {progress}.")));
            if let Some(line) = line {
                if said.insert(row.module.clone(), line.clone()).as_ref() != Some(&line) {
                    crate::cli_output::println!("{line}");
                }
            }
        }
    })
    .await?;
    let run = status.run.as_ref().filter(|current| current.run == run);
    let unchanged = run.is_some_and(|run| !run.changed);
    crate::cli_output::println!("{}", match state {
        RestoreStatusState::Done => "Your backup is back.",
        RestoreStatusState::Partial => "Some parts didn't come back. The others are ready.",
        RestoreStatusState::Undone => "CortexKit put back what was on this computer. The saved keys that were added to the vault stay there.",
        _ if unchanged => "The restore stopped. Nothing changed.",
        _ => "The restore stopped after making changes.",
    });
    if let Some(run) = run {
        for (part, cause) in causes(run) {
            crate::cli_output::println!("  {}", reason(part, cause));
        }
        let id = one_line(&run.run);
        for action in &run.can {
            match action {
                RestoreAction::TryAgain => {
                    crate::cli_output::println!("To go on with it: ck restore --continue {id}");
                }
                RestoreAction::Undo => {
                    crate::cli_output::println!("To take it back: ck restore --undo {id}");
                }
                _ => (),
            }
        }
    }
    if status.todo.is_some() {
        crate::cli_output::println!("Open Backup and Restore to see what you still need to do.");
    }
    Ok(i32::from(!matches!(
        state,
        RestoreStatusState::Done | RestoreStatusState::Undone
    )))
}

fn name(module: &str) -> String {
    let known = crate::setup::Component::module_display_name(module);
    one_line(known.unwrap_or("Another part of CortexKit"))
}

/// A cause in words, as far as `ck` has some for it. `row` is the part that didn't
/// come back; a cause of `ck` itself doesn't always name it.
fn reason(row: Option<&str>, cause: &Cause) -> String {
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
    let known = CAUSE_CATALOG
        .causes
        .iter()
        .find(|row| owner == CAUSE_OWNER && row.code == cause.code);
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
    let sentence = reason(None, &cause);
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
    assert!(reason(Some("cingulate"), &cause).starts_with("Approvals: "));
    assert!(reason(None, &cause).starts_with("this part: "));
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
        reason(Some("cingulate"), &cause),
        "Approvals: CortexKit waited to read restored.json: Access is denied."
    );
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
