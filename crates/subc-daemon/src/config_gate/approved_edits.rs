//! Approved edits go into a settings file next to the changes that wait there.
//! Those changes stay as they are, and nothing here approves them.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    capture::{parse_layer, CONFIG_FILE_LIMIT},
    GateError, Result,
};
use subc_control::config::{ConfigEdit, ConfigEditAction};

/// A setting that an approval changed in one file. Its approved value is the
/// one in the approved copy of that file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovedEdit {
    /// The JSON pointer of the setting.
    pub path: String,
    /// What the file said when the edit was planned. Another value was written
    /// by somebody since, and waits for an approval of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
}

/// A file with approved edits in it.
#[derive(Debug)]
pub(crate) struct Merged {
    pub bytes: Vec<u8>,
    /// Settings that somebody changed in the file after the edit was planned.
    /// They keep that value.
    pub changed_since: usize,
}

fn document(bytes: Option<&[u8]>) -> Result<Value> {
    bytes.map_or_else(|| Ok(json!({})), parse_layer)
}

pub(in crate::config_gate) fn invalid(message: &str) -> GateError {
    GateError::new("invalid_params", message)
}

pub(in crate::config_gate) fn pointer(path: &str) -> Result<Vec<String>> {
    if !path.starts_with('/') {
        return Err(invalid(
            "an edit path must name an object key with a JSON pointer",
        ));
    }
    path[1..]
        .split('/')
        .map(|part| {
            let mut chars = part.chars();
            let mut key = String::new();
            while let Some(c) = chars.next() {
                if c != '~' {
                    key.push(c);
                    continue;
                }
                match chars.next() {
                    Some('0') => key.push('~'),
                    Some('1') => key.push('/'),
                    _ => return Err(invalid("invalid JSON pointer escape")),
                }
            }
            Ok(key)
        })
        .collect()
}

/// Write one value into the text, or remove it, and keep everything else.
fn edit_member(text: &mut String, path: &str, value: Option<&Value>) -> Result<()> {
    let keys = pointer(path)?;
    let path: Vec<_> = keys.iter().map(String::as_str).collect();
    match value {
        Some(value) => subc_jsonc::set_member(text, &path, value),
        None => subc_jsonc::remove_member(text, &path).map(|_| ()),
    }
    .map_err(|_| invalid("the layer document cannot be safely edited at this pointer"))
}

fn text(bytes: Option<&[u8]>) -> Result<String> {
    Ok(match bytes {
        Some(bytes) => std::str::from_utf8(bytes)
            .map_err(|_| invalid("invalid UTF-8"))?
            .to_owned(),
        None => "{}\n".to_owned(),
    })
}

/// The file with these edits in it, whatever else it says.
pub(in crate::config_gate) fn edit_text(
    bytes: Option<&[u8]>,
    edits: &[ConfigEdit],
) -> Result<Vec<u8>> {
    let mut text = text(bytes)?;
    for edit in edits {
        let value = match &edit.action {
            ConfigEditAction::Set { set } => Some(set),
            ConfigEditAction::Remove { .. } => None,
        };
        edit_member(&mut text, &edit.path, value)?;
    }
    Ok(text.into_bytes())
}

/// What to remember of `edits` for a file that says `current` now. A file that
/// can't be read as settings counts as the approved one.
pub(in crate::config_gate) fn planned(
    current: Option<&[u8]>,
    approved: Option<&[u8]>,
    edits: &[ConfigEdit],
) -> Result<Vec<ApprovedEdit>> {
    let document = document(current).or_else(|_| document(approved))?;
    Ok(edits
        .iter()
        .map(|edit| ApprovedEdit {
            path: edit.path.clone(),
            before: document.pointer(&edit.path).cloned(),
        })
        .collect())
}

/// Put the approved values of `edits` into a file that isn't what it was when
/// they were planned.
pub(crate) fn merge(
    current: Option<&[u8]>,
    approved: Option<&[u8]>,
    edits: &[ApprovedEdit],
) -> Result<Merged> {
    let approved = document(approved)?;
    let mut document = document(current)?;
    let mut text = text(current)?;
    let mut changed_since = 0;
    for edit in edits {
        let (value, found) = (approved.pointer(&edit.path), document.pointer(&edit.path));
        if value == found {
            continue;
        }
        let mut edited = text.clone();
        // A parent that isn't an object any more was changed as well.
        if found != edit.before.as_ref() || edit_member(&mut edited, &edit.path, value).is_err() {
            changed_since += 1;
            continue;
        }
        document = parse_layer(edited.as_bytes())?;
        text = edited;
    }
    if text.len() as u64 > CONFIG_FILE_LIMIT {
        return Err(GateError::new(
            "layer_too_large",
            "configuration document exceeds the 1 MiB JSONC limit",
        ));
    }
    Ok(Merged {
        bytes: text.into_bytes(),
        changed_since,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(path: &str, before: Option<Value>) -> ApprovedEdit {
        ApprovedEdit {
            path: path.into(),
            before,
        }
    }

    fn merged(current: &str, approved: Value, edits: &[ApprovedEdit]) -> (String, usize) {
        let approved = approved.to_string();
        let merged = merge(Some(current.as_bytes()), Some(approved.as_bytes()), edits).unwrap();
        (
            String::from_utf8(merged.bytes).unwrap(),
            merged.changed_since,
        )
    }

    #[test]
    fn only_settings_that_nobody_changed_since_the_plan_get_the_approved_value() {
        let file = "{\n  // mine\n  \"a\": 2, /* waits */\n  \"b\": 1,\n  \"c\": 9,\n}\n";
        assert_eq!(
            merged(
                file,
                json!({"a": 1, "b": 7, "c": 5}),
                &[edit("/b", Some(json!(1))), edit("/c", Some(json!(1)))],
            ),
            (file.replace("\"b\": 1", "\"b\": 7"), 1)
        );
        assert_eq!(
            merged(file, json!({"a": 1}), &[edit("/b", Some(json!(1)))]).0,
            "{\n  // mine\n  \"a\": 2, /* waits */\n  \"c\": 9,\n}\n"
        );
    }

    #[test]
    fn a_later_edit_inside_an_earlier_one_keeps_both() {
        let edits = [
            edit("/map", None),
            edit("/map/x", None),
            edit("/gone/x", Some(json!(1))),
        ];
        let (text, changed_since) = merged(
            "{\"map2\":1,\"gone\":null}",
            json!({"map": {"x": 2, "y": 3}, "gone": {"x": 2}}),
            &edits,
        );
        assert_eq!(
            parse_layer(text.as_bytes()).unwrap(),
            json!({"map2": 1, "map": {"x": 2, "y": 3}, "gone": null})
        );
        assert_eq!(changed_since, 1);
    }
}
