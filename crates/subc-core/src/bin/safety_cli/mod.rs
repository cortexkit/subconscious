use std::cell::RefCell;
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

use ck_ui::setup::{ask_safety_on_terminal, Question, SafetyChoice, SafetyStatus, SetupScreen};
use serde_json::{json, Value};
use subc_client_rs::ConfigSafetyLevelsResponse as Levels;
use subc_control::config::{
    ConfigControlRequest as Request, ConfigControlResponse as Response, ConfigPlanView, SafetyLevel,
};
use subc_core::setup::{
    self,
    presentation::{SetupEvent, SetupSession},
};
use subc_daemon::config_gate::{
    module_name, record_safety_asked, safety_asked_path, settings_file_problem,
};

use super::{
    discover_connection_file, CkClient, CkError, ClientControlRequest, Command, JsonOutput,
    CONTROL_RESPONSE_TIMEOUT, OPERATOR_RESPONSE_BUDGET,
};

mod batch;
mod text;

pub(super) use text::plain as plain_text;

pub(super) const HELP: &str = "ck safety — show or set the safety level\n\nusage:\n  ck safety [--json]\n  ck safety set <open|balanced|careful|locked> [--json]\n\nThe CortexKit service decides whether the change needs approval.";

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
        .rpc_value_with_timeout(Request::PlanLevelAll { level }, CONTROL_RESPONSE_TIMEOUT)
        .await;
    match reply {
        Ok(reply) => {
            return match serde_json::from_value(reply)? {
                Response::PlanLevelAll { plans } => Ok(plans),
                _ => Err(CkError::Message(
                    "unexpected config.plan_level_all response".into(),
                )),
            };
        }
        // An older service refused the request before it could create a plan.
        Err(CkError::Rejected {
            code: Some(code), ..
        }) if code == "unknown_control_op" => {}
        Err(error) => return Err(error),
    }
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

fn writes_unchanged_value(view: &ConfigPlanView, field: &subc_config::FieldChange) -> bool {
    view.level_written.is_some()
        && field.old_source == subc_config::Layer::Default
        && field.new_source == subc_config::Layer::User
        && field.old == field.new
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    /// The person gets a card for it; nothing went wrong.
    Waiting,
    Declined,
    TimedOut,
    Unavailable,
    Failed,
    /// The service changes no setting for this caller, so another try ends alike.
    Refused,
}

/// The service's word for a caller that isn't the account it runs under, or that
/// it can't recognize as such.
fn refuses_this_caller(error: &CkError) -> bool {
    matches!(error, CkError::Rejected { code: Some(code), .. } if code == "owner_required")
}

const REFUSED: &str = "The CortexKit service changes settings only for the account that it runs under, and it couldn't tell that this request came from it. Trying again won't help. If you ran ck with sudo, run it without. Otherwise, please send a report: ck doctor --issue";

/// A module that keeps its settings, because the service refuses to change its
/// settings file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LeftOut {
    module_id: String,
    /// The file and, if one is at fault, the JSON pointer of the setting. No
    /// file if the refusal is about something else.
    file: Option<String>,
    setting: Option<String>,
    sentence: String,
}

impl LeftOut {
    /// One row for each module with a refusal. `shown` says what is wrong with
    /// its file.
    fn of(shown: &Levels, plans: &[ConfigPlanView]) -> Vec<Self> {
        let mut rows = Vec::<Self>::new();
        for refusal in plans.iter().flat_map(|plan| &plan.refusals) {
            let module = &refusal.module_id;
            if rows.iter().any(|row| &row.module_id == module) {
                continue;
            }
            let error = shown
                .entries
                .iter()
                .filter(|entry| &entry.module_id == module)
                .find_map(|entry| entry.file_error.as_ref());
            let why = error.map_or_else(
                || format!("{}.", refusal.message.trim_end_matches('.')),
                |error| settings_file_problem(module, error),
            );
            let sentence = format!("{} isn't included: {why}", module_name(module));
            rows.push(Self {
                module_id: module.clone(),
                file: error.and_then(|error| error.path.clone()),
                setting: error.and_then(|error| error.pointer.clone()),
                sentence: text::plain(&sentence),
            });
        }
        rows
    }

    fn json(&self) -> Value {
        json!({"module_id": self.module_id, "file": self.file, "setting": self.setting})
    }
}

struct Outcome {
    level: SafetyLevel,
    changed: Option<bool>,
    reason: Option<Reason>,
    /// With a level that is in force: the modules it isn't in force for. With
    /// one that failed: the modules that kept it from being set.
    left_out: Vec<LeftOut>,
}

impl Outcome {
    fn applied(level: SafetyLevel, changed: bool) -> Self {
        Self {
            level,
            changed: Some(changed),
            reason: None,
            left_out: Vec::new(),
        }
    }

    fn failed(level: SafetyLevel, changed: Option<bool>) -> Self {
        Self {
            level,
            changed,
            reason: Some(Reason::Failed),
            left_out: Vec::new(),
        }
    }

    fn waiting(level: SafetyLevel) -> Self {
        Self {
            level,
            changed: Some(false),
            reason: Some(Reason::Waiting),
            left_out: Vec::new(),
        }
    }

    fn from_error(level: SafetyLevel, error: &CkError, changed: bool) -> Self {
        let reason = match error {
            error if refuses_this_caller(error) => Reason::Refused,
            CkError::ApprovalTimedOut => Reason::TimedOut,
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
            left_out: Vec::new(),
        }
    }

    fn json(&self) -> Value {
        let mut value = json!({
            "safety_level": self.reason.is_none().then_some(self.level),
            "safety_level_changed": self.changed,
        });
        if let Some(reason) = self.reason {
            value["safety_level_reason"] = json!(reason.as_str());
        } else if !self.left_out.is_empty() {
            value["safety_level_left_out"] = self.left_out.iter().map(LeftOut::json).collect();
        }
        value
    }

    /// Which modules are left out, and what the person can do about it. Empty if
    /// that isn't what this outcome is about.
    fn left_out_lines(&self) -> Vec<String> {
        if self.left_out.is_empty() || !matches!(self.reason, None | Some(Reason::Failed)) {
            return Vec::new();
        }
        let command = format!("ck safety set {}", self.level.as_str());
        let what_helps = if self.left_out.iter().any(|row| row.file.is_some()) {
            format!("Correct the file or remove that entry, then run: {command}")
        } else {
            format!("To try again: {command}")
        };
        let sentences = self.left_out.iter().map(|row| row.sentence.clone());
        sentences.chain([what_helps]).collect()
    }

    fn answered(&self) -> bool {
        !matches!(
            self.reason,
            Some(Reason::Failed | Reason::Refused | Reason::TimedOut)
        )
    }

    /// Whether setup has to say that it isn't finished. A person who declines the
    /// check has decided it.
    fn unfinished(&self) -> bool {
        !matches!(self.reason, None | Some(Reason::Declined))
    }

    /// The result for a person who runs setup in the app.
    fn app_sentence(&self) -> String {
        const LATER: &str = "You can choose one later in Settings.";
        match self.reason {
            None => format!("Safety level: {}.", text::label(self.level)),
            Some(Reason::Waiting) => format!(
                "Safety level: {}. It counts once you approve the card for it.",
                text::label(self.level)
            ),
            Some(Reason::Declined) => {
                format!("The safety level wasn't set, because the check was declined. {LATER}")
            }
            Some(Reason::TimedOut) => format!("{} {LATER}", CkError::ApprovalTimedOut),
            Some(Reason::Unavailable | Reason::Failed) => {
                format!("The safety level couldn't be set. {LATER}")
            }
            Some(Reason::Refused) => {
                "The safety level couldn't be set, because the CortexKit service refuses every change of a setting on this computer. Please tell us: help@cortexkit.io.".into()
            }
        }
    }

    fn app_note(&self, mut lines: Vec<String>) -> SetupEvent {
        let mut line = self.app_sentence();
        // The service's lines say it for most levels, and better.
        let told = lines.iter().any(|line| line.contains("later in Settings"));
        if self.reason.is_none() && !told {
            line.push_str(" You can change it later in Settings.");
        }
        if self.reason.is_some() {
            lines.clear();
        }
        lines.extend(self.left_out_lines());
        SetupEvent::StreamNote {
            kind: "safety_level",
            line,
            lines,
        }
    }

    fn app_cause(&self) -> Option<cortexkit_causes::Cause> {
        use subc_core::causes::{self, setup as words};
        Some(causes::new(match self.reason? {
            Reason::Waiting | Reason::Declined => words::NOT_APPROVED,
            Reason::TimedOut => words::APPROVAL_TIMED_OUT,
            Reason::Unavailable => words::SAFETY_LEVEL_UNAVAILABLE,
            Reason::Failed => words::SAFETY_LEVEL_FAILED,
            Reason::Refused => words::SETTINGS_CHANGE_REFUSED,
        }))
    }

    fn finish(&self, print: &dyn Fn(&str)) {
        let name = text::label(self.level);
        match self.reason {
            None if self.changed == Some(false) => print(&format!("Safety level: {name} (nothing changed)")),
            None => print(&format!("Safety level: {name} (applied)")),
            Some(Reason::Waiting) => {
                print(&format!("Safety level {name}: waits for approval"));
                print(&format!(
                    "{} {}",
                    subc_control::config::ConfigApplyWaiting::MESSAGE,
                    super::config_cli::WHERE_IT_SHOWS
                ));
                return;
            }
            Some(Reason::Declined) => print(&format!("Safety level {name}: declined")),
            Some(Reason::TimedOut) => print(&CkError::ApprovalTimedOut.to_string()),
            Some(Reason::Unavailable) => print(&format!("Safety level {name}: unavailable. This change needs the desktop app or a trusted phone.")),
            Some(Reason::Failed) => print(&format!("Safety level {name}: failed")),
            Some(Reason::Refused) => {
                return print(&format!("Safety level {name}: not set. {REFUSED}"));
            }
        }
        let left_out = self.left_out_lines();
        for line in &left_out {
            print(line);
        }
        if self.reason.is_some() && left_out.is_empty() {
            print(&format!(
                "To try again: ck safety set {}",
                self.level.as_str()
            ));
        }
    }
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Declined => "declined",
            Self::TimedOut => "timeout",
            Self::Unavailable => "unavailable",
            Self::Failed | Self::Refused => "failed",
        }
    }
}

struct QuestionCopy {
    asked: bool,
    texts: text::Cards,
}

async fn question_copy(client: &mut CkClient) -> Result<QuestionCopy, CkError> {
    let reply = client
        .rpc_value_with_timeout(Request::SafetyQuestion {}, CONTROL_RESPONSE_TIMEOUT)
        .await?;
    match serde_json::from_value(reply)? {
        Response::SafetyQuestion { asked, texts, .. } => Ok(QuestionCopy { asked, texts }),
        _ => Err(CkError::Message(
            "unexpected config.safety_question response".into(),
        )),
    }
}

async fn read_question(client: &mut CkClient) -> Result<Option<QuestionCopy>, CkError> {
    let reply = client
        .rpc_value(ClientControlRequest::ServerDescribe {})
        .await?;
    if reply["subc_ops"]
        .as_array()
        .is_some_and(|ops| ops.iter().any(|op| op == "config.safety_question"))
    {
        question_copy(client).await.map(Some)
    } else {
        Ok(None)
    }
}

async fn record_answer(
    client: &mut CkClient,
    use_daemon: Result<bool, CkError>,
    data_directory: &Result<PathBuf, String>,
    print: &dyn Fn(&str),
) {
    let written = match use_daemon {
        Ok(true) => async {
            let reply = client
                .rpc_value_with_timeout(Request::SafetyAsked {}, CONTROL_RESPONSE_TIMEOUT)
                .await?;
            match serde_json::from_value(reply)? {
                Response::SafetyAsked { asked: true, .. } => Ok(()),
                _ => Err(CkError::Message(
                    "unexpected config.safety_asked response".into(),
                )),
            }
        }
        .await
        .map_err(|error| error.to_string()),
        Ok(false) => data_directory
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|directory| {
                record_safety_asked(directory).map_err(|error| error.to_string())
            }),
        Err(error) => Err(error.to_string()),
    };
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
                        let question = read_question(&mut client).await;
                        if !output.enabled {
                            text::status(&status, &print);
                            if let Ok(Some(question)) = &question {
                                text::nutshell(&question.texts, level, &print);
                            }
                        }
                        let outcome = batch::run(&mut client, &status, level, false, &print)
                            .await
                            .outcome();
                        if outcome.answered() {
                            record_answer(
                                &mut client,
                                question.map(|q| q.is_some()),
                                &setup::data_directory(),
                                &print,
                            )
                            .await;
                        }
                        outcome
                    }
                    Err(error) => read_failed(level, &error, &print),
                },
                Err(error) => read_failed(level, &error, &print),
            };
            outcome.finish(&print);
            if output.enabled {
                output.print(&outcome.json())?;
            }
            if outcome
                .reason
                .is_some_and(|reason| reason != Reason::Waiting)
            {
                Err(CkError::RenderedExit { exit_code: 1 })
            } else {
                Ok(())
            }
        }
    }
}

fn read_failed(level: SafetyLevel, error: &CkError, print: &dyn Fn(&str)) -> Outcome {
    if refuses_this_caller(error) {
        // `finish` says it in words.
        return Outcome::from_error(level, error, false);
    }
    text::error(error, print);
    Outcome::failed(level, Some(false))
}

pub(super) fn interactive(ckni: bool, json: bool) -> bool {
    use std::io::IsTerminal;
    !ckni && !json && io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Whether no safety level is in force and nobody was asked for one yet. False
/// when the service can't tell.
pub(super) async fn nobody_was_asked(connection: Option<&Path>) -> bool {
    let look = async {
        let mut client = connect(connection).await?;
        let (status, _) = read(&mut client).await?;
        if subc_core::doctor::safety_level_is_in_force(&status) {
            return Ok(false);
        }
        let question = read_question(&mut client).await?;
        Ok::<_, CkError>(!was_asked(question.as_ref(), &setup::data_directory()))
    };
    look.await.unwrap_or(false)
}

/// A service that doesn't keep the answer itself leaves it in a file.
fn was_asked(question: Option<&QuestionCopy>, data_directory: &Result<PathBuf, String>) -> bool {
    match question {
        Some(question) => question.asked,
        None => data_directory
            .as_ref()
            .is_ok_and(|directory| safety_asked_path(directory).exists()),
    }
}

/// What a setup run did about the safety level.
pub(super) struct AfterSetup {
    /// The person read what became of it.
    pub(super) told: bool,
    /// Nothing went wrong. A "no" is an answer, not a failure.
    pub(super) well: bool,
    summary: Option<(Outcome, Vec<String>)>,
}

impl AfterSetup {
    const NOTHING_SAID: Self = Self {
        told: false,
        well: true,
        summary: None,
    };

    pub(super) async fn finish(
        &mut self,
        connection: Option<&Path>,
        turned_on: bool,
        session: &SetupSession,
    ) {
        let Some((outcome, mut nutshell)) = self.summary.take() else {
            return;
        };
        use setup::presentation::{emit, log, SetupEvent};
        if turned_on && outcome.reason.is_none() && !nutshell.is_empty() {
            // The question may have been before protection went on. Never use
            // that explanation if the daemon can't describe the protected level.
            nutshell = async {
                let mut client = connect(connection).await.ok()?;
                let question = question_copy(&mut client).await.ok()?;
                Some(text::nutshell_lines(&question.texts, outcome.level))
            }
            .await
            .unwrap_or_default();
        }
        if session.stream().is_some() {
            outcome.finish(&|line| log(line));
            let note = outcome.app_note(nutshell);
            if let Some(cause) = outcome.app_cause() {
                setup::presentation::emit_with_causes(note, subc_core::causes::one(cause));
            } else {
                emit(note);
            }
        } else {
            let note = |line: &str| emit(SetupEvent::SummaryNote { line: line.into() });
            if outcome.reason.is_none() && !nutshell.is_empty() {
                note(&format!("{} in a nutshell", text::label(outcome.level)));
                for line in nutshell {
                    note(&format!("  {line}"));
                }
            }
            outcome.finish(&note);
            if outcome.unfinished() {
                emit(SetupEvent::Unfinished);
            }
        }
    }
}

pub(super) async fn after_setup(
    connection: Option<&Path>,
    request: &setup::SetupRequest,
    explicit: Option<SafetyLevel>,
    interactive: bool,
    session: &SetupSession,
) -> AfterSetup {
    if request.dry_run || request.uninstall {
        return AfterSetup::NOTHING_SAID;
    }
    use setup::presentation::log;
    // The app shows every notice in a box of its own, so the stream gets one closing
    // note in plain words. The raw settings go to the log.
    let stream = session.stream();
    let nutshell = RefCell::new(Vec::new());
    let mut asked = false;
    let print = |line: &str| match stream {
        Some(_) => log(line),
        None => session.important(line),
    };
    let outcome = offer_with(
        connection,
        &setup::data_directory(),
        explicit,
        request.yes,
        interactive,
        |choices, selected, status| {
            if let Some(stream) = stream {
                return stream_safety_pick(session, stream, &mut asked, choices, selected, status);
            }
            if let Some(screen) = session.screen() {
                screen
                    .try_ask(Question::safety(choices, selected, status))
                    .into()
            } else {
                session.freeze();
                plain_prompt(choices, selected)
            }
        },
        &print,
        &|texts, level| *nutshell.borrow_mut() = text::nutshell_lines(texts, level),
    )
    .await;
    let Some(outcome) = outcome else {
        return AfterSetup::NOTHING_SAID;
    };
    AfterSetup {
        told: true,
        well: !matches!(outcome.reason, Some(Reason::Failed | Reason::TimedOut)),
        summary: Some((outcome, nutshell.into_inner())),
    }
}

pub(super) async fn before_app(connection: Option<&Path>) {
    let term = std::env::var("TERM").ok();
    let full_screen =
        setup::presentation::full_screen_wanted(true, true, false, false, term.as_deref());
    let print = |line: &str| println!("{line}");
    let outcome = offer(
        connection,
        &setup::data_directory(),
        None,
        false,
        true,
        |choices, selected, status| {
            if full_screen {
                if let Ok(screen) = SetupScreen::start(Box::new(|| std::process::exit(130))) {
                    return screen
                        .try_ask(Question::safety(choices, selected, status))
                        .into();
                }
            }
            plain_prompt(choices, selected)
        },
        &print,
    )
    .await;
    if let Some(outcome) = outcome {
        outcome.finish(&print);
    }
}

enum Pick {
    Level(usize),
    Skip,
    Unavailable,
}

impl From<io::Result<Option<usize>>> for Pick {
    fn from(answer: io::Result<Option<usize>>) -> Self {
        match answer {
            Ok(Some(index)) => Self::Level(index),
            Ok(None) => Self::Skip,
            Err(_) => Self::Unavailable,
        }
    }
}

const SAFETY_REASK: &str =
    "Some settings changed while you were choosing. Please check the level once more.";

fn stream_safety_pick(
    session: &SetupSession,
    stream: &setup::presentation::SetupStream,
    asked: &mut bool,
    choices: &[SafetyChoice],
    selected: usize,
    status: SafetyStatus,
) -> Pick {
    if std::mem::replace(asked, true) {
        session.important(SAFETY_REASK);
    }
    stream.try_ask_safety(choices, selected, status).into()
}

fn plain_prompt(choices: &[SafetyChoice], selected: usize) -> Pick {
    ask_safety_on_terminal(
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
        choices,
        selected,
    )
    .into()
}

async fn offer(
    connection: Option<&Path>,
    data_directory: &Result<PathBuf, String>,
    explicit: Option<SafetyLevel>,
    yes: bool,
    interactive: bool,
    pick: impl FnMut(&[SafetyChoice], usize, SafetyStatus) -> Pick,
    print: &dyn Fn(&str),
) -> Option<Outcome> {
    let nutshell = |texts: &text::Cards, level| text::nutshell(texts, level, print);
    offer_with(
        connection,
        data_directory,
        explicit,
        yes,
        interactive,
        pick,
        print,
        &nutshell,
    )
    .await
    // Every start of the app would say it. `ck setup` and `ck doctor` do.
    .filter(|outcome| explicit.is_some() || outcome.reason != Some(Reason::Refused))
}

/// `nutshell` gets the texts of the level the person picked, before it is applied.
#[allow(clippy::too_many_arguments)]
async fn offer_with(
    connection: Option<&Path>,
    data_directory: &Result<PathBuf, String>,
    explicit: Option<SafetyLevel>,
    yes: bool,
    interactive: bool,
    mut pick: impl FnMut(&[SafetyChoice], usize, SafetyStatus) -> Pick,
    print: &dyn Fn(&str),
    nutshell: &dyn Fn(&text::Cards, SafetyLevel),
) -> Option<Outcome> {
    if explicit.is_none() && !yes && !interactive {
        return None;
    }
    let started = async {
        let mut client = connect(connection).await?;
        let (status, _) = read(&mut client).await?;
        let question = read_question(&mut client).await?;
        Ok((client, status, question))
    }
    .await;
    let (mut client, mut status, mut question) = match started {
        Ok(started) => started,
        // Without a level that the person named, a service that can't answer yet is
        // no news. One that refuses for good is.
        Err(error) if refuses_this_caller(&error) => {
            let level = explicit.unwrap_or(SafetyLevel::Balanced);
            return Some(read_failed(level, &error, print));
        }
        Err(error) => return explicit.map(|level| read_failed(level, &error, print)),
    };
    let use_daemon = question.is_some();
    if explicit.is_none() {
        if was_asked(question.as_ref(), data_directory) {
            return None;
        }
        if status.matches.is_some() {
            record_answer(&mut client, Ok(use_daemon), data_directory, print).await;
            return None;
        }
    }
    if let Some(level) = explicit.or(yes.then_some(SafetyLevel::Balanced)) {
        let outcome = batch::run(&mut client, &status, level, false, print)
            .await
            .outcome();
        if outcome.answered() {
            record_answer(&mut client, Ok(use_daemon), data_directory, print).await;
        }
        return Some(outcome);
    }

    let mut selected = 1;
    let empty_cards = text::Cards::new();
    loop {
        let choices = text::choices(
            &status,
            question.as_ref().map_or(&empty_cards, |q| &q.texts),
        );
        // This question is asked once, before anybody answered it.
        let now = match text::chooser_status(&status) {
            SafetyStatus::Custom { .. } => SafetyStatus::Unanswered,
            matching => matching,
        };
        let index = match pick(&choices, selected, now) {
            Pick::Level(index) => index,
            Pick::Skip => {
                record_answer(&mut client, Ok(use_daemon), data_directory, print).await;
                return None;
            }
            Pick::Unavailable => return None,
        };
        let level = SafetyLevel::ALL[index];
        if let Some(question) = &question {
            nutshell(&question.texts, level);
        }
        match batch::run(&mut client, &status, level, true, print).await {
            batch::Attempt::Done(outcome) => {
                if outcome.answered() {
                    record_answer(&mut client, Ok(use_daemon), data_directory, print).await;
                }
                return Some(outcome);
            }
            batch::Attempt::ChangedSinceDisplay => {
                match read(&mut client).await {
                    Ok((updated, _)) => status = updated,
                    Err(error) => return Some(read_failed(level, &error, print)),
                }
                if use_daemon {
                    match question_copy(&mut client).await {
                        Ok(updated) => question = Some(updated),
                        Err(error) => return Some(read_failed(level, &error, print)),
                    }
                }
                selected = index;
            }
        }
    }
}

#[cfg(test)]
mod tests;
