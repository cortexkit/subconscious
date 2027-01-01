//! Runs the way back under the same lock as connecting. No step undoes an
//! earlier step; after a crash each app is on one side or the other.

use std::{
    collections::BTreeSet,
    future::Future,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{
    back_pages as copy,
    connection::{Parts, Transport},
    driver,
    entries::{self, App, BackAction, Fingerprint},
    journal::{self, Back, BackStep, Journal, Locked, SettingsBack, WentBack},
    live_settings::Live,
    pages::{self, Pages, Presentation},
    protocol::{self, OwnAppsParts, Refusal},
    record,
    run::Connect,
    switch_files::{self, Edit},
    work,
};

#[cfg(test)]
mod tests;

#[derive(Debug)]
pub struct BackOptions {
    /// An empty list means all apps that Setup connected, not hand-added entries.
    pub apps: Vec<App>,
    pub yes: bool,
    pub wait_minutes: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BackSummary {
    pub apps: Vec<App>,
    pub moved_data: bool,
}

impl BackSummary {
    pub fn before_removal(&self, upgrade: bool) -> String {
        copy::before_removal(&self.apps, self.moved_data, upgrade)
    }
}

pub fn back_summary(root: &Path) -> Result<Option<BackSummary>, Refusal> {
    super::offered()?;
    let journal = Journal::read(root).map_err(|()| driver::recovery_error())?;
    summarize(&journal)
}

fn summarize(journal: &Journal) -> Result<Option<BackSummary>, Refusal> {
    if journal.active.is_some() {
        return Err(connect_pending());
    }
    let mut apps = BTreeSet::new();
    for done in &journal.completed {
        apps.extend(done.apps.iter().copied());
    }
    if let Some(back) = &journal.back {
        apps.extend(back.apps.iter().copied());
    }
    Ok((!apps.is_empty()).then(|| BackSummary {
        apps: apps.into_iter().collect(),
        moved_data: journal.completed.iter().any(|done| done.moved_data),
    }))
}

fn connect_pending() -> Refusal {
    Refusal::new("connect_pending", "Between the two: run `ck connect` again")
}

#[derive(Deserialize, Serialize)]
struct Work {
    targets: Vec<Target>,
    settings: Vec<SettingsBack>,
    deferred: Vec<SettingsBack>,
    notices: Vec<WentBack>,
    had_old: bool,
}

#[derive(Deserialize, Serialize)]
struct Target {
    app: App,
    path: PathBuf,
    loader: String,
    move_id: Option<String>,
    restore: bool,
    from: Option<Fingerprint>,
    to: Option<Fingerprint>,
}

fn move_file(root: &Path, id: &str, name: &str) -> PathBuf {
    journal::directory(root).join(id).join(name)
}

fn read(path: &Path) -> Result<Option<Vec<u8>>, Refusal> {
    entries::read(path).map_err(|reason| problem(path, reason))
}

fn problem(path: &Path, reason: entries::Refusal) -> Refusal {
    driver::edit_refusal(&switch_files::Problem {
        path: path.into(),
        reason,
    })
}

fn connect_work(root: &Path, id: &str) -> Result<driver::Work, Refusal> {
    driver::load(&move_file(root, id, "work.json"))?.ok_or_else(driver::recovery_error)
}

impl Target {
    fn plan(
        &self,
        root: &Path,
        bytes: Option<&[u8]>,
    ) -> Result<(BackAction, Option<entries::Back>), Refusal> {
        let error = |reason| problem(&self.path, reason);
        if self.restore {
            let id = self.move_id.as_deref().ok_or_else(driver::recovery_error)?;
            let edits: Vec<Edit> = driver::load(&move_file(root, id, "entries.json"))?
                .ok_or_else(driver::recovery_error)?;
            let edit = edits
                .iter()
                .find(|edit| edit.target.app == self.app && edit.target.settings == self.path)
                .ok_or_else(driver::recovery_error)?;
            let mut back = entries::plan_back(bytes, &edit.record).map_err(error)?;
            let action = std::mem::replace(&mut back.action, BackAction::Unchanged);
            // Connecting may have adopted a loader that was already present.
            // Undo of a failed connect keeps it; disconnect must remove it.
            let action = match action {
                BackAction::Write(text) => {
                    match entries::plan_remove_loader(Some(text.as_bytes()), self.app, &self.loader)
                        .map_err(error)?
                    {
                        BackAction::Unchanged => BackAction::Write(text),
                        removal => removal,
                    }
                }
                BackAction::Unchanged => {
                    entries::plan_remove_loader(bytes, self.app, &self.loader).map_err(error)?
                }
                BackAction::Delete => BackAction::Delete,
            };
            Ok((action, Some(back)))
        } else {
            Ok((
                entries::plan_remove_loader(bytes, self.app, &self.loader).map_err(error)?,
                None,
            ))
        }
    }
}

async fn look(
    root: &Path,
    journal: &Journal,
    requested: &[App],
    wire: &mut impl OwnAppsParts,
    ui: &impl Presentation,
) -> Result<Work, Refusal> {
    let all = requested.is_empty();
    let selected = |app: &App| all || requested.contains(app);
    let mut jobs = Vec::new();
    let mut aft_remains = false;
    let mut notices = Vec::new();
    let mut had_old = false;
    let mut settings = Vec::new();
    let mut deferred = Vec::new();
    let mut targets = Vec::new();
    let mut known = BTreeSet::new();
    for done in &journal.completed {
        let apps: Vec<_> = done.apps.iter().copied().filter(selected).collect();
        if done.moved_data && !apps.is_empty() && apps.len() != done.apps.len() {
            return Err(copy::together(&done.apps));
        }
        let work = connect_work(root, &done.id)?;
        let aft = work.claims.iter().any(|claim| claim.parts.aft);
        aft_remains |= work.claims.iter().any(|claim| {
            claim.parts.aft && done.apps.contains(&claim.app) && !selected(&claim.app)
        });
        if apps.is_empty() {
            continue;
        }
        jobs.push(SettingsBack {
            move_id: done.id.clone(),
            apps: apps.clone(),
            aft,
        });
        let mc: Vec<_> = work
            .claims
            .iter()
            .filter(|claim| claim.parts.magic_context && apps.contains(&claim.app))
            .map(|claim| claim.app)
            .collect();
        if !mc.is_empty() || done.moved_data {
            notices.push(WentBack {
                apps: if done.moved_data { apps.clone() } else { mc },
                move_id: done.moved_data.then(|| done.id.clone()),
            });
        }
        for app in apps {
            if !known.insert(app) {
                return Err(driver::recovery_error());
            }
            let target = work
                .targets
                .iter()
                .find(|target| target.app == app)
                .ok_or_else(driver::recovery_error)?;
            had_old |= target.parts.aft || target.parts.magic_context;
            targets.push(Target {
                app,
                path: target.settings.clone(),
                loader: target.source.clone(),
                move_id: Some(done.id.clone()),
                restore: true,
                from: None,
                to: None,
            });
        }
    }
    for job in &journal.settings_back {
        if job.apps.iter().all(selected) || job.aft && !aft_remains && !known.is_empty() {
            jobs.push(job.clone());
        } else {
            deferred.push(job.clone());
        }
    }
    for mut job in jobs {
        if job.aft && aft_remains {
            deferred.push(job.clone());
            job.aft = false;
        }
        settings.push(job);
    }
    if !targets.is_empty() || !all && requested.iter().any(|app| !known.contains(app)) {
        let rows = protocol::personal_apps(wire, ui.terminal()).await?;
        for target in &targets {
            let row = work::app_rows(&rows, target.app)?;
            driver::validate_entry(root, target.app, row)?;
            if row.entry.file != target.path || row.entry.value != target.loader {
                return Err(problem(&target.path, entries::Refusal::Changed));
            }
        }
        for row in &rows.apps {
            let Some(app) = row.app() else { continue };
            if all || !selected(&app) || known.contains(&app) || !row.supported {
                continue;
            }
            driver::validate_entry(root, app, row)?;
            if entries::inspect(read(&row.entry.file)?.as_deref(), app, &row.entry.value)
                .map_err(|reason| problem(&row.entry.file, reason))?
                .1
            {
                targets.push(Target {
                    app,
                    path: row.entry.file.clone(),
                    loader: row.entry.value.clone(),
                    move_id: None,
                    restore: false,
                    from: None,
                    to: None,
                });
            }
        }
    }
    Ok(Work {
        targets,
        settings,
        deferred,
        notices,
        had_old,
    })
}

fn prepare(root: &Path, work: &mut Work) -> Result<(), Refusal> {
    for target in &mut work.targets {
        let current = read(&target.path)?;
        target.from = switch_files::pin(current.as_deref());
        target.to = match target.plan(root, current.as_deref())?.0 {
            BackAction::Write(text) => switch_files::pin(Some(text.as_bytes())),
            BackAction::Delete => None,
            BackAction::Unchanged => target.from,
        };
    }
    Ok(())
}

async fn entries_back(
    root: &Path,
    id: &str,
    work: &Work,
    wire: &mut impl OwnAppsParts,
    ui: &impl Presentation,
) -> Result<(), Refusal> {
    // Validate the entire batch before clearing the first marker. During
    // recovery a completed row may already have the exact bytes we wrote.
    for target in &work.targets {
        let bytes = read(&target.path)?;
        let have = switch_files::pin(bytes.as_deref());
        if have != target.from && have != target.to {
            return Err(problem(&target.path, entries::Refusal::Changed));
        }
    }
    for target in &work.targets {
        let bytes = read(&target.path)?;
        let have = switch_files::pin(bytes.as_deref());
        if have == target.to && target.to != target.from {
            continue;
        }
        if have != target.from {
            return Err(problem(&target.path, entries::Refusal::Changed));
        }
        let (action, back) = target.plan(root, bytes.as_deref())?;
        let output = match &action {
            BackAction::Write(text) => switch_files::pin(Some(text.as_bytes())),
            BackAction::Delete => None,
            BackAction::Unchanged => have,
        };
        if output != target.to {
            return Err(driver::recovery_error());
        }
        if let Some(back) = back {
            if !back.changed_new_entries.is_empty() {
                let exact: Vec<_> = back
                    .changed_new_entries
                    .iter()
                    .map(|entry| &entry.text)
                    .collect();
                driver::save(
                    &move_file(
                        root,
                        id,
                        &format!("{}.removed-entries.json", target.app.wire()),
                    ),
                    &exact,
                )?;
                for entry in back.changed_new_entries {
                    copy::changed_entry(ui, &target.path, entry.line, true);
                }
            }
            if let Some(bytes) = bytes.as_deref() {
                let lines = entries::saved_entry_lines(bytes, target.app)
                    .map_err(|why| problem(&target.path, why))?;
                for left in back.left_alone {
                    for (_, line) in lines.iter().filter(|(name, _)| *name == left.name) {
                        copy::changed_entry(ui, &target.path, *line, false);
                    }
                }
            }
        }
        let rows = protocol::personal_apps(wire, ui.terminal()).await?;
        let row = work::app_rows(&rows, target.app)?;
        driver::validate_entry(root, target.app, row)?;
        if row.entry.file != target.path || row.entry.value != target.loader {
            return Err(problem(&target.path, entries::Refusal::Changed));
        }
        if row.running.as_ref().is_none_or(|rows| !rows.is_empty()) {
            return Err(Refusal::new(
                "app_reopened",
                "CortexKit can't confirm that the app is still closed.",
            ));
        }
        if switch_files::pin(read(&target.path)?.as_deref()) != have {
            return Err(problem(&target.path, entries::Refusal::Changed));
        }
        let _hold = crate::setup::InstallHold::take_now(
            &root.join("installer-manifest.json"),
            "ck disconnect",
        )
        .map_err(|_| super::run::lock_error(journal::LockError::Busy(None)))?;
        // The new loader never needs the old plugins' marker. Delete it while
        // the loader is still present, so either side works after a power cut.
        record::erase_switched(root, target.app, target.move_id.as_deref())?;
        let current = bytes.as_deref();
        match action {
            BackAction::Write(text) => entries::apply(&target.path, current, &text),
            BackAction::Delete => {
                current.map_or(Ok(()), |bytes| entries::apply_delete(&target.path, bytes))
            }
            BackAction::Unchanged => Ok(()),
        }
        .map_err(|reason| problem(&target.path, reason))?;
    }
    Ok(())
}

pub(super) async fn retry_notices(
    lock: &mut Locked,
    wire: &mut impl OwnAppsParts,
) -> Result<(), Refusal> {
    for notice in lock.current().went_back.clone() {
        if protocol::went_back(wire, &notice).await.is_ok() {
            lock.update(|journal| journal.went_back.retain(|row| row != &notice))
                .map_err(|()| driver::recovery_error())?;
        }
    }
    Ok(())
}

pub async fn disconnect(
    root: &Path,
    options: BackOptions,
    wire: &mut impl Transport,
    ui: &impl Presentation,
    interrupt: impl Future<Output = ()>,
) -> Result<Connect, Refusal> {
    let config = subc_daemon::daemon_config::default_config_home().join("cortexkit");
    disconnect_in(root, &config, options, wire, ui, interrupt).await
}

/// `disconnect` with the settings folder named, as for `connect_in`.
pub(super) async fn disconnect_in(
    root: &Path,
    config: &Path,
    options: BackOptions,
    wire: &mut impl Transport,
    ui: &impl Presentation,
    interrupt: impl Future<Output = ()>,
) -> Result<Connect, Refusal> {
    super::offered()?;
    if !ui.can_ask() && !options.yes {
        return Err(Refusal::new(
            "connect_requires_yes",
            "Run this command in a terminal, or add `--yes`.",
        ));
    }
    let mut lock = Locked::acquire(root).map_err(super::run::lock_error)?;
    let mut parts = Parts::look_in(wire, ui.terminal()).await;
    if lock.current().active.is_some() {
        super::service::restart(&mut lock, &mut parts, ui).await;
        return Err(connect_pending());
    }
    let stop_approval = if options.yes {
        pages::StopApproval::Yes
    } else {
        pages::StopApproval::Ask
    };
    let interrupt = std::pin::pin!(interrupt);
    let outcome = tokio::select! {
        biased;
        () = interrupt => Ok(Connect::new("paused", 130, None, "Stopped.".into(), None)),
        result = disconnect_locked(root, config, &mut lock, options, &mut parts, ui, stop_approval) => result,
    };
    super::service::restart(&mut lock, &mut parts, ui).await;
    outcome
}

/// Keeps another connect from starting between the way back and removal of
/// the programs that provide the loader. Hold it until removal finishes.
pub struct RemovalHold(Locked);

impl RemovalHold {
    pub fn forget_journal(&self) -> Result<(), Refusal> {
        self.0
            .remove_finished()
            .map_err(|()| driver::recovery_error())
    }
}

pub fn removal_without_apps(root: &Path) -> Result<Option<RemovalHold>, Refusal> {
    super::offered()?;
    let lock = Locked::acquire(root).map_err(super::run::lock_error)?;
    let state = lock.current();
    if state.active.is_some() {
        return Err(connect_pending());
    }
    if state.back.is_some() || !state.completed.is_empty() {
        return Ok(None);
    }
    for app in [App::OpenCode, App::Pi] {
        if record::marker(root, app)?.is_some() {
            return Err(driver::recovery_error());
        }
    }
    Ok(Some(RemovalHold(lock)))
}

pub async fn before_removal(
    root: &Path,
    confirmed: &BackSummary,
    wire: &mut impl Transport,
    ui: &impl Presentation,
    interrupt: impl Future<Output = ()>,
) -> Result<(RemovalHold, Connect), Refusal> {
    super::offered()?;
    let mut lock = Locked::acquire(root).map_err(super::run::lock_error)?;
    if summarize(lock.current())?.as_ref() != Some(confirmed) {
        return Err(Refusal::with_code("personal_apps_changed"));
    }
    let interrupt = std::pin::pin!(interrupt);
    let config = subc_daemon::daemon_config::default_config_home().join("cortexkit");
    let mut parts = Parts::look_in(wire, ui.terminal()).await;
    let stop_approval = if ui.terminal() {
        pages::StopApproval::Ask
    } else {
        pages::StopApproval::Unavailable
    };
    let outcome = tokio::select! {
        biased;
        () = interrupt => Ok(Connect::new("paused", 130, None, "Stopped.".into(), None)),
        result = disconnect_locked(root, &config, &mut lock, BackOptions { apps: Vec::new(), yes: true, wait_minutes: 10 }, &mut parts, ui, stop_approval) => result,
    };
    super::service::restart(&mut lock, &mut parts, ui).await;
    let outcome = outcome?;
    if outcome.exit_code != 0
        || !lock.current().completed.is_empty()
        || lock.current().back.is_some()
    {
        if outcome.exit_code != 0 {
            return Ok((RemovalHold(lock), outcome));
        }
        return Err(driver::recovery_error());
    }
    Ok((RemovalHold(lock), outcome))
}

async fn disconnect_locked(
    root: &Path,
    config: &Path,
    lock: &mut Locked,
    options: BackOptions,
    parts: &mut Parts<'_, impl Transport>,
    ui: &impl Presentation,
    stop_approval: pages::StopApproval,
) -> Result<Connect, Refusal> {
    let manifest = root.join("installer-manifest.json");
    let mut live = Live {
        setup_search: false,
        wire: parts.reborrow(),
        root,
        manifest: &manifest,
        config,
        ui,
        yes: options.yes,
        key_left_in: None,
        missing_keys: BTreeSet::new(),
        projects_left: Vec::new(),
    };
    let mut pages = Pages {
        ui,
        yes: options.yes,
        stop_approval,
        last_waiting: Vec::new(),
    };
    retry_notices(lock, &mut live.wire).await?;
    let (mut back, work) = if let Some(back) = lock.current().back.clone() {
        let work: Work = driver::load(&move_file(root, &back.id, "back.json"))?
            .ok_or_else(driver::recovery_error)?;
        (back, work)
    } else {
        let mut work = look(root, lock.current(), &options.apps, &mut live.wire, ui).await?;
        let mut apps: Vec<_> = work.targets.iter().map(|target| target.app).collect();
        let moved: Vec<_> = work
            .notices
            .iter()
            .filter(|notice| notice.move_id.is_some())
            .flat_map(|notice| notice.apps.iter().copied())
            .collect();
        if !options.yes
            && !moved.is_empty()
            && ui.ask(copy::question(&moved)).await.as_deref() != Some(&[0])
        {
            return Ok(Connect::new("unchanged", 0, None, "Not now".into(), None));
        }
        if apps.is_empty() && !work.settings.is_empty() {
            apps = work
                .settings
                .iter()
                .flat_map(|job| job.apps.iter().copied())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
        }
        if apps.is_empty() {
            return Ok(Connect::new(
                "unchanged",
                0,
                None,
                copy::not_connected(&options.apps),
                None,
            ));
        }
        let closing: Vec<_> = work.targets.iter().map(|target| target.app).collect();
        if !closing.is_empty() {
            let rows = protocol::personal_apps(&mut live.wire, ui.terminal()).await?;
            for app in &closing {
                if work::app_rows(&rows, *app)?.running.is_none() {
                    return Err(Refusal::new("app_running_unknown", &format!("CortexKit can't see whether {} is still open. Close it and run `{}` again. Nothing was changed.", work::app_name(*app), copy::command(&[*app]))));
                }
            }
            if let Err(error) = work::wait_closed(
                &mut live.wire,
                &closing,
                lock,
                &mut pages,
                options.wait_minutes,
                "ck disconnect",
            )
            .await
            {
                let exit = if error.code == "apps_open_timeout" {
                    5
                } else {
                    4
                };
                return Ok(Connect::new(
                    "unchanged",
                    exit,
                    Some(error.code),
                    error.sentence,
                    None,
                ));
            }
        }
        prepare(root, &mut work)?;
        let id = journal::new_id().map_err(|()| driver::recovery_error())?;
        driver::save(&move_file(root, &id, "back.json"), &work)?;
        let back = Back {
            id,
            apps,
            step: BackStep::Entries,
            after: false,
        };
        lock.update(|journal| journal.back = Some(back.clone()))
            .map_err(|()| driver::recovery_error())?;
        (back, work)
    };

    let mut kept = false;
    let mut queued_now = false;
    loop {
        match (back.step, back.after) {
            (BackStep::Entries, false) => {
                entries_back(root, &back.id, &work, &mut live.wire, ui).await?;
                back.after = true;
            }
            (BackStep::Entries, true) => {
                back.step = BackStep::Settings;
                back.after = false;
            }
            (BackStep::Settings, false) => {
                kept = !live.go_back(&back.id, &work.settings).await?;
                if kept {
                    copy::kept_settings(ui, &back.apps);
                }
                back.after = true;
            }
            (BackStep::Settings, true) => {
                back.step = BackStep::Notify;
                back.after = false;
            }
            (BackStep::Notify, false) => {
                lock.update(|journal| {
                    for notice in &work.notices {
                        if !journal.went_back.contains(notice) {
                            journal.went_back.push(notice.clone());
                        }
                    }
                    back.after = true;
                    journal.back = Some(back.clone());
                })
                .map_err(|()| driver::recovery_error())?;
                queued_now = true;
                continue;
            }
            (BackStep::Notify, true) => {
                let kept = kept || live.back_settings_kept(&back.id)?;
                lock.update(|journal| {
                    for done in &mut journal.completed {
                        done.apps.retain(|app| !back.apps.contains(app));
                    }
                    journal.completed.retain(|done| !done.apps.is_empty());
                    journal.settings_back.clone_from(&work.deferred);
                    if kept {
                        journal.settings_back.extend(work.settings.iter().cloned());
                    }
                    journal.approved_settings = None;
                    journal.back = None;
                })
                .map_err(|()| driver::recovery_error())?;
                break;
            }
        }
        lock.update(|journal| journal.back = Some(back.clone()))
            .map_err(|()| driver::recovery_error())?;
    }
    if queued_now {
        retry_notices(lock, &mut live.wire).await?;
    }
    if !lock.current().went_back.is_empty() {
        pages::notice(ui, copy::NOTICE_PENDING);
    }
    Ok(Connect::new(
        "disconnected",
        0,
        None,
        copy::restored(&back.apps, work.had_old),
        None,
    ))
}
