//! `ck config plan` at a terminal, for a plan that changes nothing but settings.
//! Every other plan, and every plan that goes into a file or another program,
//! stays the service's complete reply.

use std::collections::BTreeMap;
use std::fmt::Write;

use serde_json::Value;
use subc_config::{ApplyKind, FieldChange, Layer, RecordedValue};
use subc_control::config::{ConfigPlanView, WITHOUT_A_QUESTION_HERE};

use super::{left_out_text, status::name, terminal_safe_string};

pub(super) fn text(reply: &Value) -> Option<String> {
    let view: ConfigPlanView = serde_json::from_value(reply.get("view")?.clone()).ok()?;
    if view.plan.changeset.apply_plan["operation"] != "change" || view.unstamped {
        return None;
    }
    let changes = &view.plan.changeset;
    if changes.fields.is_empty()
        && changes.affected_projects.is_empty()
        && !changes.policy_changes.is_empty()
        && only_says_who_looked(&view)
    {
        let mut text = String::from("Nothing waits for your approval.\n");
        for line in left_out_text(&reply["view"]) {
            let _ = writeln!(text, "{}", terminal_safe_string(&line));
        }
        text.push_str("Every detail: ck config plan --json\n");
        return Some(text);
    }
    let mut text = String::from("Your approval would change this:\n");
    settings_text(&mut text, &view, reply)?;
    let digest = view.digest.as_str();
    let _ = write!(
        text,
        "\nTo approve all of it: ck config apply {digest}\nIf this computer can't ask you about the whole change, {WITHOUT_A_QUESTION_HERE}.\nEvery detail: ck config plan --json\n"
    );
    Some(text)
}

/// Whether the plan holds nothing beside its changed settings that a person
/// decides about. After an update, a plan also notes that the new versions
/// looked at the settings already approved. That changes nothing.
fn only_says_who_looked(view: &ConfigPlanView) -> bool {
    let changes = &view.plan.changeset;
    changes
        .policy_changes
        .iter()
        .all(|row| row["path"] == "reviewed_program")
        && changes.launch_manifests.is_empty()
        && changes.apply_plan["review"].is_null()
        && view.programs.is_empty()
        && view.program_changes.is_empty()
        && view.refusals.is_empty()
}

pub(super) fn settings_text(text: &mut String, view: &ConfigPlanView, reply: &Value) -> Option<()> {
    let changes = &view.plan.changeset;
    // A plan with programs, with `subc.jsonc` or with anything that this doesn't
    // say in words is shown whole.
    if changes.fields.is_empty() || !only_says_who_looked(view) {
        return None;
    }
    let mut groups: BTreeMap<(&str, Option<&str>), Vec<&FieldChange>> = BTreeMap::new();
    for field in &changes.fields {
        if only_takes_over(field, &changes.fields) {
            continue;
        }
        groups
            .entry((&field.module_id, field.project_id.as_deref()))
            .or_default()
            .push(field);
    }
    let mut line = |indent: &str, content: &str| {
        let _ = writeln!(text, "{indent}{}", terminal_safe_string(content));
    };
    for ((module, project), fields) in groups {
        let place = match project {
            Some(project) => format!(
                ", {}",
                project_file(&changes.apply_plan, module, project)
                    .unwrap_or_else(|| format!("project {project}"))
            ),
            None => String::new(),
        };
        line("  ", &format!("{}{place}", name(module)));
        for field in fields {
            line("    ", &said(view, field));
        }
    }
    let skipped = |row: &subc_control::config::ConfigPlanRefusal| {
        let project = row
            .project_id
            .as_deref()
            .map(|id| format!(", project {id}"));
        format!(
            "{}{}: {}",
            name(&row.module_id),
            project.unwrap_or_default(),
            row.message
        )
    };
    if !view.skipped.is_empty() {
        line("", "Left out of this plan:");
        for row in &view.skipped {
            line("  ", &skipped(row));
        }
    }
    for sentence in left_out_text(&reply["view"]) {
        line("", &sentence);
    }
    Some(())
}

/// The setting as its page calls it, with both values and what follows from it.
fn said(view: &ConfigPlanView, field: &FieldChange) -> String {
    let words = view.field_texts.iter().find(|text| {
        text.module_id == field.module_id
            && text.path == field.path
            && text.project_id == field.project_id
    });
    let (title, change) = match words {
        Some(words) if field.old != field.new => {
            (&words.title, format!("{} → {}", words.from, words.to))
        }
        Some(words) => (&words.title, change(field)),
        // An older service says no words.
        None => (&field.path, change(field)),
    };
    let follows = match field.apply {
        ApplyKind::ModuleRestart => " (the part restarts for it)",
        ApplyKind::DaemonRestart => " (counts after the CortexKit service restarts)",
        ApplyKind::NextSupervision => " (counts after the part's next start)",
        ApplyKind::NewSessions => " (counts for new chats)",
        _ => "",
    };
    format!("{title}: {change}{follows}")
}

/// Whether a project's row only repeats the computer's: the project has no value
/// of its own there and takes the new one over.
fn only_takes_over(field: &FieldChange, all: &[FieldChange]) -> bool {
    let own = |layer| matches!(layer, Layer::Project | Layer::Workspace);
    field.project_id.is_some()
        && !own(field.old_source)
        && !own(field.new_source)
        && all.iter().any(|row| {
            row.project_id.is_none()
                && row.module_id == field.module_id
                && row.path == field.path
                && row.old == field.old
                && row.new == field.new
                && row.apply == field.apply
        })
}

/// The project's own settings file, if this plan approves it.
fn project_file(apply_plan: &Value, module: &str, project: &str) -> Option<String> {
    apply_plan["project_file_approvals"]
        .as_array()?
        .iter()
        .map(|file| &file["target"])
        .find(|target| target["module"] == module && target["project_id"] == project)
        .and_then(|target| {
            let root = std::path::PathBuf::from(target["root"].as_str()?);
            let relative = target["relative_path"].as_str()?;
            Some(relative.split('/').fold(root, |path, part| path.join(part)))
        })
        .map(|path| path.display().to_string())
}

/// A file can write down a value that already counts, such as a default, or stop
/// doing so. A hidden value is never compared: it could be another one.
fn change(field: &FieldChange) -> String {
    let (old, new) = (shown(&field.old), shown(&field.new));
    match (&field.old, &field.new) {
        (RecordedValue::Value { value: old }, RecordedValue::Value { value: new })
            if old == new =>
        {
            let (value, from) = (shown(&field.new), written_in(field.new_source));
            match (from, written_in(field.old_source)) {
                (None, _) => format!("stays {value}, and isn't written down any more"),
                (Some(_), None) => format!("stays {value}, and is written down now"),
                (Some(from), Some(_)) => format!("stays {value}, and comes from {from} now"),
            }
        }
        _ => format!("{old} becomes {new}"),
    }
}

/// `None` for a value that no file has.
fn written_in(layer: Layer) -> Option<&'static str> {
    match layer {
        Layer::Default => None,
        Layer::Fleet => Some("the settings shared by your computers"),
        Layer::User => Some("this computer's settings"),
        Layer::Workspace => Some("the workspace's settings"),
        Layer::Project => Some("the project's settings"),
        _ => Some("other settings"),
    }
}

fn shown(value: &RecordedValue) -> String {
    match value {
        RecordedValue::Value { value } if value.is_null() => "not set".into(),
        RecordedValue::Value { value } => value.to_string(),
        _ => "a value that isn't shown".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn recorded(name: &str) -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vectors/config-settings-v1")
            .join(name);
        let sample: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        sample.get("reply").cloned().unwrap_or(sample)
    }

    #[test]
    fn a_plan_for_a_projects_file_is_said_in_words() {
        let reply = recorded("project-plan-capture.json");
        let digest = reply["view"]["digest"].as_str().unwrap().to_owned();
        let file = std::path::Path::new("/home/example/repos/project")
            .join(".cortexkit")
            .join("a.jsonc");
        let file = file.display();
        assert_eq!(
            text(&reply).unwrap(),
            format!("Your approval would change this:\n  a, {file}\n    /limit: 2 becomes 9\nLeft out of this plan:\n  a, project B: root open refused: input open failed: No such file or directory (os error 2)\n\nTo approve all of it: ck config apply {digest}\nIf this computer can't ask you about the whole change, make the change on the part's page in Alfonso, approve it on a paired phone, change fewer settings at a time, or take it back with ck config revert.\nEvery detail: ck config plan --json\n")
        );
    }

    #[test]
    fn a_setting_is_said_with_its_title_and_what_follows() {
        let mut reply = recorded("project-plan-capture.json");
        let view = &mut reply["view"];
        view["field_texts"] = json!([{"module_id": "a", "path": "/limit", "project_id": "A",
            "module_name": "A", "title": "Open files", "from": "2 files", "to": "9 files"}]);
        assert!(text(&reply)
            .unwrap()
            .contains("\n    Open files: 2 files → 9 files\n"));
        reply["view"]["plan"]["changeset"]["fields"][0]["apply"] = json!("module_restart");
        assert!(text(&reply)
            .unwrap()
            .contains("Open files: 2 files → 9 files (the part restarts for it)\n"));
        // A value that only moves to another file has nothing to turn into.
        let field = &mut reply["view"]["plan"]["changeset"]["fields"][0];
        field["new"] = field["old"].clone();
        assert!(text(&reply)
            .unwrap()
            .contains("Open files: stays 2, and comes from the project's settings now"));
    }

    /// Right after an update, which is when `ck config status` sends people here.
    #[test]
    fn a_plan_that_also_notes_updated_programs_is_said_in_words() {
        let mut reply = recorded("project-plan-capture.json");
        let before = text(&reply).unwrap();
        reply["view"]["plan"]["changeset"]["policy_changes"] = json!([{"module_id": "aft",
            "path": "reviewed_program", "old": "sha256:01", "new": "sha256:02", "reason": "again"}]);
        assert_eq!(text(&reply), Some(before));
        // Without a changed setting, there is nothing to approve.
        reply["view"]["plan"]["changeset"]["fields"] = json!([]);
        reply["view"]["plan"]["changeset"]["affected_projects"] = json!([]);
        let nothing = text(&reply).unwrap();
        assert!(nothing.starts_with("Nothing waits for your approval.\n"));
        assert!(!nothing.contains("ck config apply"), "{nothing}");
    }

    #[test]
    fn a_plan_that_isnt_only_settings_is_shown_whole() {
        let whole = |change: &dyn Fn(&mut Value)| {
            let mut reply = recorded("project-plan-capture.json");
            change(&mut reply["view"]);
            assert_eq!(text(&reply), None, "{reply}");
        };
        whole(&|view| view["plan"]["changeset"]["fields"] = json!([]));
        whole(&|view| view["plan"]["changeset"]["policy_changes"] = json!([{"path":"subc.jsonc"}]));
        whole(&|view| view["plan"]["changeset"]["launch_manifests"] = json!({"a":{}}));
        whole(&|view| view["plan"]["changeset"]["apply_plan"]["review"] = json!({"x":1}));
        whole(&|view| view["plan"]["changeset"]["apply_plan"]["operation"] = json!("stamp"));
        whole(&|view| {
            view["refusals"] =
                json!([{"module_id":"a","path":"/limit","code":"x","message":"No."}]);
        });
        whole(&|view| view["unstamped"] = json!(true));
    }

    #[test]
    fn a_change_that_a_project_only_takes_over_is_said_once() {
        let mut reply = recorded("project-plan-capture.json");
        let mut row = reply["view"]["plan"]["changeset"]["fields"][0].clone();
        assert!(row["project_id"].is_string());
        row["old_source"] = json!("user");
        row["new_source"] = json!("user");
        let mut computers = row.clone();
        computers.as_object_mut().unwrap().remove("project_id");
        let mut said = |rows: Value| {
            reply["view"]["plan"]["changeset"]["fields"] = rows;
            text(&reply).unwrap().matches("/limit: ").count()
        };
        assert_eq!(said(json!([computers, row])), 1);
        // The project's change is one of its own as soon as anything differs.
        for (key, value) in [
            ("old_source", json!("project")),
            ("new_source", json!("workspace")),
            ("old", json!({"kind": "value", "value": 7})),
            ("new", json!({"kind": "value", "value": 7})),
        ] {
            let mut own = row.clone();
            own[key] = value;
            assert_eq!(said(json!([computers, own])), 2, "{key}");
        }
        assert_eq!(said(json!([row])), 1);
    }

    /// Such as a default that somebody types into the file.
    #[test]
    fn a_value_that_already_counts_is_said_to_stay() {
        let mut reply = recorded("project-plan-capture.json");
        let field = &mut reply["view"]["plan"]["changeset"]["fields"][0];
        field["new"] = field["old"].clone();
        let field = |reply: &mut Value, key: &str, value: Value| {
            reply["view"]["plan"]["changeset"]["fields"][0][key] = value;
        };
        for (before, after, says) in [
            ("default", "user", "and is written down now"),
            ("user", "default", "and isn't written down any more"),
            (
                "user",
                "fleet",
                "and comes from the settings shared by your computers now",
            ),
        ] {
            field(&mut reply, "old_source", json!(before));
            field(&mut reply, "new_source", json!(after));
            let said = text(&reply).unwrap();
            assert!(
                said.contains(&format!("/limit: stays 2, {says}\n")),
                "{said}"
            );
        }
    }

    #[test]
    fn a_value_that_the_plan_hides_stays_hidden() {
        let mut reply = recorded("project-plan-capture.json");
        reply["view"]["plan"]["changeset"]["fields"][0]["old"]["value"] = Value::Null;
        reply["view"]["plan"]["changeset"]["fields"][0]["new"] = json!({"kind":"redacted","digest":format!("sha256:{}", "a".repeat(64)),"redacted":true});
        assert!(text(&reply)
            .unwrap()
            .contains("/limit: not set becomes a value that isn't shown\n"));
    }
}
