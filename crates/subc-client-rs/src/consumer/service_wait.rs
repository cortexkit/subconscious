//! How long a call that wasn't sent yet waits for the connection to come back.
//!
//! While CortexKit restarts, such a call waits up to a minute and then says that
//! CortexKit doesn't answer. Only a call that nothing can have received waits
//! here; one that was sent ends when its connection does. The call's own
//! deadline can end the wait sooner.

use super::*;

/// Longest time that opening a call's route goes on without a connection.
const SERVICE_WAIT: Duration = Duration::from_secs(60);

const TRY_AGAIN_ONCE: &str = "This tool call was not sent. Try again once later; CortexKit may still be starting. If it still doesn't answer, ask the person using this computer to check it with `ck doctor`.";

/// The wait of one call. It begins when the call first finds no connection.
pub(super) struct ServiceWait {
    /// False where the caller chose a reconnect backoff of its own, which then
    /// says how long to try.
    limited: bool,
    until: Option<Instant>,
    /// Why the connection could not be made, for the log.
    reason: Option<String>,
}

impl ServiceWait {
    pub(super) fn new(opts: &ConsumerOptions) -> Self {
        Self {
            limited: opts.reconnect_backoff == RetryBackoff::default(),
            until: None,
            reason: None,
        }
    }

    pub(super) fn attempt_failed(&mut self, error: &CallError) {
        self.reason = Some(error.to_string());
    }

    /// Resolves once this call has waited long enough and there is still no
    /// connection. While there is one, this doesn't resolve.
    pub(super) async fn over(&mut self, shared: &Shared) -> CallError {
        if !self.limited {
            return std::future::pending().await;
        }
        loop {
            // Created before the state is read, so that no change is missed.
            let mut changed = std::pin::pin!(shared.notify.notified());
            changed.as_mut().enable();
            if shared.has_connection() {
                changed.await;
                continue;
            }
            let until = *self
                .until
                .get_or_insert_with(|| Instant::now() + SERVICE_WAIT);
            tokio::select! {
                biased;
                () = changed => {}
                () = sleep_until(until) => {
                    let reason = self.reason.as_deref().unwrap_or("no attempt has ended yet");
                    tracing::warn!(reason, "no connection to the CortexKit service for a minute");
                    return CallError::not_sent(format!(
                        "CortexKit hasn't answered on this computer for a minute. {TRY_AGAIN_ONCE}"
                    ));
                }
            }
        }
    }
}

impl Shared {
    fn has_connection(&self) -> bool {
        self.lock_inner().writer.is_some()
    }

    /// The error of a call whose deadline passed before its route was open.
    pub(super) fn route_open_deadline_error(&self) -> CallError {
        if self.has_connection() {
            return CallError::not_sent_with_cause(
                "call deadline elapsed waiting for route.open",
                NotSentCause::RouteOpenAbandoned,
            );
        }
        CallError::not_sent_with_cause(
            format!("CortexKit isn't answering on this computer. {TRY_AGAIN_ONCE}"),
            NotSentCause::RouteOpenAbandoned,
        )
    }

    /// What a call does that had its route already but wasn't sent, before it
    /// opens its route again. Opening waits for the connection by itself. Only a
    /// reconnect backoff that the caller chose ends the call here, after the
    /// attempts that it allows.
    pub(super) async fn reconnect_unsent_call(
        self: &Arc<Self>,
        deadline: Instant,
    ) -> Result<(), CallError> {
        if self.opts.reconnect_backoff == RetryBackoff::default() {
            return Ok(());
        }
        self.ensure_connected_for_call(deadline).await
    }

    pub(super) async fn ensure_connected_for_call(
        self: &Arc<Self>,
        deadline: Instant,
    ) -> Result<(), CallError> {
        self.ensure_connected_before(Some(deadline)).await
    }
}
