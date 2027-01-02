//! Module control requests for taking, using and withdrawing a paired device's update consent.

use serde::{Deserialize, Serialize};

/// A service that keeps and rechecks update approvals advertises this in `subc_capabilities`.
pub const CONSENT_V1: &str = "update-consent/v1";
/// Top-level member of `config.show` for the daemon's effective user settings.
pub const MAY_UPDATE_FROM_ELSEWHERE: &str = "may_update_from_elsewhere";

pub const ACCEPT_OP: &str = "updates.accept";
pub const START_OP: &str = "updates.start";
pub const WITHDRAW_OP: &str = "updates.withdraw";

macro_rules! op {
    ($name:ident, $wire:literal) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        enum $name {
            #[serde(rename = $wire)]
            Op,
        }
    };
}
op!(AcceptOp, "updates.accept");
op!(StartOp, "updates.start");
op!(WithdrawOp, "updates.withdraw");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Approval {
    /// The exact signed bytes, base64url without padding.
    pub statement: String,
    /// Base64url without padding.
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AcceptRequest {
    op: AcceptOp,
    pub device: String,
    pub pairing_id: String,
    pub plan_digest: String,
    pub approval: Approval,
}

impl AcceptRequest {
    pub fn new(
        device: &str,
        pairing_id: &str,
        plan_digest: &str,
        statement: &str,
        signature: &str,
    ) -> Self {
        Self {
            op: AcceptOp::Op,
            device: device.into(),
            pairing_id: pairing_id.into(),
            plan_digest: plan_digest.into(),
            approval: Approval {
                statement: statement.into(),
                signature: signature.into(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StartRequest {
    op: StartOp,
    pub device: String,
    pub pairing_id: String,
    pub plan_digest: String,
}

impl StartRequest {
    pub fn new(device: &str, pairing_id: &str, plan_digest: &str) -> Self {
        Self {
            op: StartOp::Op,
            device: device.into(),
            pairing_id: pairing_id.into(),
            plan_digest: plan_digest.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct WithdrawRequest {
    op: WithdrawOp,
    pub device: String,
    pub plan_digest: String,
    /// The signed time as decimal text, so a withdrawal can precede its approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_at_ms: Option<String>,
}

impl WithdrawRequest {
    pub fn new(device: &str, plan_digest: &str) -> Self {
        Self {
            op: WithdrawOp::Op,
            device: device.into(),
            plan_digest: plan_digest.into(),
            issued_at_ms: None,
        }
    }

    #[must_use]
    pub fn with_issued_at_ms(mut self, issued_at_ms: impl Into<String>) -> Self {
        self.issued_at_ms = Some(issued_at_ms.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AcceptReply {
    pub accepted: bool,
    pub plan_digest: String,
    pub good_until_ms: u64,
}

impl AcceptReply {
    pub fn new(plan_digest: String, good_until_ms: u64) -> Self {
        Self {
            accepted: true,
            plan_digest,
            good_until_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StartReply {
    pub run_id: String,
    pub plan_digest: String,
}

impl StartReply {
    pub fn new(run_id: String, plan_digest: String) -> Self {
        Self {
            run_id,
            plan_digest,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct WithdrawReply {
    pub withdrawn: bool,
}

impl WithdrawReply {
    pub fn new(withdrawn: bool) -> Self {
        Self { withdrawn }
    }
}

impl Default for WithdrawReply {
    fn default() -> Self {
        Self { withdrawn: true }
    }
}
