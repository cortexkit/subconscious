use super::*;
use crate::control::approver_ops::tests::{call, register, ReadFixture};
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use subc_protocol::approver::{
    ApproverAlg, ApproverKey, ApproverKind, EndRequest, EndWhat, TakeOverRequest,
};

const COMPUTER: &str = "0101010101010101010101010101010101010101010101010101010101010101";
const PLAN: &str = "abababababababababababababababababababababababababababababababab";
const CHANGED: &str = "8989898989898989898989898989898989898989898989898989898989898989";
const PAIRING: &str = "pairing-fixture";
const SAMPLE_MS: u64 = 1_798_816_500_000;

struct Device {
    static_key: String,
    signing: SigningKey,
    fingerprint: String,
}

impl Device {
    fn new(byte: u8) -> Self {
        let static_key = format!("{byte:02x}").repeat(32);
        let fingerprint = device_fingerprint(Some(&static_key)).unwrap();
        Self {
            static_key,
            signing: SigningKey::from_slice(&[byte; 32]).unwrap(),
            fingerprint,
        }
    }

    fn key(&self) -> ApproverKey {
        ApproverKey::paired(
            ApproverKind::PairedDesktop,
            ApproverAlg::P256,
            URL_SAFE_NO_PAD.encode(self.signing.verifying_key().to_encoded_point(false)),
            self.static_key.clone(),
            PAIRING.into(),
            None,
        )
    }

    fn accept(&self, computer: &str, plan: &str, issued: u64) -> AcceptRequest {
        let row = update::Computer::new(computer, PAIRING, plan).unwrap();
        let statement = update::Statement::new(vec![row], &self.fingerprint, issued)
            .unwrap()
            .to_bytes();
        let signature: Signature = self.signing.sign(&statement);
        AcceptRequest::new(
            &self.fingerprint,
            PAIRING,
            plan,
            &URL_SAFE_NO_PAD.encode(statement),
            &URL_SAFE_NO_PAD.encode(signature.to_der()),
        )
    }

    fn start(&self, plan: &str) -> Value {
        json!(StartRequest::new(&self.fingerprint, PAIRING, plan))
    }
}

async fn report(rig: &ReadFixture, plan: &str, no_room: bool) {
    rig.handler.updates.set_test_report(serde_json::from_value(json!({
        "schema":"ck.upgrade.check/v1", "checked_at_ms": SAMPLE_MS,
        "index":{"state":"ok","signed_at_ms":null,"reason":null},
        "plan_digest":plan, "app":null, "unmanaged":[], "held":[], "backup_fits":!no_room,
        "updates":[{"id":"core","name":"CortexKit","from":"0.25.80","to":"0.25.81","finish":"service_restart","notes_url":null}]
    })).unwrap()).await;
}

async fn rig() -> (ReadFixture, Device, Device) {
    let rig = ReadFixture::new(false);
    let a = Device::new(2);
    let b = Device::new(3);
    let reply = rig
        .call(json!(TakeOverRequest::new(
            COMPUTER.into(),
            vec![a.key(), b.key()]
        )))
        .await
        .unwrap();
    assert_eq!(reply["result"], "taken");
    rig.handler
        .updates
        .read_app_records_in(rig._root.to_path_buf());
    report(&rig, PLAN, false).await;
    (rig, a, b)
}

#[tokio::test]
async fn update_consent_sender_must_be_the_current_reserved_start() {
    let (rig, _, _) = rig().await;
    let other = ConnectionId::new(2);
    register(&rig.handler, "another-module", other);
    for op in advertised_ops::UPDATE_CONSENT_MODULE_OPS {
        assert_eq!(
            call(&rig.handler, other, json!({"op":op})).await,
            Err(SENDER.0.into())
        );
    }
    assert_eq!(
        rig.call(json!({"op":WITHDRAW_OP,"device":"example","plan_digest":PLAN}))
            .await
            .unwrap()["withdrawn"],
        true
    );
    rig.handler
        .supervisor
        .set_spawn_nonce(crate::supervise::ACCOUNT_BRIDGE, "replacement".into());
    for op in advertised_ops::UPDATE_CONSENT_MODULE_OPS {
        assert_eq!(rig.call(json!({"op":op})).await, Err(SENDER.0.into()));
    }
}

#[tokio::test]
async fn update_consent_checks_signature_row_party_freshness_eligibility_and_plan() {
    let (rig, a, _) = rig().await;
    let now = crate::clock::wall_now_ms();
    let accept = a.accept(COMPUTER, PLAN, now);
    let mut wrong_signature = json!(&accept);
    wrong_signature["approval"]["signature"] = json!("bm90LWEtc2lnbmF0dXJl");
    assert_eq!(rig.call(wrong_signature).await, Err(BAD_APPROVAL.0.into()));
    let mut wrong_pairing = json!(accept);
    wrong_pairing["pairing_id"] = json!("earlier-pairing");
    assert_eq!(rig.call(wrong_pairing).await, Err(NOT_APPROVER.0.into()));
    assert_eq!(
        rig.call(json!(a.accept(CHANGED, PLAN, now))).await,
        Err(BAD_APPROVAL.0.into())
    );
    assert_eq!(
        rig.call(json!(a.accept(
            COMPUTER,
            PLAN,
            now.saturating_sub(FRESH_MS + SKEW_MS + 1)
        )))
        .await,
        Err(EXPIRED.0.into())
    );
    assert_eq!(
        rig.call(json!(a.accept(COMPUTER, PLAN, now + SKEW_MS + 60_000)))
            .await,
        Err(CLOCKS.0.into())
    );
    report(&rig, CHANGED, true).await;
    assert_eq!(
        rig.call(json!(a.accept(COMPUTER, PLAN, now))).await,
        Err("no_room".into())
    );
    report(&rig, CHANGED, false).await;
    assert_eq!(
        rig.call(json!(a.accept(COMPUTER, PLAN, now))).await,
        Err(STALE.0.into())
    );
}

#[tokio::test]
async fn update_consent_replay_precedes_freshness_and_plan_but_newer_device_replaces_it() {
    let (rig, a, b) = rig().await;
    let now = crate::clock::wall_now_ms();
    let request = json!(a.accept(COMPUTER, PLAN, now));
    let first = rig.call(request.clone()).await.unwrap();
    assert_eq!(first["accepted"], true);
    assert_eq!(
        rig.call(json!({"op":"computer.read"})).await.unwrap()["update_from_here"]["accepted"]
            ["by"],
        a.fingerprint
    );
    report(&rig, CHANGED, true).await;
    assert_eq!(rig.call(request.clone()).await.unwrap(), first);
    assert_eq!(rig.call(a.start(PLAN)).await, Err(STALE.0.into()));
    report(&rig, PLAN, false).await;
    assert_eq!(rig.call(a.start(PLAN)).await, Err(STALE.0.into()));
    // The second device's clock is two minutes behind the first one's.
    let other = json!(b.accept(COMPUTER, PLAN, now - 2 * 60_000));
    assert_eq!(rig.call(other.clone()).await.unwrap()["accepted"], true);
    assert_eq!(rig.call(a.start(PLAN)).await, Err(NOT_ACCEPTED.0.into()));
    assert_eq!(rig.call(request).await.unwrap()["accepted"], true);
    assert_eq!(rig.call(b.start(PLAN)).await, Err(NOT_ACCEPTED.0.into()));
    let earlier = json!(a.accept(COMPUTER, PLAN, now - 1));
    assert_eq!(rig.call(earlier).await, Err(EXPIRED.0.into()));
    assert_eq!(rig.call(other).await.unwrap()["accepted"], true);
    let wrong = json!(WithdrawRequest::new(&a.fingerprint, PLAN));
    assert_eq!(rig.call(wrong).await.unwrap()["withdrawn"], true);
    let right = json!(WithdrawRequest::new(&b.fingerprint, PLAN));
    assert_eq!(rig.call(right.clone()).await.unwrap()["withdrawn"], true);
    assert_eq!(rig.call(right).await.unwrap()["withdrawn"], true);
    assert_eq!(rig.call(b.start(PLAN)).await, Err(NOT_ACCEPTED.0.into()));
}

#[tokio::test]
async fn update_consent_start_rechecks_the_pairing_removed_key_and_wall_clock() {
    let (rig, a, _) = rig().await;
    let now = crate::clock::wall_now_ms();
    rig.call(json!(a.accept(COMPUTER, PLAN, now)))
        .await
        .unwrap();
    let path = rig.handler.consent_path().unwrap();
    let mut kept = Kept::read(&path).unwrap().unwrap();
    assert!(!kept.expired(now + KEEP_MS));
    assert!(kept.expired(kept.good_until_ms + 1));
    assert!(!kept.expired(kept.accepted_at_ms - SKEW_MS));
    assert!(kept.expired(kept.accepted_at_ms - SKEW_MS - 1));
    kept.good_until_ms = now - 1;
    kept.save(&path).unwrap();
    assert_eq!(rig.call(a.start(PLAN)).await, Err(EXPIRED.0.into()));
    kept.good_until_ms = now + KEEP_MS;
    kept.accepted_at_ms = now + SKEW_MS + 5_000;
    kept.save(&path).unwrap();
    assert_eq!(rig.call(a.start(PLAN)).await, Err(EXPIRED.0.into()));
    kept.accepted_at_ms = now;
    kept.pairing_id = "obsolete-pairing".into();
    kept.save(&path).unwrap();
    assert_eq!(
        rig.call(json!(StartRequest::new(
            &a.fingerprint,
            "obsolete-pairing",
            PLAN
        )))
        .await,
        Err(NOT_ACCEPTED.0.into())
    );
    kept.pairing_id = PAIRING.into();
    kept.save(&path).unwrap();
    rig.call(json!(EndRequest::new(EndWhat::DeviceKey(
        a.static_key.clone()
    ))))
    .await
    .unwrap();
    assert_eq!(rig.call(a.start(PLAN)).await, Err(NOT_ACCEPTED.0.into()));
}

#[tokio::test]
async fn update_consent_cannot_open_an_enforced_approval_policy() {
    let (mut rig, a, _) = rig().await;
    let request = json!(a.accept(COMPUTER, PLAN, crate::clock::wall_now_ms()));
    rig.call(request.clone()).await.unwrap();
    rig.handler = rig
        .handler
        .clone()
        .with_privileged_operator_prompt(PrivilegedOperatorPrompt::Enforce);
    let read = rig.call(json!({"op":"computer.read"})).await.unwrap();
    assert_eq!(read["update_from_here"]["code"], "asks_there");
    assert_eq!(rig.call(a.start(PLAN)).await, Err("asks_there".into()));
    // Accept retries aren't new approvals, even after the policy has changed.
    assert_eq!(rig.call(request).await.unwrap()["accepted"], true);
    let later = json!(a.accept(COMPUTER, PLAN, crate::clock::wall_now_ms() + 1));
    assert_eq!(rig.call(later).await, Err("asks_there".into()));
}

#[tokio::test]
async fn update_consent_intent_can_be_replied_to_concurrently_after_worker_records_it() {
    let (rig, a, _) = rig().await;
    let now = crate::clock::wall_now_ms();
    rig.call(json!(a.accept(COMPUTER, PLAN, now)))
        .await
        .unwrap();
    let path = rig.handler.consent_path().unwrap();
    let id = "20270101T001000Z-0010";
    let mut kept = Kept::read(&path).unwrap().unwrap();
    kept.run_id = Some(id.into());
    kept.save(&path).unwrap();
    // The intent is the only service-side write. Its detached worker records
    // the run before the service has had a chance to send the answer.
    let root = rig._root.path();
    std::fs::create_dir(update_runs::folder(root)).unwrap();
    let first = json!({"type":"start", "at_ms": now, "plan_digest":PLAN,
        "run_id":id,"by":a.fingerprint,"issued_at_ms":now.to_string()});
    let last =
        json!({"type":"end", "at_ms":now + 1, "exit_code":0, "upgrade":{"result":"updated"}});
    std::fs::write(update_runs::file(root, id), format!("{first}\n{last}\n")).unwrap();
    report(&rig, CHANGED, true).await;
    let (first, second) = tokio::join!(rig.call(a.start(PLAN)), rig.call(a.start(PLAN)));
    let expected = json!({"op":START_OP,"plan_digest":PLAN,"run_id":id});
    assert_eq!(first.unwrap(), expected);
    assert_eq!(second.unwrap(), expected);
    assert_eq!(update_runs::ids(root).unwrap(), [id]);
    let apply = &rig.call(json!({"op":"computer.read"})).await.unwrap()["updates"]["apply"];
    assert_eq!(apply["by"], a.fingerprint);
    assert_eq!(apply["issued_at_ms"], now.to_string());
    assert!(
        rig.call(json!({"op":"computer.read"})).await.unwrap()["update_from_here"]
            .get("accepted")
            .is_none()
    );
}

#[test]
fn update_consent_vectors() {
    let device = Device::new(2);
    let accepted = json!(AcceptReply::new(PLAN.into(), SAMPLE_MS + KEEP_MS));
    let started = json!(StartReply::new("20270101T174000Z-a001".into(), PLAN.into()));
    let reply = |op, mut value: Value| {
        value["op"] = json!(op);
        value
    };
    let examples = json!({
        "accept": {"request":device.accept(COMPUTER, PLAN, SAMPLE_MS),"reply":reply(ACCEPT_OP,accepted.clone())},
        "start": {"request":device.start(PLAN),"reply":reply(START_OP,started)},
        "withdraw": {"request":WithdrawRequest::new(&device.fingerprint, PLAN),"reply":reply(WITHDRAW_OP,json!(WithdrawReply::default()))},
        "refusals":{
            "not_detached":refusal(NOT_DETACHED), "not_an_approver":refusal(NOT_APPROVER),
            "bad_approval":refusal(BAD_APPROVAL), "approval_expired":refusal(EXPIRED),
            "clocks_differ":refusal(CLOCKS),
            "not_accepted":refusal(NOT_ACCEPTED), "plan_stale":refusal(STALE),
        },
        // The same statement again after the plan has changed: accepted as before, but
        // it can't be started. `update_consent_replay_precedes_freshness…` runs it.
        "after_the_plan_changed":{
            "accept":reply(ACCEPT_OP,accepted.clone()), "start":refusal(STALE),
        },
        "approval_key":device.key(), "computer":COMPUTER,
    });
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/update-consent-v1");
    let file = dir.join("operations.json");
    let mut bytes = subc_config::canonical_json(&examples).unwrap();
    bytes.push(b'\n');
    if std::env::var_os("WRITE_UPDATE_CONSENT_VECTORS").is_some() {
        std::fs::write(&file, &bytes).unwrap();
    }
    assert_eq!(std::fs::read(file).unwrap(), bytes);
}
