use super::*;
use std::{future::poll_fn, task::Poll};

struct Echo;

#[async_trait]
impl ModuleHandler for Echo {
    async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }
}

fn handle_on(
    runtime: tokio::runtime::Handle,
    ops: &[&str],
) -> (ModuleHandle, mpsc::Receiver<Frame>) {
    handle_with(runtime, ops, &[])
}

fn handle_with(
    runtime: tokio::runtime::Handle,
    ops: &[&str],
    capabilities: &[&str],
) -> (ModuleHandle, mpsc::Receiver<Frame>) {
    let (writer, rx) = mpsc::channel(1);
    let ack = ModuleHelloAckBody {
        resume_token: None,
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: ops.iter().map(|op| (*op).to_owned()).collect(),
        subc_capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
        storage: None,
        machine_id: None,
    };
    (
        ModuleHandle::new(&ack, writer, 1, CancellationToken::new(), runtime),
        rx,
    )
}

fn handle() -> (ModuleHandle, mpsc::Receiver<Frame>) {
    handle_on(tokio::runtime::Handle::current(), &[OPERATOR_CONFIRM_OP])
}

#[tokio::test]
async fn update_consent_uses_the_capability_on_the_current_connection() {
    use subc_protocol::update_consent::{ACCEPT_OP, CONSENT_V1, START_OP, WITHDRAW_OP};
    let ops = [ACCEPT_OP, START_OP, WITHDRAW_OP];
    let (handle, mut old_wire) =
        handle_with(tokio::runtime::Handle::current(), &ops, &[CONSENT_V1]);
    assert!(handle.supports_update_consent());
    let mut call = Box::pin(handle.updates_withdraw_at("device", "plan", "1200"));
    still_pending(call.as_mut()).await;
    let request = old_wire.recv().await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        serde_json::json!({"op": WITHDRAW_OP, "device": "device", "plan_digest": "plan", "issued_at_ms": "1200"})
    );
    assert!(handle.handle_control_reply(reply(
        FrameType::Response,
        request.header.corr,
        serde_json::json!({"op":WITHDRAW_OP,"withdrawn":true})
    )));
    assert!(call.await.unwrap().withdrawn);

    let ack = ModuleHelloAckBody {
        resume_token: None,
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: ops.map(str::to_owned).into(),
        subc_capabilities: Vec::new(),
        storage: None,
        machine_id: None,
    };
    let (writer, mut new_wire) = mpsc::channel(1);
    let next = ModuleHandleShared::new(
        &ack,
        writer,
        2,
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    );
    handle.generations.install(&ack, next);
    assert!(!handle.supports_update_consent());
    let replies = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        [
            handle
                .updates_accept("device", "pairing", "plan", "statement", "signature")
                .await
                .map(drop),
            handle
                .updates_start("device", "pairing", "plan")
                .await
                .map(drop),
            handle.updates_withdraw("device", "plan").await.map(drop),
        ]
    })
    .await
    .expect("unsupported operations must not wait for a reply");
    for (result, op) in replies.into_iter().zip(ops) {
        assert!(
            matches!(result, Err(ScopeCallError::NotSupported { op: refused }) if refused == op)
        );
    }
    assert!(old_wire.try_recv().is_err());
    assert!(new_wire.try_recv().is_err());
}

fn reply(ty: FrameType, corr: u64, body: serde_json::Value) -> Frame {
    Frame::build(
        ty,
        control_flags(),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

fn confirmed(corr: u64) -> Frame {
    reply(
        FrameType::Response,
        corr,
        serde_json::json!({"op": "operator.confirm", "outcome": "confirmed"}),
    )
}

fn pending_count(handle: &ModuleHandle) -> usize {
    handle.shared().lock_inner().pending_operator_confirms.len()
}

async fn still_pending<F: Future>(mut future: Pin<&mut F>) {
    poll_fn(|cx| {
        assert!(
            future.as_mut().poll(cx).is_pending(),
            "confirmation completed early"
        );
        Poll::Ready(())
    })
    .await;
}

fn fill_egress(handle: &ModuleHandle) {
    handle
        .shared()
        .lock_inner()
        .writer
        .as_ref()
        .unwrap()
        .try_send(confirmed(999))
        .unwrap();
}

async fn assert_one_cancel(rx: &mut mpsc::Receiver<Frame>, corr: u64) {
    let cancel = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cancel.header.ty, FrameType::Cancel);
    assert_eq!(cancel.header.channel, 0);
    assert_eq!(cancel.header.epoch, 0);
    assert_eq!(cancel.header.corr, corr);
    assert!(cancel.body.is_empty());
    tokio::task::yield_now().await;
    assert!(rx.try_recv().is_err(), "more than one Cancel was sent");
}

#[tokio::test(start_paused = true)]
async fn operator_confirm_helpers_share_capacity_deadline_and_drop_withdrawal() {
    for operation in [true, false] {
        let (handle, mut rx) = handle();
        let route = handle.route_handle(7, 3);
        let confirm = || async {
            if operation {
                handle
                    .confirm_operation("Replace identity", &route, "identity.replace")
                    .await
            } else {
                handle.confirm_enrollment("Replace identity", &route).await
            }
        };
        fill_egress(&handle);
        let mut call = Box::pin(confirm());
        still_pending(call.as_mut()).await;
        tokio::time::advance(Duration::from_secs(200)).await;
        assert_eq!(rx.recv().await.unwrap().header.corr, 999);
        still_pending(call.as_mut()).await;
        let request = rx.recv().await.unwrap();
        tokio::time::advance(Duration::from_secs(89)).await;
        still_pending(call.as_mut()).await;
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(call.await, Err(OperatorConfirmError::ConnectionLost));
        assert_eq!(pending_count(&handle), 0);
        assert_one_cancel(&mut rx, request.header.corr).await;

        let mut call = Box::pin(confirm());
        still_pending(call.as_mut()).await;
        let request = rx.recv().await.unwrap();
        drop(call);
        assert_eq!(pending_count(&handle), 0);
        assert_one_cancel(&mut rx, request.header.corr).await;
    }
}

#[tokio::test]
async fn operator_confirm_fake_daemon_confirmed_reply_succeeds() {
    let mut served =
        super::stand_in::serve_against_stand_in_with_ops(|_| Echo, &[OPERATOR_CONFIRM_OP]).await;
    let route = served.handle.route_handle(7, 3);
    let mut call = Box::pin(served.handle.confirm_operator("Replace identity", &route));
    still_pending(call.as_mut()).await;
    let request = timeout(Duration::from_secs(2), read_frame(&mut served.daemon))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(request.header.ty, FrameType::Request);
    assert_eq!(request.header.channel, 0);
    assert_eq!(request.header.epoch, 0);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        serde_json::json!({"op": "operator.confirm", "summary": "Replace identity",
            "route_channel": 7, "route_epoch": 3})
    );
    write_frame(&mut served.daemon, &confirmed(request.header.corr))
        .await
        .unwrap();
    served.daemon.flush().await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), &mut call).await.unwrap(),
        Ok(())
    );
    assert_eq!(pending_count(&served.handle), 0);
    drop(call);
    served.handle.close_connection();
    timeout(Duration::from_secs(3), served.serve)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn operator_confirm_fake_daemon_close_wakes_before_deadline() {
    let mut served =
        super::stand_in::serve_against_stand_in_with_ops(|_| Echo, &[OPERATOR_CONFIRM_OP]).await;
    let route = served.handle.route_handle(7, 3);
    let mut call = Box::pin(served.handle.confirm_operator("Replace identity", &route));
    still_pending(call.as_mut()).await;
    let _ = timeout(Duration::from_secs(2), read_frame(&mut served.daemon))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    served.daemon.shutdown().await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), &mut call).await.unwrap(),
        Err(OperatorConfirmError::ConnectionLost)
    );
    assert_eq!(pending_count(&served.handle), 0);
    drop(call);
    timeout(Duration::from_secs(3), served.serve)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn operator_confirm_unadvertised_is_unsupported_without_sending() {
    let (handle, mut rx) = handle_on(tokio::runtime::Handle::current(), &[]);
    assert_eq!(
        handle
            .confirm_operator("Replace identity", &handle.route_handle(7, 3))
            .await,
        Err(OperatorConfirmError::Unsupported)
    );
    assert_eq!(pending_count(&handle), 0);
    assert!(rx.try_recv().is_err());
}

fn handle_with_answer_at() -> (ModuleHandle, mpsc::Receiver<Frame>) {
    handle_with(
        tokio::runtime::Handle::current(),
        &[OPERATOR_CONFIRM_OP],
        &["operator-confirm-answer-at/v1"],
    )
}

#[tokio::test]
async fn confirm_at_this_computer_is_unsupported_without_sending() {
    let runtime = tokio::runtime::Handle::current;
    for (mut rx, handle) in [
        handle_with(runtime(), &[OPERATOR_CONFIRM_OP], &[]),
        // The capability is not an operation.
        handle_with(
            runtime(),
            &[OPERATOR_CONFIRM_OP, "operator-confirm-answer-at/v1"],
            &[],
        ),
        handle_with(runtime(), &[], &["operator-confirm-answer-at/v1"]),
    ]
    .map(|(handle, rx)| (rx, handle))
    {
        assert!(!handle.supports_confirm_at_this_computer());
        assert_eq!(
            handle
                .confirm_at_this_computer("Replace identity", &handle.route_handle(7, 3), None)
                .await,
            Err(OperatorConfirmError::Unsupported)
        );
        assert_eq!(pending_count(&handle), 0);
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn confirm_at_this_computer_sends_the_member_and_returns_how_it_was_answered() {
    let here = Some(OperatorConfirmAnswerAt::ThisComputer);
    for (operation, members, answered_at, interactive, person) in [
        (
            None,
            serde_json::json!({"answered_at":"this_computer", "interactive":true}),
            here.clone(),
            true,
            true,
        ),
        (
            Some("identity.replace"),
            serde_json::json!({"answered_at":"this_computer", "interactive":false}),
            here,
            false,
            false,
        ),
        // A service that says nothing, or names another place, proves nothing.
        (None, serde_json::json!({}), None, false, false),
        (
            None,
            serde_json::json!({"answered_at":"elsewhere", "interactive":true}),
            Some(OperatorConfirmAnswerAt::Unknown("elsewhere".into())),
            true,
            false,
        ),
    ] {
        let (handle, mut rx) = handle_with_answer_at();
        assert!(handle.supports_confirm_at_this_computer());
        let route = handle.route_handle(7, 3);
        let mut call =
            Box::pin(handle.confirm_at_this_computer("Replace identity", &route, operation));
        still_pending(call.as_mut()).await;
        let request = rx.recv().await.unwrap();
        let mut expected = serde_json::json!({"op":"operator.confirm", "summary":"Replace identity",
            "route_channel":7, "route_epoch":3, "answer_at":"this_computer"});
        if let Some(operation) = operation {
            expected["kind"] = "operation".into();
            expected["operation"] = operation.into();
        }
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
            expected
        );
        let mut body = serde_json::json!({"op":"operator.confirm", "outcome":"confirmed"});
        body.as_object_mut()
            .unwrap()
            .extend(members.as_object().unwrap().clone());
        assert!(handle.handle_control_reply(reply(FrameType::Response, request.header.corr, body)));
        let confirmation = call.await.unwrap();
        assert_eq!(confirmation.answered_at, answered_at);
        assert_eq!(confirmation.interactive, interactive);
        assert_eq!(confirmation.is_from_person_at_this_computer(), person);
    }
}

#[tokio::test]
async fn a_question_carries_its_phrase_only_to_a_service_that_reads_phrases() {
    let words = serde_json::json!({"phrase":"identity.replace", "params":{"name":"cafe"}});
    let ask = || OperatorQuestion::new("Replace identity").words(words.clone());
    for (capability, reads) in [("operator-confirm-words/v1", true), ("another/v1", false)] {
        for (question, member, value) in [
            (ask(), "kind", serde_json::Value::Null),
            (ask().enrollment(), "kind", "enrollment".into()),
            (
                ask().operation("identity.replace"),
                "operation",
                "identity.replace".into(),
            ),
            (
                ask().at_this_computer(),
                "answer_at",
                "this_computer".into(),
            ),
        ] {
            let (handle, mut rx) = handle_with(
                tokio::runtime::Handle::current(),
                &[OPERATOR_CONFIRM_OP],
                &["operator-confirm-answer-at/v1", capability],
            );
            let route = handle.route_handle(7, 3);
            let mut call = Box::pin(handle.ask_operator(question, &route));
            still_pending(call.as_mut()).await;
            let request = rx.recv().await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["summary"], "Replace identity");
            assert_eq!(body.get("words"), reads.then_some(&words));
            assert_eq!(body[member], value);
            assert!(handle.handle_control_reply(reply(
                FrameType::Response,
                request.header.corr,
                serde_json::json!({"op":"operator.confirm", "outcome":"confirmed"}),
            )));
            call.await.unwrap();
        }
    }
}

#[tokio::test]
async fn confirm_at_this_computer_keeps_the_shared_refusals() {
    let (handle, mut rx) = handle_with_answer_at();
    let route = handle.route_handle(7, 3);
    assert_eq!(
        handle
            .confirm_at_this_computer("Replace identity", &route, Some(""))
            .await,
        Err(OperatorConfirmError::OperationInvalid)
    );
    assert_eq!(
        handle
            .confirm_at_this_computer("Replace identity", &RouteHandle::new(7, 3, 2), None)
            .await,
        Err(OperatorConfirmError::NotPermitted)
    );
    assert!(rx.try_recv().is_err());
    let mut call = Box::pin(handle.confirm_at_this_computer("Replace identity", &route, None));
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    assert!(handle.handle_control_reply(reply(
        FrameType::Error,
        request.header.corr,
        serde_json::json!({"code":"operator_presence_unavailable", "message":"refused",
            "detail":{"reason":"operator_prompt_setup_required"}})
    )));
    assert_eq!(call.await, Err(OperatorConfirmError::PresenceSetupRequired));
}

#[tokio::test]
async fn operator_confirm_foreign_route_is_not_permitted_without_sending() {
    let (handle, mut rx) = handle();
    assert_eq!(
        handle
            .confirm_operator("Replace identity", &RouteHandle::new(7, 3, 2))
            .await,
        Err(OperatorConfirmError::NotPermitted)
    );
    assert_eq!(pending_count(&handle), 0);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn operator_confirm_daemon_errors_map_to_unit_variants() {
    let cases = [
        ("operator_declined", OperatorConfirmError::Declined),
        (
            "operator_presence_unavailable",
            OperatorConfirmError::PresenceUnavailable,
        ),
        (
            "operator_summary_invalid",
            OperatorConfirmError::SummaryInvalid,
        ),
        (
            "operator_request_not_permitted",
            OperatorConfirmError::NotPermitted,
        ),
        ("not_registered", OperatorConfirmError::NotPermitted),
        (
            "unsupported_control_frame",
            OperatorConfirmError::Unsupported,
        ),
        ("unknown_code", OperatorConfirmError::PresenceUnavailable),
    ];
    for (code, expected) in cases {
        let (handle, mut rx) = handle();
        let route = handle.route_handle(7, 3);
        let mut call = Box::pin(handle.confirm_operator("Replace identity", &route));
        still_pending(call.as_mut()).await;
        let request = rx.recv().await.unwrap();
        assert!(handle.handle_control_reply(reply(FrameType::Error, request.header.corr,
            serde_json::json!({"code": code, "message": "refused", "detail": {"reason": "audit only"}}))));
        assert_eq!(call.await, Err(expected), "{code}");
        assert_eq!(pending_count(&handle), 0);
        assert!(
            rx.try_recv().is_err(),
            "terminal reply must disarm cancellation"
        );
    }
}

#[tokio::test]
async fn operator_confirm_daemon_presence_reasons_map_to_variants() {
    use OperatorConfirmError::*;

    let presence = "operator_presence_unavailable";
    let cases = [
        (
            presence,
            Some("unsupported_platform"),
            PresenceUnsupportedPlatform,
        ),
        (presence, Some("timeout"), PresenceTimedOut),
        (
            presence,
            Some("operator_prompt_setup_required"),
            PresenceSetupRequired,
        ),
        (
            presence,
            Some("account_without_password"),
            PresenceAccountWithoutPassword,
        ),
        (presence, Some("module_limit"), PresenceBusy),
        (presence, Some("queue_full"), PresenceBusy),
        (presence, Some("provider_stuck"), PresenceBusy),
        (presence, Some("provider_error"), PresenceUnavailable),
        (presence, Some("no_presence"), PresenceUnavailable),
        (presence, Some("root_user"), PresenceUnavailable),
        (presence, Some("queue_wait"), PresenceUnavailable),
        (presence, Some("app_only"), PresenceAppOnly),
        (presence, Some("no_key"), PresenceNoKey),
        (presence, Some("not_connected"), PresenceNotConnected),
        (presence, Some("timed_out"), PresenceTimedOut),
        (presence, Some("withdrawn"), PresenceWithdrawn),
        (presence, Some("new_reason"), PresenceUnavailable),
        (presence, None, PresenceUnavailable),
        ("some_new_code", Some("timeout"), PresenceUnavailable),
        (
            "some_new_code",
            Some("unsupported_platform"),
            PresenceUnavailable,
        ),
        (
            "some_new_code",
            Some("operator_prompt_setup_required"),
            PresenceUnavailable,
        ),
        ("some_new_code", Some("module_limit"), PresenceUnavailable),
        ("some_new_code", Some("app_only"), PresenceUnavailable),
        ("some_new_code", Some("no_key"), PresenceUnavailable),
    ];
    for (code, reason, expected) in cases {
        let mut body = serde_json::json!({"code": code, "message": "refused"});
        if let Some(reason) = reason {
            body["detail"] = serde_json::json!({"reason": reason});
        }
        let (handle, mut rx) = handle();
        let route = handle.route_handle(7, 3);
        let mut call = Box::pin(handle.confirm_enrollment("Pair with Office PC", &route));
        still_pending(call.as_mut()).await;
        let request = rx.recv().await.unwrap();
        assert!(handle.handle_control_reply(reply(FrameType::Error, request.header.corr, body)));
        assert_eq!(call.await, Err(expected), "{code} with reason {reason:?}");
        assert_eq!(pending_count(&handle), 0);
    }
}

#[test]
fn operator_confirm_error_displays_distinct_next_steps() {
    assert_eq!(
        OperatorConfirmError::PresenceSetupRequired.to_string(),
        "Verify it's you isn't set up on this computer; run `ck setup operator-prompt`"
    );
    assert_eq!(
        Some(
            OperatorConfirmError::PresenceAccountWithoutPassword
                .to_string()
                .as_str()
        ),
        subc_control::operator_prompt::refusal_sentence("account_without_password")
    );
    assert_eq!(
        OperatorConfirmError::PresenceBusy.to_string(),
        "another Verify it's you request is waiting; try again after it is answered"
    );
    assert_eq!(
        OperatorConfirmError::PresenceUnavailable.to_string(),
        "Not done. Verifying it's you didn't complete."
    );
    assert_eq!(
        OperatorConfirmError::PresenceTimedOut.to_string(),
        "Not done. Verifying it's you didn't complete in time."
    );
    assert_eq!(
        OperatorConfirmError::PresenceAppOnly.to_string(),
        "this computer's safety level allows this action only from the Alfonso app"
    );
    assert_eq!(
        OperatorConfirmError::PresenceNoKey.to_string(),
        "the paired device has no approval key for this computer; set up approvals there first"
    );
    assert_eq!(
        OperatorConfirmError::ConnectionLost.to_string(),
        "lost the connection to the daemon before it answered"
    );
}

#[tokio::test]
async fn operator_confirm_daemon_errors_map_backoff_detail() {
    let cases = [
        (
            serde_json::json!({"reason": "backoff", "retry_after_ms": 2_001}),
            OperatorConfirmError::Backoff {
                retry_after_ms: Some(2_001),
            },
        ),
        (
            serde_json::json!({"reason": "backoff"}),
            OperatorConfirmError::Backoff {
                retry_after_ms: None,
            },
        ),
        (
            serde_json::json!({"reason": "person"}),
            OperatorConfirmError::Declined,
        ),
    ];

    for (detail, expected) in cases {
        let (handle, mut rx) = handle();
        let route = handle.route_handle(7, 3);
        let mut call = Box::pin(handle.confirm_operator("Replace identity", &route));
        still_pending(call.as_mut()).await;
        let request = rx.recv().await.unwrap();
        assert!(handle.handle_control_reply(reply(
            FrameType::Error,
            request.header.corr,
            serde_json::json!({
                "code": "operator_declined",
                "message": "refused",
                "detail": detail
            })
        )));
        assert_eq!(call.await, Err(expected));
        assert_eq!(pending_count(&handle), 0);
    }

    assert_eq!(
        OperatorConfirmError::Backoff {
            retry_after_ms: Some(2_001)
        }
        .to_string(),
        "refused without asking you to verify it's you: a recent decline holds new requests for 3 s"
    );
    assert_eq!(
        OperatorConfirmError::Backoff {
            retry_after_ms: None
        }
        .to_string(),
        "refused without asking you to verify it's you: a recent decline holds new requests for a short time"
    );
}

#[tokio::test]
async fn operator_confirm_only_well_formed_confirmed_reply_succeeds() {
    let cases = [
        (
            FrameType::Response,
            serde_json::json!({"op": "operator.confirm", "outcome": "declined"}),
        ),
        (
            FrameType::Response,
            serde_json::json!({"op": "catalog.update", "outcome": "confirmed"}),
        ),
        (
            FrameType::Response,
            serde_json::json!({"outcome": "confirmed"}),
        ),
        (
            FrameType::Response,
            serde_json::json!({"op": "operator.confirm"}),
        ),
        (FrameType::Response, serde_json::json!(["not a reply"])),
        (
            FrameType::Error,
            serde_json::json!({"code": "operator_declined"}),
        ),
        (
            FrameType::Push,
            serde_json::json!({"op": "operator.confirm", "outcome": "confirmed"}),
        ),
    ];
    for (ty, body) in cases {
        let (handle, mut rx) = handle();
        let route = handle.route_handle(7, 3);
        let mut call = Box::pin(handle.confirm_operator("Replace identity", &route));
        still_pending(call.as_mut()).await;
        let request = rx.recv().await.unwrap();
        assert!(handle.handle_control_reply(reply(ty, request.header.corr, body)));
        assert_eq!(call.await, Err(OperatorConfirmError::ConnectionLost));
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn operator_confirm_uses_separate_table_and_shared_corr_allocator() {
    let (handle, mut rx) = handle();
    let (catalog_corr, _, catalog_rx) = handle.shared().begin_catalog_update().unwrap();
    let route = handle.route_handle(7, 3);
    let mut call = Box::pin(handle.confirm_operator("Replace identity", &route));
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    assert!(request.header.corr > catalog_corr);
    assert_eq!(pending_count(&handle), 1);
    assert_eq!(
        handle.shared().lock_inner().pending_catalog_updates.len(),
        1
    );
    handle.handle_control_reply(confirmed(request.header.corr));
    assert_eq!(call.await, Ok(()));
    handle.handle_control_reply(reply(
        FrameType::Response,
        catalog_corr,
        serde_json::json!({"op": "catalog.update"}),
    ));
    assert!(matches!(
        catalog_rx
            .await
            .unwrap()
            .and_then(ModuleControlReply::control),
        Ok(ModuleControlResponseToModule::CatalogUpdate {})
    ));
}

#[tokio::test(start_paused = true)]
async fn operator_confirm_still_waits_after_eleven_seconds() {
    let (handle, mut rx) = handle();
    let route = handle.route_handle(7, 3);
    let mut call = Box::pin(handle.confirm_operator("Replace identity", &route));
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    tokio::time::advance(Duration::from_secs(11)).await;
    still_pending(call.as_mut()).await;
    handle.handle_control_reply(confirmed(request.header.corr));
    assert_eq!(call.await, Ok(()));
}

#[tokio::test(start_paused = true)]
async fn operator_confirm_deadline_includes_wait_for_egress_capacity() {
    let (handle, mut rx) = handle();
    fill_egress(&handle);
    let route = handle.route_handle(7, 3);
    let mut call = Box::pin(handle.confirm_operator_with_deadline(
        "Replace identity",
        &route,
        Duration::from_secs(5),
    ));
    still_pending(call.as_mut()).await;
    assert_eq!(pending_count(&handle), 1);
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(
        timeout(Duration::from_secs(1), &mut call)
            .await
            .expect("deadline did not cover send"),
        Err(OperatorConfirmError::ConnectionLost)
    );
    assert_eq!(pending_count(&handle), 0);
    assert_eq!(rx.recv().await.unwrap().header.corr, 999);
    assert!(
        rx.try_recv().is_err(),
        "unaccepted request must not send Cancel"
    );
}

#[tokio::test(start_paused = true)]
async fn operator_confirm_capacity_wait_reduces_reply_budget() {
    let (handle, mut rx) = handle();
    fill_egress(&handle);
    let route = handle.route_handle(7, 3);
    let mut call = Box::pin(handle.confirm_operator_with_deadline(
        "Replace identity",
        &route,
        Duration::from_secs(100),
    ));
    still_pending(call.as_mut()).await;
    tokio::time::advance(Duration::from_secs(70)).await;
    assert_eq!(rx.recv().await.unwrap().header.corr, 999);
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    tokio::time::advance(Duration::from_secs(29)).await;
    still_pending(call.as_mut()).await;
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        timeout(Duration::from_secs(1), &mut call)
            .await
            .expect("send reset the reply budget"),
        Err(OperatorConfirmError::ConnectionLost)
    );
    assert_eq!(pending_count(&handle), 0);
    assert_one_cancel(&mut rx, request.header.corr).await;
}

#[tokio::test]
async fn operator_confirm_drop_before_acceptance_cleans_table_without_cancel() {
    let (handle, mut rx) = handle();
    fill_egress(&handle);
    let route = handle.route_handle(7, 3);
    let mut call = Box::pin(handle.confirm_operator("Replace identity", &route));
    still_pending(call.as_mut()).await;
    assert_eq!(pending_count(&handle), 1);
    drop(call);
    assert_eq!(pending_count(&handle), 0);
    assert_eq!(rx.recv().await.unwrap().header.corr, 999);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn operator_confirm_drop_after_acceptance_sends_one_cancel() {
    let (handle, mut rx) = handle();
    let route = handle.route_handle(7, 3);
    let mut call = Box::pin(handle.confirm_operator("Replace identity", &route));
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    drop(call);
    assert_eq!(pending_count(&handle), 0);
    assert_one_cancel(&mut rx, request.header.corr).await;
}

#[tokio::test]
async fn operator_confirm_drop_with_full_egress_sends_one_cancel_when_drained() {
    let (handle, mut rx) = handle();
    let route = handle.route_handle(7, 3);
    let mut call = Box::pin(handle.confirm_operator("Replace identity", &route));
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    fill_egress(&handle);
    drop(call);
    assert_eq!(pending_count(&handle), 0);
    assert_eq!(rx.recv().await.unwrap().header.corr, 999);
    assert_one_cancel(&mut rx, request.header.corr).await;
}

#[tokio::test]
async fn operator_confirm_plain_thread_drop_uses_connection_runtime() {
    let (handle, mut rx) = handle();
    let owned_handle = handle.clone();
    let mut call = Box::pin(async move {
        owned_handle
            .confirm_operator("Replace identity", &owned_handle.route_handle(7, 3))
            .await
    });
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    fill_egress(&handle);
    std::thread::spawn(move || drop(call))
        .join()
        .expect("drop panicked on a plain thread");
    assert_eq!(pending_count(&handle), 0);
    assert_eq!(rx.recv().await.unwrap().header.corr, 999);
    assert_one_cancel(&mut rx, request.header.corr).await;
}

#[test]
fn operator_confirm_second_runtime_shutdown_uses_connection_runtime() {
    let connection_runtime = tokio::runtime::Runtime::new().unwrap();
    let (handle, mut rx) = handle_on(connection_runtime.handle().clone(), &[OPERATOR_CONFIRM_OP]);
    let polling_runtime = tokio::runtime::Runtime::new().unwrap();
    let owned_handle = handle.clone();
    polling_runtime.spawn(async move {
        owned_handle
            .confirm_operator("Replace identity", &owned_handle.route_handle(7, 3))
            .await
    });
    let request = connection_runtime.block_on(async {
        timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
    });
    fill_egress(&handle);
    drop(polling_runtime);
    assert_eq!(pending_count(&handle), 0);
    connection_runtime.block_on(async {
        assert_eq!(rx.recv().await.unwrap().header.corr, 999);
        assert_one_cancel(&mut rx, request.header.corr).await;
    });
}

#[tokio::test]
async fn operator_confirm_late_reply_cannot_resolve_another_call() {
    let (handle, mut rx) = handle();
    let route = handle.route_handle(7, 3);
    let mut first = Box::pin(handle.confirm_operator("First write", &route));
    still_pending(first.as_mut()).await;
    let first_corr = rx.recv().await.unwrap().header.corr;
    drop(first);
    assert_one_cancel(&mut rx, first_corr).await;
    let mut second = Box::pin(handle.confirm_operator("Second write", &route));
    still_pending(second.as_mut()).await;
    let second_corr = rx.recv().await.unwrap().header.corr;
    assert_ne!(second_corr, first_corr);
    assert!(!handle.handle_control_reply(confirmed(first_corr)));
    still_pending(second.as_mut()).await;
    handle.handle_control_reply(confirmed(second_corr));
    assert_eq!(second.await, Ok(()));
}

#[tokio::test]
async fn operator_confirm_close_drains_pending_table_and_wakes_waiter() {
    let (handle, mut rx) = handle();
    let route = handle.route_handle(7, 3);
    let mut call = Box::pin(handle.confirm_operator("Replace identity", &route));
    still_pending(call.as_mut()).await;
    let _ = rx.recv().await.unwrap();
    handle.close_connection();
    assert_eq!(pending_count(&handle), 0);
    assert_eq!(
        timeout(Duration::from_secs(2), &mut call).await.unwrap(),
        Err(OperatorConfirmError::ConnectionLost)
    );
}

#[tokio::test]
async fn operator_confirm_corr_exhaustion_drains_both_tables_from_either_allocator() {
    for catalog_exhausts in [true, false] {
        let (handle, mut rx) = handle();
        let (_, _, catalog_rx) = handle.shared().begin_catalog_update().unwrap();
        let route = handle.route_handle(7, 3);
        let mut call = Box::pin(handle.confirm_operator("Replace identity", &route));
        still_pending(call.as_mut()).await;
        let _ = rx.recv().await.unwrap();
        handle.shared().lock_inner().next_corr = None;
        if catalog_exhausts {
            assert!(matches!(
                handle.shared().begin_catalog_update(),
                Err(CatalogUpdateError::ConnectionClosed)
            ));
        } else {
            assert!(matches!(
                handle.shared().begin_operator_confirm(),
                Err(OperatorConfirmError::ConnectionLost)
            ));
        }
        assert!(handle.is_closed());
        assert_eq!(pending_count(&handle), 0);
        assert!(handle
            .shared()
            .lock_inner()
            .pending_catalog_updates
            .is_empty());
        assert_eq!(
            timeout(Duration::from_secs(2), &mut call).await.unwrap(),
            Err(OperatorConfirmError::ConnectionLost)
        );
        assert!(matches!(
            catalog_rx.await.unwrap(),
            Err(CatalogUpdateError::ConnectionClosed)
        ));
    }
}

#[tokio::test]
async fn operator_confirm_closed_writer_fails_without_leaking_pending_entry() {
    let (handle, rx) = handle();
    drop(rx);
    assert_eq!(
        handle
            .confirm_operator("Replace identity", &handle.route_handle(7, 3))
            .await,
        Err(OperatorConfirmError::ConnectionLost)
    );
    assert_eq!(pending_count(&handle), 0);
}

#[tokio::test]
async fn operator_confirm_request_bytes_carry_neither_kind_nor_operation() {
    let mut served =
        super::stand_in::serve_against_stand_in_with_ops(|_| Echo, &[OPERATOR_CONFIRM_OP]).await;
    let route = served.handle.route_handle(7, 3);
    let mut call = Box::pin(served.handle.confirm_operator("Replace identity", &route));
    still_pending(call.as_mut()).await;
    let request = timeout(Duration::from_secs(2), read_frame(&mut served.daemon))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(&request.body).expect("confirm_operator body is JSON");
    assert_eq!(
        body,
        serde_json::json!({"op": "operator.confirm", "summary": "Replace identity",
            "route_channel": 7, "route_epoch": 3})
    );
    assert!(body.get("kind").is_none(), "legacy request must omit kind");
    assert!(
        body.get("operation").is_none(),
        "legacy request must omit operation"
    );
    write_frame(&mut served.daemon, &confirmed(request.header.corr))
        .await
        .unwrap();
    served.daemon.flush().await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), &mut call).await.unwrap(),
        Ok(())
    );
    drop(call);
    served.handle.close_connection();
    timeout(Duration::from_secs(3), served.serve)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn confirm_operation_sends_kind_operation_plus_name() {
    let mut served =
        super::stand_in::serve_against_stand_in_with_ops(|_| Echo, &[OPERATOR_CONFIRM_OP]).await;
    let route = served.handle.route_handle(7, 3);
    let mut call = Box::pin(served.handle.confirm_operation(
        "Replace identity",
        &route,
        "pair.device",
    ));
    still_pending(call.as_mut()).await;
    let request = timeout(Duration::from_secs(2), read_frame(&mut served.daemon))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        serde_json::json!({"op": "operator.confirm", "summary": "Replace identity",
            "route_channel": 7, "route_epoch": 3,
            "kind": "operation", "operation": "pair.device"})
    );
    write_frame(&mut served.daemon, &confirmed(request.header.corr))
        .await
        .unwrap();
    served.daemon.flush().await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), &mut call).await.unwrap(),
        Ok(())
    );
    assert_eq!(pending_count(&served.handle), 0);
    drop(call);
    served.handle.close_connection();
    timeout(Duration::from_secs(3), served.serve)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn confirm_operation_sends_unusual_names_as_is() {
    let (handle, mut rx) = handle();
    let route = handle.route_handle(7, 3);
    let mut call = Box::pin(handle.confirm_operation("Replace identity", &route, "has space"));
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.expect("operation request must send");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        serde_json::json!({"op": "operator.confirm", "summary": "Replace identity",
            "route_channel": 7, "route_epoch": 3,
            "kind": "operation", "operation": "has space"})
    );
    assert!(handle.handle_control_reply(confirmed(request.header.corr)));
    assert_eq!(call.await, Ok(()));
    assert_eq!(pending_count(&handle), 0);
}

#[tokio::test]
async fn confirm_enrollment_sends_kind_enrollment_without_an_operation() {
    let (handle, mut rx) = handle();
    let route = handle.route_handle(7, 3);
    let mut call = Box::pin(handle.confirm_enrollment("Pair with Office Mac", &route));
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.expect("enrollment request must send");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        serde_json::json!({"op": "operator.confirm", "summary": "Pair with Office Mac",
            "route_channel": 7, "route_epoch": 3, "kind": "enrollment"})
    );
    assert!(handle.handle_control_reply(confirmed(request.header.corr)));
    assert_eq!(call.await, Ok(()));
    assert_eq!(pending_count(&handle), 0);
}

#[tokio::test]
async fn confirm_operation_empty_name_is_refused_without_sending() {
    let (handle, mut rx) = handle();
    assert_eq!(
        handle
            .confirm_operation("Replace identity", &handle.route_handle(7, 3), "")
            .await,
        Err(OperatorConfirmError::OperationInvalid)
    );
    assert_eq!(pending_count(&handle), 0);
    assert!(rx.try_recv().is_err(), "invalid operation must not send");
    assert_eq!(
        OperatorConfirmError::OperationInvalid.to_string(),
        "operator confirmation operation is invalid"
    );
}

/// Another service would refuse the request for a member that it doesn't know, or ignore
/// what the person confirms with it.
#[tokio::test]
async fn a_question_names_the_pairing_or_the_key_only_to_a_service_that_keeps_the_keys() {
    use subc_protocol::approver::{ApproverPairing, TAKE_OVER_OP};
    let device = "a1".repeat(32);
    for (op, keeps) in [(TAKE_OVER_OP, true), ("another.op", false)] {
        let (handle, mut rx) = handle_on(
            tokio::runtime::Handle::current(),
            &[OPERATOR_CONFIRM_OP, op],
        );
        assert_eq!(handle.supports_approver_keys(), keeps);
        let route = handle.route_handle(7, 3);
        let question = OperatorQuestion::new("pair the phone")
            .enrollment()
            .approver_pairing(ApproverPairing::new(device.clone(), vec![]))
            .approver_key("3c".repeat(32));
        let mut call = Box::pin(handle.ask_operator(question, &route));
        still_pending(call.as_mut()).await;
        let request = rx.recv().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["kind"], "enrollment");
        assert_eq!(
            body["approver_pairing"]["device_key"] == device.as_str(),
            keeps
        );
        assert_eq!(body.get("approver_key").is_some(), keeps);
        assert!(handle.handle_control_reply(reply(
            FrameType::Response,
            request.header.corr,
            serde_json::json!({"op":"operator.confirm", "outcome":"confirmed"}),
        )));
        call.await.unwrap();
    }
}

/// A service that doesn't know `approver_list` ignores it and asks a second time after the
/// take-over, so it isn't sent the member.
#[tokio::test]
async fn a_question_starts_the_list_anew_only_with_a_service_that_can() {
    use subc_protocol::approver::LIST_START_ANEW_V1;
    for capability in [LIST_START_ANEW_V1, "another/v1"] {
        let can = capability == LIST_START_ANEW_V1;
        let (handle, mut rx) = handle_with(
            tokio::runtime::Handle::current(),
            &[OPERATOR_CONFIRM_OP],
            &[capability],
        );
        assert_eq!(handle.supports_approver_list_start_anew(), can);
        let route = handle.route_handle(7, 3);
        let question = OperatorQuestion::new("Start over?").start_approver_list_anew();
        let mut call = Box::pin(handle.ask_operator(question, &route));
        still_pending(call.as_mut()).await;
        let request = rx.recv().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body.get("approver_list"),
            can.then(|| serde_json::json!("start_anew")).as_ref()
        );
        assert!(handle.handle_control_reply(reply(
            FrameType::Response,
            request.header.corr,
            serde_json::json!({"op":"operator.confirm", "outcome":"confirmed",
                "answered_at":"this_computer", "interactive":true}),
        )));
        assert!(call.await.unwrap().is_from_person_at_this_computer());
    }
}

/// A service that can only start the list anew would refuse the other value.
#[tokio::test]
async fn a_question_places_the_adder_only_with_a_service_that_can() {
    use subc_protocol::approver::{LIST_PLACE_ADDER_V1, LIST_START_ANEW_V1};
    for capability in [LIST_PLACE_ADDER_V1, LIST_START_ANEW_V1] {
        let can = capability == LIST_PLACE_ADDER_V1;
        let (handle, mut rx) = handle_with(
            tokio::runtime::Handle::current(),
            &[OPERATOR_CONFIRM_OP],
            &[capability],
        );
        assert_eq!(handle.supports_approver_list_place_adder(), can);
        let route = handle.route_handle(7, 3);
        let question = OperatorQuestion::new("Show a code?").place_adder();
        let mut call = Box::pin(handle.ask_operator(question, &route));
        still_pending(call.as_mut()).await;
        let request = rx.recv().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body.get("approver_list"),
            can.then(|| serde_json::json!("place_adder")).as_ref()
        );
    }
}

#[tokio::test]
async fn approver_place_requires_its_own_advertisement_and_an_offer_names_the_adder() {
    use subc_protocol::approver::{
        ApproverAlg, ApproverKey, ApproverKind, ListedState, PLACE_OP, TAKE_OVER_OP,
    };
    let adder = "a1".repeat(32);
    let (old, mut rx) = handle_on(tokio::runtime::Handle::current(), &[TAKE_OVER_OP]);
    assert!(!old.supports_approver_place());
    assert!(matches!(
        old.approver_place(adder.clone(), vec![]).await,
        Err(ScopeCallError::NotSupported { op: PLACE_OP })
    ));
    assert!(rx.try_recv().is_err());

    let (handle, mut rx) = handle_on(tokio::runtime::Handle::current(), &[TAKE_OVER_OP, PLACE_OP]);
    assert!(handle.supports_approver_place());
    let mut call = Box::pin(handle.approver_place(adder.clone(), vec!["app".into()]));
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"op":"approver.place", "device_key":adder, "may_add":["app"]})
    );
    assert!(handle.handle_control_reply(reply(FrameType::Response, request.header.corr, body)));
    call.await.unwrap();

    let app = ApproverKey::paired(
        ApproverKind::PairedDesktop,
        ApproverAlg::P256,
        "BA".into(),
        "b2".repeat(32),
        "7f3a9c01:9".into(),
        None,
    );
    let mut call = Box::pin(handle.approver_offer_added_by(app, adder.clone()));
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["added_by"], adder.as_str());
    assert_eq!(body["device"]["device_key"], "b2".repeat(32));
    assert!(handle.handle_control_reply(reply(
        FrameType::Response,
        request.header.corr,
        serde_json::json!({"op":"approver.offer", "result":"taken"}),
    )));
    assert_eq!(call.await.unwrap(), ListedState::Taken);
}

#[tokio::test]
async fn keys_go_only_to_a_service_that_keeps_them() {
    use subc_protocol::approver::{EndWhat, TAKE_OVER_OP};
    let (old, mut rx) = handle_on(tokio::runtime::Handle::current(), &[OPERATOR_CONFIRM_OP]);
    let end = || EndWhat::Key("3c".repeat(32));
    assert!(matches!(
        old.approver_end(end()).await,
        Err(ScopeCallError::NotSupported { .. })
    ));
    assert!(rx.try_recv().is_err());

    let (handle, mut rx) = handle_on(tokio::runtime::Handle::current(), &[TAKE_OVER_OP]);
    let mut call = Box::pin(handle.approver_end(end()));
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        serde_json::json!({"op":"approver.end", "what":{"key":"3c".repeat(32)}})
    );
    assert!(handle.handle_control_reply(reply(
        FrameType::Response,
        request.header.corr,
        serde_json::json!({"op":"approver.end", "removed":1}),
    )));
    assert_eq!(call.await.unwrap(), 1);
}

#[tokio::test]
async fn approver_read_requires_its_own_advertisement_and_decodes_the_view() {
    use subc_protocol::approver::{READ_OP, TAKE_OVER_OP};
    let (old, mut rx) = handle_on(tokio::runtime::Handle::current(), &[TAKE_OVER_OP]);
    assert!(!old.supports_approver_read());
    assert!(matches!(
        old.approver_read().await,
        Err(ScopeCallError::NotSupported { op: READ_OP })
    ));
    assert!(rx.try_recv().is_err());

    let (handle, mut rx) = handle_on(tokio::runtime::Handle::current(), &[TAKE_OVER_OP, READ_OP]);
    assert!(handle.supports_approver_read());
    let mut call = Box::pin(handle.approver_read());
    still_pending(call.as_mut()).await;
    let request = rx.recv().await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        serde_json::json!({"op":"approver.read"})
    );
    let device = "01".repeat(32);
    assert!(handle.handle_control_reply(reply(
        FrameType::Response,
        request.header.corr,
        serde_json::json!({"op":"approver.read", "revision":"r1", "keys":[], "open_devices":[device]}),
    )));
    let list = call.await.unwrap();
    assert_eq!(list.revision, "r1");
    assert!(list.keys.is_empty());
    assert_eq!(list.open_devices, [device]);
}
