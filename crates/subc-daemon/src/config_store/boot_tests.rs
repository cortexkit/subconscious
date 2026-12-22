//! Daemon boot generation selection and the durable restart intent.

use super::*;
use subc_config::{ApplyKind, FieldChange};

/// An approved generation carrying daemon bytes. `restart` adds a field that
/// only takes effect when the daemon restarts.
fn daemon_entry(kind: CommitKind, version: &str, restart: bool) -> HistoryEntry {
    let mut entry = daemon_byte_limit_entry(kind, version, 0);
    entry.tuples = BTreeSet::from([tuple()]);
    if restart {
        entry.generation.changeset.fields.push(FieldChange::new(
            DAEMON_MODULE,
            "port",
            RecordedValue::new(serde_json::json!(1)),
            RecordedValue::new(serde_json::json!(2)),
            ApplyKind::DaemonRestart,
        ));
    }
    entry
}

fn approve(store: &mut ConfigStore, kind: CommitKind, version: &str, restart: bool) -> u64 {
    store
        .commit_generation(
            daemon_entry(kind, version, restart),
            snapshot(1, 1),
            snapshot(1, 1),
            12,
        )
        .unwrap()
}

#[test]
fn config_daemon_boot_skips_newest_generation_awaiting_restart() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    assert_eq!(approve(&mut store, CommitKind::Stamp, "1", false), 1);
    assert_eq!(approve(&mut store, CommitKind::Approved, "2", true), 2);
    // Approved bytes are cumulative: a later module-only approval still
    // carries the port change that waits for a daemon restart.
    assert_eq!(approve(&mut store, CommitKind::Approved, "3", false), 3);
    let mut restarted = rig.open(false);
    assert_eq!(restarted.select_boot_generation().unwrap(), 1);
    assert_eq!(restarted.booted_generation(), Some(1));
    assert_eq!(restarted.body().unwrap().restart_candidate(), Some(3));
}

#[test]
fn config_daemon_boot_takes_a_committed_generation_without_restart_fields() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    approve(&mut store, CommitKind::Stamp, "1", false);
    approve(&mut store, CommitKind::Approved, "2", false);
    assert_eq!(rig.open(false).select_boot_generation().unwrap(), 2);
    assert_eq!(store.body().unwrap().restart_candidate(), None);
}

#[test]
fn config_daemon_boot_never_selects_a_failed_newest_generation() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    approve(&mut store, CommitKind::Stamp, "1", false);
    store.record_delivery(&tuple(), 1, true).unwrap();
    approve(&mut store, CommitKind::Approved, "2", false);
    store.record_delivery(&tuple(), 2, false).unwrap();
    let mut restarted = rig.open(false);
    assert_eq!(restarted.select_boot_generation().unwrap(), 1);
    assert_eq!(restarted.body().unwrap().restart_candidate(), None);
}

#[test]
fn config_daemon_restart_intent_warms_up_once_and_readiness_activates_it() {
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        approve(&mut store, CommitKind::Stamp, "1", false);
        approve(&mut store, CommitKind::Approved, "2", true);
        assert_eq!(store.assign_daemon_restart().unwrap(), Some(2));
        drop(store);
        let mut warming = rig.open(sealed);
        assert_eq!(warming.select_boot_generation().unwrap(), 2);
        assert_eq!(
            warming.body().unwrap().daemon.restart,
            Some(RestartIntent {
                generation: 2,
                attempted: true
            }),
            "the attempt is durable before the generation boots"
        );
        warming.record_daemon_ready().unwrap();
        assert_eq!(
            warming.body().unwrap().daemon,
            DaemonPointers {
                active: 2,
                awaiting_restart: None,
                restart: None
            }
        );
        drop(warming);
        let mut ordinary = rig.open(sealed);
        assert_eq!(ordinary.select_boot_generation().unwrap(), 2);
        assert_eq!(ordinary.assign_daemon_restart().unwrap(), None);
    }
}

/// An upgrade withdraws the announced restart it saw. The generation keeps
/// waiting, and the next announcement names it again.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn config_daemon_restart_withdrawal_keeps_the_generation_waiting() {
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        approve(&mut store, CommitKind::Stamp, "1", false);
        approve(&mut store, CommitKind::Approved, "2", true);
        store.assign_daemon_restart().unwrap();
        let seen = store.body().unwrap().daemon.restart;
        assert!(store.withdraw_daemon_restart(seen).unwrap());
        drop(store);
        let mut upgraded = rig.open(sealed);
        assert_eq!(upgraded.select_boot_generation().unwrap(), 1);
        assert_eq!(upgraded.body().unwrap().daemon.awaiting_restart, Some(2));
        assert_eq!(upgraded.assign_daemon_restart().unwrap(), Some(2));
        drop(upgraded);
        assert_eq!(rig.open(sealed).select_boot_generation().unwrap(), 2);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn config_daemon_restart_withdrawal_leaves_any_other_record() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    approve(&mut store, CommitKind::Stamp, "1", false);
    approve(&mut store, CommitKind::Approved, "2", true);
    store.assign_daemon_restart().unwrap();
    let older = store.body().unwrap().daemon.restart;
    approve(&mut store, CommitKind::Approved, "3", false);
    store.assign_daemon_restart().unwrap();
    let newer = store.body().unwrap().daemon.restart;
    assert_ne!(older, newer);
    for seen in [None, older] {
        assert!(!store.withdraw_daemon_restart(seen).unwrap());
        assert_eq!(store.body().unwrap().daemon.restart, newer);
    }
    // A start already attempted this one, so it isn't an open announcement.
    store.select_boot_generation().unwrap();
    let attempted = store.body().unwrap().daemon.restart;
    assert!(attempted.unwrap().attempted);
    assert!(!store.withdraw_daemon_restart(attempted).unwrap());
    assert_eq!(store.body().unwrap().daemon.restart, attempted);
}

#[test]
fn config_daemon_restart_boot_without_readiness_fails_and_falls_back() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    approve(&mut store, CommitKind::Stamp, "1", false);
    approve(&mut store, CommitKind::Approved, "2", true);
    store.assign_daemon_restart().unwrap();
    drop(store);
    // The warm-up boots and then dies before it records readiness.
    assert_eq!(rig.open(false).select_boot_generation().unwrap(), 2);
    let mut next = rig.open(false);
    assert_eq!(next.select_boot_generation().unwrap(), 1);
    let body = next.body().unwrap();
    assert_eq!(body.daemon.restart, None);
    assert!(body.generations[&2]
        .generation
        .never_redeliver
        .contains(&DAEMON_MODULE.into()));
    assert_eq!(next.assign_daemon_restart().unwrap(), None);
    drop(next);
    assert_eq!(rig.open(false).select_boot_generation().unwrap(), 1);
}

#[test]
fn config_daemon_restart_newer_history_boots_active_without_spending_intent() {
    use serde_json::json;
    use subc_protocol::config::{ConfigLayer, ConfigLayerSnapshot};

    for attempted in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(true);
        for (port, kind) in [(4001, CommitKind::Stamp), (4002, CommitKind::Approved)] {
            let mut entry = daemon_entry(kind, &port.to_string(), kind == CommitKind::Approved);
            entry.delivery.as_mut().unwrap().daemon = Some(ConfigLayerSnapshot::file(
                "subc",
                ConfigLayer::User,
                "/approved/subc.jsonc",
                Some(
                    serde_json::to_vec(&json!({"version": 1, "port": port, "modules": {}}))
                        .unwrap(),
                ),
            ));
            store
                .commit_generation(entry, snapshot(1, 1), snapshot(1, 1), 12)
                .unwrap();
        }
        assert_eq!(store.assign_daemon_restart().unwrap(), Some(2));
        if attempted {
            assert_eq!(store.select_boot_generation().unwrap(), 2);
        }
        drop(store);

        let before = rig.publish_sealed_fixture(|body| {
            body["generations"]["2"]["generation"]["approval_channel"] =
                json!("future_settings_check");
        });
        let mut restarted = rig.open(true);
        assert_eq!(restarted.select_boot_generation().unwrap(), 1);
        restarted.record_daemon_ready().unwrap();
        let selected = restarted.booted_generation().unwrap();
        let body = restarted.body().unwrap();
        assert_eq!(
            body.daemon.restart,
            Some(RestartIntent {
                generation: 2,
                attempted
            })
        );
        let active = body.generations[&selected]
            .delivery
            .as_ref()
            .unwrap()
            .daemon
            .as_ref()
            .unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(active.bytes.as_deref().unwrap()).unwrap();
        assert_eq!(config["port"], json!(4001));
        assert_eq!(rig.bytes(), before);
        assert_eq!(restarted.publication_sequence(), 0);
    }
}

#[test]
fn config_store_present_but_malformed_opens_in_recovery_without_a_sealed_anchor() {
    let rig = Rig::new();
    rig.replace(b"never a store");
    assert_eq!(rig.open(false).status().state, StoreState::StoreUnverified);
    let store = Rig::new();
    let mut stamped = store.open(false);
    approve(&mut stamped, CommitKind::Stamp, "1", false);
    let valid: serde_json::Value = serde_json::from_slice(&store.bytes()).unwrap();
    let mut without_pointers = valid.clone();
    without_pointers["body"]
        .as_object_mut()
        .unwrap()
        .remove("daemon")
        .unwrap();
    let mut revision_zero = valid;
    revision_zero["revision"] = serde_json::json!(0);
    for malformed in [
        serde_json::to_vec(&without_pointers).unwrap(),
        serde_json::to_vec(&revision_zero).unwrap(),
        b"{\"format_version\":1".to_vec(),
    ] {
        store.replace(&malformed);
        let mut reopened = store.open(false);
        assert_eq!(reopened.status().state, StoreState::StoreUnverified);
        error_code(reopened.body(), StoreErrorCode::StoreUnverified);
    }
}
