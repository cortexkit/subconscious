//! Placing a new version of the desktop app that waits until the app is
//! closed: the answer of `ck app place-waiting --json`, and the last result
//! that the upgrade check report carries.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{UpgradeCheckApp, UpgradeCheckReport, UpgradeCheckStagedApp};

/// The only schema accepted by [`AppPlaceReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum AppPlaceSchema {
    #[serde(rename = "ck.app.place/v1")]
    V1,
}

open_string_enum! {
    /// What one `ck app place-waiting` did.
    #[non_exhaustive]
    AppPlaceState {
        /// No version waits.
        Nothing => "nothing",
        /// Only with `--wait`: a process of its own now waits for the app to
        /// close. The app may quit.
        Started => "started",
        /// The waiting version is installed.
        Placed => "placed",
        /// The version still waits. The reason is `app_running`,
        /// `app_state_unknown`, `busy` or `placing`.
        Waiting => "waiting",
        /// Nothing changed. The reason is `download_changed`, `withdrawn`,
        /// `not_managed`, `place_failed` or `app_needs_newer_system`. After the
        /// first two and the last, the waiting version is gone.
        Failed => "failed",
    }
}

open_string_enum! {
    /// Why a version still waits or was not installed.
    #[non_exhaustive]
    AppPlaceReason {
        /// The app or one of its helper programs runs.
        AppRunning => "app_running",
        /// Nobody can tell whether the app runs.
        AppStateUnknown => "app_state_unknown",
        /// Another `ck` works on the installation.
        Busy => "busy",
        /// Another `ck` is placing the version right now.
        Placing => "placing",
        /// The kept download no longer matches the signed release list.
        DownloadChanged => "download_changed",
        /// The current release list no longer admits the version.
        Withdrawn => "withdrawn",
        /// Setup did not install the app that is there.
        NotManaged => "not_managed",
        /// The version could not be put in place.
        PlaceFailed => "place_failed",
        /// The version can't run on this computer, because its system is too
        /// old.
        AppNeedsNewerSystem => "app_needs_newer_system",
    }
}

/// The one line that `ck app place-waiting --json` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AppPlaceReport {
    pub schema: AppPlaceSchema,
    pub state: AppPlaceState,
    /// The version that waited or waits; null when there is none.
    #[serde(deserialize_with = "crate::upgrade_check::required_option")]
    pub version: Option<String>,
    /// Whether this command opened the app.
    pub reopened: bool,
    #[serde(deserialize_with = "crate::upgrade_check::required_option")]
    pub reason: Option<AppPlaceReason>,
    /// The outcome in one or two sentences for the person.
    pub sentence: String,
    /// Fields from a newer writer.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl AppPlaceReport {
    pub fn new(
        state: AppPlaceState,
        version: Option<String>,
        reopened: bool,
        reason: Option<AppPlaceReason>,
        sentence: impl Into<String>,
    ) -> Self {
        Self {
            schema: AppPlaceSchema::V1,
            state,
            version,
            reopened,
            reason,
            sentence: sentence.into(),
            extra: BTreeMap::new(),
        }
    }
}

open_string_enum! {
    /// How the last attempt to place a version ended.
    #[non_exhaustive]
    AppPlacementState {
        Waiting => "waiting",
        Placed => "placed",
        Failed => "failed",
    }
}

/// Why the last attempt failed. `code` is an [`AppPlaceReason`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AppPlacementError {
    pub code: AppPlaceReason,
    pub message: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl AppPlacementError {
    pub fn new(code: AppPlaceReason, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            extra: BTreeMap::new(),
        }
    }
}

/// The last result of keeping or placing a new version of the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AppPlacement {
    pub version: String,
    /// The checksum of the version's archive.
    pub sha256: String,
    pub state: AppPlacementState,
    /// Why the version waits: `app_running`, `app_state_unknown`, `busy` or
    /// `placing`. Null when nothing is in the way, and in every other state.
    #[serde(default)]
    pub reason: Option<AppPlaceReason>,
    pub at_ms: u64,
    #[serde(deserialize_with = "crate::upgrade_check::required_option")]
    pub error: Option<AppPlacementError>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl AppPlacement {
    pub fn new(
        version: impl Into<String>,
        sha256: impl Into<String>,
        state: AppPlacementState,
        reason: Option<AppPlaceReason>,
        at_ms: u64,
        error: Option<AppPlacementError>,
    ) -> Self {
        Self {
            version: version.into(),
            sha256: sha256.into(),
            state,
            reason,
            at_ms,
            error,
            extra: BTreeMap::new(),
        }
    }
}

const APP_PLACEMENT: &str = "app_placement";

impl UpgradeCheckReport {
    /// The report's optional `app_placement` member, as it was written.
    pub fn app_placement_value(&self) -> Option<&Value> {
        self.extra
            .get(APP_PLACEMENT)
            .filter(|value| !value.is_null())
    }

    /// The last result of placing a new version of the app. `None` when there
    /// is none or when a newer writer changed its shape.
    pub fn app_placement(&self) -> Option<AppPlacement> {
        serde_json::from_value(self.app_placement_value()?.clone()).ok()
    }

    /// Set or remove the report's `app_placement` member.
    pub fn set_app_placement(&mut self, placement: Option<Value>) {
        match placement {
            Some(placement) => self.extra.insert(APP_PLACEMENT.into(), placement),
            None => self.extra.remove(APP_PLACEMENT),
        };
    }
}

impl UpgradeCheckApp {
    /// The installed version and the version that waits. The app has to be
    /// closed exactly while one waits.
    pub fn observed(installed: Option<String>, staged: Option<UpgradeCheckStagedApp>) -> Self {
        Self {
            installed,
            restart_needed: staged.is_some(),
            staged,
            extra: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_place_report_keeps_its_wire_order_and_future_values() {
        let report = AppPlaceReport::new(
            AppPlaceState::Placed,
            Some("0.2.0".into()),
            true,
            None,
            "Alfonso 0.2.0 is installed.",
        );
        let wire = r#"{"schema":"ck.app.place/v1","state":"placed","version":"0.2.0","reopened":true,"reason":null,"sentence":"Alfonso 0.2.0 is installed."}"#;
        assert_eq!(serde_json::to_string(&report).unwrap(), wire);
        assert_eq!(
            serde_json::from_str::<AppPlaceReport>(wire).unwrap(),
            report
        );

        let newer = json!({"schema": "ck.app.place/v1", "state": "paused", "version": null,
            "reopened": false, "reason": "on_battery", "sentence": "Later.", "retry_ms": 5});
        let parsed: AppPlaceReport = serde_json::from_value(newer.clone()).unwrap();
        assert_eq!(parsed.state, AppPlaceState::Unknown("paused".into()));
        assert_eq!(serde_json::to_value(parsed).unwrap(), newer);

        let mut other = newer;
        other["schema"] = json!("ck.app.place/v2");
        assert!(serde_json::from_value::<AppPlaceReport>(other).is_err());
    }

    #[test]
    fn a_placement_requires_its_nullable_error() {
        let placement = AppPlacement::new(
            "0.2.0",
            "ab",
            AppPlacementState::Failed,
            None,
            7,
            Some(AppPlacementError::new(
                AppPlaceReason::PlaceFailed,
                "no space",
            )),
        );
        let wire = json!({"version": "0.2.0", "sha256": "ab", "state": "failed", "reason": null, "at_ms": 7,
            "error": {"code": "place_failed", "message": "no space"}});
        assert_eq!(serde_json::to_value(&placement).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<AppPlacement>(wire.clone()).unwrap(),
            placement
        );
        let mut missing = wire;
        missing.as_object_mut().unwrap().remove("error");
        assert!(serde_json::from_value::<AppPlacement>(missing).is_err());
    }

    #[test]
    fn an_app_needs_a_restart_exactly_while_a_version_waits() {
        assert!(!UpgradeCheckApp::observed(Some("0.1.0".into()), None).restart_needed);
        let staged = UpgradeCheckStagedApp {
            version: "0.2.0".into(),
            sha256: "ab".into(),
            verified_at_ms: 1,
            extra: BTreeMap::new(),
        };
        assert!(UpgradeCheckApp::observed(Some("0.1.0".into()), Some(staged)).restart_needed);
    }
}
