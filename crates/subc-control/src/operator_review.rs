//! Standalone channel-0 bodies for watching and answering operator reviews.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A connection already has a review watch open.
pub const ALREADY_WATCHING: &str = "already_watching";

/// Start a review watch using a subscription on channel zero.
#[non_exhaustive]
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperatorReviewWatchRequest {
    op: OperatorReviewWatchOp,
}

impl OperatorReviewWatchRequest {
    pub const OP: &'static str = crate::ops::OPERATOR_REVIEW_WATCH;

    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
enum OperatorReviewWatchOp {
    #[default]
    #[serde(rename = "operator.review_watch")]
    Watch,
}

/// A push on the watch request's correlation. `watch` identifies its generation.
#[non_exhaustive]
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum OperatorReviewWatchEvent {
    SnapshotBegin {
        watch: u64,
        /// Counts both `Open` and `Ended` pushes before `SnapshotEnd`.
        count: u64,
    },
    Open {
        watch: u64,
        request_id: String,
        review_digest: String,
        summary: String,
        /// Canonical review bytes encoded as base64url without padding.
        canonical: String,
        expires_at_ms: u64,
    },
    SnapshotEnd {
        watch: u64,
    },
    Ended {
        watch: u64,
        request_id: String,
        reason: OperatorReviewEndReason,
    },
}

impl fmt::Debug for OperatorReviewWatchEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SnapshotBegin { watch, count } => f
                .debug_struct("SnapshotBegin")
                .field("watch", watch)
                .field("count", count)
                .finish(),
            // Neither the summary nor its copy in the canonical review belongs in logs.
            Self::Open { watch, .. } => f
                .debug_struct("Open")
                .field("watch", watch)
                .finish_non_exhaustive(),
            Self::SnapshotEnd { watch } => {
                f.debug_struct("SnapshotEnd").field("watch", watch).finish()
            }
            Self::Ended { watch, reason, .. } => f
                .debug_struct("Ended")
                .field("watch", watch)
                .field("reason", reason)
                .finish_non_exhaustive(),
        }
    }
}

/// Why a review was closed on this watch, without disclosing another surface's decision.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OperatorReviewEndReason {
    Answered,
    Expired,
    Withdrawn,
    Unavailable,
    WithdrawnHere,
}

/// A fresh press on a review offered on the named watch generation.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperatorReviewAnswerRequest {
    op: OperatorReviewAnswerOp,
    pub watch: u64,
    pub request_id: String,
    pub review_digest: String,
    pub decision: OperatorReviewDecision,
}

impl OperatorReviewAnswerRequest {
    pub const OP: &'static str = crate::ops::OPERATOR_REVIEW_ANSWER;

    pub fn new(
        watch: u64,
        request_id: String,
        review_digest: String,
        decision: OperatorReviewDecision,
    ) -> Self {
        Self {
            op: OperatorReviewAnswerOp::Answer,
            watch,
            request_id,
            review_digest,
            decision,
        }
    }
}

/// Approve asks for a local presence check; decline is an explicit decision.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OperatorReviewDecision {
    Approve,
    Decline,
}

/// A normal RESPONSE on the answer's correlation. Authority refusals are ERROR frames.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperatorReviewAnswerReply {
    op: OperatorReviewAnswerOp,
    pub outcome: OperatorReviewAnswerOutcome,
}

impl OperatorReviewAnswerReply {
    pub fn new(outcome: OperatorReviewAnswerOutcome) -> Self {
        Self {
            op: OperatorReviewAnswerOp::Answer,
            outcome,
        }
    }
}

/// The result of answering a review on the local watch.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OperatorReviewAnswerOutcome {
    Confirmed,
    Declined,
    CheckFailed,
    LocalUnavailable,
    Busy,
    NotOpen,
    DigestMismatch,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum OperatorReviewAnswerOp {
    #[serde(rename = "operator.review_answer")]
    Answer,
}
