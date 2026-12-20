use super::*;
use crate::{operator_review_test_support::*, stand_in::serve_against_stand_in_with_ops};
use serde_json::{json, Value};

type Offer = (
    PresenceReviewRequest,
    CancellationToken,
    oneshot::Sender<PresenceReviewOutcome>,
);

struct FakeConnectedDevices(mpsc::UnboundedSender<Offer>);

#[async_trait]
impl ModuleHandler for FakeConnectedDevices {
    async fn handle(&self, _: RequestCtx, _: Vec<u8>) -> HandlerOutcome {
        unreachable!("only channel-0 fixtures are sent")
    }

    async fn presence_request(&self, _: PresenceRequest, _: CancellationToken) -> PresenceReply {
        panic!("a review may not be routed to the legacy device callback")
    }

    async fn any_device_presence_request(
        &self,
        _: AnyDevicePresenceRequest,
        _: CancellationToken,
    ) -> PresenceReply {
        panic!("a review may not be routed to the legacy any-device callback")
    }

    async fn presence_review_request(
        &self,
        request: PresenceReviewRequest,
        cancel: CancellationToken,
    ) -> PresenceReviewOutcome {
        let (reply, result) = oneshot::channel();
        assert!(self.0.send((request, cancel, reply)).is_ok());
        result.await.unwrap()
    }
}

fn presence_case(vectors: &Value, number: usize) -> (&Value, &Value) {
    let steps = sample_case(vectors, number);
    let body = |op| &steps.iter().find(|step| step["body"]["op"] == op).unwrap()["body"];
    (body(PRESENCE_REQUEST_OP), body("presence.review_answer"))
}

#[tokio::test]
async fn operator_review_presence_replays_both_routes_and_honors_cancel_and_disconnect() {
    let vectors = vectors();
    for (number, any) in [(13, true), (14, false)] {
        let (request, reply) = presence_case(&vectors, number);
        let outcome: PresenceReviewOutcome =
            serde_json::from_value(json!({"outcome":reply["outcome"], "device":reply["device"]}))
                .unwrap();
        let (tx, mut offers) = mpsc::unbounded_channel();
        let mut served = serve_against_stand_in_with_ops(
            |_| FakeConnectedDevices(tx),
            &[OPERATOR_CONFIRM_REVIEW_CAPABILITY],
        )
        .await;
        for corr in 11..=13 {
            send(&mut served.daemon, frame(FrameType::Request, corr, request)).await;
            let (offer, cancel, answer) = timeout(WAIT, offers.recv()).await.unwrap().unwrap();
            let received = match offer {
                PresenceReviewRequest::AnyDevice(req) if any => serde_json::to_value(req).unwrap(),
                PresenceReviewRequest::Device(req) if !any => serde_json::to_value(req).unwrap(),
                other => panic!("unexpected review route {other:?}"),
            };
            assert_eq!(received, *request);
            match corr {
                11 => {
                    send(
                        &mut served.daemon,
                        Frame::build(FrameType::Cancel, control_flags(), 0, 0, corr, vec![])
                            .unwrap(),
                    )
                    .await;
                    timeout(WAIT, cancel.cancelled())
                        .await
                        .expect("CANCEL did not reach Connected Devices");
                    answer.send(outcome.clone()).unwrap();
                }
                12 => {
                    answer.send(outcome.clone()).unwrap();
                    let frame = recv(&mut served.daemon).await;
                    assert_eq!(
                        (frame.header.ty, frame.header.corr),
                        (FrameType::Response, corr)
                    );
                    assert_eq!(
                        serde_json::from_slice::<Value>(&frame.body).unwrap(),
                        *reply
                    );
                }
                13 => {
                    served.daemon.shutdown().await.unwrap();
                    timeout(WAIT, cancel.cancelled())
                        .await
                        .expect("disconnect did not reach Connected Devices");
                    answer.send(outcome.clone()).unwrap();
                }
                _ => unreachable!(),
            }
        }
        timeout(WAIT, served.serve).await.unwrap().unwrap().unwrap();
        while let Some(frame) = timeout(WAIT, read_frame(&mut served.daemon))
            .await
            .unwrap()
            .unwrap()
        {
            assert!(
                !matches!(frame.header.ty, FrameType::Response | FrameType::Error),
                "late answer was sent"
            );
        }
    }
}

#[tokio::test]
async fn operator_review_presence_never_falls_through_to_a_legacy_hook() {
    let vectors = vectors();
    let (review, _) = presence_case(&vectors, 13);
    let mut incomplete = review.clone();
    incomplete["review"] = Value::Null;
    for (ops, request, code) in [
        (&[][..], review, "unsupported_op"),
        (
            &[OPERATOR_CONFIRM_REVIEW_CAPABILITY][..],
            &incomplete,
            "bad_request",
        ),
    ] {
        let (tx, mut offers) = mpsc::unbounded_channel();
        let mut served = serve_against_stand_in_with_ops(|_| FakeConnectedDevices(tx), ops).await;
        send(&mut served.daemon, frame(FrameType::Request, 11, request)).await;
        let refusal = recv(&mut served.daemon).await;
        assert_eq!(
            (refusal.header.ty, refusal.header.corr),
            (FrameType::Error, 11)
        );
        assert_eq!(
            serde_json::from_slice::<ErrorBody>(&refusal.body)
                .unwrap()
                .code,
            code
        );
        assert!(offers.try_recv().is_err());
        drop(served.daemon);
        timeout(WAIT, served.serve).await.unwrap().unwrap().unwrap();
    }
}
