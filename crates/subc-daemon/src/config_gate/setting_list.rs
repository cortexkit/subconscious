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
use subc_config::{ApplyKind, FieldChange, Layer, RecordedValue};
use subc_control::config::ConfigPlanView;

use super::{InputKey, PendingPlan};
use crate::{
    caller_identity::CallerIdentity,
    privileged_prompt::{
        gate_list_question, gate_prompt_text, gate_question, setting_text_fits, Question,
    },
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
    pub(super) fn list_question(
        &self,
        caller: &CallerIdentity,
        details: bool,
        titled_module: Option<&str>,
        project_file: Option<&str>,
    ) -> Option<Question> {
        let (owner, lines) = self.setting_lines(caller, None, false, project_file)?;
        if lines.is_empty() || lines.len() > MOST_CHANGES {
            return None;
        }
        let count = match lines.len() {
            1 => "this setting".into(),
            count => format!("these {count} settings"),
        };
        let for_file = for_file(project_file);
        let path_question = gate_list_question(
            &format!("Change {count} of {owner}{for_file}:"),
            &lines,
            caller,
            details,
        );
        let titled = || {
            let titled_module = Some(titled_module?);
            let (name, lines) = self.setting_lines(caller, titled_module, false, project_file)?;
            let (_, detailed) = self.setting_lines(caller, titled_module, true, project_file)?;
            let plain = gate_list_question(
                &format!("Change {count} of {name}{for_file}:"),
                &lines,
                caller,
                false,
            )?;
            let mut question = gate_list_question(
                &format!("Change {count} of {name} ({owner}){for_file}:"),
                &detailed,
                caller,
                details,
            )?;
            if !details {
                question.shown = plain.shown;
            }
            Some(question)
        };
        titled().or(path_question)
    }

    /// Whose settings change, and one line for each of them.
    fn setting_lines(
        &self,
        caller: &CallerIdentity,
        titled_module: Option<&str>,
        show_path: bool,
        project_file: Option<&str>,
    ) -> Option<(&str, Vec<String>)> {
        let changes = &self.view.plan.changeset;
        if project_file.is_some()
            || self.decided_rows().next().is_none() && changes.launch_manifests.is_empty()
        {
            let mut fields = self
                .question_fields(project_file)?
                .filter(|field| !super::plan_texts::writes_unchanged_value(&self.view, field))
                .peekable();
            let module = fields.peek()?.module_id.as_str();
            if project_file.is_none() && self.one_user_question_file() != Some(module) {
                return None;
            }
            let mut owner = module;
            let lines: Option<_> = fields
                .map(|field| {
                    if field.module_id != module || !field.reasons.is_empty() {
                        return None;
                    }
                    let change = field_change(field)?;
                    let path = line(module, &field.path, &change, caller)?;
                    if titled_module.is_none() {
                        return Some(path);
                    }
                    let (name, title) =
                        super::plan_texts::question_labels(&self.view, field, titled_module)?;
                    owner = name;
                    let label = if show_path {
                        format!("{title:?} ({})", field.path)
                    } else {
                        format!("{title:?}")
                    };
                    let text = format!("{label} {change}");
                    gate_prompt_text(
                        &format!("Change {text}"),
                        &[name, title, module, &field.path],
                        caller,
                    )?;
                    Some(text)
                })
                .collect();
            return Some((owner, lines?));
        }
        if titled_module.is_some() {
            return None;
        }
        Some((SERVICE_FILE, self.service_file_lines(caller)?))
    }

    fn service_file_lines(&self, caller: &CallerIdentity) -> Option<Vec<String>> {
        let changes = &self.view.plan.changeset;
        let mut rows = self.decided_rows();
        let (Some(row), None) = (rows.next(), rows.next()) else {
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

/// Whether this row is a whole group of settings, and every setting in it that
/// differs has a row of its own with the same values. A question that names those
/// rows then hides nothing when it leaves out the group, which no line could show.
pub(super) fn told_by_its_members(group: &FieldChange, fields: &[FieldChange]) -> bool {
    let (
        RecordedValue::Value {
            value: Value::Object(old),
        },
        RecordedValue::Value {
            value: Value::Object(new),
        },
    ) = (&group.old, &group.new)
    else {
        return false;
    };
    if !group.reasons.is_empty() {
        return false;
    }
    let mut members = 0;
    let all = differences(&group.path, old, new, &mut |path, old, new| {
        let says = |recorded: &RecordedValue, value: Option<&Value>| {
            matches!(recorded, RecordedValue::Value { value: told }
                if told == value.unwrap_or(&Value::Null))
        };
        members += 1;
        fields
            .iter()
            .any(|field| {
                field.module_id == group.module_id
                    && field.project_id == group.project_id
                    && field.path == path
                    && field.apply == group.apply
                    && says(&field.old, old)
                    && says(&field.new, new)
            })
            .then_some(())
    });
    all.is_some() && members > 0
}

/// One change as a line, if `caller` could also ask for it alone. The same
/// values can be shown in both questions then.
fn line(owner: &str, path: &str, change: &str, caller: &CallerIdentity) -> Option<String> {
    let line = format!("{path} {change}");
    gate_prompt_text(&format!("Change {owner} {line}"), &[owner, path], caller)?;
    Some(line)
}

pub(super) fn field_question(
    view: &ConfigPlanView,
    field: &FieldChange,
    caller: &CallerIdentity,
    details: bool,
    titled_module: Option<&str>,
    project_file: Option<&str>,
) -> Option<Question> {
    let change = field_change(field)?;
    let module = &field.module_id;
    let path = &field.path;
    let for_file = for_file(project_file);
    // Both forms show the exact values, even if a value happens to be a checksum.
    let fallback = gate_question(
        &format!("Change {module} {path}{for_file} {change}"),
        None,
        &[module, path],
        caller,
        details,
    )?;
    let titled = || {
        let (name, title) = super::plan_texts::question_labels(view, field, titled_module)?;
        gate_question(
            &format!("Change {title:?} of {name} ({module} {path}){for_file} {change}"),
            Some(&format!("Change {title:?} of {name}{for_file} {change}")),
            &[module, path, title, name],
            caller,
            details,
        )
    };
    titled().or(Some(fallback))
}

fn for_file(project_file: Option<&str>) -> String {
    project_file.map_or_else(String::new, |path| format!(" for {path}"))
}

/// A source matters when it is the only thing that changes.
pub(super) fn field_change(field: &FieldChange) -> Option<String> {
    // The plan writes `null` for a setting that isn't there. One that somebody
    // wrote has a file as its source, and no question explains what it means.
    fn recorded(value: &RecordedValue, source: Layer) -> Option<Option<&Value>> {
        match value {
            RecordedValue::Value { value: Value::Null } if source == Layer::Default => Some(None),
            RecordedValue::Value { value } => Some(Some(value)),
            _ => None,
        }
    }
    let (old, new) = shown_values(
        recorded(&field.old, field.old_source)?,
        recorded(&field.new, field.new_source)?,
    )?;
    let values = if field.old == field.new && field.old_source != field.new_source {
        let old_source = serde_json::to_value(field.old_source).ok()?;
        let new_source = serde_json::to_value(field.new_source).ok()?;
        format!(
            "from {old} ({}) to {new} ({})",
            old_source.as_str()?,
            new_source.as_str()?
        )
    } else {
        format!("from {old} to {new}")
    };
    let effect = match field.apply {
        ApplyKind::Live => "It counts at once.",
        ApplyKind::ModuleRestart => "The part restarts for it.",
        ApplyKind::DaemonRestart => "It counts after the CortexKit service restarts.",
        ApplyKind::NextSupervision => "It counts when the service restarts or adds the part again.",
        ApplyKind::RouteRebind => "It counts the next time the connection is set up.",
        ApplyKind::NewSessions => "It counts for new chats.",
        _ => return None,
    };
    Some(format!("{values}. {effect}"))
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
