use super::*;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "staged_review_tests.rs"]
mod staged_review_tests;

struct ServiceFixture {
    f: Fixture,
    client: RouteCtx,
    _client_rx: mpsc::Receiver<OutboundFrame>,
    desktop: Desktop,
    relay: Relay,
}

impl ServiceFixture {
    async fn new(provider: Arc<dyn OperatorProvider>) -> Self {
        Self::with_limits(provider, OperatorLimits::default()).await
    }

    async fn with_limits(provider: Arc<dyn OperatorProvider>, limits: OperatorLimits) -> Self {
        let f = privileged_fixture(provider, limits);
        let (client, client_rx) = ctx_fn(800);
        let desktop = Desktop::watch(&f, 801).await;
        let relay = Relay::register(&f, &[ANY, REVIEW], true).await;
        Self {
            f,
            client,
            _client_rx: client_rx,
            desktop,
            relay,
        }
    }

    fn request(&self, frame: Frame) -> tokio::task::JoinHandle<Vec<Frame>> {
        let handler = self.f.handler.clone();
        let client = self.client.clone();
        tokio::spawn(async move { handler.handle_control_frame(&client, frame).await.unwrap() })
    }

    async fn opening(&mut self) -> (Frame, Value) {
        let carrier = self.relay.offer().await;
        let offer = body(&carrier);
        assert_eq!(offer["asked_by"], "CortexKit");
        self.desktop.open(&offer).await;
        (carrier, offer)
    }

    async fn paired_answer(&self, carrier: &Frame, offer: &Value, outcome: &str) {
        self.relay
            .reply(&self.f, carrier.header.corr, answer(offer, outcome, DEVICE))
            .await;
    }
}

#[tokio::test]
async fn service_review_paired_approval_runs_restart_and_withdraws_the_local_prompt() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Declined, false, false, Duration::ZERO);
    let mut service = ServiceFixture::new(Arc::new(provider)).await;
    let task = service.request(restart(9));
    let (carrier, offer) = service.opening().await;
    assert_eq!(
        event(&mut events).await,
        Event::Shown(
            "Restart module held-target — requested by a program that CortexKit can't identify"
                .into()
        )
    );
    assert!(!task.is_finished());
    service.paired_answer(&carrier, &offer, "verified").await;
    assert_eq!(body(&decision(task).await)["code"], "unknown_module");
    assert_eq!(
        event(&mut events).await,
        Event::Withdraw("review_closed".into())
    );
    assert_eq!(event(&mut events).await, Event::Returned);
    service.desktop.expect_ended(&offer, "answered").await;
    service.desktop.stale_decline(&service.f, &offer).await;
}

#[tokio::test]
async fn service_review_local_approval_ends_both_review_legs() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
    let mut service = ServiceFixture::new(Arc::new(provider.clone())).await;
    let task = service.request(restart(9));
    let (carrier, offer) = service.opening().await;
    assert!(matches!(event(&mut events).await, Event::Shown(_)));
    provider.release();
    assert_eq!(body(&decision(task).await)["code"], "unknown_module");
    service.desktop.expect_ended(&offer, "answered").await;
    expect_paired_cancel(&mut service.relay, carrier.header.corr).await;
}

#[tokio::test]
async fn service_review_without_an_eligible_surface_keeps_the_legacy_prompt() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
    let f = privileged_fixture(Arc::new(provider.clone()), OperatorLimits::default());
    let mut relay = Relay::register(&f, &[ANY], true).await;
    // A wall-clock jump expires a delivered review, not a local-only prompt.
    f.forwarding
        .operator_confirms()
        .set_review_wall_ms_for_test(u64::MAX);
    let (client, _) = ctx_fn(800);
    let task = held_restart(&f, client, 9);
    assert_eq!(
        event(&mut events).await,
        Event::Shown(
            "Restart module held-target — requested by a program that CortexKit can't identify"
                .into()
        )
    );
    expect_quiet(&mut relay.rx).await;
    provider.release();
    assert_eq!(body(&decision(task).await)["code"], "unknown_module");
    expect_quiet(&mut relay.rx).await;
}

#[tokio::test]
async fn service_review_paired_declines_count_for_the_existing_caller_cooldown() {
    let mut service = ServiceFixture::new(Arc::new(Immediate(ProviderResult::NoPresence))).await;
    for corr in 1..=3 {
        let task = service.request(restart(corr));
        let (carrier, offer) = service.opening().await;
        service.paired_answer(&carrier, &offer, "declined").await;
        let refused = decision(task).await;
        assert_eq!(body(&refused)["code"], error_codes::OPERATOR_DECLINED);
        assert_reason(&refused, "person");
        service.desktop.expect_ended(&offer, "answered").await;
    }
    assert_reason(&decision(service.request(restart(4))).await, "backoff");
    expect_quiet(&mut service.desktop.rx).await;
    expect_quiet(&mut service.relay.rx).await;
}

#[tokio::test]
async fn service_review_cancel_disconnect_and_expiry_end_all_surfaces() {
    for (action, expected) in [
        ("cancel", "withdrawn"),
        ("disconnect", "withdrawn"),
        ("expiry", "expired"),
    ] {
        let (provider, mut events) =
            Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
        let mut service = ServiceFixture::new(Arc::new(provider)).await;
        let task = service.request(restart(9));
        let (carrier, offer) = service.opening().await;
        assert!(matches!(event(&mut events).await, Event::Shown(_)));
        match action {
            "cancel" => {
                send(
                    &service.f,
                    &service.client,
                    frame(FrameType::Cancel, 9, Value::Null),
                )
                .await
            }
            "disconnect" => {
                service
                    .f
                    .handler
                    .cleanup_connection(service.client.connection_id)
                    .unwrap();
            }
            "expiry" => service
                .f
                .forwarding
                .operator_confirms()
                .set_review_wall_ms_for_test(offer["expires_at_ms"].as_u64().unwrap()),
            _ => unreachable!(),
        }
        let refused = tokio::time::timeout(Duration::from_secs(4), task)
            .await
            .unwrap_or_else(|_| panic!("privileged request did not end after {action}"))
            .unwrap()
            .remove(0);
        assert_reason(
            &refused,
            if action == "expiry" {
                "timeout"
            } else {
                "caller_cancelled"
            },
        );
        assert!(matches!(event(&mut events).await, Event::Withdraw(_)));
        assert_eq!(event(&mut events).await, Event::Returned);
        service.desktop.expect_ended(&offer, expected).await;
        expect_paired_cancel(&mut service.relay, carrier.header.corr).await;
    }
}

struct PromptSequence(Mutex<std::collections::VecDeque<Arc<Controlled>>>);

impl OperatorProvider for PromptSequence {
    fn prompt(
        &self,
        text: &str,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        let next = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("only expected OS prompts");
        next.prompt(text, publish)
    }
}

#[tokio::test]
async fn service_review_desktop_approval_replaces_the_plain_prompt_with_a_fresh_check() {
    desktop_handoff("desktop").await;
}

#[tokio::test]
async fn service_review_paired_approval_wins_during_the_desktop_handoff() {
    desktop_handoff("handoff").await;
}

#[tokio::test]
async fn service_review_expiry_releases_queued_devices_during_stuck_desktop_handoff() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Approved, false, true, Duration::ZERO);
    let mut service = ServiceFixture::with_limits(
        Arc::new(provider.clone()),
        OperatorLimits {
            stuck_grace: Duration::from_millis(50),
            ..Default::default()
        },
    )
    .await;
    let mut next = service.f.module("next", 61, "nonce").await;
    let confirms = service.f.forwarding.operator_confirms();
    let task = service.request(restart(9));
    let (carrier, offer) = service.opening().await;
    assert!(matches!(event(&mut events).await, Event::Shown(_)));
    send(
        &service.f,
        &service.desktop.ctx,
        service.desktop.answer(&offer, "approve"),
    )
    .await;
    assert_eq!(
        event(&mut events).await,
        Event::Withdraw("desktop_review".into())
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while confirms.lock().stuck.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    assert!(service
        .f
        .request(&next, 7, "queued question")
        .await
        .is_empty());
    {
        let state = confirms.lock();
        assert!(state.review_prompt.is_some());
        assert!(state.prompt.is_none());
        assert_eq!(state.queue.len(), 1);
    }
    assert!(service.relay.rx.try_recv().is_err());

    confirms.set_review_wall_ms_for_test(offer["expires_at_ms"].as_u64().unwrap());
    assert_reason(&decision(task).await, "timeout");
    let question = loop {
        let outbound = receive(&mut service.relay.rx).await;
        if outbound.header.ty == FrameType::Request {
            break outbound;
        }
        check_control_frame(&outbound, FrameType::Cancel, carrier.header.corr);
    };
    assert_eq!(body(&question)["summary"], "queued question");
    assert!(
        confirms.lock().stuck.is_some(),
        "review expiry must not wait for the OS call"
    );
    assert!(events.try_recv().is_err());
    service
        .relay
        .reply(
            &service.f,
            question.header.corr,
            json!({"op":"presence.request","outcome":"verified","device":DEVICE}),
        )
        .await;
    assert_eq!(body(&receive(&mut next.rx).await)["outcome"], "confirmed");
    provider.release();
}

/// The person answers a review in Alfonso, the system's window stays open after
/// the review has ended, and the next question comes.
#[tokio::test]
async fn a_desktop_check_that_hangs_leaves_the_next_question_to_paired_devices() {
    let (plain, mut plain_events) =
        Controlled::new(ProviderResult::Declined, false, false, Duration::ZERO);
    let (check, mut check_events) =
        Controlled::new(ProviderResult::Approved, false, true, Duration::ZERO);
    let (later, mut later_events) =
        Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
    let mut service = ServiceFixture::with_limits(
        Arc::new(PromptSequence(Mutex::new(
            [plain, check.clone(), later.clone()].into(),
        ))),
        OperatorLimits {
            stuck_grace: Duration::from_millis(50),
            ..Default::default()
        },
    )
    .await;
    let mut next = service.f.module("next", 61, "nonce").await;
    let confirms = service.f.forwarding.operator_confirms();
    let task = service.request(restart(9));
    let (carrier, offer) = service.opening().await;
    assert!(matches!(event(&mut plain_events).await, Event::Shown(_)));
    send(
        &service.f,
        &service.desktop.ctx,
        service.desktop.answer(&offer, "approve"),
    )
    .await;
    assert!(matches!(event(&mut check_events).await, Event::Shown(_)));

    // While the check is open and may still be answered, nobody jumps the queue.
    assert!(service
        .f
        .request(&next, 7, "queued question")
        .await
        .is_empty());
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(confirms.lock().queue.len(), 1);
    assert!(confirms.lock().stuck.is_none());

    service.paired_answer(&carrier, &offer, "verified").await;
    assert_eq!(body(&decision(task).await)["code"], "unknown_module");
    assert_eq!(
        event(&mut check_events).await,
        Event::Withdraw("review_closed".into())
    );
    let question = loop {
        let outbound = receive(&mut service.relay.rx).await;
        if outbound.header.ty == FrameType::Request {
            break outbound;
        }
    };
    assert_eq!(body(&question)["summary"], "queued question");
    assert!(confirms.lock().stuck.is_some());
    assert!(confirms.lock().review_prompt.is_none());
    assert_eq!(
        confirms.reserve_review_prompt(ConnectionId::new(71)).err(),
        Some(review::ReviewPromptRefused::ProviderStuck)
    );
    service
        .relay
        .reply(
            &service.f,
            question.header.corr,
            json!({"op":"presence.request","outcome":"verified","device":DEVICE}),
        )
        .await;
    assert_eq!(body(&receive(&mut next.rx).await)["outcome"], "confirmed");
    assert!(
        later_events.try_recv().is_err(),
        "only the device was asked"
    );

    // Its late yes counts for nothing, and this computer asks again after it.
    check.release();
    assert_eq!(event(&mut check_events).await, Event::Returned);
    tokio::time::timeout(Duration::from_secs(2), async {
        while confirms.lock().stuck.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(service.f.request(&next, 8, "a later one").await.is_empty());
    assert!(
        matches!(event(&mut later_events).await, Event::Shown(text) if text.contains("a later one"))
    );
    later.release();
}

#[tokio::test]
async fn service_review_paired_approval_withdraws_the_replacement_desktop_check() {
    desktop_handoff("check").await;
}

#[tokio::test]
async fn service_review_cancelled_desktop_check_leaves_paired_approval_available() {
    desktop_handoff("cancelled").await;
}

async fn desktop_handoff(winner: &str) {
    let (plain, mut plain_events) = Controlled::new(
        ProviderResult::Declined,
        false,
        winner == "handoff",
        Duration::ZERO,
    );
    let check_result = if winner == "cancelled" {
        ProviderResult::Declined
    } else {
        ProviderResult::Approved
    };
    let (check, mut check_events) = Controlled::new(check_result, false, false, Duration::ZERO);
    let mut service = ServiceFixture::new(Arc::new(PromptSequence(Mutex::new(
        [plain.clone(), check.clone()].into(),
    ))))
    .await;
    let task = service.request(restart(9));
    let (carrier, offer) = service.opening().await;
    assert!(matches!(event(&mut plain_events).await, Event::Shown(_)));
    send(
        &service.f,
        &service.desktop.ctx,
        service.desktop.answer(&offer, "approve"),
    )
    .await;
    assert_eq!(
        event(&mut plain_events).await,
        Event::Withdraw("desktop_review".into())
    );

    if winner == "handoff" {
        service.paired_answer(&carrier, &offer, "verified").await;
        assert_eq!(body(&decision(task).await)["code"], "unknown_module");
        expect_desktop_ended_and_reply(&mut service, &offer, "not_open").await;
        plain.release();
        assert_eq!(event(&mut plain_events).await, Event::Returned);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), check_events.recv())
                .await
                .is_err()
        );
        return;
    }

    assert_eq!(event(&mut plain_events).await, Event::Returned);
    let digest = offer["review_digest"].as_str().unwrap()[..6].to_uppercase();
    assert_eq!(
        event(&mut check_events).await,
        Event::Shown(format!(
            "Approve the review shown in Alfonso. Check code {}-{}.",
            &digest[..3],
            &digest[3..],
        ))
    );
    assert!(
        !task.is_finished(),
        "the superseded plain prompt has no vote"
    );
    match winner {
        "desktop" => {
            check.release();
            expect_desktop_ended_and_reply(&mut service, &offer, "confirmed").await;
            expect_paired_cancel(&mut service.relay, carrier.header.corr).await;
        }
        "check" => {
            service.paired_answer(&carrier, &offer, "verified").await;
            assert_eq!(
                event(&mut check_events).await,
                Event::Withdraw("review_closed".into())
            );
            expect_desktop_ended_and_reply(&mut service, &offer, "not_open").await;
        }
        "cancelled" => {
            check.release();
            let reply = receive(&mut service.desktop.rx).await;
            check_control_frame(&reply, FrameType::Response, ANSWER_CORR);
            assert_eq!(body(&reply)["outcome"], "check_failed");
            assert!(!task.is_finished());
            service.paired_answer(&carrier, &offer, "verified").await;
            service.desktop.expect_ended(&offer, "answered").await;
        }
        _ => unreachable!(),
    }
    assert_eq!(body(&decision(task).await)["code"], "unknown_module");
}

async fn expect_desktop_ended_and_reply(
    service: &mut ServiceFixture,
    offer: &Value,
    outcome: &str,
) {
    let first = receive(&mut service.desktop.rx).await;
    let second = receive(&mut service.desktop.rx).await;
    let (push, reply) = if first.header.corr == WATCH_CORR {
        (first, second)
    } else {
        (second, first)
    };
    check_control_frame(&push, FrameType::Push, WATCH_CORR);
    check_control_frame(&reply, FrameType::Response, ANSWER_CORR);
    assert_eq!(body(&push), service.desktop.ended(offer, "answered"));
    assert_eq!(
        body(&reply),
        json!({"op":"operator.review_answer", "outcome":outcome})
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn service_review_says_opened_by_alfonso_only_for_the_opened_app_on_linux() {
    use crate::app_open::tests::linux_app::{Build, LinuxApp};

    for case in ["alfonso", "ended", "other program"] {
        let (provider, _events) =
            Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
        let mut service = ServiceFixture::new(Arc::new(provider.clone())).await;
        let mut handler = (*service.f.handler).clone();
        let app = LinuxApp::open(&mut handler, Build::Release).await;
        service.f.handler = Arc::new(handler);
        let client = service.client.connection_id;
        let mut _program = None;
        match case {
            "other program" => {
                _program = Some(app.connect_other_program(&service.f.handler, client).await);
            }
            _ => app.connect(&service.f.handler, client),
        }
        if case == "ended" {
            app.end(&service.f.handler).await;
        }
        let task = service.request(restart(9));
        let (_, offer) = service.opening().await;
        let program = format!("a program on {}", offer["computer_name"].as_str().unwrap());
        let expected = if case == "alfonso" {
            "Alfonso"
        } else {
            program.as_str()
        };
        assert_eq!(offer["opened_by"], expected, "{case}");
        provider.release();
        decision(task).await;
    }
}

/// The question that a paired device shows must not call the asking computer
/// "this computer". The prompt on that computer has a text of its own.
#[tokio::test]
async fn service_review_names_the_asking_computer_to_other_devices() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
    let mut service = ServiceFixture::new(Arc::new(provider.clone())).await;
    service.f.handler = Arc::new(
        (*service.f.handler)
            .clone()
            .with_caller_lookup_for_test(|_| {
                crate::caller_identity::CallerIdentity::from_lookup_result(Some(
                    subc_os::socket_peer::SocketPeer {
                        pid: 55005,
                        executable: "/opt/tools/ck".into(),
                    },
                ))
            }),
    );
    let task = service.request(restart(9));
    let (_, offer) = service.opening().await;
    let computer = offer["computer_name"].as_str().unwrap();
    assert_eq!(offer["opened_by"], format!("a program on {computer}"));
    let header = verify_canonical_review(
        offer["review"].as_str().unwrap(),
        offer["review_digest"].as_str().unwrap(),
        offer["request_id"].as_str().unwrap(),
        offer["expires_at_ms"].as_u64().unwrap(),
        offer["summary"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(header.opened_by, format!("a program on {computer}"));
    let asked = &header.review.sections[1].entries[0];
    assert_eq!(asked.label, format!("A program on {computer}"));
    assert_eq!(asked.detail.as_deref(), Some("/opt/tools/ck"));
    assert!(!format!("{offer} {header:?}").contains("this computer"));
    assert_eq!(
        event(&mut events).await,
        Event::Shown("Restart module held-target — requested by /opt/tools/ck".into())
    );
    provider.release();
    decision(task).await;
}

const SERVICE_SAMPLES: &str =
    include_str!("../../../../vectors/operator-review-v1/service-samples.json");

#[tokio::test]
async fn service_review_samples_replay_against_daemon_handlers() {
    let vectors: Value = serde_json::from_str(SERVICE_SAMPLES).unwrap();
    for sample in vectors["service_reviews"].as_array().unwrap() {
        let (provider, mut events) =
            Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
        let mut service = ServiceFixture::new(Arc::new(provider)).await;
        let mut ledger = LedgerProbe::subscribe(&mut service.f).await;
        let is_grant = sample["number"] == 18;
        let _settings = is_grant
            .then(|| settings_fixture(&mut service.f, &json!({"confirm_module_control":true})));
        if let Some(name) = sample["module_display_name"].as_str() {
            service
                .f
                .module_with_manifest_fields("held-target", 802, "fixture-target", Some(name), None)
                .await;
        }
        service
            .f
            .forwarding
            .operator_confirms()
            .set_review_fixture_inputs_for_test(
                sample["request_id"].as_str().unwrap().into(),
                vectors["computer_name"].as_str().unwrap().into(),
                vectors["expires_at_ms"].as_u64().unwrap(),
                None,
            );
        let task = service.request(frame(FrameType::Request, 9, sample["request"].clone()));
        let (carrier, offer) = service.opening().await;
        assert_eq!(
            offer,
            json!({
                "op":"presence.request", "any_device":true, "asked_by":"CortexKit",
                "computer_name":vectors["computer_name"], "opened_by":vectors["opened_by"],
                "expires_at_ms":vectors["expires_at_ms"], "request_id":sample["request_id"],
                "review_digest":sample["review_digest"], "review":sample["review"], "summary":sample["summary"],
            })
        );
        let header = verify_canonical_review(
            offer["review"].as_str().unwrap(),
            offer["review_digest"].as_str().unwrap(),
            offer["request_id"].as_str().unwrap(),
            offer["expires_at_ms"].as_u64().unwrap(),
            offer["summary"].as_str().unwrap(),
        )
        .unwrap();
        assert!(matches!(event(&mut events).await, Event::Shown(_)));
        service.paired_answer(&carrier, &offer, "verified").await;
        let reply = body(&decision(task).await);
        if is_grant {
            assert_eq!(reply["required"], true);
            assert!((1..=1_800_000).contains(&reply["expires_in_ms"].as_u64().unwrap()));
            // Repeat on the same connection: the grant skips every surface.
            assert_eq!(
                body(&decision(service.request(restart(10))).await)["code"],
                "unknown_module"
            );
        } else if sample["number"] == 16 {
            assert_eq!(reply["code"], "unknown_module");
        } else {
            assert_eq!(
                reply["code"],
                subc_control::upgrade_in_place::UPGRADE_IN_PLACE_UNSUPPORTED
            );
        }
        assert_eq!(
            event(&mut events).await,
            Event::Withdraw("review_closed".into())
        );
        assert_eq!(event(&mut events).await, Event::Returned);
        service.desktop.expect_ended(&offer, "answered").await;
        let entries: usize = header
            .review
            .sections
            .iter()
            .map(|section| section.entries.len())
            .sum();
        ledger
            .expect(
                json!({
                    "request_id": offer["request_id"], "asked_by":"CortexKit", "outcome":"approved",
                    "review_digest":offer["review_digest"], "sections":2, "entries":entries,
                    "answered_on":"paired_device", "device":DEVICE,
                }),
                &[
                    offer["summary"].as_str().unwrap(),
                    "CortexKit can't identify",
                ],
            )
            .await;
        expect_quiet(&mut service.relay.rx).await;
        expect_quiet(&mut service.desktop.rx).await;
    }
}

#[tokio::test]
async fn service_review_reserved_display_name_samples_replay_catalog_prompts_and_review_headers() {
    let vectors: Value = serde_json::from_str(SERVICE_SAMPLES).unwrap();
    for sample in vectors["reserved_module_names"].as_array().unwrap() {
        let (provider, mut events) =
            Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
        let mut service = ServiceFixture::new(Arc::new(provider.clone())).await;
        let id = sample["manifest"]["module_id"].as_str().unwrap();
        let name = sample["manifest"]["display_name"].as_str().unwrap();
        let module = service
            .f
            .module_with_manifest_fields(id, 802, "fixture-module", Some(name), None)
            .await;
        service
            .f
            .forwarding
            .alter_operator_binding_for_test(module.key, |binding| {
                binding.principal = Principal::Reserved {
                    module_id: id.into(),
                };
            });
        let catalog = decision(service.request(frame(
            FrameType::Request,
            9,
            json!({"op":"catalog.list", "module_id":id}),
        )))
        .await;
        let entry = &body(&catalog)["modules"][0];
        assert_eq!(entry["module_id"], sample["catalog"]["module_id"]);
        assert_eq!(entry["display_name"], sample["catalog"]["display_name"]);
        let summary = sample["summary"].as_str().unwrap();
        // A summary request can also reach the ordinary any-device relay.
        // Stop that leg so the test can check just the unchanged local text.
        send(
            &service.f,
            &service.relay.ctx,
            frame(FrameType::Goodbye, 1, Value::Null),
        )
        .await;
        assert!(service.f.request(&module, 10, summary).await.is_empty());
        assert_eq!(
            event(&mut events).await,
            Event::Shown(sample["prompt"].as_str().unwrap().into())
        );
        provider.release();
        let mut module = module;
        assert_eq!(body(&receive(&mut module.rx).await)["outcome"], "confirmed");
        ask(&service.f, &module, 11).await;
        let open = Desktop::push(&mut service.desktop.rx).await;
        let header = verify_canonical_review(
            open["canonical"].as_str().unwrap(),
            open["review_digest"].as_str().unwrap(),
            open["request_id"].as_str().unwrap(),
            open["expires_at_ms"].as_u64().unwrap(),
            open["summary"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(
            header.asked_by,
            sample["catalog"]["display_name"].as_str().unwrap()
        );
        assert_eq!(header.opened_by, header.asked_by);
    }
}

#[tokio::test]
async fn service_review_shortcut_does_not_open_any_review_leg() {
    let mut service = ServiceFixture::new(Arc::new(Immediate(ProviderResult::Declined))).await;
    let _settings = settings_fixture(&mut service.f, &json!({"routine_actions":"no_prompt"}));
    let _ledger = LedgerProbe::subscribe(&mut service.f).await;
    Arc::get_mut(&mut service.f.handler)
        .unwrap()
        .operator_app_policy
        .windows_enabled = true;
    let pid = std::process::id();
    let incarnation = service.f.handler.launch_table.publish(
        "alfonso-desktop",
        pid,
        subc_os::Process::open(pid).unwrap().unwrap(),
        None,
    );
    let mut stamp = crate::operator_apps::OperatorAppStamp::fixture("alfonso-desktop", pid);
    stamp.launch_incarnation = Some(incarnation);
    service
        .f
        .handler
        .operator_apps
        .lock()
        .unwrap()
        .insert(service.client.connection_id, stamp);
    assert_eq!(
        body(&decision(service.request(restart(9))).await)["code"],
        "unknown_module"
    );
    expect_quiet(&mut service.relay.rx).await;
    expect_quiet(&mut service.desktop.rx).await;
}
