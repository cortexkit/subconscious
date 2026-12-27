//! Telling the service who changed a settings file.

use super::*;
pub use subc_protocol::consent::{ConfigAuthorBy, ConfigAuthorRow, ConfigPlanAuthor};
use subc_protocol::session::CONFIG_EDIT_NOTE_OP;
pub use subc_protocol::session::{ConfigEditBy, ConfigEditNote};

impl ModuleHandle {
    /// Tell the service who changed a settings file, so that the person who
    /// approves the change sees the name.
    ///
    /// Only the Agent Foundational Toolkit may send this; the service refuses every other module with
    /// `caller_forbidden`, although all of them see the operation in HELLO_ACK.
    /// `false` means that the note was of no use: the service doesn't watch the
    /// file, or the note changes nothing. Notes may be sent late and in any order.
    /// The service keeps them in memory only, and the SDK doesn't repeat a note
    /// that was lost. Its change then counts as somebody else's.
    pub async fn config_edit_note(&self, note: &ConfigEditNote) -> Result<bool, ScopeCallError> {
        let shared = self.shared();
        live_upgrade::ScopeRequest::check_fence(&shared)?;
        if !shared.supports_edit_note {
            return Err(ScopeCallError::NotSupported {
                op: CONFIG_EDIT_NOTE_OP,
            });
        }
        match live_upgrade::ScopeRequest::call(&shared, CONFIG_EDIT_NOTE_OP, note).await? {
            ModuleControlReply::EditNote(reply) => Ok(reply.recorded),
            _ => Err(ScopeCallError::Protocol(
                "unexpected config.edit_note response".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests;
