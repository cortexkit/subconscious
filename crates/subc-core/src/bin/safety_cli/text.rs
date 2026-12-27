use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

use ck_ui::setup::{SafetyChoice, SafetyHighlight, SafetyStatus};
use serde_json::Value;
use subc_config::{safety_line_forbidden, RecordedValue};
use subc_control::config::ConfigSafetyLevelText;
use subc_core::setup::Component;
use subc_daemon::config_gate::settings_file_problem;

use super::{CkError, ConfigPlanView, Levels, SafetyLevel};

pub(super) fn label(level: SafetyLevel) -> &'static str {
    match level {
        SafetyLevel::Open => "Open",
        SafetyLevel::Balanced => "Balanced",
        SafetyLevel::Careful => "Careful",
        SafetyLevel::Locked => "Locked",
        _ => level.as_str(),
    }
}

/// A sentence for a person: only what a terminal would interpret is escaped, so
/// quotes, a Windows path and "…" stay as they are.
pub(in super::super) fn plain(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_control() || safety_line_forbidden(ch) {
            escaped(&mut out, ch.encode_utf8(&mut [0; 4]));
        } else {
            out.push(ch);
        }
    }
    out
}

/// JSON escaping also needs to neutralize controls that a terminal would
/// interpret even though JSON permits them, including bidirectional-text overrides.
fn escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ch if ch.is_control() || safety_line_forbidden(ch) => {
                for unit in ch.encode_utf16(&mut [0; 2]) {
                    let _ = write!(out, "\\u{unit:04X}");
                }
            }
            ch => out.push(ch),
        }
    }
}

pub(super) fn inline(text: &str) -> String {
    let mut out = String::new();
    escaped(&mut out, text);
    out
}

fn quoted(out: &mut String, text: &str) {
    out.push('"');
    escaped(out, text);
    out.push('"');
}

fn write_value(out: &mut String, value: &Value) {
    match value {
        Value::String(text) => quoted(out, text),
        Value::Array(values) => {
            out.push('[');
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_value(out, value);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (index, (key, value)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                quoted(out, key);
                out.push(':');
                write_value(out, value);
            }
            out.push('}');
        }
        primitive => {
            let _ = write!(out, "{primitive}");
        }
    }
}

fn value_text(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value);
    out
}

pub(super) type Cards = BTreeMap<SafetyLevel, ConfigSafetyLevelText>;

pub(super) fn chooser_status(status: &Levels) -> SafetyStatus {
    let index = |level| {
        SafetyLevel::ALL
            .iter()
            .position(|candidate| *candidate == level)
    };
    match status.matches.and_then(index) {
        Some(index) => SafetyStatus::Current(index),
        None => SafetyStatus::Custom {
            nearest: status.nearest.and_then(index),
        },
    }
}

pub(super) fn choices(status: &Levels, texts: &Cards) -> [SafetyChoice; 4] {
    SafetyLevel::ALL.map(|level| {
        let mut highlights = Vec::new();
        let mut details = Vec::new();
        let mut changed_settings = 0;
        let card = texts.get(&level);
        let headline = card.map_or(&[][..], |card| card.headline.as_slice());
        for row in &status.entries {
            let Some(target) = row.levels.get(level) else {
                continue;
            };
            let name = inline(&row.display_name);
            let line = inline(&target.line);
            let priority = headline
                .iter()
                .position(|key| key.module_id == row.module_id && key.path == row.path)
                .unwrap_or(headline.len());
            let highlight = target.line.strip_suffix('.').unwrap_or(&target.line);
            highlights.push((priority, row, highlight));
            let unchanged = if row.matched_levels.contains(&level) {
                " (unchanged)"
            } else {
                changed_settings += 1;
                ""
            };
            details.push(format!(
                "{name} {}: {} → {}{unchanged} — {line}",
                inline(&row.path),
                value_text(&row.current),
                value_text(&target.value)
            ));
        }
        highlights.sort_by_key(|(priority, _, _)| *priority);
        let mut seen = BTreeSet::new();
        highlights.retain(|(_, row, line)| seen.insert((row.module_id.as_str(), *line)));
        SafetyChoice {
            label: label(level).into(),
            sentence: card.map_or_else(String::new, |card| inline(&card.sentence)),
            recommended: level == SafetyLevel::Balanced,
            changed_settings,
            highlights: highlights
                .into_iter()
                .map(|(_, row, line)| {
                    let name =
                        Component::module_display_name(&row.module_id).unwrap_or(&row.display_name);
                    SafetyHighlight {
                        module_id: row.module_id.clone(),
                        heading: inline(name),
                        line: inline(line),
                    }
                })
                .collect(),
            details,
        }
    })
}

pub(super) fn nutshell(texts: &Cards, level: SafetyLevel, print: &dyn Fn(&str)) {
    if let Some(card) = texts.get(&level) {
        print(&format!("{} in a nutshell", label(level)));
        for line in &card.nutshell {
            print(&format!("  {}", inline(line)));
        }
    }
}

/// The level's own sentences for the setup stream's closing note.
pub(super) fn nutshell_lines(texts: &Cards, level: SafetyLevel) -> Vec<String> {
    texts.get(&level).map_or_else(Vec::new, |card| {
        card.nutshell.iter().map(|line| inline(line)).collect()
    })
}

pub(super) fn status(status: &Levels, print: &dyn Fn(&str)) {
    if let Some(level) = status.matches {
        print(&format!("Safety level: {}", label(level)));
    } else if let Some(nearest) = status.nearest {
        print(&format!(
            "Safety level: Custom (nearest: {})",
            label(nearest)
        ));
    } else {
        print("Safety level: Custom");
    }
    print(if status.stamped {
        "Settings protection: on"
    } else {
        "Settings protection: off"
    });
    let mut refused_files = BTreeSet::new();
    let mut taking_over = BTreeSet::new();
    for entry in &status.entries {
        let name = inline(&entry.display_name);
        let path = inline(&entry.path);
        if status
            .differs
            .iter()
            .any(|key| key.module_id == entry.module_id && key.path == entry.path)
        {
            if let Some(target) = status.nearest.and_then(|level| entry.levels.get(level)) {
                print(&format!(
                    "  {name} {path}: {} (level value: {})",
                    value_text(&entry.current),
                    value_text(&target.value)
                ));
            }
        }
        if let Some(error) = &entry.file_error {
            // Each setting of the module carries the error of its one file.
            if refused_files.insert(&entry.module_id) {
                let problem = settings_file_problem(&entry.module_id, error);
                print(&format!("  {}", plain(&problem)));
            }
        }
        // The service knows this for a module, not for each of its settings.
        if entry.delivery_pending && taking_over.insert(&entry.module_id) {
            print(&format!(
                "  {name} doesn't use the newest approved settings yet. That normally takes a few seconds."
            ));
        }
    }
}

pub(super) fn plans(plans: &[ConfigPlanView], print: &dyn Fn(&str)) {
    let recorded = |value: &RecordedValue| match value {
        RecordedValue::Value { value } => value_text(value),
        _ => "(redacted)".into(),
    };
    for view in plans {
        for field in &view.plan.changeset.fields {
            if super::writes_unchanged_value(view, field) {
                continue;
            }
            let text = view
                .field_texts
                .iter()
                .find(|text| text.module_id == field.module_id && text.path == field.path);
            let line = match text {
                Some(text) => format!(
                    "  {}, {}: {} → {}",
                    inline(&text.module_name),
                    inline(&text.title),
                    inline(&text.from),
                    inline(&text.to)
                ),
                None => format!(
                    "  {} {}: {} → {}",
                    inline(&field.module_id),
                    inline(&field.path),
                    recorded(&field.old),
                    recorded(&field.new)
                ),
            };
            print(&line);
        }
    }
}

pub(super) fn error(error: &CkError, print: &dyn Fn(&str)) {
    print(&inline(&error.to_string()));
}
