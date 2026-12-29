//! What the approved store remembers about settings that came with a release:
//! which values stay in force from before it, and what a person reads about
//! them.

use serde::{Deserialize, Serialize};
use subc_config::{setting_path, CarriedSettings, Digest, IgnoredSetting, Layer, RecordedValue};
use subc_protocol::config::{ConfigLayer, ConfigView};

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
    /// Approved local values that counted before the schema stopped declaring them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) suspended_local: Vec<SuspendedLocal>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SuspendedLocal {
    pub file_path: String,
    pub file_digest: Digest,
    pub line: IgnoredSetting,
}

impl SuspendedLocal {
    /// The private approval marker never shares the digest used to represent
    /// redacted settings on the wire.
    pub(crate) fn tag(
        mut line: IgnoredSetting,
        value: &serde_json::Value,
    ) -> Option<IgnoredSetting> {
        let mut bytes = b"subc-store/suspended-local-setting/v1\0".to_vec();
        bytes.extend(subc_config::canonical_json(value).ok()?);
        line.value = Some(subc_config::raw_digest(&bytes));
        Some(line)
    }
}

impl ReleaseSettings {
    pub fn new(declaration: Digest) -> Self {
        Self {
            declaration,
            version: None,
            carried: CarriedSettings::default(),
            added: Vec::new(),
            replaced: Vec::new(),
            suspended_local: Vec::new(),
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

/// A line of a project's file that an update keeps unused stays so as long as an
/// approved file has it. When the last one was approved without the line,
/// writing it again is an ordinary change that a person sees.
fn forget_changed_project_lines<'a>(
    ignored: &mut Vec<IgnoredSetting>,
    views: Option<&std::collections::BTreeMap<String, ConfigView>>,
    mut projects: impl Iterator<Item = &'a str>,
) {
    if ignored.iter().all(|line| line.layer != Layer::Project)
        || !projects.all(|project| views.is_some_and(|views| views.contains_key(project)))
    {
        return;
    }
    let documents: Vec<_> = views
        .into_iter()
        .flat_map(|views| views.values())
        .flat_map(|view| &view.layers)
        .filter(|layer| layer.layer == ConfigLayer::Project)
        .filter_map(|layer| subc_config::parse_layer(layer.bytes.as_deref()?).ok())
        .collect();
    ignored.retain(|line| {
        line.layer != Layer::Project
            || documents
                .iter()
                .any(|document| line.applies_to(Layer::Project, document).is_some())
    });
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
            approved,
            releases,
            versions,
            ..
        } = self;
        for (module, releases) in &mut releases.modules {
            if forget_all || declaration(approved, module) != declaration(next, module) {
                // A person approved this declaration with the values the plan
                // showed.
                releases.forget_settings();
                continue;
            }
            if let (Some(settings), Some(delivery)) = (&mut releases.settings, &entry.delivery) {
                forget_changed_project_lines(
                    &mut settings.carried.ignored,
                    delivery.project_views.get(module),
                    versions
                        .iter()
                        .filter(|(tuple, _)| tuple.module == *module)
                        .filter_map(|(tuple, _)| tuple.project.as_deref()),
                );
                settings.suspended_local.retain(|marker| {
                    delivery
                        .modules
                        .get(module)
                        .into_iter()
                        .chain(
                            delivery
                                .project_views
                                .get(module)
                                .into_iter()
                                .flat_map(|views| views.values()),
                        )
                        .flat_map(|view| &view.layers)
                        .any(|file| {
                            let id = local_file_id(module, file);
                            file.digest.as_ref() == Some(&marker.file_digest)
                                && file.path.as_deref() == Some(&marker.file_path)
                                && file.layer.known_layer() == Some(marker.line.layer)
                                && id == marker.line.file.as_deref()
                        })
                });
                if settings
                    .carried
                    .ignored
                    .iter()
                    .any(|line| line.file.is_some())
                {
                    // A change to an unused line has now been reviewed. Don't
                    // ignore its old value if the person later sets it again.
                    let mut files: std::collections::BTreeMap<_, Vec<_>> =
                        std::collections::BTreeMap::new();
                    for file in delivery
                        .modules
                        .get(module)
                        .into_iter()
                        .chain(
                            delivery
                                .project_views
                                .get(module)
                                .into_iter()
                                .flat_map(|views| views.values()),
                        )
                        .flat_map(|view| &view.layers)
                    {
                        if let (Some(layer), Some(id)) =
                            (file.layer.known_layer(), local_file_id(module, file))
                        {
                            files.entry((layer, id)).or_default().push(
                                file.bytes
                                    .as_deref()
                                    .and_then(|bytes| subc_config::parse_layer(bytes).ok()),
                            );
                        }
                    }
                    settings.carried.ignored.retain(|line| {
                        line.file
                            .as_deref()
                            .and_then(|id| files.get(&(line.layer, id)))
                            .is_none_or(|documents| {
                                documents
                                    .iter()
                                    .flatten()
                                    .any(|document| line.applies_to(line.layer, document).is_some())
                            })
                    });
                }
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

pub(crate) fn local_file_id<'a>(
    module: &'a str,
    file: &'a subc_protocol::config::ConfigLayerSnapshot,
) -> Option<&'a str> {
    match file.layer {
        ConfigLayer::User => Some(module),
        ConfigLayer::Workspace => file.workspace_id.as_deref(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize, Serialize)]
    struct PreviousReleaseSettings {
        declaration: Digest,
        version: Option<String>,
        carried: CarriedSettings,
        #[serde(default)]
        added: Vec<String>,
        #[serde(default)]
        replaced: Vec<ReplacedSetting>,
    }

    #[test]
    fn older_service_can_read_and_rewrite_a_release_record_with_suspended_settings() {
        let mut settings = ReleaseSettings::new(subc_config::raw_digest(b"declaration"));
        let value = serde_json::json!(42);
        let ordinary = IgnoredSetting::exact(Layer::Workspace, "/future", &value)
            .unwrap()
            .in_file("W");
        let line = SuspendedLocal::tag(ordinary.clone(), &value).unwrap();
        assert_ne!(line.value, ordinary.value);
        settings.suspended_local.push(SuspendedLocal {
            file_path: "/workspace/.cortexkit/a.jsonc".into(),
            file_digest: subc_config::raw_digest(b"file"),
            line,
        });
        let old: PreviousReleaseSettings =
            serde_json::from_slice(&serde_json::to_vec(&settings).unwrap()).unwrap();
        assert_eq!(old.declaration, settings.declaration);
        let rewritten: ReleaseSettings =
            serde_json::from_slice(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(rewritten.declaration, settings.declaration);
        assert!(rewritten.suspended_local.is_empty());
        assert!(rewritten.carried.ignored.is_empty());
    }
}
