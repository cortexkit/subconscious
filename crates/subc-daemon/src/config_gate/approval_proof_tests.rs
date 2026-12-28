use super::PhoneProofHistory;
use crate::{
    config_store::{ConfigStore, StoreRoot},
    operator_confirm::proof::{Card, Judgement},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_approval_statement::settings::{self, Signer, Statement};
use cortexkit_test_support::ScratchDir;
use subc_protocol::approver::{
    ApprovalProof, ApproverAlg, ApproverKey, ApproverKind, TakeOverRequest,
};

#[test]
fn approver_settings_proof_checks_list_computer_plan_and_replayed_yes() {
    // Recorded settings.json/local_p256_sec1_approve from
    // cortexkit-approval-statement 0.1.0. No signing key is needed.
    let computer = "01".repeat(32);
    let fingerprint = "d12fb2a6953f71ca1db2bb3853709e1afa1835b83c0dd113b64eeadeddeb4913";
    let public_key =
        "BPaLHeD1zmhhkvS9D9NBY4Y_LonThfi8-4WXlTOlesmwTwIqtrCWyL9CgE2OZ9OLP4iGaYDMkD9o_enS4UPZMmc";
    let signature = "MEUCIQC1fnIL0ahGRH5ea9vXe4ITvHsiZEYo96sNpKTKKeI5vAIgdSFPs5INu67jaqW2Peqh26yCwqyeC9N2zXcx-oJDqwY";
    let signed_at = 1_763_100_002_000;
    let digest: subc_config::Digest = serde_json::from_value(serde_json::json!(
        "sha256:8850ff1f01b65603624c1572a3638125f287239d8a80c79e8266ffb727362d67"
    ))
    .unwrap();
    let statement = Statement {
        computer: computer.clone(),
        signer: Signer::Local {
            key_fingerprint: fingerprint.into(),
        },
        elicitation_id: "el_1".into(),
        round: 0,
        plan_digest: digest.to_string(),
        base_revision: "7".into(),
        approved: true,
        issued_at_ms: signed_at,
    };
    let proof = ApprovalProof::new(
        URL_SAFE_NO_PAD.encode(statement.to_bytes()),
        signature.into(),
        fingerprint.into(),
    );
    let temp = ScratchDir::new("settings-proof");
    let root = StoreRoot::from_service_definition(temp.path().to_path_buf()).unwrap();
    let mut store = ConfigStore::open_digest_only_for_tests(root);
    let take_over = TakeOverRequest::new(
        computer,
        vec![ApproverKey::own(
            ApproverKind::Local,
            ApproverAlg::P256,
            public_key.into(),
        )],
    );
    store
        .take_over_approvers(&serde_json::to_vec(&take_over).unwrap(), signed_at - 2000)
        .unwrap();
    let list = store.body().unwrap().approvers.as_ref().unwrap();
    let issued = Card {
        plan_digest: &digest,
        base_revision: 7,
        first_sent_ms: signed_at - 2000,
        now_ms: signed_at,
    };
    let history = PhoneProofHistory::default();
    assert_eq!(
        history.judge(None, &proof, &issued, true),
        Judgement::UnknownKey
    );
    let mut other_computer = list.clone();
    other_computer.computer = "ff".repeat(32);
    assert_eq!(
        history.judge(Some(&other_computer), &proof, &issued, true),
        Judgement::Settings(settings::Refusal::Computer)
    );
    let other_plan = subc_config::raw_digest(b"a different plan");
    assert_eq!(
        history.judge(
            Some(list),
            &proof,
            &Card {
                plan_digest: &other_plan,
                ..issued
            },
            true
        ),
        Judgement::Settings(settings::Refusal::Plan)
    );
    assert_eq!(
        history.judge(Some(list), &proof, &issued, true),
        Judgement::Fits
    );

    let renewed = Card {
        first_sent_ms: signed_at + 100,
        now_ms: signed_at + 200,
        ..issued
    };
    // The old timestamp is still inside the crate's clock allowance, so the
    // retained last yes, not just a fresh clock window, must reject it.
    assert_eq!(
        PhoneProofHistory::default().judge(Some(list), &proof, &renewed, true),
        Judgement::Fits
    );
    assert_eq!(
        history.judge(Some(list), &proof, &renewed, true),
        Judgement::Settings(settings::Refusal::Time)
    );
    let outside_skew = Card {
        first_sent_ms: signed_at + 30_001,
        now_ms: signed_at + 31_000,
        ..renewed
    };
    assert_eq!(
        PhoneProofHistory::default().judge(Some(list), &proof, &outside_skew, true),
        Judgement::Settings(settings::Refusal::Time)
    );
}
