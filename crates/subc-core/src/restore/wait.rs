//! How long a restore waits for something that no longer moves.

use std::{
    collections::HashSet,
    hash::Hash,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(5 * 60);

pub(super) fn limit() -> Duration {
    test_limit().unwrap_or(LIMIT)
}

pub(super) fn command_limit() -> Duration {
    test_limit().unwrap_or(Duration::from_secs(30 * 60))
}

fn test_limit() -> Option<Duration> {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var_os("CK_TEST_RESTORE_WAIT_MS") {
        if let Some(ms) = ms.to_str().and_then(|ms| ms.parse().ok()) {
            return Some(Duration::from_millis(ms));
        }
    }
    None
}

/// The time since the last sign of work. Only something that wasn't seen before
/// is a sign: numbers that come again, or alternate, say that nothing moves.
pub(super) struct Quiet<T> {
    limit: Duration,
    last: Instant,
    seen: HashSet<T>,
}

impl<T: Eq + Hash> Quiet<T> {
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            last: Instant::now(),
            seen: HashSet::new(),
        }
    }

    pub fn saw(&mut self, sign: T) {
        if self.seen.insert(sign) {
            self.last = Instant::now();
        }
    }

    pub fn left(&self) -> Duration {
        self.limit.saturating_sub(self.last.elapsed())
    }
}

#[cfg(test)]
#[test]
fn restore_the_same_numbers_again_are_no_work() {
    let mut quiet = Quiet::new(Duration::from_millis(60));
    let started = Instant::now();
    let mut round = 0;
    while !quiet.left().is_zero() {
        assert!(started.elapsed() < Duration::from_secs(5), "never quiet");
        round += 1;
        quiet.saw(round % 3);
        std::thread::sleep(Duration::from_millis(5));
    }
}
