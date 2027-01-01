use std::{
    ffi::OsString,
    io::{self, IsTerminal},
    path::Path,
};

use serde_json::json;
use subc_core::setup::{self, own_apps};

use super::{CkError, JsonOutput};
use subc_core::setup::presentation::SetupSession;

mod transport;
mod ui;

// Test tooling can build the shipped and fixture binaries in one invocation.
// Only the fixture may offer connect when the common switch is on for tests.
pub(super) const OFFERED: bool = setup::installation_use::OWN_APPS_RELEASED
    || (setup::installation_use::OWN_APPS_OFFERED
        && (cfg!(test) || matches!(env!("CARGO_BIN_NAME").as_bytes(), b"ck-under-test")));

pub(super) const HELP: &str = "usage:\n  ck connect [--json]\n  ck connect opencode|pi … [--yes] [--search small-model|local-engine] [--wait <minutes>] [--json]\n  ck connect --report [--json]\n  ck connect --clean-up [--yes] [--json]\n\nck connect shows which of your apps use CortexKit.\nck connect opencode switches OpenCode to the CortexKit plugin.\nck connect --clean-up deletes what only the old plugins used.\n\nExit codes: 0 finished or unchanged, 2 usage, 3 service unavailable, 4 incomplete, 5 apps still open, 130 interrupted.";
pub(super) const BACK_HELP: &str = "usage:\n  ck disconnect opencode|pi … [--yes] [--wait <minutes>] [--json]\n\nck disconnect opencode switches it back to what was there before.\n\nExit codes: 0 finished or unchanged, 2 usage, 3 service unavailable, 4 incomplete, 5 apps still open, 130 interrupted.";

#[derive(Debug)]
pub(super) enum Action {
    Status,
    Report,
    Cleanup { yes: bool },
    Back(own_apps::BackOptions),
    Change(own_apps::ConnectOptions),
}

pub(super) fn parse(tail: &[OsString]) -> Result<Action, CkError> {
    if !OFFERED {
        return Ok(Action::Status);
    }
    if matches!(tail, [arg] if arg == "--report") {
        return Ok(Action::Report);
    }
    if let Some((flag, args)) = tail.split_first() {
        if flag == "--clean-up" {
            return match args {
                [] => Ok(Action::Cleanup { yes: false }),
                [flag] if flag == "--yes" => Ok(Action::Cleanup { yes: true }),
                _ => Err(CkError::Usage(HELP.into())),
            };
        }
    }
    parse_change(tail, false)
}

pub(super) fn parse_back(tail: &[OsString]) -> Result<Action, CkError> {
    parse_change(tail, true)
}

fn parse_change(tail: &[OsString], back: bool) -> Result<Action, CkError> {
    let usage = || CkError::Usage(if back { BACK_HELP } else { HELP }.into());
    let mut options = own_apps::ConnectOptions {
        apps: Vec::new(),
        yes: false,
        search: None,
        wait_minutes: 10,
        from_setup: false,
    };
    let mut args = tail.iter();
    let mut has_wait = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("opencode") if !options.apps.contains(&own_apps::App::OpenCode) => {
                options.apps.push(own_apps::App::OpenCode)
            }
            Some("pi") if !options.apps.contains(&own_apps::App::Pi) => {
                options.apps.push(own_apps::App::Pi)
            }
            Some("--yes") if !options.yes => options.yes = true,
            Some("--search") if !back && options.search.is_none() => {
                options.search = Some(match args.next().and_then(|arg| arg.to_str()) {
                    Some("small-model") => own_apps::Search::SmallModel,
                    Some("local-engine") => own_apps::Search::LocalEngine,
                    _ => return Err(usage()),
                });
            }
            Some("--wait") if !has_wait => {
                has_wait = true;
                options.wait_minutes = args
                    .next()
                    .and_then(|arg| arg.to_str())
                    .and_then(|arg| arg.parse().ok())
                    .filter(|minutes| *minutes > 0)
                    .ok_or_else(usage)?;
            }
            _ => return Err(usage()),
        }
    }
    Ok(if back {
        if options.apps.is_empty() {
            return Err(usage());
        }
        Action::Back(own_apps::BackOptions {
            apps: options.apps,
            yes: options.yes,
            wait_minutes: options.wait_minutes,
        })
    } else if tail.is_empty() {
        Action::Status
    } else {
        Action::Change(options)
    })
}

pub(super) async fn run(
    action: Action,
    publication: Option<&Path>,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    if !OFFERED {
        return fail("connect_not_offered", own_apps::NOT_OFFERED, 2, json_output);
    }
    let root = match setup::data_directory() {
        Ok(root) => root,
        Err(_) => {
            return fail(
                "unreadable_connect_work",
                "CortexKit couldn't read or save its notes about this move.",
                4,
                json_output,
            )
        }
    };
    let terminal = io::stdin().is_terminal() && io::stdout().is_terminal() && !json_output.ckni;
    let action = match action {
        Action::Status => match own_apps::needs_resume(&root) {
            Ok(true) if terminal && !json_output.enabled => {
                Action::Change(own_apps::ConnectOptions {
                    apps: Vec::new(),
                    yes: false,
                    search: None,
                    wait_minutes: 10,
                    from_setup: false,
                })
            }
            Ok(_) => Action::Status,
            Err(error) => return fail(&error.code, &error.sentence, 4, json_output),
        },
        ref action
            if !terminal
                && match action {
                    Action::Change(options) => !options.yes,
                    Action::Back(options) => !options.yes,
                    Action::Cleanup { yes } => !yes,
                    _ => false,
                } =>
        {
            return fail(
                "connect_requires_yes",
                "Run this command in a terminal, or add `--yes`.",
                2,
                json_output,
            )
        }
        action => action,
    };
    if matches!(&action, Action::Change(options) if options.apps.is_empty())
        && !own_apps::needs_resume(&root).unwrap_or(false)
    {
        return Err(CkError::Usage(HELP.into()));
    }
    let changes = matches!(
        action,
        Action::Change(_) | Action::Back(_) | Action::Cleanup { .. }
    );
    let mut wire = match transport::Connection::open(publication).await {
        Ok(wire) if changes => wire.with_log(),
        Ok(wire) => wire,
        Err(_) => {
            return fail(
                "service_unavailable",
                "CortexKit couldn't complete this step.",
                3,
                json_output,
            )
        }
    };
    let result = match action {
        Action::Back(options) => {
            let ui = ui::Ui::new(None, terminal, json_output.enabled);
            let mut outcome =
                match own_apps::disconnect(&root, options, &mut wire, &ui, ui.interrupt()).await {
                    Ok(outcome) => outcome,
                    Err(error) => return fail_with_notices(&error.code, &error.sentence, 4, json_output, ui.take_notices()),
                };
            outcome.notices = ui.take_notices();
            return json_output
                .completion(&outcome, outcome.exit_code, || outcome.sentence.clone());
        }
        Action::Cleanup { yes } => {
            let ui = ui::Ui::new(None, terminal, json_output.enabled);
            let mut outcome = match own_apps::clean_up(&root, yes, &mut wire, &ui).await {
                Ok(outcome) => outcome,
                Err(error) => return fail(&error.code, &error.sentence, 4, json_output),
            };
            outcome.notices = ui.take_notices();
            return json_output
                .completion(&outcome, outcome.exit_code, || outcome.sentence.clone());
        }
        Action::Change(options) => {
            let ui = ui::Ui::new(None, terminal, json_output.enabled);
            let mut outcome =
                match own_apps::connect(&root, options, &mut wire, &ui, ui.interrupt()).await {
                    Ok(outcome) => outcome,
                    Err(error) => return fail_with_notices(&error.code, &error.sentence, 4, json_output, ui.take_notices()),
                };
            outcome.notices = ui.take_notices();
            if outcome.exit_code != 0 {
                if let Some(path) = wire.log_path() {
                    outcome.sentence.push_str(&format!(" Details: {}", path.display()));
                }
            }
            return json_output
                .completion(&outcome, outcome.exit_code, || outcome.sentence.clone());
        }
        Action::Status => own_apps::status(&root, terminal, &mut wire)
            .await
            .map(|status| {
                if !json_output.enabled {
                    if status.apps.is_empty() {
                        println!("CortexKit finds neither OpenCode nor Pi here. If one is installed, run this command in the terminal in which you start it.");
                    }
                    for row in &status.apps {
                        println!("{}: {}", row.app, row.text);
                    }
                    if status.step.is_some() {
                        println!("Between the two: run `ck connect` again");
                    }
                    if let Some(back) = &status.disconnect {
                        println!("{back}");
                    }
                }
                json!({"mode":"status", "status":status})
            }),
        Action::Report => {
            let mut pages = Vec::new();
            own_apps::report(&root, &mut wire, |rows| {
                if json_output.enabled {
                    pages.push(rows);
                } else {
                    for row in rows {
                        println!("{}", row.sentence());
                    }
                }
            })
            .await
            .map(|()| json!({"mode":"report", "pages":pages}))
        }
    };
    match result {
        Ok(value) if json_output.enabled => json_output.print(&value),
        Ok(_) => Ok(()),
        Err(error) => fail(&error.code, &error.sentence, 4, json_output),
    }
}

/// One sentence for each app of the person that still runs the plugin from before
/// an update or its undo. It stops nothing and asks the person nothing.
pub(super) async fn still_open(
    publication: Option<&Path>,
    plugin: own_apps::NextPlugin,
    log: impl FnOnce(&str),
) -> Vec<String> {
    if !OFFERED {
        return Vec::new();
    }
    let root = match setup::data_directory() {
        Ok(root) => root,
        Err(error) => {
            log(&error);
            return Vec::new();
        }
    };
    let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    let connect = transport::Connection::open(publication);
    own_apps::still_open(&root, terminal, plugin, connect, log).await
}

pub(super) async fn before_removal(
    root: &Path,
    confirmed: Option<&own_apps::BackSummary>,
    session: Option<&SetupSession>,
    publication: Option<&Path>,
    terminal: bool,
    json: bool,
) -> Result<own_apps::RemovalHold, CkError> {
    if let Some(guard) = own_apps::removal_without_apps(root).map_err(setup_error)? {
        return Ok(guard);
    }
    let confirmed = confirmed
        .ok_or_else(|| CkError::Message("CortexKit couldn't complete this step.".into()))?;
    let ui = ui::Ui::new(session, terminal, json);
    let mut wire = transport::Connection::open(publication)
        .await
        .map_err(|_| CkError::Message("CortexKit couldn't complete this step.".into()))?;
    let (guard, outcome) =
        own_apps::before_removal(root, confirmed, &mut wire, &ui, ui.interrupt())
            .await
            .map_err(setup_error)?;
    if outcome.exit_code != 0 {
        let output = JsonOutput::from(json);
        if !json {
            if let Some(stream) = session.and_then(SetupSession::stream) {
                stream.forward_error(
                    outcome.code.as_deref().unwrap_or("disconnect_incomplete"),
                    &outcome.sentence,
                    true,
                    None,
                );
                return Err(CkError::RenderedExit {
                    exit_code: outcome.exit_code,
                });
            }
        }
        fail(
            outcome.code.as_deref().unwrap_or("disconnect_incomplete"),
            &outcome.sentence,
            outcome.exit_code,
            output,
        )?;
    }
    Ok(guard)
}

fn fail(code: &str, sentence: &str, exit: i32, json_output: JsonOutput) -> Result<(), CkError> {
    fail_with_notices(code, sentence, exit, json_output, Vec::new())
}

fn fail_with_notices(
    code: &str,
    sentence: &str,
    exit: i32,
    json_output: JsonOutput,
    notices: Vec<String>,
) -> Result<(), CkError> {
    if json_output.enabled {
        let mut reply = json!({"code":code,"message":sentence,"exit_code":exit});
        if !notices.is_empty() {
            reply["notices"] = json!(notices);
        }
        json_output.print(&reply)?;
    } else {
        eprintln!("{sentence}");
    }
    Err(CkError::RenderedExit { exit_code: exit })
}

pub(super) async fn after_setup(
    request: &setup::SetupRequest,
    session: &SetupSession,
    connection: Option<&Path>,
    terminal: bool,
) -> Result<(), CkError> {
    if !OFFERED || request.uninstall || request.dry_run || !setup::is_bare_setup(request) {
        return Ok(());
    }
    let root = setup::data_directory().map_err(CkError::Message)?;
    let use_file = setup::installation_use::UseFile::read(&root).map_err(CkError::Message)?;
    let resume = own_apps::needs_resume(&root).map_err(setup_error)?;
    if !resume
        && !use_file
            .as_ref()
            .is_some_and(setup::installation_use::UseFile::own_apps)
    {
        return Ok(());
    }
    if !terminal && !request.yes && session.stream().is_none() {
        return Ok(());
    }
    if let Some(stream) = session.stream() {
        stream.defer_stop_for_choice();
    }
    session.freeze();
    let own_apps_only = super::ck_setup_cli::installation_use::small(request);
    let ui = ui::Ui::new(Some(session), terminal, false);
    let mut wire = transport::Connection::open(connection)
        .await
        .map_err(|_| CkError::Message("CortexKit couldn't complete this step.".into()))?;
    let options = own_apps::ConnectOptions {
        apps: Vec::new(),
        yes: request.yes,
        search: use_file
            .and_then(|file| file.search_by_meaning())
            .or(own_apps_only.then_some(false))
            .map(|yes| {
                if yes {
                    own_apps::Search::LocalEngine
                } else {
                    own_apps::Search::SmallModel
                }
            }),
        wait_minutes: 10,
        from_setup: true,
    };
    let outcome = match own_apps::connect(&root, options, &mut wire, &ui, ui.interrupt()).await {
        Ok(outcome) => outcome,
        Err(error) if error.code == "connect_parts_too_old" => {
            if let Some(stream) = session.stream() {
                stream.forward_error(&error.code, &error.sentence, true, None);
                return Err(CkError::RenderedExit { exit_code: 4 });
            }
            return Err(setup_error(error));
        }
        Err(error) => return Err(setup_error(error)),
    };
    if let Some(stream) = session.stream() {
        if outcome.exit_code != 0 && outcome.exit_code != 130 {
            stream.forward_error(
                outcome.code.as_deref().unwrap_or("connect_incomplete"),
                &outcome.sentence,
                true,
                None,
            );
        } else {
            stream.important(&outcome.sentence);
        }
    } else if let Some(screen) = session.screen() {
        screen.follow_up_progress(Vec::new());
        screen.important(&outcome.sentence);
    } else {
        println!("{}", outcome.sentence);
    }
    if outcome.exit_code != 0 {
        return Err(CkError::RenderedExit {
            exit_code: outcome.exit_code,
        });
    }
    Ok(())
}

pub(super) fn setup_error(error: own_apps::Refusal) -> CkError {
    CkError::Rejected {
        code: Some(error.code),
        message: error.sentence,
    }
}
