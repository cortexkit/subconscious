//! What people and modules read about the pieces of a project's settings file
//! that this computer doesn't use. See [`subc_config::ProjectFit`] for which
//! pieces those are.

use serde_json::Value;
use subc_config::{Layer, Misfit, MisfitKind, ProjectFit, RefusalRule};
use subc_control::config::{setting_note_codes, ConfigSettingNote};
use subc_protocol::config::{left_out_codes as codes, ConfigLayer, ConfigLeftOut, ConfigView};

/// `config.show` names every piece that the check itself names.
pub(super) const MOST_SHOWN: usize = subc_config::MOST_NAMED_MISFITS;

/// `config.status` answers for all projects at once, so each names fewer.
pub(super) const MOST_IN_STATUS: usize = 64;

/// Names in a sentence come from a file that anybody may have written.
const LONGEST_NAME: usize = 120;

/// The rows of a view.
pub(super) fn record(view: &mut ConfigView, fit: &ProjectFit) {
    view.left_out = fit.left_out.iter().map(row).collect();
    view.more_left_out = (fit.unnamed != 0).then_some(fit.unnamed);
}

/// Give a module the project's file without the pieces that aren't used. It
/// may build its settings from the files instead of from `effective`.
pub(super) fn replace_file(view: &mut ConfigView, document: &Value) {
    if view.left_out.is_empty() && view.more_left_out.is_none() {
        return;
    }
    let bytes = serde_json::to_vec(document).expect("settings are JSON");
    for layer in &mut view.layers {
        if layer.layer == ConfigLayer::Project {
            layer.digest = Some(subc_config::raw_digest(&bytes));
            layer.bytes = Some(bytes.clone());
        }
    }
}

/// The rows of `view` as notes, at most `most` of them and one that counts the
/// rest.
pub(super) fn notes(view: &ConfigView, project: &str, most: usize) -> Vec<ConfigSettingNote> {
    let mut notes: Vec<_> = view
        .left_out
        .iter()
        .take(most)
        .map(|row| {
            let mut note = ConfigSettingNote::new(&row.path, &row.code, &row.message);
            note.warning = row.warning;
            note
        })
        .collect();
    let more = view.more_left_out.unwrap_or(0) + (view.left_out.len() - notes.len()) as u64;
    if more != 0 {
        let mut note = ConfigSettingNote::new(
            "",
            setting_note_codes::MORE,
            match more {
                1 => "One more line of the project's file isn't used.".to_owned(),
                more => format!("{more} more lines of the project's file aren't used."),
            },
        );
        note.warning = view.left_out.iter().skip(most).any(|row| row.warning);
        notes.push(note);
    }
    for note in &mut notes {
        note.project_id = Some(project.into());
        note.layer = Some(Layer::Project);
    }
    notes
}

fn row(part: &Misfit) -> ConfigLeftOut {
    let code = match part.kind {
        MisfitKind::Unknown => codes::UNKNOWN,
        MisfitKind::NotAllowed => codes::NOT_ALLOWED,
        MisfitKind::Waiting => codes::WAITING,
        _ => codes::INVALID,
    };
    let mut row = ConfigLeftOut::new(&part.path, ConfigLayer::Project, code, message(part));
    row.warning = part.limit;
    row
}

fn message(part: &Misfit) -> String {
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
    if part.limit {
        message.push_str(
            " Careful: the project expects a limit here that doesn't count on this computer.",
        );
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
