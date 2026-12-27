use super::*;
use subc_control::{
    UpdatesStatus, UpdatesStatusReply, UpdatesStatusRequest, UpdatesWatchEvent, UpdatesWatchRequest,
};

impl SubcConsumer {
    /// Read the daemon's update status on channel 0 (`updates.status`). If
    /// `refresh` is true, the reply includes the outcome of requesting a new
    /// check; it does not wait for the check to finish. Daemon refusals retain
    /// their code in [`CallError::code`].
    pub async fn updates_status(&self, refresh: bool) -> Result<UpdatesStatusReply, CallError> {
        self.control_read(
            UpdatesStatusRequest::OP,
            &UpdatesStatusRequest::new(refresh),
            Instant::now() + self.shared.opts.call_timeout,
        )
        .await
    }

    /// Watch update status on channel 0 (`updates.watch`). The first snapshot
    /// is the current state; later snapshots arrive in order as it changes.
    /// Reconnect ends the feed. Open a new watch for a fresh snapshot after
    /// reconnecting or if [`UpdatesSubscription::next`] returns an error with
    /// [`CallError::code`] equal to `Some(UPDATES_WATCH_LAGGED)` (see
    /// [`crate::UPDATES_WATCH_LAGGED`]).
    pub async fn updates_watch(&self) -> Result<UpdatesSubscription, CallError> {
        let inner = self.control_subscribe(&UpdatesWatchRequest::new()).await?;
        Ok(UpdatesSubscription {
            inner,
            finished: false,
        })
    }
}

/// A held update status feed. Drop or unsubscribe to cancel it. Queued
/// snapshots are delivered before a terminal refusal or connection failure.
pub struct UpdatesSubscription {
    inner: Subscription,
    finished: bool,
}

impl UpdatesSubscription {
    /// Read the next snapshot, retaining daemon refusal codes in `CallError`.
    /// Once the feed ends, subsequent reads return `Ok(None)`.
    pub async fn next(&mut self) -> Result<Option<UpdatesStatus>, CallError> {
        if self.finished {
            return Ok(None);
        }
        if let Some(body) = self.inner.events().recv().await {
            let message = match serde_json::from_slice(&body) {
                Ok(UpdatesWatchEvent::Status { status }) => return Ok(Some(status)),
                Ok(_) => "unexpected updates.watch event".to_owned(),
                Err(err) => format!("invalid updates.watch response: {err}"),
            };
            self.finished = true;
            let _ = self.inner.unsubscribe();
            return Err(CallError::invalid_response(message));
        }
        self.finished = true;
        self.inner.closed().await.map(|()| None)
    }

    pub fn unsubscribe(&self) -> Result<(), CallError> {
        self.inner.unsubscribe()
    }
}
