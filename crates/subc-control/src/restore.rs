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
    RestoreDriveRequest, DriveOp, RESTORE_DRIVE, "restore.drive" { run: String };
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
    RestoreDoneRequest, DoneOp, RESTORE_DONE, "restore.done" {
        run: String, opening: u64, result: RestoreDoneResult,
    };
    RestoreStopRequest, StopOp, RESTORE_STOP, "restore.stop" { run: String };
    RestoreUndoRequest, UndoOp, RESTORE_UNDO, "restore.undo" { run: String };
    RestoreResumeRequest, ResumeOp, RESTORE_RESUME, "restore.resume" { run: String };
    RestoreStatusRequest, StatusOp, RESTORE_STATUS, "restore.status" {};
    RestoreWatchRequest, WatchOp, RESTORE_WATCH, "restore.watch" {};
    RestoreTodoAddRequest, TodoAddOp, RESTORE_TODO_ADD, "restore.todo_add" {
        run: String, rows: Vec<RestoreTodoRow>,
    };
    RestoreTodoRequest, TodoOp, RESTORE_TODO, "restore.todo" { id: String, done: bool };
    RestoreDismissRequest, DismissOp, RESTORE_DISMISS, "restore.dismiss" {
        run: String,
    };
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreStatusReply {
    op: StatusOp,
    #[serde(flatten)]
    pub status: RestoreStatus,
}

impl RestoreStatusReply {
    pub fn new(status: RestoreStatus) -> Self {
        Self {
            op: StatusOp::Op,
            status,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RestoreWatchEvent {
    Status { status: RestoreStatus },
}
