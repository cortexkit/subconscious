use super::*;
use crate::config_store::approvers::WaitingKey;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use p256::ecdsa::SigningKey;
use serde_json::{json, Value};
use subc_protocol::approver::{
    self, ApproverAlg, ApproverKey, ApproverKind, ApproverPairing, EndWhat, ListedState,
    TakeOverReply, TakeOverRequest, TakeOverResult,
};

const DAY_MS: u64 = 86_400_000;

fn device_key(which: u8) -> String {
    format!("{which:02x}").repeat(32)
}

fn phone(key: u8, device: u8) -> ApproverKey {
    let signer = SigningKey::from_slice(&[key; 32]).unwrap();
    ApproverKey::paired(
        ApproverKind::Phone,
        ApproverAlg::P256,
        URL_SAFE_NO_PAD.encode(signer.verifying_key().to_encoded_point(false).as_bytes()),
        device_key(device),
        "7f3a9c01:12".into(),
        Some("Phone".into()),
    )
}

fn take_over(store: &mut ConfigStore, devices: Vec<ApproverKey>) -> TakeOverReply {
    store
        .take_over_approvers(
            &serde_json::to_vec(&TakeOverRequest::new(device_key(1), devices)).unwrap(),
            1,
        )
        .unwrap()
}

fn pairing(store: &mut ConfigStore, device: u8, time: u64) {
    store
        .confirm_approver_pairing(
            ApproverPairing::new(device_key(device), vec!["app".into()]),
            time,
        )
        .unwrap();
}

fn body(rig: &Rig) -> Value {
    serde_json::from_slice::<Value>(&rig.bytes()).unwrap()["body"].clone()
}

fn waiting(store: &mut ConfigStore) -> WaitingKey {
    let list = store.body().unwrap().approvers.as_ref().unwrap();
    let id = list.keys.keys().next().unwrap();
    WaitingKey::new(list, id).unwrap()
}

#[test]
fn approver_question_cannot_take_a_removed_reoffered_or_repaired_key() {
    for action in ["end", "reoffer", "repair"] {
        let rig = Rig::new();
        let mut store = rig.open(true);
        take_over(&mut store, vec![]);
        let key = phone(2, 2);
        assert_eq!(
            store.offer_approver(key.clone(), |_| false, 10),
            Ok(ListedState::Waits)
        );
        let asked = waiting(&mut store);
        store
            .end_approver(EndWhat::DeviceKey(device_key(2)))
            .unwrap();
        if action != "end" {
            let mut offered = key;
            if action == "repair" {
                offered.pairing_id = Some("new-pairing".into());
            }
            assert_eq!(
                store.offer_approver(offered, |_| false, 10),
                Ok(ListedState::Waits)
            );
        }
        assert_eq!(
            store.answer_waiting_key(&asked, true),
            Ok(false),
            "{action}"
        );
        assert_eq!(
            store.answer_waiting_key(&asked, false),
            Ok(false),
            "{action}"
        );
        assert_eq!(
            take_over(&mut store, vec![]).keys.len(),
            usize::from(action != "end")
        );
    }
}

#[test]
fn approver_question_refusal_takes_key_off_until_new_offer_and_yes_is_durable() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    take_over(&mut store, vec![]);
    let mut key = phone(2, 2);
    key.name = Some(format!("\n{}é", "a".repeat(127)));
    assert_eq!(
        store.offer_approver(key.clone(), |_| false, 10),
        Ok(ListedState::Waits)
    );
    let asked = waiting(&mut store);
    assert_eq!(asked.key.name.as_deref(), Some("a".repeat(127).as_str()));
    drop(store);
    let mut store = rig.open(true);
    assert_eq!(waiting(&mut store).identity(), asked.identity());
    assert_eq!(store.answer_waiting_key(&asked, false), Ok(true));
    let refused = take_over(&mut store, vec![]).keys;
    assert_eq!(refused.len(), 1);
    assert!(refused[0].removed);
    assert_eq!(refused[0].state, ListedState::Waits);
    let list = store.body().unwrap().approvers.as_ref().unwrap();
    assert!(WaitingKey::new(list, &refused[0].key).is_none());
    assert_eq!(store.answer_waiting_key(&asked, true), Ok(false));
    assert_eq!(
        store.offer_approver(key, |_| false, 10),
        Ok(ListedState::Waits)
    );
    let next = waiting(&mut store);
    assert_ne!(next.identity(), asked.identity());
    assert_eq!(store.answer_waiting_key(&next, true), Ok(true));
    let mut store = rig.open(true);
    let list = store.body().unwrap().approvers.as_ref().unwrap();
    assert!(next.key.matches_taken(next.current(list).unwrap()));
}

#[test]
fn approver_client_approval_time_is_compatible_with_older_sealed_readers() {
    use subc_control::approver::ApproverOp;

    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    take_over(&mut store, vec![]);
    store.offer_approver(phone(2, 2), |_| false, 10).unwrap();
    let asked = waiting(&mut store);
    assert_eq!(store.answer_waiting_key(&asked, true), Ok(true));
    drop(store);

    let original = rig.bytes();
    let mut old_view: Value = serde_json::from_slice(&original).unwrap();
    let row = &mut old_view["body"]["approvers"]["keys"][&asked.fingerprint];
    let time = row
        .as_object_mut()
        .unwrap()
        .remove("allowed_ms")
        .unwrap()
        .as_u64()
        .unwrap();
    assert!(time > 10);
    assert_eq!(row["since_ms"], 10);
    let old_view: Envelope = serde_json::from_value(old_view).unwrap();
    let key = rig.key.lock().unwrap().load().unwrap().unwrap().key;
    // Older readers ignore the field in memory but verify the original bytes.
    assert!(old_view.valid_mac(&key, &original));
    assert!(!old_view.valid_mac(&key, &serde_json::to_vec(&old_view).unwrap()));

    let mut store = rig.open(true);
    assert_eq!(
        store.list_approvers(ApproverOp::List).unwrap().keys[0].since_ms,
        Some(time)
    );
    drop(store);
    rig.publish_sealed_fixture(|body| {
        body["approvers"]["keys"][&asked.fingerprint]
            .as_object_mut()
            .unwrap()
            .remove("allowed_ms");
    });
    let mut store = rig.open(true);
    let row = &store.list_approvers(ApproverOp::List).unwrap().keys[0];
    assert_eq!(row.state, "taken");
    assert_eq!(row.since_ms, None, "an offer date is not an approval date");
}

/// Taking a device off the list can be a mistake, so the person can allow it again.
#[test]
fn approver_client_can_allow_a_removed_device_again() {
    use subc_control::approver::ApproverOp;

    let rig = Rig::new();
    let mut store = rig.open(true);
    take_over(&mut store, vec![phone(2, 2), phone(4, 4)]);
    let list = store.list_approvers(ApproverOp::List).unwrap();
    let id = list.keys[0].id.clone();
    let before = crate::config_store::wall_time_ms();
    let removed = store.decide_approver(&id, false, &list.revision).unwrap();
    assert!(removed.waiting.is_none());
    assert!(removed.changed.is_some());
    let row = &removed.list.keys[0];
    assert_eq!(
        (row.id.as_str(), row.state.as_str()),
        (id.as_str(), "removed")
    );
    assert!(row.since_ms.unwrap() >= before);
    let counts = store.body().unwrap().approvers.as_ref().unwrap().counts();
    assert_eq!((counts.taken, counts.waiting), (1, 0));
    // Again changes nothing, not even the time.
    let again = store
        .decide_approver(&id, false, &removed.list.revision)
        .unwrap();
    assert!(again.changed.is_none());
    assert_eq!(again.list, removed.list);
    drop(store);

    let mut store = rig.open(true);
    let asked = store
        .decide_approver(&id, true, &removed.list.revision)
        .unwrap()
        .waiting
        .expect("only the owner's wish asks about it");
    assert_eq!(store.answer_waiting_key(&asked, false), Ok(true));
    let list = store.list_approvers(ApproverOp::List).unwrap();
    assert_eq!(list.keys[0], removed.list.keys[0]);
    assert_eq!(store.answer_waiting_key(&asked, true), Ok(true));
    assert_eq!(
        store.list_approvers(ApproverOp::List).unwrap().keys[0].state,
        "taken"
    );
}

/// Pairing or registering a device anew is a new start.
#[test]
fn approver_removed_device_starts_anew_and_leaves_with_its_pairing() {
    for action in ["offer", "pair", "end"] {
        let rig = Rig::new();
        let mut store = rig.open(true);
        take_over(&mut store, vec![phone(2, 2)]);
        let id = take_over(&mut store, vec![]).keys[0].key.clone();
        let revision = store
            .list_approvers(subc_control::approver::ApproverOp::List)
            .unwrap()
            .revision;
        store.decide_approver(&id, false, &revision).unwrap();
        match action {
            "offer" => {}
            "pair" => pairing(&mut store, 2, 100),
            _ => assert_eq!(store.end_approver(EndWhat::Key(id)), Ok(1)),
        }
        if action != "offer" {
            assert!(take_over(&mut store, vec![]).keys.is_empty(), "{action}");
        }
        let state = store.offer_approver(phone(2, 2), |_| false, 101);
        let expected = if action == "pair" {
            ListedState::Taken
        } else {
            ListedState::Waits
        };
        assert_eq!(state, Ok(expected), "{action}");
        assert!(!take_over(&mut store, vec![]).keys[0].removed, "{action}");
    }
}

/// Removed devices must not keep a new one off a full list.
#[test]
fn approver_offer_replaces_the_oldest_removed_key_of_a_full_list() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    let all = approver::KEYS_MAX as u8;
    take_over(&mut store, (1..=all).map(|n| phone(n, n)).collect());
    let new = || phone(all + 1, all + 1);
    assert_eq!(
        store.offer_approver(new(), |_| false, 10),
        Err(approver::LIST_FULL)
    );
    let list = store
        .list_approvers(subc_control::approver::ApproverOp::List)
        .unwrap();
    store
        .decide_approver(&list.keys[5].id, false, &list.revision)
        .unwrap();
    assert_eq!(
        store.offer_approver(new(), |_| false, 10),
        Ok(ListedState::Waits)
    );
    let keys = take_over(&mut store, vec![]).keys;
    assert_eq!(keys.len(), approver::KEYS_MAX);
    assert!(keys.iter().all(|key| key.key != list.keys[5].id));
}

/// An older Connected Devices didn't record whether the vault holds its key.
#[test]
fn approver_key_only_loses_by_a_change_of_its_kind() {
    let own = |kind| {
        let mut key = phone(2, 2);
        (key.kind, key.device_key, key.pairing_id) = (kind, None, None);
        key
    };
    let rig = Rig::new();
    let mut store = rig.open(true);
    let reply = take_over(&mut store, vec![own(ApproverKind::Local)]);
    assert_eq!(reply.keys[0].state, ListedState::Taken);
    let steps = [
        (ApproverKind::Local, ListedState::Taken),
        (ApproverKind::Vault, ListedState::Waits),
        (ApproverKind::Local, ListedState::Waits),
    ];
    for (kind, state) in steps {
        assert_eq!(store.offer_approver(own(kind), |_| true, 10), Ok(state));
    }
    drop(store);
    let list = take_over(&mut rig.open(true), vec![]).keys;
    assert_eq!(list.len(), 1);
    assert_eq!(
        (list[0].kind, list[0].state),
        (ApproverKind::Vault, ListedState::Waits)
    );
}

#[test]
fn approver_reset_starts_empty_and_never_takes_over_again() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    take_over(&mut store, vec![phone(2, 2)]);
    pairing(&mut store, 3, 10);
    let request =
        serde_json::to_vec(&TakeOverRequest::new(device_key(8), vec![phone(2, 2)])).unwrap();
    assert_eq!(
        store.take_over_approvers(&request, 10),
        Err(approver::COMPUTER_CHANGED)
    );
    assert_eq!(
        store.reset_approvers(&device_key(0), device_key(8), 11),
        Ok(false)
    );
    assert_eq!(
        store.reset_approvers(&device_key(1), device_key(8), 11),
        Ok(true)
    );
    let mut store = rig.open(true);
    let reply = store.take_over_approvers(&request, 12).unwrap();
    assert_eq!(reply.result, TakeOverResult::AlreadyTaken);
    assert!(reply.keys.is_empty());
    assert!(reply.open_devices.is_empty());
    assert!(reply.notice.is_none());
    assert_eq!(
        store.offer_approver(phone(3, 3), |_| false, 12),
        Ok(ListedState::Waits)
    );
}

#[test]
fn approver_take_over_is_once_even_after_restart_and_empty_list() {
    for sealed in [false, true] {
        for initial in [vec![], vec![phone(2, 2)]] {
            let rig = Rig::new();
            let mut store = rig.open(sealed);
            let first = take_over(&mut store, initial);
            assert_eq!(first.result, TakeOverResult::Taken);
            let saved = rig.bytes();
            let invalid_devices = serde_json::to_vec(
                &json!({"op":"approver.take_over", "computer": device_key(1), "devices": [false]}),
            )
            .unwrap();
            for restart in [false, true] {
                if restart {
                    store = rig.open(sealed);
                }
                let retry = store.take_over_approvers(&invalid_devices, 2).unwrap();
                assert_eq!(retry.result, TakeOverResult::AlreadyTaken);
                assert_eq!(retry.keys, first.keys);
                assert_eq!(retry.notice, first.notice);
                assert_eq!(rig.bytes(), saved);
            }
            let different = TakeOverRequest::new(device_key(2), vec![phone(3, 3)]);
            assert_eq!(
                store.take_over_approvers(&serde_json::to_vec(&different).unwrap(), 3),
                Err(approver::COMPUTER_CHANGED)
            );
            assert_eq!(rig.bytes(), saved);
        }
    }
}

#[test]
fn approver_take_over_preserves_older_body_without_list() {
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut old = rig.open(sealed);
        commit(&mut old, CommitKind::Stamp);
        commit(&mut old, CommitKind::Approved);
        let before = body(&rig);
        assert!(before.get("approvers").is_none());
        let mut new = rig.open(sealed);
        assert_eq!(
            take_over(&mut new, vec![phone(2, 2)]).result,
            TakeOverResult::Taken
        );
        let mut after = body(&rig);
        assert!(after.as_object_mut().unwrap().remove("approvers").is_some());
        assert_eq!(after, before);
    }
}

#[test]
fn approver_offer_needs_this_devices_live_first_place_and_consumes_it() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    take_over(&mut store, vec![]);
    pairing(&mut store, 2, 100);
    pairing(&mut store, 3, 1);
    let now = DAY_MS + 1;
    let request = serde_json::to_vec(&TakeOverRequest::new(device_key(1), vec![])).unwrap();
    assert_eq!(
        store
            .take_over_approvers(&request, now)
            .unwrap()
            .open_devices,
        [device_key(2)]
    );
    for (number, expect) in [
        (4, ListedState::Waits),
        (3, ListedState::Waits),
        (2, ListedState::Taken),
    ] {
        assert_eq!(
            store.offer_approver(phone(number, number), |_| false, now),
            Ok(expect)
        );
    }
    assert_eq!(
        store.offer_approver(phone(2, 2), |_| false, now),
        Ok(ListedState::Taken)
    );
    assert!(store
        .take_over_approvers(&request, now)
        .unwrap()
        .open_devices
        .is_empty());
    assert_eq!(
        store.body().unwrap().approvers.as_ref().unwrap().counts(),
        subc_control::config::ConfigApprovers::new(1, 2)
    );
    let reply = take_over(&mut store, vec![]);
    let first = reply
        .keys
        .iter()
        .find(|key| key.device_key == Some(device_key(2)))
        .unwrap();
    assert_eq!(store.end_approver(EndWhat::Key(first.key.clone())), Ok(1));
    drop(store);
    let mut store = rig.open(false);
    assert_eq!(
        store.offer_approver(phone(5, 2), |_| false, now + 1),
        Ok(ListedState::Waits)
    );
}

#[test]
fn approver_end_only_removes_the_named_device_and_its_place() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    take_over(&mut store, vec![phone(2, 2), phone(3, 2), phone(4, 4)]);
    pairing(&mut store, 3, 100);
    assert_eq!(store.end_approver(EndWhat::DeviceKey(device_key(2))), Ok(2));
    let left = take_over(&mut store, vec![]).keys;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].device_key, Some(device_key(4)));
    assert_eq!(store.end_approver(EndWhat::DeviceKey(device_key(3))), Ok(0));
    assert_eq!(
        store.offer_approver(phone(5, 3), |_| false, 101),
        Ok(ListedState::Waits)
    );
}

/// A program that reaches Connected Devices' files can't add its own key to a
/// known phone, not even when the person pairs that phone once more.
#[test]
fn approver_pairing_a_known_device_again_takes_no_second_key() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    take_over(&mut store, vec![phone(2, 2)]);
    pairing(&mut store, 2, 100);
    assert!(take_over(&mut store, vec![]).open_devices.is_empty());
    assert_eq!(
        store.offer_approver(phone(5, 2), |_| false, 101),
        Ok(ListedState::Waits)
    );
}

#[test]
fn approver_settings_rollback_does_not_restore_removed_key() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    take_over(&mut store, vec![phone(2, 2)]);
    let original = commit(&mut store, CommitKind::Stamp);
    commit(&mut store, CommitKind::Approved);
    assert_eq!(store.end_approver(EndWhat::DeviceKey(device_key(2))), Ok(1));
    let old_settings = store.rollback_configuration(original).unwrap();
    store
        .commit_generation(
            entry(CommitKind::Rollback),
            old_settings.clone(),
            old_settings,
            100,
        )
        .unwrap();
    assert!(take_over(&mut rig.open(true), vec![]).keys.is_empty());
}

#[test]
fn approver_list_survives_protection_switches_with_either_integrity_mode() {
    for sealed in [false, true] {
        let rig = Rig::new();
        let mut store = rig.open(sealed);
        let first = take_over(&mut store, vec![phone(2, 2)]);
        assert_eq!(store.status().state, StoreState::Unstamped);
        assert!(!store.body().unwrap().requires_anchor());
        for operation in [CommitKind::Stamp, CommitKind::Unstamp, CommitKind::Stamp] {
            commit(&mut store, operation);
            store = rig.open(sealed);
            let reply = take_over(&mut store, vec![]);
            assert_eq!(reply.result, TakeOverResult::AlreadyTaken);
            assert_eq!(reply.keys, first.keys);
        }
    }
}

#[test]
fn approver_list_survives_cleared_proposal() {
    let rig = Rig::new();
    let mut store = rig.open(true);
    commit(&mut store, CommitKind::Stamp);
    let first = take_over(&mut store, vec![phone(2, 2)]);
    assert!(store.observe(snapshot(2, 1)).unwrap());
    assert!(store.body().unwrap().proposal.is_some());
    assert!(store.observe(snapshot(1, 1)).unwrap());
    assert!(store.body().unwrap().proposal.is_none());
    assert_eq!(take_over(&mut rig.open(true), vec![]).keys, first.keys);
}

#[test]
fn approver_take_over_is_atomic_on_invalid_input_and_shortens_notice_names() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    let mut long = phone(2, 2);
    long.name = Some(format!("{}é", "a".repeat(127)));
    let mut invalid = phone(3, 3);
    invalid.alg = ApproverAlg::Rsa2048;
    let request =
        |devices| serde_json::to_vec(&TakeOverRequest::new(device_key(1), devices)).unwrap();
    assert_eq!(
        store.take_over_approvers(&request(vec![long.clone(), invalid]), 10),
        Err(approver::KEY_INVALID)
    );
    assert!(!rig.path.join(STORE_FILE).exists());
    assert_eq!(
        store.take_over_approvers(&request(vec![long.clone(); 65]), 10),
        Err(approver::LIST_FULL)
    );
    assert!(!rig.path.join(STORE_FILE).exists());
    let notice = take_over(&mut store, vec![long]).notice.unwrap();
    assert_eq!(notice.names, ["a".repeat(127)]);
    assert_eq!(store.approver_notice_announced("unrelated"), Ok(()));
    assert_eq!(take_over(&mut store, vec![]).notice, Some(notice.clone()));
    assert_eq!(store.approver_notice_announced(&notice.id), Ok(()));
    assert!(take_over(&mut rig.open(false), vec![]).notice.is_none());
}

#[cfg(feature = "test-support")]
#[test]
fn approver_taken_requires_a_durable_publication() {
    let rig = Rig::new();
    let mut store = rig.open(false);
    commit(&mut store, CommitKind::Stamp);
    let before = rig.bytes();
    let request =
        serde_json::to_vec(&TakeOverRequest::new(device_key(1), vec![phone(2, 2)])).unwrap();
    store.set_test_publication_failure(disk::PausePoint::BeforeRename);
    assert_eq!(
        store.take_over_approvers(&request, 1),
        Err(approver::STORE_UNAVAILABLE)
    );
    assert_eq!(rig.bytes(), before);
    store.clear_test_publication_failure();
    assert_eq!(
        store.take_over_approvers(&request, 2).unwrap().result,
        TakeOverResult::Taken
    );
    assert_eq!(
        rig.open(false)
            .take_over_approvers(&request, 3)
            .unwrap()
            .result,
        TakeOverResult::AlreadyTaken
    );
}
