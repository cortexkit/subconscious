use std::time::Duration;

use serde_json::{json, Value};
use subc_protocol::FrameType;

use super::*;
use crate::{
    consumer::connection_ops_tests::{answer, fake_consumer},
    TrustKeysRefresh, TrustKeysResult, TrustKeysSource,
};

/// One call, answered with `body`. Returns the request, too.
async fn call(refresh: bool, ty: FrameType, body: Value) -> (Value, Outcome) {
    let (consumer, mut rx) = fake_consumer();
    let caller = consumer.clone();
    let call = tokio::spawn(async move { caller.trust_keys_get(refresh).await });
    let request = rx.recv().await.unwrap();
    let sent = serde_json::from_slice(&request.frame.body).unwrap();
    answer(&consumer, request, ty, body).await;
    (sent, call.await.unwrap())
}

type Outcome = Result<TrustKeysReply, TrustKeysError>;

#[tokio::test]
async fn trust_keys_consumer_reads_the_services_samples() {
    macro_rules! sample {
        ($name:literal) => {
            serde_json::from_str::<Value>(include_str!(concat!(
                "../../../../../../vectors/trust-keys-get-v1/",
                $name
            )))
            .unwrap()
        };
    }
    let source = TrustKeysSource::Local;
    let refreshed = |refresh| TrustKeysResult::Refreshed { refresh };
    for (body, refresh, expected) in [
        (
            sample!("reply-stored.json"),
            false,
            TrustKeysResult::Local { source },
        ),
        (
            sample!("reply-none-stored.json"),
            false,
            TrustKeysResult::Local { source },
        ),
        (
            sample!("reply-refresh-advanced.json"),
            true,
            refreshed(TrustKeysRefresh::Advanced),
        ),
        (
            sample!("reply-refresh-unchanged.json"),
            true,
            refreshed(TrustKeysRefresh::Unchanged),
        ),
        (
            sample!("reply-refresh-failed.json"),
            true,
            refreshed(TrustKeysRefresh::Failed),
        ),
    ] {
        let envelope = body["envelope"].as_str().map(str::to_owned);
        let (sent, outcome) = call(refresh, FrameType::Response, body).await;
        let request = if refresh {
            sample!("request-refresh.json")
        } else {
            sample!("request.json")
        };
        assert_eq!(sent, request);
        let reply = outcome.unwrap();
        assert_eq!(reply.result, expected);
        assert_eq!(reply.envelope, envelope);
    }
    let refused = sample!("refresh-refused.error.json");
    let (_, outcome) = call(true, FrameType::Error, refused).await;
    assert_eq!(
        outcome.unwrap_err().code(),
        Some("operator_carrier_required")
    );
}

#[tokio::test]
async fn trust_keys_consumer_tells_an_unknown_operation_from_other_refusals() {
    for code in ["unknown_control_op", "busy", "a_code_from_a_newer_daemon"] {
        let body = json!({"code": code, "message": "why"});
        let (_, outcome) = call(false, FrameType::Error, body).await;
        match outcome.unwrap_err() {
            TrustKeysError::Unsupported => assert_eq!(code, "unknown_control_op"),
            TrustKeysError::Refused(body) => {
                assert_ne!(code, "unknown_control_op");
                assert_eq!((body.code.as_str(), body.message.as_str()), (code, "why"));
            }
            other => panic!("{code}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn trust_keys_consumer_refuses_an_answer_to_the_other_question() {
    let stored = json!({"op":"trust.keys_get", "source":"local", "envelope":"x"});
    let (_, outcome) = call(true, FrameType::Response, stored).await;
    assert!(matches!(outcome, Err(TrustKeysError::Protocol(_))));
}

#[tokio::test(start_paused = true)]
async fn trust_keys_consumer_waits_for_a_refresh_and_names_how_a_call_ended() {
    let (consumer, _rx) = fake_consumer();
    for (refresh, seconds) in [(false, 30), (true, 45)] {
        let started = Instant::now();
        let caller = consumer.clone();
        let outcome = caller.trust_keys_get(refresh).await;
        assert!(
            matches!(outcome, Err(TrustKeysError::Timeout)),
            "{outcome:?}"
        );
        assert_eq!(started.elapsed(), Duration::from_secs(seconds));
    }
    consumer.close().await;
    let outcome = consumer.trust_keys_get(false).await;
    assert!(matches!(outcome, Err(TrustKeysError::ConnectionClosed)));
}
