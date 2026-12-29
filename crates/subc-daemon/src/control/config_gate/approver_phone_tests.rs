use super::*;
use crate::operator_confirm::{OperatorProvider, OperatorWithdraw, ProviderAnswer, ProviderResult};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_approval_statement::{presence, settings, ApprovalKey};
use p256::ecdsa::{signature::Signer as _, Signature, SigningKey};
use subc_protocol::{
    approver::*,
    session::{PresenceOutcome, PresenceReply, PresenceRequest},
};

fn public_key(signer: &SigningKey) -> (String, String) {
    let bytes = signer.verifying_key().to_encoded_point(false);
    (
        URL_SAFE_NO_PAD.encode(bytes.as_bytes()),
        ApprovalKey::parse(bytes.as_bytes()).unwrap().fingerprint(),
    )
}

fn signed(signer: &SigningKey, statement: &[u8]) -> ApprovalProof {
    let signature: Signature = signer.sign(statement);
    ApprovalProof::new(
        URL_SAFE_NO_PAD.encode(statement),
        URL_SAFE_NO_PAD.encode(signature.to_der()),
        public_key(signer).1,
    )
}

fn send(fixture: &Fixture, corr: u64, reply: impl serde::Serialize) {
    let frame = Frame::build(
        FrameType::Response,
        control_flags(),
        0,
        0,
        corr,
        serde_json::to_vec(&reply).unwrap(),
    )
    .unwrap();
    assert!(fixture
        .handler
        .handle_module_relay_response(PHONE, frame)
        .unwrap()
        .is_empty());
}

fn take_over(fixture: &Fixture, devices: Vec<ApproverKey>) {
    let request = TakeOverRequest::new("01".repeat(32), devices);
    fixture
        .owner
        .update_approvers(|store| {
            store.take_over_approvers(&serde_json::to_vec(&request).unwrap(), 1)
        })
        .unwrap();
}

fn offer(fixture: &Fixture, key: ApproverKey) {
    assert_eq!(
        fixture
            .owner
            .update_approvers(|store| store.offer_approver(key, |_| false, 2)),
        Ok(ListedState::Waits)
    );
}

fn yes(
    fixture: &Fixture,
    corr: u64,
    card: &ConsentRequest,
    signer: &SigningKey,
    who: settings::Signer,
) {
    let statement = settings::Statement {
        computer: "01".repeat(32),
        signer: who,
        elicitation_id: format!("el_{corr}"),
        round: 0,
        plan_digest: card.plan_digest.to_string(),
        base_revision: card.base_revision.to_string(),
        approved: true,
        issued_at_ms: crate::config_store::wall_time_ms(),
    };
    let mut reply = ConsentResponse::new(card, ConsentDecision::Approved);
    reply.proof = Some(signed(signer, &statement.to_bytes()));
    send(fixture, corr, reply);
}

struct LocalQuestion {
    shown: mpsc::UnboundedSender<String>,
    answer: std::sync::Mutex<std::sync::mpsc::Receiver<ProviderResult>>,
}

impl OperatorProvider for LocalQuestion {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        ProviderResult::Unavailable
    }

    fn ask(
        &self,
        text: &str,
        _: Option<&crate::operator_confirm::LocalProgram>,
        _: bool,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        let _ = self.shown.send(text.into());
        ProviderAnswer {
            result: self
                .answer
                .lock()
                .unwrap()
                .recv()
                .unwrap_or(ProviderResult::Unavailable),
            interactive: true,
        }
    }
}

fn local_question(
    fixture: &Fixture,
) -> (
    mpsc::UnboundedReceiver<String>,
    std::sync::mpsc::Sender<ProviderResult>,
) {
    let (shown, events) = mpsc::unbounded_channel();
    let (done, answer) = std::sync::mpsc::channel();
    fixture.handler.forwarding.operator_confirms().configure(
        Arc::new(LocalQuestion {
            shown,
            answer: answer.into(),
        }),
        Default::default(),
    );
    (events, done)
}

#[tokio::test]
async fn approver_phone_refiles_only_three_times_for_missing_proof_from_new_bridge() {
    let mut fixture = Fixture::build_with_proofs(false, false, None, None, false, true).await;
    let apply = fixture.card();
    let mut prior = 0;
    for turn in 0..=3 {
        let (corr, card) = fixture.request().await;
        assert!(corr > prior);
        assert_eq!(card.fresh_answer, turn != 0);
        assert!(card.replaces.is_none());
        fixture.answer(PHONE, corr, &card);
        prior = corr;
    }
    let error = apply.await.unwrap().unwrap_err();
    assert_eq!(error.code, "approval_proof_invalid");
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    assert!(fixture.frames.try_recv().is_err());
    fixture.stop().await;
}

#[tokio::test]
async fn approver_phone_holds_a_yes_until_an_interactive_local_yes_or_no() {
    for allow in [true, false] {
        let mut fixture = Fixture::build_with_proofs(false, false, None, None, false, true).await;
        let signer = SigningKey::from_slice(&[11; 32]).unwrap();
        let (public, fingerprint) = public_key(&signer);
        take_over(&fixture, vec![]);
        offer(
            &fixture,
            ApproverKey::own(ApproverKind::Local, ApproverAlg::P256, public),
        );
        let (mut shown, answer) = local_question(&fixture);
        let apply = fixture.card();
        let (corr, card) = fixture.request().await;
        yes(
            &fixture,
            corr,
            &card,
            &signer,
            settings::Signer::Local {
                key_fingerprint: fingerprint.clone(),
            },
        );
        let prompt = tokio::time::timeout(PHONE_CARD_BOUND, shown.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(prompt.contains(&fingerprint[..8]));
        assert!(prompt.contains("don’t approve it"));
        assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
        assert!(
            fixture.frames.try_recv().is_err(),
            "no refile while the key question is open"
        );
        answer
            .send(if allow {
                ProviderResult::Approved
            } else {
                ProviderResult::Declined
            })
            .unwrap();
        if allow {
            assert!(matches!(
                apply.await.unwrap().unwrap(),
                ConfigControlResponse::Applied { generation: 2, .. }
            ));
            assert_eq!(
                fixture.owner.read_approvers().unwrap().keys[&fingerprint].state,
                ListedState::Taken
            );
        } else {
            let (fresh, card) = fixture.request().await;
            assert!(card.fresh_answer);
            assert_ne!(fresh, corr);
            send(
                &fixture,
                fresh,
                ConsentResponse::new(&card, ConsentDecision::Declined),
            );
            assert!(apply.await.unwrap().is_err());
            assert!(!fixture
                .owner
                .read_approvers()
                .unwrap()
                .keys
                .contains_key(&fingerprint));
        }
        fixture.stop().await;
    }
}

#[tokio::test]
async fn approver_phone_question_asks_only_taken_device_and_requires_its_proof() {
    for correct in [true, false] {
        let mut fixture = Fixture::build_with_proofs(false, false, None, None, false, true).await;
        let waiting_signer = SigningKey::from_slice(&[11; 32]).unwrap();
        let answering_signer = SigningKey::from_slice(&[12; 32]).unwrap();
        let (waiting_public, waiting_key) = public_key(&waiting_signer);
        let (answering_public, _) = public_key(&answering_signer);
        let route = |byte: u8| subc_config::raw_digest(&[byte; 32]).as_str()[7..39].to_owned();
        take_over(
            &fixture,
            vec![ApproverKey::paired(
                ApproverKind::Phone,
                ApproverAlg::P256,
                answering_public,
                "03".repeat(32),
                "taken-pairing".into(),
                None,
            )],
        );
        offer(
            &fixture,
            ApproverKey::paired(
                ApproverKind::Phone,
                ApproverAlg::P256,
                waiting_public,
                "02".repeat(32),
                "waiting-pairing".into(),
                Some("Waiting Phone".into()),
            ),
        );
        let apply = fixture.card();
        let (corr, card) = fixture.request().await;
        yes(
            &fixture,
            corr,
            &card,
            &waiting_signer,
            settings::Signer::Paired {
                device_fingerprint: route(2),
                pairing_id: "waiting-pairing".into(),
            },
        );
        let outbound = tokio::time::timeout(PHONE_CARD_BOUND, fixture.frames.recv())
            .await
            .unwrap()
            .unwrap();
        let request: PresenceRequest = serde_json::from_slice(&outbound.frame.body).unwrap();
        assert_eq!(request.device, route(3));
        assert!(request.summary.contains("Waiting Phone"));
        let digest = subc_config::raw_digest(request.summary.as_bytes());
        let statement = presence::Asked {
            question: presence::Question::Device {
                summary_sha256: digest.as_str(),
            },
            computer: &"01".repeat(32),
            device_fingerprint: &request.device,
            pairing_id: "taken-pairing",
            request_id: &request.request_id,
            expires_at_ms: request.expires_at_ms,
        }
        .statement(presence::Answer::Approve);
        let mut reply = PresenceReply::new(PresenceOutcome::Verified, None);
        reply.proof = Some(signed(
            if correct {
                &answering_signer
            } else {
                &waiting_signer
            },
            &statement,
        ));
        send(&fixture, outbound.frame.header.corr, reply);
        if correct {
            assert!(matches!(
                apply.await.unwrap().unwrap(),
                ConfigControlResponse::Applied { generation: 2, .. }
            ));
            assert_eq!(
                fixture.owner.read_approvers().unwrap().keys[&waiting_key].state,
                ListedState::Taken
            );
        } else {
            let (fresh, card) = fixture.request().await;
            assert!(card.fresh_answer);
            send(
                &fixture,
                fresh,
                ConsentResponse::new(&card, ConsentDecision::Declined),
            );
            assert!(apply.await.unwrap().is_err());
            assert_eq!(
                fixture.owner.read_approvers().unwrap().keys[&waiting_key].state,
                ListedState::Waits
            );
        }
        fixture.stop().await;
    }
}

#[tokio::test]
async fn approver_phone_two_held_cards_share_a_question_but_keep_their_own_deadlines() {
    let mut fixture = Fixture::build_with_proofs(false, false, None, None, false, true).await;
    let signer = SigningKey::from_slice(&[11; 32]).unwrap();
    let (public, fingerprint) = public_key(&signer);
    take_over(&fixture, vec![]);
    offer(
        &fixture,
        ApproverKey::own(ApproverKind::Local, ApproverAlg::P256, public),
    );
    let facts = fixture
        .handler
        .config_approval_facts(&RouteCtx {
            connection_id: CALLER,
            egress: crate::FrameSink::new(mpsc::channel(1).0),
        })
        .await;
    let (mut shown, allow) = local_question(&fixture);
    let request = |deadline| {
        let ApprovalChallenge::Phone {
            attempt, request, ..
        } = fixture
            .owner
            .begin_approval(&fixture.plan.digest, &facts)
            .unwrap()
        else {
            panic!("expected a settings card");
        };
        let handler = fixture.handler.clone();
        let owner = fixture.owner.clone();
        tokio::spawn(async move {
            let result = handler
                .config_phone_rpc(&owner, attempt, PHONE, Some(deadline), &request, None)
                .await;
            owner.cancel_approval(attempt);
            result
        })
    };
    let now = tokio::time::Instant::now();
    let expire = now + Duration::from_secs(30);
    let first = request(expire);
    let second = request(now + Duration::from_secs(90));
    let (a, first_card) = fixture.request().await;
    let (b, second_card) = fixture.request().await;
    for (corr, card) in [(a, first_card), (b, second_card)] {
        yes(
            &fixture,
            corr,
            &card,
            &signer,
            settings::Signer::Local {
                key_fingerprint: fingerprint.clone(),
            },
        );
    }
    assert!(tokio::time::timeout(PHONE_CARD_BOUND, shown.recv())
        .await
        .unwrap()
        .is_some());
    // Both exchanges are holding their answers. Advance only the shorter deadline.
    tokio::time::pause();
    tokio::time::advance(
        expire.saturating_duration_since(tokio::time::Instant::now()) + Duration::from_secs(1),
    )
    .await;
    // The local provider is still blocked, so the clock cannot advance on its own.
    tokio::time::resume();
    let expired = tokio::time::timeout(PHONE_CARD_BOUND, first)
        .await
        .expect("the first exchange must reach its deadline")
        .unwrap()
        .unwrap();
    assert!(matches!(
        expired,
        ApprovalReply::Phone { response: None, .. }
    ));
    assert!(!second.is_finished());
    allow.send(ProviderResult::Approved).unwrap();
    assert!(matches!(
        tokio::time::timeout(PHONE_CARD_BOUND, second)
            .await
            .expect("the second exchange must receive the held yes")
            .unwrap()
            .unwrap(),
        ApprovalReply::Phone {
            response: Some(_),
            ..
        }
    ));
    assert!(shown.try_recv().is_err());
    fixture.stop().await;
}
