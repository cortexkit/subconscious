//! `config.fleet_renew` through the runtime owner: which values it lists, that
//! a new key's signature carries them on, and how long lists are cut.

use cortexkit_fleet_records::Setting;
use sha2::{Digest as _, Sha256};
use subc_control::config::{ConfigControlResponse, ConfigFleetRenewal};
use subc_protocol::fleet_settings::{FleetDeliverDevice, FleetDeliverRecord, FleetDeliverResult};

use super::*;
use crate::config_gate::fleet::{
    plan::{MAX_RENEWALS, MAX_RENEWAL_BYTES, RENEWALS_FOR_TEST},
    subject::FleetValue,
    test_support::{self, id, NOW_MS},
};

/// `rig()` with a fleet-marked text setting for each name.
fn marked_rig(names: &[String]) -> Rig {
    let mut rig = rig();
    for name in names {
        rig.declaration.schema["properties"][name] =
            json!({"type": "string", "description": "Shared", "default": "", "x-ck-fleet": true});
    }
    std::fs::write(user_file(&rig), b"{}").unwrap();
    rig
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// An owner with module `a` connected, with Settings protection on or off.
fn open(rig: &Rig, incarnation: &str, protected: bool) -> RuntimeOwner {
    let owner = rig.owner(incarnation);
    rig.declare(&owner, 10);
    if protected {
        rig.stamp(&owner);
    }
    owner
}

/// A record for `pointer` of `module` with exactly these payload bytes.
fn record(
    device: &TestDevice,
    module: &str,
    pointer: &str,
    payload: &[u8],
    generation: u64,
    record_id: &str,
) -> FleetDeliverRecord {
    // Only a first record supersedes nothing.
    let before = (generation > 1).then(|| id('0'));
    let (setting, _) = test_support::setting(
        module,
        pointer,
        &FleetValue::Clear,
        generation,
        before.as_deref(),
        record_id,
    );
    let setting = Setting {
        value_digest: format!("{:x}", Sha256::digest(payload)),
        ..setting
    };
    device.sign(&setting, payload)
}

fn send(
    owner: &RuntimeOwner,
    devices: Vec<FleetDeliverDevice>,
    records: Vec<FleetDeliverRecord>,
) -> Vec<FleetDeliverResult> {
    owner
        .fleet_deliver(Some(MACHINE), request(devices, records))
        .unwrap()
        .results
}

fn states(results: &[FleetDeliverResult]) -> Vec<(FleetRecordState, Option<&str>)> {
    results
        .iter()
        .map(|result| (result.state, result.reason.as_deref()))
        .collect()
}

/// The pointers that `signer`'s renewals name, sorted.
fn renewed(owner: &RuntimeOwner, signer: &TestDevice) -> Vec<String> {
    let (renewals, next) = owner.fleet_renew(&signer.fingerprint, None).unwrap();
    assert_eq!(next, None);
    assert!(renewals.iter().all(|renewal| renewal.module_id == "a"));
    let mut pointers: Vec<_> = renewals.into_iter().map(|row| row.pointer).collect();
    pointers.sort();
    pointers
}

#[test]
fn config_fleet_renew_lists_only_the_signer_s_values_that_apply() {
    for protected in [false, true] {
        let rig = marked_rig(&names(&[
            "own", "mine", "other", "cleared", "refused", "pending",
        ]));
        // This computer's own value covers the shared one.
        std::fs::write(user_file(&rig), br#"{"mine":"local"}"#).unwrap();
        let owner = open(&rig, "fleet-renew-list", protected);
        let (old, other) = (TestDevice::new(1), TestDevice::new(2));
        let devices = || vec![old.row(1, None), other.row(1, None)];
        let set = br#"{"set":"x"}"#;
        // The setting is a text, so a number is refused.
        let wrong = br#"{"set":5}"#;
        let first = send(
            &owner,
            devices(),
            vec![
                record(&old, "a", "/own", set, 1, &id('a')),
                record(&old, "a", "/mine", set, 1, &id('b')),
                record(&other, "a", "/other", set, 1, &id('c')),
                record(&old, "a", "/cleared", set, 1, &id('d')),
                record(&old, "a", "/refused", wrong, 1, &id('e')),
                record(&old, "a", "/pending", set, 1, &id('f')),
                record(&old, "absent", "/own", set, 1, &id('1')),
            ],
        );
        assert_eq!(
            states(&first),
            [
                (FleetRecordState::Applied, None),
                (FleetRecordState::AppliedOverridden, None),
                (FleetRecordState::Applied, None),
                (FleetRecordState::Applied, None),
                (FleetRecordState::Refused, Some("value_invalid")),
                (FleetRecordState::Applied, None),
                (FleetRecordState::Waiting, Some("guard_unavailable")),
            ]
        );
        assert_eq!(
            renewed(&owner, &old),
            ["/cleared", "/mine", "/own", "/pending"]
        );
        let second = send(
            &owner,
            devices(),
            vec![
                record(&old, "a", "/cleared", br#"{"clear":true}"#, 2, &id('2')),
                record(&old, "a", "/pending", wrong, 2, &id('3')),
            ],
        );
        assert_eq!(
            states(&second),
            [
                (FleetRecordState::Applied, None),
                (FleetRecordState::Refused, Some("value_invalid")),
            ]
        );
        let (status, revision) = (owner.fleet_status(None).unwrap(), store_revision(&owner));
        assert_eq!(renewed(&owner, &old), ["/mine", "/own"], "{protected}");
        assert_eq!(renewed(&owner, &other), ["/other"], "{protected}");
        assert!(renewed(&owner, &TestDevice::new(3)).is_empty());
        // Preparing the records changes nothing.
        assert_eq!(owner.fleet_status(None).unwrap(), status);
        assert_eq!(store_revision(&owner), revision);
    }
}

#[test]
fn config_fleet_renew_lists_a_value_whose_module_isnt_connected_any_more() {
    let rig = marked_rig(&names(&["own"]));
    let owner = open(&rig, "fleet-renew-connected", false);
    let old = TestDevice::new(1);
    let set = record(&old, "a", "/own", br#"{"set":"x"}"#, 1, &id('a'));
    send(&owner, vec![old.row(1, None)], vec![set]);
    drop(owner);
    let owner = rig.owner("fleet-renew-disconnected");
    assert_eq!(status_state(&owner), (FleetRecordState::Applied, None));
    assert_eq!(renewed(&owner, &old), ["/own"]);
}

#[test]
fn config_fleet_renew_carries_the_value_of_a_removed_key_to_a_new_computer() {
    for protected in [false, true] {
        let payload = br#"{"set":"aA"}"#;
        let (old, new) = (TestDevice::new(1), TestDevice::new(2));
        let held = record(&old, "a", "/own", payload, 1, &id('a'));
        let rig = marked_rig(&names(&["own"]));
        let owner = open(&rig, "fleet-renew-held", protected);
        assert_eq!(
            states(&send(&owner, vec![old.row(1, None)], vec![held.clone()])),
            [(FleetRecordState::Applied, None)]
        );
        // The key is gone, and the value stays through later deliveries.
        let devices = || vec![old.row(1, Some(NOW_MS)), new.row(1, None)];
        for _ in 0..2 {
            assert!(send(&owner, devices(), Vec::new()).is_empty());
        }
        let (renewals, next) = owner.fleet_renew(&old.fingerprint, None).unwrap();
        assert_eq!((renewals.len(), next), (1, None));
        let plan = &renewals[0].plan;
        assert_eq!(plan.payload_b64url, held.payload_b64url);
        assert_eq!(
            plan.record["value_digest"],
            format!("{:x}", Sha256::digest(payload))
        );
        assert_eq!(plan.record["generation"], 2);
        assert_eq!(plan.record["supersedes"], id('a'));

        let signed = new.sign_plan(plan);
        let status = |owner: &RuntimeOwner| owner.fleet_status(None).unwrap().remove(0);
        assert_eq!(
            states(&send(&owner, devices(), vec![signed.clone()])),
            [(FleetRecordState::Applied, None)]
        );
        assert_eq!(module_view(&owner).effective["own"], "aA");
        assert!(renewed(&owner, &old).is_empty());
        assert_eq!(renewed(&owner, &new), ["/own"]);

        // A computer that was added later refuses the old record.
        let later = marked_rig(&names(&["own"]));
        let fresh = open(&later, "fleet-renew-fresh", protected);
        assert_eq!(
            states(&send(&fresh, devices(), vec![held])),
            [(FleetRecordState::Refused, Some("signer_removed"))]
        );
        assert_eq!(module_view(&fresh).effective["own"], "");
        assert_eq!(
            states(&send(&fresh, devices(), vec![signed])),
            [(FleetRecordState::Applied, None)]
        );
        assert_eq!(module_view(&fresh).effective["own"], "aA");
        assert_eq!(status(&fresh), status(&owner));
    }
}

#[test]
fn config_fleet_renew_loses_against_a_newer_value_in_either_order() {
    let (old, new) = (TestDevice::new(1), TestDevice::new(2));
    let devices = || vec![old.row(1, None), new.row(1, None)];
    let held = record(&old, "a", "/own", br#"{"set":"old"}"#, 7, &id('a'));
    let rigs = [marked_rig(&names(&["own"])), marked_rig(&names(&["own"]))];
    let one = open(&rigs[0], "fleet-renew-one", false);
    let two = open(&rigs[1], "fleet-renew-two", false);
    for owner in [&one, &two] {
        send(owner, devices(), vec![held.clone()]);
    }
    let (renewals, _) = one.fleet_renew(&old.fingerprint, None).unwrap();
    let renewal = &renewals[0].plan;
    assert_eq!(renewal.record["generation"], 8);
    assert_eq!(renewal.record["supersedes"], id('a'));
    // The person changes the value on the same base. The low id makes the
    // result certain: a random one would usually be higher.
    let edit = one
        .fleet_plan(
            Some(MACHINE),
            vec![edit("fleet", "/own", json!({"set": "new"}))],
        )
        .unwrap();
    let edit = test_support::with_fixed_id(edit, &format!("00000001{}", "0".repeat(24)));
    assert_eq!(edit.record["generation"], 8);

    let (edit, renewal) = (new.sign_plan(&edit), new.sign_plan(renewal));
    let deliver = |owner: &RuntimeOwner, record: &FleetDeliverRecord| {
        send(owner, devices(), vec![record.clone()])[0].state
    };
    assert_eq!(deliver(&one, &edit), FleetRecordState::Applied);
    assert_eq!(deliver(&one, &renewal), FleetRecordState::Superseded);
    assert_eq!(deliver(&two, &renewal), FleetRecordState::Applied);
    assert_eq!(deliver(&two, &edit), FleetRecordState::Applied);
    for owner in [&one, &two] {
        assert_eq!(module_view(owner).effective["own"], "new");
    }
    assert_eq!(
        one.fleet_status(None).unwrap(),
        two.fleet_status(None).unwrap()
    );

    // A record of a later generation wins as well.
    let later = record(&new, "a", "/own", br#"{"set":"later"}"#, 9, &id('b'));
    assert_eq!(deliver(&one, &later), FleetRecordState::Applied);
    assert_eq!(deliver(&one, &renewal), FleetRecordState::Superseded);
    assert_eq!(module_view(&one).effective["own"], "later");
}

/// Every reply of one round, each checked for its size and its `next`.
fn pages(owner: &RuntimeOwner, signer: &TestDevice) -> Vec<Vec<ConfigFleetRenewal>> {
    let mut pages = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let (renewals, next) = owner
            .fleet_renew(&signer.fingerprint, after.as_deref())
            .unwrap();
        assert!(renewals.len() <= MAX_RENEWALS);
        let reply = ConfigControlResponse::FleetRenew {
            renewals: renewals.clone(),
            next: next.clone(),
        };
        assert!(serde_json::to_vec(&reply).unwrap().len() <= MAX_RENEWAL_BYTES);
        let last = renewals.last().map(|row| row.plan.subject_key.clone());
        pages.push(renewals);
        if next.is_none() {
            return pages;
        }
        assert_eq!(next, last);
        after = next;
    }
}

#[test]
fn config_fleet_renew_pages_hold_every_setting_once_and_stay_small() {
    assert_eq!((MAX_RENEWALS, MAX_RENEWAL_BYTES), (64, 2 * 1024 * 1024));
    let settings: Vec<String> = (0..65).map(|number| format!("s{number:02}")).collect();
    // The first `large` settings have a value of nearly 64 KiB.
    for large in [0, 30] {
        let rig = marked_rig(&settings);
        let owner = open(&rig, "fleet-renew-pages", false);
        let old = TestDevice::new(1);
        let records: Vec<_> = settings
            .iter()
            .enumerate()
            .map(|(number, name)| {
                let value = "x".repeat(if number < large { 65_000 } else { 1 });
                let payload = serde_json::to_vec(&json!({ "set": value })).unwrap();
                let pointer = format!("/{name}");
                record(&old, "a", &pointer, &payload, 1, &format!("{number:032x}"))
            })
            .collect();
        for batch in records.chunks(50) {
            let results = send(&owner, vec![old.row(1, None)], batch.to_vec());
            assert!(results
                .iter()
                .all(|result| result.state == FleetRecordState::Applied));
        }
        let pages = pages(&owner, &old);
        let sizes: Vec<_> = pages.iter().map(Vec::len).collect();
        if large == 0 {
            assert_eq!(sizes, [64, 1]);
        } else {
            // The bytes end the first page before the number does.
            assert!(sizes.len() == 2 && sizes[0] < 64, "{sizes:?}");
        }
        let listed: Vec<_> = pages
            .iter()
            .flatten()
            .map(|row| row.plan.subject_key.clone())
            .collect();
        let mut held: Vec<_> = owner
            .fleet_status(None)
            .unwrap()
            .into_iter()
            .map(|subject| subject.subject_key)
            .collect();
        held.sort();
        assert_eq!(held.len(), 65);
        assert_eq!(listed, held);
        if large == 0 {
            // Exactly as many as fit in one reply: nothing follows.
            let (rest, next) = owner.fleet_renew(&old.fingerprint, Some(&held[0])).unwrap();
            assert_eq!((rest.len(), next), (64, None));
        }
    }
}

#[test]
fn config_fleet_renew_refuses_wrong_params_and_an_unknown_fleet() {
    for protected in [false, true] {
        let rig = marked_rig(&names(&["own"]));
        let owner = open(&rig, "fleet-renew-refusals", protected);
        let code = |signer: &str, after: Option<&str>| {
            owner
                .fleet_renew(signer, after)
                .map(|_| ())
                .map_err(|error| error.code)
        };
        let refused = |code: &str| Err(code.to_owned());
        let (signer, key) = ("ab".repeat(32), "ab".repeat(16));
        for wrong in ["", &key, &signer[1..], &"AB".repeat(32), &"xy".repeat(32)] {
            assert_eq!(code(wrong, None), refused("invalid_params"), "{wrong}");
        }
        for wrong in ["", &signer, &key[1..], &"AB".repeat(16), &"xy".repeat(16)] {
            assert_eq!(
                code(&signer, Some(wrong)),
                refused("invalid_params"),
                "{wrong}"
            );
        }
        assert_eq!(code(&signer, None), refused("fleet_unavailable"));
        send(&owner, vec![TestDevice::new(1).row(1, None)], Vec::new());
        assert_eq!(code(&signer, None), Ok(()));
        assert_eq!(code(&signer, Some(&key)), Ok(()));

        // Without readable approved settings it answers as the status does.
        if protected {
            let store = rig.path.join("store").join(crate::config_store::STORE_FILE);
            std::fs::write(store, b"tampered").unwrap();
            // The first read finds the damage, and every later one is refused.
            assert!(owner.fleet_status(None).is_err());
            let status = owner.fleet_status(None).map(|_| ()).unwrap_err().code;
            assert_eq!(code(&signer, None), Err(status));
        }
    }
}

/// Answer one request, with the random record ids replaced by fixed ones.
fn exchange(
    owner: &RuntimeOwner,
    request: &serde_json::Value,
    digits: &mut std::str::Chars<'_>,
) -> serde_json::Value {
    let ConfigControlRequest::FleetRenew { signer, after } =
        serde_json::from_value(request.clone()).unwrap()
    else {
        panic!("not a renewal request: {request}");
    };
    let (mut renewals, next) = owner.fleet_renew(&signer, after.as_deref()).unwrap();
    for renewal in &mut renewals {
        let drawn = renewal.plan.record["id"].as_str().unwrap();
        assert!(drawn.len() == 32 && drawn.starts_with("00000000"));
        let fixed = format!("00000000{}", &id(digits.next().unwrap())[8..]);
        renewal.plan = test_support::with_fixed_id(renewal.plan.clone(), &fixed);
    }
    serde_json::to_value(ConfigControlResponse::FleetRenew { renewals, next }).unwrap()
}

#[test]
fn config_fleet_renew_vector_matches_the_sample() {
    let rig = marked_rig(&names(&["note"]));
    let owner = open(&rig, "fleet-renew-vector", true);
    let (old, new) = (TestDevice::new(1), TestDevice::new(2));
    let limit = record(&old, "a", "/limit", br#"{"set":9}"#, 1, &id('a'));
    let note = record(&old, "a", "/note", br#"{"set":"shared"}"#, 3, &id('b'));
    // The key was removed after both values had arrived.
    send(&owner, vec![old.row(1, None)], vec![limit, note]);
    let devices = vec![old.row(1, Some(NOW_MS)), new.row(1, None)];
    send(&owner, devices, Vec::new());

    let mut digits = "cd".chars();
    let first = json!({"op": "config.fleet_renew", "signer": old.fingerprint});
    RENEWALS_FOR_TEST.with(|limit| limit.set(Some(1)));
    let first_reply = exchange(&owner, &first, &mut digits);
    let mut next = first.clone();
    next["after"] = first_reply["next"].clone();
    let next_reply = exchange(&owner, &next, &mut digits);
    RENEWALS_FOR_TEST.with(|limit| limit.set(None));
    let empty = json!({"op": "config.fleet_renew", "signer": new.fingerprint});
    let empty_reply = exchange(&owner, &empty, &mut digits);
    assert_eq!(first_reply["renewals"].as_array().unwrap().len(), 1);
    assert_eq!(next_reply["renewals"].as_array().unwrap().len(), 1);
    assert!(next_reply.get("next").is_none());
    assert_eq!(
        empty_reply,
        json!({"op": "config.fleet_renew", "renewals": []})
    );
    test_support::vector(
        "fleet-renew.json",
        &json!({
            "request": first, "reply": first_reply,
            "next_request": next, "next_reply": next_reply,
            "empty_request": empty, "empty_reply": empty_reply,
        }),
    );
}
