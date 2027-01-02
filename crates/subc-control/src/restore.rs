//! Client-side bodies for `restore-run/v1`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use subc_protocol::session::Causes;

pub use subc_protocol::restore::*;

macro_rules! requests {
    ($(
        $name:ident, $tag:ident, $constant:ident, $wire:literal {
            $($(#[$attr:meta])* $field:ident: $ty:ty),* $(,)?
        }
    );+ $(;)?) => {$(
        pub const $constant: &str = $wire;

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        enum $tag {
            #[serde(rename = $wire)]
            Op,
        }

        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        #[non_exhaustive]
        pub struct $name {
            op: $tag,
            $($(#[$attr])* pub $field: $ty,)*
        }

        impl $name {
            pub const OP: &'static str = $constant;

            pub fn new($($field: $ty),*) -> Self {
                Self { op: $tag::Op, $($field,)* }
            }
        }
    )+};
}

requests! {
    RestoreNextRequest, NextOp, RESTORE_NEXT, "restore.next" { run: String };
    RestoreProgressRequest, ProgressOp, RESTORE_PROGRESS, "restore.progress" {
        run: String, opening: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        done: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        what: Option<String>,
    };
    RestoreStopRequest, StopOp, RESTORE_STOP, "restore.stop" { run: String };
    RestoreUndoRequest, UndoOp, RESTORE_UNDO, "restore.undo" { run: String };
    RestoreResumeRequest, ResumeOp, RESTORE_RESUME, "restore.resume" { run: String };
    RestoreSourceRequest, SourceOp, RESTORE_SOURCE, "restore.source" { backup: plan::PlanBackup };
    RestoreStatusRequest, StatusOp, RESTORE_STATUS, "restore.status" {};
    RestoreWatchRequest, WatchOp, RESTORE_WATCH, "restore.watch" {};
    RestoreTodoRequest, TodoOp, RESTORE_TODO, "restore.todo" { id: String, done: bool };
    RestoreDismissRequest, DismissOp, RESTORE_DISMISS, "restore.dismiss" {
        run: String,
    };
    RestoreBackupSeenRequest, BackupSeenOp, RESTORE_BACKUP_SEEN, "restore.backup_seen" {
        #[serde(flatten)]
        backup: RestoreSeenBackup,
    };
    RestoreComputersSeenRequest, ComputersSeenOp, RESTORE_COMPUTERS_SEEN, "restore.computers_seen" {
        /// `None` when this computer is signed out: the service forgets the list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        computers: Vec<RestoreSeenComputer>,
    };
}

pub const RESTORE_TODO_ADD: &str = "restore.todo_add";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum TodoAddOp {
    #[serde(rename = "restore.todo_add")]
    Op,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "TodoAddWire", into = "TodoAddWire")]
#[non_exhaustive]
pub struct RestoreTodoAddRequest {
    pub run: String,
    pub rows: Vec<RestoreTodoRow>,
    sentences: BTreeMap<String, String>,
}

impl RestoreTodoAddRequest {
    pub const OP: &'static str = RESTORE_TODO_ADD;

    pub fn new(run: String, rows: Vec<RestoreTodoRow>) -> Self {
        Self {
            run,
            rows,
            sentences: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn with_sentences(mut self, sentences: BTreeMap<String, String>) -> Self {
        self.sentences = sentences;
        self
    }

    pub fn into_rows(self) -> (String, Vec<RestoreTodoRow>, BTreeMap<String, String>) {
        (self.run, self.rows, self.sentences)
    }
}

#[derive(Serialize, Deserialize)]
struct TodoAddWire {
    op: TodoAddOp,
    run: String,
    rows: Vec<TodoRowWire>,
}

#[derive(Serialize, Deserialize)]
struct TodoRowWire {
    #[serde(flatten)]
    row: RestoreTodoRow,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sentence: Option<Value>,
}

impl From<TodoAddWire> for RestoreTodoAddRequest {
    fn from(wire: TodoAddWire) -> Self {
        let mut sentences = BTreeMap::new();
        let rows = wire
            .rows
            .into_iter()
            .map(|wire| {
                if let Some(sentence) = wire
                    .sentence
                    .as_ref()
                    .and_then(Value::as_str)
                    .and_then(refusal_sentence)
                {
                    sentences.insert(wire.row.id.clone(), sentence);
                }
                wire.row
            })
            .collect();
        Self {
            run: wire.run,
            rows,
            sentences,
        }
    }
}

impl From<RestoreTodoAddRequest> for TodoAddWire {
    fn from(request: RestoreTodoAddRequest) -> Self {
        let rows = request
            .rows
            .into_iter()
            .map(|row| TodoRowWire {
                sentence: request
                    .sentences
                    .get(&row.id)
                    .map(|sentence| Value::from(sentence.as_str())),
                row,
            })
            .collect();
        Self {
            op: TodoAddOp::Op,
            run: request.run,
            rows,
        }
    }
}

#[test]
fn restore_repairs_todo_add_keeps_only_readable_row_sentences() {
    let request: RestoreTodoAddRequest = serde_json::from_value(serde_json::json!({
        "op": "restore.todo_add", "run": "a", "rows": [
            {"id":"a", "module":"ck", "code":"pair_phone", "group":"sign_in", "values":{}, "done":false, "sentence":"Pair\nyour phone."},
            {"id":"b", "module":"ck", "code":"look_at_permissions", "group":"permission", "values":{}, "done":false, "sentence":true}
        ]
    })).unwrap();
    let wire = serde_json::to_value(&request).unwrap();
    assert_eq!(wire["rows"][0]["sentence"], "Pair your phone.");
    assert!(wire["rows"][1].get("sentence").is_none());
    let (_, rows, sentences) = request.into_rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        sentences,
        BTreeMap::from([("a".into(), "Pair your phone.".into())])
    );
}

/// One backup as Backup and Restore has read it. The service compares a plan's
/// `backup` with it, and takes the date of its question from here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreSeenBackup {
    pub account_id: String,
    pub device: String,
    pub manifest_id: String,
    pub commit_hash: String,
    pub made_at_ms: u64,
    /// The fingerprint that the computer's key in the account had when this backup
    /// was made: 32 lowercase hexadecimal characters. Never filled in later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// The machine id that this backup itself has. The plan's `lost.machine_id` must
    /// be the same, or both absent. It never finds an entry in the account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
}

/// One computer in the account's signed list, as Connected Devices has read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreSeenComputer {
    /// Its public key: 64 lowercase hexadecimal characters.
    pub account_device: String,
    /// The fingerprint of that key: 32 lowercase hexadecimal characters.
    pub fingerprint: String,
    /// Its name today, if it has one that can be shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether this is the entry whose key this computer holds now. It never leaves
    /// the account by a restore.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub this_computer: bool,
}

pub const RESTORE_DONE: &str = "restore.done";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum DoneOp {
    #[serde(rename = "restore.done")]
    Op,
}

/// The driver closes an opening.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RestoreDoneRequest {
    op: DoneOp,
    pub run: String,
    pub opening: u64,
    pub result: RestoreDoneResult,
    pub journal_rows: u64,
    /// The part's own words, when `result` is a refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence: Option<String>,
}

impl RestoreDoneRequest {
    pub const OP: &'static str = RESTORE_DONE;

    pub fn new(run: String, opening: u64, result: RestoreDoneResult) -> Self {
        Self {
            op: DoneOp::Op,
            run,
            opening,
            result,
            journal_rows: 0,
            sentence: None,
        }
    }

    /// How many rows the worker's journal has now. The service remembers the highest
    /// number, and so notices a journal that lost rows.
    pub fn with_journal_rows(mut self, journal_rows: u64) -> Self {
        self.journal_rows = journal_rows;
        self
    }

    pub fn with_sentence(mut self, sentence: &str) -> Self {
        self.sentence = refusal_sentence(sentence);
        self
    }
}

/// A part's refusal is displayed as a single paragraph, including when it ends a run.
pub fn refusal_sentence(text: &str) -> Option<String> {
    let mut paragraph = String::new();
    let mut space = false;
    let mut room = 600;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = !paragraph.is_empty();
        } else if subc_protocol::manifest::is_display_safe_char(ch) {
            if room <= usize::from(space) {
                break;
            }
            if space {
                paragraph.push(' ');
                room -= 1;
                space = false;
            }
            paragraph.push(ch);
            room -= 1;
        }
    }
    (!paragraph.is_empty()).then_some(paragraph)
}

pub const RESTORE_DRIVE: &str = "restore.drive";
/// A driver is waiting for an earlier command to release the write lock.
pub const WAITING_FOR_RESTORE_COMMAND: &str = "waiting_for_restore_command";
/// A part hasn't reported progress since it was let go with the restored data.
pub const WAITING_FOR_RESTORE_START: &str = "waiting_for_restore_start";
/// A restore is paused until the Credential Vault opens.
pub const WAITING_FOR_VAULT: &str = "waiting_for_vault";
pub const RESTORE_START_LIMIT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum DriveOp {
    #[serde(rename = "restore.drive")]
    Op,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RestoreDriveRequest {
    op: DriveOp,
    pub run: String,
    pub secret: String,
    pub journal_rows: u64,
}

impl RestoreDriveRequest {
    pub const OP: &'static str = RESTORE_DRIVE;

    pub fn new(run: String) -> Self {
        Self {
            op: DriveOp::Op,
            run,
            secret: String::new(),
            journal_rows: 0,
        }
    }

    /// The secret that the service gave the worker that it started itself, without
    /// which it refuses the request, and how many rows the worker's journal has.
    pub fn with_worker(mut self, secret: String, journal_rows: u64) -> Self {
        self.secret = secret;
        self.journal_rows = journal_rows;
        self
    }
}

impl std::fmt::Debug for RestoreDriveRequest {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("RestoreDriveRequest")
            .field("run", &self.run)
            .field("journal_rows", &self.journal_rows)
            .finish_non_exhaustive()
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

impl Default for RestoreStatusRequest {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for RestoreWatchRequest {
    fn default() -> Self {
        Self::new()
    }
}

/// `restore.todo` from a module: it marks its own rows of this run that have this
/// code. It doesn't know their ids, which `ck` makes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RestoreOwnTodoRequest {
    op: TodoOp,
    pub run: String,
    pub code: String,
    pub done: bool,
}

impl RestoreOwnTodoRequest {
    pub const OP: &'static str = RESTORE_TODO;

    pub fn new(run: String, code: String, done: bool) -> Self {
        Self {
            op: TodoOp::Op,
            run,
            code,
            done,
        }
    }
}

pub const RESTORE_BEGIN: &str = "restore.begin";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum BeginOp {
    #[serde(rename = "restore.begin")]
    Op,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreBeginRequest {
    op: BeginOp,
    #[serde(serialize_with = "serialize_plan")]
    pub plan: plan::Plan,
}

fn serialize_plan<S: serde::Serializer>(plan: &plan::Plan, ser: S) -> Result<S::Ok, S::Error> {
    plan_body(plan)
        .map_err(serde::ser::Error::custom)?
        .serialize(ser)
}

impl std::fmt::Debug for RestoreBeginRequest {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("RestoreBeginRequest")
            .finish_non_exhaustive()
    }
}

impl RestoreBeginRequest {
    pub const OP: &'static str = RESTORE_BEGIN;

    pub fn new(plan: plan::Plan) -> Self {
        Self {
            op: BeginOp::Op,
            plan,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreBeginReply {
    pub run: String,
    pub plan_sha256: String,
}

/// The service's account and computer facts for an exact backup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RestoreSourceReply {
    op: SourceOp,
    pub this_computer: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost: Option<plan::LostComputer>,
    pub joined: bool,
}

impl RestoreSourceReply {
    pub fn new(this_computer: bool, lost: Option<plan::LostComputer>, joined: bool) -> Self {
        Self {
            op: SourceOp::Op,
            this_computer,
            lost,
            joined,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreOutcome {
    Done,
    Partial,
    Stopped,
    Undone,
}

pub const MAX_RESTORE_REFUSAL_VALUES_BYTES: usize = 4 * 1024;

/// How an opening ended. A refusal can carry the causes that a person reads.
/// Without them the code is taken for one of the module's own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RestoreDoneResult {
    Done,
    Refused {
        code: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        values: BTreeMap<String, Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        causes: Option<Causes>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreMutationReply {
    pub op: String,
}

/// What a driver gets when it takes a run: the plan's exact bytes, in every
/// state in which the run can be driven.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreDriveReply {
    pub run: String,
    #[serde(serialize_with = "serialize_plan")]
    pub plan: plan::Plan,
    pub plan_sha256: String,
    pub undoing: bool,
    /// Whether the installed programs still have to be the ones of the plan. A
    /// restore can be taken back with newer programs.
    pub installed_check: bool,
}

/// The whole answer of `restore.drive`. `RestoreDriveReply` was published without
/// `record_lost` and stays as it is, so that a program that builds one still compiles.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreDriveAnswer {
    #[serde(flatten)]
    pub drive: RestoreDriveReply,
    /// The worker's journal has fewer rows than the service counted: it can't say anymore
    /// what was moved, so nothing else may be moved.
    #[serde(default, skip_serializing_if = "is_false")]
    pub record_lost: bool,
}

/// What the driver of a run does now. The same answer comes again while an
/// opening is open.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum RestoreNext {
    /// Do this step, then close its opening.
    Step { step: Box<RestoreOpenStep> },
    /// Have Backup and Restore get the confirmed backup ready, then close the
    /// opening. A module sees nothing of it.
    Ready { opening: u64 },
    /// The service is still stopping modules. Ask again.
    Wait { ms: u64, why: String },
    /// The run is closed.
    End { outcome: RestoreOutcome },
}

/// A step for the driver. A module reads only `step`, from `restore.run`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreOpenStep {
    pub opening: u64,
    /// How often this module had this phase in this run, this time included.
    pub attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<manifest::How>,
    /// Whether the folder `undo` exists. A missing one is no refusal: the driver's
    /// own journal says what it means.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undo_exists: bool,
    #[serde(flatten)]
    pub step: Step,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreProgressReply {
    /// The person wants the run to stop. End a download or a wait now.
    pub stop: bool,
}

open_string_enum! {
    #[non_exhaustive]
    RestoreStatusState {
        Running => "running",
        Stopped => "stopped",
        Partial => "partial",
        Done => "done",
        Undone => "undone",
        Expired => "expired",
    }
}

open_string_enum! {
    #[non_exhaustive]
    RestoreAction {
        Stop => "stop",
        Undo => "undo",
        TryAgain => "try_again",
        Dismiss => "dismiss",
    }
}

open_string_enum! {
    #[non_exhaustive]
    RestoreModuleState {
        Waiting => "waiting",
        Held => "held",
        Preparing => "preparing",
        Prepared => "prepared",
        Placing => "placing",
        Back => "back",
        LeftOut => "left_out",
        AsBefore => "as_before",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreLostComputer {
    pub name: String,
    pub this_computer: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreStatusStep {
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreModuleStatus {
    pub module: String,
    pub state: RestoreModuleState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causes: Option<Causes>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreRunStatus {
    pub run: String,
    pub state: RestoreStatusState,
    pub lost: RestoreLostComputer,
    pub started_at_ms: u64,
    pub confirmed_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    pub expires_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<RestoreStatusStep>,
    pub changed: bool,
    pub lost_removed: bool,
    pub alive: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undoing: bool,
    pub can: Vec<RestoreAction>,
    pub modules: Vec<RestoreModuleStatus>,
    pub causes: Vec<Cause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreRecentComputer {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreRecentRun {
    pub run: String,
    pub state: RestoreStatusState,
    pub lost: RestoreRecentComputer,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    pub changed: bool,
    pub lost_removed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreTodoRow {
    pub id: String,
    pub module: String,
    pub code: String,
    pub group: CauseGroup,
    pub values: BTreeMap<String, CauseValue>,
    pub done: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreTodoList {
    pub run: String,
    pub rows: Vec<RestoreTodoRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RestoreStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RestoreRunStatus>,
    pub recent: Vec<RestoreRecentRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todo: Option<RestoreTodoList>,
}

/// Facts that stand in the same JSON object as the members of [`RestoreStatus`], which
/// was published without them. A field added there would break every program that
/// builds one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RestoreStatusFacts {
    /// No program may be replaced now: a restore runs, or a module is half restored.
    #[serde(default, skip_serializing_if = "is_false")]
    pub blocks_update: bool,
    /// When the earlier restore was confirmed that can still be taken back. A new one
    /// ends that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_undo_confirmed_at_ms: Option<u64>,
}

/// A status with its facts, as `restore.status` answers it and `restore.watch` sends it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RestoreStatusNow {
    #[serde(flatten)]
    pub facts: RestoreStatusFacts,
    #[serde(flatten)]
    pub status: RestoreStatus,
}

/// English wording shared by a restore's review and its terminal preview.
pub const SET_ASIDE_NOTICE: &str = "What these parts have on this computer now is set aside. You can take the restore back for 30 days.";

pub fn prior_undo_notice(date: &str) -> String {
    format!("After this, the restore of {date} can no longer be taken back.")
}

pub fn returning_count(what: &str, count: u64, unreadable: Option<u64>) -> String {
    let plural = match what {
        "credentials" | "saved_keys" => "saved keys",
        "fonsos" => "Fonsos",
        "quick_sessions" => "quick sessions",
        "sign_ins" => "sign-ins",
        "chats" | "automations" | "profiles" | "projects" | "workspaces" | "packages"
        | "connections" | "permissions" | "answers" | "removals" | "devices" | "memories"
        | "notes" | "records" | "settings" | "files" => what,
        _ => "other data",
    };
    let unit = match (count, plural) {
        (1, "memories") => "memory",
        (1, _) => plural.strip_suffix('s').unwrap_or(plural),
        _ => plural,
    };
    match unreadable.filter(|&n| n != 0) {
        Some(n) => format!("{count} {unit}, and {n} that can't be read"),
        None => format!("{count} {unit}"),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreStatusReply {
    op: StatusOp,
    #[serde(flatten)]
    pub facts: RestoreStatusFacts,
    #[serde(flatten)]
    pub status: RestoreStatus,
}

impl RestoreStatusReply {
    pub fn new(status: RestoreStatus) -> Self {
        RestoreStatusNow {
            status,
            ..Default::default()
        }
        .into()
    }
}

impl From<RestoreStatusNow> for RestoreStatusReply {
    fn from(now: RestoreStatusNow) -> Self {
        Self {
            op: StatusOp::Op,
            facts: now.facts,
            status: now.status,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RestoreWatchEvent {
    /// The object also holds [`RestoreStatusFacts`]. Read it as [`RestoreStatusNow`] to
    /// get them.
    Status { status: RestoreStatus },
}
