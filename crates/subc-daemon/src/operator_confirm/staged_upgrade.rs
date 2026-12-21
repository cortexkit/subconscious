use super::{
    review::ServiceReview, ClientPrompt, DeclineKey, OperatorConfirms, Outcome, Request,
    RequestKind,
};
use crate::{router::RouteCtx, Frame};
use std::sync::Arc;

const APPROVAL_WINDOW_NS: u64 = 300_000_000_000;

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
        subc_os::child_spawn::monotonic_ns().ok()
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
        clock.now()?.checked_add(APPROVAL_WINDOW_NS)
    }
}

impl OperatorConfirms {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn approve_staged_upgrade(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        text: String,
        caller: String,
        key: DeclineKey,
        review: ServiceReview,
        clock: Clock,
    ) -> Outcome {
        self.approve_client(
            ctx,
            frame,
            subc_control::ops::DAEMON_PREPARE_UPGRADE,
            text,
            caller,
            key,
            None,
            ClientPrompt::StagedUpgrade(clock),
            Some(review),
        )
        .await
    }
}
