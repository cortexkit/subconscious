//! What only `ck restore` and its worker ask the service. What modules and apps
//! ask is in `restore_ops` and `module_restore`, as JSON.

use super::*;
use serde::{de::DeserializeOwned, Serialize};
use subc_control::restore::*;

macro_rules! restore_calls {
    ($($name:ident($request:ty) -> $reply:ty;)+) => {$(
        pub async fn $name(&self, request: &$request) -> Result<$reply, CallError> {
            self.restore_call(<$request>::OP, request).await
        }
    )+};
}

impl SubcConsumer {
    restore_calls! {
        restore_begin(RestoreBeginRequest) -> RestoreBeginReply;
        restore_drive_run(RestoreDriveRequest) -> RestoreDriveAnswer;
        restore_next(RestoreNextRequest) -> RestoreNext;
        restore_progress(RestoreProgressRequest) -> RestoreProgressReply;
        restore_done(RestoreDoneRequest) -> RestoreMutationReply;
        restore_stop(RestoreStopRequest) -> RestoreMutationReply;
        restore_undo(RestoreUndoRequest) -> RestoreMutationReply;
        restore_formats(RestoreFormatsRequest) -> RestoreFormatsReply;
        restore_todo_add(RestoreTodoAddRequest) -> RestoreMutationReply;
    }

    #[deprecated = "use restore_drive_run, which also says when the record is lost"]
    pub async fn restore_drive(
        &self,
        request: &RestoreDriveRequest,
    ) -> Result<RestoreDriveReply, CallError> {
        Ok(self.restore_drive_run(request).await?.drive)
    }

    async fn restore_call<T: DeserializeOwned>(
        &self,
        op: &str,
        request: &impl Serialize,
    ) -> Result<T, CallError> {
        let body = serde_json::to_vec(request)
            .map_err(|_| CallError::not_sent(format!("failed to encode {op}")))?;
        let mut timeout = self.shared.opts.call_timeout;
        if matches!(op, RESTORE_BEGIN | RESTORE_UNDO) {
            timeout = timeout.saturating_add(OPERATOR_RESPONSE_BUDGET);
        }
        // A lost reply is not proof the service didn't confirm or change the run.
        match self
            .shared
            .control_call(body, Instant::now() + timeout)
            .await?
        {
            TerminalFrame::Response { body, .. } => serde_json::from_slice(&body)
                .map_err(|_| CallError::invalid_response(format!("invalid {op} response"))),
            TerminalFrame::Error { body, .. } => Err(CallError::Module(body)),
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(format!(
                "{op} returned StreamEnd"
            ))),
        }
    }
}
