//! Operations that wait on apps or data. Waiting issues reads only; it has no
//! way to close an app or send a signal to one of the returned processes.

use std::time::Duration;

use tokio::time::{self, Instant};

use super::{
    entries::App,
    protocol::{self, Inventory, MoveRequest, MoveState, Movement, OwnAppsParts, Refusal},
    selection::Running,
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

pub(super) enum Waiting {
    Unknown(App),
    Open { app: App, names: Vec<String> },
}

async fn waiting(
    parts: &mut impl OwnAppsParts,
    apps: &[App],
    terminal: bool,
    must_close: bool,
) -> Result<Vec<Waiting>, Refusal> {
    let looked = protocol::personal_apps(parts, terminal).await?;
    let mut blocked = Vec::new();
    for &app in apps {
        let row = app_rows(&looked, app)?;
        let kinds = row.running.as_deref();
        let state = Running::observe(kinds);
        if state.permits(must_close) {
            continue;
        }
        if let Some(rows) = kinds {
            let names = rows
                .iter()
                .filter_map(|row| row.folder.as_deref())
                .map(protocol::terminal_name)
                .collect();
            blocked.push(Waiting::Open { app, names });
        } else {
            blocked.push(Waiting::Unknown(app));
        }
    }
    Ok(blocked)
}

pub(super) async fn wait_closed(
    parts: &mut impl OwnAppsParts,
    apps: &[App],
    terminal: bool,
    must_close: bool,
    minutes: u32,
    mut display: impl FnMut(&[Waiting]),
) -> Result<(), Refusal> {
    let deadline = Instant::now() + Duration::from_secs(u64::from(minutes) * 60);
    let names = apps
        .iter()
        .copied()
        .map(app_name)
        .collect::<Vec<_>>()
        .join(" and ");
    let expired = || {
        Refusal::new(
        "apps_open_timeout",
        &format!("{names} is still open after {minutes} minutes. Nothing was changed. Close it and run `ck connect` again."),
    )
    };
    loop {
        let blocked = time::timeout_at(deadline, waiting(parts, apps, terminal, must_close))
            .await
            .map_err(|_| expired())??;
        if blocked.is_empty() {
            return Ok(());
        }
        if !terminal {
            if let Some(Waiting::Unknown(app)) = blocked
                .iter()
                .find(|row| matches!(row, Waiting::Unknown(_)))
            {
                return Err(Refusal::new("app_running_unknown", &format!("CortexKit can't see whether {} is still open. Close it and run `ck connect {}` again. Nothing was changed.", app_name(*app), cli_name(*app))));
            }
        }
        display(&blocked);
        if Instant::now() >= deadline {
            return Err(expired());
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
    old_plugin_stays: bool,
    progress: impl FnMut(&Movement),
) -> Result<Movement, Refusal> {
    let start = protocol::movement(
        parts,
        id,
        MoveRequest::Start {
            apps,
            old_plugin_stays,
        },
    )
    .await?;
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
        protocol::check_app(parts, id, &format!("{app} didn't load the new plugin, so your old plugins are on again. Nothing was lost.")).await?;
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
