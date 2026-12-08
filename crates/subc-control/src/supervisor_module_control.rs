use serde::{Deserialize, Serialize};

/// Request approval for module-control operations on the calling connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
#[non_exhaustive]
pub enum SupervisorAuthorizeModuleControlRequest {
    #[serde(rename = "supervisor.authorize_module_control")]
    Authorize {},
}

/// Whether the daemon required approval before allowing module control.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SupervisorAuthorizeModuleControlReply {
    op: AuthorizeModuleControlOp,
    pub required: bool,
    /// Remaining lifetime of the approval when the reply is sent, if required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum AuthorizeModuleControlOp {
    #[serde(rename = "supervisor.authorize_module_control")]
    Authorize,
}

impl SupervisorAuthorizeModuleControlReply {
    pub fn not_required() -> Self {
        Self {
            op: AuthorizeModuleControlOp::Authorize,
            required: false,
            expires_in_ms: None,
        }
    }

    pub fn approved(expires_in_ms: u64) -> Self {
        Self {
            op: AuthorizeModuleControlOp::Authorize,
            required: true,
            expires_in_ms: Some(expires_in_ms),
        }
    }
}
