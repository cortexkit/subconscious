use super::*;
use std::sync::Weak;
pub use subc_control::{
    AppShowWatchEvent, OperatorReviewAnswerOutcome, OperatorReviewDecision, OperatorReviewEndReason,
};
use subc_control::{
    OperatorReviewAnswerReply, OperatorReviewAnswerRequest, OperatorReviewWatchEvent,
    OperatorReviewWatchRequest,
};
use subc_protocol::operator_review::{verify_canonical_review, OperatorReviewHeader};

pub(super) enum SubscriptionKind {
    Ordinary,
    ActivityRead,
    SpawnEvents,
    ReviewWatch,
    AppShowWatch,
    SetupWatch(u64),
}

impl SubscriptionKind {
    pub(super) fn check_connection(&self, generation: u64) -> Result<(), CallError> {
        match *self {
            Self::SetupWatch(expected) => {
                super::permission_setup::check_generation(expected, generation)
            }
            _ => Ok(()),
        }
    }

    pub(super) fn uses_control_pushes(&self) -> bool {
        matches!(
            self,
            Self::ReviewWatch | Self::AppShowWatch | Self::SetupWatch(_)
        )
    }

    /// Whether the service sends nothing until an event happens. It keeps such a
    /// subscription outside the loop that reads the connection's frames from the
    /// start. The other kinds open with an answer.
    pub(super) fn may_stay_silent(&self) -> bool {
        matches!(self, Self::ActivityRead | Self::SpawnEvents)
    }
}

impl SubscriptionPosition {
    pub(super) fn new(key: PendingKey) -> Arc<Self> {
        Arc::new(Self {
            key: Mutex::new(key),
            stop: CancellationToken::new(),
        })
    }
}

impl Shared {
    pub(super) fn route_control_push(&self, key: PendingKey, body: Vec<u8>) {
        let control_watch = self
            .lock_inner()
            .pending
            .get(&key)
            .is_some_and(|entry| entry.control_watch);
        if control_watch {
            self.route_stream_data(key, body);
        } else {
            self.control_push(&body);
        }
    }
}

impl SubcConsumer {
    /// Watch for pages to show on the trusted Alfonso connection. The first
    /// item is `Ready`. Reconnect ends the watch; open a new one to keep watching.
    pub async fn app_show_watch(&self) -> Result<AppShowSubscription, CallError> {
        let body = serde_json::to_vec(&subc_control::AppShowWatchRequest::new())
            .map_err(|_| CallError::not_sent("could not encode app.show_watch"))?;
        self.desktop_control_watch(body, SubscriptionKind::AppShowWatch)
            .await
            .map(|inner| AppShowSubscription {
                inner,
                ready: false,
                finished: false,
            })
    }

    /// Watch operator reviews on this Desktop connection. Reconnect ends the
    /// watch; open a new watch for a fresh snapshot. Only verified opens are
    /// returned to the caller.
    pub async fn operator_review_watch(&self) -> Result<OperatorReviewSubscription, CallError> {
        let body = serde_json::to_vec(&OperatorReviewWatchRequest::new())
            .map_err(|_| CallError::not_sent("could not encode operator.review_watch"))?;
        let inner = self
            .desktop_control_watch(body, SubscriptionKind::ReviewWatch)
            .await?;
        let generation = inner
            .cancel
            .position
            .key
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation;
        Ok(OperatorReviewSubscription {
            inner,
            generation,
            revoked: CancellationToken::new(),
            finished: false,
        })
    }

    async fn desktop_control_watch(
        &self,
        body: Vec<u8>,
        kind: SubscriptionKind,
    ) -> Result<Subscription, CallError> {
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        self.shared.ensure_connected_for_call(deadline).await?;
        let permit = Arc::new(Semaphore::new(1))
            .try_acquire_owned()
            .expect("a new subscription semaphore has capacity");
        self.shared
            .send_subscription_kind(
                SubscriptionSend {
                    expected_handle: None,
                    channel: 0,
                    epoch: 0,
                    body,
                    priority: Priority::Interactive,
                    admission_class: AdmissionClass::Normal,
                    event_buffer: DEFAULT_SUBSCRIPTION_EVENT_BUFFER,
                    deadline,
                    permit: RoutePermit::legacy(permit),
                },
                kind,
            )
            .await
    }

    /// Answer only after the watch's `SnapshotEnd` and a fresh press on this
    /// review. Dropping the future withdraws the attempt. The SDK never replays
    /// a press after reconnect; a replaced connection or ended watch is `NotSent`.
    pub async fn operator_review_answer(
        &self,
        review: &VerifiedOperatorReview,
        decision: OperatorReviewDecision,
    ) -> Result<OperatorReviewAnswerOutcome, CallError> {
        if !review.consumer.ptr_eq(&Arc::downgrade(&self.shared)) {
            return Err(CallError::not_sent("review came from a different consumer"));
        }
        let request = OperatorReviewAnswerRequest::new(
            review.watch,
            review.header.request_id.clone(),
            review.digest.clone(),
            decision,
        );
        let body = serde_json::to_vec(&request)
            .map_err(|_| CallError::not_sent("could not encode operator.review_answer"))?;
        let deadline = Instant::now() + crate::OPERATOR_CONFIRM_TIMEOUT;
        match self
            .shared
            .send_request_with_slot_and_identity(
                RequestSend::control(body, deadline),
                None,
                None,
                ControlRequestKind::ReviewAnswer(review.fence.clone()),
                None,
            )
            .await?
        {
            TerminalFrame::Response { body, .. } => serde_json::from_slice::<
                OperatorReviewAnswerReply,
            >(&body)
            .map(|reply| reply.outcome)
            .map_err(|_| CallError::invalid_response("invalid operator.review_answer response")),
            TerminalFrame::Error { body, .. } => Err(CallError::Module(body)),
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(
                "operator.review_answer returned StreamEnd",
            )),
        }
    }
}

/// A feed of pages to show. Dropping it cancels the watch.
pub struct AppShowSubscription {
    inner: Subscription,
    ready: bool,
    finished: bool,
}

impl AppShowSubscription {
    pub async fn next(&mut self) -> Result<Option<AppShowWatchEvent>, CallError> {
        if self.finished {
            return Ok(None);
        }
        let Some(body) = self.inner.events().recv().await else {
            self.finished = true;
            return self.inner.closed().await.map(|()| None);
        };
        let event = serde_json::from_slice(&body).ok();
        match (&event, self.ready) {
            (Some(AppShowWatchEvent::Ready), false) => self.ready = true,
            (Some(AppShowWatchEvent::Show { .. }), true) => {}
            _ => {
                self.finished = true;
                let _ = self.unsubscribe();
                return Err(CallError::invalid_response("invalid app.show_watch item"));
            }
        }
        Ok(event)
    }

    pub fn unsubscribe(&self) -> Result<(), CallError> {
        self.inner.unsubscribe()
    }
}

#[derive(Clone)]
pub(super) struct ReviewAnswerFence {
    generation: u64,
    ended: watch::Receiver<Option<SubscriptionEnd>>,
    revoked: CancellationToken,
}

impl ReviewAnswerFence {
    pub(super) fn check(&self, generation: u64) -> Result<(), CallError> {
        if self.generation != generation
            || self.ended.borrow().is_some()
            || self.revoked.is_cancelled()
        {
            return Err(CallError::not_sent(
                "operator review watch is no longer open",
            ));
        }
        Ok(())
    }
}

/// A review verified against its watch frame. Keep it only until the review
/// or the watch ends. Debug output omits the private review body.
pub struct VerifiedOperatorReview {
    watch: u64,
    digest: String,
    header: Box<OperatorReviewHeader>,
    consumer: Weak<Shared>,
    fence: ReviewAnswerFence,
}

impl fmt::Debug for VerifiedOperatorReview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedOperatorReview")
            .field("watch", &self.watch)
            .finish_non_exhaustive()
    }
}

impl VerifiedOperatorReview {
    pub fn watch(&self) -> u64 {
        self.watch
    }
    pub fn header(&self) -> &OperatorReviewHeader {
        &self.header
    }
    pub fn digest(&self) -> &str {
        &self.digest
    }
    pub fn check_code(&self) -> String {
        format!("{}-{}", &self.digest[..3], &self.digest[3..6]).to_ascii_uppercase()
    }
}

/// A Desktop watch push. An `Ended` during the snapshot counts toward `count`
/// even if the request was never offered. Ignore it if you didn't see an open.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReviewWatchEvent {
    SnapshotBegin {
        watch: u64,
        count: u64,
    },
    Open(VerifiedOperatorReview),
    SnapshotEnd {
        watch: u64,
    },
    Ended {
        watch: u64,
        request_id: String,
        reason: OperatorReviewEndReason,
    },
}

/// A held review feed. Drop or unsubscribe to cancel it and invalidate answers.
pub struct OperatorReviewSubscription {
    inner: Subscription,
    generation: u64,
    revoked: CancellationToken,
    finished: bool,
}

impl OperatorReviewSubscription {
    /// Read the next push. An invalid push closes the watch without handing
    /// over its contents. Subsequent reads of an ended watch return `Ok(None)`.
    pub async fn next(&mut self) -> Result<Option<ReviewWatchEvent>, CallError> {
        if self.finished {
            return Ok(None);
        }
        if let Some(body) = self.inner.events().recv().await {
            match self.decode_event(&body) {
                Ok(event) => return Ok(Some(event)),
                Err(error) => {
                    self.finished = true;
                    let _ = self.inner.unsubscribe();
                    return Err(error);
                }
            }
        }
        self.finished = true;
        self.inner.closed().await.map(|()| None)
    }

    pub fn unsubscribe(&self) -> Result<(), CallError> {
        self.inner.unsubscribe()
    }

    fn decode_event(&self, body: &[u8]) -> Result<ReviewWatchEvent, CallError> {
        let event: OperatorReviewWatchEvent = serde_json::from_slice(body)
            .map_err(|_| CallError::invalid_response("invalid operator.review_watch event"))?;
        Ok(match event {
            OperatorReviewWatchEvent::SnapshotBegin { watch, count } => {
                ReviewWatchEvent::SnapshotBegin { watch, count }
            }
            OperatorReviewWatchEvent::SnapshotEnd { watch } => {
                ReviewWatchEvent::SnapshotEnd { watch }
            }
            OperatorReviewWatchEvent::Ended {
                watch,
                request_id,
                reason,
            } => {
                if reason == OperatorReviewEndReason::WithdrawnHere {
                    self.revoked.cancel();
                }
                ReviewWatchEvent::Ended {
                    watch,
                    request_id,
                    reason,
                }
            }
            OperatorReviewWatchEvent::Open {
                watch,
                request_id,
                review_digest,
                summary,
                canonical,
                expires_at_ms,
            } => {
                let header = verify_canonical_review(
                    &canonical,
                    &review_digest,
                    &request_id,
                    expires_at_ms,
                    &summary,
                )
                .map_err(|error| {
                    CallError::invalid_response(format!("invalid operator review: {error}"))
                })?;
                ReviewWatchEvent::Open(VerifiedOperatorReview {
                    watch,
                    digest: review_digest,
                    header: Box::new(header),
                    consumer: Arc::downgrade(&self.inner.cancel.shared),
                    fence: ReviewAnswerFence {
                        generation: self.generation,
                        ended: self.inner.ended.clone(),
                        revoked: self.revoked.clone(),
                    },
                })
            }
            _ => {
                return Err(CallError::invalid_response(
                    "unknown operator.review_watch event",
                ))
            }
        })
    }
}

#[cfg(test)]
mod tests;
