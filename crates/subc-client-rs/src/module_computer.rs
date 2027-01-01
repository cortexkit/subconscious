use serde_json::{json, Value};
use subc_control::ops::{COMPUTER_NOTES, COMPUTER_READ, COMPUTER_WATCH};
use subc_protocol::FrameType;

use crate::{
    module_restore::without_op, module_subscription::ModuleControlSubscription, ModuleHandle,
    ScopeCallError,
};

impl ModuleHandle {
    /// Read this computer's parts, health, resource use and update status.
    /// The JSON snapshot excludes local diagnostics and keeps future fields.
    pub async fn computer_read(&self) -> Result<Value, ScopeCallError> {
        let mut snapshot = self
            .control_value_call(&json!({"op": COMPUTER_READ}), "computer.read")
            .await?;
        without_op(&mut snapshot);
        Ok(snapshot)
    }

    /// Read the cached release notes for one pending update row. `no_update`
    /// means the requested part is no longer in the plan.
    pub async fn computer_notes(&self, part: &str) -> Result<Value, ScopeCallError> {
        let mut notes = self
            .control_value_call(&json!({"op": COMPUTER_NOTES, "part": part}), COMPUTER_NOTES)
            .await?;
        without_op(&mut notes);
        Ok(notes)
    }

    /// Follow complete [`Self::computer_read`] snapshots, starting with the
    /// current one. Reopen after a terminal error or reconnect.
    pub async fn computer_watch(&self) -> Result<ComputerSubscription, ScopeCallError> {
        self.control_value_request(&json!({"op": COMPUTER_WATCH}), Some(64))
            .await
            .map(ComputerSubscription)
    }
}

/// A feed of computer snapshots. Dropping it cancels the subscription.
pub struct ComputerSubscription(ModuleControlSubscription);

impl ComputerSubscription {
    pub async fn next(&mut self) -> Result<Option<Value>, ScopeCallError> {
        while let Some(frame) = self.0.next().await? {
            if frame.header.ty != FrameType::StreamData {
                continue;
            }
            match snapshot_event(&frame.body) {
                Ok(Some(snapshot)) => return Ok(Some(snapshot)),
                Ok(None) => continue,
                Err(error) => {
                    self.0.cancel();
                    return Err(ScopeCallError::Protocol(error.to_string()));
                }
            }
        }
        Ok(None)
    }

    pub fn unsubscribe(&mut self) {
        self.0.cancel();
    }
}

pub(crate) fn snapshot_event(body: &[u8]) -> serde_json::Result<Option<Value>> {
    let mut event: Value = serde_json::from_slice(body)?;
    Ok((event["kind"] == "status" && event["status"].is_object()).then(|| event["status"].take()))
}
