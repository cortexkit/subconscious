//! `x-ck-guards`: whether a change of a setting can let anything do more,
//! reach more, spend more or send data somewhere else. `true` means the same as
//! an absent word: nothing is known, so such a change is confirmed. `false` is a
//! promise of the module's author, so it's refused where the schema itself shows
//! that it can't hold.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::{
    child_schema, credential, fixed_setting, is_opaque, pointer, schema_error, tagged_branches,
    Refusal, Schema,
};

const WORD: &str = "x-ck-guards";
/// Text formats whose value is an address.
const ADDRESSES: [&str; 9] = [
    "uri",
    "uri-reference",
    "uri-template",
    "iri",
    "iri-reference",
    "hostname",
    "idn-hostname",
    "ipv4",
    "ipv6",
];

/// Check the word on every node of a normalized schema.
pub(super) fn check(root: &Value) -> Result<(), Refusal> {
    visit(root, "", &mut |node, path| check_node(root, node, path))
}

fn check_node(root: &Value, node: &Value, path: &str) -> Result<(), Refusal> {
    // Another setting takes the value of this one while it has none itself, so
    // this one may only be ordinary if the other one is.
    if let Some(target) = node["x-ck-inherits"].as_str() {
        if node.get(WORD) != Some(&Value::Bool(false))
            && fixed_setting(root, target).is_some_and(|setting| setting[WORD] == false)
        {
            return Err(schema_error(target));
        }
    }
    if node.get(WORD).is_none() {
        return Ok(());
    }
    if !is_leaf(node) || (node[WORD] == false && !may_be_ordinary(node)) {
        return Err(schema_error(path));
    }
    Ok(())
}

fn may_be_ordinary(node: &Value) -> bool {
    let named_kind = |node: &Value| {
        credential(node)
            || matches!(node["x-ck-kind"].as_str(), Some("path" | "json"))
            || node["format"]
                .as_str()
                .is_some_and(|format| ADDRESSES.contains(&format))
    };
    let bounded = |node: &Value| {
        ["x-ck-bound", "x-ck-safety"]
            .iter()
            .any(|word| node.get(*word).is_some())
    };
    // A list is one setting, so what its elements are decides for all of it.
    fn all(node: &Value, refuses: &dyn Fn(&Value) -> bool) -> bool {
        !refuses(node)
            && node.get("prefixItems").is_none()
            && node.get("items").is_none_or(|items| all(items, refuses))
            && ["properties", "patternProperties"].iter().all(|keyword| {
                node[*keyword]
                    .as_object()
                    .is_none_or(|children| children.values().all(|child| all(child, refuses)))
            })
            && tagged_branches(node)
                .is_none_or(|branches| branches.iter().all(|branch| all(branch, refuses)))
    }
    all(node, &|node| named_kind(node) || bounded(node))
}

/// Whether the settings page shows this node as one setting. Groups, maps and
/// variants are made of settings instead.
fn is_leaf(node: &Value) -> bool {
    is_opaque(node)
        || credential(node)
        || (node["type"] != "object" && tagged_branches(node).is_none())
}

/// Visit every node that can hold settings, and every element of a list, for
/// which the word is always refused.
fn visit(
    node: &Value,
    path: &str,
    check: &mut dyn FnMut(&Value, &str) -> Result<(), Refusal>,
) -> Result<(), Refusal> {
    check(node, path)?;
    if is_opaque(node) || credential(node) {
        return Ok(());
    }
    let fixed = node["prefixItems"].as_array().into_iter().flatten();
    for items in node.get("items").into_iter().chain(fixed) {
        refuse_below(items, &pointer(path, "*"))?;
    }
    for (key, child) in node["properties"].as_object().into_iter().flatten() {
        visit(child, &pointer(path, key), check)?;
    }
    for child in node["patternProperties"]
        .as_object()
        .into_iter()
        .flat_map(Map::values)
    {
        visit(child, &pointer(path, "*"), check)?;
    }
    for branch in tagged_branches(node).into_iter().flatten() {
        visit(branch, path, check)?;
    }
    Ok(())
}

fn refuse_below(node: &Value, path: &str) -> Result<(), Refusal> {
    if node.get(WORD).is_some() {
        return Err(schema_error(path));
    }
    if is_opaque(node) || credential(node) {
        return Ok(());
    }
    let fixed = node["prefixItems"].as_array().into_iter().flatten();
    for items in node.get("items").into_iter().chain(fixed) {
        refuse_below(items, &pointer(path, "*"))?;
    }
    for (key, child) in node["properties"].as_object().into_iter().flatten() {
        refuse_below(child, &pointer(path, key))?;
    }
    for child in node["patternProperties"]
        .as_object()
        .into_iter()
        .flat_map(Map::values)
    {
        refuse_below(child, &pointer(path, "*"))?;
    }
    for branch in tagged_branches(node).into_iter().flatten() {
        refuse_below(branch, path)?;
    }
    Ok(())
}

/// Whether there are settings at or below these nodes, and all are ordinary.
fn all_ordinary(nodes: &[&Value]) -> bool {
    let mut settings = 0;
    let mut ordinary = true;
    for node in nodes {
        let _ = visit(node, "", &mut |node, _| {
            if is_leaf(node) {
                settings += 1;
                ordinary &= node[WORD] == false;
            }
            Ok(())
        });
    }
    settings > 0 && ordinary
}

/// Every node that can describe the member `key` of a value described by
/// `nodes`. A variant has one candidate for each of its branches.
fn children<'a>(nodes: &[&'a Value], key: &str) -> Vec<&'a Value> {
    let mut found = Vec::new();
    for node in nodes {
        if is_leaf(node) {
            continue;
        }
        found.extend(child_schema(node, key));
        for branch in tagged_branches(node).into_iter().flatten() {
            found.extend(child_schema(branch, key));
        }
    }
    found
}

/// `after` with every ordinary setting set back to its value in `before`.
fn without_ordinary(
    nodes: &[&Value],
    before: Option<&Value>,
    after: Option<&Value>,
) -> Option<Value> {
    if before == after {
        return after.cloned();
    }
    if all_ordinary(nodes) {
        return before.cloned();
    }
    let empty = Map::new();
    let members = |side: Option<&Value>| match side {
        None => Some(None),
        Some(Value::Object(object)) => Some(Some(object.clone())),
        Some(_) => None,
    };
    let (Some(old), Some(new)) = (members(before), members(after)) else {
        return after.cloned();
    };
    if nodes.is_empty() || nodes.iter().any(|node| is_leaf(node)) {
        return after.cloned();
    }
    let (old, new) = (
        old.as_ref().unwrap_or(&empty),
        new.as_ref().unwrap_or(&empty),
    );
    let keys: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    let kept: Map<String, Value> = keys
        .into_iter()
        .filter_map(|key| {
            let value = without_ordinary(&children(nodes, key), old.get(key), new.get(key))?;
            Some((key.clone(), value))
        })
        .collect();
    // A group that only holds ordinary settings appears and disappears with them.
    let missing = if after.is_none() { after } else { before };
    if kept.is_empty() && missing.is_none() {
        return None;
    }
    Some(Value::Object(kept))
}

impl Schema {
    /// Whether every setting at or below `path`, a pointer into a settings
    /// value, carries `x-ck-guards: false`. `false` when nothing is declared
    /// there.
    pub fn is_ordinary(&self, path: &str) -> bool {
        let Some(keys) = path.strip_prefix('/') else {
            return false;
        };
        let mut nodes = vec![&self.normalized];
        for key in keys.split('/') {
            nodes = children(&nodes, &key.replace("~1", "/").replace("~0", "~"));
        }
        all_ordinary(&nodes)
    }

    /// `after` with every setting that carries `x-ck-guards: false` set back
    /// to its value in `before`. What still differs from `before` is what a
    /// person has to look at. Both are documents of this schema: the settings
    /// in force, or one settings file.
    pub fn without_ordinary_changes(&self, before: &Value, after: &Value) -> Value {
        without_ordinary(&[&self.normalized], Some(before), Some(after))
            .unwrap_or_else(|| Value::Object(Map::new()))
    }

    /// The settings that carry none of `x-ck-guards`, `x-ck-bound` and
    /// `x-ck-safety`, as pointers in which `*` stands for a map's key. A change
    /// of one of them is always confirmed, although nobody decided that it must
    /// be. A module's own test can demand that there are none.
    pub fn settings_without_classification(&self) -> Vec<String> {
        let mut found = BTreeMap::new();
        let _ = visit(&self.normalized, "", &mut |node, path| {
            if is_leaf(node) {
                let classified = [WORD, "x-ck-bound", "x-ck-safety"]
                    .iter()
                    .any(|word| node.get(*word).is_some());
                *found.entry(path.to_owned()).or_insert(true) &= classified;
            }
            Ok(())
        });
        found
            .into_iter()
            .filter_map(|(path, classified)| (!classified).then_some(path))
            .collect()
    }
}
