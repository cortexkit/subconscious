use std::fmt::Debug;

use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use subc_control::{
    ops, upgrade_in_place::*, ClientControlRequest, DaemonCommitUpgradeRequest,
    DaemonPrepareUpgradeReply, DaemonPrepareUpgradeRequest, DaemonUpgradeExpectedBuild,
    DaemonUpgradeReceipt, UpgradeWireValueError,
};
use subc_protocol::{
    error_codes::{OPERATOR_DECLINED, OPERATOR_PRESENCE_UNAVAILABLE},
    ErrorBody,
};

const ID: &str = "00112233445566778899aabbccddeeff";
const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const PREPARE: &str = include_str!("golden/daemon_prepare_upgrade_request.json");
const PREPARE_RELEASE: &str = include_str!("golden/daemon_prepare_upgrade_release_request.json");
const COMMIT: &str = include_str!("golden/daemon_commit_upgrade_request.json");
const APPROVAL: &str = include_str!("golden/daemon_prepare_upgrade_approved.json");
const RECEIPT: &str = include_str!("golden/daemon_commit_upgrade_receipt.json");

fn assert_golden<T: Debug + PartialEq + Serialize + DeserializeOwned>(wire: &str, body: &T) {
    assert_eq!(serde_json::to_string(body).unwrap(), wire.trim_end());
    assert_eq!(&serde_json::from_str::<T>(wire).unwrap(), body);
}

#[test]
fn staged_upgrade_requests_are_standalone_and_match_golden_bytes() {
    let prepare = DaemonPrepareUpgradeRequest::new(DIGEST).unwrap();
    let commit = DaemonCommitUpgradeRequest::new(ID, DIGEST).unwrap();
    assert_golden(PREPARE, &prepare);
    assert_golden(COMMIT, &commit);
    assert_eq!(prepare.executable_sha256(), DIGEST);
    assert_eq!(commit.executable_sha256(), DIGEST);
    assert_eq!(commit.attempt_id(), ID);
    assert_eq!(DaemonPrepareUpgradeRequest::OP, "daemon.prepare_upgrade");
    assert_eq!(DaemonCommitUpgradeRequest::OP, "daemon.commit_upgrade");
    assert_eq!(ops::DAEMON_PREPARE_UPGRADE, DaemonPrepareUpgradeRequest::OP);
    assert_eq!(ops::DAEMON_COMMIT_UPGRADE, DaemonCommitUpgradeRequest::OP);
    for wire in [PREPARE, COMMIT] {
        assert!(serde_json::from_str::<ClientControlRequest>(wire).is_err());
    }
}

#[test]
fn a_release_is_named_only_when_asked_for() {
    let release = DaemonPrepareUpgradeRequest::new(DIGEST)
        .unwrap()
        .as_release();
    assert_golden(PREPARE_RELEASE, &release);
    assert!(release.is_release());
    for wire in [PREPARE.to_owned(), PREPARE_RELEASE.replace("true", "false")] {
        let request: DaemonPrepareUpgradeRequest = serde_json::from_str(&wire).unwrap();
        assert!(!request.is_release(), "{wire}");
    }
    for other in ["null", "1", "\"true\""] {
        let wire = PREPARE_RELEASE.replace("true", other);
        assert!(
            serde_json::from_str::<DaemonPrepareUpgradeRequest>(&wire).is_err(),
            "{wire}"
        );
    }
}

#[test]
fn staged_upgrade_replies_match_golden_bytes() {
    let approved = DaemonPrepareUpgradeReply::new(ID, DIGEST, 300_000_000_042).unwrap();
    assert_golden(APPROVAL, &approved);
    assert_eq!(approved.attempt_id(), ID);
    assert_eq!(approved.executable_sha256(), DIGEST);
    assert_eq!(approved.expires_at_monotonic_ns(), 300_000_000_042);

    let mut receipt = DaemonUpgradeReceipt::new(
        ID,
        DaemonUpgradeExpectedBuild::new("0.99.0", None),
        vec!["worker".into()],
        vec!["runner".into()],
        7,
        3,
        false,
        2,
        1,
    )
    .unwrap();
    assert_golden(RECEIPT, &receipt);
    assert_eq!(receipt.attempt_id(), ID);
    receipt.expected.build_git_sha = Some("abcdef0123456789".into());
    let with_build = RECEIPT.replace(
        "\"build_git_sha\":null",
        "\"build_git_sha\":\"abcdef0123456789\"",
    );
    assert_golden(&with_build, &receipt);
}

#[test]
fn staged_upgrade_rejects_malformed_and_noncanonical_bodies() {
    let vectors: Value =
        serde_json::from_str(include_str!("golden/daemon_staged_upgrade_invalid.json")).unwrap();
    for (kind, bodies) in vectors.as_object().unwrap() {
        for body in bodies.as_array().unwrap() {
            let rejected = match kind.as_str() {
                "prepare" => {
                    serde_json::from_value::<DaemonPrepareUpgradeRequest>(body.clone()).is_err()
                }
                "commit" => {
                    serde_json::from_value::<DaemonCommitUpgradeRequest>(body.clone()).is_err()
                }
                "approval" => {
                    serde_json::from_value::<DaemonPrepareUpgradeReply>(body.clone()).is_err()
                }
                "receipt" => serde_json::from_value::<DaemonUpgradeReceipt>(body.clone()).is_err(),
                _ => panic!("unknown staged upgrade vector kind {kind}"),
            };
            assert!(rejected, "accepted invalid {kind} body: {body}");
        }
    }

    // The body codec checks the integer type. The caller checks the lifetime
    // against when its own prepare was sent and the time it sees the reply.
    let max_expiry = APPROVAL.replace("300000000042", "18446744073709551615");
    let max = serde_json::from_str::<DaemonPrepareUpgradeReply>(&max_expiry).unwrap();
    assert_eq!(max.expires_at_monotonic_ns(), u64::MAX);
}

fn assert_invalid_shape(case: &str) {
    let vectors = include_str!("golden/daemon_staged_upgrade_invalid_shape.txt");
    let mut cases = vectors
        .lines()
        .map(|line| line.split_once(' ').unwrap())
        .filter(|(shape, _)| *shape == case)
        .map(|(_, rest)| rest.split_once(' ').unwrap())
        .peekable();
    assert!(cases.peek().is_some(), "missing {case} vectors");
    for (kind, body) in cases {
        // Decode the original JSON so duplicate keys reach the body decoder.
        let error = match kind {
            "prepare" => serde_json::from_str::<DaemonPrepareUpgradeRequest>(body).err(),
            "commit" => serde_json::from_str::<DaemonCommitUpgradeRequest>(body).err(),
            "approval" => serde_json::from_str::<DaemonPrepareUpgradeReply>(body).err(),
            "receipt" => serde_json::from_str::<DaemonUpgradeReceipt>(body).err(),
            _ => panic!("unknown staged upgrade vector kind {kind}"),
        };
        let error = error.unwrap_or_else(|| panic!("accepted invalid {kind} body: {body}"));
        if case == "duplicate" {
            assert!(error.to_string().contains("duplicate field"), "{error}");
        }
    }
}

#[test]
fn staged_upgrade_requires_json_objects() {
    assert_invalid_shape("array");
}

#[test]
fn staged_upgrade_requires_string_discriminators() {
    assert_invalid_shape("tag");
}

#[test]
fn staged_upgrade_rejects_duplicate_known_fields() {
    assert_invalid_shape("duplicate");
}

#[test]
fn staged_upgrade_constructors_reject_noncanonical_values() {
    let upper_digest = DIGEST.to_ascii_uppercase();
    let upper_id = ID.to_ascii_uppercase();
    assert_eq!(
        DaemonPrepareUpgradeRequest::new(&upper_digest),
        Err(UpgradeWireValueError::ExecutableSha256)
    );
    assert_eq!(
        DaemonCommitUpgradeRequest::new(&upper_id, DIGEST),
        Err(UpgradeWireValueError::AttemptId)
    );
    assert_eq!(
        DaemonCommitUpgradeRequest::new(ID, &upper_digest),
        Err(UpgradeWireValueError::ExecutableSha256)
    );
    assert_eq!(
        DaemonPrepareUpgradeReply::new("", DIGEST, 42),
        Err(UpgradeWireValueError::AttemptId)
    );
    assert_eq!(
        DaemonPrepareUpgradeReply::new(ID, &upper_digest, 42),
        Err(UpgradeWireValueError::ExecutableSha256)
    );
    assert_eq!(
        DaemonUpgradeReceipt::new(
            &upper_id,
            DaemonUpgradeExpectedBuild::new("0.99.0", None),
            Vec::new(),
            Vec::new(),
            0,
            0,
            true,
            0,
            0,
        ),
        Err(UpgradeWireValueError::AttemptId)
    );
}

#[test]
fn staged_upgrade_errors_keep_codes_detail_and_attempt_attribution() {
    let submitted =
        |code, message| ErrorBody::new(code, message).with_detail(json!({"attempt_id": ID}));
    let errors = [
        ErrorBody::new(INVALID_CONTROL_BODY, "invalid staged upgrade request"),
        ErrorBody::new(OPERATOR_DECLINED, "operator confirmation refused")
            .with_detail(json!({"reason":"backoff","retry_after_ms":1000})),
        ErrorBody::new(
            OPERATOR_PRESENCE_UNAVAILABLE,
            "operator confirmation refused",
        )
        .with_detail(json!({"reason":"no_presence"})),
        ErrorBody::new(UPGRADE_NOT_PREPARED, "daemon upgrade was not prepared")
            .with_detail(json!({"attempt_id":"ffeeddccbbaa99887766554433221100"})),
        submitted(
            UPGRADE_IN_PLACE_UNSUPPORTED,
            "running executable identity is unavailable",
        ),
        ErrorBody::new(UPGRADE_BUSY, "daemon upgrade is busy")
            .with_detail(json!({"attempt_id":ID,"reason":"shutdown"})),
        submitted(
            UPGRADE_EXECUTABLE_MISMATCH,
            "startup executable path is unreadable or its sha256 does not match",
        ),
        submitted(
            UPGRADE_SIGNATURE_MISMATCH,
            "candidate signature does not match the running image's team",
        ),
        submitted(
            UPGRADE_TARGET_INCOMPATIBLE,
            "candidate build-info did not declare support for this handover version",
        ),
        ErrorBody::new(UPGRADE_FAILED, "daemon upgrade failed").with_detail(json!({
            "attempt_id": ID,
            "stage": "planned_stop",
            "announced": ["worker"],
            "restarted": ["worker"],
            "stop_failed": ["runner"],
            "restart_failed": ["runner"],
        })),
    ];
    let vectors = include_str!("golden/daemon_staged_upgrade_errors.json");
    assert_eq!(
        serde_json::from_str::<Vec<ErrorBody>>(vectors).unwrap(),
        errors
    );
    assert_eq!(
        serde_json::to_value(&errors).unwrap(),
        serde_json::from_str::<Value>(vectors).unwrap()
    );
}
