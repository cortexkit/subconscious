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
/// The daemon doesn't admit the candidate of a `release: true` request without a
/// question. Trying again doesn't help. `detail.reason` is one of
/// [`release_refusals`].
pub const UPGRADE_RELEASE_REFUSED: &str = "upgrade_release_refused";

/// Listed in `server.describe.capabilities` while the daemon takes
/// `daemon.prepare_upgrade` with `release: true`. It isn't listed while the
/// daemon would refuse every such request.
pub const RELEASE_UPGRADE_CAPABILITY: &str = "release-upgrade/v1";

/// The values of `detail.reason` with [`UPGRADE_RELEASE_REFUSED`].
pub mod release_refusals {
    /// No signed release list names this file as the service program for this
    /// kind of computer.
    pub const NOT_LISTED: &str = "not_listed";
    /// The release isn't newer than the running service.
    pub const NOT_NEWER: &str = "not_newer";
    /// CortexKit withdrew this release.
    pub const WITHDRAWN: &str = "withdrawn";
    /// Every release list here is older than one the daemon has already seen,
    /// or there is none.
    pub const NO_CURRENT_LIST: &str = "no_current_list";
    /// Too many releases replaced this service without a question lately.
    pub const TOO_MANY: &str = "too_many";
    /// An earlier upgrade found another file at the last check before the
    /// switch. Only a cold start of the daemon ends this.
    pub const LAST_CHECK_FAILED: &str = "last_check_failed";
}
