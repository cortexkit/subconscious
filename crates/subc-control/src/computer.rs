//! Portable snapshots returned by `computer.read` and `computer.watch`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ChildResourceUsage, CpuLastHour, StoppedReason, SupervisorDrain};

pub const SCHEMA: &str = "ck.computer/v1";
pub const MAX_BYTES: usize = 128 * 1024;
pub const MAX_NOTES_BYTES: usize = 256 * 1024;
pub const WATCH_LAGGED: &str = "computer_watch_lagged";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComputerSnapshot {
    pub schema: String,
    pub read_at_ms: u64,
    pub cortexkit: CortexKit,
    pub parts: Vec<ComputerPart>,
    /// The public projection of the updates status. Result and report members
    /// can grow separately from the computer snapshot.
    pub updates: Value,
    pub update_from_here: UpdateFromHere,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CortexKit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub system: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ChildResourceUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_last_hour: Option<CpuLastHour>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComputerPart {
    pub module_id: String,
    pub name: String,
    pub state: String,
    pub enabled: bool,
    pub live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comes_with: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<StoppedReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_for_previous: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepting_drain: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<SupervisorDrain>,
    pub health: String,
    pub health_line: String,
    #[serde(default)]
    pub causes: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ChildResourceUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_last_hour: Option<CpuLastHour>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateFromHere {
    pub possible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence: Option<String>,
    /// Added by a service that can retain an approval for this update plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<AcceptedUpdate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedUpdate {
    pub plan_digest: String,
    pub good_until_ms: u64,
    pub issued_at_ms: String,
    pub by: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename = "computer.read")]
pub struct ComputerReadReply {
    #[serde(flatten)]
    pub snapshot: ComputerSnapshot,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ComputerWatchEvent {
    Status { status: ComputerSnapshot },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename = "computer.notes")]
pub struct ComputerNotesRequest {
    pub part: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename = "computer.notes")]
pub struct ComputerNotesReply {
    pub part: String,
    pub from: Option<String>,
    pub to: String,
    /// The update row's changelog, including its optional `earlier_missing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<Value>,
    /// The row that carries the shared changelog, when this row has a reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog_in: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn computer_read_accepts_future_words_and_members() {
        let body = json!({
            "op":"computer.read", "schema":SCHEMA, "read_at_ms":7, "future":{},
            "cortexkit":{"version":"1.0.0","system":"linux-arm64","started_at_ms":4,"future":[]},
            "parts":[{"module_id":"example","name":"Example","state":"reconnecting","enabled":true,
                "live":false,"health":"warming","health_line":"Starting…","future":null}],
            "updates":{"apply":{"progress":{"phase":"verifying_new","done":1,"of":2}}},
            "update_from_here":{"possible":false,"code":"waiting_for_peer","sentence":"Wait here."}
        });
        let answer: ComputerReadReply = serde_json::from_value(body).unwrap();
        assert_eq!(answer.snapshot.parts[0].state, "reconnecting");
        assert_eq!(answer.snapshot.parts[0].health, "warming");
        assert_eq!(
            answer.snapshot.update_from_here.code.as_deref(),
            Some("waiting_for_peer")
        );
        let progress: crate::UpdateProgress =
            serde_json::from_value(answer.snapshot.updates["apply"]["progress"].clone()).unwrap();
        assert_eq!(progress.phase, "verifying_new");
    }
}
