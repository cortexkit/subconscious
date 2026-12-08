use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use ck_ui::setup::{ask_safety_on_terminal, Question, SetupScreen};
use serde_json::{json, Value};
use subc_client_rs::ConfigSafetyLevelsResponse as Levels;
use subc_control::config::{
    ConfigControlRequest as Request, ConfigControlResponse as Response, ConfigPlanView, SafetyLevel,
};
use subc_core::setup::{self, presentation::SetupSession};

use super::{
    discover_connection_file, CkClient, CkError, Command, JsonOutput, CONTROL_RESPONSE_TIMEOUT,
    OPERATOR_RESPONSE_BUDGET,
};

mod batch;
mod text;

pub(super) const HELP: &str = "ck safety — show or set the safety level\n\nusage:\n  ck safety [--json]\n  ck safety set <open|balanced|careful|locked> [--json]\n\nThe daemon decides whether the change needs approval.";

#[derive(Clone, Copy)]
pub(super) enum Action {
    Show,
    Set(SafetyLevel),
}

pub(super) fn level(word: &OsString) -> Option<SafetyLevel> {
    SafetyLevel::ALL
        .into_iter()
        .find(|level| word == level.as_str())
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    match tail {
        [] => Ok(Command::Safety(Action::Show)),
        [arg] if matches!(arg.to_str(), Some("help" | "--help" | "-h")) => {
            Ok(Command::Help(HELP.into()))
        }
        [verb, arg] if verb == "set" => level(arg)
            .map(|level| Command::Safety(Action::Set(level)))
            .ok_or_else(|| CkError::Usage(HELP.into())),
        _ => Err(CkError::Usage(HELP.into())),
    }
}

async fn connect(connection: Option<&Path>) -> Result<CkClient, CkError> {
    CkClient::connect_config_local(discover_connection_file(connection)?).await
}

async fn read(client: &mut CkClient) -> Result<(Levels, Value), CkError> {
    let reply = client
        .rpc_value_with_timeout(Request::SafetyLevels {}, CONTROL_RESPONSE_TIMEOUT)
        .await?;
    match serde_json::from_value(reply.clone())? {
        Response::SafetyLevels {
            entries,
            stamped,
            matches,
            nearest,
            differs,
        } => Ok((
            Levels::new(entries, stamped, matches, nearest, differs),
            reply,
        )),
        _ => Err(CkError::Message(
            "unexpected config.safety_levels response".into(),
        )),
    }
}

async fn plan(client: &mut CkClient, level: SafetyLevel) -> Result<Vec<ConfigPlanView>, CkError> {
    let reply = client
        .rpc_value_with_timeout(Request::PlanLevel { level }, CONTROL_RESPONSE_TIMEOUT)
        .await?;
    match serde_json::from_value(reply)? {
        Response::PlanLevel { plans } => Ok(plans),
        _ => Err(CkError::Message(
            "unexpected config.plan_level response".into(),
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    Declined,
    Unavailable,
    Failed,
}

struct Outcome {
    level: SafetyLevel,
    changed: Option<bool>,
    reason: Option<Reason>,
}

impl Outcome {
    fn applied(level: SafetyLevel, changed: bool) -> Self {
        Self {
            level,
            changed: Some(changed),
            reason: None,
        }
    }

    fn failed(level: SafetyLevel, changed: Option<bool>) -> Self {
        Self {
            level,
            changed,
            reason: Some(Reason::Failed),
        }
    }

    fn from_error(level: SafetyLevel, error: &CkError, changed: bool) -> Self {
        let reason = match error {
            CkError::Rejected {
                code: Some(code), ..
            } if !changed => match code.as_str() {
                "approval_declined" => Reason::Declined,
                "approval_surface_unavailable" => Reason::Unavailable,
                _ => Reason::Failed,
            },
            _ => Reason::Failed,
        };
        Self {
            level,
            changed: Some(changed),
            reason: Some(reason),
        }
    }

    fn json(&self) -> Value {
        let mut value = json!({
            "safety_level": self.reason.is_none().then_some(self.level),
            "safety_level_changed": self.changed,
        });
        if let Some(reason) = self.reason {
            value["safety_level_reason"] = json!(reason.as_str());
        }
        value
    }

    fn finish(&self, marker: &Result<PathBuf, String>, print: &dyn Fn(&str)) {
        let name = text::label(self.level);
        match self.reason {
            None if self.changed == Some(false) => print(&format!("Safety level: {name} (nothing changed)")),
            None => print(&format!("Safety level: {name} (applied)")),
            Some(Reason::Declined) => print(&format!("Safety level {name}: declined")),
            Some(Reason::Unavailable) => print(&format!("Safety level {name}: unavailable. This change needs the desktop app or a trusted phone.")),
            Some(Reason::Failed) => print(&format!("Safety level {name}: failed")),
        }
        if self.reason.is_some() {
            print(&format!(
                "To try again: ck safety set {}",
                self.level.as_str()
            ));
        }
        if self.reason != Some(Reason::Failed) {
            record_answer(marker, print);
        }
    }
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Declined => "declined",
            Self::Unavailable => "unavailable",
            Self::Failed => "failed",
        }
    }
}

fn marker_path() -> Result<PathBuf, String> {
    setup::data_directory().map(|directory| directory.join("safety-level-asked"))
}

fn write_marker(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(windows)]
    let created = subc_os::windows_acl::create_private_file(path);
    #[cfg(not(windows))]
    let created = {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(unix)]
        options.mode(0o600);
        options.open(path)
    };
    match created {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn record_answer(marker: &Result<PathBuf, String>, print: &dyn Fn(&str)) {
    let written = marker
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|path| write_marker(path).map_err(|error| error.to_string()));
    if let Err(error) = written {
        print(&format!(
            "Could not mark the safety question answered: {}",
            text::inline(&error)
        ));
    }
}

pub(super) async fn run(
    client: Result<CkClient, CkError>,
    action: Action,
    output: JsonOutput,
) -> Result<(), CkError> {
    match action {
        Action::Show => {
            let (status, reply) = read(&mut client?).await?;
            if output.enabled {
                output.print(&reply)
            } else {
                text::status(&status, &|line| println!("{line}"));
                Ok(())
            }
        }
        Action::Set(level) => {
            let print = |line: &str| {
                if output.enabled {
                    eprintln!("{line}")
                } else {
                    println!("{line}")
                }
            };
            let outcome = match client {
                Ok(mut client) => match read(&mut client).await {
                    Ok((status, _)) => {
                        if !output.enabled {
                            text::status(&status, &print);
                        }
                        batch::run(&mut client, &status, level, false, &print)
                            .await
                            .outcome()
                    }
                    Err(error) => read_failed(level, &error, &print),
                },
                Err(error) => read_failed(level, &error, &print),
            };
            outcome.finish(&marker_path(), &print);
            if output.enabled {
                output.print(&outcome.json())?;
            }
            if outcome.reason.is_some() {
                Err(CkError::RenderedExit { exit_code: 1 })
            } else {
                Ok(())
            }
        }
    }
}

fn read_failed(level: SafetyLevel, error: &CkError, print: &dyn Fn(&str)) -> Outcome {
    text::error(error, print);
    Outcome::failed(level, Some(false))
}

pub(super) fn interactive(ckni: bool, json: bool) -> bool {
    use std::io::IsTerminal;
    !ckni && !json && io::stdin().is_terminal() && io::stdout().is_terminal()
}

pub(super) async fn after_setup(
    connection: Option<&Path>,
    request: &setup::SetupRequest,
    explicit: Option<SafetyLevel>,
    interactive: bool,
    session: &SetupSession,
) {
    if request.dry_run || request.uninstall {
        return;
    }
    let marker = marker_path();
    let outcome = offer(
        connection,
        &marker,
        explicit,
        request.yes,
        interactive,
        |choices, selected| {
            if let Some(screen) = session.screen() {
                screen.ask(Question::safety(choices, selected))
            } else {
                session.freeze();
                plain_prompt(choices, selected)
            }
        },
        &|line| session.important(line),
    )
    .await;
    if let Some(outcome) = outcome {
        use setup::presentation::{emit, SetupEvent};
        outcome.finish(&marker, &|line| {
            emit(SetupEvent::SummaryNote { line: line.into() })
        });
    }
}

pub(super) async fn before_app(connection: Option<&Path>) {
    let term = std::env::var("TERM").ok();
    let full_screen =
        setup::presentation::full_screen_wanted(true, true, false, false, term.as_deref());
    let marker = marker_path();
    let print = |line: &str| println!("{line}");
    let outcome = offer(
        connection,
        &marker,
        None,
        false,
        true,
        |choices, selected| {
            if full_screen {
                if let Ok(screen) = SetupScreen::start(Box::new(|| std::process::exit(130))) {
                    return screen.ask(Question::safety(choices, selected));
                }
            }
            plain_prompt(choices, selected)
        },
        &print,
    )
    .await;
    if let Some(outcome) = outcome {
        outcome.finish(&marker, &print);
    }
}

fn plain_prompt(choices: &[ck_ui::setup::SafetyChoice], selected: usize) -> Option<usize> {
    ask_safety_on_terminal(
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
        choices,
        selected,
    )
    .ok()
    .flatten()
}

async fn offer(
    connection: Option<&Path>,
    marker: &Result<PathBuf, String>,
    explicit: Option<SafetyLevel>,
    yes: bool,
    interactive: bool,
    mut pick: impl FnMut(&[ck_ui::setup::SafetyChoice], usize) -> Option<usize>,
    print: &dyn Fn(&str),
) -> Option<Outcome> {
    if explicit.is_none()
        && ((!yes && !interactive) || marker.as_ref().is_ok_and(|path| path.exists()))
    {
        return None;
    }
    let started = async {
        let mut client = connect(connection).await?;
        let (status, _) = read(&mut client).await?;
        Ok((client, status))
    }
    .await;
    let (mut client, mut status) = match started {
        Ok(started) => started,
        Err(error) => return explicit.map(|level| read_failed(level, &error, print)),
    };
    if explicit.is_none() && status.matches.is_some() {
        record_answer(marker, print);
        return None;
    }
    if let Some(level) = explicit.or(yes.then_some(SafetyLevel::Balanced)) {
        return Some(
            batch::run(&mut client, &status, level, false, print)
                .await
                .outcome(),
        );
    }

    let mut selected = 1;
    while let Some(index) = pick(&text::choices(&status), selected) {
        let level = SafetyLevel::ALL[index];
        match batch::run(&mut client, &status, level, true, print).await {
            batch::Attempt::Done(outcome) => return Some(outcome),
            batch::Attempt::ChangedSinceDisplay => {
                match read(&mut client).await {
                    Ok((updated, _)) => status = updated,
                    Err(error) => return Some(read_failed(level, &error, print)),
                }
                selected = index;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests;
