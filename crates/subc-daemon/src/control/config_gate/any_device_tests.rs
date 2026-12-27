use super::*;
use crate::operator_confirm::{
    DeclineKey, OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderResult,
};
use std::sync::mpsc as blocking;
use subc_config::{ApplyKind, ApprovalChannel, FieldChange, Layer, RecordedValue};
use subc_protocol::session::{AnyDevicePresenceRequest, PresenceOutcome, PresenceReply};

const DEVICE: &str = "0123456789abcdef0123456789abcdef";

struct Prompt {
    text: String,
    answer: blocking::Sender<ProviderResult>,
    withdrawn: tokio::sync::oneshot::Receiver<String>,
}

struct Withdraw {
    answer: Option<blocking::Sender<ProviderResult>>,
    reason: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<String>>>,
}

impl OperatorWithdraw for Withdraw {
    fn withdraw(&self, reason: &str) {
        if let Some(notify) = self.reason.lock().unwrap().take() {
            let _ = notify.send(reason.into());
        }
        if let Some(answer) = &self.answer {
            let _ = answer.send(ProviderResult::Unavailable);
        }
    }
}

struct Local {
    ready: bool,
    ignores_withdraw: bool,
    shown: mpsc::UnboundedSender<Prompt>,
}

impl OperatorProvider for Local {
    fn config_gate_ready(&self) -> bool {
        self.ready
    }

    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        panic!("a settings question must use strict presence")
    }

    fn prompt_gate(
        &self,
        text: &str,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        let (answer, result) = blocking::channel();
        let (reason, withdrawn) = tokio::sync::oneshot::channel();
        publish(Arc::new(Withdraw {
            answer: (!self.ignores_withdraw).then(|| answer.clone()),
            reason: std::sync::Mutex::new(Some(reason)),
        }));
        let _ = self.shown.send(Prompt {
            text: text.into(),
            answer,
            withdrawn,
        });
        result
            .recv_timeout(PHONE_CARD_BOUND)
            .unwrap_or(ProviderResult::Unavailable)
    }
}

async fn paired_fixture() -> Fixture {
    Fixture::build_with_presence(false, false, None, None, true).await
}

fn provider(fixture: &Fixture, ready: bool) -> mpsc::UnboundedReceiver<Prompt> {
    install_provider(fixture, ready, false, OperatorLimits::default())
}

fn install_provider(
    fixture: &Fixture,
    ready: bool,
    ignores_withdraw: bool,
    limits: OperatorLimits,
) -> mpsc::UnboundedReceiver<Prompt> {
    let (shown, events) = mpsc::unbounded_channel();
    fixture.owner.set_os_prompt_policy_for_tests();
    fixture.handler.forwarding.operator_confirms().configure(
        Arc::new(Local {
            ready,
            ignores_withdraw,
            shown,
        }),
        limits,
    );
    events
}

fn field(module: &str, path: &str, old: serde_json::Value, new: serde_json::Value) -> FieldChange {
    let mut field = FieldChange::new(
        module,
        path,
        RecordedValue::new(old),
        RecordedValue::new(new),
        ApplyKind::Live,
    );
    field.old_source = Layer::User;
    field.new_source = Layer::User;
    field
}

fn review(fixture: &mut Fixture, kind: PlanKind, fields: Vec<FieldChange>) {
    fixture.plan = fixture
        .owner
        .finish_plan(fixture.owner.prepare(kind).unwrap(), |old, new| {
            let mut changes = daemon_review(old, new)?;
            changes.fields.extend(fields);
            Ok(changes)
        })
        .unwrap();
}

fn review_limit(fixture: &mut Fixture) {
    review(
        fixture,
        PlanKind::Change,
        vec![field("a", "/limit", json!(1), json!(2))],
    );
}

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(PHONE_CARD_BOUND, future)
        .await
        .expect("settings approval did not progress")
}

async fn outgoing(fixture: &mut Fixture) -> crate::router::OutboundFrame {
    bounded(fixture.frames.recv())
        .await
        .expect("Connected Devices frame")
}

async fn request(fixture: &mut Fixture) -> (u64, AnyDevicePresenceRequest) {
    let mut outbound = outgoing(fixture).await;
    assert_eq!(outbound.frame.header.ty, FrameType::Request);
    assert_eq!(
        (outbound.frame.header.channel, outbound.frame.header.epoch),
        (0, 0)
    );
    let body = serde_json::from_slice(&outbound.frame.body).unwrap();
    if let Some(flushed) = outbound.flushed.take() {
        let _ = flushed.send(());
    }
    (outbound.frame.header.corr, body)
}

fn answer(fixture: &Fixture, corr: u64, outcome: PresenceOutcome) {
    let mut reply = PresenceReply::new(
        outcome,
        (outcome == PresenceOutcome::Unavailable).then(|| "timed_out".into()),
    );
    if outcome != PresenceOutcome::Unavailable {
        reply.device = Some(DEVICE.into());
    }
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

async fn assert_answer(
    fixture: &Fixture,
    apply: tokio::task::JoinHandle<std::result::Result<ConfigControlResponse, GateError>>,
    yes: bool,
) {
    let result = bounded(apply).await.unwrap();
    let history = fixture.owner.history().unwrap().0;
    if yes {
        assert!(matches!(
            result.unwrap(),
            ConfigControlResponse::Applied { generation: 2, .. }
        ));
        let approval = history.iter().find(|row| row.id == 2).unwrap();
        assert_eq!(approval.approval_channel, ApprovalChannel::OsPrompt);
        assert_eq!(approval.plan_digest, fixture.plan.digest);
    } else {
        let error = result.unwrap_err();
        assert_eq!(error.code, "approval_declined");
        let detail = error.wire_detail.expect("a refusal says its cause");
        assert_eq!(detail["causes"][0]["code"], "verify_declined");
        assert!(
            detail.get("reason").is_none(),
            "a person's no is not a timeout"
        );
        assert_eq!(history.len(), 1);
    }
}

#[tokio::test]
async fn config_apply_any_device_first_answer_withdraws_the_other_prompt() {
    for (remote, yes) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut fixture = paired_fixture().await;
        review_limit(&mut fixture);
        let mut prompts = provider(&fixture, true);
        let apply = fixture.apply();
        let (corr, question) = request(&mut fixture).await;
        let shown = bounded(prompts.recv()).await.unwrap();
        assert!(
            shown.text.starts_with("Change a /limit from 1 to 2."),
            "{}",
            shown.text
        );
        assert_eq!(question.summary, shown.text);
        assert_eq!(question.asked_by, "a program that CortexKit can't identify");
        if remote {
            answer(
                &fixture,
                corr,
                if yes {
                    PresenceOutcome::Verified
                } else {
                    PresenceOutcome::Declined
                },
            );
            assert_eq!(
                bounded(shown.withdrawn).await.unwrap(),
                "answered_on_device"
            );
        } else {
            shown
                .answer
                .send(if yes {
                    ProviderResult::Approved
                } else {
                    ProviderResult::Declined
                })
                .unwrap();
            let cancel = outgoing(&mut fixture).await.frame;
            assert_eq!(cancel.header.ty, FrameType::Cancel);
            assert_eq!(cancel.header.corr, corr);
            assert!(cancel.body.is_empty());
            answer(
                &fixture,
                corr,
                if yes {
                    PresenceOutcome::Declined
                } else {
                    PresenceOutcome::Verified
                },
            );
        }
        assert_answer(&fixture, apply, yes).await;
        fixture.stop().await;
    }
}

#[tokio::test]
async fn config_apply_any_device_works_without_a_local_provider() {
    let mut fixture = paired_fixture().await;
    review_limit(&mut fixture);
    let mut prompts = provider(&fixture, false);
    fixture.handler = Arc::new(
        Arc::try_unwrap(fixture.handler)
            .ok()
            .unwrap()
            .with_activity_ledger(&fixture.scratch.0, "test".into()),
    );
    let (events, mut activity) = mpsc::channel(8);
    let subscriber = RouteCtx {
        connection_id: CALLER,
        egress: crate::FrameSink::new(events),
    };
    let subscribe = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        17,
        br#"{"op":"activity.subscribe"}"#.to_vec(),
    )
    .unwrap();
    assert!(fixture
        .handler
        .handle_control_frame(&subscriber, subscribe)
        .await
        .unwrap()
        .is_empty());

    let mut apply = fixture.apply();
    let (corr, question) = tokio::select! {
        sent = request(&mut fixture) => sent,
        result = &mut apply => panic!("apply ended before asking a device: {result:?}"),
    };
    answer(&fixture, corr, PresenceOutcome::Verified);
    assert_answer(&fixture, apply, true).await;
    assert!(prompts.try_recv().is_err());
    let activity = bounded(activity.recv()).await.unwrap().frame;
    assert_eq!(activity.header.ty, FrameType::StreamData);
    let body: serde_json::Value = serde_json::from_slice(&activity.body).unwrap();
    assert_eq!(body["entry"]["kind"], "operator_confirm_outcome");
    assert_eq!(
        body["entry"]["details"],
        json!({
            "asking_module":"config.apply", "outcome":"verified", "device":DEVICE,
            "request_id":question.request_id,
        })
    );
    fixture.stop().await;
}

#[tokio::test]
async fn config_apply_any_device_timeout_is_not_a_decline_by_a_person() {
    let mut fixture = paired_fixture().await;
    review_limit(&mut fixture);
    let _prompts = provider(&fixture, false);
    let apply = fixture.apply();
    let (corr, _) = request(&mut fixture).await;
    answer(&fixture, corr, PresenceOutcome::Unavailable);
    let error = bounded(apply).await.unwrap().unwrap_err();
    assert_eq!(error.code, "approval_declined");
    let detail = error.wire_detail.unwrap();
    assert_eq!(detail["reason"], "timeout");
    assert_eq!(detail["causes"][0]["code"], "verify_timed_out");
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn config_apply_any_device_while_local_provider_is_stuck() {
    for outcome in [
        PresenceOutcome::Verified,
        PresenceOutcome::Declined,
        PresenceOutcome::Unavailable,
    ] {
        let mut fixture = paired_fixture().await;
        review_limit(&mut fixture);
        let mut prompts = install_provider(
            &fixture,
            true,
            true,
            OperatorLimits {
                stuck_grace: std::time::Duration::from_millis(10),
                ..Default::default()
            },
        );
        let confirms = fixture.handler.forwarding.operator_confirms();
        let previous = tokio::spawn({
            let confirms = Arc::clone(&confirms);
            async move {
                let (events, _) = mpsc::channel(1);
                let ctx = RouteCtx {
                    connection_id: CALLER,
                    egress: crate::FrameSink::new(events),
                };
                let frame =
                    Frame::build(FrameType::Request, control_flags(), 0, 0, 19, vec![]).unwrap();
                confirms
                    .approve_config_gate(
                        &ctx,
                        &frame,
                        (
                            "config.apply",
                            crate::privileged_prompt::Question::new(false, |_| {
                                "Earlier question".into()
                            }),
                        ),
                        "test caller".into(),
                        DeclineKey::Connection(CALLER),
                        None,
                    )
                    .await
            }
        });
        let old = bounded(prompts.recv()).await.unwrap();
        assert!(confirms.cancel(CALLER, 19));
        assert_eq!(bounded(old.withdrawn).await.unwrap(), "caller_cancelled");
        bounded(previous).await.unwrap();
        bounded(async {
            while confirms.config_gate_ready() {
                tokio::task::yield_now().await;
            }
        })
        .await;

        let mut apply = fixture.apply();
        let (corr, question) = tokio::select! {
            sent = request(&mut fixture) => sent,
            result = &mut apply => panic!("apply ended before asking a device: {result:?}"),
            shown = prompts.recv() => panic!("the stuck provider was called again: {}", shown.unwrap().text),
        };
        assert!(question.summary.starts_with("Change a /limit from 1 to 2."));
        answer(&fixture, corr, outcome);
        if outcome == PresenceOutcome::Unavailable {
            let error = bounded(apply).await.unwrap().unwrap_err();
            assert_eq!(error.code, "approval_declined");
            let detail = error.wire_detail.unwrap();
            assert_eq!(detail["reason"], "timeout");
            assert_eq!(detail["causes"][0]["code"], "verify_timed_out");
            assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
        } else {
            assert_answer(&fixture, apply, outcome == PresenceOutcome::Verified).await;
        }
        assert!(!confirms.config_gate_ready());
        assert!(prompts.try_recv().is_err());
        old.answer.send(ProviderResult::Approved).unwrap();
        fixture.stop().await;
    }
}

#[tokio::test]
async fn config_apply_any_device_declines_count_toward_the_normal_cooldown() {
    let mut fixture = paired_fixture().await;
    review_limit(&mut fixture);
    let _prompts = provider(&fixture, false);
    for apply_corr in 1..=3 {
        let apply = fixture.apply_with_corr(apply_corr);
        let (corr, _) = request(&mut fixture).await;
        answer(&fixture, corr, PresenceOutcome::Declined);
        assert_answer(&fixture, apply, false).await;
    }
    let error = bounded(fixture.apply_with_corr(4))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, "approval_declined");
    let detail = error.wire_detail.unwrap();
    assert_eq!(detail["reason"], "backoff");
    assert!(detail["retry_after_ms"].as_u64().unwrap() > 0);
    assert_no_device_question(&mut fixture);
    fixture.stop().await;
}

fn assert_no_device_question(fixture: &mut Fixture) {
    assert!(!fixture
        .handler
        .forwarding
        .operator_confirms()
        .is_asking_paired_devices_for_test());
    assert!(fixture.frames.try_recv().is_err());
}

#[tokio::test]
async fn config_apply_any_device_does_not_send_back_to_a_paired_route() {
    use crate::forwarding::{ModuleRouteKey, RouteBindRelayOutcome};
    let mut fixture = paired_fixture().await;
    review_limit(&mut fixture);
    let mut prompts = provider(&fixture, true);
    let forwarding = &fixture.handler.forwarding;
    let (client, mut frames) = mpsc::channel(8);
    let pending = forwarding
        .begin_route_bind_relay_for_test(CALLER, crate::FrameSink::new(client), 2, "callosum")
        .unwrap();
    forwarding
        .complete_pending_relay(PHONE, pending.corr, RouteBindRelayOutcome::Accepted)
        .unwrap();
    assert_eq!(
        bounded(frames.recv()).await.unwrap().frame.header.ty,
        FrameType::Response
    );
    forwarding.alter_operator_binding_for_test(
        ModuleRouteKey {
            endpoint: pending.endpoint,
            channel: pending.module_channel,
        },
        |binding| {
            binding.principal = subc_protocol::Principal::Reserved {
                module_id: "callosum".into(),
            };
            binding.harness = format!("fed-app:{DEVICE}");
        },
    );
    let apply = fixture.apply();
    let prompt = bounded(prompts.recv()).await.unwrap();
    assert_no_device_question(&mut fixture);
    prompt.answer.send(ProviderResult::Approved).unwrap();
    assert_answer(&fixture, apply, true).await;
    fixture.stop().await;
}

#[tokio::test]
async fn config_apply_any_device_does_not_send_back_to_connected_devices() {
    let mut fixture = paired_fixture().await;
    review_limit(&mut fixture);
    let mut prompts = provider(&fixture, true);
    // Let the request reach the presence question instead of proposing a settings card.
    fixture.handler = Arc::new(
        Arc::try_unwrap(fixture.handler)
            .ok()
            .unwrap()
            .with_test_phone_shortcut(false),
    );
    fixture.handler.observed_peers.lock().unwrap().insert(
        PHONE,
        subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid()),
    );
    let mut apply = fixture.apply_as(PHONE, 881);
    let prompt = tokio::select! {
        shown = bounded(prompts.recv()) => shown.unwrap(),
        response = &mut apply => panic!("the carrier did not reach local presence: {response:?}"),
    };
    assert_no_device_question(&mut fixture);
    prompt.answer.send(ProviderResult::Approved).unwrap();
    assert_answer(&fixture, apply, true).await;
    fixture.stop().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn config_apply_any_device_leaves_a_long_question_on_this_computer() {
    let mut fixture = paired_fixture().await;
    let after = "after the approved settings are changed";
    std::fs::write(
        fixture.scratch.0.join("cortexkit/a.jsonc"),
        serde_json::to_vec(&json!({"limit":1,"first":after,"second":after,"third":after})).unwrap(),
    )
    .unwrap();
    review(
        &mut fixture,
        PlanKind::Change,
        ["/first", "/second", "/third"]
            .map(|path| field("a", path, json!("before"), json!(after)))
            .to_vec(),
    );
    let mut prompts = provider(&fixture, true);
    let apply = fixture.apply();
    let prompt = bounded(prompts.recv()).await.unwrap();
    assert!(prompt.text.chars().count() > 200);
    assert_no_device_question(&mut fixture);
    prompt.answer.send(ProviderResult::Approved).unwrap();
    assert_answer(&fixture, apply, true).await;
    fixture.stop().await;
}

#[tokio::test]
async fn config_apply_any_device_rechecks_the_settings_after_a_device_says_yes() {
    let mut fixture = paired_fixture().await;
    let prepared = fixture
        .owner
        .prepare_pending_settings()
        .await
        .unwrap()
        .unwrap();
    fixture.plan = fixture
        .owner
        .finish_plan(prepared, |old, new| {
            let mut changes = daemon_review(old, new)?;
            changes
                .fields
                .push(field("a", "/limit", json!(1), json!(2)));
            Ok(changes)
        })
        .unwrap();
    let _prompts = provider(&fixture, false);
    let apply = fixture.apply();
    let (corr, _) = request(&mut fixture).await;
    std::fs::write(
        fixture.scratch.0.join("cortexkit/a.jsonc"),
        b"{\"limit\":3}",
    )
    .unwrap();
    answer(&fixture, corr, PresenceOutcome::Verified);
    assert_eq!(
        bounded(apply).await.unwrap().unwrap_err().code,
        "plan_stale"
    );
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn config_apply_any_device_waits_for_the_previous_settings_card_withdrawal() {
    let mut fixture = paired_fixture().await;
    let mut prompts = provider(&fixture, true);
    let card_apply = fixture.apply();
    let (card_corr, card) = fixture.request().await;
    let duplicate = fixture.apply_with_corr(882);
    assert_eq!(
        bounded(duplicate).await.unwrap().unwrap_err().code,
        "config_approval_pending"
    );
    assert!(fixture.frames.try_recv().is_err());

    review_limit(&mut fixture);
    assert_ne!(card.plan_digest, fixture.plan.digest);
    let apply = fixture.apply_with_corr(883);
    let mut cancel = outgoing(&mut fixture).await;
    assert_eq!(
        cancel.frame.header.ty,
        FrameType::Cancel,
        "withdraw the card before asking for presence"
    );
    assert_eq!(cancel.frame.header.corr, card_corr);
    if let Some(flushed) = cancel.flushed.take() {
        let _ = flushed.send(());
    }
    let (corr, _) = request(&mut fixture).await;
    let shown = bounded(prompts.recv()).await.unwrap();
    fixture.answer(PHONE, card_corr, &card);
    assert!(bounded(card_apply).await.unwrap().is_err());
    assert!(
        !apply.is_finished(),
        "the withdrawn card cannot answer the new question"
    );
    answer(&fixture, corr, PresenceOutcome::Verified);
    assert_eq!(
        bounded(shown.withdrawn).await.unwrap(),
        "answered_on_device"
    );
    assert_answer(&fixture, apply, true).await;
    fixture.stop().await;
}

#[tokio::test]
async fn config_apply_any_device_does_not_offer_connected_devices_settings() {
    let mut fixture = paired_fixture().await;
    std::fs::write(
        fixture.scratch.0.join("cortexkit/a.jsonc"),
        b"{\"limit\":1}",
    )
    .unwrap();
    std::fs::write(
        fixture.scratch.0.join("cortexkit/callosum.jsonc"),
        b"{\"limit\":2}",
    )
    .unwrap();
    review(
        &mut fixture,
        PlanKind::Change,
        vec![field("callosum", "/limit", json!(1), json!(2))],
    );
    let _prompts = provider(&fixture, true);
    let apply = fixture.apply();
    assert_eq!(
        bounded(apply).await.unwrap().unwrap_err().code,
        "approval_surface_unavailable"
    );
    assert_no_device_question(&mut fixture);
    fixture.stop().await;
}

#[tokio::test]
async fn config_apply_any_device_leaves_the_proxy_question_local() {
    let mut fixture = paired_fixture().await;
    std::fs::write(
        fixture.scratch.0.join("cortexkit/a.jsonc"),
        b"{\"limit\":1}",
    )
    .unwrap();
    std::fs::write(
        fixture.scratch.0.join("cortexkit/daemon.jsonc"),
        br#"{"proxy":{"address":"http://proxy.example:8080"}}"#,
    )
    .unwrap();
    review(&mut fixture, PlanKind::Change, vec![]);
    let mut prompts = provider(&fixture, true);
    let apply = fixture.apply();
    let shown = bounded(prompts.recv()).await.unwrap();
    assert!(shown
        .text
        .starts_with("Use the proxy http://proxy.example:8080"));
    assert_no_device_question(&mut fixture);
    shown.answer.send(ProviderResult::Declined).unwrap();
    assert_answer(&fixture, apply, false).await;
    fixture.stop().await;
}

#[tokio::test]
async fn config_apply_any_device_does_not_offer_a_module_program_change() {
    let mut fixture = paired_fixture().await;
    std::fs::write(
        fixture.scratch.0.join("cortexkit/a.jsonc"),
        b"{\"limit\":1}",
    )
    .unwrap();
    let path = fixture.scratch.0.join("subc.jsonc");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["modules"]["a"]["program"] = json!("/usr/bin/false");
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    review(&mut fixture, PlanKind::Change, vec![]);
    let mut prompts = provider(&fixture, true);
    let mut apply = fixture.apply();
    bounded(async {
        tokio::select! {
            shown = prompts.recv() => {
                assert_no_device_question(&mut fixture);
                shown.unwrap().answer.send(ProviderResult::Declined).unwrap();
                assert_answer(&fixture, apply, false).await;
            }
            result = &mut apply => {
                assert!(result.unwrap().is_err(), "a module program cannot change without approval");
                assert_no_device_question(&mut fixture);
            }
            outbound = fixture.frames.recv() => {
                let card: ConsentRequest = serde_json::from_slice(&outbound.unwrap().frame.body)
                    .expect("a module program may require a review but not a presence request");
                assert_eq!(card.plan_digest, fixture.plan.digest);
                apply.abort();
                assert!(apply.await.unwrap_err().is_cancelled());
            }
        }
    }).await;
    fixture.stop().await;
}

#[tokio::test]
async fn config_apply_any_device_does_not_offer_turning_settings_protection_off_or_on() {
    let mut fixture = paired_fixture().await;
    let mut prompts = provider(&fixture, true);
    review(&mut fixture, PlanKind::Unstamp, vec![]);
    let apply = fixture.apply();
    let prompt = bounded(prompts.recv()).await.unwrap();
    assert!(prompt.text.starts_with("Turn off Settings protection"));
    assert_no_device_question(&mut fixture);
    prompt.answer.send(ProviderResult::Approved).unwrap();
    assert!(matches!(
        bounded(apply).await.unwrap().unwrap(),
        ConfigControlResponse::Applied { .. }
    ));

    review(&mut fixture, PlanKind::Stamp, vec![]);
    let mut apply = fixture.apply();
    bounded(async {
        tokio::select! {
            shown = prompts.recv() => {
                let shown = shown.unwrap();
                assert!(shown.text.starts_with("Turn on Settings protection"));
                assert_no_device_question(&mut fixture);
                shown.answer.send(ProviderResult::Declined).unwrap();
                assert_eq!(apply.await.unwrap().unwrap_err().code, "approval_declined");
            }
            result = &mut apply => {
                assert_eq!(result.unwrap().unwrap_err().code, "approval_surface_unavailable");
                assert_no_device_question(&mut fixture);
            }
            _ = fixture.frames.recv() => panic!("a stamp must not ask Connected Devices"),
        }
    })
    .await;
    fixture.stop().await;
}
