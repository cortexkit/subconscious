//! How long setup and `ck upgrade` wait for a restarted module, and what they
//! say when that takes a while.
//!
//! A module that declares `accepting-drain/v1` finishes its running work before
//! it restarts, which can take minutes. That time belongs to the old process,
//! so it must not use up the time the new one gets to start and turn healthy.
//! Nor may a long limit delay the report about a new program that can't start.
//! The wait therefore gives the new process its full time counted from the
//! last moment the daemon reported the old one as draining.

use std::time::{Duration, Instant};

use serde_json::Value;
use subc_control::SupervisorDrain;

use super::Component;

mod display;
#[doc(hidden)]
pub mod elapsed;
mod words;
pub(in crate::setup) use display::WaitStream;
pub use display::{shows_restart_now, DrainDisplay, DrainDisplayMode, DrainKey};
pub(in crate::setup) use words::{press_r, restarting_line};

/// A shorter drain needs no explanation: most restarts are over by then.
const SAY_AFTER: Duration = Duration::from_secs(5);
/// How often the wait asks the daemon for its module list.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// What the daemon can add after an accepting drain reaches its limit: 5 s for
/// requests in flight and 30 s for the process to exit.
pub(crate) const AFTER_DRAIN: Duration = Duration::from_secs(35);

/// A module's row in the daemon's module list while its old process drains.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Draining {
    /// The module still takes work and is finishing what it runs.
    accepting: bool,
    limit: Duration,
    detail: Option<SupervisorDrain>,
}

impl Draining {
    /// How long its old process has for the stop.
    pub(super) fn limit(&self) -> Duration {
        self.limit
    }

    pub(super) fn detail(&self) -> Option<&SupervisorDrain> {
        self.detail.as_ref()
    }

    pub(super) fn from_row(row: &Value) -> Option<Self> {
        (row["state"].as_str() == Some("draining")).then(|| {
            let detail: Option<SupervisorDrain> = serde_json::from_value(row["drain"].clone()).ok();
            let limit = detail
                .as_ref()
                .map(|drain| drain.started_ms_ago.saturating_add(drain.ends_in_ms))
                .or_else(|| row["drain_timeout_ms"].as_u64());
            Self {
                accepting: detail.is_some() || row["accepting_drain"].as_bool() == Some(true),
                limit: limit.map_or(subc_daemon::DEFAULT_DRAIN_TIMEOUT, Duration::from_millis),
                detail,
            }
        })
    }

    /// The same, for `module` in the reply to `ck --json module list`.
    pub(super) fn from_list(list: &str, module: &str) -> Option<Self> {
        let list: Value = serde_json::from_str(list).ok()?;
        list["modules"]
            .as_array()?
            .iter()
            .find(|row| row["module_id"].as_str() == Some(module))
            .and_then(Self::from_row)
    }
}

pub(super) struct RestartWait {
    completion: Duration,
    started: Instant,
    next_look: Instant,
    deadline: Instant,
    longest_drain: Duration,
    told: bool,
}

impl RestartWait {
    pub(super) fn new(completion: Duration, now: Instant) -> Self {
        #[cfg(feature = "test-support")]
        let completion = std::env::var("CK_TEST_MODULE_RESTART_WAIT_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
            .map_or(completion, Duration::from_millis);
        Self {
            completion,
            started: now,
            next_look: now + LOOK_EVERY,
            deadline: now + completion,
            longest_drain: Duration::ZERO,
            told: false,
        }
    }

    pub(super) fn expired(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    /// `None` means it is not time to look yet; `Some(None)` means the list
    /// did not show an accepting drain. Those observations must not be confused
    /// or the presentation would repeatedly remove and redraw the same wait.
    pub(super) fn observe(
        &mut self,
        now: Instant,
        look: impl FnOnce() -> Result<Option<Draining>, ()>,
    ) -> Option<Option<Draining>> {
        if now < self.next_look {
            return None;
        }
        self.next_look = now + LOOK_EVERY;
        let Some(draining) = look().ok()? else {
            return Some(None);
        };
        self.longest_drain = self.longest_drain.max(draining.limit);
        // The daemon ends every drain by itself: it spends the limit at most
        // once on the drain and once on the exit. The bound only keeps a
        // daemon that never does from holding this wait for ever.
        let bound = self.started + self.longest_drain * 2 + AFTER_DRAIN + self.completion;
        self.deadline = self.deadline.max((now + self.completion).min(bound));
        Some(draining.accepting.then_some(draining))
    }

    pub(super) fn tell_legacy(
        &mut self,
        now: Instant,
        module: &str,
        drain: &Draining,
    ) -> Option<String> {
        if self.told || drain.detail.is_some() || now.duration_since(self.started) < SAY_AFTER {
            return None;
        }
        self.told = true;
        Some(sentence(
            Component::module_display_name(module).unwrap_or(module),
            drain.limit,
        ))
    }

    #[cfg(test)]
    pub(super) fn follow(
        &mut self,
        now: Instant,
        module: &str,
        look: impl FnOnce() -> Option<Draining>,
    ) -> Option<String> {
        let drain = self.observe(now, || Ok(look()))??;
        self.tell_legacy(now, module, &drain)
    }
}

fn sentence(name: &str, limit: Duration) -> String {
    words::legacy_line(name, limit.as_millis().try_into().unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const COMPLETION: Duration = Duration::from_secs(180);

    #[test]
    fn restart_wait_names_only_fixed_kinds_and_phases_and_preserves_a_general_sentence() {
        use subc_protocol::session::DrainWaitingWork;
        let drain = SupervisorDrain::new(420_000, 180_000)
            .with_report(vec![DrainWaitingWork::new("consultation", 540_000)], None);
        assert_eq!(words::waiting_line("broca", &drain), "Model Runner waits for the current step of 1 consultation before it restarts. It has been running for 9 minutes; 3 minutes are left at most.");
        let unknown = SupervisorDrain::new(10_000, 20_000).with_report(
            vec![DrainWaitingWork::new("unfamiliar_kind", 12_000).with_phase("unfamiliar_phase")],
            None,
        );
        let line = words::waiting_line("broca", &unknown);
        assert!(
            line.contains("other work") && !line.contains("unfamiliar"),
            "{line}"
        );
        for drain in [
            SupervisorDrain::new(0, 60_000),
            SupervisorDrain::new(0, 60_000).with_report(vec![], None),
        ] {
            let line = words::waiting_line("broca", &drain);
            assert!(
                line.contains("finishes the work") && line.ends_with("1 minute is left at most."),
                "{line}"
            );
        }
    }

    #[test]
    fn restart_wait_without_a_terminal_says_only_changes_at_most_once_a_minute() {
        use subc_protocol::session::DrainWaitingWork;
        let mut display = DrainDisplay::new(DrainDisplayMode::Lines);
        let now = Instant::now();
        let waiting = |kind, elapsed| {
            SupervisorDrain::new(elapsed, 600_000 - elapsed)
                .with_report(vec![DrainWaitingWork::new(kind, elapsed)], None)
        };
        let first = display
            .observe(now, "broca", &waiting("chat", 0), true)
            .unwrap();
        assert!(!first.contains("Press R"));
        assert!(display
            .observe(
                now + Duration::from_secs(59),
                "broca",
                &waiting("consultation", 59_000),
                true
            )
            .is_none());
        assert!(display
            .observe(
                now + Duration::from_secs(60),
                "broca",
                &waiting("chat", 60_000),
                true
            )
            .is_none());
        let changed = display
            .observe(
                now + Duration::from_secs(61),
                "broca",
                &waiting("consultation", 61_000),
                true,
            )
            .unwrap();
        assert!(changed.contains("1 consultation"));
        assert!(display.key().unwrap().is_none());
    }

    #[test]
    fn restart_wait_with_an_older_service_keeps_the_old_sentence_and_no_key() {
        let mut display = DrainDisplay::new(DrainDisplayMode::Lines);
        let legacy = display.observe_legacy("broca", Some(600_000)).unwrap();
        assert_eq!(legacy, "Model Runner finishes the work it's doing before it restarts. This can take up to 10 minutes.");
        assert!(display.observe_legacy("broca", Some(600_000)).is_none());
        assert!(display.key().unwrap().is_none());
        assert!(!shows_restart_now(
            &json!({"subc_ops":["supervisor.restart"]})
        ));
        assert!(shows_restart_now(
            &json!({"subc_ops":["supervisor.restart", "supervisor.drain_now"]})
        ));
    }

    fn draining(accepting: bool, limit_ms: u64) -> Option<Draining> {
        let list = json!({"modules": [
            {"module_id": "other", "state": "running"},
            {"module_id": "broca", "state": "draining", "accepting_drain": accepting,
             "drain_timeout_ms": limit_ms},
        ]});
        Draining::from_list(&list.to_string(), "broca")
    }

    #[test]
    fn restart_wait_says_once_that_a_module_finishes_its_work_and_how_long_that_can_take() {
        let start = Instant::now();
        let mut wait = RestartWait::new(COMPLETION, start);
        let mut said = Vec::new();
        for second in 0..60 {
            let now = start + Duration::from_secs(second);
            if let Some(line) = wait.follow(now, "broca", || draining(true, 600_000)) {
                said.push((second, line));
            }
        }
        assert_eq!(
            said,
            [(
                5,
                "Model Runner finishes the work it's doing before it restarts. This can take up to 10 minutes."
                    .to_string()
            )]
        );
        // Neither a short drain nor one that refuses new work is explained.
        let mut wait = RestartWait::new(COMPLETION, start);
        for second in 0..60 {
            let now = start + Duration::from_secs(second);
            let row = || draining(second >= 5, 600_000).filter(|_| second < 5);
            assert_eq!(wait.follow(now, "broca", row), None);
        }
        assert_eq!(Draining::from_row(&json!({"state": "running"})), None);
        assert_eq!(
            sentence("aft", Duration::from_millis(45_000)),
            "aft finishes the work it's doing before it restarts. This can take up to 45 seconds."
        );
        assert!(sentence("aft", Duration::from_secs(60)).ends_with("up to 1 minute."));
    }

    #[test]
    fn restart_wait_gives_the_new_process_its_full_time_after_a_drain_of_any_length() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut wait = RestartWait::new(COMPLETION, start);
        // The old process drains to its limit and exits 35 s later.
        for second in 0..=635 {
            assert!(!wait.expired(at(second)), "{second}");
            wait.follow(at(second), "broca", || draining(true, 600_000));
        }
        assert!(!wait.expired(at(635 + 179)));
        assert!(wait.expired(at(635 + 180)));

        // A drain that ends at once leaves the ordinary time for the start.
        let mut wait = RestartWait::new(COMPLETION, start);
        for second in 0..180 {
            wait.follow(at(second), "broca", || None);
        }
        assert!(!wait.expired(at(179)));
        assert!(wait.expired(at(180)));
    }

    #[test]
    fn restart_wait_ends_even_if_the_daemon_never_ends_the_drain() {
        let start = Instant::now();
        let mut wait = RestartWait::new(COMPLETION, start);
        let ended = (0..10_000)
            .find(|second| {
                let now = start + Duration::from_secs(*second);
                wait.follow(now, "broca", || draining(true, 30_000));
                wait.expired(now)
            })
            .expect("the wait ends");
        assert_eq!(ended, 60 + 35 + 180);
    }
}
