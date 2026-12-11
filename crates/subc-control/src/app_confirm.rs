//! Standalone channel-0 bodies for asking the person at this computer to
//! confirm an action from trusted Alfonso Desktop.

use serde::{Deserialize, Serialize};

/// A daemon-defined action. The daemon owns the corresponding prompt text.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AppConfirmAction {
    /// Delete the person's CortexKit account.
    DeleteAccount,
    /// Approve a request from another computer.
    ApproveForComputer { computer: String, summary: String },
}

/// Request local interactive presence. Wait up to 290 seconds for the reply.
/// Closing the connection or cancelling this request withdraws its prompt.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfirmRequest {
    op: AppConfirmOp,
    #[serde(flatten)]
    pub action: AppConfirmAction,
}

impl AppConfirmRequest {
    pub fn new(action: AppConfirmAction) -> Self {
        Self {
            op: AppConfirmOp::Confirm,
            action,
        }
    }
}

open_string_enum! {
    /// Only `Confirmed` is affirmative. Treat every other value as not confirmed.
    AppConfirmReplyOutcome {
        Confirmed => "confirmed",
    }
}

/// A normal reply from `app.confirm`. Refusals arrive as daemon-origin errors,
/// not as this body. Proceed only on `Confirmed`; no reply carries a token.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfirmReply {
    op: AppConfirmOp,
    pub outcome: AppConfirmReplyOutcome,
}

impl AppConfirmReply {
    pub fn confirmed() -> Self {
        Self {
            op: AppConfirmOp::Confirm,
            outcome: AppConfirmReplyOutcome::Confirmed,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum AppConfirmOp {
    #[serde(rename = "app.confirm")]
    Confirm,
}
