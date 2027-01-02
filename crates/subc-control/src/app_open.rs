//! Wire shapes for `app.open`, which asks the daemon to start a known operator
//! app from its installed location. They are standalone bodies, kept out of
//! the exhaustive control enums so adding them changes no existing match.
//!
//! The daemon answers with an [`AppOpenReply`] or an error frame carrying one
//! of the codes below. It checks, in order: whether the platform uses
//! `app.open` at all ([`APP_OPEN_NOT_USED`]), whether it is switched on
//! ([`APP_OPEN_DISABLED`]), whether the app is known ([`APP_UNKNOWN`]),
//! whether the app is already running (an `already_running` or `after_exit` reply), whether a
//! new version is being put in place ([`APP_UPDATING`]), whether the app is
//! installed ([`APP_NOT_INSTALLED`]), and whether the installed binary passes
//! verification ([`APP_VERIFICATION_FAILED`]). On Linux it then looks for a
//! screen of this account ([`APP_NO_DESKTOP`]) and watches the app's first
//! second ([`APP_ENDED_AT_START`]).

use serde::{Deserialize, Serialize};

use crate::{AppShow, AppShowDisposition};

/// Refusal code on a platform that never launches apps through the daemon.
pub const APP_OPEN_NOT_USED: &str = "app_open_not_used";
/// Refusal code when the platform supports `app.open` but this daemon build
/// has it switched off.
pub const APP_OPEN_DISABLED: &str = "app_open_disabled";
/// Refusal code for an app id the daemon does not know.
pub const APP_UNKNOWN: &str = "app_unknown";
/// Refusal code while a new version of the app is being put in place. No
/// process was started; the same call works a moment later.
pub const APP_UPDATING: &str = "app_updating";
/// Refusal code for a known app that is not installed where the daemon looks.
pub const APP_NOT_INSTALLED: &str = "app_not_installed";
/// Refusal code for an installed binary that failed the daemon's checks. No
/// process was started.
pub const APP_VERIFICATION_FAILED: &str = "app_verification_failed";

/// Refusal code on Linux while this account has no desktop open on the computer.
/// No process was started.
pub const APP_NO_DESKTOP: &str = "app_no_desktop";
/// Refusal code on Linux for an app that ended with an error within a second
/// after its start.
pub const APP_ENDED_AT_START: &str = "app_ended_at_start";

/// Wire status for an open deferred until the running copy exits. It uses
/// `AppOpenStatus::Unknown` so matches on the public enum stay exhaustive.
pub const APP_OPEN_AFTER_EXIT: &str = "after_exit";

/// Every `app.open` refusal code, in the order the daemon checks them.
pub const APP_OPEN_ERROR_CODES: [&str; 8] = [
    APP_OPEN_NOT_USED,
    APP_OPEN_DISABLED,
    APP_UNKNOWN,
    APP_UPDATING,
    APP_NOT_INSTALLED,
    APP_VERIFICATION_FAILED,
    APP_NO_DESKTOP,
    APP_ENDED_AT_START,
];

/// Ask the daemon to start the operator app named `app`.
///
/// Starting the app grants nothing by itself.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppOpenRequest {
    op: AppOpenOp,
    /// The app's identifier in the daemon's compiled app table.
    pub app: String,
    /// Ask to open the app again after this process exits, if this process is
    /// the running copy that the daemon launched.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub after_exit: bool,
    /// Ask the installed Alfonso to display a page, without acting on it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::app_show::deserialize_present_show"
    )]
    pub show: Option<AppShow>,
}

impl AppOpenRequest {
    pub fn new(app: impl Into<String>) -> Self {
        Self {
            op: AppOpenOp::Open,
            app: app.into(),
            after_exit: false,
            show: None,
        }
    }

    /// Ask the daemon to wait for this running copy to exit before opening it again.
    pub fn with_after_exit(mut self) -> Self {
        self.after_exit = true;
        self
    }

    pub fn with_show(mut self, show: AppShow) -> Self {
        self.show = Some(show);
        self
    }
}

open_string_enum! {
    /// What an `app.open` call did.
    AppOpenStatus {
        /// The daemon started a new process.
        Launched => "launched",
        /// A process the daemon started earlier is still running. The daemon
        /// started nothing and did not bring the app to the foreground.
        AlreadyRunning => "already_running",
    }
}

/// A successful `app.open` reply.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppOpenReply {
    op: AppOpenOp,
    pub status: AppOpenStatus,
    /// The process id of the started or still-running app.
    pub pid: u32,
    /// Present only on daemons that handled a request with `show`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show: Option<AppShowDisposition>,
}

impl AppOpenReply {
    /// The daemon started a new process with this pid.
    pub fn launched(pid: u32) -> Self {
        Self {
            op: AppOpenOp::Open,
            status: AppOpenStatus::Launched,
            pid,
            show: None,
        }
    }

    /// The process the daemon started earlier, with this pid, is still running.
    pub fn already_running(pid: u32) -> Self {
        Self {
            op: AppOpenOp::Open,
            status: AppOpenStatus::AlreadyRunning,
            pid,
            show: None,
        }
    }

    /// The daemon will wait for this pid to exit before trying to open the app.
    /// The status uses `Unknown` to keep existing exhaustive matches valid.
    pub fn after_exit(pid: u32) -> Self {
        Self {
            op: AppOpenOp::Open,
            status: AppOpenStatus::Unknown(APP_OPEN_AFTER_EXIT.into()),
            pid,
            show: None,
        }
    }

    /// Whether this reply acknowledges a deferred open. Check this rather than
    /// a dedicated status variant, which would break existing exhaustive matches.
    pub fn opens_after_exit(&self) -> bool {
        matches!(&self.status, AppOpenStatus::Unknown(status) if status == APP_OPEN_AFTER_EXIT)
    }
}

// A required, single-valued field both emits the op and refuses a missing or
// different op when decoding, without exposing a caller-editable tag.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum AppOpenOp {
    #[serde(rename = "app.open")]
    Open,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_open_bodies_require_the_op() {
        assert!(serde_json::from_value::<AppOpenRequest>(serde_json::json!({"app": "a"})).is_err());
        assert!(serde_json::from_value::<AppOpenRequest>(
            serde_json::json!({"op": "route.open", "app": "a"})
        )
        .is_err());
        assert!(serde_json::from_value::<AppOpenReply>(
            serde_json::json!({"status": "launched", "pid": 1})
        )
        .is_err());
    }

    #[test]
    fn app_open_request_omits_after_exit_unless_requested() {
        let legacy = r#"{"op":"app.open","app":"a"}"#;
        let current = r#"{"op":"app.open","app":"a","after_exit":true}"#;
        let decoded: AppOpenRequest = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded, AppOpenRequest::new("a"));
        assert!(!decoded.after_exit);
        assert_eq!(
            serde_json::to_string(&AppOpenRequest::new("a")).unwrap(),
            legacy
        );
        let decoded: AppOpenRequest = serde_json::from_str(current).unwrap();
        assert!(decoded.after_exit);
        assert_eq!(decoded, AppOpenRequest::new("a").with_after_exit());
        assert_eq!(serde_json::to_string(&decoded).unwrap(), current);
    }

    #[test]
    fn app_open_after_exit_reply_round_trips() {
        let wire = r#"{"op":"app.open","status":"after_exit","pid":7}"#;
        let reply: AppOpenReply = serde_json::from_str(wire).unwrap();
        assert!(reply.opens_after_exit());
        assert_eq!(reply, AppOpenReply::after_exit(7));
        assert_eq!(serde_json::to_string(&reply).unwrap(), wire);
        assert!(!AppOpenReply::already_running(7).opens_after_exit());
    }

    #[test]
    fn an_app_open_status_from_a_newer_daemon_round_trips_as_unknown() {
        let wire = r#"{"op":"app.open","status":"focused","pid":7}"#;
        let reply: AppOpenReply = serde_json::from_str(wire).unwrap();
        assert_eq!(reply.status, AppOpenStatus::Unknown("focused".to_string()));
        assert_eq!(serde_json::to_string(&reply).unwrap(), wire);
    }
}
