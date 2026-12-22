//! The restart announcement of `daemon.shutdown_intent`: whether an exit counts
//! as a restart, and how long announcements may hold back an upgrade.

use std::time::Duration;

/// How long an unbroken series of announcements may hold back an upgrade.
///
/// This stops a program that repeats the call blindly. It isn't meant to stop
/// one that wants to do harm: such a program can let the window run out and
/// announce again, and the daemon doesn't defend against programs of the same
/// user.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const UPGRADE_HOLD_LIMIT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug)]
pub(super) struct DaemonRestartIntent {
    /// When the last announcement stops counting, on the clock that includes
    /// sleep.
    expires: Option<Duration>,
    window: Duration,
    /// The first announcement of the current series. A series ends when its
    /// window runs out without a new call, and when an upgrade or a shutdown
    /// starts.
    series_started: Option<Duration>,
    /// Every announcement so far, to notice one that came in between.
    announcements: u64,
    #[cfg(test)]
    skipped: Duration,
}

impl Default for DaemonRestartIntent {
    fn default() -> Self {
        Self {
            expires: None,
            window: Duration::from_secs(120),
            series_started: None,
            announcements: 0,
            #[cfg(test)]
            skipped: Duration::ZERO,
        }
    }
}

/// What an upgrade sees of the announcements when it asks.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RestartAnnouncements {
    pub(crate) hold_upgrade: bool,
    pub(crate) count: u64,
}

impl DaemonRestartIntent {
    pub(super) fn now(&self) -> Duration {
        let now = subc_uptime::suspend_inclusive_now();
        #[cfg(test)]
        let now = now + self.skipped;
        now
    }

    /// Start the period again and return its length.
    pub(super) fn announce(&mut self, now: Duration) -> Duration {
        if !self.active(now) || self.series_started.is_none() {
            self.series_started = Some(now);
        }
        self.expires = Some(now + self.window);
        self.announcements += 1;
        self.window
    }

    /// Whether an exit at `now` counts as the announced restart. The limit for
    /// upgrades doesn't change this.
    pub(super) fn active(&self, now: Duration) -> bool {
        self.expires.is_some_and(|expiry| now < expiry)
    }

    /// The daemon shuts down: use up the announcement.
    #[cfg(unix)]
    pub(super) fn take(&mut self, now: Duration) -> bool {
        let active = self.active(now);
        self.expires = None;
        active
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn for_upgrade(&self, now: Duration) -> RestartAnnouncements {
        RestartAnnouncements {
            hold_upgrade: self.active(now)
                && self
                    .series_started
                    .is_some_and(|started| now.saturating_sub(started) < UPGRADE_HOLD_LIMIT),
            count: self.announcements,
        }
    }

    /// An upgrade starts: end the series, unless an announcement came after
    /// the ones the upgrade saw. What the last one means for an exit stays.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn upgrade_starts(&mut self, seen: u64) -> bool {
        let unchanged = self.announcements == seen;
        if unchanged {
            self.series_started = None;
        }
        unchanged
    }

    #[cfg(feature = "test-support")]
    pub(super) fn set_window(&mut self, window: Duration) {
        self.window = window;
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn skip(&mut self, by: Duration) {
        self.skipped += by;
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    const START: Duration = Duration::from_secs(5_000);

    fn at(seconds: u64) -> Duration {
        START + Duration::from_secs(seconds)
    }

    #[test]
    fn one_announcement_holds_an_upgrade_for_its_window_only() {
        let mut intent = DaemonRestartIntent::default();
        assert!(!intent.for_upgrade(at(0)).hold_upgrade);
        intent.announce(at(0));
        assert!(intent.for_upgrade(at(119)).hold_upgrade);
        assert!(!intent.for_upgrade(at(120)).hold_upgrade);
    }

    #[test]
    fn repeated_announcements_hold_an_upgrade_for_ten_minutes_in_total() {
        let mut intent = DaemonRestartIntent::default();
        for second in (0..=1_200).step_by(60) {
            intent.announce(at(second));
            assert_eq!(
                intent.for_upgrade(at(second)).hold_upgrade,
                second < 600,
                "after {second} s"
            );
            assert!(
                intent.active(at(second + 119)),
                "each announcement still makes an exit within its window a restart"
            );
        }
        // The limit is reached inside a running window, not at its end.
        let mut intent = DaemonRestartIntent::default();
        for second in (0..=550).step_by(110) {
            intent.announce(at(second));
        }
        let limit = at(600);
        assert!(
            intent
                .for_upgrade(limit - Duration::from_millis(1))
                .hold_upgrade
        );
        assert!(!intent.for_upgrade(limit).hold_upgrade);
        assert!(intent.active(limit));
    }

    #[test]
    fn a_series_ends_when_its_window_runs_out() {
        let mut intent = DaemonRestartIntent::default();
        for second in (0..=600).step_by(100) {
            intent.announce(at(second));
        }
        assert!(!intent.for_upgrade(at(700)).hold_upgrade);
        intent.announce(at(720));
        assert!(intent.for_upgrade(at(720)).hold_upgrade);
    }

    #[test]
    fn an_upgrade_or_a_shutdown_ends_the_series() {
        for shutdown in [false, true] {
            let mut intent = DaemonRestartIntent::default();
            for second in (0..=600).step_by(100) {
                intent.announce(at(second));
            }
            if shutdown {
                assert!(intent.take(at(610)));
                assert!(!intent.active(at(610)));
            } else {
                let seen = intent.for_upgrade(at(610)).count;
                assert!(intent.upgrade_starts(seen));
                assert!(intent.active(at(610)), "exits are classified as before");
                assert!(!intent.for_upgrade(at(610)).hold_upgrade);
            }
            intent.announce(at(620));
            assert!(intent.for_upgrade(at(620)).hold_upgrade);
        }
    }

    #[test]
    fn an_upgrade_does_not_start_over_an_announcement_it_did_not_see() {
        let mut intent = DaemonRestartIntent::default();
        intent.announce(at(0));
        let seen = intent.for_upgrade(at(130)).count;
        intent.announce(at(131));
        assert!(!intent.upgrade_starts(seen));
        assert!(intent.for_upgrade(at(132)).hold_upgrade);
    }
}
