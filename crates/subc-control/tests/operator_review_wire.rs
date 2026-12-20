use serde_json::json;
use subc_control::{
    ops, AppConfirmAction, AppConfirmRequest, AppConfirmTargets, ConnectionDescribeReply,
    ConnectionOperatorReview, OperatorReviewAnswerOutcome, OperatorReviewAnswerReply,
    OperatorReviewAnswerRequest, OperatorReviewDecision, OperatorReviewEndReason,
    OperatorReviewWatchEvent, OperatorReviewWatchRequest, ALREADY_WATCHING,
};

const REQUEST_ID: &str = "00112233445566778899aabbccddeeff";
const REVIEW_DIGEST: &str = "4f29ac0000000000000000000000000000000000000000000000000000000000";

#[test]
fn operator_review_watch_request_requires_the_op() {
    let request = OperatorReviewWatchRequest::new();
    let wire = json!({"op":"operator.review_watch"});
    assert_eq!(serde_json::to_value(&request).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<OperatorReviewWatchRequest>(wire).unwrap(),
        request
    );
    for wrong in [json!({}), json!({"op":"operator.review_answer"})] {
        assert!(serde_json::from_value::<OperatorReviewWatchRequest>(wrong).is_err());
    }
    assert_eq!(OperatorReviewWatchRequest::OP, "operator.review_watch");
    assert_eq!(ops::OPERATOR_REVIEW_READY, "operator.review_ready");
    assert_eq!(ALREADY_WATCHING, "already_watching");
}

#[test]
fn operator_review_watch_event_wire() {
    use OperatorReviewWatchEvent as Event;

    let open = Event::Open {
        watch: 7,
        request_id: REQUEST_ID.into(),
        review_digest: REVIEW_DIGEST.into(),
        summary: "Synthetic summary".into(),
        // The wire codec carries encoded bytes without interpreting the review.
        canonical: "e30".into(),
        expires_at_ms: 1796688000000,
    };
    let diagnostic = format!("{open:?}");
    assert!(!diagnostic.contains("Synthetic summary"));
    assert!(!diagnostic.contains("e30"));

    let mut cases = vec![
        (
            Event::SnapshotBegin { watch: 7, count: 2 },
            json!({"event":"snapshot_begin","watch":7,"count":2}),
        ),
        (
            open,
            json!({"event":"open","watch":7,"request_id":REQUEST_ID,
                "review_digest":REVIEW_DIGEST,"summary":"Synthetic summary",
                "canonical":"e30","expires_at_ms":1796688000000u64}),
        ),
        (
            Event::SnapshotEnd { watch: 7 },
            json!({"event":"snapshot_end","watch":7}),
        ),
    ];
    for (reason, name) in [
        (OperatorReviewEndReason::Answered, "answered"),
        (OperatorReviewEndReason::Expired, "expired"),
        (OperatorReviewEndReason::Withdrawn, "withdrawn"),
        (OperatorReviewEndReason::Unavailable, "unavailable"),
        (OperatorReviewEndReason::WithdrawnHere, "withdrawn_here"),
    ] {
        cases.push((
            Event::Ended {
                watch: 7,
                request_id: REQUEST_ID.into(),
                reason,
            },
            json!({"event":"ended","watch":7,"request_id":REQUEST_ID,"reason":name}),
        ));
    }
    for (event, mut wire) in cases {
        assert_eq!(serde_json::to_value(&event).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<Event>(wire.clone()).unwrap(),
            event
        );
        wire["future"] = json!(true);
        assert_eq!(serde_json::from_value::<Event>(wire).unwrap(), event);
    }
}

#[test]
fn operator_review_answer_request_wire() {
    assert_eq!(OperatorReviewAnswerRequest::OP, "operator.review_answer");
    for (decision, name) in [
        (OperatorReviewDecision::Approve, "approve"),
        (OperatorReviewDecision::Decline, "decline"),
    ] {
        let request =
            OperatorReviewAnswerRequest::new(7, REQUEST_ID.into(), REVIEW_DIGEST.into(), decision);
        let wire = json!({"op":"operator.review_answer","watch":7,"request_id":REQUEST_ID,
            "review_digest":REVIEW_DIGEST,"decision":name});
        assert_eq!(serde_json::to_value(&request).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<OperatorReviewAnswerRequest>(wire.clone()).unwrap(),
            request
        );
        for field in ["op", "watch", "request_id", "review_digest", "decision"] {
            let mut missing = wire.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<OperatorReviewAnswerRequest>(missing).is_err(),
                "missing {field}"
            );
        }
        for (field, wrong) in [("op", "operator.review_watch"), ("decision", "cancel")] {
            let mut wrong_value = wire.clone();
            wrong_value[field] = json!(wrong);
            assert!(serde_json::from_value::<OperatorReviewAnswerRequest>(wrong_value).is_err());
        }
    }
}

#[test]
fn operator_review_answer_reply_wire() {
    use OperatorReviewAnswerOutcome as Outcome;

    for (outcome, name) in [
        (Outcome::Confirmed, "confirmed"),
        (Outcome::Declined, "declined"),
        (Outcome::CheckFailed, "check_failed"),
        (Outcome::LocalUnavailable, "local_unavailable"),
        (Outcome::Busy, "busy"),
        (Outcome::NotOpen, "not_open"),
        (Outcome::DigestMismatch, "digest_mismatch"),
    ] {
        let reply = OperatorReviewAnswerReply::new(outcome);
        let wire = json!({"op":"operator.review_answer","outcome":name});
        assert_eq!(serde_json::to_value(&reply).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<OperatorReviewAnswerReply>(wire).unwrap(),
            reply
        );
    }
    for wrong in [
        json!({"outcome":"confirmed"}),
        json!({"op":"app.confirm","outcome":"confirmed"}),
        json!({"op":"operator.review_answer","outcome":"approved"}),
    ] {
        assert!(
            serde_json::from_value::<OperatorReviewAnswerReply>(wrong.clone()).is_err(),
            "accepted malformed review answer reply: {wrong}"
        );
    }
}

#[test]
fn operator_review_app_confirm_action_and_legacy_actions_keep_wire_bytes() {
    use AppConfirmAction as Action;

    assert_eq!(
        ops::APP_CONFIRM_APPROVE_REVIEW,
        "app.confirm.approve_review"
    );
    for (action, wire) in [
        (
            Action::ApproveReview {
                computer: "Büro PC".into(),
                check_code: "4F2-9AC".into(),
            },
            r#"{"op":"app.confirm","action":"approve_review","computer":"Büro PC","check_code":"4F2-9AC"}"#,
        ),
        (
            Action::DeleteAccount,
            r#"{"op":"app.confirm","action":"delete_account"}"#,
        ),
        (
            Action::ApproveForComputer {
                computer: "Example PC".into(),
                summary: "Synthetic summary".into(),
            },
            r#"{"op":"app.confirm","action":"approve_for_computer","computer":"Example PC","summary":"Synthetic summary"}"#,
        ),
        (
            Action::ApproveGrant {
                targets: AppConfirmTargets::ThisComputer,
                summary: "Synthetic summary".into(),
            },
            r#"{"op":"app.confirm","action":"approve_grant","targets":"this_computer","summary":"Synthetic summary"}"#,
        ),
        (
            Action::ScreenReader {
                summary: "Synthetic summary".into(),
                reuse: false,
            },
            r#"{"op":"app.confirm","action":"screen_reader","summary":"Synthetic summary"}"#,
        ),
    ] {
        let request = AppConfirmRequest::new(action);
        assert_eq!(serde_json::to_string(&request).unwrap(), wire);
        assert_eq!(
            serde_json::from_str::<AppConfirmRequest>(wire).unwrap(),
            request
        );
    }
}

#[test]
fn operator_review_connection_describe_capabilities_are_optional() {
    let legacy = r#"{"op":"connection.describe","local":true}"#;
    let mut reply = serde_json::from_str::<ConnectionDescribeReply>(legacy).unwrap();
    assert_eq!(reply, ConnectionDescribeReply::new(true, None));
    assert_eq!(reply.operator_review, None);
    assert_eq!(serde_json::to_string(&reply).unwrap(), legacy);

    reply.operator_app = Some(subc_protocol::peer::OperatorApp::new("alfonso-desktop", 42));
    reply.operator_review = Some(ConnectionOperatorReview::new(true, true));
    let supported = json!({"op":"connection.describe","local":true,
        "operator_app":{"app":"alfonso-desktop","pid":42},
        "operator_review":{"watch":true,"answer":true}});
    assert_eq!(serde_json::to_value(&reply).unwrap(), supported);
    assert_eq!(
        serde_json::from_value::<ConnectionDescribeReply>(supported).unwrap(),
        reply
    );
}
