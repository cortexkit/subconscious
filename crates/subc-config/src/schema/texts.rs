//! Changed settings in words, for a person who approves them on a card.
//!
//! A phone has no settings pages, so a card can't explain a JSON pointer and a
//! raw number. The schema has a setting's title, unit and kind, and with them
//! every app can show the same words. They are for reading only: what a person
//! approves are the path and the values in the plan.
//!
//! Titles come from a module and values from a file that anybody could have
//! written. All text that leaves this module is therefore one line without
//! invisible characters, and at most [`TEXT_LIMIT`] characters long.

mod values;

use super::{credential, is_opaque, safety_line_forbidden, schema_regex, variant, Schema};
use crate::{FieldChange, RecordedValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub use values::value_text;

/// The longest text, in characters, with the "…" of a cut one.
const TEXT_LIMIT: usize = 120;
/// The longest part that stands before a title. A long name of a map entry
/// must not push the title out of the text.
const PART_LIMIT: usize = 40;

/// One changed setting in words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigFieldText {
    pub module_id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// The module's name for a person, or its id when it has none.
    pub module_name: String,
    pub title: String,
    pub from: String,
    pub to: String,
}

/// A module's declared settings with the values in force under them. The
/// values are needed to find a setting inside a group that has variants.
#[derive(Clone, Copy, Debug)]
pub struct SettingView<'a> {
    pub schema: &'a Schema,
    pub effective: &'a Value,
}

/// A row of a plan with what is known about its setting on both sides.
#[derive(Clone, Copy, Debug)]
pub struct ChangedSetting<'a> {
    pub field: &'a FieldChange,
    pub module_name: &'a str,
    pub before: Option<SettingView<'a>>,
    pub after: Option<SettingView<'a>>,
}

/// The rows of one plan in words, in the same order.
pub fn field_texts(changes: &[ChangedSetting<'_>]) -> Vec<ConfigFieldText> {
    changes
        .iter()
        .zip(setting_names(changes))
        .map(|(change, title)| {
            let field = change.field;
            let before = Walk::new(change.before, &field.path);
            let after = Walk::new(change.after, &field.path);
            // A setting that only now became a key could have held one as plain
            // text before, so a mark on either side hides both values.
            let secret = before.secret || after.secret;
            let text = |value: &RecordedValue, own: &Walk<'_>, other: &Walk<'_>| match value {
                RecordedValue::Value { value } if !(secret && !value.is_null()) => {
                    let leaf = own.leaf().or_else(|| other.leaf());
                    value_text(leaf.unwrap_or(&Value::Null), value)
                }
                _ => values::SAVED_KEY.into(),
            };
            ConfigFieldText {
                module_id: field.module_id.clone(),
                path: field.path.clone(),
                project_id: field.project_id.clone(),
                module_name: name_text(change.module_name)
                    .unwrap_or_else(|| display_text(&field.module_id, TEXT_LIMIT)),
                title,
                from: text(&field.old, &before, &after),
                to: text(&field.new, &after, &before),
            }
        })
        .collect()
}

/// The name of each changed setting, in the same order. It is the declared
/// title, or the last part of the path. Where two settings of one module would
/// read the same, the title of their section comes before it, and where that
/// doesn't tell them apart, the path comes after it.
pub fn setting_names(changes: &[ChangedSetting<'_>]) -> Vec<String> {
    let names: Vec<Name> = changes
        .iter()
        .map(|change| {
            let after = Walk::new(change.after, &change.field.path);
            let known = if after.leaf().is_some() {
                after
            } else {
                Some(Walk::new(change.before, &change.field.path))
                    .filter(|before| before.leaf().is_some())
                    .unwrap_or(after)
            };
            Name::new(&known, &change.field.path)
        })
        .collect();
    let mut detail = vec![0; names.len()];
    for next in 1..=Name::MOST_DETAIL {
        // Upper and lower case alone don't tell two names apart for a reader.
        let read: Vec<_> = names
            .iter()
            .zip(&detail)
            .map(|(name, detail)| name.with_detail(*detail).to_lowercase())
            .collect();
        let mut paths: HashMap<(&str, &str), HashSet<&str>> = HashMap::new();
        for (change, read) in changes.iter().zip(&read) {
            // The same setting of several projects has several rows and one name.
            paths
                .entry((&change.field.module_id, read))
                .or_default()
                .insert(&change.field.path);
        }
        let mut same = false;
        for ((change, read), detail) in changes.iter().zip(&read).zip(&mut detail) {
            if paths[&(change.field.module_id.as_str(), read.as_str())].len() > 1 {
                *detail = next;
                same = true;
            }
        }
        if !same {
            break;
        }
    }
    names
        .iter()
        .zip(detail)
        .map(|(name, detail)| name.with_detail(detail))
        .collect()
}

struct Name {
    title: String,
    section: Option<String>,
    path: String,
}

impl Name {
    const MOST_DETAIL: usize = 3;

    fn new(walk: &Walk<'_>, path: &str) -> Self {
        let name = |title: String, section| Name {
            title,
            section,
            path: path.into(),
        };
        let Some((last, above)) = walk.steps.split_last() else {
            return name("all settings".into(), None);
        };
        let own_section = last
            .node
            .and_then(|node| node.get("x-ck-section"))
            .and_then(Value::as_str)
            .and_then(part_text);
        let mut groups = above.iter().rev().filter(|step| !step.entry);
        let declared = last.title();
        let entry = if last.entry && declared.is_none() {
            None
        } else {
            walk.steps.iter().rev().find(|step| step.entry)
        };
        let title = match (entry, declared) {
            (Some(entry), declared) => format!(
                "{}'s {}",
                entry.entry_name(),
                in_sentence(&declared.unwrap_or_else(|| last.words()))
            ),
            (None, Some(title)) => title,
            // An entry whose own schema has no title: name the map instead.
            (None, None) if last.entry => match groups.next() {
                Some(map) => format!("{}: {}", map.group_name(), last.entry_name()),
                None => last.entry_name(),
            },
            (None, None) => {
                let words = last.words();
                match above.last().filter(|parent| !parent.entry) {
                    // One word such as "candidates" says too little alone.
                    Some(parent) if !words.contains(' ') => format!("{} {words}", parent.words()),
                    _ => words,
                }
            }
        };
        let section = own_section.or_else(|| groups.next().map(Step::group_name));
        name(title, section)
    }

    fn with_detail(&self, detail: usize) -> String {
        let named = match self.section.as_ref().filter(|_| detail > 0) {
            Some(section) => format!("{section}: {}", self.title),
            None => self.title.clone(),
        };
        let text = match detail {
            0 | 1 => named,
            2 => {
                let words: Vec<_> = keys(&self.path).map(|key| words(&key)).collect();
                format!("{} ({})", self.title, words.join(" "))
            }
            // Different paths can have the same words, but not the same text.
            _ => self.path.clone(),
        };
        display_text(&text, TEXT_LIMIT)
    }
}

/// One part of a path and its schema, when it is declared.
struct Step<'a> {
    key: String,
    node: Option<&'a Value>,
    /// The key was chosen by a person, as the name of an entry in a map.
    entry: bool,
}

impl Step<'_> {
    fn title(&self) -> Option<String> {
        self.node?.get("title")?.as_str().and_then(name_text)
    }
    fn words(&self) -> String {
        words(&self.key)
    }
    fn group_name(&self) -> String {
        let name = self.title().unwrap_or_else(|| self.words());
        display_text(&name, PART_LIMIT)
    }
    fn entry_name(&self) -> String {
        part_text(&self.key).unwrap_or_else(|| "unnamed".into())
    }
}

/// The way from the root of the settings to one path.
struct Walk<'a> {
    steps: Vec<Step<'a>>,
    /// The setting or a group around it is marked as secret.
    secret: bool,
}

impl<'a> Walk<'a> {
    fn new(view: Option<SettingView<'a>>, path: &str) -> Self {
        let mut node = view.map(|view| view.schema.normalized());
        let mut value = view.map(|view| view.effective);
        let mut secret = false;
        let steps = keys(path)
            .map(|key| {
                let (child, entry) = match node.filter(|node| !is_opaque(node)) {
                    Some(node) => {
                        let node = value.and_then(|value| variant(node, value)).unwrap_or(node);
                        child(node, &key)
                    }
                    None => (None, false),
                };
                secret |= child.is_some_and(is_secret);
                node = child;
                value = value.and_then(|value| value.get(&key));
                Step {
                    key,
                    node: child,
                    entry,
                }
            })
            .collect();
        Self { steps, secret }
    }

    fn leaf(&self) -> Option<&'a Value> {
        self.steps.last()?.node
    }
}

/// The schema of `key`, and whether the key names an entry of a map. The same
/// order as [`super::child_schema`].
fn child<'a>(node: &'a Value, key: &str) -> (Option<&'a Value>, bool) {
    if let Some(named) = node.get("properties").and_then(|named| named.get(key)) {
        return (Some(named), false);
    }
    let entry = node
        .get("patternProperties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .find(|(pattern, _)| schema_regex(pattern).is_some_and(|regex| regex.is_match(key)))
        .map(|(_, entry)| entry);
    (entry, entry.is_some())
}

/// Besides our own mark, the two ways in which JSON Schema itself says that a
/// value isn't for reading.
fn is_secret(node: &Value) -> bool {
    credential(node) || node["writeOnly"] == true || node["format"] == "password"
}

fn keys(path: &str) -> impl Iterator<Item = String> + '_ {
    path.split('/')
        .skip(1)
        .map(|key| key.replace("~1", "/").replace("~0", "~"))
}

fn words(key: &str) -> String {
    let spaced = key.replace(['_', '-'], " ");
    let words: Vec<_> = spaced.split_whitespace().collect();
    name_text(&words.join(" "))
        .or_else(|| name_text(key))
        .unwrap_or_else(|| "unnamed".into())
}

/// A title inside a sentence: "Limit" becomes "limit". A first word that isn't
/// an ordinary one, such as "API" or "GitHub", keeps its letters.
fn in_sentence(title: &str) -> String {
    let first = title.split(' ').next().unwrap_or_default();
    let rest = first.chars().skip(1);
    if rest.clone().next().is_none() || !rest.clone().all(char::is_lowercase) {
        return title.into();
    }
    let mut letters = title.chars();
    letters
        .next()
        .into_iter()
        .flat_map(char::to_lowercase)
        .chain(letters)
        .collect()
}

fn name_text(text: &str) -> Option<String> {
    Some(display_text(text, TEXT_LIMIT)).filter(|text| !text.is_empty())
}

fn part_text(text: &str) -> Option<String> {
    Some(display_text(text, PART_LIMIT)).filter(|text| !text.is_empty())
}

/// `text` as one line of at most `limit` characters. Line breaks and tabs
/// become spaces. Every other character that a reader can't see, or that turns
/// the direction of the text, becomes "?", as in a "Verify it's you" question,
/// so that it is noticed and not silently gone.
fn display_text(text: &str, limit: usize) -> String {
    shorten(text, limit, limit - 1)
}

/// A text of more than `limit` characters keeps its first `kept` ones.
fn shorten(text: &str, limit: usize, kept: usize) -> String {
    // The text can be megabytes long, so look only at what can be shown.
    let start = text.trim_start();
    let shown: String = start
        .chars()
        .take(limit + 1)
        .map(|c| match c {
            '\t' | '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}' => ' ',
            c if safety_line_forbidden(c) => '?',
            c => c,
        })
        .collect();
    if shown.chars().count() <= limit {
        return shown.trim_end().into();
    }
    shown.chars().take(kept).chain(['…']).collect()
}

#[cfg(test)]
#[path = "texts_tests.rs"]
mod tests;
