//! What a person reads about the settings that came with a module's update.

use serde_json::Value;
use subc_config::{Layer, RecordedValue, Schema};
use subc_control::config::{setting_note_codes as codes, ConfigSettingNote, EARLIER_VERSION};
use subc_protocol::config::ConfigView;

use super::{document, wire_layer};
use crate::config_store::ReleaseSettings;

/// `declared` is the new version's own schema, and `schema` the same with what
/// it keeps from before.
pub(in crate::config_gate::runtime) fn setting_notes(
    settings: &ReleaseSettings,
    declared: &Schema,
    schema: &Schema,
    view: &ConfigView,
    project: Option<&str>,
) -> Vec<ConfigSettingNote> {
    let version = settings.version.as_deref();
    let subject = version.map_or_else(
        || "The last update".to_owned(),
        |version| format!("Version {version}"),
    );
    let places = schema.setting_places(&view.effective);
    let mut notes = Vec::new();
    let mut push = |path: &str, code: &str, message: String| -> usize {
        let mut note = ConfigSettingNote::new(path, code, message);
        note.version = version.map(str::to_owned);
        note.project_id = project.map(str::to_owned);
        notes.push(note);
        notes.len() - 1
    };
    let built_in = |path: &str| {
        view.sources
            .iter()
            .filter(|(source, _)| within(path, source))
            .any(|(_, layer)| *layer == Layer::Default)
            || !view
                .sources
                .keys()
                .any(|source| within(path, source) || within(source, path))
    };
    let mut kept = Vec::new();
    for (path, place) in &places {
        if settings.added.contains(place) {
            push(path, codes::NEW, format!("New in {}.", when(version)));
        }
        let Some(value) = settings.carried.built_in.get(place) else {
            continue;
        };
        if !built_in(path) {
            continue;
        }
        let suggested = declared
            .normalized()
            .pointer(place)
            .and_then(|node| node.get("default"))
            .cloned();
        let words = |value: &Option<Value>| value.as_ref().and_then(words);
        let message = match (words(&suggested), words(value)) {
            (Some(new), Some(old)) => format!("{subject} suggests {new} instead of {old}."),
            (Some(new), None) if value.is_none() => {
                format!("{subject} suggests {new}. This setting has no value now.")
            }
            _ if suggested.is_none() => {
                format!("{subject} has no value of its own for this. The one from before stays.")
            }
            _ => format!("{subject} suggests another value."),
        };
        kept.push((push(path, codes::KEPT, message), suggested));
    }
    for replaced in settings.replaced.iter().filter(|replaced| {
        replaced
            .project_id
            .as_deref()
            .is_none_or(|id| Some(id) == project)
    }) {
        let path = &replaced.path;
        // Another value set since then answers the note.
        if !built_in(path) {
            continue;
        }
        let had_none = no_value(&replaced.previous);
        let before = match &replaced.previous {
            RecordedValue::Value { value } => words(value),
            _ => None,
        }
        .unwrap_or_else(|| "the value from before".into());
        let message = match view.effective.pointer(path) {
            Some(now) if had_none => match words(now) {
                Some(now) => format!("{subject} needs a value for this, so {now} applies."),
                None => format!("{subject} needs a value for this, so its own applies."),
            },
            None => format!("{subject} doesn't accept {before} any more, so this is off until you set it again."),
            Some(now) => match words(now) {
                Some(now) => format!("{subject} doesn't accept {before} any more, so {now} applies."),
                None => format!("{subject} doesn't accept {before} any more, so its own value applies."),
            },
        };
        push(path, codes::REPLACED, message);
    }
    for file in &view.layers {
        let Some(layer) = wire_layer(&file.layer) else {
            continue;
        };
        let Ok(document) = document(file.bytes.as_deref()) else {
            continue;
        };
        for line in &settings.carried.ignored {
            if line.value.is_none() && line.applies_to(layer, &document).is_some() {
                push(
                    &line.path,
                    codes::REMOVED,
                    format!("{subject} no longer has this setting. The line in your settings file isn't used."),
                );
            }
        }
    }
    for (index, suggested) in kept {
        notes[index].source = Some(EARLIER_VERSION.into());
        notes[index].suggested = suggested;
    }
    for note in &mut notes {
        if note.code == codes::REPLACED {
            note.previous = settings
                .replaced
                .iter()
                .find(|replaced| replaced.path == note.path && !no_value(&replaced.previous))
                .map(|replaced| replaced.previous.clone());
        }
    }
    notes
}

/// Settings that are new and already have a line in the user's file on disk.
/// `approved` is the file as it was approved.
pub(in crate::config_gate::runtime) fn waiting_notes(
    settings: &ReleaseSettings,
    schema: &Schema,
    approved: &Value,
    disk: &Value,
) -> Vec<ConfigSettingNote> {
    schema
        .setting_places(disk)
        .into_iter()
        .filter(|(path, place)| {
            settings.added.contains(place)
                && disk.pointer(path).is_some()
                && disk.pointer(path) != approved.pointer(path)
        })
        .map(|(path, _)| {
            let version = settings.version.as_deref();
            let mut note = ConfigSettingNote::new(
                path,
                codes::WAITING,
                format!(
                    "Your settings file sets this, and the setting is new in {}. The line isn't used until you approve it in Alfonso.",
                    when(version)
                ),
            );
            note.version = version.map(str::to_owned);
            note
        })
        .collect()
}

/// The new version's settings as a whole wait for an approval.
pub(in crate::config_gate::runtime) fn all_waiting() -> ConfigSettingNote {
    ConfigSettingNote::new(
        "",
        codes::WAITING,
        "The new version has other settings, and they wait for an approval in Alfonso. Until then the module uses the settings approved last.",
    )
}

fn when(version: Option<&str>) -> String {
    version.map_or_else(
        || "the last update".into(),
        |version| format!("version {version}"),
    )
}

/// Whether the pointer `inner` is `outer` or lies in it.
pub(super) fn within(outer: &str, inner: &str) -> bool {
    inner
        .strip_prefix(outer)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn no_value(previous: &RecordedValue) -> bool {
    matches!(previous, RecordedValue::Value { value } if value.is_null())
}

/// A short value as a sentence can hold it.
fn words(value: &Value) -> Option<String> {
    match value {
        Value::Bool(true) => Some("on".into()),
        Value::Bool(false) => Some("off".into()),
        Value::Number(number) => Some(number.to_string()),
        Value::String(text)
            if !text.is_empty()
                && text.chars().count() <= 40
                && !text.chars().any(subc_config::safety_line_forbidden) =>
        {
            Some(format!("“{text}”"))
        }
        _ => None,
    }
}
