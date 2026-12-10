use super::ConfigFileError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A safety preset, ordered from least to most restrictive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SafetyLevel {
    Open,
    Balanced,
    Careful,
    Locked,
}

impl SafetyLevel {
    pub const ALL: [Self; 4] = [Self::Open, Self::Balanced, Self::Careful, Self::Locked];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Balanced => "balanced",
            Self::Careful => "careful",
            Self::Locked => "locked",
        }
    }
}

/// What one preset writes to a marked setting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigSafetyLevelValue {
    pub value: Value,
    pub line: String,
    /// Advisory comparison with the entry's current user-scope value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<SafetyLevelDirection>,
}

impl ConfigSafetyLevelValue {
    pub fn new(value: Value, line: String) -> Self {
        Self {
            value,
            line,
            direction: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SafetyLevelDirection {
    Tightens,
    Loosens,
    Same,
    #[serde(other)]
    Unknown,
}

/// An omitted level leaves the setting to the user at that level.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigSafetyLevelValues {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<ConfigSafetyLevelValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balanced: Option<ConfigSafetyLevelValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub careful: Option<ConfigSafetyLevelValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<ConfigSafetyLevelValue>,
}

impl ConfigSafetyLevelValues {
    pub fn get(&self, level: SafetyLevel) -> Option<&ConfigSafetyLevelValue> {
        match level {
            SafetyLevel::Open => self.open.as_ref(),
            SafetyLevel::Balanced => self.balanced.as_ref(),
            SafetyLevel::Careful => self.careful.as_ref(),
            SafetyLevel::Locked => self.locked.as_ref(),
        }
    }
}

/// A marked user-scope setting and its matches, computed by the daemon.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigSafetyLevelEntry {
    pub module_id: String,
    pub display_name: String,
    /// JSON pointer into the module's settings.
    pub path: String,
    pub levels: ConfigSafetyLevelValues,
    /// The current user-scope value, or null when unset.
    pub current: Value,
    /// The levels whose values match `current`, in order from least to most restrictive.
    pub matched_levels: Vec<SafetyLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_error: Option<ConfigFileError>,
    /// The approved value is shown but the module still runs the previous one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivery_pending: bool,
}

impl ConfigSafetyLevelEntry {
    pub fn new(
        module_id: String,
        display_name: String,
        path: String,
        levels: ConfigSafetyLevelValues,
        current: Value,
        matched_levels: Vec<SafetyLevel>,
    ) -> Self {
        Self {
            module_id,
            display_name,
            path,
            levels,
            current,
            matched_levels,
            file_error: None,
            delivery_pending: false,
        }
    }
}

/// Identifies a marked setting in a safety level reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigSafetyLevelDifference {
    pub module_id: String,
    /// JSON pointer into the module's settings.
    pub path: String,
}

impl ConfigSafetyLevelDifference {
    pub fn new(module_id: String, path: String) -> Self {
        Self { module_id, path }
    }
}

/// Display copy and ordered highlights for one safety preset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigSafetyLevelText {
    pub sentence: String,
    pub nutshell: Vec<String>,
    pub headline: Vec<ConfigSafetyLevelDifference>,
}

impl ConfigSafetyLevelText {
    pub fn new(
        sentence: String,
        nutshell: Vec<String>,
        headline: Vec<ConfigSafetyLevelDifference>,
    ) -> Self {
        Self {
            sentence,
            nutshell,
            headline,
        }
    }
}
