//! One question of the system about several changed settings.
//!
//! On a Linux server without a phone, the question in the terminal is the only
//! one that a person can answer, so it has to be able to hold more than one
//! change. The other systems show their questions in small windows and keep one
//! change per question.
//!
//! The list holds every change of the plan or there is no question: a person who
//! reads a shortened list would approve something they haven't seen.

use serde_json::{Map, Value};
use subc_config::{FieldChange, RecordedValue};

use super::{InputKey, PendingPlan};
use crate::{
    caller_identity::CallerIdentity,
    privileged_prompt::{gate_list_question, gate_prompt_text, setting_text_fits, Question},
};

/// Whether this computer's question can show a list.
pub(super) const SHOWS_A_LIST: bool = cfg!(target_os = "linux");
const MOST_CHANGES: usize = 10;
const SERVICE_FILE: &str = "subc.jsonc";

/// What a person can set in `subc.jsonc` and in a module's entry there. The other
/// members decide which program runs and which rights it has, and a member that is
/// new here may, too. Such a change needs the whole review.
const SERVICE_SETTINGS: [&str; 5] = [
    "activity",
    "drain_timeout_ms",
    "log",
    "port",
    "route_bind_relay_timeout_ms",
];
const ENTRY_SETTINGS: [&str; 7] = [
    "drain_timeout_ms",
    "enabled",
    "health",
    "log",
    "register_timeout_s",
    "restart",
    "route_bind_relay_timeout_ms",
];

impl PendingPlan {
    /// The question that names each change of this plan, one on each line.
    /// `None` if a change can't be shown, or if they don't all fit. The caller
    /// has checked that nothing but settings changes.
    pub(super) fn list_question(&self, caller: &CallerIdentity, details: bool) -> Option<Question> {
        let (owner, lines) = self.setting_lines(caller)?;
        if lines.is_empty() || lines.len() > MOST_CHANGES {
            return None;
        }
        let count = match lines.len() {
            1 => "this setting".into(),
            count => format!("these {count} settings"),
        };
        gate_list_question(
            &format!("Change {count} of {owner}:"),
            &lines,
            caller,
            details,
        )
    }

    /// Whose settings change, and one line for each of them.
    fn setting_lines(&self, caller: &CallerIdentity) -> Option<(&str, Vec<String>)> {
        let changes = &self.view.plan.changeset;
        if changes.policy_changes.is_empty() && changes.launch_manifests.is_empty() {
            let mut fields = changes
                .fields
                .iter()
                .filter(|field| !super::plan_texts::writes_unchanged_value(&self.view, field))
                .peekable();
            let module = fields.peek()?.module_id.as_str();
            let mut keys = self.changed.iter();
            let one_file = matches!(
                (keys.next(), keys.next()),
                (Some(InputKey::Layer { module: changed, .. }), None) if changed == module
            );
            if !one_file {
                return None;
            }
            let lines: Option<_> = fields
                .map(|field| {
                    if field.module_id != module
                        || field.project_id.is_some()
                        || !field.reasons.is_empty()
                    {
                        return None;
                    }
                    line(module, &field.path, &field_change(field)?, caller)
                })
                .collect();
            return Some((module, lines?));
        }
        Some((SERVICE_FILE, self.service_file_lines(caller)?))
    }

    fn service_file_lines(&self, caller: &CallerIdentity) -> Option<Vec<String>> {
        let changes = &self.view.plan.changeset;
        let [row] = changes.policy_changes.as_slice() else {
            return None;
        };
        // A changed entry of a module is in the plan a second time, beside the
        // whole file. A changed program file is there, too, and has its own key.
        let only_the_file = row["path"] == SERVICE_FILE
            && changes.fields.is_empty()
            && self
                .changed
                .iter()
                .all(|key| matches!(key, InputKey::Daemon | InputKey::Entry(_)))
            && changes.launch_manifests.values().all(|manifest| {
                manifest
                    .as_object()
                    .is_some_and(|manifest| !manifest.contains_key("program_changed_since_target"))
            });
        if !only_the_file {
            return None;
        }
        let document = |side: &str| match serde_json::from_value(row[side].clone()).ok()? {
            RecordedValue::Value {
                value: Value::Object(document),
            } => Some(document),
            _ => None,
        };
        let mut lines = Vec::new();
        differences(
            "",
            &document("old")?,
            &document("new")?,
            &mut |path, old, new| {
                if !is_a_setting(path) {
                    return None;
                }
                let (old, new) = shown_values(old, new)?;
                let change = format!("from {old} to {new}");
                lines.push(line(SERVICE_FILE, path, &change, caller)?);
                Some(())
            },
        )?;
        Some(lines)
    }
}

fn is_a_setting(path: &str) -> bool {
    let mut parts = path.split('/').skip(1);
    match parts.next() {
        Some("modules") => parts
            .nth(1)
            .is_some_and(|member| ENTRY_SETTINGS.contains(&member)),
        Some(member) => SERVICE_SETTINGS.contains(&member),
        None => false,
    }
}

/// Visit every value that differs. `None` as soon as `visit` refuses one, or
/// where a group of settings is replaced by a value or holds a hidden one.
fn differences(
    path: &str,
    old: &Map<String, Value>,
    new: &Map<String, Value>,
    visit: &mut impl FnMut(&str, Option<&Value>, Option<&Value>) -> Option<()>,
) -> Option<()> {
    if [old, new]
        .iter()
        .any(|group| group.contains_key("redacted"))
    {
        return None;
    }
    let names: std::collections::BTreeSet<_> = old.keys().chain(new.keys()).collect();
    for name in names {
        let (old, new) = (old.get(name), new.get(name));
        if old == new {
            continue;
        }
        let path = format!("{path}/{}", name.replace('~', "~0").replace('/', "~1"));
        let none = Map::new();
        match (old, new) {
            (Some(Value::Object(old)), Some(Value::Object(new))) => {
                differences(&path, old, new, visit)?
            }
            // A whole group that comes or goes. An empty one has no line of its
            // own, so it couldn't be shown.
            (Some(Value::Object(group)), None) if !group.is_empty() => {
                differences(&path, group, &none, visit)?
            }
            (None, Some(Value::Object(group))) if !group.is_empty() => {
                differences(&path, &none, group, visit)?
            }
            (old, new) => visit(&path, old, new)?,
        }
    }
    Some(())
}

/// One change as a line, if `caller` could also ask for it alone. The same
/// values can be shown in both questions then.
fn line(owner: &str, path: &str, change: &str, caller: &CallerIdentity) -> Option<String> {
    let line = format!("{path} {change}");
    gate_prompt_text(&format!("Set {owner} {line}"), &[owner, path], caller)?;
    Some(line)
}

/// `from <old> (<source>) to <new> (<source>); <when it counts>`.
pub(super) fn field_change(field: &FieldChange) -> Option<String> {
    fn recorded(value: &RecordedValue) -> Option<&Value> {
        match value {
            RecordedValue::Value { value } => Some(value),
            _ => None,
        }
    }
    let (old, new) = shown_values(Some(recorded(&field.old)?), Some(recorded(&field.new)?))?;
    let effect = serde_json::to_value(field.apply).ok()?;
    let old_source = serde_json::to_value(field.old_source).ok()?;
    let new_source = serde_json::to_value(field.new_source).ok()?;
    Some(format!(
        "from {old} ({}) to {new} ({}); {}",
        old_source.as_str()?,
        new_source.as_str()?,
        effect.as_str()?
    ))
}

fn shown_values(old: Option<&Value>, new: Option<&Value>) -> Option<(String, String)> {
    if let (Some(old), Some(new)) = (old.and_then(Value::as_str), new.and_then(Value::as_str)) {
        if old != new && could_look_the_same(old, new) {
            return None;
        }
    }
    let show = |value| match value {
        Some(value) => scalar(value),
        None => Some("not set".into()),
    };
    let (shown_old, shown_new) = (show(old)?, show(new)?);
    (old == new || shown_old != shown_new).then_some((shown_old, shown_new))
}

fn could_look_the_same(old: &str, new: &str) -> bool {
    let nfkc = icu_normalizer::ComposingNormalizer::new_nfkc();
    // Fonts can give different scripts the same glyph. Require at least one
    // unambiguous change when the two strings have the same number of characters.
    nfkc.normalize(old) == nfkc.normalize(new)
        || (old.chars().count() == new.chars().count()
            && old
                .chars()
                .zip(new.chars())
                .all(|(a, b)| a == b || !a.is_ascii() || !b.is_ascii()))
}

fn scalar(value: &Value) -> Option<String> {
    if !(value.is_boolean() || value.is_number() || value.is_string()) {
        return None;
    }
    // Inspect the original string too: JSON escaping would otherwise
    // hide a sanitizer substitution behind printable backslashes.
    if value.as_str().is_some_and(|text| !setting_text_fits(text)) {
        return None;
    }
    let shown = serde_json::to_string(value).ok()?;
    // The question includes the JSON quotes and escapes, not the raw string.
    #[cfg(target_os = "linux")]
    if subc_presence::polkit::shown_text(&shown) != shown {
        return None;
    }
    Some(shown)
}
