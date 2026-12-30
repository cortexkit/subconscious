use serde::{Deserialize, Serialize};
use subc_protocol::session::DrainWaitingWork;

/// Accepting drain observation from `supervisor.list`; the times are relative to the read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct SupervisorDrain {
    pub started_ms_ago: u64,
    pub ends_in_ms: u64,
    /// None means no report was received; an empty list is itself a report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Vec<DrainWaitingWork>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<u64>,
}

impl SupervisorDrain {
    pub fn new(started_ms_ago: u64, ends_in_ms: u64) -> Self {
        Self {
            started_ms_ago,
            ends_in_ms,
            waiting: None,
            more: None,
        }
    }

    pub fn with_report(mut self, waiting: Vec<DrainWaitingWork>, more: Option<u64>) -> Self {
        self.waiting = Some(waiting);
        self.more = more;
        self
    }
}

/// End an accepting drain early, without starting another restart.
/// Kept outside the exhaustive client-control enum for compatibility.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SupervisorDrainNowRequest {
    op: DrainNowOp,
    pub module_id: String,
}

impl SupervisorDrainNowRequest {
    pub const OP: &'static str = crate::ops::SUPERVISOR_DRAIN_NOW;

    pub fn new(module_id: impl Into<String>) -> Self {
        Self {
            op: DrainNowOp::DrainNow,
            module_id: module_id.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct SupervisorDrainNowReply {
    op: DrainNowOp,
    pub module_id: String,
    /// True only when this request ended the accepting phase.
    pub ended: bool,
}

impl SupervisorDrainNowReply {
    pub fn new(module_id: impl Into<String>, ended: bool) -> Self {
        Self {
            op: DrainNowOp::DrainNow,
            module_id: module_id.into(),
            ended,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum DrainNowOp {
    #[serde(rename = "supervisor.drain_now")]
    DrainNow,
}

#[cfg(test)]
mod tests {
    use crate::ClientControlResponse;
    use serde_json::Value;

    #[test]
    fn supervisor_list_decodes_the_recorded_drain_and_omits_it_on_old_rows() {
        let sample = include_str!("../../../vectors/drain-wait-v1/supervisor-list.json");
        let ClientControlResponse::SupervisorList { modules, .. } =
            serde_json::from_str(sample).unwrap()
        else {
            panic!("expected a supervisor.list response");
        };
        let row = &modules[0];
        assert_eq!(row.accepting_drain, Some(true));
        let drain = row.drain.as_ref().unwrap();
        assert_eq!(drain.ends_in_ms, 180_000);
        assert_eq!(drain.waiting.as_ref().unwrap()[0].since_ms, 542_000);

        let mut legacy: Value = serde_json::from_str(sample).unwrap();
        legacy["modules"][0]
            .as_object_mut()
            .unwrap()
            .remove("drain");
        let response = serde_json::from_value::<ClientControlResponse>(legacy).unwrap();
        let round_trip = serde_json::to_value(response).unwrap();
        let legacy = &round_trip["modules"][0];
        assert!(legacy.get("drain").is_none());
        assert_eq!(legacy["accepting_drain"], true);
    }
}
