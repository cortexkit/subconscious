//! What a computer's move to another account means for the parts that run on it.
//!
//! A person can sign a computer in to another account and keep its work. Its permissions
//! end then: every agent asks again. Records of the old account stop counting by
//! themselves, but a permission that a module keeps only on this computer doesn't. So each
//! part hears of the move through one fact, [`AccountChange`].
//!
//! Connected Devices, which knows the account, gives the fact to the service with
//! [`SetRequest`]. The service keeps it and tells every module that provides [`V1`]: with a
//! [`TellRequest`] directly after the module's hello answer, before it opens a route to it,
//! and again at each change. The service lists [`V1`] in its hello's `subc_capabilities`.

use serde::{Deserialize, Serialize};

/// In the hello's `subc_capabilities`: the service hands out the fact. In a manifest's
/// `capabilities.provides`: the module acts on it.
pub const V1: &str = "account-change/v1";
pub const SET_OP: &str = "account.change_set";
pub const TELL_OP: &str = "module.account_change";

/// The connection isn't the Connected Devices that the service started.
pub const SENDER_NOT_ALLOWED: &str = "account_change_sender_not_allowed";
/// The id or the state has another form.
pub const INVALID: &str = "account_change_invalid";
/// An installed part keeps permissions and doesn't provide [`V1`] yet. The refusal's
/// `detail` is a [`PartsNeedUpdate`]. Only [`AccountChangeState::Accepted`] is refused so.
pub const PARTS_NEED_UPDATE: &str = "parts_need_update";
/// The service's record can't be read or written now. Nothing changed; send it again.
pub const STORE_UNAVAILABLE: &str = "account_change_store_unavailable";

/// The length of [`AccountChange::id`]: lowercase hex.
pub const ID_LEN: usize = 32;

/// Where the move stands. A state that a reader doesn't know counts as `waiting`, so an
/// older module never uses a permission that a newer state may have ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
#[non_exhaustive]
pub enum AccountChangeState {
    /// The person hasn't said yet whether this computer keeps its work. A module uses none
    /// of its permissions for agents and asks no question.
    Waiting,
    /// The person said yes. A module that hasn't handled this id yet ends its permissions
    /// in one step of its own store, keeps every "no", writes the id down and goes on.
    Accepted,
    Unknown(String),
}

impl AccountChangeState {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Waiting => "waiting",
            Self::Accepted => "accepted",
            Self::Unknown(state) => state,
        }
    }
}

impl From<String> for AccountChangeState {
    fn from(state: String) -> Self {
        match state.as_str() {
            "waiting" => Self::Waiting,
            "accepted" => Self::Accepted,
            _ => Self::Unknown(state),
        }
    }
}

impl From<AccountChangeState> for String {
    fn from(state: AccountChangeState) -> Self {
        state.as_str().to_owned()
    }
}

/// One move of this computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AccountChange {
    /// Another one for each move, also when the computer goes back to an earlier account.
    /// It says nothing about either account.
    pub id: String,
    pub state: AccountChangeState,
}

impl AccountChange {
    pub fn new(id: impl Into<String>, state: AccountChangeState) -> Self {
        Self {
            id: id.into(),
            state,
        }
    }

    /// Whether `id` is [`ID_LEN`] characters of `0-9` and `a-f`.
    pub fn is_valid(&self) -> bool {
        self.id.len() == ID_LEN
            && self
                .id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// Whether the module has to stand still. True for every state but `accepted`.
    pub fn waits(&self) -> bool {
        self.state != AccountChangeState::Accepted
    }
}

macro_rules! op {
    ($type:ident, $name:literal) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        enum $type {
            #[serde(rename = $name)]
            Op,
        }
    };
}
op!(SetOp, "account.change_set");
op!(TellOp, "module.account_change");

/// Connected Devices tells the service where the move stands: at each registration, before
/// it gives anybody a key book, and at each change. Only when the answer is there may it put
/// another fleet into the book. Then no module sees the new book while an old permission of
/// this computer still works.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SetRequest {
    op: SetOp,
    /// `null`: this computer never moved, or went back before the person said yes.
    pub change: Option<AccountChange>,
    /// Change nothing, and only say whether this would be refused. Ask it before the person
    /// is asked.
    #[serde(default, skip_serializing_if = "is_false")]
    pub check: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

impl SetRequest {
    pub fn new(change: Option<AccountChange>) -> Self {
        Self {
            op: SetOp::Op,
            change,
            check: false,
        }
    }

    pub fn check(change: AccountChange) -> Self {
        Self {
            check: true,
            ..Self::new(Some(change))
        }
    }
}

/// The fact is written down, and each running module that provides [`V1`] was told.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SetReply {
    op: SetOp,
    /// Module ids that answered, sorted.
    pub told: Vec<String>,
    /// Running modules that didn't answer in time, sorted. They are told again at their next
    /// registration, so this belongs in a log and isn't a failure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub silent: Vec<String>,
}

impl SetReply {
    pub fn new(told: Vec<String>, silent: Vec<String>) -> Self {
        Self {
            op: SetOp::Op,
            told,
            silent,
        }
    }
}

/// The `detail` of [`PARTS_NEED_UPDATE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PartsNeedUpdate {
    /// Sorted by id. Parts that are stopped or switched off are named, too.
    pub parts: Vec<PartToUpdate>,
}

impl PartsNeedUpdate {
    pub fn new(parts: Vec<PartToUpdate>) -> Self {
        Self { parts }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PartToUpdate {
    pub module_id: String,
    /// The name for people.
    pub name: String,
}

impl PartToUpdate {
    pub fn new(module_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            module_id: module_id.into(),
            name: name.into(),
        }
    }
}

/// The service tells a module where the move stands. The module answers with a
/// [`TellReply`] when it has written down what it does about it. It has to be able to do so
/// twice for the same id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TellRequest {
    op: TellOp,
    pub account_change: Option<AccountChange>,
}

impl TellRequest {
    pub fn new(account_change: Option<AccountChange>) -> Self {
        Self {
            op: TellOp::Op,
            account_change,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TellReply {
    op: TellOp,
}

impl TellReply {
    pub fn new() -> Self {
        Self { op: TellOp::Op }
    }
}

impl Default for TellReply {
    fn default() -> Self {
        Self::new()
    }
}
