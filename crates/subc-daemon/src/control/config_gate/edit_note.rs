//! `config.edit_note`: Code Tools says who changed a settings file.

use super::*;
use subc_protocol::session::{ConfigEditNote, ConfigEditNoteReply};

/// The module that runs the agents' file tools and commands. No other one can
/// know who changed a file, and a name from another could put a change on an
/// agent that never made it.
const NOTES_MODULE: &str = "aft";

impl ControlHandler {
    pub(in crate::control) async fn handle_config_edit_note(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        Ok(vec![match self
            .record_config_edit_note(ctx.connection_id, &frame)
            .await
        {
            Ok(recorded) => control_response_body_frame(
                &frame,
                &ConfigEditNoteReply::new(recorded),
                "ConfigEditNoteReply",
            )?,
            Err(error) => config_error_frame(&frame, error)?,
        }])
    }

    async fn record_config_edit_note(
        &self,
        connection: ConnectionId,
        frame: &Frame,
    ) -> std::result::Result<bool, GateError> {
        if !self.sends_edit_notes(connection) {
            return Err(GateError::new(
                "caller_forbidden",
                "only Code Tools may say who changed a settings file",
            ));
        }
        let note: ConfigEditNote = serde_json::from_slice(&frame.body).map_err(|_| {
            GateError::new("invalid_control_body", "malformed config.edit_note request")
        })?;
        match self.config_runtime.clone() {
            Some(runtime) => runtime.record_edit_note(note).await,
            // Without approved settings, no file is watched.
            None => Ok(false),
        }
    }

    /// Whether this is a connection of the module's own process: any that is
    /// still alive, because one that an update is replacing can have notes to
    /// send. The name in the manifest alone proves nothing.
    fn sends_edit_notes(&self, connection: ConnectionId) -> bool {
        let named = self
            .registry
            .get_module_by_connection(connection)
            .ok()
            .flatten()
            .is_some_and(|registration| registration.manifest.module_id == NOTES_MODULE);
        named
            && self
                .confirm_channel_proven(connection, NOTES_MODULE)
                .unwrap_or_else(|| {
                    self.hello_launch_nonces
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .nonce(connection)
                        .is_some_and(|nonce| {
                            self.supervisor
                                .spawned_consumer_authorized(NOTES_MODULE, nonce)
                        })
                })
    }
}
