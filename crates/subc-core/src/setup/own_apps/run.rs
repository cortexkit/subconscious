use std::{cell::Cell, collections::BTreeSet, future::Future, path::Path};

use serde::Serialize;

use super::{
    connection::{Parts, Transport},
    driver::{recovery_error, Driver, Search, ALREADY_CONNECTED},
    entries::App,
    journal::{Journal, LockError, Locked, Step},
    left_behind::{self, LeftBehind},
    live_settings::Live,
    machine::{self, Outcome},
    offered,
    pages::{self, Pages, Presentation, StopApproval},
    protocol::{self, MoveRequest, Refusal},
    work::app_name,
};

#[derive(Debug)]
pub struct ConnectOptions {
    pub apps: Vec<App>,
    pub yes: bool,
    pub search: Option<Search>,
    pub wait_minutes: u32,
    pub from_setup: bool,
}

#[derive(Serialize)]
pub struct Connect {
    pub state: &'static str,
    pub exit_code: i32,
    pub code: Option<String>,
    pub sentence: String,
    pub step: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_left_in: Option<String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub missing_keys: BTreeSet<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects_left: Vec<String>,
    /// What stayed in Magic Context's old database.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_behind: Vec<LeftBehind>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

pub fn needs_resume(root: &Path) -> Result<bool, Refusal> {
    offered()?;
    let journal = Journal::read(root).map_err(|_| recovery_error())?;
    Ok(journal.active.is_some() || journal.back.is_some() || !journal.restart_services.is_empty())
}

/// A stopped connection is separate from the installation. Upgrade only reads
/// this journal; the next `ck connect` still owns the move and can continue it.
pub fn pending_move_notices(root: &Path) -> Vec<&'static str> {
    offered()
        .ok()
        .and_then(|()| Journal::read(root).ok())
        .and_then(|journal| journal.active)
        .into_iter()
        .flat_map(|active| {
            let work = super::journal::directory(root)
                .join(active.id)
                .join("work.json");
            // Setup discovers its apps instead of naming them on the command line.
            super::driver::load::<super::driver::Work>(&work)
                .ok()
                .flatten()
                .map_or(active.requested, |work| {
                    work.targets.into_iter().map(|target| target.app).collect()
                })
        })
        .map(|app| match app {
            App::OpenCode => "OpenCode isn't connected yet. Run ck connect opencode to go on.",
            App::Pi => "Pi isn't connected yet. Run ck connect pi to go on.",
        })
        .collect()
}

pub(super) fn lock_error(err: LockError) -> Refusal {
    match err {
        LockError::Busy(_) => Refusal::new(
            "connect_running",
            "Another command is changing this CortexKit installation.",
        ),
        _ => recovery_error(),
    }
}

pub async fn connect(
    root: &Path,
    options: ConnectOptions,
    wire: &mut impl Transport,
    ui: &impl Presentation,
    interrupt: impl Future<Output = ()>,
) -> Result<Connect, Refusal> {
    let config = subc_daemon::daemon_config::default_config_home().join("cortexkit");
    connect_in(root, &config, options, wire, ui, interrupt).await
}

/// `connect` with the settings folder named, so that a unit test never reads
/// the settings of the person who runs it.
pub(super) async fn connect_in(
    root: &Path,
    config: &Path,
    options: ConnectOptions,
    wire: &mut impl Transport,
    ui: &impl Presentation,
    interrupt: impl Future<Output = ()>,
) -> Result<Connect, Refusal> {
    offered()?;
    if !ui.can_ask() && !options.yes {
        return Err(Refusal::new(
            "connect_requires_yes",
            "Run this command in a terminal, or add `--yes`.",
        ));
    }
    let mut lock = Locked::acquire(root).map_err(lock_error)?;
    if let Some(back) = &lock.current().back {
        pages::notice(ui, super::back_pages::pending(&back.apps).sentence);
        drop(lock);
        return super::back::disconnect_in(
            root,
            config,
            super::back::BackOptions {
                apps: Vec::new(),
                yes: options.yes,
                wait_minutes: options.wait_minutes,
            },
            wire,
            ui,
            interrupt,
        )
        .await;
    }
    if options.apps.is_empty()
        && !options.from_setup
        && lock.current().active.is_none()
        && !lock.current().restart_services.is_empty()
    {
        let mut parts = Parts::look_in(wire, ui.terminal()).await;
        super::service::restart(&mut lock, &mut parts, ui).await;
        let sentence = if lock.current().restart_services.is_empty() {
            "OpenCode is running again."
        } else {
            "CortexKit couldn't start OpenCode again."
        };
        return Ok(Connect::new("unchanged", 0, None, sentence.into(), None));
    }
    if let Err(error) = super::preflight::check(wire, options.search).await {
        super::service::restart(&mut lock, &mut Parts::new(wire, false), ui).await;
        return Err(error);
    }
    let mut parts = Parts::new(wire, true);
    if let Err(error) = super::back::retry_notices(&mut lock, &mut parts).await {
        super::service::restart(&mut lock, &mut parts, ui).await;
        return Err(error);
    }
    if !lock.current().went_back.is_empty() {
        super::service::restart(&mut lock, &mut parts, ui).await;
        return Err(Refusal::new(
            "went_back_pending",
            super::back_pages::NOTICE_PENDING,
        ));
    }
    let manifest = root.join("installer-manifest.json");
    let setup_search = options.from_setup
        && super::super::installation_use::UseFile::read(root)
            .ok()
            .flatten()
            .is_some_and(|file| file.own_apps_only());
    let mut live = Live {
        wire: parts,
        root,
        manifest: &manifest,
        config,
        ui,
        yes: options.yes,
        setup_search,
        key_left_in: None,
        missing_keys: BTreeSet::new(),
        projects_left: Vec::new(),
    };
    let mut pages = Pages {
        ui,
        yes: options.yes,
        stop_approval: if options.yes {
            StopApproval::Yes
        } else {
            StopApproval::Ask
        },
        last_waiting: Vec::new(),
    };
    let mut driver = Driver {
        root,
        manifest: &manifest,
        parts: &mut live,
        ui: &mut pages,
        search: options.search,
        wait_minutes: options.wait_minutes,
        lease: None,
        approved: None,
    };
    let stopping = Cell::new(false);
    let outcome = machine::run(&mut lock, options.apps, &mut driver, interrupt, || {
        stopping.set(true);
        pages::notice(ui, "CortexKit finishes the switch first, then it stops.");
    })
    .await;
    drop(driver);
    super::service::restart(&mut lock, &mut live.wire, ui).await;
    let step = lock
        .current()
        .active
        .as_ref()
        .map(|active| active.position.step().number());
    let mut left_behind = Vec::new();
    let mut result = match outcome {
        Outcome::Completed => {
            let done = lock.current().completed.last().ok_or_else(recovery_error)?;
            let apps = done
                .apps
                .iter()
                .copied()
                .map(app_name)
                .collect::<Vec<_>>()
                .join(" and ");
            let verb = if done.apps.len() == 1 { "uses" } else { "use" };
            if done.moved_data {
                if let Ok(status) =
                    protocol::movement(&mut live.wire, &done.id, MoveRequest::Status).await
                {
                    let accounted = |kind: &str| {
                        status
                            .account
                            .as_ref()
                            .and_then(|rows| rows.iter().find(|r| r.kind == kind))
                    };
                    let projects = status.projects.map_or(0, |row| row.done);
                    let chats = accounted("chat").map_or(0, |row| row.brought);
                    let memory = accounted("memory").map_or(0, |row| row.brought);
                    pages::notice(
                        ui,
                        format!("Moved: {projects} projects, {chats} chats, {memory} memories."),
                    );
                    let left = left_behind::look(&mut live.wire, &done.id, &status).await;
                    left.tell(ui, &apps);
                    left_behind = left.rows;
                }
            }
            if let Some(sentence) = live.own_chats_sentence() {
                pages::notice(ui, sentence);
            }
            if let Some(path) = &live.key_left_in {
                pages::notice(ui, format!("Your search key is in CortexKit's vault now. It also still stands in {path}, where the old plugin kept it. Delete it there when you don't need the old plugin any more."));
            }
            for id in &live.missing_keys {
                pages::notice(ui, format!("Your search service has no key yet, so search finds exact words only. Add it with `ck auth put --id {id}`."));
            }
            let names = done
                .apps
                .iter()
                .map(|app| match app {
                    App::OpenCode => "opencode",
                    App::Pi => "pi",
                })
                .collect::<Vec<_>>()
                .join(" ");
            pages::notice(
                ui,
                format!("To go back to the old plugins: `ck disconnect {names}`"),
            );
            Connect::new(
                "connected",
                if stopping.get() { 130 } else { 0 },
                None,
                format!("{apps} {verb} the new CortexKit plugin now."),
                step,
            )
        }
        Outcome::RolledBack(error) => match error {
            Some(error)
                if error.code == "connect_declined"
                    || error.code == ALREADY_CONNECTED
                    || options.from_setup && error.code == "no_app_to_connect" =>
            {
                Connect::new("unchanged", 0, None, error.sentence, step)
            }
            Some(error) => {
                let exit = if error.code == "apps_open_timeout" {
                    5
                } else {
                    4
                };
                let sentence = failure_sentence(&error, true);
                Connect::new("rolled_back", exit, Some(error.code), sentence, step)
            }
            None => Connect::new(
                "rolled_back",
                4,
                None,
                "CortexKit couldn't complete this step.".into(),
                step,
            ),
        },
        Outcome::Interrupted(position) => {
            if matches!(
                position.step(),
                Step::Move | Step::Settings | Step::LookAgain
            ) {
                return Ok(Connect::new(
                    "paused",
                    130,
                    None,
                    Refusal::unconfirmed().sentence,
                    step,
                ));
            }
            let command = if options.from_setup {
                "ck setup"
            } else {
                "ck connect"
            };
            Connect::new(
                "paused",
                130,
                None,
                format!("Stopped. Your apps are unchanged. Run `{command}` again to go on."),
                step,
            )
        }
        Outcome::Pending(error) => {
            let sentence = failure_sentence(&error, false);
            Connect::new("pending", 4, Some(error.code), sentence, step)
        }
        Outcome::JournalWriteFailed => return Err(recovery_error()),
    };
    result.key_left_in = live.key_left_in;
    result.missing_keys = live.missing_keys;
    result.projects_left = live.projects_left;
    result.left_behind = left_behind;
    Ok(result)
}

fn failure_sentence(error: &Refusal, rolled_back: bool) -> String {
    let Some(part) = error
        .part
        .as_ref()
        .and_then(|(module, _)| crate::setup::Component::module_display_name(module))
    else {
        return error.sentence.clone();
    };
    let mut sentence = if error.code == protocol::OWN_CHATS_LOCKED {
        // The part that passed the refusal on isn't the one that needs the update.
        error.sentence.clone()
    } else if error.sentence == "CortexKit couldn't complete this step." {
        format!("{part} couldn't complete this step.")
    } else {
        format!("{part}: {}", error.sentence)
    };
    if rolled_back {
        sentence.push_str(" Your apps still use their old plugins. Nothing was lost.");
    }
    sentence
}

impl Connect {
    pub(super) fn new(
        state: &'static str,
        exit_code: i32,
        code: Option<String>,
        sentence: String,
        step: Option<u8>,
    ) -> Self {
        Self {
            state,
            exit_code,
            code,
            sentence,
            step,
            key_left_in: None,
            missing_keys: BTreeSet::new(),
            projects_left: Vec::new(),
            left_behind: Vec::new(),
            notices: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn locked_own_chats_send_to_third_party_harnesses_whoever_reports_them() {
        const SENTENCE: &str =
            "Third-Party Harnesses needs an update. Run ck upgrade, then try again.";
        let wire =
            json!({"code":"personal_chats_off","message":"Personal chats are switched off."});
        for error in [
            Refusal::with_code("personal_chats_off"),
            Refusal::from_wire(&wire),
            Refusal::new("personal_chats_off", "Personal chats are switched off."),
        ] {
            for part in ["magic-context", "thalamus-harness", "aft"] {
                let error = error.clone().with_part(part, "app_move.start");
                assert_eq!(error.sentence, SENTENCE);
                assert_eq!(failure_sentence(&error, false), SENTENCE);
                assert_eq!(
                    failure_sentence(&error, true),
                    format!("{SENTENCE} Your apps still use their old plugins. Nothing was lost.")
                );
            }
        }
    }
}
