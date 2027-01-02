use super::*;
use crate::operator_review_test_support::{frame, sample_case, sample_open, vectors, WAIT};
use serde_json::{json, Value};
use sha2::Sha256;

fn consumer() -> (SubcConsumer, mpsc::Receiver<WriteCommand>) {
    let shared = Arc::new(Shared::new(PathBuf::new(), ConsumerOptions::default()));
    let (writer, rx) = mpsc::channel(16);
    shared.lock_inner().writer = Some(writer);
    (SubcConsumer { shared }, rx)
}

async fn watch(
    consumer: &SubcConsumer,
    wire: &mut mpsc::Receiver<WriteCommand>,
) -> (OperatorReviewSubscription, u64) {
    let watch = consumer.operator_review_watch().await.unwrap();
    let req = timeout_at(Instant::now() + WAIT, wire.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(req.header.ty, FrameType::Request);
    assert_eq!((req.header.channel, req.header.epoch), (0, 0));
    assert!(req.header.flags.is_subscription());
    assert_eq!(
        serde_json::from_slice::<Value>(&req.body).unwrap(),
        json!({"op":"operator.review_watch"})
    );
    (watch, req.header.corr)
}

async fn deliver(consumer: &SubcConsumer, corr: u64, ty: FrameType, body: &Value) {
    assert!(dispatch_frame(&consumer.shared, 1, frame(ty, corr, body)).await);
}

#[tokio::test]
async fn app_show_watch_decodes_ready_and_show_from_control_pushes() {
    let (consumer, mut wire) = consumer();
    let mut watch = consumer.app_show_watch().await.unwrap();
    let request = wire.try_recv().unwrap().frame;
    assert_eq!(request.header.ty, FrameType::Request);
    assert_eq!(request.header.channel, 0);
    assert!(request.header.flags.is_subscription());
    assert_eq!(request.body, br#"{"op":"app.show_watch"}"#);
    let corr = request.header.corr;
    deliver(&consumer, corr, FrameType::Push, &json!({"event":"ready"})).await;
    assert_eq!(
        timeout_at(Instant::now() + WAIT, watch.next())
            .await
            .unwrap()
            .unwrap(),
        Some(AppShowWatchEvent::Ready)
    );
    deliver(
        &consumer,
        corr,
        FrameType::Push,
        &json!({"event":"show","show":{"kind":"catalog_package","name":"@scope/name"}}),
    )
    .await;
    assert_eq!(
        timeout_at(Instant::now() + WAIT, watch.next())
            .await
            .unwrap()
            .unwrap(),
        Some(AppShowWatchEvent::Show {
            show: subc_control::AppShow::catalog_package("@scope/name").unwrap()
        })
    );
    watch.unsubscribe().unwrap();
    let cancel = wire.try_recv().unwrap().frame;
    assert_eq!(
        (cancel.header.ty, cancel.header.corr),
        (FrameType::Cancel, corr)
    );
}

async fn next(
    watch: &mut OperatorReviewSubscription,
) -> Result<Option<ReviewWatchEvent>, CallError> {
    timeout_at(Instant::now() + WAIT, watch.next())
        .await
        .expect("expected a watch event")
}

async fn valid_open(
    consumer: &SubcConsumer,
    watch: &mut OperatorReviewSubscription,
    corr: u64,
) -> VerifiedOperatorReview {
    let open = sample_open();
    deliver(consumer, corr, FrameType::Push, &open).await;
    let Some(ReviewWatchEvent::Open(verified)) = next(watch).await.unwrap() else {
        panic!("expected a verified open")
    };
    assert_eq!(verified.digest(), open["review_digest"]);
    assert_eq!(verified.header().summary, open["summary"]);
    verified
}

#[tokio::test]
async fn operator_review_watch_rejects_bad_encoding_digest_body_and_bindings() {
    let valid = sample_open();
    let mut invalid_body = valid.clone();
    invalid_body["canonical"] = json!("e30"); // base64url of {}, a malformed header.
    invalid_body["review_digest"] = json!(format!("{:x}", Sha256::digest(b"{}")));
    let mut cases = vec![invalid_body];
    for (field, value) in [
        ("canonical", json!("fixture-private^invalid")),
        ("review_digest", json!("0".repeat(64))),
        ("request_id", json!("fixture-private-id")),
        ("expires_at_ms", json!(1)),
        ("summary", json!("fixture-private-summary")),
    ] {
        let mut bad = valid.clone();
        bad[field] = value;
        cases.push(bad);
    }
    for bad in cases {
        let (consumer, mut wire) = consumer();
        let (mut watch, corr) = watch(&consumer, &mut wire).await;
        deliver(&consumer, corr, FrameType::Push, &bad).await;
        let error = next(&mut watch).await.unwrap_err();
        assert_eq!(error.not_sent_cause(), Some(NotSentCause::InvalidResponse));
        assert!(!format!("{error:?}").contains("fixture-private"));
        assert!(next(&mut watch).await.unwrap().is_none());
        let cancel = timeout_at(Instant::now() + WAIT, wire.recv())
            .await
            .unwrap()
            .unwrap()
            .frame;
        assert_eq!(
            (cancel.header.ty, cancel.header.corr),
            (FrameType::Cancel, corr)
        );
    }
}

#[tokio::test]
async fn operator_review_answer_never_writes_to_replacement_connection() {
    let (consumer, mut wire) = consumer();
    let (mut watch, corr) = watch(&consumer, &mut wire).await;
    let open = valid_open(&consumer, &mut watch, corr).await;
    consumer
        .shared
        .handle_generation_drop(1, "fixture disconnected".into());
    let (writer, mut replacement) = mpsc::channel(1);
    {
        let mut inner = consumer.shared.lock_inner();
        inner.generation = 2;
        inner.writer = Some(writer);
    }
    let error = consumer
        .operator_review_answer(&open, OperatorReviewDecision::Approve)
        .await
        .unwrap_err();
    assert!(error.is_not_sent());
    assert!(replacement.try_recv().is_err());
}

#[tokio::test]
async fn operator_review_answer_never_writes_after_watch_ends() {
    for revoke in [false, true] {
        let (consumer, mut wire) = consumer();
        let (mut watch, corr) = watch(&consumer, &mut wire).await;
        let open = valid_open(&consumer, &mut watch, corr).await;
        if revoke {
            deliver(
                &consumer,
                corr,
                FrameType::Push,
                &json!({"event":"ended", "watch":open.watch(),
                "request_id":open.header().request_id, "reason":"withdrawn_here"}),
            )
            .await;
            assert!(matches!(
                next(&mut watch).await.unwrap(),
                Some(ReviewWatchEvent::Ended {
                    reason: OperatorReviewEndReason::WithdrawnHere,
                    ..
                })
            ));
        } else {
            watch.unsubscribe().unwrap();
            assert_eq!(
                wire.recv().await.unwrap().frame.header.ty,
                FrameType::Cancel
            );
        }
        assert!(consumer
            .operator_review_answer(&open, OperatorReviewDecision::Approve)
            .await
            .unwrap_err()
            .is_not_sent());
        assert!(wire.try_recv().is_err());
    }
}

#[tokio::test]
async fn operator_review_watch_and_answer_replay_desktop_samples() {
    let vectors = vectors();
    for number in 5..=12 {
        let (consumer, mut wire) = consumer();
        let (mut watch, corr) = watch(&consumer, &mut wire).await;
        let mut opened = 0;
        for step in sample_case(&vectors, number)
            .iter()
            .filter(|s| s["type"] == "PUSH" && s["body"]["event"].is_string())
        {
            let body = &step["body"];
            deliver(&consumer, corr, FrameType::Push, body).await;
            match next(&mut watch).await.unwrap().unwrap() {
                ReviewWatchEvent::Open(review) => {
                    opened += 1;
                    assert_eq!(body["event"], "open");
                    assert_eq!(review.watch(), body["watch"].as_u64().unwrap());
                    assert_eq!(
                        review.header().expires_at_ms,
                        body["expires_at_ms"].as_u64().unwrap()
                    );
                    assert_eq!(review.digest(), body["review_digest"]);
                    assert_eq!(
                        review.header().freeze().unwrap().encode(),
                        body["canonical"]
                    );
                }
                ReviewWatchEvent::SnapshotBegin { watch, count } => assert_eq!(
                    *body,
                    json!({"event":"snapshot_begin", "watch":watch, "count":count})
                ),
                ReviewWatchEvent::SnapshotEnd { watch } => {
                    assert_eq!(*body, json!({"event":"snapshot_end", "watch":watch}))
                }
                ReviewWatchEvent::Ended {
                    watch,
                    request_id,
                    reason,
                } => assert_eq!(
                    *body,
                    json!({"event":"ended", "watch":watch, "request_id":request_id, "reason":reason})
                ),
            }
        }
        if number == 12 {
            assert_eq!(opened, 0, "ended replaces open in the snapshot");
        } else {
            assert!(opened > 0, "sample {number} did not deliver an open");
        }
    }

    let (consumer, mut wire) = consumer();
    let (mut watch, corr) = watch(&consumer, &mut wire).await;
    let review = valid_open(&consumer, &mut watch, corr).await;
    for step in (5..=10)
        .flat_map(|number| sample_case(&vectors, number))
        .filter(|s| s["type"] == "RESPONSE" && s["body"]["op"] == "operator.review_answer")
    {
        let body = &step["body"];
        let call = consumer.operator_review_answer(&review, OperatorReviewDecision::Approve);
        let peer = async {
            let request = wire.recv().await.unwrap().frame;
            assert_eq!(request.header.ty, FrameType::Request);
            assert_eq!(
                serde_json::from_slice::<Value>(&request.body).unwrap(),
                json!({
                    "op":"operator.review_answer", "watch":review.watch(), "request_id":review.header().request_id,
                    "review_digest":review.digest(), "decision":"approve",
                })
            );
            deliver(&consumer, request.header.corr, FrameType::Response, body).await;
        };
        let (actual, ()) = timeout_at(Instant::now() + WAIT, async { tokio::join!(call, peer) })
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(actual.unwrap()).unwrap(),
            body["outcome"]
        );
    }
}

#[tokio::test]
async fn operator_review_app_confirm_uses_approve_review() {
    let (consumer, mut wire) = consumer();
    let call = consumer.app_confirm(crate::AppConfirmAction::ApproveReview {
        computer: "Fixture Computer".into(),
        check_code: "ABC-123".into(),
    });
    let peer = async {
        let request = wire.recv().await.unwrap().frame;
        assert_eq!(
            serde_json::from_slice::<Value>(&request.body).unwrap(),
            json!({
                "op":"app.confirm", "action":"approve_review", "computer":"Fixture Computer", "check_code":"ABC-123",
            })
        );
        deliver(
            &consumer,
            request.header.corr,
            FrameType::Response,
            &json!({"op":"app.confirm", "outcome":"confirmed"}),
        )
        .await;
    };
    let (outcome, ()) = timeout_at(Instant::now() + WAIT, async { tokio::join!(call, peer) })
        .await
        .unwrap();
    assert_eq!(outcome.unwrap(), crate::AppConfirmOutcome::Confirmed);
}
