use super::*;
use crate::config_store::{ConfigStore, StoreRoot};
use base64::engine::general_purpose::STANDARD;
use cortexkit_test_support::ScratchDir;
use subc_protocol::approver::{ApproverAlg, ApproverKey, TakeOverRequest};

#[test]
fn approver_presence_proofs_bind_the_request_device_pairing_and_review() {
    // Recorded approvals from presence.json, presence-any.json and
    // presence-review.json in cortexkit-approval-statement 0.1.0.
    let public = hex::decode("04f68b1de0f5ce686192f4bd0fd34163863f2e89d385f8bcfb85979533a57ac9b04f022ab6b096c8bf42804d8e67d38b3f88866980cc903f68fde9d2e143d93267").unwrap();
    let fingerprint = ApprovalKey::parse(&public).unwrap().fingerprint();
    let computer = "01".repeat(32);
    let pairing = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0:1";
    let device = "75877bb41d393b5fb8455ce60ecd8dda";
    let phone = ApproverKey::paired(
        ApproverKind::Phone,
        ApproverAlg::P256,
        URL_SAFE_NO_PAD.encode(&public),
        "02".repeat(32),
        pairing.into(),
        None,
    );
    let temp = ScratchDir::new("presence-proof");
    let mut store = ConfigStore::open_digest_only_for_tests(
        StoreRoot::from_service_definition(temp.path().to_path_buf()).unwrap(),
    );
    let request = TakeOverRequest::new(computer.clone(), vec![phone]);
    store
        .take_over_approvers(&serde_json::to_vec(&request).unwrap(), 1)
        .unwrap();
    let list = store.body().unwrap().approvers.as_ref().unwrap();
    let summary = subc_config::raw_digest("Confirm this action ✓".as_bytes());
    let review = br#"{"asked_by":"Example Module","computer_name":"Example Computer","expires_at_ms":1796687990000,"format":"operator-review-canonical/v1","opened_by":"Example App","request_id":"00000000000000000000000000000001","review":{"format":"operator-review/v1","sections":[{"entries":[{"detail":"Example only","label":"Sample setting"}],"heading":"Example settings"}],"title":"Enable example settings"},"summary":"Enable example settings"}"#;
    let review_digest = subc_config::raw_digest(review);
    for (question, request_id, expires_at_ms, signature) in [
        (presence::Question::Device { summary_sha256: summary.as_str() },
            "00000000000000000000000000000010", 4_102_444_800_000,
            "MEUCIQDQmldbRJwS08+r6hkx82X5yU4FZju9fuso+/KOw0zJkAIgKdNCgx1bs4eGAbIhYbROUDy2Xo1mn7DHOsh99scMMWQ="),
        (presence::Question::AnyDevice { summary_sha256: summary.as_str() },
            "00000000000000000000000000000029", 4_102_444_800_000,
            "MEUCIAWiV+WqhwWR2aGAJMXIRqI/f6omkewiTwyvMnLDWcykAiEAw+8Fkh52K8RvG0U9ii3AIJfMu+ZI16dv6l/stk52iP8="),
        (presence::Question::Review { scope: presence::Scope::Any, review_digest: &review_digest.as_str()[7..] },
            "00000000000000000000000000000001", 1_796_687_990_000,
            "MEYCIQDEHXOhgUgLfeozlr+cCSimrwiAXpdSRp2oIr8iz5AgYQIhANRuMJzM560SJnwbx6dYs3r8zfIHEk++QRWHUZT381GX"),
    ] {
        let asked = presence::Asked { question, computer: &computer,
            device_fingerprint: device, pairing_id: pairing, request_id, expires_at_ms };
        let proof = ApprovalProof::new(URL_SAFE_NO_PAD.encode(asked.statement(presence::Answer::Approve)),
            URL_SAFE_NO_PAD.encode(STANDARD.decode(signature).unwrap()), fingerprint.clone());
        let expected = PresenceQuestion { question, device: Some(device), kind: Some(ApproverKind::Phone), request_id, expires_at_ms };
        let now = expires_at_ms - 1;
        assert_eq!(presence_yes(Some(list), Some(&proof), &expected, now), Ok(()));
        let mut wrong_signature = proof.clone();
        wrong_signature.signature.clear();
        assert_eq!(check_presence_at(Some(list), Some(&wrong_signature), PresenceQuestion { ..expected }, true, now),
            Err(Judgement::Presence(presence::Refusal::Signature)));
        assert_eq!(check_presence_at(Some(list), Some(&wrong_signature), PresenceQuestion { ..expected }, false, now), Ok(()));
        let different_request = PresenceQuestion { request_id: "not-the-open-request", ..expected };
        assert_eq!(presence_yes(Some(list), Some(&proof), &different_request, now), Err(Judgement::Presence(presence::Refusal::Value)));
        let mut wrong_pairing = list.clone();
        wrong_pairing.keys.get_mut(&fingerprint).unwrap().pairing_id = Some("old:1".into());
        assert_eq!(presence_yes(Some(&wrong_pairing), Some(&proof), &expected, now), Err(Judgement::Presence(presence::Refusal::Value)));
        let mut waits = list.clone();
        waits.keys.get_mut(&fingerprint).unwrap().state = ListedState::Waits;
        assert_eq!(presence_yes(Some(&waits), Some(&proof), &expected, now), Err(Judgement::WaitingKey));
        assert_ne!(presence_yes(Some(&waits), Some(&wrong_signature), &expected, now), Err(Judgement::WaitingKey),
            "a bad signature must not start a key question");
        let different_kind = PresenceQuestion { kind: Some(ApproverKind::PairedDesktop), ..expected };
        assert_eq!(presence_yes(Some(list), Some(&proof), &different_kind, now), Err(Judgement::WrongKind));
        assert_eq!(presence_yes(Some(list), Some(&proof), &expected, expires_at_ms), Err(Judgement::Presence(presence::Refusal::Value)));
    }
}
