//! `vectors/approver-v1` against the types. `UPDATE_GOLDEN=1` writes the samples again.

use std::{collections::BTreeMap, fs, path::Path};

use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use subc_protocol::{approver::*, session::OperatorConfirmRequest, ErrorBody};

/// The members that a sample and its type have in common are all of them: nothing in the
/// file gets lost, and the type adds nothing.
fn both_ways<T: Serialize + DeserializeOwned>(body: T) -> Value {
    let value = serde_json::to_value(&body).unwrap();
    let again: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(again).unwrap(), value);
    value
}

/// A person took this key off the list.
fn removed(mut key: ListedKey) -> ListedKey {
    key.state = ListedState::Waits;
    key.removed = true;
    key
}

fn phone() -> ApproverKey {
    ApproverKey::paired(
        ApproverKind::Phone,
        ApproverAlg::P256,
        // 0x04 and 64 bytes of 0x11: the form of a point, not a point that anybody has.
        format!("BB{}", "ERER".repeat(21)) + "E",
        "a1".repeat(32),
        "7f3a9c01:12".into(),
        Some("Phone".into()),
    )
}

fn samples() -> BTreeMap<&'static str, Value> {
    let computer = "01".repeat(32);
    let (first, second) = ("3c".repeat(32), "5e".repeat(32));
    let mut listed = ListedKey::new(first.clone(), ApproverKind::Phone, ListedState::Taken);
    listed.device_key = Some("a1".repeat(32));
    listed.pairing_id = Some("7f3a9c01:12".into());
    let mut waits = ListedKey::new(second, ApproverKind::PairedDesktop, ListedState::Waits);
    waits.device_key = Some("b2".repeat(32));
    waits.pairing_id = Some("7f3a9c01:9".into());
    let notice = TakenOverNotice::new("notice_7f3a".into(), vec!["Phone".into()]);
    let mut confirm = OperatorConfirmRequest::new("pair the phone \"Phone\"", 4, 2);
    confirm.approver_pairing = Some(ApproverPairing::new(
        "a1".repeat(32),
        vec!["phone".into(), "app".into()],
    ));
    let mut enroll = OperatorConfirmRequest::new("let Alfonso approve on this computer", 4, 2);
    enroll.approver_key = Some(first.clone());
    let mut anew = OperatorConfirmRequest::new(
        "Give this computer a new identity in Connected Devices? Every pairing on it ends.",
        4,
        2,
    );
    anew.approver_list = Some(ApproverListChange::StartAnew);
    let mut adder = OperatorConfirmRequest::new("Show a code to add this computer?", 4, 2);
    adder.approver_list = Some(ApproverListChange::PlaceAdder);
    let app = ApproverKey::paired(
        ApproverKind::PairedDesktop,
        ApproverAlg::P256,
        phone().public_key,
        "b2".repeat(32),
        "7f3a9c01:9".into(),
        Some("Example laptop".into()),
    );
    let place = || {
        both_ways(PlaceRequest::new(
            "a1".repeat(32),
            vec!["phone".into(), MAY_ADD_APP.into()],
        ))
    };
    let revision = "f1".repeat(32);
    let open = vec!["c3".repeat(32)];
    BTreeMap::from([
        (
            "take-over.json",
            both_ways(TakeOverRequest::new(computer.clone(), vec![phone()])),
        ),
        (
            "take-over-empty.json",
            both_ways(TakeOverRequest::new(computer, vec![])),
        ),
        (
            "take-over-taken.json",
            both_ways(TakeOverReply::new(
                TakeOverResult::Taken,
                vec![listed.clone()],
                vec![],
                Some(notice),
            )),
        ),
        (
            "take-over-already-taken.json",
            both_ways(TakeOverReply::new(
                TakeOverResult::AlreadyTaken,
                vec![listed.clone(), waits.clone()],
                open.clone(),
                None,
            )),
        ),
        ("offer.json", both_ways(OfferRequest::new(phone()))),
        (
            "offer-added-by.json",
            both_ways(OfferRequest::new(app).with_added_by("a1".repeat(32))),
        ),
        ("place.json", place()),
        // The answer is the same body again.
        ("place-reply.json", place()),
        (
            "place-refused-not-confirmed.json",
            both_ways(ErrorBody::new(
                NOT_CONFIRMED,
                "Nobody has confirmed at this computer that another device adds it.",
            )),
        ),
        (
            "place-refused-key-invalid.json",
            both_ways(ErrorBody::new(
                KEY_INVALID,
                "The approval key request is not valid.",
            )),
        ),
        (
            "offer-taken.json",
            both_ways(OfferReply::new(ListedState::Taken)),
        ),
        (
            "offer-waits.json",
            both_ways(OfferReply::new(ListedState::Waits)),
        ),
        (
            "end-device.json",
            both_ways(EndRequest::new(EndWhat::DeviceKey("a1".repeat(32)))),
        ),
        (
            "end-key.json",
            both_ways(EndRequest::new(EndWhat::Key(first.clone()))),
        ),
        ("end-reply.json", both_ways(EndReply::new(1))),
        ("read.json", both_ways(ReadRequest::new())),
        (
            "read-reply.json",
            both_ways(ReadReply::new(
                revision.clone(),
                vec![listed.clone(), waits.clone()],
                open.clone(),
            )),
        ),
        (
            "read-reply-removed.json",
            both_ways(ReadReply::new(
                revision.clone(),
                vec![removed(listed), waits],
                open,
            )),
        ),
        ("changed.json", both_ways(ChangedPush::new(revision))),
        (
            "hello-ack-approver-ops.json",
            serde_json::json!([
                TAKE_OVER_OP,
                OFFER_OP,
                PLACE_OP,
                END_OP,
                READ_OP,
                ANNOUNCED_OP
            ]),
        ),
        (
            "announced.json",
            both_ways(AnnouncedRequest::new("notice_7f3a".into())),
        ),
        ("confirm-pairing.json", both_ways(confirm)),
        ("confirm-own-key.json", both_ways(enroll)),
        ("confirm-start-anew.json", both_ways(anew)),
        ("confirm-place-adder.json", both_ways(adder)),
        (
            "proof.json",
            both_ways(ApprovalProof::new(
                "eyJ2IjoiY2stY29uZmlnLWNvbnNlbnQvdjMifQ".into(),
                "MEUCIQ".into(),
                first,
            )),
        ),
    ])
}

#[test]
fn approver_samples_are_the_real_bodies() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/approver-v1");
    let samples = samples();
    for (name, body) in &samples {
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            let mut sorted = body.clone();
            sorted.sort_all_objects();
            fs::write(
                dir.join(name),
                serde_json::to_string_pretty(&sorted).unwrap() + "\n",
            )
            .unwrap();
        }
        let recorded: Value = serde_json::from_slice(&fs::read(dir.join(name)).unwrap()).unwrap();
        assert_eq!(&recorded, body, "{name}");
    }
    let files = fs::read_dir(&dir).unwrap().map(|entry| entry.unwrap());
    let extra = files
        .map(|file| file.file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".json") && !samples.contains_key(name.as_str()))
        .collect::<Vec<_>>();
    assert!(extra.is_empty(), "samples without a test: {extra:?}");
}

/// The service refuses what it doesn't know instead of asking without it.
#[test]
fn an_unknown_change_of_the_list_stays_readable_and_null_never_reads_as_absent() {
    let mut request = serde_json::json!({"op": "operator.confirm", "summary": "Start over",
        "route_channel": 4, "route_epoch": 2, "approver_list": "empty_it"});
    let read: OperatorConfirmRequest = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(
        read.approver_list,
        Some(ApproverListChange::Unknown("empty_it".into()))
    );
    assert_eq!(serde_json::to_value(read).unwrap(), request);
    for wrong in [Value::Null, true.into(), serde_json::json!(["start_anew"])] {
        request["approver_list"] = wrong;
        assert!(serde_json::from_value::<OperatorConfirmRequest>(request.clone()).is_err());
    }
}

/// A service from before `added_by` reads the offer without it.
#[test]
fn an_offer_reads_with_and_without_the_computer_that_vouches() {
    let offer = OfferRequest::new(phone());
    let mut body = serde_json::to_value(&offer).unwrap();
    assert!(body.get("added_by").is_none());
    body["later"] = true.into();
    assert_eq!(serde_json::from_value::<OfferRequest>(body).unwrap(), offer);
}

/// A yes from a surface that sends no proof reads as before, and so does a proof with a
/// member that a later version adds.
#[test]
fn a_proof_is_optional_and_may_grow() {
    use subc_protocol::session::{PresenceReply, PresenceReviewAnswer};
    let old: PresenceReply =
        serde_json::from_str(r#"{"op":"presence.request","outcome":"verified"}"#).unwrap();
    assert!(old.proof.is_none());
    let review: PresenceReviewAnswer = serde_json::from_value(serde_json::json!({
        "op": "presence.review_answer", "request_id": "r1", "review_digest": "ab",
        "outcome": "verified", "device": "0d".repeat(16),
        "proof": {"statement": "e30", "signature": "AA", "key": "3c".repeat(32), "later": 1}
    }))
    .unwrap();
    assert_eq!(review.proof.unwrap().statement, "e30");
}
