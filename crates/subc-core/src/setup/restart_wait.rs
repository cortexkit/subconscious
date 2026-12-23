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

use super::Component;

/// A shorter drain needs no explanation: most restarts are over by then.
const SAY_AFTER: Duration = Duration::from_secs(5);
/// How often the wait asks the daemon for its module list.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// What the daemon can add after an accepting drain reaches its limit: 5 s for
/// requests in flight and 30 s for the process to exit.
const AFTER_DRAIN: Duration = Duration::from_secs(35);

/// A module's row in the daemon's module list while its old process drains.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Draining {
    /// The module still takes work and is finishing what it runs.
    accepting: bool,
    limit: Duration,
}

impl Draining {
    pub(super) fn from_row(row: &Value) -> Option<Self> {
        (row["state"].as_str() == Some("draining")).then(|| Self {
            accepting: row["accepting_drain"].as_bool() == Some(true),
            limit: row["drain_timeout_ms"]
                .as_u64()
                .map_or(subc_daemon::DEFAULT_DRAIN_TIMEOUT, Duration::from_millis),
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

    /// Looks at the module when it is time to, through `look`. Returns the
    /// sentence to show, at most once per wait.
    pub(super) fn follow(
        &mut self,
        now: Instant,
        module: &str,
        look: impl FnOnce() -> Option<Draining>,
    ) -> Option<String> {
        if now < self.next_look {
            return None;
        }
        self.next_look = now + LOOK_EVERY;
        let draining = look()?;
        self.longest_drain = self.longest_drain.max(draining.limit);
        // The daemon ends every drain by itself: it spends the limit at most
        // once on the drain and once on the exit. The bound only keeps a
        // daemon that never does from holding this wait for ever.
        let bound = self.started + self.longest_drain * 2 + AFTER_DRAIN + self.completion;
        self.deadline = self.deadline.max((now + self.completion).min(bound));
        if self.told || !draining.accepting || now.duration_since(self.started) < SAY_AFTER {
            return None;
        }
        self.told = true;
        Some(sentence(
            Component::module_display_name(module).unwrap_or(module),
            draining.limit,
        ))
    }
}

fn sentence(name: &str, limit: Duration) -> String {
    let (count, unit) = if limit < Duration::from_secs(60) {
        (limit.as_millis().div_ceil(1000), "second")
    } else {
        (limit.as_millis().div_ceil(60_000), "minute")
    };
    let plural = if count == 1 { "" } else { "s" };
    format!(
        "{name} finishes the work it's doing before it restarts. This can take up to {count} {unit}{plural}."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const COMPLETION: Duration = Duration::from_secs(180);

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
