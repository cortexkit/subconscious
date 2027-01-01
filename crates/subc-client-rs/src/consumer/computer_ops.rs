use super::*;
use crate::{
    module_computer::snapshot_event,
    module_restore::{names_op, without_op},
};
use serde_json::{json, Value};
use subc_control::ops::{COMPUTER_READ, COMPUTER_WATCH};

impl SubcConsumer {
    /// Read this computer's parts, health, resource use and update status.
    /// An older service refuses the operation with `unknown_control_op`.
    pub async fn computer_read(&self) -> Result<Value, CallError> {
        let request = json!({"op": COMPUTER_READ});
        let mut snapshot = self
            .control_read(
                COMPUTER_READ,
                &request,
                Instant::now() + self.shared.opts.call_timeout,
            )
            .await?;
        names_op(&request, &snapshot).map_err(CallError::invalid_response)?;
        without_op(&mut snapshot);
        Ok(snapshot)
    }

    /// Follow complete [`Self::computer_read`] snapshots. Reopen after a
    /// terminal error (including `computer_watch_lagged`) or reconnect.
    pub async fn computer_watch(&self) -> Result<ComputerWatch, CallError> {
        Ok(ComputerWatch {
            inner: self
                .control_subscribe(&json!({"op": COMPUTER_WATCH}))
                .await?,
            finished: false,
        })
    }
}

/// A feed of computer snapshots. Dropping it cancels the subscription.
pub struct ComputerWatch {
    inner: Subscription,
    finished: bool,
}

impl ComputerWatch {
    pub async fn next(&mut self) -> Result<Option<Value>, CallError> {
        while !self.finished {
            let Some(body) = self.inner.events().recv().await else {
                self.finished = true;
                return self.inner.closed().await.map(|()| None);
            };
            match snapshot_event(&body) {
                Ok(Some(snapshot)) => return Ok(Some(snapshot)),
                Ok(None) => continue,
                Err(error) => {
                    self.finished = true;
                    let _ = self.inner.unsubscribe();
                    return Err(CallError::invalid_response(error.to_string()));
                }
            }
        }
        Ok(None)
    }

    pub fn unsubscribe(&self) -> Result<(), CallError> {
        self.inner.unsubscribe()
    }
}
