//! Read-side control bodies for `updates.status` and `updates.watch`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{upgrade_check::required_option, UpgradeCheckReport};

/// A subscriber fell behind; resubscribe to get a new complete snapshot.
pub const UPDATES_WATCH_LAGGED: &str = "updates_watch_lagged";

/// Read the daemon's current update status, optionally requesting a fresh check.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct UpdatesStatusRequest {
    op: UpdatesStatusOp,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refresh: bool,
}

impl UpdatesStatusRequest {
    pub const OP: &'static str = crate::ops::UPDATES_STATUS;

    pub fn new(refresh: bool) -> Self {
        Self {
            op: UpdatesStatusOp::Status,
            refresh,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum UpdatesStatusOp {
    #[serde(rename = "updates.status")]
    Status,
}

/// The snapshot shared by both reads. It never includes a caller's refresh outcome.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdatesStatus {
    /// Null until the daemon finishes its first check.
    #[serde(deserialize_with = "required_option")]
    pub report: Option<UpgradeCheckReport>,
    /// True before the first check ends and while any later check runs.
    pub refreshing: bool,
    /// The report's own `apply`: the newest run of `ck upgrade`, an
    /// [`UpdateRun`](crate::UpdateRun). Null when there is none.
    #[serde(deserialize_with = "required_option")]
    pub apply: Option<Value>,
    /// The report's own `app_placement`: the last result of putting a new
    /// version of the app in place. Null when there is none.
    #[serde(deserialize_with = "required_option")]
    pub app_placement: Option<Value>,
    /// Reserved; the daemon currently sends null.
    #[serde(deserialize_with = "required_option")]
    pub undo: Option<Value>,
}

impl UpdatesStatus {
    pub fn new(report: Option<UpgradeCheckReport>, refreshing: bool) -> Self {
        Self {
            app_placement: report
                .as_ref()
                .and_then(UpgradeCheckReport::app_placement_value)
                .cloned(),
            apply: report
                .as_ref()
                .and_then(UpgradeCheckReport::apply_value)
                .cloned(),
            report,
            refreshing,
            undo: None,
        }
    }
}

/// Reply to `updates.status`, with a refresh outcome only if requested.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdatesStatusReply {
    #[serde(flatten)]
    pub status: UpdatesStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<UpdatesRefresh>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum UpdatesRefresh {
    /// The scheduled first check has not started yet and will satisfy the request.
    Pending,
    /// This request started a check.
    Started,
    /// A check was already running.
    Running,
    /// The previous check ended too recently to start another.
    Throttled,
}

/// Subscribe to the current update status and its changes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct UpdatesWatchRequest {
    op: UpdatesWatchOp,
}

impl UpdatesWatchRequest {
    pub const OP: &'static str = crate::ops::UPDATES_WATCH;

    pub fn new() -> Self {
        Self {
            op: UpdatesWatchOp::Watch,
        }
    }
}

impl Default for UpdatesWatchRequest {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum UpdatesWatchOp {
    #[serde(rename = "updates.watch")]
    Watch,
}

/// The opening and subsequent channel-0 STREAM_DATA snapshots for `updates.watch`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum UpdatesWatchEvent {
    Status { status: UpdatesStatus },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requests_use_the_control_op_names() {
        let read = json!({"op": "updates.status"});
        let refresh = json!({"op": "updates.status", "refresh": true});
        let watch = json!({"op": "updates.watch"});
        assert_eq!(read["op"], UpdatesStatusRequest::OP);
        assert_eq!(watch["op"], UpdatesWatchRequest::OP);
        for (wire, request) in [
            (read, UpdatesStatusRequest::new(false)),
            (refresh, UpdatesStatusRequest::new(true)),
        ] {
            assert_eq!(serde_json::to_value(&request).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<UpdatesStatusRequest>(wire).unwrap(),
                request
            );
        }
        assert_eq!(
            serde_json::to_value(UpdatesWatchRequest::new()).unwrap(),
            watch
        );
        assert!(serde_json::from_value::<UpdatesStatusRequest>(watch.clone()).is_err());
        assert_eq!(
            serde_json::from_value::<UpdatesWatchRequest>(watch).unwrap(),
            UpdatesWatchRequest::new()
        );
    }

    #[test]
    fn status_reply_adds_refresh_only_for_its_caller() {
        let status = UpdatesStatus::new(None, true);
        let snapshot = json!({
            "report": null, "refreshing": true, "apply": null, "app_placement": null, "undo": null
        });
        for (refresh, name) in [
            (None, None),
            (Some(UpdatesRefresh::Pending), Some("pending")),
            (Some(UpdatesRefresh::Started), Some("started")),
            (Some(UpdatesRefresh::Running), Some("running")),
            (Some(UpdatesRefresh::Throttled), Some("throttled")),
        ] {
            let reply = UpdatesStatusReply {
                status: status.clone(),
                refresh,
            };
            let mut expected = snapshot.clone();
            if let Some(name) = name {
                expected["refresh"] = json!(name);
            }
            assert_eq!(serde_json::to_value(&reply).unwrap(), expected);
            assert_eq!(
                serde_json::from_value::<UpdatesStatusReply>(expected).unwrap(),
                reply
            );
        }
        let event = UpdatesWatchEvent::Status { status };
        let expected = json!({"kind": "status", "status": snapshot});
        assert_eq!(serde_json::to_value(&event).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<UpdatesWatchEvent>(expected).unwrap(),
            event
        );
        assert_eq!(UPDATES_WATCH_LAGGED, "updates_watch_lagged");
    }
}
