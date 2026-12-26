//! What a reading of one source builds again, and in how many updates a round
//! of readings is shown.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use super::tests::test_shared;
use super::*;
use crate::model::{LogLevel, LogLine};

const BASE_MS: i64 = 1_700_000_000_000;

fn at(secs: f64) -> Timestamp {
    Timestamp::from_unix_millis(BASE_MS).add_secs(secs)
}

fn from_json<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

fn read_roster(s: &mut State, ids: &[&str]) {
    let roster: Vec<subc_control::SupervisorEntry> = ids
        .iter()
        .map(|id| {
            from_json(json!({
                "module_id": id, "state": "running", "enabled": true, "live": true, "health": "ok"
            }))
        })
        .collect();
    s.record_roster(roster, at(0.0));
}

fn exit(module: &str, secs: f64) -> ProcessEvent {
    ProcessEvent {
        at: at(secs),
        module: module.into(),
        what: "exited".into(),
        kind: ProcessEventKind::Exited,
    }
}

/// A connected service that runs one module, whose log is open.
fn connected() -> State {
    let mut s = State::empty("This computer");
    s.connection = Connection::Up {
        daemon_ver: "1.2.3".into(),
    };
    s.focus = Some("broca".into());
    read_roster(&mut s, &["broca"]);
    s
}

fn read_activity(s: &mut State) {
    let entry = from_json(json!({
        "seq": 1, "at_ms": BASE_MS, "daemon_incarnation": "inc-1",
        "module": "broca", "kind": "broca.run_ended", "summary": "run ended", "details": {},
        "actor": { "principal": { "kind": "direct" }, "agent_id": "a1" }
    }));
    s.record_live_activity(entry, at(1.0));
}

fn read_host(s: &mut State) {
    let facts = HostFacts {
        load: Some([1.0, 2.0, 3.0]),
        ..HostFacts::default()
    };
    s.host.set(facts, at(1.0));
}

#[test]
fn a_reading_changes_the_snapshot_as_building_all_of_it_would() {
    // One change of everything a source reads. Each shows somewhere.
    type Reading = (Source, fn(&mut State));
    let readings: [Reading; 18] = [
        (Source::Roster, |s| read_roster(s, &["broca", "motor"])),
        (Source::Health, |s| {
            let health = json!([{
                "module_id": "broca", "status": "degraded", "consecutive_failures": 0,
                "summary": "Slow today."
            }]);
            s.health.set(from_json(health), at(1.0));
        }),
        (Source::SpawnFeed, |s| {
            let process = LiveProcess {
                pid: 7,
                generation: 1,
                spawned_at: at(1.0),
            };
            s.processes.insert("broca".into(), process);
            s.process_events.push(exit("broca", 1.0));
            s.spawn_feed.set((), at(1.0));
        }),
        (Source::Provenance, |s| {
            let provenance = subc_client_rs::SupervisorProvenanceResponse {
                daemon: from_json(json!({
                    "daemon_build": {},
                    "daemon_observed": {
                        "started_at_ms": BASE_MS,
                        "running_image": { "status": "unavailable", "reason": "not_running" }
                    }
                })),
                modules: Vec::new(),
            };
            s.provenance.set(provenance, at(1.0));
        }),
        (Source::Describe, |s| s.describe.fail(Fault::code("busy"))),
        (Source::Routes, |s| s.routes.set(Vec::new(), at(1.0))),
        (Source::Host, read_host),
        (Source::Log, |s| {
            let line = LogLine {
                at: None,
                level: LogLevel::Info,
                message: "hello".into(),
            };
            s.log.set(("broca".into(), vec![line]), at(1.0));
        }),
        (Source::Usage, |s| s.usage.set(Vec::new(), at(1.0))),
        (Source::Devices, |s| s.devices.fail(Fault::code("busy"))),
        (Source::Activity, read_activity),
        // The name of the Fonso that the activity entry was asked for by.
        (Source::Identity, |s| {
            let identity = map::AgentIdentity {
                id: "a1".into(),
                name: "ARGUS".into(),
                project: String::new(),
                role: None,
                workspace: None,
            };
            s.identities.set(vec![identity], at(1.0));
        }),
        (Source::Residence, |s| {
            let residence = map::AgentResidence {
                activity: "idle".into(),
                activity_at: Some(at(0.0)),
                residence: None,
                project: None,
                doing: None,
                pending_asks: None,
            };
            let residences = HashMap::from([("a1".to_string(), residence)]);
            s.residences.set(residences, at(1.0));
        }),
        (Source::Places, |s| {
            let places = HashMap::from([("a1".to_string(), "Box 2".to_string())]);
            s.places.set(places, at(1.0));
        }),
        (Source::Counts, |s| {
            s.counts.set((Some(1), Some(2)), at(1.0))
        }),
        (Source::Terminals, |s| {
            s.terminals
                .insert("broca".into(), vec![exit("broca", 40.0)]);
        }),
        (Source::PairingWatch, |s| {
            s.record_pairing(crate::pairing::flow::Event::WatchEnded {
                window_id: "w1".into(),
            });
        }),
        (Source::UpgradeCheck, |s| {
            s.upgrade.check = Some(crate::upgrade::Checked {
                at: at(1.0),
                result: Err("not reachable".into()),
            });
        }),
    ];
    for source in Source::ALL {
        assert!(readings.iter().any(|(s, _)| *s == source), "{source:?}");
    }

    let now = at(60.0);
    let mut state = connected();
    let mut shown = assemble(&state, now);
    for (source, read) in readings {
        read(&mut state);
        let before = shown.clone();
        reassemble(&state, &before, source, now)(&mut shown);
        assert_ne!(shown, before, "{source:?} shows nowhere");
        assert_eq!(shown, assemble(&state, now), "{source:?}");
    }
}

#[test]
fn a_reading_builds_no_panel_of_another_source() {
    let shared = test_shared(connected());
    // Marks that the state knows nothing of, so building a panel removes its
    // mark.
    shared.tx.send_modify(|snap| {
        snap.modules.data.clear();
        snap.activity_log.data.newer_unloaded = true;
    });
    let built = || {
        let snap = shared.tx.borrow();
        (
            !snap.modules.data.is_empty(),
            !snap.activity_log.data.newer_unloaded,
        )
    };

    shared.update_from(Source::Host, read_host);
    assert!(shared.tx.borrow().host.loaded);
    assert_eq!(built(), (false, false));

    shared.update_from(Source::Activity, read_activity);
    assert_eq!(built(), (false, true));

    // What no source read can show anywhere.
    shared.update(|_| ());
    assert_eq!(built(), (true, true));
}

#[tokio::test]
async fn a_round_of_retained_exits_is_shown_in_one_update() {
    let ids = ["aft", "broca", "insula", "motor"];
    let mut state = connected();
    read_roster(&mut state, &ids);
    state.spawn_feed.set((), at(0.0));
    state
        .terminals
        .insert("insula".into(), vec![exit("insula", 0.0)]);
    let shared = test_shared(state);

    let shown = RefCell::new(shared.tx.subscribe());
    let updates = Cell::new(0);
    let count_update = || {
        let mut shown = shown.borrow_mut();
        if shown.has_changed().unwrap() {
            drop(shown.borrow_and_update());
            updates.set(updates.get() + 1);
        }
    };
    read_terminals(&shared, ids.map(String::from).to_vec(), |id| {
        count_update();
        async move {
            if id == "insula" {
                return Err("no answer");
            }
            Ok(from_json::<TerminalHistory>(json!({
                "daemon_started_at_ms": 0,
                "entries": [{ "exit_code": 1, "at_ms": BASE_MS, "disposition": "restarting" }]
            })))
        }
    })
    .await;
    count_update();
    assert_eq!(updates.get(), 1);

    // The module that didn't answer keeps the exit it had.
    let snap = shared.tx.borrow();
    let mut exited: Vec<&str> = snap
        .process_events
        .data
        .iter()
        .map(|e| e.module.as_str())
        .collect();
    exited.sort_unstable();
    assert_eq!(exited, ids);
}
