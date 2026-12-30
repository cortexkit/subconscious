use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_approval_statement::{presence, ApprovalKey as ParsedKey};
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use subc_protocol::{
    approver::{
        ApprovalProof, ApproverAlg, ApproverKey, ApproverKind, ListedState, TakeOverRequest,
        KEYS_V1,
    },
    session::{PresenceResult, PRESENCE_RESULT_CAPABILITY},
};

pub(in super::super) async fn result(rx: &mut mpsc::Receiver<OutboundFrame>) -> PresenceResult {
    let frame = receive(rx).await;
    assert_eq!(frame.header.ty, FrameType::Push);
    assert_eq!(
        (frame.header.channel, frame.header.epoch, frame.header.corr),
        (0, 0, 0)
    );
    let result: PresenceResult = serde_json::from_slice(&frame.body).unwrap();
    let wire = body(&frame);
    assert_eq!(
        wire.as_object().unwrap().len(),
        if result.counted { 4 } else { 5 }
    );
    assert_eq!(wire["op"], "presence.result");
    result
}

async fn expect_quiet(rx: &mut mpsc::Receiver<OutboundFrame>) {
    assert!(
        timeout_at(Instant::now() + Duration::from_millis(40), rx.recv())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn presence_result_requires_capability_and_follows_each_decision_once() {
    for (capable, outcome) in [
        (false, PresenceOutcome::Verified),
        (true, PresenceOutcome::Verified),
        (true, PresenceOutcome::Declined),
    ] {
        let (f, _) = phone_fixture(OperatorLimits::default());
        let caps = [
            Some(PRESENCE_REQUEST_CAPABILITY),
            capable.then_some(PRESENCE_RESULT_CAPABILITY),
        ];
        let mut relay = FakePhone::register_with(&f, caps.into_iter().flatten(), true).await;
        let mut asker = f.module("fixture", 43, "nonce").await;
        stamp_phone(&f, &asker);
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        let requested = relay.request().await;
        let mut response = PresenceReply::new(outcome, None);
        response.device = Some("ab".repeat(16));
        let reply = frame(FrameType::Response, requested.header.corr, json!(response));
        relay.reply(&f, reply.clone()).await;
        let decision = receive(&mut asker.rx).await;
        if outcome == PresenceOutcome::Verified {
            assert_eq!(body(&decision)["outcome"], "confirmed");
        } else {
            assert_reason(&decision, "person");
        }
        if capable {
            let result = result(&mut relay.rx).await;
            assert!(result.counted);
            assert_eq!(result.request_id, body(&requested)["request_id"]);
            assert_eq!(result.device, DEVICE);
        }
        relay.reply(&f, reply).await;
        expect_quiet(&mut relay.rx).await;
    }
}

#[tokio::test]
async fn presence_result_says_that_a_yes_came_after_the_question_was_withdrawn() {
    let (f, _) = phone_fixture(OperatorLimits::default());
    let mut relay = FakePhone::register_with(
        &f,
        [PRESENCE_REQUEST_CAPABILITY, PRESENCE_RESULT_CAPABILITY],
        true,
    )
    .await;
    let mut asker = f.module("fixture", 43, "nonce").await;
    stamp_phone(&f, &asker);
    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    let requested = relay.request().await;
    // The answer is accepted, but the withdrawal comes before the service has looked at it.
    f.forwarding
        .complete_module_control_rpc(
            relay.ctx.connection_id,
            requested.header.corr,
            Some("presence.request"),
            crate::forwarding::ModuleControlRpcOutcome::RawResponse(
                serde_json::to_vec(&PresenceReply::new(PresenceOutcome::Verified, None)).unwrap(),
            ),
        )
        .unwrap();
    assert!(f
        .forwarding
        .operator_confirms()
        .cancel(asker.ctx.connection_id, 7));
    assert_reason(&receive(&mut asker.rx).await, "caller_cancelled");
    let result = result(&mut relay.rx).await;
    assert!(!result.counted);
    assert_eq!(result.request_id, body(&requested)["request_id"]);
    assert_eq!(
        result.causes.unwrap().first().code,
        crate::causes::ANSWERED_ELSEWHERE.code
    );
    expect_quiet(&mut relay.rx).await;
}

#[tokio::test]
async fn presence_result_does_not_wait_for_a_full_or_closed_relay() {
    for closed in [false, true] {
        let (f, _) = phone_fixture(OperatorLimits::default());
        let mut relay = FakePhone::register_with(
            &f,
            [PRESENCE_REQUEST_CAPABILITY, PRESENCE_RESULT_CAPABILITY],
            true,
        )
        .await;
        let mut asker = f.module("fixture", 43, "nonce").await;
        stamp_phone(&f, &asker);
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        let requested = relay.request().await;
        let filler = frame(FrameType::Push, 0, json!({"op":"fixture.filler"}));
        let slots = relay.rx.capacity();
        assert!(slots > 0);
        if closed {
            relay.rx.close();
        } else {
            for _ in 0..slots {
                relay.ctx.egress.try_send(filler.clone()).unwrap();
            }
            assert!(relay.ctx.egress.try_send(filler.clone()).is_err());
        }
        relay
            .reply(
                &f,
                frame(
                    FrameType::Response,
                    requested.header.corr,
                    json!(PresenceReply::new(PresenceOutcome::Declined, None)),
                ),
            )
            .await;
        assert_reason(&receive(&mut asker.rx).await, "person");
        if !closed {
            for _ in 0..slots {
                assert_eq!(receive(&mut relay.rx).await.body, filler.body);
            }
            expect_quiet(&mut relay.rx).await;
        }
    }
}

#[tokio::test]
async fn presence_result_reports_waiting_unknown_and_invalid_proofs_as_uncounted() {
    let signer = SigningKey::from_slice(&[11; 32]).unwrap();
    let computer = "01".repeat(32);
    let pairing = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0:1";
    let device_key = "02".repeat(32);
    let device = proof::device_fingerprint(Some(&device_key)).unwrap();

    for (listed, valid, cause) in [
        (true, true, "approval_key_waits"),
        (false, true, "approval_key_unknown"),
        (true, false, "approval_proof_invalid"),
    ] {
        let mut f = Fixture::new(
            Arc::new(Immediate(ProviderResult::NoPresence)),
            OperatorLimits::default(),
        );
        let (_root, owner) = settings_fixture_with_owner(&mut f, &json!({}));
        let take_over = TakeOverRequest::new(computer.clone(), vec![]);
        owner
            .update_approvers(|store| {
                store.take_over_approvers(&serde_json::to_vec(&take_over).unwrap(), 1)
            })
            .unwrap();
        if listed {
            let key = paired_key(&signer, device_key.clone(), pairing);
            assert_eq!(
                owner.update_approvers(|store| store.offer_approver(key, |_| false, 2)),
                Ok(ListedState::Waits)
            );
        }
        let mut relay = FakePhone::register_with_ops(
            &f,
            [PRESENCE_REQUEST_CAPABILITY, PRESENCE_RESULT_CAPABILITY],
            true,
            Some(vec![KEYS_V1.into()]),
        )
        .await;
        let mut asker = f.module("fixture", 43, "nonce").await;
        stamp_phone(&f, &asker);
        f.forwarding
            .alter_operator_binding_for_test(asker.key, |binding| {
                binding.harness = format!("fed-phone:{device}");
            });
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        let requested = relay.request().await;
        let request: PresenceRequest = serde_json::from_slice(&requested.body).unwrap();
        let response = signed_yes(&request, &signer, &computer, pairing, valid);
        relay
            .reply(
                &f,
                frame(FrameType::Response, requested.header.corr, json!(response)),
            )
            .await;
        assert_unavailable(&receive(&mut asker.rx).await, cause);
        let result = result(&mut relay.rx).await;
        assert!(!result.counted, "{cause}");
        assert_eq!(result.request_id, request.request_id);
        assert_eq!(result.device, device);
        let causes = result.causes.unwrap();
        assert_eq!(causes.first().code, cause);
        assert_eq!(causes.first().module.as_deref(), Some("subc"));
    }
}

fn paired_key(signer: &SigningKey, device_key: String, pairing: &str) -> ApproverKey {
    ApproverKey::paired(
        ApproverKind::Phone,
        ApproverAlg::P256,
        URL_SAFE_NO_PAD.encode(signer.verifying_key().to_encoded_point(false).as_bytes()),
        device_key,
        pairing.into(),
        None,
    )
}

#[tokio::test]
async fn approver_question_excludes_the_waiting_device_and_reports_each_answered_leg_once() {
    let mut f = Fixture::new(
        Arc::new(Immediate(ProviderResult::NoPresence)),
        OperatorLimits::default(),
    );
    let (_root, owner) = settings_fixture_with_owner(&mut f, &json!({}));
    let computer = "01".repeat(32);
    let waiting_signer = SigningKey::from_slice(&[11; 32]).unwrap();
    let device_key = "02".repeat(32);
    let device = proof::device_fingerprint(Some(&device_key)).unwrap();
    let pairing = "waiting-pairing";
    let mut taken: Vec<_> = (3..=5)
        .map(|id| {
            let signer = SigningKey::from_slice(&[id; 32]).unwrap();
            paired_key(
                &signer,
                format!("{id:02x}").repeat(32),
                &format!("taken-pairing-{id}"),
            )
        })
        .collect();
    // Even another key that is already allowed on the same device cannot answer
    // the question of whether to let the waiting key approve.
    let other_key = SigningKey::from_slice(&[12; 32]).unwrap();
    taken.push(paired_key(&other_key, device_key.clone(), pairing));
    let take_over = TakeOverRequest::new(computer.clone(), taken);
    owner
        .update_approvers(|store| {
            store.take_over_approvers(&serde_json::to_vec(&take_over).unwrap(), 1)
        })
        .unwrap();
    let waiting = paired_key(&waiting_signer, device_key, pairing);
    assert_eq!(
        owner.update_approvers(|store| store.offer_approver(waiting, |_| false, 2)),
        Ok(ListedState::Waits)
    );

    let mut relay = FakePhone::register_with_ops(
        &f,
        [PRESENCE_REQUEST_CAPABILITY, PRESENCE_RESULT_CAPABILITY],
        true,
        Some(vec![KEYS_V1.into()]),
    )
    .await;
    let mut asker = f.module("fixture", 43, "nonce").await;
    stamp_phone(&f, &asker);
    f.forwarding
        .alter_operator_binding_for_test(asker.key, |binding| {
            binding.harness = format!("fed-phone:{device}");
        });
    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    let original = relay.request().await;
    let declined = PresenceReply::new(PresenceOutcome::Declined, None);
    let response = signed_yes(
        &serde_json::from_slice(&original.body).unwrap(),
        &waiting_signer,
        &computer,
        pairing,
        true,
    );
    relay
        .reply(
            &f,
            frame(FrameType::Response, original.header.corr, json!(response)),
        )
        .await;
    assert_unavailable(&receive(&mut asker.rx).await, "approval_key_waits");
    assert_eq!(
        result(&mut relay.rx).await.causes.unwrap().first().code,
        "approval_key_waits"
    );

    let offers = [
        relay.request().await,
        relay.request().await,
        relay.request().await,
    ];
    for offer in &offers {
        let request: PresenceRequest = serde_json::from_slice(&offer.body).unwrap();
        assert_ne!(request.device, device, "the waiting device was asked");
    }
    expect_quiet(&mut relay.rx).await;
    // Both replies reach the forwarding table before either can settle the race.
    for offer in &offers[..2] {
        assert!(matches!(
            f.forwarding
                .complete_module_control_rpc(
                    relay.ctx.connection_id,
                    offer.header.corr,
                    Some("presence.request"),
                    crate::forwarding::ModuleControlRpcOutcome::RawResponse(
                        serde_json::to_vec(&declined).unwrap()
                    ),
                )
                .unwrap(),
            crate::forwarding::ModuleControlRpcCompletion::Settled
        ));
    }
    let mut answered = std::collections::BTreeMap::new();
    let mut cancelled = None;
    for _ in 0..3 {
        let reply = receive(&mut relay.rx).await;
        match reply.header.ty {
            FrameType::Cancel => assert!(cancelled.replace(reply.header.corr).is_none()),
            FrameType::Push => {
                let result = serde_json::from_slice::<PresenceResult>(&reply.body).unwrap();
                assert!(answered.insert(result.request_id.clone(), result).is_none());
            }
            ty => panic!("expected a presence result or cancellation, got {ty:?}"),
        }
    }
    assert_eq!(cancelled, Some(offers[2].header.corr));
    assert_eq!(answered.len(), 2);
    assert_eq!(answered.values().filter(|result| result.counted).count(), 1);
    for offer in &offers[..2] {
        let request: PresenceRequest = serde_json::from_slice(&offer.body).unwrap();
        let result = &answered[&request.request_id];
        assert_eq!(result.device, request.device);
        if !result.counted {
            assert_eq!(
                result.causes.as_ref().unwrap().first().code,
                "answered_elsewhere"
            );
        }
    }
    expect_quiet(&mut relay.rx).await;
}

fn signed_yes(
    request: &PresenceRequest,
    signer: &SigningKey,
    computer: &str,
    pairing: &str,
    valid: bool,
) -> PresenceReply {
    let summary = subc_config::raw_digest(request.summary.as_bytes());
    let statement = presence::Asked {
        question: presence::Question::Device {
            summary_sha256: summary.as_str(),
        },
        computer,
        device_fingerprint: &request.device,
        pairing_id: pairing,
        request_id: &request.request_id,
        expires_at_ms: request.expires_at_ms,
    }
    .statement(presence::Answer::Approve);
    let signature: Signature = signer.sign(&statement);
    let signature = if valid {
        URL_SAFE_NO_PAD.encode(signature.to_der())
    } else {
        String::new()
    };
    let public = signer.verifying_key().to_encoded_point(false);
    let fingerprint = ParsedKey::parse(public.as_bytes()).unwrap().fingerprint();
    let mut reply = PresenceReply::new(PresenceOutcome::Verified, None);
    reply.proof = Some(ApprovalProof::new(
        URL_SAFE_NO_PAD.encode(statement),
        signature,
        fingerprint,
    ));
    reply
}
