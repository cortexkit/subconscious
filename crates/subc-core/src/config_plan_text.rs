//! Words for a settings change, shared by `ck config plan` and Setup.

use serde_json::Value;
use subc_config::{ApplyKind, FieldChange, Layer, RecordedValue};
use subc_control::config::ConfigFieldText;

/// The setting as its page calls it, with both values and what follows from it.
pub(crate) fn said(words: &[ConfigFieldText], field: &FieldChange) -> String {
    let words = words.iter().find(|text| {
        text.module_id == field.module_id
            && text.path == field.path
            && text.project_id == field.project_id
    });
    let (title, change) = match words {
        Some(words) if field.old != field.new => {
            (&words.title, format!("{} → {}", words.from, words.to))
        }
        Some(words) => (&words.title, change(field)),
        // An older service says no words.
        None => (&field.path, change(field)),
    };
    let follows = match field.apply {
        ApplyKind::ModuleRestart => " (the part restarts for it)",
        ApplyKind::DaemonRestart => " (counts after the CortexKit service restarts)",
        ApplyKind::NextSupervision => " (counts after the part's next start)",
        ApplyKind::NewSessions => " (counts for new chats)",
        _ => "",
    };
    format!("{title}: {change}{follows}")
}

/// Whether a project's row only repeats the computer's: the project has no value
/// of its own there and takes the new one over.
pub(crate) fn only_takes_over(field: &FieldChange, all: &[FieldChange]) -> bool {
    let own = |layer| matches!(layer, Layer::Project | Layer::Workspace);
    field.project_id.is_some()
        && !own(field.old_source)
        && !own(field.new_source)
        && all.iter().any(|row| {
            row.project_id.is_none()
                && row.module_id == field.module_id
                && row.path == field.path
                && row.old == field.old
                && row.new == field.new
                && row.apply == field.apply
        })
}

/// The project's own settings file, if this plan approves it.
pub(crate) fn project_file(apply_plan: &Value, module: &str, project: &str) -> Option<String> {
    apply_plan["project_file_approvals"]
        .as_array()?
        .iter()
        .map(|file| &file["target"])
        .find(|target| target["module"] == module && target["project_id"] == project)
        .and_then(|target| {
            let root = std::path::PathBuf::from(target["root"].as_str()?);
            let relative = target["relative_path"].as_str()?;
            Some(relative.split('/').fold(root, |path, part| path.join(part)))
        })
        .map(|path| path.display().to_string())
}

/// A file can write down a value that already counts, such as a default, or stop
/// doing so. A hidden value is never compared: it could be another one.
fn change(field: &FieldChange) -> String {
    let (old, new) = (shown(&field.old), shown(&field.new));
    match (&field.old, &field.new) {
        (RecordedValue::Value { value: old }, RecordedValue::Value { value: new })
            if old == new =>
        {
            let (value, from) = (shown(&field.new), written_in(field.new_source));
            match (from, written_in(field.old_source)) {
                (None, _) => format!("stays {value}, and isn't written down any more"),
                (Some(_), None) => format!("stays {value}, and is written down now"),
                (Some(from), Some(_)) => format!("stays {value}, and comes from {from} now"),
            }
        }
        _ => format!("{old} becomes {new}"),
    }
}

/// `None` for a value that no file has.
fn written_in(layer: Layer) -> Option<&'static str> {
    match layer {
        Layer::Default => None,
        Layer::Fleet => Some("the settings shared by your computers"),
        Layer::User => Some("this computer's settings"),
        Layer::Workspace => Some("the workspace's settings"),
        Layer::Project => Some("the project's settings"),
        _ => Some("other settings"),
    }
}

fn shown(value: &RecordedValue) -> String {
    match value {
        RecordedValue::Value { value } if value.is_null() => "not set".into(),
        RecordedValue::Value { value } => value.to_string(),
        _ => "a value that isn't shown".into(),
    }
}
