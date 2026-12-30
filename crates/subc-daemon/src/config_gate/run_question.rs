//! What "Verify it's you" says about a reviewed plan that lets programs run or stops them.
//! It's the last thing a person reads before a program gets their rights. Everything in it
//! comes from the plan, so the app that shows the review can't word it.

use serde_json::Value;
use subc_config::Changeset;

use super::runtime::module_set::list;
use crate::{cortexkit_modules::display_name, privileged_prompt::setting_text_fits};

/// With the plan's short digest and the program that asks beside it, this always fits into
/// the system's question.
const LIMIT: usize = 120;
const LIST_LIMIT: usize = 60;

#[derive(Default)]
struct Programs {
    run: Vec<String>,
    /// CortexKit parts whose changed file isn't a CortexKit release.
    foreign: Vec<String>,
    stop: Vec<String>,
}

impl Programs {
    fn of(changes: &Changeset) -> Self {
        let mut programs = Self::default();
        for (module, manifest) in &changes.launch_manifests {
            let new = |row: &Value| row["new"]["value"].clone();
            let entry = manifest.get("entry");
            let files: Vec<_> = manifest
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(key, _)| key.starts_with("program:"))
                .map(|(_, row)| new(row))
                .collect();
            // Such a row only says that an older program still runs.
            if entry.is_none() && files.is_empty() {
                continue;
            }
            let stops = entry.is_some_and(|row| {
                let entry = new(row);
                entry.is_null() || entry["enabled"] == Value::Bool(false)
            });
            if stops {
                programs.stop.push(module.clone());
            } else if display_name(module).is_some()
                && manifest["origin"] != "release"
                && files.iter().any(|file| !file.is_null())
            {
                programs.foreign.push(module.clone());
            } else {
                programs.run.push(module.clone());
            }
        }
        programs
    }
}

/// `None` if the plan changes no program.
pub(super) fn text(changes: &Changeset) -> Option<String> {
    let programs = Programs::of(changes);
    let full = sentence(changes, &programs, |modules| {
        modules
            .iter()
            .all(|id| setting_text_fits(id))
            .then(|| list(modules, LIST_LIMIT))
            .flatten()
    })?;
    if full.chars().count() <= LIMIT {
        return Some(full);
    }
    sentence(changes, &programs, |_| None)
}

/// `names` may leave out names that don't fit or can't be shown; the programs are counted then.
fn sentence(
    changes: &Changeset,
    programs: &Programs,
    names: impl Fn(&[String]) -> Option<String>,
) -> Option<String> {
    let named = |modules: &[String]| {
        names(modules).unwrap_or_else(|| match modules.len() {
            1 => "one program".to_owned(),
            count => format!("{count} programs"),
        })
    };
    let mut parts = Vec::new();
    match programs.foreign.as_slice() {
        [] => {}
        [_] => parts.push(match names(&programs.foreign) {
            Some(name) => format!("let a changed {name} run that isn't a CortexKit release"),
            None => "let a changed program run that isn't a CortexKit release".into(),
        }),
        several => parts.push(match names(several) {
            Some(names) => format!("let {names} run changed, not as CortexKit releases"),
            None => format!(
                "let {} changed programs run that aren't CortexKit releases",
                several.len()
            ),
        }),
    }
    if !programs.run.is_empty() {
        parts.push(format!("let {} run", named(&programs.run)));
    }
    if !programs.stop.is_empty() {
        parts.push(format!("stop {}", named(&programs.stop)));
    }
    if parts.is_empty() {
        return None;
    }
    if changes_other_settings(changes) {
        parts.push("change settings".into());
    }
    let last = parts.pop().expect("not empty");
    let text = if parts.is_empty() {
        last
    } else {
        format!("{} and {last}", parts.join(", "))
    };
    let one_kind = programs.foreign.is_empty() && text.ends_with(" run");
    let on_here = if one_kind { " on this computer" } else { "" };
    Some(text[..1].to_uppercase() + &text[1..] + on_here)
}

/// Whether the plan changes more than the entries of the programs that the question names.
/// Those entries stand in the service's own settings file, too.
fn changes_other_settings(changes: &Changeset) -> bool {
    let without_named = |side: &Value| {
        let mut settings = (side["kind"] == "value").then(|| side["value"].clone())?;
        let members = settings.as_object_mut()?;
        if let Some(modules) = members.get_mut("modules").and_then(Value::as_object_mut) {
            modules.retain(|id, _| {
                let named = changes.launch_manifests.get(id);
                named.is_none_or(|manifest| manifest.get("entry").is_none())
            });
        }
        Some(settings)
    };
    let same = |change: &Value| {
        let old = without_named(&change["old"]);
        old.is_some() && old == without_named(&change["new"])
    };
    !changes.fields.is_empty() || !changes.policy_changes.iter().all(same)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan(manifests: Value, policy_changes: Value) -> Changeset {
        let mut changes = Changeset::new();
        changes.launch_manifests = serde_json::from_value(manifests).unwrap();
        changes.policy_changes = serde_json::from_value(policy_changes).unwrap();
        changes
    }

    fn entry(old: Value, new: Value) -> Value {
        let value = |value: Value| {
            if value.is_null() {
                value
            } else {
                json!({"kind":"value","value":value})
            }
        };
        json!({"old":value(old),"new":value(new)})
    }

    fn file() -> Value {
        entry(json!({"raw":"a"}), json!({"raw":"b"}))
    }

    #[test]
    fn config_run_question_names_each_kind_of_change() {
        let on = json!({"program":"/x"});
        let off = json!({"program":"/x","enabled":false});
        for (manifests, policy, expected) in [
            (
                json!({"my-weather":{"origin":"other","entry":entry(Value::Null, on.clone())}}),
                json!([]),
                "Let my-weather run on this computer",
            ),
            (
                json!({"my-weather":{"origin":"other","program:/x":file()}}),
                json!([]),
                "Let my-weather run on this computer",
            ),
            (
                json!({"my-weather":{"origin":"other","entry":entry(on.clone(), Value::Null)}}),
                json!([]),
                "Stop my-weather",
            ),
            (
                json!({"my-weather":{"origin":"other","entry":entry(on.clone(), off)}}),
                json!([]),
                "Stop my-weather",
            ),
            (
                json!({"basal":{"origin":"other","program:/x":file()}}),
                json!([]),
                "Let a changed Automations run that isn't a CortexKit release",
            ),
            (
                json!({"basal":{"origin":"release","program:/x":file()}}),
                json!([]),
                "Let Automations run on this computer",
            ),
            (
                json!({
                    "basal":{"origin":"other","program:/x":file()},
                    "my-weather":{"origin":"other","entry":entry(Value::Null, on.clone())},
                }),
                json!([{"path":"subc.jsonc"}]),
                "Let a changed Automations run that isn't a CortexKit release, let my-weather run and change settings",
            ),
        ] {
            assert_eq!(text(&plan(manifests, policy)).as_deref(), Some(expected));
        }
    }

    #[test]
    fn config_run_question_names_other_settings_only_beside_the_programs_own_entry() {
        let on = json!({"program":"/x"});
        let manifests =
            json!({"my-weather":{"origin":"other","entry":entry(Value::Null, on.clone())}});
        let policy = |old: Value, new: Value| {
            let mut change = entry(old, new);
            change["path"] = json!("subc.jsonc");
            json!([change])
        };
        let before = json!({"version":1,"modules":{"aft":{"program":"/aft"}}});
        let mut after = before.clone();
        after["modules"]["my-weather"] = on;
        let alone = plan(manifests.clone(), policy(before.clone(), after.clone()));
        assert_eq!(text(&alone).unwrap(), "Let my-weather run on this computer");

        let mut more = after.clone();
        more["reserved_capabilities"] = json!({"x/v1":"my-weather"});
        let mut other_module = after;
        other_module["modules"]["aft"]["program"] = json!("/other");
        for new in [more, other_module] {
            let changes = plan(manifests.clone(), policy(before.clone(), new));
            assert_eq!(
                text(&changes).unwrap(),
                "Let my-weather run and change settings"
            );
        }
    }

    #[test]
    fn config_run_question_leaves_a_plan_without_programs_to_the_settings_text() {
        assert_eq!(text(&plan(json!({}), json!([{"path":"subc.jsonc"}]))), None);
        let older_runs = json!({"aft":{"program_changed_since_active":true}});
        assert_eq!(text(&plan(older_runs, json!([]))), None);
    }

    #[test]
    fn config_run_question_counts_names_that_dont_fit_or_could_mislead() {
        let on = json!({"program":"/x"});
        let mut manifests = serde_json::Map::new();
        for index in 0..5 {
            manifests.insert(
                format!("a-module-with-a-rather-long-name-{index}"),
                json!({"origin":"other","entry":entry(Value::Null, on.clone())}),
            );
        }
        let many = text(&plan(Value::Object(manifests), json!([]))).unwrap();
        assert!(many.chars().count() <= LIMIT, "{many}");
        assert!(many.contains("4 more"), "{many}");
        let everything = (0..99).flat_map(|index| {
            [
                (
                    format!("run-{index}"),
                    json!({"entry":entry(Value::Null, on.clone())}),
                ),
                (
                    format!("stop-{index}"),
                    json!({"entry":entry(on.clone(), Value::Null)}),
                ),
            ]
        });
        let parts = crate::config_gate::standard::MODULES.iter().map(|module| {
            (
                module.id.to_owned(),
                json!({"origin":"other","program:/x":file()}),
            )
        });
        let mut manifests: serde_json::Map<_, _> = everything.chain(parts).collect();
        for value in manifests.values_mut() {
            value["origin"] = json!("other");
        }
        let longest = text(&plan(
            Value::Object(manifests),
            json!([{"path":"subc.jsonc"}]),
        ))
        .unwrap();
        assert!(longest.chars().count() <= LIMIT, "{longest}");
        let hidden = json!({"my\u{202e}weather":{"origin":"other","entry":entry(Value::Null, on)}});
        assert_eq!(
            text(&plan(hidden, json!([]))).unwrap(),
            "Let one program run on this computer"
        );
    }
}
