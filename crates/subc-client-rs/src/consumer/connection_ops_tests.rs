use super::*;
use crate::{AppLaunchCheck, ConnectionDevBuild};
use serde_json::json;

pub(super) fn fake_consumer() -> (Arc<SubcConsumer>, mpsc::Receiver<WriteCommand>) {
    let shared = Arc::new(Shared::new(PathBuf::new(), ConsumerOptions::default()));
    let (writer, rx) = mpsc::channel(1);
    shared.lock_inner().writer = Some(writer);
    shared.lock_inner().daemon_ver = "0.39.0".into();
    (Arc::new(SubcConsumer { shared }), rx)
}

pub(super) async fn answer(
    consumer: &SubcConsumer,
    request: WriteCommand,
    ty: FrameType,
    body: serde_json::Value,
) {
    assert_eq!(request.frame.header.channel, 0);
    let frame = Frame::build(
        ty,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        request.frame.header.corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    assert!(dispatch_frame(&consumer.shared, 1, frame).await);
}

#[tokio::test]
async fn describe_connection_decodes_facts_and_only_unknown_control_op_is_older() {
    for (ty, body) in [
        (
            FrameType::Response,
            json!({"op":"connection.describe", "local":true, "operator_app":{"app":"fixture", "pid":42}}),
        ),
        (
            FrameType::Response,
            json!({"op":"connection.describe", "local":true, "check_incomplete":true}),
        ),
        (
            FrameType::Error,
            json!({"code":"unknown_control_op", "message":"unknown client control op"}),
        ),
        (
            FrameType::Error,
            json!({"code":"unsupported_control_frame", "message":"not an older client dispatcher"}),
        ),
        (
            FrameType::Error,
            json!({"code":"invalid_control_body", "message":"bad request"}),
        ),
        (FrameType::Response, json!({"op":"app.open", "local":true})),
    ] {
        let (consumer, mut rx) = fake_consumer();
        let call_consumer = consumer.clone();
        let call = tokio::spawn(async move { call_consumer.describe_connection().await });
        let request = rx.recv().await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
            json!({"op":"connection.describe"})
        );
        answer(&consumer, request, ty, body.clone()).await;
        let result = call.await.unwrap();
        match body["code"].as_str() {
            Some("unknown_control_op") => assert!(result.unwrap().is_none()),
            Some(code) => assert_eq!(result.unwrap_err().code(), Some(code)),
            None if body["op"] == "connection.describe" => {
                let facts = result.unwrap().unwrap();
                assert!(facts.local());
                if body["check_incomplete"] == true {
                    assert!(facts.check_incomplete());
                    assert_eq!(facts.operator_app(), None);
                } else {
                    assert!(!facts.check_incomplete());
                    assert_eq!(
                        facts.operator_app(),
                        Some(&subc_protocol::peer::OperatorApp::new("fixture", 42))
                    );
                }
                assert_eq!(facts.dev_build(), None);
            }
            None => assert_eq!(
                result.unwrap_err().not_sent_cause(),
                Some(NotSentCause::InvalidResponse)
            ),
        }
    }
}

#[tokio::test]
async fn describe_connection_preserves_dev_build_diagnostics_without_a_stamp() {
    for (dev_build, expected) in [
        (
            json!({"status":"untrusted", "cdhash":"0123456789abcdef0123456789abcdef01234567"}),
            ConnectionDevBuild::Untrusted {
                cdhash: "0123456789abcdef0123456789abcdef01234567".into(),
            },
        ),
        (
            json!({"status":"ineligible", "reason":"Hardened runtime is required."}),
            ConnectionDevBuild::Ineligible {
                reason: "Hardened runtime is required.".into(),
            },
        ),
        (
            json!({"status":"unavailable", "reason":"The keychain could not be read."}),
            ConnectionDevBuild::Unavailable {
                reason: "The keychain could not be read.".into(),
            },
        ),
    ] {
        let (consumer, mut rx) = fake_consumer();
        let caller = consumer.clone();
        let call = tokio::spawn(async move { caller.describe_connection().await });
        let request = rx.recv().await.unwrap();
        answer(
            &consumer,
            request,
            FrameType::Response,
            json!({"op":"connection.describe", "local":true, "dev_build":dev_build}),
        )
        .await;
        let facts = call.await.unwrap().unwrap().unwrap();
        assert!(facts.local());
        assert_eq!(facts.operator_app(), None);
        assert_eq!(facts.dev_build(), Some(&expected));
    }
}

async fn launch_check_reply(
    ty: FrameType,
    body: serde_json::Value,
) -> Result<Option<AppLaunchCheck>, CallError> {
    let (consumer, mut rx) = fake_consumer();
    let caller = consumer.clone();
    let call = tokio::spawn(async move { caller.app_launch_check().await });
    let request = rx.recv().await.unwrap();
    assert_eq!(request.frame.header.ty, FrameType::Request);
    assert_eq!(request.frame.header.epoch, 0);
    assert_eq!(
        request.frame.body.as_slice(),
        br#"{"op":"app.trusted","launch_check":true}"#,
    );
    answer(&consumer, request, ty, body).await;
    call.await.unwrap()
}

#[tokio::test]
async fn app_launch_check_preserves_readiness_and_refusal_reasons() {
    for (reason, message) in [
        ("ready_test_build", "Test build ready for launch checks."),
        ("ready_release", "Release ready for launch checks."),
        ("digest_changed", "The executable changed since approval."),
    ] {
        let reply = launch_check_reply(
            FrameType::Response,
            json!({
                "op": "app.trusted",
                "entries": [{"sha256": "42".repeat(32), "path": "/build/desktop", "trusted_at": 123}],
                "launch_check": {"reason": reason, "message": message}
            }),
        )
        .await;
        assert_eq!(reply.unwrap(), Some(AppLaunchCheck::new(reason, message)));
    }
}

#[tokio::test]
async fn app_launch_check_returns_none_when_omitted_or_unknown() {
    let missing = launch_check_reply(
        FrameType::Response,
        json!({
            "op": "app.trusted",
            "entries": [{"identifier": "dev.example.desktop", "cdhash": "ac".repeat(20), "version": "1.0", "added_ms": 12}]
        }),
    )
    .await;
    assert_eq!(missing.unwrap(), None);

    let old = launch_check_reply(
        FrameType::Error,
        json!({"code": "unknown_control_op", "message": "unknown client control op"}),
    )
    .await;
    assert_eq!(old.unwrap(), None);
}

#[tokio::test]
async fn app_launch_check_preserves_call_and_protocol_errors() {
    for code in ["caller_not_authorized", "unsupported_control_frame"] {
        let message = "This connection cannot use app.trusted.";
        let reply =
            launch_check_reply(FrameType::Error, json!({"code": code, "message": message})).await;
        assert!(
            matches!(reply, Err(CallError::Module(body)) if body.code == code && body.message == message)
        );
    }

    for malformed in [
        json!({"op": "app.trusted", "entries": [], "launch_check": {"reason": "ready_release"}}),
        json!({"op": "app.trusted", "entries": [{}]}),
        json!({"op": "app.open", "entries": []}),
    ] {
        let error = launch_check_reply(FrameType::Response, malformed)
            .await
            .unwrap_err();
        assert_eq!(error.not_sent_cause(), Some(NotSentCause::InvalidResponse));
    }

    let (consumer, _rx) = fake_consumer();
    consumer.close().await;
    assert!(consumer.app_launch_check().await.is_err());
}

#[tokio::test]
async fn app_open_preserves_successes_future_statuses_and_all_daemon_refusals() {
    for status in ["launched", "already_running", "future_status"] {
        let (consumer, mut rx) = fake_consumer();
        let caller = consumer.clone();
        let call = tokio::spawn(async move { caller.app_open("fixture").await });
        let request = rx.recv().await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
            json!({"op":"app.open", "app":"fixture"})
        );
        answer(
            &consumer,
            request,
            FrameType::Response,
            json!({"op":"app.open", "status":status, "pid":4242}),
        )
        .await;
        let reply = call.await.unwrap().unwrap();
        assert_eq!(serde_json::to_value(&reply).unwrap()["status"], status);
        assert_eq!(reply.pid, 4242);
    }
    for code in subc_control::APP_OPEN_ERROR_CODES
        .into_iter()
        .chain(["future_refusal", "unknown_control_op"])
    {
        let (consumer, mut rx) = fake_consumer();
        let caller = consumer.clone();
        let call = tokio::spawn(async move { caller.app_open("fixture").await });
        answer(
            &consumer,
            rx.recv().await.unwrap(),
            FrameType::Error,
            json!({"code":code, "message":"fixture refusal"}),
        )
        .await;
        assert!(
            matches!(call.await.unwrap(), Err(AppOpenError::Refused { code: actual, message }) if actual == code && message == "fixture refusal")
        );
    }
}

#[tokio::test]
async fn app_open_after_exit_sends_the_flag_and_distinguishes_an_older_service() {
    for (status, deferred) in [("after_exit", true), ("already_running", false)] {
        let (consumer, mut rx) = fake_consumer();
        let caller = consumer.clone();
        let call = tokio::spawn(async move { caller.app_open_after_exit("fixture").await });
        let request = rx.recv().await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
            json!({"op":"app.open", "app":"fixture", "after_exit":true})
        );
        answer(
            &consumer,
            request,
            FrameType::Response,
            json!({"op":"app.open", "status":status, "pid":4242}),
        )
        .await;
        let reply = call.await.unwrap().unwrap();
        assert_eq!(reply.opens_after_exit(), deferred);
        assert_eq!(reply.pid, 4242);
    }
}

#[tokio::test]
async fn connection_operations_preserve_call_failures() {
    let (consumer, _rx) = fake_consumer();
    consumer.close().await;
    assert!(consumer.describe_connection().await.is_err());
    assert!(matches!(
        consumer.app_open("fixture").await,
        Err(AppOpenError::Call(_))
    ));

    let (consumer, mut rx) = fake_consumer();
    let caller = consumer.clone();
    let call = tokio::spawn(async move { caller.app_open("fixture").await });
    answer(
        &consumer,
        rx.recv().await.unwrap(),
        FrameType::Response,
        json!({"op":"wrong", "pid":42, "status":"launched"}),
    )
    .await;
    assert!(matches!(call.await.unwrap(), Err(AppOpenError::Call(_))));
}

#[tokio::test]
async fn app_confirm_maps_typed_outcomes_and_fails_closed() {
    use subc_control::AppConfirmAction::DeleteAccount;

    for (ty, wire, expected) in [
        (
            FrameType::Response,
            json!({"op":"app.confirm", "outcome":"confirmed"}),
            Some(AppConfirmOutcome::Confirmed),
        ),
        (
            FrameType::Error,
            json!({"code":"operator_declined", "message":"refused", "detail":{"reason":"person"}}),
            Some(AppConfirmOutcome::Declined {
                reason: "person".into(),
                retry_after_ms: None,
            }),
        ),
        (
            FrameType::Error,
            json!({"code":"operator_declined", "message":"refused", "detail":{"reason":"backoff", "retry_after_ms":600000}}),
            Some(AppConfirmOutcome::Declined {
                reason: "backoff".into(),
                retry_after_ms: Some(600000),
            }),
        ),
        (
            FrameType::Error,
            json!({"code":"operator_presence_unavailable", "message":"refused", "detail":{"reason":"future_reason"}}),
            Some(AppConfirmOutcome::Unavailable {
                reason: "future_reason".into(),
            }),
        ),
        (
            FrameType::Response,
            json!({"op":"app.confirm", "outcome":"future_outcome"}),
            None,
        ),
        (
            FrameType::Error,
            json!({"code":"operator_carrier_required", "message":"not marked"}),
            None,
        ),
    ] {
        let (consumer, mut rx) = fake_consumer();
        let caller = consumer.clone();
        let call = tokio::spawn(async move { caller.app_confirm(DeleteAccount).await });
        let request = rx.recv().await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
            json!({"op":"app.confirm", "action":"delete_account"})
        );
        answer(&consumer, request, ty, wire.clone()).await;
        let actual = call.await.unwrap();
        if let Some(expected) = expected {
            assert_eq!(actual.unwrap(), expected);
        } else if let Some(code) = wire["code"].as_str() {
            assert_eq!(actual.unwrap_err().code(), Some(code));
        } else {
            assert_eq!(
                actual.unwrap_err().not_sent_cause(),
                Some(NotSentCause::InvalidResponse)
            );
        }
    }
}

#[tokio::test]
async fn app_confirm_screen_reader_exposes_the_window_and_fails_closed() {
    use AppConfirmScreenReaderOutcome as Outcome;

    let summary = "Send a message to SUBC";
    for (reuse, ty, wire, expected) in [
        (
            true,
            FrameType::Response,
            json!({"op":"app.confirm", "outcome":"confirmed", "window_ms":900000}),
            Some(Outcome::Confirmed { window_ms: 900_000 }),
        ),
        (
            false,
            FrameType::Response,
            json!({"op":"app.confirm", "outcome":"confirmed", "window_ms":0}),
            Some(Outcome::Confirmed { window_ms: 0 }),
        ),
        (
            true,
            FrameType::Error,
            json!({"code":"operator_declined", "message":"refused", "detail":{"reason":"backoff", "retry_after_ms":600000}}),
            Some(Outcome::Declined {
                reason: "backoff".into(),
                retry_after_ms: Some(600_000),
            }),
        ),
        (
            true,
            FrameType::Error,
            json!({"code":"operator_presence_unavailable", "message":"refused", "detail":{"reason":"no_presence"}}),
            Some(Outcome::Unavailable {
                reason: "no_presence".into(),
            }),
        ),
        (
            true,
            FrameType::Response,
            json!({"op":"app.confirm", "outcome":"confirmed"}),
            None,
        ),
    ] {
        let (consumer, mut rx) = fake_consumer();
        let caller = consumer.clone();
        let call =
            tokio::spawn(async move { caller.app_confirm_screen_reader(summary, reuse).await });
        let request = rx.recv().await.unwrap();
        let mut sent = json!({"op":"app.confirm", "action":"screen_reader", "summary":summary});
        if reuse {
            sent["reuse"] = json!(true);
        }
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
            sent
        );
        answer(&consumer, request, ty, wire).await;
        let actual = call.await.unwrap();
        if let Some(expected) = expected {
            assert_eq!(actual.unwrap(), expected);
        } else {
            assert_eq!(
                actual.unwrap_err().not_sent_cause(),
                Some(NotSentCause::InvalidResponse)
            );
        }
    }
}

#[tokio::test]
async fn app_confirm_requires_the_screen_reader_helper_for_screen_reader_actions() {
    let (consumer, mut rx) = fake_consumer();
    let result = consumer
        .app_confirm(crate::AppConfirmAction::ScreenReader {
            summary: "Send a message to SUBC".into(),
            reuse: true,
        })
        .await;
    assert!(matches!(result, Err(CallError::NotSent(_))));
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn app_confirm_approve_for_computer_sends_flat_request_fields() {
    let (consumer, mut rx) = fake_consumer();
    let caller = consumer.clone();
    let call = tokio::spawn(async move {
        caller
            .app_confirm(crate::AppConfirmAction::ApproveForComputer {
                computer: "Büro PC".into(),
                summary: "Add a shared workspace".into(),
            })
            .await
    });
    let request = rx.recv().await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
        json!({"op":"app.confirm", "action":"approve_for_computer", "computer":"Büro PC", "summary":"Add a shared workspace"})
    );
    answer(
        &consumer,
        request,
        FrameType::Response,
        json!({"op":"app.confirm", "outcome":"confirmed"}),
    )
    .await;
    assert_eq!(call.await.unwrap().unwrap(), AppConfirmOutcome::Confirmed);
}

#[tokio::test]
async fn app_confirm_approve_grant_sends_each_target_form() {
    use crate::{AppConfirmAction, AppConfirmTargets};

    let summary = "Add a shared workspace";
    for (targets, wire_targets) in [
        (AppConfirmTargets::ThisComputer, json!("this_computer")),
        (AppConfirmTargets::EveryComputer, json!("every_computer")),
        (
            AppConfirmTargets::Names(vec!["Büro PC".into(), "Laptop (ab12)".into()]),
            json!(["Büro PC", "Laptop (ab12)"]),
        ),
        (AppConfirmTargets::Count { count: 7 }, json!({"count": 7})),
    ] {
        let (consumer, mut rx) = fake_consumer();
        let caller = consumer.clone();
        let call = tokio::spawn(async move {
            caller
                .app_confirm(AppConfirmAction::ApproveGrant {
                    targets,
                    summary: summary.into(),
                })
                .await
        });
        let request = rx.recv().await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
            json!({"op":"app.confirm", "action":"approve_grant", "targets":wire_targets, "summary":summary})
        );
        answer(
            &consumer,
            request,
            FrameType::Response,
            json!({"op":"app.confirm", "outcome":"confirmed"}),
        )
        .await;
        assert_eq!(call.await.unwrap().unwrap(), AppConfirmOutcome::Confirmed);
    }
}

#[tokio::test]
async fn app_confirm_drop_cancels_only_accepted_requests_even_with_a_full_writer() {
    use subc_control::AppConfirmAction::DeleteAccount;

    for accepted in [false, true] {
        let (consumer, mut rx) = fake_consumer();
        let mut call = Box::pin(consumer.app_confirm(DeleteAccount));
        let request = tokio::select! {
            result = &mut call => panic!("app.confirm ended before sending: {result:?}"),
            cmd = rx.recv() => cmd.unwrap(),
        };
        let key = request.pending.unwrap();
        if accepted {
            assert!(consumer.shared.mark_pending_accepted(key));
        }
        let writer = consumer.shared.lock_inner().writer.clone().unwrap();
        let other = Frame::build(
            FrameType::Request,
            request.frame.header.flags,
            0,
            0,
            key.corr + 1,
            b"{}".to_vec(),
        )
        .unwrap();
        assert!(writer
            .try_send(WriteCommand {
                frame: other,
                pending: None
            })
            .is_ok());
        drop(call);
        assert_eq!(rx.recv().await.unwrap().frame.header.corr, key.corr + 1);
        if accepted {
            let cancel = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cancel.frame.header.ty, FrameType::Cancel);
            assert_eq!(cancel.frame.header.channel, 0);
            assert_eq!(cancel.frame.header.corr, key.corr);
            assert!(cancel.frame.body.is_empty());
        }
        assert!(!consumer.shared.lock_inner().pending.contains_key(&key));
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn app_confirm_outlasts_the_question_and_cancels_on_timeout() {
    use subc_control::AppConfirmAction::DeleteAccount;

    let (consumer, mut rx) = fake_consumer();
    let mut call = Box::pin(consumer.app_confirm(DeleteAccount));
    let request = tokio::select! {
        result = &mut call => panic!("app.confirm ended before sending: {result:?}"),
        cmd = rx.recv() => cmd.unwrap(),
    };
    let key = request.pending.unwrap();
    assert!(consumer.shared.mark_pending_accepted(key));
    tokio::time::advance(Duration::from_secs(294)).await;
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(call.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        call.await.unwrap_err().outcome_cause(),
        Some(OutcomeUnknownCause::Deadline)
    );
    let cancel = rx.try_recv().unwrap();
    assert_eq!(cancel.frame.header.ty, FrameType::Cancel);
    assert_eq!(cancel.frame.header.corr, key.corr);
}

/// The service answers after it has put a waiting version in place, or after a
/// person has answered about a test build.
#[tokio::test(start_paused = true)]
async fn app_open_waits_longer_than_other_calls() {
    let (consumer, mut rx) = fake_consumer();
    let mut call = Box::pin(consumer.app_open("fixture"));
    let request = tokio::select! {
        result = &mut call => panic!("app.open ended before sending: {result:?}"),
        cmd = rx.recv() => cmd.unwrap(),
    };
    assert!(consumer
        .shared
        .mark_pending_accepted(request.pending.unwrap()));
    tokio::time::advance(Duration::from_secs(294)).await;
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(call.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(matches!(call.await, Err(AppOpenError::Call(_))));
}

#[tokio::test]
async fn a_restore_run_is_asked_about_and_an_older_service_is_told_apart() {
    let run = json!({
        "op": "restore.run", "run": "run-1", "state": "running", "finished": [],
        "step": {"module": "example", "phase": "place"}
    });
    let refusal = json!({"code": "unknown_control_op", "message": "unknown client control op"});
    for (ty, body) in [
        (FrameType::Response, run.clone()),
        (FrameType::Error, refusal),
    ] {
        let (consumer, mut rx) = fake_consumer();
        let caller = consumer.clone();
        let call =
            tokio::spawn(async move { caller.restore_run("run-1", Duration::from_secs(5)).await });
        let request = rx.recv().await.unwrap();
        let sent: serde_json::Value = serde_json::from_slice(&request.frame.body).unwrap();
        assert_eq!(sent, json!({"op": "restore.run", "run": "run-1"}));
        answer(&consumer, request, ty, body).await;
        match call.await.unwrap() {
            Ok(reply) => assert_eq!((ty, reply), (FrameType::Response, run.clone())),
            Err(error) => {
                assert_eq!(ty, FrameType::Error);
                assert_eq!(error.code(), Some("unknown_control_op"));
            }
        }
    }

    for (reply, active) in [
        (json!({"op": "restore.active"}), None),
        (
            json!({"op": "restore.active", "run": "run-1"}),
            Some("run-1"),
        ),
    ] {
        let (consumer, mut rx) = fake_consumer();
        let caller = consumer.clone();
        let call = tokio::spawn(async move { caller.restore_active(Duration::from_secs(5)).await });
        let request = rx.recv().await.unwrap();
        answer(&consumer, request, FrameType::Response, reply).await;
        assert_eq!(call.await.unwrap().unwrap().as_deref(), active);
    }
    for reply in [
        json!({"op": "restore.active", "run": 7}),
        json!({"op": "restore.status"}),
        json!([]),
    ] {
        let (consumer, mut rx) = fake_consumer();
        let caller = consumer.clone();
        let call = tokio::spawn(async move { caller.restore_active(Duration::from_secs(5)).await });
        let request = rx.recv().await.unwrap();
        answer(&consumer, request, FrameType::Response, reply.clone()).await;
        assert!(call.await.unwrap().is_err(), "{reply}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_restore_question_without_an_answer_ends_at_its_timeout() {
    let (consumer, _rx) = fake_consumer();
    let error = consumer
        .restore_run("run-1", Duration::from_secs(5))
        .await
        .unwrap_err();
    assert!(!matches!(error, CallError::Module(_)), "{error:?}");
}

#[tokio::test]
async fn approver_client_calls_channel_zero_and_does_not_repeat_a_decision() {
    let (consumer, mut rx) = fake_consumer();
    let caller = consumer.clone();
    let call = tokio::spawn(async move { caller.approver_list().await });
    let request = rx.recv().await.unwrap();
    assert_eq!(request.frame.header.channel, 0);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
        json!({"op":"approver.list"})
    );
    answer(&consumer, request, FrameType::Response, json!({
        "op":"approver.list", "revision":"sample", "keys":[{"id":"entry", "device":{"id":"device"}, "state":"waiting"}]
    })).await;
    let list = call.await.unwrap().unwrap();
    let caller = consumer.clone();
    let call = tokio::spawn(async move {
        caller
            .approver_decide(&list.keys[0].id, true, &list.revision)
            .await
    });
    let request = rx.recv().await.unwrap();
    assert_eq!(request.frame.header.channel, 0);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
        json!({"op":"approver.decide", "id":"entry", "allow":true, "revision":"sample"})
    );
    answer(
        &consumer,
        request,
        FrameType::Error,
        json!({"code":"approver_revision_old", "message":"Read the list again."}),
    )
    .await;
    assert_eq!(
        call.await.unwrap().unwrap_err().code(),
        Some("approver_revision_old")
    );
    let caller = consumer.clone();
    let call = tokio::spawn(async move { caller.approver_start_anew().await });
    let request = rx.recv().await.unwrap();
    assert_eq!(request.frame.header.channel, 0);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
        json!({"op":"approver.start_anew"})
    );
    answer(
        &consumer,
        request,
        FrameType::Response,
        json!({"op":"approver.start_anew", "result":"nothing_to_do"}),
    )
    .await;
    assert_eq!(
        call.await.unwrap().unwrap(),
        crate::ApproverStartAnewResult::NothingToDo
    );
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn an_app_reads_and_changes_a_restore_and_never_sends_a_change_twice() {
    let status = json!({"op": "restore.status", "recent": [], "from_later": 1});
    let (consumer, mut rx) = fake_consumer();
    let caller = consumer.clone();
    let call = tokio::spawn(async move { caller.restore_status().await });
    let request = rx.recv().await.unwrap();
    answer(&consumer, request, FrameType::Response, status).await;
    assert_eq!(
        call.await.unwrap().unwrap(),
        json!({"recent": [], "from_later": 1})
    );

    for (change, sent) in [
        (
            "todo",
            json!({"op": "restore.todo", "id": "row-1", "done": false}),
        ),
        ("resume", json!({"op": "restore.resume", "run": "run-1"})),
        ("dismiss", json!({"op": "restore.dismiss", "run": "run-1"})),
    ] {
        for refused in [false, true] {
            let caller = consumer.clone();
            let call = tokio::spawn(async move {
                match change {
                    "todo" => caller.restore_todo("row-1", false).await,
                    "resume" => caller.restore_resume("run-1").await,
                    _ => caller.restore_dismiss("run-1").await,
                }
            });
            let request = rx.recv().await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&request.frame.body).unwrap();
            assert_eq!(body, sent);
            let (ty, reply) = if refused {
                (
                    FrameType::Error,
                    json!({"code": "restore_open", "message": "Not now."}),
                )
            } else {
                (FrameType::Response, json!({"op": sent["op"]}))
            };
            answer(&consumer, request, ty, reply).await;
            let code = call
                .await
                .unwrap()
                .err()
                .map(|err| err.code().map(str::to_owned));
            assert_eq!(code, refused.then(|| Some("restore_open".to_owned())));
            assert!(rx.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn a_restore_watch_gives_each_status_and_keeps_the_reason_of_its_end() {
    let (consumer, mut rx) = fake_consumer();
    let mut watch = consumer.restore_watch().await.unwrap();
    let request = rx.recv().await.unwrap().frame;
    assert!(request.header.flags.is_subscription());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        json!({"op": "restore.watch"})
    );
    for (ty, body) in [
        (
            FrameType::StreamData,
            json!({"kind": "status", "status": {"recent": []}}),
        ),
        (FrameType::StreamData, json!({"kind": "from_later"})),
        (
            FrameType::Error,
            json!({"code": "gone", "message": "The end."}),
        ),
    ] {
        let frame = Frame::build(
            ty,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            request.header.corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        dispatch_frame(&consumer.shared, 1, frame).await;
    }
    assert_eq!(watch.next().await.unwrap(), Some(json!({"recent": []})));
    assert_eq!(watch.next().await.unwrap_err().code(), Some("gone"));
    assert_eq!(watch.next().await.unwrap(), None);
}

#[tokio::test]
async fn app_computer_read_and_watch_preserve_future_members_and_refusal_codes() {
    let (consumer, mut rx) = fake_consumer();
    let snapshot = json!({"schema":"ck.computer/v1","parts":[],"future":true});
    let mut reply = snapshot.clone();
    reply["op"] = "computer.read".into();
    for (ty, response) in [
        (FrameType::Response, reply),
        (
            FrameType::Error,
            json!({"code":"unknown_control_op","message":"Old service."}),
        ),
    ] {
        let caller = consumer.clone();
        let call = tokio::spawn(async move { caller.computer_read().await });
        let request = rx.recv().await.unwrap();
        assert_eq!(request.frame.header.channel, 0);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.frame.body).unwrap(),
            json!({"op":"computer.read"})
        );
        answer(&consumer, request, ty, response).await;
        let result = call.await.unwrap();
        if ty == FrameType::Response {
            assert_eq!(result.unwrap(), snapshot);
        } else {
            assert_eq!(result.unwrap_err().code(), Some("unknown_control_op"));
        }
    }

    let mut watch = consumer.computer_watch().await.unwrap();
    let request = rx.recv().await.unwrap().frame;
    assert!(request.header.flags.is_subscription());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        json!({"op":"computer.watch"})
    );
    for (ty, body) in [
        (FrameType::StreamData, json!({"kind":"future"})),
        (
            FrameType::StreamData,
            json!({"kind":"status","status":snapshot}),
        ),
        (
            FrameType::Error,
            json!({"code":"computer_watch_lagged","message":"Subscribe again."}),
        ),
    ] {
        let frame = Frame::build(
            ty,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            request.header.corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        dispatch_frame(&consumer.shared, 1, frame).await;
    }
    assert_eq!(watch.next().await.unwrap(), Some(snapshot));
    assert_eq!(
        watch.next().await.unwrap_err().code(),
        Some("computer_watch_lagged")
    );
    assert_eq!(watch.next().await.unwrap(), None);
}
