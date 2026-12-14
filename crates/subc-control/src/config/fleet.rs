//! Fleet-wide settings on the settings client wire.
//!
//! `config.plan` with one edit on the `fleet` layer replies with an unsigned
//! fleet setting record instead of a plan view: the person's device signs it
//! and the app publishes it to the fleet. Nothing on this computer changes
//! until the signed record comes back through the fleet's key registry.
//! `config.fleet_status` reports what this computer did with each held record.

use serde::{Deserialize, Serialize};
pub use subc_protocol::fleet_settings::FleetRecordState;

/// The settings layer name that selects a fleet edit in `config.plan`.
pub const FLEET_LAYER: &str = "fleet";

/// The reply to `config.plan` for a fleet edit. It is sent with
/// `op: "config.plan"`; decode it with [`ConfigFleetPlan::from_reply`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigFleetPlan {
    /// The complete unsigned `fleet-setting/v1` record.
    pub record: serde_json::Value,
    /// The record's canonical (RFC 8785) bytes, unpadded base64url.
    pub record_b64url: String,
    /// The detached value: canonical `{"set": <value>}` or `{"clear": true}`,
    /// unpadded base64url. The record's `value_digest` is its SHA-256.
    pub payload_b64url: String,
    /// The fleet bucket key suffix for the subject: `setting.<subject_key>`.
    pub subject_key: String,
}

impl ConfigFleetPlan {
    pub fn new(
        record: serde_json::Value,
        record_b64url: String,
        payload_b64url: String,
        subject_key: String,
    ) -> Self {
        Self {
            record,
            record_b64url,
            payload_b64url,
            subject_key,
        }
    }

    /// Decode a `config.plan` reply body that carries a fleet record.
    pub fn from_reply(body: &[u8]) -> Result<Self, serde_json::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            op: PlanOp,
            record: serde_json::Value,
            record_b64url: String,
            payload_b64url: String,
            subject_key: String,
        }
        #[derive(Deserialize)]
        enum PlanOp {
            #[serde(rename = "config.plan")]
            Plan,
        }
        let Wire {
            op: PlanOp::Plan,
            record,
            record_b64url,
            payload_b64url,
            subject_key,
        } = serde_json::from_slice(body)?;
        Ok(Self::new(
            record,
            record_b64url,
            payload_b64url,
            subject_key,
        ))
    }
}

/// What this computer did with the newest setting record it holds for one subject.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigFleetSubject {
    pub module_id: String,
    /// The JSON pointer of the marked setting.
    pub pointer: String,
    pub subject_key: String,
    pub record_id: String,
    pub generation: u64,
    pub state: FleetRecordState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Pointers inside the subject that this computer's own settings set.
    /// Empty means the fleet value applies in full.
    pub overridden: Vec<String>,
    /// A newer record this computer holds for the subject but couldn't take
    /// yet: its value was refused here, or its module isn't installed or
    /// can't be read while the held value applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<ConfigFleetPending>,
}

/// A newer setting record waiting behind the one a subject holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigFleetPending {
    pub record_id: String,
    pub generation: u64,
    /// `refused` or `waiting`.
    pub state: FleetRecordState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ConfigFleetPending {
    pub fn new(
        record_id: String,
        generation: u64,
        state: FleetRecordState,
        reason: Option<String>,
    ) -> Self {
        Self {
            record_id,
            generation,
            state,
            reason,
        }
    }
}

impl ConfigFleetSubject {
    /// Name the newer record waiting behind the held one.
    pub fn with_pending(mut self, pending: Option<ConfigFleetPending>) -> Self {
        self.pending = pending;
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        module_id: String,
        pointer: String,
        subject_key: String,
        record_id: String,
        generation: u64,
        state: FleetRecordState,
        reason: Option<String>,
        overridden: Vec<String>,
    ) -> Self {
        Self {
            module_id,
            pointer,
            subject_key,
            record_id,
            generation,
            state,
            reason,
            overridden,
            pending: None,
        }
    }
}
