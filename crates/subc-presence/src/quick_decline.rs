//! Asks once more when a prompt is declined too quickly to be an answer.
//!
//! The system's prompt takes the keyboard focus. Someone typing in another
//! window can cancel it with a Return or Escape meant for that window, before
//! they have seen it.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::{LocalAuthenticationFailure, Outcome, Publish, Withdraw, NOT_AUTHENTICATED};

/// A decline that comes back sooner than this after the system was asked for
/// the prompt is not yet taken as the person's answer.
const QUICK_DECLINE: Duration = Duration::from_millis(1200);

/// With less time than this before the caller's deadline, a second prompt would
/// close again before anyone could answer it.
const MIN_TIME_FOR_SECOND_PROMPT: Duration = Duration::from_secs(2);

/// Called by a platform immediately before it asks the system to show its
/// prompt, after it has published its withdraw handle, so a withdrawal always
/// reaches either this check or that handle. When it returns false, the platform
/// must return without showing a prompt.
pub(crate) type BeforePrompt<'a> = &'a mut dyn FnMut() -> bool;

#[derive(Default)]
struct State {
    withdrawn: bool,
    current: Option<Arc<dyn Withdraw>>,
}

/// The one handle the caller gets. It withdraws whichever prompt is current and
/// remembers a withdrawal that arrives while neither prompt is showing.
#[derive(Default)]
struct Handle(Mutex<State>);

impl Handle {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Withdraw for Handle {
    fn withdraw(&self) {
        let current = {
            let mut state = self.lock();
            state.withdrawn = true;
            state.current.clone()
        };
        // Withdrawing can block for seconds on Linux, and the prompt's thread
        // needs the lock to see the withdrawal.
        if let Some(current) = current {
            current.withdraw();
        }
    }
}

/// A Return meant for another window sends an empty password, which Linux tells
/// apart from a closed question.
fn is_decline(outcome: &Outcome) -> bool {
    matches!(
        outcome,
        Outcome::Declined
            | Outcome::ProviderErrorWithReason {
                reason: NOT_AUTHENTICATED
            }
            | Outcome::LocalAuthenticationError {
                failure: LocalAuthenticationFailure::Declined,
                ..
            }
    )
}

/// Run `show` once, and a second time with the same text if the first prompt was
/// declined within [`QUICK_DECLINE`]. The second prompt's outcome is final. If
/// no second prompt was shown, the first decline stands.
pub(crate) fn prompt_again_after_quick_decline(
    text: &str,
    deadline: Option<Instant>,
    now: &dyn Fn() -> Instant,
    publish: Publish,
    mut show: impl FnMut(&str, BeforePrompt<'_>, Publish) -> Outcome,
) -> Outcome {
    let handle = Arc::new(Handle::default());
    let mut asked_at = None;
    let first = show(
        text,
        &mut || {
            asked_at = Some(now());
            true
        },
        Box::new({
            let handle = Arc::clone(&handle);
            move |current| {
                handle.lock().current = Some(current);
                publish(handle);
            }
        }),
    );
    // A decline without a prompt was nobody's keypress, so it has no time here.
    let Some(elapsed) = asked_at.map(|at| now().saturating_duration_since(at)) else {
        return first;
    };
    let may_ask_again = || {
        !handle.lock().withdrawn
            && deadline.is_none_or(|deadline| {
                deadline.saturating_duration_since(now()) >= MIN_TIME_FOR_SECOND_PROMPT
            })
    };
    if !is_decline(&first) || elapsed >= QUICK_DECLINE || !may_ask_again() {
        return first;
    }

    let mut asked_again = false;
    let second = show(
        text,
        // Preparing the second prompt can take seconds, so check once more
        // right before it would appear.
        &mut || {
            asked_again = may_ask_again();
            if asked_again {
                tracing::debug!(
                    declined_after_ms = elapsed.as_millis() as u64,
                    "the prompt was declined too quickly to be an answer; asking once more"
                );
            }
            asked_again
        },
        Box::new({
            let handle = Arc::clone(&handle);
            move |current| handle.lock().current = Some(current)
        }),
    );
    if asked_again {
        second
    } else {
        first
    }
}

#[cfg(test)]
mod tests;
