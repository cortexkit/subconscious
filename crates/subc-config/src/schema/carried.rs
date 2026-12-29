//! A new schema that keeps a module's settings as they were before an update.
//!
//! An update may bring values for settings that didn't exist before. It must not
//! change a value that was in force, so built-in values from before replace
//! the new ones, and lines of a settings file that the new schema refuses are
//! left out instead of making the whole file invalid.

use std::{borrow::Cow, collections::BTreeMap};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    child_schema, credential, discriminator, is_opaque, pointer, schema_error, schema_regex,
    tagged_branches, validate_defaults, variant, Schema,
};
use crate::{digest, Digest, Layer, Refusal, PURPOSE_VALUE};

/// What stays in force from before an update, under the new schema.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CarriedSettings {
    /// Built-in values from before, by the setting's place in the normalized
    /// schema (a JSON pointer such as `/properties/limit`). `None` keeps a
    /// setting unset that had no built-in value before.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub built_in: BTreeMap<String, Option<Value>>,
    /// Lines of settings files that aren't used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<IgnoredSetting>,
}

/// One line of a settings file that the new schema doesn't accept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct IgnoredSetting {
    pub layer: Layer,
    /// Identity of a local file, if the line should match only that file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// JSON pointer into the file.
    pub path: String,
    /// The value that is ignored. Another value at the same place is checked
    /// as usual. Without it the setting is ignored whatever its value is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Digest>,
}

impl IgnoredSetting {
    /// Ignore exactly `value`. `None` when it has no digest.
    pub fn exact(layer: Layer, path: impl Into<String>, value: &Value) -> Option<Self> {
        Some(Self {
            layer,
            file: None,
            path: path.into(),
            value: Some(digest(PURPOSE_VALUE, value).ok()?),
        })
    }

    /// Ignore a setting that no longer exists, whatever its value is.
    pub fn removed(layer: Layer, path: impl Into<String>) -> Self {
        Self {
            layer,
            file: None,
            path: path.into(),
            value: None,
        }
    }

    /// Ignore this exact line in one file rather than in every file of a layer.
    pub fn in_file(mut self, file: impl Into<String>) -> Self {
        self.file = Some(file.into());
        self
    }

    /// The value this leaves out of `document`, a file of `layer`.
    pub fn applies_to<'a>(&self, layer: Layer, document: &'a Value) -> Option<&'a Value> {
        let found = (self.layer == layer)
            .then(|| document.pointer(&self.path))
            .flatten()?;
        match &self.value {
            Some(expected) => {
                (digest(PURPOSE_VALUE, found).ok().as_ref() == Some(expected)).then_some(found)
            }
            None => Some(found),
        }
    }
}

/// A setting of both schemas whose built-in value differs.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct BuiltInChange {
    /// The setting's place in the new normalized schema.
    pub place: String,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

/// What a new schema brings, compared with the one before.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct SchemaChanges {
    /// Places of settings that didn't exist before.
    pub added: Vec<String>,
    pub built_in: Vec<BuiltInChange>,
}

/// The JSON pointer of the setting at `place`, unless the place stands for
/// many settings, as an entry of a map does.
pub fn setting_path(place: &str) -> Option<String> {
    let mut path = String::new();
    let mut parts = place.strip_prefix('/')?.split('/');
    while let Some(kind) = parts.next() {
        if kind != "properties" {
            return None;
        }
        path.push('/');
        path.push_str(parts.next()?);
    }
    Some(path)
}

impl Schema {
    /// This schema with the built-in values and ignored lines of `carried`.
    /// The refusal names the place of a built-in value that isn't valid here.
    /// A place this schema doesn't have is skipped.
    pub fn carrying(&self, carried: &CarriedSettings) -> Result<Self, Refusal> {
        let mut schema = self.clone();
        for (place, value) in &carried.built_in {
            let Some(node) = schema.normalized.pointer_mut(place) else {
                continue;
            };
            let Some(members) = node.as_object_mut() else {
                continue;
            };
            match value {
                Some(value) => members.insert("default".into(), value.clone()),
                None => members.remove("default"),
            };
            validate_defaults(node, place).map_err(|_| schema_error(place))?;
        }
        schema.ignored.clone_from(&carried.ignored);
        Ok(schema)
    }

    /// `document` without the lines this schema ignores in a file of `layer`.
    pub fn without_ignored<'a>(&self, layer: Layer, document: &'a Value) -> Cow<'a, Value> {
        let mut used = Cow::Borrowed(document);
        for ignored in &self.ignored {
            // Look in the whole document: an ignored setting can lie inside an
            // ignored group, whose value would no longer match without it.
            if ignored.file.is_none() && ignored.applies_to(layer, document).is_some() {
                remove(used.to_mut(), &ignored.path);
            }
        }
        used
    }

    /// Compare this schema with the one before it.
    pub fn changes_since(&self, before: &Schema) -> SchemaChanges {
        let mut changes = SchemaChanges::default();
        compare(&before.normalized, &self.normalized, "", &mut changes);
        changes
    }

    /// The settings and groups that `effective` can have, by JSON pointer,
    /// with their place in the normalized schema. Named settings are listed
    /// without a value too; entries of maps only when they exist.
    pub fn setting_places(&self, effective: &Value) -> BTreeMap<String, String> {
        let mut places = BTreeMap::new();
        visit(&self.normalized, Some(effective), "", "", &mut places);
        places
    }
}

fn remove(document: &mut Value, path: &str) {
    let Some((parent, key)) = path.rsplit_once('/') else {
        *document = Value::Object(Map::new());
        return;
    };
    if let Some(members) = document.pointer_mut(parent).and_then(Value::as_object_mut) {
        members.remove(&key.replace("~1", "/").replace("~0", "~"));
    }
}

fn members<'a>(node: &'a Value, kind: &str) -> impl Iterator<Item = (&'a String, &'a Value)> {
    node.get(kind)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
}

fn single(node: &Value) -> bool {
    is_opaque(node) || credential(node)
}

fn compare(before: &Value, after: &Value, place: &str, changes: &mut SchemaChanges) {
    if before.get("default") != after.get("default") {
        changes.built_in.push(BuiltInChange {
            place: place.into(),
            before: before.get("default").cloned(),
            after: after.get("default").cloned(),
        });
    }
    if single(before) || single(after) {
        return;
    }
    for (key, child) in members(after, "properties") {
        let place = pointer(&format!("{place}/properties"), key);
        match child_schema(before, key) {
            Some(before) => compare(before, child, &place, changes),
            None => add(child, &place, changes),
        }
    }
    for (pattern, child) in members(after, "patternProperties") {
        let place = pointer(&format!("{place}/patternProperties"), pattern);
        match before
            .get("patternProperties")
            .and_then(|patterns| patterns.get(pattern))
        {
            Some(before) => compare(before, child, &place, changes),
            None => add(child, &place, changes),
        }
    }
    let (Some(old), Some(new)) = (tagged_branches(before), tagged_branches(after)) else {
        return;
    };
    let (Some(old_key), Some(new_key)) = (discriminator(old), discriminator(new)) else {
        return;
    };
    if old_key != new_key {
        return;
    }
    let tag = |branch: &Value| branch["properties"][&new_key]["const"].clone();
    for (index, branch) in new.iter().enumerate() {
        // Nothing can have chosen a branch that is new.
        if let Some(before) = old.iter().find(|old| tag(old) == tag(branch)) {
            compare(before, branch, &format!("{place}/oneOf/{index}"), changes);
        }
    }
}

fn add(node: &Value, place: &str, changes: &mut SchemaChanges) {
    let group = !single(node)
        && node.get("default").is_none()
        && tagged_branches(node).is_none()
        && members(node, "properties").next().is_some();
    if !group {
        changes.added.push(place.into());
        return;
    }
    for (key, child) in members(node, "properties") {
        add(
            child,
            &pointer(&format!("{place}/properties"), key),
            changes,
        );
    }
}

fn visit(
    node: &Value,
    value: Option<&Value>,
    place: &str,
    path: &str,
    places: &mut BTreeMap<String, String>,
) {
    if !path.is_empty() {
        places.insert(path.into(), place.into());
    }
    if single(node) {
        return;
    }
    let mut place = place.to_owned();
    let mut node = node;
    if let Some(branches) = tagged_branches(node) {
        let Some(chosen) = value.and_then(|value| variant(node, value)) else {
            return;
        };
        let index = branches
            .iter()
            .position(|branch| std::ptr::eq(branch, chosen))
            .unwrap_or_default();
        place = format!("{place}/oneOf/{index}");
        node = chosen;
    }
    for (key, child) in members(node, "properties") {
        visit(
            child,
            value.and_then(|value| value.get(key)),
            &pointer(&format!("{place}/properties"), key),
            &pointer(path, key),
            places,
        );
    }
    for (key, value) in value.and_then(Value::as_object).into_iter().flatten() {
        if node
            .get("properties")
            .is_some_and(|named| named.get(key).is_some())
        {
            continue;
        }
        // The same rule as `child_schema`: the first pattern that matches.
        if let Some((pattern, child)) = members(node, "patternProperties")
            .find(|(pattern, _)| schema_regex(pattern).is_some_and(|regex| regex.is_match(key)))
        {
            visit(
                child,
                Some(value),
                &pointer(&format!("{place}/patternProperties"), pattern),
                &pointer(path, key),
                places,
            );
        }
    }
}

#[cfg(test)]
#[path = "carried_tests.rs"]
mod tests;
