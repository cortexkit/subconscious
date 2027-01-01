//! Decoders for the app inventory and data move. Only counts, decisions and
//! validated states leave this boundary when reporting progress.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use subc_protocol::error_codes;

use super::{entries::App, service::CommandLine};

#[cfg(test)]
mod tests;

const HARNESSES: &str = "thalamus-harness";
const CONTEXT: &str = "magic-context";
const AFT: &str = "aft";
pub(super) const WENT_BACK: &str = "app_move.went_back";
pub(super) const UNREADABLE: &str = "A part of CortexKit gave an answer that `ck` can't read. Nothing was changed. Update CortexKit and try again.";

/// Third-Party Harnesses answers so while it lets no person's own chats in, and the
/// other parts pass it on as their own answer.
pub(super) const OWN_CHATS_LOCKED: &str = "personal_chats_off";
const HARNESSES_TOO_OLD: &str =
    "Third-Party Harnesses needs an update. Run ck upgrade, then try again.";

pub(super) async fn went_back(
    parts: &mut impl OwnAppsParts,
    notice: &super::journal::WentBack,
) -> Result<(), Refusal> {
    let mut body = json!({"apps": notice.apps.iter().map(|app| app.wire()).collect::<Vec<_>>()});
    if let Some(id) = &notice.move_id {
        body["move_id"] = json!(id);
    }
    let reply: Value = decode(
        parts
            .call(CONTEXT, WENT_BACK, body, Duration::from_secs(10))
            .await?,
    )?;
    match (notice.move_id.as_ref(), reply.get("move")) {
        (None, Some(Value::Null)) | (Some(_), Some(Value::Object(_))) => Ok(()),
        _ => Err(Refusal::unreadable()),
    }
}

const ENVIRONMENT: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "OPENCODE_CONFIG_DIR",
    "OPENCODE_DB",
    "OPENCODE_DISABLE_CHANNEL_DB",
    "PI_CODING_AGENT_DIR",
    "PI_CODING_AGENT_SESSION_DIR",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Refusal {
    pub code: String,
    pub sentence: String,
    /// What was found, for the setup log. The person reads only the sentence.
    pub(super) found: Option<&'static str>,
    pub(super) part: Option<(String, String)>,
}

impl Refusal {
    pub(super) fn new(code: &str, sentence: &str) -> Self {
        // Whoever passes this on, and with whichever words, only one part can help.
        let sentence = if code == OWN_CHATS_LOCKED {
            HARNESSES_TOO_OLD
        } else {
            sentence
        };
        Self {
            code: code.into(),
            sentence: sentence.into(),
            found: None,
            part: None,
        }
    }

    pub(super) fn found(mut self, found: &'static str) -> Self {
        self.found = Some(found);
        self
    }

    fn unreadable() -> Self {
        Self::new("unreadable_reply", UNREADABLE)
    }

    pub(super) fn with_code(code: &str) -> Self {
        if code.is_empty()
            || code.len() > 64
            || !code
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
        {
            return Self::unreadable();
        }
        let sentence = match code {
            error_codes::MODULE_WARMING | error_codes::MODULE_RELOADING => {
                "A part of CortexKit is still starting. Try again in a minute."
            }
            _ => "CortexKit couldn't complete this step.",
        };
        Self::new(code, sentence)
    }

    pub(super) fn unconfirmed() -> Self {
        Self::new(
            "connect_outcome_unknown",
            "CortexKit got no answer. Run `ck connect` again to check what happened.",
        )
    }

    pub(super) fn is_unconfirmed(&self) -> bool {
        self.code == "connect_outcome_unknown"
    }

    pub(super) fn from_wire(value: &Value) -> Self {
        let error = value["code"]
            .as_str()
            .map_or_else(Self::unreadable, Self::with_code);
        error.with_reported_sentence(value["message"].as_str())
    }

    pub(super) fn with_part(mut self, module: &str, operation: &str) -> Self {
        self.part = Some((module.into(), operation.into()));
        self
    }

    pub(super) fn with_reported_sentence(mut self, sentence: Option<&str>) -> Self {
        if self.code == OWN_CHATS_LOCKED {
            return self;
        }
        // A part may return a technical token or traceback instead of a
        // sentence. Keep those out of the terminal and show the usual refusal.
        if let Some(sentence) = sentence.map(str::trim).filter(|line| {
            line.len() <= 400
                && line.contains(' ')
                && line.ends_with(['.', '!', '?'])
                && !line.chars().any(char::is_control)
        }) {
            self.sentence = crate::terminal_text::one_line(sentence);
        }
        self
    }
}

// Text from the apps may contain terminal escapes, line breaks or direction
// overrides. A title must never be able to draw another line or prompt.
pub(super) fn terminal_name(text: &str) -> String {
    text.chars()
        .take(512)
        .map(|ch| match ch {
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => '?',
            ch if ch.is_control() => '?',
            ch => ch,
        })
        .collect()
}

#[derive(Deserialize)]
pub(super) struct Inventory {
    pub(super) apps: Vec<PersonalApp>,
}

#[derive(Deserialize)]
pub(super) struct PersonalApp {
    // The inventory may include apps other than OpenCode and Pi.
    pub(super) harness: String,
    pub(super) version: String,
    pub(super) supported: bool,
    pub(super) reason: Option<String>,
    pub(super) config_dir: PathBuf,
    pub(super) store: Option<PathBuf>,
    pub(super) entry: Entry,
    pub(super) running: Option<Vec<Running>>,
    pub(super) default_model: Option<DefaultModel>,
}

/// The model the app starts a chat with, by the app's own names.
#[derive(Deserialize)]
pub(super) struct DefaultModel {
    provider: String,
    model: String,
}

impl DefaultModel {
    /// As the settings of the old plugins write a model.
    pub(super) fn name(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

impl PersonalApp {
    pub(super) fn app(&self) -> Option<App> {
        match self.harness.as_str() {
            "opencode2" => Some(App::OpenCode),
            "pi" => Some(App::Pi),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Entry {
    pub(super) file: PathBuf,
    pub(super) key: String,
    pub(super) value: String,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Running {
    pub(super) pid: Option<u32>,
    pub(super) folder: Option<String>,
    pub(super) kind: RunningKind,
    pub(super) busy: Option<bool>,
    pub(super) stop: Option<CommandLine>,
    pub(super) start: Option<CommandLine>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunningKind {
    Window,
    Server,
    Service,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
pub(super) struct Profile {
    pub(super) profile_id: String,
}

#[derive(Deserialize)]
struct Check {
    ok: bool,
    reason: Option<String>,
    message: Option<String>,
}

fn decode_write<T: DeserializeOwned>(reply: Value) -> Result<T, Refusal> {
    decode(reply).map_err(|error| {
        if error.code == "unreadable_reply" {
            Refusal::unconfirmed()
        } else {
            error
        }
    })
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MoveState {
    Running,
    Ready,
    Failed,
    Switched,
    GivenUp,
}

#[derive(Deserialize)]
struct MoveReply {
    #[serde(rename = "move")]
    movement: Movement,
}

#[derive(Deserialize)]
pub(super) struct Movement {
    move_id: String,
    pub(super) state: MoveState,
    pub(super) checked_at_ms: Option<u64>,
    pub(super) projects: Option<Progress>,
    pub(super) chats: Option<Progress>,
    pub(super) messages: Option<Progress>,
    pub(super) account: Option<Vec<Account>>,
    pub(super) problem: Option<Value>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(super) struct Progress {
    pub(super) done: u64,
    pub(super) total: u64,
    #[serde(default, skip_serializing)]
    pub(super) left: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct Account {
    pub(super) kind: String,
    old: u64,
    pub(super) brought: u64,
    pub(super) left: u64,
    #[serde(default)]
    unexplained: u64,
}

impl Movement {
    pub(super) fn check_account(&self) -> Result<(), Refusal> {
        if self
            .problem
            .as_ref()
            .is_some_and(|p| p["code"] == "account_open")
            || self.account.as_ref().is_some_and(|rows| {
                rows.iter().any(|row| {
                    row.unexplained != 0 || row.brought.checked_add(row.left) != Some(row.old)
                })
            })
        {
            return Err(Refusal::new(
                "account_open",
                "Some items were neither moved nor left behind for a known reason.",
            )
            .with_part(CONTEXT, "app_move.status"));
        }
        if self.state == MoveState::Failed {
            return Err(self
                .problem
                .as_ref()
                .map_or_else(Refusal::unreadable, Refusal::from_wire)
                .with_part(CONTEXT, "app_move.status"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum MoveRequest<'a> {
    Start { apps: &'a [App] },
    Status,
    LookAgain,
    GiveUp,
    Switched,
}

impl MoveRequest<'_> {
    fn wire(self, id: &str) -> (&'static str, Value) {
        let mut params = json!({"move_id": id});
        let method = match self {
            Self::Start { apps } => {
                params["apps"] = json!(apps);
                "app_move.start"
            }
            Self::Status => "app_move.status",
            Self::LookAgain => "app_move.look_again",
            Self::GiveUp => "app_move.give_up",
            Self::Switched => "app_move.switched",
        };
        (method, params)
    }
}

/// Only this boundary knows how to send a request to another part. The caller
/// decides which failures can be retried after reading durable state.
pub(super) trait OwnAppsParts {
    fn service_environment(&self) -> bool {
        false
    }

    fn note_failure(&mut self, _step: super::journal::Step, _error: &Refusal) {}

    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Refusal>;
}

const REPLY: Duration = Duration::from_secs(10);
const PROOF: Duration = Duration::from_secs(60);

pub(super) fn decode<T: DeserializeOwned>(mut reply: Value) -> Result<T, Refusal> {
    if let Some(error) = reply.get("error") {
        return Err(Refusal::from_wire(error));
    }
    let body = reply.get_mut("result").map(Value::take);
    serde_json::from_value(body.unwrap_or(reply)).map_err(|_| Refusal::unreadable())
}

fn include_environment(params: &mut Value, terminal: bool) {
    if terminal {
        let env: BTreeMap<_, _> = ENVIRONMENT
            .iter()
            .filter_map(|&name| std::env::var(name).ok().map(|value| (name, value)))
            .collect();
        params["env"] = json!(env);
    }
}

pub(super) async fn personal_apps(
    parts: &mut impl OwnAppsParts,
    terminal: bool,
) -> Result<Inventory, Refusal> {
    let mut params = json!({});
    include_environment(&mut params, terminal);
    if terminal && parts.service_environment() {
        if let Ok(value) = std::env::var("XDG_STATE_HOME") {
            params["env"]["XDG_STATE_HOME"] = json!(value);
        }
    }
    decode(
        parts
            .call(HARNESSES, "personal.apps", params, REPLY)
            .await?,
    )
}

pub(super) async fn ensure_profile(
    parts: &mut impl OwnAppsParts,
    app: &PersonalApp,
    terminal: bool,
) -> Result<Profile, Refusal> {
    let mut params = json!({"harness": app.harness, "config_dir": app.config_dir});
    if let Some(store) = &app.store {
        params["store"] = json!(store);
    }
    include_environment(&mut params, terminal);
    decode_write(
        parts
            .call(HARNESSES, "personal.ensure_profile", params, REPLY)
            .await?,
    )
}

pub(super) async fn check_app(
    parts: &mut impl OwnAppsParts,
    profile_id: &str,
    terminal: bool,
    fallback: &str,
) -> Result<(), Refusal> {
    let mut params = json!({"profile_id": profile_id});
    include_environment(&mut params, terminal);
    let reply: Check = decode(
        parts
            .call(HARNESSES, "personal.check_app", params, PROOF)
            .await?,
    )?;
    if reply.ok {
        Ok(())
    } else {
        Err(Refusal::new(
            reply.reason.as_deref().unwrap_or("app_proof_failed"),
            reply
                .message
                .as_deref()
                .filter(|message| !message.is_empty())
                .unwrap_or(fallback),
        )
        .with_part(HARNESSES, "personal.check_app"))
    }
}

pub(super) async fn movement(
    parts: &mut impl OwnAppsParts,
    id: &str,
    request: MoveRequest<'_>,
) -> Result<Movement, Refusal> {
    let (method, params) = request.wire(id);
    let response = parts.call(CONTEXT, method, params, REPLY).await?;
    let writes = !matches!(request, MoveRequest::Status);
    let reply: MoveReply = if writes {
        decode_write(response)
    } else {
        decode(response)
    }
    .map_err(|error| error.with_part(CONTEXT, method))?;
    if reply.movement.move_id != id
        || (matches!(request, MoveRequest::LookAgain) && reply.movement.state != MoveState::Running)
    {
        let error = if writes {
            Refusal::unconfirmed()
        } else {
            Refusal::unreadable()
        };
        return Err(error.with_part(CONTEXT, method));
    }
    Ok(reply.movement)
}

#[derive(Deserialize)]
pub(super) struct ReportPage {
    pub(super) left: Vec<ReportRow>,
    pub(super) next: Option<Value>,
}

#[derive(Deserialize)]
pub(super) struct ReportRow {
    pub(super) kind: String,
    pub(super) reason: String,
    pub(super) name: Option<String>,
    pub(super) folder: Option<String>,
    pub(super) count: u64,
}

impl ReportRow {
    pub(super) fn missed_chat(&self) -> Option<String> {
        if self.kind != "chat" || matches!(self.reason.as_str(), "subagent" | "other_app") {
            return None;
        }
        use crate::terminal_text::one_line;
        let name = self.name.as_deref().unwrap_or("Untitled chat");
        let folder = self
            .folder
            .as_deref()
            .map_or_else(String::new, |path| format!(" ({})", one_line(path)));
        let reason = match self.reason.as_str() {
            "not_in_app" => "The chat wasn't found in the app.",
            "cannot_read" => "The old chat couldn't be read.",
            "folder_not_found" => "The chat's folder wasn't found.",
            "no_project" => "No project was found for this chat.",
            "not_in_chat" => "The item wasn't found in the chat.",
            "already_there" => "A copy of this chat is already there.",
            _ => "This chat stayed in the old data.",
        };
        Some(format!("{}{}: {reason}", one_line(name), folder))
    }

    pub(super) fn group(&self) -> &'static str {
        if !matches!(
            self.kind.as_str(),
            "chat" | "summary" | "memory" | "note" | "primer"
        ) {
            return "left behind";
        }
        match self.reason.as_str() {
            "subagent" => "subagent chat",
            "not_in_app" => "not in the app",
            "other_app" => "in another app",
            "cannot_read" => "could not read",
            "folder_not_found" => "folder not found",
            "no_project" => "no project",
            "not_in_chat" => "not in the chat",
            "already_there" => "already there",
            "changed_in_both" => "changed_in_both",
            _ => "left behind",
        }
    }
}

pub(super) async fn report(
    parts: &mut impl OwnAppsParts,
    id: &str,
    next: Option<Value>,
) -> Result<ReportPage, Refusal> {
    let mut params = json!({"move_id": id, "limit": 100});
    if let Some(next) = next {
        params["after"] = next;
    }
    decode(
        parts
            .call(CONTEXT, "app_move.report", params, REPLY)
            .await?,
    )
}

#[derive(Deserialize)]
pub(super) struct OldSettings {
    pub(super) report: Value,
    pub(super) unreadable: Option<UnreadableSettings>,
    #[serde(default)]
    pub(super) projects: Vec<ReportProject>,
}

#[derive(Deserialize)]
pub(super) struct ReportProject {
    pub(super) project_id: String,
    pub(super) folders: Vec<PathBuf>,
}

#[derive(Deserialize)]
pub(super) struct UnreadableSettings {
    pub(super) file: PathBuf,
    pub(super) reason: UnreadableReason,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum UnreadableReason {
    NotJson,
    NoAccess,
}

/// Read the choices before anything starts. The move report is a different
/// operation: its rows describe the data that was copied or left behind.
pub(super) async fn old_settings(
    parts: &mut impl OwnAppsParts,
    apps: &[App],
    move_id: Option<&str>,
) -> Result<OldSettings, Refusal> {
    let mut params = json!({"apps": apps});
    if let Some(id) = move_id {
        params["move_id"] = json!(id);
    }
    let explain = |error: Refusal| match error.code.as_str() {
        "unknown_method" | "method_not_found" => Refusal::unreadable(),
        _ => error,
    };
    let response = parts
        .call(CONTEXT, "app_move.settings", params, REPLY)
        .await
        .map_err(explain)?;
    let settings: OldSettings = decode(response).map_err(explain)?;
    if matches!(settings.report, Value::Null | Value::Object(_))
        && (settings.unreadable.is_none() || settings.report.is_null())
    {
        Ok(settings)
    } else {
        Err(Refusal::unreadable())
    }
}

pub(super) async fn checked_move(
    parts: &mut impl OwnAppsParts,
    id: &str,
    poll_interval: Duration,
    mut progress: impl FnMut(&Movement),
) -> Result<Movement, Refusal> {
    for _ in 0..10 {
        // A look that found more data to copy isn't sufficient. Only a look
        // with no further copies yields a checked ready state.
        movement(parts, id, MoveRequest::LookAgain).await?;
        let ready = poll_ready(parts, id, poll_interval, &mut progress).await?;
        if ready.checked_at_ms.is_some() {
            return Ok(ready);
        }
    }
    Err(Refusal::new(
        "apps_still_writing",
        "CortexKit couldn't complete this step.",
    ))
}

pub(super) async fn poll_ready(
    parts: &mut impl OwnAppsParts,
    id: &str,
    poll_interval: Duration,
    mut progress: impl FnMut(&Movement),
) -> Result<Movement, Refusal> {
    loop {
        let status = movement(parts, id, MoveRequest::Status).await?;
        status.check_account()?;
        progress(&status);
        match status.state {
            MoveState::Ready => return Ok(status),
            MoveState::Running => tokio::time::sleep(poll_interval).await,
            _ => return Err(Refusal::unreadable()),
        }
    }
}
