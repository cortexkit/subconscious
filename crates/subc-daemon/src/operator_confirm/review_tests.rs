use super::*;
use crate::operator_confirm::review::{
    PairedReviewDecision, ReviewEnded, ReviewEvent, ReviewPress, ReviewPromptRefused, ReviewSurface,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

const SUMMARY: &str = "Review the private fixture changes";
const DEVICE: &str = "0123456789abcdef0123456789abcdef";

fn document() -> Value {
    json!({"format":"operator-review/v1", "title":SUMMARY, "sections":[
        {"heading":"Changes", "entries":[{"label":"Fixture setting"}]}
    ]})
}

fn request(module: &Module, review: Option<Value>, summary: Value) -> Value {
    let mut body = json!({"op":"operator.confirm", "route_channel":module.key.channel,
        "route_epoch":module.epoch, "kind":"operation", "operation":"reset", "summary":summary});
    if let Some(review) = review {
        body["review"] = review;
    }
    body
}

async fn send(f: &Fixture, module: &Module, corr: u64, body: Value) -> Vec<Frame> {
    f.handler
        .handle_control_frame(&module.ctx, frame(FrameType::Request, corr, body))
        .await
        .unwrap()
}

struct CountPrompts(Arc<AtomicUsize>);

impl OperatorProvider for CountPrompts {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.0.fetch_add(1, Ordering::SeqCst);
        ProviderResult::Approved
    }
}

fn desktop(id: u64) -> ReviewSurface {
    ReviewSurface::Desktop {
        connection: ConnectionId::new(id),
        watch: 1,
    }
}

fn paired() -> ReviewSurface {
    ReviewSurface::Paired {
        connection: ConnectionId::new(95),
        local: true,
        device: true,
    }
}

fn register(
    confirms: &OperatorConfirms,
    surface: ReviewSurface,
) -> mpsc::UnboundedReceiver<ReviewEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    assert!(confirms
        .register_review_surface(surface, tx)
        .unwrap()
        .is_empty());
    rx
}

async fn next_event(events: &mut mpsc::UnboundedReceiver<ReviewEvent>) -> ReviewEvent {
    tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn opened(events: &mut mpsc::UnboundedReceiver<ReviewEvent>) -> String {
    let ReviewEvent::Open { request_id } = next_event(events).await else {
        panic!("expected review offer")
    };
    request_id
}

async fn assert_ended(
    events: &mut mpsc::UnboundedReceiver<ReviewEvent>,
    id: &str,
    expected: ReviewEnded,
) {
    let ReviewEvent::Ended { request_id, reason } = next_event(events).await else {
        panic!("expected review end")
    };
    assert_eq!(request_id, id);
    assert_eq!(reason, expected);
}

#[tokio::test]
async fn valid_review_never_takes_the_routine_operation_shortcut() {
    let prompts = Arc::new(AtomicUsize::new(0));
    let mut f = Fixture::new(
        Arc::new(CountPrompts(prompts.clone())),
        OperatorLimits::default(),
    );
    let root = settings_fixture(&mut f, &json!({"routine_actions":"no_prompt"}));
    f.handler = Arc::new(
        (*f.handler)
            .clone()
            .with_activity_ledger(root.path(), "review".into()),
    );
    let mut module = f
        .module_with_routine_operations(
            "review-fixture",
            51,
            "nonce",
            Some("Review Fixture"),
            Some(vec!["reset".into()]),
            Some(vec!["reset".into()]),
        )
        .await;
    f.forwarding
        .inject_operator_principal(module.key, Principal::Direct);
    let confirms = f.forwarding.operator_confirms();
    let (logs, _guard) = crate::test_logs::start_capture("subc_daemon::operator_confirm");

    assert!(send(
        &f,
        &module,
        2,
        request(&module, Some(document()), json!(SUMMARY))
    )
    .await
    .is_empty());
    let refused = receive(&mut module.rx).await;
    assert_eq!(
        refused.header.ty,
        FrameType::Error,
        "a review cannot shortcut-confirm"
    );
    assert_reason(&refused, "review_unsupported");
    assert!(!format!("{:?}", logs.lock().unwrap()).contains(SUMMARY));
    assert!(confirms.lock().modules.is_empty());

    assert!(send(
        &f,
        &module,
        3,
        request(&module, None, json!("Legacy control"))
    )
    .await
    .is_empty());
    let confirmed = receive(&mut module.rx).await;
    assert_eq!(body(&confirmed)["outcome"], "confirmed");
    assert!(body(&confirmed).get("request_id").is_none());
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn raw_review_validation_stops_before_summary_shortcut_or_surface() {
    check_raw_review_validation("prompt", 1).await;
    check_raw_review_validation("no_prompt", 0).await;
}

#[tokio::test]
async fn review_ingress_requires_current_launch_nonce() {
    check_review_nonce_refusal(NonceGate::Ingress).await;
}

#[tokio::test]
async fn review_admission_requires_proven_launch_nonce() {
    check_review_nonce_refusal(NonceGate::Admission).await;
}

#[derive(Clone, Copy)]
enum NonceGate {
    Ingress,
    Admission,
}

async fn check_review_nonce_refusal(gate: NonceGate) {
    use crate::{activity::ActivityLedger, operator_confirm::review::SensitiveReview};

    const MODULE_ID: &str = "review-fixture";
    const CORR: u64 = 10;
    let root = cortexkit_test_support::ScratchDir::new("review-nonce");
    let prompts = Arc::new(AtomicUsize::new(0));
    let mut f = Fixture::new(
        Arc::new(CountPrompts(prompts.clone())),
        OperatorLimits::default(),
    );
    let registry = Arc::new(Registry::default());
    f.handler = Arc::new(
        ControlHandler::with_forwarding(registry.clone(), f.forwarding.clone())
            .with_supervisor(f.supervisor.clone())
            .with_activity_ledger(root.path(), "review-nonce".into()),
    );
    let mut module = f.module(MODULE_ID, 51, "original-fixture-nonce").await;
    f.forwarding
        .inject_operator_principal(module.key, Principal::Direct);
    let confirms = f.forwarding.operator_confirms();
    let mut events = register(&confirms, desktop(71));
    let (_relay, mut offers) = register_validation_relay(&f).await;
    let raw = request(&module, Some(document()), json!(SUMMARY));
    let ledger = matches!(gate, NonceGate::Admission).then(|| {
        ActivityLedger::open(
            root.join("direct-activity.jsonl"),
            "direct-admission".into(),
        )
    });

    let replies = match gate {
        NonceGate::Ingress => {
            // Supersede the nonce without dropping the live registration or route.
            f.supervisor
                .set_spawn_nonce(MODULE_ID, "current-fixture-nonce".into());
            assert!(registry
                .get_module_by_connection(module.ctx.connection_id)
                .unwrap()
                .is_some());
            send(&f, &module, CORR, raw).await
        }
        NonceGate::Admission => {
            let frame = frame(FrameType::Request, CORR, raw);
            f.forwarding
                .with_operator_route(
                    module.ctx.connection_id,
                    module.key.channel,
                    module.epoch,
                    |binding| {
                        let binding = binding.expect("the request uses a live route");
                        assert!(matches!(binding.principal, Principal::Direct));
                        confirms.admit_review(
                            &module.ctx,
                            &frame,
                            SensitiveReview::classify(&frame.body).unwrap(),
                            MODULE_ID,
                            false,
                            Some(binding),
                            false,
                            PromptNames::new(MODULE_ID, None, None),
                            &f.forwarding,
                            &registry,
                            ledger.as_ref(),
                        )
                    },
                )
                .unwrap()
        }
    };
    let [refusal] = replies.as_slice() else {
        panic!(
            "expected one synchronous nonce refusal, got {} replies",
            replies.len()
        );
    };
    assert_eq!(
        (refusal.header.ty, refusal.header.corr),
        (FrameType::Error, CORR)
    );
    assert_eq!(
        body(refusal)["code"],
        error_codes::OPERATOR_REQUEST_NOT_PERMITTED
    );

    let query = json!({"op":"activity.query", "limit":10});
    if let Some(ledger) = ledger {
        let result = ledger
            .query(serde_json::from_value(query).unwrap())
            .await
            .unwrap();
        assert!(result.entries.is_empty());
    } else {
        let (reader, _egress) = ctx(72, 8);
        let result = f
            .handler
            .handle_control_frame(&reader, frame(FrameType::Request, 1, query))
            .await
            .unwrap();
        assert_eq!(result[0].header.ty, FrameType::Response);
        assert_eq!(body(&result[0])["entries"], json!([]));
    }
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
    assert!(matches!(
        events.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        offers.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        module.rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(confirms.lock().modules.is_empty());
}

struct ValidationCase {
    name: &'static str,
    edit: fn(&mut Value),
    code: &'static str,
    detail: Option<(&'static str, &'static str)>,
}

fn validation_cases() -> Vec<ValidationCase> {
    const ENTRY: &str = "review.sections[0].entries[0]";
    const DETAIL: &str = "review.sections[0].entries[0].detail";
    let review = |name, edit, reason, path| ValidationCase {
        name,
        edit,
        code: "operator_review_invalid",
        detail: Some((reason, path)),
    };
    vec![
        review(
            "null-review",
            |raw| raw["review"] = Value::Null,
            "type_invalid",
            "review",
        ),
        ValidationCase {
            name: "permission-before-route-and-shape",
            edit: |raw| {
                raw["route_epoch"] =
                    json!((raw["route_epoch"].as_u64().unwrap() as u32).wrapping_add(1));
                raw["operation"] = json!("not-declared");
                raw["review"] = Value::Null;
            },
            code: "operator_request_not_permitted",
            detail: None,
        },
        ValidationCase {
            name: "terminal-refusal-before-shape",
            edit: |raw| {
                raw["operation"] = json!("not-declared");
                raw["review"] = Value::Null;
            },
            code: "dangerous_from_terminal",
            detail: None,
        },
        review(
            "array-review",
            |raw| raw["review"] = json!([raw["summary"]]),
            "type_invalid",
            "review",
        ),
        review(
            "null-detail",
            |raw| raw["review"]["sections"][0]["entries"][0]["detail"] = Value::Null,
            "type_invalid",
            DETAIL,
        ),
        review(
            "empty-detail",
            |raw| raw["review"]["sections"][0]["entries"][0]["detail"] = json!(""),
            "text_invalid",
            DETAIL,
        ),
        review(
            "unknown-entry-member",
            |raw| {
                let key = raw["summary"].as_str().unwrap().to_owned();
                raw["review"]["sections"][0]["entries"][0][&key] = json!(true);
            },
            "unknown_member",
            ENTRY,
        ),
        review(
            "shape-before-format-and-summary",
            |raw| {
                raw["review"]["sections"][0]["entries"][0]["detail"] = Value::Null;
                raw["review"]["format"] = json!("other-format");
                raw["summary"] = json!({"invalid": raw["summary"]});
            },
            "type_invalid",
            DETAIL,
        ),
        review(
            "format-before-summary",
            |raw| {
                raw["review"]["format"] = raw["summary"].clone();
                raw["summary"] = json!({"invalid": raw["summary"]});
            },
            "format",
            "review.format",
        ),
        ValidationCase {
            name: "summary-before-mismatch-and-counts",
            edit: |raw| {
                raw["summary"] = Value::Null;
                raw["review"]["sections"] = json!([]);
            },
            code: "operator_summary_invalid",
            detail: None,
        },
        review(
            "mismatch-before-counts",
            |raw| {
                raw["review"]["title"] = json!("Different title");
                raw["review"]["sections"] = json!([]);
            },
            "summary_mismatch",
            "review.title",
        ),
        review(
            "counts-before-text",
            |raw| {
                raw["review"]["sections"] = json!(vec![json!({"heading":"", "entries":[]}); 65]);
            },
            "too_many_sections",
            "review.sections",
        ),
        review(
            "text-in-document-order",
            |raw| {
                let entry = &mut raw["review"]["sections"][0]["entries"][0];
                entry["label"] = json!("x".repeat(1025));
                entry["detail"] = json!("");
            },
            "text_too_long",
            "review.sections[0].entries[0].label",
        ),
    ]
}

async fn check_raw_review_validation(routine_actions: &str, legacy_prompts: usize) {
    let prompts = Arc::new(AtomicUsize::new(0));
    let mut f = Fixture::new(
        Arc::new(CountPrompts(prompts.clone())),
        OperatorLimits::default(),
    );
    let root = settings_fixture(
        &mut f,
        &json!({"routine_actions":routine_actions, "dangerous_from_terminal":"refuse"}),
    );
    f.handler = Arc::new(
        (*f.handler)
            .clone()
            .with_activity_ledger(root.path(), "validation".into()),
    );
    let mut module = f
        .module_with_routine_operations(
            "review-fixture",
            51,
            "nonce",
            Some("Review Fixture"),
            Some(vec!["reset".into()]),
            Some(vec!["reset".into()]),
        )
        .await;
    f.forwarding
        .inject_operator_principal(module.key, Principal::Direct);
    let confirms = f.forwarding.operator_confirms();
    let surface = desktop(71);
    let mut events = register(&confirms, surface);
    let (relay, mut offers) = register_validation_relay(&f).await;
    let (reader, mut activity) = ctx(72, 8);
    assert!(f
        .handler
        .handle_control_frame(
            &reader,
            frame(FrameType::Request, 1, json!({"op":"activity.subscribe"})),
        )
        .await
        .unwrap()
        .is_empty());

    let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::TRACE);
    for (i, case) in validation_cases().into_iter().enumerate() {
        let sentinel = format!("PRIVATE-REVIEW-{}", case.name);
        let mut review = document();
        review["title"] = json!(sentinel);
        let mut raw = request(&module, Some(review), json!(sentinel));
        (case.edit)(&mut raw);
        let corr = 100 + i as u64;
        let replies = send(&f, &module, corr, raw).await;
        let label = format!("{routine_actions}: {}", case.name);
        assert_eq!(replies.len(), 1, "{label}: expected an immediate refusal");
        let reply = &replies[0];
        assert_eq!(
            (reply.header.ty, reply.header.corr),
            (FrameType::Error, corr),
            "{label}"
        );
        assert!(
            !std::str::from_utf8(&reply.body)
                .unwrap()
                .contains(&sentinel),
            "{label}: leaked text"
        );
        let mut refusal = body(reply);
        assert_eq!(refusal["code"], case.code, "{label}");
        // The others are faults between programs, which nobody has to translate.
        if case.code == "dangerous_from_terminal" {
            refusal = crate::causes::tests::without_cause(refusal, "verify_only_in_app");
        }
        match case.detail {
            Some((reason, path)) => {
                assert_eq!(
                    refusal["detail"],
                    json!({"reason":reason, "path":path}),
                    "{label}"
                );
            }
            None => assert!(refusal.get("detail").is_none(), "{label}"),
        }
        assert!(confirms.lock().modules.is_empty(), "{label}: admitted");
    }

    assert!(matches!(
        events.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        offers.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        activity.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        module.rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(prompts.load(Ordering::SeqCst), 0);

    assert_detail_may_be_omitted(&f, &module, &relay, &mut offers, surface, &mut events).await;
    let confirmed = receive(&mut module.rx).await;
    assert_eq!(confirmed.header.corr, 200);
    assert_eq!(body(&confirmed)["answered_on"], "paired_device");
    let recorded = body(&receive(&mut activity).await);
    assert_eq!(
        recorded["entry"]["details"]["request_id"],
        body(&confirmed)["request_id"]
    );
    assert_eq!(recorded["entry"]["details"]["outcome"], "approved");
    let ledger = std::fs::read_to_string(root.join("activity.jsonl")).unwrap();
    assert_eq!(
        ledger.lines().count(),
        1,
        "only the valid review is recorded"
    );
    assert!(!ledger.contains("PRIVATE-REVIEW-"));
    assert_eq!(prompts.load(Ordering::SeqCst), 0);

    confirms.close_review_surface(surface);
    f.handler.cleanup_connection(relay.connection_id).unwrap();
    assert!(send(
        &f,
        &module,
        201,
        request(&module, None, json!("Legacy control"))
    )
    .await
    .is_empty());
    let legacy = receive(&mut module.rx).await;
    assert_eq!(
        (legacy.header.ty, legacy.header.corr),
        (FrameType::Response, 201)
    );
    assert_eq!(
        body(&legacy),
        json!({"op":"operator.confirm", "outcome":"confirmed"})
    );
    assert_eq!(prompts.load(Ordering::SeqCst), legacy_prompts);
    let log = crate::router::test_log::captured_logs(&logs);
    assert!(
        log.contains("operator_confirm_audit"),
        "the capture must see confirmation logs"
    );
    assert!(!log.contains("PRIVATE-REVIEW-"));
}

async fn register_validation_relay(f: &Fixture) -> (RouteCtx, mpsc::Receiver<OutboundFrame>) {
    use subc_protocol::{
        manifest::CapabilityDeclarations,
        session::{ANY_DEVICE_PRESENCE_CAPABILITY, PRESENCE_REQUEST_REVIEW_CAPABILITY},
    };

    let (relay, mut offers) = ctx(73, 8);
    let nonce = "fixture-relay-nonce";
    f.supervisor.set_reserved_nonce("callosum", nonce.into());
    let mut manifest = ModuleManifest::builder("callosum", "0.1.0")
        .protocol_ver(PROTOCOL_VERSION)
        .capabilities(Some(CapabilityDeclarations {
            provides: vec![
                ANY_DEVICE_PRESENCE_CAPABILITY.into(),
                PRESENCE_REQUEST_REVIEW_CAPABILITY.into(),
            ],
            requires: vec![],
            must_never_reach: vec![],
        }))
        .build();
    manifest.ready = Some(true);
    let hello = ModuleHelloBody {
        manifest,
        protocol_ver: PROTOCOL_VERSION,
        launch_nonce: Some(nonce.into()),
        module_capabilities: None,
        control_ops: None,
        resume_token: None,
    };
    assert!(f
        .handler
        .handle_control_frame(&relay, frame(FrameType::Hello, 1, json!(hello)))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(receive(&mut offers).await.header.ty, FrameType::HelloAck);
    f.forwarding.cutover_candidate("callosum").unwrap();
    (relay, offers)
}

async fn assert_detail_may_be_omitted(
    f: &Fixture,
    module: &Module,
    relay: &RouteCtx,
    offers: &mut mpsc::Receiver<OutboundFrame>,
    surface: ReviewSurface,
    events: &mut mpsc::UnboundedReceiver<ReviewEvent>,
) {
    use subc_protocol::operator_review::verify_canonical_review;

    // The same declared operation must reach both surfaces when detail is absent.
    assert!(send(
        f,
        module,
        200,
        request(module, Some(document()), json!(SUMMARY))
    )
    .await
    .is_empty());
    let confirms = f.forwarding.operator_confirms();
    let id = opened(events).await;
    let (digest, _) = offer(&confirms, surface, &id);
    let offer_frame = receive(offers).await;
    assert_eq!(offer_frame.header.ty, FrameType::Request);
    let paired = body(&offer_frame);
    assert_eq!(paired["op"], "presence.request");
    assert_eq!(paired["request_id"], id);
    assert_eq!(paired["review_digest"], digest);
    let verified = verify_canonical_review(
        paired["review"].as_str().unwrap(),
        &digest,
        &id,
        paired["expires_at_ms"].as_u64().unwrap(),
        SUMMARY,
    )
    .unwrap();
    assert_eq!(verified.review.sections[0].entries[0].detail, None);

    assert!(f
        .handler
        .handle_control_frame(
            relay,
            frame(
                FrameType::Response,
                offer_frame.header.corr,
                json!({
                    "op":"presence.review_answer", "outcome":"verified", "device":DEVICE,
                    "request_id":id, "review_digest":digest,
                })
            ),
        )
        .await
        .unwrap()
        .is_empty());
    assert_ended(events, &id, ReviewEnded::Answered).await;
}

fn offer(
    confirms: &Arc<OperatorConfirms>,
    surface: ReviewSurface,
    id: &str,
) -> (String, Option<u64>) {
    let mut result = None;
    assert!(confirms.offer_review(surface, id, |review, attempt| {
        assert_eq!(review.summary, SUMMARY);
        result = Some((review.canonical.digest().to_owned(), attempt));
        true
    }));
    result.unwrap()
}

#[tokio::test]
async fn paired_winner_invalidates_prompt_but_slot_is_held_until_provider_returns() {
    let (provider, mut prompts) =
        Controlled::new(ProviderResult::Approved, false, true, Duration::ZERO);
    let mut f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
    let dir = cortexkit_test_support::ScratchDir::new("review-ledger");
    f.handler = Arc::new(
        (*f.handler)
            .clone()
            .with_activity_ledger(dir.path(), "review".into()),
    );
    let mut asker = f.module("review-fixture", 51, "nonce").await;
    let mut next = f.module("next-fixture", 52, "nonce").await;
    let (reader, mut activity) = ctx(53, 8);
    assert!(f
        .handler
        .handle_control_frame(
            &reader,
            frame(FrameType::Request, 1, json!({"op":"activity.subscribe"}))
        )
        .await
        .unwrap()
        .is_empty());
    let confirms = f.forwarding.operator_confirms();
    let mut desktop_events = register(&confirms, desktop(71));
    let mut paired_events = register(&confirms, paired());
    assert!(send(
        &f,
        &asker,
        3,
        request(&asker, Some(document()), json!(SUMMARY))
    )
    .await
    .is_empty());
    let id = opened(&mut desktop_events).await;
    assert_eq!(opened(&mut paired_events).await, id);
    let (digest, _) = offer(&confirms, desktop(71), &id);
    let (paired_digest, paired_attempt) = offer(&confirms, paired(), &id);
    assert_eq!(paired_digest, digest);
    let press = confirms
        .begin_desktop_review(desktop(71), &id, &digest)
        .unwrap();
    let attempt = press.attempt;
    let prompt = press.prompt.run(press.text.clone());
    assert_eq!(event(&mut prompts).await, Event::Shown(press.text));

    assert!(confirms.finish_paired_review(
        paired(),
        &id,
        paired_attempt.unwrap(),
        Some(PairedReviewDecision {
            request_id: &id,
            digest: &digest,
            device: DEVICE,
            approve: true,
        })
    ));
    assert_ended(&mut desktop_events, &id, ReviewEnded::Answered).await;
    assert_ended(&mut paired_events, &id, ReviewEnded::Answered).await;
    assert_eq!(
        event(&mut prompts).await,
        Event::Withdraw("review_closed".into())
    );
    let reply = receive(&mut asker.rx).await;
    assert_eq!(reply.header.corr, 3);
    assert_eq!(
        body(&reply),
        json!({"op":"operator.confirm", "outcome":"confirmed", "request_id":id,
        "review_digest":digest,"answered_on":"paired_device","device":DEVICE})
    );
    let recorded = receive(&mut activity).await;
    let entry = &body(&recorded)["entry"];
    assert_eq!(entry["kind"], "operator_confirm_outcome");
    assert_eq!(
        entry["details"],
        json!({"request_id":id,"asked_by":"review-fixture","outcome":"approved",
        "answered_on":"paired_device","device":DEVICE,"review_digest":digest,"sections":1,"entries":1})
    );
    assert!(!entry.to_string().contains(SUMMARY));

    assert!(send(
        &f,
        &next,
        7,
        request(&next, Some(document()), json!(SUMMARY))
    )
    .await
    .is_empty());
    let next_id = opened(&mut desktop_events).await;
    let (next_digest, _) = offer(&confirms, desktop(71), &next_id);
    assert_eq!(
        confirms
            .begin_desktop_review(desktop(71), &next_id, &next_digest)
            .err(),
        Some(ReviewPress::Busy)
    );
    assert_eq!(
        confirms.reserve_review_prompt(ConnectionId::new(71)).err(),
        Some(ReviewPromptRefused::Busy)
    );
    provider.release();
    assert_eq!(prompt.await.unwrap(), ProviderResult::Approved);
    assert_eq!(
        confirms.finish_desktop_review(desktop(71), &id, &digest, attempt, true),
        Err(ReviewPress::NotOpen)
    );
    assert!(asker.rx.try_recv().is_err());
    assert!(activity.try_recv().is_err());

    let press = confirms
        .begin_desktop_review(desktop(71), &next_id, &next_digest)
        .unwrap();
    assert_eq!(
        press.prompt.run(press.text).await.unwrap(),
        ProviderResult::Approved
    );
    assert_eq!(
        confirms.finish_desktop_review(desktop(71), &next_id, &next_digest, press.attempt, true),
        Ok(())
    );
    assert_eq!(body(&receive(&mut next.rx).await)["answered_on"], "desktop");
}

#[tokio::test]
async fn a_delivered_review_survives_failed_legs_and_can_be_reopened() {
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Unavailable)),
        OperatorLimits::default(),
    );
    let mut module = f.module("review-fixture", 51, "nonce").await;
    let confirms = f.forwarding.operator_confirms();
    confirms.lock().stuck = Some(StuckPrompt::for_test());
    let mut desktop_events = register(&confirms, desktop(71));
    let mut paired_events = register(&confirms, paired());
    assert!(send(
        &f,
        &module,
        2,
        request(&module, Some(document()), json!(SUMMARY))
    )
    .await
    .is_empty());
    let id = opened(&mut desktop_events).await;
    assert_eq!(opened(&mut paired_events).await, id);
    let (digest, _) = offer(&confirms, desktop(71), &id);
    assert_eq!(
        confirms
            .begin_desktop_review(desktop(71), &id, &digest)
            .err(),
        Some(ReviewPress::LocalUnavailable)
    );
    confirms.close_review_surface(desktop(71));
    let (_, attempt) = offer(&confirms, paired(), &id);
    assert!(!confirms.finish_paired_review(
        paired(),
        &id,
        attempt.unwrap(),
        Some(PairedReviewDecision {
            request_id: &id,
            digest: "wrong",
            device: DEVICE,
            approve: true,
        })
    ));
    assert!(module.rx.try_recv().is_err());

    let (tx, mut reopened) = mpsc::unbounded_channel();
    let watch = desktop(72);
    assert_eq!(
        confirms.register_review_surface(watch, tx).unwrap(),
        vec![id.clone()]
    );
    assert_eq!(
        confirms.decline_desktop_review(watch, &id, &digest),
        Err(ReviewPress::NotOpen)
    );
    assert_eq!(offer(&confirms, watch, &id).0, digest);
    assert_eq!(
        confirms.decline_desktop_review(watch, &id, "wrong"),
        Err(ReviewPress::DigestMismatch)
    );
    assert_eq!(confirms.decline_desktop_review(watch, &id, &digest), Ok(()));
    assert_ended(&mut reopened, &id, ReviewEnded::Answered).await;
    assert_reason(&receive(&mut module.rx).await, "person");
}

#[tokio::test]
async fn asked_over_review_names_the_program_and_withdraws_on_route_close() {
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Approved)),
        OperatorLimits::default(),
    );
    let opener = f.module("opener", 10, "opener-nonce").await;
    let mut asking = f.module("asker", 11, "asker-nonce").await;
    super::asked_over_tests::opened_by(&f, &asking, "opener");
    let confirms = f.forwarding.operator_confirms();
    let surface = desktop(71);
    let mut events = register(&confirms, surface);
    let mut body_in = request(&asking, Some(document()), json!(SUMMARY));
    body_in["asked_over"] =
        json!({"route_channel": opener.key.channel, "route_epoch": opener.epoch});
    assert!(send(&f, &asking, 6, body_in).await.is_empty());
    let id = opened(&mut events).await;
    assert!(confirms.offer_review(surface, &id, |review, _| {
        let header: Value = serde_json::from_slice(review.canonical.bytes()).unwrap();
        assert!(header["opened_by"]
            .as_str()
            .unwrap()
            .starts_with("a program on "));
        true
    }));
    f.close(&opener);
    assert_ended(&mut events, &id, ReviewEnded::Withdrawn).await;
    let refused = receive(&mut asking.rx).await;
    assert_eq!(body(&refused)["code"], error_codes::OPERATOR_DECLINED);
    assert_reason(&refused, "route_closed");
}

#[tokio::test]
async fn a_different_binding_on_the_same_channel_cannot_inherit_a_review() {
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Approved)),
        OperatorLimits::default(),
    );
    let mut module = f.module("review-fixture", 51, "nonce").await;
    let replacement = f.module("replacement-fixture", 52, "nonce").await;
    let confirms = f.forwarding.operator_confirms();
    let mut events = register(&confirms, desktop(71));
    assert!(send(
        &f,
        &module,
        6,
        request(&module, Some(document()), json!(SUMMARY))
    )
    .await
    .is_empty());
    let id = opened(&mut events).await;
    let (digest, _) = offer(&confirms, desktop(71), &id);
    let new_flow = f
        .forwarding
        .with_operator_route(
            replacement.ctx.connection_id,
            replacement.key.channel,
            replacement.epoch,
            |binding| binding.unwrap().flow.clone(),
        )
        .unwrap();
    f.forwarding
        .alter_operator_binding_for_test(module.key, |binding| binding.flow = new_flow);
    assert_eq!(
        confirms.decline_desktop_review(desktop(71), &id, &digest),
        Err(ReviewPress::NotOpen)
    );
    assert_ended(&mut events, &id, ReviewEnded::Withdrawn).await;
    assert!(module.rx.try_recv().is_err());
    assert!(send(
        &f,
        &module,
        7,
        request(&module, Some(document()), json!(SUMMARY))
    )
    .await
    .is_empty());
    assert_ne!(opened(&mut events).await, id);
}

#[tokio::test(start_paused = true)]
async fn review_capacity_does_not_depend_on_the_summary_queue_timeout() {
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Unavailable)),
        OperatorLimits {
            queue_wait: Duration::from_secs(2),
            ..OperatorLimits::default()
        },
    );
    let confirms = f.forwarding.operator_confirms();
    let mut watch = register(&confirms, desktop(71));
    let mut admitted = Vec::new();
    for (i, name) in ["review-a", "review-b", "review-c", "review-d"]
        .into_iter()
        .enumerate()
    {
        let module = f.module(name, 51 + i as u64, "nonce").await;
        assert!(send(
            &f,
            &module,
            8,
            request(&module, Some(document()), json!(SUMMARY))
        )
        .await
        .is_empty());
        let id = opened(&mut watch).await;
        offer(&confirms, desktop(71), &id);
        admitted.push((module, id));
    }
    let (a, id) = &mut admitted[0];
    let replies = send(&f, a, 9, request(a, Some(document()), json!(SUMMARY))).await;
    assert_reason(&replies[0], "module_limit");
    let fifth = f.module("review-e", 55, "nonce").await;
    let replies = send(
        &f,
        &fifth,
        10,
        request(&fifth, Some(document()), json!(SUMMARY)),
    )
    .await;
    assert_reason(&replies[0], "queue_full");

    tokio::time::advance(Duration::from_secs(3)).await;
    assert!(a.rx.try_recv().is_err());
    assert!(confirms.cancel(a.ctx.connection_id, 8));
    assert_reason(&receive(&mut a.rx).await, "caller_cancelled");
    assert_ended(&mut watch, id, ReviewEnded::Withdrawn).await;

    tokio::time::advance(Duration::from_secs(290)).await;
    for (module, _) in &mut admitted[1..] {
        assert_reason(&receive(&mut module.rx).await, "timeout");
    }
}

#[tokio::test]
async fn device_review_is_only_offered_to_its_bound_fingerprint() {
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Unavailable)),
        OperatorLimits::default(),
    );
    let mut module = f.module("review-fixture", 51, "nonce").await;
    let confirms = f.forwarding.operator_confirms();
    let mut desktop_events = register(&confirms, desktop(71));
    let mut paired_events = register(&confirms, paired());
    for (corr, harness, label) in [
        (2, "fed-phone", "your paired phone"),
        (3, "fed-app", "your paired Desktop"),
    ] {
        f.forwarding
            .alter_operator_binding_for_test(module.key, |binding| {
                binding.principal = Principal::Reserved {
                    module_id: "callosum".into(),
                };
                binding.harness = format!("{harness}:{DEVICE}");
                binding.build_class = Some("production".into());
            });
        assert!(send(
            &f,
            &module,
            corr,
            request(&module, Some(document()), json!(SUMMARY))
        )
        .await
        .is_empty());
        let id = opened(&mut paired_events).await;
        let mut answer = None;
        assert!(confirms.offer_review(paired(), &id, |review, attempt| {
            let header: Value = serde_json::from_slice(review.canonical.bytes()).unwrap();
            assert_eq!(header["opened_by"], label);
            assert_eq!(header["request_id"], id);
            assert_eq!(header["expires_at_ms"], review.expires_at_ms);
            answer = Some((review.canonical.digest().to_owned(), attempt.unwrap()));
            true
        }));
        let (digest, attempt) = answer.unwrap();
        assert!(desktop_events.try_recv().is_err());
        assert_eq!(
            confirms.decline_desktop_review(desktop(71), &id, &digest),
            Err(ReviewPress::NotOpen)
        );
        assert!(!confirms.finish_paired_review(
            paired(),
            &id,
            attempt,
            Some(PairedReviewDecision {
                request_id: &id,
                digest: &digest,
                device: "ffffffffffffffffffffffffffffffff",
                approve: true,
            })
        ));
        assert_reason(&receive(&mut module.rx).await, "review_unsupported");
        assert_ended(&mut paired_events, &id, ReviewEnded::Unavailable).await;
    }
}

#[tokio::test(start_paused = true)]
async fn wall_clock_expiry_stops_an_answer_before_the_monotonic_deadline() {
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Approved)),
        OperatorLimits::default(),
    );
    let mut module = f.module("review-fixture", 51, "nonce").await;
    let confirms = f.forwarding.operator_confirms();
    let mut events = register(&confirms, desktop(71));
    assert!(send(
        &f,
        &module,
        2,
        request(&module, Some(document()), json!(SUMMARY))
    )
    .await
    .is_empty());
    let id = opened(&mut events).await;
    let mut frozen = None;
    assert!(confirms.offer_review(desktop(71), &id, |review, _| {
        frozen = Some((
            review.expires_at_ms,
            review.deadline,
            review.canonical.digest().to_owned(),
        ));
        true
    }));
    let (wall_deadline, deadline, digest) = frozen.unwrap();
    assert!(Instant::now() < deadline);
    confirms.set_review_wall_ms_for_test(wall_deadline);
    assert_eq!(
        confirms.decline_desktop_review(desktop(71), &id, &digest),
        Err(ReviewPress::NotOpen)
    );
    assert_ended(&mut events, &id, ReviewEnded::Expired).await;
    assert_reason(&receive(&mut module.rx).await, "timeout");
}
