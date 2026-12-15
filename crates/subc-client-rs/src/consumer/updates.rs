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
        const OP: &str = UpdatesStatusRequest::OP;
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        let body = serde_json::to_vec(&UpdatesStatusRequest::new(refresh))
            .map_err(|err| CallError::not_sent(format!("failed to encode {OP}: {err}")))?;
        let mut attempt = 0usize;
        loop {
            attempt = attempt.saturating_add(1);
            match self.shared.control_call(body.clone(), deadline).await {
                Ok(TerminalFrame::Response { body, .. }) => {
                    return serde_json::from_slice(&body).map_err(|err| {
                        CallError::invalid_response(format!(
                            "failed to decode {OP} response: {err}"
                        ))
                    });
                }
                Ok(TerminalFrame::Error { body, .. }) => return Err(CallError::Module(body)),
                Ok(TerminalFrame::StreamEnd) => {
                    return Err(CallError::invalid_response(format!(
                        "{OP} returned StreamEnd"
                    )));
                }
                Err(err)
                    if is_retryable_catalog_transport_error(&err) && Instant::now() < deadline =>
                {
                    let delay = self.shared.jittered(
                        self.shared
                            .opts
                            .reconnect_backoff
                            .delay_after_attempt(attempt),
                    );
                    self.shared.sleep_until_retry(deadline, delay).await?;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Watch update status on channel 0 (`updates.watch`). The first snapshot
    /// is the current state; later snapshots arrive in order as it changes.
    /// Reconnect ends the feed. Open a new watch for a fresh snapshot after
    /// reconnecting or if [`UpdatesSubscription::next`] returns an error with
    /// [`CallError::code`] equal to `Some(UPDATES_WATCH_LAGGED)` (see
    /// [`crate::UPDATES_WATCH_LAGGED`]).
    pub async fn updates_watch(&self) -> Result<UpdatesSubscription, CallError> {
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        let body = serde_json::to_vec(&UpdatesWatchRequest::new())
            .map_err(|err| CallError::not_sent(err.to_string()))?;
        loop {
            self.shared.ensure_connected_for_call(deadline).await?;
            let permit = Arc::new(Semaphore::new(1))
                .acquire_owned()
                .await
                .map_err(|_| CallError::not_sent("updates subscription permit closed"))?;
            match self
                .shared
                .send_subscription(SubscriptionSend {
                    expected_handle: None,
                    channel: 0,
                    epoch: 0,
                    body: body.clone(),
                    priority: Priority::Interactive,
                    admission_class: AdmissionClass::Normal,
                    event_buffer: DEFAULT_SUBSCRIPTION_EVENT_BUFFER,
                    deadline,
                    permit: RoutePermit::legacy(permit),
                })
                .await
            {
                Ok(inner) => {
                    return Ok(UpdatesSubscription {
                        inner,
                        finished: false,
                    });
                }
                Err(err) if err.is_not_sent() && Instant::now() < deadline => continue,
                Err(err) => return Err(err),
            }
        }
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
