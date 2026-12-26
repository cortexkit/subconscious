use super::{HealthProbeError, HealthProbeEvidence};
use std::collections::HashSet;

/// Labels must be distinct, or the operator-facing distinction is cosmetic.
///
/// A shared label renders two different observations identically in the line an
/// operator reads after an unexplained restart -- the exact confusion this
/// change removes.
#[test]
fn every_evidence_class_has_a_distinct_label() {
    let labels = [
        HealthProbeError::lane_dead("").label(),
        HealthProbeError::no_answer("").label(),
        HealthProbeError::bad_answer("").label(),
        HealthProbeError::misconfigured("").label(),
    ];
    let unique: HashSet<_> = labels.iter().collect();
    assert_eq!(unique.len(), labels.len(), "labels collided: {labels:?}");
}

/// The class is additional information, not a replacement.
///
/// An operator needs both "this was silence" and the specific text saying how
/// long we waited; a classification that swallowed the message would trade one
/// missing distinction for another.
#[test]
fn classification_preserves_the_original_message() {
    let err = HealthProbeError::no_answer("module did not answer within 5s");
    assert_eq!(err.to_string(), "module did not answer within 5s");
    assert!(matches!(err.evidence, HealthProbeEvidence::NoAnswer));
}
