//! The waits between bootstrap's attempts, and which failures reach the log.
//!
//! The daemon starts ck-bus and the message server together, so the first attempt often
//! comes a moment before the server listens. The next attempts follow quickly and then
//! further and further apart, up to the period of the health probe.

use std::{future::Future, time::Duration};

use serde_json::{json, Value};
use tokio::time::{sleep, Instant};

use super::{BootstrapHealth, Failure};

/// The wait after the first failure. Each further failure doubles it.
const FIRST_WAIT: Duration = Duration::from_millis(250);

/// Repeats `attempt` until it succeeds, and answers with its number and result. A failure
/// that can't clear by itself ends the attempts with `None`.
///
/// Health names every failure at once. The log gets the first one, then at most one per
/// `longest`, and always the one that ends the attempts.
pub(super) async fn until_ready<T, F>(
    longest: Duration,
    health: &BootstrapHealth,
    mut attempt: impl FnMut() -> F,
    mut log_down: impl FnMut(Value),
) -> Option<(u64, T)>
where
    F: Future<Output = Result<T, Failure>>,
{
    let mut number = 0u64;
    let mut wait = FIRST_WAIT.min(longest);
    let mut logged: Option<Instant> = None;
    loop {
        number += 1;
        let failure = match attempt().await {
            Ok(ready) => return Some((number, ready)),
            Err(failure) => failure,
        };
        let retry = failure.retry;
        if !retry || logged.is_none_or(|at| at.elapsed() >= longest) {
            logged = Some(Instant::now());
            log_down(json!({
                "attempt": number,
                "cause": failure.cause,
                "message": failure.message,
                "retry": retry,
                "next_attempt_ms": retry.then_some(wait.as_millis() as u64),
            }));
        }
        health.record_failure(failure);
        if !retry {
            return None;
        }
        sleep(wait).await;
        wait = (wait * 2).min(longest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::cause;

    const LONGEST: Duration = Duration::from_secs(10);

    /// Runs the attempts against a server that listens after `listens_after`. Answers
    /// with when each attempt came and with the logged lines and their times, both in
    /// milliseconds since the start.
    async fn start(listens_after: Duration) -> (Vec<u128>, Vec<(u128, Value)>) {
        let begun = Instant::now();
        let mut attempts = Vec::new();
        let mut lines = Vec::new();
        let ready = until_ready(
            LONGEST,
            &BootstrapHealth::default(),
            || {
                attempts.push(begun.elapsed().as_millis());
                let listens = begun.elapsed() >= listens_after;
                async move {
                    listens
                        .then_some(())
                        .ok_or_else(|| Failure::retry(cause::SYSACCOUNT_ABSENT, "refused"))
                }
            },
            |line| lines.push((begun.elapsed().as_millis(), line)),
        )
        .await;
        assert_eq!(ready, Some((attempts.len() as u64, ())));
        (attempts, lines)
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_listens_a_moment_later_is_reached_at_the_second_attempt() {
        let (attempts, lines) = start(Duration::from_millis(110)).await;
        assert_eq!(attempts, [0, 250]);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].1["next_attempt_ms"], 250);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_stays_away_is_tried_ever_more_rarely_and_logged_rarely() {
        let (attempts, lines) = start(Duration::from_secs(60)).await;
        assert_eq!(
            attempts,
            [0, 250, 750, 1_750, 3_750, 7_750, 15_750, 25_750, 35_750, 45_750, 55_750, 65_750]
        );
        let logged: Vec<_> = lines.iter().map(|(at, _)| *at).collect();
        assert_eq!(logged, [0, 15_750, 25_750, 35_750, 45_750, 55_750]);
        assert_eq!(lines[1].1["attempt"], 7);
        assert_eq!(lines[1].1["next_attempt_ms"], 10_000);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_that_needs_a_person_ends_the_attempts_and_is_always_logged() {
        let mut lines = Vec::new();
        let mut attempts = 0;
        let ready: Option<(u64, ())> = until_ready(
            LONGEST,
            &BootstrapHealth::default(),
            || {
                attempts += 1;
                let failure = if attempts == 1 {
                    Failure::retry(cause::SYSACCOUNT_ABSENT, "refused")
                } else {
                    Failure::stop(cause::OPERATOR_JWT_MISMATCH, "another operator")
                };
                async move { Err(failure) }
            },
            |line| lines.push(line),
        )
        .await;
        assert_eq!(ready, None);
        assert_eq!(attempts, 2);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["cause"], cause::OPERATOR_JWT_MISMATCH);
        assert_eq!(lines[1]["next_attempt_ms"], Value::Null);
    }
}
