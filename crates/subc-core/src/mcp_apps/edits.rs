use super::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const DENY: &[&str] = &["permissions", "deny"];
const SHELL: &str = "shell_tool";
const GROUPS: [Group; 3] = [Group::Files, Group::Commands, Group::Search];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) enum Before {
    Missing,
    True,
    Theirs,
}

pub(super) type Entries = BTreeMap<String, Before>;

pub(super) fn disabled(app: &ToolGroupApp, text: &str) -> io::Result<BTreeSet<Group>> {
    match app.replacement {
        Replacement::Deny { .. } => {
            let denies = deny_rules(text)?;
            Ok(GROUPS
                .into_iter()
                .filter(|group| {
                    names(app, *group)
                        .iter()
                        .all(|tool| denies.iter().any(|rule| matches_all(rule, tool)))
                })
                .collect())
        }
        Replacement::ShellFeature => {
            let doc = toml(text)?;
            Ok(if shell(&doc)? == Some(false) {
                [Group::Commands, Group::Search].into()
            } else {
                BTreeSet::new()
            })
        }
        Replacement::None => Ok(BTreeSet::new()),
    }
}

pub(super) fn switched(
    app: &ToolGroupApp,
    source: Option<&str>,
    groups: &BTreeSet<Group>,
    replace: bool,
    entries: &mut Entries,
) -> io::Result<Option<String>> {
    match app.replacement {
        Replacement::Deny { .. } => {
            let mut text = source.unwrap_or("{}\n").to_owned();
            let mut rules = deny_rules(&text)?;
            for tool in groups.iter().flat_map(|group| names(app, *group)) {
                let blocked = rules.iter().any(|rule| matches_all(rule, tool));
                if replace {
                    if blocked {
                        entries.entry((*tool).to_owned()).or_insert(Before::Theirs);
                    } else {
                        subc_jsonc::push_element(&mut text, DENY, &serde_json::json!(tool))
                            .map_err(|_| bad_json())?;
                        rules.push((*tool).to_owned());
                        entries.insert((*tool).to_owned(), Before::Missing);
                    }
                } else {
                    if entries.get(*tool) == Some(&Before::Theirs) {
                        continue;
                    }
                    match entries.remove(*tool) {
                        Some(Before::Missing) => {
                            if let Some(index) =
                                rules.iter().rposition(|rule| rule.as_str() == *tool)
                            {
                                subc_jsonc::remove_element(&mut text, DENY, index)
                                    .map_err(|_| bad_json())?;
                                rules.remove(index);
                            }
                        }
                        None if blocked => return Err(unrecorded("permissions.deny", tool)),
                        _ => (),
                    }
                }
            }
            deny_rules(&text)?;
            Ok(if source.is_none() && !replace {
                None
            } else {
                Some(text)
            })
        }
        Replacement::ShellFeature => {
            let mut doc = toml(source.unwrap_or(""))?;
            let shell = shell(&doc)?;
            if replace {
                if shell == Some(false) {
                    entries.entry(SHELL.into()).or_insert(Before::Theirs);
                    return Ok(source.map(str::to_owned));
                }
                entries.insert(
                    SHELL.into(),
                    if shell.is_some() {
                        Before::True
                    } else {
                        Before::Missing
                    },
                );
                set_shell(&mut doc, Some(false))?;
            } else {
                match entries.remove(SHELL) {
                    Some(Before::Theirs) => {
                        entries.insert(SHELL.into(), Before::Theirs);
                        return Ok(source.map(str::to_owned));
                    }
                    Some(Before::Missing) if shell == Some(false) => set_shell(&mut doc, None)?,
                    Some(Before::True) if shell == Some(false) => set_shell(&mut doc, Some(true))?,
                    None if shell == Some(false) => return Err(unrecorded("features", SHELL)),
                    _ => return Ok(source.map(str::to_owned)),
                }
            }
            let updated = doc.to_string();
            toml(&updated)?;
            Ok(Some(updated))
        }
        Replacement::None => Err(io::Error::other(
            "This app does not support tool replacement.",
        )),
    }
}

fn names(app: &ToolGroupApp, group: Group) -> &'static [&'static str] {
    match (&app.replacement, group) {
        (Replacement::Deny { files, .. }, Group::Files) => files,
        (Replacement::Deny { commands, .. }, Group::Commands) => commands,
        (Replacement::Deny { search, .. }, Group::Search) => search,
        _ => &[],
    }
}

fn matches_all(rule: &str, name: &str) -> bool {
    let rule = rule.trim();
    let name_pattern = rule.strip_suffix("(*)").unwrap_or(rule);
    if name_pattern == name || name_pattern == "*" {
        return true;
    }
    // A name rule can end in '*', but a rule with a specifier may only deny
    // particular calls. Do not treat a partial deny as giving up the tool.
    name_pattern
        .strip_suffix('*')
        .is_some_and(|prefix| !prefix.contains(['(', ')', '*']) && name.starts_with(prefix))
}

fn deny_rules(text: &str) -> io::Result<Vec<String>> {
    let json = subc_jsonc::jsonc_to_json(text).map_err(|_| bad_json())?;
    if !subc_jsonc::jsonc_duplicate_keys(&json)
        .map_err(|_| bad_json())?
        .is_empty()
    {
        return Err(bad_json());
    }
    let root: serde_json::Value = serde_json::from_str(&json).map_err(|_| bad_json())?;
    let root = root.as_object().ok_or_else(bad_json)?;
    let Some(permissions) = root.get("permissions") else {
        return Ok(Vec::new());
    };
    let Some(rules) = permissions.as_object().ok_or_else(bad_json)?.get("deny") else {
        return Ok(Vec::new());
    };
    rules
        .as_array()
        .ok_or_else(bad_json)?
        .iter()
        .map(|value| value.as_str().map(str::to_owned).ok_or_else(bad_json))
        .collect()
}

fn bad_json() -> io::Error {
    io::Error::other(
        "Check the app's settings. CortexKit could not read the permissions.deny list.",
    )
}

fn bad_toml() -> io::Error {
    io::Error::other("Check the app's settings. CortexKit could not read features.shell_tool.")
}

fn toml(text: &str) -> io::Result<toml_edit::DocumentMut> {
    text.parse().map_err(|_| bad_toml())
}

fn shell(doc: &toml_edit::DocumentMut) -> io::Result<Option<bool>> {
    let Some(features) = doc.get("features") else {
        return Ok(None);
    };
    let features = features.as_table_like().ok_or_else(bad_toml)?;
    features
        .get(SHELL)
        .map(|value| value.as_bool().ok_or_else(bad_toml))
        .transpose()
}

fn set_shell(doc: &mut toml_edit::DocumentMut, setting: Option<bool>) -> io::Result<()> {
    if !doc.contains_key("features") {
        doc["features"] = toml_edit::table();
    }
    let features = doc
        .get_mut("features")
        .and_then(toml_edit::Item::as_table_like_mut)
        .ok_or_else(bad_toml)?;
    if let Some(setting) = setting {
        if let Some(previous) = features
            .get_mut(SHELL)
            .and_then(toml_edit::Item::as_value_mut)
        {
            let decor = previous.decor().clone();
            *previous = toml_edit::Value::from(setting);
            *previous.decor_mut() = decor;
        } else {
            features.insert(SHELL, toml_edit::value(setting));
        }
    } else {
        features.remove(SHELL);
    }
    Ok(())
}

fn unrecorded(setting: &str, entry: &str) -> io::Error {
    io::Error::other(format!("CortexKit has no record for {entry} in {setting}. To give back the tools, change that entry in the app's settings first."))
}
