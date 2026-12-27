use std::{fs, path::PathBuf};

use cortexkit_test_support::ScratchDir;

use super::*;
use crate::window::journal::{Record, Step};

const HOUR: u64 = DAY_MS / 24;
const START: u64 = 1_700_000_000_000;
const LOW: u64 = 4 << 30;
/// How often the service looks.
const LOOK: u64 = HOUR / 6;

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
        health: impl FnOnce() -> Option<Roster>,
    ) -> SweepReport {
        self.look(now, now, free, false, health())
    }

    fn look(
        &self,
        now: u64,
        uptime_ms: u64,
        free: impl FnMut() -> Option<u64>,
        unasked: bool,
        roster: Option<Roster>,
    ) -> SweepReport {
        let look = Look {
            boot: Some("this one".into()),
            uptime_ms,
        };
        let seen = Seen {
            look,
            roster,
            unasked,
        };
        self.windows.sweep_with(|| now, free, seen).unwrap()
    }

    /// The looks of the service from `from` until just before `to`.
    fn watch(&self, from: u64, to: u64, health: impl Fn() -> Option<Roster>) {
        for now in (from..to).step_by(LOOK as usize) {
            self.look(now, now, || None, true, health());
        }
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut UpdateMetadata)) {
        let mut meta = self.meta(id);
        change(&mut meta);
        meta.write(&self.directory(id)).unwrap();
    }

    fn healthy_ms(&self, id: &str, module: &str) -> u64 {
        self.meta(id).health[module].healthy_ms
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

fn roster(entries: &[(&str, Health)]) -> Option<Roster> {
    let found = |health| Found {
        health,
        failing: health == Health::Unhealthy,
        ready: None,
    };
    let rows = entries.iter();
    Some(
        rows.map(|(name, at)| ((*name).into(), found(*at)))
            .collect(),
    )
}

/// The person can take minutes to answer the question of an undo.
#[test]
fn what_the_service_sees_while_an_undo_asks_changes_nothing_for_it() {
    let f = Fixture::new();
    let id = f.add(1, Some(START), &["a"]);
    let asked = f.windows.undo_candidates().unwrap().remove(0);
    let not_ready = || {
        let mut sample = roster(&[("a", Health::Healthy)]).unwrap();
        sample.get_mut("a").unwrap().ready = Some(false);
        Some(sample)
    };
    f.watch(START + LOOK, START + 4 * LOOK, not_ready);
    let meta = f.meta(&id);
    assert!(meta.seen_running_ms > 0 && meta.newly_not_ready.contains("a"));
    let now = |f: &Fixture| f.windows.undo_candidates().unwrap().remove(0);
    asked.require_same(Some(&now(&f))).unwrap();
    f.change(&id, |meta| meta.modules.push("b".into()));
    assert!(asked.require_same(Some(&now(&f))).is_err());
}

#[test]
fn newly_not_ready_preserves_undo_past_a_healthy_day_and_a_week() {
    for down_before in [None, Some(Default::default())] {
        let f = Fixture::new();
        let id = f.add(1, Some(START), &["a"]);
        f.change(&id, |meta| meta.down_before = down_before);
        let not_ready = || {
            let mut entry = CatalogEntry::new("a", vec![], vec![]);
            entry.ready = false;
            let mut sample = roster(&[("a", Health::Healthy)]).unwrap();
            sample.get_mut("a").unwrap().ready = catalog_readiness([entry]).get("a").copied();
            Some(sample)
        };
        f.watch(START, START + DAY_MS + LOOK, not_ready);
        f.assert_open(&id);
        assert_eq!(f.healthy_ms(&id, "a"), 0);
        f.run(START + WEEK_MS, || None, not_ready);
        f.assert_open(&id);
        f.run(START + MONTH_MS, || None, not_ready);
        f.assert_kept(&id, EXPIRED, START + MONTH_MS);
    }
}

#[test]
fn already_not_ready_does_not_interrupt_the_healthy_day() {
    let f = Fixture::new();
    let id = f.add(1, Some(START), &["a"]);
    f.change(&id, |meta| {
        meta.not_ready_before.insert("a".into());
        meta.health
            .insert("a".into(), Observation::first(Health::Healthy, START));
        meta.health.get_mut("a").unwrap().healthy_ms = DAY_MS;
    });
    let mut sample = roster(&[("a", Health::Healthy)]).unwrap();
    sample.get_mut("a").unwrap().ready = Some(false);
    f.run(START + DAY_MS, || None, || Some(sample));
    f.assert_kept(&id, HEALTHY, START + DAY_MS);
}

fn degraded(module: &str) -> Option<Roster> {
    let mut roster = roster(&[(module, Health::Unhealthy)]);
    roster.as_mut()?.get_mut(module)?.failing = false;
    roster
}

/// The service doesn't answer.
fn offline() -> Option<Roster> {
    None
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
    f.change(&id, |meta| meta.seen_running_ms = DAY_MS);
    f.run(START + WEEK_MS - 1, || None, offline);
    f.assert_open(&id);
    f.run(START + WEEK_MS, || None, offline);
    let state = f.windows.snapshot(&id).unwrap().state(Owner::liveness);
    assert_eq!(state, State::Abandoned);
    assert!(!f.directory(&id).join("saved").exists());
    assert_eq!(f.meta(&id).close_reason.as_deref(), Some("expired"));
}

#[test]
fn a_day_in_which_every_module_was_seen_healthy_closes_the_update_and_removes_its_copies() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a", DAEMON]);
    let b = f.add(2, Some(START + HOUR), &["b"]);
    let well = |entries: &[&str]| {
        let rows: Vec<_> = entries
            .iter()
            .map(|name| (*name, Health::Healthy))
            .collect();
        roster(&rows)
    };
    f.watch(START, START + HOUR, || well(&["a", DAEMON]));
    f.watch(START + HOUR, START + DAY_MS, || well(&["a", "b", DAEMON]));
    f.assert_open(&a);
    assert_eq!(f.healthy_ms(&a, "a"), DAY_MS - LOOK);

    f.run(START + DAY_MS, || None, || well(&["a", "b", DAEMON]));
    f.assert_kept(&a, "healthy", START + DAY_MS);
    f.assert_open(&b);
    assert_eq!(f.healthy_ms(&b, "b"), DAY_MS - HOUR);
}

/// Two looks at a module that is well prove nothing about the time between them
/// if nobody could see it.
#[test]
fn time_asleep_switched_off_or_only_on_the_clock_does_not_count() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a"]);
    let healthy = || roster(&[("a", Health::Healthy)]);
    let look = |now, uptime| f.look(now, uptime, || None, true, healthy());
    look(START, HOUR);
    // The lid was closed for a day.
    look(START + DAY_MS, HOUR + DAY_MS);
    assert_eq!(f.healthy_ms(&a, "a"), 0);
    // Asleep for a part of the time: no more than the service waits awake.
    let now = HOUR + DAY_MS + GAP_MS;
    look(START + DAY_MS + GAP_MS, now);
    assert_eq!(f.healthy_ms(&a, "a"), LOOK_MS);
    // Somebody sets the clock forward, and back to before the update.
    look(START + 100 * DAY_MS, now + 1);
    look(START - DAY_MS, now + 2);
    assert_eq!(f.healthy_ms(&a, "a"), LOOK_MS + 2);
    // Another start of the computer.
    f.change(&a, |meta| {
        meta.last_look.as_mut().unwrap().boot = Some("the last one".into());
    });
    look(START + DAY_MS, now + 3);
    look(START + DAY_MS, 1);
    assert_eq!(f.healthy_ms(&a, "a"), LOOK_MS + 2);
    f.assert_open(&a);
}

/// At the service's start its modules are still starting, and a busy computer
/// may not answer in time.
#[test]
fn a_look_that_finds_nothing_out_does_not_start_the_day_again() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a"]);
    let healthy = || roster(&[("a", Health::Healthy)]);
    f.watch(START, START + HOUR, healthy);
    let before = f.healthy_ms(&a, "a");
    f.watch(START + HOUR, START + HOUR + 1, || {
        roster(&[("a", Health::Unknown)])
    });
    f.watch(START + HOUR + LOOK, START + HOUR + LOOK + 1, offline);
    assert_eq!(f.healthy_ms(&a, "a"), before);
    f.watch(START + HOUR + 2 * LOOK, START + DAY_MS + 3 * LOOK, healthy);
    f.assert_open(&a);
    let end = START + DAY_MS + 3 * LOOK;
    f.run(end, || None, healthy);
    f.assert_kept(&a, "healthy", end);
}

/// A module is unwell for a while, for example because a sign-in has ended.
#[test]
fn an_unwell_module_only_adds_nothing_and_a_look_that_somebody_asked_for_notes_it() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a"]);
    let unwell = || roster(&[("a", Health::Unhealthy)]);
    let healthy = || roster(&[("a", Health::Healthy)]);
    f.watch(START, START + DAY_MS + HOUR, unwell);
    f.assert_open(&a);
    assert_eq!(f.meta(&a).health["a"].first_unhealthy_ms, None);

    let asked = START + DAY_MS + HOUR;
    f.run(asked, || None, unwell);
    assert_eq!(f.meta(&a).health["a"].first_unhealthy_ms, Some(asked));
    f.watch(asked + LOOK, asked + LOOK + DAY_MS, healthy);
    f.assert_open(&a);
    assert_eq!(f.meta(&a).health["a"].first_unhealthy_ms, Some(asked));

    // It isn't deleted while the module is unwell again.
    f.change(&a, |meta| {
        meta.health.get_mut("a").unwrap().healthy_ms = DAY_MS;
    });
    let end = asked + LOOK + DAY_MS;
    f.run(end, || None, unwell);
    f.assert_open(&a);
    f.run(end + LOOK, || None, healthy);
    f.assert_kept(&a, "healthy", end + LOOK);
}

/// `ck doctor` advises to undo an update only for a module that fails now.
#[test]
fn a_record_says_whether_a_module_fails_or_only_has_a_complaint() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a"]);
    let failing = |roster| {
        f.run(START + HOUR, || None, || roster);
        f.meta(&a).health["a"].failing
    };
    assert!(!failing(degraded("a")));
    let record = fs::read_to_string(f.directory(&a).join("update.json")).unwrap();
    for field in ["failing", "down_before"] {
        assert!(!record.contains(field), "an empty field is left out");
    }
    assert!(failing(roster(&[("a", Health::Unhealthy)])));
    assert!(
        failing(roster(&[("a", Health::Unknown)])),
        "somebody stopped it"
    );
    assert!(failing(offline()));
    assert!(!failing(degraded("a")));
    assert!(failing(roster(&[("a", Health::Unhealthy)])));
    assert!(!failing(roster(&[("a", Health::Healthy)])));
}

#[test]
fn after_a_week_the_copies_of_a_module_that_is_off_go_if_the_service_ran_for_a_day() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a", DAEMON]);
    let off = || roster(&[("a", Health::Unknown), (DAEMON, Health::Healthy)]);
    f.watch(START, START + DAY_MS, off);
    // The computer was off until long after the week.
    let late = START + 2 * WEEK_MS;
    f.run(late, || None, off);
    f.assert_open(&a);
    assert_eq!(f.meta(&a).seen_running_ms, DAY_MS - LOOK);
    f.run(late + LOOK, || None, off);
    f.assert_kept(&a, "expired", late + LOOK);
}

/// The way back may be what helps the person whose part doesn't work since the
/// update. It must not disappear just then, but nothing stays for ever.
#[test]
fn the_copies_stay_for_a_month_while_a_part_that_worked_before_is_not_well() {
    let unwell = || roster(&[("a", Health::Unhealthy)]);
    let silent = || degraded("a");
    let stopped = || roster(&[("a", Health::Unknown)]);
    let healthy = || roster(&[("a", Health::Healthy)]);
    // The part, whether it was down before, and the day on which the copies go.
    type Seen = fn() -> Option<Roster>;
    let cases: [(&str, Seen, Option<&[&str]>, u64); 7] = [
        ("it fails", unwell, Some(&[]), 30),
        ("another one was down", unwell, Some(&["b"]), 30),
        (
            "it has trouble and doesn't say which",
            silent,
            Some(&[]),
            30,
        ),
        ("nobody knows how it was", unwell, None, 30),
        ("it failed before, too", unwell, Some(&["a"]), 7),
        ("it is switched off", stopped, Some(&[]), 7),
        ("it is well again", healthy, Some(&[]), 7),
    ];
    for (case, seen, down_before, day) in cases {
        let f = Fixture::new();
        let a = f.add(1, Some(START), &["a", "off"]);
        f.change(&a, |meta| {
            meta.seen_running_ms = DAY_MS;
            meta.down_before =
                down_before.map(|down| down.iter().map(|name| (*name).into()).collect());
        });
        f.run(START + HOUR, || None, seen);
        // Somebody stops the part because it doesn't work. That heals nothing.
        if case == "it fails" {
            f.run(START + 2 * HOUR, || None, stopped);
        }
        let end = START + day * DAY_MS;
        f.run(end - 1, || None, || seen().filter(|_| case != "it fails"));
        assert!(f.directory(&a).join("saved").is_dir(), "{case}");
        f.run(end, || None, || seen().filter(|_| case != "it fails"));
        f.assert_kept(&a, "expired", end);
    }
}

/// An undo by an earlier `ck` left its copies for good, and one on Windows can
/// leave a file that was open. An undo that was cut off still needs them.
#[test]
fn the_copies_of_an_undone_update_go_but_not_those_of_an_unfinished_undo() {
    let f = Fixture::new();
    let id = f.add(1, Some(START), &["a"]);
    let aside = f.directory(&id).join("aside");
    fs::create_dir(&aside).unwrap();
    let append = |record| {
        let mut locked = Locked::open(f.windows.root(), &id).unwrap();
        locked.append(record).unwrap();
    };
    let mut owner = Owner::current().unwrap();
    owner.start_time += 1;
    for _ in 0..2 {
        let owner = owner.clone();
        append(Record::RevertStart { owner });
    }
    append(Record::Restored {
        targets: Vec::new(),
    });
    f.run(START + 40 * DAY_MS, || None, offline);
    assert!(f.directory(&id).join("saved/copy").is_file());
    append(Record::RevertEnd);
    assert!(f.windows.has_copies().unwrap());
    f.run(START + HOUR, || None, offline);
    assert!(!f.directory(&id).join("saved").exists());
    assert!(aside.is_dir(), "it can be the only copy of newer data");
    assert!(!f.windows.has_copies().unwrap());
}

#[test]
fn absent_roster_members_and_offline_daemon_are_unknown() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a", "missing", DAEMON]);
    let present = || roster(&[("a", Health::Healthy), (DAEMON, Health::Healthy)]);
    f.watch(START, START + 2 * DAY_MS, present);
    f.assert_open(&a);
    let meta = f.meta(&a);
    assert_eq!(meta.health["missing"].status, Health::Unknown);
    assert_eq!(meta.health["a"].status, Health::Healthy);
    // `ck doctor` offers to undo an update after which the service is gone. The
    // service that looks at itself doesn't cause that by answering late.
    let end = START + 2 * DAY_MS;
    f.look(end, end, || None, true, None);
    assert_eq!(f.meta(&a).health[DAEMON].status, Health::Healthy);
    f.run(end + 1, || None, offline);
    f.assert_open(&a);
    assert_eq!(f.meta(&a).health[DAEMON].status, Health::Unknown);
    assert_eq!(f.meta(&a).health["a"].status, Health::Unknown);
}

#[test]
fn a_release_with_no_observed_modules_waits_for_expiry() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &[]);
    f.watch(START, START + 2 * DAY_MS, || roster(&[]));
    f.assert_open(&a);
    f.run(START + WEEK_MS, || None, offline);
    f.assert_kept(&a, "expired", START + WEEK_MS);
}

/// An update that still runs, one that was cut off and one that is being undone
/// keep their copies, however old they are and however well everything runs.
#[test]
fn unfinished_updates_and_updates_that_are_being_undone_keep_their_copies() {
    let f = Fixture::new();
    let running = f.add(1, None, &[]);
    let mut meta = UpdateMetadata::new("Running".into(), Some(Owner::current().unwrap()));
    meta.modules = vec!["a".into()];
    meta.write(&f.directory(&running)).unwrap();
    let undone = Fixture::new();
    let id = undone.add(1, Some(START), &["a"]);
    Locked::open(undone.windows.root(), &id)
        .unwrap()
        .append(Record::RevertStart {
            owner: Owner::current().unwrap(),
        })
        .unwrap();
    for (f, id) in [(&f, &running), (&undone, &id)] {
        f.change(id, |meta| {
            meta.seen_running_ms = WEEK_MS;
            let mut sample = Observation::first(Health::Healthy, START);
            sample.healthy_ms = WEEK_MS;
            meta.health.insert("a".into(), sample);
        });
        f.watch(START + WEEK_MS, START + WEEK_MS + HOUR, || {
            roster(&[("a", Health::Healthy)])
        });
        assert!(f.directory(id).join("saved/copy").is_file());
        assert_eq!(f.meta(id).closed_ms, None);
    }
}

/// Setup, update and undo hold this lock for as long as they change anything.
#[test]
fn a_sweep_beside_another_command_does_nothing_and_does_not_complain() {
    use crate::setup::install_lock::InstallLock;
    let f = Fixture::new();
    let id = f.add(1, Some(START), &[]);
    f.change(&id, |meta| meta.seen_running_ms = DAY_MS);
    let seen = || Seen {
        look: Look {
            boot: None,
            uptime_ms: 1,
        },
        roster: roster(&[]),
        unasked: true,
    };
    let manifest = f.windows.root().join("installer-manifest.json");
    let update = InstallLock::acquire_within(&manifest, "ck upgrade", Duration::ZERO).unwrap();
    let report = f.windows.sweep_if_free(seen()).unwrap();
    assert!(report.deleted.is_empty());
    f.assert_open(&id);
    drop(update);
    let report = f.windows.sweep_if_free(seen()).unwrap();
    let [line] = report.deleted.as_slice() else {
        panic!("{:?}", report.deleted);
    };
    assert!(
        line.contains("Update 1") && line.contains(&id) && line.contains("1 file(s), 12 bytes"),
        "{line}"
    );
    assert!(!f.directory(&id).join("saved").exists());
}

/// Windows doesn't delete a file that somebody has open.
#[cfg(windows)]
#[test]
fn a_copy_that_is_open_goes_the_next_time_and_holds_up_nothing_else() {
    use std::os::windows::fs::OpenOptionsExt;
    let f = Fixture::new();
    let id = f.add(1, Some(START), &[]);
    let saved = f.directory(&id).join("saved");
    fs::create_dir(saved.join("z")).unwrap();
    fs::write(saved.join("z/other"), b"other").unwrap();
    f.change(&id, |meta| meta.seen_running_ms = DAY_MS);
    // Read access for others, but no permission to delete.
    let open = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(saved.join("copy"))
        .unwrap();
    let report = f.run(START + WEEK_MS, || None, offline);
    assert!(report.deleted[0].contains("1 file(s), 5 bytes. 1 file(s) stay"));
    assert!(saved.join("copy").is_file() && !saved.join("z").exists());
    assert_eq!(f.meta(&id).close_reason.as_deref(), Some("expired"));
    assert!(f.windows.has_copies().unwrap());
    let report = f.run(START + WEEK_MS, || None, offline);
    assert!(report.deleted.is_empty());
    drop(open);
    let report = f.run(START + WEEK_MS, || None, offline);
    assert!(report.deleted[0].contains("1 file(s), 12 bytes"));
    f.assert_kept(&id, "expired", START + WEEK_MS);
    assert!(!f.windows.has_copies().unwrap());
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
    f.run(first, || None, offline);
    f.assert_open(&a);
    assert_eq!(f.meta(&a).finished_ms, Some(first));
    assert!(f.meta(&a).title.starts_with("Restart window from "));
    assert!(f.meta(&a).legacy);
    f.run(first + DAY_MS, || None, offline);
    f.assert_open(&a);

    f.change(&a, |meta| meta.seen_running_ms = DAY_MS);
    f.run(first + 2 * WEEK_MS, || Some(LOW), offline);
    f.assert_kept(&a, "expired", first + 2 * WEEK_MS);
    assert_eq!(
        f.windows.snapshot(&b).unwrap().state(Owner::liveness),
        State::Interrupted
    );
    assert!(f.directory(&b).join("saved").is_dir());
    assert!(UpdateMetadata::read(&f.directory(&b)).unwrap().is_none());
}

#[test]
fn leftovers_after_a_kept_record_are_removed() {
    let f = Fixture::new();
    let a = f.add(1, None, &[]);
    Locked::open(f.windows.root(), &a)
        .unwrap()
        .append(Record::Kept)
        .unwrap();
    assert!(f.directory(&a).join("saved").is_dir());
    assert!(f.windows.has_copies().unwrap());
    f.run(START, || panic!("nothing open"), offline);
    assert!(!f.windows.has_copies().unwrap());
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
    f.run(now, || None, offline);
    for id in [&a, &legacy, &c] {
        f.change(id, |meta| meta.seen_running_ms = DAY_MS);
        f.assert_open(id);
    }
    f.run(now + 1, || None, offline);
    for id in [&a, &legacy, &c] {
        f.assert_open(id);
    }
    f.run(now + WEEK_MS - 1, || None, offline);
    f.assert_kept(&a, "expired", now + WEEK_MS - 1);
    f.assert_open(&legacy);
    f.assert_open(&c);
    f.run(now + WEEK_MS, || None, offline);
    f.assert_kept(&legacy, "expired", now + WEEK_MS);
    f.assert_kept(&c, "expired", now + WEEK_MS);
}

#[test]
fn low_space_does_not_reclaim_a_backup_without_confirmed_health() {
    let f = Fixture::new();
    let a = f.add(1, Some(START), &["a"]);
    f.change(&a, |meta| meta.parts.push("core".into()));
    let b = f.add(2, Some(START), &["b"]);
    let c = f.add(3, Some(START), &["c"]);
    let now = START + DAY_MS + HOUR;
    let report = f.run(now, || Some(LOW), offline);
    let blocked = report.low_space_blocked.unwrap();
    assert_eq!(blocked.id, a);
    assert_eq!(blocked.at_ms, START);
    assert_eq!(blocked.parts, ["core"]);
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
    f.watch(START, START + 2 * DAY_MS, health);
    f.run(START + 2 * DAY_MS, || Some(LOW), health);
    f.assert_open(&a);
    f.assert_open(&b);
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
        let blocked = f.run(now, || Some(LOW), offline).low_space_blocked.unwrap();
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
    use Health::{Healthy, Unhealthy, Unknown};
    use SupervisorHealthStatus as Status;
    for (enabled, live, state, status, health, failing) in [
        (true, true, "running", Status::Ok, Healthy, false),
        (true, true, "running", Status::Unknown, Unknown, false),
        (true, false, "running", Status::Ok, Unknown, false),
        (true, true, "running", Status::Degraded, Unhealthy, false),
        (true, true, "running", Status::Failing, Unhealthy, true),
        (
            true,
            false,
            "unresponsive",
            Status::Unresponsive,
            Unhealthy,
            true,
        ),
        (true, false, "failed", Status::Unknown, Unhealthy, true),
        (true, false, "starting", Status::Unknown, Unknown, false),
        (false, false, "disabled", Status::Failing, Unknown, false),
    ] {
        let row = SupervisorEntry::new("a", state, enabled, live, status);
        // Only a module that works and is degraded is well because of what it says.
        for summary in [None, Some(" ")] {
            assert_eq!(
                module_health(&row, summary),
                Found {
                    health,
                    failing,
                    ready: None
                },
                "{row:?}"
            );
        }
        let says = module_health(&row, Some("Sign in to GitHub again."));
        let well = status == Status::Degraded;
        let health = if well { Healthy } else { health };
        assert_eq!(
            says,
            Found {
                health,
                failing,
                ready: None
            },
            "{row:?}"
        );
    }
}
