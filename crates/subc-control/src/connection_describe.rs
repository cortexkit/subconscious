//! Facts about the caller's current connection, not a claim supplied by the client.
//!
//! Recognition is a snapshot: revalidation can change whether a later call or
//! route bind carries an operator app. This query grants nothing and never prompts.

use serde::{Deserialize, Serialize};
use subc_protocol::peer::OperatorApp;

/// Ask the daemon what it knows about this connection.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectionDescribeRequest {
    op: ConnectionDescribeOp,
}

impl ConnectionDescribeRequest {
    pub fn new() -> Self {
        Self {
            op: ConnectionDescribeOp::Describe,
        }
    }
}

impl Default for ConnectionDescribeRequest {
    fn default() -> Self {
        Self::new()
    }
}

/// The daemon's current view of the caller's connection.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectionDescribeReply {
    op: ConnectionDescribeOp,
    /// True for a Unix socket or Windows named pipe, false for loopback TCP.
    pub local: bool,
    /// The app currently recognised for this connection, omitted when none is.
    /// `route.bind` sends it only to targets that advertise `operator-app/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_app: Option<OperatorApp>,
    /// A development build that has not received an operator-app stamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev_build: Option<ConnectionDevBuild>,
    /// Why the caller's daemon-launched Linux app did not receive a stamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_app: Option<ConnectionLinuxApp>,
    /// Review operations available to the currently marked connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_review: Option<ConnectionOperatorReview>,
    /// The daemon has not finished checking the caller's identity. Ask again later.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub check_incomplete: bool,
}

/// A snapshot of review support, not a grant of authority for later requests.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectionOperatorReview {
    pub watch: bool,
    pub answer: bool,
}

impl ConnectionOperatorReview {
    pub fn new(watch: bool, answer: bool) -> Self {
        Self { watch, answer }
    }
}

/// Diagnostic only. Modules receive the separate `operator_app` stamp on
/// eligible route binds, not this field.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ConnectionLinuxApp {
    Unstamped {
        reason: String,
    },
    #[serde(other)]
    Unknown,
}

/// Diagnostic only: neither variant establishes operator-app identity.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ConnectionDevBuild {
    Untrusted {
        cdhash: String,
    },
    Ineligible {
        reason: String,
    },
    Unavailable {
        reason: String,
    },
    #[serde(other)]
    Unknown,
}

impl ConnectionDescribeReply {
    pub fn new(local: bool, operator_app: Option<OperatorApp>) -> Self {
        Self {
            op: ConnectionDescribeOp::Describe,
            local,
            operator_app,
            dev_build: None,
            linux_app: None,
            operator_review: None,
            check_incomplete: false,
        }
    }
}

// A private, required tag prevents accepting a reply for a different operation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum ConnectionDescribeOp {
    #[serde(rename = "connection.describe")]
    Describe,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn connection_describe_bodies_require_the_op() {
        for op in [None, Some("app.open")] {
            let mut request = json!({});
            let mut reply = json!({"local": true});
            if let Some(op) = op {
                request["op"] = json!(op);
                reply["op"] = json!(op);
            }
            assert!(serde_json::from_value::<ConnectionDescribeRequest>(request).is_err());
            assert!(serde_json::from_value::<ConnectionDescribeReply>(reply).is_err());
        }
    }

    #[test]
    fn connection_describe_wire_shapes() {
        assert_eq!(
            serde_json::to_value(ConnectionDescribeRequest::new()).unwrap(),
            json!({"op": "connection.describe"})
        );
        assert_eq!(
            serde_json::to_value(ConnectionDescribeReply::new(false, None)).unwrap(),
            json!({"op": "connection.describe", "local": false})
        );
        let reply = ConnectionDescribeReply::new(true, Some(OperatorApp::new("fixture", 42)));
        let wire = json!({"op": "connection.describe", "local": true, "operator_app": {"app": "fixture", "pid": 42}});
        assert_eq!(serde_json::to_value(&reply).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<ConnectionDescribeReply>(wire).unwrap(),
            reply
        );
    }

    #[test]
    fn connection_describe_incomplete_check_is_optional() {
        let legacy: ConnectionDescribeReply =
            serde_json::from_value(json!({"op":"connection.describe", "local":true})).unwrap();
        assert!(!legacy.check_incomplete);
        let sample = json!({"op":"connection.describe", "local":true, "check_incomplete":true});
        let decoded: ConnectionDescribeReply = serde_json::from_value(sample.clone()).unwrap();
        assert!(decoded.check_incomplete);
        assert_eq!(decoded.operator_app, None);
        assert_eq!(decoded.dev_build, None);
        assert_eq!(serde_json::to_value(decoded).unwrap(), sample);
    }

    #[test]
    fn connection_describe_linux_app_is_optional_and_reasons_are_open() {
        let legacy = br#"{"op":"connection.describe","local":true,"operator_app":{"app":"fixture","pid":42}}"#;
        let reply: ConnectionDescribeReply = serde_json::from_slice(legacy).unwrap();
        assert_eq!(reply.linux_app, None);
        assert_eq!(serde_json::to_vec(&reply).unwrap(), legacy);

        let future = br#"{"op":"connection.describe","local":true,"linux_app":{"status":"unstamped","reason":"new_reason"}}"#;
        let reply: ConnectionDescribeReply = serde_json::from_slice(future).unwrap();
        assert_eq!(
            reply.linux_app,
            Some(ConnectionLinuxApp::Unstamped {
                reason: "new_reason".into()
            })
        );
        assert_eq!(serde_json::to_vec(&reply).unwrap(), future);
    }

    #[test]
    fn connection_describe_reports_dev_build_without_changing_stamp_shape() {
        let wire = json!({"op":"connection.describe", "local":true, "dev_build":{"status":"untrusted", "cdhash":"abc"}, "future_field":42});
        let reply: ConnectionDescribeReply = serde_json::from_value(wire).unwrap();
        assert_eq!(
            reply.dev_build,
            Some(ConnectionDevBuild::Untrusted {
                cdhash: "abc".into()
            })
        );
        assert_eq!(reply.operator_app, None);
        assert_eq!(
            serde_json::to_value(reply).unwrap(),
            json!({"op":"connection.describe", "local":true, "dev_build":{"status":"untrusted", "cdhash":"abc"}})
        );
        let ineligible = ConnectionDevBuild::Ineligible {
            reason: "Hardened runtime is required.".into(),
        };
        assert_eq!(
            serde_json::to_value(ineligible).unwrap(),
            json!({"status":"ineligible", "reason":"Hardened runtime is required."})
        );
        let unavailable = ConnectionDevBuild::Unavailable {
            reason: "The keychain could not be read.".into(),
        };
        assert_eq!(
            serde_json::to_value(unavailable).unwrap(),
            json!({"status":"unavailable", "reason":"The keychain could not be read."})
        );
    }
}
