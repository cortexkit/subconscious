//! Separate Setup's work from the other changes in a whole-file approval plan.

use super::{local_mcp, Component};
use crate::{config_plan_text, setup::settings_protection::decided_policy};
use serde_json::{Map, Value};
use std::{collections::BTreeSet, fs, path::Path};
use subc_config::{FieldChange, Layer};
use subc_control::config::ConfigFieldText;
use subc_daemon::{config_gate::standard, cortexkit_modules::display_name};

const BROWSER: &str = "cerebellum";
const SERVICE_SETTINGS: &str = "daemon";
const GATEWAY: &str = "subc-mcp";
const BUS_MODULES: [&str; 3] = ["ckbus", "nats-hub", "nats-server"];

pub(super) struct Files {
    service: Option<Vec<u8>>,
    proxy: Option<Vec<u8>>,
    browser: Option<Vec<u8>>,
}

impl Files {
    pub(super) fn read(config: &Path) -> Self {
        Self {
            service: fs::read(config).ok(),
            proxy: fs::read(config.with_file_name("daemon.jsonc")).ok(),
            browser: fs::read(config.with_file_name("cerebellum.jsonc")).ok(),
        }
    }
}

pub(super) struct Own {
    programs: BTreeSet<&'static str>,
    service: bool,
    proxy: bool,
    browser: bool,
    standard_browser: bool,
}

impl Own {
    pub(super) fn new(
        before: Files,
        after: Files,
        parts: impl IntoIterator<Item = Component>,
        bus: bool,
        adapter: bool,
    ) -> Self {
        let mut programs: BTreeSet<_> = parts
            .into_iter()
            .filter_map(|part| match part {
                Component::Core => Some(GATEWAY),
                part => part.module_id(),
            })
            .collect();
        if bus {
            programs.extend(BUS_MODULES);
        }
        if adapter {
            programs.insert(local_mcp::MODULE);
        }
        Self {
            programs,
            service: before.service != after.service,
            proxy: before.proxy != after.proxy,
            browser: before.browser != after.browser,
            standard_browser: after.browser.as_deref()
                == standard::settings_file(BROWSER).map(str::as_bytes),
        }
    }

    pub(super) fn owns_waiting_file(&self, row: &Value, config: &Path) -> bool {
        (self.browser || self.standard_browser)
            && row["module_id"] == BROWSER
            && rows(&row["files"])
                .iter()
                .filter_map(Value::as_str)
                .any(|file| Path::new(file) == config.with_file_name("cerebellum.jsonc"))
    }

    fn owns_field(&self, field: &FieldChange) -> bool {
        // The module name alone doesn't identify the file. A project change
        // stays separate even when Setup writes the module's user file.
        if field.project_id.is_some()
            || ![field.old_source, field.new_source].contains(&Layer::User)
        {
            return false;
        }
        match field.module_id.as_str() {
            BROWSER => self.browser || self.standard_browser && field.path == "/browser/mode",
            SERVICE_SETTINGS => {
                self.proxy || matches!(field.path.as_str(), "/proxy/address" | "/proxy/direct")
            }
            _ => false,
        }
    }

    pub(super) fn review(&self, view: &Value) -> Review {
        let changes = &view["plan"]["changeset"];
        let mut review = Review::default();
        let mut fields = Vec::new();
        let texts: Vec<ConfigFieldText> =
            serde_json::from_value(view["field_texts"].clone()).unwrap_or_default();
        for row in rows(&changes["fields"]) {
            match serde_json::from_value::<FieldChange>(row.clone()) {
                Ok(field) => fields.push(field),
                Err(_) => review.add(false, || format!("Settings: {row}")),
            }
        }
        for field in &fields {
            if !config_plan_text::only_takes_over(field, &fields) {
                review.add(self.owns_field(field), || {
                    field_line(field, &texts, &changes["apply_plan"])
                });
            }
        }
        let manifests = &changes["launch_manifests"];
        for (module, row) in manifests.as_object().into_iter().flatten() {
            let entry = row.get("entry").is_some();
            if entry
                || !row
                    .as_object()
                    .is_some_and(|members| members.keys().any(|key| key.starts_with("program:")))
            {
                review.add(
                    known_entry(module) || self.programs.contains(module.as_str()),
                    || format!("{}: entry in subc.jsonc", name(module)),
                );
            }
            for key in row
                .as_object()
                .into_iter()
                .flat_map(|members| members.keys())
            {
                if let Some(program) = key.strip_prefix("program:") {
                    review.add(self.programs.contains(module.as_str()), || {
                        format!("{}: program {program}", name(module))
                    });
                }
            }
        }
        for row in decided_policy(changes) {
            let module = row["module_id"].as_str().unwrap_or_default();
            if row["path"] == "subc.jsonc" {
                self.service_changes(row, manifests, &mut review);
            } else if row["kind"] == "layer_file" && row["layer"] == "user" {
                let own = match module {
                    BROWSER => self.browser || self.standard_browser,
                    SERVICE_SETTINGS => self.proxy,
                    _ => false,
                };
                review.add(own, || format!("{}: {module}.jsonc changed", name(module)));
            } else {
                review.add(false, || format!("Settings policy: {row}"));
            }
        }
        for project in rows(&changes["affected_projects"])
            .iter()
            .filter_map(Value::as_str)
        {
            if !fields
                .iter()
                .any(|field| field.project_id.as_deref() == Some(project))
            {
                review.add(false, || format!("Settings for project {project} changed"));
            }
        }
        review
    }

    fn service_changes(&self, row: &Value, manifests: &Value, review: &mut Review) {
        let document = |side: &str| row[side]["value"].as_object();
        let (Some(old), Some(new)) = (document("old"), document("new")) else {
            review.add(self.service, || "subc.jsonc changed".into());
            return;
        };
        // Only the text of the file differs, such as a comment or the order of the
        // entries. The service still needs an approval for the file as it is now.
        if old == new {
            review.add(self.service, || {
                "subc.jsonc is written differently, with the same settings".into()
            });
            return;
        }
        // The daemon includes the entire service file as well as a row for each
        // changed launch entry. Count the entry only once.
        for (member, old, new) in changed_members(Some(old), Some(new)) {
            let old_group = old.and_then(Value::as_object);
            let new_group = new.and_then(Value::as_object);
            match member {
                "modules" => {
                    for (module, _, _) in changed_members(old_group, new_group) {
                        if manifests[module]["entry"].is_null() {
                            review.add(known_entry(module), || {
                                format!("{}: entry in subc.jsonc", name(module))
                            });
                        }
                    }
                }
                "storage" => {
                    for (key, _, new) in changed_members(old_group, new_group) {
                        review.add(
                            self.service
                                || key == "backend" && new.is_some_and(|value| *value == "sqlite"),
                            || format!("subc.jsonc: /storage/{key} changed"),
                        );
                    }
                }
                _ => {
                    let standard = member == "version" && new.is_some_and(|value| *value == 1);
                    review.add(self.service || standard, || {
                        format!("subc.jsonc: /{member} changed")
                    });
                }
            }
        }
    }
}

fn changed_members<'a>(
    old: Option<&'a Map<String, Value>>,
    new: Option<&'a Map<String, Value>>,
) -> impl Iterator<Item = (&'a str, Option<&'a Value>, Option<&'a Value>)> {
    old.into_iter()
        .chain(new)
        .flat_map(|group| group.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(move |key| {
            let old = old.and_then(|group| group.get(key));
            let new = new.and_then(|group| group.get(key));
            (old != new).then_some((key.as_str(), old, new))
        })
}

#[derive(Default)]
pub(super) struct Review {
    pub(super) own: bool,
    pub(super) other: Vec<String>,
}

impl Review {
    fn add(&mut self, own: bool, line: impl FnOnce() -> String) {
        self.own |= own;
        if !own {
            self.other.push(super::presentation::plain(&line(), 500));
        }
    }
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

// The install journal has already been closed when Setup leaves staged files
// for a card. Known launch entries and Setup's standard settings can still
// belong to that earlier run, even if this one has nothing to write for them.
fn known_entry(module: &str) -> bool {
    Component::ALL
        .into_iter()
        .any(|part| part.module_id() == Some(module))
        || BUS_MODULES.contains(&module)
        || matches!(module, GATEWAY | local_mcp::MODULE)
}

fn name(module: &str) -> String {
    display_name(module).map_or_else(|| module.to_owned(), |name| format!("{name} ({module})"))
}

fn field_line(field: &FieldChange, texts: &[ConfigFieldText], apply_plan: &Value) -> String {
    let name = name(&field.module_id);
    let said = config_plan_text::said(texts, field);
    match field.project_id.as_deref() {
        Some(project) => {
            let place = config_plan_text::project_file(apply_plan, &field.module_id, project)
                .unwrap_or_else(|| format!("project {project}"));
            format!("{name}, {place}: {said}")
        }
        None => format!("{name}: {said}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn files(browser: Option<&[u8]>) -> Files {
        Files {
            service: None,
            proxy: None,
            browser: browser.map(<[u8]>::to_vec),
        }
    }

    fn field(module: &str, path: &str) -> Value {
        json!({"module_id":module, "path":path,
            "old":{"kind":"value", "value":false}, "old_source":"default",
            "new":{"kind":"value", "value":true}, "new_source":"user",
            "apply":"live", "reasons":[]})
    }

    #[test]
    fn repairing_a_module_does_not_make_its_unwritten_settings_own() {
        let own = Own::new(files(None), files(None), [Component::Aft], false, false);
        let mut view = json!({"plan":{"changeset":{"fields":[field("aft", "/enabled")]}}});
        assert!(!own.review(&view).own);
        view["plan"]["changeset"]["launch_manifests"] =
            json!({"aft":{"origin":"other", "program:/bin/ck-aft":{"old":"a","new":"b"}}});
        let mixed = own.review(&view);
        assert!(mixed.own);
        assert_eq!(
            mixed.other,
            ["Agent Foundational Toolkit (aft): /enabled: false becomes true"]
        );
    }

    #[test]
    fn a_service_file_that_is_only_written_differently_belongs_to_the_one_who_wrote_it() {
        let same = json!({"kind":"value", "value":{"version":1, "modules":{"aft":{}}}});
        let view = json!({"plan":{"changeset":{"policy_changes":
            [{"path":"subc.jsonc", "old":same, "new":same}]}}});
        let mut written = files(None);
        written.service = Some(b"written".to_vec());
        let own = Own::new(files(None), written, [Component::Aft], false, false).review(&view);
        assert!(own.own && own.other.is_empty());
        let other = Own::new(files(None), files(None), [Component::Aft], false, false);
        let other = other.review(&view);
        assert!(!other.own);
        assert_eq!(
            other.other,
            ["subc.jsonc is written differently, with the same settings"]
        );
    }

    #[test]
    fn a_settings_file_written_by_setup_does_not_own_the_projects_file() {
        let own = Own::new(files(None), files(Some(b"written")), [], false, false);
        let mut project = field(BROWSER, "/browser/mode");
        project["project_id"] = json!("A");
        // The project's value takes the place of the person's own.
        project["old_source"] = json!("user");
        project["new_source"] = json!("project");
        let view = json!({"plan":{"changeset":{
            "fields":[field(BROWSER, "/browser/mode"), project], "affected_projects":["A"]
        }}});
        let mixed = own.review(&view);
        assert!(mixed.own);
        assert_eq!(mixed.other.len(), 1);
        assert!(mixed.other[0].contains(", project A: /browser/mode:"));
    }
}
