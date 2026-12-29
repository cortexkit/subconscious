use serde::{ser::Error as _, Deserialize, Serialize, Serializer};
use subc_config::{Layer, RecordedValue};
pub use subc_protocol::config::left_out_codes;

use super::ConfigControlResponse;

/// Values of [`ConfigSettingNote::code`]. A note about a piece of a settings
/// file that isn't used has one of [`left_out_codes`] instead. More can
/// follow; a reader that doesn't know one shows the note's sentence.
pub mod setting_note_codes {
    /// The setting is new, and the built-in value applies.
    pub const NEW: &str = "new";
    /// The new version has another built-in value. The one from before applies.
    pub const KEPT: &str = "kept";
    /// The new version doesn't accept the value from before.
    pub const REPLACED: &str = "replaced";
    /// The setting is gone. A settings file still has a line for it.
    pub const REMOVED: &str = "removed";
    /// Not used before a person approves it.
    pub const WAITING: &str = "waiting";
    /// More pieces of a settings file aren't used than there are notes.
    pub const MORE: &str = "more";
}

/// The [`ConfigSettingNote::source`] of a value that a new version keeps.
pub const EARLIER_VERSION: &str = "earlier_version";

/// What a person should know about one of a module's settings: what the
/// module's update means for it on a computer with settings approval on, or
/// why a piece of a settings file isn't used.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigSettingNote {
    /// JSON pointer of the setting. Empty for all settings of the module.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// The workspace whose file the note describes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub code: String,
    /// The settings file that the note is about. Absent in notes after an
    /// update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<Layer>,
    /// The omitted setting holds a limit that doesn't count on this computer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warning: bool,
    /// Where the value in force comes from, when no layer says it:
    /// [`EARLIER_VERSION`]. The `sources` map of `config.show` has `default`
    /// there, the closest layer that every reader knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The version that brought the change. Absent when the release list
    /// names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The built-in value of the new version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested: Option<serde_json::Value>,
    /// The value from before, with secrets redacted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<RecordedValue>,
    /// A finished sentence for a person.
    pub message: String,
}

impl ConfigSettingNote {
    pub fn new(
        path: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            project_id: None,
            workspace_id: None,
            code: code.into(),
            layer: None,
            warning: false,
            source: None,
            version: None,
            suggested: None,
            previous: None,
            message: message.into(),
        }
    }
}

/// The whole `config.show` reply. The notes stay outside the enum's `Show`
/// variant, because a new member there would stop published readers from
/// compiling.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct ConfigShowReply {
    /// A [`ConfigControlResponse::Show`].
    #[serde(flatten)]
    pub show: Box<ConfigControlResponse>,
    /// What the module's last update means for its settings, and what of its
    /// settings files isn't used. Absent when empty.
    #[serde(default)]
    pub notes: Vec<ConfigSettingNote>,
}

impl Serialize for ConfigShowReply {
    /// Through a value. The enum has a variant with this type, so a derived
    /// `flatten` would need a serializer type that contains itself.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut body = serde_json::to_value(&self.show).map_err(S::Error::custom)?;
        if !self.notes.is_empty() {
            body["notes"] = serde_json::to_value(&self.notes).map_err(S::Error::custom)?;
        }
        body.serialize(serializer)
    }
}

impl ConfigShowReply {
    pub fn new(show: ConfigControlResponse, notes: Vec<ConfigSettingNote>) -> Self {
        Self {
            show: Box::new(show),
            notes,
        }
    }
}
