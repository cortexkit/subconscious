use std::fmt::Write;

use ck_ui::setup::SafetyChoice;
use serde_json::Value;
use subc_config::{safety_line_forbidden, RecordedValue};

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

pub(super) fn choices(status: &Levels) -> [SafetyChoice; 4] {
    SafetyLevel::ALL.map(|level| {
        let mut highlights = Vec::new();
        let mut details = Vec::new();
        let mut module = None;
        let mut count = 0;
        let more = |lines: &mut Vec<String>, count: usize| {
            if count > 3 {
                lines.push(format!("  + {} more", count - 3));
            }
        };
        for row in &status.entries {
            let Some(target) = row.levels.get(level) else {
                continue;
            };
            let name = inline(&row.display_name);
            if module != Some(&row.module_id) {
                more(&mut highlights, count);
                highlights.push(name.clone());
                module = Some(&row.module_id);
                count = 0;
            }
            let line = inline(&target.line);
            if count < 3 {
                highlights.push(format!("  {line}"));
            }
            count += 1;
            let unchanged = if row.matched_levels.contains(&level) {
                " (unchanged)"
            } else {
                ""
            };
            details.push(format!(
                "{name} {}: {} → {}{unchanged} — {line}",
                inline(&row.path),
                value_text(&row.current),
                value_text(&target.value)
            ));
        }
        more(&mut highlights, count);
        SafetyChoice {
            label: label(level).into(),
            highlights,
            details,
        }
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
        "Settings approvals: sealed on this computer"
    } else {
        "Settings approvals: not sealed on this computer"
    });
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
            let where_ = error
                .path
                .as_ref()
                .map_or_else(String::new, |path| format!(" in {}", inline(path)));
            print(&format!(
                "  {name} {path}: {}{where_}: {}",
                inline(&error.code),
                inline(&error.message)
            ));
        }
        if entry.delivery_pending {
            print(&format!(
                "  {name} {path}: {} is approved, but the module still runs the previous value",
                value_text(&entry.current)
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
            print(&format!(
                "  {} {}: {} → {}",
                inline(&field.module_id),
                inline(&field.path),
                recorded(&field.old),
                recorded(&field.new)
            ));
        }
    }
}

pub(super) fn refusals(plans: &[ConfigPlanView], print: &dyn Fn(&str)) {
    for refusal in plans.iter().flat_map(|plan| &plan.refusals) {
        print(&format!(
            "  {} {}: {}: {}",
            inline(&refusal.module_id),
            inline(&refusal.path),
            inline(&refusal.code),
            inline(&refusal.message)
        ));
    }
}

pub(super) fn error(error: &CkError, print: &dyn Fn(&str)) {
    print(&inline(&error.to_string()));
}
