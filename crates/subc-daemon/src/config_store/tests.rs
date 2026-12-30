use super::*;
use std::collections::BTreeMap;
use std::fs;
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};
use subc_config::{raw_digest, Changeset, Generation, InputVector, RecordedValue};

mod approvers;
#[path = "project_tests.rs"]
mod project_tests;

#[derive(Default)]
pub(super) struct MemoryKey {
    pub key: Option<[u8; 32]>,
    pub(super) load_error: Option<KeychainError>,
    anchor: subc_os::config_keychain::AnchorState,
    fail: bool,
    denied: bool,
    anchor_calls: usize,
}
impl MemoryKey {
    pub(super) fn set_anchor_failure(&mut self, fail: bool) {
        self.fail = fail;
    }
    pub(super) fn anchor_calls(&self) -> usize {
        self.anchor_calls
    }
    pub fn load(&self) -> Result<Option<KeychainState>, StoreError> {
        if let Some(error) = &self.load_error {
            return Err(key_access_error(error));
        }
        if self.denied {
            return Err(key_access_error(&KeychainError::Denied));
        }
        Ok(self.key.map(|key| KeychainState {
            key: StoreKey::new(key),
            anchor: self.anchor,
        }))
    }
    pub fn anchor(&mut self, pair: StoreAnchor, stamped: bool) -> Result<(), StoreError> {
        self.anchor_calls += 1;
        if self.fail {
            return Err(StoreError::new(
                StoreErrorCode::AnchorPending,
                "injected anchor failure",
            ));
        }
        if stamped && self.anchor.current == Some(pair) {
            return Ok(());
        }
        if !stamped && self.anchor.current.is_none() && self.anchor.high_water == pair.revision {
            return Ok(());
        }
        assert!(pair.revision > self.anchor.high_water);
        self.anchor = subc_os::config_keychain::AnchorState {
            current: stamped.then_some(pair),
            high_water: pair.revision,
        };
        Ok(())
    }
}
struct Rig {
    path: PathBuf,
    key: Arc<Mutex<MemoryKey>>,
}
impl Rig {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "subc-config-store-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self {
            path,
            key: Arc::new(Mutex::new(MemoryKey::default())),
        }
    }
    fn open(&self, sealed: bool) -> ConfigStore {
        ConfigStore::load(
            StoreRoot(self.path.clone()),
            if sealed {
                Backend::Memory(self.key.clone())
            } else {
                Backend::Unsupported
            },
        )
    }
    fn bytes(&self) -> Vec<u8> {
        fs::read(self.path.join(STORE_FILE)).unwrap()
    }
    fn replace(&self, bytes: &[u8]) {
        fs::write(self.path.join(STORE_FILE), bytes).unwrap();
    }

    /// Simulate a sealed publication one revision ahead of the keychain anchor.
    fn publish_sealed_fixture(&self, edit: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
        use serde_json::json;

        let previous = self.bytes();
        let mut unsigned: serde_json::Value = serde_json::from_slice(&previous).unwrap();
        unsigned["revision"] = json!(unsigned["revision"].as_u64().unwrap() + 1);
        unsigned["previous_digest"] = json!(hash(&previous));
        unsigned.as_object_mut().unwrap().remove("mac").unwrap();
        edit(&mut unsigned["body"]);

        let mut bytes = serde_json::to_vec(&unsigned).unwrap();
        let envelope: Envelope = serde_json::from_slice(&bytes).unwrap();
        let key = self.key.lock().unwrap().load().unwrap().unwrap().key;
        // Sign the raw bytes: reserializing the envelope would lose unknown channel names.
        let mac = envelope.mac_over_bytes(&key, &bytes);
        assert_eq!(bytes.pop(), Some(b'}'));
        bytes.extend_from_slice(b",\"mac\":");
        bytes.extend(serde_json::to_vec(&mac).unwrap());
        bytes.push(b'}');
        self.replace(&bytes);
        bytes
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
impl ConfigStore {
    /// Adds refusals of `module` up to the limit. The next publication writes
    /// them, so a test needn't publish the store once for each of them.
    pub(crate) fn fill_program_refusals_for_test(
        &mut self,
        module: &str,
        base: &subc_config::Digest,
    ) {
        let refusals = &mut self.envelope.body.program_refusals;
        for index in refusals.len()..PROGRAM_REFUSAL_LIMIT {
            refusals.push(ProgramRefusal {
                module: module.into(),
                approved_base: base.clone(),
                refused_identity: raw_digest(index.to_string().as_bytes()),
            });
        }
    }
}
fn snapshot(a: i32, b: i32) -> Snapshot {
    [
        ("layer-a".into(), RecordedValue::new(serde_json::json!(a))),
        ("layer-b".into(), RecordedValue::new(serde_json::json!(b))),
    ]
    .into()
}
fn tuple() -> Tuple {
    Tuple {
        module: "sample".into(),
        project: None,
    }
}

#[test]
fn config_store_degraded_publish_refuses_both_publication_modes() {
    for fresh in [false, true] {
        let rig = Rig::new();
        let mut sealed = rig.open(true);
        commit(&mut sealed, CommitKind::Stamp);
        commit(&mut sealed, CommitKind::Unstamp);
        let before = rig.bytes();
        drop(sealed);
        rig.key.lock().unwrap().denied = true;
        let mut degraded = rig.open(true);
        assert_eq!(degraded.status().state, StoreState::Unstamped);
        error_code(
            degraded.publish(StoreBody::default(), fresh, 3),
            StoreErrorCode::StoreUnverified,
        );
        assert_eq!(
            rig.bytes(),
            before,
            "degraded publish changed the record (fresh={fresh})"
        );
        assert_eq!(degraded.publication_sequence(), 0);
        rig.key.lock().unwrap().denied = false;
        degraded.check().unwrap();
        let restored = degraded.status();
        assert_eq!(restored.state, StoreState::Unstamped);
        assert_eq!(restored.integrity, IntegrityMode::Sealed);
        assert_eq!(restored.revision, 2);
    }
}

#[test]
fn publication_sequence_survives_repeated_counters_and_anchor_error() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    assert_eq!(store.publication_sequence(), 0);
    store
        .commit_generation(entry(CommitKind::Stamp), snapshot(1, 1), snapshot(1, 1), 1)
        .unwrap();
    assert_eq!(store.publication_sequence(), 1);
    let revision = store.loaded_status().revision;
    rig.replace(b"tampered");
    assert!(store.check().is_err());
    store
        .recovery_exit(entry(CommitKind::Stamp), snapshot(1, 1), 2)
        .unwrap();
    assert_eq!(store.loaded_status().revision, revision);
    assert_eq!(store.loaded_admission_state().1.last_generation, 1);
    assert_eq!(store.publication_sequence(), 2);

    let sealed = Rig::new();
    let mut store = sealed.open(true);
    store
        .commit_generation(entry(CommitKind::Stamp), snapshot(1, 1), snapshot(1, 1), 1)
        .unwrap();
    sealed.key.lock().unwrap().set_anchor_failure(true);
    assert_eq!(
        store
            .commit_generation(
                entry(CommitKind::Approved),
                snapshot(2, 1),
                snapshot(2, 1),
                2
            )
            .unwrap_err()
            .code,
        StoreErrorCode::AnchorPending
    );
    assert_eq!(store.publication_sequence(), 2);
    assert!(store.retry_anchor().is_err());
    assert_eq!(store.publication_sequence(), 2);
    sealed.key.lock().unwrap().set_anchor_failure(false);
    store.retry_anchor().unwrap();
    assert_eq!(
        store.publication_sequence(),
        2,
        "anchor retry is not a new publication"
    );
}

#[cfg(feature = "test-support")]
#[test]
fn publication_sequence_advances_when_renamed_publication_cannot_sync_parent() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    store
        .commit_generation(entry(CommitKind::Stamp), snapshot(1, 1), snapshot(1, 1), 1)
        .unwrap();
    let before = rig.bytes();
    let sequence = store.publication_sequence();
    store.set_test_publication_failure(disk::PausePoint::AfterRenameBeforeSync);
    let error = store
        .commit_generation(
            entry(CommitKind::Approved),
            snapshot(2, 1),
            snapshot(2, 1),
            2,
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("AfterRenameBeforeSync"),
        "{error}"
    );
    assert_ne!(rig.bytes(), before, "the replacement really happened");
    assert_eq!(store.publication_sequence(), sequence + 1);
    assert_eq!(store.loaded_status().state, StoreState::StoreUnverified);
}
fn entry(kind: CommitKind) -> HistoryEntry {
    HistoryEntry {
        delivery: None,
        generation: Generation::new(
            0,
            subc_config::ApprovalChannel::OsPrompt,
            raw_digest(b"approved-plan"),
            InputVector::default(),
            Changeset::new(),
        ),
        kind,
        approval_id: "approval".into(),
        outcome: "pending".into(),
        tuples: BTreeSet::from([tuple()]),
        project_outcomes: BTreeMap::new(),
        configuration: snapshot(1, 1).into(),
    }
}
fn commit(store: &mut ConfigStore, kind: CommitKind) -> u64 {
    store
        .commit_generation(entry(kind), snapshot(1, 1), snapshot(1, 1), 12)
        .unwrap()
}

#[test]
fn config_store_approval_channels_survive_restart_without_becoming_verified() {
    use subc_config::ApprovalChannel;
    for channel in [
        ApprovalChannel::OsPrompt,
        ApprovalChannel::PhoneCard,
        ApprovalChannel::AttestedDesktop,
        ApprovalChannel::UnverifiedDevelopmentDesktop,
    ] {
        let rig = Rig::new();
        let mut store = rig.open(false);
        let mut approved = entry(CommitKind::Stamp);
        approved.generation.approval_channel = channel;
        store
            .commit_generation(approved, snapshot(1, 1), snapshot(1, 1), 12)
            .unwrap();
        drop(store);
        let mut reopened = rig.open(false);
        assert_eq!(
            reopened.body().unwrap().generations[&1]
                .generation
                .approval_channel,
            channel
        );
    }
}

#[test]
fn config_store_seals_optional_presence_marker() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    let mut approval = entry(CommitKind::Approved);
    approval.generation.approval_channel = subc_config::ApprovalChannel::AttestedDesktop;
    approval.generation.presence_skipped = Some("tightening_only".into());
    store
        .commit_generation(approval, snapshot(2, 1), snapshot(2, 1), 13)
        .unwrap();
    drop(store);

    let mut reopened = rig.open(true);
    let history = &reopened.body().unwrap().generations;
    assert_eq!(history[&1].generation.presence_skipped, None);
    let generation = &history[&2].generation;
    assert_eq!(
        generation.approval_channel,
        subc_config::ApprovalChannel::AttestedDesktop
    );
    assert_eq!(
        generation.presence_skipped.as_deref(),
        Some("tightening_only")
    );
    drop(reopened);

    let mut tampered = String::from_utf8(rig.bytes()).unwrap();
    let member = "\"presence_skipped\":\"tightening_only\",";
    let marker = tampered.find(member).unwrap();
    tampered.replace_range(marker..marker + member.len(), "");
    rig.replace(tampered.as_bytes());
    assert_eq!(rig.open(true).status().state, StoreState::StoreUnverified);
}

#[test]
fn config_store_approval_floor_is_published_with_first_no_check_commit() {
    use serde_json::{json, Value};

    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        commit(&mut store, CommitKind::Stamp);
        commit(&mut store, CommitKind::Approved);
        let disk_body = || serde_json::from_slice::<Value>(&rig.bytes()).unwrap()["body"].clone();
        assert!(disk_body().get("min_daemon_version").is_none());

        let mut approval = entry(CommitKind::Approved);
        approval.generation.approval_channel = ApprovalChannel::NoCheckBySetting;
        approval.generation.presence_skipped = Some("settings_no_prompt".into());
        let sequence = store.publication_sequence();
        let generation = store
            .commit_generation(approval.clone(), snapshot(2, 1), snapshot(2, 1), 13)
            .unwrap();
        assert_eq!(store.publication_sequence(), sequence + 1);
        let body = disk_body();
        let id = generation.to_string();
        assert_eq!(body["min_daemon_version"], json!("0.59.0"));
        assert_eq!(
            body["generations"][id.as_str()]["generation"]["approval_channel"],
            json!("no_check_by_setting")
        );
        drop(store);

        let mut store = rig.open(sealed);
        assert_eq!(
            store.body().unwrap().min_daemon_version.as_deref(),
            Some("0.59.0")
        );
        commit(&mut store, CommitKind::Approved);
        assert_eq!(disk_body()["min_daemon_version"], json!("0.59.0"));

        if sealed {
            drop(store);
            rig.publish_sealed_fixture(|body| body["min_daemon_version"] = json!("0.61.0"));
            store = rig.open(true);
        }
        store
            .commit_generation(approval, snapshot(3, 1), snapshot(3, 1), 14)
            .unwrap();
        let expected = if sealed { "0.61.0" } else { "0.59.0" };
        assert_eq!(disk_body()["min_daemon_version"], json!(expected));

        store.enter_recovery("Testing history reset with a loaded version floor");
        assert_eq!(
            store
                .recovery_exit(entry(CommitKind::Stamp), snapshot(3, 1), 15)
                .unwrap(),
            1
        );
        assert_eq!(disk_body()["min_daemon_version"], json!(expected));
    }
}

#[test]
fn config_store_approval_rejects_unrecognized_channel_on_new_commits() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    let before = rig.bytes();

    let mut approval = entry(CommitKind::Approved);
    approval.generation.approval_channel = ApprovalChannel::Unrecognized;
    error_code(
        store.commit_generation(approval.clone(), snapshot(1, 1), snapshot(1, 1), 13),
        StoreErrorCode::InvalidState,
    );
    store.enter_recovery("Testing an invalid recovery approval");
    approval.kind = CommitKind::Stamp;
    error_code(
        store.recovery_exit(approval, snapshot(1, 1), 13),
        StoreErrorCode::InvalidState,
    );
    assert_eq!(rig.bytes(), before);
    assert_eq!(store.publication_sequence(), 1);
}

#[test]
fn config_store_approval_newer_history_refuses_all_publications() {
    use serde_json::json;

    for pruned in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(true);
        commit(&mut store, CommitKind::Stamp);
        let pending = commit(&mut store, CommitKind::Approved);
        if pruned {
            let mut body = store.body().unwrap().clone();
            assert!(body.prune_oldest(13));
            assert!(body.pruned.contains_key(&1));
            store.publish(body, false, 13).unwrap();
        }
        drop(store);

        let before = rig.publish_sealed_fixture(|body| {
            let record = if pruned {
                &mut body["pruned"]["1"]
            } else {
                &mut body["generations"]["1"]["generation"]
            };
            assert_eq!(record["approval_channel"], json!("os_prompt"));
            record["approval_channel"] = json!("future_settings_check");
        });
        let mut store = rig.open(true);
        assert_eq!(store.status().state, StoreState::Stamped);
        let body = store.body().unwrap();
        let channel = if pruned {
            body.pruned[&1].approval_channel
        } else {
            body.generations[&1].generation.approval_channel
        };
        assert_eq!(channel, ApprovalChannel::Unrecognized);
        assert_eq!(
            serde_json::to_value(channel).unwrap(),
            json!("unrecognized")
        );

        let newer_history = |error: StoreError| {
            assert_eq!(error.code, StoreErrorCode::InvalidState);
            assert_eq!(
                error.detail,
                "the settings history was written by a newer CortexKit service"
            );
        };
        newer_history(store.ensure_history_writable().unwrap_err());
        assert!(!store.observe(snapshot(1, 1)).unwrap());
        newer_history(store.observe(snapshot(2, 1)).unwrap_err());
        newer_history(store.record_delivery(&tuple(), pending, true).unwrap_err());
        newer_history(
            store
                .commit_generation(
                    entry(CommitKind::Approved),
                    snapshot(2, 1),
                    snapshot(2, 1),
                    14,
                )
                .unwrap_err(),
        );
        let mut without_history = store.body().unwrap().clone();
        without_history.generations.clear();
        without_history.pruned.clear();
        newer_history(store.publish(without_history, true, 14).unwrap_err());

        assert_eq!(rig.bytes(), before);
        assert_eq!(store.publication_sequence(), 0);
        assert_eq!(store.status().state, StoreState::Stamped);
    }
}

fn error_code<T: std::fmt::Debug>(result: Result<T, StoreError>, code: StoreErrorCode) {
    assert_eq!(result.unwrap_err().code, code);
}

#[test]
fn config_store_digest_commit_revisions_delivery_and_restart() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    store.observe(snapshot(2, 1)).unwrap();
    assert!(!rig.path.join(STORE_FILE).exists());
    assert_eq!(commit(&mut store, CommitKind::Stamp), 1);
    let first = store.status();
    assert_eq!(first.revision, 1);
    assert_eq!(first.base_revision, 1);
    assert!(store.body().unwrap().proposal.is_none());
    store.observe(snapshot(2, 1)).unwrap();
    assert_eq!(store.status().revision, 2);
    assert_eq!(store.status().base_revision, 1);
    store.record_delivery(&tuple(), 1, true).unwrap();
    assert_eq!(store.status().revision, 3);
    assert_eq!(store.status().base_revision, 1);
    let next = commit(&mut store, CommitKind::Approved);
    let mut resumed = rig.open(false);
    assert_eq!(resumed.body().unwrap().versions[0].1.pending, Some(next));
    resumed.record_delivery(&tuple(), next, false).unwrap();
    let mut restarted = rig.open(false);
    assert_eq!(restarted.body().unwrap().versions[0].1.active, Some(1));
    assert_eq!(restarted.body().unwrap().versions[0].1.pending, None);
    assert!(restarted.body().unwrap().generations[&next]
        .generation
        .never_redeliver
        .contains(&"sample".into()));
    let before = restarted.status().revision;
    restarted.record_delivery(&tuple(), 1, false).unwrap();
    assert_eq!(restarted.status().revision, before);
}

#[test]
fn config_store_sealed_crash_catchup_mac_binds_body_and_replay_refused() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    let anchored = rig.bytes();
    rig.key.lock().unwrap().fail = true;
    error_code(
        store.commit_generation(
            entry(CommitKind::Approved),
            snapshot(2, 1),
            snapshot(2, 1),
            2,
        ),
        StoreErrorCode::AnchorPending,
    );
    let unanchored = rig.bytes();
    rig.key.lock().unwrap().fail = false;
    let mut restarted = rig.open(true);
    assert_eq!(restarted.status().state, StoreState::Stamped);
    assert_eq!(rig.key.lock().unwrap().anchor.high_water, 2);
    rig.replace(&anchored);
    assert_eq!(rig.open(true).status().state, StoreState::StoreUnverified);
    // Recreate the anchor+1 window and change a body byte without its MAC.
    rig.key.lock().unwrap().anchor = subc_os::config_keychain::AnchorState {
        current: Some(StoreAnchor {
            revision: 1,
            sha256: hash(&anchored),
        }),
        high_water: 1,
    };
    let mut tampered: Envelope = serde_json::from_slice(&unanchored).unwrap();
    tampered.body.last_generation = 44;
    rig.replace(&serde_json::to_vec(&tampered).unwrap());
    assert_eq!(rig.open(true).status().state, StoreState::StoreUnverified);
}

#[test]
fn config_store_unreported_alternate_branch_cannot_replay_after_reported_commit() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    let anchored = rig.bytes();
    rig.key.lock().unwrap().fail = true;
    error_code(
        store.commit_generation(
            entry(CommitKind::Approved),
            snapshot(2, 1),
            snapshot(2, 1),
            2,
        ),
        StoreErrorCode::AnchorPending,
    );
    let alternate = rig.bytes();
    rig.replace(&anchored);
    rig.key.lock().unwrap().fail = false;
    let mut restarted = rig.open(true);
    restarted
        .commit_generation(
            entry(CommitKind::Approved),
            snapshot(3, 1),
            snapshot(3, 1),
            2,
        )
        .unwrap();
    rig.replace(&alternate);
    assert_eq!(rig.open(true).status().state, StoreState::StoreUnverified);
}

#[test]
fn config_store_anchor_pending_blocks_writes_and_ack_but_restores_failure_in_memory() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    store.record_delivery(&tuple(), 1, true).unwrap();
    rig.key.lock().unwrap().fail = true;
    error_code(
        store.commit_generation(
            entry(CommitKind::Approved),
            snapshot(2, 1),
            snapshot(2, 1),
            2,
        ),
        StoreErrorCode::AnchorPending,
    );
    let bytes = rig.bytes();
    error_code(store.delivery_ready(), StoreErrorCode::AnchorPending);
    error_code(store.observe(snapshot(3, 1)), StoreErrorCode::AnchorPending);
    error_code(
        store.record_delivery(&tuple(), 2, true),
        StoreErrorCode::AnchorPending,
    );
    assert_eq!(store.body().unwrap().versions[0].1.pending, Some(2));
    error_code(
        store.record_delivery(&tuple(), 2, false),
        StoreErrorCode::AnchorPending,
    );
    assert_eq!(store.body().unwrap().versions[0].1.active, Some(1));
    assert_eq!(store.body().unwrap().versions[0].1.pending, None);
    assert_eq!(rig.bytes(), bytes);
    assert!(store.status().anchor_pending);
    rig.key.lock().unwrap().fail = false;
    store.retry_anchor().unwrap();
    store.delivery_ready().unwrap();
    let mut restarted = rig.open(true);
    assert_eq!(restarted.body().unwrap().versions[0].1.pending, None);
    assert!(restarted.body().unwrap().generations[&2]
        .generation
        .never_redeliver
        .contains(&"sample".into()));
    // The failure is a separate anchored write, beyond the generation commit.
    assert_eq!(rig.key.lock().unwrap().anchor.high_water, 4);
}

fn ack_publication_pending() -> (Rig, ConfigStore) {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    store.record_delivery(&tuple(), 1, true).unwrap();
    commit(&mut store, CommitKind::Approved);
    rig.key.lock().unwrap().fail = true;
    error_code(
        store.record_delivery(&tuple(), 2, true),
        StoreErrorCode::AnchorPending,
    );
    assert!(store.status().anchor_pending);
    (rig, store)
}

#[test]
fn config_store_ack_publication_anchor_failure_keeps_previous_active_until_retry() {
    let (rig, mut store) = ack_publication_pending();
    let versions = &store.body().unwrap().versions[0].1;
    assert_eq!(
        versions.active,
        Some(1),
        "an unanchored ACK must not activate generation 2"
    );
    assert_eq!(versions.recovery, None);
    assert_eq!(versions.pending, Some(2));
    rig.key.lock().unwrap().fail = false;
    store.retry_anchor().unwrap();
    let versions = &store.body().unwrap().versions[0].1;
    assert_eq!(
        (versions.active, versions.recovery, versions.pending),
        (Some(2), Some(1), None)
    );
    assert!(!store.status().anchor_pending);
    let mut restarted = rig.open(true);
    assert_eq!(restarted.body().unwrap().versions[0].1.active, Some(2));
}

#[test]
fn config_store_ack_publication_anchor_failure_nack_overrides_the_unanchored_ack() {
    let (rig, mut store) = ack_publication_pending();
    error_code(
        store.record_delivery(&tuple(), 2, false),
        StoreErrorCode::AnchorPending,
    );
    let body = store.body().unwrap();
    let versions = &body.versions[0].1;
    assert_eq!(
        (versions.active, versions.recovery, versions.pending),
        (Some(1), None, None)
    );
    assert_eq!(
        body.generations[&2].generation.never_redeliver,
        vec!["sample"]
    );
    rig.key.lock().unwrap().fail = false;
    store.retry_anchor().unwrap();
    let mut restarted = rig.open(true);
    let body = restarted.body().unwrap();
    assert_eq!(body.versions[0].1.active, Some(1));
    assert_eq!(body.versions[0].1.pending, None);
    assert_eq!(
        body.generations[&2].generation.never_redeliver,
        vec!["sample"]
    );
}

#[test]
fn config_store_ack_publication_anchor_failure_other_module_nack_does_not_undo_ack() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    let other = Tuple {
        module: "another".into(),
        project: None,
    };
    let mut first = entry(CommitKind::Stamp);
    first.tuples.insert(other.clone());
    store
        .commit_generation(first, snapshot(1, 1), snapshot(1, 1), 1)
        .unwrap();
    store.record_delivery(&tuple(), 1, true).unwrap();
    store.record_delivery(&other, 1, true).unwrap();
    let mut second = entry(CommitKind::Approved);
    second.tuples.insert(other.clone());
    store
        .commit_generation(second, snapshot(2, 1), snapshot(2, 1), 2)
        .unwrap();
    rig.key.lock().unwrap().fail = true;
    error_code(
        store.record_delivery(&tuple(), 2, true),
        StoreErrorCode::AnchorPending,
    );
    error_code(
        store.record_delivery(&other, 2, false),
        StoreErrorCode::AnchorPending,
    );
    assert_eq!(
        store
            .body()
            .unwrap()
            .versions
            .iter()
            .find(|(key, _)| key == &tuple())
            .unwrap()
            .1
            .active,
        Some(1)
    );
    rig.key.lock().unwrap().fail = false;
    store.retry_anchor().unwrap();
    let mut restarted = rig.open(true);
    let body = restarted.body().unwrap();
    let acked = &body
        .versions
        .iter()
        .find(|(key, _)| key == &tuple())
        .unwrap()
        .1;
    let nacked = &body
        .versions
        .iter()
        .find(|(key, _)| key == &other)
        .unwrap()
        .1;
    assert_eq!(
        (acked.active, acked.recovery, acked.pending),
        (Some(2), Some(1), None)
    );
    assert_eq!(
        (nacked.active, nacked.recovery, nacked.pending),
        (Some(1), None, None)
    );
    assert_eq!(
        body.generations[&2].generation.never_redeliver,
        vec!["another"]
    );
}

#[test]
fn config_store_tamper_check_after_delivery_write_every_mode() {
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        commit(&mut store, CommitKind::Stamp);
        store.record_delivery(&tuple(), 1, true).unwrap();
        rig.replace(b"changed");
        error_code(store.body(), StoreErrorCode::StoreTampered);
        assert_eq!(store.status().state, StoreState::StoreUnverified);
        assert_eq!(
            store
                .take_activities()
                .iter()
                .filter(|a| a.event == "config.tamper")
                .count(),
            1
        );
    }
}

#[test]
fn config_store_start_format_corruption_missing_key_denial_and_modes() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    commit(&mut store, CommitKind::Stamp);
    let mut value: serde_json::Value = serde_json::from_slice(&rig.bytes()).unwrap();
    value["format_version"] = serde_json::json!(STORE_FORMAT_VERSION + 1);
    rig.replace(&serde_json::to_vec(&value).unwrap());
    assert_eq!(rig.open(false).status().state, StoreState::StoreUnverified);
    rig.replace(b"truncated");
    let mut corrupted = rig.open(false);
    assert_eq!(corrupted.status().state, StoreState::StoreUnverified);
    assert_eq!(corrupted.take_activities()[0].event, "config.tamper");
    fs::remove_file(rig.path.join(STORE_FILE)).unwrap();
    assert_eq!(rig.open(false).status().state, StoreState::Unstamped);
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    assert_eq!(rig.open(false).status().state, StoreState::StoreUnverified);
    rig.key.lock().unwrap().denied = true;
    let mut denied = rig.open(true);
    assert_eq!(denied.status().state, StoreState::StoreUnverified);
    let before = rig.bytes();
    error_code(
        denied.recovery_exit(entry(CommitKind::Unstamp), snapshot(1, 1), 1),
        StoreErrorCode::StoreUnverified,
    );
    assert_eq!(before, rig.bytes());
    rig.key.lock().unwrap().denied = false;
    fs::remove_file(rig.path.join(STORE_FILE)).unwrap();
    assert_eq!(rig.open(true).status().state, StoreState::StoreMissing);
}

#[test]
fn config_store_unstamp_restamp_high_water_and_generation_continuity() {
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        commit(&mut store, CommitKind::Stamp);
        let stamped = rig.bytes();
        commit(&mut store, CommitKind::Unstamp);
        let mut restarted = rig.open(sealed);
        assert_eq!(restarted.status().state, StoreState::Unstamped);
        assert_eq!(commit(&mut restarted, CommitKind::Stamp), 3);
        assert_eq!(restarted.status().revision, 3);
        if sealed {
            commit(&mut restarted, CommitKind::Unstamp);
            rig.replace(&stamped);
            let mut replayed = rig.open(true);
            assert_eq!(replayed.status().state, StoreState::Unstamped);
            commit(&mut replayed, CommitKind::Stamp);
            assert_eq!(replayed.status().revision, 5);
        }
    }
}

#[test]
fn config_store_recovery_uses_anchor_high_water_not_rejected_counter() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    let mut tampered: Envelope = serde_json::from_slice(&rig.bytes()).unwrap();
    tampered.revision = u64::MAX;
    rig.replace(&serde_json::to_vec(&tampered).unwrap());
    let mut recovery = rig.open(true);
    assert_eq!(recovery.status().state, StoreState::StoreUnverified);
    recovery
        .recovery_exit(entry(CommitKind::Stamp), snapshot(9, 9), 9)
        .unwrap();
    assert_eq!(recovery.status().revision, 2);
    assert_eq!(recovery.body().unwrap().generations.len(), 1);
    // A deleted key is recreated with a fresh secret at revision 1.
    rig.key.lock().unwrap().key = None;
    rig.key.lock().unwrap().anchor = Default::default();
    let mut missing_key = rig.open(true);
    assert_eq!(missing_key.status().state, StoreState::StoreUnverified);
    missing_key
        .recovery_exit(entry(CommitKind::Unstamp), snapshot(1, 1), 3)
        .unwrap();
    assert_eq!(missing_key.status().revision, 1);
    assert_eq!(rig.key.lock().unwrap().anchor.high_water, 1);
    assert!(rig.key.lock().unwrap().anchor.current.is_none());
}

#[test]
fn config_store_digest_recovery_counter_rules_and_exhaustion() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    commit(&mut store, CommitKind::Stamp);
    let mut bad: Envelope = serde_json::from_slice(&rig.bytes()).unwrap();
    bad.format_version += 1;
    bad.revision = 41;
    rig.replace(&serde_json::to_vec(&bad).unwrap());
    let mut recovery = rig.open(false);
    recovery
        .recovery_exit(entry(CommitKind::Stamp), snapshot(1, 1), 1)
        .unwrap();
    assert_eq!(recovery.status().revision, 42);
    bad.revision = u64::MAX;
    rig.replace(&serde_json::to_vec(&bad).unwrap());
    let mut recovery = rig.open(false);
    recovery
        .recovery_exit(entry(CommitKind::Stamp), snapshot(1, 1), 1)
        .unwrap();
    assert_eq!(recovery.status().revision, 1);
}

#[test]
fn config_store_proposal_identity_dedup_rebase_and_base_revision() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    commit(&mut store, CommitKind::Stamp);
    assert!(store.observe(snapshot(2, 3)).unwrap());
    let proposal = store.body().unwrap().proposal.clone().unwrap();
    let revision = store.status().revision;
    assert!(!store.observe(snapshot(2, 3)).unwrap());
    assert_eq!(store.status().revision, revision);
    assert_eq!(store.body().unwrap().proposal.as_ref().unwrap(), &proposal);
    store.take_activities();
    store
        .commit_generation(
            entry(CommitKind::Approved),
            snapshot(2, 1),
            snapshot(2, 3),
            1,
        )
        .unwrap();
    let rebased = store.body().unwrap().proposal.clone().unwrap();
    assert_eq!(rebased.diff.len(), 1);
    assert!(rebased.diff.contains_key("layer-b"));
    assert_eq!(rebased.base_revision, store.status().revision);
    assert_eq!(store.take_activities().len(), 1);
    store.record_delivery(&tuple(), 2, true).unwrap();
    assert_eq!(store.status().base_revision, rebased.base_revision);
    store
        .commit_generation(
            entry(CommitKind::Approved),
            snapshot(2, 3),
            snapshot(2, 3),
            1,
        )
        .unwrap();
    assert!(store.body().unwrap().proposal.is_none());
}

#[test]
fn config_store_history_bounds_protected_versions_pruned_audit_and_rollback() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    commit(&mut store, CommitKind::Stamp);
    store.record_delivery(&tuple(), 1, true).unwrap();
    commit(&mut store, CommitKind::Approved);
    store.record_delivery(&tuple(), 2, true).unwrap();
    for _ in 0..30 {
        commit(&mut store, CommitKind::Approved);
    }
    let body = store.body().unwrap();
    assert_eq!(body.generations.len(), RECENT_HISTORY_LIMIT + 3);
    assert!(body.generations.contains_key(&1)); // recovery
    assert!(body.generations.contains_key(&2)); // active
    assert!(body.generations.contains_key(&32)); // pending
    assert_eq!(body.pruned[&3].generation, 3);
    assert_eq!(body.pruned[&3].pruned_at_ms, 12);
    error_code(
        store.rollback_configuration(3),
        StoreErrorCode::GenerationPruned,
    );
    assert_eq!(*store.rollback_configuration(1).unwrap(), snapshot(1, 1));
    let mut restarted = rig.open(false);
    assert!(restarted.body().unwrap().pruned.contains_key(&3));
    assert_eq!(commit(&mut restarted, CommitKind::Rollback), 33);
    assert_eq!(commit(&mut restarted, CommitKind::Development), 34);
    assert_eq!(restarted.body().unwrap().versions[0].1.active, Some(2));
}

#[test]
fn config_store_atomic_owner_only_and_failed_staging_keeps_previous() {
    let rig = Rig::new();
    let path = rig.path.join(STORE_FILE);
    disk::publish(&path, b"previous", |_| Ok(())).unwrap();
    assert!(
        disk::publish(&path, b"next", |p| if p == disk::PausePoint::BeforeRename {
            Err(io::Error::other("killed before rename"))
        } else {
            Ok(())
        })
        .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), b"previous");
    disk::publish(&path, b"next", |_| Ok(())).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"next");
    assert_eq!(fs::read_dir(&rig.path).unwrap().count(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&rig.path).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

fn byte_limit_entry(kind: CommitKind) -> HistoryEntry {
    let mut entry = entry(kind);
    let mut padded = (*entry.configuration).clone();
    padded.insert(
        "history-padding".into(),
        RecordedValue::new(serde_json::json!("p".repeat(4096))),
    );
    entry.configuration = padded.into();
    entry
}

fn daemon_byte_limit_entry(kind: CommitKind, version: &str, padding: usize) -> HistoryEntry {
    use subc_protocol::config::{ConfigLayer, ConfigLayerSnapshot};
    let mut entry = entry(kind);
    entry.tuples.clear();
    entry.generation.development = kind == CommitKind::Development;
    entry.generation.input_vector = InputVector::new(BTreeMap::from([(
        "subc.jsonc".into(),
        subc_config::InputState::Present {
            digest: raw_digest(format!("bound-file-{version}").as_bytes()),
        },
    )]));
    let bytes = format!(
        "// config version {version}\n{{\"version\":1,\"modules\":{{}}}}\n{}",
        " ".repeat(padding)
    )
    .into_bytes();
    entry.delivery = Some(
        DeliverySnapshotData {
            daemon: Some(ConfigLayerSnapshot::file(
                "subc",
                ConfigLayer::User,
                "/approved/subc.jsonc",
                Some(bytes),
            )),
            ..Default::default()
        }
        .into(),
    );
    entry
}

#[test]
fn config_store_byte_limit_prunes_recent_history_before_publish_and_stays_readable() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    store
        .commit_generation(
            byte_limit_entry(CommitKind::Stamp),
            snapshot(1, 1),
            snapshot(1, 1),
            10,
        )
        .unwrap();
    store.record_delivery(&tuple(), 1, true).unwrap();
    store
        .commit_generation(
            byte_limit_entry(CommitKind::Approved),
            snapshot(1, 1),
            snapshot(1, 1),
            11,
        )
        .unwrap();
    store.record_delivery(&tuple(), 2, true).unwrap();
    store
        .commit_generation(
            byte_limit_entry(CommitKind::Approved),
            snapshot(1, 1),
            snapshot(1, 1),
            12,
        )
        .unwrap();
    let limit = rig.bytes().len() + 512;
    store.byte_limit = limit;
    let id = store
        .commit_generation(
            byte_limit_entry(CommitKind::Approved),
            snapshot(1, 1),
            snapshot(1, 1),
            42,
        )
        .unwrap();
    assert_eq!(id, 4);
    assert!(
        rig.bytes().len() <= limit,
        "publication exceeded its configured limit"
    );
    let body = store.body().unwrap();
    assert_eq!(
        body.generations.keys().copied().collect::<Vec<_>>(),
        vec![1, 2, 4]
    );
    assert_eq!(body.pruned[&3].plan_digest, raw_digest(b"approved-plan"));
    assert_eq!(body.pruned[&3].approval_id, "approval");
    assert_eq!(body.pruned[&3].pruned_at_ms, 42);
    let mut restarted = rig.open(false);
    let reopened = restarted.body().unwrap();
    assert_eq!(reopened.versions[0].1.active, Some(2));
    assert_eq!(reopened.versions[0].1.recovery, Some(1));
    assert_eq!(reopened.versions[0].1.pending, Some(4));
    assert!(reopened.pruned.contains_key(&3));
}

#[test]
fn config_store_byte_limit_refuses_unprunable_candidate_without_changing_bytes_or_anchor() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    store.record_delivery(&tuple(), 1, true).unwrap();
    let before = rig.bytes();
    let anchor = rig.key.lock().unwrap().anchor;
    let body_before = serde_json::to_value(store.body().unwrap()).unwrap();
    store.byte_limit = before.len() + 512;
    let error = store
        .commit_generation(
            byte_limit_entry(CommitKind::Approved),
            snapshot(2, 1),
            snapshot(2, 1),
            45,
        )
        .unwrap_err();
    assert_eq!(error.code, StoreErrorCode::StoreTooLarge);
    assert!(error.detail.contains("STORE_BYTE_LIMIT"));
    assert!(error.detail.contains(&store.byte_limit.to_string()));
    assert_eq!(
        crate::config_gate::GateError::from(error).code,
        "store_too_large"
    );
    assert_eq!(rig.bytes(), before);
    assert_eq!(rig.key.lock().unwrap().anchor, anchor);
    assert_eq!(
        serde_json::to_value(store.body().unwrap()).unwrap(),
        body_before
    );
    store.delivery_ready().unwrap();
    assert_eq!(rig.open(true).body().unwrap().last_generation, 1);
}

#[test]
fn config_store_byte_limit_first_daemon_stamp_cannot_prune_its_own_snapshot() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    store.byte_limit = 1024;
    let entry = daemon_byte_limit_entry(CommitKind::Stamp, "A", 4096);
    let raw = entry
        .delivery
        .as_ref()
        .unwrap()
        .daemon
        .as_ref()
        .unwrap()
        .bytes
        .clone();
    error_code(
        store.commit_generation(entry.clone(), snapshot(1, 1), snapshot(1, 1), 1),
        StoreErrorCode::StoreTooLarge,
    );
    assert!(!store.path().exists());
    assert!(store.body().unwrap().generations.is_empty());
    store.byte_limit = STORE_BYTE_LIMIT;
    store
        .commit_generation(entry, snapshot(1, 1), snapshot(1, 1), 2)
        .unwrap();
    let mut restarted = rig.open(false);
    let body = restarted.body().unwrap();
    assert_eq!(
        body.generations[&1]
            .delivery
            .as_ref()
            .unwrap()
            .daemon
            .as_ref()
            .unwrap()
            .bytes,
        raw
    );
    assert!(body.pruned.is_empty());
}

#[test]
fn config_store_byte_limit_second_daemon_change_keeps_active_and_recovery() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    store
        .commit_generation(
            daemon_byte_limit_entry(CommitKind::Stamp, "A", 4096),
            snapshot(1, 1),
            snapshot(1, 1),
            1,
        )
        .unwrap();
    store
        .commit_generation(
            byte_limit_entry(CommitKind::Development),
            snapshot(1, 1),
            snapshot(1, 1),
            2,
        )
        .unwrap();
    let limit = rig.bytes().len() + 4096;
    store.byte_limit = limit;
    store
        .commit_generation(
            daemon_byte_limit_entry(CommitKind::Approved, "B", 4096),
            snapshot(2, 1),
            snapshot(2, 1),
            3,
        )
        .unwrap();
    assert!(rig.bytes().len() <= limit);
    let body = store.body().unwrap();
    assert_eq!(
        body.generations.keys().copied().collect::<Vec<_>>(),
        vec![1, 3]
    );
    assert!(body.pruned.contains_key(&2));
    assert_eq!(body.protected_generations(), BTreeSet::from([1, 3]));
    assert_eq!(
        rig.open(false).body().unwrap().protected_generations(),
        BTreeSet::from([1, 3])
    );
}

#[test]
fn config_store_byte_limit_groups_daemon_versions_across_rollbacks_and_module_only_carriers() {
    let mut body = StoreBody::default();
    for (id, version, module_only) in [
        (1, "A", false),
        (2, "B", false),
        (3, "B", true),
        (4, "A", false),
        (5, "A", true),
    ] {
        let mut entry = daemon_byte_limit_entry(
            if id == 1 {
                CommitKind::Stamp
            } else {
                CommitKind::Approved
            },
            version,
            0,
        );
        entry.generation.id = id;
        if module_only {
            entry.tuples.insert(tuple());
        }
        body.generations.insert(id, entry.into());
    }
    for id in 6..36 {
        let mut entry = daemon_byte_limit_entry(CommitKind::Development, "C", 0);
        entry.generation.id = id;
        body.generations.insert(id, entry.into());
    }
    assert_eq!(body.protected_generations(), BTreeSet::from([3, 5]));
    body.prune(50);
    assert!(body.generations.contains_key(&3));
    assert!(body.generations.contains_key(&5));
    assert!(!body.generations.contains_key(&4));
    while body.prune_oldest(60) {}
    assert_eq!(
        body.generations.keys().copied().collect::<Vec<_>>(),
        vec![3, 5]
    );
    assert_eq!(body.pruned[&1].generation, 1);
    assert_eq!(body.pruned[&2].generation, 2);
    assert_eq!(body.pruned[&4].generation, 4);
}

#[test]
fn config_store_sealed_failure_replay_and_start_anchor_retry() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    let pending = rig.bytes();
    store.record_delivery(&tuple(), 1, false).unwrap();
    let failed = rig.bytes();
    rig.replace(&pending);
    assert_eq!(rig.open(true).status().state, StoreState::StoreUnverified);
    rig.replace(&failed);
    let mut store = rig.open(true);
    assert!(!store.resume_delivery(&tuple(), 1).unwrap());
    rig.key.lock().unwrap().fail = true;
    error_code(
        store.commit_generation(
            entry(CommitKind::Approved),
            snapshot(2, 1),
            snapshot(2, 1),
            1,
        ),
        StoreErrorCode::AnchorPending,
    );
    let mut restarted = rig.open(true);
    assert_eq!(restarted.status().state, StoreState::Stamped);
    assert!(restarted.status().anchor_pending);
    error_code(restarted.delivery_ready(), StoreErrorCode::AnchorPending);
    rig.key.lock().unwrap().fail = false;
    restarted.retry_anchor().unwrap();
    let before = restarted.status();
    assert!(restarted.resume_delivery(&tuple(), 2).unwrap());
    assert_eq!(restarted.status().revision, before.revision + 1);
    assert_eq!(restarted.status().base_revision, before.base_revision);
}

#[test]
fn config_store_fresh_digest_stamp_resets_exhausted_revision() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    commit(&mut store, CommitKind::Stamp);
    commit(&mut store, CommitKind::Unstamp);
    let mut envelope: Envelope = serde_json::from_slice(&rig.bytes()).unwrap();
    envelope.revision = u64::MAX;
    rig.replace(&serde_json::to_vec(&envelope).unwrap());
    let mut restarted = rig.open(false);
    assert_eq!(commit(&mut restarted, CommitKind::Stamp), 3);
    assert_eq!(restarted.status().revision, 1);
}

#[test]
fn only_a_trace_of_protection_says_that_somebody_turned_it_off() {
    let keys = subc_protocol::approver::TakeOverRequest::new("ab".repeat(32), vec![]);
    let keys = serde_json::to_vec(&keys).unwrap();
    for sealed in [false, true] {
        // A new computer keeps its approval keys here before protection goes on.
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        store.take_over_approvers(&keys, 1).unwrap();
        for mut store in [store, rig.open(sealed)] {
            assert_eq!(store.status().state, StoreState::Unstamped);
            assert!(!store.was_turned_off(), "sealed: {sealed}");
        }

        let mut store = rig.open(sealed);
        commit(&mut store, CommitKind::Stamp);
        commit(&mut store, CommitKind::Unstamp);
        assert!(store.was_turned_off() && rig.open(sealed).was_turned_off());
    }
    // The key store still knows about a file that is gone, also after the
    // approval keys have made a new one.
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    commit(&mut store, CommitKind::Unstamp);
    fs::remove_file(rig.path.join(STORE_FILE)).unwrap();
    let mut store = rig.open(true);
    assert!(store.was_turned_off());
    store.take_over_approvers(&keys, 1).unwrap();
    assert!(store.was_turned_off() && rig.open(true).was_turned_off());
}

#[test]
fn config_store_unstamped_retained_edits_deletion_and_stamped_bit_are_not_authority() {
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        commit(&mut store, CommitKind::Stamp);
        commit(&mut store, CommitKind::Unstamp);
        let mut retained: Envelope = serde_json::from_slice(&rig.bytes()).unwrap();
        retained.body.stamped = true;
        retained.body.approved = snapshot(666, 666).into();
        rig.replace(&serde_json::to_vec(&retained).unwrap());
        assert_eq!(store.status().state, StoreState::Unstamped);
        assert_eq!(*store.body().unwrap().approved, snapshot(1, 1));
        rig.replace(b"arbitrary edit");
        assert_eq!(store.status().state, StoreState::Unstamped);
        fs::remove_file(rig.path.join(STORE_FILE)).unwrap();
        assert_eq!(store.status().state, StoreState::Unstamped);
        assert!(store
            .take_activities()
            .iter()
            .all(|a| a.event != "config.tamper"));
        store
            .commit_generation(entry(CommitKind::Stamp), snapshot(8, 9), snapshot(8, 9), 1)
            .unwrap();
        assert_eq!(*store.body().unwrap().approved, snapshot(8, 9));
        assert_eq!(store.status().revision, if sealed { 3 } else { 1 });
        rig.replace(b"same edit while stamped");
        error_code(store.check(), StoreErrorCode::StoreTampered);
    }
}

#[test]
fn config_store_sealed_rechecks_external_anchor_on_every_use() {
    for unstamp in [false, true] {
        for change in ["item removed", "item damaged", "another anchor"] {
            let rig = Rig::new();
            let mut store = rig.open(true);
            commit(&mut store, CommitKind::Stamp);
            if unstamp {
                commit(&mut store, CommitKind::Unstamp);
            }
            {
                let mut key = rig.key.lock().unwrap();
                match change {
                    "item removed" => key.key = None,
                    "item damaged" => key.load_error = Some(KeychainError::InvalidData),
                    _ => key.anchor.high_water += 1,
                }
                if change == "another anchor" {
                    if let Some(current) = &mut key.anchor.current {
                        current.revision += 1;
                    }
                }
            }
            error_code(store.body(), StoreErrorCode::StoreUnverified);
            assert_eq!(
                store.status().state,
                StoreState::StoreUnverified,
                "{change}"
            );
            assert_eq!(tamper_reports(&mut store), 1, "{change}");
        }
    }
}

fn tamper_reports(store: &mut ConfigStore) -> usize {
    store
        .take_activities()
        .iter()
        .filter(|activity| activity.event == "config.tamper")
        .count()
}

#[test]
fn config_store_a_keychain_error_refuses_each_use_and_is_not_remembered() {
    for unstamp in [false, true] {
        for error in [
            KeychainError::Denied,
            KeychainError::Unavailable,
            KeychainError::OsStatus(-25291),
        ] {
            let rig = Rig::new();
            let mut store = rig.open(true);
            commit(&mut store, CommitKind::Stamp);
            if unstamp {
                commit(&mut store, CommitKind::Unstamp);
            }
            let state = store.loaded_status().state;
            rig.key.lock().unwrap().load_error = Some(error);
            for _ in 0..3 {
                error_code(store.body(), StoreErrorCode::Io);
                error_code(store.delivery_ready(), StoreErrorCode::Io);
                assert!(store.check_for_manifest_probe().is_err());
            }
            assert_eq!(store.loaded_status().state, state);
            rig.key.lock().unwrap().load_error = None;
            assert_eq!(store.body().unwrap().approved, snapshot(1, 1).into());
            assert_eq!(tamper_reports(&mut store), 0);
        }
    }
}

/// Where the store's folder was, there is a file, so the system reports an
/// error for the store file and doesn't say that it's absent.
#[cfg(unix)]
fn with_unreadable_store<T>(rig: &Rig, use_store: impl FnOnce() -> T) -> T {
    let aside = rig.path.with_extension("aside");
    fs::rename(&rig.path, &aside).unwrap();
    fs::write(&rig.path, b"").unwrap();
    let result = use_store();
    fs::remove_file(&rig.path).unwrap();
    fs::rename(&aside, &rig.path).unwrap();
    result
}

#[cfg(unix)]
#[test]
fn config_store_a_failed_read_refuses_one_use_and_changed_bytes_stay_tampering() {
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        commit(&mut store, CommitKind::Stamp);
        with_unreadable_store(&rig, || {
            for _ in 0..3 {
                error_code(store.body(), StoreErrorCode::Io);
                error_code(
                    store.commit_generation(
                        entry(CommitKind::Approved),
                        snapshot(2, 2),
                        snapshot(2, 2),
                        1,
                    ),
                    StoreErrorCode::Io,
                );
            }
        });
        assert_eq!(store.body().unwrap().approved, snapshot(1, 1).into());
        assert_eq!(tamper_reports(&mut store), 0);
        with_unreadable_store(&rig, || {
            error_code(store.check(), StoreErrorCode::Io);
        });
        rig.replace(b"changed while it could not be read");
        error_code(store.check(), StoreErrorCode::StoreTampered);
        assert_eq!(store.loaded_status().state, StoreState::StoreUnverified);
        assert_eq!(tamper_reports(&mut store), 1);
    }
}

#[cfg(unix)]
#[test]
fn config_store_a_file_with_other_permissions_or_a_link_is_not_a_failed_read() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new();
    let path = rig.path.join(STORE_FILE);
    let mut store = rig.open(false);
    commit(&mut store, CommitKind::Stamp);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        disk::read(&path),
        Err(disk::ReadError::Refused(_))
    ));
    error_code(store.check(), StoreErrorCode::StoreTampered);
    let link = rig.path.join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(matches!(
        disk::read(&link),
        Err(disk::ReadError::Refused(_))
    ));
}

#[cfg(unix)]
#[test]
fn config_store_without_key_access_a_failed_read_keeps_the_unstamped_run() {
    let rig = Rig::new();
    rig.key.lock().unwrap().denied = true;
    let mut store = rig.open(true);
    with_unreadable_store(&rig, || {
        error_code(store.check(), StoreErrorCode::Io);
    });
    store.check().unwrap();
    let status = store.loaded_status();
    assert_eq!(status.state, StoreState::Unstamped);
    assert!(status
        .warnings
        .iter()
        .any(|warning| warning.contains("Denied")));
}

#[cfg(feature = "test-support")]
#[test]
fn config_store_a_write_that_fails_before_the_rename_fails_only_that_commit() {
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        commit(&mut store, CommitKind::Stamp);
        let (before, sequence) = (rig.bytes(), store.publication_sequence());
        store.set_test_publication_failure(disk::PausePoint::BeforeRename);
        let next = |store: &mut ConfigStore| {
            store.commit_generation(
                entry(CommitKind::Approved),
                snapshot(2, 1),
                snapshot(2, 1),
                2,
            )
        };
        let error = next(&mut store).unwrap_err();
        assert_eq!(error.code, StoreErrorCode::Io);
        assert!(error.detail.contains("BeforeRename"), "{error}");
        assert_eq!(rig.bytes(), before);
        assert_eq!(store.publication_sequence(), sequence);
        assert_eq!(store.body().unwrap().approved, snapshot(1, 1).into());
        store.clear_test_publication_failure();
        assert_eq!(next(&mut store).unwrap(), 2);
        assert_eq!(store.body().unwrap().approved, snapshot(2, 1).into());
        assert_eq!(tamper_reports(&mut store), 0);
        assert_eq!(rig.open(sealed).status().state, StoreState::Stamped);
    }
}

#[cfg(feature = "test-support")]
#[test]
fn config_store_a_first_stamp_that_fails_before_the_rename_can_be_repeated() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    commit(&mut store, CommitKind::Stamp);
    commit(&mut store, CommitKind::Unstamp);
    // The next stamp seals the store, because a keychain is there now.
    let mut store = rig.open(true);
    store.set_test_publication_failure(disk::PausePoint::BeforeRename);
    error_code(
        store.commit_generation(entry(CommitKind::Stamp), snapshot(1, 1), snapshot(1, 1), 3),
        StoreErrorCode::Io,
    );
    store.check().unwrap();
    let status = store.loaded_status();
    assert_eq!(
        (status.state, status.integrity),
        (StoreState::Unstamped, IntegrityMode::DigestOnly)
    );
    store.clear_test_publication_failure();
    commit(&mut store, CommitKind::Stamp);
    let status = store.status();
    assert_eq!(
        (status.state, status.integrity),
        (StoreState::Stamped, IntegrityMode::Sealed)
    );

    rig.replace(b"tampered");
    assert!(store.check().is_err());
    store.set_test_publication_failure(disk::PausePoint::BeforeRename);
    error_code(
        store.recovery_exit(entry(CommitKind::Stamp), snapshot(1, 1), 4),
        StoreErrorCode::Io,
    );
    assert_eq!(store.loaded_status().state, StoreState::StoreUnverified);
    store.clear_test_publication_failure();
    store
        .recovery_exit(entry(CommitKind::Stamp), snapshot(1, 1), 4)
        .unwrap();
    assert_eq!(store.status().state, StoreState::Stamped);
}

#[test]
fn config_store_unstamp_anchor_pending_keeps_gate_until_clear_commits() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    rig.key.lock().unwrap().fail = true;
    error_code(
        store.commit_generation(
            entry(CommitKind::Unstamp),
            snapshot(1, 1),
            snapshot(1, 1),
            1,
        ),
        StoreErrorCode::AnchorPending,
    );
    assert_eq!(store.status().state, StoreState::Stamped);
    let mut restarted = rig.open(true);
    assert_eq!(restarted.status().state, StoreState::Stamped);
    rig.key.lock().unwrap().fail = false;
    restarted.retry_anchor().unwrap();
    assert_eq!(restarted.status().state, StoreState::Unstamped);
}

#[test]
fn config_store_unanchored_mac_covers_unknown_fields_and_exact_body_bytes() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    rig.key.lock().unwrap().fail = true;
    error_code(
        store.commit_generation(
            entry(CommitKind::Approved),
            snapshot(2, 1),
            snapshot(2, 1),
            1,
        ),
        StoreErrorCode::AnchorPending,
    );
    let original = String::from_utf8(rig.bytes()).unwrap();
    rig.key.lock().unwrap().fail = false;
    for replacement in ["\"body\":{\"unknown\":true,", "\"body\":{ "] {
        let edited = original.replacen("\"body\":{", replacement, 1);
        assert_ne!(edited, original);
        rig.replace(edited.as_bytes());
        assert_eq!(rig.open(true).status().state, StoreState::StoreUnverified);
    }
    rig.replace(original.as_bytes());
    assert_eq!(rig.open(true).status().state, StoreState::Stamped);
}

#[test]
fn config_admission_durable_program_refusal_is_inside_the_authenticated_store() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    let identity = raw_digest(b"refused-image");
    store
        .record_program_refusal(
            "sample",
            raw_digest(b"approved-image"),
            identity.clone(),
            &std::collections::BTreeSet::from(["sample".to_owned()]),
        )
        .unwrap();
    let original = String::from_utf8(rig.bytes()).unwrap();
    let old = serde_json::to_string(&identity).unwrap();
    let forged = serde_json::to_string(&raw_digest(b"forged-refusal")).unwrap();
    assert_eq!(original.matches(&old).count(), 1);
    rig.replace(original.replacen(&old, &forged, 1).as_bytes());
    assert_eq!(
        store.check().unwrap_err().code,
        StoreErrorCode::StoreTampered
    );
    drop(store);
    assert_eq!(rig.open(true).status().state, StoreState::StoreUnverified);
    rig.replace(original.as_bytes());
    assert_eq!(rig.open(true).status().state, StoreState::Stamped);
}

#[test]
fn config_admission_refusal_limit_evicts_only_unheld_module_records() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    let held = std::collections::BTreeSet::from(["held".to_owned()]);
    let base = raw_digest(b"approved-image");
    store
        .record_program_refusal("retired", base.clone(), raw_digest(b"old"), &held)
        .unwrap();
    store.fill_program_refusals_for_test("held", &base);
    store
        .record_program_refusal("held", base, raw_digest(b"the one too many"), &held)
        .unwrap();
    let records = &store.body().unwrap().program_refusals;
    assert_eq!(records.len(), PROGRAM_REFUSAL_LIMIT);
    assert!(records.iter().all(|record| record.module == "held"));
    assert_eq!(records[0].refused_identity, raw_digest(b"1"));
}

#[test]
fn registration_declaration_loaded_status_matches_checked_status_without_io() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    store.check().unwrap();
    let expected = store.status();
    let events = Arc::new(Mutex::new(Vec::new()));
    store.observe_io_threads(events.clone());
    let observed = store.loaded_status();
    assert_eq!(observed.state, StoreState::Stamped);
    assert_eq!(observed.revision, 1);
    assert_eq!(format!("{observed:?}"), format!("{expected:?}"));
    assert!(
        events.lock().unwrap().is_empty(),
        "loaded metadata must not hash disk or load keychain state"
    );
    store.check().unwrap();
    let recorded = events.lock().unwrap();
    assert!(recorded
        .iter()
        .any(|(operation, _)| *operation == "keychain_load"));
    assert!(recorded
        .iter()
        .any(|(operation, _)| *operation == "store_hash"));
}

#[path = "boot_tests.rs"]
mod boot;

#[test]
fn config_store_fleet_generations_never_push_the_person_s_history_out() {
    let mut body = StoreBody::default();
    // Five of the person's own generations for a module, then thirty fleet
    // generations for the same module.
    for id in 1..=35 {
        let mut entry = daemon_byte_limit_entry(CommitKind::Approved, "A", 0);
        entry.generation.id = id;
        entry.tuples.insert(tuple());
        if id > 5 {
            entry.generation.approval_channel = subc_config::ApprovalChannel::FleetRecord;
        }
        body.generations.insert(id, entry.into());
    }
    body.prune(50);
    for id in 1..=5 {
        assert!(body.generations.contains_key(&id), "person generation {id}");
    }
    // The fleet keeps its own recent allowance, newest first.
    let fleet_kept = (6..=35)
        .filter(|id| body.generations.contains_key(id))
        .count();
    assert!(
        fleet_kept >= RECENT_HISTORY_LIMIT,
        "{fleet_kept} fleet generations kept"
    );
    for id in 6..=10 {
        assert!(!body.generations.contains_key(&id), "fleet generation {id}");
    }
}

#[test]
fn config_store_fleet_share_counts_and_drops_pruned_fleet_summaries() {
    let mut body = StoreBody::default();
    let summary = |id: u64, channel| PrunedGeneration {
        generation: id,
        approval_channel: channel,
        plan_digest: subc_config::raw_digest(b"plan"),
        approval_id: "a".repeat(200),
        outcome: "approved".into(),
        pruned_at_ms: 0,
    };
    for id in 1..=50 {
        body.pruned
            .insert(id, summary(id, subc_config::ApprovalChannel::FleetRecord));
    }
    body.pruned
        .insert(51, summary(51, subc_config::ApprovalChannel::OsPrompt));
    super::FLEET_STORE_BYTES_FOR_TEST.with(|limit| limit.set(Some(4096)));
    let fitted = super::fleet::fit_fleet_share(&mut body, 0);
    super::FLEET_STORE_BYTES_FOR_TEST.with(|limit| limit.set(None));
    fitted.unwrap();
    let fleet_bytes: usize = body
        .pruned
        .values()
        .filter(|pruned| pruned.approval_channel == subc_config::ApprovalChannel::FleetRecord)
        .map(|pruned| serde_json::to_vec(pruned).unwrap().len())
        .sum();
    assert!(
        fleet_bytes <= 4096,
        "{fleet_bytes} bytes of fleet summaries"
    );
    // The oldest go first; the person's own summaries stay.
    assert!(!body.pruned.contains_key(&1));
    assert!(body.pruned.contains_key(&50));
    assert!(body.pruned.contains_key(&51));
}

/// A page says since when settings approval is on or off, and how a person
/// confirmed that. Another write must not be needed for it, because a service
/// that stops in between would then tell something wrong.
#[test]
fn a_switch_of_settings_approval_is_written_together_with_its_time_and_channel() {
    use subc_config::ApprovalChannel;
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        let switch = |store: &mut ConfigStore, kind, channel, now_ms| {
            let before = store.publication_sequence();
            let mut approved = entry(kind);
            approved.generation.approval_channel = channel;
            store
                .commit_generation(approved, snapshot(1, 1), snapshot(1, 1), now_ms)
                .unwrap();
            assert_eq!(store.publication_sequence(), before + 1);
            // What the next start of the service reads after exactly that write.
            let reopened = rig.open(sealed);
            let body = reopened.loaded_admission_state().1;
            (
                body.stamped,
                body.approval_switch
                    .map(|switch| (switch.since_ms, switch.channel)),
            )
        };
        let desktop = ApprovalChannel::AttestedDesktop;
        let phone = ApprovalChannel::PhoneCard;
        let on = (true, Some((100, desktop)));
        assert_eq!(switch(&mut store, CommitKind::Stamp, desktop, 100), on);
        assert_eq!(switch(&mut store, CommitKind::Approved, phone, 200), on);
        assert_eq!(
            switch(&mut store, CommitKind::Stamp, phone, 300),
            on,
            "approving everything again switches nothing"
        );
        assert_eq!(
            switch(&mut store, CommitKind::Unstamp, phone, 400),
            (false, Some((400, phone)))
        );
        assert_eq!(
            switch(&mut store, CommitKind::Stamp, desktop, 500),
            (true, Some((500, desktop)))
        );

        rig.replace(b"tampered");
        assert!(store.check().is_err());
        store
            .recovery_exit(entry(CommitKind::Unstamp), snapshot(1, 1), 600)
            .unwrap();
        drop(store);
        let reopened = rig.open(sealed);
        let body = reopened.loaded_admission_state().1;
        assert!(!body.stamped);
        assert_eq!(
            body.approval_switch,
            Some(ApprovalSwitch {
                since_ms: 600,
                channel: ApprovalChannel::OsPrompt
            })
        );
    }
}
