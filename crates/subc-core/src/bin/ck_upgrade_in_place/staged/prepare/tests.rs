use serde_json::json;
use tokio::io::{duplex, AsyncReadExt};

use super::*;

const D: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn frame(ty: FrameType, corr: u64, body: Value) -> Frame {
    Frame::build(
        ty,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

fn request() -> (DaemonPrepareUpgradeRequest, Frame) {
    let request = DaemonPrepareUpgradeRequest::new(D).unwrap();
    let frame = frame(
        FrameType::Request,
        2,
        serde_json::to_value(&request).unwrap(),
    );
    (request, frame)
}

fn approved(expires: u64) -> Value {
    json!({
        "outcome": "approved",
        "attempt_id": A,
        "executable_sha256": D,
        "expires_at_monotonic_ns": expires,
    })
}

#[test]
fn approval_rejects_bad_body_type_echo_and_envelope() {
    let (request, _) = request();
    let approval = approved(GRANT_NS + 20);
    let verify = |reply: &Frame| validate_approval(reply, 2, &request, 10, || Ok(21));
    let response = |body| frame(FrameType::Response, 2, body);
    for (field, invalid) in [
        ("outcome", json!("exec_started")),
        ("outcome", json!({"approved": null})),
        ("attempt_id", json!("")),
        ("attempt_id", json!("A".repeat(32))),
        ("attempt_id", json!("g".repeat(32))),
        ("attempt_id", json!("a".repeat(31))),
        ("attempt_id", json!(31)),
        ("executable_sha256", json!("b".repeat(64))),
        ("expires_at_monotonic_ns", json!(-1)),
        ("expires_at_monotonic_ns", json!("300000000020")),
        ("expires_at_monotonic_ns", json!(300000000020.0)),
    ] {
        let mut body = approval.clone();
        body[field] = invalid;
        assert_eq!(
            verify(&response(body)).err(),
            Some(Failure::Unknown("invalid_prepare_reply")),
            "field {field}"
        );
        let mut body = approval.clone();
        body.as_object_mut().unwrap().remove(field);
        assert!(verify(&response(body)).is_err(), "missing field {field}");
    }
    let mut wrong_channel = response(approval.clone());
    wrong_channel.header.channel = 1;
    let mut wrong_type = response(approval.clone());
    wrong_type.header.ty = FrameType::Request;
    for reply in [
        wrong_channel,
        wrong_type,
        frame(FrameType::Response, 1, approval),
    ] {
        assert_eq!(
            verify(&reply).err(),
            Some(Failure::Unknown("invalid_prepare_reply"))
        );
    }
}

#[test]
fn approval_lifetime_is_bounded_by_send_decision_and_expiry() {
    let (request, _) = request();
    let verify = |send, now, expires| {
        validate_approval(
            &frame(FrameType::Response, 2, approved(expires)),
            2,
            &request,
            send,
            || Ok(now),
        )
    };
    let expiry = GRANT_NS + 20;
    let valid = verify(20, 20, expiry).unwrap();
    assert_eq!(valid.attempt_id(), A);
    assert_eq!(valid.executable_sha256(), D);
    assert_eq!(valid.expires_at_monotonic_ns(), expiry);
    assert!(verify(20, expiry - 1, expiry).is_ok());
    for (send, now, expires) in [
        (21, 21, expiry),
        (10, 19, expiry),
        (10, expiry, expiry),
        (10, expiry + 1, expiry),
        (0, 100, GRANT_NS - 1),
    ] {
        assert_eq!(
            verify(send, now, expires).err(),
            Some(Failure::Unknown("invalid_prepare_lifetime"))
        );
    }
    let reply = frame(FrameType::Response, 2, approved(expiry));
    let fault = || Failure::Unknown("monotonic_clock_unavailable");
    assert_eq!(
        validate_approval(&reply, 2, &request, 10, || Err(fault())).err(),
        Some(fault())
    );
}

#[test]
fn only_a_correlated_well_formed_error_is_an_explicit_refusal() {
    let (request, _) = request();
    let verify = |reply: &Frame| {
        validate_approval(reply, 2, &request, 10, || {
            panic!("an error does not read the grant clock")
        })
    };
    let error = json!({"code": "operator_declined", "message": "declined", "detail": {"reason": "cancelled"}});
    assert_eq!(
        verify(&frame(FrameType::Error, 2, error.clone())).err(),
        Some(Failure::Refused {
            code: "operator_declined".into(),
            detail: Some("cancelled".into()),
        })
    );
    let unbounded = json!({"code": "upgrade_busy", "message": "busy", "detail": {"reason": "a b"}});
    assert_eq!(
        verify(&frame(FrameType::Error, 2, unbounded)).err(),
        Some(Failure::refused("upgrade_busy"))
    );
    for reply in [
        frame(FrameType::Error, 1, error),
        frame(
            FrameType::Error,
            2,
            json!({"code": "", "message": "declined"}),
        ),
        frame(FrameType::Error, 2, approved(GRANT_NS + 20)),
    ] {
        assert_eq!(
            verify(&reply).err(),
            Some(Failure::Unknown("invalid_prepare_reply"))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn prepare_waits_for_a_paired_decision_after_the_legacy_receipt_deadline() {
    let (mut client, mut peer) = duplex(1024);
    let start = Instant::now();
    let now = || u64::try_from(start.elapsed().as_nanos()).unwrap();
    let (request, frame_to_send) = request();
    let delayed_decision = async {
        let sent = read_frame(&mut peer).await.unwrap().unwrap();
        assert_eq!(sent.header.corr, 2);
        time::sleep(Duration::from_secs(121)).await;
        let reply = frame(FrameType::Response, 2, approved(now() + GRANT_NS));
        write_frame(&mut peer, &reply).await.unwrap();
    };
    let (approval, ()) = tokio::join!(
        request_approval(&mut client, &frame_to_send, &request, || Ok(now())),
        delayed_decision,
    );
    assert_eq!(approval.unwrap().attempt_id(), A);
    assert_eq!(start.elapsed(), Duration::from_secs(121));
}

#[tokio::test(start_paused = true)]
async fn prepare_timeout_includes_the_write_when_the_peer_never_reads() {
    // Only the first byte can be sent while the peer is not reading.
    let (mut client, mut peer) = duplex(1);
    let start = Instant::now();
    let (request, frame) = request();
    let result = request_approval(&mut client, &frame, &request, || Ok(10)).await;
    assert_eq!(
        result.err(),
        Some(Failure::Unknown("control_request_timed_out"))
    );
    assert_eq!(start.elapsed(), Duration::from_secs(300));
    drop(client);
    let mut received = Vec::new();
    peer.read_to_end(&mut received).await.unwrap();
    assert_eq!(received.len(), 1);
}

#[cfg(target_os = "linux")]
mod spies;
