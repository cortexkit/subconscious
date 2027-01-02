//! When the log gets a line about a module's health. A module answers every 30
//! seconds, and one that can't get better by itself, for example because nobody
//! is signed in, would fill the log with the same line.

use super::SupervisorHealthStatus;

/// An unchanged report is written again after this long, so that the newest log
/// file always shows it.
const REPEAT_MS: u64 = 60 * 60 * 1000;

#[derive(Debug, Default)]
pub(super) struct HealthLine {
    written: Option<(SupervisorHealthStatus, String, u64)>,
}

impl HealthLine {
    /// Whether a module that isn't well gets a line now.
    pub(super) fn is_due(
        &mut self,
        status: SupervisorHealthStatus,
        detail: Option<&str>,
        now_ms: u64,
    ) -> bool {
        let words = without_numbers(detail.unwrap_or_default());
        let repeats = self.written.as_ref().is_some_and(|(was, said, at)| {
            *was == status && *said == words && now_ms.saturating_sub(*at) < REPEAT_MS
        });
        if !repeats {
            self.written = Some((status, words, now_ms));
        }
        !repeats
    }

    /// Whether the module was reported as not well and is well again.
    pub(super) fn recovered(&mut self) -> bool {
        self.written.take().is_some()
    }
}

/// Details count seconds and tries ("down for 311s"), which is no news.
fn without_numbers(detail: &str) -> String {
    detail.chars().filter(|c| !c.is_ascii_digit()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use SupervisorHealthStatus::{Degraded, Failing};

    #[test]
    fn an_unchanged_report_is_written_once_an_hour() {
        let mut line = HealthLine::default();
        assert!(line.is_due(Degraded, Some("down for 311s"), 0));
        assert!(!line.is_due(Degraded, Some("down for 343s"), 32_000));
        assert!(line.is_due(Failing, Some("down for 375s"), 64_000));
        assert!(line.is_due(Failing, Some("no answer"), 96_000));
        assert!(!line.is_due(Failing, Some("no answer"), 96_000 + REPEAT_MS - 1));
        assert!(line.is_due(Failing, Some("no answer"), 96_000 + REPEAT_MS));
    }

    #[test]
    fn a_recovery_counts_once_and_the_next_fault_is_news() {
        let mut line = HealthLine::default();
        assert!(!line.recovered());
        assert!(line.is_due(Degraded, None, 0));
        assert!(line.recovered());
        assert!(!line.recovered());
        assert!(line.is_due(Degraded, None, 1_000));
    }
}
