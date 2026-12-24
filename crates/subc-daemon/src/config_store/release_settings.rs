//! What the approved store remembers about settings that came with a release:
//! which values stay in force from before it, and what a person reads about
//! them.

use serde::{Deserialize, Serialize};
use subc_config::{setting_path, CarriedSettings, Digest, Layer, RecordedValue};

use super::{CommitKind, HistoryEntry, ModuleReleases, Snapshot, StoreBody};
use crate::config_gate::InputKey;

/// Belongs to the module's approved declaration and to no other one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReleaseSettings {
    /// The declaration as the approved snapshot records it.
    pub declaration: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default)]
    pub carried: CarriedSettings,
    /// Places of new settings in the normalized schema.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaced: Vec<ReplacedSetting>,
}

impl ReleaseSettings {
    pub fn new(declaration: Digest) -> Self {
        Self {
            declaration,
            version: None,
            carried: CarriedSettings::default(),
            added: Vec::new(),
            replaced: Vec::new(),
        }
    }
}

/// A value from before that the new version doesn't accept.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReplacedSetting {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// The value from before, with secrets redacted. JSON null when it had none.
    pub previous: RecordedValue,
}

/// A release started, and its settings weren't looked at yet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DueSettings {
    /// Names the release, for the history.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The version that the last update replaced came back.
    #[serde(default)]
    pub restored: bool,
}

impl ModuleReleases {
    fn forget_settings(&mut self) {
        self.settings = None;
        self.settings_before = None;
        self.settings_due = None;
    }
}

fn declaration<'a>(snapshot: &'a Snapshot, module: &str) -> Option<&'a RecordedValue> {
    snapshot.get(&serde_json::to_string(&InputKey::Declaration(module.into())).ok()?)
}

impl StoreBody {
    /// What the approved declaration of `module` keeps from before its release.
    pub(crate) fn release_settings(&self, module: &str) -> Option<&ReleaseSettings> {
        let settings = self.releases.modules.get(module)?.settings.as_ref()?;
        let RecordedValue::Value { value } = declaration(&self.approved, module)? else {
            return None;
        };
        let state =
            serde_json::from_value::<subc_config::InputState>(value.get("state")?.clone()).ok()?;
        (state
            == subc_config::InputState::Present {
                digest: settings.declaration.clone(),
            })
        .then_some(settings)
    }

    /// Follow a commit by a person. Called before `next` is stored.
    pub(super) fn note_approved_settings(&mut self, entry: &HistoryEntry, next: &Snapshot) {
        // Without settings approval a module takes its new built-in values,
        // so nothing from before stays in force.
        let forget_all =
            entry.kind == CommitKind::Unstamp || (entry.kind == CommitKind::Stamp && !self.stamped);
        let Self {
            approved, releases, ..
        } = self;
        for (module, releases) in &mut releases.modules {
            if forget_all || declaration(approved, module) != declaration(next, module) {
                // A person approved this declaration with the values the plan
                // showed.
                releases.forget_settings();
                continue;
            }
            let view = entry
                .delivery
                .as_ref()
                .and_then(|delivery| delivery.modules.get(module));
            if let (Some(settings), Some(view)) = (&mut releases.settings, view) {
                // The person has decided about a setting they set themselves.
                settings.carried.built_in.retain(|place, _| {
                    setting_path(place)
                        .is_none_or(|path| view.sources.get(&path) != Some(&Layer::User))
                });
            }
        }
    }
}
