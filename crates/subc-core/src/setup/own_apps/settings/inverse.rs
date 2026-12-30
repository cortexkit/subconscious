use std::collections::BTreeSet;

use serde_json::Value;

use super::{io, FileEdit};
use crate::setup::own_apps::protocol::Refusal;

fn document(text: Option<&str>) -> Result<Value, Refusal> {
    text.map_or(Ok(Value::Null), |text| {
        let json = subc_jsonc::jsonc_to_json(text).map_err(|_| io())?;
        serde_json::from_str(&json).map_err(|_| io())
    })
}

fn row_key(row: &Value) -> Option<(&str, &str)> {
    Some((row["harness"].as_str()?, row["profile_id"].as_str()?))
}

/// Reverse the portion of a move that still belongs to Setup. Different
/// profiles and other settings in the same file remain the person's edits.
pub(in crate::setup::own_apps) fn revert(
    original: &FileEdit,
    current: Option<String>,
    member: &str,
    profiles: &BTreeSet<&str>,
) -> Result<(Option<String>, bool), Refusal> {
    if current == original.before {
        return Ok((current, false));
    }
    if member.is_empty() {
        return if current == original.after {
            Ok((original.before.clone(), false))
        } else {
            Ok((current, true))
        };
    }
    let before = document(original.before.as_deref())?;
    let after = document(original.after.as_deref())?;
    let have = document(current.as_deref())?;
    let (wanted, changed) = match member {
        "personal_models" => {
            let rows = |doc: &Value| doc[member].as_array().cloned().unwrap_or_default();
            let mut rows_now = rows(&have);
            let mut changed = have.get(member).is_some_and(|value| !value.is_array());
            for intended in rows(&after) {
                let Some(key) = row_key(&intended).filter(|key| profiles.contains(key.1)) else {
                    continue;
                };
                let previous = before[member]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|row| row_key(row) == Some(key)));
                match rows_now.iter().position(|row| row_key(row) == Some(key)) {
                    Some(index) if rows_now[index] == intended => match previous {
                        Some(previous) => rows_now[index] = previous.clone(),
                        None => {
                            rows_now.remove(index);
                        }
                    },
                    Some(index) if Some(&rows_now[index]) == previous => (),
                    None if previous.is_none() => (),
                    _ => changed = true,
                }
            }
            if have.get(member).is_some_and(|value| !value.is_array()) {
                return Ok((current, true));
            }
            let wanted = (!rows_now.is_empty() || before.get(member).is_some())
                .then_some(Value::Array(rows_now));
            (wanted, changed)
        }
        "personal_apps" => {
            let mut have_rows = have[member].as_object().cloned().unwrap_or_default();
            if have.get(member).is_some_and(|value| !value.is_object()) {
                return Ok((current, true));
            }
            let mut changed = false;
            for id in profiles {
                let Some(written) = after[member].get(id) else {
                    continue;
                };
                let previous = before[member].get(id);
                let current = have_rows.get(*id);
                if current == Some(written) {
                    match previous {
                        Some(previous) => {
                            have_rows.insert((*id).into(), previous.clone());
                        }
                        None => {
                            have_rows.remove(*id);
                        }
                    }
                } else if current != previous {
                    changed = true;
                }
            }
            let wanted = (!have_rows.is_empty() || before.get(member).is_some())
                .then_some(Value::Object(have_rows));
            (wanted, changed)
        }
        _ => {
            if have.get(member) != after.get(member) {
                let changed = have.get(member) != before.get(member);
                return Ok((current, changed));
            }
            (before.get(member).cloned(), false)
        }
    };
    if wanted.as_ref() == have.get(member) {
        return Ok((current, changed));
    }
    if current == original.after && wanted.as_ref() == before.get(member) {
        return Ok((original.before.clone(), changed));
    }
    let Some(mut text) = current else {
        return Ok((None, changed));
    };
    if let Some(value) = wanted {
        subc_jsonc::set_member(&mut text, &[member], &value).map_err(|_| io())?;
    } else {
        subc_jsonc::remove_member(&mut text, &[member]).map_err(|_| io())?;
    }
    Ok((Some(text), changed))
}
