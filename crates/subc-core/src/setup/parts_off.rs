//! The parts that ran before an update that failed and are off after it.
//!
//! Putting an old version back can leave a part off, for example because the
//! service still waits for the end of its old process. The person has to learn
//! that, and what helps. `ck` doesn't restart CortexKit for that by itself,
//! because it would end the work that the other parts are doing.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use cortexkit_causes::Cause;
use serde_json::Value;

use super::{
    comeback::{part_name, SEE_WHY, SETTLED},
    restart_wait::{Draining, AFTER_DRAIN},
};

/// The sentence has to stay below the length that a line for an app may have.
const MOST_NAMES: usize = 4;

/// At least one part that is off now and ran before the update. The value says
/// whether a restart of CortexKit brings it back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartsOff(BTreeMap<String, bool>);

impl PartsOff {
    /// `None` if no part is off.
    pub(super) fn new(modules: BTreeMap<String, bool>) -> Option<Self> {
        (!modules.is_empty()).then_some(Self(modules))
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    /// What the person reads in a terminal.
    pub fn sentence(&self) -> String {
        let advice = if self.restart_helps() {
            "Run `ck stack restart` to start CortexKit again; your Fonsos pause for about a minute."
        } else {
            SEE_WHY
        };
        format!("{} still off. {advice}", self.names().0)
    }

    /// The same for an app. It has the commands as buttons, so the texts for it
    /// name what to do and no command.
    pub(super) fn sentence_for_app(&self) -> String {
        let (names, several) = self.names();
        let advice = match (self.restart_helps(), several) {
            (true, false) => {
                "Restart CortexKit to start it again; your Fonsos pause for about a minute."
            }
            (true, true) => {
                "Restart CortexKit to start them again; your Fonsos pause for about a minute."
            }
            (false, _) => "Run the check of CortexKit to see why and what you can do.",
        };
        format!("{names} still off. {advice}")
    }

    /// A program that ends right after its start does so after a restart, too.
    fn restart_helps(&self) -> bool {
        self.0.values().any(|helps| *helps)
    }

    /// The names with their verb, and whether there are several.
    fn names(&self) -> (String, bool) {
        let names: BTreeSet<_> = self.0.keys().map(|module| part_name(module)).collect();
        let mut shown: Vec<_> = names
            .iter()
            .take(MOST_NAMES)
            .map(|&name| name.to_owned())
            .collect();
        match names.len() - shown.len() {
            0 => {}
            1 => shown.push("1 other part".into()),
            more => shown.push(format!("{more} other parts")),
        }
        let last = shown.pop().unwrap_or_default();
        if shown.is_empty() {
            (format!("{last} is"), false)
        } else {
            (format!("{} and {last} are", shown.join(", ")), true)
        }
    }

    pub(super) fn causes(&self) -> impl Iterator<Item = Cause> + '_ {
        use crate::causes::setup as words;
        self.0
            .keys()
            .map(|module| words::for_module(words::PART_NOT_RUNNING, module, part_name(module)))
    }
}

/// How long a part may be on its way before it counts as off.
#[derive(Clone, Copy, Debug)]
pub(super) struct Patience {
    /// For one that ended or doesn't run, and for a service that doesn't answer.
    pub(super) down: Duration,
    /// For one whose new process hasn't registered.
    pub(super) start: Duration,
    /// For one that is told to stop, on top of the time that it has for that.
    pub(super) after_stop: Duration,
    /// For all of them together.
    pub(super) total: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        let patience = Self {
            down: SETTLED,
            start: Duration::from_secs(60),
            after_stop: AFTER_DRAIN,
            total: Duration::from_secs(120),
        };
        #[cfg(feature = "test-support")]
        if let Some(total) = std::env::var("CK_TEST_MODULE_RESTART_WAIT_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
        {
            return Self {
                total: Duration::from_millis(total),
                ..patience
            };
        }
        patience
    }
}

/// What the module list says about a part that ran before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    /// Its old process has this long to end.
    Stopping(Duration),
    Starting,
    /// It was stopped and didn't start again.
    Stopped,
    /// Its program ended by itself.
    Failed,
}

impl Way {
    /// `None` means that there is nothing to tell about the part.
    fn read(row: &Value) -> Option<Self> {
        let modules = std::slice::from_ref(row);
        if row["live"] == true
            // It finishes its work and still takes more.
            || row["accepting_drain"] == true
            // No restart helps before the person has decided about this computer,
            // and `ck` says that elsewhere.
            || crate::machine::Held::in_list(modules).is_some()
        {
            return None;
        }
        let crashed = row["restart_count"].as_u64().is_some_and(|count| count > 0);
        Some(match row["state"].as_str() {
            Some("draining") => Self::Stopping(
                Draining::from_row(row)
                    .map_or(subc_daemon::DEFAULT_DRAIN_TIMEOUT, |old| old.limit()),
            ),
            Some("restarting") if !crashed => Self::Stopping(
                row["drain_timeout_ms"]
                    .as_u64()
                    .map_or(subc_daemon::DEFAULT_DRAIN_TIMEOUT, Duration::from_millis),
            ),
            Some("starting" | "running") if !crashed => Self::Starting,
            Some("stopped" | "disabled") => Self::Stopped,
            _ => Self::Failed,
        })
    }

    fn patience(self, patience: Patience) -> Duration {
        match self {
            Way::Stopping(limit) => limit.saturating_add(patience.after_stop),
            Way::Starting => patience.start,
            Way::Stopped | Way::Failed => patience.down,
        }
    }
}

pub(super) fn time_to_finish_starting(row: &Value, patience: Patience) -> Option<Duration> {
    let way = Way::read(row)?;
    matches!(way, Way::Starting | Way::Stopping(_))
        .then(|| way.patience(patience).min(patience.total))
}

/// Follows the parts that ran before the update until each one runs again or
/// has had its time.
pub(super) struct Watch {
    ran: BTreeSet<String>,
    patience: Patience,
    began: Instant,
    /// How each part that is off gets on, and since when.
    ways: BTreeMap<String, (Way, Instant)>,
    answered: bool,
}

impl Watch {
    pub(super) fn new(ran: BTreeSet<String>, patience: Patience, now: Instant) -> Self {
        Self {
            ran,
            patience,
            began: now,
            ways: BTreeMap::new(),
            answered: false,
        }
    }

    /// Looks at one answer of `ck module list`, or at none. `None` means that
    /// the wait goes on, else the parts that are off are in the answer.
    pub(super) fn look(
        &mut self,
        list: Option<&Value>,
        now: Instant,
    ) -> Option<BTreeMap<String, bool>> {
        let waited = now.duration_since(self.began);
        if let Some(rows) = list.and_then(|list| list["modules"].as_array()) {
            self.answered = true;
            let mut ways = BTreeMap::new();
            for row in rows {
                let Some(module) = row["module_id"]
                    .as_str()
                    .filter(|id| self.ran.contains(*id))
                else {
                    continue;
                };
                if let Some(way) = Way::read(row) {
                    let since = match self.ways.get(module) {
                        Some((before, since)) if *before == way => *since,
                        _ => now,
                    };
                    ways.insert(module.to_owned(), (way, since));
                }
            }
            self.ways = ways;
        } else if !self.answered {
            // Without the service, nothing is known about a single part. What
            // became of the service itself is in the result of the update.
            return (waited >= self.patience.down.min(self.patience.total)).then(BTreeMap::new);
        }
        let on_its_way = |(way, since): &(Way, Instant)| {
            now.duration_since(*since) < way.patience(self.patience)
        };
        let over = waited >= self.patience.total || !self.ways.values().any(on_its_way);
        over.then(|| {
            self.ways
                .iter()
                .map(|(module, (way, _))| (module.clone(), *way != Way::Failed))
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(module: &str, state: &str, live: bool) -> Value {
        json!({"module_id": module, "state": state, "enabled": state != "stopped", "live": live,
            "restart_count": 0, "drain_timeout_ms": 30_000})
    }

    /// The seconds after which the wait ends when the parts go through `states`,
    /// each from the given second on, and the parts that are off then.
    fn wait(ran: &[&str], states: &[(u64, Option<Vec<Value>>)]) -> (u64, Vec<String>) {
        let start = Instant::now();
        let ran = ran.iter().map(|id| (*id).to_owned()).collect();
        let mut watch = Watch::new(ran, Patience::default(), start);
        (0..200)
            .find_map(|second| {
                let (_, rows) = states.iter().rev().find(|(from, _)| *from <= second)?;
                let list = rows.as_ref().map(|rows| json!({"modules": rows}));
                let off = watch.look(list.as_ref(), start + Duration::from_secs(second))?;
                Some((second, off.into_keys().collect()))
            })
            .expect("the wait has a limit")
    }

    #[test]
    fn a_part_that_stays_in_its_stop_is_off_after_its_own_time() {
        for state in ["draining", "restarting"] {
            let rows = vec![row("ckbus", state, false), row("aft", "running", true)];
            assert_eq!(
                wait(&["ckbus", "aft"], &[(0, Some(rows))]),
                (65, vec!["ckbus".into()]),
                "{state}"
            );
        }
        // It ended for good, or the update stopped it and could not start it.
        for state in ["failed", "stopped"] {
            let rows = vec![row("ckbus", state, false)];
            assert_eq!(
                wait(&["ckbus"], &[(0, Some(rows))]),
                (20, vec!["ckbus".into()]),
                "{state}"
            );
        }
        // A person set a very long time for its stop.
        let mut slow = row("ckbus", "draining", false);
        slow["drain_timeout_ms"] = json!(3_600_000);
        assert_eq!(
            wait(&["ckbus"], &[(0, Some(vec![slow]))]),
            (120, vec!["ckbus".into()])
        );
    }

    #[test]
    fn a_slow_part_that_comes_up_within_the_wait_is_not_off() {
        let states = [
            (0, None),
            (5, Some(vec![row("ckbus", "draining", false)])),
            (40, Some(vec![row("ckbus", "running", false)])),
            (90, Some(vec![row("ckbus", "running", true)])),
        ];
        assert_eq!(wait(&["ckbus"], &states), (90, vec![]));
    }

    #[test]
    fn a_part_that_did_not_run_before_is_not_named() {
        let rows = vec![row("ckbus", "stopped", false), row("aft", "running", true)];
        assert_eq!(wait(&["aft"], &[(0, Some(rows))]), (0, vec![]));
    }

    #[test]
    fn a_part_that_still_takes_work_or_waits_for_the_person_is_not_named() {
        let mut busy = row("broca", "draining", false);
        busy["accepting_drain"] = json!(true);
        let mut held = row("aft", "stopped", false);
        held["stopped"] = json!({"code": "copied_computer", "message": "Why."});
        assert_eq!(
            wait(&["aft", "broca"], &[(0, Some(vec![busy, held]))]),
            (0, vec![])
        );
    }

    #[test]
    fn without_the_service_no_part_is_named() {
        assert_eq!(wait(&["ckbus"], &[(0, None)]), (20, vec![]));
    }

    #[test]
    fn the_sentence_names_the_parts_and_says_what_helps() {
        let off = |modules: &[&str], restart_helps: bool| {
            let modules = modules.iter().map(|id| ((*id).to_owned(), restart_helps));
            PartsOff::new(modules.collect()).unwrap()
        };
        assert_eq!(
            off(&["ckbus"], true).sentence(),
            "Message Bus is still off. Run `ck stack restart` to start CortexKit again; your Fonsos pause for about a minute."
        );
        assert_eq!(
            off(&["ckbus"], true).sentence_for_app(),
            "Message Bus is still off. Restart CortexKit to start it again; your Fonsos pause for about a minute."
        );
        assert_eq!(
            off(&["ckbus", "aft"], false).sentence(),
            "Agent Foundational Toolkit and Message Bus are still off. Run ck doctor to see why and what you can do."
        );
        let modules: Vec<_> = super::super::Component::ALL
            .into_iter()
            .filter_map(super::super::Component::module_id)
            .collect();
        for all in [
            off(&modules, true).sentence(),
            off(&modules, true).sentence_for_app(),
        ] {
            assert!(all.contains(" other parts are still off. "), "{all}");
            assert!(all.len() <= 300, "{all}");
        }
    }

    /// Nobody has to end the work of every Fonso for a program that ends again.
    #[test]
    fn a_restart_is_only_advised_where_it_helps() {
        for (state, helps) in [
            ("draining", true),
            ("restarting", true),
            ("starting", true),
            ("stopped", true),
            ("failed", false),
        ] {
            let start = Instant::now();
            let ran = BTreeSet::from(["aft".to_owned()]);
            let mut watch = Watch::new(ran, Patience::default(), start);
            let list = json!({"modules": [row("aft", state, false)]});
            watch.look(Some(&list), start);
            let off = watch.look(Some(&list), start + Duration::from_secs(110));
            assert_eq!(
                off,
                Some(BTreeMap::from([("aft".to_owned(), helps)])),
                "{state}"
            );
        }
    }
}
