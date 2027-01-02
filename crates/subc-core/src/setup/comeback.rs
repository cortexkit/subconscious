//! A module that didn't run before an update, and what becomes of it when the
//! service starts it again.
//!
//! A new version may repair such a module, so it gets a start and some time. If
//! it doesn't run then either, the update made nothing worse and goes on.

use std::time::{Duration, Instant};

use cortexkit_causes::Causes;
use serde::Serialize;
use serde_json::Value;
use subc_control::NotReadyReason;

use super::{local_mcp, Component};

/// How long a trouble has to last before it counts as the one that was there
/// before. Modules often report trouble for a moment while they start.
pub(super) const SETTLED: Duration = Duration::from_secs(20);

pub(super) const SEE_WHY: &str = "Run ck doctor to see why and what you can do.";
const NOT_RUNNING: &str = "isn't running, as before the update";
const NOT_WORKING: &str = "isn't working properly, as before the update";

/// The name of a module in a sentence for people, or its ID if it has none here.
pub fn part_name(module: &str) -> &str {
    if module == local_mcp::MODULE {
        local_mcp::DISPLAY_NAME
    } else {
        Component::module_name(None, module)
    }
}

/// A module that doesn't run after the update, as before it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StillDown {
    pub module_id: String,
    pub name: String,
    /// What the person reads, also in an app.
    pub sentence: String,
    /// Its process runs, but reports a failure or doesn't answer.
    #[serde(skip)]
    process_runs: bool,
    causes: Value,
}

impl StillDown {
    pub(super) fn new(module: &str, process_runs: bool) -> Self {
        Self::with_health(module, process_runs, None)
    }

    pub(super) fn with_health(module: &str, process_runs: bool, health: Option<&Causes>) -> Self {
        use crate::causes::{self, setup as words};
        let name = part_name(module);
        let trouble = if process_runs {
            "isn't working properly"
        } else {
            "isn't running"
        };
        Self {
            module_id: module.into(),
            name: name.into(),
            sentence: format!("{name} still {trouble}, as before the update."),
            process_runs,
            causes: causes::wire(&Causes::pass_on(
                words::for_module(words::PART_NOT_RUNNING, module, name),
                health,
                module,
            )),
        }
    }

    pub(super) fn causes(&self) -> Causes {
        Causes::from_object(&serde_json::json!({"causes": self.causes}))
            .expect("a stopped part has at least its own cause")
    }

    /// The words after the name of the module.
    pub(super) fn as_before(&self) -> &'static str {
        if self.process_runs {
            NOT_WORKING
        } else {
            NOT_RUNNING
        }
    }

    /// What the person reads at the end of an update in a terminal.
    pub fn advice(&self) -> String {
        let sentence = self.sentence.trim_end_matches(", as before the update.");
        format!("{sentence}. {SEE_WHY}")
    }

    /// What the person reads as soon as this module is done.
    pub(super) fn result_line(&self) -> String {
        format!("{} is updated. It {}.", self.name, self.as_before())
    }

    /// The same words for a stage's `detail`, if it ends with them.
    pub(super) fn words_in(detail: &str) -> Option<&'static str> {
        [NOT_RUNNING, NOT_WORKING]
            .into_iter()
            .find(|words| detail.ends_with(words))
    }
}

/// Why the service sends a running module no calls yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NotReady {
    /// `None` from a service that doesn't say why.
    reason: Option<String>,
    capability: Option<String>,
}

impl NotReady {
    /// Reads a module's entry in the service's catalog. `None` means that the
    /// module is ready. That is also so for an entry of an older service, which
    /// lacks the member, and for a module that has no entry because it doesn't
    /// speak the service's protocol.
    pub(super) fn read(entry: &Value) -> Option<Self> {
        let text = |key: &str| entry["not_ready"][key].as_str().map(str::to_owned);
        (entry["ready"] == false).then(|| Self {
            reason: text("reason"),
            capability: text("capability"),
        })
    }

    /// The module itself hasn't said that it is ready, for example because it
    /// still opens its store. Its health can be `ok` all that time, since a slow
    /// answer would get it stopped. Every other reason is the service's own, and
    /// it looks for one only after the module has said that it is ready.
    pub(super) fn still_starting(&self) -> bool {
        self.reason
            .as_deref()
            .is_none_or(|reason| reason == NotReadyReason::DECLARED_NOT_READY)
    }

    /// The capability that the module requires and that no running module provides.
    pub(super) fn missing_capability(&self) -> Option<&str> {
        self.capability.as_deref()
    }
}

/// What `ck module status` says about a module that was started again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    Healthy,
    Degraded,
    /// Its process lives and hasn't ended since the start.
    Starting {
        registered: bool,
    },
    Down {
        process_runs: bool,
    },
    /// The service hasn't tried the new start yet.
    NotTried,
}

impl Seen {
    fn read(status: &Value) -> Self {
        let module = &status["module"];
        // A restart that somebody asked for clears this count, so every one of
        // them is a crash of the program that was started then.
        let crashed = module["restart_count"]
            .as_u64()
            .is_some_and(|count| count > 0);
        let state = module["state"].as_str();
        match (state, status["health"]["status"].as_str()) {
            (Some("draining"), _) => Self::NotTried,
            (Some("restarting"), _) if !crashed => Self::NotTried,
            (Some("unresponsive"), _) => Self::Down { process_runs: true },
            (_, health) if module["live"] == true => match health {
                Some("ok" | "healthy") => match NotReady::read(&status["catalog"]) {
                    None => Self::Healthy,
                    Some(why) if why.still_starting() => Self::Starting { registered: true },
                    // It works, but another module that it needs doesn't run.
                    Some(_) => Self::Degraded,
                },
                Some("degraded") => Self::Degraded,
                Some("failing" | "unresponsive") => Self::Down { process_runs: true },
                _ => Self::Starting { registered: true },
            },
            (Some("starting" | "running"), _) if !crashed => Self::Starting { registered: false },
            _ => Self::Down {
                process_runs: false,
            },
        }
    }
}

/// How the wait for such a module ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Healthy,
    /// It runs, which is more than before.
    Degraded,
    Down {
        process_runs: bool,
    },
}

/// Follows a module that didn't run before, from its new start on.
pub(super) struct Comeback {
    settle: Duration,
    /// When the service had tried the start.
    since: Option<Instant>,
    last: Option<Seen>,
    pub(super) health_causes: Option<Causes>,
}

impl Comeback {
    pub(super) fn new(settle: Duration) -> Self {
        Self {
            settle,
            since: None,
            last: None,
            health_causes: None,
        }
    }

    /// Looks at one answer of `ck module status`, or at none. `None` means that
    /// the wait goes on.
    pub(super) fn look(&mut self, status: Option<&Value>, now: Instant) -> Option<Verdict> {
        self.last = status.map(Seen::read);
        self.health_causes = status.and_then(|status| Causes::from_object(&status["health"]));
        let seen = self.last?;
        if seen == Seen::NotTried {
            self.since = None;
            return None;
        }
        let since = *self.since.get_or_insert(now);
        match seen {
            Seen::Healthy => Some(Verdict::Healthy),
            // A slow start is no trouble, however long it takes.
            Seen::Starting { .. } | Seen::NotTried => None,
            _ if now.duration_since(since) < self.settle => None,
            Seen::Degraded => Some(Verdict::Degraded),
            Seen::Down { process_runs } => Some(Verdict::Down { process_runs }),
        }
    }

    /// The same for a caller that checks a healthy module more closely itself.
    pub(super) fn trouble(&mut self, status: Option<&Value>, now: Instant) -> Option<Verdict> {
        self.look(status, now)
            .filter(|verdict| *verdict != Verdict::Healthy)
    }

    /// What the last look says when there is no more time. `None` means that the
    /// new program was never tried, or that the service doesn't answer.
    pub(super) fn at_deadline(&self) -> Option<Verdict> {
        Some(match self.last? {
            Seen::NotTried => return None,
            Seen::Healthy => Verdict::Healthy,
            Seen::Degraded => Verdict::Degraded,
            Seen::Starting { registered } => Verdict::Down {
                process_runs: registered,
            },
            Seen::Down { process_runs } => Verdict::Down { process_runs },
        })
    }
}

/// What the module list said about a module before the update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Before {
    Down,
    /// Its process is there but hasn't registered. That can be a start that goes
    /// on, so it needs a second look.
    Starting,
    /// It ran, it is switched off, or the list doesn't say.
    Other,
}

impl Before {
    pub(super) fn read(row: &Value) -> Self {
        let state = row["state"].as_str();
        if row["enabled"] == false || state == Some("draining") {
            return Self::Other;
        }
        if state == Some("unresponsive")
            || matches!(row["health"].as_str(), Some("failing" | "unresponsive"))
        {
            return Self::Down;
        }
        if row["live"] != false {
            return Self::Other;
        }
        let crashed = row["restart_count"].as_u64().is_some_and(|count| count > 0);
        if !crashed && matches!(state, Some("starting" | "running" | "restarting")) {
            Self::Starting
        } else {
            Self::Down
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SETTLE: Duration = Duration::from_secs(20);

    #[test]
    fn update_down_part_keeps_its_health_cause_after_the_update_cause() {
        let health = Causes::from_object(&json!({"causes": [
            {"code": "disk_full", "group": "disk", "module": "cortexkit-store",
             "values": {"module": {"id": "broca"}}},
            {"code": "waiting_for_disk", "group": "wait"}
        ]}))
        .unwrap();
        let down = StillDown::with_health("broca", true, Some(&health));
        let published = serde_json::to_value(down).unwrap();
        let local = crate::causes::tests::pin(&published, "part_not_running");
        assert_eq!(local.module.as_deref(), Some("ck"));
        assert_eq!(published["causes"][1], health.as_slice()[0].to_json_value());
        assert_eq!(published["causes"][2]["module"], "broca");
    }

    fn status(state: &str, live: bool, health: Option<&str>, crashes: u32) -> Value {
        json!({
            "module": {"state": state, "live": live, "restart_count": crashes},
            "health": health.map(|status| json!({"status": status})),
        })
    }

    /// The seconds after which the wait ends when the module goes through
    /// `states`, each from the given second on, and how it ends.
    fn wait(states: &[(u64, Value)]) -> Option<(u64, Verdict)> {
        let start = Instant::now();
        let mut comeback = Comeback::new(SETTLE);
        (0..180).find_map(|second| {
            let (_, now) = states.iter().rev().find(|(from, _)| *from <= second)?;
            comeback
                .look(Some(now), start + Duration::from_secs(second))
                .map(|verdict| (second, verdict))
        })
    }

    const GONE: Verdict = Verdict::Down {
        process_runs: false,
    };

    #[test]
    fn a_module_that_stays_down_is_given_up_twenty_seconds_after_its_start() {
        let failed = status("failed", false, None, 3);
        assert_eq!(wait(&[(0, failed.clone())]), Some((20, GONE)));
        // The service waited 100 seconds for the old process. The new program
        // had no start before that.
        for old in ["draining", "restarting"] {
            let old = status(old, false, Some("failing"), 0);
            assert_eq!(wait(&[(0, old), (100, failed.clone())]), Some((120, GONE)),);
        }
        // Also one that crashes again and again and looks alive in between.
        let crashing = status("running", false, None, 1);
        assert_eq!(wait(&[(0, crashing)]), Some((20, GONE)));
        let failing = status("running", true, Some("failing"), 0);
        assert_eq!(
            wait(&[(0, failing)]),
            Some((20, Verdict::Down { process_runs: true }))
        );
    }

    #[test]
    fn a_slow_start_is_never_taken_for_a_broken_module() {
        let registers_late = status("running", false, None, 0);
        let not_asked_yet = status("running", true, Some("unknown"), 0);
        let healthy = status("running", true, Some("ok"), 0);
        assert_eq!(
            wait(&[
                (0, registers_late.clone()),
                (90, not_asked_yet),
                (150, healthy)
            ]),
            Some((150, Verdict::Healthy))
        );
        // It is as soon as its process ends.
        let crashed = status("restarting", false, None, 1);
        assert_eq!(
            wait(&[(0, registers_late), (60, crashed)]),
            Some((60, GONE))
        );
    }

    #[test]
    fn a_module_that_opens_its_store_is_still_starting() {
        let not_ready = |reason: &str| {
            let mut status = status("running", true, Some("ok"), 0);
            status["catalog"] = json!({"ready": false, "not_ready": {"reason": reason}});
            status
        };
        let opening = not_ready("declared_not_ready");
        let ready = status("running", true, Some("ok"), 0);
        assert_eq!(
            wait(&[(0, opening.clone()), (150, ready)]),
            Some((150, Verdict::Healthy))
        );
        let mut comeback = Comeback::new(SETTLE);
        assert_eq!(comeback.look(Some(&opening), Instant::now()), None);
        assert_eq!(
            comeback.at_deadline(),
            Some(Verdict::Down { process_runs: true })
        );
        // Another module is missing. This one runs, which is more than before.
        let alone = not_ready("required_capability_unprovided");
        assert_eq!(wait(&[(0, alone)]), Some((20, Verdict::Degraded)));
    }

    #[test]
    fn running_with_a_complaint_is_more_than_not_running() {
        let degraded = status("running", true, Some("degraded"), 0);
        assert_eq!(wait(&[(0, degraded)]), Some((20, Verdict::Degraded)));
    }

    #[test]
    fn the_end_of_the_wait_excuses_no_program_that_was_never_tried() {
        let last = |status: Option<Value>| {
            let mut comeback = Comeback::new(SETTLE);
            comeback.look(status.as_ref(), Instant::now());
            comeback.at_deadline()
        };
        assert_eq!(last(None), None);
        assert_eq!(last(Some(status("draining", false, None, 0))), None);
        assert_eq!(last(Some(status("starting", false, None, 0))), Some(GONE));
    }

    #[test]
    fn what_counts_as_not_running_before_the_update() {
        let row = |state: &str, enabled: bool, live: bool, health: &str, crashes: u32| {
            Before::read(&json!({"state": state, "enabled": enabled, "live": live,
                "health": health, "restart_count": crashes}))
        };
        for down in [
            row("failed", true, false, "unknown", 3),
            row("stopped", true, false, "unknown", 0),
            row("restarting", true, false, "unknown", 1),
            row("unresponsive", true, false, "ok", 0),
            row("running", true, true, "failing", 0),
            row("running", true, true, "unresponsive", 0),
        ] {
            assert_eq!(down, Before::Down);
        }
        for start in ["starting", "running", "restarting"] {
            assert_eq!(row(start, true, false, "unknown", 0), Before::Starting);
        }
        for other in [
            row("running", true, true, "ok", 0),
            row("running", true, true, "degraded", 0),
            row("running", true, true, "unknown", 0),
            // It crashed and runs again.
            row("running", true, true, "ok", 2),
            // It finishes its work and starts again.
            row("draining", true, false, "ok", 0),
            // The person switched it off.
            row("stopped", false, false, "unknown", 0),
            row("disabled", false, false, "failing", 0),
        ] {
            assert_eq!(other, Before::Other);
        }
        assert_eq!(Before::read(&json!({"module_id": "aft"})), Before::Other);
    }
}
