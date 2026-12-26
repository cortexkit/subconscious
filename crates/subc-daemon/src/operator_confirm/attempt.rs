//! Wait for a Desktop presence check without retaining the review document.

use std::sync::Arc;

use subc_control::{OperatorReviewAnswerOutcome as Outcome, OperatorReviewAnswerRequest};
use tokio::{sync::Notify, task::JoinHandle};

use super::{
    review::{DesktopReviewPress, ReviewPress, ReviewSurface},
    OperatorConfirms, OperatorOsErrorKind, ProviderResult,
};

pub(crate) enum DesktopReviewAnswer {
    Immediate(Outcome),
    Pending(PendingDesktopAnswer),
}

/// Cancellation is scoped to a single press, even if a different check has
/// since started on the same watch. The control plane can store this by RPC
/// correlation to invalidate the press synchronously on CANCEL.
#[derive(Clone)]
pub(crate) struct DesktopAnswerCancellation(Arc<Binding>);

struct Binding {
    confirms: Arc<OperatorConfirms>,
    surface: ReviewSurface,
    request_id: String,
    digest: String,
    attempt: u64,
}

impl Binding {
    fn finish(&self, approved: bool) -> Result<(), ReviewPress> {
        self.confirms.finish_desktop_review(
            self.surface,
            &self.request_id,
            &self.digest,
            self.attempt,
            approved,
        )
    }
}

impl DesktopAnswerCancellation {
    pub(crate) fn cancel(&self) {
        let _ = self.finish(false);
    }

    fn finish(&self, approved: bool) -> Result<(), ReviewPress> {
        self.0.finish(approved)
    }
}

struct LivePress {
    cancellation: DesktopAnswerCancellation,
    consumed: bool,
}

impl LivePress {
    fn finish(mut self, approved: bool) -> Result<(), ReviewPress> {
        self.consumed = true;
        self.cancellation.finish(approved)
    }
}

impl Drop for LivePress {
    fn drop(&mut self) {
        if !self.consumed {
            self.cancellation.cancel();
        }
    }
}

pub(crate) struct PendingDesktopAnswer {
    press: LivePress,
    provider: JoinHandle<ProviderResult>,
    invalidation: Arc<Notify>,
}

impl PendingDesktopAnswer {
    pub(super) fn start(
        confirms: Arc<OperatorConfirms>,
        surface: ReviewSurface,
        request: OperatorReviewAnswerRequest,
        press: DesktopReviewPress,
    ) -> Self {
        Self {
            press: LivePress {
                cancellation: DesktopAnswerCancellation(Arc::new(Binding {
                    confirms,
                    surface,
                    request_id: request.request_id,
                    digest: request.review_digest,
                    attempt: press.attempt,
                })),
                consumed: false,
            },
            invalidation: press.prompt.invalidation(),
            provider: press.prompt.run(press.text),
        }
    }

    pub(crate) fn cancellation(&self) -> DesktopAnswerCancellation {
        self.press.cancellation.clone()
    }

    pub(crate) async fn check(mut self) -> CheckedDesktopAnswer {
        let outcome = tokio::select! {
            biased;
            _ = self.invalidation.notified() => Outcome::NotOpen,
            result = &mut self.provider => match result {
                Ok(ProviderResult::Approved) => Outcome::Confirmed,
                Ok(ProviderResult::Declined | ProviderResult::LocalAuthenticationError {
                    failure: OperatorOsErrorKind::Declined, ..
                } | ProviderResult::ProviderError {
                    reason: subc_presence::NOT_AUTHENTICATED,
                }) => Outcome::CheckFailed,
                _ => Outcome::LocalUnavailable,
            },
        };
        CheckedDesktopAnswer {
            press: self.press,
            outcome,
        }
    }
}

pub(crate) struct CheckedDesktopAnswer {
    press: LivePress,
    outcome: Outcome,
}

impl CheckedDesktopAnswer {
    /// Call while checking the live Desktop mark, serialized with revocation.
    /// A provider success still needs the core's route, deadline and attempt
    /// checks before it can become a decision. Dropping this value cancels it.
    pub(crate) fn finish(self, mark_is_current: bool) -> Outcome {
        if !mark_is_current || self.outcome == Outcome::NotOpen {
            return Outcome::NotOpen;
        }
        match self.press.finish(self.outcome == Outcome::Confirmed) {
            Ok(()) => self.outcome,
            Err(error) => press_refusal(error),
        }
    }
}

pub(super) fn press_refusal(error: ReviewPress) -> Outcome {
    match error {
        ReviewPress::NotOpen => Outcome::NotOpen,
        ReviewPress::DigestMismatch => Outcome::DigestMismatch,
        ReviewPress::Busy => Outcome::Busy,
        ReviewPress::LocalUnavailable => Outcome::LocalUnavailable,
    }
}
