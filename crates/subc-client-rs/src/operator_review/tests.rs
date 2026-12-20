use super::*;
use crate::{operator_review_test_support::*, stand_in::serve_against_stand_in_with_ops};
use serde_json::{json, Value};
use subc_protocol::operator_review::OperatorReviewHeader;

struct FixtureModule;

#[async_trait]
impl ModuleHandler for FixtureModule {
    async fn handle(&self, _: RequestCtx, _: Vec<u8>) -> HandlerOutcome {
        unreachable!("fixtures send only channel-0 frames")
    }
}

fn review() -> OperatorReview {
    OperatorReview {
        format: OPERATOR_REVIEW_FORMAT.into(),
        title: "Save fixture".into(),
        sections: vec![OperatorReviewSection {
            heading: "Files".into(),
            entries: vec![],
        }],
    }
}

#[tokio::test]
async fn operator_review_older_daemon_never_gets_a_review_or_summary_retry() {
    let mut served =
        serve_against_stand_in_with_ops(|_| FixtureModule, &[OPERATOR_CONFIRM_OP]).await;
    let handle = served.handle.clone();
    let route = handle.route_handle(7, 3);
    assert!(!handle.supports_operator_review());
    let result = tokio::select! {
        received = recv(&mut served.daemon) => panic!("sent a review or a summary fallback: {:?}", received.header.ty),
        result = handle.confirm_operator_review(review(), &route, None) => result,
    };
    assert_eq!(result, Err(OperatorConfirmError::Unsupported.into()));

    let confirm =
        tokio::spawn(async move { handle.confirm_operator("Save fixture", &route).await });
    let request = recv(&mut served.daemon).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap(),
        json!({
            "op":"operator.confirm", "summary":"Save fixture", "route_channel":7, "route_epoch":3,
        })
    );
    send(
        &mut served.daemon,
        frame(
            FrameType::Response,
            request.header.corr,
            &json!({
                "op":"operator.confirm", "outcome":"confirmed",
            }),
        ),
    )
    .await;
    assert_eq!(timeout(WAIT, confirm).await.unwrap().unwrap(), Ok(()));
    assert!(
        timeout(Duration::from_millis(30), read_frame(&mut served.daemon))
            .await
            .is_err()
    );
    drop(served.daemon);
    timeout(WAIT, served.serve).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn operator_review_ack_is_replaced_on_reconnect() {
    let mut served = serve_against_stand_in_with_ops(
        |_| FixtureModule,
        &[OPERATOR_CONFIRM_OP, OPERATOR_CONFIRM_REVIEW_CAPABILITY],
    )
    .await;
    assert!(served.handle.supports_operator_review());
    let handle = served.handle.clone();
    let route = handle.route_handle(7, 3);
    let task = tokio::spawn(async move {
        handle
            .confirm_operator_review(review(), &route, Some("fixture.save"))
            .await
    });
    let request = recv(&mut served.daemon).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap(),
        json!({
            "op":"operator.confirm", "summary":"Save fixture", "route_channel":7, "route_epoch":3,
            "kind":"operation", "operation":"fixture.save", "review": review(),
        })
    );
    let digest = "2".repeat(64);
    send(
        &mut served.daemon,
        frame(
            FrameType::Response,
            request.header.corr,
            &json!({
                "op":"operator.confirm", "outcome":"confirmed", "request_id":"fixture-review",
                "review_digest":digest, "answered_on":"desktop",
            }),
        ),
    )
    .await;
    let confirmed = timeout(WAIT, task).await.unwrap().unwrap().unwrap();
    assert_eq!(confirmed.request_id, "fixture-review");
    assert_eq!(confirmed.review_digest, digest);
    assert_eq!(
        confirmed.answered_on,
        Some(OperatorReviewAnsweredOn::Desktop)
    );
    drop(served.daemon);
    timeout(WAIT, served.serve).await.unwrap().unwrap().unwrap();

    // Install the replacement ACK through the same generation swap used by resume.
    let (writer, mut outgoing) = mpsc::channel(1);
    let replacement_ack = ModuleHelloAckBody {
        subc_ops: vec![OPERATOR_CONFIRM_OP.into()],
        negotiated_ver: PROTOCOL_VERSION,
        subc_capabilities: vec![],
        resume_token: None,
        storage: None,
        machine_id: None,
    };
    served.handle.generations.install(
        &replacement_ack,
        ModuleHandleShared::new(
            &replacement_ack,
            writer,
            checked_increment(&NEXT_MODULE_CONNECTION_TOKEN).unwrap(),
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        ),
    );
    assert!(!served.handle.supports_operator_review());
    let route = served.handle.route_handle(7, 3);
    let result = tokio::select! {
        outgoing = outgoing.recv() => panic!("sent a request after reconnect: {:?}", outgoing.map(|f| f.header.ty)),
        result = served.handle.confirm_operator_review(review(), &route, None) => result,
    };
    assert_eq!(result, Err(OperatorConfirmError::Unsupported.into()));
    assert!(outgoing.try_recv().is_err());
}

#[tokio::test]
async fn operator_review_rejects_confirmed_with_either_binding_missing() {
    let mut served =
        serve_against_stand_in_with_ops(|_| FixtureModule, &[OPERATOR_CONFIRM_REVIEW_CAPABILITY])
            .await;
    for missing in ["request_id", "review_digest"] {
        let handle = served.handle.clone();
        let route = handle.route_handle(7, 3);
        let call =
            tokio::spawn(
                async move { handle.confirm_operator_review(review(), &route, None).await },
            );
        let request = recv(&mut served.daemon).await;
        let mut reply = json!({"op":"operator.confirm", "outcome":"confirmed",
            "request_id":"fixture-review", "review_digest":"2".repeat(64), "answered_on":"desktop"});
        reply.as_object_mut().unwrap().remove(missing);
        send(
            &mut served.daemon,
            frame(FrameType::Response, request.header.corr, &reply),
        )
        .await;
        assert_eq!(
            timeout(WAIT, call).await.unwrap().unwrap(),
            Err(OperatorConfirmError::ConnectionLost.into()),
            "{missing}"
        );
    }
    assert!(
        timeout(Duration::from_millis(30), read_frame(&mut served.daemon))
            .await
            .is_err()
    );
    drop(served.daemon);
    timeout(WAIT, served.serve).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn operator_review_ready_reads_a_typed_hint() {
    let mut served =
        serve_against_stand_in_with_ops(|_| FixtureModule, &[OPERATOR_REVIEW_READY_OP]).await;
    let handle = served.handle.clone();
    let call = tokio::spawn(async move { handle.operator_review_ready().await });
    let request = recv(&mut served.daemon).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap(),
        json!({"op":"operator.review_ready"})
    );
    send(
        &mut served.daemon,
        frame(
            FrameType::Response,
            request.header.corr,
            &json!({"op":"operator.review_ready", "desktop":true, "paired_devices":false}),
        ),
    )
    .await;
    assert_eq!(
        timeout(WAIT, call).await.unwrap().unwrap().unwrap(),
        OperatorReviewReady::new(true, false)
    );
    drop(served.daemon);
    timeout(WAIT, served.serve).await.unwrap().unwrap().unwrap();
}

#[test]
fn operator_review_module_replays_all_samples() {
    let vectors = vectors();
    let mut frozen_total = 0;
    let mut replies = 0;
    for sample in vectors["samples"].as_array().unwrap() {
        for case in sample["cases"].as_array().unwrap() {
            let steps = case["steps"].as_array().unwrap();
            let request = &steps
                .iter()
                .find(|step| step["peer"] == "module" && step["direction"] == "to_daemon")
                .unwrap()["body"];
            for record in steps.iter().filter(|step| step["kind"] == "canonicalize") {
                let fields = &record["fields"];
                let review: OperatorReview =
                    serde_json::from_value(request["review"].clone()).unwrap();
                let header = OperatorReviewHeader::new(
                    fields["computer_name"].as_str().unwrap().into(),
                    fields["asked_by"].as_str().unwrap().into(),
                    fields["opened_by"].as_str().unwrap().into(),
                    fields["request_id"].as_str().unwrap().into(),
                    fields["expires_at_ms"].as_u64().unwrap(),
                    request["summary"].as_str().unwrap().into(),
                    review,
                );
                if record["canonical"].is_null() {
                    assert!(header.freeze().is_err(), "oversized sample fit");
                    continue;
                }
                let frozen = header.freeze().unwrap();
                assert_eq!(frozen.encode(), record["canonical"]);
                assert_eq!(
                    frozen.bytes().len(),
                    record["canonical_bytes"].as_u64().unwrap() as usize
                );
                assert_eq!(frozen.digest(), record["review_digest"]);
                assert_eq!(frozen.check_code(), record["check_code"]);
                frozen_total += 1;
            }
            for step in steps
                .iter()
                .filter(|step| step["peer"] == "module" && step["direction"] == "from_daemon")
            {
                let mut body = step["body"].clone();
                let corr = step["correlation"].as_u64().unwrap();
                match step["type"].as_str().unwrap() {
                    "ERROR" => {
                        body["message"] = json!("fixture-private-message");
                        let error =
                            decode_confirmation(frame(FrameType::Error, corr, &body)).unwrap_err();
                        assert!(!format!("{error:?}").contains("fixture-private-message"));
                        assert_eq!(
                            error,
                            OperatorReviewError::Refused {
                                code: body["code"].as_str().unwrap().to_owned(),
                                path: body["detail"]["path"].as_str().map(str::to_owned),
                            }
                        );
                    }
                    "RESPONSE" => {
                        let reply =
                            decode_confirmation(frame(FrameType::Response, corr, &body)).unwrap();
                        assert_eq!(reply.request_id, body["request_id"]);
                        assert_eq!(reply.review_digest, body["review_digest"]);
                        assert_eq!(
                            serde_json::to_value(reply.answered_on).unwrap(),
                            body["answered_on"]
                        );
                        assert_eq!(serde_json::to_value(reply.device).unwrap(), body["device"]);
                    }
                    other => panic!("unexpected module reply type {other}"),
                }
                replies += 1;
            }
        }
    }
    assert_eq!(frozen_total, 16);
    assert!(replies >= 15);
}
