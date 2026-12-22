//! Error codes for live daemon upgrade requests.

pub const UPGRADE_IN_PLACE_UNSUPPORTED: &str = "upgrade_in_place_unsupported";
pub const UPGRADE_EXECUTABLE_MISMATCH: &str = "upgrade_executable_mismatch";
pub const UPGRADE_SIGNATURE_MISMATCH: &str = "upgrade_signature_mismatch";
pub const UPGRADE_TARGET_INCOMPATIBLE: &str = "upgrade_target_incompatible";
/// The daemon refused the attempt before changing anything. `detail.reason` names the blocker.
pub const UPGRADE_BUSY: &str = "upgrade_busy";
/// The attempt failed. Detail reports the `stage`, `attempt_id`, `announced` and `restarted`.
pub const UPGRADE_FAILED: &str = "upgrade_failed";
/// A control request body is malformed.
pub const INVALID_CONTROL_BODY: &str = "invalid_control_body";
/// The commit has no usable approval on this connection. For a well-formed
/// commit, `detail.attempt_id` is the submitted id, never a different grant's id.
pub const UPGRADE_NOT_PREPARED: &str = "upgrade_not_prepared";
