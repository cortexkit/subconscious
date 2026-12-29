//! Decoders for the app inventory and data move. Only counts, decisions and
//! validated states leave this boundary when reporting progress.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use super::entries::App;

#[cfg(test)]
mod tests;

const HARNESSES: &str = "thalamus-harness";
const CONTEXT: &str = "magic-context";
const AFT: &str = "aft";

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
pub(super) struct Refusal {
    pub(super) code: String,
    pub(super) sentence: String,
}

impl Refusal {
    pub(super) fn new(code: &str, sentence: &str) -> Self {
        Self {
            code: code.into(),
            sentence: sentence.into(),
        }
    }

    fn unreadable() -> Self {
        Self::new(
            "unreadable_reply",
            "CortexKit received an unreadable reply.",
        )
    }

    fn from_wire(value: &Value) -> Self {
        let Some(code) = value["code"].as_str().filter(|code| {
            !code.is_empty()
                && code.len() <= 64
                && code
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        }) else {
            return Self::unreadable();
        };
        let mut refusal = Self::new(code, "CortexKit couldn't complete this step.");
        if let Some(message) = value["message"].as_str() {
            refusal.sentence = terminal_name(message);
        }
        refusal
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
            | '\u{2066}'..='\u{2069}' => '�',
            ch if ch.is_control() => '�',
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
    pub(super) message: Option<String>,
    pub(super) config_dir: PathBuf,
    pub(super) store: Option<PathBuf>,
    pub(super) entry: Entry,
    pub(super) running: Option<Vec<Running>>,
    pub(super) default_model: Option<String>,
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

#[derive(Deserialize)]
pub(super) struct Running {
    pub(super) folder: Option<String>,
    pub(super) kind: RunningKind,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RunningKind {
    Window,
    Server,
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
            ));
        }
        if self.state == MoveState::Failed {
            return Err(self
                .problem
                .as_ref()
                .map_or_else(Refusal::unreadable, Refusal::from_wire));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum MoveRequest<'a> {
    Start {
        apps: &'a [App],
        old_plugin_stays: bool,
    },
    Status,
    LookAgain,
    GiveUp,
    Switched,
}

impl MoveRequest<'_> {
    fn wire(self, id: &str) -> (&'static str, Value) {
        let mut params = json!({"move_id": id});
        let method = match self {
            Self::Start {
                apps,
                old_plugin_stays,
            } => {
                params["apps"] = json!(apps);
                params["old_plugin_stays"] = json!(old_plugin_stays);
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

fn decode<T: DeserializeOwned>(mut reply: Value) -> Result<T, Refusal> {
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
    decode(
        parts
            .call(HARNESSES, "personal.ensure_profile", params, REPLY)
            .await?,
    )
}

pub(super) async fn check_app(
    parts: &mut impl OwnAppsParts,
    profile_id: &str,
) -> Result<(), Refusal> {
    let reply: Check = decode(
        parts
            .call(
                HARNESSES,
                "personal.check_app",
                json!({"profile_id": profile_id}),
                PROOF,
            )
            .await?,
    )?;
    if reply.ok {
        Ok(())
    } else {
        Err(Refusal::from_wire(
            &json!({"code": reply.reason, "message": reply.message}),
        ))
    }
}

pub(super) async fn movement(
    parts: &mut impl OwnAppsParts,
    id: &str,
    request: MoveRequest<'_>,
) -> Result<Movement, Refusal> {
    let (method, params) = request.wire(id);
    let reply: MoveReply = decode(parts.call(CONTEXT, method, params, REPLY).await?)?;
    if reply.movement.move_id != id
        || (matches!(request, MoveRequest::LookAgain) && reply.movement.state != MoveState::Running)
    {
        return Err(Refusal::unreadable());
    }
    Ok(reply.movement)
}

#[derive(Deserialize)]
pub(super) struct ReportPage {
    pub(super) left: Vec<ReportRow>,
    pub(super) next: Option<Value>,
    // Not output with the left-behind page: it is input to settings only.
    #[serde(flatten)]
    pub(super) settings_report: serde_json::Map<String, Value>,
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
        params["cursor"] = next;
    }
    decode(
        parts
            .call(CONTEXT, "app_move.report", params, REPLY)
            .await?,
    )
}

/// Proposed read shape for both search calls. Only an index's state and
/// counters are needed here; settings that contain keys are read separately.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SearchBackend {
    SmallModel,
    OwnService,
    Off,
    LocalEngine,
}

#[derive(Deserialize)]
pub(super) struct SearchToday {
    pub(super) backend: SearchBackend,
    pub(super) indexed: Option<Progress>,
}

pub(super) async fn search_today(
    parts: &mut impl OwnAppsParts,
    context: bool,
) -> Result<SearchToday, Refusal> {
    let (module, method) = if context {
        (CONTEXT, "embedding_today")
    } else {
        (AFT, "semantic_today")
    };
    decode(parts.call(module, method, json!({}), REPLY).await?)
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
        "Some chats are still being written.",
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
