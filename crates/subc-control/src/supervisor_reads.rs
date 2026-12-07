use serde::{Deserialize, Serialize};

open_string_enum! {
    /// Unknown roles can be displayed as ordinary children.
    #[non_exhaustive]
    SupervisorProcessRole {
        Root => "root",
        Child => "child",
        AgentCommand => "agent_command",
    }
}

/// One live identity. A reused PID has a different start time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupervisorProcess {
    pub pid: u32,
    pub parent_pid: u32,
    pub name: String,
    pub role: SupervisorProcessRole,
    pub start_time_ms: u64,
    /// Own CPU time since the process started, not a rate or a group total.
    pub cpu_ms: u64,
    /// Native per-process memory, labeled by the response's [`crate::ChildMemoryKind`].
    pub memory_bytes: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorLogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupervisorLogOptions {
    /// An absent filter includes raw lines that have no level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levels: Option<Vec<SupervisorLogLevel>>,
    /// Case-insensitive substring, at most 200 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Number of newest matches, between 1 and 1000; default 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

open_string_enum! {
    #[non_exhaustive]
    SupervisorLogSource {
        Log => "log",
        Stderr => "stderr",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupervisorLogLine {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<SupervisorLogLevel>,
    pub source: SupervisorLogSource,
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupervisorLogPage {
    pub lines: Vec<SupervisorLogLine>,
    /// An opaque cursor to fetch older lines; absent when there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
}

open_string_enum! {
    /// Readers should skip unknown event kinds.
    #[non_exhaustive]
    SupervisorLogEvent {
        Snapshot => "snapshot",
        Line => "line",
    }
}

/// A channel-0 STREAM_DATA frame on the subscription's correlation ID.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct SupervisorLogPush {
    op: LogSubscribeOp,
    pub module_id: String,
    pub event: SupervisorLogEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<SupervisorLogLine>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<SupervisorLogLine>,
}

impl SupervisorLogPush {
    pub fn snapshot(module_id: String, page: SupervisorLogPage) -> Self {
        Self {
            op: LogSubscribeOp::Subscribe,
            module_id,
            event: SupervisorLogEvent::Snapshot,
            lines: Some(page.lines),
            before: page.before,
            line: None,
        }
    }

    pub fn line(module_id: String, line: SupervisorLogLine) -> Self {
        Self {
            op: LogSubscribeOp::Subscribe,
            module_id,
            event: SupervisorLogEvent::Line,
            lines: None,
            before: None,
            line: Some(line),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum LogSubscribeOp {
    #[serde(rename = "supervisor.logs_subscribe")]
    Subscribe,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_reads_keep_roles_and_events_open() {
        let role: SupervisorProcessRole = serde_json::from_str(r#""future_role""#).unwrap();
        assert_eq!(role, SupervisorProcessRole::Unknown("future_role".into()));
        let event: SupervisorLogPush = serde_json::from_value(serde_json::json!({
            "op": "supervisor.logs_subscribe",
            "module_id": "example",
            "event": "future_event",
            "future_data": 42
        }))
        .unwrap();
        assert_eq!(
            event.event,
            SupervisorLogEvent::Unknown("future_event".into())
        );
        assert!(event.line.is_none());
    }
}
