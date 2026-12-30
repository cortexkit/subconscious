//! The local owner's view of the devices that may approve on this computer.

use serde::{Deserialize, Serialize};

pub const LIST: &str = "approver.list";
pub const DECIDE: &str = "approver.decide";
pub const START_ANEW: &str = "approver.start_anew";
pub const REVISION_OLD: &str = "approver_revision_old";
pub const ID_UNKNOWN: &str = "approver_id_unknown";
pub const LOCAL_REQUIRED: &str = "approver_local_required";
pub const CANNOT_ALLOW: &str = "approver_cannot_allow";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApproverOp {
    #[serde(rename = "approver.list")]
    List,
    #[serde(rename = "approver.decide")]
    Decide,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum ApproverRequest {
    #[serde(rename = "approver.list")]
    List {},
    #[serde(rename = "approver.decide")]
    Decide {
        id: String,
        allow: bool,
        revision: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproverList {
    pub op: ApproverOp,
    pub revision: String,
    pub keys: Vec<ApproverRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproverRow {
    pub id: String,
    pub device: ApproverDevice,
    /// Currently `taken`, `waiting` or `removed`. Readers can keep other states as text.
    pub state: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub this_computer: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproverDevice {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum StartAnewOp {
    #[serde(rename = "approver.start_anew")]
    Op,
}

/// Start the approval list anew after Connected Devices got a new identity.
///
/// The service asks the person in the terminal of the caller or in the system's own window,
/// and only while Connected Devices can't use the list because it belongs to the old
/// identity. Otherwise the answer comes without a question, so a caller can always send it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartAnewRequest {
    op: StartAnewOp,
}

impl StartAnewRequest {
    pub fn new() -> Self {
        Self {
            op: StartAnewOp::Op,
        }
    }
}

impl Default for StartAnewRequest {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StartAnewReply {
    op: StartAnewOp,
    pub result: StartAnewResult,
}

impl StartAnewReply {
    pub fn new(result: StartAnewResult) -> Self {
        Self {
            op: StartAnewOp::Op,
            result,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StartAnewResult {
    /// The list is empty now, and Connected Devices starts again to use it.
    StartedAnew,
    /// The list already belongs to this computer's identity. Nobody was asked.
    NothingToDo,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn approver_wire_keeps_new_states_and_omits_unknown_device_details() {
        let body = json!({"op":"approver.list", "revision":"sample", "keys":[
            {"id":"entry", "device":{"id":"device"}, "state":"new_state"},
            {"id":"here", "device":{"id":"computer"}, "state":"taken", "this_computer":true}
        ]});
        let list: ApproverList = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(list.keys[0].state, "new_state");
        assert!(!list.keys[0].this_computer);
        assert!(list.keys[1].this_computer);
        assert_eq!(serde_json::to_value(list).unwrap(), body);
    }
}
