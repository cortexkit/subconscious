//! Management bodies used by peers; these are not channel-zero operations.

use super::{
    decode_object, program_for, require, unique, PermissionSetupFeature,
    PermissionSetupInvalidParams, PermissionSetupPermission,
};
use serde::{de::Error as _, Deserialize, Deserializer, Serialize};
use std::{fmt, str::FromStr};

tag!(StatusMethod = "permission.status");

closed_object! {
    /// Management request body, sent on a route already bound to the target.
    pub struct PermissionStatusRequest {
        method: StatusMethod,
        pub params: PermissionStatusParams,
    }
}

impl PermissionStatusRequest {
    pub const METHOD: &'static str = "permission.status";

    pub fn new(rows: Vec<PermissionStatusPair>) -> Result<Self, PermissionSetupInvalidParams> {
        let params = PermissionStatusParams { rows };
        params.validate()?;
        Ok(Self {
            method: StatusMethod::Tag,
            params,
        })
    }
}

closed_object! {
    pub struct PermissionStatusParams {
        pub rows: Vec<PermissionStatusPair>,
    } => validate
}

impl PermissionStatusParams {
    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        validate_rows(&self.rows, |a, b| {
            a.feature == b.feature && a.permission == b.permission
        })
    }
}

closed_object! {
    pub struct PermissionStatusPair {
        pub feature: PermissionSetupFeature,
        pub permission: PermissionSetupPermission,
    } => validate
}

impl PermissionStatusPair {
    pub fn new(
        feature: PermissionSetupFeature,
        permission: PermissionSetupPermission,
    ) -> Result<Self, PermissionSetupInvalidParams> {
        let value = Self {
            feature,
            permission,
        };
        value.validate()?;
        Ok(value)
    }

    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        require(program_for(self.feature, self.permission).is_some())
    }
}

closed_object! {
    /// Management response body. There is no operation or method echo.
    pub struct PermissionStatusReply {
        pub result: PermissionStatusResult,
    }
}

impl PermissionStatusReply {
    pub fn new(rows: Vec<PermissionStatusRow>) -> Result<Self, PermissionSetupInvalidParams> {
        let result = PermissionStatusResult { rows };
        result.validate()?;
        Ok(Self { result })
    }
}

closed_object! {
    pub struct PermissionStatusResult {
        pub rows: Vec<PermissionStatusRow>,
    } => validate
}

impl PermissionStatusResult {
    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        validate_rows(&self.rows, |a, b| {
            a.feature == b.feature && a.permission == b.permission
        })
    }
}

closed_object! {
    pub struct PermissionStatusRow {
        pub feature: PermissionSetupFeature,
        pub permission: PermissionSetupPermission,
        pub state: PermissionStatusState,
        #[serde(default, deserialize_with = "present_bool", skip_serializing_if = "Option::is_none")]
        pub relaunch_required: Option<bool>,
    } => validate
}

impl PermissionStatusRow {
    pub fn new(
        pair: PermissionStatusPair,
        state: PermissionStatusState,
        relaunch_required: Option<bool>,
    ) -> Result<Self, PermissionSetupInvalidParams> {
        let value = Self {
            feature: pair.feature,
            permission: pair.permission,
            state,
            relaunch_required,
        };
        value.validate()?;
        Ok(value)
    }

    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        require(
            program_for(self.feature, self.permission).is_some()
                && (self.permission != PermissionSetupPermission::FullDiskAccess
                    || self.state == PermissionStatusState::Unknown),
        )
    }
}

vocabulary! {
    /// What macOS says about a permission of a program.
    ///
    /// - `Denied`: macOS says that the person refused it.
    /// - `NotRequested`: no permission seen. For accessibility and screen recording macOS
    ///   answers only yes or no, so the person can also have declined it, taken it away or
    ///   left it half done. Offer the way to System Settings, and don't count on macOS asking.
    /// - `Unknown`: the reading failed, wasn't made, or isn't certain to be about this program.
    pub enum PermissionStatusState {
        Granted => "granted",
        Denied => "denied",
        NotRequested => "not_requested",
        Unavailable => "unavailable",
        Unknown => "unknown",
    }
}

fn validate_rows<T>(
    rows: &[T],
    same: impl Fn(&T, &T) -> bool,
) -> Result<(), PermissionSetupInvalidParams> {
    require((1..=8).contains(&rows.len()) && unique(rows, same))
}

fn present_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(deserializer).map(Some)
}
