//! Wire shapes for `supervisor.stop_for_update`, which stops a module so its
//! program can be replaced and tells callers it is coming back. They are
//! standalone bodies, kept out of the exhaustive control enums so adding them
//! changes no existing match.
//!
//! The module stops as in a restart: running work gets the same time, and
//! `route.closing` and `route.closed` have the reason `restart`. It then stays
//! down until it is started. An older daemon stops it exactly as
//! `supervisor.set_enabled` with `enabled: false` does. In addition the daemon
//! holds an update window: until it ends, a refused `route.open` to the module
//! reports `expected_back: true` with `reason: "updating"` and `until_ms`.
//!
//! The window ends when the module is started or enabled again, or at its
//! deadline. At the deadline the module stays stopped and refusals report
//! `expected_back: false` again. The window lives only in the daemon's memory:
//! a daemon restart drops it.
//!
//! It is an op of its own rather than a field on `supervisor.set_enabled`: a
//! daemon that predates it refuses the unknown op, whereas an unknown field
//! would be dropped and the stop would carry no update window. Send it only to
//! a daemon that lists [`SupervisorStopForUpdateRequest::OP`] in
//! `server.describe` `subc_ops`.

use serde::{Deserialize, Serialize};

/// A `server.describe` capability, not a handshake capability.
pub const STOP_ENDS_HELPERS_CAPABILITY: &str = "stop-ends-helpers/v1";

/// The update window `supervisor.stop_for_update` holds when the request names
/// none: ten minutes.
pub const STOP_FOR_UPDATE_DEFAULT_WITHIN_MS: u64 = 10 * 60 * 1000;

/// The longest update window `supervisor.stop_for_update` accepts: thirty
/// minutes. A longer request is refused rather than shortened, so a caller
/// never believes in a window the daemon did not grant.
pub const STOP_FOR_UPDATE_MAX_WITHIN_MS: u64 = 30 * 60 * 1000;

/// Stop a module for an update. Answered with a
/// [`SupervisorStopForUpdateReply`]. A `within_ms` of 0 or above
/// [`STOP_FOR_UPDATE_MAX_WITHIN_MS`] is refused `invalid_params` before
/// anything is stopped.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupervisorStopForUpdateRequest {
    op: StopForUpdateOp,
    pub module_id: String,
    /// How long the update window lasts, in milliseconds. Absent:
    /// [`STOP_FOR_UPDATE_DEFAULT_WITHIN_MS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within_ms: Option<u64>,
    /// End the carried container and verify that it is empty before replying.
    /// Send only if the daemon advertises [`STOP_ENDS_HELPERS_CAPABILITY`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub end_helpers: bool,
}

impl SupervisorStopForUpdateRequest {
    pub const OP: &'static str = crate::ops::SUPERVISOR_STOP_FOR_UPDATE;

    /// A request for `module_id`; `within_ms` of `None` takes the daemon's
    /// default window.
    pub fn new(module_id: impl Into<String>, within_ms: Option<u64>) -> Self {
        Self {
            op: StopForUpdateOp::StopForUpdate,
            module_id: module_id.into(),
            within_ms,
            end_helpers: false,
        }
    }

    pub fn with_end_helpers(mut self, end_helpers: bool) -> Self {
        self.end_helpers = end_helpers;
        self
    }
}

/// The reply to a [`SupervisorStopForUpdateRequest`]. `applied` is false when
/// the module was already stopped; the update window is recorded either way.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupervisorStopForUpdateReply {
    op: StopForUpdateOp,
    pub module_id: String,
    pub applied: bool,
    /// The window's deadline in Unix milliseconds.
    pub until_ms: u64,
    /// Proof reported only when `end_helpers` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helpers: Option<StopForUpdateHelpers>,
}

impl SupervisorStopForUpdateReply {
    pub fn new(module_id: impl Into<String>, applied: bool, until_ms: u64) -> Self {
        Self {
            op: StopForUpdateOp::StopForUpdate,
            module_id: module_id.into(),
            applied,
            until_ms,
            helpers: None,
        }
    }

    pub fn with_helpers(mut self, helpers: Option<StopForUpdateHelpers>) -> Self {
        self.helpers = helpers;
        self
    }

    /// An older service can stop the leader without ending its helpers. Only a
    /// typed acknowledgement for the requested module proves they are gone.
    pub fn proves_helpers_ended(&self, module_id: &str) -> bool {
        self.module_id == module_id && self.helpers.is_some()
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopForUpdateHelpers {
    /// There was a carried container and it was proven empty.
    Ended,
    /// There was no carried container to end.
    None,
}

// A required, single-valued field both emits the op and refuses a missing or
// different op when decoding, without exposing a caller-editable tag.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum StopForUpdateOp {
    #[serde(rename = "supervisor.stop_for_update")]
    StopForUpdate,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bodies_carry_and_require_the_op() {
        assert_eq!(
            serde_json::to_string(&SupervisorStopForUpdateRequest::new("m", Some(5))).unwrap(),
            r#"{"op":"supervisor.stop_for_update","module_id":"m","within_ms":5}"#
        );
        assert_eq!(
            serde_json::to_string(&SupervisorStopForUpdateRequest::new("m", None)).unwrap(),
            r#"{"op":"supervisor.stop_for_update","module_id":"m"}"#
        );
        assert_eq!(
            serde_json::to_string(&SupervisorStopForUpdateReply::new("m", true, 9)).unwrap(),
            r#"{"op":"supervisor.stop_for_update","module_id":"m","applied":true,"until_ms":9}"#
        );
        for wire in [
            json!({"module_id": "m"}),
            json!({"op": "supervisor.set_enabled", "module_id": "m"}),
        ] {
            assert!(serde_json::from_value::<SupervisorStopForUpdateRequest>(wire).is_err());
        }
        assert!(serde_json::from_value::<SupervisorStopForUpdateReply>(
            json!({"module_id": "m", "applied": true, "until_ms": 9})
        )
        .is_err());
    }

    #[test]
    fn helper_proof_is_opt_in() {
        let request = SupervisorStopForUpdateRequest::new("m", None).with_end_helpers(true);
        let wire = json!({"op":"supervisor.stop_for_update","module_id":"m","end_helpers":true});
        assert_eq!(serde_json::to_value(&request).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<SupervisorStopForUpdateRequest>(wire).unwrap(),
            request
        );
        for (proof, word) in [
            (StopForUpdateHelpers::Ended, "ended"),
            (StopForUpdateHelpers::None, "none"),
        ] {
            let reply = SupervisorStopForUpdateReply::new("m", false, 9).with_helpers(Some(proof));
            let wire = json!({"op":"supervisor.stop_for_update","module_id":"m","applied":false,"until_ms":9,"helpers":word});
            assert_eq!(serde_json::to_value(&reply).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<SupervisorStopForUpdateReply>(wire).unwrap(),
                reply
            );
        }
    }
}
