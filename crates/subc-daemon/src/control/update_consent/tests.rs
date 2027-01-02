use super::*;
use crate::control::approver_ops::tests::{call, register, ReadFixture};
use crate::operator_confirm::{
    LocalProgram, OperatorProvider, OperatorWithdraw, ProviderAnswer, ProviderResult,
};
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use subc_protocol::approver::{
    ApproverAlg, ApproverKey, ApproverKind, EndRequest, EndWhat, OfferRequest, TakeOverRequest,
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
        self.sign(plan, &statement)
    }

    fn sign(&self, plan: &str, statement: &[u8]) -> AcceptRequest {
        let signature: Signature = self.signing.sign(statement);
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

/// The prompt of this computer: a question stays open until the test answers it.
struct Desk {
    asked: tokio::sync::mpsc::UnboundedSender<()>,
    answers: std::sync::Mutex<std::sync::mpsc::Receiver<ProviderResult>>,
}

impl OperatorProvider for Desk {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        ProviderResult::Unavailable
    }

    fn ask(
        &self,
        _: &str,
        _: Option<&LocalProgram>,
        _: bool,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        let _ = self.asked.send(());
        let answer = self.answers.lock().unwrap().recv();
        ProviderAnswer {
            result: answer.unwrap_or(ProviderResult::Unavailable),
            interactive: true,
        }
    }
}

struct Person {
    questions: tokio::sync::mpsc::UnboundedReceiver<()>,
    answers: std::sync::mpsc::Sender<ProviderResult>,
}

impl Person {
    fn at(rig: &ReadFixture) -> Self {
        let (asked, questions) = tokio::sync::mpsc::unbounded_channel();
        let (answers, receiver) = std::sync::mpsc::channel();
        rig.handler.forwarding.operator_confirms().configure(
            Arc::new(Desk {
                asked,
                answers: std::sync::Mutex::new(receiver),
            }),
            Default::default(),
        );
        Self { questions, answers }
    }

    async fn is_asked(&mut self) -> bool {
        tokio::time::timeout(Duration::from_secs(5), self.questions.recv())
            .await
            .is_ok()
    }

    async fn is_left_alone(&mut self) -> bool {
        tokio::time::timeout(Duration::from_millis(100), self.questions.recv())
            .await
            .is_err()
    }
}

/// A device that registered its key, which waits for the person.
async fn waiting_device(rig: &ReadFixture) -> Device {
    let device = Device::new(4);
    let offered = rig.call(json!(OfferRequest::new(device.key()))).await;
    assert_eq!(offered.unwrap()["result"], "waits");
    device
}

fn state_of(rig: &ReadFixture, device: &Device) -> ListedState {
    let list = rig.owner.read_approvers().unwrap();
    let key = list
        .keys
        .values()
        .find(|key| key.device_key.as_ref() == Some(&device.static_key));
    key.unwrap().state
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

#[test]
fn update_consent_hello_advertises_only_with_an_install_and_a_record() {
    let rig = ReadFixture::new(false);
    let hello = Frame::build(FrameType::Hello, control_flags(), 0, 0, 1, Vec::new()).unwrap();
    let ack = |handler: &ControlHandler| {
        let frame = handler
            .build_hello_ack(&hello, subc_protocol::PROTOCOL_VERSION, "example")
            .unwrap();
        let ack: subc_protocol::ModuleHelloAckBody = serde_json::from_slice(&frame.body).unwrap();
        ack.subc_capabilities
            .into_iter()
            .filter(|cap| cap == CONSENT_V1)
            .collect::<Vec<_>>()
    };
    assert!(ack(&rig.handler).is_empty());
    let no_store = ControlHandler::default();
    no_store
        .updates
        .read_app_records_in(rig._root.to_path_buf());
    assert!(ack(&no_store).is_empty());
    rig.handler
        .updates
        .read_app_records_in(rig._root.to_path_buf());
    let capabilities = ack(&rig.handler);
    assert_eq!(capabilities, [CONSENT_V1]);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/update-consent-v1");
    let file = dir.join("hello-ack-update-consent.json");
    let bytes = format!("{}\n", serde_json::to_string(&capabilities).unwrap());
    if std::env::var_os("WRITE_UPDATE_CONSENT_VECTORS").is_some() {
        std::fs::write(&file, &bytes).unwrap();
    }
    assert_eq!(std::fs::read_to_string(file).unwrap(), bytes);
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
        false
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
async fn update_consent_of_a_waiting_key_asks_once_and_the_same_approval_counts_after_the_yes() {
    let (rig, _, _) = rig().await;
    let device = waiting_device(&rig).await;
    let mut person = Person::at(&rig);
    let approval = json!(device.accept(COMPUTER, PLAN, crate::clock::wall_now_ms()));
    let waiting = Err(WAITING.0.into());
    assert_eq!(rig.call(approval.clone()).await, waiting);
    assert!(person.is_asked().await);
    assert_eq!(rig.call(approval.clone()).await, waiting);
    assert_eq!(state_of(&rig, &device), ListedState::Waits);
    let record = Record::load(
        &rig.handler.consent_path().unwrap(),
        crate::clock::wall_now_ms(),
    )
    .unwrap();
    assert!(!record.devices.contains_key(&device.fingerprint));
    // Nobody answers. The key keeps waiting, and the repeat had no question of its own.
    person.answers.send(ProviderResult::NoPresence).unwrap();
    assert!(person.is_left_alone().await);

    assert_eq!(rig.call(approval.clone()).await, waiting);
    assert!(person.is_asked().await);
    person.answers.send(ProviderResult::Approved).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while state_of(&rig, &device) != ListedState::Taken {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the yes allows the key");
    // The yes was about the key. The update needs the approval once more.
    assert_eq!(
        rig.call(device.start(PLAN)).await,
        Err(NOT_ACCEPTED.0.into())
    );
    assert_eq!(rig.call(approval).await.unwrap()["accepted"], true);
    assert!(person.is_left_alone().await);
}

#[tokio::test]
async fn update_consent_that_does_not_fit_asks_nobody_about_a_waiting_key() {
    let (rig, _, _) = rig().await;
    let device = waiting_device(&rig).await;
    let mut person = Person::at(&rig);
    let now = crate::clock::wall_now_ms();
    let good = json!(device.accept(COMPUTER, PLAN, now));
    let with = |pointer: &str, value: &str| {
        let mut request = good.clone();
        *request.pointer_mut(pointer).unwrap() = json!(value);
        request
    };
    let mut foreign = json!(Device::new(5).accept(COMPUTER, PLAN, now));
    foreign["device"] = json!(device.fingerprint);
    for (why, request, code) in [
        (
            "signature",
            with("/approval/signature", "bm90LWEtc2lnbmF0dXJl"),
            BAD_APPROVAL,
        ),
        ("another device's signature", foreign, BAD_APPROVAL),
        (
            "pairing",
            with("/pairing_id", "earlier-pairing"),
            NOT_APPROVER,
        ),
        (
            "computer",
            json!(device.accept(CHANGED, PLAN, now)),
            BAD_APPROVAL,
        ),
        ("plan", json!(device.accept(COMPUTER, CHANGED, now)), STALE),
        (
            "too old",
            json!(device.accept(COMPUTER, PLAN, now - FRESH_MS - SKEW_MS - 1)),
            EXPIRED,
        ),
        (
            "from the future",
            json!(device.accept(COMPUTER, PLAN, now + SKEW_MS + 60_000)),
            CLOCKS,
        ),
    ] {
        assert_eq!(rig.call(request).await, Err(code.0.into()), "{why}");
    }
    let withdraw = WithdrawRequest::new(&device.fingerprint, PLAN);
    rig.call(json!(withdraw.with_issued_at_ms(now.to_string())))
        .await
        .unwrap();
    assert_eq!(rig.call(good).await, Err(EXPIRED.0.into()));

    // The person took the key off the list.
    rig.owner
        .update_approvers(|store| {
            let list = store.list_approvers(subc_control::approver::ApproverOp::List)?;
            let id = list.keys.iter().find(|row| row.state == "waiting").unwrap();
            store.decide_approver(&id.id, false, &list.revision)
        })
        .unwrap();
    let later = json!(device.accept(COMPUTER, PLAN, now + 1));
    assert_eq!(rig.call(later).await, Err(NOT_APPROVER.0.into()));
    assert!(person.is_left_alone().await);
}

#[tokio::test]
async fn update_consent_devices_keep_independent_approvals_and_watermarks() {
    let (rig, a, b) = rig().await;
    let now = crate::clock::wall_now_ms();
    let request = json!(a.accept(COMPUTER, PLAN, now));
    let first = rig.call(request.clone()).await.unwrap();
    assert_eq!(first["accepted"], true);
    // The second device's clock is two minutes behind the first one's.
    let other = json!(b.accept(COMPUTER, PLAN, now - 2 * 60_000));
    assert_eq!(rig.call(other.clone()).await.unwrap()["accepted"], true);
    assert_eq!(rig.call(request.clone()).await.unwrap(), first);
    let view = rig.call(json!({"op":"computer.read"})).await.unwrap();
    assert!(view["update_from_here"].get("accepted").is_none());
    let mut expected = [&a.fingerprint, &b.fingerprint];
    expected.sort();
    let approvals = view["update_from_here"]["approvals"].as_array().unwrap();
    assert_eq!(
        approvals
            .iter()
            .map(|row| row["by"].as_str().unwrap())
            .collect::<Vec<_>>(),
        expected
    );
    let earlier = json!(a.accept(COMPUTER, PLAN, now - 1));
    assert_eq!(rig.call(earlier).await, Err(EXPIRED.0.into()));
    let withdraw = json!(WithdrawRequest::new(&b.fingerprint, PLAN));
    assert_eq!(rig.call(withdraw.clone()).await.unwrap()["withdrawn"], true);
    assert_eq!(rig.call(withdraw).await.unwrap()["withdrawn"], false);
    assert_eq!(rig.call(other).await, Err(EXPIRED.0.into()));
    assert_eq!(rig.call(b.start(PLAN)).await, Err(NOT_ACCEPTED.0.into()));
    report(&rig, CHANGED, true).await;
    assert_eq!(rig.call(request.clone()).await, Err(STALE.0.into()));
    report(&rig, PLAN, false).await;
    assert_eq!(rig.call(a.start(PLAN)).await, Err(STALE.0.into()));
    assert_eq!(rig.call(request).await, Err(STALE.0.into()));
}

#[tokio::test]
async fn update_consent_start_reverifies_the_statement_and_signature() {
    let (rig, a, _) = rig().await;
    let now = crate::clock::wall_now_ms();
    rig.call(json!(a.accept(COMPUTER, PLAN, now)))
        .await
        .unwrap();
    let path = rig.handler.consent_path().unwrap();
    let mut record = Record::read_only(&path).unwrap();
    let kept = record
        .device_mut(&a.fingerprint)
        .unwrap()
        .kept
        .as_mut()
        .unwrap();
    assert!(!kept.expired(now + KEEP_MS, now));
    assert!(kept.expired(now + KEEP_MS + 1, now));
    assert!(!kept.expired(kept.accepted_at_ms - SKEW_MS, now));
    assert!(kept.expired(kept.accepted_at_ms - SKEW_MS - 1, now));
    kept.request.approval.signature = "bm90LWEtc2lnbmF0dXJl".into();
    record.save(&path).unwrap();
    assert_eq!(rig.call(a.start(PLAN)).await, Err(BAD_APPROVAL.0.into()));
}

#[tokio::test]
async fn update_consent_expiry_starts_at_signing_but_does_not_extend_for_a_fast_clock() {
    let (rig, a, b) = rig().await;
    let now = crate::clock::wall_now_ms();
    let past = now - 60_000;
    let future = now + 60_000;
    let accept = |device: &Device, time| json!(device.accept(COMPUTER, PLAN, time));
    assert_eq!(
        rig.call(accept(&a, past)).await.unwrap()["good_until_ms"],
        past + KEEP_MS
    );
    let answer = rig.call(accept(&b, future)).await.unwrap();
    let stored = Record::read_only(&rig.handler.consent_path().unwrap()).unwrap();
    let received = stored.devices[&b.fingerprint]
        .kept
        .as_ref()
        .unwrap()
        .accepted_at_ms;
    assert_eq!(answer["good_until_ms"], received + KEEP_MS);
    assert!(received < future);
}

#[tokio::test]
async fn update_consent_withdrawal_can_arrive_first_and_cannot_end_a_newer_approval() {
    let (rig, a, _) = rig().await;
    let now = crate::clock::wall_now_ms();
    let withdraw = |issued: u64| {
        json!(WithdrawRequest::new(&a.fingerprint, PLAN).with_issued_at_ms(issued.to_string()))
    };
    assert_eq!(
        rig.call(withdraw(now + SKEW_MS + 60_000)).await,
        Err(CLOCKS.0.into())
    );
    assert_eq!(rig.call(withdraw(now)).await.unwrap()["withdrawn"], true);
    assert_eq!(rig.call(withdraw(now)).await.unwrap()["withdrawn"], false);
    assert_eq!(
        rig.call(json!(a.accept(COMPUTER, PLAN, now))).await,
        Err(EXPIRED.0.into())
    );
    let newer = json!(a.accept(COMPUTER, PLAN, now + 1));
    let accepted = rig.call(newer.clone()).await.unwrap();
    assert_eq!(rig.call(withdraw(now)).await.unwrap()["withdrawn"], false);
    assert_eq!(rig.call(newer).await.unwrap(), accepted);
}

#[tokio::test]
async fn update_consent_capacity_retires_old_watermarks_without_dropping_usable_approvals() {
    let (rig, a, b) = rig().await;
    let now = crate::clock::wall_now_ms();
    let old = now - 60_000;
    let kept = json!(a.accept(COMPUTER, PLAN, old));
    let first = rig.call(kept.clone()).await.unwrap();
    let path = rig.handler.consent_path().unwrap();
    let mut record = Record::read_only(&path).unwrap();
    let limit = subc_protocol::approver::KEYS_MAX + 5;
    for i in 1..limit {
        record
            .device_mut(&format!("{i:032x}"))
            .unwrap()
            .highest_issued_at_ms = Some(old + i as u64 - 1);
    }
    record.save(&path).unwrap();
    let withdrawn =
        WithdrawRequest::new(&b.fingerprint, PLAN).with_issued_at_ms((old - 1).to_string());
    assert_eq!(rig.call(json!(withdrawn)).await.unwrap()["withdrawn"], true);
    assert_eq!(Record::read_only(&path).unwrap().devices.len(), limit);
    // The evicted device's signed time raises the common floor. It must not be
    // possible to accept it just because another device now has the slot.
    assert_eq!(
        rig.call(json!(b.accept(COMPUTER, PLAN, old))).await,
        Err(EXPIRED.0.into())
    );
    assert_eq!(rig.call(kept).await.unwrap(), first);
    assert_eq!(
        rig.call(json!(b.accept(COMPUTER, PLAN, now)))
            .await
            .unwrap()["accepted"],
        true
    );
}

#[tokio::test]
async fn update_consent_remembers_timed_withdrawal_even_before_enrollment() {
    let (rig, _, _) = rig().await;
    let newcomer = Device::new(4);
    let now = crate::clock::wall_now_ms();
    let withdraw = |device| WithdrawRequest::new(device, PLAN).with_issued_at_ms(now.to_string());
    assert_eq!(
        rig.call(json!(withdraw("not a fingerprint")))
            .await
            .unwrap()["withdrawn"],
        false
    );
    assert_eq!(
        rig.call(json!(withdraw(&newcomer.fingerprint)))
            .await
            .unwrap()["withdrawn"],
        true
    );
    rig.owner
        .update_approvers(|store| {
            store.confirm_approver_pairing(
                subc_protocol::approver::ApproverPairing::new(newcomer.static_key.clone(), vec![]),
                now,
            )?;
            assert_eq!(
                store.offer_approver(newcomer.key(), |_| false, now)?,
                ListedState::Taken
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(
        rig.call(json!(newcomer.accept(COMPUTER, PLAN, now))).await,
        Err(EXPIRED.0.into())
    );
    assert_eq!(
        rig.call(json!(newcomer.accept(COMPUTER, PLAN, now + 1)))
            .await
            .unwrap()["accepted"],
        true
    );
}

#[tokio::test]
async fn update_consent_removed_key_does_not_regain_its_approval_on_reenrollment() {
    let (rig, a, b) = rig().await;
    let now = crate::clock::wall_now_ms();
    let request = json!(a.accept(COMPUTER, PLAN, now));
    rig.call(request.clone()).await.unwrap();
    let other = json!(b.accept(COMPUTER, PLAN, now));
    let other_reply = rig.call(other.clone()).await.unwrap();
    let path = rig.handler.consent_path().unwrap();
    let original = Record::read_only(&path).unwrap();
    rig.call(json!(EndRequest::new(EndWhat::DeviceKey(
        a.static_key.clone()
    ))))
    .await
    .unwrap();
    assert!(Record::read_only(&path).unwrap().devices[&a.fingerprint]
        .kept
        .is_none());
    assert_eq!(rig.call(other).await.unwrap(), other_reply);
    // Losing the retirement write must still leave the old enrollment unusable.
    original.save(&path).unwrap();
    rig.owner
        .update_approvers(|store| {
            store.confirm_approver_pairing(
                subc_protocol::approver::ApproverPairing::new(a.static_key.clone(), vec![]),
                now,
            )?;
            assert_eq!(
                store.offer_approver(a.key(), |_| false, now)?,
                ListedState::Taken
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(rig.call(a.start(PLAN)).await, Err(NOT_ACCEPTED.0.into()));
    assert_eq!(rig.call(request).await, Err(EXPIRED.0.into()));
    assert_eq!(
        rig.call(json!(a.accept(COMPUTER, PLAN, now + 1)))
            .await
            .unwrap()["accepted"],
        true
    );
}

#[tokio::test]
async fn update_consent_recovers_a_bad_record_without_accepting_an_earlier_statement() {
    let (rig, a, _) = rig().await;
    let path = rig.handler.consent_path().unwrap();
    disk::publish(&path, b"not JSON", |_| Ok(())).unwrap();
    let now = crate::clock::wall_now_ms();
    assert_eq!(
        rig.call(json!(a.accept(COMPUTER, PLAN, now - 60_000)))
            .await,
        Err(EXPIRED.0.into())
    );
    assert_eq!(
        std::fs::read(path.with_extension("json.old")).unwrap(),
        b"not JSON"
    );
    assert_eq!(
        rig.call(json!(a.accept(COMPUTER, PLAN, now + 60_000)))
            .await
            .unwrap()["accepted"],
        true
    );
}

#[cfg(unix)]
#[tokio::test]
async fn update_consent_recovers_a_link_without_touching_its_target() {
    let (rig, a, _) = rig().await;
    let path = rig.handler.consent_path().unwrap();
    let target = rig._root.path().join("not-the-record");
    std::fs::write(&target, b"untouched").unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let now = crate::clock::wall_now_ms();
    assert_eq!(
        rig.call(json!(a.accept(COMPUTER, PLAN, now - 1000))).await,
        Err(EXPIRED.0.into())
    );
    assert_eq!(
        std::fs::read_link(path.with_extension("json.old")).unwrap(),
        target
    );
    assert_eq!(std::fs::read(target).unwrap(), b"untouched");
}

#[tokio::test]
async fn update_consent_does_not_attribute_a_worker_journal_without_a_matching_service_receipt() {
    let (rig, a, _) = rig().await;
    let now = crate::clock::wall_now_ms();
    rig.call(json!(a.accept(COMPUTER, PLAN, now)))
        .await
        .unwrap();
    let root = rig._root.path();
    let id = update_runs::next_id(None, chrono::Utc::now()).unwrap();
    std::fs::create_dir(update_runs::folder(root)).unwrap();
    let first = json!({"type":"start", "at_ms": now, "plan_digest":PLAN,
        "run_id":id,"by":a.fingerprint,"issued_at_ms":now.to_string()});
    std::fs::write(update_runs::file(root, &id), format!("{first}\n")).unwrap();
    for (op, pointer) in [
        ("computer.read", "/updates/apply"),
        ("updates.status", "/apply"),
    ] {
        let response = rig.call(json!({"op":op})).await.unwrap();
        let apply = response.pointer(pointer).unwrap();
        assert_eq!(apply["run_id"], id);
        assert!(apply.get("by").is_none());
        assert!(apply.get("issued_at_ms").is_none());
    }
}

#[tokio::test]
async fn update_consent_failed_intent_no_longer_attributes_a_matching_journal() {
    let (rig, a, _) = rig().await;
    let now = crate::clock::wall_now_ms();
    rig.call(json!(a.accept(COMPUTER, PLAN, now)))
        .await
        .unwrap();
    let path = rig.handler.consent_path().unwrap();
    let mut record = Record::read_only(&path).unwrap();
    let device = record.device_mut(&a.fingerprint).unwrap();
    let id = update_runs::next_id(None, chrono::Utc::now()).unwrap();
    let approval = device.kept.as_mut().unwrap();
    approval.run_id = Some(id.clone());
    device.pending = Some(Started {
        run_id: id.clone(),
        approval: approval.clone(),
    });
    assert!(record.end_launch(&a.fingerprint, &id, false));
    record.save(&path).unwrap();
    let mut run =
        json!({"run_id":id,"by":a.fingerprint,"plan_digest":PLAN,"issued_at_ms":now.to_string()});
    attribute_run(Some(&path), &mut run);
    assert!(run.get("by").is_none());
    assert!(run.get("issued_at_ms").is_none());
}

#[tokio::test]
async fn update_consent_refuses_genuine_signatures_for_settings_and_presence() {
    use cortexkit_approval_statement::{presence, settings};
    let (rig, a, _) = rig().await;
    let now = crate::clock::wall_now_ms();
    let changed_settings = settings::Statement {
        computer: COMPUTER.into(),
        signer: settings::Signer::Paired {
            device_fingerprint: a.fingerprint.clone(),
            pairing_id: PAIRING.into(),
        },
        elicitation_id: "el_sample".into(),
        round: 0,
        base_revision: "1".into(),
        plan_digest: format!("sha256:{PLAN}"),
        approved: true,
        issued_at_ms: now,
    }
    .to_bytes();
    let verify_its_you = presence::Asked {
        question: presence::Question::Device {
            summary_sha256: &format!("sha256:{PLAN}"),
        },
        computer: COMPUTER,
        device_fingerprint: &a.fingerprint,
        pairing_id: PAIRING,
        request_id: "00000000000000000000000000000010",
        expires_at_ms: now + 60_000,
    }
    .statement(presence::Answer::Approve);
    for statement in [changed_settings, verify_its_you] {
        assert_eq!(
            rig.call(json!(a.sign(PLAN, &statement))).await,
            Err(BAD_APPROVAL.0.into())
        );
    }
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
    assert_eq!(rig.call(request).await, Err("asks_there".into()));
    let later = json!(a.accept(COMPUTER, PLAN, crate::clock::wall_now_ms() + 1));
    assert_eq!(rig.call(later).await, Err("asks_there".into()));
}

#[tokio::test]
async fn update_consent_computer_read_refuses_when_settings_are_unavailable() {
    let (mut rig, _, _) = rig().await;
    rig.handler.config_runtime = None;
    let read = rig.call(json!({"op":"computer.read"})).await.unwrap();
    assert_eq!(read["update_from_here"]["code"], "asks_there");
}

#[tokio::test]
async fn update_consent_intent_can_be_replied_to_concurrently_after_worker_records_it() {
    let (rig, a, b) = rig().await;
    let now = crate::clock::wall_now_ms();
    rig.call(json!(a.accept(COMPUTER, PLAN, now)))
        .await
        .unwrap();
    let path = rig.handler.consent_path().unwrap();
    rig.call(json!(b.accept(COMPUTER, PLAN, now)))
        .await
        .unwrap();
    let id = update_runs::next_id(None, chrono::Utc::now()).unwrap();
    let mut record = Record::read_only(&path).unwrap();
    let device = record.device_mut(&a.fingerprint).unwrap();
    let kept = device.kept.as_mut().unwrap();
    kept.run_id = Some(id.clone());
    device.pending = Some(Started {
        run_id: id.clone(),
        approval: kept.clone(),
    });
    record.save(&path).unwrap();
    // The intent is the only service-side write. Its detached worker records
    // the run before the service has had a chance to send the answer.
    let root = rig._root.path();
    std::fs::create_dir(update_runs::folder(root)).unwrap();
    let first = json!({"type":"start", "at_ms": now, "plan_digest":PLAN,
        "run_id":id,"by":a.fingerprint,"issued_at_ms":now.to_string()});
    let path_run = update_runs::file(root, &id);
    let mut writer = std::fs::File::create(path_run).unwrap();
    subc_os::hold_readable_lock(&writer).unwrap();
    use std::io::Write as _;
    writeln!(writer, "{first}").unwrap();
    let view = rig.call(json!({"op":"computer.read"})).await.unwrap();
    assert!(view["update_from_here"].get("approvals").is_none());
    assert_eq!(view["updates"]["apply"]["state"], "running");
    let error = json!({"type":"error", "at_ms":now + 1, "code":"plan_stale", "sentence":"Read the plan again."});
    let last = json!({"type":"end", "at_ms":now + 1, "exit_code":2, "upgrade":{"result":"nothing_changed"}});
    writeln!(writer, "{error}\n{last}").unwrap();
    drop(writer);
    let (first, second) = tokio::join!(rig.call(a.start(PLAN)), rig.call(a.start(PLAN)));
    let expected = json!({"op":START_OP,"plan_digest":PLAN,"run_id":id});
    assert_eq!(first.unwrap(), expected);
    assert_eq!(second.unwrap(), expected);
    assert_eq!(rig.call(b.start(PLAN)).await, Err(NOT_ACCEPTED.0.into()));
    assert_eq!(update_runs::ids(root).unwrap(), [id]);
    let apply = &rig.call(json!({"op":"computer.read"})).await.unwrap()["updates"]["apply"];
    assert_eq!(apply["state"], "failed");
    assert_eq!(apply["by"], a.fingerprint);
    assert_eq!(apply["issued_at_ms"], now.to_string());
    assert!(
        rig.call(json!({"op":"computer.read"})).await.unwrap()["update_from_here"]
            .get("approvals")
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
        "withdraw": {"request":WithdrawRequest::new(&device.fingerprint, PLAN),"reply":reply(WITHDRAW_OP,json!(WithdrawReply::new(true)))},
        "withdrawn_before_it_arrived": {
            "request":WithdrawRequest::new(&device.fingerprint, PLAN).with_issued_at_ms(SAMPLE_MS.to_string()),
            "reply":reply(WITHDRAW_OP,json!(WithdrawReply::new(true))), "delayed_accept":refusal(EXPIRED)
        },
        "nothing_to_withdraw": {"request":WithdrawRequest::new(&device.fingerprint, PLAN),"reply":reply(WITHDRAW_OP,json!(WithdrawReply::new(false)))},
        "refusals":{
            "not_detached":refusal(NOT_DETACHED), "not_an_approver":refusal(NOT_APPROVER),
            "approver_waiting":refusal(WAITING),
            "bad_approval":refusal(BAD_APPROVAL), "approval_expired":refusal(EXPIRED),
            "clocks_differ":refusal(CLOCKS),
            "not_accepted":refusal(NOT_ACCEPTED), "plan_stale":refusal(STALE),
        },
        "after_the_plan_changed":{
            "accept":refusal(STALE), "start":refusal(STALE),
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
