//! Operations that wait on apps or data. Only an idle OpenCode background
//! service can be ended here, using OpenCode's own command with consent.

use std::{collections::BTreeSet, time::Duration};

use serde::Serialize;
use tokio::time::{self, Instant};

use super::{
    driver::Interaction,
    entries::App,
    journal::Locked,
    protocol::{
        self, Inventory, MoveRequest, MoveState, Movement, OwnAppsParts, Refusal, RunningKind,
    },
    selection::Running,
    service::{self, CommandLine},
};

#[cfg(test)]
mod tests;

const POLL: Duration = Duration::from_secs(1);
const MOVE_LIMIT: Duration = Duration::from_secs(30 * 60);

pub(super) fn app_name(app: App) -> &'static str {
    match app {
        App::OpenCode => "OpenCode",
        App::Pi => "Pi",
    }
}

pub(super) fn cli_name(app: App) -> &'static str {
    match app {
        App::OpenCode => "opencode",
        App::Pi => "pi",
    }
}

/// Without a terminal the module looks only at the usual places, not at the person's `PATH`.
pub(super) fn not_found(app: App) -> Refusal {
    Refusal::new(
        "app_unavailable",
        &format!(
            "CortexKit doesn't find {0} on this computer. If {0} is installed, run this command in the terminal in which you start it.",
            app_name(app)
        ),
    )
}

pub(super) fn app_rows(inventory: &Inventory, app: App) -> Result<&protocol::PersonalApp, Refusal> {
    let mut matching = inventory.apps.iter().filter(|row| row.app() == Some(app));
    let Some(row) = matching.next().filter(|row| row.supported) else {
        return Err(not_found(app));
    };
    if matching.next().is_some() {
        return Err(Refusal::new("duplicate_app", protocol::UNREADABLE));
    }
    Ok(row)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Waiting {
    Unknown(App),
    Open(App, protocol::Running),
}

#[derive(Clone, Debug, Serialize)]
pub struct RunningApp {
    pub app: &'static str,
    pub pid: Option<u32>,
    pub folder: Option<String>,
    pub kind: RunningKind,
    pub busy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<Vec<String>>,
}

impl Waiting {
    pub(super) fn app(&self) -> App {
        match self {
            Self::Unknown(app) | Self::Open(app, _) => *app,
        }
    }

    fn commands(&self) -> Option<(&protocol::Running, &CommandLine, &CommandLine)> {
        let Self::Open(App::OpenCode, row) = self else {
            return None;
        };
        if row.kind != RunningKind::Service || row.busy != Some(false) {
            return None;
        }
        Some((
            row,
            row.stop.as_ref().filter(|cmd| cmd.usable())?,
            row.start.as_ref().filter(|cmd| cmd.usable())?,
        ))
    }

    /// A row that says more than that the app is open.
    fn needs_words(&self) -> bool {
        matches!(self, Self::Open(_, row)
            if matches!(row.kind, RunningKind::Service | RunningKind::Server) || row.busy == Some(true))
    }

    fn manual_stop(&self) -> Option<String> {
        let Self::Open(App::OpenCode, row) = self else {
            return None;
        };
        if row.kind != RunningKind::Service || row.busy == Some(true) {
            return None;
        }
        Some(format!(
            "To end OpenCode, run this in a terminal: {}",
            row.stop.as_ref().filter(|cmd| cmd.usable())?.display()
        ))
    }

    /// `window`: the app is also open in a window.
    fn sentence(&self, window: bool) -> String {
        let name = app_name(self.app());
        let Self::Open(_, row) = self else {
            return format!("CortexKit can't see whether {name} is still open.");
        };
        let location = row
            .folder
            .as_deref()
            .map(protocol::terminal_name)
            .map(|folder| format!(" in {folder}"))
            .unwrap_or_default();
        let background = if window {
            format!("{name} is open, and its service runs in the background")
        } else {
            format!("{name} runs in the background")
        };
        match row.kind {
            _ if row.busy == Some(true) => format!("{name} is working{location}"),
            RunningKind::Server => format!("{name}, a server that you started yourself{location}"),
            RunningKind::Service if row.busy.is_none() => {
                format!("{background}. CortexKit can't tell whether it is working.")
            }
            RunningKind::Service if window => format!("{background}."),
            RunningKind::Service => format!("{background}, without a window."),
            _ => name.into(),
        }
    }

    pub(super) fn running_app(&self) -> Option<RunningApp> {
        let Self::Open(app, row) = self else {
            return None;
        };
        let usable = |command: &Option<CommandLine>| {
            command
                .as_ref()
                .filter(|cmd| cmd.usable())
                .map(|cmd| cmd.0.clone())
        };
        Some(RunningApp {
            app: app_name(*app),
            pid: row.pid,
            folder: row.folder.as_deref().map(protocol::terminal_name),
            kind: row.kind,
            busy: row.busy,
            stop: usable(&row.stop),
            start: usable(&row.start),
        })
    }
}

/// What the person reads about one app, however many of its processes run.
fn entry(blocked: &[Waiting], app: App) -> String {
    let rows = || blocked.iter().filter(move |row| row.app() == app);
    let window = rows().any(|row| {
        matches!(row, Waiting::Open(_, row)
            if matches!(row.kind, RunningKind::Window | RunningKind::Unknown))
    });
    let mut sentences = Vec::new();
    for sentence in rows()
        .filter(|row| row.needs_words())
        .map(|row| row.sentence(window))
        .chain(rows().filter_map(Waiting::manual_stop))
    {
        if !sentences.contains(&sentence) {
            sentences.push(sentence);
        }
    }
    if sentences.is_empty() {
        sentences.extend(rows().next().map(|row| row.sentence(window)));
    }
    let last = sentences.len().saturating_sub(1);
    for sentence in &mut sentences[..last] {
        if !sentence.ends_with('.') {
            sentence.push('.');
        }
    }
    sentences.join(" ")
}

/// One entry for each app that is still open.
pub(super) fn entries(blocked: &[Waiting]) -> Vec<String> {
    let mut apps = Vec::new();
    for app in blocked.iter().map(Waiting::app) {
        if !apps.contains(&app) {
            apps.push(app);
        }
    }
    apps.into_iter().map(|app| entry(blocked, app)).collect()
}

async fn waiting(
    parts: &mut impl OwnAppsParts,
    apps: &[App],
    terminal: bool,
    must_close: bool,
) -> Result<Vec<Waiting>, Refusal> {
    let looked = protocol::personal_apps(parts, terminal).await?;
    running(&looked, apps, must_close)
}

/// Which of `apps` are open, or may be, as `looked` found them. An open app counts
/// only with `must_close`.
pub(super) fn running(
    looked: &Inventory,
    apps: &[App],
    must_close: bool,
) -> Result<Vec<Waiting>, Refusal> {
    let mut blocked = Vec::new();
    for &app in apps {
        let row = app_rows(looked, app)?;
        let kinds = row.running.as_deref();
        let state = Running::observe(kinds);
        if state.permits(must_close) {
            continue;
        }
        if let Some(rows) = kinds {
            let mut rows = rows.to_vec();
            rows.sort();
            blocked.extend(rows.into_iter().map(|row| Waiting::Open(app, row)));
        } else {
            blocked.push(Waiting::Unknown(app));
        }
    }
    Ok(blocked)
}

pub(super) async fn wait_closed(
    parts: &mut impl OwnAppsParts,
    apps: &[App],
    lock: &mut Locked,
    ui: &mut impl Interaction,
    minutes: u32,
    command: &str,
) -> Result<(), Refusal> {
    let deadline = Instant::now() + Duration::from_secs(u64::from(minutes) * 60);
    let names = apps
        .iter()
        .copied()
        .map(app_name)
        .collect::<Vec<_>>()
        .join(" and ");
    let expired = |blocked: &[Waiting]| {
        let mut sentence = format!("{names} is still open after {minutes} minutes. Nothing was changed. Close it and run `{command}` again.");
        for &app in apps {
            if blocked
                .iter()
                .any(|row| row.app() == app && row.needs_words())
            {
                sentence.push(' ');
                sentence.push_str(&entry(blocked, app));
            }
        }
        Refusal::new("apps_open_timeout", &sentence)
    };
    let terminal = ui.terminal();
    let mut previous = Vec::new();
    let mut stopping = Vec::<service::StopAttempt>::new();
    loop {
        let look = waiting(parts, apps, terminal, true);
        let blocked = if stopping.is_empty() {
            time::timeout_at(deadline, look)
                .await
                .map_err(|_| expired(&previous))??
        } else {
            // A stop command can return before the service goes away. Give it
            // time to end even if the person's wait was about to expire.
            look.await?
        };
        if blocked.is_empty() {
            return Ok(());
        }
        if !terminal {
            if let Some(Waiting::Unknown(app)) = blocked
                .iter()
                .find(|row| matches!(row, Waiting::Unknown(_)))
            {
                return Err(Refusal::new("app_running_unknown", &format!("CortexKit can't see whether {} is still open. Close it and run `{command} {}` again. Nothing was changed.", app_name(*app), cli_name(*app))));
            }
        }
        let mut stop_stayed = false;
        let mut still_stopping = Vec::new();
        for attempt in stopping.drain(..) {
            if blocked.iter().any(|waiting| matches!(waiting, Waiting::Open(App::OpenCode, row) if attempt.same_process(row))) {
                if Instant::now() < attempt.check_until {
                    still_stopping.push(attempt);
                } else {
                    stop_stayed = true;
                    ui.notice(&format!("OpenCode is still running in the background. To end it, run this in a terminal: {}", attempt.stop.display()));
                    // This service never stopped. If the person ends it later,
                    // that is their stop, not one CortexKit should reverse.
                    attempt.forget(lock)?;
                }
            }
        }
        stopping = still_stopping;
        if !stopping.is_empty() {
            let check_until = stopping
                .iter()
                .map(|attempt| attempt.check_until)
                .min()
                .expect("there is a stop to check");
            time::sleep_until((Instant::now() + POLL).min(check_until)).await;
            continue;
        }
        if blocked != previous
            && !stop_stayed
            && Instant::now() < deadline
            && blocked.iter().all(|row| row.commands().is_some())
            && ui.ask_to_stop().await
        {
            // A person may take time to answer. Check that the same services are still idle.
            if waiting(parts, apps, terminal, true).await? != blocked {
                continue;
            }
            let mut attempted = BTreeSet::new();
            for (row, stop, start) in blocked.iter().filter_map(Waiting::commands) {
                if attempted.insert(stop) {
                    let attempt = service::stop(lock, row, stop, start).await?;
                    if !attempt.succeeded {
                        ui.notice(&format!(
                            "OpenCode's command to end the service didn't finish successfully: {}",
                            stop.display()
                        ));
                    }
                    stopping.push(attempt);
                }
            }
            previous = blocked;
            continue;
        }
        ui.waiting(&blocked);
        previous = blocked;
        if Instant::now() >= deadline {
            return Err(expired(&previous));
        }
        time::sleep_until((Instant::now() + POLL).min(deadline)).await;
    }
}

pub(super) async fn require_closed(
    parts: &mut impl OwnAppsParts,
    apps: &[App],
    terminal: bool,
    must_close: bool,
) -> Result<(), Refusal> {
    if waiting(parts, apps, terminal, must_close).await?.is_empty() {
        Ok(())
    } else {
        Err(Refusal::new(
            "app_reopened",
            "CortexKit can't confirm that the app is still closed.",
        ))
    }
}

pub(super) async fn start_move(
    parts: &mut impl OwnAppsParts,
    id: &str,
    apps: &[App],
    progress: impl FnMut(&Movement),
) -> Result<Movement, Refusal> {
    let start = protocol::movement(parts, id, MoveRequest::Start { apps }).await?;
    start.check_account()?;
    time::timeout(MOVE_LIMIT, protocol::poll_ready(parts, id, POLL, progress))
        .await
        .map_err(|_| move_timeout())?
}

pub(super) async fn recheck(
    parts: &mut impl OwnAppsParts,
    id: &str,
    apps: &[App],
    terminal: bool,
    progress: impl FnMut(&Movement),
) -> Result<(), Refusal> {
    require_closed(parts, apps, terminal, true).await?;
    time::timeout(
        MOVE_LIMIT,
        protocol::checked_move(parts, id, POLL, progress),
    )
    .await
    .map_err(|_| move_timeout())?
    .map_err(|error| {
        if error.code == "apps_still_writing" {
            let names = apps.iter().copied().map(app_name).collect::<Vec<_>>().join(" and ");
            Refusal::new("apps_still_writing", &format!("Some chats in {names} are still being written. Close the app and run `ck connect` again."))
        } else {
            error
        }
    })?;
    require_closed(parts, apps, terminal, true).await
}

pub(super) async fn prove(
    parts: &mut impl OwnAppsParts,
    profiles: &[(App, String)],
    terminal: bool,
    must_close: bool,
) -> Result<(), Refusal> {
    let apps: Vec<_> = profiles.iter().map(|(app, _)| *app).collect();
    require_closed(parts, &apps, terminal, must_close).await?;
    for (app, id) in profiles {
        let app = app_name(*app);
        protocol::check_app(parts, id, terminal, &format!("{app} didn't load the new plugin, so your old plugins are on again. Nothing was lost.")).await?;
        require_closed(parts, &apps, terminal, must_close).await?;
    }
    Ok(())
}

pub(super) async fn give_up(parts: &mut impl OwnAppsParts, id: &str) -> Result<(), Refusal> {
    let mut next = MoveRequest::GiveUp;
    time::timeout(MOVE_LIMIT, async {
        loop {
            match protocol::movement(parts, id, next).await {
                Err(error) if error.code == "unknown_move" => return Ok(()),
                Err(error) => return Err(error),
                Ok(reply) if reply.state == MoveState::GivenUp => return Ok(()),
                Ok(reply) if reply.state == MoveState::Running => {
                    next = MoveRequest::Status;
                    time::sleep(POLL).await;
                }
                Ok(_) => {
                    return Err(Refusal::new(
                        "could_not_give_up",
                        "CortexKit couldn't put the move back.",
                    ))
                }
            }
        }
    })
    .await
    .map_err(|_| move_timeout())?
}

fn move_timeout() -> Refusal {
    Refusal::new(
        "move_timeout",
        "Context and Memory Manager didn't answer in time.",
    )
}
