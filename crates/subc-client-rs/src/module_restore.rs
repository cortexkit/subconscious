//! What the registered Connected Devices module asks about the restore of a lost
//! computer (`ck restore`), to show it on paired devices.

use serde::Serialize;
use serde_json::{json, Value};
use tokio::time::timeout;

use crate::{
    module_subscription::ModuleControlSubscription, ModuleHandle, ScopeCallError,
    CATALOG_UPDATE_TIMEOUT,
};
use subc_protocol::FrameType;

/// While a restore runs, a change comes at most about once a second.
const UNREAD_EVENTS: usize = 64;

impl ModuleHandle {
    /// The restore that runs or waits for a decision, the last ones, and what is
    /// left to do (`restore.status`), as JSON, so that members of a later service
    /// reach the devices, too. An older service refuses with
    /// `unknown_control_op`.
    pub async fn restore_status(&self) -> Result<Value, ScopeCallError> {
        let mut status = self.restore_call(&json!({"op": "restore.status"})).await?;
        without_op(&mut status);
        Ok(status)
    }

    /// Mark a row of the to-do list, or take the mark away (`restore.todo`).
    pub async fn restore_todo(&self, id: &str, done: bool) -> Result<Value, ScopeCallError> {
        self.restore_call(&json!({"op": "restore.todo", "id": id, "done": done}))
            .await
    }

    /// Follow [`Self::restore_status`]: its first event is the state now. A lost
    /// connection ends it; open a new one after registering again.
    pub async fn restore_watch(&self) -> Result<RestoreSubscription, ScopeCallError> {
        self.restore_request(&json!({"op": "restore.watch"}), Some(UNREAD_EVENTS))
            .await
            .map(RestoreSubscription)
    }

    async fn restore_call(&self, request: &impl Serialize) -> Result<Value, ScopeCallError> {
        let mut answer = self.restore_request(request, None).await?;
        let frame = timeout(CATALOG_UPDATE_TIMEOUT, answer.next())
            .await
            .map_err(|_| ScopeCallError::Timeout)??
            .ok_or(ScopeCallError::ConnectionClosed)?;
        serde_json::from_slice(&frame.body)
            .map_err(|err| ScopeCallError::Protocol(format!("invalid restore answer: {err}")))
    }

    async fn restore_request(
        &self,
        request: &impl Serialize,
        events: Option<usize>,
    ) -> Result<ModuleControlSubscription, ScopeCallError> {
        let shared = self.shared();
        shared
            .check_upgrade_fence()
            .map_err(ScopeCallError::from_control_error)?;
        let body =
            serde_json::to_vec(request).map_err(|err| ScopeCallError::Protocol(err.to_string()))?;
        Self::control_request(shared, body, events).await
    }
}

/// The answer to a question names its op. The status in a watch doesn't, and an
/// app gets one shape from both.
pub(crate) fn without_op(status: &mut Value) {
    if let Some(status) = status.as_object_mut() {
        status.remove("op");
    }
}

/// A feed of restore states. Dropping it cancels it.
pub struct RestoreSubscription(ModuleControlSubscription);

impl RestoreSubscription {
    /// The next `status`, as in [`ModuleHandle::restore_status`]. `None` when the
    /// service ended the feed.
    pub async fn next(&mut self) -> Result<Option<Value>, ScopeCallError> {
        while let Some(frame) = self.0.next().await? {
            if frame.header.ty != FrameType::StreamData {
                continue;
            }
            let mut event: Value = serde_json::from_slice(&frame.body).map_err(|err| {
                self.0.cancel();
                ScopeCallError::Protocol(format!("invalid restore.watch event: {err}"))
            })?;
            // A later service may send events of other kinds.
            if event["kind"] == "status" && event["status"].is_object() {
                return Ok(Some(event["status"].take()));
            }
        }
        Ok(None)
    }

    pub fn unsubscribe(&mut self) {
        self.0.cancel();
    }
}
