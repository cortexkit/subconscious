use super::*;
use std::collections::BTreeMap;
use subc_protocol::session::PRESENCE_RESULT_CAPABILITY;

const ASKING_MODULE: &str = "workspace-tools";

async fn register(f: &Fixture) -> FakePhone {
    FakePhone::register_with(f, [ANY_DEVICE_PRESENCE_CAPABILITY], true).await
}

async fn register_with_results(f: &Fixture) -> FakePhone {
    FakePhone::register_with(
        f,
        [ANY_DEVICE_PRESENCE_CAPABILITY, PRESENCE_RESULT_CAPABILITY],
        true,
    )
    .await
}

fn remote_reply(corr: u64, outcome: PresenceOutcome) -> Frame {
    let mut reply = PresenceReply::new(outcome, None);
    if outcome == PresenceOutcome::Unavailable {
        reply.reason = Some("not_connected".into());
    } else {
        reply.device = Some(DEVICE.into());
    }
    frame(
        FrameType::Response,
        corr,
        serde_json::to_value(reply).unwrap(),
    )
}

fn assert_confirmed(reply: &Frame) {
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(
        body(reply),
        json!({"op":"operator.confirm","outcome":"confirmed"})
    );
}

fn assert_audit(
    logs: &[(tracing::Level, BTreeMap<String, String>)],
    any_device: &str,
    outcome: Option<&str>,
    reason: Option<&str>,
    decided_by: &str,
) {
    let events: Vec<_> = logs
        .iter()
        .filter(|(_, fields)| {
            fields
                .get("message")
                .is_some_and(|message| message == "operator_confirm_audit")
                && fields
                    .get("module_id")
                    .is_some_and(|module| module == ASKING_MODULE)
        })
        .collect();
    assert_eq!(events.len(), 1, "audit events: {events:?}");
    let (level, fields) = events[0];
    assert_eq!(*level, tracing::Level::INFO);
    assert_eq!(fields["any_device"], any_device);
    assert_eq!(
        fields.get("any_device_outcome").map(String::as_str),
        outcome
    );
    assert_eq!(fields.get("any_device_reason").map(String::as_str), reason);
    assert_eq!(fields["decided_by"], decided_by);
}

pub(super) async fn vectors() -> Vec<(&'static str, serde_json::Value)> {
    let mut samples = Vec::new();
    for (name, outcome) in [
        ("any-device-verified", PresenceOutcome::Verified),
        ("any-device-declined", PresenceOutcome::Declined),
        ("any-device-unavailable", PresenceOutcome::Unavailable),
    ] {
        let f = Fixture::new(
            Arc::new(Immediate(ProviderResult::NoPresence)),
            OperatorLimits::default(),
        );
        let mut relay = register(&f).await;
        let mut asker = f
            .module_with_manifest_fields(ASKING_MODULE, 43, "nonce", Some("Workspace Tools"), None)
            .await;
        let request = json!({
            "op":"operator.confirm", "summary":SUMMARY,
            "route_channel":asker.key.channel, "route_epoch":asker.epoch,
            "computer_name":"Name from asking module", "device":DEVICE,
        });
        assert!(f
            .handler
            .handle_control_frame(&asker.ctx, frame(FrameType::Request, 7, request))
            .await
            .unwrap()
            .is_empty());
        let outbound = relay.request().await;
        let mut sent = body(&outbound);
        assert_eq!(
            sent["computer_name"],
            crate::operator_confirm::any_device::computer_name().unwrap()
        );
        assert_ne!(sent["computer_name"], "Name from asking module");
        assert_eq!(sent["any_device"], true);
        assert!(sent.get("device").is_none());
        assert_eq!(sent["request_id"].as_str().unwrap().len(), 32);
        sent["computer_name"] = json!("Fixture Computer");
        sent["request_id"] = json!("abcdef0123456789abcdef0123456789");
        sent["expires_at_ms"] = json!(1796688000000_u64);
        let reply = remote_reply(outbound.header.corr, outcome);
        relay.reply(&f, reply.clone()).await;
        let mapped = receive(&mut asker.rx).await;
        match outcome {
            PresenceOutcome::Verified => assert_confirmed(&mapped),
            PresenceOutcome::Declined => {
                assert_eq!(body(&mapped)["code"], "operator_declined");
                assert_reason(&mapped, "person");
            }
            PresenceOutcome::Unavailable => assert_unavailable(&mapped, "no_presence"),
        }
        samples.push((name, json!({"request": sent, "reply": body(&reply),
            "operator_confirm": {"type": if mapped.header.ty == FrameType::Error { "ERROR" } else { "RESPONSE" }, "body": body(&mapped)}})));
    }
    samples
}

#[tokio::test]
async fn any_device_while_local_provider_is_stuck_keeps_queue_order_and_discards_late_yes() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Approved, false, true, Duration::ZERO);
    let f = Fixture::new(
        Arc::new(provider.clone()),
        OperatorLimits {
            prompt_timeout: Duration::from_secs(2),
            ..short_limits()
        },
    );
    let mut old = f.module("old", 41, "nonce").await;
    let mut first = f.module(ASKING_MODULE, 43, "nonce").await;
    let mut second = f.module("second", 44, "nonce").await;
    let confirms = f.forwarding.operator_confirms();
    assert!(f.request(&old, 1, "old question").await.is_empty());
    assert!(matches!(event(&mut events).await, Event::Shown(_)));
    let mut relay = register(&f).await;
    assert!(f.request(&first, 3, "first question").await.is_empty());
    assert_eq!(confirms.lock().queue.len(), 1);
    assert!(confirms.cancel(old.ctx.connection_id, 1));
    assert_reason(&receive(&mut old.rx).await, "caller_cancelled");
    assert_eq!(
        event(&mut events).await,
        Event::Withdraw("caller_cancelled".into())
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while confirms.lock().stuck.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let outbound = relay.request().await;
    assert_eq!(body(&outbound)["summary"], "first question");
    assert!(f.request(&second, 4, "second question").await.is_empty());
    assert_eq!(confirms.lock().queue.len(), 1);
    assert!(relay.rx.try_recv().is_err());
    assert!(events.try_recv().is_err());

    provider.release();
    assert_eq!(event(&mut events).await, Event::Returned);
    wait_for(&confirms, || confirms.lock().stuck.is_none()).await;
    assert_eq!(confirms.lock().queue.len(), 1);
    assert!(first.rx.try_recv().is_err());
    assert!(relay.rx.try_recv().is_err());
    assert!(events.try_recv().is_err());

    // Let the device's no prove that the local provider's late yes didn't decide.
    relay
        .reply(
            &f,
            remote_reply(outbound.header.corr, PresenceOutcome::Declined),
        )
        .await;
    assert_reason(&receive(&mut first.rx).await, "person");
    assert!(
        matches!(event(&mut events).await, Event::Shown(text) if text.contains("second question"))
    );
    assert_confirmed(&receive(&mut second.rx).await);
}

#[tokio::test]
async fn any_device_capability_gate_preserves_local_only_confirmation() {
    for (capability, ready) in [
        (PRESENCE_REQUEST_CAPABILITY, true),
        (ANY_DEVICE_PRESENCE_CAPABILITY, false),
    ] {
        let (logs, _guard) = crate::test_logs::start_capture("subc_daemon::operator_confirm");
        let (provider, mut events) =
            Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
        let f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
        let mut relay = FakePhone::register_with(&f, [capability], ready).await;
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        let shown = event(&mut events).await;
        let local_only = f
            .forwarding
            .operator_confirms()
            .lock()
            .prompt
            .as_ref()
            .unwrap()
            .any_device
            .is_none();
        provider.release();
        assert!(matches!(shown, Event::Shown(_)));
        assert!(
            local_only,
            "relay with {capability} and ready={ready} was admitted"
        );
        assert_confirmed(&receive(&mut asker.rx).await);
        assert!(relay.rx.try_recv().is_err());
        assert_audit(&logs.lock().unwrap(), "no_connection", None, None, "local");
    }
}

#[tokio::test]
async fn ineligible_device_routes_never_ask_any_device() {
    for (harness, build_class) in [("fed-phone", Some("development")), ("fed-app", None)] {
        let (logs, _guard) = crate::test_logs::start_capture("subc_daemon::operator_confirm");
        let (f, prompts) = phone_fixture(OperatorLimits::default());
        let mut relay = register(&f).await;
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        stamp_device_route(&f, &asker, harness, build_class);
        if harness == "fed-app" {
            f.forwarding
                .alter_operator_binding_for_test(asker.key, |binding| {
                    binding.harness = "fed-app:invalid".into()
                });
        }
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        assert_confirmed(&receive(&mut asker.rx).await);
        assert_eq!(prompts.load(Ordering::SeqCst), 1);
        assert!(relay.rx.try_recv().is_err());
        assert_audit(&logs.lock().unwrap(), "not_asked", None, None, "local");
    }
}

#[tokio::test]
async fn any_device_capability_does_not_apply_to_client_control() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Declined, false, false, Duration::ZERO);
    let f = privileged_fixture(Arc::new(provider.clone()), OperatorLimits::default());
    let mut relay = register(&f).await;
    let (client, _) = ctx(43, 8);
    let request = held_restart(&f, client, 7);
    let shown = event(&mut events).await;
    let local_only = f
        .forwarding
        .operator_confirms()
        .lock()
        .prompt
        .as_ref()
        .unwrap()
        .any_device
        .is_none();
    provider.release();
    assert!(matches!(shown, Event::Shown(_)));
    assert!(local_only);
    assert_reason(&decision(request).await, "person");
    assert!(relay.rx.try_recv().is_err());
}

#[tokio::test]
async fn any_device_local_first_withdraws_remote_and_discards_late_reply() {
    let (logs, _guard) = crate::test_logs::start_capture("subc_daemon::operator_confirm");
    let (provider, mut events) = Stepped::new();
    let f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
    let mut relay = register_with_results(&f).await;
    let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    assert!(matches!(event(&mut events).await, Event::Shown(_)));
    let first = relay.request().await;
    provider.answer(ProviderResult::Approved);
    relay.assert_cancel(first.header.corr).await;
    assert_confirmed(&receive(&mut asker.rx).await);
    assert_eq!(event(&mut events).await, Event::Returned);
    let sent: Vec<_> = logs
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, fields)| fields["message"] == "operator_confirm_sent_to_devices")
        .map(|(_, fields)| (fields["module_id"].clone(), fields["request_id"].clone()))
        .collect();
    let id = body(&first)["request_id"].as_str().unwrap().to_owned();
    assert_eq!(sent, [(ASKING_MODULE.to_owned(), id)]);
    let mut next = f.module("other-module", 44, "other-nonce").await;
    assert!(f.request(&next, 7, SUMMARY).await.is_empty());
    assert!(matches!(event(&mut events).await, Event::Shown(_)));
    let second = relay.request().await;
    assert_ne!(second.header.corr, first.header.corr);
    relay
        .reply(
            &f,
            remote_reply(first.header.corr, PresenceOutcome::Declined),
        )
        .await;
    provider.answer(ProviderResult::Approved);
    relay.assert_cancel(second.header.corr).await;
    assert_confirmed(&receive(&mut next.rx).await);
    assert!(asker.rx.try_recv().is_err());
    assert_audit(
        &logs.lock().unwrap(),
        "asked",
        Some("withdrawn"),
        None,
        "local",
    );
}

#[tokio::test]
async fn presence_result_reports_a_queued_yes_that_loses_to_a_local_no() {
    let (provider, mut events) = Stepped::new();
    let f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
    let mut relay = register_with_results(&f).await;
    let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    assert!(matches!(event(&mut events).await, Event::Shown(_)));
    let offer = relay.request().await;
    let confirms = f.forwarding.operator_confirms();
    let id = confirms.lock().prompt.as_ref().unwrap().request.id;

    // Queue the accepted reply, then settle the local answer before the remote
    // worker is polled again. No scheduler timing decides which answer wins.
    let reply = remote_reply(offer.header.corr, PresenceOutcome::Verified);
    assert!(matches!(
        f.forwarding
            .complete_module_control_rpc(
                relay.ctx.connection_id,
                offer.header.corr,
                Some("presence.request"),
                crate::forwarding::ModuleControlRpcOutcome::RawResponse(reply.body),
            )
            .unwrap(),
        crate::forwarding::ModuleControlRpcCompletion::Settled
    ));
    confirms.returned(id, ProviderResult::Declined.into());
    provider.answer(ProviderResult::Declined);

    assert_reason(&receive(&mut asker.rx).await, "person");
    let verdict = result(&mut relay.rx).await;
    assert!(!verdict.counted);
    assert_eq!(verdict.request_id, body(&offer)["request_id"]);
    assert_eq!(verdict.device, DEVICE);
    assert_eq!(verdict.causes.unwrap().first().code, "answered_elsewhere");
}

#[tokio::test]
async fn any_device_remote_first_withdraws_local_and_discards_late_reply() {
    for (outcome, local) in [
        (PresenceOutcome::Verified, ProviderResult::Declined),
        (PresenceOutcome::Declined, ProviderResult::Approved),
    ] {
        let (logs, _guard) = crate::test_logs::start_capture("subc_daemon::operator_confirm");
        let (provider, mut events) = Controlled::new(local, false, true, Duration::ZERO);
        let dir = cortexkit_test_support::ScratchDir::new("any-device-presence");
        let mut f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
        f.handler = Arc::new(
            Arc::try_unwrap(f.handler)
                .ok()
                .unwrap()
                .with_activity_ledger(dir.path(), "test".into()),
        );
        let mut relay = register_with_results(&f).await;
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        let (reader, mut activity) = ctx(44, 8);
        assert!(f
            .handler
            .handle_control_frame(
                &reader,
                frame(FrameType::Request, 1, json!({"op":"activity.subscribe"}))
            )
            .await
            .unwrap()
            .is_empty());
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        assert!(matches!(event(&mut events).await, Event::Shown(_)));
        let outbound = relay.request().await;
        relay
            .reply(&f, remote_reply(outbound.header.corr, outcome))
            .await;
        let decision = receive(&mut asker.rx).await;
        assert_eq!(decision.header.corr, 7);
        if outcome == PresenceOutcome::Verified {
            assert_confirmed(&decision);
        } else {
            assert_eq!(body(&decision)["code"], "operator_declined");
            assert_reason(&decision, "person");
            assert!(body(&decision)["detail"].get("device").is_none());
        }
        let verdict = result(&mut relay.rx).await;
        assert!(verdict.counted);
        assert_eq!(verdict.request_id, body(&outbound)["request_id"]);
        assert_eq!(verdict.device, DEVICE);
        assert_eq!(
            event(&mut events).await,
            Event::Withdraw("answered_on_device".into())
        );
        let event_frame = receive(&mut activity).await;
        assert_eq!(event_frame.header.ty, FrameType::StreamData);
        let entry = &body(&event_frame)["entry"];
        assert_eq!(entry["kind"], "operator_confirm_outcome");
        assert_eq!(entry["summary"], "Operator confirmation answered");
        assert_eq!(
            entry["details"],
            json!({"outcome":outcome, "device":DEVICE, "asking_module":ASKING_MODULE, "request_id":body(&outbound)["request_id"]})
        );

        provider.release();
        assert_eq!(event(&mut events).await, Event::Returned);
        let confirms = f.forwarding.operator_confirms();
        wait_for(&confirms, || confirms.lock().prompt.is_none()).await;
        assert!(asker.rx.try_recv().is_err());
        assert!(relay.rx.try_recv().is_err());
        assert!(activity.try_recv().is_err());
        let remote_outcome = if outcome == PresenceOutcome::Verified {
            "verified"
        } else {
            "declined"
        };
        assert_audit(
            &logs.lock().unwrap(),
            "asked",
            Some(remote_outcome),
            None,
            "device",
        );
    }
}

async fn wait_for(confirms: &OperatorConfirms, mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while !predicate() {
            confirms.answer_processed.notified().await;
        }
    })
    .await
    .expect("broker state did not settle");
}

#[tokio::test]
async fn any_device_unavailable_or_malformed_reply_leaves_local_prompt() {
    for (reply, remote_outcome, remote_reason) in [
        (
            Some((
                FrameType::Response,
                json!({"op":"presence.request","outcome":"unavailable","reason":"not_connected"}),
            )),
            "unavailable",
            Some("not_connected"),
        ),
        (
            Some((
                FrameType::Response,
                json!({"op":"presence.request","outcome":"unavailable","reason":"private_token_from_remote"}),
            )),
            "unavailable",
            Some("unknown"),
        ),
        (
            Some((
                FrameType::Response,
                json!({"op":"presence.request","outcome":"verified"}),
            )),
            "malformed",
            None,
        ),
        (
            Some((
                FrameType::Response,
                json!({"op":"presence.request","outcome":"declined","device":"invalid"}),
            )),
            "malformed",
            None,
        ),
        (
            Some((
                FrameType::Error,
                json!({"code":"unsupported_op","message":"no handler"}),
            )),
            "unavailable",
            None,
        ),
        (None, "unavailable", None),
    ] {
        let (logs, _guard) = crate::test_logs::start_capture("subc_daemon::operator_confirm");
        let (provider, mut events) =
            Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
        let f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
        let mut relay = register_with_results(&f).await;
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        assert!(matches!(event(&mut events).await, Event::Shown(_)));
        let outbound = relay.request().await;
        if let Some((ty, reply)) = reply {
            relay
                .reply(&f, frame(ty, outbound.header.corr, reply))
                .await;
        } else {
            f.handler
                .cleanup_connection(relay.ctx.connection_id)
                .unwrap();
        }
        let confirms = f.forwarding.operator_confirms();
        wait_for(&confirms, || {
            confirms.lock().prompt.as_ref().is_some_and(|active| {
                active.committed || active.any_device.as_ref().unwrap().cancel_remote.is_none()
            })
        })
        .await;
        let still_pending = !confirms.lock().prompt.as_ref().unwrap().committed;
        assert!(asker.rx.try_recv().is_err());
        provider.release();
        assert!(still_pending, "a non-answer must not decide the request");
        assert_confirmed(&receive(&mut asker.rx).await);
        assert!(relay.rx.try_recv().is_err());
        assert_audit(
            &logs.lock().unwrap(),
            "asked",
            Some(remote_outcome),
            remote_reason,
            "local",
        );
    }
}

#[tokio::test]
async fn any_device_local_provider_failure_is_not_final_while_remote_pending() {
    for (local, remote, reason) in [
        (ProviderResult::Unavailable, PresenceOutcome::Verified, None),
        (
            ProviderResult::Unavailable,
            PresenceOutcome::Unavailable,
            Some("provider_error"),
        ),
        (
            ProviderResult::NoPresence,
            PresenceOutcome::Unavailable,
            Some("no_presence"),
        ),
    ] {
        let f = Fixture::new(Arc::new(Immediate(local)), OperatorLimits::default());
        let mut relay = register(&f).await;
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        let outbound = relay.request().await;
        let confirms = f.forwarding.operator_confirms();
        wait_for(&confirms, || {
            confirms
                .lock()
                .prompt
                .as_ref()
                .is_none_or(Active::local_finished)
        })
        .await;
        assert!(asker.rx.try_recv().is_err());
        relay
            .reply(&f, remote_reply(outbound.header.corr, remote))
            .await;
        let decision = receive(&mut asker.rx).await;
        if let Some(reason) = reason {
            assert_unavailable(&decision, reason);
        } else {
            assert_confirmed(&decision);
        }
    }
}

/// Nobody was at this computer, and nobody answered on a phone: the module hears
/// that nobody answered. What the person can set up here stays the reason.
#[tokio::test]
async fn any_device_remote_deadline_says_that_nobody_answered() {
    for (local, reason) in [
        (ProviderResult::NoPresence, "timeout"),
        (ProviderResult::Unavailable, "timeout"),
        (
            ProviderResult::SetupRequired,
            "operator_prompt_setup_required",
        ),
        (ProviderResult::UnsupportedPlatform, "unsupported_platform"),
    ] {
        remote_deadline(local, reason).await;
    }
}

/// Connected Devices can end the question a moment earlier, by its own clock.
#[tokio::test]
async fn any_device_reply_that_nobody_answered_counts_like_the_deadline() {
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::NoPresence)),
        OperatorLimits::default(),
    );
    let mut relay = register(&f).await;
    let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    let outbound = relay.request().await;
    let reply = PresenceReply::new(PresenceOutcome::Unavailable, Some("timed_out".into()));
    let reply = frame(
        FrameType::Response,
        outbound.header.corr,
        serde_json::to_value(reply).unwrap(),
    );
    relay.reply(&f, reply).await;
    assert_unavailable(&receive(&mut asker.rx).await, "timeout");
}

async fn remote_deadline(local: ProviderResult, reason: &str) {
    let (logs, _guard) = crate::test_logs::start_capture("subc_daemon::operator_confirm");
    let f = Fixture::new(Arc::new(Immediate(local)), OperatorLimits::default());
    let mut relay = register(&f).await;
    let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    let outbound = relay.request().await;
    let confirms = f.forwarding.operator_confirms();
    wait_for(&confirms, || {
        confirms
            .lock()
            .prompt
            .as_ref()
            .is_none_or(Active::local_finished)
    })
    .await;
    let (arrived, deadline) = {
        let state = confirms.lock();
        let request = &state.prompt.as_ref().unwrap().request;
        (request.arrived, request.question_deadline)
    };
    // Modules in use give up 290 seconds after they asked.
    assert_eq!(deadline - arrived, Duration::from_secs(285));
    tokio::time::pause();
    tokio::time::advance(
        deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
    )
    .await;
    relay.assert_cancel(outbound.header.corr).await;
    tokio::time::resume();
    assert_unavailable(&receive(&mut asker.rx).await, reason);
    assert_audit(
        &logs.lock().unwrap(),
        "asked",
        Some("timeout"),
        None,
        "local",
    );
}

#[tokio::test]
async fn a_phone_can_still_answer_when_the_account_has_no_password() {
    use no_password_tests::{computer, no_password, OwnPassword};
    for (remote, refused) in [
        (PresenceOutcome::Verified, false),
        (PresenceOutcome::Unavailable, true),
    ] {
        let provider = Arc::new(OwnPassword::default());
        let f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
        computer(&f, no_password);
        let mut relay = register(&f).await;
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        let outbound = relay.request().await;
        let confirms = f.forwarding.operator_confirms();
        wait_for(&confirms, || {
            confirms
                .lock()
                .prompt
                .as_ref()
                .is_none_or(Active::local_finished)
        })
        .await;
        assert!(asker.rx.try_recv().is_err(), "the phone is still asked");
        relay
            .reply(&f, remote_reply(outbound.header.corr, remote))
            .await;
        let decision = receive(&mut asker.rx).await;
        if refused {
            assert_unavailable(&decision, "account_without_password");
        } else {
            assert_confirmed(&decision);
        }
        assert_eq!(provider.asked(), 0);
    }
}
