use std::{cell::Cell, fs, path::PathBuf};

use cortexkit_test_support::ScratchDir;

use super::*;
use crate::window::journal::{Record, Step};

const HOUR: u64 = DAY_MS / 24;
const START: u64 = 1_700_000_000_000;
const LOW: u64 = 4 << 30;

struct Fixture {
    _scratch: ScratchDir,
    windows: Windows,
}

impl Fixture {
    fn new() -> Self {
        let scratch = ScratchDir::new("update-sweep");
        let windows = Windows::at(&scratch, None).unwrap();
        Self {
            _scratch: scratch,
            windows,
        }
    }

    fn add(&self, seq: u16, finished: Option<u64>, modules: &[&str]) -> String {
        let began = START + u64::from(seq) * 1000;
        let id = id::candidate(began, seq);
        let dir = self.directory(&id);
        fs::create_dir_all(dir.join("saved")).unwrap();
        fs::write(dir.join("saved").join("copy"), b"old contents").unwrap();
        journal::create(&dir, &id, began, None).unwrap();
        if let Some(finished) = finished {
            let mut meta = UpdateMetadata::new(format!("Update {seq}"), None);
            meta.finished_ms = Some(finished);
            meta.modules = modules.iter().map(|s| (*s).into()).collect();
            meta.write(&dir).unwrap();
        }
        id
    }

    fn directory(&self, id: &str) -> PathBuf {
        self.windows.root().join("windows").join(id)
    }

    fn meta(&self, id: &str) -> UpdateMetadata {
        UpdateMetadata::read(&self.directory(id)).unwrap().unwrap()
    }

    fn run(
        &self,
        now: u64,
        free: impl FnMut() -> Option<u64>,
        health: impl FnOnce() -> Roster,
    ) -> SweepReport {
        self.windows.sweep_with(|| now, free, health).unwrap()
    }

    fn assert_open(&self, id: &str) {
        assert_eq!(
            self.windows.snapshot(id).unwrap().state(Owner::liveness),
            State::Open
        );
        assert!(self.directory(id).join("saved").is_dir());
    }

    fn assert_kept(&self, id: &str, reason: &str, now: u64) {
        assert_eq!(
            self.windows.snapshot(id).unwrap().state(Owner::liveness),
            State::Kept
        );
        assert!(!self.directory(id).join("saved").exists());
        let meta = self.meta(id);
        assert_eq!(meta.closed_ms, Some(now));
        assert_eq!(meta.close_reason.as_deref(), Some(reason));
    }
}

fn roster(entries: &[(&str, Health)]) -> Roster {
    entries
        .iter()
        .map(|(name, status)| ((*name).into(), *status))
        .collect()
}

/// An undo that ended before it changed a file leaves the update as it was, and
/// the update then ends like any other.
#[test]
fn an_update_with_an_undo_that_changed_nothing_closes_and_loses_its_copies() {
    let f = Fixture::new();
    let id = f.add(1, Some(START), &[]);
    let mut owner = Owner::current().unwrap();
    owner.start_time += 1;
    Locked::open(f.windows.root(), &id)
        .unwrap()
        .append(Record::RevertStart { owner })
        .unwrap();
    f.run(START + WEEK_MS - 1, || None, Roster::new);
    f.assert_open(&id);
    f.run(START + WEEK_MS, || None, Roster::new);
    let state = f.windows.snapshot(&id).unwrap().state(Owner::liveness);
    assert_eq!(state, State::Abandoned);
    assert!(!f.directory(&id).join("saved").exists());
    assert_eq!(f.meta(&id).close_reason.as_deref(), Some("expired"));
}

#[test]
fn healthy_observations_covering_a_day_close_the_update_and_remove_its_copies() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a", DAEMON]);
    let b = f.add(2, Some(START + HOUR), &["b"]);
    let calls = Cell::new(0);
    let sample = || {
        calls.set(calls.get() + 1);
        roster(&[
            ("a", Health::Healthy),
            ("b", Health::Healthy),
            (DAEMON, Health::Healthy),
        ])
    };
    f.run(START, || Some(LOW_SPACE_BYTES), sample);
    f.run(START + DAY_MS - 1, || Some(LOW_SPACE_BYTES), sample);
    f.assert_open(&a);
    assert_eq!(f.meta(&a).health["a"].sampled_ms, START + DAY_MS - 1);
    assert_eq!(f.meta(&b).health["b"].sampled_ms, START + DAY_MS - 1);
    assert_eq!(calls.get(), 2);

    f.run(START + DAY_MS, || Some(LOW_SPACE_BYTES), sample);
    f.assert_kept(&a, "healthy", START + DAY_MS);
    assert_eq!(f.meta(&a).health[DAEMON].sampled_ms, START + DAY_MS);
    f.assert_open(&b);
    assert_eq!(calls.get(), 3);
}

#[test]
fn unhealthy_latch_survives_recovery_and_seven_days_still_expires_the_update() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a"]);
    f.run(
        START + 2 * HOUR,
        || None,
        || roster(&[("a", Health::Unhealthy)]),
    );
    f.run(
        START + 25 * HOUR,
        || None,
        || roster(&[("a", Health::Healthy)]),
    );
    f.assert_open(&a);
    let meta = f.meta(&a);
    assert_eq!(meta.health["a"].status, Health::Healthy);
    assert_eq!(meta.health["a"].sampled_ms, START + 25 * HOUR);
    assert_eq!(meta.health["a"].first_unhealthy_ms, Some(START + 2 * HOUR));

    f.run(START + WEEK_MS - 1, || None, Roster::new);
    f.assert_open(&a);
    f.run(START + WEEK_MS, || None, Roster::new);
    f.assert_kept(&a, "expired", START + WEEK_MS);
    assert_eq!(
        f.meta(&a).health["a"].first_unhealthy_ms,
        Some(START + 2 * HOUR)
    );
}

#[test]
fn absent_roster_members_and_offline_daemon_are_unknown() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a", "missing", DAEMON]);
    f.run(
        START + DAY_MS,
        || None,
        || roster(&[("a", Health::Healthy), (DAEMON, Health::Healthy)]),
    );
    f.assert_open(&a);
    let meta = f.meta(&a);
    assert_eq!(meta.health["missing"].status, Health::Unknown);
    assert_eq!(meta.health["a"].status, Health::Healthy);
    f.run(START + DAY_MS + 1, || None, Roster::new);
    f.assert_open(&a);
    assert_eq!(f.meta(&a).health[DAEMON].status, Health::Unknown);
    assert_eq!(f.meta(&a).health["a"].status, Health::Unknown);
}

#[test]
fn a_release_with_no_observed_modules_waits_for_expiry() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &[]);
    f.run(START + DAY_MS, || None, || panic!("no supervised changes"));
    f.assert_open(&a);
    f.run(START + WEEK_MS, || None, || panic!("no supervised changes"));
    f.assert_kept(&a, "expired", START + WEEK_MS);
}

#[test]
fn legacy_clock_starts_at_first_sight_and_interrupted_legacy_never_closes() {
    let f = Fixture::new();
    let a = f.add(1, None, &[]);
    let b = f.add(2, None, &[]);
    let mut owner = Owner::current().unwrap();
    owner.start_time += 1;
    Locked::open(f.windows.root(), &b)
        .unwrap()
        .append(Record::Step {
            step: Box::new(Step {
                target: f.windows.root().join("test-binary"),
                action: Action::File {
                    before: None,
                    after: Some("0".repeat(64)),
                    mode: None,
                },
                owner,
                module: None,
                role: None,
                config_generation: None,
            }),
        })
        .unwrap();

    let first = START + 40 * DAY_MS;
    f.run(first, || None, Roster::new);
    f.assert_open(&a);
    assert_eq!(f.meta(&a).finished_ms, Some(first));
    assert!(f.meta(&a).title.starts_with("Restart window from "));
    assert!(f.meta(&a).legacy);
    f.run(first + DAY_MS, || None, Roster::new);
    f.assert_open(&a);

    f.run(first + 2 * WEEK_MS, || Some(LOW), Roster::new);
    f.assert_kept(&a, "expired", first + 2 * WEEK_MS);
    assert_eq!(
        f.windows.snapshot(&b).unwrap().state(Owner::liveness),
        State::Interrupted
    );
    assert!(f.directory(&b).join("saved").is_dir());
    assert!(UpdateMetadata::read(&f.directory(&b)).unwrap().is_none());
}

#[test]
fn leftovers_after_a_kept_record_are_removed_without_sampling() {
    let f = Fixture::new();
    let a = f.add(1, None, &[]);
    Locked::open(f.windows.root(), &a)
        .unwrap()
        .append(Record::Kept)
        .unwrap();
    assert!(f.directory(&a).join("saved").is_dir());
    f.run(
        START,
        || panic!("nothing open"),
        || panic!("nothing to sample"),
    );
    assert!(!f.directory(&a).join("saved").exists());
    assert_eq!(
        f.windows.snapshot(&a).unwrap().state(Owner::liveness),
        State::Kept
    );
}

#[test]
fn a_newer_due_update_waits_for_younger_finish_times_and_first_seen_legacy() {
    let f = Fixture::new();
    let now = START + WEEK_MS;
    let a = f.add(1, Some(now - (DAY_MS - 1)), &["a"]);
    let legacy = f.add(2, None, &[]);
    let c = f.add(3, Some(START), &["c"]);
    f.run(now, || None, Roster::new);
    for id in [&a, &legacy, &c] {
        f.assert_open(id);
    }
    f.run(now + 1, || None, Roster::new);
    for id in [&a, &legacy, &c] {
        f.assert_open(id);
    }
    f.run(now + WEEK_MS - 1, || None, Roster::new);
    f.assert_kept(&a, "expired", now + WEEK_MS - 1);
    f.assert_open(&legacy);
    f.assert_open(&c);
    f.run(now + WEEK_MS, || None, Roster::new);
    f.assert_kept(&legacy, "expired", now + WEEK_MS);
    f.assert_kept(&c, "expired", now + WEEK_MS);
}

#[test]
fn low_space_does_not_reclaim_a_backup_without_confirmed_health() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a"]);
    let b = f.add(2, Some(START), &["b"]);
    let c = f.add(3, Some(START), &["c"]);
    let now = START + DAY_MS + HOUR;
    let report = f.run(now, || Some(LOW), Roster::new);
    assert_eq!(report.low_space_blocked.unwrap().id, a);
    for id in [&a, &b, &c] {
        f.assert_open(id);
    }
}

#[test]
fn newer_healthy_update_cannot_close_an_unhealthy_predecessor() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a"]);
    let b = f.add(2, Some(START), &["b"]);
    let health = || roster(&[("a", Health::Unhealthy), ("b", Health::Healthy)]);
    f.run(START, || None, health);
    f.run(START + DAY_MS, || Some(LOW), health);
    f.assert_open(&a);
    f.assert_open(&b);
}

#[test]
fn unknown_resets_a_module_healthy_window() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a"]);
    let healthy = || roster(&[("a", Health::Healthy)]);
    f.run(START, || None, healthy);
    f.run(START + HOUR, || None, Roster::new);
    f.run(START + DAY_MS, || Some(LOW), healthy);
    f.assert_open(&a);
    f.run(START + 2 * DAY_MS, || None, healthy);
    f.assert_kept(&a, "healthy", START + 2 * DAY_MS);
}

#[test]
fn low_space_cannot_skip_an_ineligible_oldest_update() {
    let now = START + 2 * DAY_MS;
    for (finished, unhealthy) in [
        (Some(START), true),
        (Some(now - DAY_MS + 1), false),
        (None, false),
    ] {
        let f = Fixture::new();
        let a = f.add(1, finished, &["a"]);
        let b = f.add(2, Some(START), &["b"]);
        let c = f.add(3, Some(START), &["c"]);
        if unhealthy {
            f.run(
                START + HOUR,
                || None,
                || roster(&[("a", Health::Unhealthy)]),
            );
        }
        let blocked = f
            .run(now, || Some(LOW), Roster::new)
            .low_space_blocked
            .unwrap();
        assert_eq!(blocked.id, a);
        assert_eq!(blocked.title, f.meta(&a).title);
        assert_eq!(blocked.free_bytes, LOW);
        for id in [&a, &b, &c] {
            f.assert_open(id);
        }
    }
}

#[test]
fn module_health_classification_requires_a_serving_healthy_module() {
    use SupervisorHealthStatus as Status;
    for (enabled, live, state, status, want) in [
        (true, true, "running", Status::Ok, Health::Healthy),
        (true, true, "running", Status::Unknown, Health::Unknown),
        (true, false, "running", Status::Ok, Health::Unknown),
        (true, true, "running", Status::Degraded, Health::Unhealthy),
        (true, true, "running", Status::Failing, Health::Unhealthy),
        (
            true,
            false,
            "unresponsive",
            Status::Unresponsive,
            Health::Unhealthy,
        ),
        (true, false, "failed", Status::Unknown, Health::Unhealthy),
        (true, false, "starting", Status::Unknown, Health::Unknown),
        (false, false, "disabled", Status::Failing, Health::Unknown),
    ] {
        let row = SupervisorEntry::new("a", state, enabled, live, status);
        assert_eq!(module_health(&row), want, "{row:?}");
    }
}
