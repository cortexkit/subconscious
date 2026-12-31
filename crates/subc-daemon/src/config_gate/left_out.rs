//! What people and modules read about the pieces of a settings file
//! that this computer doesn't use. See [`subc_config::ProjectFit`] for which
//! pieces those are.

use serde_json::Value;
use subc_config::{Layer, Misfit, MisfitKind, ProjectFit, RefusalRule};
use subc_control::config::{setting_note_codes, ConfigSettingNote};
use subc_protocol::config::{
    left_out_codes as codes, ConfigLayer, ConfigLeftOut, ConfigView, LeftOutValue,
};

/// `config.show` names every piece that the check itself names.
pub(super) const MOST_SHOWN: usize = subc_config::MOST_NAMED_MISFITS;

/// `config.status` answers for all projects at once, so each names fewer.
pub(super) const MOST_IN_STATUS: usize = 64;

/// Names in a sentence come from a file that anybody may have written.
const LONGEST_NAME: usize = 120;

/// A previously reviewed user view can be reused if it has every member
/// from the file, unless a module update has kept a particular line unused.
pub(super) fn may_omit_user(view: &ConfigView) -> bool {
    fn covers(effective: &Value, written: &Value) -> bool {
        match written {
            Value::Object(object) => object.iter().all(|(key, value)| {
                effective
                    .get(key)
                    .is_some_and(|effective| covers(effective, value))
            }),
            Value::Array(values) => values.iter().enumerate().all(|(index, value)| {
                effective
                    .get(index)
                    .is_some_and(|effective| covers(effective, value))
            }),
            _ => true,
        }
    }
    super::fleet::layers::user_layer(view)
        .and_then(|file| file.bytes.as_deref())
        .and_then(|bytes| super::capture::parse_layer(bytes).ok())
        .is_some_and(|document| !covers(&view.effective, &document))
}

pub(super) fn append_live_user_notes(
    captured: &super::capture::SettingsCapture,
    status: &mut subc_control::config::ConfigStatus,
) {
    for (module, capture) in &captured.configuration.modules {
        if module == super::daemon_settings::DAEMON_SETTINGS_MODULE {
            continue;
        }
        let schema = super::project_layers::ProjectLayerSchema::new(capture.schema.clone());
        let notes = schema.notes(module, &capture.view, MOST_IN_STATUS);
        if !notes.is_empty() {
            let existing = status.setting_notes.entry(module.clone()).or_default();
            for note in notes {
                if !existing.contains(&note) {
                    existing.push(note);
                }
            }
        }
    }
}

/// A longer value isn't an old name of an ordinary setting.
const LONGEST_VALUE: usize = 4096;

/// Tell the module itself what the person's file has in the lines that it
/// doesn't know. Only this file, because a project's line isn't the person's
/// choice; and only the module's own view, never what people or other programs read.
pub(super) fn add_user_values(view: &mut ConfigView) {
    let Some(document) = super::fleet::layers::user_layer(view)
        .and_then(|file| file.bytes.as_deref())
        .and_then(|bytes| super::capture::parse_layer(bytes).ok())
    else {
        return;
    };
    for row in &mut view.left_out {
        if row.layer == ConfigLayer::User && row.code == codes::UNKNOWN {
            row.value = document
                .pointer(&row.path)
                .filter(|value| value.to_string().len() <= LONGEST_VALUE)
                .cloned()
                .map(LeftOutValue);
        }
    }
}

/// The rows of a view.
pub(super) fn record(view: &mut ConfigView, layer: ConfigLayer, fit: &ProjectFit) {
    let remaining = MOST_SHOWN - view.left_out.len().min(MOST_SHOWN);
    let named = fit.left_out.len().min(remaining);
    view.left_out.extend(
        fit.left_out
            .iter()
            .take(named)
            .map(|part| row(layer.clone(), part)),
    );
    let more = fit.unnamed + (fit.left_out.len() - named) as u64;
    if more != 0 {
        *view.more_left_out.get_or_insert(0) += more;
    }
}

/// Give a module the project's file without the pieces that aren't used. It
/// may build its settings from the files instead of from `effective`.
pub(super) fn replace_file(view: &mut ConfigView, kind: &ConfigLayer, document: &Value) {
    let bytes = serde_json::to_vec(document).expect("settings are JSON");
    for layer in &mut view.layers {
        if &layer.layer == kind {
            layer.digest = Some(subc_config::raw_digest(&bytes));
            layer.bytes = Some(bytes.clone());
        }
    }
}

/// The rows of `view` as notes, at most `most` of them and one that counts the
/// rest.
pub(super) fn notes(
    fit: &ProjectFit,
    layer: Layer,
    project: Option<&str>,
    workspace: Option<&str>,
    most: usize,
) -> Vec<ConfigSettingNote> {
    let kind = match layer {
        Layer::User => ConfigLayer::User,
        Layer::Workspace => ConfigLayer::Workspace,
        Layer::Project => ConfigLayer::Project,
        _ => return Vec::new(),
    };
    let mut notes: Vec<_> = fit
        .left_out
        .iter()
        .take(most)
        .map(|part| {
            let row = row(kind.clone(), part);
            let mut note = ConfigSettingNote::new(&row.path, &row.code, &row.message);
            note.warning = row.warning;
            note
        })
        .collect();
    let more = fit.unnamed + (fit.left_out.len() - notes.len()) as u64;
    if more != 0 {
        let mut note = ConfigSettingNote::new(
            "",
            setting_note_codes::MORE,
            match more {
                1 => format!("One more line of {} isn't used.", file(layer)),
                more => format!("{more} more lines of {} aren't used.", file(layer)),
            },
        );
        note.warning = fit.left_out.iter().skip(most).any(|part| part.limit);
        notes.push(note);
    }
    for note in &mut notes {
        note.project_id = project
            .filter(|_| layer == Layer::Project)
            .map(str::to_owned);
        note.workspace_id = workspace
            .filter(|_| layer == Layer::Workspace)
            .map(str::to_owned);
        note.layer = Some(layer);
    }
    notes
}

fn file(layer: Layer) -> &'static str {
    match layer {
        Layer::User => "your settings file",
        Layer::Workspace => "the workspace's file",
        _ => "the project's file",
    }
}

fn row(layer: ConfigLayer, part: &Misfit) -> ConfigLeftOut {
    let code = match part.kind {
        MisfitKind::Unknown => codes::UNKNOWN,
        MisfitKind::NotAllowed => codes::NOT_ALLOWED,
        MisfitKind::Waiting => codes::WAITING,
        _ => codes::INVALID,
    };
    let message = message(&layer, part);
    let mut row = ConfigLeftOut::new(&part.path, layer, code, message);
    row.warning = part.limit;
    row
}

fn message(layer: &ConfigLayer, part: &Misfit) -> String {
    // Whatever made the whole piece unusable.
    let inside = (part.refusal.path != part.path).then(|| {
        name(&part.refusal.path).map_or("a part of it".to_owned(), |name| format!("“{name}”"))
    });
    let result = match (&inside, part.keeps_fleet) {
        (_, true) => "so the value for all computers stays",
        (Some(_), _) => "so all of this isn't used",
        (None, _) => "so it isn't used",
    };
    let mut message = match (part.kind, inside) {
        (MisfitKind::Unknown, inside) => {
            let subject = inside.unwrap_or_else(|| "this setting".into());
            format!("This version doesn't know {subject}, {result}. A newer version may know it.")
        }
        (MisfitKind::NotAllowed, inside) => {
            let subject = inside.unwrap_or_else(|| "this".into());
            format!("A project's file can't set {subject}, {result}.")
        }
        (MisfitKind::Waiting, _) => "The file was approved before this version knew the setting, so nobody has decided about this line. It isn't used until it's changed and approved in Alfonso.".into(),
        (_, inside) => {
            if let Some(RefusalRule::Required { .. }) = part.refusal.rule.as_deref() {
                let subject = inside.unwrap_or_else(|| "A part of it".into());
                format!("{subject} is missing, {result}.")
            } else {
                let subject =
                    inside.map_or_else(|| "The value".into(), |inside| format!("The value of {inside}"));
                let reason = part
                    .refusal
                    .rule
                    .as_deref()
                    .and_then(reason)
                    .map_or(String::new(), |reason| format!(" ({reason})"));
                format!("{subject} doesn't fit this version{reason}, {result}.")
            }
        }
    };
    if part.limit && *layer == ConfigLayer::Project {
        message.push_str(
            " Careful: the project expects a limit here that doesn't count on this computer.",
        );
    } else if part.limit {
        message.push_str(" Careful: this limit doesn't count on this computer.");
    }
    message
}

fn name(text: &str) -> Option<&str> {
    (text.chars().count() <= LONGEST_NAME && !text.chars().any(subc_config::safety_line_forbidden))
        .then_some(text)
}

/// What the schema asks for, in words.
fn reason(rule: &RefusalRule) -> Option<String> {
    Some(match rule {
        RefusalRule::Type { expected } => {
            let words: Vec<_> = expected
                .iter()
                .map(|kind| match kind.as_str() {
                    "string" => "text",
                    "integer" => "a whole number",
                    "number" => "a number",
                    "boolean" => "true or false",
                    "array" => "a list",
                    _ => "a group of settings",
                })
                .collect();
            format!("it has to be {}", words.join(" or "))
        }
        RefusalRule::Enum { values } => {
            let words = values
                .iter()
                .map(|value| match value {
                    Value::String(text) => name(text).map(|text| format!("“{text}”")),
                    value => Some(value.to_string()),
                })
                .collect::<Option<Vec<_>>>()
                .filter(|words| words.len() <= 8)?;
            format!("it can be {}", words.join(", "))
        }
        RefusalRule::Minimum {
            bound,
            exclusive: false,
        } => format!("at least {bound}"),
        RefusalRule::Maximum {
            bound,
            exclusive: false,
        } => format!("at most {bound}"),
        RefusalRule::MinLength { bound } => format!("at least {bound} characters"),
        RefusalRule::MaxLength { bound } => format!("at most {bound} characters"),
        RefusalRule::MinItems { bound } => format!("at least {bound} entries"),
        RefusalRule::MaxItems { bound } => format!("at most {bound} entries"),
        RefusalRule::Schedule { problem } => problem.clone(),
        RefusalRule::Expansion | RefusalRule::Reference => {
            "settings files can't refer to variables or other files".into()
        }
        _ => return None,
    })
}
