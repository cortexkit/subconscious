use super::{
    review::ServiceReview, ClientPrompt, DeclineKey, OperatorConfirms, Outcome, Request,
    RequestKind,
};
use crate::{privileged_prompt::Question, router::RouteCtx, Frame};
use std::sync::Arc;

const APPROVAL_WINDOW_NS: u64 = 300_000_000_000;

/// The clock an approval expires on. It keeps counting while the computer
/// sleeps, so five minutes are five minutes of elapsed time; Linux's
/// CLOCK_MONOTONIC and tokio's timers stop during suspend. The `ck`
/// command that drives a staged upgrade must read the same clock.
#[derive(Clone, Default)]
pub(crate) struct Clock {
    #[cfg(test)]
    read: Option<Arc<dyn Fn() -> Option<u64> + Send + Sync>>,
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Clock").finish_non_exhaustive()
    }
}

impl Clock {
    pub(crate) fn now(&self) -> Option<u64> {
        #[cfg(test)]
        if let Some(read) = &self.read {
            return read();
        }
        u64::try_from(subc_uptime::suspend_inclusive_now().as_nanos()).ok()
    }

    /// When an approval given now expires.
    pub(crate) fn approval_expiry(&self) -> Option<u64> {
        self.now()?.checked_add(APPROVAL_WINDOW_NS)
    }

    #[cfg(test)]
    pub(crate) fn for_test(read: impl Fn() -> Option<u64> + Send + Sync + 'static) -> Self {
        Self {
            read: Some(Arc::new(read)),
        }
    }
}

impl Request {
    pub(super) fn staged_expiry(&self) -> Option<u64> {
        let RequestKind::Privileged {
            prompt: ClientPrompt::StagedUpgrade(clock),
            ..
        } = &self.kind
        else {
            return None;
        };
        clock.approval_expiry()
    }
}

impl OperatorConfirms {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn approve_staged_upgrade(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        question: Question,
        caller: String,
        key: DeclineKey,
        review: ServiceReview,
        clock: Clock,
    ) -> Outcome {
        self.approve_client(
            ctx,
            frame,
            subc_control::ops::DAEMON_PREPARE_UPGRADE,
            question,
            caller,
            key,
            None,
            ClientPrompt::StagedUpgrade(clock),
            Some(review),
            None,
        )
        .await
    }
}
