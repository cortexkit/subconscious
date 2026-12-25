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

/// Power was lost between the store and its anchor, and the keychain refuses at
/// the next start. The service starts all the same, and changes nothing before
/// the anchor has followed.
#[test]
fn config_daemon_boots_from_a_store_whose_anchor_has_to_follow() {
    for (version, restart) in [("2", false), ("2", true)] {
        let rig = Rig::new();
        let mut store = rig.open(true);
        approve(&mut store, CommitKind::Stamp, "1", false);
        if restart {
            approve(&mut store, CommitKind::Approved, version, true);
        }
        rig.key.lock().unwrap().fail = true;
        let last = if restart {
            // The operator asks for the restart into generation 2.
            store.assign_daemon_restart()
        } else {
            let entry = daemon_entry(CommitKind::Approved, version, false);
            store
                .commit_generation(entry, snapshot(1, 1), snapshot(1, 1), 12)
                .map(Some)
        };
        error_code(last, StoreErrorCode::AnchorPending);
        let bytes = rig.bytes();

        let mut restarted = rig.open(true);
        assert!(restarted.status().anchor_pending);
        let expected = if restart { 1 } else { 2 };
        assert_eq!(restarted.select_boot_generation().unwrap(), expected);
        assert_eq!(rig.bytes(), bytes);
        error_code(restarted.delivery_ready(), StoreErrorCode::AnchorPending);

        rig.key.lock().unwrap().fail = false;
        restarted.retry_anchor().unwrap();
        restarted.delivery_ready().unwrap();
        // The restart that had to wait comes with the next start.
        assert_eq!(rig.open(true).select_boot_generation().unwrap(), 2);
    }
}

/// The same for the approval that turns protection on: the keychain holds no
/// anchor yet, or only that protection was turned off. Without this, every module
/// stayed off after a power cut in that moment.
#[test]
fn config_daemon_boots_from_the_first_store_whose_anchor_has_to_follow() {
    for again in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(true);
        let mut first_on = None;
        if again {
            approve(&mut store, CommitKind::Stamp, "1", false);
            first_on = Some(rig.bytes());
            commit(&mut store, CommitKind::Unstamp);
        }
        rig.key.lock().unwrap().fail = true;
        let stamp = daemon_entry(CommitKind::Stamp, "2", false);
        error_code(
            store.commit_generation(stamp, snapshot(1, 1), snapshot(1, 1), 12),
            StoreErrorCode::AnchorPending,
        );
        let bytes = rig.bytes();

        let mut restarted = rig.open(true);
        assert_eq!(restarted.status().state, StoreState::Stamped, "{again}");
        assert!(restarted.status().anchor_pending);
        restarted.select_boot_generation().unwrap();
        assert_eq!(rig.bytes(), bytes);
        error_code(restarted.delivery_ready(), StoreErrorCode::AnchorPending);

        // A changed store isn't the approved one, and an older one doesn't follow.
        let mut changed = bytes.clone();
        let at = changed.iter().position(|byte| *byte == b'2').unwrap();
        changed[at] = b'3';
        rig.replace(&changed);
        assert_ne!(
            rig.open(true).status().state,
            StoreState::Stamped,
            "{again}"
        );
        if let Some(first_on) = first_on {
            rig.replace(&first_on);
            assert_eq!(rig.open(true).status().state, StoreState::Unstamped);
        }

        rig.replace(&bytes);
        rig.key.lock().unwrap().fail = false;
        let mut restarted = rig.open(true);
        restarted.delivery_ready().unwrap();
        assert!(!restarted.status().anchor_pending);
    }
}

/// A store that doesn't follow its anchor is still refused.
#[test]
fn config_daemon_doesnt_boot_from_a_store_that_the_anchor_doesnt_know() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    approve(&mut store, CommitKind::Stamp, "1", false);
    let old = rig.bytes();
    approve(&mut store, CommitKind::Approved, "2", false);
    rig.replace(&old);
    rig.key.lock().unwrap().fail = true;
    let mut restarted = rig.open(true);
    error_code(
        restarted.select_boot_generation(),
        StoreErrorCode::StoreUnverified,
    );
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

/// The daemon's settings of a generation were in force from its approval on. A
/// module that refused its own settings doesn't take them back at a restart.
#[test]
fn config_daemon_boot_keeps_a_generation_in_which_only_a_module_failed() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    approve(&mut store, CommitKind::Stamp, "1", false);
    store.record_delivery(&tuple(), 1, true).unwrap();
    approve(&mut store, CommitKind::Approved, "2", false);
    store.record_delivery(&tuple(), 2, false).unwrap();
    let mut restarted = rig.open(false);
    assert_eq!(restarted.select_boot_generation().unwrap(), 2);
    let body = restarted.body().unwrap();
    assert_eq!(body.restart_candidate(), None);
    let versions = body.user_versions(&tuple().module).unwrap();
    assert_eq!((versions.active, versions.pending), (Some(1), None));
}

/// The approval that turns Settings protection on is the only generation with
/// daemon settings. The releases that are recorded after it have none.
#[test]
fn config_daemon_boots_the_first_generation_after_one_module_failed() {
    use subc_config::GenerationState;
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        let modules: Vec<_> = (0..25)
            .map(|n| Tuple {
                module: format!("module-{n:02}"),
                project: None,
            })
            .collect();
        let mut stamp = daemon_entry(CommitKind::Stamp, "1", false);
        stamp.tuples = modules.iter().cloned().collect();
        for tuple in &modules {
            stamp
                .generation
                .module_states
                .insert(tuple.module.clone(), GenerationState::Pending);
        }
        store
            .commit_generation(stamp, snapshot(1, 1), snapshot(1, 1), 12)
            .unwrap();
        for tuple in &modules[..23] {
            store.record_delivery(tuple, 1, true).unwrap();
        }
        store.record_delivery(&modules[23], 1, false).unwrap();
        for _ in 0..16 {
            let mut release = entry(CommitKind::DeclarationApproval);
            release.generation.approval_channel = subc_config::ApprovalChannel::Release;
            release.tuples.clear();
            store
                .commit_generation(release, snapshot(1, 1), snapshot(1, 1), 12)
                .unwrap();
        }
        assert_eq!(store.assign_daemon_restart().unwrap(), None);
        drop(store);

        let mut restarted = rig.open(sealed);
        assert_eq!(restarted.select_boot_generation().unwrap(), 1);
        assert_eq!(restarted.loaded_status().state, StoreState::Stamped);
        let body = restarted.body().unwrap();
        let states = &body.generations[&1].generation.module_states;
        assert_eq!(states[&modules[23].module], GenerationState::Failed);
        assert_eq!(states[&modules[24].module], GenerationState::Pending);
        // A recorded refusal isn't delivered again; an open delivery goes on.
        let versions = |index: usize| {
            let versions = body.user_versions(&modules[index].module).unwrap();
            (versions.active, versions.pending)
        };
        assert_eq!(versions(0), (Some(1), None));
        assert_eq!(versions(23), (None, None));
        assert_eq!(versions(24), (None, Some(1)));
    }
}

/// A module's refusal must not hide that the restart itself failed.
#[test]
fn config_daemon_restart_that_failed_stays_refused_beside_a_failed_module() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    approve(&mut store, CommitKind::Stamp, "1", false);
    store.record_delivery(&tuple(), 1, false).unwrap();
    approve(&mut store, CommitKind::Approved, "2", true);
    store.record_delivery(&tuple(), 2, false).unwrap();
    assert_eq!(store.assign_daemon_restart().unwrap(), Some(2));
    drop(store);
    assert_eq!(rig.open(false).select_boot_generation().unwrap(), 2);
    // That start ended before it was ready.
    let mut next = rig.open(false);
    assert_eq!(next.select_boot_generation().unwrap(), 1);
    assert_eq!(next.assign_daemon_restart().unwrap(), None);
    assert_eq!(rig.open(false).select_boot_generation().unwrap(), 1);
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

#[cfg(feature = "test-support")]
#[test]
fn config_daemon_restart_on_a_full_disk_boots_the_active_generation_and_warms_up_later() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    approve(&mut store, CommitKind::Stamp, "1", false);
    approve(&mut store, CommitKind::Approved, "2", true);
    store.assign_daemon_restart().unwrap();
    drop(store);
    let mut full = rig.open(false);
    full.set_test_publication_failure(disk::PausePoint::BeforeRename);
    assert_eq!(full.select_boot_generation().unwrap(), 1);
    assert_eq!(full.status().state, StoreState::Stamped);
    drop(full);
    let mut warming = rig.open(false);
    assert_eq!(warming.select_boot_generation().unwrap(), 2);

    // The record of its readiness fails once, too. The poll repeats it, or
    // the next start would take the generation for one that never came up.
    warming.set_test_publication_failure(disk::PausePoint::BeforeRename);
    assert!(warming.record_daemon_ready().is_err());
    warming.poll_integrity();
    warming.clear_test_publication_failure();
    warming.poll_integrity();
    assert_eq!(warming.body().unwrap().daemon.active, 2);
    drop(warming);
    assert_eq!(rig.open(false).select_boot_generation().unwrap(), 2);
}
