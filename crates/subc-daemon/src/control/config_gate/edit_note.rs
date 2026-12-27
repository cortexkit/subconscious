//! `config.edit_note`: the Agent Foundational Toolkit says who changed a settings file.

use super::*;
use crate::config_gate::runtime::EditNoteAnswer;
use subc_protocol::session::{ConfigEditNote, ConfigEditNoteReply};

/// The module that runs the agents' file tools and commands. No other one can
/// know who changed a file, and a name from another could put a change on an
/// agent that never made it.
const NOTES_MODULE: &str = "aft";

pub(super) fn edit_note_reply(frame: &Frame, recorded: bool) -> Result<Frame, RouterError> {
    control_response_body_frame(
        frame,
        &ConfigEditNoteReply::new(recorded),
        "ConfigEditNoteReply",
    )
}

impl ControlHandler {
    pub(in crate::control) async fn handle_config_edit_note(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        project_work: Option<&mut ModuleProjectWork>,
    ) -> Result<Vec<Frame>, RouterError> {
        let recorded = match self
            .record_config_edit_note(ctx.connection_id, &frame)
            .await
        {
            Ok(EditNoteAnswer::Recorded(recorded)) => recorded,
            Ok(EditNoteAnswer::AsksForWorkspaces(asked)) => {
                let Some(runtime) = self.config_runtime.clone() else {
                    return Ok(vec![edit_note_reply(&frame, false)?]);
                };
                let recorded = async move { runtime.record_workspace_edit_note(asked).await };
                match project_work {
                    // The module's other frames don't wait for the list of
                    // workspaces, which can take ten seconds.
                    Some(work) => {
                        if work.answer_edit_note(self, ctx, frame.clone(), recorded) {
                            return Ok(Vec::new());
                        }
                        let error =
                            GateError::new("config_busy", "too many notes wait to be recorded");
                        return Ok(vec![config_error_frame(&frame, error)?]);
                    }
                    None => recorded.await,
                }
            }
            Err(error) => return Ok(vec![config_error_frame(&frame, error)?]),
        };
        Ok(vec![edit_note_reply(&frame, recorded)?])
    }

    async fn record_config_edit_note(
        &self,
        connection: ConnectionId,
        frame: &Frame,
    ) -> std::result::Result<EditNoteAnswer, GateError> {
        if !self.sends_edit_notes(connection) {
            return Err(GateError::new(
                "caller_forbidden",
                "only the Agent Foundational Toolkit may say who changed a settings file",
            ));
        }
        let note: ConfigEditNote = serde_json::from_slice(&frame.body).map_err(|_| {
            GateError::new("invalid_control_body", "malformed config.edit_note request")
        })?;
        match self.config_runtime.clone() {
            Some(runtime) => runtime.record_edit_note(note).await,
            // Without approved settings, no file is watched.
            None => Ok(EditNoteAnswer::Recorded(false)),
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
